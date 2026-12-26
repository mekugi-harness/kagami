use super::{
    Cause, DeadExclusion, DeadOptions, DeadScope, dead_reason, eligible_finding, mark_snapshot,
};
use crate::cache::GraphSnapshot;
use crate::graph::blast::{exact_symbol_match, format_symbol_not_found, snapshot_file_symbols};
use crate::model::{Confidence, EdgeKind, Language, Symbol};
use anyhow::{Result, bail};
use rustc_hash::FxHashMap;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct DeadExplanation {
    pub target: Symbol,
    pub scope: DeadScope,
    #[serde(flatten)]
    pub status: ExplanationStatus,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExplanationStatus {
    Live {
        steps: Vec<ProofStep>,
    },
    Dead {
        reason: &'static str,
        confidence: Confidence,
    },
    Excluded {
        reason: DeadExclusion,
    },
}

#[derive(Debug, Serialize)]
pub struct ProofStep {
    pub symbol: Symbol,
    #[serde(flatten)]
    pub evidence: Evidence,
}

/// References to earlier steps are one-based. An implementation needs
/// evidence for both the receiver and the interface.
#[derive(Debug, Serialize)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum Evidence {
    Root {
        reason: &'static str,
    },
    Edge {
        from: usize,
        edge_kind: EdgeKind,
        confidence: Confidence,
        file: String,
        line: u32,
        cross_lang: bool,
        via_bridge: Option<String>,
    },
    Markdown {
        from: usize,
    },
    GoBuildSibling {
        from: usize,
    },
    Implementation {
        receiver: usize,
        interface: usize,
    },
}

pub(in crate::graph) fn explain_snapshot(
    snap: &GraphSnapshot,
    field_groups: &[Vec<u32>],
    file: &str,
    query: &str,
    opts: &DeadOptions,
) -> Result<DeadExplanation> {
    let file = file.trim_start_matches("./").replace('\\', "/");
    let candidates = snapshot_file_symbols(snap, &file)?;
    let query = query.trim();
    let is_md = candidates
        .first()
        .is_some_and(|(_, s)| s.lang == Language::Markdown);
    let matches_name = exact_symbol_match(query, is_md);
    let mut matches = candidates.iter().filter(|(_, s)| matches_name(s));
    let Some(&(idx, target)) = matches.next() else {
        let symbols: Vec<_> = candidates.iter().map(|(_, s)| *s).collect();
        bail!("{}", format_symbol_not_found(query, &file, &symbols));
    };
    if let Some((_, other)) = matches.next() {
        bail!(
            "ambiguous symbol '{query}' in '{file}' (matches '{}' and '{}'); use a qualified name",
            target.qualified_name,
            other.qualified_name
        );
    }
    let idx = idx as usize;
    let mut trace = Vec::new();
    let reachability = mark_snapshot(snap, field_groups, opts, Some(&mut trace));
    let status = if opts.scope == DeadScope::Prod && target.is_test {
        ExplanationStatus::Excluded {
            reason: DeadExclusion::TestScope,
        }
    } else if reachability.live[idx] {
        ExplanationStatus::Live {
            steps: proof(snap, idx, trace),
        }
    } else {
        let finding =
            eligible_finding(target, opts, reachability.uncertain[idx]).and_then(|confidence| {
                dead_reason(reachability.caller_counts[idx], opts)
                    .map(|reason| (reason, confidence))
            });
        match finding {
            Ok((reason, confidence)) => ExplanationStatus::Dead { reason, confidence },
            Err(reason) => ExplanationStatus::Excluded { reason },
        }
    };
    Ok(DeadExplanation {
        target: target.clone(),
        scope: opts.scope,
        status,
    })
}

fn proof(snap: &GraphSnapshot, target: usize, mut trace: Vec<(usize, Cause)>) -> Vec<ProofStep> {
    // Every cause precedes its effect. Walk backwards once to retain just
    // the evidence for this target, including shared prerequisites once.
    let mut numbers = FxHashMap::default();
    numbers.insert(target, 0);
    for (idx, cause) in trace.iter().rev() {
        if !numbers.contains_key(idx) {
            continue;
        }
        match *cause {
            Cause::Root(_) => {}
            Cause::Edge(i) => {
                numbers.insert(snap.edges[i].from as usize, 0);
            }
            Cause::GoBuildSibling(from) | Cause::Markdown(from) => {
                numbers.insert(from, 0);
            }
            Cause::Implementation {
                receiver,
                interface,
            } => {
                numbers.insert(receiver, 0);
                numbers.insert(interface, 0);
            }
        }
    }
    trace.retain(|(idx, _)| numbers.contains_key(idx));
    trace
        .into_iter()
        .enumerate()
        .map(|(i, (idx, cause))| {
            numbers.insert(idx, i + 1);
            let evidence = match cause {
                Cause::Root(reason) => Evidence::Root { reason },
                Cause::Markdown(from) => Evidence::Markdown {
                    from: numbers[&from],
                },
                Cause::GoBuildSibling(from) => Evidence::GoBuildSibling {
                    from: numbers[&from],
                },
                Cause::Implementation {
                    receiver,
                    interface,
                } => Evidence::Implementation {
                    receiver: numbers[&receiver],
                    interface: numbers[&interface],
                },
                Cause::Edge(i) => {
                    let edge = &snap.edges[i];
                    Evidence::Edge {
                        from: numbers[&(edge.from as usize)],
                        edge_kind: edge.kind,
                        confidence: edge.confidence,
                        file: snap.files[edge.file_idx as usize].clone(),
                        line: edge.line,
                        cross_lang: edge.cross_lang,
                        via_bridge: edge.via_bridge.map(|b| snap.bridges[b as usize].clone()),
                    }
                }
            };
            ProofStep {
                symbol: snap.symbols[idx].clone(),
                evidence,
            }
        })
        .collect()
}
