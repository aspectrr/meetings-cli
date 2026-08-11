use crate::models::{ChunkType, Session};
use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub const STORE_DIR: &str = ".meetings-cli";

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub session_id: String,
    pub title: String,
    pub chunk_type: String,
    pub text: String,
    pub snippet: String,
    pub score: f64,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct IndexStats {
    pub new_sessions: usize,
    pub updated_sessions: usize,
    pub removed_sessions: usize,
    pub chunks_indexed: usize,
}

fn index_db_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("No home directory"))?;
    Ok(home.join(STORE_DIR).join("index.db"))
}

fn open_index_db() -> Result<Connection> {
    let path = index_db_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS chunks USING fts5(
            session_id UNINDEXED,
            title,
            chunk_type UNINDEXED,
            text,
            start_ms UNINDEXED,
            end_ms UNINDEXED,
            tokenize = 'porter unicode61'
        );
        CREATE TABLE IF NOT EXISTS indexed_sessions (
            session_id TEXT PRIMARY KEY,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS embeddings (
            chunk_rowid INTEGER PRIMARY KEY,
            data BLOB NOT NULL
        );",
    )?;
    Ok(conn)
}

fn chunk_type_str(ct: &ChunkType) -> &'static str {
    match ct {
        ChunkType::Note => "note",
        ChunkType::Summary => "summary",
        ChunkType::TranscriptSegment => "transcript",
    }
}

// ── Embedding helpers ──────────────────────────────────────────────

pub fn load_model() -> Result<fastembed::TextEmbedding> {
    // Cap ORT threads to 2. Default (all 8 cores) causes thread contention
    // on Apple Silicon's 4P+4E layout, making bge-small 20x slower.
    // 2 threads: ~1.3s/256 texts vs ~24s with 8 threads.
    unsafe {
        std::env::set_var("OMP_NUM_THREADS", "2");
        std::env::set_var("ORT_NUM_THREADS", "2");
    }
    Ok(fastembed::TextEmbedding::try_new(
        fastembed::InitOptions::new(fastembed::EmbeddingModel::BGESmallENV15)
            .with_show_download_progress(false),
    )?)
}

/// Serialize f32 slice as little-endian bytes — no bincode needed.
fn emb_to_blob(emb: &[f32]) -> Vec<u8> {
    emb.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn blob_to_emb(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn cosine_sim(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

/// Word-truncated snippet for semantic results (FTS5 highlighting not available).
fn make_snippet(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() <= 30 {
        text.to_string()
    } else {
        format!("{}...", words[..30].join(" "))
    }
}

// ── FTS5 indexing (incremental) ────────────────────────────────────

/// Incrementally index sessions into FTS5. Only new/changed sessions are
/// re-indexed — no full rebuild.
pub fn ensure_index(sessions: &[Session], segment_ms: i64) -> Result<IndexStats> {
    let mut conn = open_index_db()?;
    let tx = conn.transaction()?;

    let mut indexed: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT session_id, updated_at FROM indexed_sessions")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, updated) = row?;
            indexed.insert(id, updated);
        }
    }

    let live_ids: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let mut stats = IndexStats::default();

    for session in sessions {
        let already = indexed.get(&session.id);
        let needs_update = already != Some(&session.meta.updated_at);
        if !needs_update {
            continue;
        }

        tx.execute("DELETE FROM chunks WHERE session_id = ?", params![session.id])?;

        let chunks = session.chunks(segment_ms);
        for chunk in &chunks {
            tx.execute(
                "INSERT INTO chunks (session_id, title, chunk_type, text, start_ms, end_ms)
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    chunk.session_id,
                    chunk.title,
                    chunk_type_str(&chunk.chunk_type),
                    chunk.text,
                    chunk.start_ms,
                    chunk.end_ms,
                ],
            )?;
        }
        stats.chunks_indexed += chunks.len();

        tx.execute(
            "INSERT OR REPLACE INTO indexed_sessions (session_id, updated_at) VALUES (?, ?)",
            params![session.id, session.meta.updated_at],
        )?;

        if already.is_some() {
            stats.updated_sessions += 1;
        } else {
            stats.new_sessions += 1;
        }
    }

    // Remove sessions deleted from app.db.
    for old_id in indexed.keys() {
        if !live_ids.contains(old_id.as_str()) {
            tx.execute("DELETE FROM chunks WHERE session_id = ?", params![old_id])?;
            tx.execute(
                "DELETE FROM indexed_sessions WHERE session_id = ?",
                params![old_id],
            )?;
            stats.removed_sessions += 1;
        }
    }

    tx.commit()?;
    Ok(stats)
}

/// Embed any chunks that don't have embeddings yet. Incremental — only
/// new/changed chunks are embedded. Pass a cached model (MCP) or None (CLI).
pub fn ensure_embeddings(model: Option<&mut fastembed::TextEmbedding>) -> Result<usize> {
    let mut conn = open_index_db()?;

    // Clean up orphaned embeddings (from deleted/updated FTS5 rows).
    conn.execute(
        "DELETE FROM embeddings WHERE chunk_rowid NOT IN (SELECT rowid FROM chunks)",
        [],
    )?;

    // Find chunks without embeddings.
    let pending: Vec<(i64, String)> = {
        let mut stmt = conn.prepare(
            "SELECT c.rowid, c.text FROM chunks c
             LEFT JOIN embeddings e ON c.rowid = e.chunk_rowid
             WHERE e.chunk_rowid IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    if pending.is_empty() {
        return Ok(0);
    }

    // bge-small uses max 512 tokens (~2000 chars). Truncate to prevent
    // batch-padding a 100K-char chunk that pads the entire batch.
    const MAX_EMBED_CHARS: usize = 2000;
    let texts: Vec<String> = pending
        .iter()
        .map(|(_, t)| {
            if t.len() > MAX_EMBED_CHARS {
                t.chars().take(MAX_EMBED_CHARS).collect()
            } else {
                t.clone()
            }
        })
        .collect();
    let rowids: Vec<i64> = pending.iter().map(|(r, _)| *r).collect();

    // Sort by text length to minimize padding waste within batches.
    // Without this, a 50-char chunk gets padded to 2000 chars when batched
    // with a long transcript segment, wasting 40x compute.
    let mut indexed: Vec<(usize, String)> = texts.into_iter().enumerate().collect();
    indexed.sort_by_key(|(_, t)| t.len());
    let order: Vec<usize> = indexed.iter().map(|(i, _)| *i).collect();
    let sorted_texts: Vec<String> = indexed.into_iter().map(|(_, t)| t).collect();

    let mut owned_model;
    let model: &mut fastembed::TextEmbedding = match model {
        Some(m) => m,
        None => {
            owned_model = load_model()?;
            &mut owned_model
        }
    };

    // batch_size=32: default 256 causes memory thrash from attention
    // matrices on ~1000-char texts. 32 is 3x faster and won't lock up.
    let embeddings = model.embed(sorted_texts, Some(32))?;

    // Re-order embeddings back to original rowid order.
    let mut emb_by_idx = vec![Vec::new(); rowids.len()];
    for (batch_idx, emb) in embeddings.into_iter().enumerate() {
        emb_by_idx[order[batch_idx]] = emb;
    }

    let tx = conn.transaction()?;
    for (rowid, emb) in rowids.iter().zip(emb_by_idx.iter()) {
        tx.execute(
            "INSERT OR REPLACE INTO embeddings (chunk_rowid, data) VALUES (?, ?)",
            params![rowid, emb_to_blob(emb)],
        )?;
    }
    tx.commit()?;

    Ok(rowids.len())
}

// ── FTS5 search (BM25) ─────────────────────────────────────────────

/// FTS5 full-text search with BM25 ranking.
pub fn search(query: &str, top_k: usize) -> Result<Vec<SearchHit>> {
    let conn = open_index_db()?;
    let fts_query = build_fts_query(query);

    let mut stmt = conn.prepare(
        "SELECT session_id, title, chunk_type, text, start_ms, end_ms,
                -bm25(chunks) AS score,
                snippet(chunks, 3, '>>>', '<<<', ' ... ', 24) AS snippet
         FROM chunks
         WHERE chunks MATCH ?
         ORDER BY score DESC
         LIMIT ?",
    )?;

    let hits = stmt.query_map(params![fts_query, top_k as i64], |row| {
        Ok(SearchHit {
            session_id: row.get(0)?,
            title: row.get(1)?,
            chunk_type: row.get(2)?,
            text: row.get(3)?,
            start_ms: row.get(4)?,
            end_ms: row.get(5)?,
            score: row.get(6)?,
            snippet: row.get(7)?,
        })
    })?;

    hits.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

// ── Semantic search (cosine similarity) ────────────────────────────

/// Semantic search using cached model. Requires embeddings to be built.
pub fn search_semantic(
    query: &str,
    top_k: usize,
    model: &mut fastembed::TextEmbedding,
) -> Result<Vec<SearchHit>> {
    let query_emb = &model.embed(vec![query.to_string()], None)?[0];

    let conn = open_index_db()?;

    // Load all embeddings + chunk metadata, score in Rust.
    let mut stmt = conn.prepare(
        "SELECT c.rowid, c.session_id, c.title, c.chunk_type, c.text,
                c.start_ms, c.end_ms, e.data
         FROM chunks c
         JOIN embeddings e ON c.rowid = e.chunk_rowid",
    )?;

    let mut scored: Vec<(f32, SearchHit)> = stmt
        .query_map([], |row| {
            let data: Vec<u8> = row.get(7)?;
            Ok((
                data,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
            ))
        })?
        .filter_map(|r| {
            let (data, session_id, title, chunk_type, text, start_ms, end_ms) = r.ok()?;
            let emb = blob_to_emb(&data);
            let score = cosine_sim(query_emb, &emb);
            let snippet = make_snippet(&text);
            Some((
                score,
                SearchHit {
                    session_id,
                    title,
                    chunk_type,
                    text,
                    snippet,
                    score: 0.0, // set below
                    start_ms,
                    end_ms,
                },
            ))
        })
        .collect();

    // Sort by cosine similarity descending.
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(top_k);

    let hits = scored
        .into_iter()
        .map(|(score, mut hit)| {
            hit.score = score as f64;
            hit
        })
        .collect();

    Ok(hits)
}

/// Convert a natural-language query into an FTS5 OR query.
/// Each word is double-quoted to prevent FTS5 syntax injection.
fn build_fts_query(query: &str) -> String {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\''))
        .filter(|w| w.len() >= 2)
        .map(|w| format!("\"{}\"", w))
        .collect();

    if terms.is_empty() {
        format!("\"{}\"", query.trim())
    } else {
        terms.join(" OR ")
    }
}

#[cfg(test)]
mod tests {
    use super::build_fts_query;

    #[test]
    fn builds_or_query() {
        assert_eq!(
            build_fts_query("action items for hiring"),
            "\"action\" OR \"items\" OR \"for\" OR \"hiring\""
        );
    }

    #[test]
    fn skips_single_chars_and_punctuation() {
        assert_eq!(build_fts_query("a b? the meeting"), "\"the\" OR \"meeting\"");
    }

    #[test]
    fn empty_query_fallback() {
        assert_eq!(build_fts_query(""), "\"\"");
    }
}
