# meetings-cli

Rust CLI + MCP server for querying [Anarlog](https://docs.anarlog.so) / [hyprnote](https://hyprnote.com) meeting sessions with full-text search.

Reads sessions from the Anarlog SQLite database at `~/Library/Application Support/hyprnote/app.db` (opened read-only). Notes, summaries, and transcripts are stored as ProseMirror JSON or markdown and converted to text on load.

## Install

**From GitHub (recommended):**
```bash
cargo install --git https://github.com/aspectrr/meetings-cli
```

**From source:**
```bash
git clone https://github.com/aspectrr/meetings-cli && cd meetings-cli
cargo install --path .
```

Both put `meetings` on your PATH via `~/.cargo/bin`. Requires the [Rust toolchain](https://rustup.rs).

## Usage

All commands support `--db-path /custom/path/to/app.db` to point at a non-default database.

### Check database health
```bash
meetings doctor
```
Verifies DB path, read access, and session count. Exits 1 if not ready.

### List sessions
```bash
meetings list
meetings list --query "Senior Helpers"
meetings list --json
```

### Show session details (note + summaries + action items)
```bash
meetings show "Senior Helpers"
meetings show <session-id>
```

### List meetings in a recurring series
```bash
meetings history "Weekly Sync"
meetings history <session-id> --json
```

### List speaker utterances
```bash
meetings speakers "Senior Helpers" --json
meetings speakers "Senior Helpers" --pause-ms 2000
```

### Index sessions (incremental FTS5)
```bash
meetings index
meetings index --segment-ms 30000
```

First run builds the FTS5 index at `~/.meetings-cli/index.db` (~1s). Subsequent runs only add/update changed sessions. No model download needed.

### Full-text search
```bash
meetings search "action items and hiring process"
meetings search "marketing plan Josie" --json --top-k 10
```

Uses SQLite FTS5 with BM25 ranking and Porter stemming. Results include a `snippet` field with `>>>`/`<<<` markers around matched terms.

## MCP Server

Run `meetings mcp` to start a read-only MCP server over stdio. Exposes 4 tools:

| Tool | Description |
| --- | --- |
| `list_meetings` | List/filter meetings with metadata and document counts |
| `get_meeting` | Full details: note, AI summaries, action items, participants |
| `search_sessions` | Full-text or semantic search across notes, summaries, and transcripts. Auto-indexes new/changed sessions. Set `semantic=true` for conceptual matching. |
| `get_transcript` | Speaker-segmented transcript with timestamps |

### Configure an MCP client

Add to your client config (Claude Desktop, Cursor, etc.):

```json
{
  "mcpServers": {
    "meetings": {
      "command": "meetings",
      "args": ["mcp"]
    }
  }
}
```

With a custom database path:

```json
{
  "mcpServers": {
    "meetings": {
      "command": "meetings",
      "args": ["--db-path", "/path/to/app.db", "mcp"]
    }
  }
}
```

### How it differs from the official `anarlog mcp`

The official Anarlog CLI ships its own MCP server (`anarlog mcp`). This one adds:

- **Full-text + semantic search** — `search_sessions` defaults to BM25 keyword search (milliseconds). Set `semantic=true` for cosine similarity over embeddings — better for conceptual queries like "how did we feel about the acquisition"
- **Speaker diarization** — `get_transcript` returns grouped utterances with speaker labels, not a flat word stream
- **Auto-indexing** — `search_sessions` syncs the index automatically when sessions change

## Agent integration

All commands support `--json` for machine-readable output. Recommended workflow:

1. `meetings list --json` → find relevant session IDs
2. `meetings show <id>` → read note, AI summaries, and action items
3. `meetings search "<query>" --json` → full-text search across all sessions (auto-syncs index)
4. `meetings speakers <id> --json` → get speaker-separated transcript

## How it works

- Reads session metadata, transcripts, notes, summaries, action items, and participants directly from Anarlog's `app.db` SQLite database (read-only, `immutable=1`).
- Notes and summaries are stored in `session_documents` as ProseMirror JSON or markdown, converted to text on load.
- **SQLite FTS5** with BM25 ranking handles default keyword search — milliseconds, no model needed.
- **bge-small-en-v1.5** embeddings (via fastembed/ONNX Runtime) power optional `--semantic` search. Model cached in MCP server memory. ORT threads capped at 2 to prevent CPU lockup on Apple Silicon.
- Text is chunked into 60s transcript segments + whole notes + whole summaries.
- Both FTS5 and embeddings are incremental — only new/changed sessions are re-indexed. Deleted sessions cleaned up automatically.
- Embeddings stored as raw float32 BLOBs in the index DB (~1.5KB per chunk).
- Speaker detection uses channel changes + pause thresholds from transcript word-level data.
