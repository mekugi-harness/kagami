#![cfg(feature = "cli")]

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kagami"));
    cmd.current_dir(root).args(["--cache-dir", ".kagami"]);
    cmd
}

fn json(root: &Path, args: &[&str]) -> Value {
    let out = cli(root)
        .args(["--format", "json"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn traces_real_calls_across_files_and_cache_modes() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("main.rs"),
        "mod parser;\nfn main() {\n    parser::load();\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("parser.rs"),
        "pub fn load() { parse(); }\nfn parse() {}\n",
    )
    .unwrap();
    // A second eligible root reaches the same function.
    fs::write(root.join("worker.rs"), "fn worker() { load(); }\n").unwrap();
    fs::write(root.join(".deadcode-allowlist"), "worker\n").unwrap();

    let args = [
        "dead",
        "--explain",
        "parser.rs",
        "parse",
        "--path",
        "parser.rs",
    ];
    let cold = json(root, &args);
    assert_eq!(cold["status"], "live");
    assert_eq!(cold["scope"], "prod");
    assert_eq!(cold["steps"][0]["reason"], "entrypoint");
    assert_eq!(cold["steps"][0]["symbol"]["name"], "main");
    let load = &cold["steps"][1];
    assert_eq!(load["symbol"]["name"], "load");
    assert_eq!(load["file"], "main.rs");
    assert_eq!(load["line"], 3);
    assert_eq!(load["confidence"], "resolved");
    assert_eq!(cold["steps"][2]["symbol"], cold["target"]);
    assert_eq!(cold["steps"][2]["from"], 2);
    assert_eq!(cold["steps"][2]["edge_kind"], "calls");
    assert_eq!(json(root, &args), cold);
    assert_eq!(
        json(
            root,
            &["--no-cache", "dead", "--explain", "parser.rs", "parse"]
        ),
        cold
    );

    let md = cli(root).args(args).output().unwrap();
    let text = String::from_utf8(md.stdout).unwrap();
    assert!(text.contains("Live · `main` → `load` → `parse`"), "{text}");
    assert!(text.contains("`main.rs:3` · Resolved"));

    fs::write(
        root.join("index.scip.json"),
        r#"{"documents":[{"relative_path":"parser.rs","occurrences":[
        {"range":[0,7,11],"symbol":"scip rust load()","symbol_roles":1},
        {"range":[0,16,21],"symbol":"scip rust parse()","symbol_roles":0},
        {"range":[1,3,8],"symbol":"scip rust parse()","symbol_roles":1}
    ]}]}"#,
    )
    .unwrap();
    let scip = json(
        root,
        &[
            "--scip",
            "index.scip.json",
            "dead",
            "--explain",
            "parser.rs",
            "parse",
        ],
    );
    assert_eq!(scip["steps"][2]["confidence"], "exact");
}

#[test]
fn distinguishes_dead_excluded_and_unknown_symbols() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("main.rs"),
        "fn main() {}\nfn a() { b(); }\nfn b() { a(); }\nfn unused() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("types.rs"),
        "struct A { count: u32 }\nstruct B { count: u32 }\n",
    )
    .unwrap();
    let report = json(root, &["dead"]);
    for (name, reason) in [("a", "unreachable_cluster"), ("unused", "unreferenced")] {
        let d = json(root, &["dead", "--explain", "main.rs", name]);
        assert_eq!(d["status"], "dead");
        assert_eq!(d["reason"], reason);
        assert!(
            report["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["symbol"] == name && s["reason"] == reason)
        );
    }
    for (flag, reason) in [
        ("--no-clusters", "no_clusters"),
        ("--kinds=types", "kind"),
        ("--lang=go", "language"),
        ("--path=types.rs", "path"),
        ("--min-confidence=exact", "min_confidence"),
    ] {
        let d = json(root, &["dead", "--explain", "main.rs", "a", flag]);
        assert_eq!(d["status"], "excluded", "{flag}");
        assert_eq!(d["reason"], reason);
    }
    for (file, symbol, message) in [
        ("main.rs", "unus", "defined symbols"),
        ("missing.rs", "run", "not found"),
        ("types.rs", "count", "ambiguous symbol"),
    ] {
        let out = cli(root)
            .args(["dead", "--explain", file, symbol, "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(message), "{err}");
    }
}

#[test]
fn honors_configured_test_paths_and_scope() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("custom")).unwrap();
    fs::write(root.join(".kagami.toml"), "test_paths = [\"custom/**\"]\n").unwrap();
    fs::write(root.join("custom/run.rs"), "fn runner() { tested(); }\n").unwrap();
    fs::write(root.join("lib.rs"), "pub fn tested() {}\n").unwrap();
    let test = json(root, &["dead", "--explain", "custom/run.rs", "runner"]);
    assert_eq!(test["status"], "excluded");
    assert_eq!(test["reason"], "test_scope");
    let prod = json(root, &["dead", "--explain", "lib.rs", "tested"]);
    assert_eq!(prod["reason"], "unreferenced");
    let all = json(
        root,
        &["dead", "--scope", "all", "--explain", "lib.rs", "tested"],
    );
    assert_eq!(all["status"], "live");
    assert_eq!(all["steps"][0]["reason"], "test");
    assert_eq!(all["steps"][0]["symbol"]["name"], "runner");
}

#[test]
fn documents_and_env_refs_do_not_keep_code_live_but_wire_calls_do() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(root.join("main.rs"),"fn main() {\n let _ = \"turn/completed\";\n let _ = std::env::var(\"KEEP\");\n}\nfn unused_helper() {}\n").unwrap();
    fs::write(
        root.join("handlers.go"),
        "package handlers\nfunc rpc() { println(\"turn/completed\") }\n",
    )
    .unwrap();
    fs::write(
        root.join("export.sh"),
        "#!/bin/sh\nprovide() {\n export KEEP=\"yes\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("README.md"),
        "# Introduction\n\nSee `unused_helper`.\n\n## Doc\n",
    )
    .unwrap();

    for (file, name, edge) in [
        ("main.rs", "unused_helper", "doc_ref"),
        ("export.sh", "provide", "env_ref"),
    ] {
        let blast = json(root, &["blast-radius", file, name, "--include-env"]);
        assert!(
            blast["impacts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["edge_kind"] == edge)
        );
        let dead = json(root, &["dead", "--explain", file, name]);
        assert_eq!(dead["reason"], "unreferenced");
    }
    let wire = json(root, &["dead", "--explain", "handlers.go", "rpc"]);
    let step = &wire["steps"][1];
    assert_eq!(step["edge_kind"], "wire_rpc");
    assert_eq!(step["via_bridge"], "WireContract:rpc:turn/completed");
    assert_eq!(step["cross_lang"], true);
    assert_eq!(step["confidence"], "heuristic");
    assert_eq!(step["file"], "main.rs");
    assert_eq!(step["line"], 2);

    let doc = json(root, &["dead", "--explain", "README.md", "<doc>"]);
    assert_eq!(doc["target"]["kind"], "document");
    let section = json(root, &["dead", "--explain", "README.md", "#introduction"]);
    assert_eq!(section["steps"][0]["symbol"]["kind"], "document");
    assert_eq!(section["steps"][1]["via"], "markdown");
}

#[test]
fn explains_build_siblings_and_both_interface_prerequisites() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("linux.go"),
        "//go:build linux\npackage main\nfunc platform() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("windows.go"),
        "//go:build windows\npackage main\nfunc platform() {}\n",
    )
    .unwrap();
    fs::write(root.join(".deadcode-allowlist"), "linux.go\n").unwrap();
    fs::write(
        root.join("main.go"),
        r#"package main
type Reader interface { ReadThing() }
type Worker struct{}
func (w Worker) ReadThing() {}
func main() { var x Reader = Worker{}; _ = x }
"#,
    )
    .unwrap();

    let windows = json(root, &["dead", "--explain", "windows.go", "platform"]);
    assert_eq!(windows["steps"][0]["reason"], "allowlist");
    assert_eq!(windows["steps"][0]["symbol"]["file"], "linux.go");
    assert_eq!(windows["steps"][1]["via"], "go_build_sibling");

    let method = json(root, &["dead", "--explain", "main.go", "Worker.ReadThing"]);
    let steps = method["steps"].as_array().unwrap();
    let last = steps.last().unwrap();
    assert_eq!(last["via"], "implementation");
    for (field, name) in [("receiver", "Worker"), ("interface", "Reader")] {
        let i = last[field].as_u64().unwrap() as usize - 1;
        assert_eq!(steps[i]["symbol"]["name"], name);
        assert_eq!(steps[i]["from"], 1);
    }
}

#[test]
fn dynamic_uncertainty_flows_to_private_dependencies_only() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::write(
        root.join("main.go"),
        r#"package main
type Worker struct{}
func (Worker) Callback() { batch() }
func batch() { helper() }
func helper() { println(query) }
const query = 1
func unused() {}
func main() { _ = Worker{} }
"#,
    )
    .unwrap();
    let report = json(root, &["dead", "--min-confidence", "resolved"]);
    let names: Vec<_> = report["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["symbol"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["unused"]);
    let d = json(root, &["dead", "--explain", "main.go", "query"]);
    assert_eq!(d["confidence"], "heuristic");
    assert_eq!(d["reason"], "unreachable_cluster");
}
