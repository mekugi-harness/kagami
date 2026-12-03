use crate::config::matches_path_scope;
use crate::ir::normalize::{normalize_func, NormalizeOptions};
use crate::ir::{IrFunc, IrNode, LoopKind};
use crate::lang::CancelledError;
use crate::model::{DocUnit, Language, Span};
use anyhow::Result;
use globset::GlobSet;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Serialize)]
pub struct SimilarPair {
    pub score: f64,
    pub match_kind: String,
    pub symbol_a: String,
    pub file_a: String,
    pub lang_a: Language,
    pub span_a: Span,
    pub symbol_b: String,
    pub file_b: String,
    pub lang_b: Language,
    pub span_b: Span,
    pub ir_nodes_a: usize,
    pub ir_nodes_b: usize,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct SimilarOptions {
    pub min_similarity: f64,
    pub min_nodes: usize,
    pub cross_lang: bool,
    pub strict_literals: bool,
    pub limit: usize,
    pub langs: Option<HashSet<Language>>,
    pub include_docs: bool,
    pub include_tests: bool,
    /// Optional glob post-filter: emit pairs where `file_a` or `file_b` matches.
    pub path_filter: Option<GlobSet>,
    /// Optional exact repo-relative file path set (normalized with `/` separators): emit pairs
    /// where `file_a` or `file_b` is in `focus_paths`. Supports literal paths with glob
    /// metacharacters such as `[id]`.
    pub focus_paths: Option<HashSet<String>>,
}

impl Default for SimilarOptions {
    fn default() -> Self {
        Self {
            min_similarity: 0.85,
            min_nodes: 12,
            cross_lang: false,
            strict_literals: false,
            limit: 100,
            langs: None,
            include_docs: true,
            include_tests: true,
            path_filter: None,
            focus_paths: None,
        }
    }
}

impl SimilarOptions {
    pub fn has_path_focus(&self) -> bool {
        self.path_filter.is_some() || self.focus_paths.is_some()
    }

    pub fn matches_path(&self, path: &str) -> bool {
        matches_path_scope(path, self.path_filter.as_ref(), self.focus_paths.as_ref())
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
}

struct PreparedFunc<'a> {
    func: &'a IrFunc,
    nodes: usize,
    exact_hash: [u8; 32],
    features: HashMap<u64, u32>,
    minhash: [u64; NUM_HASHES],
}

const NUM_HASHES: usize = 64;
const BANDS: usize = 16;
const ROWS_PER_BAND: usize = NUM_HASHES / BANDS;

pub fn find_similar(funcs: &[IrFunc], opts: &SimilarOptions) -> Vec<SimilarPair> {
    find_similar_cancellable(funcs, opts, None)
        .expect("find_similar_cancellable is infallible without cancellation")
}

pub fn find_similar_cancellable(
    funcs: &[IrFunc],
    opts: &SimilarOptions,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<SimilarPair>> {
    if is_cancelled(cancel) {
        return Err(CancelledError.into());
    }
    let norm_opts = NormalizeOptions {
        strict_literals: opts.strict_literals,
    };

    let mut prepared: Vec<PreparedFunc> = Vec::new();
    for (idx, f) in funcs.iter().enumerate() {
        if idx & 63 == 0 && is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        if !opts.include_tests && f.is_test {
            continue;
        }
        let lang_ok = if f.is_doc_fence {
            if !opts.include_docs {
                false
            } else if let Some(ref ls) = opts.langs {
                ls.contains(&Language::Markdown) || (opts.cross_lang && ls.contains(&f.lang))
            } else {
                true
            }
        } else if let Some(ref ls) = opts.langs {
            ls.contains(&f.lang)
        } else {
            true
        };
        if !lang_ok {
            continue;
        }
        let norm = normalize_func(f, norm_opts);
        let nodes = norm.node_count();
        if nodes < opts.min_nodes {
            continue;
        }
        let exact_bytes = serde_json::to_vec(&norm).unwrap_or_default();
        let exact_hash = *blake3::hash(&exact_bytes).as_bytes();
        let mut features = HashMap::new();
        extract_features(&norm, &mut features);
        let minhash = compute_minhash(&features);
        prepared.push(PreparedFunc {
            func: f,
            nodes,
            exact_hash,
            features,
            minhash,
        });
    }

    let has_focus = opts.has_path_focus();
    let is_focused: Vec<bool> = if has_focus {
        prepared.iter().map(|pf| opts.matches_path(&pf.func.file)).collect()
    } else {
        Vec::new()
    };
    if has_focus && !is_focused.iter().any(|&b| b) {
        return Ok(Vec::new());
    }

    let mut candidate_pairs: HashSet<(usize, usize)> = HashSet::new();

    let mut exact_buckets: HashMap<(Option<Language>, Option<bool>, [u8; 32]), Vec<usize>> =
        HashMap::new();
    for (idx, pf) in prepared.iter().enumerate() {
        let lang_key = if opts.cross_lang { None } else { Some(pf.func.lang) };
        let fence_key = if opts.cross_lang {
            None
        } else {
            Some(pf.func.is_doc_fence)
        };
        exact_buckets
            .entry((lang_key, fence_key, pf.exact_hash))
            .or_default()
            .push(idx);
    }
    for indices in exact_buckets.values() {
        if is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        if indices.len() < 2 {
            continue;
        }
        if has_focus && !indices.iter().any(|&i| is_focused[i]) {
            continue;
        }
        if has_focus {
            if indices.len() <= 64 {
                for (i, &idx_i) in indices.iter().enumerate() {
                    let foc_i = is_focused[idx_i];
                    for &idx_j in &indices[(i + 1)..] {
                        if !foc_i && !is_focused[idx_j] {
                            continue;
                        }
                        let pair = if idx_i < idx_j {
                            (idx_i, idx_j)
                        } else {
                            (idx_j, idx_i)
                        };
                        candidate_pairs.insert(pair);
                    }
                }
            } else {
                let focused_in_bucket: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|&i| is_focused[i])
                    .take(32)
                    .collect();
                for &fi in &focused_in_bucket {
                    let mut paired = 0usize;
                    for &other in indices {
                        if other == fi {
                            continue;
                        }
                        let pair = if fi < other { (fi, other) } else { (other, fi) };
                        candidate_pairs.insert(pair);
                        paired += 1;
                        if paired >= 64 {
                            break;
                        }
                    }
                }
            }
        } else {
            let cap = indices.len().min(32);
            for i in 0..cap {
                for j in (i + 1)..cap {
                    candidate_pairs.insert((indices[i], indices[j]));
                }
            }
        }
    }

    for band in 0..BANDS {
        if is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        let mut buckets: HashMap<(Option<Language>, Option<bool>, [u64; ROWS_PER_BAND]), Vec<usize>> =
            HashMap::new();
        let offset = band * ROWS_PER_BAND;
        for (idx, pf) in prepared.iter().enumerate() {
            let mut key = [0u64; ROWS_PER_BAND];
            key.copy_from_slice(&pf.minhash[offset..offset + ROWS_PER_BAND]);
            let lang_key = if opts.cross_lang { None } else { Some(pf.func.lang) };
            let fence_key = if opts.cross_lang {
                None
            } else {
                Some(pf.func.is_doc_fence)
            };
            buckets.entry((lang_key, fence_key, key)).or_default().push(idx);
        }
        for indices in buckets.values() {
            if indices.len() < 2 {
                continue;
            }
            if has_focus && !indices.iter().any(|&i| is_focused[i]) {
                continue;
            }
            if indices.len() <= 64 {
                for (i, &idx_i) in indices.iter().enumerate() {
                    let foc_i = !has_focus || is_focused[idx_i];
                    for &idx_j in &indices[(i + 1)..] {
                        if !foc_i && !is_focused[idx_j] {
                            continue;
                        }
                        let (a, b) = if idx_i < idx_j {
                            (idx_i, idx_j)
                        } else {
                            (idx_j, idx_i)
                        };
                        candidate_pairs.insert((a, b));
                    }
                }
            } else if has_focus {
                let focused_in_bucket: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|&i| is_focused[i])
                    .take(32)
                    .collect();
                for &fi in &focused_in_bucket {
                    let mut paired = 0usize;
                    for &other in indices {
                        if other == fi {
                            continue;
                        }
                        let pair = if fi < other { (fi, other) } else { (other, fi) };
                        candidate_pairs.insert(pair);
                        paired += 1;
                        if paired >= 64 {
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut results = Vec::new();
    for (pair_idx, (i, j)) in candidate_pairs.into_iter().enumerate() {
        if pair_idx & 63 == 0 && is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        if has_focus && !is_focused[i] && !is_focused[j] {
            continue;
        }
        let a = &prepared[i];
        let b = &prepared[j];
        if !opts.cross_lang && (a.func.lang != b.func.lang || a.func.is_doc_fence != b.func.is_doc_fence) {
            continue;
        }
        if a.func.file == b.func.file && a.func.span.start_line == b.func.span.start_line {
            continue;
        }
        let is_doc_ir = a.func.is_doc_fence || b.func.is_doc_fence;
        let (score, match_kind, reason) = if a.exact_hash == b.exact_hash {
            (
                1.0,
                if is_doc_ir { "exact-doc-ir" } else { "exact-ir" }.to_string(),
                if is_doc_ir {
                    "identical canonical fenced-code IR".to_string()
                } else {
                    "identical canonical IR".to_string()
                },
            )
        } else {
            let s = weighted_dice(&a.features, &b.features);
            if s < opts.min_similarity {
                continue;
            }
            let diff = (a.nodes as isize - b.nodes as isize).abs();
            (
                (s * 1000.0).round() / 1000.0,
                if is_doc_ir { "near-doc-ir" } else { "near-ir" }.to_string(),
                format!("structural IR match (node delta: {})", diff),
            )
        };

        if score >= opts.min_similarity {
            let (left, right) = if (
                a.func.file.as_str(),
                a.func.span.start_line,
                a.func.name.as_str(),
            ) <= (
                b.func.file.as_str(),
                b.func.span.start_line,
                b.func.name.as_str(),
            ) {
                (a, b)
            } else {
                (b, a)
            };
            results.push(SimilarPair {
                score,
                match_kind,
                symbol_a: left.func.name.clone(),
                file_a: left.func.file.clone(),
                lang_a: left.func.lang,
                span_a: left.func.span,
                symbol_b: right.func.name.clone(),
                file_b: right.func.file.clone(),
                lang_b: right.func.lang,
                span_b: right.func.span,
                ir_nodes_a: left.nodes,
                ir_nodes_b: right.nodes,
                reason,
            });
        }
    }

    sort_similar_pairs(&mut results);
    if opts.limit > 0 && results.len() > opts.limit {
        results.truncate(opts.limit);
    }
    Ok(results)
}

/// Run both Track 1 (Markdown prose/section similarity) and Track 2 (code + fenced-code IR similarity).
pub fn find_similar_all(
    funcs: &[IrFunc],
    doc_units: &[DocUnit],
    opts: &SimilarOptions,
) -> Vec<SimilarPair> {
    find_similar_all_cancellable(funcs, doc_units, opts, None)
        .expect("find_similar_all_cancellable is infallible without cancellation")
}

pub fn find_similar_all_cancellable(
    funcs: &[IrFunc],
    doc_units: &[DocUnit],
    opts: &SimilarOptions,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<SimilarPair>> {
    if is_cancelled(cancel) {
        return Err(CancelledError.into());
    }
    let mut unlimited = opts.clone();
    unlimited.limit = 0;

    let mut results = find_similar_cancellable(funcs, &unlimited, cancel)?;
    if opts.include_docs
        && opts
            .langs
            .as_ref()
            .is_none_or(|ls| ls.contains(&Language::Markdown))
    {
        results.extend(find_similar_docs_cancellable(doc_units, &unlimited, cancel)?);
    }

    sort_similar_pairs(&mut results);
    if opts.limit > 0 && results.len() > opts.limit {
        results.truncate(opts.limit);
    }
    Ok(results)
}

struct PreparedDoc<'a> {
    unit: &'a DocUnit,
    tokens: usize,
    exact_hash: [u8; 32],
    features: HashMap<u64, u32>,
    minhash: [u64; NUM_HASHES],
}

pub fn find_similar_docs(doc_units: &[DocUnit], opts: &SimilarOptions) -> Vec<SimilarPair> {
    find_similar_docs_cancellable(doc_units, opts, None)
        .expect("find_similar_docs_cancellable is infallible without cancellation")
}

pub fn find_similar_docs_cancellable(
    doc_units: &[DocUnit],
    opts: &SimilarOptions,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<SimilarPair>> {
    if is_cancelled(cancel) {
        return Err(CancelledError.into());
    }
    let mut prepared: Vec<PreparedDoc> = Vec::new();
    for (idx, u) in doc_units.iter().enumerate() {
        if idx & 63 == 0 && is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        let words = if opts.strict_literals {
            &u.words_strict
        } else {
            &u.words_norm
        };
        let tokens = words.len() + u.inline_code_tokens.len();
        if tokens < opts.min_nodes {
            continue;
        }
        let mut hasher = blake3::Hasher::new();
        for w in words {
            hasher.update(w.as_bytes());
            hasher.update(&[0u8]);
        }
        hasher.update(&[1u8]);
        for c in &u.inline_code_tokens {
            hasher.update(c.as_bytes());
            hasher.update(&[0u8]);
        }
        let exact_hash = *hasher.finalize().as_bytes();

        let mut features: HashMap<u64, u32> = HashMap::new();
        const LEX_WEIGHT: u32 = 6;
        const STRUCT_WEIGHT: u32 = 1;
        if words.len() >= 4 {
            for win in words.windows(4) {
                let h = hash_str_slice("W4", win);
                *features.entry(h).or_insert(0) += LEX_WEIGHT;
            }
        } else {
            for w in words {
                let h = hash_str_slice("W1", std::slice::from_ref(w));
                *features.entry(h).or_insert(0) += LEX_WEIGHT;
            }
        }
        if u.inline_code_tokens.len() >= 2 {
            for win in u.inline_code_tokens.windows(2) {
                let h = hash_str_slice("C2", win);
                *features.entry(h).or_insert(0) += LEX_WEIGHT;
            }
        } else if let Some(tok) = u.inline_code_tokens.first() {
            let h = hash_str_slice("C1", std::slice::from_ref(tok));
            *features.entry(h).or_insert(0) += LEX_WEIGHT;
        }
        let max_struct = ((words.len() + u.inline_code_tokens.len()) / 4).max(1);
        if u.block_tags.len() >= 2 {
            for win in u.block_tags.windows(2).take(max_struct) {
                let h = hash_str_slice("B2", win);
                *features.entry(h).or_insert(0) += STRUCT_WEIGHT;
            }
        } else if let Some(tag) = u.block_tags.first() {
            let h = hash_str_slice("B1", std::slice::from_ref(tag));
            *features.entry(h).or_insert(0) += STRUCT_WEIGHT;
        }

        let minhash = compute_minhash(&features);
        prepared.push(PreparedDoc {
            unit: u,
            tokens,
            exact_hash,
            features,
            minhash,
        });
    }

    let has_focus = opts.has_path_focus();
    let is_focused: Vec<bool> = if has_focus {
        prepared.iter().map(|pd| opts.matches_path(&pd.unit.file)).collect()
    } else {
        Vec::new()
    };
    if has_focus && !is_focused.iter().any(|&b| b) {
        return Ok(Vec::new());
    }

    let mut candidate_pairs: HashSet<(usize, usize)> = HashSet::new();

    let mut exact_buckets: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
    for (idx, pd) in prepared.iter().enumerate() {
        exact_buckets.entry(pd.exact_hash).or_default().push(idx);
    }
    for indices in exact_buckets.values() {
        if is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        if indices.len() < 2 {
            continue;
        }
        if has_focus && !indices.iter().any(|&i| is_focused[i]) {
            continue;
        }
        if has_focus {
            if indices.len() <= 64 {
                for (i, &idx_i) in indices.iter().enumerate() {
                    let foc_i = is_focused[idx_i];
                    for &idx_j in &indices[(i + 1)..] {
                        if !foc_i && !is_focused[idx_j] {
                            continue;
                        }
                        let pair = if idx_i < idx_j {
                            (idx_i, idx_j)
                        } else {
                            (idx_j, idx_i)
                        };
                        candidate_pairs.insert(pair);
                    }
                }
            } else {
                let focused_in_bucket: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|&i| is_focused[i])
                    .take(32)
                    .collect();
                for &fi in &focused_in_bucket {
                    let mut paired = 0usize;
                    for &other in indices {
                        if other == fi {
                            continue;
                        }
                        let pair = if fi < other { (fi, other) } else { (other, fi) };
                        candidate_pairs.insert(pair);
                        paired += 1;
                        if paired >= 64 {
                            break;
                        }
                    }
                }
            }
        } else {
            let cap = indices.len().min(32);
            for i in 0..cap {
                for j in (i + 1)..cap {
                    candidate_pairs.insert((indices[i], indices[j]));
                }
            }
        }
    }

    for band in 0..BANDS {
        if is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        let mut buckets: HashMap<[u64; ROWS_PER_BAND], Vec<usize>> = HashMap::new();
        let offset = band * ROWS_PER_BAND;
        for (idx, pd) in prepared.iter().enumerate() {
            let mut key = [0u64; ROWS_PER_BAND];
            key.copy_from_slice(&pd.minhash[offset..offset + ROWS_PER_BAND]);
            buckets.entry(key).or_default().push(idx);
        }
        for indices in buckets.values() {
            if indices.len() < 2 {
                continue;
            }
            if has_focus && !indices.iter().any(|&i| is_focused[i]) {
                continue;
            }
            if indices.len() <= 64 {
                for (i, &idx_i) in indices.iter().enumerate() {
                    let foc_i = !has_focus || is_focused[idx_i];
                    for &idx_j in &indices[(i + 1)..] {
                        if !foc_i && !is_focused[idx_j] {
                            continue;
                        }
                        let (a, b) = if idx_i < idx_j {
                            (idx_i, idx_j)
                        } else {
                            (idx_j, idx_i)
                        };
                        candidate_pairs.insert((a, b));
                    }
                }
            } else if has_focus {
                let focused_in_bucket: Vec<usize> = indices
                    .iter()
                    .copied()
                    .filter(|&i| is_focused[i])
                    .take(32)
                    .collect();
                for &fi in &focused_in_bucket {
                    let mut paired = 0usize;
                    for &other in indices {
                        if other == fi {
                            continue;
                        }
                        let pair = if fi < other { (fi, other) } else { (other, fi) };
                        candidate_pairs.insert(pair);
                        paired += 1;
                        if paired >= 64 {
                            break;
                        }
                    }
                }
            }
        }
    }

    let mut raw_matches: Vec<(bool, SimilarPair)> = Vec::new();
    let mut matched_doc_file_pairs: HashSet<(String, String)> = HashSet::new();

    for (pair_idx, (i, j)) in candidate_pairs.into_iter().enumerate() {
        if pair_idx & 63 == 0 && is_cancelled(cancel) {
            return Err(CancelledError.into());
        }
        if has_focus && !is_focused[i] && !is_focused[j] {
            continue;
        }
        let a = &prepared[i];
        let b = &prepared[j];
        if a.unit.is_document != b.unit.is_document {
            continue;
        }
        if a.unit.file == b.unit.file
            && a.unit.span.start_line <= b.unit.span.end_line
            && b.unit.span.start_line <= a.unit.span.end_line
        {
            continue;
        }
        let (score, match_kind, reason) = if a.exact_hash == b.exact_hash {
            (
                1.0,
                "exact-md".to_string(),
                "identical canonical markdown prose".to_string(),
            )
        } else {
            let s = weighted_dice(&a.features, &b.features);
            if s < opts.min_similarity {
                continue;
            }
            let diff = (a.tokens as isize - b.tokens as isize).abs();
            (
                (s * 1000.0).round() / 1000.0,
                "near-md".to_string(),
                format!("markdown prose match (token delta: {})", diff),
            )
        };

        if score >= opts.min_similarity {
            let is_doc_pair = a.unit.is_document && b.unit.is_document;
            if is_doc_pair {
                let pair_key = if a.unit.file <= b.unit.file {
                    (a.unit.file.clone(), b.unit.file.clone())
                } else {
                    (b.unit.file.clone(), a.unit.file.clone())
                };
                matched_doc_file_pairs.insert(pair_key);
            }
            let (left, right) = if (
                a.unit.file.as_str(),
                a.unit.span.start_line,
                a.unit.name.as_str(),
            ) <= (
                b.unit.file.as_str(),
                b.unit.span.start_line,
                b.unit.name.as_str(),
            ) {
                (a, b)
            } else {
                (b, a)
            };
            raw_matches.push((
                is_doc_pair,
                SimilarPair {
                    score,
                    match_kind,
                    symbol_a: left.unit.name.clone(),
                    file_a: left.unit.file.clone(),
                    lang_a: Language::Markdown,
                    span_a: left.unit.span,
                    symbol_b: right.unit.name.clone(),
                    file_b: right.unit.file.clone(),
                    lang_b: Language::Markdown,
                    span_b: right.unit.span,
                    ir_nodes_a: left.tokens,
                    ir_nodes_b: right.tokens,
                    reason,
                },
            ));
        }
    }

    let mut results: Vec<SimilarPair> = raw_matches
        .into_iter()
        .filter(|(is_doc_pair, p)| {
            if *is_doc_pair {
                return true;
            }
            let pair_key = if p.file_a <= p.file_b {
                (p.file_a.clone(), p.file_b.clone())
            } else {
                (p.file_b.clone(), p.file_a.clone())
            };
            !matched_doc_file_pairs.contains(&pair_key)
        })
        .map(|(_, p)| p)
        .collect();

    sort_similar_pairs(&mut results);
    if opts.limit > 0 && results.len() > opts.limit {
        results.truncate(opts.limit);
    }
    Ok(results)
}

fn sort_similar_pairs(results: &mut [SimilarPair]) {
    results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (b.ir_nodes_a + b.ir_nodes_b).cmp(&(a.ir_nodes_a + a.ir_nodes_b)))
            .then_with(|| a.file_a.cmp(&b.file_a))
            .then_with(|| a.span_a.start_line.cmp(&b.span_a.start_line))
            .then_with(|| a.symbol_a.cmp(&b.symbol_a))
            .then_with(|| a.file_b.cmp(&b.file_b))
            .then_with(|| a.span_b.start_line.cmp(&b.span_b.start_line))
            .then_with(|| a.symbol_b.cmp(&b.symbol_b))
            .then_with(|| a.match_kind.cmp(&b.match_kind))
    });
}

fn hash_str_slice(tag: &str, items: &[String]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag.as_bytes());
    hasher.update(&[0u8]);
    for s in items {
        hasher.update(s.as_bytes());
        hasher.update(&[0u8]);
    }
    let out = hasher.finalize();
    u64::from_le_bytes(out.as_bytes()[0..8].try_into().unwrap())
}

pub fn pair_similarity(a: &IrFunc, b: &IrFunc, strict_literals: bool) -> f64 {
    let norm_opts = NormalizeOptions { strict_literals };
    let na = normalize_func(a, norm_opts);
    let nb = normalize_func(b, norm_opts);
    let ba = serde_json::to_vec(&na).unwrap_or_default();
    let bb = serde_json::to_vec(&nb).unwrap_or_default();
    if blake3::hash(&ba) == blake3::hash(&bb) {
        return 1.0;
    }
    let mut fa = HashMap::new();
    let mut fb = HashMap::new();
    extract_features(&na, &mut fa);
    extract_features(&nb, &mut fb);
    weighted_dice(&fa, &fb)
}

fn hash_tag(tag: &str, children: &[u64]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(tag.as_bytes());
    for c in children {
        hasher.update(&c.to_le_bytes());
    }
    let out = hasher.finalize();
    u64::from_le_bytes(out.as_bytes()[0..8].try_into().unwrap())
}

fn extract_features(node: &IrNode, out: &mut HashMap<u64, u32>) -> u64 {
    let h = match node {
        IrNode::Seq(items) => {
            let mut ch = Vec::with_capacity(items.len());
            for item in items {
                ch.push(extract_features(item, out));
            }
            for w in ch.windows(2) {
                let bg = hash_tag("SEQ_BIGRAM", w);
                *out.entry(bg).or_insert(0) += 2;
            }
            hash_tag("Seq", &ch)
        }
        IrNode::Loop { kind, body, .. } => {
            let kh = match kind {
                LoopKind::IterRange { start, end, step } => {
                    let s = extract_features(start, out);
                    let e = extract_features(end, out);
                    let st = extract_features(step, out);
                    hash_tag("LoopRange", &[s, e, st])
                }
                LoopKind::IterSeq { seq } => {
                    let s = extract_features(seq, out);
                    hash_tag("LoopSeq", &[s])
                }
                LoopKind::While { cond } => {
                    let c = extract_features(cond, out);
                    hash_tag("LoopWhile", &[c])
                }
                LoopKind::Infinite => hash_tag("LoopInf", &[]),
            };
            let bh = extract_features(body, out);
            *out.entry(kh).or_insert(0) += 3;
            hash_tag("Loop", &[kh, bh])
        }
        IrNode::MultiBranch {
            scrutinee,
            arms,
            default,
        } => {
            let mut ch = Vec::new();
            if let Some(s) = scrutinee {
                ch.push(extract_features(s, out));
            }
            for (k, v) in arms {
                let kh = extract_features(k, out);
                let vh = extract_features(v, out);
                let arm_h = hash_tag("Arm", &[kh, vh]);
                *out.entry(arm_h).or_insert(0) += 2;
                ch.push(arm_h);
            }
            if let Some(d) = default {
                ch.push(extract_features(d, out));
            }
            hash_tag("MultiBranch", &ch)
        }
        IrNode::Branch {
            cond,
            then_br,
            else_br,
        } => {
            let c = extract_features(cond, out);
            let t = extract_features(then_br, out);
            let mut ch = vec![c, t];
            if let Some(e) = else_br {
                ch.push(extract_features(e, out));
            }
            hash_tag("Branch", &ch)
        }
        IrNode::Return(v) => {
            let ch: Vec<u64> = v.iter().map(|x| extract_features(x, out)).collect();
            hash_tag("Return", &ch)
        }
        IrNode::Break => hash_tag("Break", &[]),
        IrNode::Continue => hash_tag("Continue", &[]),
        IrNode::PropagateErr(e) => {
            let eh = extract_features(e, out);
            hash_tag("PropagateErr", &[eh])
        }
        IrNode::Assign { dst, val } => {
            let vh = extract_features(val, out);
            let dh = hash_tag(dst, &[]);
            hash_tag("Assign", &[dh, vh])
        }
        IrNode::Call { callee, args } => {
            let mut ch = vec![hash_tag(callee, &[])];
            for a in args {
                ch.push(extract_features(a, out));
            }
            hash_tag("Call", &ch)
        }
        IrNode::BinOp { op, lhs, rhs } => {
            let l = extract_features(lhs, out);
            let r = extract_features(rhs, out);
            hash_tag(&format!("BinOp:{:?}", op), &[l, r])
        }
        IrNode::UnOp { op, expr } => {
            let e = extract_features(expr, out);
            hash_tag(&format!("UnOp:{:?}", op), &[e])
        }
        IrNode::Member { obj, field } => {
            let o = extract_features(obj, out);
            hash_tag(&format!("Member:{}", field), &[o])
        }
        IrNode::Index { obj, idx } => {
            let o = extract_features(obj, out);
            let i = extract_features(idx, out);
            hash_tag("Index", &[o, i])
        }
        IrNode::Var(v) => hash_tag(&format!("Var:{}", v), &[]),
        IrNode::Lit(l) => hash_tag(&format!("Lit:{:?}", l), &[]),
        IrNode::Opaque(s) => hash_tag(&format!("Opaque:{}", s), &[]),
    };
    *out.entry(h).or_insert(0) += 1;
    h
}

fn compute_minhash(features: &HashMap<u64, u32>) -> [u64; NUM_HASHES] {
    let mut sig = [u64::MAX; NUM_HASHES];
    for &feat in features.keys() {
        for (i, slot) in sig.iter_mut().enumerate() {
            let seed = (i as u64).wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(1);
            let h = splitmix64(feat ^ seed);
            if h < *slot {
                *slot = h;
            }
        }
    }
    sig
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

fn weighted_dice(a: &HashMap<u64, u32>, b: &HashMap<u64, u32>) -> f64 {
    let sum_a: u64 = a.values().map(|&v| v as u64).sum();
    let sum_b: u64 = b.values().map(|&v| v as u64).sum();
    if sum_a + sum_b == 0 {
        return 0.0;
    }
    let mut inter: u64 = 0;
    for (k, &va) in a {
        if let Some(&vb) = b.get(k) {
            inter += va.min(vb) as u64;
        }
    }
    (2.0 * inter as f64) / (sum_a + sum_b) as f64
}
