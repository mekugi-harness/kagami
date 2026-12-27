//! Profile a trusted Git checkout without including file I/O in graph timings.
use anyhow::{Context, Result, ensure};
use kagami::graph::{CodeGraph, SourceBuildOptions, dead::analyze_dead};
use kagami::walker::detect_language;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

fn main() -> Result<()> {
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("expected checkout root")?,
    );
    let list = Command::new("git")
        .current_dir(&root)
        .args(["ls-files", "-z"])
        .output()?;
    ensure!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let paths: HashSet<String> = std::str::from_utf8(&list.stdout)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect();
    let mut opts = SourceBuildOptions {
        known_paths: Some(&paths),
        ..Default::default()
    };
    let mut sources = Vec::new();
    for rel in &paths {
        let path = root.join(rel);
        if !path.is_file() || path.is_symlink() {
            continue;
        }
        if path.ends_with("Cargo.toml") {
            opts.cargo_manifests
                .insert(rel.clone(), std::fs::read_to_string(path)?);
        } else if detect_language(rel.as_ref()).is_some()
            || path.ends_with("go.mod")
            || path.ends_with("tsconfig.json")
        {
            sources.push((rel, std::fs::read(path)?));
        }
    }
    let start = Instant::now();
    let graph = CodeGraph::build_from_sources(&sources, &opts)?;
    let build = start.elapsed();
    let start = Instant::now();
    let report = analyze_dead(&graph, &Default::default());
    let dead = start.elapsed();
    println!(
        "build {build:.3?}: {} files, {} symbols, {} edges; dead {dead:.3?}: {} findings",
        graph.extracts.len(),
        graph.symbols.len(),
        graph.edges.len(),
        report.symbols.len(),
    );
    Ok(())
}
