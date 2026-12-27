use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Deserialize)]
pub struct KagamiConfig {
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub test_paths: Vec<String>,
    #[serde(default)]
    pub dead: DeadConfig,
    #[serde(default)]
    pub markdown: MarkdownConfig,
}

#[derive(Debug, Default, Deserialize)]
pub struct DeadConfig {
    pub allowlist: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MarkdownConfig {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default = "default_frontmatter_ref_keys")]
    pub frontmatter_ref_keys: Vec<String>,
    #[serde(default = "default_ignore_fence_tags")]
    pub ignore_fence_tags: Vec<String>,
}

fn default_frontmatter_ref_keys() -> Vec<String> {
    vec![
        "covers".to_string(),
        "files".to_string(),
        "symbols".to_string(),
        "related".to_string(),
        "supersedes".to_string(),
    ]
}

fn default_ignore_fence_tags() -> Vec<String> {
    vec![
        "ignore".to_string(),
        "pseudo".to_string(),
        "text".to_string(),
    ]
}

impl Default for MarkdownConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            frontmatter_ref_keys: default_frontmatter_ref_keys(),
            ignore_fence_tags: default_ignore_fence_tags(),
        }
    }
}

impl MarkdownConfig {
    pub fn build_roots_globset(&self) -> Result<Option<GlobSet>> {
        build_path_filter(&self.roots)
    }

    /// Stable fingerprint bytes for cache invalidation when markdown extraction config changes.
    pub fn fingerprint_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        for k in &self.roots {
            buf.extend_from_slice(b"r:");
            buf.extend_from_slice(k.as_bytes());
            buf.push(0);
        }
        for k in &self.frontmatter_ref_keys {
            buf.extend_from_slice(b"f:");
            buf.extend_from_slice(k.as_bytes());
            buf.push(0);
        }
        for k in &self.ignore_fence_tags {
            buf.extend_from_slice(b"i:");
            buf.extend_from_slice(k.as_bytes());
            buf.push(0);
        }
        buf
    }
}

impl KagamiConfig {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(".kagami.toml");
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)?;
        Self::parse(&text)
    }

    pub fn parse(toml_str: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(toml_str)?;
        Ok(cfg)
    }

    pub fn build_ignore_globset(&self) -> Result<GlobSet> {
        let mut builder = GlobSetBuilder::new();
        for pat in &self.ignore {
            builder.add(Glob::new(pat)?);
        }
        Ok(builder.build()?)
    }

    pub fn build_test_paths_globset(&self) -> Result<Option<GlobSet>> {
        build_path_filter(&self.test_paths)
    }
}

pub fn parse_allowlist(content: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        set.insert(trimmed.to_string());
    }
    set
}

pub fn load_allowlist(root: &Path, explicit: Option<&Path>) -> HashSet<String> {
    let candidate: Option<PathBuf> = explicit
        .map(|p| {
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        })
        .or_else(|| {
            let default = root.join(".deadcode-allowlist");
            if default.exists() {
                Some(default)
            } else {
                None
            }
        });

    let Some(path) = candidate else {
        return HashSet::new();
    };
    let Ok(content) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    parse_allowlist(&content)
}

pub fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

pub fn escape_glob_literal(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for ch in path.chars() {
        match ch {
            '*' | '?' | '[' | ']' | '{' | '}' => {
                out.push('[');
                out.push(ch);
                out.push(']');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn has_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', ']', '{', '}'])
}

pub fn matches_path_scope(
    path: &str,
    glob: Option<&GlobSet>,
    exact: Option<&HashSet<String>>,
) -> bool {
    match (glob, exact) {
        (None, None) => true,
        (Some(gs), None) => gs.is_match(path),
        (None, Some(set)) => set.contains(path),
        (Some(gs), Some(set)) => gs.is_match(path) || set.contains(path),
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedPathFilter {
    pub glob: Option<GlobSet>,
    pub exact: Option<HashSet<String>>,
}

impl ResolvedPathFilter {
    pub fn is_empty(&self) -> bool {
        self.glob.is_none() && self.exact.is_none()
    }

    pub fn matches(&self, path: &str) -> bool {
        matches_path_scope(path, self.glob.as_ref(), self.exact.as_ref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTargetRoot {
    /// Effective repository root (either the canonicalized base root or a nested git worktree/submodule root).
    pub root: PathBuf,
    /// `--path` filters rebased relative to `root` (empty when unrestricted or none provided).
    pub paths: Vec<String>,
    /// Optional target file (e.g. `blast-radius <file_path>`) rebased relative to `root`.
    pub file_path: Option<String>,
}

struct SingleTarget {
    root: PathBuf,
    rebased: String,
    is_nested: bool,
    raw: String,
}

fn canonicalize_with_tail(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let mut tail = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let name = cur.file_name()?;
        tail.push(name.to_os_string());
        cur = cur.parent()?;
    }
    let mut resolved = cur.canonicalize().ok()?;
    for comp in tail.into_iter().rev() {
        resolved.push(comp);
    }
    Some(resolved)
}

fn clean_rel_components(rel: &Path) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in rel.components() {
        match c {
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop()?;
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn strip_path_under_base(base_root: &Path, raw: &str) -> Option<(String, bool)> {
    let raw_path = Path::new(raw);
    let trailing_slash = raw.ends_with('/') || raw.ends_with('\\');

    if raw_path.is_absolute() {
        let has_parent_dir = raw_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        let rel = if !has_parent_dir {
            raw_path
                .strip_prefix(base_root)
                .map(Path::to_path_buf)
                .ok()
                .or_else(|| {
                    canonicalize_with_tail(raw_path)
                        .and_then(|canon| canon.strip_prefix(base_root).ok().map(Path::to_path_buf))
                })?
        } else {
            canonicalize_with_tail(raw_path)
                .and_then(|canon| canon.strip_prefix(base_root).ok().map(Path::to_path_buf))
                .or_else(|| raw_path.strip_prefix(base_root).map(Path::to_path_buf).ok())?
        };
        let joined = clean_rel_components(&rel)?;
        return Some((joined, trailing_slash));
    }

    let norm = raw.replace('\\', "/");
    let has_parent_dir = norm.split('/').any(|part| part == "..");
    if has_parent_dir {
        let joined_fs = base_root.join(&norm);
        if joined_fs.exists() {
            let canon = joined_fs.canonicalize().ok()?;
            let rel = canon.strip_prefix(base_root).ok()?;
            let joined = clean_rel_components(rel)?;
            return Some((joined, trailing_slash));
        }
        let mut parts: Vec<&str> = Vec::new();
        for part in norm.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                other => parts.push(other),
            }
        }
        return Some((parts.join("/"), trailing_slash));
    }

    let cleaned = norm
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/");
    Some((cleaned, trailing_slash))
}

/// A helper can leave an empty or partial .git directory in a checkout.
/// Check its layout without opening files or following links to their targets.
pub(crate) fn has_git_dir_layout(dot_git: &Path) -> bool {
    let has = |name: &str, kind: fn(&fs::Metadata) -> bool| {
        match fs::symlink_metadata(dot_git.join(name)) {
            // HEAD can point to an unborn branch.
            Ok(meta) => meta.is_symlink() || kind(&meta),
            // An unreadable checkout must retain its boundary.
            Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        }
    };
    has("HEAD", fs::Metadata::is_file)
        && (has("commondir", fs::Metadata::is_file)
            || (has("objects", fs::Metadata::is_dir) && has("refs", fs::Metadata::is_dir)))
}

fn strict_nested_git_root(base_root: &Path, dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    if fs::metadata(&dot_git).ok()?.is_dir() && !has_git_dir_layout(&dot_git) {
        return None;
    }
    let canon = dir.canonicalize().ok()?;
    if canon != base_root && canon.starts_with(base_root) {
        Some(canon)
    } else {
        None
    }
}

fn is_skipped_glob_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".kagami"
            | ".svelte-kit"
            | "dist"
            | "build"
            | "__pycache__"
    )
}

fn escape_brackets_only(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '[' | ']' => {
                out.push('[');
                out.push(ch);
                out.push(']');
            }
            _ => out.push(ch),
        }
    }
    out
}

fn glob_matches_path(pattern: &str, target: &str) -> bool {
    if !has_glob_meta(pattern) {
        pattern == target
    } else {
        Glob::new(pattern)
            .ok()
            .is_some_and(|g| g.compile_matcher().is_match(target))
    }
}

fn pattern_prefix_matches_nested(rel_clean: &str, nested_rel: &str) -> bool {
    let pat_segs: Vec<&str> = rel_clean.split('/').collect();
    for i in 1..=pat_segs.len() {
        let prefix = pat_segs[..i].join("/");
        if glob_matches_path(&prefix, nested_rel) {
            return true;
        }
    }
    false
}

struct RootFileMatches {
    root: PathBuf,
    is_nested: bool,
    /// Checkout-relative file paths matched under `root` (when `is_nested` is true).
    files: Vec<String>,
}

struct WildcardRootScan<'a> {
    base_root: &'a Path,
    rel_clean: &'a str,
    base_matcher: &'a ResolvedPathFilter,
    literal_bracket_matcher: Option<&'a ResolvedPathFilter>,
    trailing_slash: bool,
    allow_root_worktrees: bool,
    /// Distinct roots owning at least one file matching `base_matcher`.
    file_roots: Vec<RootFileMatches>,
    /// Distinct roots owning at least one file matching `literal_bracket_matcher`
    /// (preferred when non-empty to preserve literal `[id]` bracket-route precedence).
    literal_file_roots: Vec<RootFileMatches>,
    /// Nested git root directories whose directory path itself matches `base_matcher` (for empty checkouts).
    dir_roots: Vec<PathBuf>,
    /// Nested git root directories matched by a prefix of `rel_clean` (used when no files match).
    prefix_nested_roots: Vec<PathBuf>,
}

impl WildcardRootScan<'_> {
    fn record_match(
        buckets: &mut Vec<RootFileMatches>,
        root: &Path,
        is_nested: bool,
        rel_from_root: Option<String>,
    ) {
        if let Some(entry) = buckets.iter_mut().find(|e| e.root == root) {
            if let Some(rel) = rel_from_root {
                entry.files.push(rel);
            }
        } else {
            buckets.push(RootFileMatches {
                root: root.to_path_buf(),
                is_nested,
                files: rel_from_root.into_iter().collect(),
            });
        }
    }

    fn record_dir_root(&mut self, root: &Path) {
        if !self.dir_roots.iter().any(|r| r == root) {
            self.dir_roots.push(root.to_path_buf());
        }
    }

    fn record_prefix_nested_root(&mut self, root: &Path) {
        if !self.prefix_nested_roots.iter().any(|r| r == root) {
            self.prefix_nested_roots.push(root.to_path_buf());
        }
    }

    fn should_stop(&self) -> bool {
        if self.literal_bracket_matcher.is_some() {
            self.literal_file_roots.len() > 1
        } else {
            self.file_roots.len() > 1
        }
    }

    fn walk(
        &mut self,
        cur_dir: &Path,
        active_root: &Path,
        active_lexical_root: &Path,
        active_is_nested: bool,
        inside_base_dir: bool,
        inside_literal_dir: bool,
    ) {
        if self.should_stop() {
            return;
        }
        let Ok(entries) = fs::read_dir(cur_dir) else {
            return;
        };
        let mut children: Vec<(String, PathBuf, fs::FileType)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_string();
                let ft = e.file_type().ok()?;
                Some((name, e.path(), ft))
            })
            .collect();
        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, path, ft) in children {
            if self.should_stop() {
                return;
            }
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if name == ".git"
                    || name == ".kagami"
                    || (name == ".worktrees"
                        && cur_dir == self.base_root
                        && !self.allow_root_worktrees)
                {
                    continue;
                }
                let dir_rel = path
                    .strip_prefix(self.base_root)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let next_base_dir = inside_base_dir
                    || (!self.trailing_slash && self.base_matcher.matches(&dir_rel));
                let next_lit_dir = inside_literal_dir
                    || (!self.trailing_slash
                        && self
                            .literal_bracket_matcher
                            .is_some_and(|m| m.matches(&dir_rel)));

                if let Some(canon_child) = strict_nested_git_root(self.base_root, &path) {
                    let dir_matches = self.base_matcher.matches(&dir_rel)
                        || (self.trailing_slash
                            && self.base_matcher.matches(&format!("{dir_rel}/")));
                    if dir_matches {
                        self.record_dir_root(&canon_child);
                    }
                    if pattern_prefix_matches_nested(self.rel_clean, &dir_rel) {
                        self.record_prefix_nested_root(&canon_child);
                    }
                    self.walk(
                        &path,
                        &canon_child,
                        &path,
                        true,
                        next_base_dir,
                        next_lit_dir,
                    );
                    continue;
                }
                if is_skipped_glob_dir(&name) {
                    continue;
                }
                self.walk(
                    &path,
                    active_root,
                    active_lexical_root,
                    active_is_nested,
                    next_base_dir,
                    next_lit_dir,
                );
            } else if ft.is_file() {
                let Ok(rel_from_base) = path.strip_prefix(self.base_root) else {
                    continue;
                };
                let rel_base_str = rel_from_base.to_string_lossy().replace('\\', "/");
                let rel_from_active = || -> Option<String> {
                    if !active_is_nested {
                        return None;
                    }
                    let rel = path
                        .strip_prefix(active_lexical_root)
                        .or_else(|_| path.strip_prefix(active_root))
                        .ok()?;
                    let s = rel.to_string_lossy().replace('\\', "/");
                    (!s.is_empty()).then_some(s)
                };

                if let Some(lit_matcher) = self.literal_bracket_matcher
                    && ((active_is_nested && inside_literal_dir)
                        || lit_matcher.matches(&rel_base_str))
                {
                    let rel = rel_from_active();
                    if !active_is_nested || rel.is_some() {
                        Self::record_match(
                            &mut self.literal_file_roots,
                            active_root,
                            active_is_nested,
                            rel,
                        );
                    }
                }
                if (active_is_nested && inside_base_dir) || self.base_matcher.matches(&rel_base_str)
                {
                    let rel = rel_from_active();
                    if !active_is_nested || rel.is_some() {
                        Self::record_match(
                            &mut self.file_roots,
                            active_root,
                            active_is_nested,
                            rel,
                        );
                    }
                }
            }
        }
    }
}

fn resolve_target_entries(base_root: &Path, raw: &str) -> Vec<SingleTarget> {
    if raw.trim().is_empty() {
        return vec![SingleTarget {
            root: base_root.to_path_buf(),
            rebased: raw.to_string(),
            is_nested: false,
            raw: raw.to_string(),
        }];
    }

    let Some((rel_clean, trailing_slash)) = strip_path_under_base(base_root, raw) else {
        return vec![SingleTarget {
            root: base_root.to_path_buf(),
            rebased: raw.to_string(),
            is_nested: false,
            raw: raw.to_string(),
        }];
    };

    if rel_clean.is_empty() {
        return vec![SingleTarget {
            root: base_root.to_path_buf(),
            rebased: String::new(),
            is_nested: false,
            raw: raw.to_string(),
        }];
    }

    let all_parts: Vec<&str> = rel_clean.split('/').collect();
    let full_candidate = base_root.join(&rel_clean);
    let (probe_path, consumed_parts) = if full_candidate.exists() {
        (full_candidate, all_parts.len())
    } else {
        let mut cur = base_root.to_path_buf();
        let mut consumed = 0;
        for part in &all_parts {
            let next = cur.join(part);
            if has_glob_meta(part) && !next.exists() {
                break;
            }
            cur = next;
            consumed += 1;
        }
        (cur, consumed)
    };

    let start_dir = if probe_path.is_file() {
        probe_path.parent().unwrap_or(base_root)
    } else {
        probe_path.as_path()
    };

    let mut nested_root: Option<(PathBuf, PathBuf)> = None;
    let mut dir = start_dir;
    while dir != base_root && dir.starts_with(base_root) {
        if let Some(canon_nr) = strict_nested_git_root(base_root, dir) {
            nested_root = Some((dir.to_path_buf(), canon_nr));
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        dir = parent;
    }

    if let Some((nr, canonical_nr)) = nested_root {
        let nested_rel = nr
            .strip_prefix(base_root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let rebased_clean = if rel_clean == nested_rel {
            ""
        } else {
            rel_clean
                .strip_prefix(&format!("{nested_rel}/"))
                .unwrap_or(&rel_clean)
        };
        let rebased = if rebased_clean.is_empty() {
            String::new()
        } else if trailing_slash {
            format!("{rebased_clean}/")
        } else {
            rebased_clean.to_string()
        };
        return vec![SingleTarget {
            root: canonical_nr,
            rebased,
            is_nested: true,
            raw: raw.to_string(),
        }];
    }

    let base_rebased = if trailing_slash {
        format!("{rel_clean}/")
    } else {
        rel_clean.clone()
    };

    // If a glob wildcard appears before any nested git root (e.g. `.worktrees/pr-*/src/lib.rs`),
    // walk under the literal prefix using the exact same `resolve_path_filters` matcher so
    // root discovery and path filtering share identical glob semantics, while skipping bare
    // root-level `**` patterns (such as `**/*.rs`).
    if consumed_parts < all_parts.len()
        && probe_path.is_dir()
        && !(probe_path == base_root && all_parts[consumed_parts] == "**")
        && let Ok(matcher) =
            resolve_path_filters(Some(base_root), std::slice::from_ref(&base_rebased))
    {
        let allow_root_worktrees = all_parts
            .first()
            .is_some_and(|first| first.starts_with('.'));
        let literal_bracket_matcher = if base_rebased.contains(['[', ']']) {
            let escaped = escape_brackets_only(&base_rebased);
            resolve_path_filters(Some(base_root), std::slice::from_ref(&escaped)).ok()
        } else {
            None
        };
        let mut scan = WildcardRootScan {
            base_root,
            rel_clean: &rel_clean,
            base_matcher: &matcher,
            literal_bracket_matcher: literal_bracket_matcher.as_ref(),
            trailing_slash,
            allow_root_worktrees,
            file_roots: Vec::new(),
            literal_file_roots: Vec::new(),
            dir_roots: Vec::new(),
            prefix_nested_roots: Vec::new(),
        };
        scan.walk(&probe_path, base_root, base_root, false, false, false);

        let used_literal_brackets = !scan.literal_file_roots.is_empty();
        let file_matches = if used_literal_brackets {
            scan.literal_file_roots
        } else {
            scan.file_roots
        };

        if !file_matches.is_empty() {
            if file_matches.iter().any(|m| m.is_nested) {
                if file_matches.len() == 1
                    && !used_literal_brackets
                    && scan.dir_roots.contains(&file_matches[0].root)
                    && !file_matches[0]
                        .files
                        .iter()
                        .any(|f| crate::walker::is_vendored_rel_path(f))
                {
                    return vec![SingleTarget {
                        root: file_matches[0].root.clone(),
                        rebased: String::new(),
                        is_nested: true,
                        raw: raw.to_string(),
                    }];
                }
                let mut out = Vec::new();
                for m in file_matches {
                    if m.is_nested {
                        for f in m.files {
                            out.push(SingleTarget {
                                root: m.root.clone(),
                                rebased: f,
                                is_nested: true,
                                raw: raw.to_string(),
                            });
                        }
                    } else {
                        out.push(SingleTarget {
                            root: m.root,
                            rebased: base_rebased.clone(),
                            is_nested: false,
                            raw: raw.to_string(),
                        });
                    }
                }
                return out;
            }
        } else if !scan.dir_roots.is_empty() {
            return scan
                .dir_roots
                .into_iter()
                .map(|root| SingleTarget {
                    root,
                    rebased: String::new(),
                    is_nested: true,
                    raw: raw.to_string(),
                })
                .collect();
        } else if scan.prefix_nested_roots.len() == 1 {
            return vec![SingleTarget {
                root: scan.prefix_nested_roots.remove(0),
                rebased: base_rebased,
                is_nested: true,
                raw: raw.to_string(),
            }];
        }
    }

    vec![SingleTarget {
        root: base_root.to_path_buf(),
        rebased: base_rebased,
        is_nested: false,
        raw: raw.to_string(),
    }]
}

fn resolve_single_target(base_root: &Path, raw: &str) -> SingleTarget {
    let mut entries = resolve_target_entries(base_root, raw);
    entries.remove(0)
}

/// Error returned when `--path` filters or target files span multiple distinct git roots.
#[derive(Debug, Clone)]
pub struct MultiRootError {
    /// Deduplicated `(raw_arg, resolved_root)` mappings in discovery order.
    pub entries: Vec<(String, PathBuf)>,
    /// Distinct detected git roots in discovery order.
    pub roots: Vec<PathBuf>,
    /// For commands targeting a single file (e.g. `blast-radius <file>`), the root owning that file.
    pub target_file_root: Option<PathBuf>,
}

pub fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'+' | b'=' | b'@')
        })
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl MultiRootError {
    pub fn format_with_commands(&self, commands: &[String]) -> String {
        let mut details = String::new();
        for (raw, root) in &self.entries {
            details.push_str(&format!("\n  - '{}' -> {}", raw, root.display()));
        }
        let mut cmds = String::new();
        for cmd in commands {
            cmds.push_str(&format!("\n  {}", cmd));
        }
        format!(
            "target paths span multiple git roots:{}\nRun separately per git root:{}",
            details, cmds
        )
    }
}

impl std::fmt::Display for MultiRootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let commands: Vec<String> = self
            .roots
            .iter()
            .map(|r| {
                format!(
                    "kagami --root {} <command>",
                    shell_quote_arg(&r.to_string_lossy())
                )
            })
            .collect();
        write!(f, "{}", self.format_with_commands(&commands))
    }
}

impl std::error::Error for MultiRootError {}

fn format_multi_root_error(
    entries: &[(&str, &Path)],
    target_file_root: Option<&Path>,
) -> anyhow::Error {
    let mut dedup_entries: Vec<(String, PathBuf)> = Vec::new();
    let mut roots: Vec<PathBuf> = Vec::new();
    for &(raw, root) in entries {
        if !dedup_entries
            .iter()
            .any(|(r, p)| r == raw && p.as_path() == root)
        {
            dedup_entries.push((raw.to_string(), root.to_path_buf()));
        }
        if !roots.iter().any(|p| p.as_path() == root) {
            roots.push(root.to_path_buf());
        }
    }
    anyhow::Error::new(MultiRootError {
        entries: dedup_entries,
        roots,
        target_file_root: target_file_root.map(Path::to_path_buf),
    })
}

/// Detect whether `--path` arguments or a command target file (e.g. `blast-radius <file_path>`)
/// resolve inside a nested git worktree or submodule strictly below `base_root`, and rebase
/// all targets relative to that effective root. Returns an error if targets span multiple
/// distinct git roots.
pub fn resolve_target_root(
    base_root: &Path,
    paths: &[String],
    file_path: Option<&str>,
) -> Result<ResolvedTargetRoot> {
    let canonical_base = base_root
        .canonicalize()
        .unwrap_or_else(|_| base_root.to_path_buf());

    if paths.is_empty() && file_path.is_none() {
        return Ok(ResolvedTargetRoot {
            root: canonical_base,
            paths: Vec::new(),
            file_path: None,
        });
    }

    let resolved_paths: Vec<SingleTarget> = paths
        .iter()
        .flat_map(|p| resolve_target_entries(&canonical_base, p))
        .collect();
    let resolved_file = file_path.map(|fp| resolve_single_target(&canonical_base, fp));

    let mut distinct_roots: Vec<&Path> = Vec::new();
    for t in &resolved_paths {
        if !distinct_roots.contains(&t.root.as_path()) {
            distinct_roots.push(t.root.as_path());
        }
    }
    if distinct_roots.len() > 1 {
        let entries: Vec<(&str, &Path)> = resolved_paths
            .iter()
            .map(|t| (t.raw.as_str(), t.root.as_path()))
            .collect();
        return Err(format_multi_root_error(
            &entries,
            resolved_file.as_ref().map(|rf| rf.root.as_path()),
        ));
    }

    let path_root = distinct_roots.first().copied();
    let (effective_root, rebased_file) = match resolved_file {
        Some(rf) => match path_root {
            Some(pr) if rf.root.as_path() == pr => (pr.to_path_buf(), Some(rf.rebased)),
            Some(pr)
                if !rf.is_nested
                    && pr != canonical_base.as_path()
                    && !Path::new(&rf.raw).is_absolute()
                    && !rf.rebased.is_empty()
                    && !canonical_base.join(&rf.rebased).exists() =>
            {
                // Suffix-only or nested-relative `blast-radius <file_path>` paired with `--path`
                // targeting a nested git root (e.g. `kagami --path .worktrees/pr-1/ blast-radius lib.rs sym`).
                // Still reject if the path crosses into a deeper nested git root (e.g. a submodule inside `pr`).
                let nested_check = resolve_single_target(pr, &rf.rebased);
                if nested_check.is_nested {
                    let mut entries: Vec<(&str, &Path)> = resolved_paths
                        .iter()
                        .map(|t| (t.raw.as_str(), t.root.as_path()))
                        .collect();
                    entries.push((rf.raw.as_str(), nested_check.root.as_path()));
                    return Err(format_multi_root_error(
                        &entries,
                        Some(nested_check.root.as_path()),
                    ));
                }
                (pr.to_path_buf(), Some(rf.rebased))
            }
            Some(_) => {
                let mut entries: Vec<(&str, &Path)> = resolved_paths
                    .iter()
                    .map(|t| (t.raw.as_str(), t.root.as_path()))
                    .collect();
                entries.push((rf.raw.as_str(), rf.root.as_path()));
                return Err(format_multi_root_error(&entries, Some(rf.root.as_path())));
            }
            None => (rf.root, Some(rf.rebased)),
        },
        None => (
            path_root
                .map(Path::to_path_buf)
                .unwrap_or_else(|| canonical_base.clone()),
            None,
        ),
    };

    let final_paths = if resolved_paths.iter().any(|t| t.rebased.is_empty()) {
        Vec::new()
    } else {
        resolved_paths.into_iter().map(|t| t.rebased).collect()
    };

    Ok(ResolvedTargetRoot {
        root: effective_root,
        paths: final_paths,
        file_path: rebased_file,
    })
}

pub fn resolve_path_filters(
    root: Option<&Path>,
    patterns: &[String],
) -> Result<ResolvedPathFilter> {
    if patterns.is_empty() {
        return Ok(ResolvedPathFilter::default());
    }
    let mut glob_builder = GlobSetBuilder::new();
    let mut has_glob = false;
    let mut exact = HashSet::new();

    for pat in patterns {
        let norm = normalize_rel_path(pat);
        let trimmed = norm.trim_end_matches('/');

        if let Some(r) = root
            && !trimmed.is_empty()
        {
            let candidate = r.join(trimmed);
            if !norm.ends_with('/') && candidate.is_file() {
                exact.insert(trimmed.to_string());
                continue;
            }
            if candidate.is_dir() {
                let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                glob_builder.add(Glob::new(&escaped_dir)?);
                has_glob = true;
                continue;
            }
        }

        if norm.ends_with('/') {
            if !has_glob_meta(&norm) {
                let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                glob_builder.add(Glob::new(&escaped_dir)?);
                has_glob = true;
            } else if norm.contains('*') || norm.contains('?') {
                glob_builder.add(Glob::new(&format!("{}**", norm))?);
                has_glob = true;
            } else if let Ok(g) = Glob::new(&format!("{}**", norm)) {
                glob_builder.add(g);
                has_glob = true;
            } else if !trimmed.is_empty() {
                let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                glob_builder.add(Glob::new(&escaped_dir)?);
                has_glob = true;
            }
        } else if !has_glob_meta(&norm) {
            exact.insert(norm.clone());
            if !trimmed.is_empty() {
                let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                glob_builder.add(Glob::new(&escaped_dir)?);
                has_glob = true;
            }
        } else if norm.contains('*') || norm.contains('?') {
            glob_builder.add(Glob::new(&norm)?);
            has_glob = true;
        } else if let Ok(g) = Glob::new(&norm) {
            glob_builder.add(g);
            has_glob = true;
            if !trimmed.is_empty()
                && let Ok(gdir) = Glob::new(&format!("{}/**", trimmed))
            {
                glob_builder.add(gdir);
            }
        } else {
            exact.insert(norm.clone());
            if !trimmed.is_empty() {
                let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                glob_builder.add(Glob::new(&escaped_dir)?);
                has_glob = true;
            }
        }
    }

    Ok(ResolvedPathFilter {
        glob: if has_glob {
            Some(glob_builder.build()?)
        } else {
            None
        },
        exact: if exact.is_empty() { None } else { Some(exact) },
    })
}

pub fn build_path_filter(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let norm = normalize_rel_path(pat);
        let trimmed = norm.trim_end_matches('/');
        if norm.ends_with('/') {
            if norm.contains('*') || norm.contains('?') {
                builder.add(Glob::new(&format!("{}**", norm))?);
            } else {
                match Glob::new(&format!("{}**", norm)) {
                    Ok(g) => {
                        builder.add(g);
                    }
                    Err(_) if !trimmed.is_empty() => {
                        let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                        builder.add(Glob::new(&escaped_dir)?);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        } else if !norm.contains('*') && !norm.contains('?') {
            match Glob::new(&norm) {
                Ok(g) => {
                    builder.add(g);
                    if !trimmed.is_empty()
                        && let Ok(gdir) = Glob::new(&format!("{}/**", trimmed))
                    {
                        builder.add(gdir);
                    }
                }
                Err(_) => {
                    let escaped = escape_glob_literal(&norm);
                    builder.add(Glob::new(&escaped)?);
                    if !trimmed.is_empty() {
                        let escaped_dir = format!("{}/**", escape_glob_literal(trimmed));
                        builder.add(Glob::new(&escaped_dir)?);
                    }
                }
            }
        } else {
            builder.add(Glob::new(&norm)?);
        }
    }
    Ok(Some(builder.build()?))
}
