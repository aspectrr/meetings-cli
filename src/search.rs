use crate::store;
use anyhow::Result;

#[derive(serde::Serialize)]
pub struct SearchResult {
    pub rank: usize,
    pub score: f64,
    pub session_id: String,
    pub title: String,
    pub chunk_type: String,
    pub text: String,
    pub snippet: String,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

/// FTS5 full-text search (BM25 ranking). Default fast path.
pub fn perform_search(query: &str, top_k: usize) -> Result<Vec<SearchResult>> {
    let hits = store::search(query, top_k)?;
    Ok(hits_to_results(hits))
}

/// Semantic search (cosine similarity over embeddings). Conceptual matching
/// that FTS5 misses — "how did we feel about the acquisition" finds relevant
/// passages even without exact keyword overlap.
pub fn perform_search_semantic(query: &str, top_k: usize) -> Result<Vec<SearchResult>> {
    store::ensure_embeddings(None)?;
    let mut model = store::load_model()?;
    let hits = store::search_semantic(query, top_k, &mut model)?;
    Ok(hits_to_results(hits))
}

fn hits_to_results(hits: Vec<store::SearchHit>) -> Vec<SearchResult> {
    hits.iter()
        .enumerate()
        .map(|(rank, h)| SearchResult {
            rank: rank + 1,
            score: h.score,
            session_id: h.session_id.clone(),
            title: h.title.clone(),
            chunk_type: h.chunk_type.clone(),
            text: h.text.clone(),
            snippet: h.snippet.clone(),
            start_ms: h.start_ms,
            end_ms: h.end_ms,
        })
        .collect()
}

/// CLI wrapper — prints results.
pub fn run_search(query: &str, top_k: usize, json_output: bool, semantic: bool) -> Result<()> {
    let results = if semantic {
        perform_search_semantic(query, top_k)?
    } else {
        perform_search(query, top_k)?
    };

    if json_output {
        println!("{}", serde_json::to_string_pretty(&results)?);
    } else {
        let mode = if semantic { "semantic" } else { "fts5" };
        for r in &results {
            println!(
                "--- #{} (score: {:.4}) [{}] [{}] {} ---",
                r.rank, r.score, mode, r.chunk_type, r.title
            );
            println!("{}", r.snippet);
            println!();
        }
    }

    Ok(())
}
