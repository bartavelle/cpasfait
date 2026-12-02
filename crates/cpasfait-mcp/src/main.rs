//! `cpasfait-mcp`: the MCP server, on stdin/stdout.

use anyhow::{Context, Result};
use clap::Parser;
use cpasfait_core::Repo;
use cpasfait_mcp::Server;
use cpasfait_mcp::policy::{self, Tools};
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// Model Context Protocol server (stdio) giving an AI agent access to the
/// cpasfait todo list. Tools named list_* and get_* only read; let your client
/// ask you before running the others. A YAML configuration file says, per
/// database, which tools are allowed in which tab (see the README).
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Configuration file (default: mcp.yaml next to cpasfait's config.toml,
    /// e.g. ~/.config/cpasfait/mcp.yaml, if it exists; without one,
    /// everything is allowed).
    #[arg(long)]
    config: Option<PathBuf>,
    /// The database: a name from the configuration file, or a path
    /// (default: the configuration's only database, else the usual one).
    #[arg(long)]
    db: Option<String>,
    /// Only allow the tools that read, whatever the configuration says.
    #[arg(long)]
    read_only: bool,
    /// Print the database and what is allowed, then exit.
    #[arg(long)]
    check: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let mut selected = policy::select(args.config.as_deref(), args.db.as_deref())?;
    if args.read_only {
        selected.policy.cap(Tools::reads());
    }
    let policy = selected.policy;
    let path = selected.db;
    // Nothing but reads allowed: the database is not even opened for writing.
    let reads_only = policy.offered().intersect(Tools::reads()) == policy.offered();
    let repo = if reads_only {
        Repo::open_readonly(&path)
    } else {
        Repo::open(&path)
    }
    .with_context(|| format!("opening {}", path.display()))?;
    if args.check {
        println!("database: {}", path.display());
        for tab in repo.tabs()? {
            println!("tab {}: {}", tab.name, policy.for_tab(&tab).describe());
        }
        warn_unknown_tabs(&repo, &policy)?;
        return Ok(());
    }
    warn_unknown_tabs(&repo, &policy)?;
    let mut server = Server::new(repo, policy);
    let stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lines() {
        let line = line.context("reading stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(reply) = server.handle_line(&line) {
            writeln!(stdout, "{reply}").context("writing stdout")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// A tab named in the configuration that does not exist is likely a typo,
/// which would give that tab the default permissions.
fn warn_unknown_tabs(repo: &Repo, policy: &policy::Policy) -> Result<()> {
    let tabs = repo.tabs()?;
    for (key, _) in &policy.tabs {
        if !tabs.iter().any(|t| &t.name == key || &t.id.to_string() == key) {
            eprintln!("cpasfait-mcp: warning: no tab {key:?} in this database: its permissions apply to nothing");
        }
    }
    Ok(())
}
