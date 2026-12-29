use std::io::{self, BufRead, Write};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::store::Store;

const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_SNIPPET_MAX_CHARS: usize = 280;
const DEFAULT_SEARCH_LIMIT: usize = 5;
const MAX_SEARCH_LIMIT: usize = 20;

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i64,
    message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Runs the 100% offline MCP server over `stdin`/`stdout`.
/// Strictly writes only newline-delimited JSON-RPC 2.0 messages to `stdout`; all logs go to `stderr`.
pub fn serve_stdio(store: &Store) -> Result<()> {
    eprintln!(
        "docsmith MCP server ready (offline SQLite FTS5: {})",
        store.path().display()
    );
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_loop(store, stdin.lock(), stdout.lock())
}

/// Core newline-delimited JSON-RPC 2.0 loop, parameterized over streams for deterministic testing.
pub fn run_stdio_loop<R: BufRead, W: Write>(
    store: &Store,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break; // EOF
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<JsonRpcRequest>(trimmed) {
            Ok(req) => handle_request(store, req),
            Err(err) => Some(JsonRpcResponse::err(
                Value::Null,
                -32700,
                format!("Parse error: {err}"),
            )),
        };

        if let Some(resp) = response {
            let encoded = serde_json::to_string(&resp)?;
            writer.write_all(encoded.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
    }
    Ok(())
}

fn handle_request(store: &Store, req: JsonRpcRequest) -> Option<JsonRpcResponse> {
    // JSON-RPC notifications have no `id` and MUST NOT produce a response.
    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => {
            let protocol_version = req
                .params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(|v| v.as_str())
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);

            JsonRpcResponse::ok(
                id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "docsmith",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Local 100% offline documentation index powered by SQLite FTS5 (BM25). Call list_docs to inspect available libraries and pinned versions, search_docs to find top matching sections, and get_doc_section(chunk_id) to retrieve the full Markdown section with intact code blocks."
                }),
            )
        }
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(store, id, req.params),
        "resources/list" => JsonRpcResponse::ok(id, json!({ "resources": [] })),
        "prompts/list" => JsonRpcResponse::ok(id, json!({ "prompts": [] })),
        other => JsonRpcResponse::err(id, -32601, format!("Method not found: {other}")),
    };

    Some(resp)
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_docs",
            "description": "List all locally indexed documentation libraries and their pinned versions.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "search_docs",
            "description": "Search locally indexed documentation with SQLite FTS5 BM25 ranking. Returns concise snippets and chunk_ids; pass a chunk_id to get_doc_section for full Markdown.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords, API symbol, or concept to search for."
                    },
                    "source": {
                        "type": "string",
                        "description": "Optional library/source name filter (e.g. 'axum', 'next')."
                    },
                    "version": {
                        "type": "string",
                        "description": "Optional pinned version filter (e.g. '0.8.0', '15.1.0')."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max chunks to return (default 5, max 20).",
                        "minimum": 1,
                        "maximum": 20
                    }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        },
        {
            "name": "get_doc_section",
            "description": "Fetch the full Markdown content (including intact code blocks) of a specific documentation chunk returned by search_docs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "chunk_id": {
                        "type": "integer",
                        "description": "The numeric chunk_id returned by search_docs."
                    }
                },
                "required": ["chunk_id"],
                "additionalProperties": false
            }
        }
    ])
}

fn handle_tool_call(store: &Store, id: Value, params: Option<Value>) -> JsonRpcResponse {
    let Some(params) = params else {
        return JsonRpcResponse::err(id, -32602, "Missing params for tools/call");
    };
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return JsonRpcResponse::err(id, -32602, "Missing tool 'name'");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    match name {
        "list_docs" => call_list_docs(store, id),
        "search_docs" => call_search_docs(store, id, &args),
        "get_doc_section" => call_get_doc_section(store, id, &args),
        unknown => JsonRpcResponse::ok(id, tool_error(format!("Unknown tool: {unknown}"))),
    }
}

fn call_list_docs(store: &Store, id: Value) -> JsonRpcResponse {
    match store.list_sources() {
        Ok(sources) if sources.is_empty() => JsonRpcResponse::ok(
            id,
            tool_text("No documentation indexed yet. Run `docsmith add <source>` or `docsmith sync` to index docs locally."),
        ),
        Ok(sources) => {
            let mut out = format!("Indexed documentation ({} docpacks):\n", sources.len());
            for s in sources {
                out.push_str(&format!(
                    "- {}@{} ({}, {} docs, {} chunks, updated {})\n",
                    s.name, s.version, s.source_type, s.doc_count, s.chunk_count, s.updated_at
                ));
            }
            JsonRpcResponse::ok(id, tool_text(out.trim_end()))
        }
        Err(err) => JsonRpcResponse::ok(id, tool_error(format!("Database error: {err}"))),
    }
}

fn call_search_docs(store: &Store, id: Value, args: &Value) -> JsonRpcResponse {
    let Some(query) = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return JsonRpcResponse::ok(
            id,
            tool_error("Parameter 'query' is required and must be a non-empty string."),
        );
    };

    let source = args
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let version = args
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| (n as usize).clamp(1, MAX_SEARCH_LIMIT))
        .unwrap_or(DEFAULT_SEARCH_LIMIT);

    match store.search(query, source, version, limit, MCP_SNIPPET_MAX_CHARS) {
        Ok(hits) if hits.is_empty() => {
            let filter_hint = match (source, version) {
                (Some(s), Some(v)) => format!(" in {s}@{v}"),
                (Some(s), None) => format!(" in {s}"),
                (None, Some(v)) => format!(" for version {v}"),
                (None, None) => String::new(),
            };
            JsonRpcResponse::ok(
                id,
                tool_text(format!(
                    "No matching documentation chunks found for '{query}'{filter_hint}. Call list_docs to check indexed sources and versions."
                )),
            )
        }
        Ok(hits) => {
            let mut out = format!("Found {} matching chunk(s) for '{query}':\n\n", hits.len());
            for (idx, h) in hits.iter().enumerate() {
                out.push_str(&format!(
                    "{}. [chunk_id={}] {}@{} — {} ({})\n   score: {:.2} | ~{} tokens\n   {}\n\n",
                    idx + 1,
                    h.chunk_id,
                    h.source,
                    h.version,
                    h.heading,
                    h.path,
                    h.score,
                    h.token_estimate,
                    h.snippet
                ));
            }
            out.push_str("Tip: Call get_doc_section(chunk_id) to read the full Markdown section and code examples.");
            JsonRpcResponse::ok(id, tool_text(out))
        }
        Err(err) => JsonRpcResponse::ok(id, tool_error(format!("Search failed: {err}"))),
    }
}

fn call_get_doc_section(store: &Store, id: Value, args: &Value) -> JsonRpcResponse {
    let Some(chunk_id) = args.get("chunk_id").and_then(|v| v.as_i64()) else {
        return JsonRpcResponse::ok(
            id,
            tool_error("Parameter 'chunk_id' is required and must be an integer."),
        );
    };

    match store.get_chunk(chunk_id) {
        Ok(Some(sec)) => {
            let nav = match (sec.prev_chunk_id, sec.next_chunk_id) {
                (Some(p), Some(n)) => format!("prev_chunk_id={p}, next_chunk_id={n}"),
                (Some(p), None) => format!("prev_chunk_id={p}"),
                (None, Some(n)) => format!("next_chunk_id={n}"),
                (None, None) => "standalone".to_string(),
            };
            let text = format!(
                "source: {}@{}\npath: {}\nheading: {}\nchunk_id: {} ({})\n---\n{}",
                sec.source, sec.version, sec.path, sec.heading, sec.chunk_id, nav, sec.content
            );
            JsonRpcResponse::ok(id, tool_text(text))
        }
        Ok(None) => JsonRpcResponse::ok(
            id,
            tool_error(format!(
                "No documentation chunk found with chunk_id={chunk_id}."
            )),
        ),
        Err(err) => JsonRpcResponse::ok(id, tool_error(format!("Failed to fetch chunk: {err}"))),
    }
}

fn tool_text(text: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": text.into()
            }
        ],
        "isError": false
    })
}

fn tool_error(message: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message.into()
            }
        ],
        "isError": true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{IndexBatch, RawDocument};
    use std::io::Cursor;
    use tempfile::tempdir;

    #[test]
    fn mcp_stdio_end_to_end_protocol_flow() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("mcp.db");
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_batch(&IndexBatch {
                name: "axum".into(),
                version: "0.8.0".into(),
                source_type: "local".into(),
                origin: "./docs".into(),
                replace_missing: true,
                docs: vec![RawDocument {
                    path: "routing.md".into(),
                    title: "Routing".into(),
                    markdown: "# Routing\n\nUse `{id}` path syntax in axum 0.8.\n\n```rust\nRouter::new().route(\"/users/{id}\", get(user))\n```\n".into(),
                }],
            })
            .unwrap();

        let input = [
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_docs","arguments":{}}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_docs","arguments":{"query":"path syntax","source":"axum","version":"0.8.0"}}}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"get_doc_section","arguments":{"chunk_id":1}}}"#,
        ]
        .join("\n")
            + "\n";

        let mut output = Vec::new();
        run_stdio_loop(&store, Cursor::new(input), &mut output).unwrap();
        let out_str = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();

        // Notification must produce ZERO output lines -> 5 responses for 6 incoming lines.
        assert_eq!(lines.len(), 5);

        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r1["result"]["serverInfo"]["name"], "docsmith");

        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r2["result"]["tools"].as_array().unwrap().len(), 3);

        let r3: Value = serde_json::from_str(lines[2]).unwrap();
        assert!(r3["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("axum@0.8.0"));

        let r4: Value = serde_json::from_str(lines[3]).unwrap();
        let search_text = r4["result"]["content"][0]["text"].as_str().unwrap();
        assert!(search_text.contains("[chunk_id=1]"));
        assert!(search_text.contains("axum@0.8.0"));

        let r5: Value = serde_json::from_str(lines[4]).unwrap();
        let sec_text = r5["result"]["content"][0]["text"].as_str().unwrap();
        assert!(sec_text.contains("```rust"));
        assert!(sec_text.contains("/users/{id}"));
    }
}
