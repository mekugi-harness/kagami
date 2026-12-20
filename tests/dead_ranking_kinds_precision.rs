use globset::GlobSet;
use kagami::graph::CodeGraph;
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead};
use kagami::model::{Confidence, Language, SymbolKind, Visibility};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn build_test_graph(root: &Path) -> kagami::graph::CodeGraph {
    let files = discover_files(root, &GlobSet::empty(), None).unwrap();
    CodeGraph::build(root, &files, false).unwrap()
}

#[test]
fn rust_three_tier_visibility_and_crate_local_ranking() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
pub fn public_free_fn() {}

pub(crate) struct Worker;

impl Worker {
    pub(crate) fn internal_method(&self) {}
    fn private_method(&self) {}
    pub fn public_method(&self) {}
}

pub(super) fn super_fn() {}
pub(in crate::sub) fn in_path_fn() {}
pub(self) fn self_fn() {}
fn private_free_fn() {}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);

    let vis_of = |qname: &str| {
        graph
            .symbols
            .values()
            .find(|s| s.qualified_name == qname)
            .unwrap_or_else(|| panic!("missing symbol {qname}"))
            .visibility
    };
    assert_eq!(vis_of("public_free_fn"), Visibility::Public);
    assert_eq!(vis_of("Worker::public_method"), Visibility::Public);
    assert_eq!(vis_of("Worker::internal_method"), Visibility::Internal);
    assert_eq!(vis_of("super_fn"), Visibility::Internal);
    assert_eq!(vis_of("in_path_fn"), Visibility::Internal);
    assert_eq!(vis_of("Worker::private_method"), Visibility::Private);
    assert_eq!(vis_of("private_free_fn"), Visibility::Private);
    assert_eq!(vis_of("self_fn"), Visibility::Private);

    let report = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            kinds: DeadKinds::Callables,
            ..Default::default()
        },
    );

    let pos = |qname: &str| {
        report
            .symbols
            .iter()
            .position(|s| s.symbol == qname)
            .unwrap_or_else(|| panic!("expected {qname} in dead symbols: {:?}", report.symbols))
    };

    let internal_method = report
        .symbols
        .iter()
        .find(|s| s.symbol == "Worker::internal_method")
        .unwrap();
    assert_eq!(
        internal_method.confidence,
        Confidence::Resolved,
        "pub(crate) method should not be demoted to Heuristic"
    );

    let pub_free_idx = pos("public_free_fn");
    assert!(
        pos("Worker::internal_method") < pub_free_idx,
        "crate-local pub(crate) method must rank ahead of Public free function"
    );
    assert!(
        pos("Worker::private_method") < pub_free_idx,
        "crate-local private method must rank ahead of Public free function"
    );
    assert!(
        pos("private_free_fn") < pub_free_idx,
        "private free function must rank ahead of Public free function"
    );
    assert!(
        pos("super_fn") < pub_free_idx,
        "pub(super) function must rank ahead of Public free function"
    );
}

#[test]
fn dead_kinds_defaults_to_code_and_excludes_docs() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
fn main() {}
fn unused_fn() {}
struct UnusedStruct;
enum UnusedEnum { A }
const UNUSED_CONST: usize = 42;
"#,
    )
    .unwrap();
    fs::write(
        root.join("docs/orphan.md"),
        "# Orphan Doc\n\nNo links here.\n",
    )
    .unwrap();

    assert_eq!(DeadOptions::default().kinds, DeadKinds::Code);

    let graph = build_test_graph(root);
    let report = analyze_dead(&graph, &DeadOptions::default());
    let names: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
    assert!(names.contains("unused_fn"));
    assert!(names.contains("UnusedStruct"));
    assert!(names.contains("UnusedEnum"));
    assert!(names.contains("UNUSED_CONST"));
    assert!(
        report
            .symbols
            .iter()
            .all(|s| !matches!(s.kind, SymbolKind::Document | SymbolKind::Section)),
        "DeadKinds::Code must exclude Markdown docs"
    );

    let bin = env!("CARGO_BIN_EXE_kagami");
    let out_default = Command::new(bin)
        .args(["--no-cache", "--root"])
        .arg(root)
        .args(["dead", "--format", "json"])
        .output()
        .unwrap();
    assert!(out_default.status.success());
    let json_default: serde_json::Value = serde_json::from_slice(&out_default.stdout).unwrap();
    let default_syms: HashSet<String> = json_default["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["symbol"].as_str().unwrap().to_string())
        .collect();
    assert!(default_syms.contains("unused_fn"));
    assert!(default_syms.contains("UnusedStruct"));
    assert!(default_syms.contains("UNUSED_CONST"));
    assert!(
        json_default["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["lang"] != "markdown"),
        "default CLI dead should exclude markdown docs"
    );

    let out_callables = Command::new(bin)
        .args(["--no-cache", "--root"])
        .arg(root)
        .args(["dead", "--kinds", "callables", "--format", "json"])
        .output()
        .unwrap();
    assert!(out_callables.status.success());
    let json_callables: serde_json::Value = serde_json::from_slice(&out_callables.stdout).unwrap();
    let callable_syms: HashSet<String> = json_callables["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["symbol"].as_str().unwrap().to_string())
        .collect();
    assert!(callable_syms.contains("unused_fn"));
    assert!(!callable_syms.contains("UnusedStruct"));

    let out_md = Command::new(bin)
        .args(["--no-cache", "--root"])
        .arg(root)
        .args(["dead", "--lang", "md", "--format", "json"])
        .output()
        .unwrap();
    assert!(out_md.status.success());
    let json_md: serde_json::Value = serde_json::from_slice(&out_md.stdout).unwrap();
    assert!(
        json_md["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["file"] == "docs/orphan.md"),
        "--lang md should still default to docs"
    );
}

#[test]
fn bug_a_external_rust_type_path_does_not_mark_same_file_method_alive() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"bug_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
use std::collections::BTreeMap;

pub(crate) struct CompactionTurnMetadata;
impl CompactionTurnMetadata {
    pub(crate) fn new() -> Self {
        Self
    }
}

pub(crate) struct ShellSnapshotSandbox;
impl ShellSnapshotSandbox {
    pub(crate) fn new() -> Self {
        Self
    }
}

fn main() {
    let _m: BTreeMap<String, usize> = BTreeMap::new();
    let _e = anyhow::Error::new("boom");
}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);
    let report = analyze_dead(&graph, &DeadOptions::default());
    let dead: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
    assert!(
        dead.contains("CompactionTurnMetadata::new"),
        "BTreeMap::new() must not mark CompactionTurnMetadata::new alive; dead={dead:?}"
    );
    assert!(
        dead.contains("ShellSnapshotSandbox::new"),
        "anyhow::Error::new() must not mark ShellSnapshotSandbox::new alive; dead={dead:?}"
    );
}

#[test]
fn bug_b_cross_crate_call_does_not_resolve_crate_internal_method() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("crate-a/src")).unwrap();
    fs::create_dir_all(root.join("crate-b/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\n",
    )
    .unwrap();
    fs::write(
        root.join("crate-a/Cargo.toml"),
        "[package]\nname = \"crate-a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crate-b/Cargo.toml"),
        "[package]\nname = \"crate-b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crate-a/src/main.rs"),
        r#"
fn main() {
    let req = tiny_http::Request::default();
    req.respond();
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("crate-b/src/lib.rs"),
        r#"
pub(crate) struct RpcClient;
impl RpcClient {
    pub(crate) fn respond(&self) {}
}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);
    let report = analyze_dead(&graph, &DeadOptions::default());
    let dead: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
    assert!(
        dead.contains("RpcClient::respond"),
        "cross-crate req.respond() must not mark pub(crate) RpcClient::respond alive; dead={dead:?}"
    );
}

#[test]
fn bug_c_same_crate_receiver_disambiguation_and_macro_let_shadowing() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("proto/src")).unwrap();
    fs::create_dir_all(root.join("fs-crate/src")).unwrap();
    fs::create_dir_all(root.join("core/src/session")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"proto\", \"fs-crate\", \"core\"]\n",
    )
    .unwrap();
    for name in ["proto", "fs-crate", "core"] {
        fs::write(
            root.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
    }
    fs::write(
        root.join("proto/src/lib.rs"),
        r#"
pub enum PermissionProfile { Enabled }
impl PermissionProfile {
    pub fn network_sandbox_policy(&self) -> bool { true }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("fs-crate/src/lib.rs"),
        r#"
pub struct EnvironmentAccess;
impl EnvironmentAccess {
    pub fn cache_key(&self) -> String { String::new() }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("core/src/shell_snapshot_sandbox.rs"),
        r#"
pub(crate) struct ShellSnapshotSandbox;
impl ShellSnapshotSandbox {
    pub(crate) fn cache_key(&self) -> String { String::new() }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("core/src/session/turn_context.rs"),
        r#"
pub(crate) struct TurnContext;
impl TurnContext {
    pub(crate) fn network_sandbox_policy(&self) -> bool { false }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("core/src/session/file_audio.rs"),
        r#"
pub(crate) fn snapshot() -> usize { 0 }
"#,
    )
    .unwrap();
    fs::write(
        root.join("core/src/session/mod.rs"),
        r#"
pub(crate) mod file_audio;
pub(crate) mod turn_context;

pub fn run_session(items: Vec<(usize, ())>) {
    let permission_profile = get_profile();
    let _p = permission_profile.network_sandbox_policy();
    let _c: Vec<_> = items.iter().map(|(_, access)| access.cache_key()).collect();
    my_try_join!(async {
        let snapshot = 42usize;
        Some(snapshot)
    });
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("core/src/main.rs"),
        r#"
mod session;
mod shell_snapshot_sandbox;
fn main() {
    session::run_session(Vec::new());
}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);
    let report = analyze_dead(
        &graph,
        &DeadOptions {
            langs: Some(HashSet::from([Language::Rust])),
            ..Default::default()
        },
    );
    let dead: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
    assert!(
        dead.contains("TurnContext::network_sandbox_policy"),
        "permission_profile.network_sandbox_policy() must not mark TurnContext::network_sandbox_policy alive; dead={dead:?}"
    );
    assert!(
        dead.contains("ShellSnapshotSandbox::cache_key"),
        "access.cache_key() must not mark ShellSnapshotSandbox::cache_key alive; dead={dead:?}"
    );
    assert!(
        dead.contains("snapshot"),
        "let snapshot inside macro must not mark file_audio::snapshot alive; dead={dead:?}"
    );
}

#[test]
fn rust_lib_crate_pub_methods_on_pub_types_are_live_while_internal_and_bin_stay_dead() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        r#"[package]
name = "imgpack_like"
version = "0.1.0"
edition = "2021"

[lib]
name = "imgpack_like"
path = "src/lib.rs"

[[bin]]
name = "imgpack_like"
path = "src/main.rs"
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"
mod sub;

pub struct Gallery {
    count: usize,
}

impl Gallery {
    pub fn archive_count(&self) -> usize {
        self.count
    }

    pub fn list(&self) -> usize {
        self.list_filtered()
    }

    fn list_filtered(&self) -> usize {
        self.count
    }

    fn genuinely_dead_private(&self) {}
    pub(crate) fn genuinely_dead_internal(&self) {}
}

pub(crate) struct InternalWorker;

impl InternalWorker {
    pub fn internal_worker_pub_method(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gallery_list() {
        let g = Gallery { count: 1 };
        assert_eq!(g.list(), 1);
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/sub.rs"),
        r#"
use crate::Gallery;

impl Gallery {
    pub fn sub_api(&self) -> usize {
        self.count
    }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
pub struct BinOnlyStruct;

impl BinOnlyStruct {
    pub fn bin_unused_pub_method(&self) {}
}

fn main() {}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);
    let report = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            kinds: DeadKinds::Callables,
            ..Default::default()
        },
    );
    let dead: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();

    assert!(
        !dead.contains("Gallery::archive_count"),
        "pub method on pub struct in lib.rs must not be flagged dead: {dead:?}"
    );
    assert!(
        !dead.contains("Gallery::list"),
        "pub method on pub struct in lib.rs (also called by tests) must not be flagged dead: {dead:?}"
    );
    assert!(
        !dead.contains("Gallery::list_filtered"),
        "private helper called by pub lib method must stay live: {dead:?}"
    );
    assert!(
        !dead.contains("Gallery::sub_api"),
        "pub method on pub library struct defined in submodule must not be flagged dead: {dead:?}"
    );
    assert!(
        dead.contains("Gallery::genuinely_dead_private"),
        "private dead method on pub struct must remain dead: {dead:?}"
    );
    assert!(
        dead.contains("Gallery::genuinely_dead_internal"),
        "pub(crate) dead method on pub struct must remain dead: {dead:?}"
    );
    assert!(
        dead.contains("InternalWorker::internal_worker_pub_method"),
        "pub method on pub(crate) struct must remain dead: {dead:?}"
    );
    assert!(
        dead.contains("BinOnlyStruct::bin_unused_pub_method"),
        "pub method on bin-target struct in src/main.rs must remain dead: {dead:?}"
    );
}

#[test]
fn rust_bin_only_crate_pub_methods_stay_dead() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"bin_only\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        r#"
pub struct CliHelper;

impl CliHelper {
    pub fn unused(&self) {}
}

fn main() {}
"#,
    )
    .unwrap();

    let graph = build_test_graph(root);
    let report = analyze_dead(
        &graph,
        &DeadOptions {
            scope: DeadScope::Prod,
            kinds: DeadKinds::Callables,
            ..Default::default()
        },
    );
    let dead: HashSet<&str> = report.symbols.iter().map(|s| s.symbol.as_str()).collect();
    assert!(
        dead.contains("CliHelper::unused"),
        "pub method in bin-only crate must remain flagged dead: {dead:?}"
    );
}
