use kagami::cache::CacheStore;
use kagami::config::resolve_target_root;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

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
        .expect("git command should spawn");
    assert!(
        out.status.success(),
        "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

const DUP_BODY_RUST: &str = r#"
pub fn compute_metric(items: &[i32], bias: i32) -> i32 {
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

#[test]
fn empty_git_directory_keeps_scoped_queries_in_the_parent_checkout() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    fs::create_dir_all(root.join("helper/.git")).unwrap();
    write_file(root, ".kagami.toml", "ignore = [\"helper/ignored.rs\"]\n");
    write_file(root, ".deadcode-allowlist", "registered\n");
    write_file(root, "helper/ignored.rs", "fn ignored() {}\n");
    write_file(
        root,
        "helper/mod.rs",
        &format!("pub fn registered() {{}}\nfn orphan() {{}}\n{DUP_BODY_RUST}"),
    );
    write_file(
        root,
        "main.rs",
        "mod helper;\nfn main() { helper::compute_metric(&[1], 2); }\n",
    );
    write_file(root, "peer.rs", DUP_BODY_RUST);

    let cache = TempDir::new().unwrap();
    let run = |cwd: &Path, args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_kagami"))
            .current_dir(cwd)
            .arg("--cache-dir")
            .arg(cache.path())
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
    };

    let file = "helper/mod.rs";
    for scope in [file, "help*/mod.rs"] {
        let blast = run(
            root,
            &[
                "blast-radius",
                file,
                "compute_metric",
                "--path",
                scope,
                "main.rs",
            ],
        );
        assert_eq!(blast["target"]["file"], file);
        assert_eq!(blast["impacts"][0]["file"], "main.rs");
        assert_eq!(blast["impacts"][0]["symbol"], "main");
    }

    let helper = root.join("helper");
    let parent_store = CacheStore::with_base_dir(root, Some(cache.path()));
    let helper_store = CacheStore::with_base_dir(&helper, Some(cache.path()));
    assert!(parent_store.shared_blobs_dir().unwrap().is_dir());
    for scope in ["helper", "help*/*.rs"] {
        let dead = run(root, &["dead", "--path", scope]);
        let symbols = dead["symbols"].as_array().unwrap();
        assert_eq!(symbols.len(), 1, "{dead}");
        assert_eq!(symbols[0]["symbol"], "orphan");
        assert_eq!(symbols[0]["file"], file);
    }
    assert!(parent_store.graph_path().is_file());
    assert!(!helper_store.dir().exists());

    let explain = run(root, &["dead", "--explain", file, "compute_metric"]);
    assert_eq!(explain["status"], "live");
    assert_eq!(explain["target"]["file"], file);
    let pairs = run(
        root,
        &["similar", "--path", "help*/mod.rs", "--min-nodes", "8"],
    );
    assert!(
        pairs.as_array().unwrap().iter().any(|pair| {
            let files = [&pair["file_a"], &pair["file_b"]];
            files.iter().any(|f| *f == file) && files.iter().any(|f| *f == "peer.rs")
        }),
        "{pairs}"
    );

    // An explicit non-Git root still owns its own scoped extract cache.
    let local = run(
        &helper,
        &[
            "blast-radius",
            "mod.rs",
            "compute_metric",
            "--path",
            "mod.rs",
        ],
    );
    assert_eq!(local["target"]["file"], "mod.rs");
    assert!(helper_store.cache_path().is_file());
    assert!(helper_store.shared_blobs_dir().is_none());
}

#[test]
fn incomplete_git_directories_do_not_hide_a_real_nested_checkout() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main", "nested"]);
    let nested = root.join("nested").canonicalize().unwrap();
    write_file(root, "nested/helper/.git/HEAD", "ref: refs/heads/main\n");
    fs::create_dir_all(nested.join("helper/.git/objects")).unwrap();
    let target = "nested/helper/missing.rs";
    let resolved = resolve_target_root(root, &[], Some(target)).unwrap();
    assert_eq!(resolved.root, nested);
    assert_eq!(resolved.file_path.as_deref(), Some("helper/missing.rs"));

    write_file(root, "nested/helper/.git/commondir", "../../.git\n");
    write_file(root, "other/.git", "gitdir: missing\n");
    for path in [target, "other/missing.rs"] {
        let err = resolve_target_root(root, &["nested/main.rs".into()], Some(path)).unwrap_err();
        assert!(err.to_string().contains("multiple git roots"), "{err}");
    }
}

#[test]
fn test_worktree_dead_similar_blast_radius_isolation_and_configs() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();

    git(&parent, &["init", "-b", "main"]);

    // Parent repo files: main calls worktree_dead_fn and target_fn so any cross-branch leakage
    // would falsely mark worktree_dead_fn live or leak parent_caller into blast-radius.
    write_file(&parent, ".gitignore", ".worktrees/\nwt_ignored/\n");
    write_file(&parent, ".ignore", "wt_ignored/\n");
    write_file(
        &parent,
        ".kagami.toml",
        "ignore = [\"src/ignored_in_parent.rs\"]\n",
    );
    write_file(&parent, ".deadcode-allowlist", "worktree_dead_fn\n");
    write_file(
        &parent,
        "src/main.rs",
        &format!(
            r#"
mod lib;

fn parent_caller() {{
    lib::worktree_dead_fn();
    lib::target_fn();
}}

fn main() {{
    parent_caller();
    let _ = compute_metric(&[1, 2, 3], 5);
}}
{DUP_BODY_RUST}
"#
        ),
    );
    write_file(
        &parent,
        "src/lib.rs",
        r#"
pub fn worktree_dead_fn() -> i32 {
    1
}

pub fn target_fn() -> i32 {
    2
}
"#,
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init main"]);

    // Create two real git worktrees: one under META_DIRS `.worktrees/`, one under gitignored + `.ignore` dir.
    git(
        &parent,
        &["worktree", "add", "-b", "pr-112", ".worktrees/pr-112"],
    );
    git(
        &parent,
        &["worktree", "add", "-b", "feat", "wt_ignored/feat"],
    );

    let wt = parent.join(".worktrees/pr-112");
    assert!(
        wt.join(".git").is_file(),
        "worktree should have a .git file"
    );

    // Customize pr-112 worktree: worktree_dead_fn is NOT called in this branch!
    write_file(&wt, ".kagami.toml", "ignore = [\"src/ignored_in_wt.rs\"]\n");
    write_file(&wt, ".deadcode-allowlist", "worktree_allowlisted_fn\n");
    write_file(&wt, "custom.allowlist", "worktree_dead_fn\n");
    write_file(
        &wt,
        "src/main.rs",
        r#"
mod lib;
mod peer;

fn main() {
    peer::wt_caller();
}
"#,
    );
    write_file(
        &wt,
        "src/lib.rs",
        &format!(
            r#"
pub fn worktree_dead_fn() -> i32 {{
    42
}}

pub fn worktree_allowlisted_fn() -> i32 {{
    7
}}

pub fn target_fn() -> i32 {{
    99
}}
{DUP_BODY_RUST}
"#
        ),
    );
    write_file(
        &wt,
        "src/peer.rs",
        r#"
use crate::lib::target_fn;

pub fn wt_caller() -> i32 {
    target_fn()
}

pub fn compute_metric_peer(vals: &[i32], offset: i32) -> i32 {
    let mut total = offset;
    for &v in vals {
        if v > 10 {
            total += v * 2;
        } else if v > 0 {
            total += v + 1;
        } else {
            total -= 1;
        }
    }
    total
}
"#,
    );
    write_file(
        &wt,
        "src/ignored_in_wt.rs",
        "pub fn ignored_in_wt_dead() -> i32 { 1 }\n",
    );
    write_file(
        &wt,
        "src/ignored_in_parent.rs",
        "pub fn dead_in_parent_ignored_file() -> i32 { 2 }\n",
    );
    write_file(
        &wt,
        "src/routes/[id]/+page.ts",
        "function deadBracketRouteFn() { return 1; }\n",
    );
    write_file(
        &wt,
        "src/routes/i/+page.ts",
        "function deadDecoyRouteFn() { return 2; }\n",
    );

    // Customize wt_ignored/feat worktree
    let wt_ign = parent.join("wt_ignored/feat");
    write_file(&wt_ign, ".deadcode-allowlist", "");
    write_file(
        &wt_ign,
        "src/main.rs",
        r#"
mod lib;
fn main() {
    lib::feat_live();
}
"#,
    );
    write_file(
        &wt_ign,
        "src/lib.rs",
        &format!(
            r#"
pub fn feat_live() -> i32 {{ 1 }}
pub fn feat_dead() -> i32 {{ 2 }}
{DUP_BODY_RUST}
"#
        ),
    );
    write_file(
        &wt_ign,
        "src/dup.rs",
        r#"
pub fn compute_metric_copy(vals: &[i32], offset: i32) -> i32 {
    let mut total = offset;
    for &v in vals {
        if v > 10 {
            total += v * 2;
        } else if v > 0 {
            total += v + 1;
        } else {
            total -= 1;
        }
    }
    total
}
"#,
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Omitted --root (default `.` via current_dir) with caching enabled:
    //    `kagami dead --path .worktrees/pr-112/src/lib.rs`
    let dead_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "dead",
            "--path",
            ".worktrees/pr-112/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dead_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dead_out.stderr)
    );
    let dead_json: serde_json::Value = serde_json::from_slice(&dead_out.stdout).unwrap();
    assert!(
        dead_json["total_symbols"].as_u64().unwrap() > 0,
        "expected non-zero indexed symbols in worktree: {}",
        dead_json
    );
    let dead_syms = dead_json["symbols"].as_array().unwrap();
    assert!(
        dead_syms.iter().any(|s| {
            s["symbol"].as_str() == Some("worktree_dead_fn")
                && s["file"].as_str() == Some("src/lib.rs")
        }),
        "expected worktree_dead_fn at rebased src/lib.rs (no parent caller/allowlist leakage): {}",
        dead_json
    );
    assert!(
        !dead_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("worktree_allowlisted_fn")),
        "worktree .deadcode-allowlist must be respected: {}",
        dead_json
    );
    assert!(
        !dead_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("target_fn")),
        "target_fn called by wt_caller must remain live: {}",
        dead_json
    );
    // Cache isolation: externalized worktree cache has binary cache files; parent cache and working trees untouched.
    let wt_store = CacheStore::new(&wt);
    let parent_store = CacheStore::new(&parent);
    assert!(
        wt_store.cache_path().exists() && wt_store.graph_path().exists(),
        "expected isolated externalized cache for worktree"
    );
    assert!(
        !wt.join(".kagami").exists() && !parent.join(".kagami").exists(),
        "working trees must not receive in-tree .kagami/ cache writes"
    );
    assert!(
        !parent_store.cache_path().exists() && !parent_store.graph_path().exists(),
        "parent cache must remain untouched when re-rooted to worktree"
    );

    // 2. Directory-level --path .worktrees/pr-112 (whole worktree) + .kagami.toml isolation
    let whole_wt_out = Command::new(bin)
        .args([
            "--root",
            parent.to_str().unwrap(),
            "--no-cache",
            "--path",
            ".worktrees/pr-112",
            "--path",
            ".worktrees/pr-112/src/lib.rs",
            "--format",
            "json",
            "dead",
        ])
        .output()
        .unwrap();
    assert!(
        whole_wt_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&whole_wt_out.stderr)
    );
    let whole_wt_json: serde_json::Value = serde_json::from_slice(&whole_wt_out.stdout).unwrap();
    let whole_syms = whole_wt_json["symbols"].as_array().unwrap();
    assert!(
        whole_syms.iter().any(|s| {
            s["symbol"].as_str() == Some("dead_in_parent_ignored_file")
                && s["file"].as_str() == Some("src/ignored_in_parent.rs")
        }),
        "parent .kagami.toml ignore must not apply inside worktree: {}",
        whole_wt_json
    );
    assert!(
        !whole_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("ignored_in_wt_dead")),
        "worktree .kagami.toml ignore must apply inside worktree: {}",
        whole_wt_json
    );

    // 3. Glob pattern and literal [id] bracket route inside worktree
    let glob_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-112/src/**/*.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(glob_out.status.success());
    let glob_json: serde_json::Value = serde_json::from_slice(&glob_out.stdout).unwrap();
    assert!(
        glob_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("worktree_dead_fn")),
        "glob --path inside worktree should match worktree_dead_fn: {}",
        glob_json
    );

    let bracket_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-112/src/routes/[id]/+page.ts",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(bracket_out.status.success());
    let bracket_json: serde_json::Value = serde_json::from_slice(&bracket_out.stdout).unwrap();
    let bracket_syms = bracket_json["symbols"].as_array().unwrap();
    assert!(
        bracket_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("deadBracketRouteFn")),
        "expected literal [id] route match inside worktree: {}",
        bracket_json
    );
    assert!(
        !bracket_syms
            .iter()
            .any(|s| s["file"].as_str() == Some("src/routes/i/+page.ts")),
        "decoy route i must not match literal [id] inside worktree: {}",
        bracket_json
    );

    // 4. `similar --path .worktrees/pr-112/src/lib.rs` (no cross-branch leakage from parent)
    let sim_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "similar",
            "--path",
            ".worktrees/pr-112/src/lib.rs",
            "--min-nodes",
            "8",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        sim_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sim_out.stderr)
    );
    let sim_pairs: serde_json::Value = serde_json::from_slice(&sim_out.stdout).unwrap();
    let sim_arr = sim_pairs.as_array().unwrap();
    assert!(
        sim_arr.iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "src/lib.rs" && b == "src/peer.rs") || (b == "src/lib.rs" && a == "src/peer.rs")
        }),
        "expected src/lib.rs <-> src/peer.rs duplicate inside worktree: {}",
        sim_pairs
    );
    assert!(
        !sim_arr.iter().any(|p| {
            p["file_a"].as_str() == Some("src/main.rs")
                || p["file_b"].as_str() == Some("src/main.rs")
        }),
        "parent src/main.rs duplicate must not leak into worktree similar: {}",
        sim_pairs
    );

    // 5. `blast-radius .worktrees/pr-112/src/lib.rs target_fn` (and scoped + suffix variants)
    let blast_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "blast-radius",
            ".worktrees/pr-112/src/lib.rs",
            "target_fn",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&blast_out.stderr)
    );
    let blast_json: serde_json::Value = serde_json::from_slice(&blast_out.stdout).unwrap();
    assert_eq!(blast_json["target"]["file"].as_str(), Some("src/lib.rs"));
    let impacts = blast_json["impacts"].as_array().unwrap();
    assert!(
        impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("wt_caller")
                && i["file"].as_str() == Some("src/peer.rs")),
        "expected wt_caller in worktree blast-radius: {}",
        blast_json
    );
    assert!(
        !impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("parent_caller")),
        "parent_caller must not leak into worktree blast-radius: {}",
        blast_json
    );

    // Scoped blast-radius with both --path and file_path in worktree
    let scoped_blast_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            ".worktrees/pr-112/src/",
            "blast-radius",
            ".worktrees/pr-112/src/lib.rs",
            "target_fn",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        scoped_blast_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&scoped_blast_out.stderr)
    );
    let scoped_blast_json: serde_json::Value =
        serde_json::from_slice(&scoped_blast_out.stdout).unwrap();
    assert_eq!(
        scoped_blast_json["target"]["file"].as_str(),
        Some("src/lib.rs")
    );

    // Suffix-only file_path with --path targeting worktree must not falsely conflict
    let suffix_blast_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            ".worktrees/pr-112/",
            "blast-radius",
            "peer.rs",
            "wt_caller",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        suffix_blast_out.status.success(),
        "suffix blast-radius inside worktree failed: {}",
        String::from_utf8_lossy(&suffix_blast_out.stderr)
    );
    let suffix_blast_json: serde_json::Value =
        serde_json::from_slice(&suffix_blast_out.stdout).unwrap();
    assert_eq!(
        suffix_blast_json["target"]["file"].as_str(),
        Some("src/peer.rs")
    );

    // 6. Custom gitignored + `.ignore`-ignored worktree (`wt_ignored/feat`) across all 3 commands
    let ign_dead = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "wt_ignored/feat/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(ign_dead.status.success());
    let ign_dead_json: serde_json::Value = serde_json::from_slice(&ign_dead.stdout).unwrap();
    assert!(ign_dead_json["total_symbols"].as_u64().unwrap() > 0);
    assert!(
        ign_dead_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("feat_dead")
                && s["file"].as_str() == Some("src/lib.rs")),
        "gitignored/.ignore worktree dead should find feat_dead: {}",
        ign_dead_json
    );

    let ign_sim = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "similar",
            "--path",
            "wt_ignored/feat/src/lib.rs",
            "--min-nodes",
            "8",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(ign_sim.status.success());
    let ign_sim_json: serde_json::Value = serde_json::from_slice(&ign_sim.stdout).unwrap();
    assert!(
        ign_sim_json.as_array().unwrap().iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "src/lib.rs" && b == "src/dup.rs") || (b == "src/lib.rs" && a == "src/dup.rs")
        }),
        "gitignored/.ignore worktree similar should find src/lib.rs <-> src/dup.rs: {}",
        ign_sim_json
    );

    let ign_blast = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "blast-radius",
            "wt_ignored/feat/src/lib.rs",
            "feat_live",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(ign_blast.status.success());
    let ign_blast_json: serde_json::Value = serde_json::from_slice(&ign_blast.stdout).unwrap();
    assert_eq!(
        ign_blast_json["target"]["file"].as_str(),
        Some("src/lib.rs")
    );
    assert!(
        ign_blast_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["symbol"].as_str() == Some("main")),
        "gitignored/.ignore worktree blast-radius should find main caller: {}",
        ign_blast_json
    );

    // 7. Explicit `--root .worktrees/pr-112 --path src/lib.rs` override still works
    let explicit_root_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--root",
            ".worktrees/pr-112",
            "--no-cache",
            "--path",
            "src/lib.rs",
            "--format",
            "json",
            "dead",
        ])
        .output()
        .unwrap();
    assert!(explicit_root_out.status.success());
    let explicit_root_json: serde_json::Value =
        serde_json::from_slice(&explicit_root_out.stdout).unwrap();
    assert!(
        explicit_root_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("worktree_dead_fn")),
        "explicit --root override should report worktree_dead_fn: {}",
        explicit_root_json
    );

    // 8. Explicit CLI `--allowlist` resolves both parent-relative and worktree-relative paths
    for allow_arg in [".worktrees/pr-112/custom.allowlist", "custom.allowlist"] {
        let allow_out = Command::new(bin)
            .current_dir(&parent)
            .args([
                "--no-cache",
                "dead",
                "--path",
                ".worktrees/pr-112/src/lib.rs",
                "--allowlist",
                allow_arg,
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert!(allow_out.status.success());
        let allow_json: serde_json::Value = serde_json::from_slice(&allow_out.stdout).unwrap();
        assert!(
            !allow_json["symbols"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["symbol"].as_str() == Some("worktree_dead_fn")),
            "explicit --allowlist {} should suppress worktree_dead_fn: {}",
            allow_arg,
            allow_json
        );
    }

    // 9. Absolute paths inside parent repo (both worktree target and normal parent file)
    let abs_wt_file = wt.join("src/lib.rs");
    let abs_dead = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            abs_wt_file.to_str().unwrap(),
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(abs_dead.status.success());
    let abs_dead_json: serde_json::Value = serde_json::from_slice(&abs_dead.stdout).unwrap();
    assert!(
        abs_dead_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("worktree_dead_fn")
                && s["file"].as_str() == Some("src/lib.rs")),
        "absolute worktree --path should re-root cleanly: {}",
        abs_dead_json
    );

    let abs_parent_file = parent.join("src/lib.rs");
    let abs_parent_blast = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "blast-radius",
            abs_parent_file.to_str().unwrap(),
            "target_fn",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        abs_parent_blast.status.success(),
        "absolute parent blast-radius failed: {}",
        String::from_utf8_lossy(&abs_parent_blast.stderr)
    );
    let abs_parent_json: serde_json::Value =
        serde_json::from_slice(&abs_parent_blast.stdout).unwrap();
    assert_eq!(
        abs_parent_json["target"]["file"].as_str(),
        Some("src/lib.rs")
    );
    assert!(
        abs_parent_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["symbol"].as_str() == Some("parent_caller")),
        "absolute parent blast-radius should find parent_caller: {}",
        abs_parent_json
    );
}

#[test]
fn test_submodules_vendor_third_party_and_non_vendored_isolation() {
    let dir = TempDir::new().unwrap();

    // Helper to create a standalone git repo that will be added as a submodule.
    let make_sub_source = |name: &str, dead_fn: &str, allow_fn: &str, target_fn: &str| {
        let repo = dir.path().join(format!("src_{name}"));
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        write_file(&repo, ".deadcode-allowlist", &format!("{allow_fn}\n"));
        write_file(&repo, ".kagami.toml", "ignore = [\"src/sub_ignored.rs\"]\n");
        write_file(
            &repo,
            "src/main.rs",
            &format!(
                r#"
mod lib;
fn sub_caller() {{
    lib::{target_fn}();
}}
fn main() {{
    sub_caller();
}}
"#
            ),
        );
        write_file(
            &repo,
            "src/lib.rs",
            &format!(
                r#"
pub fn {dead_fn}() -> i32 {{ 11 }}
pub fn {allow_fn}() -> i32 {{ 12 }}
pub fn {target_fn}() -> i32 {{ 13 }}
{DUP_BODY_RUST}
"#
            ),
        );
        write_file(
            &repo,
            "src/dup.rs",
            r#"
pub fn compute_metric_sub(vals: &[i32], offset: i32) -> i32 {
    let mut total = offset;
    for &v in vals {
        if v > 10 {
            total += v * 2;
        } else if v > 0 {
            total += v + 1;
        } else {
            total -= 1;
        }
    }
    total
}
"#,
        );
        write_file(
            &repo,
            "src/sub_ignored.rs",
            "pub fn sub_ignored_dead() -> i32 { 0 }\n",
        );
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "init sub"]);
        repo
    };

    let vendor_src = make_sub_source("vendor", "shared_dead", "vendor_allowed", "shared_target");
    let third_src = make_sub_source("third", "third_dead", "third_allowed", "third_target");
    let libs_src = make_sub_source("libs", "shared_dead", "libs_allowed", "shared_target");

    let parent = dir.path().join("parent");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);

    // Parent has colliding symbol names & calls them so un-isolated indexing would leak!
    write_file(
        &parent,
        "src/main.rs",
        &format!(
            r#"
fn parent_colliding_caller() {{
    shared_dead();
    shared_target();
}}
fn shared_dead() {{}}
fn shared_target() {{}}
fn main() {{
    parent_colliding_caller();
    let _ = compute_metric(&[1, 2, 3], 0);
}}
{DUP_BODY_RUST}
"#
        ),
    );
    // Plain non-submodule directory under vendor/
    write_file(
        &parent,
        "vendor/plain_pkg/a.rs",
        "pub fn plain_vendor_fn() -> i32 { 1 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init parent"]);

    git(
        &parent,
        &[
            "submodule",
            "add",
            vendor_src.to_str().unwrap(),
            "vendor/submod",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            third_src.to_str().unwrap(),
            "third_party/submod",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            libs_src.to_str().unwrap(),
            "libs/submod",
        ],
    );
    git(&parent, &["commit", "-m", "add submodules"]);

    assert!(parent.join("vendor/submod/.git").exists());
    assert!(parent.join("third_party/submod/.git").exists());
    assert!(parent.join("libs/submod/.git").exists());

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Submodule under vendor/: dead + cache isolation + blast-radius
    let vendor_dead = Command::new(bin)
        .current_dir(&parent)
        .args([
            "dead",
            "--path",
            "vendor/submod/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        vendor_dead.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&vendor_dead.stderr)
    );
    let vendor_dead_json: serde_json::Value = serde_json::from_slice(&vendor_dead.stdout).unwrap();
    let v_syms = vendor_dead_json["symbols"].as_array().unwrap();
    assert!(
        v_syms.iter().any(|s| {
            s["symbol"].as_str() == Some("shared_dead") && s["file"].as_str() == Some("src/lib.rs")
        }),
        "vendor/submod dead must report shared_dead without parent collision: {}",
        vendor_dead_json
    );
    assert!(
        !v_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("vendor_allowed")),
        "vendor/submod .deadcode-allowlist must be respected: {}",
        vendor_dead_json
    );
    let submod_store = CacheStore::new(&parent.join("vendor/submod"));
    let parent_sub_store = CacheStore::new(&parent);
    assert!(
        submod_store.cache_path().exists(),
        "expected isolated externalized cache for vendor/submod"
    );
    assert!(
        !parent.join("vendor/submod/.kagami").exists() && !parent.join(".kagami").exists(),
        "working trees must not receive in-tree .kagami/ cache writes"
    );
    assert!(
        !parent_sub_store.cache_path().exists(),
        "parent cache must remain untouched"
    );

    let vendor_blast = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "blast-radius",
            "vendor/submod/src/lib.rs",
            "shared_target",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(vendor_blast.status.success());
    let vendor_blast_json: serde_json::Value =
        serde_json::from_slice(&vendor_blast.stdout).unwrap();
    assert_eq!(
        vendor_blast_json["target"]["file"].as_str(),
        Some("src/lib.rs")
    );
    let v_impacts = vendor_blast_json["impacts"].as_array().unwrap();
    assert!(
        v_impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("sub_caller"))
    );
    assert!(
        !v_impacts
            .iter()
            .any(|i| i["symbol"].as_str() == Some("parent_colliding_caller"))
    );

    // 2. Submodule under third_party/: similar
    let third_sim = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "similar",
            "--path",
            "third_party/submod/src/lib.rs",
            "--min-nodes",
            "8",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(third_sim.status.success());
    let third_sim_json: serde_json::Value = serde_json::from_slice(&third_sim.stdout).unwrap();
    let t_arr = third_sim_json.as_array().unwrap();
    assert!(
        t_arr.iter().any(|p| {
            let a = p["file_a"].as_str().unwrap();
            let b = p["file_b"].as_str().unwrap();
            (a == "src/lib.rs" && b == "src/dup.rs") || (b == "src/lib.rs" && a == "src/dup.rs")
        }),
        "third_party/submod similar must find intra-submodule duplicate: {}",
        third_sim_json
    );
    assert!(
        !t_arr.iter().any(|p| {
            p["file_a"].as_str() == Some("src/main.rs")
                || p["file_b"].as_str() == Some("src/main.rs")
        }),
        "parent src/main.rs must not leak into third_party/submod similar: {}",
        third_sim_json
    );

    // 3. Non-vendored submodule libs/submod: colliding symbols isolated, local .kagami.toml honored
    let libs_dead = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "libs/submod",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(libs_dead.status.success());
    let libs_dead_json: serde_json::Value = serde_json::from_slice(&libs_dead.stdout).unwrap();
    let l_syms = libs_dead_json["symbols"].as_array().unwrap();
    assert!(
        l_syms.iter().any(|s| {
            s["symbol"].as_str() == Some("shared_dead") && s["file"].as_str() == Some("src/lib.rs")
        }),
        "libs/submod dead must isolate colliding shared_dead from parent: {}",
        libs_dead_json
    );
    assert!(
        !l_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("sub_ignored_dead")),
        "libs/submod .kagami.toml ignore must be respected: {}",
        libs_dead_json
    );

    // 4. Plain non-submodule under vendor/ does NOT re-root
    let canonical_parent = parent.canonicalize().unwrap();
    let plain_res =
        resolve_target_root(&parent, &["vendor/plain_pkg/a.rs".to_string()], None).unwrap();
    assert_eq!(plain_res.root, canonical_parent);
    assert_eq!(plain_res.paths, vec!["vendor/plain_pkg/a.rs"]);
}

#[test]
fn test_multi_root_conflict_errors_and_nested_precedence() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, ".gitignore", ".worktrees/\n");
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    git(&parent, &["worktree", "add", "-b", "wt-a", ".worktrees/a"]);
    git(&parent, &["worktree", "add", "-b", "wt-b", ".worktrees/b"]);

    // Also place a submodule inside worktree A to test nearest enclosing git boundary precedence
    let sub_src = dir.path().join("nested_sub_src");
    fs::create_dir_all(&sub_src).unwrap();
    git(&sub_src, &["init", "-b", "main"]);
    write_file(&sub_src, "src/inner.rs", "pub fn inner_dead() {}\n");
    git(&sub_src, &["add", "."]);
    git(&sub_src, &["commit", "-m", "init inner sub"]);

    let wt_a = parent.join(".worktrees/a");
    git(
        &wt_a,
        &[
            "submodule",
            "add",
            sub_src.to_str().unwrap(),
            "vendor/inner_sub",
        ],
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Parent + worktree `--path` conflict
    let parent_and_wt = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "src/main.rs",
            "--path",
            ".worktrees/a/src/main.rs",
        ])
        .output()
        .unwrap();
    assert!(
        !parent_and_wt.status.success(),
        "parent + worktree --path must fail"
    );
    let err1 = String::from_utf8_lossy(&parent_and_wt.stderr);
    assert!(
        err1.contains("multiple git roots"),
        "expected clear multi-root error, got: {}",
        err1
    );

    // 2. Two different worktrees `--path` conflict
    let two_wts = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "similar",
            "--path",
            ".worktrees/a/src/main.rs",
            "--path",
            ".worktrees/b/src/main.rs",
        ])
        .output()
        .unwrap();
    assert!(!two_wts.status.success(), "two worktrees --path must fail");
    let err2 = String::from_utf8_lossy(&two_wts.stderr);
    assert!(
        err2.contains("multiple git roots"),
        "expected clear multi-root error, got: {}",
        err2
    );

    // 3. blast-radius parent `--path` + worktree `<file_path>` conflict
    let blast_conflict_1 = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            "src/",
            "blast-radius",
            ".worktrees/a/src/main.rs",
            "main",
        ])
        .output()
        .unwrap();
    assert!(
        !blast_conflict_1.status.success(),
        "parent --path + worktree file_path must fail"
    );
    let err3 = String::from_utf8_lossy(&blast_conflict_1.stderr);
    assert!(
        err3.contains("multiple git roots"),
        "expected clear multi-root error, got: {}",
        err3
    );

    // 4. blast-radius worktree `--path` + existing parent `<file_path>` conflict
    let blast_conflict_2 = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            ".worktrees/a/",
            "blast-radius",
            "src/main.rs",
            "main",
        ])
        .output()
        .unwrap();
    assert!(
        !blast_conflict_2.status.success(),
        "worktree --path + existing parent file_path must fail"
    );
    let err4 = String::from_utf8_lossy(&blast_conflict_2.stderr);
    assert!(
        err4.contains("multiple git roots"),
        "expected clear multi-root error, got: {}",
        err4
    );

    // 5. Submodule inside a worktree resolves to nearest enclosing git boundary (the submodule)
    let nested_sub = resolve_target_root(
        &parent,
        &[".worktrees/a/vendor/inner_sub/src/inner.rs".to_string()],
        None,
    )
    .unwrap();
    assert_eq!(
        nested_sub.root,
        wt_a.join("vendor/inner_sub").canonicalize().unwrap()
    );
    assert_eq!(nested_sub.paths, vec!["src/inner.rs"]);

    // 6. Non-existent file inside an existing worktree still re-roots to the worktree
    let missing_in_wt = resolve_target_root(
        &parent,
        &[".worktrees/a/src/does_not_exist.rs".to_string()],
        None,
    )
    .unwrap();
    assert_eq!(missing_in_wt.root, wt_a.canonicalize().unwrap());
    assert_eq!(missing_in_wt.paths, vec!["src/does_not_exist.rs"]);
}

#[test]
fn test_review_fixes_checkout_globs_symlinks_nested_fallback_and_scip_isolation() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, ".gitignore", ".worktrees/\n");
    write_file(
        &parent,
        "src/main.rs",
        r#"mod lib;
fn main() {
    lib::helper();
}
"#,
    );
    write_file(
        &parent,
        "src/lib.rs",
        r#"pub fn helper() -> i32 {
    1
}
"#,
    );
    write_file(
        &parent,
        "libs/plain/src/lib.rs",
        "pub fn plain_lib_fn() -> i32 { 1 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    git(
        &parent,
        &["worktree", "add", "-b", "pr-1", ".worktrees/pr-1"],
    );
    let wt1 = parent.join(".worktrees/pr-1");
    // In pr-1, main.rs NO LONGER calls lib::helper() (same paths and spans!)
    write_file(
        &wt1,
        "src/main.rs",
        r#"mod lib;
fn main() {
    let _ = 0;
}
"#,
    );
    write_file(
        &wt1,
        "src/lib.rs",
        r#"pub fn helper() -> i32 {
    1
}
"#,
    );

    // Add a non-vendored submodule inside pr-1 at modules/dep (does not exist in parent!)
    let dep_src = dir.path().join("dep_src");
    fs::create_dir_all(&dep_src).unwrap();
    git(&dep_src, &["init", "-b", "main"]);
    write_file(&dep_src, "src/dep.rs", "pub fn dep_fn() -> i32 { 5 }\n");
    git(&dep_src, &["add", "."]);
    git(&dep_src, &["commit", "-m", "init dep"]);
    git(
        &wt1,
        &["submodule", "add", dep_src.to_str().unwrap(), "modules/dep"],
    );

    // Add a sibling external repo + symlink `linked -> sibling` (Unix)
    let sibling = dir.path().join("sibling");
    fs::create_dir_all(&sibling).unwrap();
    git(&sibling, &["init", "-b", "main"]);
    write_file(&sibling, "src/sib.rs", "pub fn sib_dead() -> i32 { 9 }\n");
    git(&sibling, &["add", "."]);
    git(&sibling, &["commit", "-m", "init sibling"]);

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Checkout wildcard matching ONE checkout (`.worktrees/pr-*/src/lib.rs`) re-roots to pr-1!
    let glob_one = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        glob_one.status.success(),
        "wildcard matching single checkout failed: {}",
        String::from_utf8_lossy(&glob_one.stderr)
    );
    let glob_one_json: serde_json::Value = serde_json::from_slice(&glob_one.stdout).unwrap();
    assert!(
        glob_one_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("helper")
                && s["file"].as_str() == Some("src/lib.rs")),
        "wildcard matching single worktree must report helper at src/lib.rs: {}",
        glob_one_json
    );

    // 2. Add a second worktree `.worktrees/pr-2`: now `.worktrees/pr-*/src/lib.rs` spans 2 roots -> error!
    git(
        &parent,
        &["worktree", "add", "-b", "pr-2", ".worktrees/pr-2"],
    );
    let glob_two = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        !glob_two.status.success(),
        "wildcard matching two worktrees must fail with multi-root conflict"
    );
    assert!(
        String::from_utf8_lossy(&glob_two.stderr).contains("multiple git roots"),
        "expected multi-root conflict stderr, got: {}",
        String::from_utf8_lossy(&glob_two.stderr)
    );

    // 3. Nested-relative blast-radius query crossing into submodule inside worktree must fail!
    let nested_sub_blast = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            ".worktrees/pr-1",
            "blast-radius",
            "modules/dep/src/dep.rs",
            "dep_fn",
        ])
        .output()
        .unwrap();
    assert!(
        !nested_sub_blast.status.success(),
        "worktree-relative blast-radius crossing into submodule must fail with multi-root error"
    );
    assert!(
        String::from_utf8_lossy(&nested_sub_blast.stderr).contains("multiple git roots"),
        "expected multi-root conflict stderr, got: {}",
        String::from_utf8_lossy(&nested_sub_blast.stderr)
    );

    // 4. Symlink pointing to an external sibling checkout must NOT escape base_root or write cache there!
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sibling, parent.join("linked")).unwrap();
        let sym_res = resolve_target_root(&parent, &["linked".to_string()], None).unwrap();
        assert_eq!(
            sym_res.root,
            parent.canonicalize().unwrap(),
            "symlink to external checkout must not re-root outside base_root"
        );
        let sym_cmd = Command::new(bin)
            .current_dir(&parent)
            .args(["dead", "--path", "linked", "--format", "json"])
            .output()
            .unwrap();
        assert!(sym_cmd.status.success());
        assert!(
            !sibling.join(".kagami").exists(),
            "external symlinked checkout must not receive .kagami/ cache writes"
        );
    }

    // 5. SCIP overlay isolation: parent SCIP index must NOT leak Exact edges onto same-path worktree files,
    //    while a worktree-rooted SCIP index DOES apply Exact edges!
    let canon_parent = parent.canonicalize().unwrap();
    let canon_wt1 = wt1.canonicalize().unwrap();

    let make_scip = |proj_root: &Path| {
        serde_json::json!({
            "metadata": {
                "project_root": format!("file://{}", proj_root.display())
            },
            "documents": [
                {
                    "relative_path": "src/main.rs",
                    "occurrences": [
                        { "range": [1, 3, 7], "symbol": "scip rust main().", "symbol_roles": 1 },
                        { "range": [2, 9, 15], "symbol": "scip rust helper().", "symbol_roles": 0 }
                    ]
                },
                {
                    "relative_path": "src/lib.rs",
                    "occurrences": [
                        { "range": [0, 7, 13], "symbol": "scip rust helper().", "symbol_roles": 1 }
                    ]
                }
            ]
        })
    };

    let parent_scip = dir.path().join("parent.scip.json");
    fs::write(
        &parent_scip,
        serde_json::to_string(&make_scip(&canon_parent)).unwrap(),
    )
    .unwrap();
    let wt_scip = dir.path().join("wt1.scip.json");
    fs::write(
        &wt_scip,
        serde_json::to_string(&make_scip(&canon_wt1)).unwrap(),
    )
    .unwrap();

    // Parent SCIP passed while querying worktree pr-1 -> must NOT attach parent's `main -> helper` Exact caller!
    let blast_parent_scip = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--scip",
            parent_scip.to_str().unwrap(),
            "blast-radius",
            ".worktrees/pr-1/src/lib.rs",
            "helper",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_parent_scip.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&blast_parent_scip.stderr)
    );
    let blast_parent_json: serde_json::Value =
        serde_json::from_slice(&blast_parent_scip.stdout).unwrap();
    assert!(
        !blast_parent_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["symbol"].as_str() == Some("main")),
        "parent SCIP index must not leak Exact edges into re-rooted worktree: {}",
        blast_parent_json
    );

    // Worktree-rooted SCIP passed while querying worktree pr-1 -> DOES attach `main -> helper` Exact caller!
    let blast_wt_scip = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--scip",
            wt_scip.to_str().unwrap(),
            "blast-radius",
            ".worktrees/pr-1/src/lib.rs",
            "helper",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_wt_scip.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&blast_wt_scip.stderr)
    );
    let blast_wt_json: serde_json::Value = serde_json::from_slice(&blast_wt_scip.stdout).unwrap();
    assert!(
        blast_wt_json["impacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| {
                i["symbol"].as_str() == Some("main") && i["confidence"].as_str() == Some("exact")
            }),
        "worktree-rooted SCIP index must apply Exact edges to re-rooted worktree: {}",
        blast_wt_json
    );
}

#[test]
fn test_review_round2_wildcard_full_path_recursive_submodules_and_trailing_slash() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, ".gitignore", ".worktrees/\n");
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    // Isolated directory `packages/` with ONLY ONE submodule (`packages/dep`) plus a parent file
    // matched by `packages/*/src/lib.rs` ONLY when `*` spans `/` (`packages/app/nested/src/lib.rs`).
    write_file(
        &parent,
        "packages/app/nested/src/lib.rs",
        "pub fn parent_nested_pkg() -> i32 { 1 }\n",
    );
    // Parent regular file beside submodule `libs/pkg-dep/` for trailing-slash `libs/pkg-*/` test
    write_file(
        &parent,
        "libs/pkg-config.rs",
        "pub fn parent_pkg_cfg() -> i32 { 2 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init parent"]);

    // Add submodule `packages/dep` and `libs/pkg-dep`
    let dep_src = dir.path().join("sub_dep_src");
    fs::create_dir_all(&dep_src).unwrap();
    git(&dep_src, &["init", "-b", "main"]);
    write_file(
        &dep_src,
        "src/lib.rs",
        "pub fn dep_dead_fn() -> i32 { 10 }\n",
    );
    write_file(
        &dep_src,
        "src/only_in_dep.rs",
        "pub fn only_in_dep_dead() -> i32 { 11 }\n",
    );
    git(&dep_src, &["add", "."]);
    git(&dep_src, &["commit", "-m", "init dep"]);

    git(
        &parent,
        &[
            "submodule",
            "add",
            dep_src.to_str().unwrap(),
            "packages/dep",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            dep_src.to_str().unwrap(),
            "libs/pkg-dep",
        ],
    );
    git(&parent, &["commit", "-m", "add libs submodules"]);

    // Single worktree `.worktrees/pr-1` containing an enclosed submodule `modules/dep`
    git(
        &parent,
        &["worktree", "add", "-b", "pr-1", ".worktrees/pr-1"],
    );
    let wt1 = parent.join(".worktrees/pr-1");
    write_file(&wt1, "src/lib.rs", "pub fn wt1_dead_fn() -> i32 { 20 }\n");
    git(
        &wt1,
        &["submodule", "add", dep_src.to_str().unwrap(), "modules/dep"],
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. `*` spanning `/` matches parent `packages/app/nested/src/lib.rs` AND the sole submodule
    //    `packages/dep/src/lib.rs` -> multi-root conflict naming BOTH parent and packages/dep!
    let span_sep = Command::new(bin)
        .current_dir(&parent)
        .args(["--no-cache", "dead", "--path", "packages/*/src/lib.rs"])
        .output()
        .unwrap();
    assert!(
        !span_sep.status.success(),
        "packages/*/src/lib.rs spanning parent + single submodule must fail with multi-root error"
    );
    let span_stderr = String::from_utf8_lossy(&span_sep.stderr);
    let canon_parent = parent.canonicalize().unwrap();
    let canon_pkg_dep = parent.join("packages/dep").canonicalize().unwrap();
    assert!(
        span_stderr.contains("multiple git roots")
            && span_stderr.contains(&canon_parent.display().to_string())
            && span_stderr.contains(&canon_pkg_dep.display().to_string()),
        "expected multi-root conflict naming parent and packages/dep, got: {}",
        span_stderr
    );

    // 2. Trailing slash `libs/pkg-*/` must NOT count regular file `libs/pkg-config.rs` as a base conflict -> selects `libs/pkg-dep`!
    let trailing_dir = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "libs/pkg-*/",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        trailing_dir.status.success(),
        "libs/pkg-*/ must select libs/pkg-dep without conflicting with libs/pkg-config.rs: {}",
        String::from_utf8_lossy(&trailing_dir.stderr)
    );
    let trailing_json: serde_json::Value = serde_json::from_slice(&trailing_dir.stdout).unwrap();
    assert!(
        trailing_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("dep_dead_fn")
                && s["file"].as_str() == Some("src/lib.rs")),
        "libs/pkg-*/ must report dep_dead_fn from libs/pkg-dep: {}",
        trailing_json
    );

    // 3. Recursive glob `.worktrees/**/src/lib.rs` matches BOTH `pr-1/src/lib.rs` and `pr-1/modules/dep/src/lib.rs` -> multi-root conflict!
    let rec_both = Command::new(bin)
        .current_dir(&parent)
        .args(["--no-cache", "dead", "--path", ".worktrees/**/src/lib.rs"])
        .output()
        .unwrap();
    assert!(
        !rec_both.status.success(),
        ".worktrees/**/src/lib.rs matching worktree + enclosed submodule must fail with multi-root error"
    );
    assert!(
        String::from_utf8_lossy(&rec_both.stderr).contains("multiple git roots"),
        "expected multi-root conflict stderr, got: {}",
        String::from_utf8_lossy(&rec_both.stderr)
    );

    // 4. Recursive glob `.worktrees/**/only_in_dep.rs` matching ONLY the enclosed submodule -> re-roots directly to `modules/dep`!
    let rec_sub_only = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/**/only_in_dep.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        rec_sub_only.status.success(),
        ".worktrees/**/only_in_dep.rs should re-root directly to enclosed submodule: {}",
        String::from_utf8_lossy(&rec_sub_only.stderr)
    );
    let rec_sub_json: serde_json::Value = serde_json::from_slice(&rec_sub_only.stdout).unwrap();
    assert!(
        rec_sub_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("only_in_dep_dead")
                && s["file"].as_str() == Some("src/only_in_dep.rs")),
        "expected only_in_dep_dead from re-rooted submodule: {}",
        rec_sub_json
    );

    // 5. Terminal recursive scope `.worktrees/**` on a single worktree without submodules must NOT falsely conflict with parent!
    git(
        &parent,
        &["worktree", "add", "-b", "solo", ".worktrees_solo/pr-solo"],
    );
    let wt_solo = parent.join(".worktrees_solo/pr-solo");
    write_file(
        &wt_solo,
        "src/solo.rs",
        "pub fn solo_dead_fn() -> i32 { 30 }\n",
    );
    let rec_solo = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees_solo/**",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        rec_solo.status.success(),
        ".worktrees_solo/** with single worktree must not falsely conflict with parent: {}",
        String::from_utf8_lossy(&rec_solo.stderr)
    );
    let rec_solo_json: serde_json::Value = serde_json::from_slice(&rec_solo.stdout).unwrap();
    assert!(
        rec_solo_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("solo_dead_fn")
                && s["file"].as_str() == Some("src/solo.rs")),
        "expected solo_dead_fn from .worktrees_solo/**: {}",
        rec_solo_json
    );
}

#[test]
fn test_review_round3_dir_scope_zero_dir_globstar_unmatched_bracket_and_build_wt() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, ".gitignore", ".worktrees/\n");
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    // Submodule at `vendor/sdk` for zero-dir & nonzero-dir `**` split test
    let sdk_src = dir.path().join("sdk_src");
    fs::create_dir_all(&sdk_src).unwrap();
    git(&sdk_src, &["init", "-b", "main"]);
    write_file(
        &sdk_src,
        "src/lib.rs",
        "pub fn sdk_root_dead() -> i32 { 1 }\n",
    );
    write_file(
        &sdk_src,
        "nested/sdk/src/deep.rs",
        "pub fn sdk_deep_dead() -> i32 { 2 }\n",
    );
    git(&sdk_src, &["add", "."]);
    git(&sdk_src, &["commit", "-m", "init sdk"]);
    git(
        &parent,
        &["submodule", "add", sdk_src.to_str().unwrap(), "vendor/sdk"],
    );
    git(&parent, &["commit", "-m", "add sdk"]);

    // Single worktree `.worktrees/pr-1`
    git(
        &parent,
        &["worktree", "add", "-b", "pr-1", ".worktrees/pr-1"],
    );
    let wt1 = parent.join(".worktrees/pr-1");
    write_file(&wt1, "src/lib.rs", "pub fn wt_src_dead() -> i32 { 10 }\n");
    write_file(
        &wt1,
        "other/other.rs",
        "pub fn wt_other_dead() -> i32 { 11 }\n",
    );
    write_file(
        &wt1,
        "src/routes/[id]/+page.ts",
        "function wildBracketDeadFn() { return 1; }\n",
    );
    write_file(
        &wt1,
        "src/routes/i/+page.ts",
        "function wildDecoyDeadFn() { return 2; }\n",
    );

    // Worktree literally named `build` under `.worktrees/build`
    git(
        &parent,
        &["worktree", "add", "-b", "build-branch", ".worktrees/build"],
    );
    let wt_build = parent.join(".worktrees/build");
    write_file(
        &wt_build,
        "src/lib.rs",
        "pub fn wt_build_dead() -> i32 { 20 }\n",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Bare directory checkout glob `.worktrees/pr-*/src` scopes to `src/**` inside `pr-1`
    //    and excludes `other/other.rs`.
    let dir_scope = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-*/src",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dir_scope.status.success(),
        "bare directory checkout glob failed: {}",
        String::from_utf8_lossy(&dir_scope.stderr)
    );
    let dir_json: serde_json::Value = serde_json::from_slice(&dir_scope.stdout).unwrap();
    let dir_syms = dir_json["symbols"].as_array().unwrap();
    assert!(
        dir_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wt_src_dead")),
        "expected wt_src_dead under .worktrees/pr-*/src: {}",
        dir_json
    );
    assert!(
        !dir_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wt_other_dead")),
        "other/other.rs must be excluded by .worktrees/pr-*/src: {}",
        dir_json
    );

    // 2. Recursive `vendor/**/sdk/src/*.rs` preserves BOTH zero-dir (`src/lib.rs`) and
    //    nonzero-dir (`nested/sdk/src/deep.rs`) matches inside `vendor/sdk`.
    let rec_sdk = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "vendor/**/sdk/src/*.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        rec_sdk.status.success(),
        "vendor/**/sdk/src/*.rs failed: {}",
        String::from_utf8_lossy(&rec_sdk.stderr)
    );
    let rec_sdk_json: serde_json::Value = serde_json::from_slice(&rec_sdk.stdout).unwrap();
    let sdk_syms = rec_sdk_json["symbols"].as_array().unwrap();
    assert!(
        sdk_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("sdk_root_dead")
                && s["file"].as_str() == Some("src/lib.rs")),
        "zero-dir ** match src/lib.rs must not be dropped: {}",
        rec_sdk_json
    );
    assert!(
        sdk_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("sdk_deep_dead")
                && s["file"].as_str() == Some("nested/sdk/src/deep.rs")),
        "nonzero-dir ** match nested/sdk/src/deep.rs must be retained: {}",
        rec_sdk_json
    );

    // 3. Matching filter + unmatched filter for the same worktree must NOT trigger multi-root conflict.
    let mixed_match = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-*/src/*.rs",
            "--path",
            ".worktrees/pr-*/src/*.go",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        mixed_match.status.success(),
        "matching + empty filter for same worktree must not fail: {}",
        String::from_utf8_lossy(&mixed_match.stderr)
    );
    let mixed_json: serde_json::Value = serde_json::from_slice(&mixed_match.stdout).unwrap();
    assert!(
        mixed_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wt_src_dead")),
        "expected wt_src_dead when second filter matches 0 files: {}",
        mixed_json
    );

    // 4. Wildcard checkout name + literal bracket route `.worktrees/pr-*/src/routes/[id]/+page.ts`
    //    matches `[id]` literally and excludes decoy `i`.
    let wild_bracket = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/pr-*/src/routes/[id]/+page.ts",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        wild_bracket.status.success(),
        "wildcard + literal [id] bracket route failed: {}",
        String::from_utf8_lossy(&wild_bracket.stderr)
    );
    let wb_json: serde_json::Value = serde_json::from_slice(&wild_bracket.stdout).unwrap();
    let wb_syms = wb_json["symbols"].as_array().unwrap();
    assert!(
        wb_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wildBracketDeadFn")),
        "expected wildBracketDeadFn from literal [id] route: {}",
        wb_json
    );
    assert!(
        !wb_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wildDecoyDeadFn")),
        "decoy route i must not match literal [id]: {}",
        wb_json
    );

    // 5. Worktree named `build` matched via `.worktrees/bu*/src/lib.rs` must NOT be pruned.
    let build_wt = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            ".worktrees/bu*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        build_wt.status.success(),
        ".worktrees/bu*/src/lib.rs failed: {}",
        String::from_utf8_lossy(&build_wt.stderr)
    );
    let build_json: serde_json::Value = serde_json::from_slice(&build_wt.stdout).unwrap();
    assert!(
        build_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("wt_build_dead")
                && s["file"].as_str() == Some("src/lib.rs")),
        "expected wt_build_dead from .worktrees/build worktree: {}",
        build_json
    );
}

#[test]
fn test_review_round4_separator_spanning_wildcard_into_submodule() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    write_file(
        &parent,
        "packages/app/src/lib.rs",
        "pub fn parent_pkg_dead() -> i32 { 1 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    // Submodule whose matching file is nested under `components/src/lib.rs` (NOT `src/lib.rs`),
    // so `packages/*/src/lib.rs` only matches it when `*` spans `/` past the submodule boundary.
    let dep_src = dir.path().join("comp_dep_src");
    fs::create_dir_all(&dep_src).unwrap();
    git(&dep_src, &["init", "-b", "main"]);
    write_file(
        &dep_src,
        "components/src/lib.rs",
        "pub fn dep_component_dead() -> i32 { 2 }\n",
    );
    git(&dep_src, &["add", "."]);
    git(&dep_src, &["commit", "-m", "init dep"]);

    git(
        &parent,
        &[
            "submodule",
            "add",
            dep_src.to_str().unwrap(),
            "packages/dep",
        ],
    );
    git(&parent, &["commit", "-m", "add dep"]);

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. Both parent `packages/app/src/lib.rs` and submodule `packages/dep/components/src/lib.rs`
    //    match `packages/*/src/lib.rs` -> multi-root conflict naming BOTH roots!
    let conflict = Command::new(bin)
        .current_dir(&parent)
        .args(["--no-cache", "dead", "--path", "packages/*/src/lib.rs"])
        .output()
        .unwrap();
    assert!(
        !conflict.status.success(),
        "packages/*/src/lib.rs matching parent + nested dir inside submodule must fail"
    );
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    let canon_parent = parent.canonicalize().unwrap();
    let canon_dep = parent.join("packages/dep").canonicalize().unwrap();
    assert!(
        stderr.contains("multiple git roots")
            && stderr.contains(&canon_parent.display().to_string())
            && stderr.contains(&canon_dep.display().to_string()),
        "expected multi-root conflict naming parent and packages/dep, got: {}",
        stderr
    );

    // 2. Narrowing to `packages/d*/src/lib.rs` matches ONLY `packages/dep/components/src/lib.rs`
    //    -> re-roots to `packages/dep` and reports `dep_component_dead`!
    let sub_only = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "packages/d*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        sub_only.status.success(),
        "packages/d*/src/lib.rs failed: {}",
        String::from_utf8_lossy(&sub_only.stderr)
    );
    let sub_json: serde_json::Value = serde_json::from_slice(&sub_only.stdout).unwrap();
    assert!(
        sub_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("dep_component_dead")
                && s["file"].as_str() == Some("components/src/lib.rs")),
        "expected dep_component_dead at components/src/lib.rs: {}",
        sub_json
    );
}

#[test]
fn test_review_round5_brace_alternatives_and_suffix_globs() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    write_file(
        &parent,
        "packages/app-dep/src/lib.rs",
        "pub fn parent_suffix_dead() -> i32 { 1 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    // 1. Submodule `packages/foo-dep` with ONLY `components/src/lib.rs` (does NOT end in `-dep`
    //    before `src/lib.rs`), so `packages/*-dep/src/lib.rs` matches ONLY parent `app-dep`.
    let foo_dep_src = dir.path().join("foo_dep_src");
    fs::create_dir_all(&foo_dep_src).unwrap();
    git(&foo_dep_src, &["init", "-b", "main"]);
    write_file(
        &foo_dep_src,
        "components/src/lib.rs",
        "pub fn foo_dep_comp_dead() -> i32 { 2 }\n",
    );
    git(&foo_dep_src, &["add", "."]);
    git(&foo_dep_src, &["commit", "-m", "init foo-dep"]);

    // 2. Submodule `packages/plugin` for brace alternation `{d*,plugin}`
    let plugin_src = dir.path().join("plugin_src");
    fs::create_dir_all(&plugin_src).unwrap();
    git(&plugin_src, &["init", "-b", "main"]);
    write_file(
        &plugin_src,
        "src/lib.rs",
        "pub fn plugin_root_dead() -> i32 { 3 }\n",
    );
    write_file(
        &plugin_src,
        "components/src/lib.rs",
        "pub fn plugin_comp_dead() -> i32 { 4 }\n",
    );
    git(&plugin_src, &["add", "."]);
    git(&plugin_src, &["commit", "-m", "init plugin"]);

    git(
        &parent,
        &[
            "submodule",
            "add",
            foo_dep_src.to_str().unwrap(),
            "packages/foo-dep",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            plugin_src.to_str().unwrap(),
            "packages/plugin",
        ],
    );
    git(&parent, &["commit", "-m", "add submodules"]);

    let bin = env!("CARGO_BIN_EXE_kagami");

    // A. `packages/*-dep/src/lib.rs` must succeed on parent `packages/app-dep/src/lib.rs`
    //    without a false multi-root conflict against `packages/foo-dep/components/src/lib.rs`.
    let suffix_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "packages/*-dep/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        suffix_out.status.success(),
        "packages/*-dep/src/lib.rs must not falsely conflict with foo-dep/components: {}",
        String::from_utf8_lossy(&suffix_out.stderr)
    );
    let suffix_json: serde_json::Value = serde_json::from_slice(&suffix_out.stdout).unwrap();
    assert!(
        suffix_json["symbols"].as_array().unwrap().iter().any(|s| {
            s["symbol"].as_str() == Some("parent_suffix_dead")
                && s["file"].as_str() == Some("packages/app-dep/src/lib.rs")
        }),
        "expected parent_suffix_dead from parent checkout: {}",
        suffix_json
    );

    // B. Brace glob `packages/{d*,plugin}/src/lib.rs` selects `packages/plugin` cleanly
    //    (matching `src/lib.rs` and NOT `components/src/lib.rs`, without brace parse errors).
    let brace_lit = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "packages/{d*,plugin}/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        brace_lit.status.success(),
        "brace glob packages/{{d*,plugin}}/src/lib.rs failed: {}",
        String::from_utf8_lossy(&brace_lit.stderr)
    );
    let brace_lit_json: serde_json::Value = serde_json::from_slice(&brace_lit.stdout).unwrap();
    let brace_syms = brace_lit_json["symbols"].as_array().unwrap();
    assert!(
        brace_syms.iter().any(|s| {
            s["symbol"].as_str() == Some("plugin_root_dead")
                && s["file"].as_str() == Some("src/lib.rs")
        }),
        "expected plugin_root_dead at src/lib.rs: {}",
        brace_lit_json
    );
    assert!(
        !brace_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("plugin_comp_dead")),
        "literal plugin alternative must not match components/src/lib.rs: {}",
        brace_lit_json
    );

    // C. Brace glob wildcard alternative `packages/{f*,other}/src/lib.rs` matches
    //    `packages/foo-dep/components/src/lib.rs` via separator-spanning `f*` continuation!
    let brace_wild = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "packages/{f*,other}/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        brace_wild.status.success(),
        "brace glob packages/{{f*,other}}/src/lib.rs failed: {}",
        String::from_utf8_lossy(&brace_wild.stderr)
    );
    let brace_wild_json: serde_json::Value = serde_json::from_slice(&brace_wild.stdout).unwrap();
    assert!(
        brace_wild_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("foo_dep_comp_dead")
                && s["file"].as_str() == Some("components/src/lib.rs")),
        "expected foo_dep_comp_dead via brace wildcard continuation: {}",
        brace_wild_json
    );
}

#[test]
fn test_review_round6_native_globset_braces_empty_branch_posix_class_and_deep_suffix() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    write_file(
        &parent,
        "empty_br/foobar-dep/src/lib.rs",
        "pub fn parent_empty_branch_dead() -> i32 { 1 }\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    let make_sub = |name: &str, rel_file: &str, fn_name: &str| {
        let src = dir.path().join(format!("sub_{name}"));
        fs::create_dir_all(&src).unwrap();
        git(&src, &["init", "-b", "main"]);
        write_file(
            &src,
            rel_file,
            &format!("pub fn {fn_name}() -> i32 {{ 7 }}\n"),
        );
        git(&src, &["add", "."]);
        git(&src, &["commit", "-m", "init sub"]);
        src
    };

    // 1. Submodule matching branch #128 of a 7-pair brace expansion (`bdfhjln`)
    let many_src = make_sub("many", "components/src/lib.rs", "many_brace_dead");
    // 2. Submodule under `empty_br/foo` with `components-dep/src/lib.rs` (NOT matched by `{foo,foo{bar,}*-dep}`)
    let empty_sub_src = make_sub(
        "empty",
        "components-dep/src/lib.rs",
        "empty_branch_sub_dead",
    );
    // 3. Submodule matching POSIX class + comma inside outer brackets: `{app-[[:alnum:],_-],plugin}*`
    let posix_src = make_sub("posix", "components/src/lib.rs", "posix_class_dead");
    // 4. Submodule whose `-dep` suffix appears ONLY below the submodule root (`bar/sub-dep/src/lib.rs`)
    let deep_suf_src = make_sub("deepsuf", "sub-dep/src/lib.rs", "deep_suffix_dead");

    git(
        &parent,
        &[
            "submodule",
            "add",
            many_src.to_str().unwrap(),
            "many/bdfhjln",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            empty_sub_src.to_str().unwrap(),
            "empty_br/foo",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            posix_src.to_str().unwrap(),
            "posix/app-a",
        ],
    );
    git(
        &parent,
        &[
            "submodule",
            "add",
            deep_suf_src.to_str().unwrap(),
            "suf/bar",
        ],
    );
    git(&parent, &["commit", "-m", "add round6 submodules"]);

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. >64 brace combinations (branch 128)
    let many_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "many/{a,b}{c,d}{e,f}{g,h}{i,j}{k,l}{m,n}*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        many_out.status.success(),
        "128-combination brace glob failed: {}",
        String::from_utf8_lossy(&many_out.stderr)
    );
    let many_json: serde_json::Value = serde_json::from_slice(&many_out.stdout).unwrap();
    assert!(
        many_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("many_brace_dead")
                && s["file"].as_str() == Some("components/src/lib.rs")),
        "expected many_brace_dead from 128th brace combination: {}",
        many_json
    );

    // 2. Empty brace branch `{foo,foo{bar,}*-dep}` matches parent `foobar-dep/src/lib.rs` ONLY (no false conflict with `foo/components-dep`)
    let empty_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "empty_br/{foo,foo{bar,}*-dep}/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        empty_out.status.success(),
        "empty brace branch must not trigger false conflict: {}",
        String::from_utf8_lossy(&empty_out.stderr)
    );
    let empty_json: serde_json::Value = serde_json::from_slice(&empty_out.stdout).unwrap();
    assert!(
        empty_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("parent_empty_branch_dead")),
        "expected parent_empty_branch_dead from parent repo: {}",
        empty_json
    );

    // 3. POSIX character class followed by comma inside outer brackets: `{app-[[:alnum:],_-],plugin}*`
    let posix_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "posix/{app-[[:alnum:],_-],plugin}*/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        posix_out.status.success(),
        "POSIX character class brace glob failed: {}",
        String::from_utf8_lossy(&posix_out.stderr)
    );
    let posix_json: serde_json::Value = serde_json::from_slice(&posix_out.stdout).unwrap();
    assert!(
        posix_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("posix_class_dead")
                && s["file"].as_str() == Some("components/src/lib.rs")),
        "expected posix_class_dead from posix/app-a submodule: {}",
        posix_json
    );

    // 4. Suffix `-dep` appearing ONLY below the submodule root (`suf/bar/sub-dep/src/lib.rs`)
    let deep_suf_out = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "suf/*-dep/src/lib.rs",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        deep_suf_out.status.success(),
        "deep suffix glob below submodule failed: {}",
        String::from_utf8_lossy(&deep_suf_out.stderr)
    );
    let deep_suf_json: serde_json::Value = serde_json::from_slice(&deep_suf_out.stdout).unwrap();
    assert!(
        deep_suf_json["symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol"].as_str() == Some("deep_suffix_dead")
                && s["file"].as_str() == Some("sub-dep/src/lib.rs")),
        "expected deep_suffix_dead at sub-dep/src/lib.rs: {}",
        deep_suf_json
    );
}

#[test]
fn test_review_round7_dir_glob_parent_agreement_symlink_prefix_and_whole_checkout_snapshot() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("repo");
    fs::create_dir_all(&parent).unwrap();
    git(&parent, &["init", "-b", "main"]);
    write_file(&parent, ".gitignore", ".worktrees/\ncheckouts\n");
    write_file(&parent, "src/main.rs", "fn main() {}\n");
    // Parent tracks `packages/app/src/main.rs` alongside submodule `packages/dep/src/lib.rs`
    write_file(
        &parent,
        "packages/app/src/main.rs",
        "fn parent_pkg_main() {}\n",
    );
    git(&parent, &["add", "."]);
    git(&parent, &["commit", "-m", "init"]);

    let dep_src = dir.path().join("r7_dep_src");
    fs::create_dir_all(&dep_src).unwrap();
    git(&dep_src, &["init", "-b", "main"]);
    write_file(
        &dep_src,
        "src/lib.rs",
        "pub fn dep_dir_dead() -> i32 { 1 }\n",
    );
    write_file(
        &dep_src,
        "other/other.rs",
        "pub fn dep_other_dead() -> i32 { 2 }\n",
    );
    git(&dep_src, &["add", "."]);
    git(&dep_src, &["commit", "-m", "init dep"]);
    git(
        &parent,
        &[
            "submodule",
            "add",
            dep_src.to_str().unwrap(),
            "packages/dep",
        ],
    );
    git(&parent, &["commit", "-m", "add dep"]);

    git(
        &parent,
        &["worktree", "add", "-b", "pr-1", ".worktrees/pr-1"],
    );
    let wt1 = parent.join(".worktrees/pr-1");
    write_file(&wt1, "src/lib.rs", "pub fn wt_target_dead() -> i32 { 3 }\n");
    write_file(
        &wt1,
        "src/other.rs",
        "pub fn wt_excluded_dead() -> i32 { 4 }\n",
    );

    let bin = env!("CARGO_BIN_EXE_kagami");

    // 1. `packages/*/src` with matching `src/` directory in BOTH parent and submodule:
    //    parent file does not match parent's `resolve_path_filters("packages/*/src")`, so
    //    must select `packages/dep` (`src/lib.rs`) without false multi-root conflict!
    let dir_glob = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "dead",
            "--path",
            "packages/*/src",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        dir_glob.status.success(),
        "packages/*/src must not falsely conflict with parent packages/app/src: {}",
        String::from_utf8_lossy(&dir_glob.stderr)
    );
    let dir_json: serde_json::Value = serde_json::from_slice(&dir_glob.stdout).unwrap();
    let dir_syms = dir_json["symbols"].as_array().unwrap();
    assert!(
        dir_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("dep_dir_dead")),
        "expected dep_dir_dead under packages/*/src: {}",
        dir_json
    );
    assert!(
        !dir_syms
            .iter()
            .any(|s| s["symbol"].as_str() == Some("dep_other_dead")),
        "other/other.rs must remain excluded: {}",
        dir_json
    );

    // 2. Symlinked literal prefix `checkouts -> .worktrees` keeps exact file scope (does NOT
    //    collapse to empty whole-checkout sentinel and include `src/other.rs`).
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(parent.join(".worktrees"), parent.join("checkouts")).unwrap();
        let sym_glob = Command::new(bin)
            .current_dir(&parent)
            .args([
                "--no-cache",
                "dead",
                "--path",
                "checkouts/pr-*/src/lib.rs",
                "--format",
                "json",
            ])
            .output()
            .unwrap();
        assert!(
            sym_glob.status.success(),
            "checkouts/pr-*/src/lib.rs failed: {}",
            String::from_utf8_lossy(&sym_glob.stderr)
        );
        let sym_json: serde_json::Value = serde_json::from_slice(&sym_glob.stdout).unwrap();
        let sym_arr = sym_json["symbols"].as_array().unwrap();
        assert!(
            sym_arr
                .iter()
                .any(|s| s["symbol"].as_str() == Some("wt_target_dead")
                    && s["file"].as_str() == Some("src/lib.rs")),
            "expected wt_target_dead from symlinked checkout glob: {}",
            sym_json
        );
        assert!(
            !sym_arr
                .iter()
                .any(|s| s["symbol"].as_str() == Some("wt_excluded_dead")),
            "symlinked checkout glob must not lose file scope and include src/other.rs: {}",
            sym_json
        );
    }

    // 3. Whole-checkout glob `.worktrees/pr-*` produces empty unrestricted `paths` and
    //    `blast-radius` reuses `.kagami/graph.bin` on repeated invocations.
    let whole_res = resolve_target_root(&parent, &[".worktrees/pr-*".to_string()], None).unwrap();
    assert_eq!(whole_res.root, wt1.canonicalize().unwrap());
    assert!(
        whole_res.paths.is_empty(),
        "whole-checkout glob should yield unrestricted paths for snapshot cache reuse, got {:?}",
        whole_res.paths
    );
    let blast_warm_1 = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--path",
            ".worktrees/pr-*",
            "blast-radius",
            ".worktrees/pr-1/src/lib.rs",
            "wt_target_dead",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_warm_1.status.success(),
        "first whole-checkout blast-radius failed: {}",
        String::from_utf8_lossy(&blast_warm_1.stderr)
    );
    let graph_bin = CacheStore::new(&wt1).graph_path().to_path_buf();
    assert!(
        graph_bin.exists(),
        "expected whole-checkout blast-radius to create externalized graph.bin"
    );
    assert!(
        !wt1.join(".kagami").exists(),
        "working tree must not receive in-tree .kagami/ writes"
    );
    let mtime_1 = fs::metadata(&graph_bin).unwrap().modified().unwrap();
    let blast_warm_2 = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--path",
            ".worktrees/pr-*",
            "blast-radius",
            ".worktrees/pr-1/src/lib.rs",
            "wt_target_dead",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(blast_warm_2.status.success());
    let mtime_2 = fs::metadata(&graph_bin).unwrap().modified().unwrap();
    assert_eq!(
        mtime_1, mtime_2,
        "repeated whole-checkout blast-radius should reuse .kagami/graph.bin without rewriting it"
    );

    // 4. When a whole-checkout glob matches vendored files inside the checkout, preserve explicit
    //    file scope so `blast-radius` can resolve vendored targets.
    write_file(
        &wt1,
        "vendor/lib/parser.rs",
        "pub fn parse_vendored() -> i32 { 42 }\n",
    );
    let blast_vendored = Command::new(bin)
        .current_dir(&parent)
        .args([
            "--no-cache",
            "--path",
            ".worktrees/pr-*",
            "blast-radius",
            ".worktrees/pr-1/vendor/lib/parser.rs",
            "parse_vendored",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(
        blast_vendored.status.success(),
        "whole-checkout glob with vendored blast-radius target failed: {}",
        String::from_utf8_lossy(&blast_vendored.stderr)
    );
    let blast_v_json: serde_json::Value = serde_json::from_slice(&blast_vendored.stdout).unwrap();
    assert_eq!(
        blast_v_json["target"]["file"].as_str(),
        Some("vendor/lib/parser.rs")
    );
}
