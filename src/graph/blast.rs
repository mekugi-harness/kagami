use crate::graph::CodeGraph;
use crate::lang::markdown::github_slug;
use crate::model::{Confidence, EdgeKind, Language, Span, Symbol, SymbolKind};
use anyhow::{Result, bail};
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
    let slug_query = if is_md_query && effective_query != "<doc>" {
        Some(github_slug(stripped_hash))
    } else {
        None
    };

    // Resolve exact file path matches before considering suffix matches; report ambiguity if
    // suffix-only queries match multiple distinct files.
    let exact_file_syms: Vec<&Symbol> = graph
        .symbols
        .values()
        .filter(|s| s.file == norm_file)
        .collect();
    let candidate_file_syms: Vec<&Symbol> = if !exact_file_syms.is_empty() {
        exact_file_syms
    } else {
        let suffix = format!("/{}", norm_file);
        let suffix_syms: Vec<&Symbol> = graph
            .symbols
            .values()
            .filter(|s| s.file.ends_with(&suffix))
            .collect();
        let mut distinct_files: Vec<&str> = suffix_syms
            .iter()
            .map(|s| s.file.as_str())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        distinct_files.sort_unstable();
        if distinct_files.len() > 1 {
            bail!(
                "ambiguous file path '{}'; matches multiple files: {}",
                norm_file,
                distinct_files.join(", ")
            );
        }
        suffix_syms
    };

    let mut matches: Vec<&Symbol> = candidate_file_syms
        .iter()
        .copied()
        .filter(|s| {
            s.name == effective_query
                || s.qualified_name == effective_query
                || (is_md_query && s.name == stripped_hash)
                || slug_query
                    .as_deref()
                    .is_some_and(|sq| !sq.is_empty() && s.name == sq)
        })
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
        bail!("symbol '{}' not found in '{}'", effective_query, norm_file);
    }
    matches.sort_by_key(|s| s.span.start_line);
    let target = matches[0].clone();

    let mut visited: HashSet<(String, &'static str)> = HashSet::new();
    let mut seed_ids: Vec<String> = vec![target.id.clone()];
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

    while let Some((curr_id, dist, dir)) = queue.pop_front() {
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

        // When traversing callees from a Markdown node, also surface file-level FileDocRefs
        if dir == "callee"
            && opts.cross_lang
            && let Some(curr_sym) = graph.symbols.get(&curr_id)
            && curr_sym.lang == Language::Markdown
        {
            for fdr in &graph.file_doc_refs {
                if !expanded_ids.iter().any(|eid| eid == &fdr.from_symbol_id) {
                    continue;
                }
                let anchor_key = format!("FileRef:{}", fdr.target_file);
                if visited.insert((anchor_key.clone(), "callee")) {
                    impacts.push(ImpactItem {
                        hop: dist + 1,
                        direction: "callee".to_string(),
                        symbol: fdr.target_file.clone(),
                        file: fdr.target_file.clone(),
                        lang: fdr.target_lang,
                        span: Span {
                            start_line: 1,
                            end_line: 1,
                        },
                        edge_kind: EdgeKind::DocRef,
                        confidence: fdr.confidence,
                        cross_lang: true,
                        via_bridge: Some(anchor_key),
                        is_test: false,
                    });
                }
            }
        }
        for eid in &expanded_ids {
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

        // File Anchor Rule (ADR-0004 §2): after expanding direct hop-1 incoming edges on a code
        // target, surface file-level DocRefs targeting its file at hop 1 with
        // via_bridge = Some("FileRef:<path>") without shadowing direct symbol DocRefs or fanning
        // out to sibling symbols.
        if dist == 0
            && dir == "caller"
            && target.lang != Language::Markdown
            && opts.include_docs
            && opts.cross_lang
        {
            for fdr in &graph.file_doc_refs {
                if fdr.target_file != target.file {
                    continue;
                }
                let Some(src_sym) = graph.symbols.get(&fdr.from_symbol_id) else {
                    continue;
                };
                if !opts.include_tests && src_sym.is_test {
                    continue;
                }
                if visited.insert((src_sym.id.clone(), "caller")) {
                    impacts.push(ImpactItem {
                        hop: 1,
                        direction: "caller".to_string(),
                        symbol: src_sym.qualified_name.clone(),
                        file: src_sym.file.clone(),
                        lang: src_sym.lang,
                        span: src_sym.span,
                        edge_kind: EdgeKind::DocRef,
                        confidence: fdr.confidence,
                        cross_lang: true,
                        via_bridge: Some(format!("FileRef:{}", target.file)),
                        is_test: src_sym.is_test,
                    });
                    queue.push_back((src_sym.id.clone(), 1, "caller"));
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
