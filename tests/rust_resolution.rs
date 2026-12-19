use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius};
use kagami::graph::dead::{DeadOptions, DeadScope, analyze_dead};
use kagami::model::{Confidence, EdgeKind};
use kagami::walker::discover_files;
use std::fs;
use tempfile::TempDir;

#[test]
fn ambiguous_reads_preserve_edges_and_query_results() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='demo'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"struct A { start: u32, end: u32 }
struct B { start: u32, end: u32 }
#[cfg(test)]
struct Test { start: u32 }
fn typed_first(a: A, r: std::ops::Range<u32>) {
    let _ = a.start;
    let _ = r.start;
}
fn fallback_first(a: A, r: std::ops::Range<u32>) {
    let _ = r.start;
    let _ = a.start;
    let _ = r.start;
}
fn unreachable(r: std::ops::Range<u32>) { let _ = r.end; }
#[test]
fn test_reader() { let _ = (0..1).start; }
fn main() { typed_first(A { start: 0, end: 1 }, 0..1); }
"#,
    )
    .unwrap();

    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    let full = CodeGraph::build(root, &files, false).unwrap();
    let md = Default::default();
    for (cache, scoped) in [(false, false), (true, true), (true, false), (true, false)] {
        let query = CodeGraph::build_for_query(root, &files, cache, scoped, &md).unwrap();
        for (name, direction) in [
            ("typed_first", Direction::Callees),
            ("fallback_first", Direction::Callees),
            ("test_reader", Direction::Callees),
            ("A::start", Direction::Callers),
            ("B::start", Direction::Callers),
            ("Test::start", Direction::Callers),
            ("", Direction::Both),
        ] {
            for include_tests in [false, true] {
                let opts = BlastOptions {
                    direction,
                    depth: 2,
                    include_tests,
                    include_docs: true,
                    cross_lang: true,
                    include_env: false,
                };
                let expected = analyze_blast_radius(&full, "src/main.rs", name, &opts).unwrap();
                let actual = query.blast_radius("src/main.rs", name, &opts).unwrap();
                assert_eq!(
                    serde_json::to_value(actual).unwrap(),
                    serde_json::to_value(expected).unwrap(),
                    "{name}"
                );
            }
        }
        for (field, line) in [("A::start", 6), ("B::start", 7)] {
            let proof = query
                .explain_dead("src/main.rs", field, &DeadOptions::default())
                .unwrap();
            let proof = serde_json::to_value(proof).unwrap();
            assert_eq!(proof["status"], "live");
            let steps = proof["steps"].as_array().unwrap();
            assert_eq!(steps.len(), 3);
            assert_eq!(steps[1]["symbol"]["name"], "typed_first");
            assert_eq!(steps[2]["symbol"]["qualified_name"], field);
            assert_eq!(steps[2]["edge_kind"], "field_read");
            assert_eq!(steps[2]["line"], line);
        }
        let fallback = DeadOptions {
            allowlist: ["fallback_first".to_owned()].into(),
            ..DeadOptions::default()
        };
        let proof = query
            .explain_dead("src/main.rs", "A::start", &fallback)
            .unwrap();
        let proof = serde_json::to_value(proof).unwrap();
        assert_eq!(proof["steps"][1]["line"], 10);
        assert_eq!(proof["steps"][1]["confidence"], "heuristic");
        for scope in [DeadScope::Prod, DeadScope::All] {
            let opts = DeadOptions {
                scope,
                ..Default::default()
            };
            let actual = query.dead(&opts);
            assert!(
                actual
                    .symbols
                    .iter()
                    .any(|s| s.symbol == "B::end" && s.reason == "unreachable_cluster")
            );
            assert!(!actual.symbols.iter().any(|s| s.symbol == "B::start"));
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(analyze_dead(&full, &opts)).unwrap()
            );
        }
    }

    // Check the public graph, including source information used by SCIP.
    let cached = CodeGraph::build_for_graph(root, &files, true).unwrap();
    assert!(cached.extracts.is_empty());
    let store = kagami::cache::CacheStore::new(root);
    let snapshot = store.load_graph().unwrap();
    assert_eq!(snapshot.edges.len(), full.edges.len());
    assert!(
        snapshot
            .edges
            .iter()
            .all(|e| (e.to as usize) < snapshot.symbols.len())
    );
    store.save_graph(&snapshot);
    let reloaded = CodeGraph::try_load_cached_snapshot(root, &files).unwrap();
    assert_eq!(reloaded.edges.len(), full.edges.len());
    for graph in [&full, &cached] {
        for (reader, line, confidence, fallback_line) in [
            ("typed_first", 6, Confidence::Resolved, 7),
            ("fallback_first", 10, Confidence::Heuristic, 10),
        ] {
            let mut reads: Vec<_> = graph
                .edges
                .iter()
                .enumerate()
                .filter(|(_, e)| {
                    e.kind == EdgeKind::FieldRead && graph.symbols[&e.from].name == reader
                })
                .map(|(idx, e)| {
                    assert!(graph.incoming[&e.to].contains(&idx));
                    assert!(graph.outgoing[&e.from].contains(&idx));
                    (
                        graph.symbols[&e.to].qualified_name.as_str(),
                        e.line,
                        e.confidence,
                    )
                })
                .collect();
            reads.sort_unstable();
            assert_eq!(
                reads,
                [
                    ("A::start", line, confidence),
                    ("B::start", fallback_line, Confidence::Heuristic)
                ]
            );
        }
    }
}

#[test]
fn receiver_matching_ranks_visible_owners_before_applying_the_limit() {
    let sources = [
        ("Cargo.toml", "[workspace]\nmembers=['app', 'other']"),
        ("app/Cargo.toml", "[package]\nname='app'\nversion='0.1.0'"),
        (
            "other/Cargo.toml",
            "[package]\nname='other'\nversion='0.1.0'",
        ),
        (
            "app/src/lib.rs",
            r#"
mod types;
fn exact(http_client: Unknown) { http_client.dispatch(); }
fn suffix(client: Unknown) { client.dispatch(); }
fn visible(access: Unknown) { access.config(); }
fn ambiguous(client: Unknown) { client.submit(); }
fn common(data: &[&str]) { let _ = data[0].len(); }
fn module_call() { types::len(); }
"#,
        ),
        (
            "other/src/lib.rs",
            r#"
pub struct Access;
impl Access { pub(crate) fn config(&self) {} }
"#,
        ),
        (
            "app/src/types.rs",
            r#"
pub struct HttpClient;
pub struct CustomHttpClient;
pub struct UserAccess;
impl HttpClient { pub fn dispatch(&self) {} }
impl CustomHttpClient { pub fn dispatch(&self) {} }
impl UserAccess { pub fn config(&self) {} }
pub struct AClient;
pub struct BClient;
pub struct CClient;
pub struct DClient;
pub struct EClient;
impl AClient { pub fn submit(&self) {} pub fn len(&self) {} }
impl BClient { pub fn submit(&self) {} pub fn len(&self) {} }
impl CClient { pub fn submit(&self) {} pub fn len(&self) {} }
impl DClient { pub fn submit(&self) {} pub fn len(&self) {} }
impl EClient { pub fn submit(&self) {} pub fn len(&self) {} }
pub fn len() {}
"#,
        ),
    ];
    let graph = CodeGraph::build_from_sources(&sources, &Default::default()).unwrap();
    let targets = |caller: &str| {
        let mut hits: Vec<_> = graph
            .edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls && graph.symbols[&e.from].name == caller)
            .map(|e| (graph.symbols[&e.to].qualified_name.as_str(), e.confidence))
            .collect();
        hits.sort_unstable();
        hits
    };
    assert_eq!(
        targets("exact"),
        [("HttpClient::dispatch", Confidence::Resolved)]
    );
    assert_eq!(
        targets("suffix"),
        [
            ("CustomHttpClient::dispatch", Confidence::Heuristic),
            ("HttpClient::dispatch", Confidence::Heuristic),
        ]
    );
    assert_eq!(
        targets("visible"),
        [("UserAccess::config", Confidence::Resolved)]
    );
    assert!(targets("ambiguous").is_empty());
    assert!(targets("common").is_empty());
    assert_eq!(targets("module_call"), [("len", Confidence::Resolved)]);
}
