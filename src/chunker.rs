use sha2::{Digest, Sha256};

/// Soft maximum character budget per chunk before paragraph-level splitting kicks in.
/// Fenced code blocks are never split across chunks even if they exceed this limit.
pub const MAX_CHUNK_CHARS: usize = 2_400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    pub heading: String,
    pub content: String,
    pub content_hash: String,
    pub token_estimate: usize,
}

/// Computes lowercase hex SHA-256 hash of a UTF-8 string.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Fast deterministic token count approximation (~4 chars per token).
pub fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4)
    }
}

/// Splits Markdown into heading-aware chunks while keeping fenced code blocks intact.
/// Returns `(resolved_document_title, chunks)`.
pub fn chunk_markdown(markdown: &str, fallback_title: &str) -> (String, Vec<Chunk>) {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let (frontmatter_title, body) = strip_yaml_frontmatter(&normalized);

    let fallback = fallback_title.trim();
    let fallback = if fallback.is_empty() {
        "Document"
    } else {
        fallback
    };

    let mut doc_title = frontmatter_title
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string());
    let mut saw_h1 = false;

    // Heading stack for H1..H3 breadcrumb construction.
    let mut h1: Option<String> = None;
    let mut h2: Option<String> = None;
    let mut h3: Option<String> = None;

    let mut active_heading = doc_title.clone();
    let mut current_lines: Vec<String> = Vec::new();
    let mut sections: Vec<(String, String)> = Vec::new();

    let mut fence: Option<(char, usize)> = None;

    for line in body.lines() {
        if let Some((fchar, flen)) = fence {
            current_lines.push(line.to_string());
            if is_closing_fence(line, fchar, flen) {
                fence = None;
            }
            continue;
        }

        if let Some((fchar, flen)) = detect_opening_fence(line) {
            fence = Some((fchar, flen));
            current_lines.push(line.to_string());
            continue;
        }

        if let Some((level, title)) = parse_atx_heading(line) {
            if level <= 3 {
                flush_section(&active_heading, &mut current_lines, &mut sections);

                match level {
                    1 => {
                        if !saw_h1 && doc_title == fallback {
                            doc_title = title.clone();
                        }
                        saw_h1 = true;
                        h1 = Some(title);
                        h2 = None;
                        h3 = None;
                    }
                    2 => {
                        h2 = Some(title);
                        h3 = None;
                    }
                    3 => {
                        h3 = Some(title);
                    }
                    _ => {}
                }

                active_heading =
                    build_breadcrumb(&doc_title, h1.as_deref(), h2.as_deref(), h3.as_deref());
                current_lines.push(line.to_string());
                continue;
            }
        }

        current_lines.push(line.to_string());
    }

    flush_section(&active_heading, &mut current_lines, &mut sections);

    // Emit chunks with size-aware paragraph splitting that never slices fenced code blocks.
    let mut chunks = Vec::new();
    for (heading, section_text) in sections {
        let trimmed = section_text.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parts = split_preserving_code_blocks(trimmed, MAX_CHUNK_CHARS);
        let multi = parts.len() > 1;
        for (idx, part) in parts.into_iter().enumerate() {
            let part_trimmed = part.trim();
            if part_trimmed.is_empty() {
                continue;
            }
            let chunk_heading = if multi && idx > 0 {
                format!("{heading} (part {})", idx + 1)
            } else {
                heading.clone()
            };
            let content = part_trimmed.to_string();
            let content_hash = sha256_hex(&format!("{chunk_heading}\n{content}"));
            let token_estimate = estimate_tokens(&content);
            chunks.push(Chunk {
                heading: chunk_heading,
                content,
                content_hash,
                token_estimate,
            });
        }
    }

    (doc_title, chunks)
}

fn flush_section(heading: &str, lines: &mut Vec<String>, out: &mut Vec<(String, String)>) {
    let text = lines.join("\n");
    lines.clear();
    if !text.trim().is_empty() {
        out.push((heading.to_string(), text));
    }
}

fn build_breadcrumb(
    doc_title: &str,
    h1: Option<&str>,
    h2: Option<&str>,
    h3: Option<&str>,
) -> String {
    let mut parts: Vec<&str> = Vec::with_capacity(3);
    if let Some(s) = h1 {
        parts.push(s);
    }
    if let Some(s) = h2 {
        parts.push(s);
    }
    if let Some(s) = h3 {
        parts.push(s);
    }
    if parts.is_empty() {
        doc_title.to_string()
    } else {
        parts.join(" > ")
    }
}

fn strip_yaml_frontmatter(input: &str) -> (Option<String>, &str) {
    let trimmed_start = input.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed_start
        .strip_prefix("---\n")
        .or_else(|| trimmed_start.strip_prefix("--- \n"))
    else {
        return (None, trimmed_start);
    };

    let mut offset = 0usize;
    let mut title = None;

    for line in rest.split_inclusive('\n') {
        let stripped = line.trim();
        if stripped == "---" || stripped == "..." {
            let body = &rest[offset + line.len()..];
            return (title, body);
        }
        if title.is_none() {
            if let Some(val) = stripped
                .strip_prefix("title:")
                .or_else(|| stripped.strip_prefix("Title:"))
            {
                let cleaned = val
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_string();
                if !cleaned.is_empty() {
                    title = Some(cleaned);
                }
            }
        }
        offset += line.len();
    }

    // Unclosed frontmatter: treat as normal content.
    (None, trimmed_start)
}

fn detect_opening_fence(line: &str) -> Option<(char, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let rest = &line[i..];
    let first = rest.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = rest.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark: backtick info strings cannot contain backticks.
    if first == '`' && rest[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(line: &str, fchar: char, min_len: usize) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let rest = &line[i..];
    let count = rest.chars().take_while(|&c| c == fchar).count();
    count >= min_len && rest[count..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(usize, String)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 3 && bytes[i] == b' ' {
        i += 1;
    }
    let rest = &line[i..];
    let level = rest.chars().take_while(|&c| c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let after = &rest[level..];
    if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut title = after.trim().to_string();
    // Strip optional closing ATX hashes (`## Title ##`)
    let trimmed_end = title.trim_end_matches('#');
    if trimmed_end.len() < title.len() && (trimmed_end.is_empty() || trimmed_end.ends_with(' ')) {
        title = trimmed_end.trim().to_string();
    }
    if title.is_empty() {
        return None;
    }
    Some((level, title))
}

/// Splits a long section into chunks <= `max_chars` along paragraph boundaries,
/// treating every fenced code block as an indivisible atomic unit.
fn split_preserving_code_blocks(section: &str, max_chars: usize) -> Vec<String> {
    if section.chars().count() <= max_chars {
        return vec![section.to_string()];
    }

    // Break section into atomic blocks: paragraphs and intact fenced code blocks.
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut fence: Option<(char, usize)> = None;

    for line in section.lines() {
        if let Some((fchar, flen)) = fence {
            current.push(line.to_string());
            if is_closing_fence(line, fchar, flen) {
                fence = None;
                blocks.push(current.join("\n"));
                current.clear();
            }
            continue;
        }

        if let Some((fchar, flen)) = detect_opening_fence(line) {
            if !current.is_empty() {
                let text = current.join("\n");
                if !text.trim().is_empty() {
                    blocks.push(text);
                }
                current.clear();
            }
            fence = Some((fchar, flen));
            current.push(line.to_string());
            continue;
        }

        if line.trim().is_empty() {
            if !current.is_empty() {
                let text = current.join("\n");
                if !text.trim().is_empty() {
                    blocks.push(text);
                }
                current.clear();
            }
        } else {
            current.push(line.to_string());
        }
    }

    if !current.is_empty() {
        let text = current.join("\n");
        if !text.trim().is_empty() {
            blocks.push(text);
        }
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut acc = String::new();

    for block in blocks {
        let block_len = block.chars().count();
        let acc_len = acc.chars().count();

        if acc.is_empty() {
            acc = block;
        } else if acc_len + 2 + block_len <= max_chars {
            acc.push_str("\n\n");
            acc.push_str(&block);
        } else {
            chunks.push(acc);
            acc = block;
        }
    }

    if !acc.is_empty() {
        chunks.push(acc);
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_hashes_inside_fenced_code_blocks() {
        let md = r#"---
title: "Axum Routing"
---

# Routing

Intro text.

```python
# Not a heading!
## Also not a heading!
def hello():
    return "world"
```

## Extractors

Use `Path<T>` to extract parameters.

~~~bash
# Shell comment inside tilde fence
echo "ok"
~~~

### Custom Extractors

Implement `FromRequestParts`.
"#;

        let (title, chunks) = chunk_markdown(md, "fallback");
        assert_eq!(title, "Axum Routing");
        assert_eq!(chunks.len(), 3);

        assert_eq!(chunks[0].heading, "Routing");
        assert!(chunks[0].content.contains("# Not a heading!"));
        assert!(chunks[0].content.contains("## Also not a heading!"));

        assert_eq!(chunks[1].heading, "Routing > Extractors");
        assert!(chunks[1]
            .content
            .contains("# Shell comment inside tilde fence"));

        assert_eq!(
            chunks[2].heading,
            "Routing > Extractors > Custom Extractors"
        );
        assert!(chunks[2].content.contains("FromRequestParts"));
    }

    #[test]
    fn large_section_splits_without_breaking_code_blocks() {
        let p1 = "Alpha paragraph ".repeat(90); // ~1440 chars
        let code = format!(
            "```rust\n{}\n```",
            (0..60)
                .map(|i| format!("let line_{i} = \"preserved_intact_{i}\";"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let p2 = "Omega paragraph ".repeat(90);

        let md = format!("# Big Section\n\n{p1}\n\n{code}\n\n{p2}\n");
        let (_, chunks) = chunk_markdown(&md, "big");
        assert!(chunks.len() >= 3);

        // Exactly one chunk must hold the entire code fence from start to finish.
        let code_chunks: Vec<_> = chunks
            .iter()
            .filter(|c| c.content.contains("```rust"))
            .collect();
        assert_eq!(code_chunks.len(), 1);
        assert!(code_chunks[0].content.contains("preserved_intact_0"));
        assert!(code_chunks[0].content.contains("preserved_intact_59"));
        assert_eq!(code_chunks[0].content.matches("```").count(), 2);
    }

    #[test]
    fn handles_markdown_without_headings() {
        let md = "Just plain documentation text without any headings.";
        let (title, chunks) = chunk_markdown(md, "notes.md");
        assert_eq!(title, "notes.md");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading, "notes.md");
    }
}
