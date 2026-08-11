use crate::models::load_sessions;
use crate::store::{self, IndexStats};
use anyhow::Result;

/// Incrementally update the FTS index. Fast — only new/changed sessions
/// are re-indexed. Used by MCP server (FTS5-only path).
pub fn ensure_fresh_index(db_path: &std::path::Path) -> Result<IndexStats> {
    let sessions = load_sessions(db_path)?;
    store::ensure_index(&sessions, 60000)
}

/// CLI wrapper — prints progress, syncs FTS index + embeddings.
pub fn run_index(db_path: &std::path::Path, segment_ms: i64) -> Result<()> {
    println!("Loading sessions from {}...", db_path.display());
    let sessions = load_sessions(db_path)?;
    println!("  {} sessions", sessions.len());

    println!("Syncing FTS index (segment: {segment_ms}ms)...");
    let stats = store::ensure_index(&sessions, segment_ms)?;

    if stats.new_sessions > 0 {
        println!("  New:     {} sessions", stats.new_sessions);
    }
    if stats.updated_sessions > 0 {
        println!("  Updated: {} sessions", stats.updated_sessions);
    }
    if stats.removed_sessions > 0 {
        println!("  Removed: {} sessions", stats.removed_sessions);
    }
    if stats.chunks_indexed > 0 {
        println!("  Chunks:  {} inserted", stats.chunks_indexed);
    }

    if stats.new_sessions + stats.updated_sessions == 0 {
        println!("FTS index is up to date.");
    }

    // Embed any new/changed chunks (incremental — skips if nothing pending).
    let embedded = store::ensure_embeddings(None)?;
    if embedded > 0 {
        println!("Embedded {} new chunks.", embedded);
    }

    println!("Done.");
    Ok(())
}
