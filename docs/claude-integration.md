# Using `kg` from inside Claude

`kg` is not only a TUI for you. Its `ls`, `tail`, `wait` and `result` subcommands are plain,
non-interactive commands, so a Claude agent can call them through its Bash tool to orchestrate
its own background subagents, or watch sibling sessions working on the same repo.

Everything is read from Claude Code's transcript files under `~/.claude/projects`. Nothing is
modified, so these commands are safe to run at any time.

## `kg ls --json`

Lists every session active in the history window (default 6 hours; change with `--hours`,
`--hours 0` means no limit), with its subagents.

```sh
kg ls --json
kg ls --json --hours 24
```

Filters (they apply to both the human and the `--json` output):

| Flag                 | Keeps                                                                       |
|----------------------|-----------------------------------------------------------------------------|
| `--state S`          | Agents in state `working`, `needs-input`, `idle`, `done` or `inactive`, or `failed` (done subagents whose outcome is `failed` or `killed`); repeat or comma-separate |
| `--session ID`       | Only that session (id prefix, or `self`) and its subagents; looks back 30 days |
| `--match TEXT`       | Case-insensitive substring of a session title, subagent description or agent type |
| `--flat`             | One line per subagent, with its parent session id                           |

A session is listed if it matches itself or still has a matching subagent; a session whose
title matches keeps all its subagents (subject to `--state`). With `--flat --json` the output
is a flat array of subagent objects, each with an extra `session_id` key.

```sh
kg ls --session self --flat --state working,needs-input
kg ls --state done --flat --json
kg ls --match auth
kg ls --session self --flat --state failed   # subagents that failed or were killed
```

Example output:

```json
[
  {
    "id": "3f6c1a52-9d0e-4b8e-a1f4-7c2b5e9d0a11",
    "title": "refactor auth middleware",
    "cwd": "/home/me/code/myproj",
    "state": "working",
    "last_active_secs_ago": 3,
    "transcript": "/home/me/.claude/projects/-home-me-code-myproj/3f6c1a52-9d0e-4b8e-a1f4-7c2b5e9d0a11.jsonl",
    "subagents": [
      {
        "id": "a1b2c3d4e5f6",
        "agent_type": "Explore",
        "description": "find where tokens are verified",
        "model": "claude-sonnet-4-5",
        "state": "done",
        "outcome": "ok",
        "last_active_secs_ago": 41,
        "transcript": "/home/me/.claude/projects/-home-me-code-myproj/3f6c1a52-9d0e-4b8e-a1f4-7c2b5e9d0a11/subagents/agent-a1b2c3d4e5f6.jsonl"
      }
    ]
  }
]
```

`model` may be `null` when the subagent's metadata does not record it.

`state` is one of:

| State         | Meaning                                                                |
|---------------|------------------------------------------------------------------------|
| `working`     | Transcript is changing right now                                       |
| `needs input` | Asked for a tool and has been quiet for >6s; often a permission prompt |
| `idle`        | Finished its turn                                                      |
| `done`        | Subagent reported completion                                           |
| `inactive`    | Nothing for a while, and not finished                                  |

Subagents also have an `outcome`, which says how a `done` subagent ended:

| Outcome   | Meaning                                                                          |
|-----------|----------------------------------------------------------------------------------|
| `ok`      | Finished normally (Claude Code reported it completed, or it ended its turn)      |
| `failed`  | Terminated by an error, e.g. an API error or a usage limit                       |
| `killed`  | Stopped by the user or its parent (TaskStop, Esc)                                |
| `unknown` | Still running, or no reliable signal                                             |

It comes from the task notification the parent received for the subagent (if the subagent has
not written anything since, i.e. was not resumed), else from the end of the subagent's own
transcript: a synthetic API error message means `failed`, a `[Request interrupted…]` entry
means `killed`. `ok` means the agent stopped normally, not that its work is correct: read its
result. A failed or killed subagent counts as `done` even if its metadata never said finished.
In the human `kg ls` output they show as `done ✗ failed` / `done ✗ killed`.

## `kg tail <id>`

Prints a transcript (text, thinking, tool calls and results) for a session or subagent.
Any unique prefix of the id works.

```sh
kg tail a1b2 -n 20        # last 20 items
kg tail a1b2 -n 0 --full  # everything, untruncated
kg tail a1b2 -f           # follow; blocks, so avoid it in a Bash tool call
```

Prefer `-n` with a small number: transcripts can be long, and a short tail is usually enough
to tell whether an agent is progressing, stuck, or done.

`--json` prints one JSON object per item instead: `{"kind":"prompt","text":…}`,
`{"kind":"text","text":…}`, `{"kind":"thinking","text":…}`, `{"kind":"tool","name":…,"summary":…}`,
`{"kind":"result","text":…,"is_error":false}`. Thinking and results are clipped to 8 lines unless
`--full`; a clipped item has `"more_lines": N`.

## `kg wait <id>... [--timeout SECS] [--poll MS]`

Blocks until every given session or subagent has finished, printing one line per agent as it
finishes (`done  a1b2c3d4e5  find where tokens are verified`), nothing else. A subagent that
failed or was killed is printed as `failed  <id>  <label>` or `killed  <id>  <label>` instead.
A subagent is finished when it is `done`; a session when it is `idle` or `inactive`.

| Exit code | Meaning                                                                     |
|-----------|-----------------------------------------------------------------------------|
| 0         | All finished, none failed                                                   |
| 3         | All finished, but at least one subagent failed or was killed                |
| 2         | `--timeout` reached; the still-running ones are printed as `running  <id>  <state>  <label>` |
| 1         | An id was not found or is ambiguous                                         |

Keep `--timeout` below your Bash tool's own timeout (2 minutes by default, 10 at most: for
`--timeout 600` give the Bash call a 600000 ms timeout or run it in the background), and call it
again if it exits 2. `self` is refused here: your own session never finishes while you wait.

## `kg result <id> [--json]`

Prints an agent's final answer and nothing else: the message of its `SubagentHandback` report,
or else its last assistant text. Exits 1 if it has none yet. If the agent is still running the
text is printed anyway, with a warning on stderr; likewise if it failed or was killed (the text
is then whatever it said last, not a finished answer). `--json` prints
`{"id","kind","session_id","state","outcome","finished","text"}`; `outcome` is as in `kg ls`
(always `unknown` for a session).

## sudo and interactive commands

The Bash tool has no terminal, so prompts cannot be answered there. With kg running and
`kg hooks install` done (which sets `SUDO_ASKPASS`), use these instead. kg's SessionStart hook
reminds every session of them.

**`sudo -A <cmd>`.** sudo runs kg's askpass helper; the user sees a password prompt in kg with
the command, and types the password there. Claude never sees it, so **never ask the user for
their password** and never put one on a command line. If the user denies, sudo fails like a
wrong password (`kg: password request denied` on stderr). If kg is not running, it fails with
`kg askpass: kg is not running and there is no terminal; ...`: ask the user to start kg, or to
run the command themselves.

**`kg run [--timeout SECS] [--cwd DIR] -- <cmd> [args...]`** for anything else that prompts
(installers asking questions, `passwd`, `ssh` asking about host keys, a `sudo` that ignores `-A`).
kg shows an approval prompt; once approved the command runs in a kg shell pane where the user
answers. `kg run` prints `kg: running in shell <name> ...` on stderr, streams the command's output
(ANSI-stripped) to stdout, and exits with its exit code.

| Exit code | Meaning                                                                       |
|-----------|-------------------------------------------------------------------------------|
| N         | The command's own exit code                                                   |
| 126       | The user denied running it                                                    |
| 124       | `--timeout` reached: still waiting for approval, or the command keeps running in kg (then follow it with `kg shell tail <name> -f`) |
| 125       | kg quit before the command finished                                           |
| 1         | kg is not running (nobody could approve it)                                   |

It blocks while the user answers, so run long commands in the background (or with
`--timeout`, below your Bash tool's own timeout) and check back.

**`kg shell list [--json]`** lists the shell panes the user shared with you (and `kg run` shells):
name, state (`running` or `exit N`), last output, title, working directory. `--json` gives an
array of `{"name","title","argv","command","cwd","started_ms","exit","running","session",
"last_write_ms","size","log"}`.

**`kg shell tail [NAME] [-n N] [-f] [--json]`** prints the last `N` lines (default 50, `0` = all)
of a shell's output; without a name, the most recently active shell. The exit code, when known,
is printed on stderr (`kg: shell run-1 exited with code 0`). `-f` keeps printing until the
command has exited and gone quiet for a second (an interactive shell is followed until Ctrl+C,
so don't use `-f` on one from the Bash tool). `--json` prints one object with the metadata and
`text`; with `-f`, JSON lines `{"name","text"}` and finally `{"name","exit"}`.

## Ids and `self`

Every command takes a full id or any unique prefix (a leading `agent-` is ignored). An exact id
wins over longer ids that share it as a prefix. Resolution searches the last 30 days.

`self` names your own session. Claude Code sets `CLAUDE_CODE_SESSION_ID` in the environment of
every Bash tool call (in a subagent it is the parent session, which is where the subagent's
siblings live); `kg` uses it, then `KG_SESSION` (set in sessions `kg` launches). If neither is
set, `self` is the most recently modified session whose `cwd` is the current directory.

## Recipes

**Fan out, wait, collect.** Launch background subagents, then:

```sh
kg ls --session self --flat --state working   # their ids
kg wait a1b2c3d4e5 f6a7b8c9d0 --timeout 600   # exit 0: all ok; 3: one failed/killed; 2: call again
kg result a1b2c3d4e5                          # each one's answer
```

On exit 3, `kg ls --session self --flat --state failed` lists the casualties; a subagent that hit
a usage limit can usually be resumed with SendMessage once the limit resets.

**Check on your background subagents.**

```sh
kg ls --session self --flat --json
kg tail <subagent-id> -n 20
```

**See what sibling sessions in this repo are doing** (to avoid editing the same files):

```sh
kg ls --json | jq --arg cwd "$PWD" '.[] | select(.cwd == $cwd) | {id, title, state}'
kg tail <session-id> -n 10
```

**Spot an agent stuck on a permission prompt.**

```sh
kg ls --state needs-input
```

## Teaching Claude about it

Paste [`examples/CLAUDE.md.snippet`](../examples/CLAUDE.md.snippet) into `~/.claude/CLAUDE.md`
(or a project's `CLAUDE.md`) so every session knows these commands exist.
