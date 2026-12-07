//! King's Gambit (`kg`): command a board of Claude Code agents from one terminal.

mod app;
mod changes;
mod cli;
mod diffview;
mod discovery;
mod forks;
mod hooks;
mod ipc;
mod notify;
mod pane;
mod shelllog;
mod statusline;
mod transcript;
mod tree;
mod usage;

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
    /// Show sessions active within this many hours (0 = no limit).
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
        /// Only these states: working, needs-input, idle, done, inactive, or failed (done subagents
        /// that failed or were killed); repeatable or comma list.
        #[arg(long, value_name = "STATE", value_delimiter = ',', value_parser = cli::parse_state)]
        state: Vec<cli::StateFilter>,
        /// Only this session (id prefix, or `self`) and its subagents; searches the last 30 days.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// Case-insensitive substring of a session title or subagent description/type.
        #[arg(long = "match", value_name = "TEXT")]
        needle: Option<String>,
        /// One line per subagent with its parent session id (JSON: flat array with `session_id`).
        #[arg(long)]
        flat: bool,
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
        /// One JSON object per item: {"kind":"prompt|text|thinking|tool|result", ...}.
        #[arg(long)]
        json: bool,
    },
    /// Block until the given sessions/subagents finish (exit 0 all ok; 3 finished but a subagent
    /// failed or was killed; 2 on timeout; 1 if not found).
    Wait {
        /// Ids or unique prefixes (`self` is not allowed: it would never finish).
        #[arg(required = true)]
        ids: Vec<String>,
        /// Give up after this many seconds (default: wait forever).
        #[arg(long, value_name = "SECS")]
        timeout: Option<f64>,
        /// Poll interval in milliseconds.
        #[arg(long, value_name = "MS", default_value_t = 1000)]
        poll: u64,
    },
    /// Print an agent's final answer: its last assistant text (or SubagentHandback report).
    Result {
        id: String,
        /// One JSON object: id, kind, session_id, state, finished, text.
        #[arg(long)]
        json: bool,
    },
    /// Manage kg's Claude Code hooks (exact states + desktop notifications).
    Hooks {
        #[command(subcommand)]
        action: HooksCmd,
    },
    /// Claude Code status line command: records your plan limits (5h / 7d) for kg and prints them.
    Statusline {
        /// Another status line command to run first (same stdin); its output is shown before kg's.
        #[arg(long, value_name = "COMMAND")]
        then: Option<String>,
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
    let window = if cli.hours > 0.0 && cli.hours.is_finite() {
        std::time::Duration::from_secs_f64(cli.hours * 3600.0)
    } else {
        std::time::Duration::MAX // --hours 0: no limit
    };
    match cli.cmd {
        Some(Cmd::Ls {
            json,
            state,
            session,
            needle,
            flat,
        }) => cli::ls(
            window,
            &cli::LsOpts {
                json,
                flat,
                states: state,
                session,
                needle,
            },
        ),
        Some(Cmd::Tail {
            id,
            follow,
            items,
            full,
            json,
        }) => cli::tail(&id, follow, items, full, json),
        Some(Cmd::Wait { ids, timeout, poll }) => {
            let timeout = timeout.map(|s| std::time::Duration::from_secs_f64(s.max(0.0)));
            let poll = std::time::Duration::from_millis(poll.max(50));
            let code = cli::wait(&ids, timeout, poll)?.exit_code();
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Some(Cmd::Result { id, json }) => cli::result(&id, json),
        Some(Cmd::Statusline { then }) => statusline::run_statusline(then.as_deref()),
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
                    match statusline::install_statusline(&settings, &bin)? {
                        statusline::StatusInstall::Installed
                        | statusline::StatusInstall::AlreadyInstalled => {
                            println!("status line: installed");
                        }
                        statusline::StatusInstall::KeptExisting(cmd) => println!(
                            "status line: kept your existing one ({cmd}); to show kg usage chain it: kg statusline --then '{cmd}'"
                        ),
                    }
                }
                HooksCmd::Uninstall => {
                    if hooks::uninstall(&settings)? {
                        println!("kg hooks removed from {}", settings.display());
                    } else {
                        println!("no kg hooks found in {}", settings.display());
                    }
                    if statusline::uninstall_statusline(&settings)? {
                        println!("kg status line removed");
                    }
                }
                HooksCmd::Status => {
                    let on = hooks::is_installed(&settings);
                    println!(
                        "hooks: {}  ({})",
                        if on { "installed" } else { "not installed" },
                        settings.display()
                    );
                    println!("events: {}", hooks::events_path().display());
                    println!(
                        "status line: {}  ({})",
                        if statusline::is_installed(&settings) {
                            "installed"
                        } else {
                            "not installed"
                        },
                        statusline::usage_path().display()
                    );
                }
            }
            Ok(())
        }
        None => {
            let dir = match cli.dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            install_crash_log();
            app::run(window, dir, cli.claude_args)
        }
    }
}

/// The TUI owns the screen, so a panic message would vanish with it. Also
/// write it to ~/.local/state/kg/crash.log (ratatui restores the terminal).
fn install_crash_log() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let dir = hooks::state_dir();
        let _ = std::fs::create_dir_all(&dir);
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bt = std::backtrace::Backtrace::force_capture();
        let entry = format!(
            "=== kg {} crashed at unix {secs} ===\n{info}\n{bt}\n",
            env!("CARGO_PKG_VERSION")
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("crash.log"))
        {
            use std::io::Write;
            let _ = f.write_all(entry.as_bytes());
        }
        previous(info);
        eprintln!(
            "kg crashed; details were saved to {}",
            dir.join("crash.log").display()
        );
    }));
}
