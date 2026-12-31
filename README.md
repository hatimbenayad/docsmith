# docsmith

[![CI](https://github.com/hatimbenayad/docsmith/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hatimbenayad/docsmith/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/hatimbenayad/docsmith?color=2563eb)](https://github.com/hatimbenayad/docsmith/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

**100% offline, version-pinned docs-to-MCP compiler.**

![docsmith SQLite FTS5 indexing and sub-3ms offline MCP search](docs/demo.png)

Point `docsmith` at any `llms.txt`, GitHub repository, documentation URL, or local Markdown folder — or run `docsmith sync` to read your `package.json`, `Cargo.toml`, or `pyproject.toml` — and it compiles everything into a tiny, portable **SQLite FTS5 (BM25)** database with **zero vector databases, zero embedding APIs, and zero cloud dependencies**, then serves it to any coding agent (Claude Code, Cursor, Codex, OpenCode) over `stdio` MCP.

---

## Why `docsmith`?

- **Zero Vector DBs, Zero Embedding APIs:** Bundled SQLite `FTS5` with heading-weighted BM25 (`5x` heading boost) and heading-aware Markdown chunking that keeps fenced code blocks intact. Indexing takes seconds; queries take `<5ms`.
- **100% Offline Runtime:** `docsmith serve` makes zero network calls — works on airplanes, air-gapped networks, and private internal documentation.
- **Version-Pinned:** Every docpack is indexed under an explicit `name@version` (e.g. `next@15.1.0`, `axum@0.8.0`) so coding agents never hallucinate deprecated APIs.
- **Incremental Updates:** SHA-256 content hashes skip unchanged documents automatically when re-indexing.
- **Strict, Token-Efficient `stdio` MCP:** Clean newline-delimited JSON-RPC 2.0 on `stdin`/`stdout` (all logs go strictly to `stderr`), exposing 3 lean tools designed to prevent context bloat.

---

## Install / Build from Source

### Install Prebuilt Binary (No Rust Toolchain Needed)

**macOS (Apple Silicon):**
```sh
curl -fsSL https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-aarch64-apple-darwin.tar.gz | tar -xz
sudo mv docsmith /usr/local/bin/docsmith
```

**Linux (x86_64):**
```sh
curl -fsSL https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-x86_64-unknown-linux-gnu.tar.gz | tar -xz
sudo mv docsmith /usr/local/bin/docsmith
```

**Windows (PowerShell x64):**
```powershell
irm https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-x86_64-pc-windows-msvc.zip -OutFile docsmith.zip
Expand-Archive docsmith.zip -DestinationPath "$env:LOCALAPPDATA\docsmith" -Force
```


Requires Rust `1.80+` (SQLite with FTS5 is bundled — no system `libsqlite3` required):

```bash
git clone https://github.com/hatimbenayad/docsmith.git
cd docsmith
cargo install --path .
```

---

## Quickstart

### Install Prebuilt Binary (No Rust Toolchain Needed)

**macOS (Apple Silicon):**
```sh
curl -fsSL https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-aarch64-apple-darwin.tar.gz | tar -xz
sudo mv docsmith /usr/local/bin/docsmith
```

**Linux (x86_64):**
```sh
curl -fsSL https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-x86_64-unknown-linux-gnu.tar.gz | tar -xz
sudo mv docsmith /usr/local/bin/docsmith
```

**Windows (PowerShell x64):**
```powershell
irm https://github.com/hatimbenayad/docsmith/releases/latest/download/docsmith-v0.1.0-x86_64-pc-windows-msvc.zip -OutFile docsmith.zip
Expand-Archive docsmith.zip -DestinationPath "$env:LOCALAPPDATA\docsmith" -Force
```


```bash
# 1. Generate starter docsmith.toml and print the .mcp.json snippet
docsmith init

# 2. Index docs from any of the 4 supported source types
docsmith add ./docs --name internal-api --version 1.0.0
docsmith add https://hono.dev/llms.txt --name hono --version 4.6.0
docsmith add tokio-rs/axum@axum-v0.8.0 --name axum --version 0.8.0
docsmith add https://docs.example.com/guide/ --name example --max-pages 50

# 3. Or auto-detect package.json / Cargo.toml / pyproject.toml and sync pinned deps
docsmith sync --dry-run
docsmith sync

# 4. Query from the CLI with sub-5ms BM25 ranking
docsmith search "path parameters" --source axum --version 0.8.0
docsmith search "routing" --json

# 5. Manage indexed docpacks
docsmith list
docsmith remove axum --version 0.7.0   # cascades FTS5 deletions and runs VACUUM
```

By default, the index lives at `~/.local/share/docsmith/index.db` (or `%LOCALAPPDATA%\docsmith\index.db` on Windows). Pass `--local` to store a project-local index at `.docsmith/index.db`, or `--db <path>` / `DOCSMITH_DB` for an explicit location.

---

## Connecting to Coding Agents (`.mcp.json`)

Add `docsmith` to your MCP client configuration (Claude Code, Cursor, Codex, OpenCode):

```json
{
  "mcpServers": {
    "docsmith": {
      "command": "docsmith",
      "args": ["serve"]
    }
  }
}
```

For a project-local index (`.docsmith/index.db`), use `"args": ["serve", "--local"]` or `"args": ["serve", "--db", "/path/to/index.db"]`.

### Exposed MCP Tools

| Tool | Arguments | Purpose |
|---|---|---|
| `list_docs` | `{}` | Lists all locally indexed libraries and pinned versions (`name@version`, doc/chunk counts). |
| `search_docs` | `{ query, source?, version?, limit? }` | BM25-ranked search returning concise capped snippets + `chunk_id`s (default `limit = 5`, max `20`). |
| `get_doc_section` | `{ chunk_id }` | Fetches full Markdown content (including intact code blocks) plus `prev_chunk_id` / `next_chunk_id`. |

---

## Configuration (`docsmith.toml`)

```toml
# Optional override for database path
# db_path = ".docsmith/index.db"

# Explicit local or remote documentation sources
[[sources]]
name = "internal-api"
version = "1.0.0"
source = "./docs"
max_pages = 50

# Override or map dependencies discovered by `docsmith sync`
[overrides.axum]
source = "tokio-rs/axum@axum-v0.8.0"
max_pages = 60
```

---

## Architecture & Development

See [SPEC.md](./SPEC.md) for the complete architecture, SQLite FTS5 schema, chunking rules, and MCP protocol specification.

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

### Branching Model

This repository follows GitFlow:
- `main` — strictly reserved for tagged releases
- `develop` — default integration branch
- `feat/*` — feature branches using [Conventional Commits](https://www.conventionalcommits.org/)

## License

MIT — see [LICENSE](./LICENSE).
