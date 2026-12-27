use crate::cache::GraphSnapshot;
use crate::graph::CodeGraph;
use crate::lang::markdown::github_slug;
use crate::model::{Confidence, EdgeKind, Language, Span, Symbol, SymbolKind, Visibility};
use anyhow::{Result, bail};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Callers,
    Callees,
    Both,
}

#[derive(Debug, Clone)]
pub struct BlastOptions {
    pub depth: usize,
    pub direction: Direction,
    pub cross_lang: bool,
    pub include_env: bool,
    pub include_tests: bool,
    pub include_docs: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImpactItem {
    pub hop: usize,
    pub direction: String,
    pub symbol: String,
    pub file: String,
    pub lang: Language,
    pub span: Span,
    pub edge_kind: EdgeKind,
    pub confidence: Confidence,
    pub cross_lang: bool,
    pub via_bridge: Option<String>,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlastRadiusReport {
    pub target: Symbol,
    pub total_impacted: usize,
    pub by_language: BTreeMap<String, usize>,
    pub impacts: Vec<ImpactItem>,
}

fn is_file_seed_symbol(sym: &Symbol, include_tests: bool) -> bool {
    if matches!(
        sym.kind,
        SymbolKind::WireContract | SymbolKind::ExecTarget | SymbolKind::EnvKey
    ) {
        return false;
    }
    include_tests || !sym.is_test
}

fn build_file_target(candidate_file_syms: &[&Symbol]) -> Symbol {
    let first = candidate_file_syms[0];
    let start_line = candidate_file_syms
        .iter()
        .map(|s| s.span.start_line)
        .min()
        .unwrap_or(1);
    let end_line = candidate_file_syms
        .iter()
        .map(|s| s.span.end_line)
        .max()
        .unwrap_or(start_line);
    Symbol {
        id: format!("{}::<file>", first.file),
        name: "<file>".to_string(),
        qualified_name: "<file>".to_string(),
        kind: SymbolKind::Document,
        lang: first.lang,
        file: first.file.clone(),
        span: Span {
            start_line,
            end_line,
        },
        visibility: Visibility::Public,
        is_test: candidate_file_syms.iter().all(|s| s.is_test),
        is_entrypoint: candidate_file_syms.iter().any(|s| s.is_entrypoint),
        is_dynamic_candidate: false,
        is_generated: false,
        package_or_module: first.package_or_module.clone(),
    }
}

// Full and compact graphs both carry file dependencies outside symbol
// adjacency. An outgoing file anchor is terminal, even for include!().
#[derive(Clone, Copy)]
struct FileAnchor<'a> {
    path: &'a str,
    lang: Language,
    is_test: bool,
    confidence: Confidence,
}

impl FileAnchor<'_> {
    fn edge_kind(owner: Language) -> EdgeKind {
        if owner == Language::Markdown {
            EdgeKind::DocRef
        } else {
            EdgeKind::Imports
        }
    }

    fn caller(self, owner: &Symbol, opts: &BlastOptions) -> Option<ImpactItem> {
        let cross_lang = owner.lang != self.lang;
        if (!opts.cross_lang && cross_lang)
            || (!opts.include_docs && owner.lang == Language::Markdown)
            || (!opts.include_tests && owner.is_test)
        {
            return None;
        }
        Some(ImpactItem {
            hop: 1,
            direction: "caller".to_string(),
            symbol: owner.qualified_name.clone(),
            file: owner.file.clone(),
            lang: owner.lang,
            span: owner.span,
            edge_kind: Self::edge_kind(owner.lang),
            confidence: self.confidence,
            cross_lang,
            via_bridge: Some(format!("FileRef:{}", self.path)),
            is_test: owner.is_test,
        })
    }

    fn callee(self, owner: Language, hop: usize) -> ImpactItem {
        ImpactItem {
            hop,
            direction: "callee".to_string(),
            symbol: self.path.to_string(),
            file: self.path.to_string(),
            lang: self.lang,
            span: Span {
                start_line: 1,
                end_line: 1,
            },
            edge_kind: Self::edge_kind(owner),
            confidence: self.confidence,
            cross_lang: owner != self.lang,
            via_bridge: Some(format!("FileRef:{}", self.path)),
            is_test: self.is_test,
        }
    }
}

// Index file refs once per query. No visited symbol should cause a scan of
// every Markdown link and Rust include in the repository.
struct FileRefs<'a, Id> {
    callers: Vec<(Id, FileAnchor<'a>)>,
    callees: FxHashMap<Id, Vec<FileAnchor<'a>>>,
    visited: FxHashMap<&'a str, usize>,
    cross_lang: bool,
}

impl<'a, Id: Copy + Eq + std::hash::Hash> FileRefs<'a, Id> {
    fn new(
        refs: impl Iterator<Item = (Id, FileAnchor<'a>)>,
        target: &Symbol,
        opts: &BlastOptions,
    ) -> Self {
        let mut callers = Vec::new();
        let mut callees = FxHashMap::<Id, Vec<FileAnchor<'a>>>::default();
        for (owner, anchor) in refs {
            if opts.direction != Direction::Callees && anchor.path == target.file {
                callers.push((owner, anchor));
            }
            if opts.direction != Direction::Callers
                && (opts.include_tests || !anchor.is_test)
                && !(target.name == "<file>" && anchor.path == target.file)
            {
                callees.entry(owner).or_default().push(anchor);
            }
        }
        Self {
            callers,
            callees,
            visited: FxHashMap::default(),
            cross_lang: opts.cross_lang,
        }
    }

    fn visit_callees(&mut self, id: Id, lang: Language, hop: usize, impacts: &mut Vec<ImpactItem>) {
        let Some(anchors) = self.callees.get(&id) else {
            return;
        };
        for anchor in anchors {
            if !self.cross_lang && anchor.lang != lang {
                continue;
            }
            if let Some(&idx) = self.visited.get(anchor.path) {
                // Several sections of one document can link the same file.
                // Preserve explicit links' priority regardless of section order.
                let prev = &mut impacts[idx];
                if prev.hop == hop && prev.edge_kind == FileAnchor::edge_kind(lang) {
                    prev.confidence = prev.confidence.max(anchor.confidence);
                }
            } else {
                self.visited.insert(anchor.path, impacts.len());
                impacts.push(anchor.callee(lang, hop));
            }
        }
    }
}

// Include symbol-less anchored files in the same exact-first lookup and
// suffix ambiguity check as files with symbols.
fn file_candidates<'a, T>(
    query: &str,
    symbols: impl Iterator<Item = T> + Clone,
    path: impl Fn(&T) -> &'a str,
    anchors: impl Iterator<Item = FileAnchor<'a>> + Clone,
) -> Result<(Vec<T>, Option<FileAnchor<'a>>)> {
    let exact: Vec<_> = symbols.clone().filter(|s| path(s) == query).collect();
    if !exact.is_empty() {
        return Ok((exact, None));
    }
    if let Some(anchor) = anchors.clone().find(|a| a.path == query) {
        return Ok((Vec::new(), Some(anchor)));
    }
    let suffix = format!("/{query}");
    let matches: Vec<_> = symbols.filter(|s| path(s).ends_with(&suffix)).collect();
    let mut files: Vec<_> = matches.iter().map(path).collect();
    let mut matched_anchor = None;
    for anchor in anchors.filter(|a| a.path.ends_with(&suffix)) {
        files.push(anchor.path);
        matched_anchor = Some(anchor);
    }
    files.sort_unstable();
    files.dedup();
    if files.len() > 1 {
        bail!(
            "ambiguous file path '{}'; matches multiple files: {}",
            query,
            files.join(", ")
        );
    }
    Ok((matches, matched_anchor))
}

fn build_empty_file_target(anchor: FileAnchor<'_>) -> Symbol {
    let file = anchor.path.to_string();
    Symbol {
        id: format!("{}::<file>", file),
        name: "<file>".to_string(),
        qualified_name: "<file>".to_string(),
        kind: SymbolKind::Document,
        lang: anchor.lang,
        file,
        span: Span {
            start_line: 1,
            end_line: 1,
        },
        visibility: Visibility::Public,
        is_test: anchor.is_test,
        is_entrypoint: false,
        is_dynamic_candidate: false,
        is_generated: false,
        package_or_module: String::new(),
    }
}

pub(super) fn exact_symbol_match(query: &str, is_md: bool) -> impl Fn(&Symbol) -> bool + '_ {
    let heading = query.strip_prefix('#').unwrap_or(query);
    let slug = (is_md && query != "<doc>").then(|| github_slug(heading));
    move |sym| {
        sym.name == query
            || sym.qualified_name == query
            || (is_md && sym.name == heading)
            || slug
                .as_deref()
                .is_some_and(|s| !s.is_empty() && sym.name == s)
    }
}

pub fn analyze_blast_radius(
    graph: &CodeGraph,
    file_path: &str,
    symbol_query: &str,
    opts: &BlastOptions,
) -> Result<BlastRadiusReport> {
    let norm_file = file_path.trim_start_matches("./").replace('\\', "/");
    let is_md_query = norm_file.to_ascii_lowercase().ends_with(".md")
        || norm_file.to_ascii_lowercase().ends_with(".markdown");
    let effective_query = if is_md_query && symbol_query.trim().is_empty() {
        "<doc>"
    } else {
        symbol_query.trim()
    };
    let stripped_hash = effective_query.strip_prefix('#').unwrap_or(effective_query);
    let matches_name = exact_symbol_match(effective_query, is_md_query);

    let file_refs = graph.file_doc_refs.iter().map(|r| {
        (
            r.from_symbol_id.as_str(),
            FileAnchor {
                path: &r.target_file,
                lang: r.target_lang,
                is_test: r.target_is_test,
                confidence: r.confidence,
            },
        )
    });
    let (candidate_file_syms, file_anchor) = file_candidates(
        &norm_file,
        graph.symbols.values(),
        |s| &s.file,
        file_refs.clone().map(|(_, anchor)| anchor),
    )?;
    let is_code_file_query =
        !is_md_query && (effective_query.is_empty() || effective_query == "<file>");

    let (target, mut seed_ids): (Symbol, Vec<String>) = if is_code_file_query {
        if candidate_file_syms.is_empty() {
            let Some(anchor) = file_anchor else {
                bail!("no symbols found in '{}'", norm_file);
            };
            (build_empty_file_target(anchor), Vec::new())
        } else {
            let mut ordered = candidate_file_syms.clone();
            ordered.sort_by_key(|s| (s.span.start_line, s.id.as_str()));
            let target = build_file_target(&ordered);
            let seeds: Vec<String> = ordered
                .iter()
                .filter(|s| is_file_seed_symbol(s, opts.include_tests))
                .map(|s| s.id.clone())
                .collect();
            (target, seeds)
        }
    } else {
        let mut matches: Vec<&Symbol> = candidate_file_syms
            .iter()
            .copied()
            .filter(|s| matches_name(s))
            .collect();

        if matches.is_empty() && !is_md_query {
            // Fallback for code symbols: allow suffix match like Type.Method vs Method
            matches = candidate_file_syms
                .iter()
                .copied()
                .filter(|s| {
                    s.qualified_name.ends_with(effective_query) || s.name.contains(stripped_hash)
                })
                .collect();
        }

        if matches.is_empty() {
            bail!(
                "{}",
                format_symbol_not_found(effective_query, &norm_file, &candidate_file_syms)
            );
        }
        matches.sort_by_key(|s| s.span.start_line);
        let target = matches[0].clone();
        let seed_ids = vec![target.id.clone()];
        (target, seed_ids)
    };

    let mut visited: HashSet<(String, &'static str)> = HashSet::new();
    if target.lang == Language::Markdown {
        match target.kind {
            SymbolKind::Document => {
                // Querying <doc> unions refs across all sections in the document
                for s in graph.symbols.values() {
                    if s.file == target.file && s.kind == SymbolKind::Section {
                        seed_ids.push(s.id.clone());
                    }
                }
            }
            SymbolKind::Section => {
                // Querying #slug includes the section and its nested subsections
                for s in graph.symbols.values() {
                    if s.file == target.file
                        && s.kind == SymbolKind::Section
                        && s.id != target.id
                        && s.span.start_line >= target.span.start_line
                        && s.span.end_line <= target.span.end_line
                    {
                        seed_ids.push(s.id.clone());
                    }
                }
            }
            _ => {}
        }
    }

    for sid in &seed_ids {
        visited.insert((sid.clone(), "caller"));
        visited.insert((sid.clone(), "callee"));
    }
    if is_code_file_query {
        // Exclude all symbols defined in the queried file itself from appearing as impacts.
        for s in &candidate_file_syms {
            visited.insert((s.id.clone(), "caller"));
            visited.insert((s.id.clone(), "callee"));
        }
    }

    let mut queue: VecDeque<(String, usize, &'static str)> = VecDeque::new();
    if matches!(opts.direction, Direction::Callers | Direction::Both) {
        for sid in &seed_ids {
            queue.push_back((sid.clone(), 0, "caller"));
        }
    }
    if matches!(opts.direction, Direction::Callees | Direction::Both) {
        for sid in &seed_ids {
            queue.push_back((sid.clone(), 0, "callee"));
        }
    }

    let mut impacts = Vec::new();
    let mut file_refs = FileRefs::new(file_refs, &target, opts);

    loop {
        let next_is_deeper = queue.front().is_none_or(|(_, dist, _)| *dist > 0);
        if !file_refs.callers.is_empty() && next_is_deeper {
            // Prefer direct symbol evidence, then add file owners at hop 1.
            // This also handles targets with no seed symbols.
            for (id, anchor) in file_refs.callers.drain(..) {
                if let Some(src_sym) = graph.symbols.get(id)
                    && let Some(impact) = anchor.caller(src_sym, opts)
                    && visited.insert((src_sym.id.clone(), "caller"))
                {
                    impacts.push(impact);
                    queue.push_back((src_sym.id.clone(), 1, "caller"));
                }
            }
        }
        let Some((curr_id, dist, dir)) = queue.pop_front() else {
            break;
        };
        if opts.depth > 0 && dist >= opts.depth {
            continue;
        }
        // Expand Markdown Document <-> Section containment during transitive traversal
        // (same hop distance, preserving direction):
        // - caller on Section also checks incoming edges on its parent Document
        // - callee on Document also checks outgoing edges and file_doc_refs of its Sections
        let mut expanded_ids: Vec<String> = vec![curr_id.clone()];
        if let Some(curr_sym) = graph.symbols.get(&curr_id)
            && curr_sym.lang == Language::Markdown
        {
            if dir == "caller" && dist > 0 && curr_sym.kind == SymbolKind::Section {
                for s in graph.symbols.values() {
                    if s.file == curr_sym.file && s.kind == SymbolKind::Document && s.id != curr_id
                    {
                        expanded_ids.push(s.id.clone());
                    }
                }
            } else if dir == "callee" && curr_sym.kind == SymbolKind::Document {
                for s in graph.symbols.values() {
                    if s.file == curr_sym.file && s.kind == SymbolKind::Section && s.id != curr_id {
                        expanded_ids.push(s.id.clone());
                    }
                }
            }
        }

        for eid in &expanded_ids {
            if dir == "callee"
                && let Some(owner) = graph.symbols.get(eid)
            {
                file_refs.visit_callees(owner.id.as_str(), owner.lang, dist + 1, &mut impacts);
            }
            let edge_indices = if dir == "caller" {
                graph.incoming.get(eid)
            } else {
                graph.outgoing.get(eid)
            };
            let Some(edge_indices) = edge_indices else {
                continue;
            };

            for &eidx in edge_indices {
                let edge = &graph.edges[eidx];
                if !opts.cross_lang && edge.cross_lang {
                    continue;
                }
                if !opts.include_env && edge.kind == EdgeKind::EnvRef {
                    continue;
                }
                if edge.kind == EdgeKind::AssertionLink {
                    continue;
                }
                let next_id = if dir == "caller" {
                    &edge.from
                } else {
                    &edge.to
                };
                let Some(next_sym) = graph.symbols.get(next_id) else {
                    continue;
                };
                if !opts.include_docs && next_sym.lang == Language::Markdown {
                    continue;
                }
                if !opts.include_tests && next_sym.is_test {
                    continue;
                }
                if visited.insert((next_id.clone(), dir)) {
                    impacts.push(ImpactItem {
                        hop: dist + 1,
                        direction: dir.to_string(),
                        symbol: next_sym.qualified_name.clone(),
                        file: next_sym.file.clone(),
                        lang: next_sym.lang,
                        span: next_sym.span,
                        edge_kind: edge.kind,
                        confidence: edge.confidence,
                        cross_lang: edge.cross_lang || next_sym.lang != target.lang,
                        via_bridge: edge.via_bridge.clone(),
                        is_test: next_sym.is_test,
                    });
                    queue.push_back((next_id.clone(), dist + 1, dir));
                }
            }
        }
    }

    impacts.sort_by(|a, b| {
        a.hop
            .cmp(&b.hop)
            .then_with(|| a.direction.cmp(&b.direction))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.span.start_line.cmp(&b.span.start_line))
    });

    let mut by_language = BTreeMap::new();
    for item in &impacts {
        *by_language
            .entry(item.lang.as_str().to_string())
            .or_insert(0) += 1;
    }

    Ok(BlastRadiusReport {
        target,
        total_impacted: impacts.len(),
        by_language,
        impacts,
    })
}

pub(super) fn format_symbol_not_found(
    effective_query: &str,
    norm_file: &str,
    candidate_file_syms: &[&Symbol],
) -> String {
    if candidate_file_syms.is_empty() {
        return format!("symbol '{}' not found in '{}'", effective_query, norm_file);
    }
    let mut ordered: Vec<&Symbol> = candidate_file_syms.to_vec();
    ordered.sort_by_key(|s| (s.span.start_line, s.qualified_name.as_str()));
    let mut unique_names: Vec<&str> = Vec::new();
    for sym in ordered {
        let label = if sym.qualified_name.is_empty() {
            sym.name.as_str()
        } else {
            sym.qualified_name.as_str()
        };
        if !unique_names.contains(&label) {
            unique_names.push(label);
        }
    }
    const MAX_HINTS: usize = 10;
    if unique_names.len() <= MAX_HINTS {
        format!(
            "symbol '{}' not found in '{}' (defined symbols: {})",
            effective_query,
            norm_file,
            unique_names.join(", ")
        )
    } else {
        let remaining = unique_names.len() - MAX_HINTS;
        format!(
            "symbol '{}' not found in '{}' (defined symbols: {}, +{} more)",
            effective_query,
            norm_file,
            unique_names[..MAX_HINTS].join(", "),
            remaining
        )
    }
}

/// Fast-path blast-radius analysis operating directly on a cached `GraphSnapshot` without
/// hydrating a full `CodeGraph` (zero per-edge String allocations).
pub fn analyze_blast_snapshot(
    snap: &GraphSnapshot,
    file_path: &str,
    symbol_query: &str,
    opts: &BlastOptions,
) -> Result<BlastRadiusReport> {
    analyze_grouped_snapshot(snap, &[], file_path, symbol_query, opts)
}

pub(super) fn snapshot_file_symbols<'a>(
    snap: &'a GraphSnapshot,
    norm_file: &str,
) -> Result<Vec<(u32, &'a Symbol)>> {
    let (symbols, _) = file_candidates(
        norm_file,
        snap.symbols.iter().enumerate().map(|(i, s)| (i as u32, s)),
        |(_, s)| &s.file,
        std::iter::empty(),
    )?;
    Ok(symbols)
}

pub(super) fn analyze_grouped_snapshot(
    snap: &GraphSnapshot,
    field_groups: &[Vec<u32>],
    file_path: &str,
    symbol_query: &str,
    opts: &BlastOptions,
) -> Result<BlastRadiusReport> {
    let norm_file = file_path.trim_start_matches("./").replace('\\', "/");
    let is_md_query = norm_file.to_ascii_lowercase().ends_with(".md")
        || norm_file.to_ascii_lowercase().ends_with(".markdown");
    let effective_query = if is_md_query && symbol_query.trim().is_empty() {
        "<doc>"
    } else {
        symbol_query.trim()
    };
    let stripped_hash = effective_query.strip_prefix('#').unwrap_or(effective_query);
    let matches_name = exact_symbol_match(effective_query, is_md_query);

    let file_refs = snap.file_doc_refs.iter().filter_map(|r| {
        let path = snap.files.get(r.target_file_idx as usize)?;
        Some((
            r.from,
            FileAnchor {
                path,
                lang: r.target_lang,
                is_test: r.target_is_test,
                confidence: r.confidence,
            },
        ))
    });
    let (candidate_file_syms, file_anchor) = file_candidates(
        &norm_file,
        snap.symbols.iter().enumerate().map(|(i, s)| (i as u32, s)),
        |(_, s)| &s.file,
        file_refs.clone().map(|(_, anchor)| anchor),
    )?;
    let is_code_file_query =
        !is_md_query && (effective_query.is_empty() || effective_query == "<file>");

    let (target, target_idx_opt, mut seed_indices): (Symbol, Option<u32>, Vec<u32>) =
        if is_code_file_query {
            if candidate_file_syms.is_empty() {
                let Some(anchor) = file_anchor else {
                    bail!("no symbols found in '{}'", norm_file);
                };
                (build_empty_file_target(anchor), None, Vec::new())
            } else {
                let mut ordered = candidate_file_syms.clone();
                ordered.sort_by_key(|(_, s)| (s.span.start_line, s.id.as_str()));
                let sym_refs: Vec<&Symbol> = ordered.iter().map(|(_, s)| *s).collect();
                let target = build_file_target(&sym_refs);
                let seeds: Vec<u32> = ordered
                    .iter()
                    .filter(|(_, s)| is_file_seed_symbol(s, opts.include_tests))
                    .map(|(idx, _)| *idx)
                    .collect();
                (target, None, seeds)
            }
        } else {
            let mut matches: Vec<(u32, &Symbol)> = candidate_file_syms
                .iter()
                .copied()
                .filter(|(_, s)| matches_name(s))
                .collect();

            if matches.is_empty() && !is_md_query {
                matches = candidate_file_syms
                    .iter()
                    .copied()
                    .filter(|(_, s)| {
                        s.qualified_name.ends_with(effective_query)
                            || s.name.contains(stripped_hash)
                    })
                    .collect();
            }

            if matches.is_empty() {
                let sym_refs: Vec<&Symbol> = candidate_file_syms.iter().map(|(_, s)| *s).collect();
                bail!(
                    "{}",
                    format_symbol_not_found(effective_query, &norm_file, &sym_refs)
                );
            }
            matches.sort_by_key(|(_, s)| s.span.start_line);
            let (target_idx, target_ref) = matches[0];
            (target_ref.clone(), Some(target_idx), vec![target_idx])
        };

    let n_syms = snap.symbols.len();
    let need_callers = matches!(opts.direction, Direction::Callers | Direction::Both);
    let need_callees = matches!(opts.direction, Direction::Callees | Direction::Both);
    let mut groups_by_field = FxHashMap::<u32, Vec<u32>>::default();
    let mut incoming: Vec<Vec<usize>> = if need_callers {
        for (i, fields) in field_groups.iter().enumerate() {
            for &field in fields {
                groups_by_field
                    .entry(field)
                    .or_default()
                    .push((n_syms + i) as u32);
            }
        }
        vec![Vec::new(); n_syms + field_groups.len()]
    } else {
        Vec::new()
    };
    let mut outgoing: Vec<Vec<usize>> = if need_callees {
        vec![Vec::new(); n_syms]
    } else {
        Vec::new()
    };
    for (eidx, ce) in snap.edges.iter().enumerate() {
        if need_callers && (ce.to as usize) < incoming.len() {
            incoming[ce.to as usize].push(eidx);
        }
        if need_callees && (ce.from as usize) < n_syms {
            outgoing[ce.from as usize].push(eidx);
        }
    }

    const DIR_CALLER: u8 = 0;
    const DIR_CALLEE: u8 = 1;
    let mut visited: FxHashSet<(u32, u8)> = FxHashSet::default();

    if target.lang == Language::Markdown {
        match target.kind {
            SymbolKind::Document => {
                for (i, s) in snap.symbols.iter().enumerate() {
                    if s.file == target.file && s.kind == SymbolKind::Section {
                        seed_indices.push(i as u32);
                    }
                }
            }
            SymbolKind::Section => {
                for (i, s) in snap.symbols.iter().enumerate() {
                    if s.file == target.file
                        && s.kind == SymbolKind::Section
                        && Some(i as u32) != target_idx_opt
                        && s.span.start_line >= target.span.start_line
                        && s.span.end_line <= target.span.end_line
                    {
                        seed_indices.push(i as u32);
                    }
                }
            }
            _ => {}
        }
    }

    for &sid in &seed_indices {
        visited.insert((sid, DIR_CALLER));
        visited.insert((sid, DIR_CALLEE));
    }
    if is_code_file_query {
        for &(idx, _) in &candidate_file_syms {
            visited.insert((idx, DIR_CALLER));
            visited.insert((idx, DIR_CALLEE));
        }
    }

    let mut queue: VecDeque<(u32, usize, u8)> = VecDeque::new();
    if need_callers {
        for &sid in &seed_indices {
            queue.push_back((sid, 0, DIR_CALLER));
        }
    }
    if need_callees {
        for &sid in &seed_indices {
            queue.push_back((sid, 0, DIR_CALLEE));
        }
    }

    let mut impacts = Vec::new();
    let mut file_refs = FileRefs::new(file_refs, &target, opts);

    loop {
        let next_is_deeper = queue.front().is_none_or(|(_, dist, _)| *dist > 0);
        if !file_refs.callers.is_empty() && next_is_deeper {
            // Prefer direct symbol evidence, then add file owners at hop 1.
            // This also handles targets with no seed symbols.
            for (id, anchor) in file_refs.callers.drain(..) {
                if let Some(src_sym) = snap.symbols.get(id as usize)
                    && let Some(impact) = anchor.caller(src_sym, opts)
                    && visited.insert((id, DIR_CALLER))
                {
                    impacts.push(impact);
                    queue.push_back((id, 1, DIR_CALLER));
                }
            }
        }
        let Some((curr_idx, dist, dir)) = queue.pop_front() else {
            break;
        };
        if opts.depth > 0 && dist >= opts.depth {
            continue;
        }
        let curr_sym = &snap.symbols[curr_idx as usize];
        let mut expanded_ids: Vec<u32> = vec![curr_idx];
        if curr_sym.lang == Language::Markdown {
            if dir == DIR_CALLER && dist > 0 && curr_sym.kind == SymbolKind::Section {
                for (i, s) in snap.symbols.iter().enumerate() {
                    if s.file == curr_sym.file
                        && s.kind == SymbolKind::Document
                        && (i as u32) != curr_idx
                    {
                        expanded_ids.push(i as u32);
                    }
                }
            } else if dir == DIR_CALLEE && curr_sym.kind == SymbolKind::Document {
                for (i, s) in snap.symbols.iter().enumerate() {
                    if s.file == curr_sym.file
                        && s.kind == SymbolKind::Section
                        && (i as u32) != curr_idx
                    {
                        expanded_ids.push(i as u32);
                    }
                }
            }
        }

        let dir_str = if dir == DIR_CALLER {
            "caller"
        } else {
            "callee"
        };
        for &eid in &expanded_ids {
            if dir == DIR_CALLEE {
                file_refs.visit_callees(eid, curr_sym.lang, dist + 1, &mut impacts);
            }
            let mut merged = Vec::new();
            let edge_indices = if dir == DIR_CALLER {
                let direct = &incoming[eid as usize];
                if let Some(groups) = groups_by_field.get(&eid) {
                    for &group in groups {
                        if visited.insert((group, dir)) {
                            merged.extend_from_slice(&incoming[group as usize]);
                        }
                    }
                }
                if merged.is_empty() {
                    direct
                } else {
                    // A typed read and a fallback can reach the same field.
                    // Keep the first edge in source order in either direction.
                    merged.extend_from_slice(direct);
                    merged.sort_unstable();
                    &merged
                }
            } else {
                &outgoing[eid as usize]
            };
            for &eidx in edge_indices {
                let edge = &snap.edges[eidx];
                if !opts.cross_lang && edge.cross_lang {
                    continue;
                }
                if !opts.include_env && edge.kind == EdgeKind::EnvRef {
                    continue;
                }
                if edge.kind == EdgeKind::AssertionLink {
                    continue;
                }
                let targets = if dir == DIR_CALLER {
                    std::slice::from_ref(&edge.from)
                } else if let Some(group) = (edge.to as usize).checked_sub(n_syms) {
                    if !visited.insert((edge.to, dir)) {
                        continue;
                    }
                    let Some(fields) = field_groups.get(group) else {
                        continue;
                    };
                    fields.as_slice()
                } else {
                    std::slice::from_ref(&edge.to)
                };
                for &next_idx in targets {
                    let Some(next_sym) = snap.symbols.get(next_idx as usize) else {
                        continue;
                    };
                    if !opts.include_docs && next_sym.lang == Language::Markdown {
                        continue;
                    }
                    if !opts.include_tests && next_sym.is_test {
                        continue;
                    }
                    if visited.insert((next_idx, dir)) {
                        let via_bridge = edge
                            .via_bridge
                            .and_then(|bi| snap.bridges.get(bi as usize).cloned());
                        impacts.push(ImpactItem {
                            hop: dist + 1,
                            direction: dir_str.to_string(),
                            symbol: next_sym.qualified_name.clone(),
                            file: next_sym.file.clone(),
                            lang: next_sym.lang,
                            span: next_sym.span,
                            edge_kind: edge.kind,
                            confidence: edge.confidence,
                            cross_lang: edge.cross_lang || next_sym.lang != target.lang,
                            via_bridge,
                            is_test: next_sym.is_test,
                        });
                        queue.push_back((next_idx, dist + 1, dir));
                    }
                }
            }
        }
    }

    impacts.sort_by(|a, b| {
        a.hop
            .cmp(&b.hop)
            .then_with(|| a.direction.cmp(&b.direction))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.span.start_line.cmp(&b.span.start_line))
    });

    let mut by_language = BTreeMap::new();
    for item in &impacts {
        *by_language
            .entry(item.lang.as_str().to_string())
            .or_insert(0) += 1;
    }

    Ok(BlastRadiusReport {
        target,
        total_impacted: impacts.len(),
        by_language,
        impacts,
    })
}
