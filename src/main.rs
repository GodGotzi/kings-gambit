//! King's Gambit (`kg`): command a board of Claude Code agents from one terminal.

mod app;
mod cli;
mod discovery;
mod pane;
mod transcript;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "kg",
    version,
    about = "King's Gambit: command your Claude Code agents and watch every piece move"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Show sessions active within this many hours.
    #[arg(long, default_value_t = 6.0, global = true)]
    hours: f64,
    /// Directory new Claude sessions start in (TUI only). Defaults to the current directory.
    #[arg(long, short = 'C')]
    dir: Option<PathBuf>,
    /// Extra arguments passed to every `claude` kg launches (after `--`).
    #[arg(last = true)]
    claude_args: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List sessions and their subagents.
    Ls {
        /// Machine-readable JSON (for Claude itself to read).
        #[arg(long)]
        json: bool,
    },
    /// Print the transcript of a session or subagent (id or unique prefix).
    Tail {
        id: String,
        /// Keep printing as the agent works.
        #[arg(short, long)]
        follow: bool,
        /// How many items to show from the end (0 = all).
        #[arg(short = 'n', long, default_value_t = 40)]
        items: usize,
        /// Do not truncate tool results and thinking.
        #[arg(long)]
        full: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let window = std::time::Duration::from_secs_f64(cli.hours * 3600.0);
    match cli.cmd {
        Some(Cmd::Ls { json }) => cli::ls(window, json),
        Some(Cmd::Tail { id, follow, items, full }) => cli::tail(&id, follow, items, full),
        None => {
            let dir = match cli.dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            app::run(window, dir, cli.claude_args)
        }
    }
}
