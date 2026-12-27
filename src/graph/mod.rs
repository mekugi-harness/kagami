pub mod blast;
pub mod bridges;
pub mod dead;
pub mod markdown;
mod rust_index;
pub mod scip;
mod tsconfig;

use crate::cache::{
    CacheData, CacheStore, CachedFile, CargoManifestEntry, FileStat, GraphManifest, GraphSnapshot,
    IrManifest, IrSigCache, ManifestEntry, PARSER_VERSION, QuerySnapshot,
};
use crate::config::{MarkdownConfig, normalize_rel_path};
use crate::graph::markdown::PathExistence;
use crate::graph::rust_index::{
    CargoCrateInfo, RustTypeIndex, collect_cargo_manifest_paths, discover_cargo_crates,
    discover_cargo_crates_from_manifests, materialize_rust_trait_and_macro_edges,
};
use crate::graph::tsconfig::TsConfigIndex;
use crate::lang::{self, CancelledError, ParseControl};
use crate::model::{
    Confidence, Edge, EdgeKind, FileDocRef, FileExtract, Language, ReceiverStep, Symbol,
    SymbolKind, UnresolvedDocLink, Visibility,
};
use crate::walker::{DiscoveredFile, detect_language};
use anyhow::Result;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Join a repository-relative directory and a relative path. A parent
/// component above the repository root invalidates the whole path.
fn join_rel_path(base_dir: &str, rel: &str) -> Option<String> {
    let normalized = rel.replace('\\', "/");
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Options for building a `CodeGraph` entirely in memory via `CodeGraph::build_from_sources`
/// without reading or writing the local filesystem.
#[derive(Clone, Default)]
pub struct SourceBuildOptions<'a> {
    /// Optional `Cargo.toml` manifests keyed by repo-relative path (e.g. `"Cargo.toml"`,
    /// `"crates/foo/Cargo.toml"`) with UTF-8 TOML contents. Any `Cargo.toml` entries also
    /// included in `sources` are automatically picked up as well.
    pub cargo_manifests: HashMap<String, String>,
    /// Markdown extraction and root configuration.
    pub markdown: MarkdownConfig,
    /// Optional set of all repo-relative paths present in the virtual tree (including non-code
    /// assets and package markers like `go.mod`, `package.json`, `LICENSE`, images).
    pub known_paths: Option<&'a HashSet<String>>,
    /// Optional glob patterns for paths to ignore.
    pub extra_ignores: Option<&'a globset::GlobSet>,
    /// Optional glob patterns marking matching files' symbols as test code.
    pub test_paths: Option<&'a globset::GlobSet>,
    /// Optional cooperative cancellation flag polled during parsing and graph resolution.
    pub cancel: Option<&'a AtomicBool>,
    /// Optional per-file tree-sitter parse timeout in microseconds (`None` or `Some(0)` disables).
    pub parse_timeout_micros: Option<u64>,
}

/// Conditional interface dispatch link: when both `receiver_type_id` and `interface_id`
/// are reachable, the implementing methods in `method_ids` become reachable.
#[derive(Debug, Clone)]
pub struct InterfaceImpl {
    pub receiver_type_id: String,
    pub interface_id: String,
    pub method_ids: Vec<String>,
}

/// Interned edge deduplicator that avoids per-edge `String` clones by mapping known symbol IDs
/// to dense `u32` indices.
pub(crate) struct EdgeDedup<'a> {
    sym_to_idx: FxHashMap<&'a str, u32>,
    seen_interned: FxHashSet<(u32, u32, EdgeKind)>,
    seen_fallback: FxHashSet<(String, String, EdgeKind)>,
}

impl<'a> EdgeDedup<'a> {
    pub(crate) fn with_index(sym_to_idx: FxHashMap<&'a str, u32>, capacity: usize) -> Self {
        Self {
            sym_to_idx,
            seen_interned: FxHashSet::with_capacity_and_hasher(capacity, Default::default()),
            seen_fallback: FxHashSet::default(),
        }
    }

    pub(crate) fn new(symbols: &'a HashMap<String, Symbol>, capacity: usize) -> Self {
        let mut sym_to_idx: FxHashMap<&'a str, u32> =
            FxHashMap::with_capacity_and_hasher(symbols.len(), Default::default());
        for (i, id) in symbols.keys().enumerate() {
            sym_to_idx.insert(id.as_str(), i as u32);
        }
        Self::with_index(sym_to_idx, capacity)
    }

    #[inline]
    pub(crate) fn insert_indices(&mut self, from: u32, to: u32, kind: EdgeKind) -> bool {
        self.seen_interned.insert((from, to, kind))
    }

    #[inline]
    pub(crate) fn insert_str(&mut self, from: &str, to: &str, kind: EdgeKind) -> bool {
        if let (Some(&fi), Some(&ti)) = (self.sym_to_idx.get(from), self.sym_to_idx.get(to)) {
            self.seen_interned.insert((fi, ti, kind))
        } else {
            self.seen_fallback
                .insert((from.to_string(), to.to_string(), kind))
        }
    }
}

/// A CLI query can traverse shared field targets directly. Consumers that need
/// concrete edges, including SCIP, use the ordinary CodeGraph builders.
pub enum QueryGraph {
    Full(CodeGraph),
    Snapshot(QuerySnapshot),
}

impl QueryGraph {
    pub fn apply_test_paths(&mut self, test_paths: &globset::GlobSet) {
        match self {
            Self::Full(graph) => graph.apply_test_paths(test_paths),
            Self::Snapshot(snap) => {
                for sym in &mut snap.graph.symbols {
                    if test_paths.is_match(&sym.file) {
                        sym.is_test = true;
                    }
                }
                for anchor in &mut snap.graph.file_doc_refs {
                    if let Some(path) = snap.graph.files.get(anchor.target_file_idx as usize) {
                        anchor.target_is_test |= test_paths.is_match(path);
                    }
                }
            }
        }
    }

    pub fn blast_radius(
        &self,
        file: &str,
        symbol: &str,
        opts: &blast::BlastOptions,
    ) -> Result<blast::BlastRadiusReport> {
        match self {
            Self::Full(graph) => blast::analyze_blast_radius(graph, file, symbol, opts),
            Self::Snapshot(snap) => {
                blast::analyze_grouped_snapshot(&snap.graph, &snap.field_groups, file, symbol, opts)
            }
        }
    }

    /// Explain one symbol using the same compact traversal as a cached dead query.
    pub fn explain_dead(
        &self,
        file: &str,
        symbol: &str,
        opts: &dead::DeadOptions,
    ) -> Result<dead::DeadExplanation> {
        let compact;
        let (graph, groups) = match self {
            Self::Snapshot(snapshot) => (&snapshot.graph, snapshot.field_groups.as_slice()),
            Self::Full(graph) => {
                compact = graph
                    .snapshot([0; 32])
                    .ok_or_else(|| anyhow::anyhow!("unindexed graph endpoint"))?;
                (&compact, &[][..])
            }
        };
        dead::explain_snapshot(graph, groups, file, symbol, opts)
    }

    pub fn dead(&self, opts: &dead::DeadOptions) -> dead::DeadReport {
        match self {
            Self::Full(graph) => dead::analyze_dead(graph, opts),
            Self::Snapshot(snap) => {
                dead::analyze_grouped_snapshot(&snap.graph, &snap.field_groups, opts)
            }
        }
    }
}

#[derive(Default)]
struct FieldGroups {
    targets: Vec<Vec<String>>,
    // Position in the ordered edge stream and index in targets.
    reads: Vec<(usize, usize)>,
}

enum GraphBuild {
    WithExtracts,
    WholeRepo,
    Scoped,
}

pub struct CodeGraph {
    pub extracts: Vec<FileExtract>,
    pub symbols: HashMap<String, Symbol>,
    pub edges: Vec<Edge>,
    pub outgoing: HashMap<String, Vec<usize>>,
    pub incoming: HashMap<String, Vec<usize>>,
    pub interface_impls: Vec<InterfaceImpl>,
    pub unresolved_doc_links: Vec<UnresolvedDocLink>,
    /// File anchors for Markdown links and Rust includes of indexed code.
    pub file_doc_refs: Vec<FileDocRef>,
    pub watched_paths: Vec<(String, bool)>,
    pub go_build_tagged_files: HashSet<String>,
}

impl CodeGraph {
    fn snapshot(&self, fingerprint: [u8; 32]) -> Option<GraphSnapshot> {
        GraphSnapshot::from_graph_parts(
            fingerprint,
            &self.symbols,
            &self.edges,
            &self.interface_impls,
            &self.unresolved_doc_links,
            &self.file_doc_refs,
            &self.go_build_tagged_files,
        )
    }

    pub fn build(root: &Path, files: &[DiscoveredFile], use_cache: bool) -> Result<Self> {
        Self::build_with_config(root, files, use_cache, &MarkdownConfig::default())
    }

    pub fn build_with_config(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<Self> {
        Self::build_internal(root, files, use_cache, GraphBuild::WithExtracts, md_cfg)
    }

    /// Build the graph for commands that only need symbols/edges/interface_impls (e.g. `dead`,
    /// `blast-radius`), allowing a fast warm load directly from `graph.bin` without
    /// deserializing raw per-file extracts or IR.
    pub fn build_for_graph(root: &Path, files: &[DiscoveredFile], use_cache: bool) -> Result<Self> {
        Self::build_for_graph_with_config(root, files, use_cache, &MarkdownConfig::default())
    }

    pub fn build_for_graph_with_config(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<Self> {
        Self::build_internal(root, files, use_cache, GraphBuild::WholeRepo, md_cfg)
    }

    /// Build a path-scoped graph without using the whole-repo snapshot.
    /// Git checkouts use shared per-file extracts directly, bypassing `cache.bin`.
    pub fn build_for_scoped_graph(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
    ) -> Result<Self> {
        Self::build_for_scoped_graph_with_config(root, files, use_cache, &MarkdownConfig::default())
    }

    pub fn build_for_scoped_graph_with_config(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<Self> {
        Self::build_internal(root, files, use_cache, GraphBuild::Scoped, md_cfg)
    }

    /// Attempt to load the compact cached `GraphSnapshot` directly without hydrating a full
    /// `CodeGraph` (zero per-edge String allocations). Returns `None` on cache miss.
    pub fn try_load_cached_snapshot(
        root: &Path,
        files: &[DiscoveredFile],
    ) -> Option<GraphSnapshot> {
        Self::try_load_cached_snapshot_with_config(root, files, &MarkdownConfig::default())
    }

    pub fn try_load_cached_snapshot_with_config(
        root: &Path,
        files: &[DiscoveredFile],
        md_cfg: &MarkdownConfig,
    ) -> Option<GraphSnapshot> {
        let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
        let t0 = std::time::Instant::now();
        let store = CacheStore::new(root);
        let cargo_paths = collect_repo_manifest_paths(root, files);
        let md_fp = md_cfg.fingerprint_bytes();
        try_load_validated_snapshot(&store, root, files, &cargo_paths, &md_fp, prof, t0)
            .map(QuerySnapshot::expand)
    }

    /// Load precomputed IR signatures for `kagami similar` without building a `CodeGraph` or
    /// discovering Cargo crates. On a warm cache hit, validates `ir_manifest.bin` and loads the
    /// compact `ir_sig.bin` directly without reading `cache.bin` or raw `IrNode` trees.
    pub fn load_ir_signatures_with_config(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        strict_literals: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<IrSigCache> {
        let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
        let t0 = std::time::Instant::now();
        let store = CacheStore::new(root);
        let md_fp = md_cfg.fingerprint_bytes();

        if use_cache
            && let Some(sig) =
                try_load_validated_ir_sig(&store, files, &md_fp, strict_literals, prof, t0)
        {
            return Ok(sig);
        }

        let mut prev_cache = if use_cache {
            store.load()
        } else {
            CacheData {
                version: PARSER_VERSION,
                md_fp: [0u8; 32],
                files: HashMap::new(),
            }
        };
        let t_load = t0.elapsed();

        enum IrCacheProbe {
            HitUnchanged {
                idx: usize,
            },
            HitStatUpdated {
                idx: usize,
                stat: FileStat,
            },
            Loaded {
                idx: usize,
                stat: FileStat,
                extract: FileExtract,
            },
        }

        let md_fp_hash = *blake3::hash(&md_fp).as_bytes();
        let md_fp_matches = prev_cache.md_fp == md_fp_hash;
        let probes: Vec<IrCacheProbe> = files
            .par_iter()
            .enumerate()
            .filter_map(|(idx, df)| {
                let stat = FileStat::from_path(&df.abs_path).unwrap_or_default();
                if use_cache
                    && (df.lang != Language::Markdown || md_fp_matches)
                    && let Some(cached) = prev_cache.files.get(&df.rel_path)
                    && cached.stat == stat
                    && cached.extract.lang == df.lang
                {
                    return Some(IrCacheProbe::HitUnchanged { idx });
                }
                let bytes = fs::read(&df.abs_path).ok()?;
                let hash = if df.lang == Language::Markdown {
                    let mut h = blake3::Hasher::new();
                    h.update(&bytes);
                    h.update(&md_fp);
                    h.finalize().to_hex().to_string()
                } else {
                    blake3::hash(&bytes).to_hex().to_string()
                };
                if use_cache
                    && let Some(cached) = prev_cache.files.get(&df.rel_path)
                    && cached.extract.blake3 == hash
                    && cached.extract.lang == df.lang
                {
                    if cached.stat != stat {
                        return Some(IrCacheProbe::HitStatUpdated { idx, stat });
                    }
                    return Some(IrCacheProbe::HitUnchanged { idx });
                }
                if use_cache
                    && let Some(extract) = store.load_shared_blob(&df.rel_path, df.lang, &hash)
                {
                    return Some(IrCacheProbe::Loaded { idx, stat, extract });
                }
                let src = String::from_utf8_lossy(&bytes);
                let extract =
                    lang::extract_file_with_config(&df.rel_path, df.lang, &src, hash, md_cfg)
                        .ok()?;
                if use_cache {
                    store.save_shared_blob(&extract);
                }
                Some(IrCacheProbe::Loaded { idx, stat, extract })
            })
            .collect();
        let t_parse = t0.elapsed();

        let mut active_indices: Vec<usize> = Vec::with_capacity(probes.len());
        let mut extracts: Vec<FileExtract> = Vec::with_capacity(probes.len());
        let mut manifest_entries: Vec<ManifestEntry> = if use_cache {
            Vec::with_capacity(probes.len())
        } else {
            Vec::new()
        };

        if use_cache {
            let version_changed = prev_cache.version != PARSER_VERSION;
            let md_fp_changed = prev_cache.md_fp != md_fp_hash;
            prev_cache.version = PARSER_VERSION;
            prev_cache.md_fp = md_fp_hash;

            let mut has_new_or_changed = false;
            for probe in probes {
                match probe {
                    IrCacheProbe::HitUnchanged { idx } => {
                        active_indices.push(idx);
                    }
                    IrCacheProbe::HitStatUpdated { idx, stat } => {
                        if let Some(entry) = prev_cache.files.get_mut(&files[idx].rel_path) {
                            entry.stat = stat;
                        }
                        has_new_or_changed = true;
                        active_indices.push(idx);
                    }
                    IrCacheProbe::Loaded { idx, stat, extract } => {
                        prev_cache
                            .files
                            .insert(files[idx].rel_path.clone(), CachedFile { stat, extract });
                        has_new_or_changed = true;
                        active_indices.push(idx);
                    }
                }
            }

            let prev_len = prev_cache.files.len();
            if md_fp_changed {
                let active_md: FxHashSet<&str> = active_indices
                    .iter()
                    .filter(|&&idx| files[idx].lang == Language::Markdown)
                    .map(|&idx| files[idx].rel_path.as_str())
                    .collect();
                prev_cache.files.retain(|rel, entry| {
                    entry.extract.lang != Language::Markdown || active_md.contains(rel.as_str())
                });
            }
            prev_cache.files.retain(|rel, _| root.join(rel).exists());
            let removed_stale = prev_cache.files.len() != prev_len;

            if version_changed || md_fp_changed || removed_stale || has_new_or_changed {
                store.save(&prev_cache);
            }

            for idx in active_indices {
                if let Some(cached) = prev_cache.files.remove(&files[idx].rel_path) {
                    manifest_entries.push(ManifestEntry {
                        rel_path: cached.extract.file.clone(),
                        lang: cached.extract.lang,
                        stat: cached.stat,
                        blake3: cached.extract.blake3.clone(),
                    });
                    extracts.push(cached.extract);
                }
            }
        } else {
            for probe in probes {
                if let IrCacheProbe::Loaded { extract, .. } = probe {
                    extracts.push(extract);
                }
            }
        }
        let t_save = t0.elapsed();

        let crate_roots = discover_cargo_crates(root, &extracts);
        crate::graph::rust_index::propagate_rust_cfg_test_modules(&mut extracts, &crate_roots);
        let fingerprint = compute_ir_fingerprint(&manifest_entries, &md_fp);
        let sig = crate::ir::similar::build_ir_sig_cache(&extracts, fingerprint, strict_literals);
        let t_sig = t0.elapsed();

        if use_cache {
            let manifest = IrManifest {
                version: PARSER_VERSION,
                fingerprint,
                files: manifest_entries,
            };
            store.save_ir_sig(&sig);
            store.save_ir_manifest(&manifest);
        }

        if prof {
            eprintln!("[profile]   ir cache_load: {:.3}s", t_load.as_secs_f64());
            eprintln!(
                "[profile]   ir hash_and_parse: {:.3}s",
                (t_parse - t_load).as_secs_f64()
            );
            eprintln!(
                "[profile]   ir cache_save: {:.3}s",
                (t_save - t_parse).as_secs_f64()
            );
            eprintln!(
                "[profile]   ir build_sig_cache: {:.3}s ({} funcs)",
                (t_sig - t_save).as_secs_f64(),
                sig.funcs.len()
            );
            eprintln!(
                "[profile]   ir sig_save: {:.3}s",
                (t0.elapsed() - t_sig).as_secs_f64()
            );
        }
        Ok(sig)
    }

    fn build_internal(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        build: GraphBuild,
        md_cfg: &MarkdownConfig,
    ) -> Result<Self> {
        match Self::build_query(root, files, use_cache, build, false, md_cfg)? {
            QueryGraph::Full(graph) => Ok(graph),
            QueryGraph::Snapshot(snap) => hydrate_graph(snap.expand())
                .ok_or_else(|| anyhow::anyhow!("invalid graph snapshot")),
        }
    }

    /// Build a query without materializing every ambiguous field edge.
    /// Scoped builds skip the whole-repository snapshot cache.
    pub fn build_for_query(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        scoped: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<QueryGraph> {
        let build = if scoped {
            GraphBuild::Scoped
        } else {
            GraphBuild::WholeRepo
        };
        Self::build_query(root, files, use_cache, build, true, md_cfg)
    }

    fn build_query(
        root: &Path,
        files: &[DiscoveredFile],
        use_cache: bool,
        build: GraphBuild,
        compact: bool,
        md_cfg: &MarkdownConfig,
    ) -> Result<QueryGraph> {
        let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
        let t0 = std::time::Instant::now();
        let store = CacheStore::new(root);
        let md_fp = md_cfg.fingerprint_bytes();

        let use_snapshot = use_cache && matches!(build, GraphBuild::WholeRepo);
        let cargo_paths = use_snapshot.then(|| collect_repo_manifest_paths(root, files));

        if let Some(cargo_paths) = &cargo_paths
            && let Some(snapshot) =
                try_load_validated_snapshot(&store, root, files, cargo_paths, &md_fp, prof, t0)
        {
            return Ok(QueryGraph::Snapshot(snapshot));
        }

        // Loading cache.bin decodes every file's IR, even for a single-file scope.
        // Outside Git there is no shared blob pool, so keep the checkout cache.
        let use_checkout_cache = use_cache
            && (!matches!(build, GraphBuild::Scoped) || store.shared_blobs_dir().is_none());
        let prev_cache = use_checkout_cache.then(|| store.load());
        let t_load = t0.elapsed();

        enum CacheProbe {
            /// Unchanged cache hit in `prev_cache` (zero clones).
            HitUnchanged { idx: usize },
            /// Content hash matched in `prev_cache`, but `FileStat` needs updating (zero clones).
            HitStatUpdated { idx: usize, stat: FileStat },
            /// Loaded from shared worktree blob or freshly parsed.
            Loaded {
                idx: usize,
                stat: FileStat,
                extract: FileExtract,
            },
        }

        let md_fp_hash = *blake3::hash(&md_fp).as_bytes();
        let md_fp_matches = prev_cache
            .as_ref()
            .is_some_and(|cache| cache.md_fp == md_fp_hash);
        let probes: Vec<CacheProbe> = files
            .par_iter()
            .enumerate()
            .filter_map(|(idx, df)| {
                let (cached, stat) = match &prev_cache {
                    Some(cache) => (
                        cache.files.get(&df.rel_path),
                        FileStat::from_path(&df.abs_path).unwrap_or_default(),
                    ),
                    None => (None, FileStat::default()),
                };
                if let Some(cached) = cached
                    && (df.lang != Language::Markdown || md_fp_matches)
                    && cached.stat == stat
                    && cached.extract.lang == df.lang
                {
                    return Some(CacheProbe::HitUnchanged { idx });
                }
                let bytes = fs::read(&df.abs_path).ok()?;
                let hash = if df.lang == Language::Markdown {
                    let mut h = blake3::Hasher::new();
                    h.update(&bytes);
                    h.update(&md_fp);
                    h.finalize().to_hex().to_string()
                } else {
                    blake3::hash(&bytes).to_hex().to_string()
                };
                if let Some(cached) = cached
                    && cached.extract.blake3 == hash
                    && cached.extract.lang == df.lang
                {
                    if cached.stat != stat {
                        return Some(CacheProbe::HitStatUpdated { idx, stat });
                    }
                    return Some(CacheProbe::HitUnchanged { idx });
                }
                if use_cache
                    && let Some(extract) = store.load_shared_blob(&df.rel_path, df.lang, &hash)
                {
                    return Some(CacheProbe::Loaded { idx, stat, extract });
                }
                let src = String::from_utf8_lossy(&bytes);
                let extract =
                    lang::extract_file_with_config(&df.rel_path, df.lang, &src, hash, md_cfg)
                        .ok()?;
                if use_cache {
                    store.save_shared_blob(&extract);
                }
                Some(CacheProbe::Loaded { idx, stat, extract })
            })
            .collect();
        let t_parse = t0.elapsed();

        let mut extracts: Vec<FileExtract> = Vec::with_capacity(probes.len());
        let mut manifest_entries: Vec<ManifestEntry> = if use_snapshot {
            Vec::with_capacity(probes.len())
        } else {
            Vec::new()
        };

        if let Some(mut prev_cache) = prev_cache {
            let mut active_indices = Vec::with_capacity(probes.len());
            let version_changed = prev_cache.version != PARSER_VERSION;
            let md_fp_changed = prev_cache.md_fp != md_fp_hash;
            prev_cache.version = PARSER_VERSION;
            prev_cache.md_fp = md_fp_hash;

            let mut has_new_or_changed = false;
            for probe in probes {
                match probe {
                    CacheProbe::HitUnchanged { idx } => {
                        active_indices.push(idx);
                    }
                    CacheProbe::HitStatUpdated { idx, stat } => {
                        if let Some(entry) = prev_cache.files.get_mut(&files[idx].rel_path) {
                            entry.stat = stat;
                        }
                        has_new_or_changed = true;
                        active_indices.push(idx);
                    }
                    CacheProbe::Loaded { idx, stat, extract } => {
                        prev_cache
                            .files
                            .insert(files[idx].rel_path.clone(), CachedFile { stat, extract });
                        has_new_or_changed = true;
                        active_indices.push(idx);
                    }
                }
            }

            let prev_len = prev_cache.files.len();
            if md_fp_changed {
                let active_md: FxHashSet<&str> = active_indices
                    .iter()
                    .filter(|&&idx| files[idx].lang == Language::Markdown)
                    .map(|&idx| files[idx].rel_path.as_str())
                    .collect();
                prev_cache.files.retain(|rel, entry| {
                    entry.extract.lang != Language::Markdown || active_md.contains(rel.as_str())
                });
            }
            if use_snapshot {
                let current_paths: FxHashSet<&str> = active_indices
                    .iter()
                    .map(|&idx| files[idx].rel_path.as_str())
                    .collect();
                prev_cache
                    .files
                    .retain(|rel, _| current_paths.contains(rel.as_str()));
            } else {
                prev_cache.files.retain(|rel, _| root.join(rel).exists());
            }
            let removed_stale = prev_cache.files.len() != prev_len;

            if version_changed || md_fp_changed || removed_stale || has_new_or_changed {
                store.save(&prev_cache);
            }

            // Move FileExtracts out of prev_cache without cloning a single unchanged extract.
            for idx in active_indices {
                if let Some(cached) = prev_cache.files.remove(&files[idx].rel_path) {
                    if use_snapshot {
                        manifest_entries.push(ManifestEntry {
                            rel_path: cached.extract.file.clone(),
                            lang: cached.extract.lang,
                            stat: cached.stat,
                            blake3: cached.extract.blake3.clone(),
                        });
                    }
                    extracts.push(cached.extract);
                }
            }
        } else {
            for probe in probes {
                if let CacheProbe::Loaded { extract, .. } = probe {
                    extracts.push(extract);
                }
            }
        }
        let t_save = t0.elapsed();

        let crate_roots = discover_cargo_crates(root, &extracts);
        let t_crates = t0.elapsed();
        let md_roots = md_cfg.build_roots_globset().ok().flatten();
        let mut groups = FieldGroups::default();
        let g = Self::from_extracts_internal(
            extracts,
            crate_roots,
            PathExistence::Fs(root),
            md_roots.as_ref(),
            ParseControl::default(),
            compact.then_some(&mut groups),
        )?;
        let t_graph = t0.elapsed();

        let manifest = cargo_paths.map(|cargo_paths| {
            let cargo_entries = build_cargo_manifest_entries(root, &cargo_paths);
            let fingerprint = compute_repo_fingerprint(&manifest_entries, &cargo_entries, &md_fp);
            GraphManifest {
                version: PARSER_VERSION,
                fingerprint,
                files: manifest_entries,
                cargo_manifests: cargo_entries,
                watched_paths: g.watched_paths.clone(),
            }
        });
        let grouped = !groups.reads.is_empty();
        let result = if (manifest.is_some() || grouped)
            && let Some(snap) = g.snapshot(manifest.as_ref().map_or([0; 32], |m| m.fingerprint))
        {
            let snapshot = QuerySnapshot::new(snap, groups.targets, groups.reads);
            if let Some(manifest) = manifest {
                store.save_query_snapshot(&snapshot);
                store.save_manifest(&manifest);
            }
            if grouped {
                QueryGraph::Snapshot(snapshot)
            } else {
                QueryGraph::Full(g)
            }
        } else if grouped {
            anyhow::bail!("unindexed graph endpoint");
        } else {
            QueryGraph::Full(g)
        };

        if prof {
            eprintln!("[profile]   cache_load: {:.3}s", t_load.as_secs_f64());
            eprintln!(
                "[profile]   hash_and_parse: {:.3}s",
                (t_parse - t_load).as_secs_f64()
            );
            eprintln!(
                "[profile]   cache_save: {:.3}s",
                (t_save - t_parse).as_secs_f64()
            );
            eprintln!(
                "[profile]   discover_cargo_crates: {:.3}s",
                (t_crates - t_save).as_secs_f64()
            );
            eprintln!(
                "[profile]   from_extracts_with_crates: {:.3}s",
                (t_graph - t_crates).as_secs_f64()
            );
            eprintln!(
                "[profile]   graph_cache_save: {:.3}s",
                (t0.elapsed() - t_graph).as_secs_f64()
            );
        }
        Ok(result)
    }

    pub fn apply_test_paths(&mut self, test_paths: &globset::GlobSet) {
        for sym in self.symbols.values_mut() {
            if test_paths.is_match(&sym.file) {
                sym.is_test = true;
            }
        }
        for anchor in &mut self.file_doc_refs {
            anchor.target_is_test |= test_paths.is_match(&anchor.target_file);
        }
        for ext in &mut self.extracts {
            if test_paths.is_match(&ext.file) {
                ext.is_test_file = true;
                for func in &mut ext.ir_funcs {
                    func.is_test = true;
                }
            }
        }
    }

    /// Build a `CodeGraph` entirely from in-memory `(rel_path, bytes)` sources with zero
    /// filesystem reads or writes (no `.kagami/` cache side effects).
    pub fn build_from_sources<'a, S, B>(
        sources: &'a [(S, B)],
        opts: &SourceBuildOptions<'a>,
    ) -> Result<Self>
    where
        S: AsRef<str> + Sync,
        B: AsRef<[u8]> + Sync,
    {
        let control = ParseControl {
            cancel: opts.cancel,
            parse_timeout_micros: opts.parse_timeout_micros,
        };
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }

        let md_roots = opts.markdown.build_roots_globset()?;
        let md_fp = opts.markdown.fingerprint_bytes();

        let mut merged_manifests: HashMap<String, String> =
            HashMap::with_capacity(opts.cargo_manifests.len());
        for (rel, content) in &opts.cargo_manifests {
            merged_manifests.insert(normalize_rel_path(rel), content.clone());
        }
        let mut virtual_text_files: HashMap<String, String> = HashMap::new();

        let mut virtual_paths: HashSet<String> = HashSet::with_capacity(
            sources.len() + merged_manifests.len() + opts.known_paths.map_or(0, HashSet::len),
        );
        let mut virtual_files: HashSet<String> = HashSet::with_capacity(
            sources.len() + merged_manifests.len() + opts.known_paths.map_or(0, HashSet::len),
        );
        let mut insert_virtual_path = |raw: &str| {
            let norm = normalize_rel_path(raw);
            let is_explicit_dir = norm.ends_with('/');
            let trimmed = norm.trim_end_matches('/');
            if trimmed.is_empty() {
                return;
            }
            if !is_explicit_dir {
                virtual_files.insert(trimmed.to_string());
            }
            virtual_paths.insert(trimmed.to_string());
            let mut parent = trimmed;
            while let Some((dir, _)) = parent.rsplit_once('/') {
                if !virtual_paths.insert(dir.to_string()) {
                    break;
                }
                parent = dir;
            }
        };

        for rel in merged_manifests.keys() {
            insert_virtual_path(rel);
        }
        if let Some(known) = opts.known_paths {
            for rel in known {
                insert_virtual_path(rel);
            }
        }

        struct WorkItem<'b> {
            rel_path: String,
            lang: Language,
            bytes: &'b [u8],
        }

        let mut work: Vec<WorkItem<'a>> = Vec::with_capacity(sources.len());
        for (rel, bytes) in sources {
            if control.is_cancelled() {
                return Err(CancelledError.into());
            }
            let norm = normalize_rel_path(rel.as_ref());
            let trimmed = norm.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            insert_virtual_path(trimmed);
            let raw_bytes = bytes.as_ref();
            if (trimmed == "Cargo.toml" || trimmed.ends_with("/Cargo.toml"))
                && !merged_manifests.contains_key(trimmed)
                && let Ok(text) = std::str::from_utf8(raw_bytes)
            {
                merged_manifests.insert(trimmed.to_string(), text.to_string());
            }
            if (trimmed == "go.mod" || trimmed.ends_with("/go.mod"))
                && !virtual_text_files.contains_key(trimmed)
                && let Ok(text) = std::str::from_utf8(raw_bytes)
            {
                virtual_text_files.insert(trimmed.to_string(), text.to_string());
            }
            if (trimmed.ends_with(".json") || trimmed.ends_with(".jsonc"))
                && !virtual_text_files.contains_key(trimmed)
                && let Ok(text) = std::str::from_utf8(raw_bytes)
            {
                virtual_text_files.insert(trimmed.to_string(), text.to_string());
            }
            if let Some(ignores) = opts.extra_ignores
                && ignores.is_match(trimmed)
            {
                continue;
            }
            if let Some(lang) = detect_language(Path::new(trimmed)) {
                work.push(WorkItem {
                    rel_path: trimmed.to_string(),
                    lang,
                    bytes: raw_bytes,
                });
            }
        }
        work.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let parsed: Result<Vec<Option<FileExtract>>> = work
            .par_iter()
            .map(|item| {
                if control.is_cancelled() {
                    return Err(CancelledError.into());
                }
                let hash = if item.lang == Language::Markdown {
                    let mut h = blake3::Hasher::new();
                    h.update(item.bytes);
                    h.update(&md_fp);
                    h.finalize().to_hex().to_string()
                } else {
                    blake3::hash(item.bytes).to_hex().to_string()
                };
                let src = String::from_utf8_lossy(item.bytes);
                match lang::extract_file_with_options(
                    &item.rel_path,
                    item.lang,
                    &src,
                    hash,
                    &opts.markdown,
                    control,
                ) {
                    Ok(extract) => Ok(Some(extract)),
                    Err(err) if err.is::<CancelledError>() || control.is_cancelled() => {
                        Err(CancelledError.into())
                    }
                    Err(_) => Ok(None),
                }
            })
            .collect();
        let extracts: Vec<FileExtract> = parsed?.into_iter().flatten().collect();

        if control.is_cancelled() {
            return Err(CancelledError.into());
        }

        let crate_roots = discover_cargo_crates_from_manifests(&merged_manifests, &extracts);
        let mut graph = Self::from_extracts_internal(
            extracts,
            crate_roots,
            PathExistence::Virtual {
                paths: &virtual_paths,
                files: &virtual_files,
                text_files: &virtual_text_files,
            },
            md_roots.as_ref(),
            control,
            None,
        )?;
        if let Some(tp) = opts.test_paths {
            graph.apply_test_paths(tp);
        }
        Ok(graph)
    }

    pub fn from_extracts(extracts: Vec<FileExtract>) -> Self {
        Self::from_extracts_full(extracts, HashMap::new(), None, None)
    }

    pub fn from_extracts_with_crates(
        extracts: Vec<FileExtract>,
        crate_roots: HashMap<String, CargoCrateInfo>,
    ) -> Self {
        Self::from_extracts_full(extracts, crate_roots, None, None)
    }

    pub fn from_extracts_full(
        extracts: Vec<FileExtract>,
        crate_roots: HashMap<String, CargoCrateInfo>,
        root: Option<&Path>,
        md_extra_roots: Option<&globset::GlobSet>,
    ) -> Self {
        let path_check = match root {
            Some(r) => PathExistence::Fs(r),
            None => PathExistence::None,
        };
        Self::from_extracts_internal(
            extracts,
            crate_roots,
            path_check,
            md_extra_roots,
            ParseControl::default(),
            None,
        )
        .expect("from_extracts_internal is infallible without cancellation")
    }

    fn from_extracts_internal(
        mut extracts: Vec<FileExtract>,
        crate_roots: HashMap<String, CargoCrateInfo>,
        path_check: PathExistence<'_>,
        md_extra_roots: Option<&globset::GlobSet>,
        control: ParseControl<'_>,
        mut field_groups: Option<&mut FieldGroups>,
    ) -> Result<Self> {
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let prof = std::env::var_os("KAGAMI_PROFILE").is_some();
        let t0 = std::time::Instant::now();
        crate::graph::rust_index::propagate_rust_cfg_test_modules(&mut extracts, &crate_roots);
        let total_syms: usize = extracts.iter().map(|e| e.symbols.len()).sum();
        let mut symbols: HashMap<String, Symbol> = HashMap::with_capacity(total_syms);
        let mut known_files: HashSet<&str> = HashSet::with_capacity(extracts.len());
        let mut by_file_name: HashMap<(&str, &str), String> =
            HashMap::with_capacity(total_syms * 2);
        let mut by_file_method_name: HashMap<(&str, &str), Option<String>> = HashMap::new();
        let mut by_pkg_name: HashMap<(Language, &str, &str), Vec<String>> =
            HashMap::with_capacity(total_syms);
        let mut by_lang_name: HashMap<(Language, &str), Vec<String>> =
            HashMap::with_capacity(total_syms);
        let mut by_lang_qname: HashMap<(Language, &str), Vec<String>> =
            HashMap::with_capacity(total_syms);

        // Resolve Go //go:linkname directives whose local declaration lives in another file of the same package.
        let has_cross_file_linkname = extracts.iter().any(|e| {
            e.lang == Language::Go
                && e.refs
                    .iter()
                    .any(|r| r.from_symbol_id.starts_with("go:linkname_local:"))
        });
        if has_cross_file_linkname {
            let mut go_pkg_non_methods: HashMap<(String, String), String> = HashMap::new();
            let mut go_pkg_qnames: HashMap<(String, String), String> = HashMap::new();
            for ext in &extracts {
                if ext.lang != Language::Go {
                    continue;
                }
                for sym in &ext.symbols {
                    if sym.kind != SymbolKind::Method {
                        go_pkg_non_methods
                            .entry((sym.package_or_module.clone(), sym.name.clone()))
                            .or_insert_with(|| sym.id.clone());
                    }
                    go_pkg_qnames
                        .entry((sym.package_or_module.clone(), sym.qualified_name.clone()))
                        .or_insert_with(|| sym.id.clone());
                }
            }
            for ext in &mut extracts {
                if ext.lang != Language::Go {
                    continue;
                }
                for r in &mut ext.refs {
                    if let Some(local_name) = r.from_symbol_id.strip_prefix("go:linkname_local:") {
                        let key = (ext.package_or_module.clone(), local_name.to_string());
                        if let Some(resolved_id) =
                            go_pkg_non_methods.get(&key).or_else(|| go_pkg_qnames.get(&key))
                        {
                            r.from_symbol_id = resolved_id.clone();
                        }
                    }
                }
            }
        }

        for ext in &extracts {
            known_files.insert(ext.file.as_str());
            for sym in &ext.symbols {
                symbols.insert(sym.id.clone(), sym.clone());
            }
        }
        let mut watched_paths =
            markdown::mark_markdown_roots_with_paths(path_check, &mut symbols, md_extra_roots);
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let tsconfig_index = TsConfigIndex::build(&extracts, path_check, &mut watched_paths);
        let mut seen_go_mod_watched: HashSet<String> =
            watched_paths.iter().map(|(p, _)| p.clone()).collect();
        let module_roots = markdown::discover_go_modules(
            path_check,
            &extracts,
            &mut watched_paths,
            &mut seen_go_mod_watched,
        );

        let mut go_modules = HashMap::new();
        for ext in extracts.iter().filter(|e| e.lang == Language::Go) {
            let dir = ext.file.rsplit_once('/').map_or("", |(d, _)| d);
            go_modules
                .entry(dir)
                .or_insert_with(|| go_package_path(dir, &module_roots));
        }

        let mut native_qnames = PhpSwiftIndex::default();
        for ext in &extracts {
            for sym in &ext.symbols {
                if matches!(sym.lang, Language::Php | Language::Swift) {
                    native_qnames.add(sym, ext);
                }
                if matches!(sym.kind, SymbolKind::Field | SymbolKind::Variant) {
                    continue;
                }
                if sym.kind == SymbolKind::Method {
                    by_file_method_name
                        .entry((ext.file.as_str(), sym.name.as_str()))
                        .and_modify(|slot| {
                            if slot.as_deref() != Some(sym.id.as_str()) {
                                *slot = None;
                            }
                        })
                        .or_insert_with(|| Some(sym.id.clone()));
                }
                by_file_name
                    .entry((ext.file.as_str(), sym.name.as_str()))
                    .and_modify(|existing_id| {
                        if sym.kind != SymbolKind::Method
                            && symbols
                                .get(existing_id.as_str())
                                .is_some_and(|s| s.kind == SymbolKind::Method)
                        {
                            *existing_id = sym.id.clone();
                        }
                    })
                    .or_insert_with(|| sym.id.clone());
                by_file_name
                    .entry((ext.file.as_str(), sym.qualified_name.as_str()))
                    .and_modify(|existing_id| {
                        if sym.kind != SymbolKind::Method
                            && symbols
                                .get(existing_id.as_str())
                                .is_some_and(|s| s.kind == SymbolKind::Method)
                        {
                            *existing_id = sym.id.clone();
                        }
                    })
                    .or_insert_with(|| sym.id.clone());
                if !sym.package_or_module.is_empty() {
                    by_pkg_name
                        .entry((sym.lang, sym.package_or_module.as_str(), sym.name.as_str()))
                        .or_default()
                        .push(sym.id.clone());
                    if let Some((_, short_pkg)) = sym.package_or_module.rsplit_once("::") {
                        by_pkg_name
                            .entry((sym.lang, short_pkg, sym.name.as_str()))
                            .or_default()
                            .push(sym.id.clone());
                    }
                }
                by_lang_name
                    .entry((sym.lang, sym.name.as_str()))
                    .or_default()
                    .push(sym.id.clone());
                by_lang_qname
                    .entry((sym.lang, sym.qualified_name.as_str()))
                    .or_default()
                    .push(sym.id.clone());
                if sym.lang == Language::Svelte {
                    by_lang_name
                        .entry((Language::TypeScript, sym.name.as_str()))
                        .or_default()
                        .push(sym.id.clone());
                } else if sym.lang == Language::TypeScript || sym.lang == Language::JavaScript {
                    by_lang_name
                        .entry((Language::Svelte, sym.name.as_str()))
                        .or_default()
                        .push(sym.id.clone());
                }
            }
        }
        let t_symmaps = t0.elapsed();

        let go_index = GoTypeIndex::build(&go_modules, &extracts, &symbols, &by_pkg_name);
        let t_go = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let rust_crate_src_dirs: HashMap<String, (String, String)> = crate_roots
            .iter()
            .map(|(k, v)| (k.clone(), (v.src_dir.clone(), v.lib_file.clone())))
            .collect();
        let rust_index = RustTypeIndex::build(&extracts, &symbols, crate_roots);
        let t_rust = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let ts_index = TsClassIndex::build(&extracts, &known_files, &symbols, &tsconfig_index);
        let t_ts = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let ts_star_reexports: HashMap<&str, &[String]> = extracts
            .iter()
            .filter(|e| !e.ts_star_reexports.is_empty())
            .map(|e| (e.file.as_str(), e.ts_star_reexports.as_slice()))
            .collect();

        // Intern all symbol IDs to dense u32 indices for zero-clone resolution & edge dedup.
        let mut sym_ids: Vec<&str> = Vec::with_capacity(symbols.len());
        let mut sym_langs: Vec<Language> = Vec::with_capacity(symbols.len());
        let mut sym_to_idx: FxHashMap<&str, u32> =
            FxHashMap::with_capacity_and_hasher(symbols.len(), Default::default());
        for (id, sym) in &symbols {
            let idx = sym_ids.len() as u32;
            sym_to_idx.insert(id.as_str(), idx);
            sym_ids.push(id.as_str());
            sym_langs.push(sym.lang);
        }

        struct RawResolvedEdge<'a> {
            group: Option<&'a [String]>,
            from_idx: u32,
            to_idx: u32,
            kind: EdgeKind,
            confidence: Confidence,
            file_idx: u32,
            line: u32,
            cross_lang: bool,
        }

        let per_file_edges_res: Result<Vec<Vec<RawResolvedEdge>>> = extracts
            .par_iter()
            .enumerate()
            .map(|(file_idx, ext)| {
                if control.is_cancelled() {
                    return Err(CancelledError.into());
                }
                let alias_map = crate::lang::go::build_import_alias_map(&ext.imports);
                let mut rel_import_paths: HashSet<String> = HashSet::new();
                for imp in &ext.imports {
                    if matches!(
                        ext.lang,
                        Language::TypeScript | Language::JavaScript | Language::Svelte
                    ) {
                        if let Some(resolved) =
                            crate::lang::ts_js::resolve_relative_path(&ext.file, imp)
                        {
                            rel_import_paths.insert(resolved);
                        }
                    }
                }

                let mut qbuf = String::with_capacity(64);
                let mut mod_spec_cache: FxHashMap<String, Option<String>> = FxHashMap::default();
                let mut local_edges: Vec<RawResolvedEdge> = Vec::new();
                let mut seen_refs = FxHashSet::default();
                let mut last_from: (&str, Option<u32>) = ("", None);
                for (ref_idx, r) in ext.refs.iter().enumerate() {
                    if ref_idx & 63 == 0 && control.is_cancelled() {
                        return Err(CancelledError.into());
                    }
                    let from_idx = if last_from.0 == r.from_symbol_id.as_str() {
                        match last_from.1 {
                            Some(i) => i,
                            None => continue,
                        }
                    } else {
                        let looked = sym_to_idx.get(r.from_symbol_id.as_str()).copied();
                        last_from = (r.from_symbol_id.as_str(), looked);
                        match looked {
                            Some(i) => i,
                            None => continue,
                        }
                    };
                    // Edge dedup keeps the first line. Resolve identical inputs once
                    // per file, without merging shadowed receivers or distinct callers.
                    if !seen_refs.insert((
                        from_idx,
                        r.kind,
                        r.target_name.as_str(),
                        r.qualifier.as_deref(),
                        r.receiver_chain.as_deref(),
                    )) {
                        continue;
                    }
                    let resolved = if ext.lang == Language::Rust && r.kind == EdgeKind::FieldRead {
                        if let Some(hits) = resolve_typed_field(
                            ext,
                            r,
                            &symbols,
                            &by_file_name,
                            &by_pkg_name,
                            &rust_index,
                        ) {
                            hits
                        } else {
                            let fields = rust_index.lookup_fields_in_crate(
                                &ext.file,
                                &ext.package_or_module,
                                &r.target_name,
                                symbols[&r.from_symbol_id].is_test,
                            );
                            // Keep one reference to the bucket through parallel
                            // resolution, even for consumers needing all pairs.
                            if let Some(first) = fields.first() {
                                local_edges.push(RawResolvedEdge {
                                    group: (fields.len() > 1).then_some(fields),
                                    from_idx,
                                    to_idx: sym_to_idx[first.as_str()],
                                    kind: r.kind,
                                    confidence: Confidence::Heuristic,
                                    file_idx: file_idx as u32,
                                    line: r.line as u32,
                                    cross_lang: false,
                                });
                            }
                            continue;
                        }
                    } else {
                        resolve_ref(
                            ext,
                            r,
                            &alias_map,
                            &rel_import_paths,
                            &known_files,
                            &symbols,
                            &by_file_name,
                            &by_file_method_name,
                            &by_pkg_name,
                            &by_lang_name,
                            &by_lang_qname,
                            &native_qnames,
                            &go_index,
                            &rust_index,
                            &ts_index,
                            &ts_star_reexports,
                            &go_modules,
                            &tsconfig_index,
                            &mut mod_spec_cache,
                            &mut qbuf,
                        )
                    };
                    let resolved = if ext.lang == Language::Rust && r.kind == EdgeKind::Calls {
                        rust_index.expand_cfg_siblings(resolved)
                    } else {
                        resolved
                    };
                    let is_go_linkname = ext.lang == Language::Go
                        && r.qualifier
                            .as_deref()
                            .is_some_and(|q| q.starts_with("go:linkname:"));
                    for (target_id, conf) in resolved {
                        let Some(&to_idx) = sym_to_idx.get(target_id.as_str()) else {
                            continue;
                        };
                        if to_idx == from_idx {
                            continue;
                        }
                        let cross_lang = sym_langs[to_idx as usize] != ext.lang;
                        local_edges.push(RawResolvedEdge {
                            group: None,
                            from_idx,
                            to_idx,
                            kind: r.kind,
                            confidence: conf,
                            file_idx: file_idx as u32,
                            line: r.line as u32,
                            cross_lang,
                        });
                        if is_go_linkname {
                            local_edges.push(RawResolvedEdge {
                                group: None,
                                from_idx: to_idx,
                                to_idx: from_idx,
                                kind: r.kind,
                                confidence: conf,
                                file_idx: file_idx as u32,
                                line: r.line as u32,
                                cross_lang,
                            });
                        }
                    }
                }
                Ok(local_edges)
            })
            .collect();
        let per_file_edges = per_file_edges_res?;

        if control.is_cancelled() {
            return Err(CancelledError.into());
        }

        let total_raw_edges: usize = per_file_edges.iter().map(Vec::len).sum();
        let mut edges: Vec<Edge> = Vec::with_capacity(total_raw_edges);
        let mut seen = EdgeDedup::with_index(sym_to_idx, total_raw_edges);
        let mut group_ids = FxHashMap::default();
        let mut seen_reads = FxHashSet::default();
        for file_edges in per_file_edges {
            for re in file_edges {
                let mut emit = |to_idx: u32| {
                    edges.push(Edge {
                        from: sym_ids[re.from_idx as usize].to_string(),
                        to: sym_ids[to_idx as usize].to_string(),
                        kind: re.kind,
                        confidence: re.confidence,
                        file: extracts[re.file_idx as usize].file.clone(),
                        line: re.line as usize,
                        cross_lang: re.cross_lang,
                        via_bridge: None,
                    });
                };
                if let Some(fields) = re.group {
                    // A field belongs to one crate/name bucket. Its production
                    // list is a subset of its test-visible list.
                    let key = (re.to_idx, fields.len());
                    if !seen_reads.insert((re.from_idx, key)) {
                        continue;
                    }
                    if let Some(groups) = field_groups.as_deref_mut() {
                        let id = *group_ids.entry(key).or_insert_with(|| {
                            groups.targets.push(fields.to_vec());
                            groups.targets.len() - 1
                        });
                        // The representative only lives until snapshot conversion.
                        emit(re.to_idx);
                        groups.reads.push((edges.len() - 1, id));
                    } else {
                        for field in fields {
                            let to_idx = seen.sym_to_idx[field.as_str()];
                            if to_idx != re.from_idx
                                && seen.insert_indices(re.from_idx, to_idx, re.kind)
                            {
                                emit(to_idx);
                            }
                        }
                    }
                } else if re.from_idx != re.to_idx
                    && seen.insert_indices(re.from_idx, re.to_idx, re.kind)
                {
                    emit(re.to_idx);
                }
            }
        }
        let t_resolve = t0.elapsed();

        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        bridges::materialize_bridges(&extracts, &symbols, &mut edges);
        materialize_wails_bindings(
            &extracts,
            &go_index,
            &symbols,
            &by_pkg_name,
            &known_files,
            &tsconfig_index,
            &mut edges,
            &mut seen,
        );
        let t_bridges = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let mut interface_impls = materialize_go_interface_edges(
            &go_index,
            &symbols,
            &by_pkg_name,
            &mut edges,
            &mut seen,
        );
        materialize_go_blank_var_assertion_edges(
            &extracts,
            &go_index,
            &symbols,
            &by_pkg_name,
            &mut edges,
            &mut seen,
        );
        let t_go_iface = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        interface_impls.extend(materialize_rust_trait_and_macro_edges(
            &extracts,
            &rust_index,
            &symbols,
            &by_file_name,
            &by_pkg_name,
            &by_lang_name,
            &mut edges,
            &mut seen,
        ));
        let t_rust_trait = t0.elapsed();
        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let md_res = markdown::resolve_markdown_graph_with_paths(
            path_check,
            &extracts,
            &known_files,
            &symbols,
            &by_file_name,
            &by_lang_name,
            &by_lang_qname,
            &rust_crate_src_dirs,
            Some(&module_roots),
            &mut edges,
            &mut seen,
        );
        let t_markdown = t0.elapsed();
        watched_paths.extend(md_res.watched_paths);
        watched_paths.sort();
        watched_paths.dedup();

        if control.is_cancelled() {
            return Err(CancelledError.into());
        }
        let (outgoing, incoming) = if field_groups.as_ref().is_some_and(|g| !g.reads.is_empty()) {
            Default::default()
        } else {
            build_adjacency_lists(&symbols, &edges)
        };
        if prof {
            let total_refs: usize = extracts.iter().map(|e| e.refs.len()).sum();
            eprintln!(
                "[profile]     symmaps: {:.3}s ({} syms, {} refs)",
                t_symmaps.as_secs_f64(),
                symbols.len(),
                total_refs
            );
            eprintln!(
                "[profile]     GoTypeIndex::build: {:.3}s",
                (t_go - t_symmaps).as_secs_f64()
            );
            eprintln!(
                "[profile]     RustTypeIndex::build: {:.3}s",
                (t_rust - t_go).as_secs_f64()
            );
            eprintln!(
                "[profile]     TsClassIndex::build: {:.3}s",
                (t_ts - t_rust).as_secs_f64()
            );
            eprintln!(
                "[profile]     resolve_ref loop: {:.3}s ({} edges)",
                (t_resolve - t_ts).as_secs_f64(),
                edges.len()
            );
            eprintln!(
                "[profile]     materialize_bridges: {:.3}s",
                (t_bridges - t_resolve).as_secs_f64()
            );
            eprintln!(
                "[profile]     go_interface_edges: {:.3}s",
                (t_go_iface - t_bridges).as_secs_f64()
            );
            eprintln!(
                "[profile]     rust_trait_macro_edges: {:.3}s",
                (t_rust_trait - t_go_iface).as_secs_f64()
            );
            eprintln!(
                "[profile]     markdown: {:.3}s",
                (t_markdown - t_rust_trait).as_secs_f64()
            );
            eprintln!(
                "[profile]     adj_lists: {:.3}s",
                (t0.elapsed() - t_markdown).as_secs_f64()
            );
        }

        let go_build_tagged_files: HashSet<String> = extracts
            .iter()
            .filter(|ext| ext.lang == Language::Go && !ext.go_build_tags.is_empty())
            .map(|ext| ext.file.clone())
            .collect();

        Ok(Self {
            extracts,
            symbols,
            edges,
            outgoing,
            incoming,
            interface_impls,
            unresolved_doc_links: md_res.unresolved_doc_links,
            file_doc_refs: md_res.file_doc_refs,
            watched_paths,
            go_build_tagged_files,
        })
    }
}

fn collect_repo_manifest_paths(root: &Path, files: &[DiscoveredFile]) -> Vec<String> {
    let rust_rel_paths: Vec<&str> = files
        .iter()
        .filter(|f| f.lang == Language::Rust)
        .map(|f| f.rel_path.as_str())
        .collect();
    let mut paths = collect_cargo_manifest_paths(root, &rust_rel_paths);

    let mut checked_go_dirs: FxHashSet<String> = FxHashSet::default();
    for f in files {
        if f.lang != Language::Go {
            continue;
        }
        let mut dir = f
            .rel_path
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_default();
        loop {
            if !checked_go_dirs.insert(dir.clone()) {
                break;
            }
            let rel_mod = if dir.is_empty() {
                "go.mod".to_string()
            } else {
                format!("{}/go.mod", dir)
            };
            if root.join(&rel_mod).is_file() {
                paths.push(rel_mod);
            }
            if dir.is_empty() {
                break;
            }
            dir = dir
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
        }
    }

    let mut checked_ts_dirs: FxHashSet<String> = FxHashSet::default();
    for f in files {
        if !matches!(
            f.lang,
            Language::TypeScript | Language::JavaScript | Language::Svelte
        ) {
            continue;
        }
        let mut dir = f
            .rel_path
            .rsplit_once('/')
            .map(|(d, _)| d.to_string())
            .unwrap_or_default();
        loop {
            if !checked_ts_dirs.insert(dir.clone()) {
                break;
            }
            for cfg_name in ["tsconfig.json", "jsconfig.json"] {
                let rel_cfg = if dir.is_empty() {
                    cfg_name.to_string()
                } else {
                    format!("{}/{}", dir, cfg_name)
                };
                if root.join(&rel_cfg).is_file() {
                    crate::graph::tsconfig::collect_extended_tsconfig_paths(
                        root,
                        &rel_cfg,
                        &mut paths,
                    );
                    paths.push(rel_cfg);
                }
            }
            if dir.is_empty() {
                break;
            }
            dir = dir
                .rsplit_once('/')
                .map(|(parent, _)| parent.to_string())
                .unwrap_or_default();
        }
    }

    paths.sort();
    paths.dedup();
    paths
}

fn build_cargo_manifest_entries(root: &Path, cargo_paths: &[String]) -> Vec<CargoManifestEntry> {
    cargo_paths
        .par_iter()
        .filter_map(|rel| {
            let abs = root.join(rel);
            let stat = FileStat::from_path(&abs)?;
            let bytes = fs::read(&abs).ok()?;
            let blake3 = blake3::hash(&bytes).to_hex().to_string();
            Some(CargoManifestEntry {
                rel_path: rel.clone(),
                stat,
                blake3,
            })
        })
        .collect()
}

fn compute_repo_fingerprint(
    files: &[ManifestEntry],
    cargo_manifests: &[CargoManifestEntry],
    md_fp: &[u8],
) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&PARSER_VERSION.to_le_bytes());
    hasher.update(&(md_fp.len() as u64).to_le_bytes());
    hasher.update(md_fp);
    hasher.update(&(files.len() as u64).to_le_bytes());
    for f in files {
        hasher.update(f.rel_path.as_bytes());
        hasher.update(&[0u8, f.lang as u8]);
        hasher.update(f.blake3.as_bytes());
        hasher.update(&[0u8]);
    }
    hasher.update(&(cargo_manifests.len() as u64).to_le_bytes());
    for c in cargo_manifests {
        hasher.update(c.rel_path.as_bytes());
        hasher.update(&[0u8]);
        hasher.update(c.blake3.as_bytes());
        hasher.update(&[0u8]);
    }
    *hasher.finalize().as_bytes()
}

fn compute_ir_fingerprint(files: &[ManifestEntry], md_fp: &[u8]) -> [u8; 32] {
    compute_repo_fingerprint(files, &[], md_fp)
}

fn try_load_validated_ir_sig(
    store: &CacheStore,
    files: &[DiscoveredFile],
    md_fp: &[u8],
    strict_literals: bool,
    prof: bool,
    t0: std::time::Instant,
) -> Option<IrSigCache> {
    let mut manifest = store.load_ir_manifest()?;
    if manifest.files.len() != files.len() {
        return None;
    }
    let expected_fp = compute_ir_fingerprint(&manifest.files, md_fp);
    if manifest.fingerprint != expected_fp {
        return None;
    }
    for (df, entry) in files.iter().zip(manifest.files.iter()) {
        if df.rel_path != entry.rel_path || df.lang != entry.lang {
            return None;
        }
    }

    let file_checks: Option<Vec<Option<FileStat>>> = files
        .par_iter()
        .zip(manifest.files.par_iter())
        .map(|(df, entry)| {
            let cur_stat = FileStat::from_path(&df.abs_path)?;
            if cur_stat == entry.stat {
                return Some(None);
            }
            let bytes = fs::read(&df.abs_path).ok()?;
            let hash = if df.lang == Language::Markdown {
                let mut h = blake3::Hasher::new();
                h.update(&bytes);
                h.update(md_fp);
                h.finalize().to_hex().to_string()
            } else {
                blake3::hash(&bytes).to_hex().to_string()
            };
            if hash == entry.blake3 {
                Some(Some(cur_stat))
            } else {
                None
            }
        })
        .collect();
    let file_stat_updates = file_checks?;
    let t_stat = t0.elapsed();

    let sig = store.load_ir_sig()?;
    if sig.fingerprint != manifest.fingerprint || sig.strict_literals != strict_literals {
        return None;
    }
    let t_load = t0.elapsed();

    let mut manifest_dirty = false;
    for (entry, upd) in manifest.files.iter_mut().zip(file_stat_updates) {
        if let Some(new_stat) = upd {
            entry.stat = new_stat;
            manifest_dirty = true;
        }
    }
    if manifest_dirty {
        store.save_ir_manifest(&manifest);
    }

    if prof {
        eprintln!(
            "[profile]   ir_sig HIT: stat={:.3}s load={:.3}s ({} funcs, manifest_dirty={})",
            t_stat.as_secs_f64(),
            (t_load - t_stat).as_secs_f64(),
            sig.funcs.len(),
            manifest_dirty
        );
    }
    Some(sig)
}

fn hydrate_graph(snap: GraphSnapshot) -> Option<CodeGraph> {
    let parts = snap.into_graph_parts()?;
    Some(CodeGraph {
        extracts: Vec::new(),
        symbols: parts.symbols,
        edges: parts.edges,
        outgoing: parts.outgoing,
        incoming: parts.incoming,
        interface_impls: parts.interface_impls,
        unresolved_doc_links: parts.unresolved_doc_links,
        file_doc_refs: parts.file_doc_refs,
        watched_paths: Vec::new(),
        go_build_tagged_files: parts.go_build_tagged_files,
    })
}

fn try_load_validated_snapshot(
    store: &CacheStore,
    root: &Path,
    files: &[DiscoveredFile],
    cargo_paths: &[String],
    md_fp: &[u8],
    prof: bool,
    t0: std::time::Instant,
) -> Option<QuerySnapshot> {
    let mut manifest = store.load_manifest()?;
    if manifest.files.len() != files.len() || manifest.cargo_manifests.len() != cargo_paths.len() {
        return None;
    }
    let expected_fp = compute_repo_fingerprint(&manifest.files, &manifest.cargo_manifests, md_fp);
    if manifest.fingerprint != expected_fp {
        return None;
    }
    for (rel_path, existed) in &manifest.watched_paths {
        if root.join(rel_path).exists() != *existed {
            return None;
        }
    }
    for (df, entry) in files.iter().zip(manifest.files.iter()) {
        if df.rel_path != entry.rel_path || df.lang != entry.lang {
            return None;
        }
    }
    for (rel, entry) in cargo_paths.iter().zip(manifest.cargo_manifests.iter()) {
        if rel != &entry.rel_path {
            return None;
        }
    }

    // Parallel stat check with content-hash fallback when (mtime, size) changed
    let file_checks: Option<Vec<Option<FileStat>>> = files
        .par_iter()
        .zip(manifest.files.par_iter())
        .map(|(df, entry)| {
            let cur_stat = FileStat::from_path(&df.abs_path)?;
            if cur_stat == entry.stat {
                return Some(None);
            }
            let bytes = fs::read(&df.abs_path).ok()?;
            let hash = if df.lang == Language::Markdown {
                let mut h = blake3::Hasher::new();
                h.update(&bytes);
                h.update(md_fp);
                h.finalize().to_hex().to_string()
            } else {
                blake3::hash(&bytes).to_hex().to_string()
            };
            if hash == entry.blake3 {
                Some(Some(cur_stat))
            } else {
                None
            }
        })
        .collect();
    let file_stat_updates = file_checks?;

    let cargo_checks: Option<Vec<Option<FileStat>>> = cargo_paths
        .par_iter()
        .zip(manifest.cargo_manifests.par_iter())
        .map(|(rel, entry)| {
            let abs = root.join(rel);
            let cur_stat = FileStat::from_path(&abs)?;
            if cur_stat == entry.stat {
                return Some(None);
            }
            let bytes = fs::read(&abs).ok()?;
            let hash = blake3::hash(&bytes).to_hex().to_string();
            if hash == entry.blake3 {
                Some(Some(cur_stat))
            } else {
                None
            }
        })
        .collect();
    let cargo_stat_updates = cargo_checks?;
    let t_stat = t0.elapsed();

    let snap = store.load_query_snapshot()?;
    if snap.graph.fingerprint != manifest.fingerprint {
        return None;
    }
    let t_load_graph = t0.elapsed();

    let mut manifest_dirty = false;
    for (entry, upd) in manifest.files.iter_mut().zip(file_stat_updates) {
        if let Some(new_stat) = upd {
            entry.stat = new_stat;
            manifest_dirty = true;
        }
    }
    for (entry, upd) in manifest.cargo_manifests.iter_mut().zip(cargo_stat_updates) {
        if let Some(new_stat) = upd {
            entry.stat = new_stat;
            manifest_dirty = true;
        }
    }
    if manifest_dirty {
        store.save_manifest(&manifest);
    }

    if prof {
        eprintln!(
            "[profile]   graph_cache HIT: stat={:.3}s load={:.3}s (manifest_dirty={})",
            t_stat.as_secs_f64(),
            (t_load_graph - t_stat).as_secs_f64(),
            manifest_dirty
        );
    }
    Some(snap)
}

fn build_adjacency_lists(
    symbols: &HashMap<String, Symbol>,
    edges: &[Edge],
) -> (HashMap<String, Vec<usize>>, HashMap<String, Vec<usize>>) {
    let n = symbols.len();
    let mut sym_ids: Vec<&str> = Vec::with_capacity(n);
    let mut id_to_idx: FxHashMap<&str, usize> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    for id in symbols.keys() {
        id_to_idx.insert(id.as_str(), sym_ids.len());
        sym_ids.push(id.as_str());
    }
    let mut out_vecs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut in_vecs: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut outgoing: HashMap<String, Vec<usize>> = HashMap::with_capacity(n);
    let mut incoming: HashMap<String, Vec<usize>> = HashMap::with_capacity(n);
    for (idx, e) in edges.iter().enumerate() {
        if let Some(&fi) = id_to_idx.get(e.from.as_str()) {
            out_vecs[fi].push(idx);
        } else {
            outgoing.entry(e.from.clone()).or_default().push(idx);
        }
        if let Some(&ti) = id_to_idx.get(e.to.as_str()) {
            in_vecs[ti].push(idx);
        } else {
            incoming.entry(e.to.clone()).or_default().push(idx);
        }
    }
    for (i, id) in sym_ids.into_iter().enumerate() {
        if !out_vecs[i].is_empty() {
            outgoing.insert(id.to_string(), std::mem::take(&mut out_vecs[i]));
        }
        if !in_vecs[i].is_empty() {
            incoming.insert(id.to_string(), std::mem::take(&mut in_vecs[i]));
        }
    }
    (outgoing, incoming)
}

fn is_go_stdlib_interface_method(name: &str) -> bool {
    matches!(
        name,
        // error / errors
        "Error"
            | "Unwrap"
            | "Is"
            | "As"
            // fmt
            | "String"
            | "GoString"
            | "Format"
            | "Scan"
            // encoding / json / text / binary / xml / gob / yaml
            | "MarshalJSON"
            | "UnmarshalJSON"
            | "MarshalText"
            | "UnmarshalText"
            | "MarshalBinary"
            | "UnmarshalBinary"
            | "MarshalXML"
            | "UnmarshalXML"
            | "MarshalXMLAttr"
            | "UnmarshalXMLAttr"
            | "GobEncode"
            | "GobDecode"
            | "MarshalYAML"
            | "UnmarshalYAML"
            // io
            | "Read"
            | "Write"
            | "Close"
            | "ReadFrom"
            | "WriteTo"
            | "ReadAt"
            | "WriteAt"
            | "Seek"
            | "ReadByte"
            | "UnreadByte"
            | "ReadRune"
            | "UnreadRune"
            | "WriteByte"
            | "WriteString"
            // net/http
            | "ServeHTTP"
            | "RoundTrip"
            | "Flush"
            | "Hijack"
            // log/slog
            | "LogValue"
            // database/sql/driver
            | "Value"
            // github.com/rs/zerolog
            | "MarshalZerologObject"
    )
}

fn is_go_concrete_utility_embed(embed: &str, alias_map: Option<&HashMap<&str, &str>>) -> bool {
    let canonical = if let Some((pkg_alias, type_name)) = embed.split_once('.') {
        if let Some(imp_path) = alias_map.and_then(|m| m.get(pkg_alias).copied()) {
            format!("{}.{}", imp_path, type_name)
        } else {
            embed.to_string()
        }
    } else {
        embed.to_string()
    };
    matches!(
        canonical.as_str(),
        "sync.Mutex"
            | "sync.RWMutex"
            | "sync.WaitGroup"
            | "sync.Once"
            | "sync.Cond"
            | "sync.Pool"
            | "sync.Map"
            | "bytes.Buffer"
            | "strings.Builder"
            | "sync/atomic.Int32"
            | "sync/atomic.Int64"
            | "sync/atomic.Uint32"
            | "sync/atomic.Uint64"
            | "sync/atomic.Bool"
            | "sync/atomic.Value"
            | "atomic.Int32"
            | "atomic.Int64"
            | "atomic.Uint32"
            | "atomic.Uint64"
            | "atomic.Bool"
            | "atomic.Value"
            | "embed.FS"
            | "testing.T"
            | "testing.B"
            | "testing.F"
    )
}

fn resolve_go_local_type(
    modules: &HashMap<&str, Option<String>>,
    aliases: Option<&HashMap<&str, &str>>,
    owner_pkg: &str,
    type_name: &str,
    go_types_by_pkg_name: &HashMap<(&str, &str), String>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    symbols: &HashMap<String, Symbol>,
) -> Option<String> {
    if let Some((pkg_alias, base_name)) = type_name.split_once('.') {
        let imp_path = aliases?.get(pkg_alias).copied()?;
        for pkg_key in pkg_keys_for_import(imp_path, Some(pkg_alias)) {
            if let Some(ids) = by_pkg_name.get(&(Language::Go, pkg_key, base_name)) {
                for id in ids {
                    if let Some(s) = symbols.get(id)
                        && matches!(
                            s.kind,
                            SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Type
                        )
                    {
                        let dir = s.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                        if go_import_matches_dir(imp_path, dir, modules) {
                            return Some(id.clone());
                        }
                    }
                }
            }
        }
        None
    } else {
        go_types_by_pkg_name.get(&(owner_pkg, type_name)).cloned()
    }
}

struct GoInlineCall<'a> {
    line: usize,
    caller: &'a str,
    called: &'a str,
    methods: &'a [(String, crate::model::GoSignature)],
}

struct GoTypeIndex<'a> {
    modules: &'a HashMap<&'a str, Option<String>>,
    signatures: HashMap<&'a str, &'a crate::model::GoSignature>,
    inline_calls: Vec<GoInlineCall<'a>>,
    linkname_peers: HashMap<(&'a str, &'a str), Vec<&'a str>>,
    file_aliases: HashMap<&'a str, HashMap<&'a str, &'a str>>,
    go_types_by_pkg_name: HashMap<(&'a str, &'a str), String>,
    go_methods_by_type: HashMap<String, HashMap<String, String>>,
    go_test_methods_by_type: HashMap<String, HashMap<String, String>>,
    raw_embeds: HashMap<String, Vec<String>>,
    raw_struct_fields: HashMap<String, HashMap<String, String>>,
    func_return_types: HashMap<String, Vec<String>>,
    iface_method_sets: HashMap<String, HashSet<String>>,
    effective_methods_by_type: HashMap<String, HashMap<String, Option<String>>>,
}

impl<'a> GoTypeIndex<'a> {
    fn build(
        modules: &'a HashMap<&'a str, Option<String>>,
        extracts: &'a [FileExtract],
        symbols: &HashMap<String, Symbol>,
        by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    ) -> Self {
        let mut file_aliases: HashMap<&'a str, HashMap<&'a str, &'a str>> = HashMap::new();
        let mut go_types_by_pkg_name: HashMap<(&'a str, &'a str), String> = HashMap::new();
        let mut go_methods_by_type: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut go_test_methods_by_type: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut signatures = HashMap::new();
        let mut inline_calls = Vec::new();
        let mut linkname_peers: HashMap<(&str, &str), Vec<&str>> = HashMap::new();
        let mut raw_iface_methods: HashMap<String, Vec<String>> = HashMap::new();
        let mut raw_embeds: HashMap<String, Vec<String>> = HashMap::new();
        let mut raw_struct_fields: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut func_return_types: HashMap<String, Vec<String>> = HashMap::new();

        for ext in extracts {
            if ext.lang != Language::Go {
                continue;
            }
            file_aliases.insert(
                ext.file.as_str(),
                crate::lang::go::build_import_alias_map(&ext.imports),
            );
            for (id, sig) in &ext.go_method_signatures {
                signatures.insert(id.as_str(), sig);
            }
            for r in &ext.refs {
                if let Some(pkg) = r
                    .qualifier
                    .as_deref()
                    .and_then(|q| q.strip_prefix("go:linkname:"))
                {
                    linkname_peers
                        .entry((pkg, r.target_name.as_str()))
                        .or_default()
                        .push(r.from_symbol_id.as_str());
                }
                if let Some([ReceiverStep::GoInterface(methods)]) = r.receiver_chain.as_deref() {
                    inline_calls.push(GoInlineCall {
                        line: r.line,
                        caller: &r.from_symbol_id,
                        called: &r.target_name,
                        methods,
                    });
                }
            }
            for (k, v) in &ext.interface_methods {
                raw_iface_methods.insert(k.clone(), v.clone());
            }
            for (k, v) in &ext.embedded_types {
                raw_embeds.insert(k.clone(), v.clone());
            }
            for (k, v) in &ext.struct_fields {
                raw_struct_fields.insert(k.clone(), v.clone());
            }
            for (k, v) in &ext.func_return_types {
                func_return_types.insert(k.clone(), v.clone());
            }
            for sym in &ext.symbols {
                if matches!(
                    sym.kind,
                    SymbolKind::Struct | SymbolKind::Interface | SymbolKind::Type
                ) {
                    go_types_by_pkg_name
                        .entry((sym.package_or_module.as_str(), sym.name.as_str()))
                        .or_insert_with(|| sym.id.clone());
                }
            }
        }

        for sym in symbols.values() {
            if sym.lang != Language::Go || sym.kind != SymbolKind::Method {
                continue;
            }
            if let Some((recv_type, _)) = sym.qualified_name.split_once('.')
                && let Some(type_id) =
                    go_types_by_pkg_name.get(&(sym.package_or_module.as_str(), recv_type))
            {
                let type_is_test = symbols.get(type_id).map(|s| s.is_test).unwrap_or(false);
                if sym.is_test && !type_is_test {
                    go_test_methods_by_type
                        .entry(type_id.clone())
                        .or_default()
                        .insert(sym.name.clone(), sym.id.clone());
                    continue;
                }
                go_methods_by_type
                    .entry(type_id.clone())
                    .or_default()
                    .insert(sym.name.clone(), sym.id.clone());
            }
        }

        // Resolve transitive method sets for local Go interfaces (including embedded local interfaces).
        let mut iface_method_sets: HashMap<String, HashSet<String>> = HashMap::new();
        for sym in symbols.values() {
            if sym.lang != Language::Go || sym.kind != SymbolKind::Interface {
                continue;
            }
            let mut methods: HashSet<String> = HashSet::new();
            let mut visited: HashSet<String> = HashSet::new();
            let mut stack = vec![sym.id.clone()];
            while let Some(curr_id) = stack.pop() {
                if !visited.insert(curr_id.clone()) {
                    continue;
                }
                if let Some(ms) = raw_iface_methods.get(&curr_id) {
                    for m in ms {
                        methods.insert(m.clone());
                    }
                }
                if let (Some(owner), Some(embeds)) =
                    (symbols.get(&curr_id), raw_embeds.get(&curr_id))
                {
                    for emb in embeds {
                        if let Some(target_id) = resolve_go_local_type(
                            modules,
                            file_aliases.get(owner.file.as_str()),
                            &owner.package_or_module,
                            emb,
                            &go_types_by_pkg_name,
                            by_pkg_name,
                            symbols,
                        ) && symbols
                            .get(&target_id)
                            .map(|s| s.kind == SymbolKind::Interface)
                            .unwrap_or(false)
                        {
                            stack.push(target_id);
                        }
                    }
                }
            }
            if !methods.is_empty() {
                iface_method_sets.insert(sym.id.clone(), methods);
            }
        }

        // Compute effective method map per concrete Go type by BFS embedding depth:
        // shallower declarations win, same-depth conflicts are ambiguous and omitted,
        // and unambiguous promoted methods retain their declaring method symbol ID.
        #[derive(Clone, PartialEq, Eq)]
        enum PromotedMethod {
            Concrete(String),
            InterfaceOnly,
            Ambiguous,
        }
        fn merge_promoted(
            eff: &mut HashMap<String, (usize, PromotedMethod)>,
            name: &str,
            depth: usize,
            state: PromotedMethod,
        ) {
            match eff.get_mut(name) {
                None => {
                    eff.insert(name.to_string(), (depth, state));
                }
                Some((prev_depth, prev_state)) if depth < *prev_depth => {
                    *prev_depth = depth;
                    *prev_state = state;
                }
                Some((prev_depth, prev_state)) if depth == *prev_depth => {
                    *prev_state = PromotedMethod::Ambiguous;
                }
                Some(_) => {}
            }
        }
        let mut effective_methods_by_type: HashMap<String, HashMap<String, Option<String>>> =
            HashMap::new();
        let concrete_type_ids: Vec<String> = symbols
            .values()
            .filter(|s| {
                s.lang == Language::Go
                    && matches!(s.kind, SymbolKind::Struct | SymbolKind::Type)
                    && (go_methods_by_type.contains_key(&s.id) || raw_embeds.contains_key(&s.id))
            })
            .map(|s| s.id.clone())
            .collect();
        for type_id in &concrete_type_ids {
            let root_pkg = symbols
                .get(type_id)
                .map(|s| s.package_or_module.as_str())
                .unwrap_or("");
            let mut eff: HashMap<String, (usize, PromotedMethod)> = HashMap::new();
            let mut visit_state: HashMap<String, (usize, usize)> = HashMap::new();
            let mut queue: std::collections::VecDeque<(String, usize)> =
                std::collections::VecDeque::from([(type_id.clone(), 0usize)]);
            while let Some((curr_id, depth)) = queue.pop_front() {
                let entry = visit_state.entry(curr_id.clone()).or_insert((depth, 0));
                if depth > entry.0 || entry.1 >= 2 {
                    continue;
                }
                entry.1 += 1;
                if let Some(ms) = go_methods_by_type.get(&curr_id) {
                    for (m_name, m_id) in ms {
                        merge_promoted(
                            &mut eff,
                            m_name,
                            depth,
                            PromotedMethod::Concrete(m_id.clone()),
                        );
                    }
                }
                // Struct fields share Go's selector namespace with methods, so a field at
                // shallower or equal embedding depth shadows any deeper promoted method.
                // Unexported fields from a foreign package are in a distinct namespace.
                if let Some(fields) = raw_struct_fields.get(&curr_id) {
                    let curr_pkg = symbols
                        .get(&curr_id)
                        .map(|s| s.package_or_module.as_str())
                        .unwrap_or("");
                    for f_name in fields.keys() {
                        let is_exported = f_name
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_uppercase());
                        if is_exported || curr_pkg == root_pkg {
                            merge_promoted(&mut eff, f_name, depth, PromotedMethod::Ambiguous);
                        }
                    }
                }
                if let (Some(owner), Some(embeds)) =
                    (symbols.get(&curr_id), raw_embeds.get(&curr_id))
                {
                    for emb in embeds {
                        if let Some(target_id) = resolve_go_local_type(
                            modules,
                            file_aliases.get(owner.file.as_str()),
                            &owner.package_or_module,
                            emb,
                            &go_types_by_pkg_name,
                            by_pkg_name,
                            symbols,
                        ) {
                            if let Some(ms) = iface_method_sets.get(&target_id) {
                                for m_name in ms {
                                    merge_promoted(
                                        &mut eff,
                                        m_name,
                                        depth + 1,
                                        PromotedMethod::InterfaceOnly,
                                    );
                                }
                            } else {
                                queue.push_back((target_id, depth + 1));
                            }
                        }
                    }
                }
            }
            let resolved: HashMap<String, Option<String>> = eff
                .into_iter()
                .filter_map(|(k, (_, state))| match state {
                    PromotedMethod::Concrete(id) => Some((k, Some(id))),
                    PromotedMethod::InterfaceOnly => Some((k, None)),
                    PromotedMethod::Ambiguous => None,
                })
                .collect();
            if !resolved.is_empty() {
                effective_methods_by_type.insert(type_id.clone(), resolved);
            }
        }

        Self {
            modules,
            signatures,
            inline_calls,
            linkname_peers,
            file_aliases,
            go_types_by_pkg_name,
            go_methods_by_type,
            go_test_methods_by_type,
            raw_embeds,
            raw_struct_fields,
            func_return_types,
            iface_method_sets,
            effective_methods_by_type,
        }
    }

    fn signature_matches(
        &self,
        caller: &Symbol,
        expected: &crate::model::GoSignature,
        method: &Symbol,
    ) -> bool {
        let Some(actual) = self.signatures.get(method.id.as_str()) else {
            return false;
        };
        let qualify = |ty: &str, sym: &Symbol| {
            let dir = sym.file.rsplit_once('/').map_or("", |(d, _)| d);
            let path = self
                .modules
                .get(dir)
                .and_then(Option::as_deref)
                .unwrap_or(dir);
            ty.replace("@.", &format!("{path}."))
        };
        let same = |left: &[String], right: &[String]| {
            left.len() == right.len()
                && left.iter().zip(right).all(|(a, b)| {
                    if a.contains("@.") || b.contains("@.") {
                        qualify(a, caller) == qualify(b, method)
                    } else {
                        a == b
                    }
                })
        };
        same(&expected.params, &actual.params) && same(&expected.results, &actual.results)
    }

    fn is_json_stream_method(&self, name: &str, id: &str) -> bool {
        let expected = match name {
            "MarshalJSONTo" => "*encoding/json/jsontext.Encoder",
            "UnmarshalJSONFrom" => "*encoding/json/jsontext.Decoder",
            _ => return false,
        };
        self.signatures
            .get(id)
            .is_some_and(|sig| sig.params == [expected] && sig.results == ["error"])
    }

    fn resolve_type_with_slices(
        &self,
        owner_file: &str,
        owner_pkg: &str,
        mut raw_type: &str,
        by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
        symbols: &HashMap<String, Symbol>,
    ) -> Option<(String, usize)> {
        let mut slice_depth = 0usize;
        while let Some(rest) = raw_type.strip_prefix("[]") {
            slice_depth += 1;
            raw_type = rest;
        }
        let type_id = resolve_go_local_type(
            self.modules,
            self.file_aliases.get(owner_file),
            owner_pkg,
            raw_type,
            &self.go_types_by_pkg_name,
            by_pkg_name,
            symbols,
        )?;
        Some((type_id, slice_depth))
    }

    fn resolve_field_on_type(
        &self,
        struct_id: &str,
        field_name: &str,
        by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
        symbols: &HashMap<String, Symbol>,
    ) -> Option<(String, usize)> {
        let mut best_depth: Option<usize> = None;
        let mut best_target: Option<(String, usize)> = None;
        let mut ambiguous = false;
        let mut visited: HashSet<String> = HashSet::new();
        let mut queue: std::collections::VecDeque<(String, usize)> =
            std::collections::VecDeque::from([(struct_id.to_string(), 0usize)]);

        while let Some((curr_id, depth)) = queue.pop_front() {
            if let Some(bd) = best_depth
                && depth > bd
            {
                break;
            }
            if !visited.insert(curr_id.clone()) {
                continue;
            }
            let Some(owner) = symbols.get(&curr_id) else {
                continue;
            };
            if let Some(raw_field_ty) = self
                .raw_struct_fields
                .get(&curr_id)
                .and_then(|fields| fields.get(field_name))
            {
                let resolved = (!raw_field_ty.is_empty())
                    .then(|| {
                        self.resolve_type_with_slices(
                            &owner.file,
                            &owner.package_or_module,
                            raw_field_ty,
                            by_pkg_name,
                            symbols,
                        )
                    })
                    .flatten();
                match best_depth {
                    None => {
                        best_depth = Some(depth);
                        best_target = resolved;
                    }
                    Some(bd) if depth == bd && best_target != resolved => {
                        ambiguous = true;
                    }
                    _ => {}
                }
                continue;
            }
            if let Some(embeds) = self.raw_embeds.get(&curr_id) {
                for emb in embeds {
                    if let Some(emb_id) = resolve_go_local_type(
                        self.modules,
                        self.file_aliases.get(owner.file.as_str()),
                        &owner.package_or_module,
                        emb,
                        &self.go_types_by_pkg_name,
                        by_pkg_name,
                        symbols,
                    ) {
                        queue.push_back((emb_id, depth + 1));
                    }
                }
            }
        }
        if ambiguous { None } else { best_target }
    }

    fn resolve_func_call(
        &self,
        ext: &FileExtract,
        qualifier: Option<&str>,
        name: &str,
        result_index: usize,
        by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
        symbols: &HashMap<String, Symbol>,
    ) -> Option<(String, usize)> {
        // Type conversion (e.g. MyType(x) or pkg.MyType(x))
        if result_index == 0 {
            let type_name = match qualifier {
                Some(q) => format!("{}.{}", q, name),
                None => name.to_string(),
            };
            if let Some(resolved) = self.resolve_type_with_slices(
                &ext.file,
                &ext.package_or_module,
                &type_name,
                by_pkg_name,
                symbols,
            ) {
                return Some(resolved);
            }
        }

        let fn_id = if let Some(pkg_alias) = qualifier {
            let alias_map = self.file_aliases.get(ext.file.as_str())?;
            let imp_path = alias_map.get(pkg_alias).copied()?;
            let mut found = None;
            'outer: for pkg_key in pkg_keys_for_import(imp_path, Some(pkg_alias)) {
                if let Some(ids) = by_pkg_name.get(&(Language::Go, pkg_key, name)) {
                    for id in ids {
                        if let Some(s) = symbols.get(id)
                            && s.kind == SymbolKind::Function
                        {
                            let dir = s.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                            if go_import_matches_dir(imp_path, dir, self.modules) {
                                found = Some(id.clone());
                                break 'outer;
                            }
                        }
                    }
                }
            }
            found?
        } else {
            let ids = by_pkg_name.get(&(Language::Go, ext.package_or_module.as_str(), name))?;
            ids.iter()
                .find(|id| {
                    symbols
                        .get(*id)
                        .map(|s| s.kind == SymbolKind::Function)
                        .unwrap_or(false)
                })?
                .clone()
        };

        let fn_sym = symbols.get(&fn_id)?;
        let ret_ty = self
            .func_return_types
            .get(&fn_id)
            .and_then(|v| v.get(result_index))
            .filter(|s| !s.is_empty())?;
        self.resolve_type_with_slices(
            &fn_sym.file,
            &fn_sym.package_or_module,
            ret_ty,
            by_pkg_name,
            symbols,
        )
    }

    fn resolve_receiver_chain(
        &self,
        ext: &FileExtract,
        chain: &[ReceiverStep],
        by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
        symbols: &HashMap<String, Symbol>,
    ) -> Option<(String, usize)> {
        let mut iter = chain.iter();
        let first = iter.next()?;
        let mut state = match first {
            ReceiverStep::Type(ty) => self.resolve_type_with_slices(
                &ext.file,
                &ext.package_or_module,
                ty,
                by_pkg_name,
                symbols,
            )?,
            ReceiverStep::Call {
                qualifier,
                name,
                result_index,
            } => self.resolve_func_call(
                ext,
                qualifier.as_deref(),
                name,
                *result_index,
                by_pkg_name,
                symbols,
            )?,
            _ => return None,
        };

        for step in iter {
            match step {
                ReceiverStep::Field(fname) => {
                    if state.1 != 0 {
                        return None;
                    }
                    state = self.resolve_field_on_type(&state.0, fname, by_pkg_name, symbols)?;
                }
                ReceiverStep::Elem => {
                    if state.1 == 0 {
                        return None;
                    }
                    state.1 -= 1;
                }
                ReceiverStep::MethodCall { name, result_index } => {
                    if state.1 != 0 {
                        return None;
                    }
                    let method_id = self
                        .effective_methods_by_type
                        .get(&state.0)
                        .and_then(|m| m.get(name))
                        .and_then(|opt| opt.as_ref())?;
                    let method_sym = symbols.get(method_id)?;
                    let ret_ty = self
                        .func_return_types
                        .get(method_id)
                        .and_then(|v| v.get(*result_index))
                        .filter(|s| !s.is_empty())?;
                    state = self.resolve_type_with_slices(
                        &method_sym.file,
                        &method_sym.package_or_module,
                        ret_ty,
                        by_pkg_name,
                        symbols,
                    )?;
                }
                ReceiverStep::Type(_)
                | ReceiverStep::GoInterface(_)
                | ReceiverStep::Call { .. }
                | ReceiverStep::ClosureParam { .. }
                | ReceiverStep::TupleElem(_) => return None,
            }
        }
        Some(state)
    }
}

fn materialize_go_interface_edges(
    go_index: &GoTypeIndex<'_>,
    symbols: &HashMap<String, Symbol>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    edges: &mut Vec<Edge>,
    seen: &mut EdgeDedup<'_>,
) -> Vec<InterfaceImpl> {
    let mut push_impl_edge = |type_id: &str, method_id: &str, conf: Confidence| {
        if seen.insert_str(type_id, method_id, EdgeKind::Implements) {
            let (file, line) = symbols
                .get(method_id)
                .map(|s| (s.file.clone(), s.span.start_line))
                .unwrap_or_default();
            edges.push(Edge {
                from: type_id.to_string(),
                to: method_id.to_string(),
                kind: EdgeKind::Implements,
                confidence: conf,
                file,
                line,
                cross_lang: false,
                via_bridge: None,
            });
        }
    };

    // 1. Stdlib / built-in interface methods & embedded-interface overrides
    for (type_id, methods) in &go_index.go_methods_by_type {
        let has_sort = methods.contains_key("Len")
            && methods.contains_key("Less")
            && methods.contains_key("Swap");
        let has_heap = has_sort && methods.contains_key("Push") && methods.contains_key("Pop");
        let has_flag_value = methods.contains_key("String") && methods.contains_key("Set");
        let has_response_writer = methods.contains_key("Header")
            && methods.contains_key("Write")
            && methods.contains_key("WriteHeader");

        for (m_name, m_id) in methods {
            let is_stdlib = is_go_stdlib_interface_method(m_name)
                || go_index.is_json_stream_method(m_name, m_id)
                || (has_sort && matches!(m_name.as_str(), "Len" | "Less" | "Swap"))
                || (has_heap && matches!(m_name.as_str(), "Push" | "Pop"))
                || (has_flag_value && m_name == "Set")
                || (has_response_writer && matches!(m_name.as_str(), "Header" | "WriteHeader"));
            if is_stdlib {
                push_impl_edge(type_id, m_id, Confidence::Resolved);
            }
        }

        // Embedded interfaces/types on structs
        if let (Some(owner), Some(embeds)) =
            (symbols.get(type_id), go_index.raw_embeds.get(type_id))
            && owner.kind == SymbolKind::Struct
        {
            let owner_aliases = go_index.file_aliases.get(owner.file.as_str());
            let mut has_external_embed = false;
            let mut embedded_local_iface_methods: HashSet<String> = HashSet::new();
            for emb in embeds {
                if let Some(target_id) = resolve_go_local_type(
                    go_index.modules,
                    owner_aliases,
                    &owner.package_or_module,
                    emb,
                    &go_index.go_types_by_pkg_name,
                    by_pkg_name,
                    symbols,
                ) {
                    if let Some(ms) = go_index.iface_method_sets.get(&target_id) {
                        embedded_local_iface_methods.extend(ms.iter().cloned());
                    }
                } else if !is_go_concrete_utility_embed(emb, owner_aliases) {
                    has_external_embed = true;
                }
            }
            for (m_name, m_id) in methods {
                if embedded_local_iface_methods.contains(m_name) {
                    push_impl_edge(type_id, m_id, Confidence::Resolved);
                } else if has_external_embed
                    && symbols
                        .get(m_id)
                        .map(|s| s.visibility == Visibility::Public)
                        .unwrap_or(false)
                {
                    push_impl_edge(type_id, m_id, Confidence::Heuristic);
                }
            }
        }
    }

    // 2. Local repo interface structural satisfaction (conditional RTA in dead.rs)
    let mut types_by_method: HashMap<&str, Vec<&str>> = HashMap::new();
    for (type_id, eff) in &go_index.effective_methods_by_type {
        for m in eff.keys() {
            types_by_method
                .entry(m.as_str())
                .or_default()
                .push(type_id.as_str());
        }
    }

    let mut interface_impls = Vec::new();
    for (iface_id, iface_methods) in &go_index.iface_method_sets {
        let Some(iface_sym) = symbols.get(iface_id) else {
            continue;
        };
        let has_unexported = iface_methods
            .iter()
            .any(|m| m.chars().next().is_some_and(|c| !c.is_ascii_uppercase()));
        // Start from the rarest method in the interface for fast candidate pruning.
        let Some(rarest_method) = iface_methods.iter().min_by_key(|m| {
            types_by_method
                .get(m.as_str())
                .map(|v| v.len())
                .unwrap_or(0)
        }) else {
            continue;
        };
        let Some(candidates) = types_by_method.get(rarest_method.as_str()) else {
            continue;
        };
        for &type_id in candidates {
            let Some(type_sym) = symbols.get(type_id) else {
                continue;
            };
            if type_sym.kind == SymbolKind::Interface {
                continue;
            }
            if has_unexported && type_sym.package_or_module != iface_sym.package_or_module {
                continue;
            }
            let Some(eff) = go_index.effective_methods_by_type.get(type_id) else {
                continue;
            };
            if !iface_methods.iter().all(|m| eff.contains_key(m)) {
                continue;
            }
            let method_ids: Vec<String> = iface_methods
                .iter()
                .filter_map(|m| eff.get(m).and_then(|id| id.clone()))
                .collect();
            if !method_ids.is_empty() {
                interface_impls.push(InterfaceImpl {
                    receiver_type_id: type_id.to_string(),
                    interface_id: iface_id.clone(),
                    method_ids,
                });
            }
        }
    }

    // For an assertion there is no named interface node. The call site
    // itself and the receiver must both be reachable for dispatch to fire.
    for &GoInlineCall {
        line,
        caller,
        called,
        methods,
    } in &go_index.inline_calls
    {
        let Some(owner) = symbols.get(caller) else {
            continue;
        };
        let Some(candidates) = types_by_method.get(called) else {
            continue;
        };
        for &type_id in candidates {
            let eff = &go_index.effective_methods_by_type[type_id];
            let Some(Some(target)) = eff.get(called) else {
                continue;
            };
            if methods.iter().all(|(name, sig)| {
                (name.starts_with(char::is_uppercase)
                    || symbols[type_id].package_or_module == owner.package_or_module)
                    && eff
                        .get(name)
                        .and_then(Option::as_deref)
                        .and_then(|id| symbols.get(id))
                        .is_some_and(|method| go_index.signature_matches(owner, sig, method))
            }) {
                if seen.insert_str(caller, target, EdgeKind::InterfaceCall) {
                    edges.push(Edge {
                        from: caller.to_owned(),
                        to: target.clone(),
                        kind: EdgeKind::InterfaceCall,
                        confidence: Confidence::Heuristic,
                        file: owner.file.clone(),
                        line,
                        cross_lang: false,
                        via_bridge: None,
                    });
                }
                interface_impls.push(InterfaceImpl {
                    receiver_type_id: type_id.to_string(),
                    interface_id: caller.to_string(),
                    method_ids: vec![target.clone()],
                });
            }
        }
    }
    interface_impls
}

fn materialize_go_blank_var_assertion_edges(
    extracts: &[FileExtract],
    go_index: &GoTypeIndex<'_>,
    symbols: &HashMap<String, Symbol>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    edges: &mut Vec<Edge>,
    seen: &mut EdgeDedup<'_>,
) {
    for ext in extracts {
        if ext.lang != Language::Go || ext.go_blank_var_assertions.is_empty() {
            continue;
        }
        for (blank_id, type_name, line) in &ext.go_blank_var_assertions {
            if !symbols.contains_key(blank_id) {
                continue;
            }
            if let Some(type_id) = resolve_go_local_type(
                go_index.modules,
                go_index.file_aliases.get(ext.file.as_str()),
                &ext.package_or_module,
                type_name,
                &go_index.go_types_by_pkg_name,
                by_pkg_name,
                symbols,
            ) && type_id != *blank_id
                && seen.insert_str(&type_id, blank_id, EdgeKind::AssertionLink)
            {
                edges.push(Edge {
                    from: type_id,
                    to: blank_id.clone(),
                    kind: EdgeKind::AssertionLink,
                    confidence: Confidence::Exact,
                    file: ext.file.clone(),
                    line: *line,
                    cross_lang: false,
                    via_bridge: None,
                });
            }
        }
    }
}

fn push_const_qualifier_refs(
    ext: &FileExtract,
    qual: &str,
    symbols: &HashMap<String, Symbol>,
    by_file_name: &HashMap<(&str, &str), String>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    results: &mut Vec<(String, Confidence)>,
) {
    if let Some(id) = by_file_name.get(&(ext.file.as_str(), qual)) {
        if symbols
            .get(id)
            .map(|s| matches!(s.kind, SymbolKind::Const | SymbolKind::Var))
            .unwrap_or(false)
        {
            results.push((id.clone(), Confidence::Resolved));
        }
    } else if !ext.package_or_module.is_empty()
        && let Some(ids) = by_pkg_name.get(&(ext.lang, ext.package_or_module.as_str(), qual))
    {
        for id in ids {
            if symbols
                .get(id)
                .map(|s| matches!(s.kind, SymbolKind::Const | SymbolKind::Var))
                .unwrap_or(false)
            {
                results.push((id.clone(), Confidence::Resolved));
            }
        }
    }
}

fn resolve_ts_exported_symbol(
    start_file: &str,
    target_name: &str,
    known_files: &HashSet<&str>,
    by_file_name: &HashMap<(&str, &str), String>,
    symbols: &HashMap<String, Symbol>,
    ts_star_reexports: &HashMap<&str, &[String]>,
    tsconfig_index: &TsConfigIndex,
) -> Option<String> {
    let is_exported = |id: &String| -> bool {
        symbols
            .get(id)
            .is_some_and(|s| s.visibility == crate::model::Visibility::Public)
    };
    if let Some(id) = by_file_name.get(&(start_file, target_name))
        && is_exported(id)
    {
        return Some(id.clone());
    }
    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(start_file.to_string());
    let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
    queue.push_back((start_file.to_string(), 0));
    while let Some((curr, depth)) = queue.pop_front() {
        if depth >= 4 {
            continue;
        }
        if let Some(targets) = ts_star_reexports.get(curr.as_str()) {
            for raw_target in *targets {
                let Some(tf) = resolve_ts_module_file_for_file(
                    &curr,
                    raw_target,
                    known_files,
                    tsconfig_index,
                ) else {
                    continue;
                };
                if !visited.insert(tf.clone()) {
                    continue;
                }
                if let Some(id) = by_file_name.get(&(tf.as_str(), target_name))
                    && is_exported(id)
                {
                    return Some(id.clone());
                }
                queue.push_back((tf, depth + 1));
            }
        }
    }
    // Fallback for same-name non-exported fallback (e.g. Svelte components or default bindings)
    by_file_name.get(&(start_file, target_name)).cloned()
}

fn resolve_ts_module_file(qual: &str, known_files: &HashSet<&str>) -> Option<String> {
    if known_files.contains(qual) {
        return Some(qual.to_string());
    }
    let mut candidates: Vec<String> = Vec::new();
    // TS NodeNext/ESM imports often use .js/.jsx/.mjs/.cjs specifiers backed by .ts/.tsx sources
    for (js_ext, ts_exts) in [
        (".js", &[".ts", ".tsx"][..]),
        (".jsx", &[".tsx", ".ts"][..]),
        (".mjs", &[".mts"][..]),
        (".cjs", &[".cts"][..]),
    ] {
        if let Some(stem) = qual.strip_suffix(js_ext) {
            for ts_ext in ts_exts {
                candidates.push(format!("{}{}", stem, ts_ext));
            }
        }
    }
    for suffix in [
        ".ts",
        ".tsx",
        ".js",
        ".jsx",
        ".mjs",
        ".cjs",
        "/index.ts",
        "/index.tsx",
        "/index.js",
        "/index.jsx",
        "/index.mts",
        "/index.cts",
        "/index.mjs",
        "/index.cjs",
    ] {
        candidates.push(format!("{}{}", qual, suffix));
    }
    candidates
        .into_iter()
        .find(|cand| known_files.contains(cand.as_str()))
}

fn resolve_ts_module_file_for_file(
    from_file: &str,
    qual: &str,
    known_files: &HashSet<&str>,
    tsconfig_index: &TsConfigIndex,
) -> Option<String> {
    if let Some(raw_spec) = qual.strip_prefix("mod:") {
        for cand in tsconfig_index.resolve_candidates(from_file, raw_spec) {
            if let Some(tf) = resolve_ts_module_file(&cand, known_files) {
                return Some(tf);
            }
        }
        return None;
    }
    if let Some(tf) = resolve_ts_module_file(qual, known_files) {
        return Some(tf);
    }
    for cand in tsconfig_index.resolve_candidates(from_file, qual) {
        if let Some(tf) = resolve_ts_module_file(&cand, known_files) {
            return Some(tf);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn materialize_wails_bindings(
    extracts: &[FileExtract],
    go_index: &GoTypeIndex<'_>,
    symbols: &HashMap<String, Symbol>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    known_files: &HashSet<&str>,
    tsconfig_index: &TsConfigIndex,
    edges: &mut Vec<Edge>,
    seen: &mut EdgeDedup<'_>,
) {
    let mut bound_by_pkg_type: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    for ext in extracts {
        if ext.lang != Language::Go || ext.wails_binds.is_empty() {
            continue;
        }
        for bind in &ext.wails_binds {
            let Some((type_id, 0)) =
                go_index.resolve_receiver_chain(ext, &bind.receiver_chain, by_pkg_name, symbols)
            else {
                continue;
            };
            if symbols.contains_key(&bind.from_symbol_id)
                && bind.from_symbol_id != type_id
                && seen.insert_str(&bind.from_symbol_id, &type_id, EdgeKind::Calls)
            {
                edges.push(Edge {
                    from: bind.from_symbol_id.clone(),
                    to: type_id.clone(),
                    kind: EdgeKind::Calls,
                    confidence: Confidence::Resolved,
                    file: ext.file.clone(),
                    line: bind.line,
                    cross_lang: false,
                    via_bridge: None,
                });
            }
            if let Some(type_sym) = symbols.get(&type_id) {
                let short_pkg = type_sym
                    .package_or_module
                    .rsplit_once("::")
                    .map(|(_, p)| p)
                    .unwrap_or(type_sym.package_or_module.as_str());
                let entry = bound_by_pkg_type
                    .entry((short_pkg.to_string(), type_sym.name.clone()))
                    .or_default();
                let pair = (ext.file.clone(), type_id);
                if !entry.contains(&pair) {
                    entry.push(pair);
                }
            }
        }
    }

    let mut all_go_types_by_pkg_type: HashMap<(String, String), Vec<(String, String)>> =
        HashMap::new();
    for type_id in go_index.effective_methods_by_type.keys() {
        if let Some(type_sym) = symbols.get(type_id) {
            let short_pkg = type_sym
                .package_or_module
                .rsplit_once("::")
                .map(|(_, p)| p)
                .unwrap_or(type_sym.package_or_module.as_str());
            all_go_types_by_pkg_type
                .entry((short_pkg.to_string(), type_sym.name.clone()))
                .or_default()
                .push((type_sym.file.clone(), type_id.clone()));
        }
    }

    let shared_dir_depth = |a: &str, b: &str| -> usize {
        let a_dir = a.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let b_dir = b.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        a_dir
            .split('/')
            .filter(|s| !s.is_empty())
            .zip(b_dir.split('/').filter(|s| !s.is_empty()))
            .take_while(|(x, y)| x == y)
            .count()
    };
    let resolve_go_wails_methods = |caller_file: &str, pkg: &str, ty: &str, method: &str| -> Vec<String> {
        let key = (pkg.to_string(), ty.to_string());
        let type_ids = bound_by_pkg_type
            .get(&key)
            .or_else(|| all_go_types_by_pkg_type.get(&key));
        let Some(type_ids) = type_ids else {
            return Vec::new();
        };
        let mut candidates: Vec<(usize, String)> = Vec::new();
        for (owner_file, type_id) in type_ids {
            if let Some(Some(method_id)) = go_index
                .effective_methods_by_type
                .get(type_id)
                .and_then(|m| m.get(method))
                && let Some(msym) = symbols.get(method_id)
                && msym.visibility == Visibility::Public
            {
                let type_file = symbols
                    .get(type_id)
                    .map(|ts| ts.file.as_str())
                    .unwrap_or(msym.file.as_str());
                let depth = shared_dir_depth(caller_file, owner_file)
                    .max(shared_dir_depth(caller_file, type_file));
                if let Some(existing) = candidates.iter_mut().find(|(_, id)| id == method_id) {
                    if depth > existing.0 {
                        existing.0 = depth;
                    }
                } else {
                    candidates.push((depth, method_id.clone()));
                }
            }
        }
        let max_depth = candidates.iter().map(|(d, _)| *d).max().unwrap_or(0);
        let best: Vec<String> = candidates
            .into_iter()
            .filter(|(d, _)| *d == max_depth)
            .map(|(_, id)| id)
            .collect();
        // Do not spray Resolved edges across multiple Wails apps when ownership is ambiguous.
        if best.len() > 1 {
            Vec::new()
        } else {
            best
        }
    };

    for ext in extracts {
        if !matches!(
            ext.lang,
            Language::TypeScript | Language::JavaScript | Language::Svelte
        ) {
            continue;
        }
        // Case 1: Generated `wailsjs/go/<pkg>/<Type>.{js,ts}` wrapper files committed to the repo.
        if let Some((pkg, ty)) = crate::lang::ts_js::extract_wails_go_target(&ext.file) {
            for sym in &ext.symbols {
                if sym.kind == SymbolKind::Function && sym.visibility == Visibility::Public {
                    for go_method_id in resolve_go_wails_methods(&ext.file, &pkg, &ty, &sym.name) {
                        if seen.insert_str(&sym.id, &go_method_id, EdgeKind::WireRpc) {
                            edges.push(Edge {
                                from: sym.id.clone(),
                                to: go_method_id,
                                kind: EdgeKind::WireRpc,
                                confidence: Confidence::Resolved,
                                file: ext.file.clone(),
                                line: sym.span.start_line,
                                cross_lang: true,
                                via_bridge: Some(format!("Wails:{}.{}.{}", pkg, ty, sym.name)),
                            });
                        }
                    }
                }
            }
        }

        // Case 2: TS/JS/Svelte calls/refs importing from `wailsjs/go/<pkg>/<Type>` (especially when gitignored).
        for r in &ext.refs {
            let Some(ref qual) = r.qualifier else {
                continue;
            };
            let Some((pkg, ty)) = crate::lang::ts_js::extract_wails_go_target(qual) else {
                continue;
            };
            if !symbols.contains_key(&r.from_symbol_id) {
                continue;
            }
            if resolve_ts_module_file_for_file(&ext.file, qual, known_files, tsconfig_index)
                .is_some()
            {
                continue;
            }
            for go_method_id in resolve_go_wails_methods(&ext.file, &pkg, &ty, &r.target_name) {
                if seen.insert_str(&r.from_symbol_id, &go_method_id, EdgeKind::WireRpc) {
                    edges.push(Edge {
                        from: r.from_symbol_id.clone(),
                        to: go_method_id,
                        kind: EdgeKind::WireRpc,
                        confidence: Confidence::Resolved,
                        file: ext.file.clone(),
                        line: r.line,
                        cross_lang: true,
                        via_bridge: Some(format!("Wails:{}.{}.{}", pkg, ty, r.target_name)),
                    });
                }
            }
        }
    }
}

struct TsClassIndex {
    /// Class symbol ID -> (resolved_base_file, base_class_name)
    class_bases: HashMap<String, (String, String)>,
    /// Re-export / default-export Script symbol ID -> unambiguous (resolved_target_file, target_name)
    reexports: HashMap<String, Option<(String, String)>>,
}

impl TsClassIndex {
    fn build(
        extracts: &[FileExtract],
        known_files: &HashSet<&str>,
        symbols: &HashMap<String, Symbol>,
        tsconfig_index: &TsConfigIndex,
    ) -> Self {
        let mut class_bases = HashMap::new();
        let mut reexports: HashMap<String, Option<(String, String)>> = HashMap::new();

        for ext in extracts {
            if !matches!(
                ext.lang,
                Language::TypeScript | Language::JavaScript | Language::Svelte
            ) {
                continue;
            }
            for (cls_id, bases) in &ext.embedded_types {
                if let Some(entry) = bases.first()
                    && let Some((raw_file, base_name)) = entry.rsplit_once('|')
                    && let Some(tf) = resolve_ts_module_file_for_file(
                        &ext.file,
                        raw_file,
                        known_files,
                        tsconfig_index,
                    )
                {
                    class_bases.insert(cls_id.clone(), (tf, base_name.to_string()));
                }
            }
            for r in &ext.refs {
                if r.kind != EdgeKind::Calls {
                    continue;
                }
                let Some(from_sym) = symbols.get(&r.from_symbol_id) else {
                    continue;
                };
                if from_sym.kind != SymbolKind::Script || from_sym.name == "<module>" {
                    continue;
                }
                let target = if r.qualifier.is_none()
                    && let Some(target_sym) = symbols.get(&r.target_name)
                {
                    Some((target_sym.file.clone(), target_sym.name.clone()))
                } else if let Some(ref qual) = r.qualifier {
                    resolve_ts_module_file_for_file(&ext.file, qual, known_files, tsconfig_index)
                        .map(|tf| (tf, r.target_name.clone()))
                } else {
                    Some((ext.file.clone(), r.target_name.clone()))
                };
                if let Some(target) = target {
                    reexports
                        .entry(from_sym.id.clone())
                        .and_modify(|existing| {
                            if existing.as_ref() != Some(&target) {
                                *existing = None;
                            }
                        })
                        .or_insert(Some(target));
                }
            }
        }

        Self {
            class_bases,
            reexports,
        }
    }

    fn follow_aliases(
        &self,
        mut file: String,
        mut name: String,
        by_file_name: &HashMap<(&str, &str), String>,
        symbols: &HashMap<String, Symbol>,
    ) -> (String, String) {
        let mut visited = HashSet::new();
        loop {
            let Some(sym_id) = by_file_name.get(&(file.as_str(), name.as_str())) else {
                break;
            };
            if !visited.insert(sym_id.clone()) {
                break;
            }
            let is_script = symbols
                .get(sym_id)
                .is_some_and(|s| s.kind == SymbolKind::Script);
            if !is_script {
                break;
            }
            if let Some(Some((next_file, next_name))) = self.reexports.get(sym_id) {
                file = next_file.clone();
                name = next_name.clone();
            } else {
                break;
            }
        }
        (file, name)
    }

    fn resolve_class_method(
        &self,
        start_file: &str,
        start_class: &str,
        method: &str,
        by_file_name: &HashMap<(&str, &str), String>,
        symbols: &HashMap<String, Symbol>,
    ) -> Option<String> {
        let (mut curr_file, mut curr_class) = self.follow_aliases(
            start_file.to_string(),
            start_class.to_string(),
            by_file_name,
            symbols,
        );
        let mut visited_classes = HashSet::new();
        loop {
            let qname = format!("{}.{}", curr_class, method);
            if let Some(mid) = by_file_name.get(&(curr_file.as_str(), qname.as_str())) {
                return Some(mid.clone());
            }
            let Some(cls_id) = by_file_name.get(&(curr_file.as_str(), curr_class.as_str())) else {
                return None;
            };
            if !visited_classes.insert(cls_id.clone()) {
                return None;
            }
            let Some((base_file, base_name)) = self.class_bases.get(cls_id) else {
                return None;
            };
            (curr_file, curr_class) =
                self.follow_aliases(base_file.clone(), base_name.clone(), by_file_name, symbols);
        }
    }
}

fn resolve_typed_field(
    ext: &FileExtract,
    r: &crate::model::RawRef,
    symbols: &HashMap<String, Symbol>,
    by_file_name: &HashMap<(&str, &str), String>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    rust_index: &RustTypeIndex<'_>,
) -> Option<Vec<(String, Confidence)>> {
    let caller_is_test = symbols
        .get(&r.from_symbol_id)
        .map(|s| s.is_test)
        .unwrap_or(false);
    if let Some(ref chain) = r.receiver_chain {
        let resolved_targets: Vec<String> = rust_index
            .resolve_receiver_chains(
                ext,
                &r.from_symbol_id,
                chain,
                by_file_name,
                by_pkg_name,
                symbols,
            )
            .into_iter()
            .filter_map(|(tid, depth)| if depth == 0 { Some(tid) } else { None })
            .collect();
        if !resolved_targets.is_empty() {
            let mut hits: Vec<(String, Confidence)> = Vec::new();
            let mut seen_ids: FxHashSet<String> = FxHashSet::default();
            let mut has_concrete_struct = false;
            for target_type_id in &resolved_targets {
                if symbols
                    .get(target_type_id.as_str())
                    .is_some_and(|s| s.kind == SymbolKind::Struct)
                {
                    has_concrete_struct = true;
                }
                for fid in rust_index.lookup_fields_on_type(
                    target_type_id,
                    &r.target_name,
                    caller_is_test,
                    symbols,
                ) {
                    if seen_ids.insert(fid.clone()) {
                        hits.push((fid, Confidence::Resolved));
                    }
                }
            }
            if !hits.is_empty() || has_concrete_struct {
                return Some(hits);
            }
        }
    }
    None
}

#[derive(Default)]
struct PhpSwiftIndex {
    names: HashMap<Language, HashMap<String, Vec<String>>>,
    // A PHP class has a single superclass. Resolve inherited members only
    // when the receiver itself has no declaration, never through interfaces.
    php_bases: HashMap<String, String>,
}
impl PhpSwiftIndex {
    fn add(&mut self, s: &Symbol, ext: &FileExtract) {
        let key = Self::key(s.lang, &s.qualified_name, s.kind == SymbolKind::Field).into_owned();
        if s.lang == Language::Php
            && let Some(base) = ext.embedded_types.get(&s.id).and_then(|v| v.first())
        {
            self.php_bases
                .insert(key.clone(), base.to_ascii_lowercase());
        }
        self.names
            .entry(s.lang)
            .or_default()
            .entry(key)
            .or_default()
            .push(s.id.clone());
    }
    fn key(lang: Language, name: &str, field: bool) -> std::borrow::Cow<'_, str> {
        if lang != Language::Php {
            return name.into();
        }
        if field && let Some((owner, property)) = name.rsplit_once("::") {
            return format!("{}::{property}", owner.to_ascii_lowercase()).into();
        }
        name.to_ascii_lowercase().into()
    }
    fn candidates(&self, lang: Language, name: &str, field: bool) -> Option<&Vec<String>> {
        let map = self.names.get(&lang)?;
        let key = Self::key(lang, name, field);
        if let Some(ids) = map.get(key.as_ref()) {
            return Some(ids);
        }
        if lang != Language::Php {
            return None;
        }
        let (mut owner, member) = key.rsplit_once("::")?;
        let mut seen = HashSet::new();
        while let Some(base) = self.php_bases.get(owner) {
            if !seen.insert(base) {
                break;
            }
            if let Some(ids) = map.get(&format!("{base}::{member}")) {
                return Some(ids);
            }
            owner = base;
        }
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_ref(
    ext: &FileExtract,
    r: &crate::model::RawRef,
    alias_map: &HashMap<&str, &str>,
    rel_import_paths: &HashSet<String>,
    known_files: &HashSet<&str>,
    symbols: &HashMap<String, Symbol>,
    by_file_name: &HashMap<(&str, &str), String>,
    by_file_method_name: &HashMap<(&str, &str), Option<String>>,
    by_pkg_name: &HashMap<(Language, &str, &str), Vec<String>>,
    by_lang_name: &HashMap<(Language, &str), Vec<String>>,
    by_lang_qname: &HashMap<(Language, &str), Vec<String>>,
    native_qnames: &PhpSwiftIndex,
    go_index: &GoTypeIndex<'_>,
    rust_index: &RustTypeIndex<'_>,
    ts_index: &TsClassIndex,
    ts_star_reexports: &HashMap<&str, &[String]>,
    go_modules: &HashMap<&str, Option<String>>,
    tsconfig_index: &TsConfigIndex,
    mod_spec_cache: &mut FxHashMap<String, Option<String>>,
    qbuf: &mut String,
) -> Vec<(String, Confidence)> {
    // 0. Direct symbol ID match (e.g. Svelte component -> <module> script block)
    if r.qualifier.is_none() && symbols.contains_key(&r.target_name) {
        return vec![(r.target_name.clone(), Confidence::Resolved)];
    }

    if matches!(ext.lang, Language::Php | Language::Swift) {
        // Frontends emit qualified lexical targets and, only where the
        // language allows it, a fallback (PHP global function / Swift module).
        for name in std::iter::once(&r.target_name).chain(r.qualifier.iter()) {
            let Some(ids) = native_qnames.candidates(ext.lang, name, r.kind == EdgeKind::FieldRead) else {
                continue;
            };
            let candidates: Vec<_> = ids
                .iter()
                .filter(|id| {
                    let s = &symbols[*id];
                    let visible = ext.lang != Language::Swift
                        || s.file == ext.file
                        || (s.visibility != Visibility::Private
                            && (ext.package_or_module == s.package_or_module
                                || (s.visibility == Visibility::Public
                                    && ext.imports.contains(&s.package_or_module))));
                    visible
                        && match r.kind {
                            EdgeKind::Calls => {
                                matches!(s.kind, SymbolKind::Function | SymbolKind::Method)
                                    || (ext.lang == Language::Swift
                                        && matches!(
                                            s.kind,
                                            SymbolKind::Type
                                                | SymbolKind::Struct
                                                | SymbolKind::Enum
                                        ))
                            }
                            EdgeKind::FieldRead => s.kind == SymbolKind::Field || (ext.lang == Language::Swift && s.kind == SymbolKind::Var),
                            EdgeKind::TypeRef | EdgeKind::Implements => matches!(
                                s.kind,
                                SymbolKind::Type
                                    | SymbolKind::Trait
                                    | SymbolKind::Struct
                                    | SymbolKind::Enum
                                    | SymbolKind::Interface
                            ),
                            _ => false,
                        }
                })
                .collect();
            if !candidates.is_empty() {
                let confidence = if candidates.len() == 1 {
                    Confidence::Resolved
                } else {
                    Confidence::Heuristic
                };
                return candidates
                    .into_iter()
                    .map(|id| (id.clone(), confidence))
                    .collect();
            }
        }
        return Vec::new();
    }
    // Standard names can be shadowed, but an unresolved prelude type must
    // never fall through to a same-file sibling module or workspace guess.
    if ext.lang == Language::Rust
        && r.kind == EdgeKind::TypeRef
        && crate::lang::rust::is_rust_builtin_type(&r.target_name)
    {
        let test = symbols.get(&r.from_symbol_id).is_some_and(|s| s.is_test);
        return match &r.qualifier {
            Some(qual) => rust_index.resolve_qualified_path(
                &ext.file,
                &r.from_symbol_id,
                qual,
                &r.target_name,
                test,
                true,
                symbols,
            ),
            None => rust_index.resolve_bare_call(
                &ext.file,
                &r.from_symbol_id,
                &r.target_name,
                test,
                true,
                symbols,
            ),
        };
    }
    if ext.lang == Language::Rust && r.kind == EdgeKind::VariantConstruct {
        let caller_is_test = symbols
            .get(&r.from_symbol_id)
            .map(|s| s.is_test)
            .unwrap_or(false);
        if let Some(ref qual) = r.qualifier {
            return rust_index.resolve_qualified_variant(
                &ext.file,
                &ext.package_or_module,
                &ext.imports,
                &r.from_symbol_id,
                qual,
                &r.target_name,
                caller_is_test,
                symbols,
            );
        }
        return rust_index.resolve_bare_variant(
            &ext.file,
            &ext.package_or_module,
            &ext.imports,
            &r.from_symbol_id,
            &r.target_name,
            caller_is_test,
            symbols,
        );
    }

    // Inline dispatch is conditional, never a name-only fallback edge.
    if matches!(
        r.receiver_chain.as_deref(),
        Some([ReceiverStep::GoInterface(_)])
    ) {
        return Vec::new();
    }

    // 0b. Precise Go receiver/field/method-return chain resolution
    if ext.lang == Language::Go
        && let Some(ref chain) = r.receiver_chain
        && let Some((target_type_id, 0)) =
            go_index.resolve_receiver_chain(ext, chain, by_pkg_name, symbols)
    {
        let mut results = Vec::new();
        // Preserve link to a package-level var/const qualifier (e.g. hooks.Run())
        // so callbacks registered in its initializer remain reachable.
        if let Some(ref qual) = r.qualifier {
            push_const_qualifier_refs(ext, qual, symbols, by_file_name, by_pkg_name, &mut results);
        }
        if let Some(method_opt) = go_index
            .effective_methods_by_type
            .get(&target_type_id)
            .and_then(|m| m.get(&r.target_name))
        {
            if let Some(method_id) = method_opt {
                results.push((method_id.clone(), Confidence::Resolved));
            }
            return results;
        }
        if symbols
            .get(&r.from_symbol_id)
            .map(|s| s.is_test)
            .unwrap_or(false)
            && let Some(test_method_id) = go_index
                .go_test_methods_by_type
                .get(&target_type_id)
                .and_then(|m| m.get(&r.target_name))
        {
            results.push((test_method_id.clone(), Confidence::Resolved));
            return results;
        }
        if symbols
            .get(&target_type_id)
            .map(|s| s.kind == SymbolKind::Interface)
            .unwrap_or(false)
        {
            if go_index
                .iface_method_sets
                .get(&target_type_id)
                .map(|ms| ms.contains(&r.target_name))
                .unwrap_or(false)
            {
                results.push((target_type_id, Confidence::Resolved));
            }
            return results;
        }
        // Known concrete local type without a matching method (e.g. struct field access or external embed):
        // return without falling through to noisy heuristic method matching.
        return results;
    }

    // 0c. Precise Rust receiver/field/method-return chain resolution
    if ext.lang == Language::Rust
        && let Some(ref chain) = r.receiver_chain
    {
        let resolved_targets: Vec<String> = rust_index
            .resolve_receiver_chains(
                ext,
                &r.from_symbol_id,
                chain,
                by_file_name,
                by_pkg_name,
                symbols,
            )
            .into_iter()
            .filter_map(|(tid, depth)| if depth == 0 { Some(tid) } else { None })
            .collect();
        if !resolved_targets.is_empty() {
            let caller_is_test = symbols
                .get(&r.from_symbol_id)
                .map(|s| s.is_test)
                .unwrap_or(false);
            let mut hits: Vec<(String, Confidence)> = Vec::new();
            let mut seen_ids: FxHashSet<String> = FxHashSet::default();
            for target_type_id in resolved_targets {
                let methods = rust_index.lookup_methods_on_type(
                    &target_type_id,
                    &r.target_name,
                    caller_is_test,
                );
                if !methods.is_empty() {
                    for id in methods {
                        if seen_ids.insert(id.clone()) {
                            hits.push((id, Confidence::Resolved));
                        }
                    }
                    continue;
                }
                if symbols
                    .get(&target_type_id)
                    .map(|s| s.kind == SymbolKind::Trait)
                    .unwrap_or(false)
                    && rust_index
                        .trait_methods
                        .get(&target_type_id)
                        .map(|ms| ms.contains(&r.target_name))
                        .unwrap_or(false)
                    && seen_ids.insert(target_type_id.clone())
                {
                    hits.push((target_type_id, Confidence::Resolved));
                }
            }
            if !hits.is_empty() {
                return hits;
            }
            return rust_index.resolve_extension_trait_methods(
                &ext.file,
                &r.from_symbol_id,
                &r.target_name,
                caller_is_test,
                symbols,
            );
        }
    }

    // 1. O(1) same-file match
    if r.qualifier.is_none() {
        if ext.lang == Language::Rust && matches!(r.kind, EdgeKind::Calls | EdgeKind::TypeRef) {
            let caller_is_test = symbols
                .get(&r.from_symbol_id)
                .map(|s| s.is_test)
                .unwrap_or(false);
            let bare = rust_index.resolve_bare_call(
                &ext.file,
                &r.from_symbol_id,
                &r.target_name,
                caller_is_test,
                r.kind == EdgeKind::TypeRef,
                symbols,
            );
            if !bare.is_empty() {
                return bare;
            }
        }
        if let Some(id) = by_file_name.get(&(ext.file.as_str(), r.target_name.as_str())) {
            let is_bare_method = ((ext.lang == Language::Rust && r.kind == EdgeKind::Calls)
                || ext.lang == Language::Go)
                && symbols
                    .get(id)
                    .map(|s| s.kind == SymbolKind::Method)
                    .unwrap_or(false);
            if !is_bare_method {
                return vec![(id.clone(), Confidence::Resolved)];
            }
        }
    }

    // 2. O(1) qualified match (Type.Method or Type::method)
    if let Some(ref qual) = r.qualifier {
        if ext.lang == Language::Go
            && let Some(imp_path) = qual.strip_prefix("go:linkname:")
        {
            let mut out: Vec<(String, Confidence)> = Vec::new();
            let mut seen: FxHashSet<&str> = FxHashSet::default();
            let matches_pkg = |s: &Symbol| -> bool {
                let dir = s.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                if imp_path.contains('/') {
                    if let Some(Some(path)) = go_modules.get(dir) {
                        return imp_path == path;
                    }
                    if dir.is_empty() {
                        imp_path.split('/').count() <= 3
                            && imp_path
                                .rsplit('/')
                                .next()
                                .is_some_and(|last| last == s.package_or_module)
                    } else {
                        import_path_matches_dir(imp_path, dir)
                    }
                } else {
                    dir == imp_path
                        || dir.ends_with(&format!("/{}", imp_path))
                        || s.package_or_module == imp_path
                        || s.package_or_module.ends_with(&format!("::{}", imp_path))
                }
            };
            if r.target_name.contains('.') {
                if let Some(ids) = by_lang_qname.get(&(Language::Go, r.target_name.as_str())) {
                    for id in ids {
                        if id != &r.from_symbol_id
                            && symbols.get(id).is_some_and(matches_pkg)
                            && seen.insert(id.as_str())
                        {
                            out.push((id.clone(), Confidence::Resolved));
                        }
                    }
                }
            } else if let Some(ids) = by_lang_name.get(&(Language::Go, r.target_name.as_str())) {
                for id in ids {
                    if id != &r.from_symbol_id
                        && symbols
                            .get(id)
                            .is_some_and(|s| s.kind != SymbolKind::Method && matches_pkg(s))
                        && seen.insert(id.as_str())
                    {
                        out.push((id.clone(), Confidence::Resolved));
                    }
                }
            }
            if let Some(peers) = go_index
                .linkname_peers
                .get(&(imp_path, r.target_name.as_str()))
            {
                for &peer_id in peers {
                    if peer_id != r.from_symbol_id.as_str() && seen.insert(peer_id) {
                        out.push((peer_id.to_string(), Confidence::Resolved));
                    }
                }
            }
            return out;
        }
        // Exact file-path qualifier (relative Svelte component, <script module>, or TS/JS relative import)
        if let Some(id) = by_file_name.get(&(qual.as_str(), r.target_name.as_str())) {
            return vec![(id.clone(), Confidence::Resolved)];
        }
        if matches!(
            ext.lang,
            Language::TypeScript | Language::JavaScript | Language::Svelte
        ) && known_files.contains(qual.as_str())
            && let Some((cls, method)) = r.target_name.split_once('.')
            && let Some(id) =
                ts_index.resolve_class_method(qual, cls, method, by_file_name, symbols)
        {
            return vec![(id, Confidence::Resolved)];
        }
        if rel_import_paths.contains(qual.as_str()) {
            // Select the first existing target module by path priority before looking up the binding
            // so we never fall through to a lower-priority file (e.g. worker/index.ts when worker.ts exists).
            let target_file =
                resolve_ts_module_file_for_file(&ext.file, qual, known_files, tsconfig_index);
            if let Some(tf) = target_file {
                if let Some(id) = resolve_ts_exported_symbol(
                    &tf,
                    &r.target_name,
                    known_files,
                    by_file_name,
                    symbols,
                    ts_star_reexports,
                    tsconfig_index,
                ) {
                    return vec![(id, Confidence::Resolved)];
                }
                if matches!(
                    ext.lang,
                    Language::TypeScript | Language::JavaScript | Language::Svelte
                ) && let Some((cls, method)) = r.target_name.split_once('.')
                    && let Some(id) =
                        ts_index.resolve_class_method(&tf, cls, method, by_file_name, symbols)
                {
                    return vec![(id, Confidence::Resolved)];
                }
            }
            return Vec::new();
        }
        if let Some(raw_spec) = qual.strip_prefix("mod:") {
            let resolved = if let Some(cached) = mod_spec_cache.get(qual.as_str()) {
                cached.clone()
            } else {
                let res =
                    resolve_ts_module_file_for_file(&ext.file, qual, known_files, tsconfig_index);
                mod_spec_cache.insert(qual.clone(), res.clone());
                res
            };
            if let Some(tf) = resolved {
                if let Some(id) = resolve_ts_exported_symbol(
                    &tf,
                    &r.target_name,
                    known_files,
                    by_file_name,
                    symbols,
                    ts_star_reexports,
                    tsconfig_index,
                ) {
                    return vec![(id, Confidence::Resolved)];
                }
                if matches!(
                    ext.lang,
                    Language::TypeScript | Language::JavaScript | Language::Svelte
                ) && let Some((cls, method)) = r.target_name.split_once('.')
                    && let Some(id) =
                        ts_index.resolve_class_method(&tf, cls, method, by_file_name, symbols)
                {
                    return vec![(id, Confidence::Resolved)];
                }
                return Vec::new();
            }
            // Preserve fallback for unconfigured Svelte component aliases (e.g. `@ui/Btn.svelte`).
            if raw_spec.ends_with(".svelte")
                && r.kind == EdgeKind::TemplateRef
                && let Some(ids) = by_lang_name.get(&(ext.lang, r.target_name.as_str()))
                && ids.len() <= 3
            {
                return ids
                    .iter()
                    .map(|id| (id.clone(), Confidence::Heuristic))
                    .collect();
            }
            return Vec::new();
        }
        if qual.ends_with(".svelte")
            && (r.kind == EdgeKind::TemplateRef || r.target_name == "<script:module>")
        {
            return Vec::new();
        }

        for sep in [".", "::"] {
            qbuf.clear();
            qbuf.push_str(qual);
            qbuf.push_str(sep);
            qbuf.push_str(&r.target_name);
            if let Some(ids) = by_lang_qname.get(&(ext.lang, qbuf.as_str())) {
                let visible_ids: Vec<&String> = if ext.lang == Language::Rust {
                    ids.iter()
                        .filter(|id| {
                            symbols
                                .get(*id)
                                .is_some_and(|s| rust_index.is_visible_from_file(&ext.file, s))
                        })
                        .collect()
                } else {
                    ids.iter().collect()
                };
                if !visible_ids.is_empty() && visible_ids.len() <= 3 {
                    return visible_ids
                        .into_iter()
                        .map(|id| (id.clone(), Confidence::Resolved))
                        .collect();
                }
            }
        }

        // Rust associated call through a type or module-qualified type (e.g. `TypeAlias::new()`,
        // `imp::SleepInhibitor::new()`).
        let is_rust_path_qual = ext.lang == Language::Rust
            && !qual.is_empty()
            && qual
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':');
        if is_rust_path_qual
            && r.kind == EdgeKind::Calls
            && qual
                .rsplit("::")
                .next()
                .is_some_and(|s| s.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
        {
            let caller_is_test = symbols
                .get(&r.from_symbol_id)
                .map(|s| s.is_test)
                .unwrap_or(false);
            let tids = rust_index.resolve_direct_types(
                &ext.file,
                &ext.package_or_module,
                &ext.imports,
                &r.from_symbol_id,
                qual,
                caller_is_test,
                symbols,
            );
            if !tids.is_empty() {
                let mut out = Vec::new();
                let mut seen_ids: FxHashSet<String> = FxHashSet::default();
                for tid in tids {
                    for id in rust_index.lookup_direct_methods_on_type(
                        &tid,
                        &r.target_name,
                        caller_is_test,
                    ) {
                        if seen_ids.insert(id.clone()) {
                            out.push((id, Confidence::Resolved));
                        }
                    }
                }
                return out;
            }
        }

        // Rust module-qualified function/const/type refs (e.g. auth::connect, types::Config)
        if is_rust_path_qual && qual.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
            let caller_is_test = symbols
                .get(&r.from_symbol_id)
                .map(|s| s.is_test)
                .unwrap_or(false);
            let include_types = r.kind == EdgeKind::TypeRef;
            let path_matches = rust_index.resolve_qualified_path(
                &ext.file,
                &r.from_symbol_id,
                qual,
                &r.target_name,
                caller_is_test,
                include_types,
                symbols,
            );
            if !path_matches.is_empty() {
                return path_matches;
            }
            let mod_matches = rust_index.resolve_rust_module_qualified(
                ext,
                qual,
                &r.target_name,
                by_pkg_name,
                include_types,
                symbols,
            );
            if !mod_matches.is_empty() {
                let visible: Vec<(String, Confidence)> = mod_matches
                    .into_iter()
                    .filter(|(id, _)| {
                        symbols
                            .get(id)
                            .is_some_and(|s| rust_index.is_visible_from_file(&ext.file, s))
                    })
                    .collect();
                if !visible.is_empty() {
                    return visible;
                }
            }
        }

        // Bug A: If qualifier is a Rust type or module path (contains `::` or starts with an
        // uppercase ASCII letter, excluding SCREAMING_SNAKE_CASE const/static receivers) and failed
        // to resolve to a local workspace type/module above, it is an external/stdlib path (e.g.
        // `BTreeMap::new()`, `anyhow::Error::new()`). Do NOT fall through to receiver-variable
        // same-file/package/global method fallbacks.
        let is_screaming_const = qual.len() >= 2
            && !qual.contains("::")
            && qual
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        let is_rust_unresolved_type_path = is_rust_path_qual
            && r.kind == EdgeKind::Calls
            && r.receiver_chain.is_none()
            && !is_screaming_const
            && (qual.contains("::") || qual.chars().next().is_some_and(|c| c.is_ascii_uppercase()));
        if is_rust_unresolved_type_path {
            return Vec::new();
        }

        // Package-qualified lookup (e.g. launch.Run(), composition.NativeRenderer())
        if let Some(imp_path) = alias_map.get(qual.as_str()).copied() {
            let pkg_keys = pkg_keys_for_import(imp_path, Some(qual.as_str()));
            for pkg_key in pkg_keys {
                if let Some(ids) = by_pkg_name.get(&(ext.lang, pkg_key, r.target_name.as_str())) {
                    let narrowed: Vec<String> = ids
                        .iter()
                        .filter(|id| {
                            symbols
                                .get(*id)
                                .map(|s| {
                                    if s.kind == SymbolKind::Method {
                                        return false;
                                    }
                                    let dir = s.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                                    if ext.lang == Language::Go {
                                        go_import_matches_dir(imp_path, dir, go_modules)
                                    } else {
                                        import_path_matches_dir(imp_path, dir)
                                    }
                                })
                                .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    if !narrowed.is_empty() && narrowed.len() <= 4 {
                        return narrowed
                            .into_iter()
                            .map(|id| (id, Confidence::Resolved))
                            .collect();
                    }
                }
            }
            return Vec::new();
        }

        // Non-package qualifier (receiver variable like c.Close()): prefer same-file method match first
        let mut results = Vec::new();
        let mut found_method = false;
        // If qualifier is a same-file or same-package var/const (e.g. Go hooks.Run()),
        // link the var itself so callbacks registered in its initializer remain reachable.
        push_const_qualifier_refs(ext, qual, symbols, by_file_name, by_pkg_name, &mut results);
        if let Some(Some(id)) =
            by_file_method_name.get(&(ext.file.as_str(), r.target_name.as_str()))
            && id != &r.from_symbol_id
        {
            results.push((id.clone(), Confidence::Resolved));
            found_method = true;
        }
        // For Rust receiver calls where receiver type is external (e.g. sqlx::SqliteConnection),
        // check extension traits explicitly in scope before falling back to package/global heuristics.
        if !found_method && ext.lang == Language::Rust && r.kind == EdgeKind::Calls {
            let caller_is_test = symbols
                .get(&r.from_symbol_id)
                .map(|s| s.is_test)
                .unwrap_or(false);
            let ext_traits = rust_index.resolve_extension_trait_methods(
                &ext.file,
                &r.from_symbol_id,
                &r.target_name,
                caller_is_test,
                symbols,
            );
            if !ext_traits.is_empty() {
                results.extend(ext_traits);
                return results;
            }
        }
        // Fall back to combined same-package + imported-package methods when same-file lookup finds
        // nothing, so an unrelated same-package method never shadows an imported receiver's method.
        if !found_method {
            // Prefer a visible owner named by the receiver over unrelated
            // same-package methods, including for chained receivers.
            if ext.lang == Language::Rust && r.kind == EdgeKind::Calls {
                let by_owner = |receiver: &str| {
                    rust_index.methods_for_receiver(
                        &ext.file,
                        &r.from_symbol_id,
                        &r.target_name,
                        receiver,
                    )
                };
                let eff_qual = effective_rust_receiver_qual(qual, r.receiver_chain.as_deref());
                let mut owner_matched = by_owner(eff_qual);
                if owner_matched.is_empty() && eff_qual != qual.as_str() {
                    owner_matched = by_owner(qual);
                }
                if !owner_matched.is_empty() && owner_matched.len() <= 4 {
                    let conf = if owner_matched.len() == 1 {
                        Confidence::Resolved
                    } else {
                        Confidence::Heuristic
                    };
                    for id in owner_matched {
                        results.push((id.clone(), conf));
                    }
                    return results;
                }
            }

            let mut seen_methods: FxHashSet<&str> = FxHashSet::default();
            let mut candidate_methods: Vec<String> = Vec::new();
            let mut too_many = false;
            if !ext.package_or_module.is_empty() {
                if let Some(ids) = by_pkg_name.get(&(
                    ext.lang,
                    ext.package_or_module.as_str(),
                    r.target_name.as_str(),
                )) {
                    for id in ids {
                        if id != &r.from_symbol_id
                            && symbols.get(id).is_some_and(|s| {
                                s.kind == SymbolKind::Method
                                    && (ext.lang != Language::Rust
                                        || rust_index.is_visible_from_file(&ext.file, s))
                            })
                            && seen_methods.insert(id.as_str())
                        {
                            candidate_methods.push(id.clone());
                            if candidate_methods.len() > 4 {
                                too_many = true;
                                break;
                            }
                        }
                    }
                }
            }
            let mut seen_imps: FxHashSet<&str> = FxHashSet::default();
            'imps: for &imp_path in alias_map.values() {
                if too_many {
                    break;
                }
                if !seen_imps.insert(imp_path) {
                    continue;
                }
                for pkg_key in pkg_keys_for_import(imp_path, None) {
                    if let Some(ids) = by_pkg_name.get(&(ext.lang, pkg_key, r.target_name.as_str()))
                    {
                        for id in ids {
                            let is_matching_method = symbols
                                .get(id)
                                .map(|s| {
                                    if s.kind != SymbolKind::Method {
                                        return false;
                                    }
                                    if ext.lang == Language::Rust
                                        && !rust_index.is_visible_from_file(&ext.file, s)
                                    {
                                        return false;
                                    }
                                    let dir = s.file.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
                                    if ext.lang == Language::Go {
                                        go_import_matches_dir(imp_path, dir, go_modules)
                                    } else {
                                        import_path_matches_dir(imp_path, dir)
                                    }
                                })
                                .unwrap_or(false);
                            if is_matching_method && seen_methods.insert(id.as_str()) {
                                candidate_methods.push(id.clone());
                                if candidate_methods.len() > 4 {
                                    too_many = true;
                                    break 'imps;
                                }
                            }
                        }
                    }
                }
            }
            if !too_many && !candidate_methods.is_empty() && candidate_methods.len() <= 4 {
                let conf = if candidate_methods.len() == 1 {
                    Confidence::Resolved
                } else {
                    Confidence::Heuristic
                };
                for id in candidate_methods {
                    results.push((id, conf));
                }
            }
        }
        if !results.is_empty() {
            return results;
        }
    }

    // 3. O(1) same-package/module match
    if !ext.package_or_module.is_empty() {
        if let Some(ids) = by_pkg_name.get(&(
            ext.lang,
            ext.package_or_module.as_str(),
            r.target_name.as_str(),
        )) {
            let filtered: Vec<&String> =
                if (ext.lang == Language::Rust
                    && r.qualifier.is_none()
                    && r.kind == EdgeKind::Calls)
                    || (ext.lang == Language::Go && r.qualifier.is_none())
                {
                    ids.iter()
                        .filter(|id| {
                            symbols
                                .get(*id)
                                .map(|s| {
                                    s.kind != SymbolKind::Method
                                        && (ext.lang != Language::Rust
                                            || rust_index.is_visible_from_file(&ext.file, s))
                                })
                                .unwrap_or(false)
                        })
                        .take(5)
                        .collect()
                } else if r.qualifier.is_some() {
                    let ts_family = matches!(
                        ext.lang,
                        Language::TypeScript | Language::JavaScript | Language::Svelte
                    ) && r.kind == EdgeKind::Calls;
                    ids.iter()
                        .filter(|id| {
                            *id != &r.from_symbol_id
                                && symbols.get(*id).is_some_and(|s| {
                                    (!ts_family || s.kind == SymbolKind::Method)
                                        && (ext.lang != Language::Rust
                                            || rust_index.is_visible_from_file(&ext.file, s))
                                })
                        })
                        .take(5)
                        .collect()
                } else {
                    ids.iter()
                        .filter(|id| {
                            ext.lang != Language::Rust
                                || symbols
                                    .get(*id)
                                    .is_some_and(|s| rust_index.is_visible_from_file(&ext.file, s))
                        })
                        .take(5)
                        .collect()
                };
            if !filtered.is_empty() && filtered.len() <= 4 {
                return filtered
                    .into_iter()
                    .map(|id| (id.clone(), Confidence::Resolved))
                    .collect();
            }
        }
    }

    // 4. Bounded global/import lookup (only when candidate set is small)
    if r.target_name == "<default>" {
        return Vec::new();
    }
    if let Some(cands) = by_lang_name.get(&(ext.lang, r.target_name.as_str())) {
        let cands: Vec<&String> = if ext.lang == Language::Rust
            && r.qualifier.is_none()
            && r.kind == EdgeKind::Calls
        {
            cands
                .iter()
                .filter(|id| {
                    symbols
                        .get(*id)
                        .map(|s| {
                            s.kind != SymbolKind::Method
                                && rust_index.is_visible_from_file(&ext.file, s)
                        })
                        .unwrap_or(false)
                })
                .take(17)
                .collect()
        } else if ext.lang == Language::Rust && r.qualifier.is_some() && r.kind == EdgeKind::Calls {
            cands
                .iter()
                .filter(|id| {
                    symbols
                        .get(*id)
                        .map(|s| {
                            s.kind == SymbolKind::Method
                                && rust_index.is_visible_from_file(&ext.file, s)
                        })
                        .unwrap_or(false)
                })
                .take(17)
                .collect()
        } else if matches!(
            ext.lang,
            Language::TypeScript | Language::JavaScript | Language::Svelte
        ) && r.qualifier.is_some()
            && r.kind == EdgeKind::Calls
        {
            cands
                .iter()
                .filter(|id| {
                    symbols
                        .get(*id)
                        .map(|s| s.kind == SymbolKind::Method)
                        .unwrap_or(false)
                })
                .take(17)
                .collect()
        } else {
            cands
                .iter()
                .filter(|id| {
                    ext.lang != Language::Rust
                        || symbols
                            .get(*id)
                            .is_some_and(|s| rust_index.is_visible_from_file(&ext.file, s))
                })
                .take(17)
                .collect()
        };
        if cands.len() == 1 {
            return vec![(cands[0].clone(), Confidence::Heuristic)];
        }
        if cands.len() <= 16 && !ext.imports.is_empty() {
            let imported: Vec<String> = cands
                .iter()
                .filter(|id| {
                    symbols
                        .get(**id)
                        .map(|s| {
                            if ext.lang == Language::Rust {
                                rust_index.imports_match_symbol(&ext.imports, s)
                            } else {
                                ext.imports.iter().any(|imp| {
                                    let clean =
                                        imp.trim_start_matches("./").trim_start_matches("../");
                                    !clean.is_empty()
                                        && (s.file.contains(clean)
                                            || s.package_or_module.contains(clean))
                                })
                            }
                        })
                        .unwrap_or(false)
                })
                .map(|id| (*id).clone())
                .collect();
            if !imported.is_empty() && imported.len() <= 4 {
                return imported
                    .into_iter()
                    .map(|id| (id, Confidence::Resolved))
                    .collect();
            }
        }
        if cands.len() <= 3 && r.target_name.len() >= 5 {
            return cands
                .iter()
                .map(|id| ((*id).clone(), Confidence::Heuristic))
                .collect();
        }
        if matches!(
            ext.lang,
            Language::TypeScript | Language::JavaScript | Language::Svelte
        ) && r.kind == EdgeKind::Calls
            && cands.len() <= 16
            && let Some(ref qual) = r.qualifier
        {
            let qual_leaf = qual.rsplit('.').next().unwrap_or(qual);
            let cls_matched: Vec<&String> = cands
                .iter()
                .copied()
                .filter(|id| {
                    symbols
                        .get(*id)
                        .and_then(|s| s.qualified_name.split('.').next())
                        .is_some_and(|cls| cls.eq_ignore_ascii_case(qual_leaf))
                })
                .collect();
            if cls_matched.len() == 1 {
                return vec![(cls_matched[0].clone(), Confidence::Heuristic)];
            }
            if cls_matched.len() > 1
                && let Some(top_dir) = ext.file.split('/').next()
            {
                let same_dir: Vec<&String> = cls_matched
                    .into_iter()
                    .filter(|id| {
                        symbols
                            .get(*id)
                            .is_some_and(|s| s.file.split('/').next() == Some(top_dir))
                    })
                    .collect();
                if same_dir.len() == 1 {
                    return vec![(same_dir[0].clone(), Confidence::Heuristic)];
                }
            }
        }
    }

    Vec::new()
}

fn effective_rust_receiver_qual<'a>(qual: &'a str, chain: Option<&'a [ReceiverStep]>) -> &'a str {
    if let Some(steps) = chain {
        for step in steps.iter().rev() {
            match step {
                ReceiverStep::Field(name) => return name.as_str(),
                ReceiverStep::MethodCall { name, .. }
                    if !matches!(
                        name.as_str(),
                        "clone"
                            | "as_ref"
                            | "as_mut"
                            | "deref"
                            | "unwrap"
                            | "expect"
                            | "ok"
                            | "borrow"
                            | "lock"
                            | "read"
                            | "write"
                            | "into"
                            | "to_owned"
                    ) =>
                {
                    return name.as_str();
                }
                ReceiverStep::Call { name, .. } => return name.as_str(),
                ReceiverStep::Type(ty) if qual == "_expr" => return ty.as_str(),
                _ => continue,
            }
        }
    }
    qual
}

fn pkg_keys_for_import<'a>(imp_path: &'a str, extra: Option<&'a str>) -> Vec<&'a str> {
    let mut pkg_keys = Vec::new();
    if let Some(last) = imp_path.rsplit('/').next() {
        pkg_keys.push(last);
        if last.starts_with('v') && last[1..].chars().all(|c| c.is_ascii_digit()) {
            if let Some(prev) = imp_path.rsplit('/').nth(1) {
                pkg_keys.push(prev);
            }
        }
    }
    if let Some(q) = extra {
        if !pkg_keys.contains(&q) {
            pkg_keys.push(q);
        }
    }
    pkg_keys
}

// discover_go_modules orders nested modules before their parents. Only
// fall back to directory suffixes when no manifest covers this package.
fn go_package_path(dir: &str, modules: &[(String, String)]) -> Option<String> {
    modules.iter().find_map(|(root, path)| {
        let sub = if root.is_empty() {
            dir
        } else if dir == root {
            ""
        } else {
            dir.strip_prefix(root)?.strip_prefix('/')?
        };
        Some(if sub.is_empty() {
            path.clone()
        } else {
            format!("{path}/{sub}")
        })
    })
}

fn go_import_matches_dir(import: &str, dir: &str, modules: &HashMap<&str, Option<String>>) -> bool {
    match modules.get(dir) {
        Some(Some(path)) => import == path,
        _ => import_path_matches_dir(import, dir),
    }
}

fn import_path_matches_dir(imp_path: &str, dir: &str) -> bool {
    let imp_tail = imp_path
        .split('/')
        .skip(1) // drop domain/module prefix when present
        .collect::<Vec<_>>()
        .join("/");
    if imp_path.contains('/') {
        dir == imp_path
            || (!imp_tail.is_empty()
                && (dir == imp_tail || dir.ends_with(&format!("/{}", imp_tail))))
            || (!dir.is_empty() && imp_path.ends_with(&format!("/{}", dir)))
            || (dir.is_empty() && imp_path.split('/').count() <= 3)
    } else {
        dir == imp_path
    }
}
