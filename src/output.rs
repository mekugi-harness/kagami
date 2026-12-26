use crate::graph::blast::BlastRadiusReport;
use crate::graph::dead::{DeadExplanation, DeadReport, Evidence, ExplanationStatus};
use crate::ir::similar::SimilarPair;
use crate::model::Span;
use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Md,
    Json,
}

pub fn format_location(file: &str, span: Span) -> String {
    if span.end_line > span.start_line {
        format!("{}:{}-{}", file, span.start_line, span.end_line)
    } else {
        format!("{}:{}", file, span.start_line)
    }
}

pub fn render_blast(report: &BlastRadiusReport, fmt: Format, limit: usize) -> Result<String> {
    match fmt {
        Format::Json => Ok(serde_json::to_string_pretty(report)?),
        Format::Md => {
            let mut out = String::new();
            out.push_str(&format!(
                "## Blast Radius: `{}` ({} — `{}`)\n\n",
                report.target.qualified_name,
                report.target.lang.as_str(),
                format_location(&report.target.file, report.target.span),
            ));
            out.push_str(&format!("Total impacted: **{}**", report.total_impacted));
            if !report.by_language.is_empty() {
                let langs: Vec<String> = report
                    .by_language
                    .iter()
                    .map(|(k, v)| format!("{}: {}", k, v))
                    .collect();
                out.push_str(&format!(" ({})", langs.join(", ")));
            }
            out.push_str("\n\n");
            if report.impacts.is_empty() {
                out.push_str("_No references or relationships found._\n");
                return Ok(out);
            }
            out.push_str("| Hop | Dir | Lang | Symbol | Location | Edge | Confidence | Bridge |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
            let iter: Box<dyn Iterator<Item = _>> = if limit > 0 {
                Box::new(report.impacts.iter().take(limit))
            } else {
                Box::new(report.impacts.iter())
            };
            for item in iter {
                let bridge = item.via_bridge.as_deref().unwrap_or("-");
                out.push_str(&format!(
                    "| {} | {} | {} | `{}` | `{}` | {:?} | {:?} | {} |\n",
                    item.hop,
                    item.direction,
                    item.lang.as_str(),
                    item.symbol,
                    format_location(&item.file, item.span),
                    item.edge_kind,
                    item.confidence,
                    bridge
                ));
            }
            if limit > 0 && report.impacts.len() > limit {
                out.push_str(&format!(
                    "\n_Showing {} of {} impacted symbols. Use `--limit 0` or `--format json` for all._\n",
                    limit, report.impacts.len()
                ));
            }
            Ok(out)
        }
    }
}

pub fn render_dead(report: &DeadReport, fmt: Format, limit: usize) -> Result<String> {
    match fmt {
        Format::Json => Ok(serde_json::to_string_pretty(report)?),
        Format::Md => {
            let mut out = String::new();
            out.push_str(&format!(
                "## Dead Symbols: **{}** (unreferenced: {}, unreachable from roots: {}, total indexed symbols: {})\n\n",
                report.total_dead, report.unreferenced, report.unreachable_clusters, report.total_symbols
            ));
            if report.symbols.is_empty() {
                out.push_str("_No dead symbols found._\n");
                return Ok(out);
            }
            out.push_str("| Lang | Symbol | Kind | Location | Reason | Confidence |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            let iter: Box<dyn Iterator<Item = _>> = if limit > 0 {
                Box::new(report.symbols.iter().take(limit))
            } else {
                Box::new(report.symbols.iter())
            };
            for sym in iter {
                out.push_str(&format!(
                    "| {} | `{}` | {:?} | `{}` | {} | {:?} |\n",
                    sym.lang.as_str(),
                    sym.symbol,
                    sym.kind,
                    format_location(&sym.file, sym.span),
                    sym.reason,
                    sym.confidence
                ));
            }
            if limit > 0 && report.symbols.len() > limit {
                out.push_str(&format!(
                    "\n_Showing {} of {} dead symbols. Use `--limit 0` or `--format json` for all._\n",
                    limit, report.symbols.len()
                ));
            }
            Ok(out)
        }
    }
}

pub fn render_dead_explanation(report: &DeadExplanation, fmt: Format) -> Result<String> {
    use crate::graph::dead::DeadExclusion;
    use std::fmt::Write;

    if fmt == Format::Json {
        return Ok(serde_json::to_string_pretty(report)?);
    }
    let target = &report.target;
    let location = format_location(&target.file, target.span);
    let mut out = String::new();
    let name = &target.qualified_name;
    match &report.status {
        ExplanationStatus::Live { steps } => {
            // Joining both branches of an interface proof would imply a
            // direct reference between the receiver and the interface.
            if steps
                .iter()
                .any(|s| matches!(s.evidence, Evidence::Implementation { .. }))
            {
                writeln!(out, "## Live · `{name}`")?;
            } else {
                let path: Vec<_> = steps
                    .iter()
                    .map(|s| s.symbol.qualified_name.as_str())
                    .collect();
                writeln!(out, "## Live · `{}`", path.join("` → `"))?;
            }
            writeln!(out)?;
            for (i, step) in steps.iter().enumerate() {
                let sym = &step.symbol;
                write!(
                    out,
                    "{}. `{}` at `{}` · ",
                    i + 1,
                    sym.qualified_name,
                    format_location(&sym.file, sym.span)
                )?;
                match &step.evidence {
                    Evidence::Root { reason } => writeln!(out, "{reason} root")?,
                    Evidence::Edge {
                        from,
                        edge_kind,
                        confidence,
                        file,
                        line,
                        via_bridge,
                        ..
                    } => {
                        write!(
                            out,
                            "{edge_kind:?} from step {from} at `{file}:{line}` · {confidence:?}"
                        )?;
                        if let Some(bridge) = via_bridge {
                            write!(out, " · `{bridge}`")?;
                        }
                        writeln!(out)?;
                    }
                    Evidence::Markdown { from } => {
                        writeln!(out, "Markdown document/section from step {from}")?
                    }
                    Evidence::GoBuildSibling { from } => {
                        writeln!(out, "Go build-tag sibling of step {from}")?
                    }
                    Evidence::Implementation {
                        receiver,
                        interface,
                    } => writeln!(
                        out,
                        "implementation for receiver in step {receiver} and interface in step {interface}"
                    )?,
                }
            }
        }
        ExplanationStatus::Dead { reason, confidence } => {
            let detail = if *reason == "unreferenced" {
                "No eligible incoming references."
            } else if *confidence == crate::model::Confidence::Heuristic
                && !target.is_dynamic_candidate
            {
                "An unreachable dynamic candidate references this symbol directly or indirectly. Check its callers before deleting."
            } else {
                "Incoming references exist, but no live root reaches this symbol."
            };
            writeln!(
                out,
                "## Dead · `{name}`\n\n`{location}` · {reason} · {confidence:?}\n\n{detail}"
            )?;
        }
        ExplanationStatus::Excluded { reason } => {
            let detail = match *reason {
                DeadExclusion::TestScope | DeadExclusion::TestPath => {
                    "Production scope excludes tests. Try --scope all."
                }
                DeadExclusion::Kind => "The symbol kind is outside --kinds.",
                DeadExclusion::Language => "The language is outside --lang.",
                DeadExclusion::Path => "The file is outside --path.",
                DeadExclusion::MinConfidence => "The finding is below --min-confidence.",
                DeadExclusion::NoClusters => {
                    "--no-clusters hides unreachable symbols with incoming references."
                }
                DeadExclusion::RustMacro => "Internal Rust macros are omitted from dead reports.",
                DeadExclusion::InternalOrGenerated => {
                    "Internal or generated symbols are omitted from dead reports."
                }
            };
            writeln!(out, "## Excluded · `{name}`\n\n`{location}` · {detail}")?;
        }
    }
    Ok(out)
}

pub fn render_similar(pairs: &[SimilarPair], fmt: Format) -> Result<String> {
    match fmt {
        Format::Json => Ok(serde_json::to_string_pretty(pairs)?),
        Format::Md => {
            let mut out = String::new();
            out.push_str(&format!("## Similar Functions ({} pairs)\n\n", pairs.len()));
            if pairs.is_empty() {
                out.push_str("_No similar pairs found above threshold._\n");
                return Ok(out);
            }
            out.push_str("| Score | Kind | Symbol A | Symbol B | Nodes | Reason |\n");
            out.push_str("| --- | --- | --- | --- | --- | --- |\n");
            for p in pairs {
                out.push_str(&format!(
                    "| {:.3} | {} | `{}` (`{}`) | `{}` (`{}`) | {}/{} | {} |\n",
                    p.score,
                    p.match_kind,
                    p.symbol_a,
                    format_location(&p.file_a, p.span_a),
                    p.symbol_b,
                    format_location(&p.file_b, p.span_b),
                    p.ir_nodes_a,
                    p.ir_nodes_b,
                    p.reason
                ));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::blast::ImpactItem;
    use crate::graph::dead::DeadSymbol;
    use crate::model::{Confidence, EdgeKind, Language, Symbol, SymbolKind, Visibility};
    use std::collections::BTreeMap;

    #[test]
    fn format_location_handles_single_and_multiline_spans() {
        assert_eq!(
            format_location(
                "src/lib.rs",
                Span {
                    start_line: 10,
                    end_line: 10
                }
            ),
            "src/lib.rs:10"
        );
        assert_eq!(
            format_location(
                "src/lib.rs",
                Span {
                    start_line: 10,
                    end_line: 25
                }
            ),
            "src/lib.rs:10-25"
        );
        assert_eq!(
            format_location(
                "src/lib.rs",
                Span {
                    start_line: 0,
                    end_line: 0
                }
            ),
            "src/lib.rs:0"
        );
        assert_eq!(
            format_location(
                "src/lib.rs",
                Span {
                    start_line: 12,
                    end_line: 5
                }
            ),
            "src/lib.rs:12"
        );
    }

    #[test]
    fn render_blast_md_uses_ranges_for_multiline_and_single_line_for_oneline() {
        let report = BlastRadiusReport {
            target: Symbol {
                id: "src/lib.rs::CONST_VAL@3".to_string(),
                name: "CONST_VAL".to_string(),
                qualified_name: "CONST_VAL".to_string(),
                kind: SymbolKind::Const,
                lang: Language::Rust,
                file: "src/lib.rs".to_string(),
                span: Span {
                    start_line: 3,
                    end_line: 3,
                },
                visibility: Visibility::Public,
                is_test: false,
                is_entrypoint: false,
                is_dynamic_candidate: false,
                is_generated: false,
                package_or_module: "lib".to_string(),
            },
            total_impacted: 2,
            by_language: BTreeMap::from([("rust".to_string(), 2)]),
            impacts: vec![
                ImpactItem {
                    hop: 1,
                    direction: "caller".to_string(),
                    symbol: "multi_fn".to_string(),
                    file: "src/app.rs".to_string(),
                    lang: Language::Rust,
                    span: Span {
                        start_line: 10,
                        end_line: 24,
                    },
                    edge_kind: EdgeKind::Calls,
                    confidence: Confidence::Resolved,
                    cross_lang: false,
                    via_bridge: None,
                    is_test: false,
                },
                ImpactItem {
                    hop: 1,
                    direction: "caller".to_string(),
                    symbol: "ONE_LINE".to_string(),
                    file: "src/app.rs".to_string(),
                    lang: Language::Rust,
                    span: Span {
                        start_line: 5,
                        end_line: 5,
                    },
                    edge_kind: EdgeKind::TypeRef,
                    confidence: Confidence::Resolved,
                    cross_lang: false,
                    via_bridge: None,
                    is_test: false,
                },
            ],
        };

        let md = render_blast(&report, Format::Md, 100).unwrap();
        assert!(md.contains("## Blast Radius: `CONST_VAL` (rust — `src/lib.rs:3`)"));
        assert!(md.contains("| 1 | caller | rust | `multi_fn` | `src/app.rs:10-24` |"));
        assert!(md.contains("| 1 | caller | rust | `ONE_LINE` | `src/app.rs:5` |"));

        let md_limited = render_blast(&report, Format::Md, 1).unwrap();
        assert!(md_limited.contains("multi_fn"));
        assert!(!md_limited.contains("ONE_LINE"));
        assert!(md_limited.contains("Showing 1 of 2 impacted symbols"));
    }

    #[test]
    fn render_dead_md_uses_ranges_for_multiline_only() {
        let report = DeadReport {
            total_symbols: 2,
            total_dead: 2,
            unreferenced: 2,
            unreachable_clusters: 0,
            symbols: vec![
                DeadSymbol {
                    symbol: "unused_multi".to_string(),
                    kind: SymbolKind::Function,
                    lang: Language::Rust,
                    file: "src/dead.rs".to_string(),
                    span: Span {
                        start_line: 14,
                        end_line: 32,
                    },
                    reason: "unreferenced".to_string(),
                    confidence: Confidence::Resolved,
                },
                DeadSymbol {
                    symbol: "unused_one".to_string(),
                    kind: SymbolKind::Const,
                    lang: Language::Rust,
                    file: "src/dead.rs".to_string(),
                    span: Span {
                        start_line: 2,
                        end_line: 2,
                    },
                    reason: "unreferenced".to_string(),
                    confidence: Confidence::Resolved,
                },
            ],
        };

        let md = render_dead(&report, Format::Md, 100).unwrap();
        assert!(md.contains("| rust | `unused_multi` | Function | `src/dead.rs:14-32` |"));
        assert!(md.contains("| rust | `unused_one` | Const | `src/dead.rs:2` |"));
    }

    #[test]
    fn render_similar_md_uses_ranges_for_multiline_only() {
        let pairs = vec![SimilarPair {
            score: 0.95,
            match_kind: "near-ir".to_string(),
            symbol_a: "fn_a".to_string(),
            file_a: "src/a.rs".to_string(),
            lang_a: Language::Rust,
            span_a: Span {
                start_line: 1,
                end_line: 18,
            },
            symbol_b: "fn_b".to_string(),
            file_b: "src/b.rs".to_string(),
            lang_b: Language::Rust,
            span_b: Span {
                start_line: 7,
                end_line: 7,
            },
            ir_nodes_a: 15,
            ir_nodes_b: 15,
            reason: "structural IR match".to_string(),
        }];

        let md = render_similar(&pairs, Format::Md).unwrap();
        assert!(md.contains("`fn_a` (`src/a.rs:1-18`) | `fn_b` (`src/b.rs:7`)"));
    }
}
