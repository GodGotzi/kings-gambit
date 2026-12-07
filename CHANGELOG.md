# Changelog

All notable changes to King's Gambit (`kg`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-07
### Added

- Screenshots for background tasks and the sudo popup; the README shows fewer, larger ones.
- Background commands (Bash `run_in_background`) and Monitors are listed under their session like
  subagents, with `$` / `◉` icons, state and age. The detail view shows the output tail or the
  monitor's events. Also in `kg ls` and `kg ls --json` (`tasks`).
- sudo and interactive commands for Claude (the Bash tool has no terminal):
  - `kg askpass`, a `SUDO_ASKPASS` helper: `sudo -A` asks for the password in kg (prompt shows the
    command). The password goes over kg's private socket straight to sudo; it never reaches
    Claude, a log or the disk. Without kg it asks on the terminal, or fails with a clear message.
  - `kg run [--timeout SECS] [--cwd DIR] -- CMD...`: after the user approves in kg, the command
    runs in a kg shell pane where the user answers prompts; its output is streamed back and
    `kg run` exits with its code (126 denied, 124 timeout, 125 kg quit, 1 kg not running).
  - `kg shell list [--json]` and `kg shell tail [NAME] [-n N] [-f] [--json]`: read the output of
    shell panes the user shared, with exit codes.
  - `kg hooks install` writes a `kg-askpass` wrapper to kg's state directory and sets
    `env.SUDO_ASKPASS` in `~/.claude/settings.json` (an existing value is kept; `uninstall` removes
    only kg's; `status` shows it). With it installed, the SessionStart hook tells Claude to use
    `sudo -A` and `kg run` and never to ask for a password.

## [0.3.1] - 2026-12-07

### Added

- `p` pins the Files panel to the directory `kg` was started in, instead of the selected
  session's working directory (which can differ, e.g. for a session started in `~`); press `p`
  again to follow the selected session. The panel title shows `⌂ launch dir` while pinned.

### Changed

- README: screenshots now show the Files panel and the diff tab, with a feature list, platform
  table and keys for `t` and `Ctrl+U`. `scripts/demo-data.py` can create a small git repository for
  the demo sessions. No code changes.

## [0.3.0] - 2026-12-07

### Added

- Files panel under the session list: the selected session's project tree with git status and
  `+N −M` line counts per file and folder (`t` focuses it, **Files** button toggles it, `c` shows
  only changed files, `n` jumps to the next change).
- The Files panel also works outside a git repository: in a parent folder of several repos it shows
  one tree with each repo's status and line counts (diffs open in the repo that owns the file), and
  in a folder without git it shows a plain tree with collapsible folders. `.gitignore` files
  (and the global git ignore) are honoured everywhere; `.git`, `node_modules` and hidden folders such
  as `.cache` are skipped. Plain trees go at most 4 subfolder levels deep (so a home directory
  stays usable); a folder cut off there gets a `…` entry. Repositories show all their files.
- Diff tab next to Terminal and Log: the file's diff against `HEAD` with line numbers and word-level
  highlights, refreshed every 2 s, unified or side by side (`s`), hunk navigation with `n` / `p`,
  `Esc` closes it.
- README with badges and screenshots; `scripts/demo-data.py` generates the fictional demo data.

### Fixed

- A forked session now shows its own subagents (and its folded finished ones) nested under the fork
  row in the session list.

## [0.2.0] - 2026-12-07

Stable on Linux and macOS; native Windows now compiles (checked in CI, not yet run on a real
Windows machine). See [docs/RELEASE-PLAN.md](docs/RELEASE-PLAN.md) for what comes next.

### Added

- Usage view: `Ctrl+U` (or `u`, or `F10` while typing into a session, or a click on the header
  chip) opens a popup with your plan limits (5-hour and 7-day percent used and time to reset, the
  numbers `/usage` shows) and token totals for the last 5 hours, today and 7 days, by model and by
  session, computed from the transcripts. The header shows e.g. `5h 24% · 7d 74%`, coloured by
  level. The limits come from Claude Code's `statusLine` payload via the new `kg statusline`
  command, installed by `kg hooks install` (an existing status line is never overwritten; chain
  it with `kg statusline --then`). Plan limits need a Pro/Max/Ultra plan. kg never reads your
  credentials and makes no network requests.

- Hot upgrade: restart into a newly installed `kg` binary without stopping the Claude sessions
  running inside it.
- Desktop notifications on macOS (`terminal-notifier` or `osascript`). Written and unit-tested on
  Linux only; not yet run on a Mac.
- Subagent outcome: `ok`, `failed` or `killed` instead of a plain `done`, shown as a red ✗ in the
  list, in `kg ls --json` and `kg result --json`, via `kg ls --state failed`, and as exit code 3 of
  `kg wait`.
- Search box (`/`) in the TUI, and a clickable "needs input" chip (`!`) that jumps to the next
  session waiting for you.
- Crash log at `~/.local/state/kg/crash.log` when the TUI panics.
- Subagent live activity next to working subagents, and a minimum-size screen for tiny terminals.
- CI on GitHub Actions: rustfmt, clippy and tests on Linux and macOS, an MSRV check, and a
  Windows `cargo check`.
- Tag-triggered release workflow: prebuilt `kg` binaries for Linux (x86_64, aarch64) and macOS
  (x86_64, aarch64) with a `SHA256SUMS` file, attached to a GitHub Release.
- Packaging templates: AUR `kings-gambit-git` PKGBUILD and a Homebrew formula for a tap.
- This changelog.

### Security

- The state directory is created `0700` and `events.jsonl`, `forks.json` and the notification
  files `0600`; appends and rotation of the event log are serialised with `flock`, so concurrent
  hooks cannot lose events.

### Fixed

- `CLAUDE_CONFIG_DIR` is honoured by session discovery, not only by `kg hooks`.
- Closing a fork removes it from the fork registry; old finished forks are pruned after 7 days.

- Windows: the Unix-only parts of the notification and hook code are gated, so `cargo check`
  passes with `-D warnings` on `x86_64-pc-windows-msvc`.

### Changed

- `Cargo.toml` declares `rust-version = "1.89"` (minimum supported Rust version), plus `readme`,
  `keywords` and `categories`.

## [0.1.0] - 2026-12-07

First public version. Linux is supported; macOS builds and runs without desktop notifications;
native Windows does not compile yet (use WSL2).

### Added

- Terminal UI (Rust + ratatui) listing every Claude Code session and its subagents as a tree with
  live states: `working`, `needs input`, `idle`, `done`, `inactive`.
- Live transcript view for each session and subagent: text, thinking, tool calls and results,
  with expandable tool output. Transcripts under `~/.claude/projects` are read strictly read-only.
- Embedded terminals: start new Claude sessions or resume existing ones inside `kg` on
  pseudo-terminals, no tmux needed. `Ctrl+Q` / `F12` returns to the board.
- Full mouse support (click, double-click, wheel, tabs, footer buttons) and mouse forwarding to
  child applications that request it.
- Forks: `f` starts a copy of a session with its full context (`claude --resume --fork-session`),
  nested under its parent; `b` sends a fork's result back to the main session. With hooks, the
  main session is told about its forks.
- Claude Code hooks: `kg hooks install|uninstall|status` registers `kg hook` in `settings.json`
  (backup first, atomic, idempotent, keeps other hooks). Hook events give exact, instant states and
  Claude's message for sessions that need input.
- Desktop notifications via `notify-send` when a session needs input; clicking one focuses `kg` on
  Hyprland and selects the session. `KG_NOTIFY=0` / `KG_NOTIFY_STOP=1`.
- CLI for humans and agents: `kg ls [--json] [--flat] [--state] [--session ID|self] [--match]`,
  `kg tail <id> [-f] [--json]`, `kg wait`, `kg result`; `--hours` history window (`0` = no limit),
  `-C/--dir`, and pass-through arguments after `--`.
- UX from beta testing: minimum-size screen, responsive header, ellipsized rows, stable list order,
  recently finished subagents stay visible, live activity per subagent, folded rows for finished
  subagents and long-idle sessions.
- Crash log and `CLAUDE_CONFIG_DIR` support for `kg hooks`.
- Documentation: README, `docs/install.md`, `docs/claude-integration.md`, `docs/RELEASE-PLAN.md`.

[Unreleased]: https://github.com/GodGotzi/kings-gambit/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/GodGotzi/kings-gambit/compare/v0.3.1...v0.4.0
[0.1.0]: https://github.com/GodGotzi/kings-gambit/releases/tag/v0.1.0
