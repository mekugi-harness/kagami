use crate::graph::bridges::is_virtual_kind;
use crate::model::{
    Confidence, Edge, EdgeKind, FileDocRef, FileExtract, Language, RawDocRef, Symbol, SymbolKind,
    UnresolvedDocLink,
};
use globset::{GlobBuilder, GlobSet};
use rustc_hash::FxHashSet;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const ROOT_DOC_NAMES: &[&str] = &[
    "readme.md",
    "contributing.md",
    "changelog.md",
    "security.md",
    "code_of_conduct.md",
    "license.md",
    "agents.md",
    "claude.md",
];

#[derive(Clone, Copy)]
pub(crate) enum PathExistence<'a> {
    None,
    Fs(&'a Path),
    Virtual {
        paths: &'a HashSet<String>,
        files: &'a HashSet<String>,
        text_files: &'a HashMap<String, String>,
    },
}

impl<'a> PathExistence<'a> {
    fn from_root(root: Option<&'a Path>) -> Self {
        match root {
            Some(r) => Self::Fs(r),
            None => Self::None,
        }
    }

    fn check_and_watch(
        self,
        rel_path: &str,
        watched: &mut Vec<(String, bool)>,
        seen_watched: &mut HashSet<String>,
    ) -> bool {
        match self {
            Self::None => false,
            Self::Fs(r) => {
                let ex = r.join(rel_path).exists();
                if seen_watched.insert(rel_path.to_string()) {
                    watched.push((rel_path.to_string(), ex));
                }
                ex
            }
            Self::Virtual { paths, .. } => {
                let trimmed = rel_path.trim_end_matches('/');
                trimmed.is_empty() || paths.contains(trimmed)
            }
        }
    }

    fn is_file_and_watch(
        self,
        rel_path: &str,
        watched: &mut Vec<(String, bool)>,
        seen_watched: &mut HashSet<String>,
    ) -> bool {
        match self {
            Self::None => false,
            Self::Fs(r) => {
                let ex = r.join(rel_path).is_file();
                if seen_watched.insert(rel_path.to_string()) {
                    watched.push((rel_path.to_string(), ex));
                }
                ex
            }
            Self::Virtual {
                files, text_files, ..
            } => {
                let trimmed = rel_path.trim_end_matches('/');
                text_files.contains_key(trimmed) || files.contains(trimmed)
            }
        }
    }

    pub(crate) fn read_file_and_watch(
        self,
        rel_path: &str,
        watched: &mut Vec<(String, bool)>,
        seen_watched: &mut HashSet<String>,
    ) -> Option<String> {
        match self {
            Self::None => None,
            Self::Fs(r) => {
                let full = r.join(rel_path);
                let exists = full.is_file();
                if seen_watched.insert(rel_path.to_string()) {
                    watched.push((rel_path.to_string(), exists));
                }
                if exists {
                    std::fs::read_to_string(&full).ok()
                } else {
                    None
                }
            }
            Self::Virtual { text_files, .. } => {
                let trimmed = rel_path.trim_end_matches('/');
                text_files.get(trimmed).cloned()
            }
        }
    }

    fn has_backend(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Mark live Markdown document roots (is_entrypoint = true) according to ADR-0004 §3.B,
/// returning any package-marker paths checked on disk so cache validation can track them.
pub fn mark_markdown_roots(
    root: Option<&Path>,
    symbols: &mut HashMap<String, Symbol>,
    extra_roots: Option<&GlobSet>,
) -> Vec<(String, bool)> {
    mark_markdown_roots_with_paths(PathExistence::from_root(root), symbols, extra_roots)
}

pub(crate) fn mark_markdown_roots_with_paths(
    path_check: PathExistence<'_>,
    symbols: &mut HashMap<String, Symbol>,
    extra_roots: Option<&GlobSet>,
) -> Vec<(String, bool)> {
    let mut watched: Vec<(String, bool)> = Vec::new();
    let mut seen_watched: HashSet<String> = HashSet::new();
    for sym in symbols.values_mut() {
        if sym.lang != Language::Markdown || sym.kind != SymbolKind::Document {
            continue;
        }
        if is_markdown_root(
            &sym.file,
            path_check,
            extra_roots,
            &mut watched,
            &mut seen_watched,
        ) {
            sym.is_entrypoint = true;
        }
    }
    watched
}

fn is_markdown_root(
    rel_path: &str,
    path_check: PathExistence<'_>,
    extra_roots: Option<&GlobSet>,
    watched: &mut Vec<(String, bool)>,
    seen_watched: &mut HashSet<String>,
) -> bool {
    if let Some(gs) = extra_roots
        && gs.is_match(rel_path)
    {
        return true;
    }
    let lower = rel_path.to_ascii_lowercase();
    // 1. Repository root files
    if !rel_path.contains('/') && ROOT_DOC_NAMES.contains(&lower.as_str()) {
        return true;
    }
    // 2. .github/**/*.md
    if lower.starts_with(".github/") && (lower.ends_with(".md") || lower.ends_with(".markdown")) {
        return true;
    }
    // 3. **/SKILL.md, **/AGENTS.md, **/CLAUDE.md (agent instruction files loaded by directory proximity)
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if file_name.eq_ignore_ascii_case("SKILL.md")
        || file_name.eq_ignore_ascii_case("AGENTS.md")
        || file_name.eq_ignore_ascii_case("CLAUDE.md")
    {
        return true;
    }
    // 4. docs/README.md, docs/index.md
    if matches!(lower.as_str(), "docs/readme.md" | "docs/index.md") {
        return true;
    }
    // 5. Package-root README.md (alongside Cargo.toml, go.mod, package.json, pyproject.toml, or setup.py)
    if file_name.eq_ignore_ascii_case("README.md")
        && let Some((dir, _)) = rel_path.rsplit_once('/')
        && path_check.has_backend()
    {
        let mut found = false;
        for marker in [
            "Cargo.toml",
            "go.mod",
            "package.json",
            "pyproject.toml",
            "setup.py",
        ] {
            let rel_marker = format!("{}/{}", dir, marker);
            if path_check.check_and_watch(&rel_marker, watched, seen_watched) {
                found = true;
            }
        }
        if found {
            return true;
        }
    }
    false
}

pub struct MarkdownResolutionResult {
    pub unresolved_doc_links: Vec<UnresolvedDocLink>,
    pub file_doc_refs: Vec<FileDocRef>,
    pub watched_paths: Vec<(String, bool)>,
}

/// Resolve Markdown links, code imports of Markdown, and Rust file anchors.
#[allow(clippy::too_many_arguments)]
pub fn resolve_markdown_graph(
    root: Option<&Path>,
    extracts: &[FileExtract],
    known_files: &HashSet<&str>,
    symbols: &HashMap<String, Symbol>,
    by_file_name: &HashMap<(&str, &str), String>,
    by_lang_name: &HashMap<(Language, &str), Vec<String>>,
    by_lang_qname: &HashMap<(Language, &str), Vec<String>>,
    rust_crate_src_dirs: &HashMap<String, (String, String)>,
    edges: &mut Vec<Edge>,
    seen: &mut FxHashSet<(String, String, EdgeKind)>,
) -> MarkdownResolutionResult {
    let mut dedup = crate::graph::EdgeDedup::new(symbols, seen.len());
    for (from, to, kind) in seen.iter() {
        dedup.insert_str(from, to, *kind);
    }
    let start_len = edges.len();
    let res = resolve_markdown_graph_with_paths(
        PathExistence::from_root(root),
        extracts,
        known_files,
        symbols,
        by_file_name,
        by_lang_name,
        by_lang_qname,
        rust_crate_src_dirs,
        edges,
        &mut dedup,
    );
    for e in &edges[start_len..] {
        seen.insert((e.from.clone(), e.to.clone(), e.kind));
    }
    res
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_markdown_graph_with_paths(
    path_check: PathExistence<'_>,
    extracts: &[FileExtract],
    known_files: &HashSet<&str>,
    symbols: &HashMap<String, Symbol>,
    by_file_name: &HashMap<(&str, &str), String>,
    by_lang_name: &HashMap<(Language, &str), Vec<String>>,
    by_lang_qname: &HashMap<(Language, &str), Vec<String>>,
    rust_crate_src_dirs: &HashMap<String, (String, String)>,
    edges: &mut Vec<Edge>,
    seen: &mut crate::graph::EdgeDedup<'_>,
) -> MarkdownResolutionResult {
    let mut doc_by_file: HashMap<&str, &str> = HashMap::new();
    let mut section_by_file_slug: HashMap<(&str, String), &str> = HashMap::new();
    let mut file_by_path = HashMap::with_capacity(extracts.len());
    let mut symbols_by_file: HashMap<&str, Vec<&Symbol>> = HashMap::new();
    let mut basename_to_files: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut global_code_by_name: HashMap<&str, Vec<&Symbol>> = HashMap::new();
    let mut global_code_by_qname: HashMap<&str, Vec<&Symbol>> = HashMap::new();

    for ext in extracts {
        file_by_path.insert(ext.file.as_str(), ext);
        let base = ext.file.rsplit('/').next().unwrap_or(ext.file.as_str());
        basename_to_files
            .entry(base)
            .or_default()
            .push(ext.file.as_str());
    }

    for sym in symbols.values() {
        if sym.lang == Language::Markdown {
            match sym.kind {
                SymbolKind::Document => {
                    doc_by_file.insert(sym.file.as_str(), sym.id.as_str());
                }
                SymbolKind::Section => {
                    section_by_file_slug.insert(
                        (sym.file.as_str(), sym.name.to_ascii_lowercase()),
                        sym.id.as_str(),
                    );
                }
                _ => {}
            }
        } else if !is_virtual_kind(sym.kind) {
            symbols_by_file
                .entry(sym.file.as_str())
                .or_default()
                .push(sym);
            global_code_by_name
                .entry(sym.name.as_str())
                .or_default()
                .push(sym);
            global_code_by_qname
                .entry(sym.qualified_name.as_str())
                .or_default()
                .push(sym);
        }
    }

    let mut unresolved_doc_links: Vec<UnresolvedDocLink> = Vec::new();
    let mut seen_unresolved: HashSet<(String, usize, String, String)> = HashSet::new();
    let mut file_doc_refs: Vec<FileDocRef> = Vec::new();
    let mut seen_file_refs: HashSet<(String, String)> = HashSet::new();
    let mut watched_paths: Vec<(String, bool)> = Vec::new();
    let mut seen_watched: HashSet<String> = HashSet::new();

    let mut push_edge = |from: String,
                         to: String,
                         kind: EdgeKind,
                         confidence: Confidence,
                         file: &str,
                         line: usize,
                         cross_lang: bool| {
        if from == to {
            return;
        }
        if seen.insert_str(&from, &to, kind) {
            edges.push(Edge {
                from,
                to,
                kind,
                confidence,
                file: file.to_string(),
                line,
                cross_lang,
                via_bridge: None,
            });
        }
    };

    let mut push_file_ref = |from: &str, target_file: &str, line: usize, confidence: Confidence| {
        if let Some(target) = file_by_path.get(target_file)
            && seen_file_refs.insert((from.to_string(), target_file.to_string()))
        {
            file_doc_refs.push(FileDocRef {
                from_symbol_id: from.to_string(),
                target_file: target_file.to_string(),
                target_lang: target.lang,
                target_is_test: target.is_test_file,
                line,
                confidence,
            });
        }
    };

    let mut push_unresolved = |from: &str,
                               file: &str,
                               line: usize,
                               target: String,
                               reason: &str,
                               confidence: Confidence| {
        let key = (file.to_string(), line, target.clone(), reason.to_string());
        if seen_unresolved.insert(key) {
            unresolved_doc_links.push(UnresolvedDocLink {
                from_symbol_id: from.to_string(),
                file: file.to_string(),
                line,
                target,
                reason: reason.to_string(),
                confidence,
            });
        }
    };

    let go_modules =
        discover_go_modules(path_check, extracts, &mut watched_paths, &mut seen_watched);

    // 1. Forward linking for every Markdown file
    for ext in extracts {
        if ext.lang != Language::Markdown {
            continue;
        }
        let mut section_files: HashMap<&str, HashSet<String>> = HashMap::new();
        let mut doc_files: HashSet<String> = HashSet::new();

        // Pass 1: Tier 1 ExplicitLink
        for r in &ext.doc_refs {
            let RawDocRef::ExplicitLink {
                from_symbol_id,
                target_path,
                fragment,
                line,
            } = r
            else {
                continue;
            };
            let resolved_file = if target_path.is_empty() {
                ext.file.clone()
            } else {
                resolve_lexical_path(&ext.file, target_path)
            };
            let display_target = match fragment {
                Some(f) => format!("{}#{}", target_path, f),
                None => target_path.clone(),
            };

            if let Some(&doc_id) = doc_by_file.get(resolved_file.as_str()) {
                if let Some(frag) = fragment {
                    let slug = frag.trim().to_ascii_lowercase();
                    if let Some(&sec_id) = section_by_file_slug.get(&(resolved_file.as_str(), slug))
                    {
                        push_edge(
                            from_symbol_id.clone(),
                            sec_id.to_string(),
                            EdgeKind::DocLink,
                            Confidence::Exact,
                            &ext.file,
                            *line,
                            false,
                        );
                    } else {
                        push_unresolved(
                            from_symbol_id,
                            &ext.file,
                            *line,
                            display_target,
                            "broken_anchor",
                            Confidence::Exact,
                        );
                    }
                } else {
                    push_edge(
                        from_symbol_id.clone(),
                        doc_id.to_string(),
                        EdgeKind::DocLink,
                        Confidence::Exact,
                        &ext.file,
                        *line,
                        false,
                    );
                }
            } else if known_files.contains(resolved_file.as_str()) {
                section_files
                    .entry(from_symbol_id.as_str())
                    .or_default()
                    .insert(resolved_file.clone());
                doc_files.insert(resolved_file.clone());
                if let Some(frag) = fragment
                    && let Some((start_l, end_l)) = parse_line_fragment(frag)
                {
                    let max_lines = file_by_path
                        .get(resolved_file.as_str())
                        .map_or(1, |file| file.total_lines.max(1));
                    if start_l == 0
                        || end_l == 0
                        || end_l < start_l
                        || start_l > max_lines
                        || end_l > max_lines
                    {
                        push_unresolved(
                            from_symbol_id,
                            &ext.file,
                            *line,
                            display_target,
                            "broken_anchor",
                            Confidence::Exact,
                        );
                    } else if let Some(sym) =
                        find_innermost_symbol(&symbols_by_file, &resolved_file, start_l)
                    {
                        push_edge(
                            from_symbol_id.clone(),
                            sym.id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Exact,
                            &ext.file,
                            *line,
                            true,
                        );
                    } else {
                        push_file_ref(from_symbol_id, &resolved_file, *line, Confidence::Exact);
                    }
                } else {
                    push_file_ref(from_symbol_id, &resolved_file, *line, Confidence::Exact);
                }
            } else {
                let exists_on_disk =
                    path_check.check_and_watch(&resolved_file, &mut watched_paths, &mut seen_watched);
                if !exists_on_disk {
                    push_unresolved(
                        from_symbol_id,
                        &ext.file,
                        *line,
                        display_target,
                        "broken_link",
                        Confidence::Exact,
                    );
                }
            }
        }

        // Pass 2: Tier 2 Frontmatter & HTML Directives
        for r in &ext.doc_refs {
            let RawDocRef::FrontmatterOrDirective {
                from_symbol_id,
                raw_target,
                line,
            } = r
            else {
                continue;
            };
            if let Some((p, slug)) = raw_target.split_once('#') {
                let resolved = if p.is_empty() {
                    ext.file.clone()
                } else {
                    resolve_doc_or_repo_path(&ext.file, p, known_files)
                };
                if doc_by_file.contains_key(resolved.as_str()) {
                    if let Some(&sec_id) = section_by_file_slug
                        .get(&(resolved.as_str(), slug.trim().to_ascii_lowercase()))
                    {
                        push_edge(
                            from_symbol_id.clone(),
                            sec_id.to_string(),
                            EdgeKind::DocLink,
                            Confidence::Exact,
                            &ext.file,
                            *line,
                            false,
                        );
                    } else {
                        push_unresolved(
                            from_symbol_id,
                            &ext.file,
                            *line,
                            raw_target.clone(),
                            "broken_anchor",
                            Confidence::Exact,
                        );
                    }
                } else if known_files.contains(resolved.as_str()) {
                    section_files
                        .entry(from_symbol_id.as_str())
                        .or_default()
                        .insert(resolved.clone());
                    doc_files.insert(resolved.clone());
                    if let Some((start_l, end_l)) = parse_line_fragment(slug) {
                        let max_lines = file_by_path
                            .get(resolved.as_str())
                            .map_or(1, |file| file.total_lines.max(1));
                        if start_l == 0
                            || end_l == 0
                            || end_l < start_l
                            || start_l > max_lines
                            || end_l > max_lines
                        {
                            push_unresolved(
                                from_symbol_id,
                                &ext.file,
                                *line,
                                raw_target.clone(),
                                "broken_anchor",
                                Confidence::Exact,
                            );
                        } else if let Some(sym) =
                            find_innermost_symbol(&symbols_by_file, &resolved, start_l)
                        {
                            push_edge(
                                from_symbol_id.clone(),
                                sym.id.clone(),
                                EdgeKind::DocRef,
                                Confidence::Exact,
                                &ext.file,
                                *line,
                                true,
                            );
                        } else {
                            push_file_ref(from_symbol_id, &resolved, *line, Confidence::Exact);
                        }
                    } else {
                        push_unresolved(
                            from_symbol_id,
                            &ext.file,
                            *line,
                            raw_target.clone(),
                            "broken_anchor",
                            Confidence::Exact,
                        );
                    }
                } else {
                    push_unresolved(
                        from_symbol_id,
                        &ext.file,
                        *line,
                        raw_target.clone(),
                        "broken_link",
                        Confidence::Exact,
                    );
                }
                continue;
            }
            if let Some((lhs, rhs)) = raw_target.split_once("::")
                && (lhs.contains('/') || lhs.contains('.'))
            {
                let resolved = resolve_doc_or_repo_path(&ext.file, lhs, known_files);
                if known_files.contains(resolved.as_str()) {
                    section_files
                        .entry(from_symbol_id.as_str())
                        .or_default()
                        .insert(resolved.clone());
                    doc_files.insert(resolved.clone());
                    if let Some(sym_id) = by_file_name.get(&(resolved.as_str(), rhs)) {
                        push_edge(
                            from_symbol_id.clone(),
                            sym_id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Exact,
                            &ext.file,
                            *line,
                            true,
                        );
                    } else {
                        push_unresolved(
                            from_symbol_id,
                            &ext.file,
                            *line,
                            raw_target.clone(),
                            "broken_anchor",
                            Confidence::Exact,
                        );
                    }
                } else {
                    push_unresolved(
                        from_symbol_id,
                        &ext.file,
                        *line,
                        raw_target.clone(),
                        "broken_link",
                        Confidence::Exact,
                    );
                }
                continue;
            }
            let resolved = resolve_doc_or_repo_path(&ext.file, raw_target, known_files);
            if let Some(&doc_id) = doc_by_file.get(resolved.as_str()) {
                push_edge(
                    from_symbol_id.clone(),
                    doc_id.to_string(),
                    EdgeKind::DocLink,
                    Confidence::Exact,
                    &ext.file,
                    *line,
                    false,
                );
                continue;
            }
            if known_files.contains(resolved.as_str()) {
                section_files
                    .entry(from_symbol_id.as_str())
                    .or_default()
                    .insert(resolved.clone());
                doc_files.insert(resolved.clone());
                push_file_ref(from_symbol_id, &resolved, *line, Confidence::Exact);
                continue;
            }
            if let Some(cands) = global_code_by_qname.get(raw_target.as_str())
                && cands.len() == 1
            {
                push_edge(
                    from_symbol_id.clone(),
                    cands[0].id.clone(),
                    EdgeKind::DocRef,
                    Confidence::Exact,
                    &ext.file,
                    *line,
                    true,
                );
                continue;
            }
            if let Some(cands) = global_code_by_name.get(raw_target.as_str())
                && cands.len() == 1
            {
                push_edge(
                    from_symbol_id.clone(),
                    cands[0].id.clone(),
                    EdgeKind::DocRef,
                    Confidence::Exact,
                    &ext.file,
                    *line,
                    true,
                );
                continue;
            }
            let exists_on_disk =
                path_check.check_and_watch(&resolved, &mut watched_paths, &mut seen_watched);
            if !exists_on_disk {
                push_unresolved(
                    from_symbol_id,
                    &ext.file,
                    *line,
                    raw_target.clone(),
                    "broken_link",
                    Confidence::Exact,
                );
            }
        }

        // Pass 3a: Tier 3 Inline Backtick path / path:line / path::Symbol spans first so
        // section_files and doc_files are order-independent for Tiers 3b/3c.
        let mut handled_inline_indices: HashSet<usize> = HashSet::new();
        for (r_idx, r) in ext.doc_refs.iter().enumerate() {
            let RawDocRef::InlineCode {
                from_symbol_id,
                text,
                line,
            } = r
            else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.contains(' ') {
                continue;
            }

            // 3a. Path / path:line / path::Symbol
            if let Some((lhs, rhs)) = trimmed.split_once("::")
                && (lhs.contains('/') || lhs.contains('.'))
                && let Some(resolved) =
                    match_repo_file(&ext.file, lhs, known_files, &basename_to_files)
            {
                handled_inline_indices.insert(r_idx);
                section_files
                    .entry(from_symbol_id.as_str())
                    .or_default()
                    .insert(resolved.clone());
                doc_files.insert(resolved.clone());
                let sym_name = rhs.strip_suffix("()").unwrap_or(rhs);
                if let Some(sym_id) = by_file_name.get(&(resolved.as_str(), sym_name)) {
                    let conf = if known_files.contains(lhs.trim_start_matches("./")) {
                        Confidence::Exact
                    } else {
                        Confidence::Resolved
                    };
                    push_edge(
                        from_symbol_id.clone(),
                        sym_id.clone(),
                        EdgeKind::DocRef,
                        conf,
                        &ext.file,
                        *line,
                        true,
                    );
                }
                continue;
            }
            if let Some((lhs, line_str)) = trimmed.rsplit_once(':')
                && !lhs.ends_with(':')
                && let Ok(target_line) = line_str.parse::<usize>()
                && (lhs.contains('/') || lhs.contains('.'))
                && let Some(resolved) =
                    match_repo_file(&ext.file, lhs, known_files, &basename_to_files)
            {
                handled_inline_indices.insert(r_idx);
                section_files
                    .entry(from_symbol_id.as_str())
                    .or_default()
                    .insert(resolved.clone());
                doc_files.insert(resolved.clone());
                if let Some(sym) = find_innermost_symbol(&symbols_by_file, &resolved, target_line) {
                    let conf = if known_files.contains(lhs.trim_start_matches("./")) {
                        Confidence::Exact
                    } else {
                        Confidence::Resolved
                    };
                    push_edge(
                        from_symbol_id.clone(),
                        sym.id.clone(),
                        EdgeKind::DocRef,
                        conf,
                        &ext.file,
                        *line,
                        true,
                    );
                } else {
                    push_file_ref(from_symbol_id, &resolved, *line, Confidence::Resolved);
                }
                continue;
            }
            if (trimmed.contains('/') || trimmed.contains('.'))
                && let Some(resolved) =
                    match_repo_file(&ext.file, trimmed, known_files, &basename_to_files)
            {
                handled_inline_indices.insert(r_idx);
                if let Some(&doc_id) = doc_by_file.get(resolved.as_str()) {
                    push_edge(
                        from_symbol_id.clone(),
                        doc_id.to_string(),
                        EdgeKind::DocLink,
                        Confidence::Resolved,
                        &ext.file,
                        *line,
                        false,
                    );
                } else {
                    section_files
                        .entry(from_symbol_id.as_str())
                        .or_default()
                        .insert(resolved.clone());
                    doc_files.insert(resolved.clone());
                    push_file_ref(from_symbol_id, &resolved, *line, Confidence::Resolved);
                }
            }
        }

        // Pass 3b/3c: Tier 3 Inline Backtick qualified symbols & code-shaped bare identifiers
        for (r_idx, r) in ext.doc_refs.iter().enumerate() {
            if handled_inline_indices.contains(&r_idx) {
                continue;
            }
            let RawDocRef::InlineCode {
                from_symbol_id,
                text,
                line,
            } = r
            else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.contains(' ') {
                continue;
            }

            // 3b. Qualified symbol (Type::method, Type.Method, pkg.Func)
            let stripped = trimmed.strip_suffix("()").unwrap_or(trimmed);
            if stripped.contains("::") || stripped.contains('.') {
                let mut cands: Vec<&Symbol> = Vec::new();
                if let Some(v) = global_code_by_qname.get(stripped) {
                    cands.extend(v.iter().copied());
                }
                if cands.is_empty() && stripped.contains("::") {
                    let dotted = stripped.replace("::", ".");
                    if let Some(v) = global_code_by_qname.get(dotted.as_str()) {
                        cands.extend(v.iter().copied());
                    }
                }
                if cands.is_empty() && stripped.contains('.') {
                    let coloned = stripped.replace('.', "::");
                    if let Some(v) = global_code_by_qname.get(coloned.as_str()) {
                        cands.extend(v.iter().copied());
                    }
                }
                if let Some(target) = narrow_unique_candidate(
                    &cands,
                    section_files.get(from_symbol_id.as_str()),
                    &doc_files,
                ) {
                    push_edge(
                        from_symbol_id.clone(),
                        target.id.clone(),
                        EdgeKind::DocRef,
                        Confidence::Resolved,
                        &ext.file,
                        *line,
                        true,
                    );
                }
                continue;
            }

            // 3c. Code-shaped bare identifier
            let has_parens = trimmed.ends_with("()");
            if !passes_code_shaped_gate(stripped, has_parens) {
                continue;
            }
            if let Some(cands) = global_code_by_name.get(stripped) {
                if let Some(sec_set) = section_files.get(from_symbol_id.as_str()) {
                    let scoped: Vec<&Symbol> = cands
                        .iter()
                        .copied()
                        .filter(|s| sec_set.contains(&s.file))
                        .collect();
                    if scoped.len() == 1 {
                        push_edge(
                            from_symbol_id.clone(),
                            scoped[0].id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Resolved,
                            &ext.file,
                            *line,
                            true,
                        );
                        continue;
                    } else if scoped.len() > 1 {
                        continue;
                    }
                }
                if !doc_files.is_empty() {
                    let scoped: Vec<&Symbol> = cands
                        .iter()
                        .copied()
                        .filter(|s| doc_files.contains(&s.file))
                        .collect();
                    if scoped.len() == 1 {
                        push_edge(
                            from_symbol_id.clone(),
                            scoped[0].id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Resolved,
                            &ext.file,
                            *line,
                            true,
                        );
                        continue;
                    } else if scoped.len() > 1 {
                        continue;
                    }
                }
                if cands.len() == 1 {
                    push_edge(
                        from_symbol_id.clone(),
                        cands[0].id.clone(),
                        EdgeKind::DocRef,
                        Confidence::Heuristic,
                        &ext.file,
                        *line,
                        true,
                    );
                }
            }
        }

        // Pass 4: Tier 5 Fenced code block refs (reference-only mode)
        for r in &ext.doc_refs {
            let RawDocRef::FenceRef {
                from_symbol_id,
                lang,
                target_name,
                qualifier,
                line,
            } = r
            else {
                continue;
            };
            if let Some(q) = qualifier {
                // For TS/JS fenced imports, qualifier may be a module path (e.g. "./engine" or "../api/client").
                if matches!(*lang, Language::TypeScript | Language::JavaScript)
                    && (q.starts_with('.') || q.starts_with('/') || q.contains('/'))
                    && let Some(sym_id) = resolve_fence_import_target(
                        &ext.file,
                        q,
                        target_name,
                        known_files,
                        by_file_name,
                    )
                {
                    push_edge(
                        from_symbol_id.clone(),
                        sym_id,
                        EdgeKind::DocRef,
                        Confidence::Resolved,
                        &ext.file,
                        *line,
                        true,
                    );
                    continue;
                }
                let sep = if *lang == Language::Rust { "::" } else { "." };
                let qname = format!("{}{}{}", q, sep, target_name);
                if let Some(ids) = by_lang_qname.get(&(*lang, qname.as_str())) {
                    let cands: Vec<&Symbol> = ids.iter().filter_map(|id| symbols.get(id)).collect();
                    if let Some(target) = narrow_unique_candidate(
                        &cands,
                        section_files.get(from_symbol_id.as_str()),
                        &doc_files,
                    ) {
                        push_edge(
                            from_symbol_id.clone(),
                            target.id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Resolved,
                            &ext.file,
                            *line,
                            true,
                        );
                        continue;
                    }
                }
                // Rust module-qualified fence refs (e.g. `use kagami::graph::blast::analyze_blast_radius;`)
                if *lang == Language::Rust
                    && let Some(ids) = by_lang_name.get(&(Language::Rust, target_name.as_str()))
                {
                    let cands: Vec<&Symbol> = ids
                        .iter()
                        .filter_map(|id| symbols.get(id))
                        .filter(|s| {
                            s.kind != SymbolKind::Method
                                && rust_mod_path_matches_file(q, &s.file, rust_crate_src_dirs)
                        })
                        .collect();
                    let preferred: Vec<&Symbol> = if cands.len() > 1 {
                        let crate_prefix = q.split("::").next().unwrap_or("").replace('-', "_");
                        let narrowed: Vec<&Symbol> = cands
                            .iter()
                            .copied()
                            .filter(|s| {
                                rust_crate_dir_name(&s.file).is_some_and(|cd| cd == crate_prefix)
                            })
                            .collect();
                        if !narrowed.is_empty() {
                            narrowed
                        } else {
                            cands
                        }
                    } else {
                        cands
                    };
                    if let Some(target) = narrow_unique_candidate(
                        &preferred,
                        section_files.get(from_symbol_id.as_str()),
                        &doc_files,
                    ) {
                        push_edge(
                            from_symbol_id.clone(),
                            target.id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Resolved,
                            &ext.file,
                            *line,
                            true,
                        );
                        continue;
                    }
                }
                // Go import-qualified fence refs (e.g. `import "example.com/mod/pkg/engine"; engine.Compute()`)
                if *lang == Language::Go
                    && let Some(ids) = by_lang_name.get(&(Language::Go, target_name.as_str()))
                {
                    let cands: Vec<&Symbol> = ids
                        .iter()
                        .filter_map(|id| symbols.get(id))
                        .filter(|s| go_import_matches_symbol(q, s, &go_modules))
                        .collect();
                    if let Some(target) = narrow_unique_candidate(
                        &cands,
                        section_files.get(from_symbol_id.as_str()),
                        &doc_files,
                    ) {
                        push_edge(
                            from_symbol_id.clone(),
                            target.id.clone(),
                            EdgeKind::DocRef,
                            Confidence::Resolved,
                            &ext.file,
                            *line,
                            true,
                        );
                    }
                }
            } else if let Some(ids) = by_lang_name.get(&(*lang, target_name.as_str())) {
                let cands: Vec<&Symbol> = ids.iter().filter_map(|id| symbols.get(id)).collect();
                if cands.len() == 1 {
                    push_edge(
                        from_symbol_id.clone(),
                        cands[0].id.clone(),
                        EdgeKind::DocRef,
                        Confidence::Heuristic,
                        &ext.file,
                        *line,
                        true,
                    );
                } else if let Some(target) = narrow_unique_candidate(
                    &cands,
                    section_files.get(from_symbol_id.as_str()),
                    &doc_files,
                ) {
                    push_edge(
                        from_symbol_id.clone(),
                        target.id.clone(),
                        EdgeKind::DocRef,
                        Confidence::Resolved,
                        &ext.file,
                        *line,
                        true,
                    );
                }
            }
        }
    }

    // 2. Code imports of Markdown documents and Rust includes of code files.
    for ext in extracts {
        if ext.lang == Language::Markdown || ext.md_imports.is_empty() {
            continue;
        }
        let fallback_owner = ext
            .symbols
            .iter()
            .find(|s| s.is_entrypoint)
            .or_else(|| ext.symbols.first())
            .map(|s| s.id.clone());
        for imp in &ext.md_imports {
            let from_id = imp
                .from_symbol_id
                .as_ref()
                .filter(|id| symbols.contains_key(id.as_str()))
                .cloned()
                .or_else(|| fallback_owner.clone());
            let Some(from_id) = from_id else {
                continue;
            };
            if ext.lang == Language::Go {
                for doc_id in match_go_embed_docs(
                    path_check,
                    &ext.file,
                    &imp.raw_path,
                    &doc_by_file,
                    &mut watched_paths,
                    &mut seen_watched,
                ) {
                    push_edge(
                        from_id.clone(),
                        doc_id.to_string(),
                        EdgeKind::Imports,
                        imp.confidence,
                        &ext.file,
                        imp.line,
                        true,
                    );
                }
                continue;
            }
            let resolved = if ext.lang == Language::Rust {
                // Rust resolves literal paths only from the including file.
                let path = imp.raw_path.as_str();
                if path.starts_with('/')
                    || path.as_bytes().get(1) == Some(&b':')
                    || matches!(path.rsplit('/').next(), Some("" | "." | ".."))
                {
                    continue;
                }
                let dir = ext.file.rsplit_once('/').map_or("", |(dir, _)| dir);
                let Some(path) = super::join_rel_path(dir, path) else {
                    continue;
                };
                path
            } else {
                resolve_doc_or_repo_path(&ext.file, &imp.raw_path, known_files)
            };
            let Some(&doc_id) = doc_by_file.get(resolved.as_str()) else {
                if ext.lang == Language::Rust {
                    push_file_ref(&from_id, &resolved, imp.line, imp.confidence);
                }
                continue;
            };
            push_edge(
                from_id,
                doc_id.to_string(),
                EdgeKind::Imports,
                imp.confidence,
                &ext.file,
                imp.line,
                true,
            );
        }
    }

    MarkdownResolutionResult {
        unresolved_doc_links,
        file_doc_refs,
        watched_paths,
    }
}

/// Discover Go module root directories and their `module` paths from `go.mod` files.
/// Returned sorted by longest `mod_dir` first so nested modules win over parent modules.
pub(super) fn discover_go_modules(
    path_check: PathExistence<'_>,
    extracts: &[FileExtract],
    watched: &mut Vec<(String, bool)>,
    seen_watched: &mut HashSet<String>,
) -> Vec<(String, String)> {
    if !path_check.has_backend() {
        return Vec::new();
    }
    let mut checked_dirs: HashSet<String> = HashSet::new();
    let mut modules: Vec<(String, String)> = Vec::new();

    for ext in extracts {
        if ext.lang != Language::Go {
            continue;
        }
        let mut dir = ext
            .file
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_default();
        loop {
            if !checked_dirs.insert(dir.clone()) {
                break;
            }
            let rel_mod = if dir.is_empty() {
                "go.mod".to_string()
            } else {
                format!("{}/go.mod", dir)
            };
            if let Some(content) = path_check.read_file_and_watch(&rel_mod, watched, seen_watched)
                && let Some(mod_path) = parse_go_mod_module_path(&content)
            {
                modules.push((dir.clone(), mod_path));
            }
            if dir.is_empty() {
                break;
            }
            dir = dir
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
        }
    }

    modules.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    modules
}

fn parse_go_mod_module_path(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module")
            && rest.starts_with([' ', '\t'])
        {
            let without_comment = rest.split("//").next().unwrap_or(rest).trim();
            let path = without_comment.trim_matches('"').trim_matches('`').trim();
            if !path.is_empty() {
                return Some(path.to_string());
            }
        }
    }
    None
}

/// Check whether `doc_file` crosses a nested Go module boundary (`go.mod` in an intermediate
/// subdirectory strictly below the embedding Go file's directory). Go's `//go:embed` skips
/// subdirectories containing their own `go.mod`.
fn crosses_nested_go_module(
    path_check: PathExistence<'_>,
    embed_dir: &str,
    doc_file: &str,
    watched: &mut Vec<(String, bool)>,
    seen_watched: &mut HashSet<String>,
) -> bool {
    if !path_check.has_backend() {
        return false;
    }
    let rel = if embed_dir.is_empty() {
        doc_file
    } else if let Some(rest) = doc_file.strip_prefix(&format!("{}/", embed_dir)) {
        rest
    } else {
        return false;
    };
    let mut acc = embed_dir.to_string();
    let segs: Vec<&str> = rel.split('/').collect();
    // Only check intermediate directories strictly below `embed_dir` (exclude the filename itself).
    for seg in segs.iter().take(segs.len().saturating_sub(1)) {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(seg);
        let rel_mod = format!("{}/go.mod", acc);
        if path_check.is_file_and_watch(&rel_mod, watched, seen_watched) {
            return true;
        }
    }
    false
}

/// Match a Go `//go:embed` pattern (literal file, directory, or Go `path.Match` glob)
/// against indexed Markdown documents, respecting Go's nested-module exclusion rule.
fn match_go_embed_docs<'a>(
    path_check: PathExistence<'_>,
    current_file: &str,
    raw_pattern: &str,
    doc_by_file: &HashMap<&str, &'a str>,
    watched: &mut Vec<(String, bool)>,
    seen_watched: &mut HashSet<String>,
) -> Vec<&'a str> {
    let (include_hidden, pat_raw) = match raw_pattern.strip_prefix("all:") {
        Some(rest) => (true, rest),
        None => (false, raw_pattern),
    };
    let embed_dir = current_file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    let pat_norm = resolve_lexical_path(current_file, pat_raw);
    if pat_norm.is_empty() {
        return Vec::new();
    }
    let is_glob = pat_norm.contains('*') || pat_norm.contains('?') || pat_norm.contains('[');
    let mut matched: Vec<(&str, &'a str)> = Vec::new();

    if !is_glob {
        if let Some(&doc_id) = doc_by_file.get(pat_norm.as_str())
            && !crosses_nested_go_module(path_check, embed_dir, &pat_norm, watched, seen_watched)
        {
            matched.push((pat_norm.as_str(), doc_id));
        }
        let dir_prefix = format!("{}/", pat_norm);
        for (&doc_file, &doc_id) in doc_by_file {
            if let Some(tail) = doc_file.strip_prefix(&dir_prefix)
                && (include_hidden
                    || !tail
                        .split('/')
                        .any(|seg| seg.starts_with('.') || seg.starts_with('_')))
                && !crosses_nested_go_module(path_check, embed_dir, doc_file, watched, seen_watched)
            {
                matched.push((doc_file, doc_id));
            }
        }
    } else {
        let go_glob = collapse_go_glob_stars(&pat_norm);
        if let Ok(glob) = GlobBuilder::new(&go_glob).literal_separator(true).build() {
            let matcher = glob.compile_matcher();
            for (&doc_file, &doc_id) in doc_by_file {
                if matcher.is_match(doc_file) {
                    if !crosses_nested_go_module(
                        path_check,
                        embed_dir,
                        doc_file,
                        watched,
                        seen_watched,
                    ) {
                        matched.push((doc_file, doc_id));
                    }
                    continue;
                }
                // In Go, `//go:embed guides/*` also recursively embeds any matched subdirectory.
                for (pos, b) in doc_file.bytes().enumerate() {
                    if b == b'/' {
                        let ancestor = &doc_file[..pos];
                        let tail = &doc_file[pos + 1..];
                        if matcher.is_match(ancestor)
                            && (include_hidden
                                || !tail
                                    .split('/')
                                    .any(|seg| seg.starts_with('.') || seg.starts_with('_')))
                        {
                            if !crosses_nested_go_module(
                                path_check,
                                embed_dir,
                                doc_file,
                                watched,
                                seen_watched,
                            ) {
                                matched.push((doc_file, doc_id));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    matched.sort_unstable_by_key(|&(doc_file, _)| doc_file);
    matched.dedup_by_key(|&mut (doc_file, _)| doc_file);
    matched.into_iter().map(|(_, id)| id).collect()
}

/// Collapse consecutive `*` runs into a single `*` so Go's `path.Match` semantics hold
/// (`**` matches a single path segment in Go, never zero or multiple directories).
fn collapse_go_glob_stars(pat: &str) -> String {
    let mut out = String::with_capacity(pat.len());
    let mut prev_star = false;
    for ch in pat.chars() {
        if ch == '*' {
            if !prev_star {
                out.push('*');
                prev_star = true;
            }
        } else {
            out.push(ch);
            prev_star = false;
        }
    }
    out
}

fn rust_crate_dir_name(sym_file: &str) -> Option<String> {
    let (prefix, _) = sym_file.split_once("/src/")?;
    let dir = prefix.rsplit('/').next().unwrap_or(prefix);
    if dir.is_empty() {
        None
    } else {
        Some(dir.replace('-', "_"))
    }
}

fn rust_file_mod_segs<'a>(sym_file: &'a str, src_dir: Option<&str>) -> Option<Vec<&'a str>> {
    let rel = if let Some(sd) = src_dir {
        if sd.is_empty() {
            sym_file
        } else {
            sym_file.strip_prefix(&format!("{}/", sd))?
        }
    } else if let Some((_, rest)) = sym_file.split_once("/src/") {
        rest
    } else if let Some(rest) = sym_file.strip_prefix("src/") {
        rest
    } else {
        sym_file
    };
    let no_ext = rel.strip_suffix(".rs").unwrap_or(rel);
    let mut segs: Vec<&str> = no_ext.split('/').filter(|s| !s.is_empty()).collect();
    if matches!(segs.last().copied(), Some("mod" | "lib" | "main")) {
        segs.pop();
    }
    Some(segs)
}

fn is_rust_binary_file(sym_file: &str) -> bool {
    sym_file == "main.rs"
        || sym_file.ends_with("/main.rs")
        || sym_file.starts_with("src/bin/")
        || sym_file.contains("/src/bin/")
}

fn rust_mod_path_matches_file(
    q: &str,
    sym_file: &str,
    rust_crate_src_dirs: &HashMap<String, (String, String)>,
) -> bool {
    let raw_segs: Vec<&str> = q.split("::").filter(|s| !s.is_empty()).collect();
    if raw_segs.is_empty() {
        return false;
    }
    let had_crate_prefix = matches!(raw_segs[0], "crate" | "self" | "super");
    let q_segs: Vec<&str> = raw_segs
        .into_iter()
        .skip_while(|s| matches!(*s, "crate" | "self" | "super"))
        .collect();
    if !had_crate_prefix
        && q_segs
            .first()
            .is_some_and(|s| matches!(*s, "std" | "core" | "alloc"))
    {
        return false;
    }

    if !had_crate_prefix && !rust_crate_src_dirs.is_empty() {
        let Some(first) = q_segs.first() else {
            return false;
        };
        let crate_ident = first.replace('-', "_");
        if let Some((src_dir, lib_file)) = rust_crate_src_dirs.get(&crate_ident) {
            if is_rust_binary_file(sym_file) {
                return false;
            }
            if q_segs.len() == 1 {
                return !lib_file.is_empty() && sym_file == lib_file;
            }
            let Some(file_segs) = rust_file_mod_segs(sym_file, Some(src_dir.as_str())) else {
                return false;
            };
            return q_segs[1..] == file_segs[..];
        }
        // Not a known Cargo crate name: allow exact module-relative match (e.g. `use api::run_api;`
        // matching `src/api.rs`), while rejecting unknown-crate paths like `other_crate::api::run_api`.
        let Some(file_segs) = rust_file_mod_segs(sym_file, None) else {
            return false;
        };
        return !file_segs.is_empty() && q_segs == file_segs;
    }

    let Some(file_segs) = rust_file_mod_segs(sym_file, None) else {
        return false;
    };
    if file_segs.is_empty() {
        if had_crate_prefix && q_segs.is_empty() {
            return true;
        }
        if !had_crate_prefix && q_segs.len() == 1 {
            return !is_rust_binary_file(sym_file)
                && rust_crate_dir_name(sym_file)
                    .is_some_and(|cd| cd == q_segs[0].replace('-', "_"));
        }
        return false;
    }

    if q_segs == file_segs {
        return true;
    }
    !had_crate_prefix
        && !is_rust_binary_file(sym_file)
        && q_segs.len() == file_segs.len() + 1
        && q_segs[1..] == file_segs
}

fn go_import_matches_symbol(q: &str, sym: &Symbol, go_modules: &[(String, String)]) -> bool {
    if sym.kind == SymbolKind::Method {
        return false;
    }
    if !q.contains('/') {
        return sym.package_or_module == q;
    }
    let dir = sym.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    // When go.mod is present for this file, require an exact module import path match so
    // external examples (e.g. `example.com/vendor/tools`) never match local root packages.
    for (mod_dir, mod_path) in go_modules {
        if mod_dir.is_empty() {
            let expected = if dir.is_empty() {
                mod_path.clone()
            } else {
                format!("{}/{}", mod_path, dir)
            };
            return q == expected;
        }
        if dir == mod_dir {
            return q == mod_path;
        }
        if let Some(sub) = dir.strip_prefix(&format!("{}/", mod_dir)) {
            return q == format!("{}/{}", mod_path, sub);
        }
    }
    if dir.is_empty() {
        return false;
    }
    let imp_tail = q.split('/').skip(1).collect::<Vec<_>>().join("/");
    dir == q
        || (!imp_tail.is_empty() && (dir == imp_tail || dir.ends_with(&format!("/{}", imp_tail))))
        || q.ends_with(&format!("/{}", dir))
}

fn resolve_fence_import_target(
    current_file: &str,
    import_spec: &str,
    target_name: &str,
    known_files: &HashSet<&str>,
    by_file_name: &HashMap<(&str, &str), String>,
) -> Option<String> {
    // collect_ts_imports already normalizes relative imports to repo-relative paths;
    // resolve the module file first (preserving explicit extensions before TS fallback),
    // never rebasing an already-normalized repo path onto current_file's directory.
    let clean = import_spec.split(['?', '#']).next().unwrap_or(import_spec);
    let is_relative = clean.starts_with("./") || clean.starts_with("../");
    let normalized = if is_relative {
        resolve_lexical_path(current_file, clean)
    } else {
        clean.trim_start_matches('/').to_string()
    };

    if let Some(mod_file) = resolve_ts_fence_module_file(&normalized, known_files) {
        return by_file_name.get(&(mod_file.as_str(), target_name)).cloned();
    }
    None
}

fn resolve_ts_fence_module_file(base: &str, known_files: &HashSet<&str>) -> Option<String> {
    if known_files.contains(base) {
        return Some(base.to_string());
    }
    for ext in [
        ".ts",
        ".tsx",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/index.jsx",
    ] {
        let cand = format!("{}{}", base, ext);
        if known_files.contains(cand.as_str()) {
            return Some(cand);
        }
    }
    // Only substitute .js/.mjs/.cjs -> .ts/.tsx when the explicit JS file is absent
    for js_ext in [".js", ".mjs", ".cjs"] {
        if let Some(stem) = base.strip_suffix(js_ext) {
            for ts_ext in [".ts", ".tsx", ".mts", ".cts"] {
                let cand = format!("{}{}", stem, ts_ext);
                if known_files.contains(cand.as_str()) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

fn narrow_unique_candidate<'a>(
    cands: &[&'a Symbol],
    sec_files: Option<&HashSet<String>>,
    doc_files: &HashSet<String>,
) -> Option<&'a Symbol> {
    if cands.len() == 1 {
        return Some(cands[0]);
    }
    if cands.is_empty() {
        return None;
    }
    if let Some(sec_set) = sec_files {
        let scoped: Vec<&Symbol> = cands
            .iter()
            .copied()
            .filter(|s| sec_set.contains(&s.file))
            .collect();
        if scoped.len() == 1 {
            return Some(scoped[0]);
        }
    }
    if !doc_files.is_empty() {
        let scoped: Vec<&Symbol> = cands
            .iter()
            .copied()
            .filter(|s| doc_files.contains(&s.file))
            .collect();
        if scoped.len() == 1 {
            return Some(scoped[0]);
        }
    }
    None
}

fn passes_code_shaped_gate(ident: &str, has_parens: bool) -> bool {
    if ident.len() < 2 {
        return false;
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return false;
    }
    if has_parens {
        return true;
    }
    if ident.contains('_') {
        return true;
    }
    let has_upper = ident.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = ident.bytes().any(|b| b.is_ascii_lowercase());
    has_upper && has_lower
}

fn parse_line_fragment(frag: &str) -> Option<(usize, usize)> {
    let rest = frag.strip_prefix('L')?;
    if let Some((a, b)) = rest.split_once("-L") {
        let start = a.parse::<usize>().ok()?;
        let end = b.parse::<usize>().ok()?;
        Some((start, end))
    } else {
        let line = rest.parse::<usize>().ok()?;
        Some((line, line))
    }
}

fn find_innermost_symbol<'a>(
    symbols_by_file: &HashMap<&str, Vec<&'a Symbol>>,
    file: &str,
    line: usize,
) -> Option<&'a Symbol> {
    let syms = symbols_by_file.get(file)?;
    syms.iter()
        .copied()
        .filter(|s| s.span.start_line <= line && line <= s.span.end_line)
        .min_by_key(|s| s.span.end_line.saturating_sub(s.span.start_line))
}

fn match_repo_file(
    current_file: &str,
    raw: &str,
    known_files: &HashSet<&str>,
    basename_to_files: &HashMap<&str, Vec<&str>>,
) -> Option<String> {
    let clean = raw.trim_start_matches("./").replace('\\', "/");
    if known_files.contains(clean.as_str()) {
        return Some(clean);
    }
    let lexical = resolve_lexical_path(current_file, raw);
    if known_files.contains(lexical.as_str()) {
        return Some(lexical);
    }
    if !clean.contains('/') {
        if let Some(matches) = basename_to_files.get(clean.as_str())
            && matches.len() == 1
        {
            return Some(matches[0].to_string());
        }
    } else {
        let suffix = format!("/{}", clean);
        let mut found: Option<&str> = None;
        for &kf in known_files {
            if kf.ends_with(&suffix) {
                if found.is_some() {
                    return None;
                }
                found = Some(kf);
            }
        }
        if let Some(f) = found {
            return Some(f.to_string());
        }
    }
    None
}

fn resolve_doc_or_repo_path(current_file: &str, raw: &str, known_files: &HashSet<&str>) -> String {
    let clean = raw.trim_start_matches("./").replace('\\', "/");
    if raw.starts_with("./") || raw.starts_with("../") {
        return resolve_lexical_path(current_file, raw);
    }
    let lexical = resolve_lexical_path(current_file, raw);
    if known_files.contains(lexical.as_str()) {
        return lexical;
    }
    if known_files.contains(clean.as_str()) {
        return clean;
    }
    lexical
}

pub(crate) fn resolve_lexical_path(current_file: &str, target: &str) -> String {
    let target_norm = target.replace('\\', "/");
    let mut parts: Vec<&str> = if target_norm.starts_with('/') {
        Vec::new()
    } else if let Some((dir, _)) = current_file.rsplit_once('/') {
        dir.split('/').filter(|s| !s.is_empty()).collect()
    } else {
        Vec::new()
    };
    for seg in target_norm.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}
