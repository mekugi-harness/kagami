use crate::config::MarkdownConfig;
use crate::ir::{IrFunc, IrNode};
use crate::lang::{
    CancelledError, ParseControl, bash, go, justfile, looks_like_wire_method, make_symbol_id,
    rust, ts_js,
};
use crate::model::{
    BridgeHint, BridgeKind, BridgeRole, Confidence, DocUnit, FileExtract, Language, RawDocRef,
    Span, Symbol, SymbolKind, Visibility,
};
use anyhow::Result;
use pulldown_cmark::{
    CodeBlockKind, Event, HeadingLevel, MetadataBlockKind, Options, Parser, Tag, TagEnd,
};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

/// Compute a GitHub-compatible anchor slug for a Markdown heading.
/// Lowercases, strips punctuation (keeping alphanumerics, '-', '_', and spaces),
/// and converts spaces to '-'.
pub fn github_slug(heading: &str) -> String {
    let mut out = String::with_capacity(heading.len());
    for ch in heading.trim().chars() {
        if ch == ' ' {
            out.push('-');
        } else if ch == '-' || ch == '_' || ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

struct HeadingEntry {
    level: u8,
    start_line: usize,
    end_line: usize,
    slug: String,
    symbol_id: String,
    qualified_name: String,
}

fn build_line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_of(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts.partition_point(|&s| s <= byte_offset).max(1)
}

pub fn is_test_markdown_path(rel_path: &str) -> bool {
    let norm = rel_path.to_ascii_lowercase();
    for seg in norm.split('/') {
        if matches!(
            seg,
            "tests"
                | "test"
                | "fixtures"
                | "testdata"
                | "__fixtures__"
                | "__snapshots__"
                | "__tests__"
        ) {
            return true;
        }
    }
    false
}

pub fn extract(
    rel_path: &str,
    src: &str,
    blake3_hex: String,
    cfg: &MarkdownConfig,
) -> Result<FileExtract> {
    extract_with_control(rel_path, src, blake3_hex, cfg, ParseControl::default())
}

pub fn extract_with_control(
    rel_path: &str,
    src: &str,
    blake3_hex: String,
    cfg: &MarkdownConfig,
    control: ParseControl<'_>,
) -> Result<FileExtract> {
    if control.is_cancelled() {
        return Err(CancelledError.into());
    }
    let total_lines = src.lines().count().max(1);
    let line_starts = build_line_starts(src);

    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_YAML_STYLE_METADATA_BLOCKS);

    let doc_id = make_symbol_id(rel_path, rel_path, 1);
    let doc_symbol = Symbol {
        id: doc_id.clone(),
        name: "<doc>".to_string(),
        qualified_name: rel_path.to_string(),
        kind: SymbolKind::Document,
        lang: Language::Markdown,
        file: rel_path.to_string(),
        span: Span {
            start_line: 1,
            end_line: total_lines,
        },
        visibility: Visibility::Public,
        is_test: false,
        is_entrypoint: false,
        is_dynamic_candidate: false,
        is_generated: false,
        package_or_module: rel_path.to_string(),
    };

    // Pass 1: Discover headings to compute exact GitHub slugs and section spans.
    let mut headings: Vec<HeadingEntry> = Vec::new();
    {
        let mut slug_counts: HashMap<String, usize> = HashMap::new();
        let mut used_slugs: HashSet<String> = HashSet::new();
        let mut in_heading: Option<(u8, usize, String)> = None;
        for (event, range) in Parser::new_ext(src, options).into_offset_iter() {
            if control.is_cancelled() {
                return Err(CancelledError.into());
            }
            match event {
                Event::Start(Tag::Heading { level, .. }) => {
                    let start_line = line_of(&line_starts, range.start);
                    in_heading = Some((heading_level_num(level), start_line, String::new()));
                }
                Event::Text(t) | Event::Code(t) => {
                    if let Some((_, _, ref mut buf)) = in_heading {
                        buf.push_str(&t);
                    }
                }
                Event::End(TagEnd::Heading(_)) => {
                    if let Some((level, start_line, raw_text)) = in_heading.take() {
                        let base_slug = github_slug(&raw_text);
                        let base_slug = if base_slug.is_empty() {
                            format!("section-{}", start_line)
                        } else {
                            base_slug
                        };
                        let slug = if !used_slugs.contains(&base_slug) {
                            slug_counts.entry(base_slug.clone()).or_insert(1);
                            base_slug
                        } else {
                            let counter = slug_counts.entry(base_slug.clone()).or_insert(1);
                            let mut cand = format!("{}-{}", base_slug, *counter);
                            while used_slugs.contains(&cand) {
                                *counter += 1;
                                cand = format!("{}-{}", base_slug, *counter);
                            }
                            *counter += 1;
                            cand
                        };
                        used_slugs.insert(slug.clone());
                        let qualified_name = format!("{}#{}", rel_path, slug);
                        let symbol_id = make_symbol_id(rel_path, &qualified_name, start_line);
                        headings.push(HeadingEntry {
                            level,
                            start_line,
                            end_line: total_lines,
                            slug,
                            symbol_id,
                            qualified_name,
                        });
                    }
                }
                _ => {}
            }
        }
        // Compute section end_line: line before next heading of equal or higher level (level <= this).
        for i in 0..headings.len() {
            let my_level = headings[i].level;
            let my_start = headings[i].start_line;
            let mut end = total_lines;
            for next in headings.iter().skip(i + 1) {
                if next.level <= my_level {
                    end = next.start_line.saturating_sub(1).max(my_start);
                    break;
                }
            }
            headings[i].end_line = end;
        }
    }

    let mut symbols = Vec::with_capacity(1 + headings.len());
    symbols.push(doc_symbol);
    for h in &headings {
        symbols.push(Symbol {
            id: h.symbol_id.clone(),
            name: h.slug.clone(),
            qualified_name: h.qualified_name.clone(),
            kind: SymbolKind::Section,
            lang: Language::Markdown,
            file: rel_path.to_string(),
            span: Span {
                start_line: h.start_line,
                end_line: h.end_line,
            },
            visibility: Visibility::Public,
            is_test: false,
            is_entrypoint: false,
            is_dynamic_candidate: false,
            is_generated: false,
            package_or_module: rel_path.to_string(),
        });
    }

    // Prepare DocUnits: index 0 is whole Document; indices 1..=headings.len() are Section own bodies.
    let mut doc_units: Vec<DocUnit> = Vec::with_capacity(1 + headings.len());
    doc_units.push(DocUnit {
        symbol_id: doc_id.clone(),
        name: rel_path.to_string(),
        file: rel_path.to_string(),
        span: Span {
            start_line: 1,
            end_line: total_lines,
        },
        is_document: true,
        words_strict: Vec::new(),
        words_norm: Vec::new(),
        inline_code_tokens: Vec::new(),
        block_tags: Vec::new(),
    });
    for h in &headings {
        doc_units.push(DocUnit {
            symbol_id: h.symbol_id.clone(),
            name: h.qualified_name.clone(),
            file: rel_path.to_string(),
            span: Span {
                start_line: h.start_line,
                end_line: h.end_line,
            },
            is_document: false,
            words_strict: Vec::new(),
            words_norm: Vec::new(),
            inline_code_tokens: Vec::new(),
            block_tags: Vec::new(),
        });
    }

    let frontmatter_keys: HashSet<String> = cfg
        .frontmatter_ref_keys
        .iter()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    let ignore_fence_tags: HashSet<String> = cfg
        .ignore_fence_tags
        .iter()
        .map(|k| k.to_ascii_lowercase())
        .collect();

    let mut doc_refs: Vec<RawDocRef> = Vec::new();
    let mut bridges: Vec<BridgeHint> = Vec::new();
    let mut ir_funcs: Vec<IrFunc> = Vec::new();

    // Pass 2: Extract links, frontmatter, directives, backtick code spans, fenced blocks, and DocUnits.
    let mut current_heading_idx: Option<usize> = None;
    let mut next_heading_cursor: usize = 0;
    let mut in_yaml_frontmatter = false;
    let mut yaml_buf = String::new();
    let mut yaml_start_line: usize = 1;
    let mut in_code_block = false;
    let mut fence_info = String::new();
    let mut fence_start_line: usize = 1;
    let mut fence_body = String::new();
    let mut fence_counter_by_section: HashMap<String, usize> = HashMap::new();

    for (event, range) in Parser::new_ext(src, options).into_offset_iter() {
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let ev_line = line_of(&line_starts, range.start);
        match event {
            Event::Start(Tag::MetadataBlock(MetadataBlockKind::YamlStyle)) => {
                in_yaml_frontmatter = true;
                yaml_buf.clear();
                yaml_start_line = ev_line;
            }
            Event::End(TagEnd::MetadataBlock(MetadataBlockKind::YamlStyle)) => {
                in_yaml_frontmatter = false;
                extract_yaml_frontmatter_refs(
                    &yaml_buf,
                    yaml_start_line,
                    &doc_id,
                    &frontmatter_keys,
                    &mut doc_refs,
                );
                yaml_buf.clear();
            }
            Event::Start(Tag::Heading { level, .. }) => {
                if next_heading_cursor < headings.len() {
                    current_heading_idx = Some(next_heading_cursor);
                    next_heading_cursor += 1;
                }
                let tag = format!("H{}", heading_level_num(level));
                push_block_tag(&mut doc_units, current_heading_idx, &tag);
            }
            Event::Start(Tag::List(_)) => {
                push_block_tag(&mut doc_units, current_heading_idx, "List");
            }
            Event::Start(Tag::Table(alignments)) => {
                let tag = format!("Table:{}", alignments.len());
                push_block_tag(&mut doc_units, current_heading_idx, &tag);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code_block = true;
                fence_body.clear();
                fence_start_line = ev_line;
                fence_info = match kind {
                    CodeBlockKind::Fenced(info) => info.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                let lang_tag = fence_primary_lang(&fence_info).unwrap_or("plain");
                let tag = format!("Code:{}", lang_tag);
                push_block_tag(&mut doc_units, current_heading_idx, &tag);
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                if !fence_info.is_empty() && !fence_is_ignored(&fence_info, &ignore_fence_tags) {
                    let (owner_id, owner_qname) =
                        current_owner(&doc_id, rel_path, &headings, current_heading_idx);
                    let fidx = fence_counter_by_section
                        .entry(owner_id.clone())
                        .or_insert(0);
                    let idx_val = *fidx;
                    *fidx += 1;
                    extract_fenced_code_block(
                        rel_path,
                        &fence_info,
                        &fence_body,
                        fence_start_line,
                        &owner_id,
                        &owner_qname,
                        idx_val,
                        &mut doc_refs,
                        &mut bridges,
                        &mut ir_funcs,
                        control,
                    )?;
                }
                fence_info.clear();
                fence_body.clear();
            }
            Event::Start(Tag::Link { dest_url, .. }) => {
                if let Some((target_path, fragment)) = parse_local_link_target(&dest_url) {
                    let (owner_id, _) =
                        current_owner(&doc_id, rel_path, &headings, current_heading_idx);
                    doc_refs.push(RawDocRef::ExplicitLink {
                        from_symbol_id: owner_id,
                        target_path,
                        fragment,
                        line: ev_line,
                    });
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let (owner_id, _) =
                    current_owner(&doc_id, rel_path, &headings, current_heading_idx);
                extract_html_directives(&html, ev_line, &owner_id, &mut doc_refs);
            }
            Event::Code(code) => {
                let trimmed = code.trim();
                if !trimmed.is_empty() && trimmed.len() <= 160 {
                    let (owner_id, _) =
                        current_owner(&doc_id, rel_path, &headings, current_heading_idx);
                    doc_refs.push(RawDocRef::InlineCode {
                        from_symbol_id: owner_id.clone(),
                        text: trimmed.to_string(),
                        line: ev_line,
                    });
                    extract_inline_code_bridges(trimmed, &owner_id, ev_line, &mut bridges);
                    push_inline_code_tokens(&mut doc_units, current_heading_idx, trimmed);
                }
            }
            Event::Text(text) => {
                if in_yaml_frontmatter {
                    yaml_buf.push_str(&text);
                } else if in_code_block {
                    fence_body.push_str(&text);
                } else {
                    push_prose_tokens(&mut doc_units, current_heading_idx, &text);
                }
            }
            _ => {}
        }
    }

    Ok(FileExtract {
        file: rel_path.to_string(),
        lang: Language::Markdown,
        blake3: blake3_hex,
        package_or_module: rel_path.to_string(),
        is_test_file: false,
        is_generated: false,
        imports: Vec::new(),
        symbols,
        refs: Vec::new(),
        bridges,
        ir_funcs,
        interface_methods: HashMap::new(),
        embedded_types: HashMap::new(),
        struct_fields: HashMap::new(),
        func_return_types: HashMap::new(),
        func_callback_params: HashMap::new(),
        trait_impls: Vec::new(),
        impl_macros: Vec::new(),
        cfg_gated_symbols: HashMap::new(),
        go_build_tags: Vec::new(),
        go_blank_var_assertions: Vec::new(),
        go_method_signatures: Default::default(),
        type_aliases: HashMap::new(),
        rust_uses: Vec::new(),
        rust_mod_paths: Vec::new(),
        rust_macro_defs: HashMap::new(),
        rust_top_level_macros: Vec::new(),
        symbol_mod_scopes: HashMap::new(),
        ts_star_reexports: Vec::new(),
        wails_binds: Vec::new(),
        total_lines,
        doc_refs,
        doc_units,
        md_imports: Vec::new(),
    })
}

fn current_owner(
    doc_id: &str,
    rel_path: &str,
    headings: &[HeadingEntry],
    current_heading_idx: Option<usize>,
) -> (String, String) {
    if let Some(idx) = current_heading_idx
        && let Some(h) = headings.get(idx)
    {
        return (h.symbol_id.clone(), h.qualified_name.clone());
    }
    (doc_id.to_string(), rel_path.to_string())
}

fn push_block_tag(doc_units: &mut [DocUnit], heading_idx: Option<usize>, tag: &str) {
    if let Some(doc) = doc_units.get_mut(0) {
        doc.block_tags.push(tag.to_string());
    }
    if let Some(idx) = heading_idx
        && let Some(sec) = doc_units.get_mut(idx + 1)
    {
        sec.block_tags.push(tag.to_string());
    }
}

fn push_inline_code_tokens(doc_units: &mut [DocUnit], heading_idx: Option<usize>, code: &str) {
    let norm: String = code.nfkc().collect::<String>().to_ascii_lowercase();
    for tok in norm
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != ':' && c != '.')
        .filter(|s| !s.is_empty())
    {
        if let Some(doc) = doc_units.get_mut(0) {
            doc.inline_code_tokens.push(tok.to_string());
        }
        if let Some(idx) = heading_idx
            && let Some(sec) = doc_units.get_mut(idx + 1)
        {
            sec.inline_code_tokens.push(tok.to_string());
        }
    }
}

fn push_prose_tokens(doc_units: &mut [DocUnit], heading_idx: Option<usize>, text: &str) {
    let nfkc: String = text.nfkc().collect();
    for raw in nfkc.split_whitespace() {
        let trimmed = raw.trim_matches(|c: char| {
            !c.is_alphanumeric() && c != '_' && c != '-' && c != '.' && c != '/' && c != ':'
        });
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            push_word_pair(doc_units, heading_idx, &lower, "<URL>");
            continue;
        }
        if is_iso_date(&lower) {
            push_word_pair(doc_units, heading_idx, &lower, "<DATE>");
            continue;
        }
        if is_semver_like(&lower) {
            push_word_pair(doc_units, heading_idx, &lower, "<VER>");
            continue;
        }
        if is_numeric_literal(&lower) {
            push_word_pair(doc_units, heading_idx, &lower, "<NUM>");
            continue;
        }
        for w in lower
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|s| !s.is_empty())
        {
            let norm_w = if is_numeric_literal(w) { "<NUM>" } else { w };
            push_word_pair(doc_units, heading_idx, w, norm_w);
        }
    }
}

fn push_word_pair(doc_units: &mut [DocUnit], heading_idx: Option<usize>, strict: &str, norm: &str) {
    if let Some(doc) = doc_units.get_mut(0) {
        doc.words_strict.push(strict.to_string());
        doc.words_norm.push(norm.to_string());
    }
    if let Some(idx) = heading_idx
        && let Some(sec) = doc_units.get_mut(idx + 1)
    {
        sec.words_strict.push(strict.to_string());
        sec.words_norm.push(norm.to_string());
    }
}

fn is_iso_date(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return false;
    }
    bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
        && (bytes.len() == 10 || bytes[10] == b't' || bytes[10] == b'T')
}

fn is_semver_like(s: &str) -> bool {
    let rest = s.strip_prefix('v').unwrap_or(s);
    let core = rest.split(['-', '+']).next().unwrap_or(rest);
    let mut parts = core.split('.');
    let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    !a.is_empty()
        && !b.is_empty()
        && !c.is_empty()
        && a.bytes().all(|x| x.is_ascii_digit())
        && b.bytes().all(|x| x.is_ascii_digit())
        && c.bytes().all(|x| x.is_ascii_digit())
}

fn is_numeric_literal(s: &str) -> bool {
    let trimmed = s.trim_start_matches('-');
    if trimmed.is_empty() {
        return false;
    }
    let mut has_digit = false;
    let mut dots = 0;
    for b in trimmed.bytes() {
        if b.is_ascii_digit() {
            has_digit = true;
        } else if b == b'.' {
            dots += 1;
            if dots > 1 {
                return false;
            }
        } else if b != b'_' && b != b',' {
            return false;
        }
    }
    has_digit
}

fn parse_local_link_target(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("data:")
        || lower.starts_with("tel:")
        || lower.starts_with("ftp://")
        || lower.starts_with("javascript:")
    {
        return None;
    }
    let (before_hash, fragment) = match trimmed.split_once('#') {
        Some((p, f)) => (p, Some(percent_decode(f))),
        None => (trimmed, None),
    };
    let path_no_query = before_hash.split('?').next().unwrap_or(before_hash);
    let decoded = percent_decode(path_no_query);
    if decoded.is_empty() && fragment.is_none() {
        return None;
    }
    Some((decoded, fragment))
}

fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn extract_yaml_frontmatter_refs(
    yaml: &str,
    yaml_start_line: usize,
    doc_id: &str,
    ref_keys: &HashSet<String>,
    out: &mut Vec<RawDocRef>,
) {
    let mut active_key = false;
    for (idx, line) in yaml.lines().enumerate() {
        let line_num = yaml_start_line + 1 + idx;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            if active_key {
                let val = strip_yaml_scalar(item);
                if !val.is_empty() {
                    out.push(RawDocRef::FrontmatterOrDirective {
                        from_symbol_id: doc_id.to_string(),
                        raw_target: val,
                        line: line_num,
                    });
                }
            }
            continue;
        }
        if let Some((key_raw, val_raw)) = trimmed.split_once(':') {
            let key = key_raw.trim().to_ascii_lowercase();
            active_key = ref_keys.contains(&key);
            if !active_key {
                continue;
            }
            let val_trimmed = val_raw.trim();
            if val_trimmed.is_empty() {
                continue;
            }
            if val_trimmed.starts_with('[') && val_trimmed.ends_with(']') {
                let inner = &val_trimmed[1..val_trimmed.len() - 1];
                for part in inner.split(',') {
                    let val = strip_yaml_scalar(part);
                    if !val.is_empty() {
                        out.push(RawDocRef::FrontmatterOrDirective {
                            from_symbol_id: doc_id.to_string(),
                            raw_target: val,
                            line: line_num,
                        });
                    }
                }
                active_key = false;
            } else {
                let val = strip_yaml_scalar(val_trimmed);
                if !val.is_empty() {
                    out.push(RawDocRef::FrontmatterOrDirective {
                        from_symbol_id: doc_id.to_string(),
                        raw_target: val,
                        line: line_num,
                    });
                }
                active_key = false;
            }
        } else {
            active_key = false;
        }
    }
}

fn strip_yaml_scalar(s: &str) -> String {
    let mut t = s.trim();
    if !t.starts_with('"')
        && !t.starts_with('\'')
        && let Some((before, _)) = t.split_once(" #")
    {
        t = before.trim();
    }
    t.trim_matches('"').trim_matches('\'').trim().to_string()
}

fn extract_html_directives(
    html: &str,
    start_line: usize,
    owner_id: &str,
    out: &mut Vec<RawDocRef>,
) {
    for (idx, line) in html.lines().enumerate() {
        let mut rest = line;
        while let Some(cstart) = rest.find("<!--") {
            let after_open = &rest[cstart + 4..];
            let Some(cend) = after_open.find("-->") else {
                break;
            };
            let inner = after_open[..cend].trim();
            if let Some(target) = inner
                .strip_prefix("kagami:ref")
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                for tok in target.split_whitespace() {
                    let cleaned = tok.trim_matches(',').trim();
                    if !cleaned.is_empty() {
                        out.push(RawDocRef::FrontmatterOrDirective {
                            from_symbol_id: owner_id.to_string(),
                            raw_target: cleaned.to_string(),
                            line: start_line + idx,
                        });
                    }
                }
            }
            rest = &after_open[cend + 3..];
        }
    }
}

fn extract_inline_code_bridges(
    code: &str,
    owner_id: &str,
    line: usize,
    bridges: &mut Vec<BridgeHint>,
) {
    if looks_like_wire_method(code) {
        bridges.push(BridgeHint {
            from_symbol_id: owner_id.to_string(),
            bridge_kind: BridgeKind::WireContract,
            key: format!("rpc:{}", code),
            role: BridgeRole::Consumer,
            line,
            confidence: Confidence::Resolved,
        });
        return;
    }
    let parts: Vec<&str> = code.split_whitespace().collect();
    if let Some(&first) = parts.first() {
        if first == "just" {
            if let Some(&recipe) = parts.iter().skip(1).find(|p| !p.starts_with('-')) {
                bridges.push(BridgeHint {
                    from_symbol_id: owner_id.to_string(),
                    bridge_kind: BridgeKind::ExecTarget,
                    key: format!("just:{}", recipe),
                    role: BridgeRole::Consumer,
                    line,
                    confidence: Confidence::Resolved,
                });
                return;
            }
        } else if first.starts_with("./")
            && (first.ends_with(".sh") || first.ends_with(".bash") || first.ends_with(".py"))
        {
            bridges.push(BridgeHint {
                from_symbol_id: owner_id.to_string(),
                bridge_kind: BridgeKind::ExecTarget,
                key: first.trim_start_matches("./").to_string(),
                role: BridgeRole::Consumer,
                line,
                confidence: Confidence::Resolved,
            });
            return;
        } else if matches!(first, "bash" | "sh" | "source")
            && let Some(&script) = parts.iter().skip(1).find(|p| !p.starts_with('-'))
            && (script.ends_with(".sh") || script.ends_with(".bash"))
        {
            bridges.push(BridgeHint {
                from_symbol_id: owner_id.to_string(),
                bridge_kind: BridgeKind::ExecTarget,
                key: script.trim_start_matches("./").to_string(),
                role: BridgeRole::Consumer,
                line,
                confidence: Confidence::Resolved,
            });
            return;
        }
    }
    if parts.len() == 1 && is_env_var_name(code) {
        bridges.push(BridgeHint {
            from_symbol_id: owner_id.to_string(),
            bridge_kind: BridgeKind::EnvKey,
            key: code.to_string(),
            role: BridgeRole::Consumer,
            line,
            confidence: Confidence::Heuristic,
        });
    }
}

fn is_env_var_name(s: &str) -> bool {
    s.len() >= 3
        && s.contains('_')
        && s.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn fence_tokens(info: &str) -> Vec<String> {
    info.split(|c: char| c.is_whitespace() || c == ',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn fence_primary_lang(info: &str) -> Option<&str> {
    info.split(|c: char| c.is_whitespace() || c == ',')
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn fence_is_ignored(info: &str, ignore_tags: &HashSet<String>) -> bool {
    fence_tokens(info).iter().any(|t| ignore_tags.contains(t))
}

#[allow(clippy::too_many_arguments)]
fn extract_fenced_code_block(
    rel_path: &str,
    info: &str,
    body: &str,
    fence_start_line: usize,
    owner_id: &str,
    owner_qname: &str,
    fence_idx: usize,
    doc_refs: &mut Vec<RawDocRef>,
    bridges: &mut Vec<BridgeHint>,
    ir_funcs: &mut Vec<IrFunc>,
    control: ParseControl<'_>,
) -> Result<()> {
    if control.is_cancelled() {
        return Err(CancelledError.into());
    }
    if body.trim().is_empty() {
        return Ok(());
    }
    let Some(lang_token) = fence_primary_lang(info) else {
        return Ok(());
    };
    let lang_lower = lang_token.to_ascii_lowercase();
    // fence_start_line is the opening fence line; body line 1 is fence_start_line + 1 -> offset = fence_start_line.
    let line_offset = fence_start_line;

    match lang_lower.as_str() {
        "sh" | "bash" | "shell" | "zsh" => {
            match bash::extract_with_control(
                rel_path,
                body,
                String::new(),
                line_offset,
                Some(owner_id),
                control,
            ) {
                Ok(sub) => {
                    for mut b in sub.bridges {
                        b.from_symbol_id = owner_id.to_string();
                        b.role = BridgeRole::Consumer;
                        bridges.push(b);
                    }
                    if !sub.ir_funcs.is_empty() {
                        for (fi, mut f) in sub.ir_funcs.into_iter().enumerate() {
                            f.symbol_id = owner_id.to_string();
                            f.name = if fi == 0 {
                                format!("{}#fence[{}]", owner_qname, fence_idx)
                            } else {
                                format!("{}#fence[{}]::{}", owner_qname, fence_idx, f.name)
                            };
                            f.file = rel_path.to_string();
                            f.is_doc_fence = true;
                            ir_funcs.push(f);
                        }
                    } else if let Some(top_ir) = lower_top_level_bash_fence(
                        rel_path,
                        body,
                        line_offset,
                        owner_id,
                        owner_qname,
                        fence_idx,
                        control,
                    )? {
                        ir_funcs.push(top_ir);
                    }
                }
                Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
                    return Err(CancelledError.into());
                }
                Err(_) => {}
            }
        }
        "just" | "justfile" => {
            let mut got_just = false;
            match justfile::extract_with_control(rel_path, body, String::new(), control) {
                Ok(sub) => {
                    if !sub.symbols.is_empty() || !sub.ir_funcs.is_empty() {
                        got_just = true;
                    }
                    for mut b in sub.bridges {
                        if b.role == BridgeRole::Producer {
                            continue;
                        }
                        b.from_symbol_id = owner_id.to_string();
                        b.line += line_offset;
                        bridges.push(b);
                    }
                    for (fi, mut f) in sub.ir_funcs.into_iter().enumerate() {
                        f.symbol_id = owner_id.to_string();
                        f.name = if fi == 0 {
                            format!("{}#fence[{}]", owner_qname, fence_idx)
                        } else {
                            format!("{}#fence[{}]::{}", owner_qname, fence_idx, f.name)
                        };
                        f.file = rel_path.to_string();
                        f.span.start_line += line_offset;
                        f.span.end_line += line_offset;
                        f.is_doc_fence = true;
                        ir_funcs.push(f);
                    }
                }
                Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
                    return Err(CancelledError.into());
                }
                Err(_) => {}
            }
            if !got_just {
                match bash::extract_with_control(
                    rel_path,
                    body,
                    String::new(),
                    line_offset,
                    Some(owner_id),
                    control,
                ) {
                    Ok(sub) => {
                        for mut b in sub.bridges {
                            b.from_symbol_id = owner_id.to_string();
                            b.role = BridgeRole::Consumer;
                            bridges.push(b);
                        }
                    }
                    Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
                        return Err(CancelledError.into());
                    }
                    Err(_) => {}
                }
            }
        }
        "php" | "swift" | "rust" | "rs" | "go" | "ts" | "tsx" | "typescript" | "js" | "jsx"
        | "javascript" => {
            let (fence_lang, sub_res) = match lang_lower.as_str() {
                "php" | "swift" => {
                    let lang = if lang_lower == "php" {
                        Language::Php
                    } else {
                        Language::Swift
                    };
                    // Keep the first source line unchanged for fence spans.
                    let prefixed;
                    let body = if lang == Language::Php && !body.trim_start().starts_with("<?") {
                        prefixed = format!("<?php {body}");
                        &prefixed
                    } else {
                        body
                    };
                    (
                        lang,
                        super::php_swift::extract(rel_path, body, String::new(), lang, control),
                    )
                }
                "rust" | "rs" => (
                    Language::Rust,
                    rust::extract_with_control(rel_path, body, String::new(), control),
                ),
                "go" => (
                    Language::Go,
                    go::extract_with_control(rel_path, body, String::new(), control),
                ),
                "ts" | "tsx" | "typescript" => {
                    let is_tsx = lang_lower == "tsx";
                    (
                        Language::TypeScript,
                        if is_tsx {
                            ts_js::extract_tsx_with_control(
                                rel_path,
                                body,
                                String::new(),
                                0,
                                control,
                            )
                        } else {
                            ts_js::extract_with_control(
                                rel_path,
                                body,
                                String::new(),
                                Language::TypeScript,
                                0,
                                control,
                            )
                        },
                    )
                }
                _ => (
                    Language::JavaScript,
                    ts_js::extract_with_control(
                        rel_path,
                        body,
                        String::new(),
                        Language::JavaScript,
                        0,
                        control,
                    ),
                ),
            };
            match sub_res {
                Ok(sub) => {
                    // Snippet-local declarations are NEVER registered as repo symbols.
                    let mut local_names: HashSet<String> =
                        sub.symbols.iter().map(|s| s.name.clone()).collect();

                    // Map imported local bindings to their module/package qualifiers so fenced
                    // `use` / `import` statements (including function-local Rust `use` statements)
                    // resolve deterministically at `Resolved` confidence.
                    let mut rust_use_map: HashMap<String, (String, String)> = HashMap::new();
                    let mut rust_local_mods: HashSet<String> = HashSet::new();
                    if fence_lang == Language::Rust {
                        let (fence_uses, local_mods) =
                            extract_rust_fence_uses_and_mods(body, control)?;
                        rust_local_mods = local_mods;
                        for (local_name, target_path, use_line) in fence_uses {
                            if local_name == "*" || local_name == "self" || target_path.is_empty() {
                                continue;
                            }
                            if let Some((mod_path, orig_name)) = target_path.rsplit_once("::")
                                && !mod_path.is_empty()
                                && !orig_name.is_empty()
                                && orig_name != "*"
                                && orig_name != "self"
                            {
                                let root_mod = mod_path
                                    .split("::")
                                    .find(|s| !matches!(*s, "" | "crate" | "self" | "super"))
                                    .unwrap_or("");
                                if !mod_path.starts_with("::") && rust_local_mods.contains(root_mod)
                                {
                                    local_names.insert(local_name);
                                    continue;
                                }
                                doc_refs.push(RawDocRef::FenceRef {
                                    from_symbol_id: owner_id.to_string(),
                                    lang: Language::Rust,
                                    target_name: orig_name.to_string(),
                                    qualifier: Some(mod_path.to_string()),
                                    line: use_line + line_offset,
                                });
                                rust_use_map.insert(
                                    local_name,
                                    (mod_path.to_string(), orig_name.to_string()),
                                );
                            }
                        }
                    }

                    let mut go_import_aliases: HashMap<String, String> = HashMap::new();
                    if fence_lang == Language::Go {
                        for imp in &sub.imports {
                            if let Some((alias, path)) = imp.split_once('=') {
                                go_import_aliases.insert(alias.to_string(), path.to_string());
                            } else if let Some(last) = imp.rsplit('/').next() {
                                go_import_aliases.insert(last.to_string(), imp.clone());
                                if last.starts_with('v')
                                    && last[1..].chars().all(|c| c.is_ascii_digit())
                                    && let Some(prev) = imp.rsplit('/').nth(1)
                                {
                                    go_import_aliases.insert(prev.to_string(), imp.clone());
                                }
                            }
                        }
                    }

                    for r in sub.refs {
                        if r.qualifier.is_none() && local_names.contains(&r.target_name) {
                            continue;
                        }
                        if fence_lang == Language::Rust
                            && let Some(ref q) = r.qualifier
                            && !q.starts_with("::")
                        {
                            let root_mod = q
                                .split("::")
                                .find(|s| !matches!(*s, "" | "crate" | "self" | "super"))
                                .unwrap_or("");
                            if rust_local_mods.contains(root_mod) {
                                continue;
                            }
                        }
                        let (target_name, qualifier) = if fence_lang == Language::Rust
                            && r.qualifier.is_none()
                            && let Some((mod_path, orig_name)) = rust_use_map.get(&r.target_name)
                        {
                            (orig_name.clone(), Some(mod_path.clone()))
                        } else if fence_lang == Language::Go
                            && let Some(ref q) = r.qualifier
                            && let Some(imp_path) = go_import_aliases.get(q)
                        {
                            (r.target_name, Some(imp_path.clone()))
                        } else {
                            (r.target_name, r.qualifier)
                        };
                        doc_refs.push(RawDocRef::FenceRef {
                            from_symbol_id: owner_id.to_string(),
                            lang: fence_lang,
                            target_name,
                            qualifier,
                            line: r.line + line_offset,
                        });
                    }
                    for mut b in sub.bridges {
                        b.from_symbol_id = owner_id.to_string();
                        b.role = BridgeRole::Consumer;
                        b.line += line_offset;
                        bridges.push(b);
                    }
                    if !sub.ir_funcs.is_empty() {
                        for (fi, mut f) in sub.ir_funcs.into_iter().enumerate() {
                            f.symbol_id = owner_id.to_string();
                            f.name = if fi == 0 {
                                format!("{}#fence[{}]", owner_qname, fence_idx)
                            } else {
                                format!("{}#fence[{}]::{}", owner_qname, fence_idx, f.name)
                            };
                            f.file = rel_path.to_string();
                            f.span.start_line += line_offset;
                            f.span.end_line += line_offset;
                            f.is_doc_fence = true;
                            ir_funcs.push(f);
                        }
                    } else if let Some(top_ir) = lower_statement_only_code_fence(
                        rel_path,
                        fence_lang,
                        lang_lower == "tsx",
                        body,
                        line_offset,
                        owner_id,
                        owner_qname,
                        fence_idx,
                        control,
                    )? {
                        ir_funcs.push(top_ir);
                    }
                }
                Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
                    return Err(CancelledError.into());
                }
                Err(_) => {}
            }
        }
        _ => {}
    }
    Ok(())
}

/// Lower a statement-only fenced code block (Rust/Go/TS/JS without an explicit function wrapper)
/// into a synthetic doc-embedded IrFunc while keeping it completely out of symbol tables.
#[allow(clippy::too_many_arguments)]
fn lower_statement_only_code_fence(
    rel_path: &str,
    lang: Language,
    is_tsx: bool,
    body: &str,
    line_offset: usize,
    owner_id: &str,
    owner_qname: &str,
    fence_idx: usize,
    control: ParseControl<'_>,
) -> Result<Option<IrFunc>> {
    let wrapped = match lang {
        Language::Swift => format!("func __kagami_fence__() {{\n{body}\n}}"),
        Language::Php => format!(
            "<?php function __kagami_fence__() {{\n{}\n}}",
            body.trim_start()
                .strip_prefix("<?php")
                .unwrap_or(body)
                .trim_end()
                .trim_end_matches("?>")
        ),
        Language::Rust => format!("fn __kagami_fence__() {{\n{}\n}}\n", body),
        Language::Go => format!("package main\nfunc __kagami_fence__() {{\n{}\n}}\n", body),
        Language::TypeScript | Language::JavaScript => {
            format!("function __kagami_fence__() {{\n{}\n}}\n", body)
        }
        _ => return Ok(None),
    };
    let sub_res = match lang {
        Language::Swift | Language::Php => {
            super::php_swift::extract(rel_path, &wrapped, String::new(), lang, control)
        }
        Language::Rust => rust::extract_with_control(rel_path, &wrapped, String::new(), control),
        Language::Go => go::extract_with_control(rel_path, &wrapped, String::new(), control),
        Language::TypeScript => {
            if is_tsx {
                ts_js::extract_tsx_with_control(
                    rel_path,
                    &wrapped,
                    String::new(),
                    0,
                    control,
                )
            } else {
                ts_js::extract_with_control(
                    rel_path,
                    &wrapped,
                    String::new(),
                    Language::TypeScript,
                    0,
                    control,
                )
            }
        }
        Language::JavaScript => ts_js::extract_with_control(
            rel_path,
            &wrapped,
            String::new(),
            Language::JavaScript,
            0,
            control,
        ),
        _ => return Ok(None),
    };
    let sub = match sub_res {
        Ok(sub) => sub,
        Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
            return Err(CancelledError.into());
        }
        Err(_) => return Ok(None),
    };
    let Some(mut func) = sub.ir_funcs.into_iter().next() else {
        return Ok(None);
    };
    if matches!(func.body, IrNode::Seq(ref v) if v.is_empty()) {
        return Ok(None);
    }
    let body_lines = body.lines().count().max(1);
    func.symbol_id = owner_id.to_string();
    func.name = format!("{}#fence[{}]", owner_qname, fence_idx);
    func.file = rel_path.to_string();
    func.lang = lang;
    func.span = Span {
        start_line: line_offset + 1,
        end_line: line_offset + body_lines,
    };
    func.is_doc_fence = true;
    Ok(Some(func))
}

/// Lower a top-level bash fenced snippet (without explicit function wrapper) into a doc-embedded IrFunc
/// by wrapping it in a synthetic function body and delegating to bash::extract.
fn lower_top_level_bash_fence(
    rel_path: &str,
    body: &str,
    line_offset: usize,
    owner_id: &str,
    owner_qname: &str,
    fence_idx: usize,
    control: ParseControl<'_>,
) -> Result<Option<IrFunc>> {
    let wrapped = format!("__kagami_fence__() {{\n{}\n}}\n", body);
    let sub = match bash::extract_with_control(rel_path, &wrapped, String::new(), 0, None, control)
    {
        Ok(sub) => sub,
        Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
            return Err(CancelledError.into());
        }
        Err(_) => return Ok(None),
    };
    let Some(mut func) = sub.ir_funcs.into_iter().next() else {
        return Ok(None);
    };
    if matches!(func.body, IrNode::Seq(ref v) if v.is_empty()) {
        return Ok(None);
    }
    let body_lines = body.lines().count().max(1);
    func.symbol_id = owner_id.to_string();
    func.name = format!("{}#fence[{}]", owner_qname, fence_idx);
    func.file = rel_path.to_string();
    func.lang = Language::Bash;
    func.span = Span {
        start_line: line_offset + 1,
        end_line: line_offset + body_lines,
    };
    func.is_doc_fence = true;
    Ok(Some(func))
}

/// Extract all Rust `use` bindings (top-level and function-local) and inline `mod` names
/// declared inside a fenced code block with exact 1-based line numbers relative to the fence body.
fn extract_rust_fence_uses_and_mods(
    src: &str,
    control: ParseControl<'_>,
) -> Result<(Vec<(String, String, usize)>, HashSet<String>)> {
    if control.is_cancelled() {
        return Err(CancelledError.into());
    }
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return Ok((Vec::new(), HashSet::new()));
    }
    let tree = match crate::lang::parse_with_control(&mut parser, src, control) {
        Ok(tree) => tree,
        Err(crate::lang::ParseFailure::Cancelled) => return Err(CancelledError.into()),
        Err(_) => return Ok((Vec::new(), HashSet::new())),
    };
    let mut out = Vec::new();
    let mut local_mods = HashSet::new();
    collect_rust_fence_use_decls(tree.root_node(), src, &mut out, &mut local_mods);
    Ok((out, local_mods))
}

fn collect_rust_fence_use_decls(
    node: tree_sitter::Node<'_>,
    src: &str,
    out: &mut Vec<(String, String, usize)>,
    local_mods: &mut HashSet<String>,
) {
    if node.kind() == "use_declaration" {
        if let Some(arg) = node.child_by_field_name("argument") {
            let line = node.start_position().row + 1;
            expand_rust_fence_use_tree(arg, src, "", line, out);
        }
        return;
    }
    if node.kind() == "mod_item"
        && node.parent().is_some_and(|p| p.kind() == "source_file")
        && node.child_by_field_name("body").is_some()
        && let Some(name_n) = node.child_by_field_name("name")
    {
        let mod_name = name_n.utf8_text(src.as_bytes()).unwrap_or("").trim();
        if !mod_name.is_empty() {
            local_mods.insert(mod_name.to_string());
        }
    }
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        collect_rust_fence_use_decls(ch, src, out, local_mods);
    }
}

fn expand_rust_fence_use_tree(
    node: tree_sitter::Node<'_>,
    src: &str,
    prefix: &str,
    line: usize,
    out: &mut Vec<(String, String, usize)>,
) {
    let text = node.utf8_text(src.as_bytes()).unwrap_or("").trim();
    match node.kind() {
        "identifier" | "crate" | "super" | "self" => {
            let full = if prefix.is_empty() {
                text.to_string()
            } else if text == "self" {
                prefix.to_string()
            } else {
                format!("{}::{}", prefix, text)
            };
            let local = full.rsplit("::").next().unwrap_or(&full).to_string();
            out.push((local, full, line));
        }
        "scoped_identifier" => {
            let full = if prefix.is_empty() {
                text.to_string()
            } else {
                format!("{}::{}", prefix, text)
            };
            let local = full.rsplit("::").next().unwrap_or(&full).to_string();
            out.push((local, full, line));
        }
        "use_as_clause" => {
            if let (Some(path_n), Some(alias_n)) = (
                node.child_by_field_name("path"),
                node.child_by_field_name("alias"),
            ) {
                let path_txt = path_n.utf8_text(src.as_bytes()).unwrap_or("").trim();
                let alias_txt = alias_n.utf8_text(src.as_bytes()).unwrap_or("").trim();
                let full = if prefix.is_empty() {
                    path_txt.to_string()
                } else if path_txt == "self" {
                    prefix.to_string()
                } else {
                    format!("{}::{}", prefix, path_txt)
                };
                if !alias_txt.is_empty() && alias_txt != "_" {
                    out.push((alias_txt.to_string(), full, line));
                }
            }
        }
        "scoped_use_list" => {
            let path_part = node
                .child_by_field_name("path")
                .and_then(|n| n.utf8_text(src.as_bytes()).ok())
                .map(str::trim)
                .unwrap_or("");
            let next_prefix = if prefix.is_empty() {
                path_part.to_string()
            } else if path_part.is_empty() {
                prefix.to_string()
            } else {
                format!("{}::{}", prefix, path_part)
            };
            if let Some(list) = node.child_by_field_name("list") {
                expand_rust_fence_use_tree(list, src, &next_prefix, line, out);
            }
        }
        "use_list" => {
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.is_named() {
                    expand_rust_fence_use_tree(ch, src, prefix, ch.start_position().row + 1, out);
                }
            }
        }
        _ => {}
    }
}
