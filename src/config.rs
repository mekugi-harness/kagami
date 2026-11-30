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
