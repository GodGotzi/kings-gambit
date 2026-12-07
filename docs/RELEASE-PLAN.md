# Release plan: v0.1 to v1.0

Status as of 2026-12-07: v0.1.0 on branch `kg-v0.1`. Linux works; macOS should build but has no
notifications; native Windows does not compile (see [install.md](install.md)).

## What is missing

### Platform support

- [ ] Windows compile fix: gate `spawn_helper` and its `std::os::unix::process::CommandExt` /
      `.process_group(0)` behind `#[cfg(unix)]` (`src/notify.rs:285-298`), with a Windows stub.
- [ ] Notification backends behind one trait: `notify-send` (Linux), `osascript` /
      `terminal-notifier` (macOS), PowerShell toast or `winrt-notification` (Windows).
- [ ] Click-to-focus beyond Hyprland: sway/i3 (`swaymsg`), GNOME/KDE best effort, macOS `open -a`.
- [ ] Hook command quoting that works under Windows shells (`src/hooks.rs:423-431`); avoid
      `canonicalize()` verbatim `\\?\` paths (`src/main.rs:89`).
- [ ] `short_path` and transcript path handling with `\` separators (`src/discovery.rs:215-224`).
- [ ] Honour `CLAUDE_CONFIG_DIR` for session discovery too (`src/discovery.rs:64`); today only
      `kg hooks` honours it.
- [ ] Platform-native state dir (`dirs::state_dir()` / `%LOCALAPPDATA%`) instead of a Unix-style fallback.
- [ ] Verify ConPTY behaviour (resize, Ctrl+Q, mouse, bracketed paste) in Windows Terminal.
- [ ] Verify transcript tailing while Claude holds files open on Windows.

### Packaging and distribution

- [ ] GitHub Releases with prebuilt binaries: `cargo-dist` (preferred, generates installers and
      checksums) or a hand-written Actions matrix. Targets: `x86_64/aarch64-unknown-linux-gnu`
      (consider musl for portability), `x86_64/aarch64-apple-darwin`, `x86_64-pc-windows-msvc`.
- [ ] Shell and PowerShell installer scripts (cargo-dist provides both).
- [ ] crates.io: check whether `kings-gambit` is free (`cargo search kings-gambit`), reserve it early;
      the binary is `kg`. Add `readme`, `keywords`, `categories` and `rust-version` to `Cargo.toml`.
- [ ] AUR: `kings-gambit-git` first, then `kings-gambit` (source) and `kings-gambit-bin`.
- [ ] Homebrew tap (`GodGotzi/homebrew-tap`), fed by cargo-dist.
- [ ] Later: winget, Scoop bucket, `.deb`/`.rpm` via `cargo-deb` / `cargo-generate-rpm`, Nix flake.

### CI

- [ ] GitHub Actions: `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` on
      ubuntu, macos and windows (Windows may be allowed to fail until the port lands).
- [ ] MSRV job (Rust 1.85, edition 2024) and `cargo deny` / `cargo audit`.
- [ ] Release workflow triggered by tags `v*`.
- [ ] Cache with `Swatinem/rust-cache`.

### Product gaps

- [ ] Send a prompt to an agent from the board.
- [ ] Git worktree per session.
- [x] Cost / usage panel (v0.2: plan limits + local token totals; no cost in USD).
- [ ] Persistent sessions through a background daemon (today sessions die with `kg`).
- [ ] Orchestrator agent dispatching to subagents.
- [ ] Session search / filter, rename, and pinned sessions.
- [ ] Configurable keybindings and colours.

### Quality

- [ ] Integration tests with a headless PTY harness: run `kg` in a PTY with a fake `claude`
      (`KG_CLAUDE` already allows this), feed keys and mouse events, assert on a `vt100` screen.
- [ ] Fixture-based tests for transcript parsing against real Claude Code transcript samples, and a
      tolerance policy for format changes in new Claude Code versions.
- [ ] Crash log: panic hook that restores the terminal and writes a report to
      `$XDG_STATE_HOME/kg/crash.log`; `kg --version` includes build info.
- [ ] Config file `~/.config/kg/config.toml`: history window, notification options, terminal
      scrollback, default claude args, colours, keybindings. Env vars keep priority.
- [ ] Performance check with hundreds of sessions and multi-hundred-MB transcripts.

### Docs

- [ ] `docs/install.md` (done) kept in sync with packaging.
- [ ] CHANGELOG.md (Keep a Changelog format).
- [ ] Screenshots / asciinema recording in the README.
- [ ] Man page and shell completions (`clap_complete`, `clap_mangen`).
- [ ] CONTRIBUTING.md and issue templates; a troubleshooting FAQ.

### Security and privacy notes (document before 1.0)

- `kg` reads Claude Code transcripts under `~/.claude/projects` locally and strictly read-only. Nothing
  is sent over the network by `kg` itself. State it in the README.
- `kg hooks install` registers a **local binary** (absolute path) that Claude Code runs on every hook
  event, with the hook JSON on stdin. Hook payloads (prompts, file paths, tool inputs) are appended to
  `~/.local/state/kg/events.jsonl`: document this, set file mode 0600, and add log rotation / size cap.
- The notification helper runs `sh -c` with a fixed script; notification text comes from transcripts
  and hook messages, so keep arguments passed as argv (never interpolated into the script) and cover
  this with tests.
- Settings edits are atomic and backed up; document how to inspect and revert.
- Embedded sessions inherit kg's environment; document it.

## Milestones

### v0.2: Stable on Linux and macOS

- [x] CI (fmt, clippy, test) on Linux and macOS
- [x] macOS notifications (`terminal-notifier` / `osascript`), written but **not yet tested on a Mac**
- [x] `CLAUDE_CONFIG_DIR` respected everywhere
- [x] events.jsonl: 0600 permissions and size cap / rotation
- [x] Crash log and panic hook that restores the terminal
- [x] CHANGELOG.md, `rust-version` in Cargo.toml
- [x] Tag-triggered GitHub Release with Linux and macOS binaries and checksums
- [x] AUR `-git` package
- [x] Findings from beta testers triaged (see below)

### v0.3: Windows and quality

- [ ] Windows compile fix and native Windows CI job green
- [ ] Windows notifications; hook quoting for Windows
- [ ] Windows binaries in releases; Scoop manifest
- [ ] Headless PTY integration tests (fake `claude`)
- [ ] `~/.config/kg/config.toml`
- [ ] Homebrew tap; crates.io publish
- [ ] Click-to-focus on sway/i3
- [ ] Screenshots, completions and man page

### v1.0: Complete and dependable

- [ ] At least one of: prompt-to-agent from the board, or cost/usage panel
- [ ] Decision on daemon / persistent sessions (ship, or document as post-1.0)
- [ ] Three platforms supported, documented and tested on CI
- [ ] Stable CLI (`kg ls --json`, `kg tail`) and documented JSON schema; semver promise
- [ ] Security and privacy section in README
- [ ] No known crashes in beta; a full release candidate (`v1.0.0-rc.1`) tested by beta testers
- [ ] winget submission (may follow 1.0)

## Release checklist

1. All milestone items done; `main` is green on CI for all platforms.
2. `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
3. Bump `version` in `Cargo.toml` (and regenerate `Cargo.lock`).
4. Update `CHANGELOG.md`: move "Unreleased" under the new version and date.
5. Update README/docs if CLI flags, env vars or platform status changed.
6. Commit `Release vX.Y.Z`, then tag: `git tag -s vX.Y.Z -m "vX.Y.Z" && git push --tags`.
7. CI builds binaries for all targets and attaches them to the GitHub Release.
8. Generate `SHA256SUMS` (cargo-dist does this) and verify one download on each platform.
9. `cargo publish` (after `cargo publish --dry-run`).
10. Update AUR, Homebrew tap, Scoop/winget manifests with the new version and checksums.
11. Smoke test on a clean machine: install, `kg`, `kg hooks install`, `kg hooks uninstall`.
12. Announce; open a milestone for the next version.

## Findings from beta testers

Three Claude agents (Sonnet) each built a small project while using kg (a Python todo CLI,
a Node REST API, a terminal game) and reported back on 2026-12-07.

**Fixed right after the test (in v0.1):**
- Header cut off its counts on narrow terminals → right side now gives way first.
- No message on tiny terminals → "needs at least 60×12" screen.
- Long names hid state and age → names shorten with "…", state/age stay visible.
- Finished subagents folded away instantly → they stay visible for 2 minutes.
- List order jumped between refreshes → stable first-seen order.
- Log flooded with "Async agent launched…" boilerplate → one line for Agent/Task results.
- Folded rows weren't discoverable → footer hint and Help entry.
- "1 sessions" grammar; inactive view now lists the sessions.
- Live activity (current tool call) shown next to working subagents.
- CLI for orchestrating agents: `kg wait`, `kg result`, `kg ls` filters, `kg tail --json`.

**Still open (prioritised):**
1. Success vs failure vs killed for subagents (today "done" says nothing about errors).
2. Link problems across agents (agent B's tests fail because of agent A's output).
3. Search/filter box in the TUI once there are 12+ sessions; jump to next "needs input".
4. Resizable or wider left pane.
5. Copy/export a transcript from the TUI.
6. `kg send <id> "message"` to message a running session from the CLI.
7. Explain *why* a session counts as inactive (shown, but terse).
