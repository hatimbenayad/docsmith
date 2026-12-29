use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const CONFIG_FILE_NAME: &str = "docsmith.toml";

pub const STARTER_CONFIG_TOML: &str = r#"# docsmith configuration — offline, version-pinned docs-to-MCP compiler
# Run `docsmith sync` to index project dependencies + sources declared below.

# Optional: override database path (defaults to ~/.local/share/docsmith/index.db)
# db_path = ".docsmith/index.db"

# Add internal/local docs or custom remote sources:
# [[sources]]
# name = "internal-api"
# version = "1.0.0"
# source = "./docs"
# max_pages = 50

# Override or map dependencies discovered by `docsmith sync`:
# [overrides.axum]
# source = "tokio-rs/axum"
# max_pages = 60
"#;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DocsmithConfig {
    pub db_path: Option<PathBuf>,

    #[serde(default)]
    pub sources: Vec<SourceEntry>,

    #[serde(default)]
    pub overrides: BTreeMap<String, OverrideEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceEntry {
    pub name: String,
    pub version: Option<String>,
    pub source: String,
    pub max_pages: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverrideEntry {
    pub source: String,
    pub version: Option<String>,
    pub name: Option<String>,
    pub max_pages: Option<usize>,
}

/// Loads `docsmith.toml` from `cwd` if it exists.
pub fn load_config(cwd: &Path) -> Result<Option<DocsmithConfig>> {
    let path = cwd.join(CONFIG_FILE_NAME);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let parsed: DocsmithConfig = toml::from_str(&raw)
        .with_context(|| format!("failed to parse TOML in {}", path.display()))?;
    Ok(Some(parsed))
}

/// Resolves the SQLite database path using strict precedence:
/// 1. Explicit `--db <path>`
/// 2. `--local` -> `<cwd>/.docsmith/index.db`
/// 3. `DOCSMITH_DB` environment variable
/// 4. `db_path` in `docsmith.toml`
/// 5. OS data directory (`~/.local/share/docsmith/index.db` on Unix/macOS, `%LOCALAPPDATA%\docsmith\index.db` on Windows)
pub fn resolve_db_path(
    cli_db: Option<&Path>,
    local: bool,
    cwd: &Path,
    config: Option<&DocsmithConfig>,
) -> Result<PathBuf> {
    let env_db = std::env::var("DOCSMITH_DB")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from);
    resolve_db_path_with_env(cli_db, local, env_db.as_deref(), cwd, config)
}

pub fn resolve_db_path_with_env(
    cli_db: Option<&Path>,
    local: bool,
    env_db: Option<&Path>,
    cwd: &Path,
    config: Option<&DocsmithConfig>,
) -> Result<PathBuf> {
    if let Some(path) = cli_db {
        return Ok(path.to_path_buf());
    }
    if local {
        return Ok(cwd.join(".docsmith").join("index.db"));
    }
    if let Some(path) = env_db {
        return Ok(path.to_path_buf());
    }
    if let Some(cfg) = config {
        if let Some(ref db_path) = cfg.db_path {
            if db_path.is_absolute() {
                return Ok(db_path.clone());
            }
            return Ok(cwd.join(db_path));
        }
    }
    default_global_db_path()
}

pub fn default_global_db_path() -> Result<PathBuf> {
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.trim().is_empty() {
                return Ok(PathBuf::from(xdg).join("docsmith").join("index.db"));
            }
        }
        if let Some(home) = dirs::home_dir() {
            return Ok(home
                .join(".local")
                .join("share")
                .join("docsmith")
                .join("index.db"));
        }
    }

    if let Some(data_dir) = dirs::data_local_dir() {
        return Ok(data_dir.join("docsmith").join("index.db"));
    }

    if let Some(home) = dirs::home_dir() {
        return Ok(home
            .join(".local")
            .join("share")
            .join("docsmith")
            .join("index.db"));
    }

    Ok(PathBuf::from(".docsmith").join("index.db"))
}

/// Renders a clean `.mcp.json` snippet ready to paste into Claude Code, Cursor, Codex, or OpenCode.
pub fn render_mcp_json(local: bool, explicit_db: Option<&Path>) -> String {
    let args: Vec<String> = if let Some(db) = explicit_db {
        vec![
            "serve".to_string(),
            "--db".to_string(),
            db.to_string_lossy().into_owned(),
        ]
    } else if local {
        vec!["serve".to_string(), "--local".to_string()]
    } else {
        vec!["serve".to_string()]
    };

    let payload = serde_json::json!({
        "mcpServers": {
            "docsmith": {
                "command": "docsmith",
                "args": args
            }
        }
    });

    serde_json::to_string_pretty(&payload).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_prefers_cli_over_local_over_env_over_config() {
        let cwd = Path::new("/workspace");
        let cfg = DocsmithConfig {
            db_path: Some(PathBuf::from("custom/from-toml.db")),
            ..Default::default()
        };

        let p1 = resolve_db_path_with_env(
            Some(Path::new("/explicit.db")),
            true,
            Some(Path::new("/env.db")),
            cwd,
            Some(&cfg),
        )
        .unwrap();
        assert_eq!(p1, PathBuf::from("/explicit.db"));

        let p2 = resolve_db_path_with_env(None, true, Some(Path::new("/env.db")), cwd, Some(&cfg))
            .unwrap();
        assert_eq!(p2, cwd.join(".docsmith").join("index.db"));

        let p3 = resolve_db_path_with_env(None, false, Some(Path::new("/env.db")), cwd, Some(&cfg))
            .unwrap();
        assert_eq!(p3, PathBuf::from("/env.db"));

        let p4 = resolve_db_path_with_env(None, false, None, cwd, Some(&cfg)).unwrap();
        assert_eq!(p4, cwd.join("custom/from-toml.db"));
    }

    #[test]
    fn starter_config_parses_cleanly() {
        let parsed: DocsmithConfig = toml::from_str(STARTER_CONFIG_TOML).unwrap();
        assert!(parsed.db_path.is_none());
        assert!(parsed.sources.is_empty());
        assert!(parsed.overrides.is_empty());
    }
}
