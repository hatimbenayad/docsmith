use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use regex::Regex;
use reqwest::blocking::Client;
use url::Url;

use crate::ingest::web::html_to_markdown;
use crate::store::RawDocument;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmsLink {
    pub title: String,
    pub url: String,
}

/// Fetches an `llms.txt` or `llms-full.txt` URL and returns normalized Markdown documents.
///
/// - For `llms-full.txt` (or inline full-content files without external links), splits/indexes the
///   content directly with zero extra HTTP calls.
/// - For `llms.txt` index files, parses `[Title](url)` links and fetches linked Markdown/HTML pages
///   up to `max_pages`.
pub fn ingest_llms_txt(
    client: &Client,
    source_url: &str,
    max_pages: usize,
) -> Result<Vec<RawDocument>> {
    let base_url =
        Url::parse(source_url).with_context(|| format!("invalid llms.txt URL: {source_url}"))?;

    let resp = client
        .get(base_url.clone())
        .send()
        .with_context(|| format!("failed to fetch {source_url}"))?;
    if !resp.status().is_success() {
        bail!("HTTP {} fetching {}", resp.status(), source_url);
    }
    let body = resp
        .text()
        .with_context(|| format!("failed to read response body from {source_url}"))?;

    let is_full_file = base_url
        .path()
        .to_ascii_lowercase()
        .ends_with("llms-full.txt");

    let links = extract_llms_links(&body, &base_url);

    // If this is `llms-full.txt` (or has no linked docs), index the body directly.
    if is_full_file || links.is_empty() {
        return Ok(split_llms_full_document(source_url, &body));
    }

    let mut docs = Vec::new();
    // Always keep the llms.txt index itself so top-level overviews remain searchable.
    docs.push(RawDocument {
        path: source_url.to_string(),
        title: "llms.txt".to_string(),
        markdown: body,
    });

    let limit = max_pages.saturating_sub(1);
    let mut fetched = 0usize;

    for link in links {
        if fetched >= limit {
            break;
        }
        eprintln!("  fetching [{}/{}] {}", fetched + 1, limit, link.url);
        match fetch_linked_doc(client, &link) {
            Ok(Some(doc)) => {
                docs.push(doc);
                fetched += 1;
            }
            Ok(None) => {}
            Err(err) => {
                eprintln!("  warning: skipping {}: {err}", link.url);
            }
        }
    }

    Ok(docs)
}

fn fetch_linked_doc(client: &Client, link: &LlmsLink) -> Result<Option<RawDocument>> {
    let resp = client.get(&link.url).send()?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let raw = resp.text()?;
    if raw.trim().is_empty() {
        return Ok(None);
    }

    let (title, markdown) = if content_type.contains("text/html")
        || raw.trim_start().starts_with("<!DOCTYPE html")
        || raw.trim_start().starts_with("<html")
    {
        let (html_title, md) = html_to_markdown(&raw);
        let resolved_title = if !link.title.is_empty() {
            link.title.clone()
        } else {
            html_title.unwrap_or_else(|| link.url.clone())
        };
        (resolved_title, md)
    } else {
        let resolved_title = if !link.title.is_empty() {
            link.title.clone()
        } else {
            link.url.clone()
        };
        (resolved_title, raw)
    };

    if markdown.trim().is_empty() {
        return Ok(None);
    }

    Ok(Some(RawDocument {
        path: link.url.clone(),
        title,
        markdown,
    }))
}

/// Parses Markdown links `[Title](url)` in an `llms.txt` file and resolves them against `base_url`.
pub fn extract_llms_links(content: &str, base_url: &Url) -> Vec<LlmsLink> {
    let link_re = Regex::new(r"\[([^\]]+)\]\(([^)\s]+)(?:\s+[^)]*)?\)").expect("valid regex");
    let mut seen = HashSet::new();
    let mut links = Vec::new();

    for cap in link_re.captures_iter(content) {
        let title = cap[1].trim().to_string();
        let raw_href = cap[2].trim().trim_matches('<').trim_matches('>');
        if raw_href.starts_with('#')
            || raw_href.starts_with("mailto:")
            || raw_href.starts_with("javascript:")
        {
            continue;
        }
        let Ok(mut resolved) = base_url.join(raw_href) else {
            continue;
        };
        resolved.set_fragment(None);
        if resolved.scheme() != "http" && resolved.scheme() != "https" {
            continue;
        }
        if resolved.as_str() == base_url.as_str() {
            continue;
        }
        if is_binary_asset_url(&resolved) {
            continue;
        }
        let url_str = resolved.to_string();
        if seen.insert(url_str.clone()) {
            links.push(LlmsLink {
                title,
                url: url_str,
            });
        }
    }

    links
}

/// Splits an `llms-full.txt` bundle into logical documents when concatenated by top-level `# ` pages,
/// or returns a single document when it represents a single cohesive file.
pub fn split_llms_full_document(source_url: &str, body: &str) -> Vec<RawDocument> {
    let normalized = body.replace("\r\n", "\n");
    // Some llms-full.txt files delimit documents with `\n---\n# Title` or multiple `# Title` blocks.
    // Treating the entire bundle as a single document lets chunker.rs cleanly split every `#`/`##`/`###`
    // heading with intact code blocks and accurate breadcrumbs while preserving incremental hash tracking!
    vec![RawDocument {
        path: source_url.to_string(),
        title: "llms-full.txt".to_string(),
        markdown: normalized,
    }]
}

fn is_binary_asset_url(url: &Url) -> bool {
    let lower = url.path().to_ascii_lowercase();
    const SKIP_EXTS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".pdf", ".zip", ".tar", ".gz",
        ".mp4", ".mp3", ".wav", ".woff", ".woff2", ".ttf", ".eot", ".css", ".js",
    ];
    SKIP_EXTS.iter().any(|ext| lower.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_resolves_llms_txt_links() {
        let sample = r#"
# Hono

> Fast, lightweight web framework

## Docs

- [Getting Started](/docs/getting-started.md): Quickstart guide
- [Routing](https://hono.dev/docs/api/routing.md#params): Routing API
- [Logo](https://hono.dev/logo.png): Should be ignored
- [Duplicate](/docs/getting-started.md): Deduplicated
"#;
        let base = Url::parse("https://hono.dev/llms.txt").unwrap();
        let links = extract_llms_links(sample, &base);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].title, "Getting Started");
        assert_eq!(links[0].url, "https://hono.dev/docs/getting-started.md");
        assert_eq!(links[1].title, "Routing");
        assert_eq!(links[1].url, "https://hono.dev/docs/api/routing.md");
    }
}
