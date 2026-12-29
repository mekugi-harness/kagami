use crate::graph::InterfaceImpl;
use crate::model::{
    Confidence, DocUnit, Edge, EdgeKind, FileDocRef, FileExtract, Language, Span, Symbol,
    UnresolvedDocLink,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

pub const PARSER_VERSION: u32 = 39;

const CACHE_MAGIC: &[u8; 8] = b"KAGAMI02";
const MANIFEST_MAGIC: &[u8; 8] = b"KAGAMIM2";
const GRAPH_MAGIC: &[u8; 8] = b"KAGAMIG3";
const BLOB_MAGIC: &[u8; 8] = b"KAGAMIB1";
const IR_MANIFEST_MAGIC: &[u8; 8] = b"KAGAMIN1";
const IR_SIG_MAGIC: &[u8; 8] = b"KAGAMIS1";
const HEADER_LEN: usize = 12; // 8-byte magic + 4-byte LE version
const ZSTD_LEVEL: i32 = 3;

static CLI_CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Override the process-wide base directory used by `CacheStore::new`.
/// Typically called once from CLI argument parsing when `--cache-dir` is passed.
pub fn set_cache_base_dir_override(dir: PathBuf) {
    let _ = CLI_CACHE_DIR.set(dir);
}

/// Resolve the base directory for kagami's externalized cache storage.
/// Precedence: explicit override > `--cache-dir` process override > `KAGAMI_CACHE_DIR` >
/// `$XDG_CACHE_HOME/kagami` > `$HOME/.cache/kagami` > system temp fallback.
pub fn resolve_cache_base_dir(override_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = override_dir {
        return dir.to_path_buf();
    }
    if let Some(dir) = CLI_CACHE_DIR.get() {
        return dir.clone();
    }
    if let Some(dir) = std::env::var_os("KAGAMI_CACHE_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        let p = PathBuf::from(xdg);
        if p.is_absolute() {
            return p.join("kagami");
        }
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache").join("kagami");
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return PathBuf::from(local).join("kagami").join("cache");
    }
    std::env::temp_dir().join("kagami-cache")
}

/// Compute a stable per-checkout cache directory under `base_dir/checkouts/`.
pub fn checkout_cache_dir(root: &Path, base_dir: &Path) -> PathBuf {
    let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon_str = canon.to_string_lossy();
    let hash = blake3::hash(canon_str.as_bytes()).to_hex();
    let raw_name = canon.file_name().and_then(|s| s.to_str()).unwrap_or("repo");
    let sanitized: String = raw_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    let label = if sanitized.is_empty() {
        "repo"
    } else {
        sanitized.as_str()
    };
    base_dir
        .join("checkouts")
        .join(format!("{}-{}", label, &hash[..16]))
}

/// Resolve the canonical `git-common-dir` for a git repository or linked worktree without
/// spawning a subprocess. Returns `None` if `root` is not a git checkout root.
pub fn detect_git_common_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return crate::config::has_git_dir_layout(&dot_git)
            .then(|| fs::canonicalize(&dot_git).unwrap_or(dot_git));
    }
    if !meta.is_file() {
        return None;
    }
    let text = fs::read_to_string(&dot_git).ok()?;
    let gitdir_raw = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if gitdir_raw.is_empty() {
        return None;
    }
    let gitdir_path = {
        let p = PathBuf::from(gitdir_raw);
        if p.is_absolute() { p } else { root.join(p) }
    };
    let commondir_file = gitdir_path.join("commondir");
    if let Ok(common_raw) = fs::read_to_string(&commondir_file) {
        let trimmed = common_raw.trim();
        if !trimmed.is_empty() {
            let cp = PathBuf::from(trimmed);
            let resolved = if cp.is_absolute() {
                cp
            } else {
                gitdir_path.join(cp)
            };
            return Some(fs::canonicalize(&resolved).unwrap_or(resolved));
        }
    }
    Some(fs::canonicalize(&gitdir_path).unwrap_or(gitdir_path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileStat {
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub size: u64,
    pub ctime_secs: i64,
    pub ctime_nanos: i64,
    pub ino: u64,
}

impl FileStat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let size = meta.len();
        let modified = meta.modified().ok()?;
        let (mtime_secs, mtime_nanos) = match modified.duration_since(UNIX_EPOCH) {
            Ok(dur) => (dur.as_secs() as i64, dur.subsec_nanos()),
            Err(err) => {
                let dur = err.duration();
                (-(dur.as_secs() as i64), dur.subsec_nanos())
            }
        };
        #[cfg(unix)]
        let (ctime_secs, ctime_nanos, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.ctime(), meta.ctime_nsec(), meta.ino())
        };
        #[cfg(not(unix))]
        let (ctime_secs, ctime_nanos, ino) = (0, 0, 0);
        Some(Self {
            mtime_secs,
            mtime_nanos,
            size,
            ctime_secs,
            ctime_nanos,
            ino,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedFile {
    pub stat: FileStat,
    pub extract: FileExtract,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CacheData {
    pub version: u32,
    #[serde(default)]
    pub md_fp: [u8; 32],
    pub files: HashMap<String, CachedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub rel_path: String,
    pub lang: Language,
    pub stat: FileStat,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CargoManifestEntry {
    pub rel_path: String,
    pub stat: FileStat,
    pub blake3: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphManifest {
    pub version: u32,
    pub fingerprint: [u8; 32],
    pub files: Vec<ManifestEntry>,
    pub cargo_manifests: Vec<CargoManifestEntry>,
    /// Non-indexed paths whose filesystem existence influenced Markdown graph resolution
    /// (unindexed link targets and package-root marker candidates beside READMEs).
    #[serde(default)]
    pub watched_paths: Vec<(String, bool)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrManifest {
    pub version: u32,
    pub fingerprint: [u8; 32],
    pub files: Vec<ManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrSigEntry {
    pub symbol_id: String,
    pub name: String,
    pub file_idx: u32,
    pub lang: Language,
    pub span: Span,
    pub is_doc_fence: bool,
    pub is_test: bool,
    pub nodes: u32,
    pub exact_hash: [u8; 32],
    pub minhash_lo: [u64; 32],
    pub minhash_hi: [u64; 32],
    pub features: Vec<(u64, u32)>,
}

impl IrSigEntry {
    #[inline]
    pub fn minhash_row(&self, idx: usize) -> u64 {
        if idx < 32 {
            self.minhash_lo[idx]
        } else {
            self.minhash_hi[idx - 32]
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrSigCache {
    pub version: u32,
    pub fingerprint: [u8; 32],
    pub strict_literals: bool,
    pub files: Vec<String>,
    pub funcs: Vec<IrSigEntry>,
    pub doc_units: Vec<DocUnit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactEdge {
    pub from: u32,
    pub to: u32,
    pub kind: EdgeKind,
    pub confidence: Confidence,
    pub file_idx: u32,
    pub line: u32,
    pub cross_lang: bool,
    pub via_bridge: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactInterfaceImpl {
    pub receiver_type_idx: u32,
    pub interface_idx: u32,
    pub method_indices: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactFileDocRef {
    pub from: u32,
    pub target_file_idx: u32,
    pub target_lang: Language,
    #[serde(default)]
    pub target_is_test: bool,
    pub line: u32,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphSnapshot {
    pub version: u32,
    pub fingerprint: [u8; 32],
    pub symbols: Vec<Symbol>,
    pub files: Vec<String>,
    pub bridges: Vec<String>,
    pub edges: Vec<CompactEdge>,
    pub interface_impls: Vec<CompactInterfaceImpl>,
    #[serde(default)]
    pub unresolved_doc_links: Vec<UnresolvedDocLink>,
    #[serde(default)]
    pub file_doc_refs: Vec<CompactFileDocRef>,
    #[serde(default)]
    pub go_build_tagged_files: Vec<String>,
}

/// Compact query representation. Only this private edge stream can refer
/// to target lists: the first list has index `graph.symbols.len()`.
#[derive(Serialize, Deserialize)]
pub struct QuerySnapshot {
    pub(crate) graph: GraphSnapshot,
    pub(crate) field_groups: Vec<Vec<u32>>,
}

impl QuerySnapshot {
    pub(crate) fn new(
        mut graph: GraphSnapshot,
        targets: Vec<Vec<String>>,
        reads: Vec<(usize, usize)>,
    ) -> Self {
        let field_groups = targets
            .into_iter()
            .map(|ids| {
                ids.into_iter()
                    .map(|id| {
                        graph
                            .symbols
                            .binary_search_by(|s| s.id.cmp(&id))
                            .expect("indexed Rust field") as u32
                    })
                    .collect()
            })
            .collect();
        for (edge, group) in reads {
            graph.edges[edge].to = (graph.symbols.len() + group) as u32;
        }
        Self {
            graph,
            field_groups,
        }
    }

    // Public snapshots and SCIP expose individual edges. Merge typed and
    // ambiguous reads in source order, keeping the first line and confidence.
    pub(crate) fn expand(mut self) -> GraphSnapshot {
        if self.field_groups.is_empty() {
            return self.graph;
        }
        let n = self.graph.symbols.len();
        let mut seen = rustc_hash::FxHashSet::default();
        let mut edges = Vec::new();
        for edge in self.graph.edges {
            if edge.kind != EdgeKind::FieldRead {
                edges.push(edge);
                continue;
            }
            let targets = if (edge.to as usize) < n {
                std::slice::from_ref(&edge.to)
            } else {
                &self.field_groups[edge.to as usize - n]
            };
            for &to in targets {
                if edge.from != to && seen.insert((edge.from, to)) {
                    edges.push(CompactEdge { to, ..edge.clone() });
                }
            }
        }
        self.graph.edges = edges;
        self.graph
    }
}

pub struct GraphParts {
    pub symbols: HashMap<String, Symbol>,
    pub edges: Vec<Edge>,
    pub outgoing: HashMap<String, Vec<usize>>,
    pub incoming: HashMap<String, Vec<usize>>,
    pub interface_impls: Vec<InterfaceImpl>,
    pub unresolved_doc_links: Vec<UnresolvedDocLink>,
    pub file_doc_refs: Vec<FileDocRef>,
    pub go_build_tagged_files: HashSet<String>,
}

impl GraphSnapshot {
    pub fn from_graph_parts(
        fingerprint: [u8; 32],
        symbols: &HashMap<String, Symbol>,
        edges: &[Edge],
        interface_impls: &[InterfaceImpl],
        unresolved_doc_links: &[UnresolvedDocLink],
        file_doc_refs: &[FileDocRef],
        go_build_tagged_files: &HashSet<String>,
    ) -> Option<Self> {
        let mut sym_vec: Vec<Symbol> = symbols.values().cloned().collect();
        sym_vec.sort_by(|a, b| a.id.cmp(&b.id));
        let sym_idx: rustc_hash::FxHashMap<&str, u32> = sym_vec
            .iter()
            .enumerate()
            .map(|(i, s)| (s.id.as_str(), i as u32))
            .collect();

        let mut file_map: rustc_hash::FxHashMap<&str, u32> = rustc_hash::FxHashMap::default();
        let mut files: Vec<String> = Vec::new();
        let mut bridge_map: rustc_hash::FxHashMap<&str, u32> = rustc_hash::FxHashMap::default();
        let mut bridges: Vec<String> = Vec::new();

        let mut compact_edges = Vec::with_capacity(edges.len());
        for e in edges {
            let &from = sym_idx.get(e.from.as_str())?;
            let &to = sym_idx.get(e.to.as_str())?;
            let file_idx = match file_map.get(e.file.as_str()) {
                Some(&idx) => idx,
                None => {
                    let idx = files.len() as u32;
                    file_map.insert(e.file.as_str(), idx);
                    files.push(e.file.clone());
                    idx
                }
            };
            let via_bridge = e.via_bridge.as_deref().map(|b| match bridge_map.get(b) {
                Some(&idx) => idx,
                None => {
                    let idx = bridges.len() as u32;
                    bridge_map.insert(b, idx);
                    bridges.push(b.to_string());
                    idx
                }
            });
            compact_edges.push(CompactEdge {
                from,
                to,
                kind: e.kind,
                confidence: e.confidence,
                file_idx,
                line: e.line as u32,
                cross_lang: e.cross_lang,
                via_bridge,
            });
        }

        let mut compact_ifaces = Vec::with_capacity(interface_impls.len());
        for imp in interface_impls {
            let &receiver_type_idx = sym_idx.get(imp.receiver_type_id.as_str())?;
            let &interface_idx = sym_idx.get(imp.interface_id.as_str())?;
            let mut method_indices = Vec::with_capacity(imp.method_ids.len());
            for mid in &imp.method_ids {
                method_indices.push(*sym_idx.get(mid.as_str())?);
            }
            compact_ifaces.push(CompactInterfaceImpl {
                receiver_type_idx,
                interface_idx,
                method_indices,
            });
        }

        let mut compact_file_doc_refs = Vec::with_capacity(file_doc_refs.len());
        for fdr in file_doc_refs {
            let &from = sym_idx.get(fdr.from_symbol_id.as_str())?;
            let target_file_idx = match file_map.get(fdr.target_file.as_str()) {
                Some(&idx) => idx,
                None => {
                    let idx = files.len() as u32;
                    file_map.insert(fdr.target_file.as_str(), idx);
                    files.push(fdr.target_file.clone());
                    idx
                }
            };
            compact_file_doc_refs.push(CompactFileDocRef {
                from,
                target_file_idx,
                target_lang: fdr.target_lang,
                target_is_test: fdr.target_is_test,
                line: fdr.line as u32,
                confidence: fdr.confidence,
            });
        }

        let mut tagged_files: Vec<String> = go_build_tagged_files.iter().cloned().collect();
        tagged_files.sort();

        Some(Self {
            version: PARSER_VERSION,
            fingerprint,
            symbols: sym_vec,
            files,
            bridges,
            edges: compact_edges,
            interface_impls: compact_ifaces,
            unresolved_doc_links: unresolved_doc_links.to_vec(),
            file_doc_refs: compact_file_doc_refs,
            go_build_tagged_files: tagged_files,
        })
    }

    pub fn into_graph_parts(self) -> Option<GraphParts> {
        let n_syms = self.symbols.len();
        let sym_ids: Vec<String> = self.symbols.iter().map(|s| s.id.clone()).collect();
        let mut out_vecs: Vec<Vec<usize>> = vec![Vec::new(); n_syms];
        let mut in_vecs: Vec<Vec<usize>> = vec![Vec::new(); n_syms];
        let mut edges = Vec::with_capacity(self.edges.len());
        for (idx, ce) in self.edges.into_iter().enumerate() {
            let from_idx = ce.from as usize;
            let to_idx = ce.to as usize;
            let from = sym_ids.get(from_idx)?.clone();
            let to = sym_ids.get(to_idx)?.clone();
            let file = self.files.get(ce.file_idx as usize)?.clone();
            let via_bridge = match ce.via_bridge {
                Some(idx) => Some(self.bridges.get(idx as usize)?.clone()),
                None => None,
            };
            out_vecs[from_idx].push(idx);
            in_vecs[to_idx].push(idx);
            edges.push(Edge {
                from,
                to,
                kind: ce.kind,
                confidence: ce.confidence,
                file,
                line: ce.line as usize,
                cross_lang: ce.cross_lang,
                via_bridge,
            });
        }

        let mut interface_impls = Vec::with_capacity(self.interface_impls.len());
        for ci in self.interface_impls {
            let receiver_type_id = sym_ids.get(ci.receiver_type_idx as usize)?.clone();
            let interface_id = sym_ids.get(ci.interface_idx as usize)?.clone();
            let mut method_ids = Vec::with_capacity(ci.method_indices.len());
            for idx in ci.method_indices {
                method_ids.push(sym_ids.get(idx as usize)?.clone());
            }
            interface_impls.push(InterfaceImpl {
                receiver_type_id,
                interface_id,
                method_ids,
            });
        }

        let mut file_doc_refs = Vec::with_capacity(self.file_doc_refs.len());
        for cf in self.file_doc_refs {
            let from_symbol_id = sym_ids.get(cf.from as usize)?.clone();
            let target_file = self.files.get(cf.target_file_idx as usize)?.clone();
            file_doc_refs.push(FileDocRef {
                from_symbol_id,
                target_file,
                target_lang: cf.target_lang,
                target_is_test: cf.target_is_test,
                line: cf.line as usize,
                confidence: cf.confidence,
            });
        }

        let mut symbols = HashMap::with_capacity(self.symbols.len());
        for sym in self.symbols {
            symbols.insert(sym.id.clone(), sym);
        }

        let mut outgoing = HashMap::with_capacity(n_syms);
        let mut incoming = HashMap::with_capacity(n_syms);
        for (i, id) in sym_ids.into_iter().enumerate() {
            if !out_vecs[i].is_empty() {
                outgoing.insert(id.clone(), std::mem::take(&mut out_vecs[i]));
            }
            if !in_vecs[i].is_empty() {
                incoming.insert(id, std::mem::take(&mut in_vecs[i]));
            }
        }

        Some(GraphParts {
            symbols,
            edges,
            outgoing,
            incoming,
            interface_impls,
            unresolved_doc_links: self.unresolved_doc_links,
            file_doc_refs,
            go_build_tagged_files: self.go_build_tagged_files.into_iter().collect(),
        })
    }
}

pub struct CacheStore {
    dir: PathBuf,
    path: PathBuf,
    manifest_path: PathBuf,
    graph_path: PathBuf,
    ir_manifest_path: PathBuf,
    ir_sig_path: PathBuf,
    legacy_json_path: PathBuf,
    shared_blobs_dir: Option<PathBuf>,
}

impl CacheStore {
    pub fn new(root: &Path) -> Self {
        Self::with_base_dir(root, None)
    }

    pub fn with_base_dir(root: &Path, override_base: Option<&Path>) -> Self {
        let base_dir = resolve_cache_base_dir(override_base);
        let dir = checkout_cache_dir(root, &base_dir);
        let shared_blobs_dir = detect_git_common_dir(root).map(|common_dir| {
            let common_hash = blake3::hash(common_dir.to_string_lossy().as_bytes()).to_hex();
            base_dir
                .join("shared")
                .join(&common_hash[..16])
                .join("blobs")
        });
        Self {
            path: dir.join("cache.bin"),
            manifest_path: dir.join("manifest.bin"),
            graph_path: dir.join("graph.bin"),
            ir_manifest_path: dir.join("ir_manifest.bin"),
            ir_sig_path: dir.join("ir_sig.bin"),
            legacy_json_path: dir.join("cache.json"),
            dir,
            shared_blobs_dir,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn shared_blobs_dir(&self) -> Option<&Path> {
        self.shared_blobs_dir.as_deref()
    }

    pub fn cache_path(&self) -> &Path {
        &self.path
    }

    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    pub fn graph_path(&self) -> &Path {
        &self.graph_path
    }

    pub fn ir_manifest_path(&self) -> &Path {
        &self.ir_manifest_path
    }

    pub fn ir_sig_path(&self) -> &Path {
        &self.ir_sig_path
    }

    fn decode_framed<T: for<'de> Deserialize<'de>>(bytes: &[u8], magic: &[u8; 8]) -> Option<T> {
        if bytes.len() < HEADER_LEN || &bytes[..8] != magic {
            return None;
        }
        let ver = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        if ver != PARSER_VERSION {
            return None;
        }
        let decompressed = zstd::stream::decode_all(&bytes[HEADER_LEN..]).ok()?;
        postcard::from_bytes(&decompressed).ok()
    }

    fn encode_framed<T: Serialize>(value: &T, magic: &[u8; 8]) -> Option<Vec<u8>> {
        let payload = postcard::to_stdvec(value).ok()?;
        let compressed = zstd::bulk::compress(&payload, ZSTD_LEVEL).ok()?;
        let mut buf = Vec::with_capacity(HEADER_LEN + compressed.len());
        buf.extend_from_slice(magic);
        buf.extend_from_slice(&PARSER_VERSION.to_le_bytes());
        buf.extend_from_slice(&compressed);
        Some(buf)
    }

    fn write_atomic_in(dir: &Path, target: &Path, bytes: &[u8]) {
        if let Ok(meta) = fs::symlink_metadata(dir)
            && meta.file_type().is_symlink()
        {
            return;
        }
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        if let Ok(meta) = fs::symlink_metadata(target)
            && meta.file_type().is_symlink()
        {
            return;
        }
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = target.with_extension(format!("bin.{}.{}.tmp", std::process::id(), seq));
        if fs::symlink_metadata(&tmp)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return;
        }
        let write_ok = {
            #[cfg(unix)]
            {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)
                    .and_then(|mut f| f.write_all(bytes))
                    .is_ok()
            }
            #[cfg(not(unix))]
            {
                fs::write(&tmp, bytes).is_ok()
            }
        };
        if write_ok && fs::rename(&tmp, target).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    }

    fn write_atomic(&self, target: &Path, bytes: &[u8]) {
        Self::write_atomic_in(&self.dir, target, bytes);
    }

    fn shared_blob_path(
        &self,
        rel_path: &str,
        lang: Language,
        blake3_hash: &str,
    ) -> Option<PathBuf> {
        let base = self.shared_blobs_dir.as_ref()?;
        let mut h = blake3::Hasher::new();
        h.update(&PARSER_VERSION.to_le_bytes());
        h.update(&[lang as u8]);
        h.update(rel_path.as_bytes());
        h.update(&[0u8]);
        h.update(blake3_hash.as_bytes());
        let key = h.finalize().to_hex();
        Some(base.join(&key[..2]).join(format!("{}.bin", &key[..32])))
    }

    /// Load a content-addressed `FileExtract` shared across git worktrees under the same
    /// `git-common-dir`. Returns `None` on miss or when not inside a git repo.
    pub fn load_shared_blob(
        &self,
        rel_path: &str,
        lang: Language,
        blake3_hash: &str,
    ) -> Option<FileExtract> {
        let path = self.shared_blob_path(rel_path, lang, blake3_hash)?;
        let bytes = fs::read(&path).ok()?;
        let extract: FileExtract = Self::decode_framed(&bytes, BLOB_MAGIC)?;
        (extract.file == rel_path && extract.lang == lang && extract.blake3 == blake3_hash)
            .then_some(extract)
    }

    /// Persist a content-addressed `FileExtract` into the cross-worktree shared blob pool.
    /// No-op if already present or not inside a git repo.
    pub fn save_shared_blob(&self, extract: &FileExtract) {
        let Some(path) = self.shared_blob_path(&extract.file, extract.lang, &extract.blake3) else {
            return;
        };
        if path.exists() {
            return;
        }
        let Some(parent) = path.parent() else {
            return;
        };
        if let Some(bytes) = Self::encode_framed(extract, BLOB_MAGIC) {
            Self::write_atomic_in(parent, &path, &bytes);
        }
    }

    pub fn cleanup_legacy_json(&self) {
        if let Ok(meta) = fs::symlink_metadata(&self.dir)
            && meta.file_type().is_symlink()
        {
            return;
        }
        if let Ok(meta) = fs::symlink_metadata(&self.legacy_json_path)
            && !meta.file_type().is_symlink()
            && meta.file_type().is_file()
        {
            let _ = fs::remove_file(&self.legacy_json_path);
        }
    }

    pub fn load(&self) -> CacheData {
        let Ok(bytes) = fs::read(&self.path) else {
            return CacheData {
                version: PARSER_VERSION,
                md_fp: [0u8; 32],
                files: HashMap::new(),
            };
        };
        match Self::decode_framed::<CacheData>(&bytes, CACHE_MAGIC) {
            Some(data) if data.version == PARSER_VERSION => data,
            _ => CacheData {
                version: PARSER_VERSION,
                md_fp: [0u8; 32],
                files: HashMap::new(),
            },
        }
    }

    pub fn save(&self, data: &CacheData) {
        if let Some(bytes) = Self::encode_framed(data, CACHE_MAGIC) {
            self.write_atomic(&self.path, &bytes);
            self.cleanup_legacy_json();
        }
    }

    pub fn load_manifest(&self) -> Option<GraphManifest> {
        let bytes = fs::read(&self.manifest_path).ok()?;
        let manifest: GraphManifest = Self::decode_framed(&bytes, MANIFEST_MAGIC)?;
        (manifest.version == PARSER_VERSION).then_some(manifest)
    }

    pub fn save_manifest(&self, manifest: &GraphManifest) {
        if let Some(bytes) = Self::encode_framed(manifest, MANIFEST_MAGIC) {
            self.write_atomic(&self.manifest_path, &bytes);
        }
    }

    pub fn load_graph(&self) -> Option<GraphSnapshot> {
        self.load_query_snapshot().map(QuerySnapshot::expand)
    }

    pub(crate) fn load_query_snapshot(&self) -> Option<QuerySnapshot> {
        let bytes = fs::read(&self.graph_path).ok()?;
        let snap: QuerySnapshot = Self::decode_framed(&bytes, GRAPH_MAGIC)?;
        let n = snap.graph.symbols.len();
        if snap.graph.version != PARSER_VERSION
            || snap.field_groups.iter().flatten().any(|&i| i as usize >= n)
            || snap.graph.edges.iter().any(|e| {
                e.from as usize >= n
                    || (e.to as usize >= n
                        && (e.kind != EdgeKind::FieldRead
                            || e.to as usize - n >= snap.field_groups.len()))
            })
        {
            return None;
        }
        Some(snap)
    }

    pub fn save_graph(&self, snapshot: &GraphSnapshot) {
        self.save_graph_parts(snapshot, &[]);
    }

    pub(crate) fn save_query_snapshot(&self, snapshot: &QuerySnapshot) {
        self.save_graph_parts(&snapshot.graph, &snapshot.field_groups);
    }

    fn save_graph_parts(&self, graph: &GraphSnapshot, groups: &[Vec<u32>]) {
        if let Some(bytes) = Self::encode_framed(&(graph, groups), GRAPH_MAGIC) {
            self.write_atomic(&self.graph_path, &bytes);
            self.cleanup_legacy_json();
        }
    }

    pub fn load_ir_manifest(&self) -> Option<IrManifest> {
        self.load_ir_manifest_parts().map(|(manifest, _)| manifest)
    }

    pub(crate) fn load_ir_manifest_parts(&self) -> Option<(IrManifest, Vec<CargoManifestEntry>)> {
        let bytes = fs::read(&self.ir_manifest_path).ok()?;
        let (manifest, cargo): (IrManifest, Vec<CargoManifestEntry>) =
            Self::decode_framed(&bytes, IR_MANIFEST_MAGIC)?;
        (manifest.version == PARSER_VERSION).then_some((manifest, cargo))
    }

    pub fn save_ir_manifest(&self, manifest: &IrManifest) {
        self.save_ir_manifest_parts(manifest, &[]);
    }

    pub(crate) fn save_ir_manifest_parts(
        &self,
        manifest: &IrManifest,
        cargo: &[CargoManifestEntry],
    ) {
        if let Some(bytes) = Self::encode_framed(&(manifest, cargo), IR_MANIFEST_MAGIC) {
            self.write_atomic(&self.ir_manifest_path, &bytes);
        }
    }

    pub fn load_ir_sig(&self) -> Option<IrSigCache> {
        let bytes = fs::read(&self.ir_sig_path).ok()?;
        let sig: IrSigCache = Self::decode_framed(&bytes, IR_SIG_MAGIC)?;
        (sig.version == PARSER_VERSION).then_some(sig)
    }

    pub fn save_ir_sig(&self, sig: &IrSigCache) {
        if let Some(bytes) = Self::encode_framed(sig, IR_SIG_MAGIC) {
            self.write_atomic(&self.ir_sig_path, &bytes);
        }
    }
}
