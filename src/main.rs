use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use kagami::config::{KagamiConfig, load_allowlist, resolve_path_filters, resolve_target_root};
use kagami::graph::blast::{
    analyze_blast_radius, analyze_blast_snapshot, BlastOptions, Direction,
};
use kagami::graph::dead::{
    analyze_dead, analyze_dead_snapshot, DeadKinds, DeadOptions, DeadScope,
};
use kagami::graph::scip::{apply_scip_overlay, load_scip_file};
use kagami::graph::CodeGraph;
use kagami::ir::similar::{find_similar_from_sig_cache, SimilarOptions};
use kagami::model::{Confidence, Language};
use kagami::output::{render_blast, render_dead, render_similar, Format};
use kagami::walker::{discover_files, discover_files_with_filter, discover_files_with_focus};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "kagami",
    version,
    about = "Polyglot code-graph & canonical-IR analyzer (blast-radius, dead, similar)"
)]
struct Cli {
    /// Repository root directory
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,

    /// Restrict scope to matching relative path globs (repeatable; targets inside a nested git
    /// worktree or submodule re-root analysis to that checkout, and multi-root targets error)
    #[arg(long = "path", global = true)]
    paths: Vec<String>,

    /// Disable incremental cache
    #[arg(long, global = true)]
    no_cache: bool,

    /// Override cache base directory (default: $XDG_CACHE_HOME/kagami or $HOME/.cache/kagami)
    #[arg(long = "cache-dir", global = true)]
    cache_dir: Option<PathBuf>,

    /// Optional SCIP index file(s) (.scip or .scip.json) for compiler-exact edge precision
    #[arg(long = "scip", global = true)]
    scip_files: Vec<PathBuf>,

    /// Output format
    #[arg(long, global = true, value_enum, default_value = "md")]
    format: CliFormat,

    #[command(subcommand)]
    command: Commands,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliFormat {
    Md,
    Json,
}

impl From<CliFormat> for Format {
    fn from(f: CliFormat) -> Self {
        match f {
            CliFormat::Md => Format::Md,
            CliFormat::Json => Format::Json,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliDirection {
    Callers,
    Callees,
    Both,
}

impl From<CliDirection> for Direction {
    fn from(d: CliDirection) -> Self {
        match d {
            CliDirection::Callers => Direction::Callers,
            CliDirection::Callees => Direction::Callees,
            CliDirection::Both => Direction::Both,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliDeadScope {
    Prod,
    All,
}

impl From<CliDeadScope> for DeadScope {
    fn from(s: CliDeadScope) -> Self {
        match s {
            CliDeadScope::Prod => DeadScope::Prod,
            CliDeadScope::All => DeadScope::All,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliDeadKinds {
    Callables,
    Types,
    Docs,
    All,
}

impl From<CliDeadKinds> for DeadKinds {
    fn from(k: CliDeadKinds) -> Self {
        match k {
            CliDeadKinds::Callables => DeadKinds::Callables,
            CliDeadKinds::Types => DeadKinds::Types,
            CliDeadKinds::Docs => DeadKinds::Docs,
            CliDeadKinds::All => DeadKinds::All,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum CliConfidence {
    Heuristic,
    Resolved,
    Exact,
}

impl From<CliConfidence> for Confidence {
    fn from(c: CliConfidence) -> Self {
        match c {
            CliConfidence::Heuristic => Confidence::Heuristic,
            CliConfidence::Resolved => Confidence::Resolved,
            CliConfidence::Exact => Confidence::Exact,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Return a symbol, its references, and relationships across languages
    BlastRadius {
        /// File path relative to repo root
        file_path: String,
        /// Symbol name (or Type.Method / Type::method; optional for Markdown files, defaults to <doc>)
        symbol: Option<String>,
        /// Max traversal depth (0 = unbounded)
        #[arg(long, default_value_t = 3)]
        depth: usize,
        /// Traversal direction
        #[arg(long, value_enum, default_value = "both")]
        direction: CliDirection,
        /// Disable cross-language bridge traversal
        #[arg(long)]
        no_cross_lang: bool,
        /// Include environment variable bridges
        #[arg(long)]
        include_env: bool,
        /// Exclude test symbols
        #[arg(long)]
        no_tests: bool,
        /// Exclude Markdown documents and sections from results
        #[arg(long)]
        no_docs: bool,
        /// Max rows in markdown output (0 = unlimited)
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Return symbols with no reachable call site
    Dead {
        /// Reachability scope (prod excludes test callers)
        #[arg(long, value_enum, default_value = "prod")]
        scope: CliDeadScope,
        /// Comma-separated language filter (go,rust,ts,js,svelte,just,sh,md)
        #[arg(long)]
        lang: Option<String>,
        /// Explicit allowlist path (defaults to .deadcode-allowlist if present)
        #[arg(long)]
        allowlist: Option<PathBuf>,
        /// Exclude unreachable call cycles (report only 0-caller symbols)
        #[arg(long)]
        no_clusters: bool,
        /// Minimum confidence level to report (heuristic, resolved, exact)
        #[arg(long = "min-confidence", value_enum, default_value = "heuristic")]
        min_confidence: CliConfidence,
        /// Symbol kinds to report (callables, types, docs, all; defaults to callables, or docs when --lang md is passed)
        #[arg(long, value_enum)]
        kinds: Option<CliDeadKinds>,
        /// Max rows in markdown output (0 = unlimited)
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Return a JSON/Markdown table of structurally similar functions via canonical IR
    Similar {
        /// Comma-separated language filter (go,rust,ts,js,svelte,just,sh,md)
        #[arg(long)]
        lang: Option<String>,
        /// Exclude Markdown prose sections and fenced code blocks
        #[arg(long)]
        no_docs: bool,
        /// Exclude test functions and test-path files
        #[arg(long)]
        no_tests: bool,
        /// Minimum similarity score in [0.0, 1.0]
        #[arg(long = "min-similarity", default_value_t = 0.85)]
        min_similarity: f64,
        /// Minimum canonical IR nodes per function
        #[arg(long, default_value_t = 12)]
        min_nodes: usize,
        /// Compare functions across different languages
        #[arg(long)]
        cross_lang: bool,
        /// Preserve exact literal values instead of type-class bucketing
        #[arg(long)]
        strict_literals: bool,
        /// Max pairs to return (0 = unlimited)
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(ref cache_dir) = cli.cache_dir {
        kagami::cache::set_cache_base_dir_override(cache_dir.clone());
    }
    let base_root = cli.root.canonicalize().unwrap_or(cli.root.clone());
    let target_file = match &cli.command {
        Commands::BlastRadius { file_path, .. } => Some(file_path.as_str()),
        _ => None,
    };
    let target = resolve_target_root(&base_root, &cli.paths, target_file)?;
    let root = target.root;
    let cfg = KagamiConfig::load(&root)?;
    let extra_ignores = cfg.build_ignore_globset()?;
    let test_paths = cfg.build_test_paths_globset()?;
    let resolved_paths = resolve_path_filters(Some(&root), &target.paths)?;
    let fmt: Format = cli.format.into();

    match cli.command {
        Commands::BlastRadius {
            file_path,
            symbol,
            depth,
            direction,
            no_cross_lang,
            include_env,
            no_tests,
            no_docs,
            limit,
        } => {
            let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
            let t0 = std::time::Instant::now();
            let file_path = target.file_path.unwrap_or(file_path);
            let norm_fp = file_path.trim_start_matches("./").replace('\\', "/");
            let is_md = norm_fp.to_ascii_lowercase().ends_with(".md")
                || norm_fp.to_ascii_lowercase().ends_with(".markdown");
            let symbol_str = match symbol {
                Some(s) => s,
                None if is_md => "<doc>".to_string(),
                None => {
                    eprintln!(
                        "Error: symbol argument is required for non-Markdown file '{}'",
                        file_path
                    );
                    std::process::exit(2);
                }
            };
            let blast_scope = (!resolved_paths.is_empty()).then_some(&resolved_paths);
            let files = discover_files_with_filter(&root, &extra_ignores, blast_scope)?;
            let t_walk = t0.elapsed();
            let blast_opts = BlastOptions {
                depth,
                direction: direction.into(),
                cross_lang: !no_cross_lang,
                include_env,
                include_tests: !no_tests,
                include_docs: !no_docs,
            };
            let (t_build, t_pre_blast, report_res) = if !cli.no_cache
                && cli.scip_files.is_empty()
                && blast_scope.is_none()
                && let Some(mut snap) =
                    CodeGraph::try_load_cached_snapshot_with_config(&root, &files, &cfg.markdown)
            {
                let tb = t0.elapsed();
                if let Some(ref tp) = test_paths {
                    for sym in &mut snap.symbols {
                        if tp.is_match(&sym.file) {
                            sym.is_test = true;
                        }
                    }
                }
                let tp_blast = t0.elapsed();
                let rep = analyze_blast_snapshot(&snap, &file_path, &symbol_str, &blast_opts);
                (tb, tp_blast, rep)
            } else {
                let mut graph = if blast_scope.is_some() {
                    CodeGraph::build_for_scoped_graph_with_config(
                        &root,
                        &files,
                        !cli.no_cache,
                        &cfg.markdown,
                    )?
                } else {
                    CodeGraph::build_for_graph_with_config(
                        &root,
                        &files,
                        !cli.no_cache,
                        &cfg.markdown,
                    )?
                };
                let tb = t0.elapsed();
                if let Some(ref tp) = test_paths {
                    graph.apply_test_paths(tp);
                }
                for scip_path in &cli.scip_files {
                    let idx = load_scip_file(scip_path)?;
                    apply_scip_overlay(&mut graph, &idx, &root);
                }
                let tp_blast = t0.elapsed();
                let rep = analyze_blast_radius(&graph, &file_path, &symbol_str, &blast_opts);
                (tb, tp_blast, rep)
            };
            let report = match report_res {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    std::process::exit(2);
                }
            };
            if prof {
                let t_blast = t0.elapsed() - t_pre_blast;
                eprintln!(
                    "[profile] discover_files: {:.3}s ({} files)",
                    t_walk.as_secs_f64(),
                    files.len()
                );
                eprintln!(
                    "[profile] CodeGraph::build total: {:.3}s",
                    (t_build - t_walk).as_secs_f64()
                );
                eprintln!("[profile] analyze_blast: {:.3}s", t_blast.as_secs_f64());
                eprintln!("[profile] total wall: {:.3}s", t0.elapsed().as_secs_f64());
            }
            print!("{}", render_blast(&report, fmt, limit)?);
        }
        Commands::Dead {
            scope,
            lang,
            allowlist,
            no_clusters,
            min_confidence,
            kinds,
            limit,
        } => {
            let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
            let t0 = std::time::Instant::now();
            // Index whole repo so callers outside --path still keep symbols alive
            let files = discover_files(&root, &extra_ignores, None)?;
            let t_walk = t0.elapsed();
            let langs = lang.map(|l| {
                l.split(',')
                    .filter_map(Language::parse)
                    .collect::<HashSet<_>>()
            });
            let effective_kinds: DeadKinds = match kinds {
                Some(k) => k.into(),
                None => match langs.as_ref() {
                    Some(ls) if ls.contains(&Language::Markdown) && ls.len() == 1 => {
                        DeadKinds::Docs
                    }
                    Some(ls) if ls.contains(&Language::Markdown) => DeadKinds::All,
                    _ => DeadKinds::Callables,
                },
            };
            let allow_path = allowlist
                .map(|p| {
                    if p.is_relative() && root != base_root {
                        let from_base = base_root.join(&p);
                        if from_base.exists() {
                            return from_base;
                        }
                    }
                    p
                })
                .or_else(|| cfg.dead.allowlist.as_ref().map(PathBuf::from));
            let allow = load_allowlist(&root, allow_path.as_deref());
            let dead_opts = DeadOptions {
                scope: scope.into(),
                langs,
                allowlist: allow,
                include_clusters: !no_clusters,
                path_filter: resolved_paths.glob,
                exact_paths: resolved_paths.exact,
                min_confidence: min_confidence.into(),
                kinds: effective_kinds,
            };
            let (t_build, t_pre_dead, report) = if !cli.no_cache
                && cli.scip_files.is_empty()
                && let Some(mut snap) =
                    CodeGraph::try_load_cached_snapshot_with_config(&root, &files, &cfg.markdown)
            {
                let tb = t0.elapsed();
                if let Some(ref tp) = test_paths {
                    for sym in &mut snap.symbols {
                        if tp.is_match(&sym.file) {
                            sym.is_test = true;
                        }
                    }
                }
                let tp_dead = t0.elapsed();
                let rep = analyze_dead_snapshot(&snap, &dead_opts);
                (tb, tp_dead, rep)
            } else {
                let mut graph = CodeGraph::build_for_graph_with_config(
                    &root,
                    &files,
                    !cli.no_cache,
                    &cfg.markdown,
                )?;
                let tb = t0.elapsed();
                if let Some(ref tp) = test_paths {
                    graph.apply_test_paths(tp);
                }
                for scip_path in &cli.scip_files {
                    let idx = load_scip_file(scip_path)?;
                    apply_scip_overlay(&mut graph, &idx, &root);
                }
                let tp_dead = t0.elapsed();
                let rep = analyze_dead(&graph, &dead_opts);
                (tb, tp_dead, rep)
            };
            if prof {
                let t_dead = t0.elapsed() - t_pre_dead;
                eprintln!("[profile] discover_files: {:.3}s ({} files)", t_walk.as_secs_f64(), files.len());
                eprintln!("[profile] CodeGraph::build total: {:.3}s", (t_build - t_walk).as_secs_f64());
                eprintln!("[profile] analyze_dead (RTA): {:.3}s", t_dead.as_secs_f64());
                eprintln!("[profile] total wall: {:.3}s", t0.elapsed().as_secs_f64());
            }
            print!("{}", render_dead(&report, fmt, limit)?);
        }
        Commands::Similar {
            lang,
            no_docs,
            no_tests,
            min_similarity,
            min_nodes,
            cross_lang,
            strict_literals,
            limit,
        } => {
            let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
            let t0 = std::time::Instant::now();
            // Index the full repository so --path targets are compared against unchanged code/docs
            // elsewhere, while still admitting vendored/third_party files explicitly selected by --path.
            let files = discover_files_with_focus(&root, &extra_ignores, Some(&resolved_paths))?;
            let t_walk = t0.elapsed();
            let ir_sigs = CodeGraph::load_ir_signatures_with_config(
                &root,
                &files,
                !cli.no_cache,
                strict_literals,
                &cfg.markdown,
            )?;
            let t_load = t0.elapsed();
            let langs = lang.map(|l| {
                l.split(',')
                    .filter_map(Language::parse)
                    .collect::<HashSet<_>>()
            });
            let pairs = find_similar_from_sig_cache(
                &ir_sigs,
                &SimilarOptions {
                    min_similarity: min_similarity.clamp(0.0, 1.0),
                    min_nodes,
                    cross_lang,
                    strict_literals,
                    limit,
                    langs,
                    include_docs: !no_docs,
                    include_tests: !no_tests,
                    path_filter: resolved_paths.glob,
                    focus_paths: resolved_paths.exact,
                },
                test_paths.as_ref(),
            );
            if prof {
                let t_sim = t0.elapsed() - t_load;
                eprintln!(
                    "[profile] discover_files: {:.3}s ({} files)",
                    t_walk.as_secs_f64(),
                    files.len()
                );
                eprintln!(
                    "[profile] load_ir_signatures: {:.3}s",
                    (t_load - t_walk).as_secs_f64()
                );
                eprintln!("[profile] find_similar: {:.3}s ({} pairs)", t_sim.as_secs_f64(), pairs.len());
                eprintln!("[profile] total wall: {:.3}s", t0.elapsed().as_secs_f64());
            }
            print!("{}", render_similar(&pairs, fmt)?);
        }
    }

    Ok(())
}
