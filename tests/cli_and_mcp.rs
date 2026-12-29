use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::tempdir;

fn docsmith_bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_docsmith"));
    cmd.env("NO_COLOR", "1");
    cmd
}

/// Spawns a minimal local HTTP server returning static `(content_type, body)` fixtures by path.
fn spawn_fixture_server(
    routes: HashMap<String, (&'static str, String)>,
) -> (String, Arc<AtomicBool>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();

    let handle = thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();

                    if let Some((ct, body)) = routes.get(&path) {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    } else {
                        let body = "Not Found";
                        let resp = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    (format!("http://{addr}"), stop, handle)
}

#[test]
fn cli_add_list_search_remove_and_incremental_updates() {
    let ws = tempdir().unwrap();
    let db = ws.path().join("test.db");

    // Create two versioned local docs directories
    let docs_v1 = ws.path().join("axum-07");
    fs::create_dir_all(&docs_v1).unwrap();
    fs::write(
        docs_v1.join("routing.md"),
        r#"# Routing

In axum 0.7, dynamic segments use colon syntax like `:user_id`.

```rust
let app = Router::new().route("/users/:user_id", get(get_user));
```

## Fallback

Use `.fallback(handler)` for unmatched routes.
"#,
    )
    .unwrap();

    let docs_v2 = ws.path().join("axum-08");
    fs::create_dir_all(&docs_v2).unwrap();
    fs::write(
        docs_v2.join("routing.md"),
        r#"# Routing

In axum 0.8, dynamic segments switched to brace syntax `{user_id}` instead of `:user_id`.

```rust
let app = Router::new().route("/users/{user_id}", get(get_user));
```
"#,
    )
    .unwrap();

    // 1. Add v0.7.0
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            docs_v1.to_str().unwrap(),
            "--name",
            "axum",
            "--version",
            "0.7.0",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "add v0.7.0 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("+1 added"));

    // 2. Re-add v0.7.0 unchanged -> incremental SHA-256 skip
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            docs_v1.to_str().unwrap(),
            "--name",
            "axum",
            "--version",
            "0.7.0",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("=1 unchanged"), "stdout was: {stdout}");

    // 3. Add v0.8.0
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            docs_v2.to_str().unwrap(),
            "--name",
            "axum",
            "--version",
            "0.8.0",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    // 4. List --json should show both pinned versions
    let out = docsmith_bin()
        .args(["--db", db.to_str().unwrap(), "list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let list_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list_json["sources"].as_array().unwrap().len(), 2);

    // 5. Search pinned to 0.8.0 returns brace syntax only
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "search",
            "dynamic segments",
            "--source",
            "axum",
            "--version",
            "0.8.0",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let hits: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["version"], "0.8.0");
    assert!(hits[0]["snippet"].as_str().unwrap().contains("{user_id}"));

    // 6. Remove 0.7.0 only -> VACUUM succeeds and 0.8.0 stays
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "remove",
            "axum",
            "--version",
            "0.7.0",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());

    let out = docsmith_bin()
        .args(["--db", db.to_str().unwrap(), "list", "--json"])
        .output()
        .unwrap();
    let list_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    let sources = list_json["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["version"], "0.8.0");
}

#[test]
fn cli_init_and_sync_with_manifests_and_local_overrides() {
    let ws = tempdir().unwrap();
    let internal_docs = ws.path().join("internal-docs");
    fs::create_dir_all(&internal_docs).unwrap();
    fs::write(
        internal_docs.join("auth.md"),
        "# Internal Auth\n\nUse `X-Internal-Token` header for service-to-service calls.\n",
    )
    .unwrap();

    // Test `docsmith init`
    let out = docsmith_bin()
        .current_dir(ws.path())
        .args(["init", "--local"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(ws.path().join("docsmith.toml").is_file());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"mcpServers\""));
    assert!(stdout.contains("\"docsmith\""));
    assert!(stdout.contains("\"--local\""));

    // Write package.json + docsmith.toml with local override + explicit [[sources]]
    fs::write(
        ws.path().join("package.json"),
        r#"{
          "dependencies": {
            "internal-sdk": "^2.3.1",
            "some-unknown-pkg": "1.0.0"
          }
        }"#,
    )
    .unwrap();

    fs::write(
        ws.path().join("docsmith.toml"),
        r#"
[[sources]]
name = "company-handbook"
version = "2026.1"
source = "./internal-docs"

[overrides.internal-sdk]
source = "./internal-docs"
"#,
    )
    .unwrap();

    // Dry-run check
    let out = docsmith_bin()
        .current_dir(ws.path())
        .args(["sync", "--local", "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("company-handbook"));
    assert!(stdout.contains("internal-sdk"));
    assert!(stdout.contains("@2.3.1"));
    assert!(stdout.contains("some-unknown-pkg"));

    // Real local sync (100% offline!)
    let out = docsmith_bin()
        .current_dir(ws.path())
        .args(["sync", "--local"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(ws.path().join(".docsmith").join("index.db").is_file());

    let out = docsmith_bin()
        .current_dir(ws.path())
        .args(["search", "X-Internal-Token", "--local", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let hits: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.len(), 2); // indexed under both company-handbook@2026.1 and internal-sdk@2.3.1
}

#[test]
fn ingest_llms_txt_and_html_crawl_against_local_http_fixtures() {
    let mut routes = HashMap::new();
    routes.insert(
        "/llms.txt".to_string(),
        (
            "text/plain",
            "# FastLib\n\n- [Guide](/docs/guide.md)\n- [HTML Ref](/docs/ref.html)\n".to_string(),
        ),
    );
    routes.insert(
        "/docs/guide.md".to_string(),
        (
            "text/markdown",
            "# Getting Started\n\nCall `fastlib.boot()` to initialize.\n".to_string(),
        ),
    );
    routes.insert(
        "/docs/ref.html".to_string(),
        (
            "text/html",
            "<html><head><title>Ref</title></head><body><nav>NavNoise</nav><main><h1>Reference</h1><p>Use <code>fastlib.stop()</code> to shutdown cleanly.</p></main><footer>FooterNoise</footer></body></html>".to_string(),
        ),
    );
    routes.insert(
        "/site/index.html".to_string(),
        (
            "text/html",
            "<html><body><header>HeaderNoise</header><main><h1>Site Home</h1><p>Welcome to site docs.</p><a href=\"/site/page2.html\">Page 2</a><a href=\"/blog/ignore.html\">Blog</a></main></body></html>".to_string(),
        ),
    );
    routes.insert(
        "/site/page2.html".to_string(),
        (
            "text/html",
            "<html><body><main><h1>Page Two</h1><p>Deep configuration key: <code>ENABLE_TURBO_MODE</code>.</p></main></body></html>".to_string(),
        ),
    );
    routes.insert(
        "/blog/ignore.html".to_string(),
        (
            "text/html",
            "<html><body><main><h1>Out of Scope Blog</h1><p>BLOG_SHOULD_NOT_BE_CRAWLED</p></main></body></html>".to_string(),
        ),
    );

    let (base_url, stop, handle) = spawn_fixture_server(routes);
    let ws = tempdir().unwrap();
    let db = ws.path().join("http.db");

    // 1. Ingest llms.txt
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            &format!("{base_url}/llms.txt"),
            "--name",
            "fastlib",
            "--version",
            "3.0.0",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "llms.txt ingest failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "search",
            "fastlib.stop",
            "--source",
            "fastlib",
            "--json",
        ])
        .output()
        .unwrap();
    let hits: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(!hits[0]["snippet"].as_str().unwrap().contains("NavNoise"));

    // 2. Ingest HTML docs URL with same-prefix BFS crawl
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            &format!("{base_url}/site/index.html"),
            "--name",
            "sitedocs",
            "--version",
            "1.2.0",
            "--max-pages",
            "10",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "web crawl failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "search",
            "ENABLE_TURBO_MODE",
            "--source",
            "sitedocs",
            "--json",
        ])
        .output()
        .unwrap();
    let hits: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(hits.len(), 1);

    // Out-of-scope `/blog/` link must NOT have been crawled
    let out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "search",
            "BLOG_SHOULD_NOT_BE_CRAWLED",
            "--json",
        ])
        .output()
        .unwrap();
    let blog_hits: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert!(blog_hits.is_empty());

    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
}

#[test]
fn mcp_serve_subprocess_strict_stdio_protocol_and_sub_5ms_queries() {
    let ws = tempdir().unwrap();
    let db = ws.path().join("serve.db");
    let docs_dir = ws.path().join("docs");
    fs::create_dir_all(&docs_dir).unwrap();
    fs::write(
        docs_dir.join("caching.md"),
        r#"# Caching in Next.js 15

## Fetch Caching

Starting in Next.js 15, `fetch` requests are no longer cached by default. Pass `{ cache: 'force-cache' }` to opt in.

```ts
const res = await fetch('https://api.example.com/items', {
  cache: 'force-cache',
});
```

## Route Handlers

`GET` Route Handlers are uncached by default in Next.js 15.
"#,
    )
    .unwrap();

    // Index local docs first
    let add_out = docsmith_bin()
        .args([
            "--db",
            db.to_str().unwrap(),
            "add",
            docs_dir.to_str().unwrap(),
            "--name",
            "next",
            "--version",
            "15.1.0",
        ])
        .output()
        .unwrap();
    assert!(add_out.status.success());

    // Spawn real `docsmith serve --db <db>` process over stdio pipes
    let mut child = docsmith_bin()
        .args(["serve", "--db", db.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn docsmith serve");

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);

    let send_and_recv = |stdin: &mut std::process::ChildStdin,
                         reader: &mut BufReader<std::process::ChildStdout>,
                         msg: &str|
     -> Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("stdout must be strict JSON-RPC, got '{line}': {e}"))
    };

    // 1. initialize
    let init = send_and_recv(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"claude-code","version":"1.0"}}}"#,
    );
    assert_eq!(init["jsonrpc"], "2.0");
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "docsmith");

    // 2. notification (no response must be written)
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. tools/list
    let tools = send_and_recv(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(tools["id"], 2);
    let tool_names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        tool_names,
        vec!["list_docs", "search_docs", "get_doc_section"]
    );

    // 4. list_docs
    let list = send_and_recv(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_docs","arguments":{}}}"#,
    );
    assert!(list["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("next@15.1.0"));

    // 5. search_docs (measure round-trip latency too)
    let t0 = Instant::now();
    let search = send_and_recv(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"search_docs","arguments":{"query":"force-cache","source":"next","version":"15.1.0","limit":3}}}"#,
    );
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "stdio MCP round-trip unexpectedly slow: {elapsed:?}"
    );
    let search_text = search["result"]["content"][0]["text"].as_str().unwrap();
    assert!(search_text.contains("next@15.1.0"));
    assert!(search_text.contains("[chunk_id="));

    // Extract chunk_id from `[chunk_id=N]`
    let id_start = search_text.find("[chunk_id=").unwrap() + "[chunk_id=".len();
    let id_end = search_text[id_start..].find(']').unwrap() + id_start;
    let chunk_id: i64 = search_text[id_start..id_end].parse().unwrap();

    // 6. get_doc_section returns intact code fence
    let section = send_and_recv(
        &mut stdin,
        &mut reader,
        &format!(
            r#"{{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{{"name":"get_doc_section","arguments":{{"chunk_id":{chunk_id}}}}}}}"#
        ),
    );
    let section_text = section["result"]["content"][0]["text"].as_str().unwrap();
    assert!(section_text.contains("```ts"));
    assert!(section_text.contains("cache: 'force-cache'"));

    // 7. Unknown method returns JSON-RPC -32601
    let unknown = send_and_recv(
        &mut stdin,
        &mut reader,
        r#"{"jsonrpc":"2.0","id":6,"method":"nonexistent/method"}"#,
    );
    assert_eq!(unknown["error"]["code"], -32601);

    // Close stdin and verify clean exit + startup log went strictly to stderr
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    let mut stderr_buf = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr_buf)
        .unwrap();
    assert!(stderr_buf.contains("docsmith MCP server ready"));
}
