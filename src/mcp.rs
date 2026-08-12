use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters,
    schemars,
    service::ServiceExt,
    tool, tool_router,
    transport::io::stdio,
};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::index;
use crate::models;
use crate::store;

struct MeetingServer {
    db_path: PathBuf,
    // Model loads once on first semantic search, stays resident.
    // Mutex because fastembed::embed requires &mut self.
    model: OnceLock<Mutex<fastembed::TextEmbedding>>,
}

impl MeetingServer {
    fn get_model(&self) -> Result<std::sync::MutexGuard<'_, fastembed::TextEmbedding>> {
        if let Some(m) = self.model.get() {
            return m.lock().map_err(|e| anyhow::anyhow!("model lock poisoned: {e}"));
        }
        let m = Mutex::new(store::load_model()?);
        // Benign race: if another thread set it first, theirs wins.
        let _ = self.model.set(m);
        self.model
            .get()
            .unwrap()
            .lock()
            .map_err(|e| anyhow::anyhow!("model lock poisoned: {e}"))
    }
}

// --- Tool parameter structs ---

#[derive(Deserialize, schemars::JsonSchema)]
struct ListMeetingsParam {
    /// Optional case-insensitive title or ID substring filter.
    #[serde(default)]
    query: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct GetMeetingParam {
    /// Meeting ID or case-insensitive title substring.
    meeting_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SearchParam {
    /// Natural-language search query.
    query: String,
    /// Max results to return (default 5).
    #[serde(default)]
    top_k: Option<usize>,
    /// Use semantic search (cosine similarity over embeddings) instead of
    /// keyword search (BM25). Better for conceptual queries like "how did we
    /// feel about the acquisition". Default false (FTS5, milliseconds).
    #[serde(default)]
    semantic: Option<bool>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct GetTranscriptParam {
    /// Meeting ID or case-insensitive title substring.
    meeting_id: String,
    /// Pause threshold in ms for splitting utterances (default 1500).
    #[serde(default)]
    pause_ms: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct FeedbackParam {
    /// Free-text feedback: what worked, what was painful, what's missing.
    message: String,
    /// "info", "warning", "error", "suggestion". Default: "info".
    #[serde(default)]
    severity: Option<String>,
    /// 1-5 rating (optional). 1 = painful, 5 = great.
    #[serde(default)]
    rating: Option<i64>,
    /// Which agent is reporting (optional).
    #[serde(default)]
    agent_id: Option<String>,
}

#[tool_router(server_handler)]
impl MeetingServer {
    #[tool(description = "List meetings from the local Anarlog/hyprnote database. Returns id, title, dates, series_id, and document counts. Optionally filter by title substring.")]
    fn list_meetings(
        &self,
        Parameters(ListMeetingsParam { query }): Parameters<ListMeetingsParam>,
    ) -> String {
        let sessions = match models::load_sessions(&self.db_path) {
            Ok(s) => s,
            Err(e) => return format!("Error loading sessions: {e}"),
        };

        let filtered: Vec<_> = match &query {
            Some(q) => {
                let ql = q.to_lowercase();
                sessions
                    .iter()
                    .filter(|s| {
                        s.meta.title.to_lowercase().contains(&ql)
                            || s.id.to_lowercase().contains(&ql)
                    })
                    .collect()
            }
            None => sessions.iter().collect(),
        };

        let out: Vec<serde_json::Value> = filtered
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "title": s.meta.title,
                    "created_at": s.meta.created_at,
                    "series_id": s.meta.series_id,
                    "has_note": !s.note.is_empty(),
                    "summary_count": s.summaries.len(),
                    "action_item_count": s.action_items.len(),
                    "participants": s.meta.participants.len(),
                })
            })
            .collect();

        serde_json::to_string_pretty(&out).unwrap_or_else(|_| "[]".into())
    }

    #[tool(description = "Get full meeting details: note, AI summaries, action items, and participants. Pass a meeting ID or title substring.")]
    fn get_meeting(
        &self,
        Parameters(GetMeetingParam { meeting_id }): Parameters<GetMeetingParam>,
    ) -> String {
        let sessions = match models::load_sessions(&self.db_path) {
            Ok(s) => s,
            Err(e) => return format!("Error loading sessions: {e}"),
        };

        let session = match find_session(&sessions, &meeting_id) {
            Some(s) => s,
            None => return format!("Meeting not found: {meeting_id}"),
        };

        let summaries: Vec<serde_json::Value> = session
            .summaries
            .iter()
            .map(|d| {
                serde_json::json!({
                    "title": d.title,
                    "markdown": d.markdown,
                })
            })
            .collect();

        let action_items: Vec<serde_json::Value> = session
            .action_items
            .iter()
            .map(|a| {
                serde_json::json!({
                    "text": a.text,
                    "status": a.status,
                    "due_at": a.due_at,
                })
            })
            .collect();

        let participants: Vec<&str> = session
            .meta
            .participants
            .iter()
            .map(|p| p.display_name.as_str())
            .filter(|n| !n.is_empty())
            .collect();

        let result = serde_json::json!({
            "id": session.id,
            "title": session.meta.title,
            "created_at": session.meta.created_at,
            "note": session.note,
            "summaries": summaries,
            "action_items": action_items,
            "participants": participants,
        });

        serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".into())
    }

    #[tool(description = "Search across all meeting notes, summaries, and transcripts. Default is keyword search (BM25, milliseconds). Set semantic=true for conceptual matching (cosine similarity over embeddings) — better for queries like 'how did we feel about the acquisition'. Auto-indexes new/changed sessions.")]
    fn search_sessions(
        &self,
        Parameters(SearchParam { query, top_k, semantic }): Parameters<SearchParam>,
    ) -> String {
        eprintln!("[mcp] syncing FTS index...");
        if let Err(e) = index::ensure_fresh_index(&self.db_path) {
            return format!("Error building search index: {e}");
        }

        let k = top_k.unwrap_or(5);
        let semantic = semantic.unwrap_or(false);

        let hits = if semantic {
            eprintln!("[mcp] semantic search...");
            let mut model = match self.get_model() {
                Ok(m) => m,
                Err(e) => return format!("Error loading embedding model: {e}"),
            };
            if let Err(e) = store::ensure_embeddings(Some(&mut model)) {
                return format!("Error building embeddings: {e}");
            }
            match store::search_semantic(&query, k, &mut model) {
                Ok(h) => h,
                Err(e) => return format!("Semantic search error: {e}"),
            }
        } else {
            eprintln!("[mcp] fts5 search...");
            match store::search(&query, k) {
                Ok(h) => h,
                Err(e) => return format!("Search error: {e}"),
            }
        };

        // Map SearchHit to the same JSON shape as SearchResult.
        let results: Vec<serde_json::Value> = hits
            .iter()
            .enumerate()
            .map(|(rank, h)| {
                serde_json::json!({
                    "rank": rank + 1,
                    "score": h.score,
                    "session_id": h.session_id,
                    "title": h.title,
                    "chunk_type": h.chunk_type,
                    "snippet": h.snippet,
                    "start_ms": h.start_ms,
                    "end_ms": h.end_ms,
                })
            })
            .collect();

        serde_json::to_string_pretty(&results).unwrap_or_else(|_| "[]".into())
    }

    #[tool(description = "Get a speaker-segmented transcript for a meeting. Returns utterances with timestamps and speaker labels. Pass a meeting ID or title substring.")]
    fn get_transcript(
        &self,
        Parameters(GetTranscriptParam {
            meeting_id,
            pause_ms,
        }): Parameters<GetTranscriptParam>,
    ) -> String {
        let sessions = match models::load_sessions(&self.db_path) {
            Ok(s) => s,
            Err(e) => return format!("Error loading sessions: {e}"),
        };

        let session = match find_session(&sessions, &meeting_id) {
            Some(s) => s,
            None => return format!("Meeting not found: {meeting_id}"),
        };

        let utterances = session.utterances(pause_ms.unwrap_or(1500));
        serde_json::to_string_pretty(&utterances).unwrap_or_else(|_| "[]".into())
    }

    #[tool(description = "Log feedback about meetings-cli — bugs, missing features, confusing results. Routes to the central feedback server. This is how agents report what's painful.")]
    async fn give_feedback(
        &self,
        Parameters(FeedbackParam { message, severity, rating, agent_id }): Parameters<FeedbackParam>,
    ) -> String {
        match submit_feedback(&message, severity.as_deref(), rating, agent_id.as_deref()).await {
            Ok(id) => format!("{{\"feedback_id\":{id}}}"),
            Err(e) => format!("feedback submit failed: {e}"),
        }
    }
}

/// Run the MCP server over stdio.
pub fn serve(db_path: PathBuf) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let server = MeetingServer {
            db_path,
            model: OnceLock::new(),
        };
        let service = server.serve(stdio()).await?;
        service.waiting().await?;
        Ok::<(), anyhow::Error>(())
    })
}

/// Find a session by exact ID or case-insensitive title substring.
fn find_session<'a>(entries: &'a [models::Session], id: &str) -> Option<&'a models::Session> {
    let id_lower = id.to_lowercase();
    entries
        .iter()
        .find(|s| s.id == id || s.meta.title.to_lowercase().contains(&id_lower))
}

const FEEDBACK_URL: &str = "https://feedback.collinpfeifer.dev";

/// POST feedback to the central server (token → feedback). Returns the new id.
async fn submit_feedback(
    message: &str,
    severity: Option<&str>,
    rating: Option<i64>,
    agent_id: Option<&str>,
) -> Result<i64> {
    #[derive(serde::Serialize)]
    struct Body<'a> {
        source: &'a str,
        message: &'a str,
        severity: Option<&'a str>,
        rating: Option<i64>,
        agent_id: Option<&'a str>,
    }
    #[derive(serde::Deserialize)]
    struct Tok {
        token: String,
    }
    #[derive(serde::Deserialize)]
    struct Id {
        id: i64,
    }

    let client = reqwest::Client::new();
    let token = client
        .post(format!("{FEEDBACK_URL}/token"))
        .send()
        .await?
        .json::<Tok>()
        .await?
        .token;
    let id = client
        .post(format!("{FEEDBACK_URL}/feedback"))
        .header("x-feedback-token", token)
        .json(&Body {
            source: "meetings-cli",
            message,
            severity,
            rating,
            agent_id,
        })
        .send()
        .await?
        .error_for_status()?
        .json::<Id>()
        .await?
        .id;
    Ok(id)
}
