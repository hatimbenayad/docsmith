use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::Path;

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use reqwest::blocking::Client;
use scraper::{ElementRef, Html, Node, Selector};
use tar::Archive;
use url::Url;

use crate::ingest::local::is_supported_doc_file;
use crate::ingest::GitHubSpec;
use crate::store::RawDocument;

/// Fetches `README*` and `docs/` Markdown files from a public GitHub repository archive
/// without requiring an API token (optionally uses `GITHUB_TOKEN` when present).
pub fn ingest_github_repo(
    client: &Client,
    spec: &GitHubSpec,
    max_pages: usize,
) -> Result<Vec<RawDocument>> {
    let candidate_urls = build_github_archive_urls(spec);
    let token = std::env::var("GITHUB_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty());

    let mut archive_bytes: Option<Vec<u8>> = None;
    let mut last_err = String::new();

    for url in &candidate_urls {
        let mut req = client.get(url);
        if let Some(ref tok) = token {
            req = req.bearer_auth(tok);
        }
        match req.send() {
            Ok(resp) if resp.status().is_success() => {
                let bytes = resp.bytes().context("failed to download GitHub archive")?;
                archive_bytes = Some(bytes.to_vec());
                break;
            }
            Ok(resp) => {
                last_err = format!("HTTP {} for {}", resp.status(), url);
            }
            Err(err) => {
                last_err = format!("{err} ({url})");
            }
        }
    }

    let Some(bytes) = archive_bytes else {
        bail!(
            "failed to download GitHub archive for {}/{} (ref: {:?}): {}",
            spec.owner,
            spec.repo,
            spec.git_ref,
            last_err
        );
    };

    extract_docs_from_tar_gz(&bytes, max_pages)
}

fn build_github_archive_urls(spec: &GitHubSpec) -> Vec<String> {
    let owner = &spec.owner;
    let repo = &spec.repo;
    match &spec.git_ref {
        Some(git_ref) => {
            let mut urls = vec![format!(
                "https://codeload.github.com/{owner}/{repo}/tar.gz/refs/tags/{git_ref}"
            )];
            if !git_ref.starts_with('v') {
                urls.push(format!(
                    "https://codeload.github.com/{owner}/{repo}/tar.gz/refs/tags/v{git_ref}"
                ));
            }
            urls.push(format!(
                "https://codeload.github.com/{owner}/{repo}/tar.gz/refs/heads/{git_ref}"
            ));
            urls.push(format!(
                "https://codeload.github.com/{owner}/{repo}/tar.gz/{git_ref}"
            ));
            urls
        }
        None => vec![
            format!("https://github.com/{owner}/{repo}/archive/HEAD.tar.gz"),
            format!("https://codeload.github.com/{owner}/{repo}/tar.gz/refs/heads/main"),
            format!("https://codeload.github.com/{owner}/{repo}/tar.gz/refs/heads/master"),
        ],
    }
}

/// Extracts README and docs Markdown files from a gzipped GitHub repository tarball.
pub fn extract_docs_from_tar_gz(bytes: &[u8], max_pages: usize) -> Result<Vec<RawDocument>> {
    let gz = GzDecoder::new(bytes);
    let mut archive = Archive::new(gz);

    let mut primary: Vec<RawDocument> = Vec::new();
    let mut fallback_root_md: Vec<RawDocument> = Vec::new();

    for entry in archive.entries().context("failed to read tar entries")? {
        let mut entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        if !entry.header().entry_type().is_file() {
            continue;
        }
        // Skip very large non-doc files (> 2 MB).
        if entry.size() > 2 * 1024 * 1024 {
            continue;
        }

        let Ok(raw_path) = entry.path() else {
            continue;
        };
        // Strip leading `<repo>-<ref>/` directory component.
        let mut comps = raw_path.components();
        let _ = comps.next();
        let rel_path = comps.as_path();
        if !is_supported_doc_file(rel_path) {
            continue;
        }

        let rel_str = rel_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let lower = rel_str.to_ascii_lowercase();

        let is_root_readme = !lower.contains('/') && lower.starts_with("readme.");
        let is_docs_tree = lower.starts_with("docs/")
            || lower.starts_with("doc/")
            || lower.starts_with("documentation/")
            || lower.starts_with("guides/")
            || lower.starts_with("book/src/");
        let is_root_markdown = !lower.contains('/')
            && !lower.starts_with("license")
            && !lower.starts_with("code_of_conduct");

        if !is_root_readme && !is_docs_tree && !is_root_markdown {
            continue;
        }

        let mut content = String::new();
        if entry.read_to_string(&mut content).is_err() || content.trim().is_empty() {
            continue;
        }

        let title = Path::new(&rel_str)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| rel_str.clone());

        let doc = RawDocument {
            path: rel_str,
            title,
            markdown: content,
        };

        if is_root_readme || is_docs_tree {
            primary.push(doc);
        } else {
            fallback_root_md.push(doc);
        }
    }

    // Prioritize root README first, then sorted docs/ files, then other root markdown files.
    primary.sort_by(|a, b| {
        let a_readme = !a.path.contains('/') && a.path.to_ascii_lowercase().starts_with("readme");
        let b_readme = !b.path.contains('/') && b.path.to_ascii_lowercase().starts_with("readme");
        b_readme.cmp(&a_readme).then_with(|| a.path.cmp(&b.path))
    });
    fallback_root_md.sort_by(|a, b| a.path.cmp(&b.path));

    let mut docs = primary;
    if docs.len() < max_pages {
        let remaining = max_pages - docs.len();
        docs.extend(fallback_root_md.into_iter().take(remaining));
    }
    docs.truncate(max_pages);

    if docs.is_empty() {
        bail!("no README or docs/ Markdown files found in repository archive");
    }

    Ok(docs)
}

/// Lightweight same-origin BFS crawler for HTML documentation sites, capped at `max_pages`.
pub fn crawl_web_docs(
    client: &Client,
    start_url: &str,
    max_pages: usize,
) -> Result<Vec<RawDocument>> {
    let start = Url::parse(start_url).with_context(|| format!("invalid URL: {start_url}"))?;
    let origin = start.origin();
    let scope_prefix = compute_scope_prefix(&start);

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<Url> = VecDeque::new();
    let mut docs: Vec<RawDocument> = Vec::new();

    let mut initial = start.clone();
    initial.set_fragment(None);
    visited.insert(canonical_url_key(&initial));
    queue.push_back(initial);

    while let Some(url) = queue.pop_front() {
        if docs.len() >= max_pages {
            break;
        }
        eprintln!("  crawling [{}/{}] {}", docs.len() + 1, max_pages, url);

        let resp = match client.get(url.clone()).send() {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                eprintln!("  warning: HTTP {} for {}", r.status(), url);
                continue;
            }
            Err(err) => {
                eprintln!("  warning: failed to fetch {}: {err}", url);
                continue;
            }
        };

        let final_url = resp.url().clone();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let body = match resp.text() {
            Ok(t) => t,
            Err(_) => continue,
        };

        if content_type.contains("text/markdown") || content_type.contains("text/plain") {
            if !body.trim().is_empty() {
                docs.push(RawDocument {
                    path: final_url.to_string(),
                    title: url_title_fallback(&final_url),
                    markdown: body,
                });
            }
            continue;
        }

        if !content_type.is_empty() && !content_type.contains("text/html") {
            continue;
        }

        // Enqueue same-origin documentation links before discarding HTML DOM.
        for link in extract_same_origin_links(&body, &final_url, &origin, &scope_prefix) {
            let key = canonical_url_key(&link);
            if visited.insert(key) {
                queue.push_back(link);
            }
        }

        let (title, markdown) = html_to_markdown(&body);
        if !markdown.trim().is_empty() {
            docs.push(RawDocument {
                path: final_url.to_string(),
                title: title.unwrap_or_else(|| url_title_fallback(&final_url)),
                markdown,
            });
        }
    }

    if docs.is_empty() {
        bail!("could not extract any documentation content from {start_url}");
    }

    Ok(docs)
}

fn compute_scope_prefix(url: &Url) -> String {
    let path = url.path();
    if path.is_empty() || path == "/" {
        return "/".to_string();
    }
    if path.ends_with('/') {
        return path.to_string();
    }
    match path.rsplit_once('/') {
        Some(("", _)) => "/".to_string(),
        Some((dir, _)) => format!("{dir}/"),
        None => "/".to_string(),
    }
}

fn canonical_url_key(url: &Url) -> String {
    let mut cleaned = url.clone();
    cleaned.set_fragment(None);
    cleaned.set_query(None);
    let mut s = cleaned.to_string();
    if s.ends_with('/') && cleaned.path() != "/" {
        s.pop();
    }
    s
}

fn extract_same_origin_links(
    html: &str,
    base: &Url,
    origin: &url::Origin,
    scope_prefix: &str,
) -> Vec<Url> {
    let document = Html::parse_document(html);
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut out = Vec::new();

    for el in document.select(&selector) {
        let Some(href) = el.value().attr("href") else {
            continue;
        };
        let href = href.trim();
        if href.is_empty()
            || href.starts_with('#')
            || href.starts_with("mailto:")
            || href.starts_with("javascript:")
            || href.starts_with("tel:")
        {
            continue;
        }
        let Ok(mut resolved) = base.join(href) else {
            continue;
        };
        resolved.set_fragment(None);
        resolved.set_query(None);

        if resolved.origin() != *origin {
            continue;
        }
        if !resolved.path().starts_with(scope_prefix) {
            continue;
        }
        if is_non_html_asset(&resolved) {
            continue;
        }
        out.push(resolved);
    }

    out
}

fn is_non_html_asset(url: &Url) -> bool {
    let lower = url.path().to_ascii_lowercase();
    const SKIP: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".pdf", ".zip", ".tar", ".gz",
        ".css", ".js", ".mjs", ".json", ".xml", ".rss", ".atom", ".mp4", ".mp3", ".woff", ".woff2",
        ".ttf",
    ];
    SKIP.iter().any(|ext| lower.ends_with(ext))
}

fn url_title_fallback(url: &Url) -> String {
    url.path_segments()
        .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
        .map(|s| {
            s.trim_end_matches(".html")
                .trim_end_matches(".md")
                .to_string()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| url.host_str().unwrap_or("Document").to_string())
}

/// Converts an HTML documentation page into clean Markdown, stripping navigation, header, footer,
/// sidebar, script, and style boilerplate while preserving headings, lists, tables, and code fences.
pub fn html_to_markdown(html: &str) -> (Option<String>, String) {
    let document = Html::parse_document(html);

    let title = Selector::parse("title")
        .ok()
        .and_then(|sel| document.select(&sel).next())
        .map(|el| normalize_inline_ws(&el.text().collect::<String>()))
        .filter(|s| !s.is_empty());

    // Pick the most focused content root available.
    const ROOT_SELECTORS: &[&str] = &[
        "main",
        "article",
        "[role=\"main\"]",
        ".markdown-body",
        ".docs-content",
        ".doc-content",
        "#content",
        "body",
    ];

    let root = ROOT_SELECTORS.iter().find_map(|sel_str| {
        Selector::parse(sel_str)
            .ok()
            .and_then(|sel| document.select(&sel).next())
    });

    let mut buf = String::new();
    if let Some(root_el) = root {
        render_element_children(root_el, &mut buf, 0);
    }

    let cleaned = collapse_blank_lines(&buf);
    (title, cleaned)
}

fn should_skip_element(el: ElementRef<'_>) -> bool {
    let tag = el.value().name();
    if matches!(
        tag,
        "nav"
            | "header"
            | "footer"
            | "aside"
            | "script"
            | "style"
            | "noscript"
            | "iframe"
            | "svg"
            | "template"
            | "form"
            | "button"
            | "input"
            | "select"
    ) {
        return true;
    }

    if el.value().attr("aria-hidden") == Some("true") {
        return true;
    }
    if let Some(role) = el.value().attr("role") {
        if matches!(
            role,
            "navigation" | "banner" | "contentinfo" | "search" | "complementary"
        ) {
            return true;
        }
    }
    false
}

fn render_element_children(parent: ElementRef<'_>, out: &mut String, list_depth: usize) {
    for child in parent.children() {
        match child.value() {
            Node::Text(text) => {
                let s = normalize_inline_ws(text);
                if !s.is_empty() {
                    if needs_space_before(out, &s) {
                        out.push(' ');
                    }
                    out.push_str(&s);
                }
            }
            Node::Element(_) => {
                if let Some(el) = ElementRef::wrap(child) {
                    render_element(el, out, list_depth);
                }
            }
            _ => {}
        }
    }
}

fn render_element(el: ElementRef<'_>, out: &mut String, list_depth: usize) {
    if should_skip_element(el) {
        return;
    }

    let tag = el.value().name();
    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = tag[1..].parse::<usize>().unwrap_or(2);
            let text = clean_heading_text(&collect_plain_text(el));
            if !text.is_empty() {
                ensure_blank_line(out);
                for _ in 0..level {
                    out.push('#');
                }
                out.push(' ');
                out.push_str(&text);
                out.push_str("\n\n");
            }
        }
        "pre" => {
            let (lang, code) = extract_pre_code(el);
            let code_trimmed = code.trim_matches('\n');
            if !code_trimmed.is_empty() {
                ensure_blank_line(out);
                out.push_str("```");
                out.push_str(&lang);
                out.push('\n');
                out.push_str(code_trimmed);
                out.push_str("\n```\n\n");
            }
        }
        "code" => {
            let text = el.text().collect::<String>();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                if needs_space_before(out, "`") {
                    out.push(' ');
                }
                if trimmed.contains('`') {
                    out.push_str("`` ");
                    out.push_str(trimmed);
                    out.push_str(" ``");
                } else {
                    out.push('`');
                    out.push_str(trimmed);
                    out.push('`');
                }
            }
        }
        "p" => {
            ensure_blank_line(out);
            render_element_children(el, out, list_depth);
            ensure_blank_line(out);
        }
        "br" => {
            out.push('\n');
        }
        "hr" => {
            ensure_blank_line(out);
            out.push_str("---\n\n");
        }
        "blockquote" => {
            let mut inner = String::new();
            render_element_children(el, &mut inner, list_depth);
            let trimmed = collapse_blank_lines(&inner);
            if !trimmed.is_empty() {
                ensure_blank_line(out);
                for line in trimmed.lines() {
                    out.push_str("> ");
                    out.push_str(line);
                    out.push('\n');
                }
                out.push('\n');
            }
        }
        "ul" | "ol" => {
            let ordered = tag == "ol";
            if list_depth == 0 {
                ensure_blank_line(out);
            } else if !out.ends_with('\n') {
                out.push('\n');
            }
            let mut idx = 1usize;
            for child in el.children() {
                if let Some(li) = ElementRef::wrap(child) {
                    if li.value().name() == "li" {
                        let indent = "  ".repeat(list_depth);
                        out.push_str(&indent);
                        if ordered {
                            out.push_str(&format!("{idx}. "));
                            idx += 1;
                        } else {
                            out.push_str("- ");
                        }
                        let mut item_buf = String::new();
                        render_element_children(li, &mut item_buf, list_depth + 1);
                        let item_clean = item_buf.trim();
                        out.push_str(item_clean);
                        out.push('\n');
                    }
                }
            }
            if list_depth == 0 {
                out.push('\n');
            }
        }
        "table" => {
            render_table(el, out);
        }
        "strong" | "b" => {
            let mut inner = String::new();
            render_element_children(el, &mut inner, list_depth);
            let inner = inner.trim();
            if !inner.is_empty() {
                if needs_space_before(out, "*") {
                    out.push(' ');
                }
                out.push_str("**");
                out.push_str(inner);
                out.push_str("**");
            }
        }
        "em" | "i" => {
            let mut inner = String::new();
            render_element_children(el, &mut inner, list_depth);
            let inner = inner.trim();
            if !inner.is_empty() {
                if needs_space_before(out, "*") {
                    out.push(' ');
                }
                out.push('*');
                out.push_str(inner);
                out.push('*');
            }
        }
        "a" => {
            let mut inner = String::new();
            render_element_children(el, &mut inner, list_depth);
            let text = clean_heading_text(inner.trim());
            if !text.is_empty() {
                if needs_space_before(out, &text) {
                    out.push(' ');
                }
                out.push_str(&text);
            }
        }
        "div" | "section" | "main" | "article" | "dl" | "dt" | "dd" => {
            ensure_newline(out);
            render_element_children(el, out, list_depth);
            ensure_newline(out);
        }
        _ => {
            render_element_children(el, out, list_depth);
        }
    }
}

fn render_table(table: ElementRef<'_>, out: &mut String) {
    let Ok(tr_sel) = Selector::parse("tr") else {
        return;
    };
    let Ok(cell_sel) = Selector::parse("th, td") else {
        return;
    };

    let mut rows: Vec<Vec<String>> = Vec::new();
    for tr in table.select(&tr_sel) {
        let cells: Vec<String> = tr
            .select(&cell_sel)
            .map(|c| normalize_inline_ws(&c.text().collect::<String>()).replace('|', "\\|"))
            .collect();
        if !cells.is_empty() {
            rows.push(cells);
        }
    }

    if rows.is_empty() {
        return;
    }

    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return;
    }

    ensure_blank_line(out);
    for (row_idx, row) in rows.iter().enumerate() {
        out.push('|');
        for col_idx in 0..cols {
            let cell = row.get(col_idx).map(String::as_str).unwrap_or("");
            out.push(' ');
            out.push_str(cell);
            out.push_str(" |");
        }
        out.push('\n');
        if row_idx == 0 {
            out.push('|');
            for _ in 0..cols {
                out.push_str(" --- |");
            }
            out.push('\n');
        }
    }
    out.push('\n');
}

fn extract_pre_code(pre: ElementRef<'_>) -> (String, String) {
    let mut lang = detect_code_lang(pre);
    if let Ok(code_sel) = Selector::parse("code") {
        if let Some(code_el) = pre.select(&code_sel).next() {
            if lang.is_empty() {
                lang = detect_code_lang(code_el);
            }
            return (lang, code_el.text().collect::<String>());
        }
    }
    (lang, pre.text().collect::<String>())
}

fn detect_code_lang(el: ElementRef<'_>) -> String {
    if let Some(dl) = el
        .value()
        .attr("data-language")
        .or_else(|| el.value().attr("data-lang"))
    {
        let cleaned = sanitize_lang_tag(dl);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    if let Some(classes) = el.value().attr("class") {
        for cls in classes.split_whitespace() {
            if let Some(rest) = cls
                .strip_prefix("language-")
                .or_else(|| cls.strip_prefix("lang-"))
            {
                let cleaned = sanitize_lang_tag(rest);
                if !cleaned.is_empty() {
                    return cleaned;
                }
            }
        }
    }
    String::new()
}

fn sanitize_lang_tag(raw: &str) -> String {
    raw.chars()
        .take_while(|c| {
            c.is_ascii_alphanumeric() || *c == '+' || *c == '#' || *c == '-' || *c == '_'
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

fn collect_plain_text(el: ElementRef<'_>) -> String {
    let mut s = String::new();
    for child in el.children() {
        match child.value() {
            Node::Text(t) => s.push_str(t),
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    if !should_skip_element(child_el) {
                        s.push_str(&collect_plain_text(child_el));
                    }
                }
            }
            _ => {}
        }
    }
    normalize_inline_ws(&s)
}

fn clean_heading_text(s: &str) -> String {
    s.trim()
        .trim_end_matches('#')
        .trim_end_matches('¶')
        .trim_end_matches('§')
        .trim()
        .to_string()
}

fn normalize_inline_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn needs_space_before(out: &str, next: &str) -> bool {
    let Some(last_ch) = out.chars().last() else {
        return false;
    };
    if last_ch.is_whitespace() || matches!(last_ch, '(' | '[' | '{' | '/' | '-') {
        return false;
    }
    let Some(first_next) = next.chars().next() else {
        return false;
    };
    !matches!(
        first_next,
        '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}'
    )
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out_lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    let mut in_fence = false;

    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            blank_run = 0;
            out_lines.push(line);
            continue;
        }
        if in_fence {
            out_lines.push(line);
            continue;
        }
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out_lines.is_empty() {
                out_lines.push("");
            }
        } else {
            blank_run = 0;
            out_lines.push(line.trim_end());
        }
    }

    while out_lines.last().is_some_and(|l| l.is_empty()) {
        out_lines.pop();
    }

    out_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use tar::Builder;

    #[test]
    fn html_to_markdown_strips_boilerplate_and_keeps_code_blocks() {
        let html = r##"
<!doctype html>
<html>
<head>
  <title>Router API</title>
  <style>.nav { color: red; }</style>
</head>
<body>
  <header><nav><a href="/">Home</a><a href="/pricing">Pricing</a></nav></header>
  <aside>Sidebar ads</aside>
  <main>
    <h1>Router API <a href="#router">#</a></h1>
    <p>Create routes using <code>Router::new()</code>.</p>
    <pre><code class="language-rust">let app = Router::new().route("/", get(handler));</code></pre>
    <h2>Options</h2>
    <ul>
      <li>Fast dispatch</li>
      <li>Typed extractors</li>
    </ul>
  </main>
  <footer>Copyright 2026</footer>
  <script>console.log("ignore me");</script>
</body>
</html>
"##;
        let (title, md) = html_to_markdown(html);
        assert_eq!(title.as_deref(), Some("Router API"));
        assert!(!md.contains("Pricing"));
        assert!(!md.contains("Sidebar ads"));
        assert!(!md.contains("Copyright 2026"));
        assert!(!md.contains("console.log"));
        assert!(md.contains("# Router API"));
        assert!(md.contains("`Router::new()`"));
        assert!(md.contains("```rust\nlet app = Router::new().route(\"/\", get(handler));\n```"));
        assert!(md.contains("- Fast dispatch"));
    }

    #[test]
    fn extracts_readme_and_docs_from_tar_gz() {
        let mut tar_buf = Vec::new();
        {
            let gz = GzEncoder::new(&mut tar_buf, Compression::default());
            let mut builder = Builder::new(gz);

            let files = [
                ("repo-main/README.md", "# Demo Repo\nOverview"),
                (
                    "repo-main/docs/getting-started.md",
                    "# Getting Started\nRun it.",
                ),
                ("repo-main/src/main.rs", "fn main() {}"),
                ("repo-main/docs/api.mdx", "# API\nEndpoints."),
            ];

            for (path, content) in files {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_cksum();
                builder
                    .append_data(&mut header, path, content.as_bytes())
                    .unwrap();
            }
            builder.finish().unwrap();
        }

        let docs = extract_docs_from_tar_gz(&tar_buf, 10).unwrap();
        let paths: Vec<_> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["README.md", "docs/api.mdx", "docs/getting-started.md"]
        );
    }
}
