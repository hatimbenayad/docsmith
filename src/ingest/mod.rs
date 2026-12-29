pub mod llms_txt;
pub mod local;
pub mod web;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use reqwest::blocking::Client;
use url::Url;

use crate::store::RawDocument;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubSpec {
    pub owner: String,
    pub repo: String,
    pub git_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    Local(PathBuf),
    LlmsTxt(String),
    GitHub(GitHubSpec),
    Web(String),
}

#[derive(Debug, Clone)]
pub struct IngestResult {
    pub name: String,
    pub version: String,
    pub source_type: String,
    pub origin: String,
    pub docs: Vec<RawDocument>,
}

pub fn build_http_client() -> Result<Client> {
    let client = Client::builder()
        .user_agent(concat!(
            "docsmith/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/hatimbenayad/docsmith)"
        ))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?;
    Ok(client)
}

/// Classifies a user-supplied source string into one of the 4 supported source types.
pub fn classify_source(source: &str) -> Result<SourceKind> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        bail!("source cannot be empty");
    }

    // 1. Existing local path or explicit filesystem path syntax.
    let as_path = Path::new(trimmed);
    if as_path.exists() || looks_like_local_path(trimmed) {
        return Ok(SourceKind::Local(as_path.to_path_buf()));
    }

    // 2. HTTP(S) URLs: llms.txt, GitHub repo URL, or general HTML docs URL.
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let url = Url::parse(trimmed)?;
        let path_lower = url.path().to_ascii_lowercase();
        if path_lower.ends_with("/llms.txt")
            || path_lower.ends_with("/llms-full.txt")
            || path_lower == "llms.txt"
            || path_lower == "llms-full.txt"
        {
            return Ok(SourceKind::LlmsTxt(trimmed.to_string()));
        }

        if let Some(host) = url.host_str() {
            let host_lower = host.to_ascii_lowercase();
            if host_lower == "github.com" || host_lower == "www.github.com" {
                if let Some(spec) = parse_github_url(&url) {
                    return Ok(SourceKind::GitHub(spec));
                }
            }
        }

        return Ok(SourceKind::Web(trimmed.to_string()));
    }

    // 3. GitHub shorthand: `owner/repo` or `owner/repo@ref`.
    if let Some(spec) = parse_github_shorthand(trimmed) {
        return Ok(SourceKind::GitHub(spec));
    }

    bail!(
        "could not classify source '{}'. Expected one of:\n  \
         - Local file or directory (e.g. ./docs, ./README.md)\n  \
         - llms.txt / llms-full.txt URL (e.g. https://hono.dev/llms.txt)\n  \
         - GitHub repository (e.g. tokio-rs/axum@axum-v0.8.0 or https://github.com/owner/repo)\n  \
         - HTML docs URL (e.g. https://docs.example.com/)",
        trimmed
    )
}

/// Fetches and normalizes Markdown documents from any supported source.
pub fn ingest_source(
    source: &str,
    name_override: Option<&str>,
    version_override: Option<&str>,
    max_pages: usize,
) -> Result<IngestResult> {
    let kind = classify_source(source)?;
    let max_pages = max_pages.max(1);

    match kind {
        SourceKind::Local(path) => {
            let docs = local::ingest_local(&path)?;
            let name = name_override
                .map(str::to_string)
                .unwrap_or_else(|| infer_name_from_path(&path));
            let version = version_override
                .map(str::to_string)
                .unwrap_or_else(|| "local".to_string());
            Ok(IngestResult {
                name,
                version,
                source_type: "local".to_string(),
                origin: path.to_string_lossy().into_owned(),
                docs,
            })
        }
        SourceKind::LlmsTxt(url) => {
            let client = build_http_client()?;
            let docs = llms_txt::ingest_llms_txt(&client, &url, max_pages)?;
            let name = name_override
                .map(str::to_string)
                .unwrap_or_else(|| infer_name_from_url(&url));
            let version = version_override
                .map(str::to_string)
                .unwrap_or_else(|| "latest".to_string());
            Ok(IngestResult {
                name,
                version,
                source_type: "llms_txt".to_string(),
                origin: url,
                docs,
            })
        }
        SourceKind::GitHub(spec) => {
            let client = build_http_client()?;
            let docs = web::ingest_github_repo(&client, &spec, max_pages)?;
            let name = name_override
                .map(str::to_string)
                .unwrap_or_else(|| spec.repo.clone());
            let version = version_override
                .map(str::to_string)
                .or_else(|| spec.git_ref.clone())
                .unwrap_or_else(|| "latest".to_string());
            let origin = match &spec.git_ref {
                Some(r) => format!("https://github.com/{}/{}@{}", spec.owner, spec.repo, r),
                None => format!("https://github.com/{}/{}", spec.owner, spec.repo),
            };
            Ok(IngestResult {
                name,
                version,
                source_type: "github".to_string(),
                origin,
                docs,
            })
        }
        SourceKind::Web(url) => {
            let client = build_http_client()?;
            let docs = web::crawl_web_docs(&client, &url, max_pages)?;
            let name = name_override
                .map(str::to_string)
                .unwrap_or_else(|| infer_name_from_url(&url));
            let version = version_override
                .map(str::to_string)
                .unwrap_or_else(|| "latest".to_string());
            Ok(IngestResult {
                name,
                version,
                source_type: "web".to_string(),
                origin: url,
                docs,
            })
        }
    }
}

fn looks_like_local_path(s: &str) -> bool {
    if s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with(".\\")
        || s.starts_with("..\\")
        || s.starts_with('/')
        || s.starts_with('\\')
        || s == "."
        || s == ".."
    {
        return true;
    }
    // Windows drive letter like `C:\foo` or `D:/foo`
    let bytes = s.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    // Explicit markdown/text file extension without URL scheme
    let lower = s.to_ascii_lowercase();
    !s.contains("://")
        && (lower.ends_with(".md")
            || lower.ends_with(".mdx")
            || lower.ends_with(".markdown")
            || lower.ends_with(".txt"))
}

fn parse_github_url(url: &Url) -> Option<GitHubSpec> {
    let segs: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[0].to_string();
    let repo = segs[1].trim_end_matches(".git").to_string();
    if !is_valid_gh_segment(&owner) || !is_valid_gh_segment(&repo) {
        return None;
    }

    // Handle `https://github.com/owner/repo/tree/<ref>`
    let git_ref = if segs.len() >= 4 && segs[2] == "tree" {
        Some(segs[3..].join("/"))
    } else {
        None
    };

    Some(GitHubSpec {
        owner,
        repo,
        git_ref,
    })
}

fn parse_github_shorthand(s: &str) -> Option<GitHubSpec> {
    if s.contains("://") || s.contains('\\') || s.contains(' ') {
        return None;
    }
    let (repo_part, git_ref) = match s.split_once('@') {
        Some((left, right)) if !right.is_empty() => (left, Some(right.to_string())),
        Some(_) => return None,
        None => (s, None),
    };
    let mut parts = repo_part.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let repo = repo.trim_end_matches(".git");
    if !is_valid_gh_segment(owner) || !is_valid_gh_segment(repo) {
        return None;
    }
    Some(GitHubSpec {
        owner: owner.to_string(),
        repo: repo.to_string(),
        git_ref,
    })
}

fn is_valid_gh_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && seg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

pub fn infer_name_from_path(path: &Path) -> String {
    let candidate = path
        .canonicalize()
        .ok()
        .and_then(|p| {
            if p.is_file() {
                p.file_stem().map(|s| s.to_string_lossy().into_owned())
            } else {
                p.file_name().map(|s| s.to_string_lossy().into_owned())
            }
        })
        .or_else(|| {
            path.file_stem()
                .or_else(|| path.file_name())
                .map(|s| s.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "local-docs".to_string());

    sanitize_name(&candidate)
}

pub fn infer_name_from_url(raw: &str) -> String {
    let Ok(url) = Url::parse(raw) else {
        return "docs".to_string();
    };
    let host = url.host_str().unwrap_or("docs").to_ascii_lowercase();
    let trimmed = host.strip_prefix("www.").unwrap_or(&host);
    let trimmed = trimmed.strip_prefix("docs.").unwrap_or(trimmed);

    let first_label = trimmed.split('.').next().unwrap_or("docs");
    sanitize_name(first_label)
}

fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    if cleaned.is_empty() {
        "docs".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_all_four_source_types() {
        assert!(matches!(
            classify_source("./docs").unwrap(),
            SourceKind::Local(_)
        ));
        assert!(matches!(
            classify_source("https://hono.dev/llms.txt").unwrap(),
            SourceKind::LlmsTxt(_)
        ));
        assert!(matches!(
            classify_source("https://example.com/llms-full.txt").unwrap(),
            SourceKind::LlmsTxt(_)
        ));
        assert_eq!(
            classify_source("tokio-rs/axum@axum-v0.8.0").unwrap(),
            SourceKind::GitHub(GitHubSpec {
                owner: "tokio-rs".into(),
                repo: "axum".into(),
                git_ref: Some("axum-v0.8.0".into()),
            })
        );
        assert_eq!(
            classify_source("https://github.com/tokio-rs/axum/tree/v0.8.0").unwrap(),
            SourceKind::GitHub(GitHubSpec {
                owner: "tokio-rs".into(),
                repo: "axum".into(),
                git_ref: Some("v0.8.0".into()),
            })
        );
        assert!(matches!(
            classify_source("https://docs.rs/axum/latest/axum/").unwrap(),
            SourceKind::Web(_)
        ));
    }
}
