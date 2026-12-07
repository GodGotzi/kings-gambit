//! King's Gambit (`kg`): command a board of Claude Code agents from one terminal.

mod app;
mod cli;
mod discovery;
mod hooks;
mod notify;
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
    /// Manage kg's Claude Code hooks (exact states + desktop notifications).
    Hooks {
        #[command(subcommand)]
        action: HooksCmd,
    },
    /// Internal: called by Claude Code hooks. Reads the event JSON on stdin.
    #[command(hide = true)]
    Hook,
}

#[derive(Subcommand)]
enum HooksCmd {
    /// Register kg in ~/.claude/settings.json (a backup is written first).
    Install,
    /// Remove kg's hooks, leaving all other hooks untouched.
    Uninstall,
    /// Show whether the hooks are installed.
    Status,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let window = std::time::Duration::from_secs_f64(cli.hours * 3600.0);
    match cli.cmd {
        Some(Cmd::Ls { json }) => cli::ls(window, json),
        Some(Cmd::Tail { id, follow, items, full }) => cli::tail(&id, follow, items, full),
        Some(Cmd::Hook) => {
            let _ = hooks::run_hook();
            Ok(())
        }
        Some(Cmd::Hooks { action }) => {
            let settings = hooks::claude_settings_path();
            match action {
                HooksCmd::Install => {
                    let bin = std::env::current_exe()?.canonicalize()?;
                    if hooks::install(&settings, &bin)? {
                        println!("kg hooks installed in {}", settings.display());
                        println!("New and restarted Claude sessions will report to kg.");
                    } else {
                        println!("kg hooks already installed in {}", settings.display());
                    }
                }
                HooksCmd::Uninstall => {
                    if hooks::uninstall(&settings)? {
                        println!("kg hooks removed from {}", settings.display());
                    } else {
                        println!("no kg hooks found in {}", settings.display());
                    }
                }
                HooksCmd::Status => {
                    let on = hooks::is_installed(&settings);
                    println!("hooks: {}  ({})", if on { "installed" } else { "not installed" }, settings.display());
                    println!("events: {}", hooks::events_path().display());
                }
            }
            Ok(())
        }
        None => {
            let dir = match cli.dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            app::run(window, dir, cli.claude_args)
        }
    }
}
