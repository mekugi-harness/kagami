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
        .map(|p| if p.is_absolute() { p.to_path_buf() } else { root.join(p) })
        .or_else(|| {
            let default = root.join(".deadcode-allowlist");
            if default.exists() { Some(default) } else { None }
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

fn strict_nested_git_root(base_root: &Path, dir: &Path) -> Option<PathBuf> {
    if !dir.join(".git").exists() {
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

fn pattern_matches_under(dir: &Path, segs: &[&str]) -> bool {
    if segs.is_empty() {
        return dir.exists();
    }
    let seg = segs[0];
    let rest = &segs[1..];
    if seg == "**" {
        if pattern_matches_under(dir, rest) {
            return true;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = entry.file_name().to_str()
                    && is_skipped_glob_dir(name)
                {
                    continue;
                }
                if pattern_matches_under(&path, segs) {
                    return true;
                }
            }
        }
        return false;
    }
    let exact = dir.join(seg);
    if !has_glob_meta(seg) || exact.exists() {
        return if rest.is_empty() {
            exact.exists()
        } else {
            exact.is_dir() && pattern_matches_under(&exact, rest)
        };
    }
    let matcher = Glob::new(seg).ok().map(|g| g.compile_matcher());
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if matcher.as_ref().is_some_and(|m| m.is_match(name_str)) {
            let path = entry.path();
            if rest.is_empty() {
                return true;
            }
            if path.is_dir() && pattern_matches_under(&path, rest) {
                return true;
            }
        }
    }
    false
}

fn format_rebased_segments(segs: &[&str], trailing_slash: bool) -> String {
    if segs.is_empty() {
        String::new()
    } else if trailing_slash {
        format!("{}/", segs.join("/"))
    } else {
        segs.join("/")
    }
}

struct WildcardScan<'a> {
    base_root: &'a Path,
    trailing_slash: bool,
    raw: &'a str,
    matched_nested: Vec<SingleTarget>,
    prefix_only_nested: Vec<SingleTarget>,
    matched_base: bool,
}

impl WildcardScan<'_> {
    fn visit(&mut self, cur_dir: &Path, remaining: &[&str]) {
        if remaining.is_empty() {
            self.matched_base = true;
            return;
        }
        let seg = remaining[0];
        let rest = &remaining[1..];

        if seg == "**" {
            self.visit(cur_dir, rest);
            let Ok(entries) = fs::read_dir(cur_dir) else {
                return;
            };
            let mut children: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_str()?.to_string();
                    if is_skipped_glob_dir(&name) {
                        return None;
                    }
                    let path = e.path();
                    path.is_dir().then_some((name, path))
                })
                .collect();
            children.sort_by(|a, b| a.0.cmp(&b.0));

            for (_, child_path) in children {
                if let Some(canon_child) = strict_nested_git_root(self.base_root, &child_path) {
                    let sub_segs = if rest.is_empty() { rest } else { remaining };
                    let rebased = format_rebased_segments(sub_segs, self.trailing_slash);
                    let target = SingleTarget {
                        root: canon_child.clone(),
                        rebased,
                        is_nested: true,
                        raw: self.raw.to_string(),
                    };
                    if rest.is_empty() || pattern_matches_under(&canon_child, sub_segs) {
                        self.matched_nested.push(target);
                    } else {
                        self.prefix_only_nested.push(target);
                    }
                } else {
                    self.visit(&child_path, remaining);
                }
            }
            return;
        }

        let exact = cur_dir.join(seg);
        let children: Vec<PathBuf> = if !has_glob_meta(seg) || exact.exists() {
            if exact.exists() {
                vec![exact]
            } else {
                Vec::new()
            }
        } else {
            let Some(matcher) = Glob::new(seg).ok().map(|g| g.compile_matcher()) else {
                return;
            };
            let Ok(entries) = fs::read_dir(cur_dir) else {
                return;
            };
            let mut matched: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let name = e.file_name().to_str()?.to_string();
                    matcher.is_match(&name).then(|| (name, e.path()))
                })
                .collect();
            matched.sort_by(|a, b| a.0.cmp(&b.0));
            matched.into_iter().map(|(_, p)| p).collect()
        };

        for child_path in children {
            if child_path.is_dir() {
                if let Some(canon_child) = strict_nested_git_root(self.base_root, &child_path) {
                    if rest.is_empty() {
                        self.matched_nested.push(SingleTarget {
                            root: canon_child,
                            rebased: String::new(),
                            is_nested: true,
                            raw: self.raw.to_string(),
                        });
                    } else {
                        let sub_raw = format_rebased_segments(rest, self.trailing_slash);
                        let inner_targets = resolve_target_entries(&canon_child, &sub_raw);
                        let inner_has_nested = inner_targets.iter().any(|t| t.is_nested);
                        if inner_has_nested || pattern_matches_under(&canon_child, rest) {
                            for mut t in inner_targets {
                                t.is_nested = true;
                                t.raw = self.raw.to_string();
                                self.matched_nested.push(t);
                            }
                        } else {
                            self.prefix_only_nested.push(SingleTarget {
                                root: canon_child,
                                rebased: sub_raw,
                                is_nested: true,
                                raw: self.raw.to_string(),
                            });
                        }
                    }
                } else if rest.is_empty() {
                    self.matched_base = true;
                } else {
                    self.visit(&child_path, rest);
                }
            } else if rest.is_empty() {
                self.matched_base = true;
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
    // expand matching directories far enough to discover nested checkouts while skipping bare
    // root-level `**` patterns (such as `**/*.rs`).
    if consumed_parts < all_parts.len()
        && probe_path.is_dir()
        && !(probe_path == base_root && all_parts[consumed_parts] == "**")
    {
        let mut scan = WildcardScan {
            base_root,
            trailing_slash,
            raw,
            matched_nested: Vec::new(),
            prefix_only_nested: Vec::new(),
            matched_base: false,
        };
        scan.visit(&probe_path, &all_parts[consumed_parts..]);
        let nested = if !scan.matched_nested.is_empty() {
            scan.matched_nested
        } else if !scan.matched_base {
            scan.prefix_only_nested
        } else {
            Vec::new()
        };
        if !nested.is_empty() {
            let mut out = Vec::new();
            if scan.matched_base {
                out.push(SingleTarget {
                    root: base_root.to_path_buf(),
                    rebased: base_rebased,
                    is_nested: false,
                    raw: raw.to_string(),
                });
            }
            for t in nested {
                if !out
                    .iter()
                    .any(|e| e.root == t.root && e.rebased == t.rebased)
                {
                    out.push(t);
                }
            }
            return out;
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

fn format_multi_root_error(entries: &[(&str, &Path)]) -> anyhow::Error {
    let mut details = String::new();
    for (raw, root) in entries {
        details.push_str(&format!("\n  - '{}' -> {}", raw, root.display()));
    }
    anyhow::anyhow!(
        "target paths span multiple git roots:{}\nRun kagami separately per git root or pass --root explicitly.",
        details
    )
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
        return Err(format_multi_root_error(&entries));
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
                    return Err(format_multi_root_error(&entries));
                }
                (pr.to_path_buf(), Some(rf.rebased))
            }
            Some(_) => {
                let mut entries: Vec<(&str, &Path)> = resolved_paths
                    .iter()
                    .map(|t| (t.raw.as_str(), t.root.as_path()))
                    .collect();
                entries.push((rf.raw.as_str(), rf.root.as_path()));
                return Err(format_multi_root_error(&entries));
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
