<div align="center">

# King's Gambit &nbsp;`kg`

**Command every Claude Code agent from one terminal.**<br>
See all sessions and their subagents live, read what each one is doing, fork a session into a
parallel agent, and keep an eye on your plan limits.

[![CI](https://github.com/GodGotzi/kings-gambit/actions/workflows/ci.yml/badge.svg)](https://github.com/GodGotzi/kings-gambit/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/GodGotzi/kings-gambit?display_name=tag&sort=semver)](https://github.com/GodGotzi/kings-gambit/releases/latest)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-blue.svg)](LICENSE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg?logo=rust)](https://www.rust-lang.org)
![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)
[![Built with ratatui](https://img.shields.io/badge/built%20with-ratatui-5b3ef0)](https://ratatui.rs)

<br>

<img src="docs/img/board.png" alt="kg: sessions and subagents on the left, the live transcript of the selected session on the right" width="900">

</div>

Claude Code tucks its subagents behind a small button at the bottom of the screen and you can't
see what they are doing. `kg` puts everything in front of you, in one window, with the mouse or
the keyboard. (The name comes from Arthur Leywin's *King's Gambit* in *The Beginning After the
End*, which splits his mind into parallel threads. That is the whole connection.)

## Features

- **Every session and subagent as a tree**, with live state: working, needs input, idle, done,
  inactive. Finished and idle things fold away, so the board shows what is happening *now*.
- **Background commands and monitors** a session started (Bash `run_in_background`, Monitor) are
  listed under it like subagents: `$` for a command, `◉` for a monitor. Select one to see the live
  output tail or the events it caught; finished ones fold away with the subagents.
- **Full live transcripts** of any session or subagent: text, thinking, tool calls and results.
  Read-only; `kg` never writes to Claude's files.
- **Files panel and diff tab**: the project tree of the selected session with git status and
  `+N −M` per file and folder; click a file to see its diff. Works in a parent folder of several
  repos too, and shows a plain tree where there is no git (`.gitignore` respected).
- **Embedded terminals**: start or resume Claude sessions inside `kg` and switch between them.
  No tmux needed.
- **Forks**: a second agent with the same context, running in parallel, known to the main agent.
- **Exact states and desktop notifications** through Claude Code hooks: know the moment a session
  needs you.
- **sudo and interactive commands for Claude**: `sudo -A` asks for the password in kg (it never
  reaches Claude), `kg run` runs installers and other prompting commands in a kg shell where you
  answer, and shells you share can be read by Claude.
- **Usage view** (`Ctrl+U`): plan limits and token totals without typing `/usage`.
- **Scriptable**: `kg ls --json`, `kg tail`, `kg wait`, `kg result`, so agents can watch each
  other.
- **Full mouse support** and simple keys. Single binary, written in Rust.

## Screenshots

<table>
<tr>
<td width="50%"><img src="docs/img/finished.png" alt="Folded finished subagents, with a failed one marked in red"></td>
<td width="50%"><img src="docs/img/subagent.png" alt="The live transcript of one subagent"></td>
</tr>
<tr>
<td align="center"><b>Subagents at a glance.</b> Working ones show what they do right now;
finished ones fold away; failures are marked ✗.</td>
<td align="center"><b>Read any subagent.</b> Select it to follow its transcript live.</td>
</tr>
<tr>
<td width="50%"><img src="docs/img/fork.png" alt="A forked session nested under its parent, with its own subagent"></td>
<td width="50%"><img src="docs/img/usage.png" alt="The usage popup with plan limits and token totals"></td>
</tr>
<tr>
<td align="center"><b>Forks.</b> A parallel agent with the same context, nested under its main
session together with its own subagents.</td>
<td align="center"><b>Usage.</b> <code>Ctrl+U</code> shows plan limits and token totals.</td>
</tr>
<tr>
<td colspan="2"><img src="docs/img/diff.png" alt="The files panel with change counts and the diff of the selected file next to the transcript tabs"></td>
</tr>
<tr>
<td colspan="2" align="center"><b>Files and diffs.</b> The selected session's project tree with git status and
line counts; click a file to open its diff (unified or side by side) in a tab.</td>
</tr>
<tr>
<td width="50%"><img src="docs/img/tasks-shell.png" alt="A background command selected: its live output tail"></td>
<td width="50%"><img src="docs/img/tasks-monitor.png" alt="A monitor selected: the events it caught"></td>
</tr>
<tr>
<td align="center"><b>Background commands</b> (<code>$</code>) a session started: select one to follow
its output.</td>
<td align="center"><b>Monitors</b> (<code>◉</code>) with the events they caught. Finished ones fold away;
failures are marked ✗.</td>
</tr>
<tr>
<td width="50%"><img src="docs/img/sudo.png" alt="The sudo password popup showing the command and the session that asks"></td>
<td width="50%"><img src="docs/img/run.png" alt="The approval popup for a command Claude wants to run in a kg shell"></td>
</tr>
<tr>
<td align="center"><b>sudo for Claude.</b> <code>sudo -A</code> asks for the password here, masked; it
goes straight to sudo and never reaches Claude.</td>
<td align="center"><b>Interactive commands.</b> <code>kg run</code> asks first, then runs the command in
a kg shell where you answer its prompts; Claude gets the output.</td>
</tr>
<tr>
<td colspan="2"><img src="docs/img/shell.png" alt="A shared shell pane, marked shared in the list"></td>
</tr>
<tr>
<td colspan="2" align="center"><b>Shells.</b> <code>s</code> opens a terminal in kg; <code>S</code> shares it, so Claude
can read its output with <code>kg shell tail</code>.</td>
</tr>
</table>

*(Screenshots show fictional demo data, generated by [scripts/demo-data.py](scripts/demo-data.py).)*

## Install

Requires the [`claude`](https://claude.com/claude-code) CLI on your `PATH`.

```sh
cargo install --git https://github.com/GodGotzi/kings-gambit    # builds and installs `kg` into ~/.cargo/bin
```

Needs Rust 1.89 or newer. No Rust? Download a prebuilt binary for Linux or macOS (x86_64 and
ARM64) from the [releases page](https://github.com/GodGotzi/kings-gambit/releases/latest), or see
**[docs/install.md](docs/install.md)** for every platform: prebuilt binaries with checksums, AUR,
Homebrew, building from source, Windows and troubleshooting.

| Platform | Status |
|----------|--------|
| Linux    | Supported (developed on CachyOS + Hyprland). |
| macOS    | Supported; desktop notifications implemented but only tested on Linux so far. |
| Windows  | Compiles and passes CI's `cargo check`; not run on a real Windows machine yet. WSL2 works like Linux. |

## Quick start

```sh
kg                              # open the board
kg -C ~/code/myproj             # new sessions start in this directory
kg -- --model opus              # pass extra args to every claude kg launches
kg hooks install                # recommended: exact states, notifications, usage (see below)
```

Press `n` (or click **New**) to start a session, click its terminal to type into it, and press
`Ctrl+Q` to step back out. Press `?` for help and `Ctrl+U` for usage.

### Hooks and notifications (recommended)

```sh
kg hooks install      # registers `kg hook` in ~/.claude/settings.json (backup written first)
kg hooks status
kg hooks uninstall    # removes only kg's entries
```

With hooks installed, Claude Code tells `kg` about every event directly, so:

- **States are exact and instant.** `needs input` means Claude really is showing a permission
  prompt or waiting for you, with its message shown in the list.
- **Desktop notifications** pop up when a session needs you (via `notify-send`). Clicking one
  focuses the kg window (on Hyprland) and selects that session. No notification is sent for the
  session you are currently typing into.

Environment: `KG_NOTIFY=0` turns notifications off; `KG_NOTIFY_STOP=1` also notifies when Claude
finishes a turn. Sessions started before installing need a restart to pick up the hooks.

## sudo and interactive commands

Claude Code's Bash tool has no terminal, so `sudo` cannot ask for a password and interactive
commands (installers asking questions, `ssh` host-key prompts, ...) hang or fail. With kg running
and `kg hooks install` done, Claude gets three ways around that:

- **`sudo -A <cmd>`**: `kg hooks install` sets `SUDO_ASKPASS` for Claude sessions (in the `env`
  of `~/.claude/settings.json`) to a small wrapper that runs `kg askpass`. sudo calls it, kg shows
  a password prompt with the command that asks, you type the password (or deny), and it goes
  straight back to sudo.
- **`kg run -- <cmd>`**: kg shows an approval prompt with the command and its directory. Once you
  approve, the command runs in a kg shell pane where you can type passwords and answers yourself;
  Claude gets its output and exit code (`126` if you deny it).
- **Shared shells**: shell panes can be shared with Claude, which reads their output with
  `kg shell list` and `kg shell tail <name>` (output only, never your keystrokes).

**Your password never reaches Claude or the disk.** It travels from kg's prompt over a private
Unix socket (`~/.local/state/kg/kg.sock`, mode 0600 in a 0700 directory) to `kg askpass`, which
prints it only to sudo's pipe; it is not logged, and kg wipes its copies after use. Shared-shell
logs contain only terminal output, and password prompts do not echo. If kg is not running,
`kg askpass` asks on the terminal when there is one, and otherwise fails with a clear message.

Setup is part of `kg hooks install` (Linux and macOS). A `SUDO_ASKPASS` you already set is kept
and reported; `kg hooks uninstall` removes only kg's value and the wrapper. With it installed,
kg's SessionStart hook tells each new session to use `sudo -A` and `kg run` and never to ask
you for a password. sudo's own credential cache (`timestamp_timeout`) applies as usual.

## Controls

**Mouse**

- Click a session or subagent to select it; double-click to open it.
- Click the terminal to type into it; click the board to leave it.
- The scroll wheel scrolls whatever is under the pointer: transcript, terminal scrollback, or
  the list.
- Click `… +N lines` to expand tool output.
- Click the **Terminal** / **Log** tabs and the footer buttons.
- Click **↓ live** to return to live output.

`kg` captures the mouse, so hold `Shift` while dragging to select text natively (kitty,
alacritty and most terminals).

**Keyboard**

| Key                | Action                                                              |
|--------------------|---------------------------------------------------------------------|
| `↑` / `↓`, `j`/`k` | Select                                                              |
| `Enter`            | Open: focus a kg-run session's terminal, or resume a session from another terminal inside `kg` |
| `n`                | New session in the launch directory                                 |
| `f`                | Fork the selected session (see below)                               |
| `t`                | Focus the Files panel (`c` changed only, `n` next change, `Enter` opens the diff) |
| `p`                | Pin the Files panel to the directory `kg` was started in (press again to follow the selected session) |
| `Ctrl+U`           | Usage: plan limits and token totals                                 |
| `b`                | Send a fork's result back to its main session                       |
| `x`                | Close a kg-run session (press twice)                                |
| `Tab`              | Switch Terminal / Log                                               |
| `PgUp` / `PgDn`    | Scroll                                                              |
| `End`              | Back to live output                                                 |
| `e`                | Expand tool output                                                  |
| `?`                | Help                                                                |
| `q`                | Quit (twice if sessions are running; they end when `kg` quits)      |

Inside a terminal every key goes to Claude; `Ctrl+Q` (or `F12`) returns to the board.

### Forks: a second agent with the same knowledge

Press `f` (or click **Fork**) on a session to start a copy of it that shares its whole
conversation and runs in parallel inside kg (`claude --resume <id> --fork-session`). Give it a
task, or leave the task empty for an open side conversation, like `/btw` but able to do real
work.

- Forks are listed under their main session with a `⑂` marker and have their own terminal.
- With hooks installed (`kg hooks install`), the main session is told about its forks: on your
  next prompt, and right after a tool call when a fork finishes, Claude Code adds a short note to
  its context with what each fork is doing and the finished fork's summary.
- **Send back** (`b`) pastes a fork's result into the main session's input box for you to review
  and send.

## States

| State         | Marker  | Meaning                                                                |
|---------------|---------|------------------------------------------------------------------------|
| `working`     | green ● | Transcript is changing right now                                       |
| `needs input` | gold ●  | Waiting for you: exact with hooks; otherwise a pending tool quiet >6s  |
| `idle`        | cyan ●  | Finished its turn; waiting for you                                     |
| `done`        | gray ●  | Subagent reported completion                                           |
| `inactive`    | dim ●   | Nothing for a while, and not finished                                  |

## CLI

```sh
kg                                # the TUI
kg ls [--json] [--flat]           # list sessions and subagents
      [--state S] [--session ID|self] [--match TEXT]
kg tail <id> [-f] [-n N] [--full] [--json]
                                  # print a transcript (-f follows)
kg wait <id>... [--timeout SECS]  # block until agents finish (exit 0 ok, 3 some failed, 2 timeout)
kg result <id> [--json]           # an agent's final answer
kg hooks install|uninstall|status # Claude Code hooks: exact states, notifications, forks, sudo
kg askpass [PROMPT]               # SUDO_ASKPASS helper: the password is typed in kg
kg run [--timeout S] [--cwd D] -- CMD...
                                  # run an interactive command in kg after approval
kg shell list [--json]            # shells shared with Claude
kg shell tail [NAME] [-n N] [-f] [--json]
kg statusline [--then CMD]        # status line command: records plan limits for kg
```

Ids can be any unique prefix; `self` means the session the command runs in (Claude Code sets
`CLAUDE_CODE_SESSION_ID` for its tools).

Global options: `--hours H` sets the history window (default 6, `0` = no limit), `-C/--dir DIR` sets where new
sessions start, and anything after `--` is passed through to `claude`.

`kg ls --json` and `kg tail` are designed to be read by Claude itself, so an agent can keep an
eye on its own background subagents or sibling sessions. See
[docs/claude-integration.md](docs/claude-integration.md) and
[examples/CLAUDE.md.snippet](examples/CLAUDE.md.snippet).

## Usage (plan limits)

`kg hooks install` also registers `kg statusline` as Claude Code's `statusLine` command. Claude
Code pipes session JSON to that command; for claude.ai **Pro/Max/Ultra** subscribers it contains
`rate_limits.five_hour` and `rate_limits.seven_day` (percent used and reset time, the numbers
`/usage` shows). kg stores them in `~/.local/state/kg/usage.json` (mode 0600) and shows e.g.
`5h 23% ↻2h10m · 7d 41% ↻3d`. The status bar of Claude itself shows the same line.

Press **Ctrl+U** (or `u`; **F10** while typing into a session; or click the `5h … · 7d …` chip in
the header) to open the usage popup: plan limits with bars and reset times, plus token totals
for the last 5 hours, today and 7 days by model and session, computed locally from the
transcripts.

- Needs a subscription plan and at least one API response in a session since the data
  first appears then; windows that have reset are dropped. The numbers update whenever any
  Claude session refreshes its status line.
- kg **never reads credentials** (`~/.claude/.credentials.json` or tokens) and makes no network
  requests; the status line payload is the only source.
- An existing `statusLine` that is not kg's is never overwritten. Keep it and add kg by chaining:
  set the command to `kg statusline --then '<your command>'` (your output is shown first, then
  ` │ ` and the usage; your command receives the same JSON on stdin).
- `kg hooks uninstall` removes only kg's status line; `kg hooks status` shows its state.

## How it works

- **Discovery.** Claude Code writes transcripts to
  `~/.claude/projects/<encoded-cwd>/<session>.jsonl`, and subagent transcripts to
  `<session>/subagents/agent-<id>.jsonl` with a `.meta.json` beside each. `kg` polls these
  files and tails them. It is strictly **read-only**: it never modifies them. Sessions started
  in other terminals show up too.
- **State.** From Claude Code hook events when `kg hooks install` was run (`kg hook` appends each
  event to `~/.local/state/kg/events.jsonl`, which the TUI tails). Without hooks, inferred from
  file modification time and the last transcript entry.
- **Embedded terminals.** New sessions run as `claude --session-id <uuid>` on a pseudo-terminal
  owned by `kg`; resume uses `claude --resume <id>`. `KG_CLAUDE` overrides the `claude` binary,
  and `KG_SESSION` is set in the child's environment. Sessions run by `kg` end when `kg` quits.

## Roadmap

- Send a prompt to an agent straight from the board
- A git worktree per session
- Persistent sessions via a background daemon
- An orchestrator agent that dispatches tasks to subagents

## Credits

Ideas inspired by [bjornjee/agent-dashboard](https://github.com/bjornjee/agent-dashboard) (MIT, Go)
and [ashokDevs/multea](https://github.com/ashokDevs/multea) (MIT, TypeScript). No code was copied.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
