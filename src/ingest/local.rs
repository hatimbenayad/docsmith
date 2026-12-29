use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use walkdir::{DirEntry, WalkDir};

use crate::store::RawDocument;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".docsmith",
    ".hg",
    ".svn",
    ".next",
    ".nuxt",
    ".venv",
    ".cache",
    "node_modules",
    "target",
    "dist",
    "build",
    "venv",
    "__pycache__",
    "vendor",
];

pub fn ingest_local(path: &Path) -> Result<Vec<RawDocument>> {
    if !path.exists() {
        bail!("local path does not exist: {}", path.display());
    }

    if path.is_file() {
        let doc = read_doc_file(path, path.parent().unwrap_or(Path::new(".")))?;
        return Ok(vec![doc]);
    }

    let mut files = Vec::new();
    for entry in WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e))
    {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                eprintln!("warning: skipping unreadable entry: {err}");
                continue;
            }
        };
        if entry.file_type().is_file() && is_supported_doc_file(entry.path()) {
            files.push(entry.into_path());
        }
    }

    files.sort();

    let mut docs = Vec::with_capacity(files.len());
    for file in files {
        match read_doc_file(&file, path) {
            Ok(doc) => docs.push(doc),
            Err(err) => {
                eprintln!("warning: skipping {}: {err}", file.display());
            }
        }
    }

    if docs.is_empty() {
        bail!(
            "no Markdown or text files (.md, .mdx, .markdown, .txt) found in {}",
            path.display()
        );
    }

    Ok(docs)
}

fn is_ignored_dir(entry: &DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    IGNORED_DIRS
        .iter()
        .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

pub fn is_supported_doc_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "mdx" | "markdown" | "txt"
    )
}

fn read_doc_file(file: &Path, root: &Path) -> Result<RawDocument> {
    let bytes =
        fs::read(file).with_context(|| format!("failed to read file {}", file.display()))?;
    let markdown = String::from_utf8(bytes)
        .with_context(|| format!("file is not valid UTF-8: {}", file.display()))?;

    let rel = file.strip_prefix(root).unwrap_or(file);
    let normalized_path = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let normalized_path = if normalized_path.is_empty() {
        file.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "document.md".to_string())
    } else {
        normalized_path
    };

    let title = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| normalized_path.clone());

    Ok(RawDocument {
        path: normalized_path,
        title,
        markdown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn walks_markdown_and_skips_ignored_dirs() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("README.md"), "# Root\nHello").unwrap();
        fs::create_dir_all(dir.path().join("guides")).unwrap();
        fs::write(dir.path().join("guides/intro.mdx"), "# Intro\nDetails").unwrap();
        fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        fs::write(dir.path().join("node_modules/pkg/README.md"), "# Ignored").unwrap();
        fs::write(dir.path().join("logo.png"), [0x89, 0x50, 0x4E, 0x47]).unwrap();

        let docs = ingest_local(dir.path()).unwrap();
        let paths: Vec<_> = docs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, vec!["README.md", "guides/intro.mdx"]);
    }
}
