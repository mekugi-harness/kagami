use kagami::config::{build_path_filter, parse_allowlist, KagamiConfig, MarkdownConfig};
use kagami::graph::dead::{analyze_dead, DeadKinds, DeadOptions, DeadScope};
use kagami::graph::{CodeGraph, SourceBuildOptions};
use kagami::ir::similar::{find_similar_all, find_similar_all_cancellable, SimilarOptions};
use kagami::lang::{extract_file_with_options, CancelledError, ParseControl, ParseTimeoutError};
use kagami::model::Language;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

#[test]
fn repeated_calls_keep_first_line_and_distinct_receivers_and_callers() {
    let source = r#"struct A;
struct B;
impl A { fn run(&self) {} }
impl B { fn run(&self) {} }
fn first() {
    let item: A = A;
    item.run();
    item.run();
    let item: B = B;
    item.run();
}
fn second() {
    let item: A = A;
    item.run();
}"#;
    let graph = CodeGraph::build_from_sources(&[("main.rs", source)], &Default::default()).unwrap();
    let mut calls: Vec<_> = graph
        .edges
        .iter()
        .filter(|e| graph.symbols[&e.to].name == "run")
        .map(|e| {
            (
                graph.symbols[&e.from].name.as_str(),
                graph.symbols[&e.to].qualified_name.as_str(),
                e.line,
            )
        })
        .collect();
    calls.sort_unstable();
    assert_eq!(
        calls,
        [
            ("first", "A::run", 7),
            ("first", "B::run", 10),
            ("second", "A::run", 14),
        ]
    );
}

#[test]
fn inline_paths_require_a_unique_component_suffix() {
    let graph = CodeGraph::build_from_sources(
        &[
            (
                "README.md",
                "`core/api.rs`\n`shared/api.rs`\n`absent/api.rs`",
            ),
            ("one/core/api.rs", ""),
            ("two/score/api.rs", ""),
            ("one/shared/api.rs", ""),
            ("two/shared/api.rs", ""),
        ],
        &Default::default(),
    )
    .unwrap();
    let files: Vec<_> = graph
        .file_doc_refs
        .iter()
        .map(|r| r.target_file.as_str())
        .collect();
    assert_eq!(files, ["one/core/api.rs"]);
}

#[test]
fn rust_includes_resolve_only_indexed_literal_files_in_memory() {
    use kagami::cache::GraphSnapshot;
    use kagami::graph::blast::{
        BlastOptions, Direction, analyze_blast_radius, analyze_blast_snapshot,
    };
    use kagami::model::{Confidence, EdgeKind};

    let rust = r##"include!("defs.rs");
const _: &str = include_str!("utils.js");
fn unrelated() {} fn actual() { let _ = include_str!("utils.js"); }
fn main() {
    let _ = include_str!(r#"../lib/./asset[1].js"#);
    let _ = include_str!("unlinked.rs");
    let _ = include_str!("help.md");
    let _ = include_str!("../tests/empty.rs");
}
fn decoys() {
    // include_str!("utils.js")
    let _ = r#"include_bytes!("utils.js")"#;
    let _ = include_str::other!("utils.js");
    let _ = custom_include!("utils.js");
    let _ = include_str!(concat!("utils", ".js"));
    let _ = include!(env!("OUT_DIR"));
    let _ = include_str!("utils.js", "utils.js");
    let _ = include_str!(&"utils.js");
    let _ = include_str!("sub\test.js");
    let _ = include_str!("root.js");
    let _ = include_str!("../../root.js");
    let _ = include_str!("/root.js");
    let _ = include_str!("virtual.js");
}
"##;
    let sources = [
        ("src/main.rs", rust),
        ("src/utils.js", "function local() {}"),
        ("utils.js", "function global() {}"),
        ("src/sub/test.js", "function escaped() {}"),
        ("src/defs.rs", "pub use std::fmt;"),
        ("nested/src/defs.rs", "fn namesake() {}"),
        ("root.js", "function root() {}"),
        ("lib/asset[1].js", "function literal() {}"),
        ("lib/asset1.js", "function other() {}"),
        ("src/unlinked.rs", "fn embedded_only() {}"),
        ("src/help.md", "# Embedded\n"),
        (
            "guide.md",
            "# First\n\nUse `src/utils.js`.\n\n# Next\n\n[link](src/utils.js)\n",
        ),
        ("tests/empty.rs", "// test source"),
    ];
    let known = HashSet::from(["src/virtual.js".to_owned()]);
    let graph = CodeGraph::build_from_sources(
        &sources,
        &SourceBuildOptions {
            known_paths: Some(&known),
            ..Default::default()
        },
    )
    .unwrap();
    let snap = GraphSnapshot::from_graph_parts(
        [0; 32],
        &graph.symbols,
        &graph.edges,
        &graph.interface_impls,
        &graph.unresolved_doc_links,
        &graph.file_doc_refs,
        &graph.go_build_tagged_files,
    )
    .unwrap();
    let query = |file, name, direction, cross_lang| {
        let opts = BlastOptions {
            depth: 1,
            direction,
            cross_lang,
            include_env: false,
            include_tests: false,
            include_docs: false,
        };
        let full = analyze_blast_radius(&graph, file, name, &opts).unwrap();
        let compact = analyze_blast_snapshot(&snap, file, name, &opts).unwrap();
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            serde_json::to_value(compact).unwrap()
        );
        full.impacts
    };

    let docs = query("guide.md", "", Direction::Callees, true);
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].edge_kind, EdgeKind::DocRef);
    assert_eq!(docs[0].confidence, Confidence::Exact);
    let owners = query("src/utils.js", "", Direction::Callers, true);
    assert_eq!(owners.len(), 1, "{owners:?}");
    assert_eq!(owners[0].symbol, "actual");
    assert!(query("utils.js", "", Direction::Callers, true).is_empty());
    assert!(query("src/main.rs", "decoys", Direction::Callees, true).is_empty());
    let defs = query("src/defs.rs", "", Direction::Callers, false);
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].symbol, "include#1!");
    assert_eq!(defs[0].edge_kind, EdgeKind::Imports);
    assert_eq!(defs[0].confidence, Confidence::Exact);
    assert_eq!(defs[0].via_bridge.as_deref(), Some("FileRef:src/defs.rs"));
    assert!(!defs[0].cross_lang);
    let imports = query("src/main.rs", "main", Direction::Callees, true);
    assert_eq!(
        imports.iter().map(|i| i.file.as_str()).collect::<Vec<_>>(),
        ["lib/asset[1].js", "src/unlinked.rs"]
    );
    let same_lang = query("src/main.rs", "main", Direction::Callees, false);
    assert_eq!(same_lang.len(), 1);
    assert_eq!(same_lang[0].symbol, "src/unlinked.rs");
    assert!(!same_lang[0].cross_lang);

    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            kinds: DeadKinds::All,
            ..Default::default()
        },
    );
    assert!(dead.symbols.iter().any(|s| s.symbol == "embedded_only"));
    assert!(!dead.symbols.iter().any(|s| s.file == "src/help.md"));
}

#[test]
fn test_build_from_sources_in_memory_cargo_markdown_and_determinism() {
    let cargo_root = r#"
[workspace]
members = ["crates/app", "crates/helper"]
"#;
    let cargo_app = r#"
[package]
name = "app-bin"
version = "0.1.0"
edition = "2021"
"#;
    let cargo_helper = r#"
[package]
name = "helper-crate"
version = "0.1.0"
edition = "2021"
"#;

    let app_main = r#"
use helper_crate::shared_compute;

fn main() {
    let _ = shared_compute(42);
}

fn dead_app_fn() -> i32 {
    123
}
"#;
    let helper_lib = r#"
pub fn shared_compute(x: i32) -> i32 {
    x + 1
}

fn unused_helper_fn() -> i32 {
    999
}

fn allowlisted_fn() -> i32 {
    777
}
"#;
    let root_readme = r#"# Workspace

See [License](LICENSE), [Diagram](assets/arch.svg), and [Missing](assets/missing.png).
"#;
    let helper_readme = r#"# Helper Crate

Package-root README beside crates/helper/Cargo.toml. See [Workspace Root](../..).
"#;
    let go_mod = "module example.com/demo\n\ngo 1.22\n";
    let nested_go_mod = "module example.com/demo/submod\n\ngo 1.22\n";
    let embed_go = r#"package demo

import _ "embed"

//go:embed guides/*.md submod/*.md
var embeddedDocs string

func main() {
    _ = embeddedDocs
}
"#;
    let embedded_doc = "# Embedded Guide\n\nLoaded via go:embed.\n";
    let submod_doc = "# Submod Orphan\n\nSkipped by go:embed due to nested go.mod.\n";
    let orphan_doc = r#"# Orphan Note

No incoming links.
"#;

    let sources: Vec<(&str, &[u8])> = vec![
        ("Cargo.toml", cargo_root.as_bytes()),
        ("crates/app/Cargo.toml", cargo_app.as_bytes()),
        ("crates/app/src/main.rs", app_main.as_bytes()),
        ("crates/helper/src/lib.rs", helper_lib.as_bytes()),
        ("README.md", root_readme.as_bytes()),
        ("crates/helper/README.md", helper_readme.as_bytes()),
        ("go.mod", go_mod.as_bytes()),
        ("submod/go.mod", nested_go_mod.as_bytes()),
        ("embed.go", embed_go.as_bytes()),
        ("guides/embedded.md", embedded_doc.as_bytes()),
        ("submod/subdoc.md", submod_doc.as_bytes()),
        ("docs/orphan.md", orphan_doc.as_bytes()),
        ("generated/ignored.rs", b"fn ignored_dead() {}"),
        (
            "crates/app/src/custom_tests.rs",
            b"fn custom_test_dead() {}",
        ),
    ];

    let cfg = KagamiConfig::parse(
        r#"
ignore = ["generated/**"]
test_paths = ["**/custom_tests.rs"]
"#,
    )
    .unwrap();
    let extra_ignores = cfg.build_ignore_globset().unwrap();
    let test_paths = cfg.build_test_paths_globset().unwrap();
    let allowlist = parse_allowlist("# comment\nallowlisted_fn\n");

    let mut cargo_manifests = HashMap::new();
    cargo_manifests.insert(
        "crates/helper/Cargo.toml".to_string(),
        cargo_helper.to_string(),
    );

    let known_paths: HashSet<String> = ["LICENSE".to_string(), "assets/arch.svg".to_string()]
        .into_iter()
        .collect();

    let opts = SourceBuildOptions {
        cargo_manifests,
        markdown: MarkdownConfig::default(),
        known_paths: Some(&known_paths),
        extra_ignores: Some(&extra_ignores),
        test_paths: test_paths.as_ref(),
        cancel: None,
        parse_timeout_micros: None,
    };

    let graph = CodeGraph::build_from_sources(&sources, &opts).unwrap();

    // Ignored file must not be indexed
    assert!(
        !graph
            .extracts
            .iter()
            .any(|e| e.file == "generated/ignored.rs"),
        "extra_ignores must exclude generated/ignored.rs"
    );

    // Code dead-code check: cross-crate call via Cargo.toml keeps shared_compute alive;
    // allowlist keeps allowlisted_fn alive; test_paths suppresses custom_test_dead in Prod scope.
    let code_dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            allowlist,
            kinds: DeadKinds::Callables,
            ..Default::default()
        },
    );
    let dead_names: HashSet<&str> = code_dead
        .symbols
        .iter()
        .map(|s| s.symbol.as_str())
        .collect();
    assert!(dead_names.contains("dead_app_fn"), "got {:?}", dead_names);
    assert!(
        dead_names.contains("unused_helper_fn"),
        "got {:?}",
        dead_names
    );
    assert!(
        !dead_names.contains("shared_compute"),
        "cross-crate call via in-memory Cargo.toml must keep shared_compute alive: {:?}",
        dead_names
    );
    assert!(
        !dead_names.contains("allowlisted_fn"),
        "allowlisted_fn must stay live: {:?}",
        dead_names
    );
    assert!(
        !dead_names.contains("custom_test_dead"),
        "test_paths must mark custom_tests.rs as test in Prod scope: {:?}",
        dead_names
    );

    // Markdown dead-doc check: package-root README beside Cargo.toml is live;
    // LICENSE and assets/arch.svg in known_paths are NOT broken_link; missing.png IS broken_link.
    let doc_dead = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            langs: Some(HashSet::from([Language::Markdown])),
            kinds: DeadKinds::Docs,
            ..Default::default()
        },
    );
    let doc_pairs: Vec<(&str, &str)> = doc_dead
        .symbols
        .iter()
        .map(|s| (s.symbol.as_str(), s.reason.as_str()))
        .collect();
    assert!(
        !doc_pairs
            .iter()
            .any(|(s, _)| *s == "crates/helper/README.md"),
        "package-root README beside Cargo.toml must be live: {:?}",
        doc_pairs
    );
    assert!(
        doc_pairs
            .iter()
            .any(|(s, r)| *s == "docs/orphan.md" && *r == "unreferenced"),
        "expected orphaned docs/orphan.md: {:?}",
        doc_pairs
    );
    assert!(
        !doc_pairs
            .iter()
            .any(|(s, r)| (*s == "LICENSE" || *s == "assets/arch.svg") && *r == "broken_link"),
        "known_paths must prevent false broken_link: {:?}",
        doc_pairs
    );
    assert!(
        doc_pairs
            .iter()
            .any(|(s, r)| *s == "assets/missing.png" && *r == "broken_link"),
        "missing asset must still be flagged broken_link: {:?}",
        doc_pairs
    );

    assert!(
        !doc_pairs
            .iter()
            .any(|(s, r)| *s == "guides/embedded.md" && *r == "unreferenced"),
        "in-memory go:embed must keep guides/embedded.md live: {:?}",
        doc_pairs
    );
    assert!(
        doc_pairs
            .iter()
            .any(|(s, r)| *s == "submod/subdoc.md" && *r == "unreferenced"),
        "nested in-memory submod/go.mod boundary must prevent embedding submod/subdoc.md: {:?}",
        doc_pairs
    );

    assert!(
        !doc_pairs
            .iter()
            .any(|(s, r)| (*s == "../.." || *s == "") && *r == "broken_link"),
        "virtual link to repo root must not be broken_link: {:?}",
        doc_pairs
    );

    // Reversed input order must yield identical graph symbols and edges (contents, not just counts)
    let mut rev_sources = sources.clone();
    rev_sources.reverse();
    let rev_graph = CodeGraph::build_from_sources(&rev_sources, &opts).unwrap();
    let mut syms_a: Vec<&str> = graph.symbols.keys().map(String::as_str).collect();
    let mut syms_b: Vec<&str> = rev_graph.symbols.keys().map(String::as_str).collect();
    syms_a.sort_unstable();
    syms_b.sort_unstable();
    assert_eq!(syms_a, syms_b);

    fn edge_tuples(g: &CodeGraph) -> Vec<(String, String, String, String)> {
        let mut v: Vec<(String, String, String, String)> = g
            .edges
            .iter()
            .map(|e| {
                (
                    e.from.clone(),
                    e.to.clone(),
                    format!("{:?}", e.kind),
                    format!("{:?}", e.confidence),
                )
            })
            .collect();
        v.sort();
        v
    }
    assert_eq!(edge_tuples(&graph), edge_tuples(&rev_graph));
}

#[test]
fn test_exact_paths_and_focus_paths_with_bracket_routes() {
    let duplicated_body = r#"
export function computeScore(items: number[], threshold: number): number {
    let total = 0;
    let count = 0;
    for (let i = 0; i < items.length; i++) {
        const v = items[i];
        if (v > threshold) {
            total += v * 2;
            count += 1;
        } else if (v > 0) {
            total += v;
        }
    }
    if (count === 0) {
        return 0;
    }
    return total / count;
}
"#;

    let unrelated_dup = r#"
export function formatEntries(rows: string[], prefix: string): string[] {
    const out: string[] = [];
    for (let i = 0; i < rows.length; i++) {
        const row = rows[i].trim();
        if (row.length > 0) {
            out.push(prefix + ":" + row);
        }
    }
    if (out.length === 0) {
        return [prefix];
    }
    return out;
}
"#;

    let shared_prose = r#"# Deployment Guide

Before deploying a release build, verify every environment variable, run the full integration test suite, inspect pending database migrations, confirm artifact checksums, and validate rollback steps in staging.
"#;
    let unrelated_prose = r#"# Incident Runbook

When alert latency spikes above threshold, inspect recent container restarts, gather heap profiles from affected replicas, verify upstream queue depth, and escalate to the on-call engineer immediately.
"#;

    let id_route_src = format!(
        "function deadInIdRoute(): number {{ return 1; }}\n{}",
        duplicated_body
    );
    let sources: Vec<(&str, &str)> = vec![
        ("src/routes/[id]/+page.ts", id_route_src.as_str()),
        (
            "src/routes/[user-id]/+page.ts",
            "function deadInUserIdRoute(): number { return 2; }\n",
        ),
        (
            "src/routes/i/+page.ts",
            "function decoyDeadInIRoute(): number { return 3; }\n",
        ),
        ("src/lib/unchanged.ts", duplicated_body),
        ("src/lib/other_a.ts", unrelated_dup),
        ("src/lib/other_b.ts", unrelated_dup),
        ("docs/changed.md", shared_prose),
        ("docs/existing.md", shared_prose),
        ("docs/unrelated_a.md", unrelated_prose),
        ("docs/unrelated_b.md", unrelated_prose),
    ];

    let graph = CodeGraph::build_from_sources(&sources, &SourceBuildOptions::default()).unwrap();

    // 1. DeadOptions::exact_paths matches literal [id] and [user-id] without glob metachar bugs
    let focus_dead: HashSet<String> = [
        "src/routes/[id]/+page.ts".to_string(),
        "src/routes/[user-id]/+page.ts".to_string(),
    ]
    .into_iter()
    .collect();
    let dead = analyze_dead(
        &graph,
        &DeadOptions {
            exact_paths: Some(focus_dead),
            kinds: DeadKinds::Callables,
            ..Default::default()
        },
    );
    let dead_files: HashSet<&str> = dead.symbols.iter().map(|s| s.file.as_str()).collect();
    assert!(
        dead_files.contains("src/routes/[id]/+page.ts"),
        "expected [id] route dead symbol: {:?}",
        dead.symbols
    );
    assert!(
        dead_files.contains("src/routes/[user-id]/+page.ts"),
        "expected [user-id] route dead symbol: {:?}",
        dead.symbols
    );
    assert!(
        !dead_files.contains("src/routes/i/+page.ts"),
        "decoy i route must NOT match literal [id]: {:?}",
        dead.symbols
    );
    assert!(
        !dead_files.contains("src/lib/unchanged.ts"),
        "unfocused file must be excluded: {:?}",
        dead.symbols
    );

    // Empty Some(HashSet::new()) matches nothing
    let empty_dead = analyze_dead(
        &graph,
        &DeadOptions {
            exact_paths: Some(HashSet::new()),
            ..Default::default()
        },
    );
    assert!(
        empty_dead.symbols.is_empty(),
        "Some(empty) exact_paths must emit no findings: {:?}",
        empty_dead.symbols
    );

    // 2. SimilarOptions::focus_paths compares focused file against the whole repo (unchanged files),
    // while excluding pairs where neither file is focused.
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

    let focus_sim: HashSet<String> = [
        "src/routes/[id]/+page.ts".to_string(),
        "docs/changed.md".to_string(),
    ]
    .into_iter()
    .collect();
    let pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_similarity: 0.85,
            min_nodes: 8,
            focus_paths: Some(focus_sim.clone()),
            ..Default::default()
        },
    );
    assert!(
        pairs.iter().any(|p| {
            (p.file_a == "src/routes/[id]/+page.ts" && p.file_b == "src/lib/unchanged.ts")
                || (p.file_b == "src/routes/[id]/+page.ts" && p.file_a == "src/lib/unchanged.ts")
        }),
        "expected [id] route function to match unchanged helper elsewhere in repo: {:?}",
        pairs
    );
    assert!(
        pairs.iter().any(|p| {
            (p.file_a == "docs/changed.md" && p.file_b == "docs/existing.md")
                || (p.file_b == "docs/changed.md" && p.file_a == "docs/existing.md")
        }),
        "expected docs/changed.md to match docs/existing.md: {:?}",
        pairs
    );
    assert!(
        pairs
            .iter()
            .all(|p| focus_sim.contains(&p.file_a) || focus_sim.contains(&p.file_b)),
        "every emitted pair must touch a focused file: {:?}",
        pairs
    );
    assert!(
        !pairs
            .iter()
            .any(|p| p.file_a == "src/lib/other_a.ts" || p.file_b == "src/lib/other_b.ts"),
        "unrelated code duplicate pair must be excluded: {:?}",
        pairs
    );
    assert!(
        !pairs
            .iter()
            .any(|p| p.file_a == "docs/unrelated_a.md" || p.file_b == "docs/unrelated_b.md"),
        "unrelated doc duplicate pair must be excluded: {:?}",
        pairs
    );

    // Empty Some(HashSet::new()) focus_paths emits 0 pairs
    let empty_pairs = find_similar_all(
        &all_funcs,
        &all_docs,
        &SimilarOptions {
            min_nodes: 8,
            focus_paths: Some(HashSet::new()),
            ..Default::default()
        },
    );
    assert!(empty_pairs.is_empty());

    // 3. build_path_filter & resolve_path_filters preserve valid character-class globs when no
    // literal file exists, while escaping invalid ranges like [user-id] and matching existing
    // literal bracket paths.
    let gs = build_path_filter(&["src/routes/[user-id]/+page.ts".to_string()])
        .unwrap()
        .unwrap();
    assert!(gs.is_match("src/routes/[user-id]/+page.ts"));
    assert!(!gs.is_match("src/routes/i/+page.ts"));

    let char_class_gs = build_path_filter(&["src/[ab].rs".to_string()])
        .unwrap()
        .unwrap();
    assert!(char_class_gs.is_match("src/a.rs"));
    assert!(char_class_gs.is_match("src/b.rs"));
    assert!(!char_class_gs.is_match("src/c.rs"));

    let resolved_char_class =
        kagami::config::resolve_path_filters(None, &["src/[ab].rs".to_string()]).unwrap();
    assert!(resolved_char_class.matches("src/a.rs"));
    assert!(resolved_char_class.matches("src/b.rs"));
    assert!(!resolved_char_class.matches("src/c.rs"));

    // 4. Malformed wildcard filters (containing `*` or `?`) must error instead of silently matching nothing
    assert!(
        kagami::config::resolve_path_filters(None, &["src/[ab/*.ts".to_string()]).is_err(),
        "malformed wildcard filter must return Err"
    );
    assert!(
        build_path_filter(&["src/[ab/*.ts".to_string()]).is_err(),
        "malformed wildcard in build_path_filter must return Err"
    );

    // 5. Focused similarity preserves all pairs in a 34-copy bucket (no premature 32-entry cap)
    // and still finds matches in an oversized (>64) bucket where unfocused files dominate.
    let mut bucket34_sources: Vec<(String, String)> = Vec::new();
    for i in 0..34 {
        bucket34_sources.push((
            format!("src/dup_{i:02}.ts"),
            duplicated_body.replace("computeScore", &format!("dupFn{i}")),
        ));
    }
    let bucket34_refs: Vec<(&str, &[u8])> = bucket34_sources
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_bytes()))
        .collect();
    let g34 =
        CodeGraph::build_from_sources(&bucket34_refs, &SourceBuildOptions::default()).unwrap();
    let funcs34: Vec<_> = g34
        .extracts
        .iter()
        .flat_map(|e| e.ir_funcs.iter().cloned())
        .collect();
    let pairs34 = find_similar_all(
        &funcs34,
        &[],
        &SimilarOptions {
            min_nodes: 8,
            min_similarity: 0.75,
            limit: 0,
            path_filter: build_path_filter(&["src/".to_string()]).unwrap(),
            ..Default::default()
        },
    );
    assert!(
        pairs34.iter().any(|p| {
            (p.file_a == "src/dup_32.ts" && p.file_b == "src/dup_33.ts")
                || (p.file_b == "src/dup_32.ts" && p.file_a == "src/dup_33.ts")
        }),
        "34-copy focused bucket must retain pair between copies 33 and 34"
    );

    let mut bucket70_sources: Vec<(String, String)> = Vec::new();
    for i in 0..70 {
        let dir = if i == 69 { "focus" } else { "bg" };
        bucket70_sources.push((
            format!("{dir}/dup_{i:02}.ts"),
            duplicated_body.replace("computeScore", &format!("dupBig{i}")),
        ));
    }
    let bucket70_refs: Vec<(&str, &[u8])> = bucket70_sources
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_bytes()))
        .collect();
    let g70 =
        CodeGraph::build_from_sources(&bucket70_refs, &SourceBuildOptions::default()).unwrap();
    let funcs70: Vec<_> = g70
        .extracts
        .iter()
        .flat_map(|e| e.ir_funcs.iter().cloned())
        .collect();
    let pairs70 = find_similar_all(
        &funcs70,
        &[],
        &SimilarOptions {
            min_nodes: 8,
            min_similarity: 0.75,
            limit: 0,
            focus_paths: Some(HashSet::from(["focus/dup_69.ts".to_string()])),
            ..Default::default()
        },
    );
    assert!(
        pairs70
            .iter()
            .any(|p| p.file_a == "focus/dup_69.ts" || p.file_b == "focus/dup_69.ts"),
        "focused file in oversized (>64) bucket must still match background peers"
    );
}

#[test]
fn test_cooperative_cancellation_and_parse_timeout() {
    // 1. Pre-cancelled flag aborts extract_file_with_options, build_from_sources, and find_similar_all_cancellable
    let pre_cancelled = AtomicBool::new(true);
    let err = extract_file_with_options(
        "src/lib.rs",
        Language::Rust,
        "fn main() {}",
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: Some(&pre_cancelled),
            parse_timeout_micros: None,
        },
    )
    .unwrap_err();
    assert!(
        err.is::<CancelledError>(),
        "expected CancelledError, got {:?}",
        err
    );

    let md_err = extract_file_with_options(
        "README.md",
        Language::Markdown,
        "# Title\n\nHello world.\n",
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: Some(&pre_cancelled),
            parse_timeout_micros: None,
        },
    )
    .unwrap_err();
    assert!(md_err.is::<CancelledError>());

    let build_err = CodeGraph::build_from_sources(
        &[("src/main.rs", "fn main() {}")],
        &SourceBuildOptions {
            cancel: Some(&pre_cancelled),
            ..Default::default()
        },
    )
    .err()
    .expect("pre-cancelled build_from_sources must fail");
    assert!(build_err.is::<CancelledError>());

    let sim_err =
        find_similar_all_cancellable(&[], &[], &SimilarOptions::default(), Some(&pre_cancelled))
            .unwrap_err();
    assert!(sim_err.is::<CancelledError>());

    // 2. Per-file parse_timeout_micros triggers ParseTimeoutError on a large generated file
    let mut big_rust = String::from("pub fn big() -> i32 {\n    let mut acc = 0;\n");
    for i in 0..8000 {
        big_rust.push_str(&format!(
            "    if acc == {i} {{ acc += ({i} * 3 + 1) ^ 7; }}\n"
        ));
    }
    big_rust.push_str("    acc\n}\n");

    let timeout_err = extract_file_with_options(
        "src/huge.rs",
        Language::Rust,
        &big_rust,
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: None,
            parse_timeout_micros: Some(1),
        },
    )
    .unwrap_err();
    assert!(
        timeout_err.is::<ParseTimeoutError>(),
        "expected ParseTimeoutError, got {:?}",
        timeout_err
    );

    // parse_timeout_micros: Some(0) disables timeout
    let ok_zero = extract_file_with_options(
        "src/small.rs",
        Language::Rust,
        "pub fn small() -> i32 { 1 }",
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: None,
            parse_timeout_micros: Some(0),
        },
    );
    assert!(ok_zero.is_ok());

    // In build_from_sources, a single file timing out without cancellation is skipped cleanly
    let graph = CodeGraph::build_from_sources(
        &[("src/huge.rs", big_rust.as_str())],
        &SourceBuildOptions {
            parse_timeout_micros: Some(1),
            ..Default::default()
        },
    )
    .expect("timeout without cancel must not fail whole build");
    assert!(
        !graph.extracts.iter().any(|e| e.file == "src/huge.rs"),
        "timed-out file should be skipped"
    );

    // 3. Mid-build cancellation from another thread aborts cleanly with CancelledError
    let cancel = Arc::new(AtomicBool::new(false));
    let mut many_files: Vec<(String, String)> = Vec::new();
    for i in 0..120 {
        many_files.push((format!("src/mod_{i}.rs"), big_rust.clone()));
    }
    let cancel_bg = Arc::clone(&cancel);
    let trigger = thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(2));
        cancel_bg.store(true, Ordering::Release);
    });
    let mid_res = CodeGraph::build_from_sources(
        &many_files,
        &SourceBuildOptions {
            cancel: Some(&cancel),
            ..Default::default()
        },
    );
    trigger.join().unwrap();
    let mid_err = mid_res
        .err()
        .expect("mid-build cancellation must abort with CancelledError");
    assert!(
        mid_err.is::<CancelledError>(),
        "expected CancelledError, got {:?}",
        mid_err
    );

    // 4. Svelte template parser resets cleanly after timeout so subsequent expressions still parse
    let long_expr = (0..1200)
        .map(|i| format!("(x{i} + 1)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let svelte_src = format!(
        "<script lang=\"ts\">\nfunction renderLabel() {{ return 'ok'; }}\n</script>\n{{{long_expr}}}\n{{renderLabel()}}\n"
    );
    let svelte_ext = extract_file_with_options(
        "src/App.svelte",
        Language::Svelte,
        &svelte_src,
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: None,
            parse_timeout_micros: Some(500),
        },
    )
    .expect("svelte extraction with per-expr timeout should not error");
    assert!(
        svelte_ext
            .refs
            .iter()
            .any(|r| r.target_name == "renderLabel"),
        "later template expression renderLabel() must still be extracted after earlier timeout: {:?}",
        svelte_ext.refs
    );

    // 5. Svelte template binding timeout surfaces ParseTimeoutError with the component path (not language name)
    let huge_destructure = (0..1500)
        .map(|i| format!("field_{i}: alias_{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let svelte_binding_src =
        format!("{{#each rows as {{ {huge_destructure} }}}}\n{{alias_0}}\n{{/each}}\n");
    let binding_err = extract_file_with_options(
        "src/BigBinding.svelte",
        Language::Svelte,
        &svelte_binding_src,
        String::new(),
        &MarkdownConfig::default(),
        ParseControl {
            cancel: None,
            parse_timeout_micros: Some(1),
        },
    )
    .expect_err("oversized svelte binding parse under 1us budget must time out");
    let timeout = binding_err
        .downcast_ref::<ParseTimeoutError>()
        .unwrap_or_else(|| panic!("expected ParseTimeoutError, got {:?}", binding_err));
    assert_eq!(timeout.file, "src/BigBinding.svelte");
}

#[cfg(feature = "cli")]
#[test]
fn test_cli_similar_path_whole_repo_and_bracket_routes() {
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let write = |rel: &str, body: &str| {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    };

    let duplicated = r#"export function aggregateMetrics(values: number[], cutoff: number): number {
    let sum = 0;
    let seen = 0;
    for (let i = 0; i < values.length; i++) {
        const cur = values[i];
        if (cur > cutoff) {
            sum += cur * 3;
            seen += 1;
        } else if (cur > 0) {
            sum += cur;
        }
    }
    if (seen === 0) {
        return 0;
    }
    return sum / seen;
}
"#;

    let unrelated = r#"export function collectLabels(items: string[], tag: string): string[] {
    const res: string[] = [];
    for (let i = 0; i < items.length; i++) {
        const cleaned = items[i].trim();
        if (cleaned.length > 0) {
            res.push(tag + "/" + cleaned);
        }
    }
    if (res.length === 0) {
        return [tag];
    }
    return res;
}
"#;

    write("src/changed.ts", duplicated);
    write("src/unchanged_helper.ts", duplicated);
    write("src/unrelated_a.ts", unrelated);
    write("src/unrelated_b.ts", unrelated);
    write(
        "src/routes/[id]/+page.ts",
        "export function loadById(): number { return 5; }\n",
    );
    write(
        "src/routes/[user-id]/+page.ts",
        &format!(
            "function deadBracketHelper(): number {{ return 7; }}\n{}",
            duplicated
        ),
    );
    write(
        "src/routes/i/+page.ts",
        "import { loadById } from '../[id]/+page';\nfunction decoyDeadI(): number { return loadById() + 9; }\n",
    );
    write("vendor/lib/a.ts", unrelated);
    write("vendor/lib/b.ts", unrelated);

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. CLI `similar --path src/changed.ts` compares changed.ts against unchanged_helper.ts
    // while excluding the unrelated_a/unrelated_b pair.
    let sim_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "src/changed.ts",
            "--format",
            "json",
            "similar",
            "--min-nodes",
            "8",
        ])
        .output()
        .unwrap();
    assert!(
        sim_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sim_out.stderr)
    );
    let pairs: serde_json::Value = serde_json::from_slice(&sim_out.stdout).unwrap();
    let arr = pairs.as_array().unwrap();
    assert!(
        arr.iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "src/changed.ts" && b == "src/unchanged_helper.ts")
                || (b == "src/changed.ts" && a == "src/unchanged_helper.ts")
        }),
        "expected src/changed.ts <-> src/unchanged_helper.ts match: {}",
        pairs
    );
    assert!(
        arr.iter().all(|p| {
            p["file_a"].as_str() == Some("src/changed.ts")
                || p["file_b"].as_str() == Some("src/changed.ts")
        }),
        "unrelated pairs must not be emitted: {}",
        pairs
    );

    // 2. CLI `dead --path src/routes/[user-id]/+page.ts` matches literal bracket route
    let dead_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "src/routes/[user-id]/+page.ts",
            "--format",
            "json",
            "dead",
        ])
        .output()
        .unwrap();
    assert!(
        dead_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dead_out.stderr)
    );
    let dead_json: serde_json::Value = serde_json::from_slice(&dead_out.stdout).unwrap();
    let dead_syms = dead_json["symbols"].as_array().unwrap();
    assert!(
        dead_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("deadBracketHelper")),
        "expected deadBracketHelper in [user-id] route: {}",
        dead_json
    );
    assert!(
        !dead_syms
            .iter()
            .any(|s| s["file"].as_str() == Some("src/routes/i/+page.ts")),
        "decoy route i must not match literal [user-id]: {}",
        dead_json
    );

    // 3. CLI `similar --path src/routes/[user-id]/+page.ts` also works on literal bracket route
    let bracket_sim_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "src/routes/[user-id]/+page.ts",
            "--format",
            "json",
            "similar",
            "--min-nodes",
            "8",
        ])
        .output()
        .unwrap();
    assert!(
        bracket_sim_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bracket_sim_out.stderr)
    );
    let bracket_pairs: serde_json::Value = serde_json::from_slice(&bracket_sim_out.stdout).unwrap();
    assert!(
        bracket_pairs.as_array().unwrap().iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "src/routes/[user-id]/+page.ts" && b == "src/unchanged_helper.ts")
                || (b == "src/routes/[user-id]/+page.ts" && a == "src/unchanged_helper.ts")
        }),
        "expected [user-id] route to match unchanged helper: {}",
        bracket_pairs
    );

    // 4. Explicit --path vendor/lib/ opts vendored files back into similarity analysis
    let vendor_sim_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "vendor/lib/",
            "--format",
            "json",
            "similar",
            "--min-nodes",
            "8",
        ])
        .output()
        .unwrap();
    assert!(
        vendor_sim_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&vendor_sim_out.stderr)
    );
    let vendor_pairs: serde_json::Value = serde_json::from_slice(&vendor_sim_out.stdout).unwrap();
    assert!(
        vendor_pairs.as_array().unwrap().iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "vendor/lib/a.ts" && b == "vendor/lib/b.ts")
                || (b == "vendor/lib/a.ts" && a == "vendor/lib/b.ts")
        }),
        "explicit --path vendor/lib/ must include vendored similarity targets: {}",
        vendor_pairs
    );

    // 5. Scoped `blast-radius --path src/routes/[id]/+page.ts` analyzes the literal `[id]`
    // bracket route (which is also valid glob character-class syntax) without matching decoy `i`.
    let blast_out = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "src/routes/[id]/+page.ts",
            "--format",
            "json",
            "blast-radius",
            "src/routes/[id]/+page.ts",
            "loadById",
        ])
        .output()
        .unwrap();
    assert!(
        blast_out.status.success(),
        "scoped blast-radius on literal [id] route failed: {}",
        String::from_utf8_lossy(&blast_out.stderr)
    );
    let blast_json: serde_json::Value = serde_json::from_slice(&blast_out.stdout).unwrap();
    assert_eq!(
        blast_json["target"]["file"].as_str(),
        Some("src/routes/[id]/+page.ts"),
        "scoped blast-radius must resolve target in literal [id] route: {}",
        blast_json
    );
    assert!(
        !blast_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["file"].as_str() == Some("src/routes/i/+page.ts")),
        "scoped blast-radius must not match decoy i route: {}",
        blast_json
    );

    // 6. --no-cache must not create .kagami/
    assert!(
        !root.join(".kagami").exists(),
        ".kagami/ directory must not be created with --no-cache"
    );
}
