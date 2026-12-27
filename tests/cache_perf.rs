use kagami::cache::{CacheStore, PARSER_VERSION};
use kagami::config::KagamiConfig;
use kagami::graph::CodeGraph;
use kagami::graph::blast::{BlastOptions, Direction, analyze_blast_radius, analyze_blast_snapshot};
use kagami::graph::dead::{DeadKinds, DeadOptions, DeadScope, analyze_dead, analyze_dead_snapshot};
use kagami::model::{Confidence, Language};
use kagami::walker::discover_files;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn dead_opts(kinds: DeadKinds) -> DeadOptions {
    DeadOptions {
        scope: DeadScope::Prod,
        langs: None,
        allowlist: HashSet::new(),
        include_clusters: true,
        path_filter: None,
        exact_paths: None,
        min_confidence: Confidence::Heuristic,
        kinds,
    }
}

fn setup_polyglot_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"demo_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn used_helper() -> i32 { 42 }\npub fn unused_helper() -> i32 { 7 }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        "use demo_crate::used_helper;\nfn main() { let _ = used_helper(); }\n",
    )
    .unwrap();

    fs::create_dir_all(root.join("pkg")).unwrap();
    fs::write(
        root.join("pkg/app.go"),
        "package main\nfunc main() { liveGo() }\nfunc liveGo() {}\nfunc deadGo() {}\n",
    )
    .unwrap();

    dir
}

fn discover_all(root: &Path) -> Vec<kagami::walker::DiscoveredFile> {
    let cfg = KagamiConfig::load(root).unwrap();
    let ignores = cfg.build_ignore_globset().unwrap();
    discover_files(root, &ignores, None).unwrap()
}

#[test]
fn binary_cache_round_trip_and_legacy_json_cleanup() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let files = discover_all(root);

    let store = CacheStore::new(root);
    fs::create_dir_all(store.dir()).unwrap();
    let legacy_json = store.dir().join("cache.json");
    fs::write(&legacy_json, b"{\"version\":13,\"files\":{}}").unwrap();
    assert!(legacy_json.exists());

    let uncached = CodeGraph::build(root, &files, false).unwrap();
    let uncached_report = analyze_dead(&uncached, &dead_opts(DeadKinds::All));

    let cached1 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    assert!(store.cache_path().exists());
    assert!(store.manifest_path().exists());
    assert!(store.graph_path().exists());
    assert!(!legacy_json.exists(), "legacy cache.json should be removed");
    assert!(
        !root.join(".kagami").exists(),
        "externalized cache must not create .kagami/ inside working tree"
    );

    let cached2 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    assert!(
        cached2.extracts.is_empty(),
        "graph cache hit should skip loading raw extracts"
    );

    let r1 = serde_json::to_string(&analyze_dead(&cached1, &dead_opts(DeadKinds::All))).unwrap();
    let r2 = serde_json::to_string(&analyze_dead(&cached2, &dead_opts(DeadKinds::All))).unwrap();
    let r0 = serde_json::to_string(&uncached_report).unwrap();
    assert_eq!(r0, r1);
    assert_eq!(r0, r2);

    // Direct snapshot fast-path must match full CodeGraph analysis bit-for-bit
    let snap = CodeGraph::try_load_cached_snapshot(root, &files)
        .expect("cached snapshot should hit after cache population");
    for kinds in [
        DeadKinds::Callables,
        DeadKinds::Types,
        DeadKinds::Code,
        DeadKinds::All,
    ] {
        let expected = serde_json::to_string(&analyze_dead(&uncached, &dead_opts(kinds))).unwrap();
        let actual =
            serde_json::to_string(&analyze_dead_snapshot(&snap, &dead_opts(kinds))).unwrap();
        assert_eq!(expected, actual, "snapshot parity mismatch for {kinds:?}");
    }
}

#[test]
fn corrupt_and_stale_version_cache_recovery() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let files = discover_all(root);

    let baseline = serde_json::to_string(&analyze_dead(
        &CodeGraph::build(root, &files, false).unwrap(),
        &dead_opts(DeadKinds::All),
    ))
    .unwrap();

    let _ = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let store = CacheStore::new(root);

    fs::write(store.cache_path(), b"NOT_A_VALID_CACHE").unwrap();
    fs::write(store.manifest_path(), b"GARBAGE").unwrap();
    fs::write(store.graph_path(), b"CORRUPT").unwrap();

    let recovered = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r_corrupt =
        serde_json::to_string(&analyze_dead(&recovered, &dead_opts(DeadKinds::All))).unwrap();
    assert_eq!(baseline, r_corrupt);

    let mut stale_cache = Vec::new();
    stale_cache.extend_from_slice(b"KAGAMI02");
    stale_cache.extend_from_slice(&(PARSER_VERSION - 1).to_le_bytes());
    stale_cache.extend_from_slice(&[0u8; 16]);
    fs::write(store.cache_path(), &stale_cache).unwrap();

    let mut stale_graph = Vec::new();
    stale_graph.extend_from_slice(b"KAGAMIG3");
    stale_graph.extend_from_slice(&(PARSER_VERSION - 1).to_le_bytes());
    stale_graph.extend_from_slice(&[0u8; 16]);
    fs::write(store.graph_path(), &stale_graph).unwrap();

    let recovered_stale = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r_stale =
        serde_json::to_string(&analyze_dead(&recovered_stale, &dead_opts(DeadKinds::All))).unwrap();
    assert_eq!(baseline, r_stale);

    // 3. Corrupt ONLY graph.bin while manifest.bin stays valid: recovery must repair graph.bin
    // so the subsequent run hits the snapshot cache.
    fs::write(store.graph_path(), b"TRUNCATED").unwrap();
    let recovered_graph_only = CodeGraph::build_for_graph(root, &files, true).unwrap();
    assert_eq!(
        baseline,
        serde_json::to_string(&analyze_dead(
            &recovered_graph_only,
            &dead_opts(DeadKinds::All)
        ))
        .unwrap()
    );
    assert!(
        CodeGraph::try_load_cached_snapshot(root, &files).is_some(),
        "repaired graph.bin should hit snapshot cache on the next run"
    );
}

// Put the file far enough in the past to detect a rewrite even on a
// coarse-grained filesystem. Read back the timestamp the filesystem stored.
fn backdate(path: &Path) -> SystemTime {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    file.metadata().unwrap().modified().unwrap()
}

#[test]
fn unchanged_cache_zero_rewrite() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let files = discover_all(root);
    let store = CacheStore::new(root);

    let _ = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let cache_mtime_1 = backdate(store.cache_path());
    let manifest_mtime_1 = backdate(store.manifest_path());
    let graph_mtime_1 = backdate(store.graph_path());

    let _ = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let cache_mtime_2 = fs::metadata(store.cache_path())
        .unwrap()
        .modified()
        .unwrap();
    let manifest_mtime_2 = fs::metadata(store.manifest_path())
        .unwrap()
        .modified()
        .unwrap();
    let graph_mtime_2 = fs::metadata(store.graph_path())
        .unwrap()
        .modified()
        .unwrap();

    assert_eq!(
        cache_mtime_1, cache_mtime_2,
        "cache.bin must not be rewritten when unchanged"
    );
    assert_eq!(
        manifest_mtime_1, manifest_mtime_2,
        "manifest.bin must not be rewritten when unchanged"
    );
    assert_eq!(
        graph_mtime_1, graph_mtime_2,
        "graph.bin must not be rewritten when unchanged"
    );

    let _ = CodeGraph::build(root, &files, true).unwrap();
    let cache_mtime_3 = fs::metadata(store.cache_path())
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        cache_mtime_1, cache_mtime_3,
        "CodeGraph::build must not rewrite cache.bin when unchanged"
    );
}

#[test]
fn mtime_fast_path_touch_and_content_change_invalidation() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let files = discover_all(root);
    let store = CacheStore::new(root);

    let g1 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r1 = analyze_dead(&g1, &dead_opts(DeadKinds::Callables));
    assert!(r1.symbols.iter().any(|s| s.symbol == "deadGo"));

    let graph_mtime_1 = backdate(store.graph_path());
    let go_path = root.join("pkg/app.go");
    backdate(&go_path);

    let g2 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let graph_mtime_2 = fs::metadata(store.graph_path())
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        graph_mtime_1, graph_mtime_2,
        "graph.bin should remain valid when mtime changes but content hash is identical"
    );
    assert_eq!(
        serde_json::to_string(&r1).unwrap(),
        serde_json::to_string(&analyze_dead(&g2, &dead_opts(DeadKinds::Callables))).unwrap()
    );

    fs::write(
        &go_path,
        "package main\nfunc main() { liveGo(); deadGo() }\nfunc liveGo() {}\nfunc deadGo() {}\n",
    )
    .unwrap();

    let g3 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r3 = analyze_dead(&g3, &dead_opts(DeadKinds::Callables));
    assert!(
        !r3.symbols.iter().any(|s| s.symbol == "deadGo"),
        "deadGo should become live after content edit invalidates cache"
    );

    let uncached = CodeGraph::build(root, &files, false).unwrap();
    assert_eq!(
        serde_json::to_string(&r3).unwrap(),
        serde_json::to_string(&analyze_dead(&uncached, &dead_opts(DeadKinds::Callables))).unwrap()
    );
}

#[test]
fn cargo_toml_change_invalidates_graph_cache() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let manifest = root.join("Cargo.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "").unwrap();
    fs::write(
        root.join("src/api.rs"),
        "pub struct Api; impl Api { pub fn export(&self) {} }",
    )
    .unwrap();
    let files = discover_all(root);

    let g1 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r1 = analyze_dead(&g1, &dead_opts(DeadKinds::Callables));
    assert!(r1.symbols.iter().any(|s| s.symbol == "Api::export"));
    assert!(CodeGraph::try_load_cached_snapshot(root, &files).is_some());

    // Change only the library root. Its public methods become entrypoints.
    let mut content = fs::read_to_string(&manifest).unwrap();
    content.push_str("\n[lib]\npath = \"src/api.rs\"\n");
    fs::write(manifest, content).unwrap();

    assert!(CodeGraph::try_load_cached_snapshot(root, &files).is_none());
    let g2 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r2 = analyze_dead(&g2, &dead_opts(DeadKinds::Callables));
    assert!(!r2.symbols.iter().any(|s| s.symbol == "Api::export"));
    let uncached = CodeGraph::build(root, &files, false).unwrap();
    let r_uncached = analyze_dead(&uncached, &dead_opts(DeadKinds::Callables));
    assert_eq!(
        serde_json::to_string(&r2).unwrap(),
        serde_json::to_string(&r_uncached).unwrap()
    );
}

#[test]
fn scoped_build_preserves_whole_repo_cache() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let all_files = discover_all(root);
    let store = CacheStore::new(root);

    // Populate whole-repo cache
    let _ = CodeGraph::build_for_graph(root, &all_files, true).unwrap();
    let original = store.load();
    assert!(original.files.len() >= 3);

    // Edit pkg/app.go so the scoped build actually rewrites cache.bin
    fs::write(
        root.join("pkg/app.go"),
        "package main\nfunc main() { liveGo(); deadGo() }\nfunc liveGo() {}\nfunc deadGo() {}\n",
    )
    .unwrap();

    let go_only: Vec<_> = all_files
        .iter()
        .filter(|f| f.rel_path.ends_with(".go"))
        .cloned()
        .collect();
    let _ = CodeGraph::build_for_scoped_graph(root, &go_only, true).unwrap();

    // Extract cache rewrite must retain out-of-scope Rust extracts
    let reloaded = store.load();
    assert_eq!(reloaded.files.len(), original.files.len());
    assert_ne!(
        reloaded.files["pkg/app.go"].extract.blake3,
        original.files["pkg/app.go"].extract.blake3
    );
    assert!(reloaded.files.contains_key("src/lib.rs"));
    assert!(reloaded.files.contains_key("src/main.rs"));
}

#[cfg(unix)]
#[test]
fn same_size_preserved_mtime_edit_invalidates_cache() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let files = discover_all(root);
    let go_path = root.join("pkg/app.go");

    let g1 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r1 = analyze_dead(&g1, &dead_opts(DeadKinds::Callables));
    assert!(r1.symbols.iter().any(|s| s.symbol == "deadGo"));
    assert!(!r1.symbols.iter().any(|s| s.symbol == "liveGo"));

    // Replace with equal-length content that calls deadGo() instead of liveGo(),
    // then restore the original mtime to verify ctime/ino invalidation.
    let orig_mtime = fs::metadata(&go_path).unwrap().modified().unwrap();
    let orig_bytes = fs::read(&go_path).unwrap();
    let replaced = "package main\nfunc main() { deadGo() }\nfunc liveGo() {}\nfunc deadGo() {}\n";
    assert_eq!(orig_bytes.len(), replaced.len());
    thread::sleep(Duration::from_millis(25));
    fs::write(&go_path, replaced).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&go_path)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();

    let g2 = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let r2 = analyze_dead(&g2, &dead_opts(DeadKinds::Callables));
    assert!(
        r2.symbols.iter().any(|s| s.symbol == "liveGo"),
        "liveGo should now be dead after equal-size preserved-mtime edit"
    );
    assert!(
        !r2.symbols.iter().any(|s| s.symbol == "deadGo"),
        "deadGo should now be live after equal-size preserved-mtime edit"
    );
}

#[test]
fn externalized_cache_override_and_zstd_compression() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let custom_cache = TempDir::new().unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            custom_cache.path().to_str().unwrap(),
            "dead",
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
    assert!(
        !root.join(".kagami").exists(),
        "working tree must remain free of .kagami/"
    );

    let store = CacheStore::with_base_dir(root, Some(custom_cache.path()));
    assert!(
        store.cache_path().exists(),
        "expected cache.bin under --cache-dir"
    );
    assert!(
        store.graph_path().exists(),
        "expected graph.bin under --cache-dir"
    );
    assert!(
        store.manifest_path().exists(),
        "expected manifest.bin under --cache-dir"
    );

    let raw_cache = fs::read(store.cache_path()).unwrap();
    assert_eq!(&raw_cache[..8], b"KAGAMI02");
    assert_eq!(&raw_cache[12..16], &[0x28, 0xB5, 0x2F, 0xFD]);
    let raw_graph = fs::read(store.graph_path()).unwrap();
    assert_eq!(&raw_graph[..8], b"KAGAMIG3");
    assert_eq!(&raw_graph[12..16], &[0x28, 0xB5, 0x2F, 0xFD]);
}

fn run_git(cwd: &Path, args: &[&str]) {
    let st = std::process::Command::new("git")
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&st.stderr)
    );
}

#[test]
fn scoped_git_blast_uses_shared_blobs_and_leaves_checkout_cache_untouched() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-b", "main"]);
    let source = "fn main() { active(); }\nfn active() {}\nfn unused() {}\n";
    fs::write(root.join("main.rs"), source).unwrap();
    fs::write(root.join("outside.rs"), "fn outside() { active(); }\n").unwrap();
    fs::write(
        root.join("index.scip.json"),
        r#"{"documents":[{"relative_path":"main.rs","occurrences":[
            {"range":[0,3,7],"symbol":"scip rust main()","symbol_roles":1},
            {"range":[0,12,18],"symbol":"scip rust active()","symbol_roles":0},
            {"range":[1,3,9],"symbol":"scip rust active()","symbol_roles":1}
        ]}]}"#,
    )
    .unwrap();

    let cache = TempDir::new().unwrap();
    let store = CacheStore::with_base_dir(root, Some(cache.path()));
    let run = |args: &[&str], options: &[&str]| -> serde_json::Value {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
            .current_dir(root)
            .arg("--cache-dir")
            .arg(cache.path())
            .args(["--format", "json"])
            .args(options)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let scoped = &["blast-radius", "main.rs", "active", "--path", "main.rs"];
    let scip = &["--scip", "index.scip.json"];
    let uncached = run(scoped, &["--no-cache"]);
    assert_eq!(uncached["total_impacted"], 1);
    assert_eq!(uncached["impacts"][0]["symbol"], "main");
    assert!(!store.shared_blobs_dir().unwrap().exists());
    assert_eq!(run(scoped, &[]), uncached);
    assert_eq!(run(scoped, &[]), uncached);
    let has_blob = |src: &str| {
        let hash = blake3::hash(src.as_bytes()).to_hex();
        store
            .load_shared_blob("main.rs", Language::Rust, &hash)
            .is_some()
    };
    assert!(has_blob(source));
    assert!(!store.dir().exists());

    let before = run(&["dead"], &[]);
    let checkout = || {
        [
            store.cache_path(),
            store.manifest_path(),
            store.graph_path(),
        ]
        .map(|p| fs::read(p).unwrap())
    };
    let warm = checkout();

    // An aggregate hit would hide a missing blob, leaving it unpopulated.
    for (options, confidence) in [(&[][..], "resolved"), (&scip[..], "exact")] {
        fs::rename(
            store.shared_blobs_dir().unwrap(),
            cache.path().join(confidence),
        )
        .unwrap();
        let report = run(scoped, options);
        assert_eq!(report["total_impacted"], 1);
        assert_eq!(report["impacts"][0]["confidence"], confidence);
        assert!(has_blob(source));
    }

    let edited = source.replace("active() {}", "active() { unused(); }");
    fs::write(root.join("main.rs"), &edited).unwrap();
    let changed = run(scoped, &["--no-cache"]);
    assert_ne!(changed, uncached);
    assert_eq!(run(scoped, &[]), changed);
    assert!(has_blob(&edited));
    assert_eq!(
        run(scoped, scip),
        run(scoped, &["--no-cache", "--scip", "index.scip.json"])
    );
    assert_eq!(checkout(), warm);

    let after = run(&["dead"], &[]);
    assert_ne!(after, before);
    assert_eq!(after, run(&["dead"], &["--no-cache"]));
}

#[test]
fn cross_worktree_shared_blob_cache() {
    let dir = setup_polyglot_repo();
    let main_repo = dir.path().join("repo");
    let wt_dir = dir.path().join("wt1");
    let cache_base = TempDir::new().unwrap();
    fs::create_dir_all(main_repo.join("src")).unwrap();
    fs::write(
        main_repo.join("Cargo.toml"),
        "[package]\nname = \"wt_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        main_repo.join("src/lib.rs"),
        "pub fn shared_live() -> i32 { 1 }\npub fn shared_dead() -> i32 { 2 }\n",
    )
    .unwrap();
    fs::write(
        main_repo.join("src/main.rs"),
        "use wt_demo::shared_live;\nfn main() { let _ = shared_live(); }\n",
    )
    .unwrap();

    run_git(&main_repo, &["init", "-b", "main"]);
    run_git(&main_repo, &["add", "."]);
    run_git(&main_repo, &["commit", "-m", "init"]);
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            wt_dir.to_str().unwrap(),
            "-b",
            "wt-branch",
        ],
    );

    let main_store = CacheStore::with_base_dir(&main_repo, Some(cache_base.path()));
    let wt_store = CacheStore::with_base_dir(&wt_dir, Some(cache_base.path()));
    assert!(main_store.shared_blobs_dir().is_some());
    assert_eq!(
        main_store.shared_blobs_dir(),
        wt_store.shared_blobs_dir(),
        "linked worktree must share the same git-common-dir blob bucket"
    );
    assert_ne!(
        main_store.dir(),
        wt_store.dir(),
        "per-checkout cache directories must remain isolated"
    );

    let out_main = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
        .args([
            "--root",
            main_repo.to_str().unwrap(),
            "--cache-dir",
            cache_base.path().to_str().unwrap(),
            "dead",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out_main.status.success());

    let blobs_dir = main_store.shared_blobs_dir().unwrap();
    let mut blob_count = 0usize;
    for entry in fs::read_dir(blobs_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            blob_count += fs::read_dir(p).unwrap().count();
        }
    }
    assert_eq!(
        blob_count, 2,
        "expected 2 shared extract blobs (lib.rs + main.rs)"
    );

    let out_wt = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
        .args([
            "--root",
            wt_dir.to_str().unwrap(),
            "--cache-dir",
            cache_base.path().to_str().unwrap(),
            "dead",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(out_wt.status.success());
    assert_eq!(out_main.stdout, out_wt.stdout);
    assert!(!main_repo.join(".kagami").exists());
    assert!(!wt_dir.join(".kagami").exists());
    assert!(wt_store.graph_path().exists());
}

#[test]
fn similar_reclassifies_test_modules_when_only_the_cargo_root_changes() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let cache = TempDir::new().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    let package = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n";
    let manifest = root.join("Cargo.toml");
    fs::write(&manifest, package).unwrap();
    let code = "pub fn sum(a: i32, b: i32) -> i32 { a * 2 + b * 3 }";
    fs::write(
        root.join("src/lib.rs"),
        format!("#[cfg(test)]\nmod api;\n{code}"),
    )
    .unwrap();
    fs::write(root.join("src/api.rs"), code).unwrap();

    let production_pairs = |extra: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
            .current_dir(root)
            .arg("--cache-dir")
            .arg(cache.path())
            .args(extra)
            .args([
                "similar",
                "--format",
                "json",
                "--min-nodes",
                "4",
                "--no-tests",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Vec<serde_json::Value>>(&output.stdout).unwrap()
    };

    assert!(production_pairs(&[]).is_empty());
    let store = CacheStore::with_base_dir(root, Some(cache.path()));
    let sig_time = backdate(store.ir_sig_path());
    let manifest_time = backdate(store.ir_manifest_path());
    backdate(&manifest);
    assert!(production_pairs(&[]).is_empty());
    let modified = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();
    assert_eq!(modified(store.ir_sig_path()), sig_time);
    assert_ne!(modified(store.ir_manifest_path()), manifest_time);
    let refreshed = backdate(store.ir_manifest_path());
    assert!(production_pairs(&[]).is_empty());
    assert_eq!(modified(store.ir_manifest_path()), refreshed);

    fs::write(
        &manifest,
        format!("{package}[lib]\npath = \"src/api.rs\"\n"),
    )
    .unwrap();
    let uncached = production_pairs(&["--no-cache"]);
    assert_eq!(uncached.len(), 1);
    assert_eq!(production_pairs(&[]), uncached);
    fs::write(manifest, package).unwrap();
    assert!(production_pairs(&[]).is_empty());
}

#[test]
fn similar_uses_ir_sig_cache_without_building_code_graph() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let cache_base = TempDir::new().unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    let body = "let mut acc = 0; for i in 0..items.len() { if items[i] > 10 { acc += items[i] * 2; } else { acc += items[i] + 1; } } acc";
    fs::write(
        root.join("src/a.rs"),
        format!("pub fn alpha(items: &[i32]) -> i32 {{ {body} }}\n"),
    )
    .unwrap();
    fs::write(
        root.join("src/b.rs"),
        format!("pub fn beta(items: &[i32]) -> i32 {{ {body} }}\n"),
    )
    .unwrap();

    let run_similar = |extra: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
            .args([
                "--root",
                root.to_str().unwrap(),
                "--cache-dir",
                cache_base.path().to_str().unwrap(),
                "--format",
                "json",
            ])
            .args(extra)
            .args(["similar", "--min-nodes", "8"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };

    let uncached = run_similar(&["--no-cache"]);
    let cached1 = run_similar(&[]);
    assert_eq!(
        uncached, cached1,
        "ir_sig cache must match uncached similar output"
    );

    let store = CacheStore::with_base_dir(root, Some(cache_base.path()));
    assert!(
        store.ir_sig_path().exists(),
        "expected ir_sig.bin to be created"
    );
    assert!(
        store.ir_manifest_path().exists(),
        "expected ir_manifest.bin to be created"
    );
    assert!(
        !store.graph_path().exists(),
        "similar must not build or persist graph.bin"
    );

    let sig_mtime_1 = backdate(store.ir_sig_path());
    let cached2 = run_similar(&[]);
    assert_eq!(uncached, cached2);
    let sig_mtime_2 = fs::metadata(store.ir_sig_path())
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        sig_mtime_1, sig_mtime_2,
        "warm similar run must reuse ir_sig.bin without rewriting it"
    );
}

#[test]
fn blast_snapshot_parity_limit_and_missing_symbol_hints() {
    let dir = setup_polyglot_repo();
    let root = dir.path();
    let cache_base = TempDir::new().unwrap();
    fs::write(
        root.join("src/extra.rs"),
        "use demo_crate::used_helper;\npub fn caller_one() -> i32 { used_helper() }\npub fn caller_two() -> i32 { used_helper() }\n",
    )
    .unwrap();
    let files = discover_all(root);

    let full = CodeGraph::build_for_graph(root, &files, true).unwrap();
    let snap = CodeGraph::try_load_cached_snapshot(root, &files)
        .expect("expected warm GraphSnapshot after build_for_graph");

    for direction in [Direction::Both, Direction::Callers, Direction::Callees] {
        let opts = BlastOptions {
            depth: 3,
            direction,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        };
        let r_full = analyze_blast_radius(&full, "src/lib.rs", "used_helper", &opts).unwrap();
        let r_snap = analyze_blast_snapshot(&snap, "src/lib.rs", "used_helper", &opts).unwrap();
        assert_eq!(
            serde_json::to_string(&r_full).unwrap(),
            serde_json::to_string(&r_snap).unwrap(),
            "snapshot blast-radius mismatch for {direction:?}"
        );
        if direction == Direction::Callers {
            assert!(r_snap.total_impacted >= 2);
        }
    }

    // Missing symbol error must suggest candidate symbols defined in the file.
    let err = analyze_blast_snapshot(
        &snap,
        "src/lib.rs",
        "nonexistent_sym",
        &BlastOptions {
            depth: 2,
            direction: Direction::Both,
            cross_lang: true,
            include_env: false,
            include_tests: true,
            include_docs: true,
        },
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("defined symbols:")
            && err.contains("used_helper")
            && err.contains("unused_helper"),
        "expected in-file candidate symbol hints in error, got: {err}"
    );

    // CLI --limit truncates markdown output with footer, while --limit 0 shows all rows.
    let out_lim = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_base.path().to_str().unwrap(),
            "blast-radius",
            "src/lib.rs",
            "used_helper",
            "--direction",
            "callers",
            "--limit",
            "1",
        ])
        .output()
        .unwrap();
    assert!(
        out_lim.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_lim.stderr)
    );
    let md_lim = String::from_utf8_lossy(&out_lim.stdout);
    assert!(
        md_lim.contains("Showing 1 of"),
        "expected truncation footer with --limit 1, got:\n{md_lim}"
    );

    let out_all = std::process::Command::new(env!("CARGO_BIN_EXE_kagami"))
        .args([
            "--root",
            root.to_str().unwrap(),
            "--cache-dir",
            cache_base.path().to_str().unwrap(),
            "blast-radius",
            "src/lib.rs",
            "used_helper",
            "--direction",
            "callers",
            "--limit",
            "0",
        ])
        .output()
        .unwrap();
    assert!(out_all.status.success());
    let md_all = String::from_utf8_lossy(&out_all.stdout);
    assert!(
        !md_all.contains("Showing 1 of"),
        "expected --limit 0 to disable truncation"
    );
}
