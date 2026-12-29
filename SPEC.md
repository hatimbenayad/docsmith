# docsmith — Architecture & Specification

> **Offline, version-pinned docs-to-MCP compiler.**
> Compile `llms.txt`, GitHub repositories, documentation sites, and local Markdown folders into a single portable SQLite FTS5 (BM25) index and serve it to coding agents over `stdio` MCP — with zero vector databases, zero embedding APIs, and zero cloud dependencies.

---

## 1. Non-Negotiable Design Constraints

| Constraint | Requirement |
|---|---|
| **Zero Vector DBs / Zero Embeddings** | Storage and retrieval rely strictly on bundled SQLite + `FTS5` with BM25 ranking and heading-aware Markdown chunking. Indexing completes in seconds, queries execute in `<5ms`, and the entire index lives in one portable `.db` file. |
| **100% Offline Runtime** | `docsmith serve`, `docsmith search`, `docsmith list`, and `docsmith remove` perform **zero** network calls. Works air-gapped, on flights, and with private internal documentation. |
| **Version-Pinned Sources** | Every indexed docpack stores an explicit `(name, version)` pair (e.g., `next@15.1.0`, `axum@0.8.0`). Searches can target exact versions to prevent stale-API hallucinations. |
| **Protocol-Safe `stdio` MCP** | `docsmith serve` speaks strict newline-delimited JSON-RPC 2.0 on `stdin`/`stdout` (one JSON object per line, zero extraneous stdout bytes). All diagnostics, progress, and errors MUST write to `stderr`. |
| **Minimalist Terminal UX** | Clean, high-contrast monochrome + subtle blue/gold ANSI styling that respects `NO_COLOR` and non-TTY streams. |

---

## 2. System Architecture

```text
                  ┌──────────────────────────────────────┐
                  │           Ingestion Sources          │
                  │  Local MD · llms.txt · GitHub · Web  │
                  └──────────────────┬───────────────────┘
                                     │
                                     ▼
                  ┌──────────────────────────────────────┐
                  │    ingest/* (fetch + HTML→MD)        │
                  └──────────────────┬───────────────────┘
                                     │ Raw Markdown docs
                                     ▼
                  ┌──────────────────────────────────────┐
                  │   chunker.rs (Heading-Aware Split)   │
                  │  Preserves fenced code blocks intact │
                  │  SHA-256 content hashes (incremental)│
                  └──────────────────┬───────────────────┘
                                     │ Chunks + hashes
                                     ▼
                  ┌──────────────────────────────────────┐
                  │   store.rs (SQLite + FTS5 + BM25)    │
                  │   ~/.local/share/docsmith/index.db   │
                  │   (or .docsmith/index.db w/ --local) │
                  └──────────┬───────────────┬───────────┘
                             │               │
                 CLI queries │               │ Offline stdio MCP
                             ▼               ▼
                       docsmith search   docsmith serve (JSON-RPC 2.0)
                                         ├─ list_docs
                                         ├─ search_docs
                                         └─ get_doc_section
```

---

## 3. Database Schema (`SQLite FTS5`)

The index is stored in a single SQLite file with `PRAGMA foreign_keys = ON` and `PRAGMA journal_mode = WAL`.

### Tables

1. **`sources`** — Registered docpacks, uniquely keyed by `(name, version)`.
   - `id INTEGER PRIMARY KEY AUTOINCREMENT`
   - `name TEXT NOT NULL`
   - `version TEXT NOT NULL`
   - `source_type TEXT NOT NULL` (`local` | `llms_txt` | `github` | `web`)
   - `origin TEXT NOT NULL`
   - `updated_at TEXT NOT NULL` (RFC 3339 UTC)
   - `UNIQUE(name, version)`

2. **`documents`** — Individual files/pages belonging to a source, tracked by SHA-256 hash for incremental updates.
   - `id INTEGER PRIMARY KEY AUTOINCREMENT`
   - `source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE`
   - `path TEXT NOT NULL`
   - `title TEXT NOT NULL`
   - `content_hash TEXT NOT NULL` (SHA-256 hex)
   - `updated_at TEXT NOT NULL`
   - `UNIQUE(source_id, path)`

3. **`chunks`** — Heading-delimited Markdown sections.
   - `id INTEGER PRIMARY KEY AUTOINCREMENT`
   - `document_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE`
   - `source_id INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE`
   - `chunk_index INTEGER NOT NULL`
   - `heading TEXT NOT NULL` (breadcrumb, e.g. `Routing > Extractors`)
   - `content TEXT NOT NULL` (full Markdown with intact fenced code blocks)
   - `content_hash TEXT NOT NULL` (SHA-256 hex)
   - `token_estimate INTEGER NOT NULL`

4. **`chunks_fts`** — External-content FTS5 virtual table synced via triggers (`AFTER INSERT`, `AFTER DELETE`, `AFTER UPDATE`):
   ```sql
   CREATE VIRTUAL TABLE chunks_fts USING fts5(
       heading,
       content,
       content='chunks',
       content_rowid='id',
       tokenize='porter unicode61'
   );
   ```

### Ranking & Query Safety
- Ranking uses `bm25(chunks_fts, 5.0, 1.0)` so heading matches carry `5x` the weight of body matches.
- User queries are sanitized before passing to FTS5 `MATCH` so punctuation common in code (`::`, `/`, `-`, `.`, quotes, parentheses) never triggers FTS5 syntax errors.
- Incremental re-indexing compares each document's SHA-256 `content_hash`: unchanged documents are skipped, modified documents replace only their chunks, and removed documents within a re-indexed source are pruned.

---

## 4. Heading-Aware Markdown Chunking (`chunker.rs`)

1. Strips optional YAML frontmatter (`--- ... ---`), capturing `title` when present.
2. Tracks fenced code blocks (` ``` ` and `~~~`, matching character and length `>= 3`) so `#` comments inside code fences are **never** treated as headings.
3. Splits on ATX headings `#`, `##`, `###` and maintains a breadcrumb stack (`H1 > H2 > H3`).
4. When a section exceeds the soft target size (`~2,400` chars), splits only on blank-line paragraph boundaries outside fenced code blocks, ensuring code blocks remain 100% intact.
5. Computes deterministic SHA-256 hashes for both the whole document and each emitted chunk.

---

## 5. Database Path Resolution (`config.rs`)

Database path is resolved in strict precedence order:

1. Explicit `--db <path>` CLI flag
2. `--local` CLI flag → `./.docsmith/index.db`
3. `DOCSMITH_DB` environment variable
4. `db_path` field in `./docsmith.toml` (if present)
5. Default global data path:
   - Unix/macOS: `$XDG_DATA_HOME/docsmith/index.db` or `~/.local/share/docsmith/index.db`
   - Windows: `%LOCALAPPDATA%\docsmith\index.db` (fallback `~/.local/share/docsmith/index.db`)

### `docsmith.toml` Schema

```toml
# Optional override for index database location
# db_path = ".docsmith/index.db"

# Explicit documentation sources to index on `docsmith sync`
[[sources]]
name = "internal-api"
version = "1.0.0"
source = "./docs"
max_pages = 50

# Per-dependency overrides used when `docsmith sync` reads project manifests
[overrides.axum]
source = "tokio-rs/axum"
max_pages = 60
```

---

## 6. CLI Specification (`clap` derive)

### Global Flags
- `--db <PATH>` — Use an explicit SQLite database path
- `--local` — Use project-local `.docsmith/index.db`

### Commands

1. **`docsmith add <SOURCE> [--name <LIB>] [--version <VER>] [--max-pages <N>]`**
   - Auto-detects 4 source types:
     1. **Local path** (existing file or directory): recursively indexes `.md`, `.mdx`, `.txt` files while skipping hidden/build directories (`.git`, `node_modules`, `target`, `dist`, `build`).
     2. **`llms.txt` / `llms-full.txt` URL**: parses inline sections (for `llms-full.txt`) and/or fetches linked Markdown URLs listed in `llms.txt` up to `--max-pages` (default `50`).
     3. **GitHub repository** (`https://github.com/owner/repo`, `owner/repo`, or `owner/repo@tag`): fetches repository archive (`codeload.github.com`) without requiring an API token for public repos, extracting `README*` and `docs/**/*.{md,mdx,txt}` up to `--max-pages`.
     4. **Standard HTML docs URL**: lightweight same-origin breadth-first crawler capped by `--max-pages` (default `50`), stripping `<nav>`, `<header>`, `<footer>`, `<aside>`, `<script>`, `<style>` boilerplate and converting main content to clean Markdown with intact code blocks.
   - Infers `--name` from directory/file name, repo name, or URL host/segment if omitted.
   - Defaults `--version` to GitHub `@tag` when present, otherwise `"latest"` (or `"local"` for local paths).

2. **`docsmith sync [--manifest <PATH>] [--dry-run]`**
   - Auto-detects `package.json`, `Cargo.toml`, and/or `pyproject.toml` in `cwd` (or reads `--manifest <PATH>`).
   - Extracts direct dependencies with normalized pinned versions (stripping range prefixes like `^`, `~`, `>=`, `==`).
   - Resolves sources via:
     1. `docsmith.toml` `[[sources]]` and `[overrides.<dep>]`
     2. Built-in curated documentation registry for common JS/TS, Rust, and Python packages
     3. Local `node_modules/<dep>/README.md` fallback when present offline
   - Indexes matched sources (or prints the resolution plan when `--dry-run` is set) and reports unmapped dependencies.

3. **`docsmith search <QUERY> [--source <NAME>] [--version <VER>] [--limit <N>] [--json]`**
   - Executes BM25-ranked FTS5 search with optional source/version filters (default `--limit 10`).
   - Outputs human-readable ranked snippets (respecting `NO_COLOR`) or machine-readable JSON (`--json`).

4. **`docsmith list [--json]`**
   - Displays all indexed docpacks: `name`, `version`, `type`, `docs`, `chunks`, `updated_at`, plus total database file size on disk.

5. **`docsmith remove <NAME> [--version <VER>]`**
   - Deletes the matching docpack (specific version or all versions of `<NAME>`), cascades document/chunk/FTS5 deletions, and runs `VACUUM` to reclaim disk space.

6. **`docsmith serve [--db <PATH>]`**
   - Starts the 100% offline `stdio` MCP server.

7. **`docsmith init [--force]`**
   - Generates a starter `docsmith.toml` in `cwd` and prints ready-to-paste `.mcp.json` / agent configuration snippets for Claude Code, Cursor, Codex, and OpenCode.

---

## 7. MCP Server Protocol (`mcp.rs`)

- **Transport:** `stdio` (newline-delimited JSON-RPC 2.0 on `stdin`/`stdout`; logs on `stderr`).
- **Lifecycle:** Implements `initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`, `resources/list` (empty), and `prompts/list` (empty).
- **Tools (3 lean, token-efficient endpoints):**
  1. **`list_docs`** (`{}`)
     - Returns all locally indexed libraries with `name`, `version`, `source_type`, `doc_count`, `chunk_count`, and `updated_at`.
  2. **`search_docs`** (`{ query: string, source?: string, version?: string, limit?: number }`)
     - Returns top BM25-ranked matches (default `limit = 5`, hard cap `20`) with `chunk_id`, `source`, `version`, `path`, `heading`, `score`, `token_estimate`, and a concise snippet (capped at `<= 280` chars) to minimize context usage.
  3. **`get_doc_section`** (`{ chunk_id: integer }`)
     - Returns full Markdown `content` (with intact code blocks) plus metadata (`source`, `version`, `path`, `heading`, `prev_chunk_id`, `next_chunk_id`).

---

## 8. Module Layout

```text
src/
├── main.rs          # CLI entry point, styling helpers, and command dispatch
├── cli.rs           # clap derive argument & subcommand definitions
├── config.rs        # docsmith.toml schema & OS database path resolution
├── store.rs         # SQLite FTS5 schema, incremental upsert, BM25 search & VACUUM
├── chunker.rs       # Heading-aware Markdown splitter preserving fenced code blocks
├── ingest/
│   ├── mod.rs       # Source classifier and ingestion dispatcher
│   ├── local.rs     # Local directory & file walker (.md, .mdx, .txt)
│   ├── llms_txt.rs  # llms.txt & llms-full.txt parser and linked-page fetcher
│   └── web.rs       # HTML-to-Markdown extractor, same-origin crawler & GitHub fetcher
├── manifest.rs      # package.json, Cargo.toml, pyproject.toml dependency parser
└── mcp.rs           # Offline stdio JSON-RPC 2.0 MCP server
```
