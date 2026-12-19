#[cfg(feature = "cli")]
use kagami::config::MarkdownConfig;
use kagami::config::{KagamiConfig, build_path_filter, load_allowlist};
use kagami::graph::CodeGraph;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead, analyze_dead_snapshot};
use kagami::ir::similar::{SimilarOptions, find_similar_all};
use kagami::model::{Confidence, EdgeKind, Language, SymbolKind};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
#[cfg(feature = "cli")]
use std::process::Command;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

#[test]
fn test_markdown_symbols_slugs_and_no_fence_symbol_pollution() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "docs/guide.md",
        r#"# Getting Started

Intro paragraph before first subheading.

## Setup

First setup section.

### Details

Nested details.

## Setup

Duplicate heading should get -1 suffix.

```rust
pub fn phantom_doc_fn() -> i32 {
    42
}
```
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].lang, Language::Markdown);

    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();

    assert!(
        !graph.symbols.values().any(|s| s.name == "phantom_doc_fn"),
        "fenced code declaration must never be registered as a repo symbol"
    );
    let doc = graph
        .symbols
        .values()
        .find(|s| s.kind == SymbolKind::Document && s.file == "docs/guide.md")
        .expect("Document symbol expected");
    assert_eq!(doc.name, "<doc>");
    assert_eq!(doc.qualified_name, "docs/guide.md");

    let slugs: HashSet<&str> = graph
        .symbols
        .values()
        .filter(|s| s.kind == SymbolKind::Section)
        .map(|s| s.name.as_str())
        .collect();
    assert!(slugs.contains("getting-started"), "slugs: {:?}", slugs);
    assert!(slugs.contains("setup"), "slugs: {:?}", slugs);
    assert!(slugs.contains("details"), "slugs: {:?}", slugs);
    assert!(
        slugs.contains("setup-1"),
        "duplicate slug -1 expected: {:?}",
        slugs
    );
}

#[test]
fn test_markdown_forward_linking_tiers_and_file_anchor_no_fanout() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "src/engine.rs",
        r#"pub fn compute_score(x: i32) -> i32 {
    x + 1
}

pub fn unrelated_sibling(y: i32) -> i32 {
    y * 2
}

pub struct EngineState;

impl EngineState {
    pub fn reset_state(&mut self) {}
}

pub fn main() {
    let _ = compute_score(1);
    let _ = unrelated_sibling(2);
    let mut s = EngineState;
    s.reset_state();
}
"#,
    );
    write_file(root, "justfile", "deploy:\n    echo deploying\n");
    write_file(
        root,
        "README.md",
        r#"---
covers:
  - src/engine.rs::EngineState
related: [docs/arch.md]
---
# Overview

See [Architecture](docs/arch.md#design) and [engine.rs](src/engine.rs) and [compute](src/engine.rs#L1-L3).
Also [external](https://example.com/foo) is ignored.

## CLI & Ops

Run `just deploy` or `EngineState::reset_state()` or `compute_score`.
Plain words like `main`, `run`, `test`, `json` should not falsely link via bare-ident gate.

<!-- kagami:ref docs/arch.md -->
"#,
    );
    write_file(
        root,
        "docs/arch.md",
        r#"# Architecture

## Design

References `src/engine.rs:1` and `compute_score`.

```rust
fn snippet_local() {
    let _ = compute_score(10);
}
```

```rust,ignore
fn ignored_block() {
    let _ = unrelated_sibling(99);
}
```
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();

    let blast_compute = analyze_blast_radius(
        &graph,
        "src/engine.rs",
        "compute_score",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let md_callers: Vec<&str> = blast_compute
        .impacts
        .iter()
        .filter(|i| i.lang == Language::Markdown)
        .map(|i| i.symbol.as_str())
        .collect();
    assert!(
        md_callers.contains(&"README.md#overview"),
        "expected README.md#overview caller, got {:?}",
        md_callers
    );
    assert!(
        md_callers.contains(&"docs/arch.md#design"),
        "expected docs/arch.md#design caller, got {:?}",
        md_callers
    );

    let blast_sib = analyze_blast_radius(
        &graph,
        "src/engine.rs",
        "unrelated_sibling",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let file_ref_item = blast_sib
        .impacts
        .iter()
        .find(|i| i.via_bridge.as_deref() == Some("FileRef:src/engine.rs"))
        .expect("expected FileRef:src/engine.rs impact");
    assert_eq!(file_ref_item.hop, 1);
    assert_eq!(file_ref_item.edge_kind, EdgeKind::DocRef);
    assert!(
        !blast_sib
            .impacts
            .iter()
            .any(|i| i.symbol == "docs/arch.md#design"),
        "rust,ignore fence must be skipped: {:?}",
        blast_sib.impacts
    );

    let blast_no_docs = analyze_blast_radius(
        &graph,
        "src/engine.rs",
        "compute_score",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: false,
        },
    )
    .unwrap();
    assert!(
        !blast_no_docs
            .impacts
            .iter()
            .any(|i| i.lang == Language::Markdown),
        "--no-docs must exclude Markdown impacts"
    );

    let blast_readme = analyze_blast_radius(
        &graph,
        "README.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callees,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let readme_callees: Vec<&str> = blast_readme
        .impacts
        .iter()
        .map(|i| i.symbol.as_str())
        .collect();
    assert!(
        readme_callees.contains(&"deploy"),
        "expected just deploy callee: {:?}",
        readme_callees
    );
    assert!(
        readme_callees.contains(&"EngineState"),
        "expected frontmatter EngineState: {:?}",
        readme_callees
    );
    assert!(
        readme_callees.contains(&"docs/arch.md#design"),
        "expected docs/arch.md#design: {:?}",
        readme_callees
    );
}

#[test]
fn test_rust_markdown_imports_follow_macro_tokens() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write_file(
        root,
        "src/main.rs",
        r##"mod include_str {
    pub use std::format;
}

#[doc = include_str!(
    "../docs/attribute.md",
)]
fn main() {
    let _ = std::r#include_str!("../docs/usage (CLI).md");
    let _ = include_bytes![
        /* path */ r#"../docs/bytes.markdown"#,
    ];
    println!("{}", include_str!("../docs/nested.md"));
    let _ = include_str::format!("../docs/unused.md");
    // include_str!("../docs/comment.md")
    let _ = r#"include_bytes!("../docs/string.md")"#;
}
"##,
    );
    let embedded = [
        "docs/attribute.md",
        "docs/usage (CLI).md",
        "docs/bytes.markdown",
        "docs/nested.md",
    ];
    let unused = ["docs/comment.md", "docs/string.md", "docs/unused.md"];
    for path in embedded.into_iter().chain(unused) {
        write_file(root, path, "# Guide\n");
    }

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();
    let blast = analyze_blast_radius(
        &graph,
        "src/main.rs",
        "main",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callees,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let imports: HashSet<_> = blast
        .impacts
        .iter()
        .filter(|i| i.edge_kind == EdgeKind::Imports && i.confidence == Confidence::Exact)
        .map(|i| i.file.as_str())
        .collect();
    assert_eq!(imports, HashSet::from(embedded));

    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            kinds: DeadKinds::Docs,
            ..Default::default()
        },
    );
    let orphans: HashSet<_> = dead
        .symbols
        .iter()
        .filter(|s| s.reason == "unreferenced")
        .map(|s| s.symbol.as_str())
        .collect();
    assert_eq!(orphans, HashSet::from(unused));
}

#[test]
fn test_dead_non_interference_broken_links_stale_refs_and_reverse_imports() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "src/main.rs",
        r#"const EMBEDDED: &str = include_str!("../docs/embedded.md");

fn main() {
    println!("{}", EMBEDDED);
}

fn dead_helper_fn() -> i32 {
    99
}
"#,
    );
    write_file(
        root,
        "docs/embedded.md",
        "# Embedded Doc\n\nKept alive by Rust include_str!.\n",
    );
    write_file(
        root,
        "README.md",
        r#"# Project

See [missing](docs/does-not-exist.md), [bad anchor](docs/embedded.md#no-such-heading),
and [out of range](src/main.rs#L999).

Also mentions `dead_helper_fn` which is dead code!
"#,
    );
    write_file(
        root,
        "docs/orphan.md",
        "# Orphan Doc\n\nNobody links to this document.\n",
    );
    write_file(
        root,
        "docs/cycle_a.md",
        "# Cycle A\n\nSee [B](cycle_b.md).\n",
    );
    write_file(
        root,
        "docs/cycle_b.md",
        "# Cycle B\n\nSee [A](cycle_a.md).\n",
    );
    write_file(
        root,
        "skills/my-skill/SKILL.md",
        "# My Skill\n\nLive root by convention.\n",
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown)
        .expect("cached snapshot should exist");

    let code_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: None,
        allowlist: load_allowlist(root, None),
        include_clusters: true,
        path_filter: build_path_filter(&[]).unwrap(),
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Callables,
    };
    for rep in [
        analyze_dead(&graph, &code_opts),
        analyze_dead_snapshot(&snap, &code_opts),
    ] {
        let names: Vec<&str> = rep.symbols.iter().map(|s| s.symbol.as_str()).collect();
        assert!(
            names.contains(&"dead_helper_fn"),
            "stale doc ref must NEVER keep dead_helper_fn alive: {:?}",
            names
        );
        assert!(
            !rep.symbols.iter().any(|s| s.lang == Language::Markdown),
            "default callables kinds must not include Markdown findings"
        );
    }

    let doc_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };
    for rep in [
        analyze_dead(&graph, &doc_opts),
        analyze_dead_snapshot(&snap, &doc_opts),
    ] {
        let items: Vec<(&str, &str, Confidence)> = rep
            .symbols
            .iter()
            .map(|s| (s.symbol.as_str(), s.reason.as_str(), s.confidence))
            .collect();
        assert!(
            items
                .iter()
                .any(|(sym, r, _)| *sym == "docs/orphan.md" && *r == "unreferenced"),
            "expected docs/orphan.md unreferenced: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(sym, r, _)| *sym == "docs/cycle_a.md" && *r == "unreachable_cluster"),
            "expected docs/cycle_a.md unreachable_cluster: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(sym, r, c)| *sym == "docs/does-not-exist.md"
                    && *r == "broken_link"
                    && *c == Confidence::Exact),
            "expected broken_link: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(sym, r, c)| *sym == "docs/embedded.md#no-such-heading"
                    && *r == "broken_anchor"
                    && *c == Confidence::Exact),
            "expected broken_anchor for missing slug: {:?}",
            items
        );
        assert!(
            items.iter().any(|(sym, r, c)| *sym == "src/main.rs#L999"
                && *r == "broken_anchor"
                && *c == Confidence::Exact),
            "expected broken_anchor for out-of-range line: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(sym, r, _)| sym.contains("dead_helper_fn") && *r == "stale_ref"),
            "expected stale_ref for dead_helper_fn: {:?}",
            items
        );
        assert!(
            !items
                .iter()
                .any(|(sym, r, _)| *sym == "docs/embedded.md" && *r == "unreferenced"),
            "docs/embedded.md must be kept live by Rust include_str!: {:?}",
            items
        );
        assert!(
            !items
                .iter()
                .any(|(sym, _, _)| *sym == "skills/my-skill/SKILL.md"),
            "SKILL.md must be a live root: {:?}",
            items
        );
    }
}

#[test]
fn test_similar_markdown_prose_bucketing_containment_and_fences() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "docs/runbook_a.md",
        r#"# Deployment Guide

## Rollout Steps

Deploy release v1.2.3 on 2026-10-01 with 4 replicas using `deploy_service` and verify health checks pass across all cluster nodes before routing production traffic.

```bash
set -euo pipefail
for svc in api worker web; do
    if test -n "$svc"; then
        echo "checking $svc"
        curl -fsS "http://localhost:8080/$svc/health"
    fi
done
```
"#,
    );
    write_file(
        root,
        "docs/runbook_b.md",
        r#"Deployment Guide
================

## Rollout Steps

Deploy release **v2.9.0** on 2026-11-30 with 12 replicas using `deploy_service` and verify
health checks pass across all cluster nodes before routing production traffic.

```bash
set -euo pipefail
for svc in api worker web; do
    if test -n "$svc"; then
        echo "checking $svc"
        curl -fsS "http://localhost:8080/$svc/health"
    fi
done
```
"#,
    );

    write_file(
        root,
        "docs/adr_1.md",
        r#"# ADR-0001

## Status
Accepted

## Context
Authentication tokens expire after fifteen minutes and require rotating refresh credentials stored inside an encrypted browser cookie jar.

## Decision
Issue short-lived JSON web tokens signed with EdDSA keys rotated weekly by the key management daemon.
"#,
    );
    write_file(
        root,
        "docs/adr_2.md",
        r#"# ADR-0002

## Status
Accepted

## Context
Parquet columnar partitions grow unevenly during high volatility trading sessions causing slow sequential disk scans during backtesting runs.

## Decision
Compact intraday tick batches into zstd-compressed row groups partitioned by exchange symbol and trading calendar month.
"#,
    );

    write_file(
        root,
        "scripts/check.sh",
        r#"#!/usr/bin/env bash
check_all() {
    set -euo pipefail
    for svc in api worker web; do
        if test -n "$svc"; then
            echo "checking $svc"
            curl -fsS "http://localhost:8080/$svc/health"
        fi
    done
}
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();

    let all_funcs: Vec<_> = graph
        .extracts
        .iter()
        .flat_map(|e| e.ir_funcs.iter().cloned())
        .collect();
    let all_docs: Vec<_> = graph
        .extracts
        .iter()
        .flat_map(|e| e.doc_units.iter().cloned())
        .collect();

    let pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.85,
            min_nodes: 8,
            cross_lang: false,
            strict_literals: false,
            limit: 50,
            langs: None,
            include_docs: true,
            ..Default::default()
        },
    );
    assert!(
        pairs.iter().any(|p| p.match_kind == "exact-md"
            && ((p.file_a == "docs/runbook_a.md" && p.file_b == "docs/runbook_b.md")
                || (p.file_a == "docs/runbook_b.md" && p.file_b == "docs/runbook_a.md"))),
        "expected exact-md match between runbook_a and runbook_b: {:?}",
        pairs
    );
    assert!(
        !pairs.iter().any(|p| p.match_kind.ends_with("-md")
            && p.symbol_a.contains('#')
            && ((p.file_a == "docs/runbook_a.md" && p.file_b == "docs/runbook_b.md")
                || (p.file_a == "docs/runbook_b.md" && p.file_b == "docs/runbook_a.md"))),
        "whole-document containment dedup should suppress child section pair: {:?}",
        pairs
    );
    assert!(
        !pairs
            .iter()
            .any(|p| p.file_a.contains("adr_") && p.file_b.contains("adr_")),
        "shared ADR heading skeleton must not produce false similarity match: {:?}",
        pairs
    );
    assert!(
        pairs.iter().any(|p| p.match_kind == "exact-doc-ir"
            && p.file_a.ends_with(".md")
            && p.file_b.ends_with(".md")),
        "expected md <-> md exact-doc-ir match: {:?}",
        pairs
    );
    assert!(
        !pairs
            .iter()
            .any(|p| p.file_a == "scripts/check.sh" || p.file_b == "scripts/check.sh"),
        "without --cross-lang, md fence must not match real code script: {:?}",
        pairs
    );

    let cross_pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.85,
            min_nodes: 8,
            cross_lang: true,
            strict_literals: false,
            limit: 50,
            langs: None,
            include_docs: true,
            ..Default::default()
        },
    );
    assert!(
        cross_pairs.iter().any(|p| (p.match_kind == "exact-doc-ir"
            || p.match_kind == "near-doc-ir")
            && (p.file_a == "scripts/check.sh" || p.file_b == "scripts/check.sh")),
        "with --cross-lang, md fence should match scripts/check.sh: {:?}",
        cross_pairs
    );

    let strict_pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.99,
            min_nodes: 8,
            cross_lang: false,
            strict_literals: true,
            limit: 50,
            langs: Some(HashSet::from([Language::Markdown])),
            include_docs: true,
            ..Default::default()
        },
    );
    assert!(
        !strict_pairs.iter().any(|p| p.match_kind == "exact-md"),
        "--strict-literals should not treat different versions/dates as exact-md: {:?}",
        strict_pairs
    );

    let no_docs_pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.85,
            min_nodes: 8,
            cross_lang: true,
            strict_literals: false,
            limit: 50,
            langs: None,
            include_docs: false,
            ..Default::default()
        },
    );
    assert!(
        no_docs_pairs.is_empty(),
        "--no-docs must exclude all markdown and doc-fence pairs: {:?}",
        no_docs_pairs
    );
}

#[cfg(feature = "cli")]
#[test]
fn test_cli_markdown_flags_and_config_cache_invalidation() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(root, "README.md", "# Home\n\nSee [Guide](docs/guide.md).\n");
    write_file(
        root,
        "docs/guide.md",
        "# Guide\n\n## Install\n\nInstall steps.\n",
    );
    write_file(
        root,
        "docs/extra_root.md",
        "# Extra Root\n\nInitially orphaned until configured in .kagami.toml.\n",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    let out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "blast-radius",
            "README.md",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["target"]["name"], "<doc>");
    assert_eq!(json["target"]["file"], "README.md");

    let out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "dead",
            "--lang",
            "md",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dead_json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let syms = dead_json["symbols"].as_array().unwrap();
    assert!(
        syms.iter().any(|s| s["symbol"] == "docs/extra_root.md"),
        "expected docs/extra_root.md unreferenced: {:?}",
        syms
    );

    write_file(
        root,
        ".kagami.toml",
        "[markdown]\nroots = [\"docs/extra_root.md\"]\n",
    );
    let out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "dead",
            "--lang",
            "md",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let dead_json2: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        dead_json2["total_dead"], 0,
        "after configuring [markdown].roots, cache should invalidate and extra_root.md should be live: {}",
        dead_json2
    );

    let def = MarkdownConfig::default();
    assert!(def.frontmatter_ref_keys.contains(&"covers".to_string()));
    assert!(def.ignore_fence_tags.contains(&"ignore".to_string()));
}

#[test]
fn test_reverse_imports_go_ts_svelte_bash_and_section_subsection_scoping() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(
        root,
        "pkg/doc.go",
        "package pkg\n\nimport _ \"embed\"\n\n//go:embed embedded_go.md\nvar GoDoc string\n\nfunc main() { _ = GoDoc }\n",
    );
    write_file(root, "pkg/embedded_go.md", "# Go Embedded\n\nUsed by Go.\n");

    write_file(
        root,
        "web/App.svelte",
        "<script lang=\"ts\">\nimport helpMd from './help.md?raw';\nconsole.log(helpMd);\n</script>\n<div>{helpMd}</div>\n",
    );
    write_file(root, "web/help.md", "# Help\n\nUsed by Svelte.\n");

    write_file(
        root,
        "scripts/print_doc.sh",
        "#!/usr/bin/env bash\ncat docs/cli_note.md\n",
    );
    write_file(root, "docs/cli_note.md", "# CLI Note\n\nUsed by bash.\n");

    write_file(
        root,
        "README.md",
        r#"# Main Title

## Parent Section

Links to [Go Doc](pkg/embedded_go.md).

### Child Subsection

Links to [Help](web/help.md).

## Sibling Section

Links to [CLI Note](docs/cli_note.md).
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();

    // Reverse imports: Go, Svelte, Bash keep their Markdown docs live even without README links
    let blast_go_md = analyze_blast_radius(
        &graph,
        "pkg/embedded_go.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        blast_go_md
            .impacts
            .iter()
            .any(|i| i.lang == Language::Go && i.edge_kind == EdgeKind::Imports),
        "expected Go //go:embed Imports caller: {:?}",
        blast_go_md.impacts
    );

    let blast_svelte_md = analyze_blast_radius(
        &graph,
        "web/help.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        blast_svelte_md
            .impacts
            .iter()
            .any(|i| i.lang == Language::Svelte && i.edge_kind == EdgeKind::Imports),
        "expected Svelte .md?raw Imports caller: {:?}",
        blast_svelte_md.impacts
    );

    let blast_bash_md = analyze_blast_radius(
        &graph,
        "docs/cli_note.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        blast_bash_md
            .impacts
            .iter()
            .any(|i| i.lang == Language::Bash && i.edge_kind == EdgeKind::Imports),
        "expected Bash .md arg Imports caller: {:?}",
        blast_bash_md.impacts
    );

    // Heading-text lookup + subsection scoping: querying "Parent Section" includes Child Subsection's
    // link (web/help.md) but NOT Sibling Section's link (docs/cli_note.md)!
    let blast_parent = analyze_blast_radius(
        &graph,
        "README.md",
        "Parent Section",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callees,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let callees: Vec<&str> = blast_parent
        .impacts
        .iter()
        .map(|i| i.symbol.as_str())
        .collect();
    assert!(
        callees.contains(&"pkg/embedded_go.md"),
        "expected parent link: {:?}",
        callees
    );
    assert!(
        callees.contains(&"web/help.md"),
        "expected child subsection link: {:?}",
        callees
    );
    assert!(
        !callees.contains(&"docs/cli_note.md"),
        "sibling section link must NOT leak into Parent Section: {:?}",
        callees
    );
}

#[test]
fn test_pr21_review_regressions() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Transitive doc containment + exact path preference + unknown anchor rejection
    write_file(
        root,
        "src/setup.rs",
        "pub fn init_setup() -> i32 {\n    1\n}\n",
    );
    write_file(
        root,
        "README.md",
        "# Root\n\nSee [Guide](docs/guide.md) and [Café](docs/guide.md#caf%C3%A9).\n",
    );
    write_file(
        root,
        "docs/guide.md",
        r#"# Guide

## Setup

Calls [init]( ../src/setup.rs#L1 ).

## Setup

Second setup.

## Setup-1

Explicit setup-1 heading must not collide with second Setup.

## Café

Unicode heading.

## Install Linux

Only linux section exists.
"#,
    );
    write_file(root, "docs/index.md", "# Root Index\n");
    write_file(root, "packages/app/docs/index.md", "# Package Index\n");

    // 2. TS re-export module importing Markdown
    write_file(root, "web/help_doc.md", "# Help Doc\n");
    write_file(
        root,
        "web/help.ts",
        "import help from './help_doc.md?raw';\nexport default help;\n",
    );

    // 3. TS fenced named import + statement-only TS fences for similar
    write_file(
        root,
        "web/client.ts",
        "export function buildClient(url: string) { return url; }\n",
    );
    write_file(
        root,
        "docs/example_a.md",
        r#"# Example A

```ts
import { buildClient } from "../web/client";
const endpoint = "https://api.example.com";
const client = buildClient(endpoint);
if (client) {
    console.log(client);
}
```
"#,
    );
    write_file(
        root,
        "docs/example_b.md",
        r#"# Example B

```ts
import { buildClient } from "../web/client";
const endpoint = "https://api.example.com";
const client = buildClient(endpoint);
if (client) {
    console.log(client);
}
```
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_with_config(root, &files, false, &cfg.markdown).unwrap();

    // Transitive callers at depth 2: init_setup <- docs/guide.md#setup <- README.md#root
    let callers = analyze_blast_radius(
        &graph,
        "src/setup.rs",
        "init_setup",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let caller_syms: Vec<&str> = callers.impacts.iter().map(|i| i.symbol.as_str()).collect();
    assert!(
        caller_syms.contains(&"docs/guide.md#setup"),
        "callers: {:?}",
        caller_syms
    );
    assert!(
        caller_syms.contains(&"README.md#root"),
        "transitive README caller missing: {:?}",
        caller_syms
    );

    // Transitive callees at depth 2: README.md -> docs/guide.md -> init_setup
    let callees = analyze_blast_radius(
        &graph,
        "README.md",
        "<doc>",
        &BlastOptions {
            depth: 2,
            direction: Direction::Callees,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    let callee_syms: Vec<&str> = callees.impacts.iter().map(|i| i.symbol.as_str()).collect();
    assert!(
        callee_syms.contains(&"init_setup"),
        "transitive callee init_setup missing: {:?}",
        callee_syms
    );

    // Duplicate heading collision avoidance: Setup, Setup, Setup-1 must produce 3 distinct slugs
    let guide_slugs: Vec<&str> = graph
        .symbols
        .values()
        .filter(|s| s.file == "docs/guide.md" && s.kind == SymbolKind::Section)
        .map(|s| s.name.as_str())
        .collect();
    let unique_slugs: HashSet<&str> = guide_slugs.iter().copied().collect();
    assert_eq!(
        guide_slugs.len(),
        unique_slugs.len(),
        "colliding slugs: {:?}",
        guide_slugs
    );
    assert!(unique_slugs.contains("setup") && unique_slugs.contains("setup-1"));

    // Percent-encoded #caf%C3%A9 must NOT be reported as broken_anchor
    assert!(
        !graph
            .unresolved_doc_links
            .iter()
            .any(|l| l.target.contains("caf")),
        "encoded #caf%C3%A9 should resolve: {:?}",
        graph.unresolved_doc_links
    );

    // Exact path preference: docs/index.md must select docs/index.md, NOT packages/app/docs/index.md
    let idx_report = analyze_blast_radius(
        &graph,
        "docs/index.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Both,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert_eq!(idx_report.target.file, "docs/index.md");

    // Unknown anchor #install must fail instead of substring-matching #install-linux
    let missing_anchor = analyze_blast_radius(
        &graph,
        "docs/guide.md",
        "#install",
        &BlastOptions {
            depth: 1,
            direction: Direction::Both,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    );
    assert!(
        missing_anchor.is_err(),
        "unknown #install anchor must error"
    );

    // TS import-and-re-export module keeps web/help_doc.md linked
    let help_callers = analyze_blast_radius(
        &graph,
        "web/help_doc.md",
        "<doc>",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        help_callers
            .impacts
            .iter()
            .any(|i| i.file == "web/help.ts" && i.edge_kind == EdgeKind::Imports),
        "expected web/help.ts Imports caller: {:?}",
        help_callers.impacts
    );

    // TS fenced named import resolves to buildClient
    let client_callers = analyze_blast_radius(
        &graph,
        "web/client.ts",
        "buildClient",
        &BlastOptions {
            depth: 1,
            direction: Direction::Callers,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap();
    assert!(
        client_callers
            .impacts
            .iter()
            .any(|i| i.file == "docs/example_a.md"),
        "expected docs/example_a.md fenced import caller: {:?}",
        client_callers.impacts
    );

    // Statement-only TS fences match in similar
    let all_funcs: Vec<_> = graph
        .extracts
        .iter()
        .flat_map(|e| e.ir_funcs.iter().cloned())
        .collect();
    let all_docs: Vec<_> = graph
        .extracts
        .iter()
        .flat_map(|e| e.doc_units.iter().cloned())
        .collect();
    let pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.85,
            min_nodes: 4,
            cross_lang: false,
            strict_literals: false,
            limit: 20,
            langs: None,
            include_docs: true,
            ..Default::default()
        },
    );
    assert!(
        pairs.iter().any(|p| p.match_kind == "exact-doc-ir"
            && ((p.file_a == "docs/example_a.md" && p.file_b == "docs/example_b.md")
                || (p.file_a == "docs/example_b.md" && p.file_b == "docs/example_a.md"))),
        "expected statement-only TS fences to match: {:?}",
        pairs
    );
}

#[test]
fn test_warm_cache_invalidation_on_unindexed_asset_and_package_marker() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    write_file(root, "README.md", "# Root\n\nSee [Diagram](diagram.svg).\n");
    write_file(root, "packages/ui/README.md", "# UI Package\n");

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let doc_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };

    // Initial cold build: diagram.svg missing (broken_link), packages/ui/README.md orphaned
    let g1 = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let r1 = analyze_dead(&g1, &doc_opts);
    assert!(
        r1.symbols
            .iter()
            .any(|s| s.symbol == "diagram.svg" && s.reason == "broken_link")
    );
    assert!(
        r1.symbols
            .iter()
            .any(|s| s.symbol == "packages/ui/README.md" && s.reason == "unreferenced")
    );

    // 1. Create diagram.svg alone -> warm cache MUST invalidate and broken_link disappears,
    //    while packages/ui/README.md is still orphaned.
    write_file(root, "diagram.svg", "<svg/>");
    assert!(
        CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown).is_none(),
        "snapshot cache must invalidate when unindexed asset is created"
    );
    let g2 = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let r2 = analyze_dead(&g2, &doc_opts);
    assert!(!r2.symbols.iter().any(|s| s.symbol == "diagram.svg"));
    assert!(
        r2.symbols
            .iter()
            .any(|s| s.symbol == "packages/ui/README.md" && s.reason == "unreferenced")
    );

    // 2. Create packages/ui/package.json independently -> warm cache MUST invalidate on its own!
    write_file(root, "packages/ui/package.json", "{}");
    assert!(
        CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown).is_none(),
        "snapshot cache must invalidate when package marker is created"
    );
    let g3 = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let r3 = analyze_dead(&g3, &doc_opts);
    assert_eq!(
        r3.total_dead, 0,
        "expected 0 dead after package.json created: {:?}",
        r3.symbols
    );

    // 3. Delete diagram.svg -> warm cache MUST invalidate again!
    fs::remove_file(root.join("diagram.svg")).unwrap();
    assert!(
        CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown).is_none(),
        "snapshot cache must invalidate when watched asset is deleted"
    );
}

#[test]
fn test_markdown_fp_fixes_nested_agents_pyproject_fixtures_and_test_called_stale_ref() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Nested AGENTS.md & CLAUDE.md should be live roots
    write_file(root, "subcrate/AGENTS.md", "# Subcrate Agent Rules\n");
    write_file(root, "subcrate/CLAUDE.md", "# Subcrate Claude Rules\n");

    // 2. Python package README.md beside pyproject.toml and setup.py should be live roots
    write_file(
        root,
        "sdk/py_a/pyproject.toml",
        "[project]\nname = \"py_a\"\n",
    );
    write_file(root, "sdk/py_a/README.md", "# Python SDK A\n");
    write_file(root, "sdk/py_b/setup.py", "from setuptools import setup\n");
    write_file(root, "sdk/py_b/README.md", "# Python SDK B\n");

    // 3. Test fixture markdown should be marked is_test and excluded from dead --kinds docs (prod)
    write_file(
        root,
        "crate/tests/fixtures/expected.md",
        "# Fixture Output\n",
    );

    // 4. Test-called public helper vs truly dead helper
    write_file(
        root,
        "src/lib.rs",
        r#"pub fn test_helper_api() -> i32 {
    42
}

pub fn truly_dead_api() -> i32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uses_helper() {
        assert_eq!(test_helper_api(), 42);
    }
}
"#,
    );
    write_file(
        root,
        "README.md",
        "# Docs\n\nUses `test_helper_api` (called by tests) and `truly_dead_api` (dead everywhere).\n",
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown)
        .expect("cached snapshot should exist");

    let doc_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };

    for rep in [
        analyze_dead(&graph, &doc_opts),
        analyze_dead_snapshot(&snap, &doc_opts),
    ] {
        let syms: Vec<(&str, &str)> = rep
            .symbols
            .iter()
            .map(|s| (s.symbol.as_str(), s.reason.as_str()))
            .collect();
        assert!(
            !syms.iter().any(|(s, _)| *s == "subcrate/AGENTS.md"),
            "nested AGENTS.md FP: {:?}",
            syms
        );
        assert!(
            !syms.iter().any(|(s, _)| *s == "subcrate/CLAUDE.md"),
            "nested CLAUDE.md FP: {:?}",
            syms
        );
        assert!(
            !syms.iter().any(|(s, _)| *s == "sdk/py_a/README.md"),
            "pyproject.toml README FP: {:?}",
            syms
        );
        assert!(
            !syms.iter().any(|(s, _)| *s == "sdk/py_b/README.md"),
            "setup.py README FP: {:?}",
            syms
        );
        assert!(
            !syms
                .iter()
                .any(|(s, _)| *s == "crate/tests/fixtures/expected.md"),
            "test fixture FP: {:?}",
            syms
        );
        assert!(
            !syms
                .iter()
                .any(|(s, r)| s.contains("test_helper_api") && *r == "stale_ref"),
            "test-called helper must not trigger stale_ref: {:?}",
            syms
        );
        assert!(
            syms.iter()
                .any(|(s, r)| s.contains("truly_dead_api") && *r == "stale_ref"),
            "truly dead helper must still trigger stale_ref: {:?}",
            syms
        );
    }
}

#[test]
fn test_pr22_review_regressions_test_root_propagation_fixture_scope_and_unused_test_helper() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Agent root inside tests/ must propagate liveness to linked production guide in prod scope
    write_file(
        root,
        "tests/AGENTS.md",
        "# Test Agents\n\n## Rules\n\nFollow [Testing Guide](../docs/testing-conventions.md).\n",
    );
    write_file(
        root,
        "docs/testing-conventions.md",
        "# Testing Conventions\n\nLinked only from tests/AGENTS.md.\n",
    );

    // 2. Fixture linking to an unreferenced production guide must NOT keep it live under --scope all
    write_file(
        root,
        "crate/tests/fixtures/sample.md",
        "# Fixture\n\nLinks [Orphan Prod Guide](../../../docs/orphan-prod.md).\n",
    );
    write_file(
        root,
        "docs/orphan-prod.md",
        "# Orphan Prod Guide\n\nOnly linked from a test fixture.\n",
    );

    // 3. Unused #[cfg(test)] helper calling old_api must NOT suppress stale_ref,
    //    whereas a real #[test] calling via a helper MUST suppress stale_ref.
    write_file(
        root,
        "src/lib.rs",
        r#"pub fn exercised_via_helper() -> i32 {
    1
}

pub fn only_in_unused_test_helper() -> i32 {
    2
}

pub fn gated_only_api() -> i32 {
    3
}

pub fn wasm_tested_api() -> i32 {
    4
}

pub fn cfg_attr_tested_api() -> i32 {
    5
}

#[cfg(test)]
fn unused_cfg_test_fn() -> i32 {
    gated_only_api()
}

#[wasm_bindgen_test]
fn top_level_wasm_test() {
    assert_eq!(wasm_tested_api(), 4);
}

#[cfg(test)]
#[cfg_attr(feature = "slow-tests", test)]
fn slow_cfg_attr_test() {
    assert_eq!(cfg_attr_tested_api(), 5);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn helper_used_by_test() -> i32 {
        exercised_via_helper()
    }

    fn unused_test_helper() -> i32 {
        only_in_unused_test_helper()
    }

    #[test]
    fn real_test() {
        assert_eq!(helper_used_by_test(), 1);
    }
}
"#,
    );
    write_file(
        root,
        "README.md",
        "# Home\n\nMentions `exercised_via_helper`, `only_in_unused_test_helper`, `gated_only_api`, `wasm_tested_api`, and `cfg_attr_tested_api`.\n",
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown)
        .expect("cached snapshot should exist");

    let prod_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };
    for rep in [
        analyze_dead(&graph, &prod_opts),
        analyze_dead_snapshot(&snap, &prod_opts),
    ] {
        let syms: Vec<(&str, &str)> = rep
            .symbols
            .iter()
            .map(|s| (s.symbol.as_str(), s.reason.as_str()))
            .collect();
        assert!(
            !syms
                .iter()
                .any(|(s, _)| *s == "docs/testing-conventions.md"),
            "tests/AGENTS.md must keep docs/testing-conventions.md live: {:?}",
            syms
        );
        assert!(
            !syms
                .iter()
                .any(|(s, r)| s.contains("exercised_via_helper") && *r == "stale_ref"),
            "helper reached by #[test] must suppress stale_ref: {:?}",
            syms
        );
        assert!(
            syms.iter()
                .any(|(s, r)| s.contains("only_in_unused_test_helper") && *r == "stale_ref"),
            "unused #[cfg(test)] helper must NOT suppress stale_ref: {:?}",
            syms
        );
        assert!(
            syms.iter()
                .any(|(s, r)| s.contains("gated_only_api") && *r == "stale_ref"),
            "unused #[cfg(test)] fn must NOT suppress stale_ref: {:?}",
            syms
        );
        assert!(
            !syms
                .iter()
                .any(|(s, r)| s.contains("wasm_tested_api") && *r == "stale_ref"),
            "#[wasm_bindgen_test] must suppress stale_ref: {:?}",
            syms
        );
        assert!(
            !syms
                .iter()
                .any(|(s, r)| s.contains("cfg_attr_tested_api") && *r == "stale_ref"),
            "#[cfg_attr(..., test)] must suppress stale_ref: {:?}",
            syms
        );
    }

    // Under --scope prod --no-clusters, fixture link must NOT hide docs/orphan-prod.md!
    let no_clusters_opts = DeadOptions {
        include_clusters: false,
        ..prod_opts.clone()
    };
    for rep in [
        analyze_dead(&graph, &no_clusters_opts),
        analyze_dead_snapshot(&snap, &no_clusters_opts),
    ] {
        assert!(
            rep.symbols
                .iter()
                .any(|s| s.symbol == "docs/orphan-prod.md" && s.reason == "unreferenced"),
            "fixture link must not hide docs/orphan-prod.md under --no-clusters: {:?}",
            rep.symbols
        );
    }

    // Under --scope all, fixture must NOT act as a live root keeping docs/orphan-prod.md alive
    let all_opts = DeadOptions {
        scope: DeadScope::All,
        ..prod_opts
    };
    for rep in [
        analyze_dead(&graph, &all_opts),
        analyze_dead_snapshot(&snap, &all_opts),
    ] {
        assert!(
            rep.symbols
                .iter()
                .any(|s| s.symbol == "docs/orphan-prod.md" && s.reason == "unreachable_cluster"),
            "fixture link must not keep docs/orphan-prod.md live in --scope all: {:?}",
            rep.symbols
        );
    }
}

#[test]
fn test_markdown_edge_case_fixes() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Two Rust modules with duplicate symbol names for testing:
    //    - blast-radius direct DocRef priority over FileRef
    //    - Rust fenced `use` resolution
    //    - order-independent Tier 3 backtick section scoping
    //    - frontmatter #L<n> code anchor resolution & out-of-range broken_anchor
    write_file(
        root,
        "src/alpha.rs",
        r#"pub fn shared_helper() -> i32 {
    1
}

pub fn dup_handler() -> i32 {
    shared_helper()
}

pub fn alpha_sibling() -> i32 {
    2
}
"#,
    );
    write_file(
        root,
        "src/beta.rs",
        r#"pub fn shared_helper() -> i32 {
    10
}

pub fn dup_handler() -> i32 {
    shared_helper()
}
"#,
    );

    // 2. Two Go packages with duplicate symbol names + //go:embed globs
    write_file(
        root,
        "internal/alpha/run.go",
        "package alpha\n\nfunc RunJob() int { return 1 }\n",
    );
    write_file(
        root,
        "internal/beta/run.go",
        "package beta\n\nfunc RunJob() int { return 2 }\n",
    );
    write_file(
        root,
        "pkg/embedder/embed.go",
        r#"package embedder

import "embed"

//go:embed guides/*.md all:notes/*.md
var EmbeddedDocs embed.FS

func main() {
    _ = EmbeddedDocs
}
"#,
    );
    write_file(
        root,
        "pkg/embedder/guides/one.md",
        "# Guide One\n\nEmbedded via glob.\n",
    );
    write_file(
        root,
        "pkg/embedder/guides/two.md",
        "# Guide Two\n\nEmbedded via glob.\n",
    );
    write_file(
        root,
        "pkg/embedder/guides/nested/deep.md",
        "# Deep Guide\n\nMust NOT match single-star guides/*.md.\n",
    );
    write_file(
        root,
        "pkg/embedder/notes/extra.md",
        "# Extra Note\n\nEmbedded via all: glob.\n",
    );

    // 3. Docs exercising all forward/reverse/dead edge cases
    write_file(
        root,
        "README.md",
        r#"# Home

See [Spec](docs/spec.md#both-file-and-symbol), [Fences](docs/fences.md), [Order](docs/order.md), and [Frontmatter](docs/fm.md).
"#,
    );
    write_file(
        root,
        "docs/spec.md",
        r#"# Spec

## Both File And Symbol

Links both [alpha.rs](../src/alpha.rs) and [shared_helper](../src/alpha.rs#L1-L3) in the same section.
"#,
    );
    write_file(
        root,
        "docs/fences.md",
        r#"# Fences

## Rust Use Only

```rust
use demo_crate::alpha::shared_helper;
```

## Go Import Call

```go
package example

import "example.com/app/internal/alpha"

func demo() {
    alpha.RunJob()
}
```
"#,
    );
    write_file(
        root,
        "docs/order.md",
        r#"# Order Independence

## Reversed Backticks

Calls `dup_handler` before naming `src/alpha.rs` later in the same section.
"#,
    );
    write_file(
        root,
        "docs/fm.md",
        r#"---
covers:
  - src/alpha.rs#L1-L3
  - src/alpha.rs#L999
---
# Frontmatter Line Anchors

Valid and out-of-range code line anchors in frontmatter.
"#,
    );
    write_file(
        root,
        "crate/tests/fixtures/broken_fixture.md",
        "# Fixture\n\nBroken [missing](nope.md) link inside test fixture.\n",
    );
    write_file(
        root,
        "tests/AGENTS.md",
        "# Test Agents\n\nBroken [missing-rule](missing_rule.md) link inside entrypoint.\n",
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown)
        .expect("cached snapshot should exist");

    let caller_opts = BlastOptions {
        depth: 2,
        direction: Direction::Callers,
        cross_lang: true,
        include_env: false,
        include_tests: true,
        include_docs: true,
    };

    // Fix 1: direct symbol DocRef takes priority over FileRef in the same section,
    // while unrelated sibling in src/alpha.rs still gets FileRef:src/alpha.rs,
    // and hop-2 README.md caller still propagates.
    let blast_shared =
        analyze_blast_radius(&graph, "src/alpha.rs", "shared_helper", &caller_opts).unwrap();
    let spec_impact = blast_shared
        .impacts
        .iter()
        .find(|i| i.symbol == "docs/spec.md#both-file-and-symbol")
        .expect("expected docs/spec.md#both-file-and-symbol caller");
    assert_eq!(
        spec_impact.via_bridge, None,
        "direct symbol DocRef must not be shadowed by FileRef: {:?}",
        spec_impact
    );
    assert_eq!(spec_impact.confidence, Confidence::Exact);

    let blast_sib =
        analyze_blast_radius(&graph, "src/alpha.rs", "alpha_sibling", &caller_opts).unwrap();
    let sib_spec = blast_sib
        .impacts
        .iter()
        .find(|i| i.symbol == "docs/spec.md#both-file-and-symbol")
        .expect("sibling should still receive FileRef from docs/spec.md");
    assert_eq!(sib_spec.via_bridge.as_deref(), Some("FileRef:src/alpha.rs"));
    assert!(
        blast_sib
            .impacts
            .iter()
            .any(|i| i.hop == 2 && i.file == "README.md"),
        "hop-2 DocLink caller via FileRef must still propagate: {:?}",
        blast_sib.impacts
    );

    // Fix 2: Rust fenced `use` and Go fenced `import` resolve cleanly at Resolved confidence
    let rust_fence_impact = blast_shared
        .impacts
        .iter()
        .find(|i| i.symbol == "docs/fences.md#rust-use-only")
        .expect("expected Rust fenced `use` to resolve to src/alpha.rs::shared_helper");
    assert_eq!(rust_fence_impact.confidence, Confidence::Resolved);
    let blast_beta_shared =
        analyze_blast_radius(&graph, "src/beta.rs", "shared_helper", &caller_opts).unwrap();
    assert!(
        !blast_beta_shared
            .impacts
            .iter()
            .any(|i| i.symbol == "docs/fences.md#rust-use-only"),
        "Rust fenced `use demo_crate::alpha::shared_helper` must not link to src/beta.rs"
    );

    let blast_go_alpha =
        analyze_blast_radius(&graph, "internal/alpha/run.go", "RunJob", &caller_opts).unwrap();
    let go_fence_impact = blast_go_alpha
        .impacts
        .iter()
        .find(|i| i.symbol == "docs/fences.md#go-import-call")
        .expect("expected Go fenced import call to resolve to internal/alpha/run.go::RunJob");
    assert_eq!(go_fence_impact.confidence, Confidence::Resolved);
    let blast_go_beta =
        analyze_blast_radius(&graph, "internal/beta/run.go", "RunJob", &caller_opts).unwrap();
    assert!(
        !blast_go_beta
            .impacts
            .iter()
            .any(|i| i.symbol == "docs/fences.md#go-import-call"),
        "Go fenced import call must not link to internal/beta/run.go"
    );

    // Fix 3: Order-independent Tier 3 backtick section scoping
    let blast_dup_alpha =
        analyze_blast_radius(&graph, "src/alpha.rs", "dup_handler", &caller_opts).unwrap();
    let order_impact = blast_dup_alpha
        .impacts
        .iter()
        .find(|i| i.symbol == "docs/order.md#reversed-backticks")
        .expect(
            "expected reversed backtick section scoping to resolve dup_handler -> src/alpha.rs",
        );
    assert_eq!(
        order_impact.via_bridge, None,
        "direct section-scoped DocRef must win over FileRef: {:?}",
        order_impact
    );
    assert_eq!(order_impact.confidence, Confidence::Resolved);

    // Fix 5: Tier 2 frontmatter #L<n> code anchor resolves directly to shared_helper
    let fm_impact = blast_shared
        .impacts
        .iter()
        .find(|i| i.file == "docs/fm.md")
        .expect("expected frontmatter src/alpha.rs#L1-L3 to resolve to shared_helper");
    assert_eq!(fm_impact.confidence, Confidence::Exact);
    assert_eq!(fm_impact.via_bridge, None);

    // Fix 4, 5, 6 in `dead --kinds docs`:
    // - //go:embed guides/*.md all:notes/*.md keeps one.md, two.md, extra.md alive (not nested/deep.md)
    // - frontmatter src/alpha.rs#L999 emits broken_anchor (not broken_link)
    // - fixture broken_fixture.md link is suppressed under prod, reported under all
    // - entrypoint tests/AGENTS.md broken link IS still reported under prod
    let prod_doc_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };
    for rep in [
        analyze_dead(&graph, &prod_doc_opts),
        analyze_dead_snapshot(&snap, &prod_doc_opts),
    ] {
        let items: Vec<(&str, &str, &str)> = rep
            .symbols
            .iter()
            .map(|s| (s.file.as_str(), s.symbol.as_str(), s.reason.as_str()))
            .collect();
        assert!(
            !items
                .iter()
                .any(|(_, sym, _)| *sym == "pkg/embedder/guides/one.md"
                    || *sym == "pkg/embedder/guides/two.md"
                    || *sym == "pkg/embedder/notes/extra.md"),
            "go:embed globs must keep matched docs alive: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(_, sym, r)| *sym == "pkg/embedder/guides/nested/deep.md"
                    && *r == "unreferenced"),
            "single-star guides/*.md must not match nested/deep.md: {:?}",
            items
        );
        assert!(
            items.iter().any(|(f, sym, r)| *f == "docs/fm.md"
                && *sym == "src/alpha.rs#L999"
                && *r == "broken_anchor"),
            "out-of-range frontmatter code line anchor must emit broken_anchor: {:?}",
            items
        );
        assert!(
            !items
                .iter()
                .any(|(f, _, _)| *f == "crate/tests/fixtures/broken_fixture.md"),
            "broken links in non-entrypoint test fixtures must be suppressed in prod scope: {:?}",
            items
        );
        assert!(
            items.iter().any(|(f, sym, r)| *f == "tests/AGENTS.md"
                && *sym == "missing_rule.md"
                && *r == "broken_link"),
            "broken links in entrypoint tests/AGENTS.md must still be reported in prod scope: {:?}",
            items
        );
    }

    let all_doc_opts = DeadOptions {
        scope: DeadScope::All,
        ..prod_doc_opts
    };
    for rep in [
        analyze_dead(&graph, &all_doc_opts),
        analyze_dead_snapshot(&snap, &all_doc_opts),
    ] {
        assert!(
            rep.symbols
                .iter()
                .any(|s| s.file == "crate/tests/fixtures/broken_fixture.md"
                    && s.symbol == "nope.md"
                    && s.reason == "broken_link"),
            "broken links in test fixtures should be reported under --scope all: {:?}",
            rep.symbols
        );
    }
}

#[test]
fn test_pr24_review_regressions() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    // 1. Rust crate with Cargo.toml + literal bracketed include_str!
    write_file(
        root,
        "Cargo.toml",
        "[package]\nname = \"my-crate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write_file(
        root,
        "src/lib.rs",
        r#"pub mod api;

const BRACKET_DOC: &str = include_str!("../docs/guide[1].md");

pub fn root_entry() -> &'static str {
    BRACKET_DOC
}

pub fn main() {
    let _ = root_entry();
    let _ = api::run_api();
}
"#,
    );
    write_file(
        root,
        "src/main.rs",
        "pub fn root_entry() -> &'static str {\n    \"binary\"\n}\n\nfn main() {\n    let _ = root_entry();\n}\n",
    );
    write_file(root, "src/api.rs", "pub fn run_api() -> i32 {\n    42\n}\n");
    write_file(
        root,
        "docs/guide[1].md",
        "# Bracket Guide\n\nLiterally named with brackets.\n",
    );
    write_file(
        root,
        "docs/guide1.md",
        "# Unlinked Guide 1\n\nMust NOT match Rust include_str!(\"guide[1].md\").\n",
    );

    // 2. Go module with root package + rich //go:embed patterns + nested go.mod boundary
    write_file(root, "go.mod", "module example.com/myrepo\n\ngo 1.22\n");
    write_file(
        root,
        "tools.go",
        r#"package tools

import "embed"

//go:embed all_docs chapters/chapter?.md "release notes/*.md" deep/**/intro.md
var Assets embed.FS

func LocalRootTool() int {
    _ = Assets
    return 1
}

func main() {
    _ = LocalRootTool()
}
"#,
    );
    write_file(root, "all_docs/top.md", "# Top\n");
    write_file(root, "all_docs/sub/nested.md", "# Nested\n");
    write_file(
        root,
        "all_docs/submod/go.mod",
        "module example.com/submod\n\ngo 1.22\n",
    );
    write_file(
        root,
        "all_docs/submod/module_doc.md",
        "# Submodule Doc\n\nInside a nested Go module; parent //go:embed must skip it.\n",
    );
    write_file(root, "chapters/chapter1.md", "# Chapter 1\n");
    write_file(root, "release notes/v1.md", "# Release v1\n");
    write_file(root, "notes/v1.md", "# Unrelated Notes\n");
    write_file(root, "deep/intro.md", "# Zero-level Deep Intro\n");
    write_file(root, "deep/one/intro.md", "# One-level Deep Intro\n");
    write_file(root, "deep/one/two/intro.md", "# Two-level Deep Intro\n");

    // 3. Docs testing all review regressions
    write_file(
        root,
        "README.md",
        r#"---
covers:
  - src/api.rs#L2-L0
---
# Review Regressions

Bad [reversed anchor](src/api.rs#L2-L0).

## Wrong Rust Crate

```rust
use other_crate::api::run_api;
```

## Snippet Local Rust Mod

```rust
mod api {
    pub fn run_api() -> i32 {
        0
    }
}
use api::run_api;
fn demo() {
    let _ = run_api();
}
```

## Module Relative Rust Import

```rust
use api::run_api;
```

## Root Rust Crate Item

Also mentions `src/main.rs` so section scoping would prefer `main.rs` if binary wasn't excluded.

```rust
use my_crate::root_entry;
```

## Function Local Rust Alias

```rust
fn example() {
    use my_crate::api::run_api as local_run;
    let _ = local_run();
}
```

## External Go Example

```go
package ext

import "example.com/vendor/tools"

func demo() {
    tools.LocalRootTool()
}
```

## Local Go Example

```go
package caller

import "example.com/myrepo"

func demo() {
    myrepo.LocalRootTool()
}
```
"#,
    );

    let cfg = KagamiConfig::default();
    let files = discover_files(root, &cfg.build_ignore_globset().unwrap(), None).unwrap();
    let graph = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown)
        .expect("cached snapshot should exist");

    let caller_opts = BlastOptions {
        depth: 1,
        direction: Direction::Callers,
        cross_lang: true,
        include_env: false,
        include_tests: true,
        include_docs: true,
    };

    // Wrong crate and snippet-local mod must NOT link; module-relative and function-local alias MUST link at Resolved
    let blast_api = analyze_blast_radius(&graph, "src/api.rs", "run_api", &caller_opts).unwrap();
    assert!(
        !blast_api
            .impacts
            .iter()
            .any(|i| i.symbol == "README.md#wrong-rust-crate"),
        "other_crate::api::run_api must not match local src/api.rs: {:?}",
        blast_api.impacts
    );
    assert!(
        !blast_api
            .impacts
            .iter()
            .any(|i| i.symbol == "README.md#snippet-local-rust-mod"),
        "snippet-local `mod api` must not link to repository src/api.rs: {:?}",
        blast_api.impacts
    );
    let mod_rel = blast_api
        .impacts
        .iter()
        .find(|i| i.symbol == "README.md#module-relative-rust-import")
        .expect("module-relative `use api::run_api;` must resolve to src/api.rs::run_api");
    assert_eq!(mod_rel.confidence, Confidence::Resolved);
    let fn_local = blast_api
        .impacts
        .iter()
        .find(|i| i.symbol == "README.md#function-local-rust-alias")
        .expect("function-local aliased Rust `use` must resolve to src/api.rs::run_api");
    assert_eq!(fn_local.confidence, Confidence::Resolved);

    // Root src/lib.rs export via crate name MUST link to lib.rs, NEVER to binary src/main.rs
    let blast_root =
        analyze_blast_radius(&graph, "src/lib.rs", "root_entry", &caller_opts).unwrap();
    let root_crate_impact = blast_root
        .impacts
        .iter()
        .find(|i| i.symbol == "README.md#root-rust-crate-item")
        .expect("use my_crate::root_entry must resolve to root src/lib.rs::root_entry");
    assert_eq!(root_crate_impact.confidence, Confidence::Resolved);
    let blast_main_root =
        analyze_blast_radius(&graph, "src/main.rs", "root_entry", &caller_opts).unwrap();
    assert!(
        !blast_main_root
            .impacts
            .iter()
            .any(|i| i.symbol == "README.md#root-rust-crate-item" && i.via_bridge.is_none()),
        "use my_crate::root_entry must not emit a direct DocRef to binary src/main.rs: {:?}",
        blast_main_root.impacts
    );

    // External Go import must NOT match local root package; exact local module import MUST match
    let blast_go_root =
        analyze_blast_radius(&graph, "tools.go", "LocalRootTool", &caller_opts).unwrap();
    assert!(
        !blast_go_root
            .impacts
            .iter()
            .any(|i| i.symbol == "README.md#external-go-example"),
        "external example.com/vendor/tools must not match local tools.go: {:?}",
        blast_go_root.impacts
    );
    let local_go_impact = blast_go_root
        .impacts
        .iter()
        .find(|i| i.symbol == "README.md#local-go-example")
        .expect("local example.com/myrepo import must match local tools.go");
    assert_eq!(local_go_impact.confidence, Confidence::Resolved);

    // Dead docs check: literal bracket include_str!, Go embed patterns + nested go.mod boundary,
    // and #L2-L0 broken_anchor
    let doc_opts = DeadOptions {
        scope: DeadScope::Prod,
        langs: Some(HashSet::from([Language::Markdown])),
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds: DeadKinds::Docs,
    };
    for rep in [
        analyze_dead(&graph, &doc_opts),
        analyze_dead_snapshot(&snap, &doc_opts),
    ] {
        let items: Vec<(&str, &str)> = rep
            .symbols
            .iter()
            .map(|s| (s.symbol.as_str(), s.reason.as_str()))
            .collect();

        // Literal Rust include_str!("guide[1].md") keeps guide[1].md live, NOT guide1.md
        assert!(
            !items.iter().any(|(sym, _)| *sym == "docs/guide[1].md"),
            "literal guide[1].md must be kept live: {:?}",
            items
        );
        assert!(
            items
                .iter()
                .any(|(sym, r)| *sym == "docs/guide1.md" && *r == "unreferenced"),
            "guide1.md must NOT be matched as a glob by Rust include_str!: {:?}",
            items
        );

        // Go embed patterns: all_docs/*, chapters/chapter?.md, "release notes/*.md", deep/**/intro.md
        for live_doc in [
            "all_docs/top.md",
            "all_docs/sub/nested.md",
            "chapters/chapter1.md",
            "release notes/v1.md",
            "deep/one/intro.md",
        ] {
            assert!(
                !items.iter().any(|(sym, _)| *sym == live_doc),
                "expected {} to be kept live by //go:embed: {:?}",
                live_doc,
                items
            );
        }
        for orphan_doc in [
            "all_docs/submod/module_doc.md",
            "notes/v1.md",
            "deep/intro.md",
            "deep/one/two/intro.md",
        ] {
            assert!(
                items
                    .iter()
                    .any(|(sym, r)| *sym == orphan_doc && *r == "unreferenced"),
                "expected {} to remain unreferenced: {:?}",
                orphan_doc,
                items
            );
        }

        // #L2-L0 must be reported as broken_anchor (both frontmatter and explicit link)
        let broken_zero_count = rep
            .symbols
            .iter()
            .filter(|s| s.symbol == "src/api.rs#L2-L0" && s.reason == "broken_anchor")
            .count();
        assert_eq!(
            broken_zero_count, 2,
            "expected broken_anchor for both frontmatter and link #L2-L0: {:?}",
            rep.symbols
        );
    }

    // Editing go.mod module path in place MUST invalidate warm snapshot cache and drop old link
    write_file(root, "go.mod", "module example.com/renamed\n\ngo 1.22\n");
    assert!(
        CodeGraph::try_load_cached_snapshot_with_config(root, &files, &cfg.markdown).is_none(),
        "editing go.mod content must invalidate warm snapshot cache"
    );
    let graph2 = CodeGraph::build_for_graph_with_config(root, &files, true, &cfg.markdown).unwrap();
    let blast_go_after =
        analyze_blast_radius(&graph2, "tools.go", "LocalRootTool", &caller_opts).unwrap();
    assert!(
        !blast_go_after
            .impacts
            .iter()
            .any(|i| i.symbol == "README.md#local-go-example"),
        "after go.mod rename, old example.com/myrepo fence must no longer link: {:?}",
        blast_go_after.impacts
    );
}
