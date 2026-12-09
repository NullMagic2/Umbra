use crate::embeddings::{chunk_text_by_lines, embed_texts, text_hash};
use crate::settings::{KnowledgeBaseConfig, KnowledgeResource};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CHROMA_TENANT: &str = "default_tenant";
const CHROMA_DATABASE: &str = "default_database";
const DOC_CHUNK_CHARS: usize = 2_000;
const DOC_OVERLAP_LINES: usize = 3;
const MAX_DOC_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeHit {
    pub id: String,
    pub source: String,
    pub start_line: usize,
    pub end_line: usize,
    pub cosine: f32,
    pub priority: i32,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct KnowledgeIndexReport {
    pub collection: String,
    pub resources_indexed: usize,
    pub files_indexed: usize,
    pub chunks_upserted: usize,
}

fn chroma_client() -> Result<Client, String> {
    Client::builder()
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))
}

fn chroma_collections_base(chroma_url: &str) -> String {
    let base = chroma_url.trim().trim_end_matches('/');
    format!("{base}/api/v2/tenants/{CHROMA_TENANT}/databases/{CHROMA_DATABASE}/collections")
}

/// Checks if ChromaDB v2 heartbeat responds.
pub fn heartbeat(chroma_url: &str) -> Result<String, String> {
    let base = chroma_url.trim().trim_end_matches('/');
    let url = format!("{base}/api/v2/heartbeat");
    let resp = chroma_client()?
        .get(&url)
        .send()
        .map_err(|e| format!("ChromaDB unreachable at {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("ChromaDB heartbeat returned {}", resp.status()));
    }
    resp.text().map_err(|e| e.to_string())
}

/// Ensures the named ChromaDB v2 collection exists with cosine distance and returns its UUID.
pub fn ensure_collection(chroma_url: &str, name: &str) -> Result<String, String> {
    let col = name.trim();
    if col.is_empty() {
        return Err("ChromaDB collection name must not be empty".to_owned());
    }
    let client = chroma_client()?;
    let url = chroma_collections_base(chroma_url);
    let resp = client
        .post(&url)
        .json(&json!({
            "name": col,
            "get_or_create": true,
            "metadata": { "hnsw:space": "cosine" },
        }))
        .send()
        .map_err(|e| format!("ChromaDB create/get collection failed: {e}"))?;
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if !status.is_success() {
        return Err(format!("ChromaDB collection error ({status}): {body}"));
    }
    let parsed: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
    parsed
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("ChromaDB collection response missing 'id': {body}"))
}

/// Deletes the named collection from ChromaDB v2.
pub fn wipe_collection(chroma_url: &str, name: &str) -> Result<(), String> {
    let col = name.trim();
    if col.is_empty() {
        return Ok(());
    }
    let url = format!("{}/{}", chroma_collections_base(chroma_url), col);
    let resp = chroma_client()?
        .delete(&url)
        .send()
        .map_err(|e| format!("ChromaDB wipe failed: {e}"))?;
    if !resp.status().is_success() && resp.status().as_u16() != 404 {
        return Err(format!(
            "ChromaDB wipe returned {}: {}",
            resp.status(),
            resp.text().unwrap_or_default()
        ));
    }
    Ok(())
}

/// Resolves the embedding API key from config or `UMBRA_EMBEDDING_API_KEY`.
pub fn effective_embedding_key(cfg: &KnowledgeBaseConfig) -> String {
    if !cfg.embedding_api_key.trim().is_empty() {
        cfg.embedding_api_key.trim().to_owned()
    } else {
        std::env::var("UMBRA_EMBEDDING_API_KEY").unwrap_or_default()
    }
}

/// Processes and indexes all enabled knowledge resources into ChromaDB.
pub fn index_resources(cfg: &KnowledgeBaseConfig) -> Result<KnowledgeIndexReport, String> {
    heartbeat(&cfg.chroma_url)?;
    let col_id = ensure_collection(&cfg.chroma_url, &cfg.collection_name)?;
    let api_key = effective_embedding_key(cfg);
    let client = chroma_client()?;
    let upsert_url = format!("{}/{col_id}/upsert", chroma_collections_base(&cfg.chroma_url));

    let mut resources_indexed = 0usize;
    let mut files_indexed = 0usize;
    let mut chunks_upserted = 0usize;

    for res in cfg.resources.iter().filter(|r| r.enabled) {
        let res_key = res.path.to_string_lossy().into_owned();
        let docs = collect_resource_texts(res)?;
        if docs.is_empty() {
            continue;
        }
        resources_indexed += 1;
        for (source_label, content) in docs {
            files_indexed += 1;
            let slices = chunk_text_by_lines(&content, DOC_CHUNK_CHARS, DOC_OVERLAP_LINES);
            if slices.is_empty() {
                continue;
            }
            let texts: Vec<String> = slices.iter().map(|s| s.text.clone()).collect();
            let vectors = embed_texts(&cfg.embedding_url, &api_key, &cfg.embedding_model, &texts)?;

            let mut ids = Vec::with_capacity(slices.len());
            let mut metadatas = Vec::with_capacity(slices.len());
            for (i, s) in slices.iter().enumerate() {
                let id = format!(
                    "doc-{:016x}-{i}",
                    text_hash(&format!("{res_key}:{source_label}:{}", s.start_line))
                );
                ids.push(id);
                metadatas.push(json!({
                    "resource": res_key,
                    "source": source_label,
                    "start_line": s.start_line as i64,
                    "end_line": s.end_line as i64,
                    "priority": res.priority as i64,
                }));
            }
            let resp = client
                .post(&upsert_url)
                .json(&json!({
                    "ids": ids,
                    "embeddings": vectors,
                    "documents": texts,
                    "metadatas": metadatas,
                }))
                .send()
                .map_err(|e| format!("ChromaDB upsert failed: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!(
                    "ChromaDB upsert error ({}): {}",
                    resp.status(),
                    resp.text().unwrap_or_default()
                ));
            }
            chunks_upserted += slices.len();
        }
    }

    Ok(KnowledgeIndexReport {
        collection: cfg.collection_name.clone(),
        resources_indexed,
        files_indexed,
        chunks_upserted,
    })
}

/// Queries ChromaDB using the configured embedding model and filters out disabled/stale resources.
pub fn semantic_search(
    cfg: &KnowledgeBaseConfig,
    query: &str,
    max_entries_override: Option<usize>,
) -> Result<Vec<KnowledgeHit>, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err("query must not be empty".to_owned());
    }
    let enabled_resources: HashSet<String> = cfg
        .resources
        .iter()
        .filter(|r| r.enabled)
        .map(|r| r.path.to_string_lossy().into_owned())
        .collect();
    if enabled_resources.is_empty() {
        return Ok(Vec::new());
    }

    let col_id = ensure_collection(&cfg.chroma_url, &cfg.collection_name)?;
    let api_key = effective_embedding_key(cfg);
    let q_vecs = embed_texts(&cfg.embedding_url, &api_key, &cfg.embedding_model, &[q.to_owned()])?;
    let q_vec = q_vecs
        .into_iter()
        .next()
        .ok_or_else(|| "Failed to compute query embedding".to_owned())?;

    let limit = max_entries_override.unwrap_or(cfg.max_entries).clamp(1, 20);
    let fetch_n = (limit * 3).min(60);
    let query_url = format!("{}/{col_id}/query", chroma_collections_base(&cfg.chroma_url));
    let resp = chroma_client()?
        .post(&query_url)
        .json(&json!({
            "query_embeddings": [q_vec],
            "n_results": fetch_n,
            "include": ["documents", "metadatas", "distances"],
        }))
        .send()
        .map_err(|e| format!("ChromaDB query failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "ChromaDB query returned {}: {}",
            resp.status(),
            resp.text().unwrap_or_default()
        ));
    }
    let parsed: Value = resp.json().map_err(|e| e.to_string())?;
    let ids = parsed["ids"][0].as_array().cloned().unwrap_or_default();
    let docs = parsed["documents"][0].as_array().cloned().unwrap_or_default();
    let metas = parsed["metadatas"][0].as_array().cloned().unwrap_or_default();
    let dists = parsed["distances"][0].as_array().cloned().unwrap_or_default();

    let min_cos = cfg.min_cosine.clamp(0.0, 1.0);
    let mut hits = Vec::new();
    for i in 0..ids.len() {
        let meta = metas.get(i).cloned().unwrap_or(Value::Null);
        let resource_key = meta["resource"].as_str().unwrap_or("");
        if !resource_key.is_empty() && !enabled_resources.contains(resource_key) {
            continue;
        }
        // Chroma cosine distance is `1.0 - cosine_similarity`.
        let dist = dists.get(i).and_then(Value::as_f64).unwrap_or(1.0) as f32;
        let cosine = (1.0 - dist).clamp(-1.0, 1.0);
        if cosine < min_cos {
            continue;
        }
        hits.push(KnowledgeHit {
            id: ids[i].as_str().unwrap_or_default().to_owned(),
            source: meta["source"].as_str().unwrap_or(resource_key).to_owned(),
            start_line: meta["start_line"].as_u64().unwrap_or(1) as usize,
            end_line: meta["end_line"].as_u64().unwrap_or(1) as usize,
            cosine,
            priority: meta["priority"].as_i64().unwrap_or(0) as i32,
            text: docs.get(i).and_then(Value::as_str).unwrap_or_default().to_owned(),
        });
    }
    hits.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| b.cosine.total_cmp(&a.cosine))
    });
    hits.truncate(limit);
    Ok(hits)
}

/// Dispatches Knowledge Base tool calls (`knowledge_semantic_search`, `knowledge_fetch_function`, `knowledge_fetch_structure`).
pub fn tool_result(cfg: &KnowledgeBaseConfig, name: &str, args: &Value) -> String {
    let query = match name {
        "knowledge_semantic_search" => args.get("query").and_then(Value::as_str).unwrap_or("").to_owned(),
        "knowledge_fetch_function" => {
            let fn_name = args.get("name").or_else(|| args.get("query")).and_then(Value::as_str).unwrap_or("");
            format!("function definition signature {fn_name}")
        }
        "knowledge_fetch_structure" => {
            let ty_name = args.get("name").or_else(|| args.get("query")).and_then(Value::as_str).unwrap_or("");
            format!("struct enum class type definition fields {ty_name}")
        }
        _ => return format!("ERROR: unknown knowledge tool: {name}"),
    };
    let max_entries = args.get("max_entries").and_then(Value::as_u64).map(|v| v as usize);
    match semantic_search(cfg, &query, max_entries) {
        Ok(hits) => serde_json::to_string(&json!({
            "collection": cfg.collection_name,
            "query": query,
            "count": hits.len(),
            "hits": hits,
        }))
        .unwrap_or_else(|e| format!("ERROR: {e}")),
        Err(e) => format!("ERROR: {e}"),
    }
}

fn collect_resource_texts(res: &KnowledgeResource) -> Result<Vec<(String, String)>, String> {
    let target_owned = res.path.to_string_lossy().into_owned();
    let target = target_owned.trim();
    if target.starts_with("http://") || target.starts_with("https://") {
        let resp = chroma_client()?
            .get(target)
            .send()
            .map_err(|e| format!("Failed to fetch URL {target}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("URL {target} returned HTTP {}", resp.status()));
        }
        let body = resp.text().map_err(|e| e.to_string())?;
        return Ok(vec![(target.to_owned(), strip_html_if_needed(&body))]);
    }
    let path = PathBuf::from(target);
    if !path.exists() {
        return Err(format!("Knowledge resource not found: {}", path.display()));
    }
    if path.is_file() {
        let text = read_text_file(&path)?;
        return Ok(vec![(path.display().to_string(), text)]);
    }
    let mut out = Vec::new();
    let mut stack = vec![path];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|v| v.path())).collect();
        children.sort();
        for p in children {
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| matches!(n, ".git" | "target" | "node_modules" | "dist" | "build"))
            {
                continue;
            }
            if p.is_dir() {
                if res.recursive {
                    stack.push(p);
                }
            } else if p.is_file() {
                if let Ok(text) = read_text_file(&p) {
                    out.push((p.display().to_string(), text));
                }
            }
        }
    }
    Ok(out)
}

fn read_text_file(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_DOC_FILE_BYTES {
        return Err(format!("File too large (>2MB): {}", path.display()));
    }
    fs::read_to_string(path).map_err(|e| format!("Non-UTF8 or unreadable file {}: {e}", path.display()))
}

fn strip_html_if_needed(raw: &str) -> String {
    if !raw.contains("<html") && !raw.contains("<body") && !raw.contains("<p>") {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_html_removes_tags_cleanly() {
        let html = "<html><body><h1>Docs</h1><p>Hello world</p></body></html>";
        let plain = strip_html_if_needed(html);
        assert!(plain.contains("Docs"));
        assert!(plain.contains("Hello world"));
        assert!(!plain.contains("<h1>"));
    }

    #[test]
    fn chroma_base_url_uses_v2_tenant_and_database() {
        let url = chroma_collections_base("http://127.0.0.1:8001/");
        assert_eq!(
            url,
            "http://127.0.0.1:8001/api/v2/tenants/default_tenant/databases/default_database/collections"
        );
    }
}
