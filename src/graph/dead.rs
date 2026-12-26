use crate::cache::GraphSnapshot;
use crate::config::matches_path_scope;
use crate::graph::CodeGraph;
use crate::graph::bridges::is_virtual_kind;
use crate::lang::markdown::is_test_markdown_path;
use crate::model::{Confidence, EdgeKind, Language, Span, Symbol, SymbolKind, Visibility};
use globset::GlobSet;
use rustc_hash::FxHashMap;
use serde::Serialize;
use std::collections::{HashSet, VecDeque};

mod explain;
pub(super) use explain::explain_snapshot;
pub use explain::{DeadExplanation, Evidence, ExplanationStatus, ProofStep};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadScope {
    Prod,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeadKinds {
    Callables,
    Types,
    Docs,
    #[default]
    Code,
    All,
}

impl DeadKinds {
    pub fn matches(self, kind: SymbolKind) -> bool {
        let is_callable = matches!(
            kind,
            SymbolKind::Function | SymbolKind::Method | SymbolKind::Recipe | SymbolKind::Component
        );
        let is_type_or_val = matches!(
            kind,
            SymbolKind::Type
                | SymbolKind::Interface
                | SymbolKind::Struct
                | SymbolKind::Enum
                | SymbolKind::Trait
                | SymbolKind::Field
                | SymbolKind::Variant
                | SymbolKind::Const
                | SymbolKind::Var
        );
        let is_doc = matches!(kind, SymbolKind::Document);
        match self {
            DeadKinds::Callables => is_callable,
            DeadKinds::Types => is_type_or_val,
            DeadKinds::Docs => is_doc,
            DeadKinds::Code => is_callable || is_type_or_val,
            DeadKinds::All => is_callable || is_type_or_val || is_doc,
        }
    }

    pub fn includes_docs(self) -> bool {
        matches!(self, DeadKinds::Docs | DeadKinds::All)
    }
}

#[derive(Debug, Clone)]
pub struct DeadOptions {
    pub scope: DeadScope,
    pub langs: Option<HashSet<Language>>,
    pub allowlist: HashSet<String>,
    pub include_clusters: bool,
    pub path_filter: Option<GlobSet>,
    /// Optional set of exact repo-relative file paths (normalized with `/` separators) to restrict
    /// reported findings. Supports literal paths containing glob metacharacters like `[id]`.
    pub exact_paths: Option<HashSet<String>>,
    pub min_confidence: Confidence,
    pub kinds: DeadKinds,
}

impl Default for DeadOptions {
    fn default() -> Self {
        Self {
            scope: DeadScope::Prod,
            langs: None,
            allowlist: HashSet::new(),
            include_clusters: true,
            path_filter: None,
            exact_paths: None,
            min_confidence: Confidence::Heuristic,
            kinds: DeadKinds::Code,
        }
    }
}

impl DeadOptions {
    pub fn matches_path(&self, path: &str) -> bool {
        matches_path_scope(path, self.path_filter.as_ref(), self.exact_paths.as_ref())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeadSymbol {
    pub symbol: String,
    pub kind: SymbolKind,
    pub lang: Language,
    pub file: String,
    pub span: Span,
    pub reason: String,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeadReport {
    pub total_symbols: usize,
    pub total_dead: usize,
    pub unreferenced: usize,
    pub unreachable_clusters: usize,
    pub symbols: Vec<DeadSymbol>,
}

/// Build sibling groups for Go symbols defined across multiple build-constrained files
/// in the same package with the same `(package_or_module, qualified_name, kind, is_test)`.
/// Symbols from unconstrained files or unrelated packages are never grouped.
fn build_go_build_tag_siblings<'a, I>(
    syms: I,
    build_tagged_files: &rustc_hash::FxHashSet<&str>,
) -> FxHashMap<usize, Vec<usize>>
where
    I: IntoIterator<Item = &'a crate::model::Symbol>,
{
    if build_tagged_files.is_empty() {
        return FxHashMap::default();
    }
    type BuildTagKey<'k> = (&'k str, &'k str, SymbolKind, bool);
    let mut grouped: FxHashMap<BuildTagKey<'a>, Vec<(usize, &'a str)>> = FxHashMap::default();
    for (idx, sym) in syms.into_iter().enumerate() {
        if sym.lang == Language::Go
            && sym.name != "_"
            && build_tagged_files.contains(sym.file.as_str())
        {
            grouped
                .entry((
                    sym.package_or_module.as_str(),
                    sym.qualified_name.as_str(),
                    sym.kind,
                    sym.is_test,
                ))
                .or_default()
                .push((idx, sym.file.as_str()));
        }
    }
    let mut siblings: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for group in grouped.into_values() {
        if group.len() < 2 {
            continue;
        }
        let first_file = group[0].1;
        if !group.iter().any(|(_, f)| *f != first_file) {
            continue;
        }
        let idxs: Vec<usize> = group.iter().map(|(i, _)| *i).collect();
        for &idx in &idxs {
            let peers: Vec<usize> = idxs.iter().copied().filter(|&i| i != idx).collect();
            siblings.insert(idx, peers);
        }
    }
    siblings
}

fn root_reason(sym: &Symbol, opts: &DeadOptions) -> Option<&'static str> {
    if sym.is_test {
        return (opts.scope == DeadScope::All).then_some("test");
    }
    if sym.is_entrypoint {
        Some("entrypoint")
    } else if is_virtual_kind(sym.kind) {
        Some("virtual")
    } else if sym.is_generated && sym.lang != Language::Markdown {
        Some("generated")
    } else if !opts.allowlist.is_empty()
        && (opts.allowlist.contains(&sym.name)
            || opts.allowlist.contains(&sym.qualified_name)
            || opts.allowlist.contains(&sym.file)
            || opts
                .allowlist
                .contains(&format!("{}:{}", sym.file, sym.name)))
    {
        Some("allowlist")
    } else {
        None
    }
}

pub fn analyze_dead(graph: &CodeGraph, opts: &DeadOptions) -> DeadReport {
    let n = graph.symbols.len();
    let mut sym_list: Vec<&crate::model::Symbol> = Vec::with_capacity(n);
    let mut id_to_idx: FxHashMap<&str, usize> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    for sym in graph.symbols.values() {
        let idx = sym_list.len();
        id_to_idx.insert(sym.id.as_str(), idx);
        sym_list.push(sym);
    }

    // 1. Seed live roots
    let mut live: Vec<bool> = vec![false; n];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let has_allowlist = !opts.allowlist.is_empty();

    for (idx, sym) in sym_list.iter().enumerate() {
        if root_reason(sym, opts).is_some() {
            live[idx] = true;
            queue.push_back(idx);
        }
    }

    // Map Markdown file -> Document idx and Section indices for Document <-> Section liveness propagation
    let mut doc_idx_by_file: FxHashMap<&str, usize> = FxHashMap::default();
    let mut section_idxs_by_file: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    for (idx, sym) in sym_list.iter().enumerate() {
        if sym.lang == Language::Markdown {
            match sym.kind {
                SymbolKind::Document => {
                    doc_idx_by_file.insert(sym.file.as_str(), idx);
                }
                SymbolKind::Section => {
                    section_idxs_by_file
                        .entry(sym.file.as_str())
                        .or_default()
                        .push(idx);
                }
                _ => {}
            }
        }
    }

    let go_tagged_files: rustc_hash::FxHashSet<&str> = graph
        .go_build_tagged_files
        .iter()
        .map(String::as_str)
        .collect();
    let go_build_siblings = build_go_build_tag_siblings(sym_list.iter().copied(), &go_tagged_files);

    // Pre-resolve interface_impls to dense indices for zero-allocation RTA iterations
    let indexed_impls: Vec<(usize, usize, Vec<usize>)> = graph
        .interface_impls
        .iter()
        .filter_map(|imp| {
            let r_idx = *id_to_idx.get(imp.receiver_type_id.as_str())?;
            let i_idx = *id_to_idx.get(imp.interface_id.as_str())?;
            let m_idxs: Vec<usize> = imp
                .method_ids
                .iter()
                .filter_map(|mid| id_to_idx.get(mid.as_str()).copied())
                .collect();
            Some((r_idx, i_idx, m_idxs))
        })
        .collect();

    // 2. Mark-and-sweep reachability over outgoing edges (including cross-language bridges!)
    loop {
        while let Some(curr_idx) = queue.pop_front() {
            let curr_sym = sym_list[curr_idx];
            if opts.scope == DeadScope::Prod && curr_sym.is_test {
                continue;
            }
            // Propagate liveness between a Markdown Document and its Sections
            if curr_sym.lang == Language::Markdown {
                if curr_sym.kind == SymbolKind::Document {
                    if let Some(secs) = section_idxs_by_file.get(curr_sym.file.as_str()) {
                        for &s_idx in secs {
                            if !live[s_idx] {
                                live[s_idx] = true;
                                queue.push_back(s_idx);
                            }
                        }
                    }
                } else if curr_sym.kind == SymbolKind::Section
                    && let Some(&d_idx) = doc_idx_by_file.get(curr_sym.file.as_str())
                    && !live[d_idx]
                {
                    live[d_idx] = true;
                    queue.push_back(d_idx);
                }
            }
            if let Some(siblings) = go_build_siblings.get(&curr_idx) {
                for &sib_idx in siblings {
                    if !live[sib_idx] {
                        live[sib_idx] = true;
                        queue.push_back(sib_idx);
                    }
                }
            }
            if let Some(out_edges) = graph.outgoing.get(&curr_sym.id) {
                for &eidx in out_edges {
                    let edge = &graph.edges[eidx];
                    if matches!(edge.kind, EdgeKind::EnvRef | EdgeKind::InterfaceCall) {
                        continue;
                    }
                    // Non-Interference Invariant (ADR-0004 §3.B):
                    // Stale documentation must NEVER keep dead code alive.
                    if edge.kind == EdgeKind::DocRef
                        || (curr_sym.lang == Language::Markdown
                            && matches!(edge.kind, EdgeKind::WireRpc | EdgeKind::CliExec))
                    {
                        continue;
                    }
                    if let Some(&to_idx) = id_to_idx.get(edge.to.as_str())
                        && !live[to_idx]
                    {
                        live[to_idx] = true;
                        queue.push_back(to_idx);
                    }
                }
            }
        }
        let mut added = false;
        for (r_idx, i_idx, m_idxs) in &indexed_impls {
            if live[*r_idx] && live[*i_idx] {
                for &m_idx in m_idxs {
                    if !live[m_idx] {
                        live[m_idx] = true;
                        queue.push_back(m_idx);
                        added = true;
                    }
                }
            }
        }
        if !added {
            break;
        }
    }

    // A missed dynamic entrypoint also makes its private dependencies
    // uncertain. Keep this traversal separate from actual liveness.
    let uncertain = reachable_graph(graph, &sym_list, &id_to_idx, Some((&live, opts.scope)));

    // 3. Collect dead symbols matching the requested kind filter
    let mut dead_list = Vec::new();
    let mut unreferenced = 0usize;
    let mut unreachable_clusters = 0usize;

    for (idx, sym) in sym_list.iter().enumerate() {
        if live[idx] {
            continue;
        }
        let Ok(confidence) = eligible_finding(sym, opts, uncertain[idx]) else {
            continue;
        };

        // Count active incoming references (excluding self-edges, EnvRef, and Implements)
        let count_incoming = |target_id: &str, target_file: &str, is_doc: bool| -> usize {
            graph
                .incoming
                .get(target_id)
                .map(|edges| {
                    edges
                        .iter()
                        .filter(|&&eidx| {
                            let e = &graph.edges[eidx];
                            if e.from == target_id
                                || matches!(e.kind, EdgeKind::EnvRef | EdgeKind::InterfaceCall)
                                || e.kind == EdgeKind::Implements
                            {
                                return false;
                            }
                            if let Some(src) = graph.symbols.get(&e.from) {
                                if is_doc && src.file == target_file {
                                    return false;
                                }
                                if !is_doc
                                    && (e.kind == EdgeKind::DocRef
                                        || (src.lang == Language::Markdown
                                            && matches!(
                                                e.kind,
                                                EdgeKind::WireRpc | EdgeKind::CliExec
                                            )))
                                {
                                    return false;
                                }
                                if opts.scope == DeadScope::Prod && src.is_test {
                                    return false;
                                }
                                if opts.scope == DeadScope::Prod
                                    && is_doc
                                    && src.lang == Language::Markdown
                                    && is_test_markdown_path(&src.file)
                                    && id_to_idx
                                        .get(src.id.as_str())
                                        .is_some_and(|&s_idx| !live[s_idx])
                                {
                                    return false;
                                }
                            }
                            true
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let mut caller_count = count_incoming(&sym.id, &sym.file, sym.kind == SymbolKind::Document);
        if sym.kind == SymbolKind::Document
            && let Some(secs) = section_idxs_by_file.get(sym.file.as_str())
        {
            for &s_idx in secs {
                caller_count += count_incoming(&sym_list[s_idx].id, &sym.file, true);
            }
        }

        let Ok(reason) = dead_reason(caller_count, opts) else {
            continue;
        };
        if caller_count == 0 {
            unreferenced += 1;
        } else {
            unreachable_clusters += 1;
        }

        dead_list.push((
            dead_visibility_tier(sym.visibility),
            DeadSymbol {
                symbol: sym.qualified_name.clone(),
                kind: sym.kind,
                lang: sym.lang,
                file: sym.file.clone(),
                span: sym.span,
                reason: reason.to_string(),
                confidence,
            },
        ));
    }

    // 4. Markdown broken links/anchors and stale code references (ADR-0004 §3.B)
    if opts.kinds.includes_docs()
        && opts
            .langs
            .as_ref()
            .is_none_or(|ls| ls.contains(&Language::Markdown))
    {
        for link in &graph.unresolved_doc_links {
            if link.confidence < opts.min_confidence {
                continue;
            }
            if opts.scope == DeadScope::Prod
                && is_test_markdown_path(&link.file)
                && !doc_idx_by_file
                    .get(link.file.as_str())
                    .is_some_and(|&d_idx| sym_list[d_idx].is_entrypoint)
            {
                continue;
            }
            if !opts.matches_path(&link.file) {
                continue;
            }
            if has_allowlist
                && (opts.allowlist.contains(&link.file)
                    || opts.allowlist.contains(&link.target)
                    || opts
                        .allowlist
                        .contains(&format!("{}:{}", link.file, link.target)))
            {
                continue;
            }
            dead_list.push((
                0,
                DeadSymbol {
                    symbol: link.target.clone(),
                    kind: SymbolKind::Document,
                    lang: Language::Markdown,
                    file: link.file.clone(),
                    span: Span {
                        start_line: link.line,
                        end_line: link.line,
                    },
                    reason: link.reason.clone(),
                    confidence: link.confidence,
                },
            ));
        }

        // For stale_ref precision under --scope prod, compute code symbols reachable from
        // actual test entrypoints (so test-exercised APIs like cargo_bin are not flagged stale,
        // while APIs called only by unused #[cfg(test)] helpers remain flagged).
        let live_from_tests = if opts.scope == DeadScope::Prod {
            reachable_graph(graph, &sym_list, &id_to_idx, None)
        } else {
            Vec::new()
        };

        let mut seen_stale: HashSet<(String, String)> = HashSet::new();
        for edge in &graph.edges {
            if !matches!(edge.kind, EdgeKind::DocRef | EdgeKind::CliExec) {
                continue;
            }
            let Some(&src_idx) = id_to_idx.get(edge.from.as_str()) else {
                continue;
            };
            let src_sym = sym_list[src_idx];
            if src_sym.lang != Language::Markdown || !live[src_idx] {
                continue;
            }
            let Some(&dst_idx) = id_to_idx.get(edge.to.as_str()) else {
                continue;
            };
            let dst_sym = sym_list[dst_idx];
            if dst_sym.lang == Language::Markdown
                || live[dst_idx]
                || is_virtual_kind(dst_sym.kind)
                || dst_sym.is_entrypoint
                || dst_sym.is_generated
                || (opts.scope == DeadScope::Prod && dst_sym.is_test)
            {
                continue;
            }
            if opts.scope == DeadScope::Prod
                && live_from_tests.get(dst_idx).copied().unwrap_or(false)
            {
                continue;
            }
            let conf = edge.confidence.min(Confidence::Resolved);
            if conf < opts.min_confidence {
                continue;
            }
            if !opts.matches_path(&src_sym.file) {
                continue;
            }
            if has_allowlist
                && (opts.allowlist.contains(&src_sym.file)
                    || opts.allowlist.contains(&dst_sym.qualified_name))
            {
                continue;
            }
            if seen_stale.insert((src_sym.id.clone(), dst_sym.id.clone())) {
                dead_list.push((
                    0,
                    DeadSymbol {
                        symbol: format!("{} -> {}", src_sym.qualified_name, dst_sym.qualified_name),
                        kind: src_sym.kind,
                        lang: Language::Markdown,
                        file: src_sym.file.clone(),
                        span: Span {
                            start_line: edge.line,
                            end_line: edge.line,
                        },
                        reason: "stale_ref".to_string(),
                        confidence: conf,
                    },
                ));
            }
        }
    }

    let dead_list = sort_dead_symbols(dead_list);

    DeadReport {
        total_symbols: graph.symbols.len(),
        total_dead: dead_list.len(),
        unreferenced,
        unreachable_clusters,
        symbols: dead_list,
    }
}

/// Run dead-code RTA analysis directly on a compact cached `GraphSnapshot` using dense `u32`
/// indices without hydrating `HashMap<String, _>` or cloning per-edge symbol ID strings.
pub fn analyze_dead_snapshot(snap: &GraphSnapshot, opts: &DeadOptions) -> DeadReport {
    analyze_grouped_snapshot(snap, &[], opts)
}

enum Cause {
    Root(&'static str),
    Edge(usize),
    Markdown(usize),
    GoBuildSibling(usize),
    Implementation { receiver: usize, interface: usize },
}

fn follow_edges(
    snap: &GraphSnapshot,
    field_groups: &[Vec<u32>],
    edges: &[usize],
    live: &mut [bool],
    mut visit: impl FnMut(usize, usize),
) {
    let n = snap.symbols.len();
    for &edge_idx in edges {
        let to = snap.edges[edge_idx].to as usize;
        if live[to] {
            continue;
        }
        live[to] = true;
        if to < n {
            visit(to, edge_idx);
        } else {
            // A group is traversal-only. Fan out once and attribute
            // the original read directly to each newly reached field.
            for &field in &field_groups[to - n] {
                let idx = field as usize;
                if !live[idx] {
                    live[idx] = true;
                    visit(idx, edge_idx);
                }
            }
        }
    }
}

struct Reachability<'a> {
    uncertain: Vec<bool>,
    live: Vec<bool>,
    outgoing: Vec<Vec<usize>>,
    caller_counts: Vec<usize>,
    doc_idx_by_file: FxHashMap<&'a str, usize>,
}

// Explanations retain first discoveries. Ordinary dead reports need no trace.
fn mark_snapshot<'a>(
    snap: &'a GraphSnapshot,
    field_groups: &[Vec<u32>],
    opts: &DeadOptions,
    mut trace: Option<&mut Vec<(usize, Cause)>>,
) -> Reachability<'a> {
    let explain = trace.is_some();
    let mut record = |idx, cause| {
        if let Some(steps) = &mut trace {
            steps.push((idx, cause));
        }
    };
    let n = snap.symbols.len();
    let mut live: Vec<bool> = vec![false; n + field_groups.len()];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for (idx, sym) in snap.symbols.iter().enumerate() {
        if let Some(reason) = root_reason(sym, opts) {
            record(idx, Cause::Root(reason));
            live[idx] = true;
            queue.push_back(idx);
        }
    }

    let mut doc_idx_by_file: FxHashMap<&str, usize> = FxHashMap::default();
    let mut section_idxs_by_file: FxHashMap<&str, Vec<usize>> = FxHashMap::default();
    for (idx, sym) in snap.symbols.iter().enumerate() {
        if sym.lang == Language::Markdown {
            match sym.kind {
                SymbolKind::Document => {
                    doc_idx_by_file.insert(sym.file.as_str(), idx);
                }
                SymbolKind::Section => {
                    section_idxs_by_file
                        .entry(sym.file.as_str())
                        .or_default()
                        .push(idx);
                }
                _ => {}
            }
        }
    }

    let go_tagged_files: rustc_hash::FxHashSet<&str> = snap
        .go_build_tagged_files
        .iter()
        .map(String::as_str)
        .collect();
    let go_build_siblings = build_go_build_tag_siblings(snap.symbols.iter(), &go_tagged_files);

    // Store edge indices so a proof can name the original reference site.
    let mut outgoing: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut caller_counts: Vec<usize> = vec![0; live.len()];
    for (edge_idx, ce) in snap.edges.iter().enumerate() {
        let from = ce.from as usize;
        let to = ce.to as usize;
        if from >= n || to >= live.len() {
            continue;
        }
        let from_is_md = snap.symbols[from].lang == Language::Markdown;
        let skip_for_liveness = matches!(ce.kind, EdgeKind::EnvRef | EdgeKind::InterfaceCall)
            || ce.kind == EdgeKind::DocRef
            || (from_is_md && matches!(ce.kind, EdgeKind::WireRpc | EdgeKind::CliExec));
        if !skip_for_liveness {
            outgoing[from].push(edge_idx);
        }
    }

    // Symbols are ordered by ID. Stabilize discovery when several edges or
    // interface implementations can account for the same live symbol.
    let mut impl_order = Vec::new();
    if explain {
        for edges in &mut outgoing {
            edges.sort_unstable_by_key(|&i| {
                let edge = &snap.edges[i];
                (edge.line, edge.to, edge.kind as u8)
            });
        }
        impl_order.extend(snap.interface_impls.iter());
        impl_order.sort_unstable_by_key(|imp| (imp.receiver_type_idx, imp.interface_idx));
    }

    loop {
        while let Some(curr_idx) = queue.pop_front() {
            let curr_sym = &snap.symbols[curr_idx];
            if opts.scope == DeadScope::Prod && curr_sym.is_test {
                continue;
            }
            if curr_sym.lang == Language::Markdown {
                if curr_sym.kind == SymbolKind::Document {
                    if let Some(secs) = section_idxs_by_file.get(curr_sym.file.as_str()) {
                        for &s_idx in secs {
                            if !live[s_idx] {
                                record(s_idx, Cause::Markdown(curr_idx));
                                live[s_idx] = true;
                                queue.push_back(s_idx);
                            }
                        }
                    }
                } else if curr_sym.kind == SymbolKind::Section
                    && let Some(&d_idx) = doc_idx_by_file.get(curr_sym.file.as_str())
                    && !live[d_idx]
                {
                    record(d_idx, Cause::Markdown(curr_idx));
                    live[d_idx] = true;
                    queue.push_back(d_idx);
                }
            }
            if let Some(siblings) = go_build_siblings.get(&curr_idx) {
                for &sib_idx in siblings {
                    if !live[sib_idx] {
                        record(sib_idx, Cause::GoBuildSibling(curr_idx));
                        live[sib_idx] = true;
                        queue.push_back(sib_idx);
                    }
                }
            }
            follow_edges(
                snap,
                field_groups,
                &outgoing[curr_idx],
                &mut live,
                |idx, edge| {
                    record(idx, Cause::Edge(edge));
                    queue.push_back(idx);
                },
            );
        }
        let mut added = false;
        for (i, original) in snap.interface_impls.iter().enumerate() {
            let imp = if explain { impl_order[i] } else { original };
            let r_idx = imp.receiver_type_idx as usize;
            let i_idx = imp.interface_idx as usize;
            if r_idx < n && i_idx < n && live[r_idx] && live[i_idx] {
                for &m_u32 in &imp.method_indices {
                    let m_idx = m_u32 as usize;
                    if m_idx < n && !live[m_idx] {
                        record(
                            m_idx,
                            Cause::Implementation {
                                receiver: r_idx,
                                interface: i_idx,
                            },
                        );
                        live[m_idx] = true;
                        queue.push_back(m_idx);
                        added = true;
                    }
                }
            }
        }
        if !added {
            break;
        }
        if explain {
            queue.make_contiguous().sort_unstable();
        }
    }

    for ce in &snap.edges {
        let from = ce.from as usize;
        let to = ce.to as usize;
        if from >= n || to >= live.len() || from == to {
            continue;
        }
        let from_is_md = snap.symbols[from].lang == Language::Markdown;
        let to_is_md = to < n && snap.symbols[to].lang == Language::Markdown;
        let skip_for_liveness = matches!(ce.kind, EdgeKind::EnvRef | EdgeKind::InterfaceCall)
            || ce.kind == EdgeKind::DocRef
            || (from_is_md && matches!(ce.kind, EdgeKind::WireRpc | EdgeKind::CliExec));
        if ce.kind == EdgeKind::EnvRef
            || ce.kind == EdgeKind::Implements
            || skip_for_liveness
            || (to_is_md && snap.symbols[from].file == snap.symbols[to].file)
            || (opts.scope == DeadScope::Prod && snap.symbols[from].is_test)
            || (opts.scope == DeadScope::Prod
                && to_is_md
                && from_is_md
                && is_test_markdown_path(&snap.symbols[from].file)
                && !live[from])
        {
            continue;
        }
        caller_counts[to] += 1;
        if to_is_md
            && snap.symbols[to].kind == SymbolKind::Section
            && let Some(&d_idx) = doc_idx_by_file.get(snap.symbols[to].file.as_str())
        {
            caller_counts[d_idx] += 1;
        }
    }

    for (i, fields) in field_groups.iter().enumerate() {
        if caller_counts[n + i] != 0 {
            for &field in fields {
                // Only presence matters when distinguishing clusters.
                caller_counts[field as usize] += 1;
            }
        }
    }

    let uncertain = reachable_snapshot(snap, &outgoing, field_groups, Some((&live, opts.scope)));
    Reachability {
        uncertain,
        live,
        outgoing,
        caller_counts,
        doc_idx_by_file,
    }
}

// Report eligibility is distinct from reachability. Explain the same
// exclusions that suppress a finding in the ordinary dead report.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeadExclusion {
    TestScope,
    InternalOrGenerated,
    RustMacro,
    Kind,
    Language,
    Path,
    TestPath,
    MinConfidence,
    NoClusters,
}

fn eligible_finding(
    sym: &Symbol,
    opts: &DeadOptions,
    uncertain: bool,
) -> Result<Confidence, DeadExclusion> {
    if opts.scope == DeadScope::Prod && sym.is_test {
        return Err(DeadExclusion::TestScope);
    }
    if is_virtual_kind(sym.kind) || sym.is_entrypoint || sym.is_generated || sym.name == "_" {
        return Err(DeadExclusion::InternalOrGenerated);
    }
    // Internal macro_rules! symbols are stored as constants ending in '!'.
    if sym.lang == Language::Rust && sym.name.ends_with('!') {
        return Err(DeadExclusion::RustMacro);
    }
    if !opts.kinds.matches(sym.kind) {
        return Err(DeadExclusion::Kind);
    }
    if opts
        .langs
        .as_ref()
        .is_some_and(|langs| !langs.contains(&sym.lang))
    {
        return Err(DeadExclusion::Language);
    }
    if !opts.matches_path(&sym.file) {
        return Err(DeadExclusion::Path);
    }
    // Suppress fixture orphans without making test directories live roots.
    if opts.scope == DeadScope::Prod
        && sym.lang == Language::Markdown
        && sym.kind == SymbolKind::Document
        && is_test_markdown_path(&sym.file)
    {
        return Err(DeadExclusion::TestPath);
    }
    let confidence = if uncertain {
        Confidence::Heuristic
    } else {
        Confidence::Resolved
    };
    if confidence < opts.min_confidence {
        return Err(DeadExclusion::MinConfidence);
    }
    Ok(confidence)
}

fn dead_reason(callers: usize, opts: &DeadOptions) -> Result<&'static str, DeadExclusion> {
    if callers == 0 {
        Ok("unreferenced")
    } else if opts.include_clusters {
        Ok("unreachable_cluster")
    } else {
        Err(DeadExclusion::NoClusters)
    }
}

pub(super) fn analyze_grouped_snapshot(
    snap: &GraphSnapshot,
    field_groups: &[Vec<u32>],
    opts: &DeadOptions,
) -> DeadReport {
    let n = snap.symbols.len();
    let has_allowlist = !opts.allowlist.is_empty();
    let Reachability {
        uncertain,
        live,
        outgoing,
        caller_counts,
        doc_idx_by_file,
    } = mark_snapshot(snap, field_groups, opts, None);
    let mut dead_list = Vec::new();
    let mut unreferenced = 0usize;
    let mut unreachable_clusters = 0usize;

    for (idx, sym) in snap.symbols.iter().enumerate() {
        if live[idx] {
            continue;
        }
        let Ok(confidence) = eligible_finding(sym, opts, uncertain[idx]) else {
            continue;
        };
        let Ok(reason) = dead_reason(caller_counts[idx], opts) else {
            continue;
        };
        if caller_counts[idx] == 0 {
            unreferenced += 1;
        } else {
            unreachable_clusters += 1;
        }

        dead_list.push((
            dead_visibility_tier(sym.visibility),
            DeadSymbol {
                symbol: sym.qualified_name.clone(),
                kind: sym.kind,
                lang: sym.lang,
                file: sym.file.clone(),
                span: sym.span,
                reason: reason.to_string(),
                confidence,
            },
        ));
    }

    if opts.kinds.includes_docs()
        && opts
            .langs
            .as_ref()
            .is_none_or(|ls| ls.contains(&Language::Markdown))
    {
        for link in &snap.unresolved_doc_links {
            if link.confidence < opts.min_confidence {
                continue;
            }
            if opts.scope == DeadScope::Prod
                && is_test_markdown_path(&link.file)
                && !doc_idx_by_file
                    .get(link.file.as_str())
                    .is_some_and(|&d_idx| snap.symbols[d_idx].is_entrypoint)
            {
                continue;
            }
            if !opts.matches_path(&link.file) {
                continue;
            }
            if has_allowlist
                && (opts.allowlist.contains(&link.file)
                    || opts.allowlist.contains(&link.target)
                    || opts
                        .allowlist
                        .contains(&format!("{}:{}", link.file, link.target)))
            {
                continue;
            }
            dead_list.push((
                0,
                DeadSymbol {
                    symbol: link.target.clone(),
                    kind: SymbolKind::Document,
                    lang: Language::Markdown,
                    file: link.file.clone(),
                    span: Span {
                        start_line: link.line,
                        end_line: link.line,
                    },
                    reason: link.reason.clone(),
                    confidence: link.confidence,
                },
            ));
        }

        let live_from_tests = if opts.scope == DeadScope::Prod {
            reachable_snapshot(snap, &outgoing, field_groups, None)
        } else {
            Vec::new()
        };

        let mut seen_stale: HashSet<(usize, usize)> = HashSet::new();
        for ce in &snap.edges {
            if !matches!(ce.kind, EdgeKind::DocRef | EdgeKind::CliExec) {
                continue;
            }
            let src_idx = ce.from as usize;
            let dst_idx = ce.to as usize;
            if src_idx >= n || dst_idx >= n {
                continue;
            }
            let src_sym = &snap.symbols[src_idx];
            if src_sym.lang != Language::Markdown || !live[src_idx] {
                continue;
            }
            let dst_sym = &snap.symbols[dst_idx];
            if dst_sym.lang == Language::Markdown
                || live[dst_idx]
                || is_virtual_kind(dst_sym.kind)
                || dst_sym.is_entrypoint
                || dst_sym.is_generated
                || (opts.scope == DeadScope::Prod && dst_sym.is_test)
                || (opts.scope == DeadScope::Prod
                    && live_from_tests.get(dst_idx).copied().unwrap_or(false))
            {
                continue;
            }
            let conf = ce.confidence.min(Confidence::Resolved);
            if conf < opts.min_confidence {
                continue;
            }
            if !opts.matches_path(&src_sym.file) {
                continue;
            }
            if has_allowlist
                && (opts.allowlist.contains(&src_sym.file)
                    || opts.allowlist.contains(&dst_sym.qualified_name))
            {
                continue;
            }
            if seen_stale.insert((src_idx, dst_idx)) {
                dead_list.push((
                    0,
                    DeadSymbol {
                        symbol: format!("{} -> {}", src_sym.qualified_name, dst_sym.qualified_name),
                        kind: src_sym.kind,
                        lang: Language::Markdown,
                        file: src_sym.file.clone(),
                        span: Span {
                            start_line: ce.line as usize,
                            end_line: ce.line as usize,
                        },
                        reason: "stale_ref".to_string(),
                        confidence: conf,
                    },
                ));
            }
        }
    }

    let dead_list = sort_dead_symbols(dead_list);

    DeadReport {
        total_symbols: n,
        total_dead: dead_list.len(),
        unreferenced,
        unreachable_clusters,
        symbols: dead_list,
    }
}

fn is_known_test_entrypoint(sym: &crate::model::Symbol) -> bool {
    if !sym.is_test || sym.lang == Language::Markdown {
        return false;
    }
    if sym.is_entrypoint {
        return true;
    }
    match sym.lang {
        Language::Rust => false,
        Language::Go => {
            sym.kind == SymbolKind::Function
                && (sym.name.starts_with("Test")
                    || sym.name.starts_with("Benchmark")
                    || sym.name.starts_with("Fuzz")
                    || sym.name.starts_with("Example"))
        }
        _ => true,
    }
}

// Reuse code-only traversal for test roots and confidence. In confidence
// mode live nodes and out-of-scope tests act as barriers, not new roots.
fn traversal_seeds<'a>(
    symbols: impl Iterator<Item = &'a Symbol>,
    size: usize,
    dead: Option<(&[bool], DeadScope)>,
) -> (Vec<bool>, VecDeque<usize>) {
    let mut seen = vec![false; size];
    let mut queue = VecDeque::new();
    for (idx, sym) in symbols.enumerate() {
        let root = if let Some((live, scope)) = dead {
            if live[idx] || (scope == DeadScope::Prod && sym.is_test) {
                seen[idx] = true;
                continue;
            }
            sym.is_dynamic_candidate
        } else {
            is_known_test_entrypoint(sym)
        };
        if root {
            seen[idx] = true;
            queue.push_back(idx);
        }
    }
    (seen, queue)
}

fn reachable_graph(
    graph: &CodeGraph,
    sym_list: &[&Symbol],
    id_to_idx: &FxHashMap<&str, usize>,
    dead: Option<(&[bool], DeadScope)>,
) -> Vec<bool> {
    let (mut seen, mut queue) = traversal_seeds(sym_list.iter().copied(), sym_list.len(), dead);
    while let Some(curr_idx) = queue.pop_front() {
        let curr_sym = sym_list[curr_idx];
        if curr_sym.lang == Language::Markdown {
            continue;
        }
        if let Some(out_edges) = graph.outgoing.get(&curr_sym.id) {
            for &eidx in out_edges {
                let edge = &graph.edges[eidx];
                if matches!(
                    edge.kind,
                    EdgeKind::EnvRef | EdgeKind::DocRef | EdgeKind::InterfaceCall
                ) {
                    continue;
                }
                if let Some(&to_idx) = id_to_idx.get(edge.to.as_str())
                    && !seen[to_idx]
                {
                    seen[to_idx] = true;
                    queue.push_back(to_idx);
                }
            }
        }
    }
    seen
}

fn reachable_snapshot(
    snap: &GraphSnapshot,
    outgoing: &[Vec<usize>],
    field_groups: &[Vec<u32>],
    dead: Option<(&[bool], DeadScope)>,
) -> Vec<bool> {
    let (mut seen, mut queue) = traversal_seeds(
        snap.symbols.iter(),
        outgoing.len() + field_groups.len(),
        dead,
    );
    while let Some(curr_idx) = queue.pop_front() {
        if snap
            .symbols
            .get(curr_idx)
            .is_some_and(|s| s.lang == Language::Markdown)
        {
            continue;
        }
        follow_edges(
            snap,
            field_groups,
            &outgoing[curr_idx],
            &mut seen,
            |idx, _| queue.push_back(idx),
        );
    }
    seen
}

fn dead_reason_rank(reason: &str) -> u8 {
    match reason {
        "broken_link" => 0,
        "broken_anchor" => 1,
        "stale_ref" => 2,
        "unreferenced" => 3,
        "unreachable_cluster" => 4,
        _ => 5,
    }
}

fn dead_visibility_tier(vis: Visibility) -> u8 {
    match vis {
        Visibility::Private | Visibility::Internal => 0,
        Visibility::Public => 1,
    }
}

/// Sorts dead symbols so crate-local items (Private/Internal) rank ahead of Public library
/// exports, then by confidence descending, reason rank, file, start_line, and symbol.
fn sort_dead_symbols(mut dead_list: Vec<(u8, DeadSymbol)>) -> Vec<DeadSymbol> {
    dead_list.sort_by(|(vis_a, a), (vis_b, b)| {
        vis_a
            .cmp(vis_b)
            .then_with(|| b.confidence.cmp(&a.confidence))
            .then_with(|| dead_reason_rank(&a.reason).cmp(&dead_reason_rank(&b.reason)))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.span.start_line.cmp(&b.span.start_line))
            .then_with(|| a.symbol.cmp(&b.symbol))
    });
    dead_list.into_iter().map(|(_, s)| s).collect()
}
