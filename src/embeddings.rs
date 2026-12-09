use crate::codegraph_service::{CodeGraphSnapshot, IndexedChunkSource};
use crate::session;
use crate::settings::Settings;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::time::Duration;

const CACHE_VERSION: u32 = 1;
const MAX_CHUNK_CHARS: usize = 2_400;
const CHUNK_OVERLAP_LINES: usize = 4;
const MAX_CACHED_QUERIES: usize = 64;
const EMBED_BATCH_SIZE: usize = 32;

/// A single Unicode-safe line-bounded chunk produced from source or document text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSlice {
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

/// Splits text into line-aligned chunks bounded by `max_chars` (never splitting mid-UTF8 or mid-line).
pub fn chunk_text_by_lines(text: &str, max_chars: usize, overlap_lines: usize) -> Vec<TextSlice> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let limit = max_chars.max(200);
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < lines.len() {
        let mut end = start;
        let mut chars = 0usize;
        while end < lines.len() {
            let line_len = lines[end].chars().count() + 1;
            if end > start && chars + line_len > limit {
                break;
            }
            chars += line_len;
            end += 1;
        }
        let body = lines[start..end].join("\n");
        if !body.trim().is_empty() {
            out.push(TextSlice {
                start_line: start + 1,
                end_line: end,
                text: body,
            });
        }
        if end >= lines.len() {
            break;
        }
        let step = (end - start).saturating_sub(overlap_lines).max(1);
        start += step;
    }
    out
}

pub fn text_hash(s: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = x as f64;
        let yf = y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0) as f32
    }
}

fn tokenize_lexical(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Computes BM25 scores for `query` across `docs`, returning `(doc_index, score)` sorted descending.
pub fn bm25_rank(query: &str, docs: &[&str]) -> Vec<(usize, f32)> {
    let q_terms: Vec<String> = tokenize_lexical(query);
    if q_terms.is_empty() || docs.is_empty() {
        return Vec::new();
    }
    let n = docs.len() as f32;
    let tokenized: Vec<Vec<String>> = docs.iter().map(|d| tokenize_lexical(d)).collect();
    let avg_dl = (tokenized.iter().map(|t| t.len()).sum::<usize>() as f32 / n).max(1.0);

    let mut df: HashMap<&str, usize> = HashMap::new();
    for doc_tokens in &tokenized {
        let unique: HashSet<&str> = doc_tokens.iter().map(String::as_str).collect();
        for term in &q_terms {
            if unique.contains(term.as_str()) {
                *df.entry(term.as_str()).or_insert(0) += 1;
            }
        }
    }

    let k1 = 1.5f32;
    let b = 0.75f32;
    let mut scored = Vec::new();
    for (idx, doc_tokens) in tokenized.iter().enumerate() {
        let dl = doc_tokens.len() as f32;
        let mut tf_map: HashMap<&str, usize> = HashMap::new();
        for t in doc_tokens {
            *tf_map.entry(t.as_str()).or_insert(0) += 1;
        }
        let mut score = 0.0f32;
        for term in &q_terms {
            let tf = *tf_map.get(term.as_str()).unwrap_or(&0) as f32;
            if tf <= 0.0 {
                continue;
            }
            let doc_freq = *df.get(term.as_str()).unwrap_or(&0) as f32;
            let idf = ((n - doc_freq + 0.5) / (doc_freq + 0.5) + 1.0).ln().max(0.0);
            score += idf * (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * (dl / avg_dl)));
        }
        if score > 0.0 {
            scored.push((idx, score));
        }
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored
}

/// Combines multiple ranked lists of item indices using Reciprocal Rank Fusion (`1 / (k + rank)`).
pub fn rrf_merge(lists: &[Vec<usize>], k: f32) -> Vec<(usize, f32)> {
    let mut scores: HashMap<usize, f32> = HashMap::new();
    for list in lists {
        for (rank, &item_idx) in list.iter().enumerate() {
            *scores.entry(item_idx).or_insert(0.0) += 1.0 / (k + (rank as f32) + 1.0);
        }
    }
    let mut out: Vec<(usize, f32)> = scores.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// Calls an OpenAI-compatible `/v1/embeddings` endpoint (shared by Project Embeddings and ChromaDB).
pub fn embed_texts(
    base_url: &str,
    api_key: &str,
    model: &str,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>, String> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let endpoint = normalize_embeddings_url(base_url);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let mut all_vectors = Vec::with_capacity(inputs.len());
    for batch in inputs.chunks(EMBED_BATCH_SIZE) {
        let mut req = client.post(&endpoint).json(&json!({
            "model": model,
            "input": batch,
        }));
        if !api_key.trim().is_empty() {
            req = req.bearer_auth(api_key.trim());
        }
        let resp = req.send().map_err(|e| format!("Embedding request failed ({endpoint}): {e}"))?;
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        if !status.is_success() {
            return Err(format!("Embedding API returned {status}: {}", truncate_str(&body, 300)));
        }
        let parsed: Value =
            serde_json::from_str(&body).map_err(|e| format!("Invalid embedding response JSON: {e}"))?;
        let data = parsed
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| "Embedding response missing 'data' array".to_owned())?;
        let mut indexed: Vec<(usize, Vec<f32>)> = Vec::with_capacity(data.len());
        for (fallback_i, item) in data.iter().enumerate() {
            let idx = item.get("index").and_then(Value::as_u64).unwrap_or(fallback_i as u64) as usize;
            let vec: Vec<f32> = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| "Embedding item missing 'embedding' vector".to_owned())?
                .iter()
                .filter_map(|v| v.as_f64().map(|f| f as f32))
                .collect();
            if vec.is_empty() {
                return Err("Embedding endpoint returned an empty vector".to_owned());
            }
            indexed.push((idx, vec));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        if indexed.len() != batch.len() {
            return Err(format!(
                "Embedding API returned {} vectors for {} inputs",
                indexed.len(),
                batch.len()
            ));
        }
        all_vectors.extend(indexed.into_iter().map(|(_, v)| v));
    }
    Ok(all_vectors)
}

/// Discovers available embedding models from an OpenAI-compatible or Unsloth Studio server.
pub fn discover_embedding_models(base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let url = if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    };
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let mut req = client.get(&url);
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }
    let resp = req.send().map_err(|e| format!("Model discovery failed ({url}): {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Model discovery HTTP {}", resp.status()));
    }
    let parsed: Value = resp.json().map_err(|e| e.to_string())?;
    let mut all = Vec::new();
    let mut preferred = Vec::new();
    if let Some(arr) = parsed.get("data").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                let lower = id.to_ascii_lowercase();
                if lower.contains("embed") || lower.contains("bge") || lower.contains("e5") || lower.contains("nomic") {
                    preferred.push(id.to_owned());
                }
                all.push(id.to_owned());
            }
        }
    }
    let mut list = if preferred.is_empty() { all } else { preferred };
    list.sort();
    list.dedup();
    Ok(list)
}

fn normalize_embeddings_url(base_url: &str) -> String {
    let t = base_url.trim().trim_end_matches('/');
    if t.ends_with("/embeddings") {
        t.to_owned()
    } else if t.ends_with("/v1") {
        format!("{t}/embeddings")
    } else {
        format!("{t}/v1/embeddings")
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let end = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
        format!("{}…", &s[..end])
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedChunk {
    pub module: String,
    pub file: String,
    pub symbol_id: Option<String>,
    pub symbol_name: Option<String>,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
    pub content_hash: u64,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedQuery {
    query: String,
    vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectEmbeddingCache {
    pub version: u32,
    pub project_key: String,
    pub model: String,
    pub chunks: Vec<CachedChunk>,
    #[serde(default)]
    query_cache: Vec<CachedQuery>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectSearchHit {
    pub module: String,
    pub file: String,
    pub symbol_id: Option<String>,
    pub symbol_name: Option<String>,
    pub kind: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: f32,
    pub cosine: f32,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectEmbeddingStats {
    pub total_chunks: usize,
    pub reused_chunks: usize,
    pub embedded_chunks: usize,
    pub model: String,
}

pub fn cache_path_for(project_key: &str) -> Result<PathBuf, String> {
    let dir = session::project_embeddings_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let id = format!("{:016x}.json", text_hash(project_key));
    Ok(dir.join(id))
}

pub fn load_project_cache(project_key: &str) -> Option<ProjectEmbeddingCache> {
    let path = cache_path_for(project_key).ok()?;
    let raw = fs::read_to_string(path).ok()?;
    let cache: ProjectEmbeddingCache = serde_json::from_str(&raw).ok()?;
    (cache.version == CACHE_VERSION).then_some(cache)
}

fn save_project_cache(cache: &ProjectEmbeddingCache) -> Result<(), String> {
    let path = cache_path_for(&cache.project_key)?;
    let raw = serde_json::to_string(cache).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| e.to_string())
}

pub fn clear_project_cache(project_key: &str) -> Result<bool, String> {
    let path = cache_path_for(project_key)?;
    if path.exists() {
        fs::remove_file(path).map_err(|e| e.to_string())?;
        Ok(true)
    } else {
        Ok(false)
    }
}

pub fn clear_all_project_caches() -> Result<usize, String> {
    let dir = session::project_embeddings_dir();
    if !dir.exists() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        if let Ok(e) = entry {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) == Some("json") && fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

/// Builds or incrementally updates the project embedding cache, reusing vectors for unchanged chunks.
pub fn build_or_update_project_embeddings(
    project_key: &str,
    snapshot: &CodeGraphSnapshot,
    settings: &Settings,
) -> Result<ProjectEmbeddingStats, String> {
    let model = settings.project_embeddings.model.trim().to_owned();
    if model.is_empty() {
        return Err("Project embedding model is empty. Select a model in Preferences -> Project embeddings.".to_owned());
    }
    let url = settings.effective_project_embedding_url();
    let api_key = settings.effective_project_embedding_key();

    let existing = load_project_cache(project_key).filter(|c| c.model == model);
    let mut reuse_map: HashMap<u64, Vec<f32>> = HashMap::new();
    let existing_queries = if let Some(c) = existing {
        for ch in c.chunks {
            reuse_map.insert(ch.content_hash, ch.vector);
        }
        c.query_cache
    } else {
        Vec::new()
    };

    let raw_sources = snapshot.export_embedding_chunks();
    let mut pending_meta: Vec<(IndexedChunkSource, TextSlice, u64)> = Vec::new();
    let mut chunks: Vec<CachedChunk> = Vec::new();
    let mut reused = 0usize;

    for src in raw_sources {
        let slices = chunk_text_by_lines(&src.text, MAX_CHUNK_CHARS, CHUNK_OVERLAP_LINES);
        for slice in slices {
            let line_start = src.start_line + slice.start_line.saturating_sub(1);
            let line_end = src.start_line + slice.end_line.saturating_sub(1);
            let h = text_hash(&format!("{}:{}:{}", src.module, line_start, slice.text));
            if let Some(vec) = reuse_map.get(&h) {
                reused += 1;
                chunks.push(CachedChunk {
                    module: src.module.clone(),
                    file: src.path.display().to_string(),
                    symbol_id: src.symbol_id.clone(),
                    symbol_name: src.symbol_name.clone(),
                    kind: src.kind.clone(),
                    start_line: line_start,
                    end_line: line_end,
                    text: slice.text,
                    content_hash: h,
                    vector: vec.clone(),
                });
            } else {
                pending_meta.push((src.clone(), slice, h));
            }
        }
    }

    let embedded = pending_meta.len();
    if !pending_meta.is_empty() {
        let texts: Vec<String> = pending_meta.iter().map(|(_, s, _)| s.text.clone()).collect();
        let vectors = embed_texts(&url, &api_key, &model, &texts)?;
        for ((src, slice, h), vec) in pending_meta.into_iter().zip(vectors) {
            let line_start = src.start_line + slice.start_line.saturating_sub(1);
            let line_end = src.start_line + slice.end_line.saturating_sub(1);
            chunks.push(CachedChunk {
                module: src.module,
                file: src.path.display().to_string(),
                symbol_id: src.symbol_id,
                symbol_name: src.symbol_name,
                kind: src.kind,
                start_line: line_start,
                end_line: line_end,
                text: slice.text,
                content_hash: h,
                vector: vec,
            });
        }
    }

    let cache = ProjectEmbeddingCache {
        version: CACHE_VERSION,
        project_key: project_key.to_owned(),
        model: model.clone(),
        chunks,
        query_cache: existing_queries,
    };
    save_project_cache(&cache)?;
    Ok(ProjectEmbeddingStats {
        total_chunks: cache.chunks.len(),
        reused_chunks: reused,
        embedded_chunks: embedded,
        model,
    })
}

/// Searches the project using hybrid (exact + BM25 + semantic via RRF) or semantic-only scoring.
pub fn search_project_embeddings(
    project_key: &str,
    query: &str,
    settings: &Settings,
    max_results_override: Option<usize>,
) -> Result<Value, String> {
    if !settings.project_embeddings.enabled {
        return Err("Project embeddings are disabled in Preferences -> Project embeddings.".to_owned());
    }
    let mut cache = load_project_cache(project_key).ok_or_else(|| {
        "No project embedding index found for the current project. Build it in Preferences -> Project embeddings.".to_owned()
    })?;
    if cache.chunks.is_empty() {
        return Ok(json!({"query": query, "mode": "empty", "hits": []}));
    }

    let q_trimmed = query.trim();
    if q_trimmed.is_empty() {
        return Err("query must not be empty".to_owned());
    }
    let limit = max_results_override
        .unwrap_or(settings.project_embeddings.max_results)
        .clamp(1, 50);

    // Retrieve or compute query vector (cached up to 64 recent queries).
    let q_vec = if let Some(hit) = cache.query_cache.iter().find(|c| c.query == q_trimmed) {
        hit.vector.clone()
    } else {
        let url = settings.effective_project_embedding_url();
        let api_key = settings.effective_project_embedding_key();
        let vecs = embed_texts(&url, &api_key, &cache.model, &[q_trimmed.to_owned()])?;
        let vec = vecs
            .into_iter()
            .next()
            .ok_or_else(|| "Empty query embedding".to_owned())?;
        cache.query_cache.push(CachedQuery {
            query: q_trimmed.to_owned(),
            vector: vec.clone(),
        });
        if cache.query_cache.len() > MAX_CACHED_QUERIES {
            let excess = cache.query_cache.len() - MAX_CACHED_QUERIES;
            cache.query_cache.drain(0..excess);
        }
        let _ = save_project_cache(&cache);
        vec
    };

    let cosines: Vec<f32> = cache
        .chunks
        .iter()
        .map(|ch| cosine_similarity(&q_vec, &ch.vector))
        .collect();

    let hits: Vec<ProjectSearchHit> = if settings.project_embeddings.hybrid_search {
        // 1. Semantic ranking
        let mut sem_ranked: Vec<(usize, f32)> = cosines.iter().copied().enumerate().collect();
        sem_ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let sem_list: Vec<usize> = sem_ranked.iter().take(limit * 4).map(|(i, _)| *i).collect();

        // 2. BM25 lexical ranking
        let docs: Vec<&str> = cache.chunks.iter().map(|c| c.text.as_str()).collect();
        let bm25_list: Vec<usize> = bm25_rank(q_trimmed, &docs)
            .into_iter()
            .take(limit * 4)
            .map(|(i, _)| i)
            .collect();

        // 3. Exact literal substring hits
        let q_lower = q_trimmed.to_ascii_lowercase();
        let exact_list: Vec<usize> = cache
            .chunks
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                c.text.to_ascii_lowercase().contains(&q_lower)
                    || c.symbol_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().contains(&q_lower))
            })
            .map(|(i, _)| i)
            .collect();

        let fused = rrf_merge(&[exact_list, bm25_list, sem_list], 60.0);
        fused
            .into_iter()
            .take(limit)
            .map(|(idx, score)| build_hit(&cache.chunks[idx], score, cosines[idx]))
            .collect()
    } else {
        let min_cos = settings.project_embeddings.min_cosine.clamp(0.0, 1.0);
        let mut sem_ranked: Vec<(usize, f32)> = cosines
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, c)| *c >= min_cos)
            .collect();
        sem_ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        sem_ranked
            .into_iter()
            .take(limit)
            .map(|(idx, cos)| build_hit(&cache.chunks[idx], cos, cos))
            .collect()
    };

    let mut payload = json!({
        "query": q_trimmed,
        "mode": if settings.project_embeddings.hybrid_search { "hybrid_rrf" } else { "semantic_only" },
        "model": cache.model,
        "indexed_chunks": cache.chunks.len(),
        "hits": hits,
    });
    if settings.project_embeddings.show_debug {
        let top_cos = cosines.iter().copied().fold(0.0f32, f32::max);
        payload["debug"] = json!({
            "top_cosine": top_cos,
            "min_cosine_setting": settings.project_embeddings.min_cosine,
            "cached_queries": cache.query_cache.len(),
        });
    }
    Ok(payload)
}

fn build_hit(ch: &CachedChunk, score: f32, cosine: f32) -> ProjectSearchHit {
    ProjectSearchHit {
        module: ch.module.clone(),
        file: ch.file.clone(),
        symbol_id: ch.symbol_id.clone(),
        symbol_name: ch.symbol_name.clone(),
        kind: ch.kind.clone(),
        start_line: ch.start_line,
        end_line: ch.end_line,
        score,
        cosine,
        snippet: truncate_str(&ch.text, 700),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunker_respects_lines_and_utf8_boundaries() {
        let text = "line 1 café\nline 2 naïve\nline 3 🚀\nline 4 omega\n";
        let chunks = chunk_text_by_lines(text, 200, 1);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[0].end_line, 4);
    }

    #[test]
    fn cosine_bm25_and_rrf_rank_relevant_chunks_first() {
        assert!((cosine_similarity(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 1e-5);
        assert!(cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).abs() < 1e-5);

        let docs = [
            "fn parse_json_token() { /* parser */ }",
            "fn render_window_canvas() { /* ui */ }",
            "fn json_parser_helper() { /* json */ }",
        ];
        let bm = bm25_rank("json parser", &docs);
        assert!(!bm.is_empty());
        assert_ne!(bm[0].0, 1);

        let fused = rrf_merge(&[vec![2, 0], vec![0, 2, 1]], 60.0);
        assert_eq!(fused.len(), 3);
        assert!(fused[0].0 == 0 || fused[0].0 == 2);
    }
}
