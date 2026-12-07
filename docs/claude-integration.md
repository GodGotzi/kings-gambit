# Using `kg` from inside Claude

`kg` is not only a TUI for you. Its `ls` and `tail` subcommands are plain, non-interactive
commands, so a Claude agent can call them through its Bash tool to watch its own background
subagents, or sibling sessions working on the same repo.

Everything is read from Claude Code's transcript files under `~/.claude/projects`. Nothing is
modified, so these commands are safe to run at any time.

## `kg ls --json`

Lists every session active in the history window (default 6 hours; change with `--hours`),
with its subagents.

```sh
kg ls --json
kg ls --json --hours 24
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

## Recipes

**Find your own session.** Sessions started by `kg` have `KG_SESSION` set in their
environment; otherwise, match on `cwd` and the most recent `last_active_secs_ago`.

```sh
kg ls --json | jq --arg s "$KG_SESSION" '.[] | select(.id == $s)'
```

**Check on your background subagents.**

```sh
kg ls --json | jq --arg s "$KG_SESSION" \
  '.[] | select(.id == $s) | .subagents[] | {id, description, state, last_active_secs_ago}'
kg tail <subagent-id> -n 20
```

**See what sibling sessions in this repo are doing** (to avoid editing the same files):

```sh
kg ls --json | jq --arg cwd "$PWD" '.[] | select(.cwd == $cwd) | {id, title, state}'
kg tail <session-id> -n 10
```

**Spot an agent stuck on a permission prompt.**

```sh
kg ls --json | jq '[.[] | ., .subagents[]] | map(select(.state == "needs input")) | .[] | {id, state}'
```

## Teaching Claude about it

Paste [`examples/CLAUDE.md.snippet`](../examples/CLAUDE.md.snippet) into `~/.claude/CLAUDE.md`
(or a project's `CLAUDE.md`) so every session knows these commands exist.
