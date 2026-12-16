use crate::graph::markdown::PathExistence;
use crate::model::{FileExtract, Language};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
struct TsPathMapping {
    pattern: String,
    base_dir: String,
    targets: Vec<String>,
}

#[derive(Debug, Clone)]
struct TsConfigEntry {
    base_dir: String,
    has_base_url: bool,
    /// Sorted by specificity: exact matches first, then longest wildcard prefix first.
    paths: Vec<TsPathMapping>,
}

#[derive(Debug, Default)]
pub(crate) struct TsConfigIndex {
    /// Normalized directory containing a tsconfig.json/jsconfig.json ("" for repo root) -> parsed config.
    configs_by_dir: HashMap<String, TsConfigEntry>,
}

impl TsConfigIndex {
    pub(crate) fn build(
        extracts: &[FileExtract],
        path_check: PathExistence<'_>,
        watched: &mut Vec<(String, bool)>,
    ) -> Self {
        let mut configs_by_dir: HashMap<String, TsConfigEntry> = HashMap::new();
        let mut checked_dirs: HashSet<String> = HashSet::new();
        let mut seen_watched: HashSet<String> = watched.iter().map(|(p, _)| p.clone()).collect();

        for ext in extracts {
            if !matches!(
                ext.lang,
                Language::TypeScript | Language::JavaScript | Language::Svelte
            ) {
                continue;
            }
            let mut dir = parent_dir(&ext.file).to_string();
            loop {
                if !checked_dirs.insert(dir.clone()) {
                    break;
                }
                for name in ["tsconfig.json", "jsconfig.json"] {
                    let rel_cfg = join_dir_file(&dir, name);
                    if let Some(raw) =
                        path_check.read_file_and_watch(&rel_cfg, watched, &mut seen_watched)
                        && let Some(entry) = parse_tsconfig_with_extends(
                            &rel_cfg,
                            &raw,
                            path_check,
                            watched,
                            &mut seen_watched,
                            0,
                        )
                    {
                        configs_by_dir.insert(dir.clone(), entry);
                        break;
                    }
                }
                if dir.is_empty() {
                    break;
                }
                dir = parent_dir(&dir).to_string();
            }
        }

        Self { configs_by_dir }
    }

    /// Resolve a non-relative TS/JS module specifier (e.g. `@/components/Button`) using
    /// the nearest ancestor `tsconfig.json` / `jsconfig.json` for `from_file`.
    pub(crate) fn resolve_candidates(&self, from_file: &str, specifier: &str) -> Vec<String> {
        if self.configs_by_dir.is_empty()
            || specifier.is_empty()
            || specifier.starts_with("./")
            || specifier.starts_with("../")
        {
            return Vec::new();
        }
        let Some(cfg) = self.nearest_config(from_file) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for mapping in &cfg.paths {
            if let Some((prefix, suffix)) = mapping.pattern.split_once('*') {
                if specifier.starts_with(prefix)
                    && specifier.ends_with(suffix)
                    && specifier.len() >= prefix.len() + suffix.len()
                {
                    let matched = &specifier[prefix.len()..specifier.len() - suffix.len()];
                    for target in &mapping.targets {
                        let rewritten = if let Some((t_pre, t_suf)) = target.split_once('*') {
                            format!("{}{}{}", t_pre, matched, t_suf)
                        } else {
                            target.clone()
                        };
                        if let Some(joined) = join_rel_path(&mapping.base_dir, &rewritten) {
                            out.push(joined);
                        }
                    }
                    break;
                }
            } else if specifier == mapping.pattern {
                for target in &mapping.targets {
                    if let Some(joined) = join_rel_path(&mapping.base_dir, target) {
                        out.push(joined);
                    }
                }
                break;
            }
        }
        if cfg.has_base_url
            && let Some(joined) = join_rel_path(&cfg.base_dir, specifier)
            && !out.contains(&joined)
        {
            out.push(joined);
        }
        out
    }

    fn nearest_config(&self, from_file: &str) -> Option<&TsConfigEntry> {
        let mut dir = parent_dir(from_file);
        loop {
            if let Some(cfg) = self.configs_by_dir.get(dir) {
                return Some(cfg);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent_dir(dir);
        }
    }
}

pub(crate) fn collect_extended_tsconfig_paths(
    root: &Path,
    initial_cfg_rel: &str,
    out: &mut Vec<String>,
) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut curr = initial_cfg_rel.to_string();
    for _ in 0..4 {
        if !seen.insert(curr.clone()) {
            break;
        }
        let Ok(raw) = std::fs::read_to_string(root.join(&curr)) else {
            break;
        };
        let cleaned = strip_jsonc(&raw);
        let Ok(val) = serde_json::from_str::<Value>(&cleaned) else {
            break;
        };
        let Some(ext_str) = val.get("extends").and_then(|v| v.as_str()) else {
            break;
        };
        if !ext_str.starts_with("./") && !ext_str.starts_with("../") {
            break;
        }
        let cfg_dir = parent_dir(&curr);
        let Some(joined) = join_rel_path(cfg_dir, ext_str) else {
            break;
        };
        let mut next = None;
        for cand in [joined.clone(), format!("{}.json", joined)] {
            if root.join(&cand).is_file() {
                next = Some(cand);
                break;
            }
        }
        let Some(next_rel) = next else {
            break;
        };
        out.push(next_rel.clone());
        curr = next_rel;
    }
}

fn parse_tsconfig_with_extends(
    rel_cfg: &str,
    raw: &str,
    path_check: PathExistence<'_>,
    watched: &mut Vec<(String, bool)>,
    seen_watched: &mut HashSet<String>,
    depth: usize,
) -> Option<TsConfigEntry> {
    let cleaned = strip_jsonc(raw);
    let val: Value = serde_json::from_str(&cleaned).ok()?;
    let cfg_dir = parent_dir(rel_cfg);

    let mut base_entry: Option<TsConfigEntry> = None;
    if depth < 4
        && let Some(ext_str) = val.get("extends").and_then(|v| v.as_str())
        && (ext_str.starts_with("./") || ext_str.starts_with("../"))
    {
        let mut candidates = Vec::new();
        if let Some(p) = join_rel_path(cfg_dir, ext_str) {
            candidates.push(p.clone());
            if !p.ends_with(".json") {
                candidates.push(format!("{}.json", p));
            }
        }
        for cand in candidates {
            if let Some(parent_raw) =
                path_check.read_file_and_watch(&cand, watched, seen_watched)
            {
                base_entry = parse_tsconfig_with_extends(
                    &cand,
                    &parent_raw,
                    path_check,
                    watched,
                    seen_watched,
                    depth + 1,
                );
                if base_entry.is_some() {
                    break;
                }
            }
        }
    }

    let comp = val.get("compilerOptions");
    let own_base_url = comp
        .and_then(|c| c.get("baseUrl"))
        .and_then(|v| v.as_str())
        .and_then(|b| join_rel_path(cfg_dir, b));

    let (base_dir, has_base_url, child_overrides_base_url) = if let Some(b) = own_base_url {
        (b, true, true)
    } else if let Some(ref parent) = base_entry {
        if parent.has_base_url {
            (parent.base_dir.clone(), true, false)
        } else {
            (cfg_dir.to_string(), false, false)
        }
    } else {
        (cfg_dir.to_string(), false, false)
    };

    let mut merged_paths: HashMap<String, TsPathMapping> = HashMap::new();
    let child_paths_obj = comp
        .and_then(|c| c.get("paths"))
        .and_then(|v| v.as_object());
    if child_paths_obj.is_none() {
        if let Some(parent) = base_entry {
            for mut mapping in parent.paths {
                if child_overrides_base_url {
                    mapping.base_dir = base_dir.clone();
                }
                merged_paths.insert(mapping.pattern.clone(), mapping);
            }
        }
    }
    if let Some(paths_obj) = child_paths_obj {
        for (pat, targets_val) in paths_obj {
            if let Some(arr) = targets_val.as_array() {
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if !targets.is_empty() {
                    merged_paths.insert(
                        pat.clone(),
                        TsPathMapping {
                            pattern: pat.clone(),
                            base_dir: base_dir.clone(),
                            targets,
                        },
                    );
                }
            }
        }
    }

    let mut paths: Vec<TsPathMapping> = merged_paths.into_values().collect();
    // Order exact matches before wildcards, and longer wildcard prefixes before shorter ones.
    paths.sort_by(|a, b| {
        let a = &a.pattern;
        let b = &b.pattern;
        let a_wild = a.contains('*');
        let b_wild = b.contains('*');
        a_wild
            .cmp(&b_wild)
            .then_with(|| {
                let a_pre = a.split_once('*').map(|(p, _)| p.len()).unwrap_or(a.len());
                let b_pre = b.split_once('*').map(|(p, _)| p.len()).unwrap_or(b.len());
                b_pre.cmp(&a_pre)
            })
            .then_with(|| a.cmp(b))
    });

    Some(TsConfigEntry {
        base_dir,
        has_base_url,
        paths,
    })
}

/// Strip JSONC `//` line comments, `/* ... */` block comments, UTF-8 BOM, and trailing commas
/// before `}` or `]` while preserving string literals verbatim.
pub(crate) fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push(b'\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            no_comments.push(b);
            i += 1;
        }
    }

    // Second pass: remove trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escaped = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
        } else if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len()
                && matches!(no_comments[k], b' ' | b'\t' | b'\r' | b'\n')
            {
                k += 1;
            }
            if k < no_comments.len() && matches!(no_comments[k], b'}' | b']') {
                j += 1;
                continue;
            }
            out.push(b);
            j += 1;
        } else {
            out.push(b);
            j += 1;
        }
    }

    String::from_utf8(out).unwrap_or_default()
}

fn parent_dir(rel_path: &str) -> &str {
    rel_path.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

fn join_dir_file(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_string()
    } else {
        format!("{}/{}", dir, file)
    }
}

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
