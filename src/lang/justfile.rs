use crate::ir::IrFunc;
use crate::lang::{
    CancelledError, ParseControl, ParseFailure, bash, make_symbol_id, parse_with_control,
};
use crate::model::{
    BridgeHint, BridgeKind, BridgeRole, Confidence, EdgeKind, FileExtract, Language, RawRef, Span,
    Symbol, SymbolKind, Visibility,
};
use anyhow::Result;

pub fn extract(rel_path: &str, src: &str, blake3_hex: String) -> Result<FileExtract> {
    extract_with_control(rel_path, src, blake3_hex, ParseControl::default())
}

pub fn extract_with_control(
    rel_path: &str,
    src: &str,
    blake3_hex: String,
    control: ParseControl<'_>,
) -> Result<FileExtract> {
    if control.is_cancelled() {
        return Err(CancelledError.into());
    }
    let lines: Vec<&str> = src.lines().collect();
    let mut symbols = Vec::new();
    let mut refs = Vec::new();
    let mut bridges = Vec::new();
    let mut ir_funcs = Vec::new();
    let mut md_imports = Vec::new();

    let mut i = 0;
    let mut pending_private = false;
    let mut pending_default = false;
    let mut seen_first_recipe = false;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        let line_num = i + 1;

        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            for attr in trimmed[1..trimmed.len() - 1].split(',') {
                let attr_name = attr.trim();
                if attr_name == "private" {
                    pending_private = true;
                } else if attr_name == "default" {
                    pending_default = true;
                }
            }
            i += 1;
            continue;
        }
        // Exported env var: export FOO := ...
        if let Some(rest) = trimmed.strip_prefix("export ") {
            let mut next_i = i + 1;
            if let Some((var, rhs)) = rest.split_once(":=") {
                let end_idx = scan_assignment_end(&lines, i, rhs);
                let end_line = end_idx + 1;
                next_i = end_idx + 1;
                let key = var.trim().to_string();
                let id = make_symbol_id(rel_path, &key, line_num);
                symbols.push(Symbol {
                    id: id.clone(),
                    name: key.clone(),
                    qualified_name: key.clone(),
                    kind: SymbolKind::Const,
                    lang: Language::Just,
                    file: rel_path.to_string(),
                    span: Span {
                        start_line: line_num,
                        end_line,
                    },
                    visibility: Visibility::Public,
                    is_test: false,
                    is_entrypoint: true,
                    is_dynamic_candidate: false,
                    is_generated: false,
                    package_or_module: "justfile".to_string(),
                });
                bridges.push(BridgeHint {
                    from_symbol_id: id,
                    bridge_kind: BridgeKind::EnvKey,
                    key,
                    role: BridgeRole::Producer,
                    line: line_num,
                    confidence: Confidence::Resolved,
                });
            }
            pending_private = false;
            pending_default = false;
            i = next_i;
            continue;
        }
        // Variable assignment (:=) or setting (set ...)
        if trimmed.starts_with("set ") || trimmed.contains(":=") {
            pending_private = false;
            pending_default = false;
            i += 1;
            continue;
        }
        // Alias: alias b := build
        if let Some(rest) = trimmed.strip_prefix("alias ") {
            if let Some((lhs, rhs)) = rest.split_once(":=") {
                let alias = lhs.trim().to_string();
                let target = rhs.trim().to_string();
                let id = make_symbol_id(rel_path, &alias, line_num);
                symbols.push(Symbol {
                    id: id.clone(),
                    name: alias.clone(),
                    qualified_name: alias,
                    kind: SymbolKind::Recipe,
                    lang: Language::Just,
                    file: rel_path.to_string(),
                    span: Span {
                        start_line: line_num,
                        end_line: line_num,
                    },
                    visibility: Visibility::Public,
                    is_test: false,
                    is_entrypoint: true,
                    is_dynamic_candidate: false,
                    is_generated: false,
                    package_or_module: "justfile".to_string(),
                });
                refs.push(RawRef {
                    from_symbol_id: id,
                    target_name: target,
                    qualifier: None,
                    kind: EdgeKind::RecipeDep,
                    line: line_num,
                    receiver_chain: None,
                });
            }
            pending_private = false;
            pending_default = false;
            i += 1;
            continue;
        }

        // Recipe header: name [params...]: [deps...]
        if !line.starts_with(' ') && !line.starts_with('\t') {
            if let Some((lhs, rhs)) = trimmed.split_once(':') {
                let mut tokens = lhs.split_whitespace();
                if let Some(raw_name) = tokens.next() {
                    let name = raw_name.trim_start_matches('@').to_string();
                    if is_valid_recipe_name(&name) {
                        let is_private = pending_private || name.starts_with('_');
                        let is_first_recipe = !seen_first_recipe;
                        seen_first_recipe = true;
                        let is_default_recipe = pending_default || is_first_recipe;
                        let start_line = line_num;
                        let mut last_body_line = start_line;
                        let mut body_lines = Vec::new();
                        let mut j = i + 1;
                        while j < lines.len() {
                            let bl = lines[j];
                            if bl.starts_with(' ') || bl.starts_with('\t') || bl.trim().is_empty() {
                                body_lines.push(bl.trim_start().trim_start_matches('@'));
                                if !bl.trim().is_empty() {
                                    last_body_line = j + 1;
                                }
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        let end_line = last_body_line;
                        let id = make_symbol_id(rel_path, &name, start_line);
                        symbols.push(Symbol {
                            id: id.clone(),
                            name: name.clone(),
                            qualified_name: name.clone(),
                            kind: SymbolKind::Recipe,
                            lang: Language::Just,
                            file: rel_path.to_string(),
                            span: Span {
                                start_line,
                                end_line,
                            },
                            visibility: if is_private {
                                Visibility::Private
                            } else {
                                Visibility::Public
                            },
                            is_test: name.contains("test"),
                            is_entrypoint: !is_private || is_default_recipe,
                            is_dynamic_candidate: false,
                            is_generated: false,
                            package_or_module: "justfile".to_string(),
                        });
                        bridges.push(BridgeHint {
                            from_symbol_id: id.clone(),
                            bridge_kind: BridgeKind::ExecTarget,
                            key: format!("just:{}", name),
                            role: BridgeRole::Producer,
                            line: start_line,
                            confidence: Confidence::Resolved,
                        });
                        // Parse dependencies on RHS of ':'
                        for dep in rhs.split_whitespace() {
                            let dep_clean = dep.trim_matches(|c| c == '(' || c == ')');
                            if is_valid_recipe_name(dep_clean) && !dep_clean.starts_with('$') {
                                refs.push(RawRef {
                                    from_symbol_id: id.clone(),
                                    target_name: dep_clean.to_string(),
                                    qualifier: None,
                                    kind: EdgeKind::RecipeDep,
                                    line: start_line,
                                    receiver_chain: None,
                                });
                            }
                        }
                        // Delegate recipe body to bash extractor (replacing {{ ... }} templates)
                        let body_src = body_lines
                            .join("\n")
                            .replace("{{", "$JUST_")
                            .replace("}}", "");
                        if !body_src.trim().is_empty() {
                            if control.is_cancelled() {
                                return Err(CancelledError.into());
                            }
                            match bash::extract_with_control(
                                rel_path,
                                &body_src,
                                String::new(),
                                start_line,
                                Some(&id),
                                control,
                            ) {
                                Ok(sub) => {
                                    refs.extend(sub.refs);
                                    bridges.extend(sub.bridges);
                                    md_imports.extend(sub.md_imports);
                                }
                                Err(err)
                                    if err.is::<CancelledError>() || control.is_cancelled() =>
                                {
                                    return Err(CancelledError.into());
                                }
                                Err(_) => {}
                            }
                            let mut parser = tree_sitter::Parser::new();
                            if parser
                                .set_language(&tree_sitter_bash::LANGUAGE.into())
                                .is_ok()
                            {
                                match parse_with_control(&mut parser, &body_src, control) {
                                    Ok(tree) => {
                                        ir_funcs.push(IrFunc {
                                            symbol_id: id.clone(),
                                            name: name.clone(),
                                            file: rel_path.to_string(),
                                            lang: Language::Just,
                                            span: Span {
                                                start_line,
                                                end_line,
                                            },
                                            params: Vec::new(),
                                            body: bash::lower_bash_node(
                                                tree.root_node(),
                                                &body_src,
                                            ),
                                            is_doc_fence: false,
                                            is_test: name.contains("test"),
                                        });
                                    }
                                    Err(ParseFailure::Cancelled) => {
                                        return Err(CancelledError.into());
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                        pending_private = false;
                        pending_default = false;
                        i = j;
                        continue;
                    }
                }
            }
        }
        pending_private = false;
        pending_default = false;
        i += 1;
    }

    Ok(FileExtract {
        file: rel_path.to_string(),
        lang: Language::Just,
        blake3: blake3_hex,
        package_or_module: "justfile".to_string(),
        is_test_file: false,
        is_generated: false,
        imports: Vec::new(),
        symbols,
        refs,
        bridges,
        ir_funcs,
        interface_methods: std::collections::HashMap::new(),
        embedded_types: std::collections::HashMap::new(),
        struct_fields: std::collections::HashMap::new(),
        func_return_types: std::collections::HashMap::new(),
        trait_impls: Vec::new(),
        impl_macros: Vec::new(),
        cfg_gated_symbols: std::collections::HashMap::new(),
        go_build_tags: Vec::new(),
        go_blank_var_assertions: Vec::new(),
        go_method_signatures: Default::default(),
        type_aliases: std::collections::HashMap::new(),
        rust_uses: Vec::new(),
        rust_mod_paths: Vec::new(),
        rust_macro_defs: std::collections::HashMap::new(),
        rust_top_level_macros: Vec::new(),
        symbol_mod_scopes: std::collections::HashMap::new(),
        func_callback_params: std::collections::HashMap::new(),
        ts_star_reexports: Vec::new(),
        wails_binds: Vec::new(),
        total_lines: src.lines().count().max(1),
        doc_refs: Vec::new(),
        doc_units: Vec::new(),
        md_imports,
    })
}

fn is_valid_recipe_name(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .next()
            .map_or(false, |c| c.is_ascii_alphabetic() || c == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JustQuote {
    Double,
    TripleDouble,
    Single,
    TripleSingle,
    Backtick,
    TripleBacktick,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JustFrame {
    Quote { kind: JustQuote, is_format: bool },
    Interp { brace_depth: usize },
}

fn is_just_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn scan_assignment_end(lines: &[&str], start_idx: usize, rhs_first_line: &str) -> usize {
    let mut frames: Vec<JustFrame> = Vec::new();
    let mut paren_depth: usize = 0;
    let mut brace_depth: usize = 0;
    let mut idx = start_idx;

    loop {
        let slice = if idx == start_idx {
            rhs_first_line
        } else {
            lines[idx]
        };
        let bytes = slice.as_bytes();
        let mut k = 0;
        let mut ends_with_backslash = false;

        while k < bytes.len() {
            match frames.last_mut() {
                Some(JustFrame::Quote { kind, is_format }) => {
                    let kind = *kind;
                    let is_format = *is_format;
                    if is_format && bytes[k..].starts_with(b"{{{{") {
                        k += 4;
                    } else if is_format && bytes[k..].starts_with(b"{{") {
                        frames.push(JustFrame::Interp { brace_depth: 0 });
                        k += 2;
                    } else {
                        match kind {
                            JustQuote::Double => {
                                if bytes[k] == b'\\' {
                                    k = (k + 2).min(bytes.len());
                                } else if bytes[k] == b'"' {
                                    frames.pop();
                                    k += 1;
                                } else {
                                    k += 1;
                                }
                            }
                            JustQuote::TripleDouble => {
                                if bytes[k] == b'\\' {
                                    k = (k + 2).min(bytes.len());
                                } else if bytes[k..].starts_with(b"\"\"\"") {
                                    frames.pop();
                                    k += 3;
                                } else {
                                    k += 1;
                                }
                            }
                            JustQuote::Single => {
                                if bytes[k] == b'\'' {
                                    frames.pop();
                                }
                                k += 1;
                            }
                            JustQuote::TripleSingle => {
                                if bytes[k..].starts_with(b"'''") {
                                    frames.pop();
                                    k += 3;
                                } else {
                                    k += 1;
                                }
                            }
                            JustQuote::Backtick => {
                                if bytes[k] == b'`' {
                                    frames.pop();
                                }
                                k += 1;
                            }
                            JustQuote::TripleBacktick => {
                                if bytes[k..].starts_with(b"```") {
                                    frames.pop();
                                    k += 3;
                                } else {
                                    k += 1;
                                }
                            }
                        }
                    }
                }
                Some(JustFrame::Interp {
                    brace_depth: interp_braces,
                }) => {
                    if *interp_braces == 0 && bytes[k..].starts_with(b"}}") {
                        frames.pop();
                        k += 2;
                    } else if bytes[k] == b'#' {
                        break;
                    } else if bytes[k] == b'{' {
                        *interp_braces += 1;
                        k += 1;
                    } else if bytes[k] == b'}' {
                        *interp_braces = interp_braces.saturating_sub(1);
                        k += 1;
                    } else if let Some((qkind, is_fmt, advance)) = match_just_quote_open(bytes, k) {
                        frames.push(JustFrame::Quote {
                            kind: qkind,
                            is_format: is_fmt,
                        });
                        k += advance;
                    } else {
                        k += 1;
                    }
                }
                None => {
                    if bytes[k] == b'#' {
                        ends_with_backslash = false;
                        break;
                    } else if let Some((qkind, is_fmt, advance)) = match_just_quote_open(bytes, k) {
                        frames.push(JustFrame::Quote {
                            kind: qkind,
                            is_format: is_fmt,
                        });
                        ends_with_backslash = false;
                        k += advance;
                    } else if bytes[k] == b'(' {
                        paren_depth += 1;
                        ends_with_backslash = false;
                        k += 1;
                    } else if bytes[k] == b')' {
                        paren_depth = paren_depth.saturating_sub(1);
                        ends_with_backslash = false;
                        k += 1;
                    } else if bytes[k] == b'{' {
                        brace_depth += 1;
                        ends_with_backslash = false;
                        k += 1;
                    } else if bytes[k] == b'}' {
                        brace_depth = brace_depth.saturating_sub(1);
                        ends_with_backslash = false;
                        k += 1;
                    } else if bytes[k] == b'\\' {
                        ends_with_backslash = true;
                        k += 1;
                    } else if bytes[k].is_ascii_whitespace() {
                        k += 1;
                    } else {
                        ends_with_backslash = false;
                        k += 1;
                    }
                }
            }
        }

        if frames.is_empty() && paren_depth == 0 && brace_depth == 0 && !ends_with_backslash {
            return idx;
        }
        if idx + 1 >= lines.len() {
            return if frames.is_empty() && paren_depth == 0 && brace_depth == 0 {
                idx
            } else {
                start_idx
            };
        }
        idx += 1;
    }
}

fn match_just_quote_open(bytes: &[u8], k: usize) -> Option<(JustQuote, bool, usize)> {
    let at_ident_boundary = k == 0 || !is_just_ident_byte(bytes[k - 1]);
    if at_ident_boundary {
        let fmt_prefix_len = if bytes[k..].starts_with(b"fx") || bytes[k..].starts_with(b"xf") {
            2
        } else if bytes[k] == b'f' {
            1
        } else {
            0
        };
        if fmt_prefix_len > 0 {
            let rest = &bytes[k + fmt_prefix_len..];
            if rest.starts_with(b"\"\"\"") {
                return Some((JustQuote::TripleDouble, true, fmt_prefix_len + 3));
            }
            if rest.starts_with(b"\"") {
                return Some((JustQuote::Double, true, fmt_prefix_len + 1));
            }
            if rest.starts_with(b"'''") {
                return Some((JustQuote::TripleSingle, true, fmt_prefix_len + 3));
            }
            if rest.starts_with(b"'") {
                return Some((JustQuote::Single, true, fmt_prefix_len + 1));
            }
        }
    }
    let rest = &bytes[k..];
    if rest.starts_with(b"\"\"\"") {
        Some((JustQuote::TripleDouble, false, 3))
    } else if rest.starts_with(b"\"") {
        Some((JustQuote::Double, false, 1))
    } else if rest.starts_with(b"'''") {
        Some((JustQuote::TripleSingle, false, 3))
    } else if rest.starts_with(b"'") {
        Some((JustQuote::Single, false, 1))
    } else if rest.starts_with(b"```") {
        Some((JustQuote::TripleBacktick, false, 3))
    } else if rest.starts_with(b"`") {
        Some((JustQuote::Backtick, false, 1))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unterminated_export_interpolation_recovers_and_preserves_following_recipes() {
        let src = "\
export BROKEN := f\"{{ unclosed\"

build:
    cargo build
";
        let ext = extract("justfile", src, String::new()).unwrap();
        let broken = ext.symbols.iter().find(|s| s.name == "BROKEN").unwrap();
        assert_eq!(
            broken.span,
            Span {
                start_line: 1,
                end_line: 1
            }
        );
        let build = ext.symbols.iter().find(|s| s.name == "build").unwrap();
        assert_eq!(
            build.span,
            Span {
                start_line: 3,
                end_line: 4
            }
        );
    }
}
