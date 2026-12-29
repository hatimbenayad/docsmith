use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    Npm,
    Cargo,
    PyPi,
}

impl Ecosystem {
    pub fn label(self) -> &'static str {
        match self {
            Ecosystem::Npm => "npm",
            Ecosystem::Cargo => "cargo",
            Ecosystem::PyPi => "pypi",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dependency {
    pub name: String,
    pub version: String,
    pub ecosystem: Ecosystem,
    pub manifest: PathBuf,
}

/// Auto-detects supported project manifests in `cwd`.
pub fn detect_manifests(cwd: &Path) -> Vec<PathBuf> {
    ["package.json", "Cargo.toml", "pyproject.toml"]
        .iter()
        .map(|name| cwd.join(name))
        .filter(|p| p.is_file())
        .collect()
}

/// Parses dependencies from a single manifest (`package.json`, `Cargo.toml`, or `pyproject.toml`).
pub fn parse_manifest(path: &Path) -> Result<Vec<Dependency>> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    match file_name.as_str() {
        "package.json" => parse_package_json(path),
        "cargo.toml" => parse_cargo_toml(path),
        "pyproject.toml" => parse_pyproject_toml(path),
        _ => bail!(
            "unsupported manifest file '{}'; expected package.json, Cargo.toml, or pyproject.toml",
            path.display()
        ),
    }
}

fn parse_package_json(path: &Path) -> Result<Vec<Dependency>> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let json: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse JSON in {}", path.display()))?;

    let mut deps = BTreeMap::new();
    for section in ["dependencies", "devDependencies"] {
        if let Some(obj) = json.get(section).and_then(|v| v.as_object()) {
            for (name, val) in obj {
                if let Some(ver_str) = val.as_str() {
                    if let Some(version) = normalize_version(ver_str) {
                        deps.entry(name.clone()).or_insert(version);
                    }
                }
            }
        }
    }

    Ok(deps
        .into_iter()
        .map(|(name, version)| Dependency {
            name,
            version,
            ecosystem: Ecosystem::Npm,
            manifest: path.to_path_buf(),
        })
        .collect())
}

fn parse_cargo_toml(path: &Path) -> Result<Vec<Dependency>> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let doc: toml::Value = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML in {}", path.display()))?;

    let mut deps = BTreeMap::new();

    // Support direct crate dependencies + workspace dependencies.
    let tables = [
        doc.get("dependencies").and_then(|v| v.as_table()),
        doc.get("dev-dependencies").and_then(|v| v.as_table()),
        doc.get("build-dependencies").and_then(|v| v.as_table()),
        doc.get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(|v| v.as_table()),
    ];

    for table in tables.into_iter().flatten() {
        for (name, val) in table {
            let raw_ver = match val {
                toml::Value::String(s) => Some(s.as_str()),
                toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()),
                _ => None,
            };
            if let Some(ver_str) = raw_ver {
                if let Some(version) = normalize_version(ver_str) {
                    deps.entry(name.clone()).or_insert(version);
                }
            }
        }
    }

    Ok(deps
        .into_iter()
        .map(|(name, version)| Dependency {
            name,
            version,
            ecosystem: Ecosystem::Cargo,
            manifest: path.to_path_buf(),
        })
        .collect())
}

fn parse_pyproject_toml(path: &Path) -> Result<Vec<Dependency>> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let doc: toml::Value = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML in {}", path.display()))?;

    let mut deps = BTreeMap::new();

    // PEP 621 `[project].dependencies`
    if let Some(arr) = doc
        .get("project")
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for item in arr {
            if let Some(spec) = item.as_str() {
                if let Some((name, ver)) = parse_pep508_dependency(spec) {
                    deps.entry(name).or_insert(ver);
                }
            }
        }
    }

    // PEP 621 `[project.optional-dependencies]`
    if let Some(opt_table) = doc
        .get("project")
        .and_then(|p| p.get("optional-dependencies"))
        .and_then(|d| d.as_table())
    {
        for (_group, arr) in opt_table {
            if let Some(items) = arr.as_array() {
                for item in items {
                    if let Some(spec) = item.as_str() {
                        if let Some((name, ver)) = parse_pep508_dependency(spec) {
                            deps.entry(name).or_insert(ver);
                        }
                    }
                }
            }
        }
    }

    // Poetry `[tool.poetry.dependencies]`
    if let Some(poetry_deps) = doc
        .get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("dependencies"))
        .and_then(|d| d.as_table())
    {
        for (name, val) in poetry_deps {
            if name.eq_ignore_ascii_case("python") {
                continue;
            }
            let raw_ver = match val {
                toml::Value::String(s) => Some(s.as_str()),
                toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()),
                _ => None,
            };
            let version = raw_ver
                .and_then(normalize_version)
                .unwrap_or_else(|| "latest".to_string());
            deps.entry(name.to_ascii_lowercase()).or_insert(version);
        }
    }

    Ok(deps
        .into_iter()
        .map(|(name, version)| Dependency {
            name,
            version,
            ecosystem: Ecosystem::PyPi,
            manifest: path.to_path_buf(),
        })
        .collect())
}

fn parse_pep508_dependency(spec: &str) -> Option<(String, String)> {
    // Strip environment markers (`; python_version >= "3.10"`).
    let before_marker = spec.split(';').next()?.trim();
    let re = Regex::new(r"^([A-Za-z0-9][A-Za-z0-9._-]*)(?:\[[^\]]*\])?\s*(.*)$").ok()?;
    let cap = re.captures(before_marker)?;
    let name = cap[1].to_ascii_lowercase();
    let rest = cap[2].trim();

    let version = if rest.is_empty() {
        "latest".to_string()
    } else {
        // Take first version constraint before comma, e.g. `>=0.115.0,<1.0` -> `0.115.0`.
        let first = rest.split(',').next().unwrap_or(rest).trim();
        normalize_version(first).unwrap_or_else(|| "latest".to_string())
    };

    Some((name, version))
}

/// Normalizes version specifiers like `^15.1.0`, `~0.8.0`, `>=2.9.2`, `==1.2.3`, `v1.0.0`
/// into a clean pinned version string. Returns `None` for non-version protocols (`workspace:*`, `file:...`).
pub fn normalize_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "*"
        || trimmed.starts_with("workspace:")
        || trimmed.starts_with("file:")
        || trimmed.starts_with("link:")
        || trimmed.starts_with("git+")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        return None;
    }

    // Take first comparator if comma/space separated (`>=1.2.0 <2.0.0`).
    let first = trimmed
        .split([',', ' '])
        .find(|s| !s.is_empty())
        .unwrap_or(trimmed);

    let stripped = first
        .trim_start_matches(['^', '~', '=', '>', '<', '!'])
        .trim_start_matches('v')
        .trim();

    if stripped.is_empty() || stripped == "*" {
        return None;
    }
    Some(stripped.to_string())
}

/// Built-in curated mapping from well-known packages to official `llms.txt` or GitHub repos.
pub fn lookup_builtin_source(ecosystem: Ecosystem, dep_name: &str) -> Option<&'static str> {
    let key = dep_name.to_ascii_lowercase();
    match ecosystem {
        Ecosystem::Npm => match key.as_str() {
            "next" => Some("https://nextjs.org/docs/llms.txt"),
            "svelte" | "@sveltejs/kit" => Some("https://svelte.dev/llms.txt"),
            "astro" => Some("https://docs.astro.build/llms.txt"),
            "hono" => Some("https://hono.dev/llms.txt"),
            "react" | "react-dom" => Some("reactjs/react.dev"),
            "tailwindcss" => Some("tailwindlabs/tailwindcss.com"),
            "zod" => Some("colinhacks/zod"),
            "vite" => Some("vitejs/vite"),
            "vitest" => Some("vitest-dev/vitest"),
            "drizzle-orm" => Some("drizzle-team/drizzle-orm"),
            "prisma" | "@prisma/client" => Some("prisma/prisma"),
            "express" => Some("expressjs/express"),
            "fastify" => Some("fastify/fastify"),
            "typescript" => Some("microsoft/TypeScript"),
            "ai" => Some("vercel/ai"),
            "@trpc/server" | "@trpc/client" => Some("trpc/trpc"),
            "playwright" | "@playwright/test" => Some("microsoft/playwright"),
            "effect" => Some("Effect-TS/effect"),
            _ => None,
        },
        Ecosystem::Cargo => match key.as_str() {
            "axum" => Some("tokio-rs/axum"),
            "tokio" => Some("tokio-rs/tokio"),
            "serde" => Some("serde-rs/serde"),
            "serde_json" => Some("serde-rs/json"),
            "clap" => Some("clap-rs/clap"),
            "rusqlite" => Some("rusqlite/rusqlite"),
            "sqlx" => Some("launchbadge/sqlx"),
            "reqwest" => Some("seanmonstar/reqwest"),
            "tracing" => Some("tokio-rs/tracing"),
            "anyhow" => Some("dtolnay/anyhow"),
            "thiserror" => Some("dtolnay/thiserror"),
            "actix-web" => Some("actix/actix-web"),
            "ratatui" => Some("ratatui/ratatui"),
            "bevy" => Some("bevyengine/bevy"),
            "diesel" => Some("diesel-rs/diesel"),
            "tower" => Some("tower-rs/tower"),
            "tonic" => Some("hyperium/tonic"),
            _ => None,
        },
        Ecosystem::PyPi => match key.as_str() {
            "fastapi" => Some("fastapi/fastapi"),
            "pydantic" => Some("pydantic/pydantic"),
            "httpx" => Some("encode/httpx"),
            "pytest" => Some("pytest-dev/pytest"),
            "sqlalchemy" => Some("sqlalchemy/sqlalchemy"),
            "django" => Some("django/django"),
            "flask" => Some("pallets/flask"),
            "ruff" => Some("astral-sh/ruff"),
            "typer" => Some("fastapi/typer"),
            "click" => Some("pallets/click"),
            "polars" => Some("pola-rs/polars"),
            "openai" => Some("openai/openai-python"),
            "anthropic" => Some("anthropics/anthropic-sdk-python"),
            _ => None,
        },
    }
}

/// Checks if a local `node_modules/<dep>/README.md` exists for 100% offline npm sync fallback.
pub fn find_local_node_module_readme(cwd: &Path, dep_name: &str) -> Option<PathBuf> {
    let pkg_dir = cwd.join("node_modules").join(dep_name);
    for candidate in ["README.md", "readme.md", "Readme.md"] {
        let p = pkg_dir.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_package_json_cargo_toml_and_pyproject() {
        let dir = tempdir().unwrap();

        let pkg = dir.path().join("package.json");
        fs::write(
            &pkg,
            r#"{
              "dependencies": { "next": "^15.1.0", "hono": "~4.6.0", "localpkg": "workspace:*" },
              "devDependencies": { "vitest": "2.1.1" }
            }"#,
        )
        .unwrap();
        let npm_deps = parse_manifest(&pkg).unwrap();
        assert_eq!(npm_deps.len(), 3);
        assert!(npm_deps
            .iter()
            .any(|d| d.name == "next" && d.version == "15.1.0"));
        assert!(npm_deps
            .iter()
            .any(|d| d.name == "hono" && d.version == "4.6.0"));
        assert!(npm_deps
            .iter()
            .any(|d| d.name == "vitest" && d.version == "2.1.1"));

        let cargo = dir.path().join("Cargo.toml");
        fs::write(
            &cargo,
            r#"
[package]
name = "demo"
version = "0.1.0"

[dependencies]
axum = "0.8.0"
tokio = { version = "^1.40", features = ["full"] }
"#,
        )
        .unwrap();
        let cargo_deps = parse_manifest(&cargo).unwrap();
        assert_eq!(cargo_deps.len(), 2);
        assert!(cargo_deps
            .iter()
            .any(|d| d.name == "axum" && d.version == "0.8.0"));
        assert!(cargo_deps
            .iter()
            .any(|d| d.name == "tokio" && d.version == "1.40"));

        let py = dir.path().join("pyproject.toml");
        fs::write(
            &py,
            r#"
[project]
name = "demo"
dependencies = [
  "fastapi>=0.115.0,<1.0",
  "pydantic[email]==2.9.2; python_version >= '3.10'",
]
"#,
        )
        .unwrap();
        let py_deps = parse_manifest(&py).unwrap();
        assert_eq!(py_deps.len(), 2);
        assert!(py_deps
            .iter()
            .any(|d| d.name == "fastapi" && d.version == "0.115.0"));
        assert!(py_deps
            .iter()
            .any(|d| d.name == "pydantic" && d.version == "2.9.2"));
    }
}
