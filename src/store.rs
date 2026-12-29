use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::chunker::{chunk_markdown, sha256_hex};

const SCHEMA_SQL: &str = r#"
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS sources (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    version     TEXT NOT NULL,
    source_type TEXT NOT NULL,
    origin      TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    UNIQUE(name, version)
);

CREATE TABLE IF NOT EXISTS documents (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    source_id    INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    path         TEXT NOT NULL,
    title        TEXT NOT NULL,
    content_hash TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    UNIQUE(source_id, path)
);

CREATE TABLE IF NOT EXISTS chunks (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    document_id    INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
    source_id      INTEGER NOT NULL REFERENCES sources(id) ON DELETE CASCADE,
    chunk_index    INTEGER NOT NULL,
    heading        TEXT NOT NULL,
    content        TEXT NOT NULL,
    content_hash   TEXT NOT NULL,
    token_estimate INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_documents_source ON documents(source_id);
CREATE INDEX IF NOT EXISTS idx_chunks_document ON chunks(document_id);
CREATE INDEX IF NOT EXISTS idx_chunks_source ON chunks(source_id);
CREATE INDEX IF NOT EXISTS idx_sources_name_lower ON sources(LOWER(name));

CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
    heading,
    content,
    content='chunks',
    content_rowid='id',
    tokenize='porter unicode61'
);

CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks BEGIN
    INSERT INTO chunks_fts(rowid, heading, content)
    VALUES (new.id, new.heading, new.content);
END;

CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, heading, content)
    VALUES ('delete', old.id, old.heading, old.content);
END;

CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE ON chunks BEGIN
    INSERT INTO chunks_fts(chunks_fts, rowid, heading, content)
    VALUES ('delete', old.id, old.heading, old.content);
    INSERT INTO chunks_fts(rowid, heading, content)
    VALUES (new.id, new.heading, new.content);
END;
"#;

#[derive(Debug, Clone)]
pub struct RawDocument {
    pub path: String,
    pub title: String,
    pub markdown: String,
}

#[derive(Debug, Clone)]
pub struct IndexBatch {
    pub name: String,
    pub version: String,
    pub source_type: String,
    pub origin: String,
    pub docs: Vec<RawDocument>,
    pub replace_missing: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexStats {
    pub name: String,
    pub version: String,
    pub docs_added: usize,
    pub docs_updated: usize,
    pub docs_unchanged: usize,
    pub docs_removed: usize,
    pub chunks_written: usize,
    pub total_chunks: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSummary {
    pub name: String,
    pub version: String,
    pub source_type: String,
    pub origin: String,
    pub doc_count: usize,
    pub chunk_count: usize,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub chunk_id: i64,
    pub source: String,
    pub version: String,
    pub path: String,
    pub heading: String,
    pub score: f64,
    pub token_estimate: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSection {
    pub chunk_id: i64,
    pub source: String,
    pub version: String,
    pub path: String,
    pub document_title: String,
    pub heading: String,
    pub content: String,
    pub token_estimate: usize,
    pub prev_chunk_id: Option<i64>,
    pub next_chunk_id: Option<i64>,
}

pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create database directory {}", parent.display())
                })?;
            }
        }

        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;

        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "busy_timeout", 5_000i64)?;

        conn.execute_batch(SCHEMA_SQL)
            .context("failed to initialize SQLite FTS5 schema")?;

        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn db_size_bytes(&self) -> u64 {
        let base = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let mut wal_os = self.path.as_os_str().to_os_string();
        wal_os.push("-wal");
        let wal = fs::metadata(PathBuf::from(wal_os))
            .map(|m| m.len())
            .unwrap_or(0);
        base + wal
    }

    /// Incrementally upserts a batch of documents for `(name, version)` inside a transaction.
    /// Documents whose SHA-256 content hash has not changed are skipped.
    pub fn upsert_batch(&mut self, batch: &IndexBatch) -> Result<IndexStats> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.transaction()?;

        // Upsert source row
        tx.execute(
            "INSERT INTO sources (name, version, source_type, origin, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name, version) DO UPDATE SET
               source_type = excluded.source_type,
               origin      = excluded.origin,
               updated_at  = excluded.updated_at",
            params![
                batch.name,
                batch.version,
                batch.source_type,
                batch.origin,
                now
            ],
        )?;

        let source_id: i64 = tx.query_row(
            "SELECT id FROM sources WHERE name = ?1 AND version = ?2",
            params![batch.name, batch.version],
            |row| row.get(0),
        )?;

        // Existing documents for incremental hash comparison
        let mut existing: HashMap<String, (i64, String)> = HashMap::new();
        {
            let mut stmt =
                tx.prepare("SELECT id, path, content_hash FROM documents WHERE source_id = ?1")?;
            let rows = stmt.query_map(params![source_id], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    (row.get::<_, i64>(0)?, row.get::<_, String>(2)?),
                ))
            })?;
            for row in rows {
                let (path, info) = row?;
                existing.insert(path, info);
            }
        }

        let mut stats = IndexStats {
            name: batch.name.clone(),
            version: batch.version.clone(),
            ..Default::default()
        };
        let mut seen_paths: HashSet<String> = HashSet::with_capacity(batch.docs.len());

        for doc in &batch.docs {
            if !seen_paths.insert(doc.path.clone()) {
                continue;
            }
            let doc_hash = sha256_hex(&doc.markdown);

            if let Some((existing_doc_id, existing_hash)) = existing.get(&doc.path) {
                if existing_hash == &doc_hash {
                    stats.docs_unchanged += 1;
                    continue;
                }
                let (resolved_title, chunks) = chunk_markdown(&doc.markdown, &doc.title);
                tx.execute(
                    "UPDATE documents SET title = ?1, content_hash = ?2, updated_at = ?3 WHERE id = ?4",
                    params![resolved_title, doc_hash, now, existing_doc_id],
                )?;
                tx.execute(
                    "DELETE FROM chunks WHERE document_id = ?1",
                    params![existing_doc_id],
                )?;
                for (idx, chunk) in chunks.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO chunks (document_id, source_id, chunk_index, heading, content, content_hash, token_estimate)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            existing_doc_id,
                            source_id,
                            idx as i64,
                            chunk.heading,
                            chunk.content,
                            chunk.content_hash,
                            chunk.token_estimate as i64
                        ],
                    )?;
                    stats.chunks_written += 1;
                }
                stats.docs_updated += 1;
            } else {
                let (resolved_title, chunks) = chunk_markdown(&doc.markdown, &doc.title);
                tx.execute(
                    "INSERT INTO documents (source_id, path, title, content_hash, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![source_id, doc.path, resolved_title, doc_hash, now],
                )?;
                let doc_id = tx.last_insert_rowid();
                for (idx, chunk) in chunks.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO chunks (document_id, source_id, chunk_index, heading, content, content_hash, token_estimate)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![
                            doc_id,
                            source_id,
                            idx as i64,
                            chunk.heading,
                            chunk.content,
                            chunk.content_hash,
                            chunk.token_estimate as i64
                        ],
                    )?;
                    stats.chunks_written += 1;
                }
                stats.docs_added += 1;
            }
        }

        if batch.replace_missing {
            for (old_path, (old_id, _)) in &existing {
                if !seen_paths.contains(old_path) {
                    tx.execute("DELETE FROM documents WHERE id = ?1", params![old_id])?;
                    stats.docs_removed += 1;
                }
            }
        }

        let total_chunks: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chunks WHERE source_id = ?1",
            params![source_id],
            |row| row.get(0),
        )?;
        stats.total_chunks = total_chunks as usize;

        tx.commit()?;
        Ok(stats)
    }

    /// BM25-ranked FTS5 search with safe query sanitization and smart fallbacks.
    ///
    /// - Single `snake_case` / `SCREAMING_SNAKE_CASE` identifiers are queried as exact FTS5 phrases
    ///   so nonexistent constants never falsely match on individual sub-words.
    /// - Multi-term queries run strict `AND` first, then stop-word-filtered `AND`, then prefix `AND`,
    ///   and finally stop-word-filtered `OR` for multi-term natural-language/qualified queries.
    pub fn search(
        &self,
        query: &str,
        source: Option<&str>,
        version: Option<&str>,
        limit: usize,
        snippet_max_chars: usize,
    ) -> Result<Vec<SearchResult>> {
        let limit = limit.clamp(1, 50);
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        // Single snake_case / SCREAMING_SNAKE_CASE identifier -> exact phrase match only.
        if is_single_snake_identifier(trimmed) {
            let parts: Vec<String> = trimmed
                .split('_')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if parts.is_empty() {
                return Ok(Vec::new());
            }
            let phrase_expr = format!("\"{}\"", parts.join(" "));
            return self.run_fts_query(
                &phrase_expr,
                &parts,
                source,
                version,
                limit,
                snippet_max_chars,
            );
        }

        let tokens = tokenize_query(trimmed);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let and_expr = build_fts_query(&tokens, false, false);
        let mut results = self.run_fts_query(
            &and_expr,
            &tokens,
            source,
            version,
            limit,
            snippet_max_chars,
        )?;

        // Fallback 1: drop common English stop words and retry strict AND.
        let keywords: Vec<String> = tokens
            .iter()
            .filter(|t| !is_stop_word(t))
            .cloned()
            .collect();
        if results.is_empty() && !keywords.is_empty() && keywords.len() < tokens.len() {
            let kw_and_expr = build_fts_query(&keywords, false, false);
            results = self.run_fts_query(
                &kw_and_expr,
                &keywords,
                source,
                version,
                limit,
                snippet_max_chars,
            )?;
        }

        // Fallback 2: prefix match (`tok*`) while still requiring AND across terms.
        if results.is_empty() {
            let active = if keywords.is_empty() {
                &tokens
            } else {
                &keywords
            };
            let prefix_expr = build_fts_query(active, false, true);
            results = self.run_fts_query(
                &prefix_expr,
                active,
                source,
                version,
                limit,
                snippet_max_chars,
            )?;
        }

        // Fallback 3: OR across meaningful keywords for multi-term queries (BM25 ranks multi-hit chunks first).
        if results.is_empty() && keywords.len() > 1 {
            let or_expr = build_fts_query(&keywords, true, false);
            results = self.run_fts_query(
                &or_expr,
                &keywords,
                source,
                version,
                limit,
                snippet_max_chars,
            )?;
        }

        Ok(results)
    }

    fn run_fts_query(
        &self,
        fts_expr: &str,
        highlight_terms: &[String],
        source: Option<&str>,
        version: Option<&str>,
        limit: usize,
        snippet_max_chars: usize,
    ) -> Result<Vec<SearchResult>> {
        let sql = r#"
            SELECT
                c.id,
                s.name,
                s.version,
                d.path,
                c.heading,
                bm25(chunks_fts, 5.0, 1.0) AS rank_score,
                c.token_estimate,
                c.content
            FROM chunks_fts
            JOIN chunks c ON c.id = chunks_fts.rowid
            JOIN documents d ON d.id = c.document_id
            JOIN sources s ON s.id = c.source_id
            WHERE chunks_fts MATCH ?1
              AND (?2 IS NULL OR LOWER(s.name) = LOWER(?2))
              AND (?3 IS NULL OR s.version = ?3)
            ORDER BY rank_score ASC
            LIMIT ?4
        "#;

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(params![fts_expr, source, version, limit as i64], |row| {
            let raw_bm25: f64 = row.get(5)?;
            let content: String = row.get(7)?;
            Ok(SearchResult {
                chunk_id: row.get(0)?,
                source: row.get(1)?,
                version: row.get(2)?,
                path: row.get(3)?,
                heading: row.get(4)?,
                score: (-raw_bm25).max(0.0),
                token_estimate: row.get::<_, i64>(6)? as usize,
                snippet: extract_snippet(&content, highlight_terms, snippet_max_chars),
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_chunk(&self, chunk_id: i64) -> Result<Option<DocSection>> {
        let sql = r#"
            SELECT
                c.id,
                s.name,
                s.version,
                d.path,
                d.title,
                c.heading,
                c.content,
                c.token_estimate,
                c.document_id,
                c.chunk_index
            FROM chunks c
            JOIN documents d ON d.id = c.document_id
            JOIN sources s ON s.id = c.source_id
            WHERE c.id = ?1
        "#;

        let row = self
            .conn
            .query_row(sql, params![chunk_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, i64>(7)? as usize,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            })
            .optional()?;

        let Some((
            id,
            source,
            version,
            path,
            document_title,
            heading,
            content,
            token_estimate,
            doc_id,
            chunk_index,
        )) = row
        else {
            return Ok(None);
        };

        let prev_chunk_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM chunks WHERE document_id = ?1 AND chunk_index = ?2",
                params![doc_id, chunk_index - 1],
                |r| r.get(0),
            )
            .optional()?;

        let next_chunk_id: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM chunks WHERE document_id = ?1 AND chunk_index = ?2",
                params![doc_id, chunk_index + 1],
                |r| r.get(0),
            )
            .optional()?;

        Ok(Some(DocSection {
            chunk_id: id,
            source,
            version,
            path,
            document_title,
            heading,
            content,
            token_estimate,
            prev_chunk_id,
            next_chunk_id,
        }))
    }

    pub fn list_sources(&self) -> Result<Vec<SourceSummary>> {
        let sql = r#"
            SELECT
                s.name,
                s.version,
                s.source_type,
                s.origin,
                COUNT(DISTINCT d.id) AS doc_count,
                COUNT(c.id) AS chunk_count,
                s.updated_at
            FROM sources s
            LEFT JOIN documents d ON d.source_id = s.id
            LEFT JOIN chunks c ON c.source_id = s.id
            GROUP BY s.id
            ORDER BY LOWER(s.name) ASC, s.version DESC
        "#;

        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(SourceSummary {
                name: row.get(0)?,
                version: row.get(1)?,
                source_type: row.get(2)?,
                origin: row.get(3)?,
                doc_count: row.get::<_, i64>(4)? as usize,
                chunk_count: row.get::<_, i64>(5)? as usize,
                updated_at: row.get(6)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Removes matching docpack(s) and runs VACUUM to compact the database file.
    pub fn remove_source(&mut self, name: &str, version: Option<&str>) -> Result<usize> {
        let deleted = if let Some(ver) = version {
            self.conn.execute(
                "DELETE FROM sources WHERE LOWER(name) = LOWER(?1) AND version = ?2",
                params![name, ver],
            )?
        } else {
            self.conn.execute(
                "DELETE FROM sources WHERE LOWER(name) = LOWER(?1)",
                params![name],
            )?
        };

        if deleted > 0 {
            // Checkpoint WAL and reclaim freed pages on disk.
            let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            self.conn.execute_batch("VACUUM;")?;
        }

        Ok(deleted)
    }
}

fn is_single_snake_identifier(q: &str) -> bool {
    q.contains('_')
        && !q.chars().any(char::is_whitespace)
        && q.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn is_stop_word(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "can"
            | "do"
            | "does"
            | "for"
            | "from"
            | "how"
            | "in"
            | "is"
            | "it"
            | "not"
            | "of"
            | "on"
            | "or"
            | "should"
            | "that"
            | "the"
            | "this"
            | "to"
            | "what"
            | "with"
    )
}

/// Extracts alphanumeric tokens (preserving ASCII & Unicode letters/digits) safely for FTS5.
pub fn tokenize_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in query.chars() {
        if ch.is_alphanumeric() {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    // Deduplicate consecutive identical tokens while keeping order.
    let mut seen = HashSet::new();
    tokens.retain(|t| seen.insert(t.to_lowercase()));
    tokens
}

fn build_fts_query(tokens: &[String], use_or: bool, prefix: bool) -> String {
    let sep = if use_or { " OR " } else { " " };
    tokens
        .iter()
        .map(|t| {
            let escaped = t.replace('"', "\"\"");
            if prefix {
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(sep)
}

/// Builds a concise, single-paragraph snippet centered around the first matching query term,
/// strictly bounded to `max_chars` characters to avoid token bloat.
pub fn extract_snippet(content: &str, terms: &[String], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    // Collapse markdown whitespace/newlines into clean single spaces for previews.
    let collapsed: String = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.len() <= max_chars {
        return collapsed;
    }

    let lower = collapsed.to_lowercase();
    let mut best_char_idx: Option<usize> = None;
    for term in terms {
        let needle = term.to_lowercase();
        if let Some(byte_pos) = lower.find(&needle) {
            let char_pos = lower[..byte_pos].chars().count();
            best_char_idx = Some(match best_char_idx {
                Some(prev) => prev.min(char_pos),
                None => char_pos,
            });
        }
    }

    let start = match best_char_idx {
        Some(pos) => pos.saturating_sub(max_chars / 3),
        None => 0,
    };
    let end = (start + max_chars).min(chars.len());

    // Snap start/end to word boundaries when possible.
    let mut clean_start = start;
    if clean_start > 0 {
        if let Some(rel) = chars[clean_start..end].iter().position(|&c| c == ' ') {
            if rel < 24 {
                clean_start += rel + 1;
            }
        }
    }

    let mut clean_end = end;
    if clean_end < chars.len() {
        if let Some(rel) = chars[clean_start..clean_end]
            .iter()
            .rposition(|&c| c == ' ')
        {
            if clean_end - (clean_start + rel) < 24 {
                clean_end = clean_start + rel;
            }
        }
    }

    let mut out = String::new();
    if clean_start > 0 {
        out.push('…');
    }
    let slice: String = chars[clean_start..clean_end].iter().collect();
    out.push_str(slice.trim());
    if clean_end < chars.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn incremental_upsert_search_version_filter_and_remove() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("index.db");
        let mut store = Store::open(&db).unwrap();

        let batch_v1 = IndexBatch {
            name: "axum".into(),
            version: "0.7.0".into(),
            source_type: "local".into(),
            origin: "./docs".into(),
            replace_missing: true,
            docs: vec![RawDocument {
                path: "routing.md".into(),
                title: "Routing".into(),
                markdown: "# Routing\n\nUse `:id` path parameters in axum 0.7.\n\n## State\n\nPass shared state via `.with_state(state)`.".into(),
            }],
        };

        let stats1 = store.upsert_batch(&batch_v1).unwrap();
        assert_eq!(stats1.docs_added, 1);
        assert_eq!(stats1.docs_unchanged, 0);
        assert_eq!(stats1.total_chunks, 2);

        // Re-running identical batch skips unchanged docs via SHA-256 hash.
        let stats_repeat = store.upsert_batch(&batch_v1).unwrap();
        assert_eq!(stats_repeat.docs_added, 0);
        assert_eq!(stats_repeat.docs_unchanged, 1);
        assert_eq!(stats_repeat.chunks_written, 0);

        // Add pinned v0.8.0 with updated syntax
        let batch_v2 = IndexBatch {
            name: "axum".into(),
            version: "0.8.0".into(),
            source_type: "local".into(),
            origin: "./docs".into(),
            replace_missing: true,
            docs: vec![RawDocument {
                path: "routing.md".into(),
                title: "Routing".into(),
                markdown:
                    "# Routing\n\nUse `{id}` path parameters in axum 0.8 (changed from `:id`)."
                        .into(),
            }],
        };
        store.upsert_batch(&batch_v2).unwrap();

        let v8_hits = store
            .search("path parameters", Some("axum"), Some("0.8.0"), 5, 240)
            .unwrap();
        assert_eq!(v8_hits.len(), 1);
        assert_eq!(v8_hits[0].version, "0.8.0");
        assert!(v8_hits[0].snippet.contains("{id}"));

        // Special code punctuation must never trigger FTS5 syntax errors.
        let weird_hits = store
            .search(
                "axum::Router::with_state(\"state\")",
                Some("axum"),
                None,
                5,
                240,
            )
            .unwrap();
        assert!(!weird_hits.is_empty());

        // Fetch full section + neighbor linkage
        let section = store.get_chunk(v8_hits[0].chunk_id).unwrap().unwrap();
        assert_eq!(section.source, "axum");
        assert_eq!(section.version, "0.8.0");

        // Remove only 0.7.0 and confirm 0.8.0 stays intact.
        let removed = store.remove_source("axum", Some("0.7.0")).unwrap();
        assert_eq!(removed, 1);
        let remaining = store.list_sources().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].version, "0.8.0");
    }
}
