//! `cpasfait-mcp`: the MCP server, on stdin/stdout.

use anyhow::{Context, Result};
use clap::Parser;
use cpasfait_core::Repo;
use cpasfait_mcp::Server;
use std::io::{BufRead, Write};
use std::path::PathBuf;

/// Model Context Protocol server (stdio) giving an AI agent access to the
/// cpasfait todo list. Tools named list_* and get_* only read; let your client
/// ask you before running the others.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Database path (default: $CPASFAIT_DATA_DIR/cpasfait.db or the platform data dir).
    #[arg(long)]
    db: Option<PathBuf>,
    /// Only offer the tools that read, and open the database read-only.
    #[arg(long)]
    read_only: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let path = args.db.unwrap_or_else(cpasfait_core::paths::default_db_path);
    let repo = if args.read_only {
        Repo::open_readonly(&path)
    } else {
        Repo::open(&path)
    }
    .with_context(|| format!("opening {}", path.display()))?;
    let mut server = Server::new(repo, args.read_only);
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
