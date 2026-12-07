# Installing King's Gambit (`kg`)

`kg` is a single Rust binary. To build it you need Rust 1.89 or newer (the `rust-version` in
`Cargo.toml`); to run it, the `claude` CLI and a terminal with truecolor and a font that has
box-drawing glyphs. From v0.2 on, prebuilt binaries and packages are available too (see below).

| Platform | Status |
|----------|--------|
| Linux | Supported. Developed and tested on CachyOS with Hyprland. |
| macOS | Should build and run (all dependencies are cross-platform). Untested by the author. Desktop notifications do **not** work yet. |
| Windows | Native build: not supported yet (see below). Use WSL2, which behaves like Linux. |

## Prebuilt binaries (from v0.2)

> Available once v0.2.0 is tagged. Until then, build from source (see the platform sections below).

Every tagged release on [GitHub Releases](https://github.com/GodGotzi/kings-gambit/releases) has
tarballs for:

| Target | Platform |
|--------|----------|
| `x86_64-unknown-linux-gnu` | Linux x86_64 (glibc 2.35 or newer) |
| `aarch64-unknown-linux-gnu` | Linux ARM64 (glibc 2.35 or newer) |
| `x86_64-apple-darwin` | macOS Intel |
| `aarch64-apple-darwin` | macOS Apple Silicon |

Each `kg-<version>-<target>.tar.gz` contains `kg`, `README.md` and `LICENSE`; `SHA256SUMS` lists
the checksums.

```sh
version=0.2.0
target=x86_64-unknown-linux-gnu          # pick yours from the table
base=https://github.com/GodGotzi/kings-gambit/releases/download/v$version
curl -LO "$base/kg-$version-$target.tar.gz"
curl -LO "$base/SHA256SUMS"
sha256sum --ignore-missing -c SHA256SUMS  # macOS: shasum -a 256 --ignore-missing -c SHA256SUMS
tar xzf "kg-$version-$target.tar.gz"
install -Dm755 "kg-$version-$target/kg" ~/.local/bin/kg
```

On macOS the binary is not notarized; if Gatekeeper blocks it, run
`xattr -d com.apple.quarantine ~/.local/bin/kg` (or use Homebrew, below).

### Arch Linux / CachyOS (AUR)

> The AUR package is published together with v0.2. The PKGBUILD lives in
> [`packaging/aur/kings-gambit-git`](../packaging/aur/kings-gambit-git/PKGBUILD).

```sh
paru -S kings-gambit-git      # or: yay -S kings-gambit-git
```

`kings-gambit-git` builds the latest `main` with cargo and installs `/usr/bin/kg`. Optional:
`libnotify` for desktop notifications. Claude Code itself is not in the official repos; install it
from the AUR or with npm.

### Homebrew (macOS and Linux)

> Available once v0.2.0 is tagged and the tap `GodGotzi/homebrew-tap` is published. The formula
> template is [`packaging/homebrew/kg.rb`](../packaging/homebrew/kg.rb).

```sh
brew install GodGotzi/tap/kg
```

## Linux

### 1. Install Rust

Pick one. A distro package is fine as long as it is recent enough (`rustc --version` >= 1.89).

```sh
# Arch / CachyOS
sudo pacman -S rust git            # or: sudo pacman -S rustup && rustup default stable

# Debian / Ubuntu (distro rustc is often too old; rustup is the safe choice)
sudo apt install build-essential git curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Fedora
sudo dnf install rust cargo git gcc
# or the rustup one-liner above
```

### 2. Install `kg`

```sh
# from GitHub
cargo install --git https://github.com/GodGotzi/kings-gambit

# or from a local clone
git clone https://github.com/GodGotzi/kings-gambit
cd kings-gambit
cargo install --path .
```

The binary is called `kg` and lands in `~/.cargo/bin`. Make sure that directory is on your `PATH`
(rustup adds it to your shell profile; a distro `cargo` does not always):

```sh
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.profile     # bash/zsh; fish: fish_add_path ~/.cargo/bin
```

If you prefer `~/.local/bin`: `cargo build --release && install -Dm755 target/release/kg ~/.local/bin/kg`.
Either way, run `which kg` afterwards. Note that `kg hooks install` records the absolute path of the
binary, so install it where it will stay.

### 3. Notifications (optional)

Desktop notifications use `notify-send` from libnotify, and a notification daemon (mako, dunst,
swaync, GNOME Shell, KDE Plasma and so on) must be running.

```sh
sudo pacman -S libnotify          # Arch / CachyOS
sudo apt install libnotify-bin    # Debian / Ubuntu
sudo dnf install libnotify        # Fedora
```

Clicking a notification focuses the kg window **on Hyprland only** (it uses `hyprctl` and matches the
window title `King's Gambit`). On other compositors and desktops the notification still appears, but
click-to-focus does nothing; kg still selects the session next time you look at it.

## macOS

```sh
brew install rustup git
rustup default stable                      # rustup-init via Homebrew; follow its PATH note
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.zprofile

cargo install --git https://github.com/GodGotzi/kings-gambit
```

Everything `kg` uses (PTYs, transcripts under `~/.claude`, state under `~/.local/state/kg`) works on
macOS. `~/.local/state/kg` is used because `XDG_STATE_HOME` is honoured and otherwise falls back to
that path, even on macOS.

**Notifications are not implemented on macOS.** The helper in `src/notify.rs` shells out to
`notify-send`, which does not exist there; the helper detects that and silently does nothing. An
`osascript` / `terminal-notifier` backend is planned (see RELEASE-PLAN.md). The board itself,
exact states from hooks, and the transcript viewer all work. You can install `notify-send` via
Homebrew-compatible shims, but this is untested and click-to-focus will not work.

Terminal.app works but has weak truecolor support; prefer iTerm2, kitty, WezTerm or Alacritty.

## Windows

**Native Windows is not supported yet.** Use WSL2.

### Recommended: WSL2

1. In an administrator PowerShell: `wsl --install -d Ubuntu`, then reboot and create your user.
2. Open the Ubuntu shell and follow the **Debian / Ubuntu** steps above (rustup, then `cargo install`).
3. Install Claude Code **inside WSL** (it keeps its config in the WSL home, `~/.claude`). `kg` and
   `claude` must run in the same environment, because `kg` reads `~/.claude/projects`.
4. Run `kg` from Windows Terminal (WSL profile). Notifications are not forwarded to Windows; there is
   no desktop notification support under WSL yet.
5. Keep your projects on the WSL filesystem (`~/code`), not under `/mnt/c`, for speed.

### Native Windows: experimental / planned

`portable-pty` supports ConPTY, and ratatui/crossterm work in Windows Terminal, so a port is realistic,
but the code has known blockers. This was checked by reading the code, not by compiling for Windows.

- `src/notify.rs:286-297`: `std::os::unix::process::CommandExt` and `.process_group(0)` do not exist
  on Windows. This is a **compile error**, because the `use` is not behind `#[cfg(unix)]`.
- `src/notify.rs:49-66, 287`: the helper is a POSIX `sh` script (`notify-send`, `timeout`, `hyprctl`).
  There is no `sh` on a stock Windows.
- `src/hooks.rs:423-431`: the hook command is written with POSIX single-quote quoting
  (`'/path/kg' hook`). Claude Code on Windows runs hooks through a different shell, so paths with
  spaces would break.
- `src/main.rs:89`: `current_exe()?.canonicalize()` returns a `\\?\C:\...` verbatim path on Windows,
  which is an awkward thing to put into `settings.json`.
- `src/discovery.rs:64` uses `~/.claude` via `dirs::home_dir()` (`%USERPROFILE%\.claude` on
  Windows, which matches Claude Code); `src/discovery.rs:217-222` (`short_path`) only understands
  `/` separators.
- `src/hooks.rs:84`: the state fallback is `~\.local\state\kg`, which works but is unidiomatic.
- Untested: reading transcripts while Claude Code has them open (Windows file locking and sharing).

Not blockers: `src/hooks.rs:353-360` already has a `#[cfg(not(unix))]` fallback.

## Common setup (all platforms)

### The `claude` CLI

`kg` launches `claude` for new sessions, so Claude Code must be installed and logged in:

```sh
claude --version
```

To use another binary or a wrapper, set `KG_CLAUDE=/path/to/claude`. Arguments after `--` are passed
to every claude that `kg` starts: `kg -- --model opus`.

### First run

```sh
kg                       # open the board
kg -C ~/code/myproj      # new sessions start in this directory
```

Press `n` for a new session, click the terminal to type into it, `Ctrl+Q` (or `F12`) to return to
the board, `?` for help, `q` to quit. Sessions started by `kg` end when `kg` quits. Sessions started
in other terminals show up automatically.

### Hooks (recommended)

```sh
kg hooks install
kg hooks status
kg hooks uninstall
```

`kg hooks install` edits `settings.json` in your Claude config directory (`~/.claude`, or
`$CLAUDE_CONFIG_DIR`):

- It adds one `{"type":"command","command":"<absolute path to kg> hook"}` entry to the Claude Code
  hook events `kg` listens to. Your other settings and hooks are left alone.
- Before the first change it copies the file to `settings.json.kg-backup` (only once; an existing
  backup is never overwritten).
- The write is atomic (temp file plus rename) and file permissions are preserved.
- Running it again is safe, and it updates the path if you moved the binary.

`kg hooks uninstall` removes only kg's entries (and the `hooks` key if nothing else is left). It does
not delete the backup. Re-run `kg hooks install` after moving or reinstalling `kg` somewhere else.

Hooks only apply to Claude sessions **started after** installing; restart running sessions.

What the hooks give you: exact `needs input` / `idle` states, notification messages, and desktop
notifications. Events are appended to `~/.local/state/kg/events.jsonl`.

### Environment variables

| Variable | Effect |
|----------|--------|
| `KG_CLAUDE` | Path or name of the `claude` binary to launch (default `claude`). |
| `KG_NOTIFY=0` | Disable desktop notifications. |
| `KG_NOTIFY_STOP=1` | Also notify when Claude finishes a turn (default: only when it needs you). |
| `XDG_STATE_HOME` | State directory is `$XDG_STATE_HOME/kg`, default `~/.local/state/kg`. |
| `CLAUDE_CONFIG_DIR` | Where `kg hooks` finds `settings.json`. See the caveat below. |
| `KG_SESSION` | Set by `kg` inside sessions it starts; you normally do not touch it. |

Caveat: `CLAUDE_CONFIG_DIR` is honoured by `kg hooks install/uninstall`, but session discovery
currently always reads `~/.claude/projects` (`src/discovery.rs:64`). If you relocate your Claude
config, kg will not find the transcripts. Symlink `~/.claude` as a workaround.

### Terminal recommendations

Any modern terminal with truecolor and mouse support: kitty, Alacritty, WezTerm, Ghostty, iTerm2
(macOS), Windows Terminal (for WSL). Use a font with box-drawing and symbol glyphs; a Nerd Font or
JetBrains Mono / Fira Code are fine.

`kg` captures the mouse, so **hold Shift while dragging** to select text with the terminal's native
selection (on some macOS terminals use Option).

### Troubleshooting

| Problem | Fix |
|---------|-----|
| `starting claude` error / session closes instantly | `claude` is not on `PATH` for the shell that runs `kg`. Check `which claude`, or set `KG_CLAUDE=/full/path/to/claude`. |
| `kg: command not found` after install | `~/.cargo/bin` is not on `PATH`; open a new shell or add it (see above). |
| States stay approximate, no `needs input` message | Hooks are not installed (`kg hooks status`), or the session was started before installing: restart it. Check that the path in `settings.json` still exists. |
| No desktop notification | Is `notify-send` installed and a notification daemon running? Test `notify-send hi`. Is `KG_NOTIFY=0` set? Notifications are skipped for the session you are typing into, and are rate limited per session. On macOS and Windows they are not implemented. |
| Notification click does not focus kg | Only supported on Hyprland. |
| Garbled or missing glyphs (`●`, `├─`, boxes) | Use a font with box-drawing and geometric shapes, and a UTF-8 locale (`locale` should say UTF-8). |
| Mouse does nothing inside tmux | `set -g mouse on` in `~/.tmux.conf`, then `tmux source-file ~/.tmux.conf`. Also needs `set -g default-terminal "tmux-256color"` and `set -ga terminal-overrides ",*:RGB"` for colours. |
| Cannot select or copy text | Hold Shift while dragging. |
| Sessions from another terminal are missing | Only sessions active within `--hours` (default 6) are listed: `kg --hours 24`. |
| `kg hooks install` fails to write | Check permissions of `~/.claude/settings.json`; the file must be valid JSON (kg refuses to rewrite a file it cannot parse). Your original is in `settings.json.kg-backup`. |

## Uninstall

```sh
kg hooks uninstall                 # remove kg's entries from settings.json
cargo uninstall kings-gambit       # or: rm ~/.local/bin/kg
rm -rf ~/.local/state/kg           # event log and notification state
rm ~/.claude/settings.json.kg-backup   # optional, once you are happy with settings.json
```
