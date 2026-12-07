# King's Gambit (`kg`)

A terminal harness for running and watching many [Claude Code](https://claude.com/claude-code)
agents at once. The name comes from Arthur Leywin's **King's Gambit** in *The Beginning After
the End*, which splits his mind into parallel threads of thought, much like running many agents.

Claude Code tucks its subagents behind a small button at the bottom of the screen, and you
can't really see what they are doing. `kg` puts everything in front of you:

- a **tree** of every Claude session and its subagents, with live state;
- each subagent's **full live transcript**: text, thinking, tool calls and results;
- **embedded terminals**: start or resume Claude sessions inside `kg` and switch between them in one
  window. No tmux needed.

## The board

```
 KING'S GAMBIT   ● 2 working  ● 1 needs input
 ┌ Sessions ────────────────────────┐┌ Terminal │ Log ───────────────────────────────────┐
 │ ● refactor auth      idle        ││ ● I'll search for where tokens are validated.      │
 │ ├─ ● Explore         working     ││ ∴ the middleware is probably in src/http,          │
 │ └─ ● general-purpose done        ││   check the router first...                        │
 │ ● fix flaky test     needs input ││ ⏺ Grep(pattern="verify_token" path=src)            │
 │ └─ ● Plan            done        ││   ⎿ src/http/auth.rs:42: fn verify_token(...)      │
 │ ● docs pass  (kg)    working     ││ ⏺ Read(src/http/auth.rs)                           │
 │ ├─ ● general-purpose working     ││   ⎿ use jsonwebtoken::{decode, ...}                │
 │ └─ ● Explore         inactive    ││     … +180 lines                                   │
 │                                  ││ ● Found it: verify_token in src/http/auth.rs:42.   │
 └──────────────────────────────────┘└────────────────────────────────────────────────────┘
  [New] [Open] [Close] [Expand] [Help] [Quit]
```

Left: sessions and their subagents. Right: the selection's transcript (**Log**) or, for a session
running inside `kg`, its live **Terminal**.

## Quick start

Requires the `claude` CLI on your `PATH`. Linux is supported; macOS should work (no desktop
notifications yet); on Windows use WSL2 for now.

```sh
cargo install --git https://github.com/GodGotzi/kings-gambit   # installs `kg` into ~/.cargo/bin

kg                              # open the board
kg -C ~/code/myproj             # new sessions start in this directory
kg -- --model opus              # pass extra args to every claude kg launches
```

Full instructions per platform, environment variables and troubleshooting:
**[docs/install.md](docs/install.md)**.

Press `n` (or click **[New]**) to start a session, click its terminal to type into it, and press
`Ctrl+Q` to step back out.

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
kg hooks install|uninstall|status # Claude Code hooks: exact states, notifications, forks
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
