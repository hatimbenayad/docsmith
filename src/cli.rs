use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "docsmith",
    version,
    about = "Offline, version-pinned docs-to-MCP compiler (SQLite FTS5 + stdio MCP)",
    long_about = "Compile llms.txt, GitHub repos, documentation sites, and local Markdown folders into a portable local SQLite FTS5 (BM25) index and serve it to coding agents over stdio MCP — zero vector DBs, zero embeddings APIs."
)]
pub struct Cli {
    /// Explicit path to the SQLite index database (overrides --local and DOCSMITH_DB)
    #[arg(long, global = true, value_name = "PATH")]
    pub db: Option<PathBuf>,

    /// Use project-local index database (.docsmith/index.db)
    #[arg(long, global = true)]
    pub local: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Index documentation from a local path, llms.txt URL, GitHub repo, or docs URL
    Add(AddArgs),

    /// Auto-detect project manifests and sync documentation for pinned dependencies
    Sync(SyncArgs),

    /// Search the local SQLite FTS5 index with BM25 ranking
    Search(SearchArgs),

    /// List all locally indexed docpacks
    List(ListArgs),

    /// Remove an indexed docpack and reclaim disk space with VACUUM
    Remove(RemoveArgs),

    /// Start the 100% offline stdio MCP server
    Serve(ServeArgs),

    /// Generate a starter docsmith.toml and print .mcp.json snippets for coding agents
    Init(InitArgs),
}

#[derive(Args, Debug)]
pub struct AddArgs {
    /// Documentation source: local path, llms.txt URL, GitHub repo (owner/repo[@tag] or URL), or HTML docs URL
    pub source: String,

    /// Library/docpack name (inferred from source if omitted)
    #[arg(long, short = 'n')]
    pub name: Option<String>,

    /// Pinned version string (e.g. 15.1.0, 0.8.0)
    #[arg(long)]
    pub version: Option<String>,

    /// Maximum number of pages/files to fetch for remote sources
    #[arg(long, default_value_t = 50)]
    pub max_pages: usize,
}

#[derive(Args, Debug)]
pub struct SyncArgs {
    /// Explicit manifest path (package.json, Cargo.toml, or pyproject.toml)
    #[arg(long, value_name = "PATH")]
    pub manifest: Option<PathBuf>,

    /// Preview detected dependencies and resolved doc sources without indexing
    #[arg(long)]
    pub dry_run: bool,

    /// Maximum number of pages/files to fetch per remote source
    #[arg(long, default_value_t = 50)]
    pub max_pages: usize,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Search query string
    pub query: String,

    /// Filter results to a specific library/source name
    #[arg(long, short = 's')]
    pub source: Option<String>,

    /// Filter results to a specific pinned version
    #[arg(long)]
    pub version: Option<String>,

    /// Maximum number of ranked chunks to return
    #[arg(long, short = 'l', default_value_t = 10)]
    pub limit: usize,

    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Emit machine-readable JSON output
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    /// Library/docpack name to remove
    pub name: String,

    /// Remove only this pinned version (removes all versions if omitted)
    #[arg(long)]
    pub version: Option<String>,
}

#[derive(Args, Debug)]
pub struct ServeArgs {}

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Overwrite an existing docsmith.toml file
    #[arg(long)]
    pub force: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_add_with_version_and_local() {
        let cli = Cli::try_parse_from([
            "docsmith",
            "add",
            "tokio-rs/axum@axum-v0.8.0",
            "--name",
            "axum",
            "--version",
            "0.8.0",
            "--max-pages",
            "25",
            "--local",
        ])
        .expect("valid args");

        assert!(cli.local);
        match cli.command {
            Commands::Add(args) => {
                assert_eq!(args.source, "tokio-rs/axum@axum-v0.8.0");
                assert_eq!(args.name.as_deref(), Some("axum"));
                assert_eq!(args.version.as_deref(), Some("0.8.0"));
                assert_eq!(args.max_pages, 25);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_serve_with_db_flag() {
        let cli = Cli::try_parse_from(["docsmith", "serve", "--db", "/tmp/custom.db"])
            .expect("valid serve args");
        assert_eq!(cli.db, Some(PathBuf::from("/tmp/custom.db")));
        assert!(matches!(cli.command, Commands::Serve(_)));
    }
}
