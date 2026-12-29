use std::env;
use std::fs;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;

use docsmith::cli::{AddArgs, Cli, Commands, InitArgs, ListArgs, RemoveArgs, SearchArgs, SyncArgs};
use docsmith::config::{
    load_config, render_mcp_json, resolve_db_path, CONFIG_FILE_NAME, STARTER_CONFIG_TOML,
};
use docsmith::ingest::ingest_source;
use docsmith::manifest::{
    detect_manifests, find_local_node_module_readme, lookup_builtin_source, parse_manifest,
    Ecosystem,
};
use docsmith::mcp;
use docsmith::store::{IndexBatch, Store};

const CLI_SNIPPET_MAX_CHARS: usize = 220;

/// Minimalist high-contrast monochrome + subtle blue/gold ANSI theme respecting NO_COLOR.
struct Palette {
    enabled: bool,
}

impl Palette {
    fn for_stdout() -> Self {
        Self::new(io::stdout().is_terminal())
    }

    fn for_stderr() -> Self {
        Self::new(io::stderr().is_terminal())
    }

    fn new(is_tty: bool) -> Self {
        let no_color = env::var_os("NO_COLOR").is_some();
        Self {
            enabled: is_tty && !no_color,
        }
    }

    fn wrap(&self, code: &str, text: &str) -> String {
        if self.enabled {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    fn bold(&self, text: &str) -> String {
        self.wrap("1", text)
    }

    fn dim(&self, text: &str) -> String {
        self.wrap("2", text)
    }

    fn blue(&self, text: &str) -> String {
        self.wrap("38;5;75", text)
    }

    fn gold(&self, text: &str) -> String {
        self.wrap("38;5;179", text)
    }
}

fn main() {
    if let Err(err) = run() {
        let p = Palette::for_stderr();
        eprintln!("{} {err:#}", p.bold("error:"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let config = load_config(&cwd)?;
    let db_path = resolve_db_path(cli.db.as_deref(), cli.local, &cwd, config.as_ref())?;

    match cli.command {
        Commands::Add(args) => cmd_add(&db_path, args),
        Commands::Sync(args) => cmd_sync(&cwd, &db_path, config.as_ref(), args),
        Commands::Search(args) => cmd_search(&db_path, args),
        Commands::List(args) => cmd_list(&db_path, args),
        Commands::Remove(args) => cmd_remove(&db_path, args),
        Commands::Serve(_) => {
            let store = Store::open(&db_path)?;
            mcp::serve_stdio(&store)
        }
        Commands::Init(args) => cmd_init(&cwd, cli.local, cli.db.as_deref(), args),
    }
}

fn cmd_add(db_path: &Path, args: AddArgs) -> Result<()> {
    let p = Palette::for_stderr();
    let started = Instant::now();

    eprintln!(
        "{} indexing {} ...",
        p.blue("docsmith"),
        p.bold(&args.source)
    );

    let ingested = ingest_source(
        &args.source,
        args.name.as_deref(),
        args.version.as_deref(),
        args.max_pages,
    )?;

    let mut store = Store::open(db_path)?;
    let stats = store.upsert_batch(&IndexBatch {
        name: ingested.name.clone(),
        version: ingested.version.clone(),
        source_type: ingested.source_type.clone(),
        origin: ingested.origin.clone(),
        docs: ingested.docs,
        replace_missing: true,
    })?;

    let elapsed = started.elapsed();
    let out = Palette::for_stdout();
    println!(
        "{} {} {}",
        out.bold("indexed"),
        out.blue(&stats.name),
        out.gold(&format!("@{}", stats.version))
    );
    println!(
        "  {} +{} added, ~{} updated, ={} unchanged, -{} removed ({} total chunks) in {:.2?}",
        out.dim("docs:"),
        stats.docs_added,
        stats.docs_updated,
        stats.docs_unchanged,
        stats.docs_removed,
        stats.total_chunks,
        elapsed
    );
    println!(
        "  {} {} ({})",
        out.dim("index:"),
        db_path.display(),
        format_bytes(store.db_size_bytes())
    );
    Ok(())
}

fn cmd_sync(
    cwd: &Path,
    db_path: &Path,
    config: Option<&docsmith::config::DocsmithConfig>,
    args: SyncArgs,
) -> Result<()> {
    let out = Palette::for_stdout();
    let manifests = if let Some(ref explicit) = args.manifest {
        if !explicit.is_file() {
            bail!("manifest file not found: {}", explicit.display());
        }
        vec![explicit.clone()]
    } else {
        detect_manifests(cwd)
    };

    let mut jobs: Vec<(String, String, String, usize, String)> = Vec::new();
    let mut unmapped: Vec<(String, String, Ecosystem)> = Vec::new();

    // 1. Explicit [[sources]] declared in docsmith.toml
    if let Some(cfg) = config {
        for entry in &cfg.sources {
            jobs.push((
                entry.name.clone(),
                entry.version.clone().unwrap_or_else(|| "local".to_string()),
                entry.source.clone(),
                entry.max_pages.unwrap_or(args.max_pages),
                "docsmith.toml".to_string(),
            ));
        }
    }

    // 2. Dependencies extracted from detected project manifests
    for manifest_path in &manifests {
        let deps = parse_manifest(manifest_path)?;
        let manifest_label = manifest_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| manifest_path.display().to_string());

        for dep in deps {
            if let Some(ov) = config.and_then(|c| c.overrides.get(&dep.name)) {
                let name = ov.name.clone().unwrap_or_else(|| dep.name.clone());
                let ver = ov.version.clone().unwrap_or_else(|| dep.version.clone());
                jobs.push((
                    name,
                    ver,
                    ov.source.clone(),
                    ov.max_pages.unwrap_or(args.max_pages),
                    format!("override ({manifest_label})"),
                ));
                continue;
            }

            if let Some(known) = lookup_builtin_source(dep.ecosystem, &dep.name) {
                jobs.push((
                    dep.name.clone(),
                    dep.version.clone(),
                    known.to_string(),
                    args.max_pages,
                    format!("registry ({manifest_label})"),
                ));
                continue;
            }

            if dep.ecosystem == Ecosystem::Npm {
                if let Some(readme) = find_local_node_module_readme(cwd, &dep.name) {
                    jobs.push((
                        dep.name.clone(),
                        dep.version.clone(),
                        readme.to_string_lossy().into_owned(),
                        args.max_pages,
                        "node_modules".to_string(),
                    ));
                    continue;
                }
            }

            unmapped.push((dep.name, dep.version, dep.ecosystem));
        }
    }

    if manifests.is_empty() && jobs.is_empty() {
        println!(
            "{} no package.json, Cargo.toml, pyproject.toml, or docsmith.toml sources found in {}",
            out.gold("sync:"),
            cwd.display()
        );
        println!(
            "  {} run `docsmith init` to create a docsmith.toml or `docsmith add <source>` directly.",
            out.dim("hint:")
        );
        return Ok(());
    }

    println!(
        "{} detected {} source(s) to sync ({} unmapped dependencies)",
        out.bold("docsmith sync"),
        jobs.len(),
        unmapped.len()
    );

    if args.dry_run {
        for (name, version, source, _, via) in &jobs {
            println!(
                "  {} {} {} -> {} {}",
                out.blue("plan"),
                out.bold(name),
                out.gold(&format!("@{version}")),
                source,
                out.dim(&format!("[{via}]"))
            );
        }
        print_unmapped(&out, &unmapped);
        return Ok(());
    }

    let mut store = Store::open(db_path)?;
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    for (name, version, source, max_pages, via) in jobs {
        eprintln!(
            "  syncing {}@{} from {} [{}] ...",
            name, version, source, via
        );
        match ingest_source(&source, Some(&name), Some(&version), max_pages) {
            Ok(ingested) => {
                let stats = store.upsert_batch(&IndexBatch {
                    name: ingested.name,
                    version: ingested.version,
                    source_type: ingested.source_type,
                    origin: ingested.origin,
                    docs: ingested.docs,
                    replace_missing: true,
                })?;
                println!(
                    "  {} {} {} ({} chunks: +{} ~{} ={})",
                    out.blue("ok"),
                    out.bold(&stats.name),
                    out.gold(&format!("@{}", stats.version)),
                    stats.total_chunks,
                    stats.docs_added,
                    stats.docs_updated,
                    stats.docs_unchanged
                );
                succeeded += 1;
            }
            Err(err) => {
                eprintln!("  warning: failed to sync {}@{}: {err:#}", name, version);
                failed += 1;
            }
        }
    }

    print_unmapped(&out, &unmapped);
    println!(
        "\n{} {} synced, {} failed -> {} ({})",
        out.dim("summary:"),
        succeeded,
        failed,
        db_path.display(),
        format_bytes(store.db_size_bytes())
    );
    Ok(())
}

fn print_unmapped(out: &Palette, unmapped: &[(String, String, Ecosystem)]) {
    if unmapped.is_empty() {
        return;
    }
    println!(
        "\n{}",
        out.dim("unmapped dependencies (add under [overrides.<name>] in docsmith.toml):")
    );
    for (name, version, eco) in unmapped.iter().take(20) {
        println!(
            "  {} {} {} {}",
            out.dim("-"),
            name,
            out.gold(&format!("@{version}")),
            out.dim(&format!("[{}]", eco.label()))
        );
    }
    if unmapped.len() > 20 {
        println!("  {} ...and {} more", out.dim("-"), unmapped.len() - 20);
    }
}

fn cmd_search(db_path: &Path, args: SearchArgs) -> Result<()> {
    let store = Store::open(db_path)?;
    let started = Instant::now();
    let hits = store.search(
        &args.query,
        args.source.as_deref(),
        args.version.as_deref(),
        args.limit,
        CLI_SNIPPET_MAX_CHARS,
    )?;
    let elapsed = started.elapsed();

    if args.json {
        println!("{}", serde_json::to_string_pretty(&hits)?);
        return Ok(());
    }

    let out = Palette::for_stdout();
    if hits.is_empty() {
        println!(
            "{} no matches for {} ({:.2?})",
            out.gold("search:"),
            out.bold(&args.query),
            elapsed
        );
        return Ok(());
    }

    println!(
        "{} {} result(s) for {} {}",
        out.bold("search"),
        hits.len(),
        out.blue(&format!("\"{}\"", args.query)),
        out.dim(&format!("({:.2?})", elapsed))
    );
    println!();

    for (idx, h) in hits.iter().enumerate() {
        println!(
            "{} {} {}  {}  {}",
            out.dim(&format!("{}.", idx + 1)),
            out.blue(&h.source),
            out.gold(&format!("@{}", h.version)),
            out.bold(&h.heading),
            out.dim(&format!("[id={} score={:.2}]", h.chunk_id, h.score))
        );
        println!("   {}", out.dim(&h.path));
        println!("   {}\n", h.snippet);
    }

    Ok(())
}

fn cmd_list(db_path: &Path, args: ListArgs) -> Result<()> {
    let store = Store::open(db_path)?;
    let sources = store.list_sources()?;
    let db_size = store.db_size_bytes();

    if args.json {
        let payload = serde_json::json!({
            "db_path": db_path,
            "db_size_bytes": db_size,
            "sources": sources,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let out = Palette::for_stdout();
    if sources.is_empty() {
        println!(
            "{} no docpacks indexed in {}",
            out.dim("empty:"),
            db_path.display()
        );
        println!(
            "  {} run `docsmith add ./docs --name mylib --version 1.0.0` to get started.",
            out.dim("hint:")
        );
        return Ok(());
    }

    println!(
        "{} {} {} {} {}  {}",
        out.bold(&format!("{:<22}", "SOURCE")),
        out.bold(&format!("{:<14}", "VERSION")),
        out.bold(&format!("{:<10}", "TYPE")),
        out.bold(&format!("{:>6}", "DOCS")),
        out.bold(&format!("{:>8}", "CHUNKS")),
        out.bold("UPDATED")
    );
    for s in &sources {
        let updated_short = s.updated_at.get(..19).unwrap_or(&s.updated_at);
        println!(
            "{} {} {:<10} {:>6} {:>8}  {}",
            out.blue(&format!("{:<22}", s.name)),
            out.gold(&format!("{:<14}", s.version)),
            s.source_type,
            s.doc_count,
            s.chunk_count,
            out.dim(updated_short)
        );
    }
    println!(
        "\n{} {} ({}, {} docpack(s))",
        out.dim("database:"),
        db_path.display(),
        format_bytes(db_size),
        sources.len()
    );
    Ok(())
}

fn cmd_remove(db_path: &Path, args: RemoveArgs) -> Result<()> {
    let mut store = Store::open(db_path)?;
    let deleted = store.remove_source(&args.name, args.version.as_deref())?;
    let out = Palette::for_stdout();

    if deleted == 0 {
        let target = match &args.version {
            Some(v) => format!("{}@{}", args.name, v),
            None => args.name.clone(),
        };
        bail!("no indexed docpack matching '{target}'");
    }

    let label = match &args.version {
        Some(v) => format!("{}@{}", args.name, v),
        None => format!("{} (all versions)", args.name),
    };
    println!(
        "{} {} ({} docpack(s), vacuumed -> {})",
        out.bold("removed"),
        out.gold(&label),
        deleted,
        format_bytes(store.db_size_bytes())
    );
    Ok(())
}

fn cmd_init(cwd: &Path, local: bool, explicit_db: Option<&Path>, args: InitArgs) -> Result<()> {
    let out = Palette::for_stdout();
    let cfg_path = cwd.join(CONFIG_FILE_NAME);

    if cfg_path.exists() && !args.force {
        println!(
            "{} {} already exists (use --force to overwrite)",
            out.gold("exists:"),
            cfg_path.display()
        );
    } else {
        fs::write(&cfg_path, STARTER_CONFIG_TOML)
            .with_context(|| format!("failed to write {}", cfg_path.display()))?;
        println!(
            "{} {}",
            out.bold("created"),
            out.blue(&cfg_path.display().to_string())
        );
    }

    println!(
        "\n{}",
        out.bold("Add to .mcp.json (Claude Code / Cursor / Codex / OpenCode):")
    );
    println!("{}", render_mcp_json(local, explicit_db));
    println!(
        "\n{} Run `docsmith sync` or `docsmith add <source>` to populate your offline index.",
        out.dim("next:")
    );
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}
