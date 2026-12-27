use kagami::config::{resolve_target_root, shell_quote_arg};
use kagami::graph::CodeGraph;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius, analyze_blast_snapshot};
use kagami::walker::discover_files;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .output()
        .expect("git should spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_file_level_blast_radius_for_code_files_and_snapshot_parity() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let cache_dir = TempDir::new().unwrap();

    write_file(
        root,
        "src/core.rs",
        r#"
use crate::dep::dep_leaf;

pub fn alpha() -> i32 {
    internal_helper()
}

fn internal_helper() -> i32 {
    dep_leaf()
}

pub fn beta() -> i32 {
    42
}

#[test]
fn test_core_only() {
    crate::dep::test_only_dep();
}
"#,
    );
    write_file(
        root,
        "src/dep.rs",
        r#"
pub fn dep_leaf() -> i32 {
    1
}

pub fn test_only_dep() -> i32 {
    2
}
"#,
    );
    write_file(
        root,
        "src/app.rs",
        r#"
use crate::core::{alpha, beta};

pub fn app_entry() -> i32 {
    alpha() + beta()
}

#[test]
fn test_app_caller() {
    let _ = alpha();
}
"#,
    );
    write_file(
        root,
        "README.md",
        "# Guide\n\nSee `src/core.rs` for core logic.\n",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Omitting <Symbol> on a code file succeeds (exit 0), returns JSON with <file> target,
    //    includes external callers, callees, and doc refs, and excludes intra-file symbols.
    let out_json = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "blast-radius",
            "src/core.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out_json.status.success(),
        "file-level blast-radius failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out_json.stdout).unwrap();
    assert_eq!(report["target"]["name"].as_str(), Some("<file>"));
    assert_eq!(report["target"]["file"].as_str(), Some("src/core.rs"));
    let impacts = report["impacts"].as_array().unwrap();
    assert!(
        impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("app_entry")
                && i["direction"].as_str() == Some("caller")),
        "expected app_entry caller: {report}"
    );
    assert!(
        impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("dep_leaf")
                && i["direction"].as_str() == Some("callee")),
        "expected dep_leaf callee: {report}"
    );
    assert!(
        impacts
            .iter()
            .any(|i| i["file"].as_str() == Some("README.md")
                && i["direction"].as_str() == Some("caller")),
        "expected README.md doc ref caller: {report}"
    );
    assert!(
        !impacts
            .iter()
            .any(|i| i["file"].as_str() == Some("src/core.rs")),
        "intra-file symbols must not appear in file-level impacts: {report}"
    );

    // 2. Respects --direction callers, --no-tests, --no-docs, --limit, and Markdown format.
    let out_filtered = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "blast-radius",
            "src/core.rs",
            "--direction",
            "callers",
            "--no-tests",
            "--no-docs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out_filtered.status.success());
    let filtered: serde_json::Value = serde_json::from_slice(&out_filtered.stdout).unwrap();
    let f_impacts = filtered["impacts"].as_array().unwrap();
    assert!(
        f_impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("app_entry")),
        "expected app_entry caller: {filtered}"
    );
    assert!(
        f_impacts
            .iter()
            .all(|i| i["direction"].as_str() == Some("caller")),
        "callers-only must exclude callees: {filtered}"
    );
    assert!(
        !f_impacts
            .iter()
            .any(|i| i["is_test"].as_bool() == Some(true)),
        "--no-tests must exclude test callers: {filtered}"
    );
    assert!(
        !f_impacts
            .iter()
            .any(|i| i["file"].as_str() == Some("README.md")),
        "--no-docs must exclude markdown refs: {filtered}"
    );

    // 3. --no-tests also excludes callees reachable only from test functions in the target file.
    let out_callees_no_tests = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "blast-radius",
            "src/core.rs",
            "--direction",
            "callees",
            "--no-tests",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out_callees_no_tests.status.success());
    let callees_json: serde_json::Value =
        serde_json::from_slice(&out_callees_no_tests.stdout).unwrap();
    let c_impacts = callees_json["impacts"].as_array().unwrap();
    assert!(
        c_impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("dep_leaf")),
        "expected dep_leaf callee: {callees_json}"
    );
    assert!(
        !c_impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("test_only_dep")),
        "--no-tests must not seed test functions inside target file: {callees_json}"
    );

    // 4. Markdown output renders clean <file> header and respects --limit.
    let out_md = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "src/core.rs",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(out_md.status.success());
    let md_str = String::from_utf8_lossy(&out_md.stdout);
    assert!(
        md_str.contains("## Blast Radius: `<file>` (rust — `src/core.rs:"),
        "unexpected md header: {md_str}"
    );
    assert!(
        md_str.contains("Showing 1 of"),
        "expected --limit truncation note: {md_str}"
    );

    // 5. Missing file still exits 2 with a clear error.
    let out_missing = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "src/nonexistent.rs",
        ])
        .output()
        .unwrap();
    assert_eq!(out_missing.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out_missing.stderr).contains("no symbols found"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out_missing.stderr)
    );

    // 6. Direct library parity between analyze_blast_radius and analyze_blast_snapshot.
    kagami::cache::set_cache_base_dir_override(cache_dir.path().to_path_buf());
    let empty_ignores = globset::GlobSet::empty();
    let files = discover_files(root, &empty_ignores, None).unwrap();
    let full = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot(root, &files).expect("snapshot should exist");
    let opts = BlastOptions {
        depth: 3,
        direction: Direction::Both,
        cross_lang: true,
        include_env: false,
        include_tests: true,
        include_docs: true,
    };
    let r_full = analyze_blast_radius(&full, "src/core.rs", "", &opts).unwrap();
    let r_snap = analyze_blast_snapshot(&snap, "src/core.rs", "", &opts).unwrap();
    assert_eq!(r_full.target.qualified_name, r_snap.target.qualified_name);
    assert_eq!(r_full.total_impacted, r_snap.total_impacted);
    assert_eq!(
        serde_json::to_value(&r_full).unwrap(),
        serde_json::to_value(&r_snap).unwrap()
    );
}

#[test]
fn rust_include_callers_follow_scope_filters_and_warm_edits() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let cache = TempDir::new().unwrap();
    git(root, &["init", "-q"]);
    write_file(
        root,
        ".kagami.toml",
        "test_paths = ['src/mock.js']\nignore = ['src/ignored.js']\n",
    );
    write_file(
        root,
        "src/utils.js",
        "function edit() {}\nfunction sibling() {}\n",
    );
    write_file(root, "src/another.js", "function other() {}\n");
    write_file(root, "src/mock.js", "function helper() {}\n");
    write_file(root, "src/ignored.js", "function ignored() {}\n");
    write_file(root, "src/data.bin", "bytes");
    write_file(
        root,
        "src/globals.rs",
        r##"fn install_globals() {
    let _ = concat!("", include_str!("utils.js"), include_str!("./utils.js"));
    let _ = include_str!("mock.js");
    let _ = include_str!("ignored.js");
    let _ = include_bytes!("data.bin");
}
static BYTES: &[u8] = std::r#include_bytes![
    /* path */ r#"utils.js"#,
];
#[test]
fn also_embeds() { let _ = include_str!("utils.js"); }
fn start() { install_globals(); }
"##,
    );
    let replay = r#"fn install_prefix_hooks() { let _ = concat!("", include_str!("utils.js")); }"#;
    write_file(root, "src/replay.rs", replay);
    write_file(root, "guide.md", "[Utilities](src/utils.js)\n");

    let blast = |file: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kagami"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("--root")
            .arg(root)
            .arg("--cache-dir")
            .arg(cache.path())
            .args(["blast-radius", file, "--format", "json"])
            .args(args)
            .output()
            .unwrap()
    };
    let query = |file, args: &[&str]| -> serde_json::Value {
        let result = blast(file, args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    };
    let callers = |extra: &[&str]| {
        let mut args = vec!["--direction", "callers", "--no-docs"];
        args.extend_from_slice(extra);
        query("src/utils.js", &args)
    };
    let cold = callers(&[]);
    assert_eq!(cold["target"]["name"], "<file>");
    let rows = cold["impacts"].as_array().unwrap();
    assert_eq!(rows.len(), 5, "{cold}");
    for (row, (file, name)) in rows.iter().zip([
        ("src/globals.rs", "install_globals"),
        ("src/globals.rs", "BYTES"),
        ("src/globals.rs", "also_embeds"),
        ("src/replay.rs", "install_prefix_hooks"),
    ]) {
        assert_eq!(row["file"], file);
        assert_eq!(row["symbol"], name);
        assert_eq!(row["hop"], 1);
        assert_eq!(row["direction"], "caller");
        assert_eq!(row["edge_kind"], "imports");
        assert_eq!(row["confidence"], "exact");
        assert_eq!(row["via_bridge"], "FileRef:src/utils.js");
        assert_eq!(row["cross_lang"], true);
    }
    assert_eq!(rows[4]["symbol"], "start");
    assert_eq!(rows[4]["hop"], 2);
    assert_eq!(cold, callers(&[]));
    assert_eq!(cold, callers(&["--no-cache"]));
    assert_eq!(cold, callers(&["--path", "src"]));
    assert_eq!(
        callers(&["--no-cross-lang"])["impacts"],
        serde_json::json!([])
    );
    let scoped = callers(&[
        "--depth",
        "1",
        "--no-tests",
        "--path",
        "src/globals.rs",
        "src/utils.js",
    ]);
    assert_eq!(scoped["impacts"], serde_json::json!([rows[0], rows[1]]));

    let named = query("src/utils.js", &["edit", "--direction", "callers"]);
    let named_rows = named["impacts"].as_array().unwrap();
    assert_eq!(named_rows[0]["file"], "guide.md");
    assert_eq!(named_rows[0]["edge_kind"], "doc_ref");
    assert_eq!(&named_rows[1..], rows);
    let outgoing = query(
        "src/globals.rs",
        &["install_globals", "--direction", "callees", "--no-tests"],
    );
    let files = outgoing["impacts"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{outgoing}");
    assert_eq!(files[0]["symbol"], "src/utils.js");
    assert_eq!(files[0]["edge_kind"], "imports");
    assert_eq!(files[0]["via_bridge"], "FileRef:src/utils.js");
    assert_eq!(blast("src/data.bin", &[]).status.code(), Some(2));

    write_file(
        root,
        "src/replay.rs",
        &replay.replace("utils.js", "another.js"),
    );
    let old = callers(&[]);
    assert_eq!(
        old["impacts"],
        serde_json::json!([rows[0], rows[1], rows[2], rows[4]])
    );
    let new = query("src/another.js", &["--direction", "callers"]);
    assert_eq!(new["impacts"].as_array().unwrap().len(), 1);
    assert_eq!(new["impacts"][0]["symbol"], "install_prefix_hooks");
    assert_eq!(new["impacts"][0]["via_bridge"], "FileRef:src/another.js");
}

#[test]
fn test_multi_value_path_flag_across_subcommands() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let dup_body = r#"
pub fn dup_work(items: &[i32], bias: i32) -> i32 {
    let mut acc = bias;
    for &x in items {
        if x > 10 {
            acc += x * 2;
        } else if x > 0 {
            acc += x + 1;
        } else {
            acc -= 1;
        }
    }
    acc
}
"#;
    write_file(
        root,
        "src/a.rs",
        &format!("pub fn dead_a() -> i32 {{ 1 }}\n{dup_body}"),
    );
    write_file(
        root,
        "src/b.rs",
        &format!(
            "pub fn dead_b() -> i32 {{ 2 }}\n{}",
            dup_body.replace("dup_work", "dup_work_b")
        ),
    );
    write_file(root, "src/c.rs", "pub fn dead_c() -> i32 { 3 }\n");
    write_file(root, "src/d.rs", "pub fn dead_d() -> i32 { 4 }\n");

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. dead --path a b c --format json (multi-value single --path)
    let dead_multi = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "dead",
            "--path",
            "src/a.rs",
            "src/b.rs",
            "src/c.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dead_multi.status.success(),
        "multi-value --path failed: {}",
        String::from_utf8_lossy(&dead_multi.stderr)
    );
    let dead_json: serde_json::Value = serde_json::from_slice(&dead_multi.stdout).unwrap();
    let syms: Vec<&str> = dead_json["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["symbol"].as_str())
        .collect();
    assert!(syms.contains(&"dead_a"), "missing dead_a: {syms:?}");
    assert!(syms.contains(&"dead_b"), "missing dead_b: {syms:?}");
    assert!(syms.contains(&"dead_c"), "missing dead_c: {syms:?}");
    assert!(
        !syms.contains(&"dead_d"),
        "dead_d should be filtered out: {syms:?}"
    );

    // 2. Mixed repeatable + multi-value --path src/a.rs --path src/b.rs src/c.rs
    let dead_mixed = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "dead",
            "--path",
            "src/a.rs",
            "--path",
            "src/b.rs",
            "src/c.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dead_mixed.status.success(),
        "mixed repeatable + multi-value --path failed: {}",
        String::from_utf8_lossy(&dead_mixed.stderr)
    );
    let mixed_json: serde_json::Value = serde_json::from_slice(&dead_mixed.stdout).unwrap();
    let mixed_syms: Vec<&str> = mixed_json["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["symbol"].as_str())
        .collect();
    assert!(
        mixed_syms.contains(&"dead_a")
            && mixed_syms.contains(&"dead_b")
            && mixed_syms.contains(&"dead_c")
    );
    assert!(!mixed_syms.contains(&"dead_d"));

    // 3. Pre-subcommand multi-value --path src/a.rs src/b.rs dead --format json
    let pre_sub = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "src/a.rs",
            "src/b.rs",
            "dead",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        pre_sub.status.success(),
        "pre-subcommand multi-value --path failed: {}",
        String::from_utf8_lossy(&pre_sub.stderr)
    );
    let pre_json: serde_json::Value = serde_json::from_slice(&pre_sub.stdout).unwrap();
    let pre_syms: Vec<&str> = pre_json["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["symbol"].as_str())
        .collect();
    assert!(pre_syms.contains(&"dead_a") && pre_syms.contains(&"dead_b"));
    assert!(!pre_syms.contains(&"dead_c"));

    // 4. similar --path src/a.rs src/b.rs --min-nodes 8 --format json
    let sim_multi = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "similar",
            "--path",
            "src/a.rs",
            "src/b.rs",
            "--min-nodes",
            "8",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        sim_multi.status.success(),
        "similar multi-value --path failed: {}",
        String::from_utf8_lossy(&sim_multi.stderr)
    );
    let sim_json: serde_json::Value = serde_json::from_slice(&sim_multi.stdout).unwrap();
    assert!(
        !sim_json.as_array().unwrap().is_empty(),
        "expected similar pair between src/a.rs and src/b.rs: {sim_json}"
    );

    // 5. blast-radius src/a.rs --path src/a.rs src/b.rs --format json
    let blast_multi = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "blast-radius",
            "src/a.rs",
            "--path",
            "src/a.rs",
            "src/b.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_multi.status.success(),
        "blast-radius multi-value --path failed: {}",
        String::from_utf8_lossy(&blast_multi.stderr)
    );
}

#[test]
fn test_cross_root_path_error_is_deduplicated_and_actionable() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(
        &parent,
        "codex-rs/core/src/lib.rs",
        "pub fn parent_fn() {}\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init parent"]);

    let sub_src = dir.path().join("sub_src");
    fs::create_dir_all(&sub_src).unwrap();
    git(&sub_src, &["init", "-b", "main"]);
    write_file(&sub_src, "src/one.rs", "pub fn sub_one() {}\n");
    write_file(&sub_src, "src/two.rs", "pub fn sub_two() {}\n");
    write_file(&sub_src, "src/three.rs", "pub fn sub_three() {}\n");
    git(&sub_src, &["add", "."]);
    git(&sub_src, &["commit", "-m", "init sub"]);

    git(
        &parent,
        &[
            "submodule",
            "add",
            sub_src.to_str().unwrap(),
            "codex-rs/nested-sub",
        ],
    );
    git(&parent, &["commit", "-m", "add submodule"]);

    let bin = env!("CARGO_BIN_EXE_kagami");
    let out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "codex-rs/**",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "cross-root glob must error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let canon_parent = parent.canonicalize().unwrap();
    let canon_sub = parent.join("codex-rs/nested-sub").canonicalize().unwrap();

    assert!(
        stderr.contains("target paths span multiple git roots:"),
        "missing header: {stderr}"
    );
    // Deduplicated: submodule root appears only once in the bullet list even though 3 files matched.
    let sub_bullet = format!("  - 'codex-rs/**' -> {}", canon_sub.display());
    assert_eq!(
        stderr.matches(&sub_bullet).count(),
        1,
        "expected deduplicated root entry, got: {stderr}"
    );
    // Actionable copy-pasteable commands for both detected roots:
    let expected_parent_cmd = format!(
        "kagami --root {} --no-cache dead --format json",
        shell_quote_arg(&canon_parent.to_string_lossy())
    );
    let expected_sub_cmd = format!(
        "kagami --root {} --no-cache dead --format json",
        shell_quote_arg(&canon_sub.to_string_lossy())
    );
    assert!(
        stderr.contains(&expected_parent_cmd),
        "missing parent command '{expected_parent_cmd}' in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(&expected_sub_cmd),
        "missing sub command '{expected_sub_cmd}' in stderr:\n{stderr}"
    );

    // Library error Display also includes actionable --root hints.
    let lib_err = resolve_target_root(&parent, &["codex-rs/**".to_string()], None)
        .unwrap_err()
        .to_string();
    assert!(lib_err.contains("Run separately per git root:"));
    assert!(lib_err.contains(&format!(
        "kagami --root {}",
        shell_quote_arg(&canon_sub.to_string_lossy())
    )));

    // Shell quoting edge cases.
    assert_eq!(shell_quote_arg("/tmp/simple-path_1"), "/tmp/simple-path_1");
    assert_eq!(shell_quote_arg("/tmp/my repo"), "'/tmp/my repo'");
    assert_eq!(shell_quote_arg("a'b"), "'a'\\''b'");

    let explain = [
        "dead",
        "--explain",
        "codex-rs/nested-sub/src/one.rs",
        "sub_one",
    ];
    let nested = Command::new(bin)
        .current_dir(&parent)
        .args(["--no-cache", "--format", "json"])
        .args(explain)
        .output()
        .unwrap();
    assert!(nested.status.success());
    let report: serde_json::Value = serde_json::from_slice(&nested.stdout).unwrap();
    assert_eq!(report["target"]["file"], "src/one.rs");
    assert_eq!(report["reason"], "unreferenced");

    let conflict = Command::new(bin)
        .current_dir(&parent)
        .args(["--no-cache", "--path", "codex-rs/core/src/lib.rs"])
        .args(explain)
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    let retry = String::from_utf8(conflict.stderr).unwrap();
    assert!(
        retry.contains(&format!(
            "kagami --root {} --no-cache dead --explain src/one.rs sub_one",
            shell_quote_arg(&canon_sub.to_string_lossy())
        )),
        "{retry}"
    );

    // Cross-root blast-radius conflict suggests ONLY the owning checkout of <file_path>.
    let blast_conflict = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            "codex-rs/core/src/lib.rs",
            "blast-radius",
            "codex-rs/nested-sub/src/one.rs",
            "sub_one",
        ])
        .output()
        .unwrap();
    assert!(!blast_conflict.status.success());
    let b_stderr = String::from_utf8_lossy(&blast_conflict.stderr);
    let expected_blast_sub = format!(
        "kagami --root {} --no-cache blast-radius src/one.rs sub_one",
        shell_quote_arg(&canon_sub.to_string_lossy())
    );
    assert!(
        b_stderr.contains(&expected_blast_sub),
        "expected rebased owning-root blast-radius command '{expected_blast_sub}', got:\n{b_stderr}"
    );
    assert!(
        !b_stderr.contains(&format!(
            "kagami --root {} --no-cache blast-radius",
            shell_quote_arg(&canon_parent.to_string_lossy())
        )),
        "must not suggest non-owning checkout for blast-radius:\n{b_stderr}"
    );
}

#[test]
fn test_review_regressions_doc_refs_on_empty_or_test_only_file_and_command_named_path() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let cache_dir = TempDir::new().unwrap();

    write_file(root, "src/only_tests.rs", "#[test]\nfn only_test_fn() {}\n");
    write_file(
        root,
        "src/reexport.rs",
        "// module marker without symbols\n",
    );
    write_file(
        root,
        "docs/guide.md",
        "# Guide\n\nCovers `src/only_tests.rs` and `src/reexport.rs`.\n",
    );
    write_file(
        root,
        "dead/helper.rs",
        "pub fn dead_dir_fn() -> i32 { 1 }\n",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Test-only code file with --no-tests still reports non-test Markdown FileRef callers.
    let out_test_only = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "blast-radius",
            "src/only_tests.rs",
            "--no-tests",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out_test_only.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_test_only.stderr)
    );
    let test_only_json: serde_json::Value = serde_json::from_slice(&out_test_only.stdout).unwrap();
    assert!(
        test_only_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["file"].as_str() == Some("docs/guide.md")),
        "expected docs/guide.md FileRef even with --no-tests on test-only file: {test_only_json}"
    );

    // 2. Symbol-less code file referenced by Markdown docs succeeds in both full & snapshot paths.
    let out_empty = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_dir.path().to_str().unwrap(),
            "blast-radius",
            "src/reexport.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out_empty.status.success(),
        "symbol-less file with doc ref failed: {}",
        String::from_utf8_lossy(&out_empty.stderr)
    );
    let empty_json: serde_json::Value = serde_json::from_slice(&out_empty.stdout).unwrap();
    assert_eq!(
        empty_json["target"]["file"].as_str(),
        Some("src/reexport.rs")
    );
    assert!(
        empty_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["file"].as_str() == Some("docs/guide.md")),
        "expected docs/guide.md FileRef on symbol-less file: {empty_json}"
    );

    // 3. Command-named directory `--path dead similar` does not mistake `dead` for the subcommand.
    let out_cmd_dir = Command::new(bin)
        .args([
            "--root",
            root.to_str().unwrap(),
            "--no-cache",
            "--path",
            "dead",
            "similar",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        out_cmd_dir.status.success(),
        "--path dead similar failed: {}",
        String::from_utf8_lossy(&out_cmd_dir.stderr)
    );
}
