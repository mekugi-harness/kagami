use crate::model::{
    BridgeKind, BridgeRole, Confidence, Edge, EdgeKind, FileExtract, Language, Symbol, SymbolKind,
};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
struct Member<'a> {
    id: &'a str,
    lang: Language,
    file: &'a str,
    role: BridgeRole,
    line: usize,
    confidence: Confidence,
}

pub fn materialize_bridges(
    extracts: &[FileExtract],
    symbols: &HashMap<String, Symbol>,
    edges: &mut Vec<Edge>,
) {
    // Group bridge hints by (BridgeKind, normalized key)
    let mut groups: HashMap<_, Vec<Member<'_>>> = HashMap::new();

    for ext in extracts {
        for hint in &ext.bridges {
            if !symbols.contains_key(&hint.from_symbol_id) {
                continue;
            }
            let norm_key = normalize_bridge_key(hint.bridge_kind, &hint.key);
            if norm_key.is_empty() {
                continue;
            }
            groups
                .entry((hint.bridge_kind, norm_key))
                .or_default()
                .push(Member {
                    id: &hint.from_symbol_id,
                    lang: ext.lang,
                    file: &ext.file,
                    role: hint.role,
                    line: hint.line,
                    confidence: hint.confidence,
                });
        }
    }

    // Also auto-register Go/Rust binary entrypoints (main functions) as ExecTarget producers
    for sym in symbols.values() {
        if sym.is_entrypoint
            && sym.name == "main"
            && let Some((dir, _)) = sym.file.rsplit_once('/')
        {
            let producer = Member {
                id: &sym.id,
                lang: sym.lang,
                file: &sym.file,
                role: BridgeRole::Producer,
                line: sym.span.start_line,
                confidence: Confidence::Resolved,
            };
            groups
                .entry((BridgeKind::ExecTarget, dir.to_owned()))
                .or_default()
                .push(producer);
            if let Some(leaf) = dir.rsplit('/').next()
                && !matches!(leaf, "src" | "bin" | "cmd")
            {
                groups
                    .entry((BridgeKind::ExecTarget, leaf.to_owned()))
                    .or_default()
                    .push(Member {
                        confidence: Confidence::Heuristic,
                        ..producer
                    });
            }
        }
    }

    let mut seen = HashSet::new();
    for ((kind, key), mut members) in groups {
        // Count non-Markdown (code) members separately so heavy documentation mentions
        // never push a bridge group past the cutoff and suppress code-to-code edges.
        let code_members = members
            .iter()
            .filter(|member| member.lang != Language::Markdown)
            .count();
        if code_members > 64 {
            continue;
        }
        // Drop capped Markdown consumers BEFORE the nested pair loop to avoid O(M^2) scans.
        if members.len() - code_members > 64 {
            members.retain(|member| member.lang != Language::Markdown);
        }
        if members.len() < 2 {
            continue;
        }
        // Wire and environment bridges are cross-language; exec targets may share a language.
        let edge_kind = match kind {
            BridgeKind::WireContract => EdgeKind::WireRpc,
            BridgeKind::ExecTarget => EdgeKind::CliExec,
            BridgeKind::EnvKey => EdgeKind::EnvRef,
        };
        let bridge_label = format!("{:?}:{}", kind, key);

        for from in members.iter().filter(|m| m.role != BridgeRole::Producer) {
            for to in members.iter().filter(|m| m.role != BridgeRole::Consumer) {
                let cross_lang = from.lang != to.lang;
                if from.id == to.id || (!cross_lang && kind != BridgeKind::ExecTarget) {
                    continue;
                }
                if seen.insert((from.id, to.id, edge_kind)) {
                    edges.push(Edge {
                        from: from.id.to_owned(),
                        to: to.id.to_owned(),
                        kind: edge_kind,
                        confidence: from.confidence.min(to.confidence),
                        file: from.file.to_owned(),
                        line: from.line,
                        cross_lang,
                        via_bridge: Some(bridge_label.clone()),
                    });
                }
            }
        }
    }
}

fn normalize_bridge_key(kind: BridgeKind, raw: &str) -> String {
    let t = raw.trim();
    match kind {
        BridgeKind::WireContract => t.to_string(),
        BridgeKind::ExecTarget => t.trim_start_matches("./").to_string(),
        BridgeKind::EnvKey => t.to_string(),
    }
}

pub fn is_virtual_kind(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::WireContract | SymbolKind::ExecTarget | SymbolKind::EnvKey
    )
}
