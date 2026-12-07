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
| `--state S`          | Agents in state `working`, `needs-input`, `idle`, `done` or `inactive`; repeat or comma-separate |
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
finishes (`done  a1b2c3d4e5  find where tokens are verified`), nothing else. A subagent is
finished when it is `done`; a session when it is `idle` or `inactive`.

| Exit code | Meaning                                                                     |
|-----------|-----------------------------------------------------------------------------|
| 0         | All finished                                                                |
| 2         | `--timeout` reached; the still-running ones are printed as `running  <id>  <state>  <label>` |
| 1         | An id was not found or is ambiguous                                         |

Keep `--timeout` below your Bash tool's own timeout (2 minutes by default, 10 at most: for
`--timeout 600` give the Bash call a 600000 ms timeout or run it in the background), and call it
again if it exits 2. `self` is refused here: your own session never finishes while you wait.

## `kg result <id> [--json]`

Prints an agent's final answer and nothing else: the message of its `SubagentHandback` report,
or else its last assistant text. Exits 1 if it has none yet. If the agent is still running the
text is printed anyway, with a warning on stderr. `--json` prints
`{"id","kind","session_id","state","finished","text"}`.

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
kg wait a1b2c3d4e5 f6a7b8c9d0 --timeout 600   # exit 0: all done; 2: still running, call again
kg result a1b2c3d4e5                          # each one's answer
```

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
