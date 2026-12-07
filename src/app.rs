//! The TUI: sessions and their subagents on the left, the selected one's live
//! terminal or transcript on the right. Everything works by keyboard and mouse.

use crate::changes::{self, FileDiff};
use crate::diffview::DiffView;
use crate::discovery::{Scanner, Session, State, Task, TaskState, ago, short_path};
use crate::forks::{self, Fork};
use crate::hooks::{self, EventLog, HookState};
use crate::ipc::{self, Reply, Request};
use crate::notify;
use crate::pane::{Launch, Pane};
use crate::shelllog::{self, LogWriter, Meta};
use crate::statusline::{self, Plan};
use crate::transcript::{Item, Transcript};
use crate::tree::{self, TreeEvent, TreeHits, TreeState};
use crate::usage::{self, Collector};
use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: Color = Color::Rgb(180, 140, 255);
const GOLD: Color = Color::Rgb(232, 185, 35);
const DIM: Color = Color::DarkGray;
const SEL_BG: Color = Color::Rgb(45, 40, 62);
const BTN_BG: Color = Color::Rgb(50, 50, 64);

const WHEEL_LINES: isize = 3;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Key {
    Session(String),
    Sub(String, String),
    /// A background shell command or monitor of a session (session id, task id).
    Task(String, String),
    /// Collapsible row holding a session's finished subagents and tasks.
    Finished(String),
    /// Collapsible row holding sessions that have gone quiet.
    Older,
    /// A terminal pane (interactive shell or `kg run` command), by name.
    Shell(String),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Mode {
    /// Keys and clicks drive kg.
    Browse,
    /// Keys go to the selected session's terminal.
    Terminal,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    New,
    Open,
    Close,
    Expand,
    Help,
    Quit,
    Upgrade,
    NextNeedsInput,
    Usage,
    Tree,
    PinTree,
    ShowDiff,
    Leave,
    Fork,
    SendBack,
    ForkStart,
    ForkCancel,
    ShowTerminal,
    ShowLog,
    Live,
    /// Open the user's shell in a new terminal pane.
    NewShell,
    /// Share / stop sharing the selected terminal's output with Claude.
    ToggleShare,
    /// Send the typed password / run the command of the request on top.
    ReqAccept,
    /// Cancel the password prompt / deny the command.
    ReqDeny,
}

/// A file diff opened from the tree (shown as a tab in the main area).
struct OpenDiff {
    root: PathBuf,
    path: String,
    diff: FileDiff,
    view: DiffView,
}

struct Armed {
    what: &'static str,
    at: Instant,
}

/// Where things were drawn last frame, for mouse hit-testing.
#[derive(Default)]
struct Hits {
    list: Rect,
    /// Screen row → list entry.
    list_rows: Vec<(u16, Key)>,
    main: Rect,
    main_inner: Rect,
    /// Screen rows of "… +N lines" notes in the transcript.
    expand_rows: Vec<u16>,
    buttons: Vec<(Rect, Action)>,
    tree: Rect,
}

struct App {
    scanner: Scanner,
    window: Duration,
    sessions: Vec<Session>,
    panes: Vec<Pane>,
    rows: Vec<Key>,
    /// Rows drawn with "└─" (last visible child of their session).
    last_child: HashSet<Key>,
    open_finished: HashSet<String>,
    show_older: bool,
    /// Session ids in first-seen order (newest first), for a list that doesn't jump.
    order: Vec<String>,
    /// Registered forks (parallel copies of a session), from forks.json.
    forks: Vec<Fork>,
    /// The "fork this session" prompt, while it is open.
    fork_input: Option<ForkInput>,
    sel: Option<Key>,
    list_offset: usize,
    keep_sel_visible: bool,
    show_log: HashSet<String>,
    mode: Mode,
    transcripts: HashMap<PathBuf, Transcript>,
    cache: Option<RenderCache>,
    scroll_top: Option<usize>,
    expand: bool,
    help: bool,
    status: Option<(String, Instant)>,
    armed: Option<Armed>,
    last_click: Option<(Instant, Key)>,
    hits: Hits,
    launch_dir: PathBuf,
    claude_args: Vec<String>,
    term_size: (u16, u16),
    last_scan: Instant,
    quit: bool,
    /// Claude Code hook events (exact states), if `kg hooks install` was run.
    events: EventLog,
    hook_states: HashMap<String, (HookState, SystemTime, Option<String>)>,
    hooks_on: bool,
    last_active_write: Instant,
    enhanced: bool,
    /// mtime of the kg binary when we started; a newer one means an update is ready.
    exe_started: Option<SystemTime>,
    update_ready: bool,
    last_exe_check: Instant,
    upgrade_requested: bool,
    /// List filter ("/"); `searching` while the user is typing it.
    search: String,
    searching: bool,
    /// Plan limits written by `kg statusline` (what /usage shows), refreshed every 2 s.
    plan: Option<Plan>,
    status_line_on: bool,
    plan_checked: Instant,
    /// Token totals computed from the transcripts, on a background thread.
    local_usage: Collector,
    show_usage: bool,
    changes: changes::Collector,
    tree: TreeState,
    tree_hits: TreeHits,
    show_tree: bool,
    tree_focus: bool,
    diff: Option<OpenDiff>,
    diff_active: bool,
    diff_loaded: Instant,
    /// Terminal panes (interactive shells and `kg run` commands), oldest first.
    shells: Vec<Shell>,
    /// Password prompts and run approvals from `kg askpass` / `kg run`, oldest first.
    requests: Requests,
    /// The socket `kg askpass` / `kg run` talk to (removed when dropped).
    #[cfg(unix)]
    ipc_server: Option<ipc::Server>,
    #[cfg(unix)]
    ipc_rx: Option<std::sync::mpsc::Receiver<ipc::Incoming>>,
}

/// A hook state older than this, with no other sign of life, is not trusted.
const HOOK_STALE: Duration = Duration::from_secs(30 * 60);

struct ForkInput {
    parent: String,
    text: String,
}

struct RenderCache {
    path: PathBuf,
    generation: u64,
    width: u16,
    expand: bool,
    lines: Vec<Line<'static>>,
    notes: Vec<usize>,
}

// ---------- terminals and requests: types and pure helpers ----------

/// Keys and clicks within this time after a request popup appeared are ignored, so
/// typing into a terminal can't approve a command or fill in the password by accident.
const REQUEST_GRACE: Duration = Duration::from_millis(500);
/// How long an ended terminal may wait for its last output before its exit is reported.
const EXIT_GRACE: Duration = Duration::from_secs(1);
/// Longest password accepted, in bytes. The buffer is allocated once at this size and
/// never grows, so no copy of a partial password is left behind by a reallocation.
const MAX_SECRET: usize = 512;

/// A terminal pane: the user's shell (`s`) or a command approved via `kg run`.
struct Shell {
    /// Unique, file-name safe: `shell-N` / `run-N` (also the log's name).
    name: String,
    /// The shell program, or the shell-quoted command.
    title: String,
    /// The `kg run` command; empty for an interactive shell.
    argv: Vec<String>,
    cwd: PathBuf,
    started: SystemTime,
    /// The Claude session that asked for it (`kg run`).
    session: Option<String>,
    /// Output goes to `shelllog` for `kg shell tail`.
    shared: bool,
    pane: Pane,
    /// The `kg run` client waiting for the exit code.
    peer: Option<Box<dyn Peer>>,
    exit_seen: Option<Instant>,
    exit_handled: bool,
}

impl Shell {
    fn meta(&self) -> Meta {
        Meta {
            name: self.name.clone(),
            title: self.title.clone(),
            argv: self.argv.clone(),
            cwd: self.cwd.to_string_lossy().to_string(),
            started: self.started,
            exit: self.pane.exit_code,
            session: self.session.clone(),
        }
    }

    /// The process has ended: tell a waiting `kg run` and record the exit code.
    fn finish(&mut self) -> i32 {
        self.exit_handled = true;
        let code = self.pane.exit_code.unwrap_or(-1);
        if let Some(mut p) = self.peer.take() {
            p.send(&Reply::Exit { code });
        }
        if self.shared {
            let _ = shelllog::write_meta(&self.meta());
        }
        code
    }

    /// End the process (if still running) and report how it ended.
    fn end(&mut self) {
        if self.exit_handled {
            return;
        }
        if self.pane.exited.is_none() {
            self.pane.kill();
            for _ in 0..10 {
                self.pane.poll_exit();
                if self.pane.exited.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.finish();
    }
}

/// The TUI's end of a helper's connection: an `ipc::Conn` on unix, a fake in tests.
trait Peer: Send {
    /// Send a reply; false if the client is gone.
    fn send(&mut self, r: &Reply) -> bool;
    /// True once the client hung up.
    fn hung_up(&self) -> bool;
}

#[cfg(unix)]
impl Peer for ipc::Conn {
    fn send(&mut self, r: &Reply) -> bool {
        self.reply(r).is_ok()
    }
    fn hung_up(&self) -> bool {
        self.is_closed()
    }
}

/// Stands in for a peer that was moved elsewhere.
struct Gone;

impl Peer for Gone {
    fn send(&mut self, _: &Reply) -> bool {
        false
    }
    fn hung_up(&self) -> bool {
        true
    }
}

/// A request waiting for the user.
struct Pending {
    req: Request,
    peer: Box<dyn Peer>,
    /// The password being typed (askpass only). Never drawn, logged or copied;
    /// removed characters are zeroed and the rest is wiped when dropped.
    secret: String,
    /// When the popup first showed it.
    shown: Option<Instant>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        ipc::wipe(&mut self.secret);
    }
}

impl Pending {
    fn push_secret(&mut self, c: char) {
        if !c.is_control() && self.secret.len() + c.len_utf8() <= self.secret.capacity() {
            self.secret.push(c);
        }
    }

    fn pop_secret(&mut self) {
        let Some((i, _)) = self.secret.char_indices().next_back() else {
            return;
        };
        self.truncate_secret(i);
    }

    fn clear_secret(&mut self) {
        self.truncate_secret(0);
    }

    /// Shorten in place, zeroing the removed bytes (plain truncate would leave them).
    fn truncate_secret(&mut self, len: usize) {
        let mut v = std::mem::take(&mut self.secret).into_bytes();
        v[len..].fill(0);
        std::hint::black_box(&v);
        v.truncate(len);
        // Still valid UTF-8: `len` is a char boundary. Same allocation, same capacity.
        self.secret = String::from_utf8(v).unwrap_or_default();
    }
}

/// The queue of password prompts and run approvals, shown one at a time (oldest first).
#[derive(Default)]
struct Requests {
    queue: VecDeque<Pending>,
}

impl Requests {
    fn push(&mut self, req: Request, peer: Box<dyn Peer>) {
        let secret = if matches!(req, Request::Askpass { .. }) {
            String::with_capacity(MAX_SECRET)
        } else {
            String::new()
        };
        self.queue.push_back(Pending {
            req,
            peer,
            secret,
            shown: None,
        });
    }

    /// Drop requests whose client hung up (wiping any typed password); how many.
    fn prune(&mut self) -> usize {
        let before = self.queue.len();
        self.queue.retain(|p| !p.peer.hung_up());
        before - self.queue.len()
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn len(&self) -> usize {
        self.queue.len()
    }

    fn front(&self) -> Option<&Pending> {
        self.queue.front()
    }

    fn front_mut(&mut self) -> Option<&mut Pending> {
        self.queue.front_mut()
    }

    /// Reply to the request on top and remove it.
    fn answer(&mut self, reply: &Reply) -> bool {
        self.queue
            .pop_front()
            .is_some_and(|mut p| p.peer.send(reply))
    }

    /// Send the typed password of the askpass on top, then wipe every copy.
    fn send_secret(&mut self) -> bool {
        let Some(mut p) = self.queue.pop_front() else {
            return false;
        };
        let mut reply = Reply::Secret(std::mem::take(&mut p.secret));
        let ok = p.peer.send(&reply);
        if let Reply::Secret(s) = &mut reply {
            ipc::wipe(s);
        }
        ok
    }

    /// Remove the request on top, keeping its connection (for `kg run`).
    fn take_front(&mut self) -> Option<(Request, Box<dyn Peer>)> {
        let mut p = self.queue.pop_front()?;
        let peer = std::mem::replace(&mut p.peer, Box::new(Gone));
        Some((p.req.clone(), peer))
    }
}

/// `prefix-N` with the smallest N ≥ 1 that is not `taken`, file-name safe.
fn alloc_name(prefix: &str, taken: impl Fn(&str) -> bool) -> String {
    (1u32..)
        .map(|n| shelllog::sanitize(&format!("{prefix}-{n}")))
        .find(|n| !taken(n))
        .unwrap_or_else(|| shelllog::sanitize(prefix))
}

/// One argument as a POSIX shell would need it: bare when safe, else '…' quoted;
/// control characters become visible `$'\n'` escapes so nothing can hide in them.
fn quote_arg(a: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_./=:,+@%^".contains(c);
    if !a.is_empty() && a.chars().all(safe) {
        return a.to_string();
    }
    if !a.chars().any(char::is_control) {
        return format!("'{}'", a.replace('\'', r"'\''"));
    }
    let mut out = String::from("$'");
    for c in a.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\x1b' => out.push_str("\\e"),
            '\'' => out.push_str("\\'"),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// A command line for display, quoted so it reads exactly as it will run.
fn quote_command(argv: &[String]) -> String {
    argv.iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// List rows of the terminals `(name, title, cwd)`, filtered by a lowercase query.
fn shell_rows(shells: &[(String, String, String)], q: &str) -> Vec<Key> {
    shells
        .iter()
        .filter(|(n, t, c)| q.is_empty() || [n, t, c].iter().any(|x| x.to_lowercase().contains(q)))
        .map(|(n, _, _)| Key::Shell(n.clone()))
        .collect()
}

/// Section titles drawn above rows `(row index, title)`: only when terminals are
/// listed, "Terminals" above them and "Sessions" above the first other row.
fn sections(rows: &[Key]) -> Vec<(usize, &'static str)> {
    let is_shell = |k: &Key| matches!(k, Key::Shell(_));
    let Some(first) = rows.iter().position(is_shell) else {
        return Vec::new();
    };
    let mut v = vec![(first, "Terminals")];
    if let Some(i) = rows.iter().position(|k| !is_shell(k)) {
        v.push((i, "Sessions"));
    }
    v
}

#[cfg(unix)]
fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn run(window: Duration, dir: PathBuf, claude_args: Vec<String>) -> Result<()> {
    let mut terminal = ratatui::init();
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    setup_terminal(enhanced);
    let mut app = App::new(window, dir, claude_args);
    app.enhanced = enhanced;
    // Started by an in-place update: take over the sessions of the old process.
    if let Ok(state) = std::env::var("KG_HANDOVER") {
        app.adopt_handover(&state);
    }
    app.start_ipc();
    shelllog::prune_in(&shelllog::dir(), SystemTime::now());
    let result = app.run(&mut terminal);
    app.end_shells();
    teardown_terminal(enhanced);
    drop(app); // ends sessions started inside kg
    result
}

fn setup_terminal(enhanced: bool) {
    let mut out = std::io::stdout();
    let _ = execute!(
        out,
        EnableBracketedPaste,
        EnableMouseCapture,
        crossterm::terminal::SetTitle(notify::WINDOW_TITLE)
    );
    if enhanced {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
}

fn teardown_terminal(enhanced: bool) {
    let mut out = std::io::stdout();
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
}

/// The kg binary on disk (after `cargo install` replaced it, /proc/self/exe
/// reads "… (deleted)").
fn exe_path() -> Option<PathBuf> {
    let p = std::env::current_exe().ok()?;
    let s = p.to_string_lossy();
    Some(PathBuf::from(
        s.strip_suffix(" (deleted)").unwrap_or(&s).to_string(),
    ))
}

fn exe_mtime() -> Option<SystemTime> {
    std::fs::metadata(exe_path()?)
        .and_then(|m| m.modified())
        .ok()
}

impl App {
    fn new(window: Duration, launch_dir: PathBuf, claude_args: Vec<String>) -> Self {
        let mut app = App {
            scanner: Scanner::default(),
            window,
            sessions: Vec::new(),
            panes: Vec::new(),
            rows: Vec::new(),
            last_child: HashSet::new(),
            open_finished: HashSet::new(),
            show_older: false,
            order: Vec::new(),
            forks: Vec::new(),
            fork_input: None,
            sel: None,
            list_offset: 0,
            keep_sel_visible: true,
            show_log: HashSet::new(),
            mode: Mode::Browse,
            transcripts: HashMap::new(),
            cache: None,
            scroll_top: None,
            expand: false,
            help: false,
            status: None,
            armed: None,
            last_click: None,
            hits: Hits::default(),
            launch_dir,
            claude_args,
            term_size: (40, 120),
            last_scan: Instant::now() - Duration::from_secs(60),
            quit: false,
            events: EventLog::new(),
            hook_states: HashMap::new(),
            hooks_on: hooks::is_installed(&hooks::claude_settings_path()),
            last_active_write: Instant::now() - Duration::from_secs(60),
            enhanced: false,
            exe_started: exe_mtime(),
            update_ready: false,
            last_exe_check: Instant::now(),
            upgrade_requested: false,
            search: String::new(),
            searching: false,
            plan: statusline::load(),
            status_line_on: statusline::is_installed(&hooks::claude_settings_path()),
            plan_checked: Instant::now(),
            local_usage: Collector::new(),
            show_usage: false,
            changes: changes::Collector::new(),
            tree: TreeState::new(),
            tree_hits: TreeHits::default(),
            show_tree: true,
            tree_focus: false,
            diff: None,
            diff_active: false,
            diff_loaded: Instant::now(),
            shells: Vec::new(),
            requests: Requests::default(),
            #[cfg(unix)]
            ipc_server: None,
            #[cfg(unix)]
            ipc_rx: None,
        };
        app.poll_events();
        app.rescan();
        app
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        while !self.quit {
            // Hook events make the list update the moment something happens.
            if self.poll_events() || self.last_scan.elapsed() > Duration::from_millis(1500) {
                self.rescan();
            }
            if let Some(id) = notify::take_focus_request() {
                self.rescan();
                if self.session(&id).is_some() {
                    self.mode = Mode::Browse;
                    self.select(Key::Session(id));
                }
            }
            self.mark_active();
            if self.plan_checked.elapsed() > Duration::from_secs(2) {
                self.plan_checked = Instant::now();
                self.plan = statusline::load();
                self.status_line_on = statusline::is_installed(&hooks::claude_settings_path());
            }
            if self.show_usage {
                self.local_usage.refresh();
            }
            if self.diff_active && self.diff_loaded.elapsed() > Duration::from_secs(2) {
                self.reload_diff();
            }
            if self.last_exe_check.elapsed() > Duration::from_secs(3) {
                self.last_exe_check = Instant::now();
                let now = exe_mtime();
                self.update_ready =
                    now.is_some() && self.exe_started.is_some() && now != self.exe_started;
            }
            if std::mem::take(&mut self.upgrade_requested) {
                let err = self.exec_upgrade();
                // Only reached if exec failed: take the screen back and carry on.
                *terminal = ratatui::init();
                setup_terminal(self.enhanced);
                self.flash(format!("update failed: {err:#}"));
            }
            for p in &mut self.panes {
                p.poll_exit();
            }
            self.poll_requests();
            self.poll_shells();
            if self.mode == Mode::Terminal && self.live_pane().is_none() {
                self.mode = Mode::Browse;
            }
            if let Some(path) = self.transcript_path() {
                self.transcripts
                    .entry(path.clone())
                    .or_insert_with(|| Transcript::new(path))
                    .refresh();
            }
            terminal.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(40))? {
                loop {
                    let ev = event::read()?;
                    self.handle(ev);
                    if self.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    // ---------- model ----------

    /// Replace this process with the new kg binary, handing over every running
    /// session (PTY + pid) so nothing is interrupted. Returns only on failure.
    #[cfg(unix)]
    fn exec_upgrade(&mut self) -> anyhow::Error {
        use std::os::unix::process::CommandExt;
        let Some(exe) = exe_path() else {
            return anyhow::anyhow!("cannot find the kg binary");
        };
        let hand: Vec<_> = self.panes.iter().filter_map(|p| p.handover()).collect();
        // Running terminals go along too; pending ipc requests are lost (their
        // sockets are close-on-exec, so the clients see the connection end).
        let shell_hand: Vec<_> = self
            .shells
            .iter()
            .filter_map(|s| s.pane.handover().map(|h| (s, h)))
            .collect();
        let sel_shell = match &self.sel {
            Some(Key::Shell(n)) => Some(n.clone()),
            _ => None,
        };
        let state = serde_json::json!({
            "panes": hand.iter().map(|h| serde_json::json!({
                "session_id": h.session_id, "cwd": h.cwd, "fd": h.fd, "pid": h.pid,
                "rows": h.rows, "cols": h.cols,
            })).collect::<Vec<_>>(),
            "shells": shell_hand.iter().map(|(s, h)| serde_json::json!({
                "name": s.name, "title": s.title, "argv": s.argv, "session": s.session,
                "shared": s.shared, "started_ms": unix_ms(s.started),
                "cwd": h.cwd, "fd": h.fd, "pid": h.pid, "rows": h.rows, "cols": h.cols,
            })).collect::<Vec<_>>(),
            "sel": self.sel_session_id(),
            "sel_shell": sel_shell,
            "order": self.order,
        });
        teardown_terminal(self.enhanced);
        let err = std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .env("KG_HANDOVER", state.to_string())
            .exec();
        for fd in hand
            .iter()
            .map(|h| h.fd)
            .chain(shell_hand.iter().map(|(_, h)| h.fd))
        {
            unsafe { libc::close(fd) };
        }
        err.into()
    }

    #[cfg(not(unix))]
    fn exec_upgrade(&mut self) -> anyhow::Error {
        anyhow::anyhow!("in-place update is not supported on this platform yet")
    }

    #[cfg(unix)]
    fn adopt_handover(&mut self, state: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(state) else {
            return;
        };
        let mut kept = 0;
        for p in v["panes"].as_array().into_iter().flatten() {
            let h = crate::pane::Handover {
                session_id: p["session_id"].as_str().unwrap_or_default().to_string(),
                cwd: PathBuf::from(p["cwd"].as_str().unwrap_or_default()),
                fd: p["fd"].as_i64().unwrap_or(-1) as i32,
                pid: p["pid"].as_i64().unwrap_or(-1) as i32,
                rows: p["rows"].as_u64().unwrap_or(40) as u16,
                cols: p["cols"].as_u64().unwrap_or(120) as u16,
            };
            if h.fd < 0 || h.pid <= 0 || h.session_id.is_empty() {
                continue;
            }
            if let Ok(pane) = Pane::adopt(h) {
                self.panes.push(pane);
                kept += 1;
            }
        }
        let mut terms = 0;
        for s in v["shells"].as_array().into_iter().flatten() {
            let name = s["name"].as_str().unwrap_or_default().to_string();
            let h = crate::pane::Handover {
                session_id: name.clone(),
                cwd: PathBuf::from(s["cwd"].as_str().unwrap_or_default()),
                fd: s["fd"].as_i64().unwrap_or(-1) as i32,
                pid: s["pid"].as_i64().unwrap_or(-1) as i32,
                rows: s["rows"].as_u64().unwrap_or(40) as u16,
                cols: s["cols"].as_u64().unwrap_or(120) as u16,
            };
            if h.fd < 0 || h.pid <= 0 || name.is_empty() {
                continue;
            }
            let cwd = h.cwd.clone();
            let Ok(pane) = Pane::adopt(h) else {
                continue;
            };
            let mut shared = s["shared"].as_bool().unwrap_or(false);
            if shared {
                // Keep appending to the same log.
                shared = LogWriter::create(&name)
                    .and_then(|w| pane.start_capture(w, false))
                    .is_ok();
            }
            let str_list = |x: &serde_json::Value| -> Vec<String> {
                x.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect()
            };
            self.shells.push(Shell {
                title: s["title"].as_str().unwrap_or(&name).to_string(),
                argv: str_list(&s["argv"]),
                cwd,
                started: SystemTime::UNIX_EPOCH
                    + Duration::from_millis(s["started_ms"].as_u64().unwrap_or(0)),
                session: s["session"].as_str().map(str::to_string),
                shared,
                pane,
                peer: None,
                exit_seen: None,
                exit_handled: false,
                name,
            });
            terms += 1;
        }
        if let Some(order) = v["order"].as_array() {
            self.order = order
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect();
        }
        self.rescan();
        if let Some(id) = v["sel"].as_str()
            && self.session(id).is_some()
        {
            self.select(Key::Session(id.to_string()));
        }
        if let Some(n) = v["sel_shell"].as_str()
            && self.shell(n).is_some()
        {
            self.select(Key::Shell(n.to_string()));
        }
        let terms = if terms > 0 {
            format!(", {terms} terminal(s)")
        } else {
            String::new()
        };
        self.flash(format!(
            "updated to kg {} · {kept} session(s){terms} kept running",
            env!("CARGO_PKG_VERSION")
        ));
    }

    #[cfg(not(unix))]
    fn adopt_handover(&mut self, _state: &str) {}

    /// Read new hook events; true if any arrived.
    fn poll_events(&mut self) -> bool {
        let evs = self.events.poll();
        for ev in &evs {
            hooks::apply(&mut self.hook_states, ev);
        }
        !evs.is_empty()
    }

    /// While typing into a session, tell `kg hook` not to notify about it.
    fn mark_active(&mut self) {
        if self.mode != Mode::Terminal || self.last_active_write.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        self.last_active_write = Instant::now();
        if let Some(id) = self.sel_session_id() {
            let path = notify::active_path();
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = crate::hooks::write_private(&path, id.as_bytes());
        }
    }

    /// Prefer the exact state from hooks over the transcript-based guess.
    fn apply_hook_state(&self, s: &mut Session) {
        let Some((st, ts, _)) = self.hook_states.get(&s.id) else {
            return;
        };
        let age = SystemTime::now().duration_since(*ts).unwrap_or_default();
        let subs_working = s.subs.iter().any(|x| x.state == State::Working);
        s.state = match st {
            HookState::NeedsInput => State::Waiting,
            _ if subs_working => State::Working,
            HookState::Working if age < HOOK_STALE || s.state == State::Working => State::Working,
            HookState::Working => s.state,
            HookState::Idle => State::YourTurn,
            HookState::Ended => State::Quiet,
        };
    }

    fn rescan(&mut self) {
        self.last_scan = Instant::now();
        self.forks = forks::load();
        let owned: Vec<String> = self.panes.iter().map(|p| p.session_id.clone()).collect();
        let mut found = self.scanner.scan(self.window, &owned);
        let mut sessions = Vec::new();
        for p in &self.panes {
            match found.iter().position(|s| s.id == p.session_id) {
                Some(i) => sessions.push(found.remove(i)),
                None => sessions.push(Session {
                    id: p.session_id.clone(),
                    path: PathBuf::new(),
                    cwd: p.cwd.to_string_lossy().to_string(),
                    title: "New session".into(),
                    mtime: SystemTime::now(),
                    state: State::YourTurn,
                    subs: Vec::new(),
                    tasks: Vec::new(),
                }),
            }
        }
        // Stable order: a session keeps its place; new ones enter at the top.
        for s in &found {
            if !self.order.contains(&s.id) {
                self.order.insert(0, s.id.clone());
            }
        }
        let pos = |id: &str| {
            self.order
                .iter()
                .position(|x| x == id)
                .unwrap_or(usize::MAX)
        };
        found.sort_by_key(|s| pos(&s.id));
        sessions.extend(found);
        for s in &mut sessions {
            self.apply_hook_state(s);
        }
        self.sessions = sessions;
        self.rebuild_rows();
    }

    /// Lay out the list: live sessions with their running subagents first;
    /// finished subagents and quiet sessions fold into one row each.
    fn rebuild_rows(&mut self) {
        if !self.search.is_empty() {
            return self.rebuild_search_rows();
        }
        let mut rows = shell_rows(&self.shell_labels(), "");
        let mut last = HashSet::new();
        let is_older = |s: &Session| self.is_older(s);
        // A fork is drawn under its parent (when the parent is listed).
        let nested: HashSet<&str> = self
            .forks
            .iter()
            .filter(|f| self.sessions.iter().any(|s| s.id == f.parent))
            .map(|f| f.id.as_str())
            .collect();
        let (live, older): (Vec<&Session>, Vec<&Session>) = self
            .sessions
            .iter()
            .filter(|s| !nested.contains(s.id.as_str()))
            .partition(|s| !is_older(s));
        for s in live {
            self.push_session(s, &mut rows, &mut last, 0);
        }
        if !older.is_empty() {
            rows.push(Key::Older);
            if self.show_older {
                for s in older {
                    self.push_session(s, &mut rows, &mut last, 0);
                }
            }
        }
        self.rows = rows;
        self.last_child = last;
        if self.sel.as_ref().is_none_or(|k| !self.rows.contains(k)) {
            // A hidden subagent's place is taken by its session.
            let parent = match &self.sel {
                Some(Key::Sub(s, _)) | Some(Key::Task(s, _)) | Some(Key::Finished(s)) => {
                    Some(Key::Session(s.clone()))
                }
                _ => None,
            };
            self.sel = parent
                .filter(|p| self.rows.contains(p))
                .or_else(|| self.rows.first().cloned());
        }
    }

    /// A session row followed by its children: forks (each with its own subagents,
    /// recursively), active subagents, then the fold of finished ones.
    fn push_session(
        &self,
        s: &Session,
        rows: &mut Vec<Key>,
        last: &mut HashSet<Key>,
        depth: usize,
    ) {
        rows.push(Key::Session(s.id.clone()));
        let (active, finished): (Vec<_>, Vec<_>) = s.subs.iter().partition(|x| sub_visible(x));
        let (live_tasks, done_tasks): (Vec<_>, Vec<_>) =
            s.tasks.iter().partition(|t| task_visible(t));
        let forks: Vec<&Session> = self
            .forks
            .iter()
            .filter(|f| f.parent == s.id)
            .filter_map(|f| self.sessions.iter().find(|x| x.id == f.id))
            .collect();
        let mut siblings: Vec<Key> = forks.iter().map(|f| Key::Session(f.id.clone())).collect();
        siblings.extend(active.iter().map(|x| Key::Sub(s.id.clone(), x.id.clone())));
        siblings.extend(
            live_tasks
                .iter()
                .map(|t| Key::Task(s.id.clone(), t.info.id.clone())),
        );
        let has_fold = !finished.is_empty() || !done_tasks.is_empty();
        if has_fold {
            siblings.push(Key::Finished(s.id.clone()));
        }
        if let Some(k) = siblings.last() {
            last.insert(k.clone());
        }
        for f in forks {
            if depth < 4 {
                self.push_session(f, rows, last, depth + 1);
            }
        }
        rows.extend(active.iter().map(|x| Key::Sub(s.id.clone(), x.id.clone())));
        rows.extend(
            live_tasks
                .iter()
                .map(|t| Key::Task(s.id.clone(), t.info.id.clone())),
        );
        if has_fold {
            rows.push(Key::Finished(s.id.clone()));
            if self.open_finished.contains(&s.id) {
                rows.extend(
                    finished
                        .iter()
                        .map(|x| Key::Sub(s.id.clone(), x.id.clone())),
                );
                rows.extend(
                    done_tasks
                        .iter()
                        .map(|t| Key::Task(s.id.clone(), t.info.id.clone())),
                );
            }
        }
    }

    /// Left margin of a session's child rows: wider under a nested fork so its
    /// subagents hang below the fork's own row.
    fn lead(&self, sid: &str) -> String {
        let nested = self
            .fork_of(sid)
            .is_some_and(|f| self.session(&f.parent).is_some());
        if !nested {
            "   ".into()
        } else if self.last_child.contains(&Key::Session(sid.to_string())) {
            "      ".into()
        } else {
            "   │  ".into()
        }
    }

    /// While filtering: every matching session, with only its matching subagents.
    fn rebuild_search_rows(&mut self) {
        let q = self.search.to_lowercase();
        let hit = |t: &str| t.to_lowercase().contains(&q);
        let mut rows = shell_rows(&self.shell_labels(), &q);
        let mut last = HashSet::new();
        for s in &self.sessions {
            let task = self.fork_of(&s.id).map(|f| f.task.as_str()).unwrap_or("");
            let self_hit = hit(&s.title) || hit(&s.cwd) || s.id.starts_with(&q) || hit(task);
            let subs: Vec<Key> = s
                .subs
                .iter()
                .filter(|x| hit(&x.description) || hit(&x.agent_type) || x.id.starts_with(&q))
                .map(|x| Key::Sub(s.id.clone(), x.id.clone()))
                .collect();
            let mut subs = subs;
            subs.extend(
                s.tasks
                    .iter()
                    .filter(|t| {
                        hit(&t.info.description)
                            || hit(&t.info.command)
                            || t.info.id.starts_with(&q)
                    })
                    .map(|t| Key::Task(s.id.clone(), t.info.id.clone())),
            );
            if self_hit || !subs.is_empty() {
                rows.push(Key::Session(s.id.clone()));
                if let Some(k) = subs.last() {
                    last.insert(k.clone());
                }
                rows.extend(subs);
            }
        }
        self.rows = rows;
        self.last_child = last;
        if self.sel.as_ref().is_none_or(|k| !self.rows.contains(k)) {
            self.sel = self.rows.first().cloned();
        }
    }

    /// Select the next session that needs input (header chip / key).
    fn next_needs_input(&mut self) {
        let waiting: Vec<String> = self
            .sessions
            .iter()
            .filter(|s| self.needs_input(s))
            .map(|s| s.id.clone())
            .collect();
        if waiting.is_empty() {
            return;
        }
        let cur = self.sel_session_id();
        let i = cur
            .and_then(|c| waiting.iter().position(|w| *w == c))
            .map_or(0, |i| (i + 1) % waiting.len());
        let id = waiting[i].clone();
        // Unfold the inactive group if needed so the row exists.
        if !self.rows.contains(&Key::Session(id.clone())) {
            self.search.clear();
            self.show_older = true;
            self.rebuild_rows();
        }
        self.mode = Mode::Browse;
        self.select(Key::Session(id));
    }

    fn toggle_group(&mut self) -> bool {
        match self.sel.clone() {
            Some(Key::Finished(id)) => {
                if !self.open_finished.remove(&id) {
                    self.open_finished.insert(id);
                }
            }
            Some(Key::Older) => self.show_older = !self.show_older,
            _ => return false,
        }
        self.rebuild_rows();
        true
    }

    fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn pane(&self, id: &str) -> Option<&Pane> {
        self.panes.iter().find(|p| p.session_id == id)
    }

    fn sel_session_id(&self) -> Option<String> {
        match &self.sel {
            Some(Key::Session(s))
            | Some(Key::Sub(s, _))
            | Some(Key::Task(s, _))
            | Some(Key::Finished(s)) => Some(s.clone()),
            _ => None,
        }
    }

    fn shell(&self, name: &str) -> Option<&Shell> {
        self.shells.iter().find(|s| s.name == name)
    }

    /// (name, title, cwd) of every terminal pane, for building list rows.
    fn shell_labels(&self) -> Vec<(String, String, String)> {
        self.shells
            .iter()
            .map(|s| {
                (
                    s.name.clone(),
                    s.title.clone(),
                    s.cwd.to_string_lossy().to_string(),
                )
            })
            .collect()
    }

    /// The selected row's terminal (a kg session or a shell), alive or exited.
    fn sel_pane(&self) -> Option<&Pane> {
        match &self.sel {
            Some(Key::Session(s)) => self.pane(s),
            Some(Key::Shell(n)) => self.shell(n).map(|s| &s.pane),
            _ => None,
        }
    }

    fn sel_pane_mut(&mut self) -> Option<&mut Pane> {
        match self.sel.clone() {
            Some(Key::Session(id)) => self.panes.iter_mut().find(|p| p.session_id == id),
            Some(Key::Shell(n)) => self
                .shells
                .iter_mut()
                .find(|s| s.name == n)
                .map(|s| &mut s.pane),
            _ => None,
        }
    }

    /// The selected terminal, if it runs inside kg and is alive.
    fn live_pane(&self) -> Option<&Pane> {
        self.sel_pane().filter(|p| p.exited.is_none())
    }

    fn live_pane_mut(&mut self) -> Option<&mut Pane> {
        self.sel_pane_mut().filter(|p| p.exited.is_none())
    }

    fn showing_terminal(&self) -> bool {
        !self.diff_active
            && match &self.sel {
                Some(Key::Session(s)) => self.pane(s).is_some() && !self.show_log.contains(s),
                Some(Key::Shell(n)) => self.shell(n).is_some(),
                _ => false,
            }
    }

    fn transcript_path(&self) -> Option<PathBuf> {
        match &self.sel {
            Some(Key::Session(s)) | Some(Key::Finished(s)) => {
                let p = &self.session(s)?.path;
                (!p.as_os_str().is_empty()).then(|| p.clone())
            }
            Some(Key::Sub(s, a)) => Some(
                self.session(s)?
                    .subs
                    .iter()
                    .find(|x| &x.id == a)?
                    .path
                    .clone(),
            ),
            _ => None,
        }
    }

    fn needs_input(&self, s: &Session) -> bool {
        s.state == State::Waiting
            || self
                .pane(&s.id)
                .is_some_and(|p| p.signals.bell.load(Ordering::Relaxed))
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    /// Destructive actions need a second press (or click) within 3 s.
    fn confirm(&mut self, what: &'static str, prompt: &str) -> bool {
        if let Some(a) = &self.armed
            && a.what == what
            && a.at.elapsed() < Duration::from_secs(3)
        {
            self.armed = None;
            return true;
        }
        self.armed = Some(Armed {
            what,
            at: Instant::now(),
        });
        self.flash(prompt.to_string());
        false
    }

    fn select(&mut self, k: Key) {
        if self.sel.as_ref() != Some(&k) {
            self.sel = Some(k);
            self.scroll_top = None;
        }
        self.keep_sel_visible = true;
    }

    fn move_sel(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let i = self
            .sel
            .as_ref()
            .and_then(|k| self.rows.iter().position(|r| r == k))
            .unwrap_or(0);
        let j = (i as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize;
        self.select(self.rows[j].clone());
    }

    // ---------- actions ----------

    fn act(&mut self, a: Action) {
        if !matches!(a, Action::Close | Action::Quit | Action::Open) {
            self.armed = None;
        }
        match a {
            Action::New => {
                self.launch(self.launch_dir.clone(), Launch::New);
            }
            Action::Fork => self.begin_fork(),
            Action::ForkStart => self.start_fork(),
            Action::ForkCancel => self.fork_input = None,
            Action::SendBack => self.send_back(),
            Action::Open => self.open(),
            Action::Close => self.close(),
            Action::Expand => {
                self.expand = !self.expand;
                self.flash(if self.expand {
                    "showing full tool output"
                } else {
                    "tool output shortened"
                });
            }
            Action::Help => self.help = !self.help,
            Action::Upgrade => self.upgrade_requested = true,
            Action::NextNeedsInput => self.next_needs_input(),
            Action::Usage => {
                self.show_usage = !self.show_usage;
                if self.show_usage {
                    self.local_usage.refresh();
                }
            }
            Action::Quit => {
                let live = self.panes.iter().filter(|p| p.exited.is_none()).count();
                let terms = self
                    .shells
                    .iter()
                    .filter(|s| s.pane.exited.is_none())
                    .count();
                let what = if terms == 0 {
                    format!("{live} session(s)")
                } else {
                    format!("{live} session(s) and {terms} terminal(s)")
                };
                if live + terms == 0
                    || self.confirm(
                        "quit",
                        &format!("quit again to confirm: ends {what} running in kg"),
                    )
                {
                    self.quit = true;
                }
            }
            Action::NewShell => {
                let dir = self.launch_dir.clone();
                if let Err(e) = self.spawn_shell(None, dir, None, false) {
                    self.flash(format!("could not start a shell: {e:#}"));
                } else {
                    self.flash("shell started (private) · S shares it with Claude · Ctrl+Q back");
                }
            }
            Action::ToggleShare => self.toggle_share(),
            Action::ReqAccept => self.accept_request(),
            Action::ReqDeny => self.deny_request(),
            Action::PinTree => {
                self.tree.pinned = !self.tree.pinned;
                let msg = if self.tree.pinned {
                    format!(
                        "Files pinned to the launch directory ({})",
                        short_path(&self.launch_dir.to_string_lossy())
                    )
                } else {
                    "Files follow the selected session again".to_string()
                };
                self.flash(msg);
            }
            Action::Tree => {
                // hidden -> focused -> (focused again: hidden); `t` / Esc inside the tree only unfocuses
                if !self.show_tree {
                    self.show_tree = true;
                    self.tree_focus = true;
                } else if !self.tree_focus {
                    self.tree_focus = true;
                } else {
                    self.show_tree = false;
                    self.tree_focus = false;
                }
                self.mode = Mode::Browse;
            }
            Action::ShowDiff => {
                if self.diff.is_some() {
                    self.diff_active = true;
                    self.mode = Mode::Browse;
                }
            }
            Action::Leave => self.mode = Mode::Browse,
            Action::ShowTerminal | Action::ShowLog => {
                self.diff_active = false;
                if matches!(self.sel, Some(Key::Shell(_))) {
                    self.scroll_top = None;
                } else if let Some(Key::Session(id)) = self.sel.clone() {
                    if a == Action::ShowLog {
                        self.show_log.insert(id);
                    } else {
                        self.show_log.remove(&id);
                    }
                    self.scroll_top = None;
                }
            }
            Action::Live => {
                self.scroll_top = None;
                if let Some(p) = self.live_pane_mut() {
                    p.scroll_to_bottom();
                }
            }
        }
    }

    fn launch(&mut self, dir: PathBuf, launch: Launch) -> Option<String> {
        let (rows, cols) = self.term_size;
        match Pane::spawn(dir, launch, &self.claude_args, rows, cols) {
            Ok(p) => {
                let id = p.session_id.clone();
                self.panes.retain(|q| q.session_id != id);
                self.panes.push(p);
                self.rescan();
                self.select(Key::Session(id.clone()));
                self.show_log.remove(&id);
                self.mode = Mode::Terminal;
                self.flash("session started · Ctrl+Q or click the list to go back");
                Some(id)
            }
            Err(e) => {
                self.flash(format!("could not start claude: {e:#}"));
                None
            }
        }
    }

    fn fork_of(&self, id: &str) -> Option<&Fork> {
        self.forks.iter().find(|f| f.id == id)
    }

    /// Open the "fork this session" prompt.
    fn begin_fork(&mut self) {
        let Some(id) = self.sel_session_id() else {
            return;
        };
        let has_history = self
            .session(&id)
            .is_some_and(|s| !s.path.as_os_str().is_empty());
        if !has_history {
            self.flash("nothing to fork yet: send the session a message first");
            return;
        }
        self.mode = Mode::Browse;
        self.fork_input = Some(ForkInput {
            parent: id,
            text: String::new(),
        });
    }

    /// Start the fork: a copy of the parent's conversation, running in parallel.
    fn start_fork(&mut self) {
        let Some(input) = self.fork_input.take() else {
            return;
        };
        let Some(parent) = self.session(&input.parent).cloned() else {
            return;
        };
        let task = input.text.trim().to_string();
        let prompt = (!task.is_empty()).then(|| forks::fork_prompt(&parent.id, &task));
        let dir = PathBuf::from(&parent.cwd);
        let dir = if dir.is_dir() {
            dir
        } else {
            self.launch_dir.clone()
        };
        let launch = Launch::Fork {
            parent: parent.id.clone(),
            prompt,
        };
        if let Some(id) = self.launch(dir, launch) {
            if let Err(e) = forks::add(&id, &parent.id, &task, &parent.cwd) {
                self.flash(format!("fork started, but not registered: {e:#}"));
            } else {
                self.flash(if self.hooks_on {
                    "fork started · the main session will be told about it"
                } else {
                    "fork started · run kg hooks install so the main session learns about it"
                });
            }
            self.rescan();
        }
    }

    /// Paste a fork's result into its parent's prompt (not sent: you review it).
    fn send_back(&mut self) {
        let Some(Key::Session(id)) = self.sel.clone() else {
            return;
        };
        let Some(fork) = self.fork_of(&id).cloned() else {
            self.flash("select a fork (⑂) to send its result back");
            return;
        };
        let result = fork.result.clone().or_else(|| {
            let path = self.session(&id)?.path.clone();
            let mut t = Transcript::new(path);
            t.refresh();
            t.items.iter().rev().find_map(|i| match i {
                Item::Text(x) => Some(x.clone()),
                _ => None,
            })
        });
        let Some(result) = result else {
            self.flash("this fork has no result yet");
            return;
        };
        let parent_live = self.pane(&fork.parent).is_some_and(|p| p.exited.is_none());
        if !parent_live {
            self.flash("the main session isn't running in kg; with hooks it gets this result automatically");
            return;
        }
        let what = if fork.task.is_empty() {
            "side conversation".to_string()
        } else {
            fork.task.clone()
        };
        let text = format!(
            "[Result from fork {} \"{}\"]\n{}",
            &fork.id[..8],
            what,
            result.trim()
        );
        if let Some(p) = self.panes.iter_mut().find(|p| p.session_id == fork.parent) {
            p.paste(&text);
        }
        self.select(Key::Session(fork.parent.clone()));
        self.show_log.remove(&fork.parent);
        self.mode = Mode::Terminal;
        self.flash("result pasted into the main session: review it, then press Enter");
    }

    /// Enter / double-click: type into a kg session, or bring an outside session into kg.
    fn open(&mut self) {
        if self.toggle_group() {
            return;
        }
        match self.sel.clone() {
            Some(Key::Session(id)) => {
                if self.pane(&id).is_some_and(|p| p.exited.is_none()) {
                    self.show_log.remove(&id);
                    self.mode = Mode::Terminal;
                    return;
                }
                let Some(s) = self.session(&id).cloned() else {
                    return;
                };
                if s.state == State::Working
                    && !self.confirm("open", "this session is busy in another terminal: open again to resume it here anyway")
                {
                    return;
                }
                let dir = PathBuf::from(&s.cwd);
                let dir = if dir.is_dir() {
                    dir
                } else {
                    self.launch_dir.clone()
                };
                self.launch(dir, Launch::Resume(id));
            }
            Some(Key::Sub(..)) => {
                self.flash("subagents are read-only: their log is shown on the right")
            }
            Some(Key::Shell(name)) => {
                if self.live_pane().is_some() {
                    self.diff_active = false;
                    self.mode = Mode::Terminal;
                } else if self.shell(&name).is_some() {
                    self.flash("this terminal has exited · x removes it");
                }
            }
            _ => {}
        }
    }

    fn close(&mut self) {
        if let Some(Key::Shell(name)) = self.sel.clone() {
            return self.close_shell(&name);
        }
        let Some(Key::Session(id)) = self.sel.clone() else {
            self.flash("select a session running in kg to close it");
            return;
        };
        let Some(p) = self.pane(&id) else {
            self.flash("this session runs outside kg; close it in its own terminal");
            return;
        };
        if p.exited.is_some() || self.confirm("close", "close again to end this session") {
            if let Some(p) = self.panes.iter_mut().find(|p| p.session_id == id) {
                p.kill();
            }
            self.panes.retain(|p| p.session_id != id);
            if self.fork_of(&id).is_some() {
                let _ = forks::remove(&id);
            }
            self.mode = Mode::Browse;
            self.flash("session ended");
            self.rescan();
        }
    }

    /// Positive = down (towards newer output).
    fn scroll_main(&mut self, delta: isize) {
        if self.showing_terminal() {
            if let Some(p) = self.sel_pane_mut() {
                p.scroll(-delta);
            }
            return;
        }
        let total = self.cache.as_ref().map_or(0, |c| c.lines.len());
        let page = self.hits.main_inner.height as usize;
        let max_top = total.saturating_sub(page);
        let top = (self.scroll_top.unwrap_or(max_top) as isize + delta).clamp(0, max_top as isize)
            as usize;
        self.scroll_top = if top >= max_top { None } else { Some(top) };
    }

    // ---------- terminals and requests (kg askpass / kg run) ----------

    /// Listen for `kg askpass` / `kg run` (unix only). Another kg owning the socket is
    /// not an error: this one simply runs without it.
    #[cfg(unix)]
    fn start_ipc(&mut self) {
        let (tx, rx) = std::sync::mpsc::channel();
        match ipc::Server::start(tx) {
            Ok(s) => {
                self.ipc_server = Some(s);
                self.ipc_rx = Some(rx);
            }
            Err(ipc::BindError::InUse) => {
                self.flash("another kg owns the sudo/run socket: kg askpass and kg run go to it")
            }
            Err(ipc::BindError::Io(e)) => self.flash(format!("sudo/run socket unavailable: {e}")),
        }
    }

    #[cfg(not(unix))]
    fn start_ipc(&mut self) {}

    #[cfg(unix)]
    fn incoming(&mut self) -> Vec<(Request, Box<dyn Peer>)> {
        let Some(rx) = &self.ipc_rx else {
            return Vec::new();
        };
        rx.try_iter()
            .map(|inc| (inc.request, Box::new(inc.conn) as Box<dyn Peer>))
            .collect()
    }

    #[cfg(not(unix))]
    fn incoming(&mut self) -> Vec<(Request, Box<dyn Peer>)> {
        Vec::new()
    }

    /// Take new requests off the socket; drop the ones whose client hung up.
    fn poll_requests(&mut self) {
        for (req, peer) in self.incoming() {
            self.announce(&req);
            self.requests.push(req, peer);
        }
        if self.requests.prune() > 0 {
            self.flash("a request was withdrawn: the asking command ended");
        }
        for s in &mut self.shells {
            if s.peer.as_ref().is_some_and(|p| p.hung_up()) {
                s.peer = None;
            }
        }
    }

    /// Desktop notification for a new request (generic text, never a secret).
    fn announce(&self, req: &Request) {
        let (summary, session) = match req {
            Request::Askpass { session, .. } => ("sudo password requested", session),
            Request::Run { session, .. } => ("Command waiting for approval", session),
        };
        let from = self.session_label(session.as_deref());
        let body = match req {
            Request::Askpass { .. } => format!("{from}: a command asks for your password in kg"),
            Request::Run { .. } => format!("{from}: approve or deny the command in kg"),
        };
        let s = session.as_deref().and_then(|id| self.session(id));
        let cwd = s
            .map(|s| s.cwd.clone())
            .unwrap_or_else(|| self.launch_dir.to_string_lossy().to_string());
        let id = s.map(|s| s.id.as_str()).unwrap_or("");
        notify::tui_request(summary, &body, Some(&cwd), id);
    }

    /// Who is asking: the session's title, its short id, or a note that it is unknown.
    fn session_label(&self, id: Option<&str>) -> String {
        match id {
            None => "unknown session".into(),
            Some(id) => match self.session(id) {
                Some(s) if !s.title.is_empty() => s.title.clone(),
                _ => format!("session {}", id.chars().take(8).collect::<String>()),
            },
        }
    }

    fn accept_request(&mut self) {
        let Some(p) = self.requests.front() else {
            return;
        };
        // Keys (or a click) that arrived before the popup could be seen don't count.
        if p.shown.is_none_or(|t| t.elapsed() < REQUEST_GRACE) {
            return;
        }
        if matches!(p.req, Request::Askpass { .. }) {
            if self.requests.send_secret() {
                self.flash("password sent");
            } else {
                self.flash("the asking command is gone; nothing was sent");
            }
        } else {
            self.approve_run();
        }
    }

    fn deny_request(&mut self) {
        let Some(p) = self.requests.front() else {
            return;
        };
        let (reason, msg) = if matches!(p.req, Request::Askpass { .. }) {
            ("cancelled", "password prompt cancelled")
        } else {
            ("denied by the user", "command denied")
        };
        self.requests.answer(&Reply::Denied(reason.into()));
        self.flash(msg);
    }

    /// Run the approved command in a new shared terminal and tell the client.
    fn approve_run(&mut self) {
        let Some((req, mut peer)) = self.requests.take_front() else {
            return;
        };
        let Request::Run { argv, cwd, session } = req else {
            return;
        };
        if !cwd.is_dir() {
            let msg = format!("no such directory: {}", cwd.display());
            peer.send(&Reply::Denied(msg.clone()));
            self.flash(msg);
            return;
        }
        match self.spawn_shell(Some(argv), cwd, session, true) {
            Ok(name) => {
                peer.send(&Reply::Started {
                    shell: name.clone(),
                });
                if let Some(s) = self.shells.iter_mut().find(|s| s.name == name) {
                    s.peer = Some(peer);
                }
                self.flash(format!(
                    "running in {name} · shared: kg shell tail {name} · Ctrl+Q back"
                ));
            }
            Err(e) => {
                let msg = format!("could not start the command: {e:#}");
                peer.send(&Reply::Denied(msg.clone()));
                self.flash(msg.lines().next().unwrap_or_default().to_string());
            }
        }
    }

    /// Start a terminal pane: `argv` (a `kg run` command) or the user's shell, in `cwd`.
    /// Selects it and switches to typing. Returns its name.
    fn spawn_shell(
        &mut self,
        argv: Option<Vec<String>>,
        cwd: PathBuf,
        session: Option<String>,
        shared: bool,
    ) -> Result<String> {
        let prefix = if argv.is_some() { "run" } else { "shell" };
        let name = alloc_name(prefix, |n| {
            self.shells.iter().any(|s| s.name == n) || shelllog::exists(n)
        });
        let log = if shared {
            Some(LogWriter::create(&name)?)
        } else {
            None
        };
        let (title, launch) = match &argv {
            Some(a) => (
                quote_command(a),
                Launch::Command {
                    name: name.clone(),
                    argv: a.clone(),
                    log,
                },
            ),
            None => {
                let sh = crate::pane::default_shell();
                let base = sh.rsplit(['/', '\\']).next().unwrap_or(&sh).to_string();
                (
                    base,
                    Launch::Shell {
                        name: name.clone(),
                        log,
                    },
                )
            }
        };
        let (rows, cols) = self.term_size;
        let pane = match Pane::spawn(cwd.clone(), launch, &[], rows, cols) {
            Ok(p) => p,
            Err(e) => {
                if shared {
                    shelllog::remove(&name);
                }
                return Err(e);
            }
        };
        let shell = Shell {
            name: name.clone(),
            title,
            argv: argv.unwrap_or_default(),
            cwd,
            started: SystemTime::now(),
            session,
            shared,
            pane,
            peer: None,
            exit_seen: None,
            exit_handled: false,
        };
        if shared {
            let _ = shelllog::write_meta(&shell.meta());
        }
        self.shells.push(shell);
        self.rebuild_rows();
        self.select(Key::Shell(name.clone()));
        self.diff_active = false;
        self.mode = Mode::Terminal;
        Ok(name)
    }

    /// Notice terminals that ended: tell a waiting `kg run` the exit code and record
    /// it in the shared log's metadata.
    fn poll_shells(&mut self) {
        let mut ended = Vec::new();
        for s in &mut self.shells {
            s.pane.poll_exit();
            if s.exit_handled || s.pane.exited.is_none() {
                continue;
            }
            let seen = *s.exit_seen.get_or_insert_with(Instant::now);
            // Report once the last output is on screen and in the log, or after a
            // grace period (a background job may keep the terminal open).
            if !s.pane.signals.eof.load(Ordering::Relaxed) && seen.elapsed() < EXIT_GRACE {
                continue;
            }
            let code = s.finish();
            ended.push(format!("{} exited ({code})", s.name));
        }
        if !ended.is_empty() {
            self.flash(ended.join(" · "));
        }
    }

    /// `S`: share the selected terminal's output with Claude, or stop sharing it.
    fn toggle_share(&mut self) {
        let Some(Key::Shell(name)) = self.sel.clone() else {
            self.flash("select a terminal to share it (s opens a shell)");
            return;
        };
        let Some(s) = self.shells.iter_mut().find(|s| s.name == name) else {
            return;
        };
        if s.shared {
            s.pane.stop_capture();
            s.shared = false;
            shelllog::remove(&name);
            self.flash(format!(
                "{name} is private again: Claude can no longer read it, its log was deleted"
            ));
            return;
        }
        match LogWriter::create(&name).and_then(|w| s.pane.start_capture(w, true)) {
            Ok(()) => {
                s.shared = true;
                let _ = shelllog::write_meta(&s.meta());
                self.flash(format!(
                    "Claude can now read this terminal: kg shell tail {name}"
                ));
            }
            Err(e) => {
                shelllog::remove(&name);
                self.flash(format!("could not share {name}: {e}"));
            }
        }
    }

    fn close_shell(&mut self, name: &str) {
        let Some(s) = self.shell(name) else {
            return;
        };
        if s.pane.exited.is_none() && !self.confirm("close", "close again to end this terminal") {
            return;
        }
        if let Some(i) = self.shells.iter().position(|s| s.name == name) {
            let mut s = self.shells.remove(i);
            s.end();
        }
        self.mode = Mode::Browse;
        self.flash(format!("{name} closed"));
        self.rebuild_rows();
    }

    /// On quit: end the terminals and record how they ended.
    fn end_shells(&mut self) {
        for s in &mut self.shells {
            s.end();
        }
    }

    // ---------- input ----------

    fn handle(&mut self, ev: Event) {
        // A password prompt or run approval takes every key, in any mode.
        if !self.requests.is_empty() {
            return self.handle_request_event(ev);
        }
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release && self.show_usage => {
                let _ = k;
                self.show_usage = false;
            }
            Event::Key(k) if k.kind != KeyEventKind::Release && self.fork_input.is_some() => {
                self.key_fork_input(k)
            }
            Event::Paste(text) if self.fork_input.is_some() => {
                if let Some(i) = &mut self.fork_input {
                    i.text.push_str(&text.replace(['\r', '\n'], " "));
                }
            }
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                if self.mode == Mode::Terminal {
                    self.key_terminal(k);
                } else {
                    self.key_browse(k);
                }
            }
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(text) => {
                if self.mode == Mode::Terminal
                    && let Some(p) = self.live_pane_mut()
                {
                    p.paste(&text);
                }
            }
            _ => {}
        }
    }

    fn handle_request_event(&mut self, ev: Event) {
        let askpass = self
            .requests
            .front()
            .is_some_and(|p| matches!(p.req, Request::Askpass { .. }));
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                let fresh = self
                    .requests
                    .front()
                    .is_none_or(|p| p.shown.is_none_or(|t| t.elapsed() < REQUEST_GRACE));
                match k.code {
                    KeyCode::Esc => self.act(Action::ReqDeny),
                    KeyCode::Char('c') if ctrl => self.act(Action::ReqDeny),
                    // Typed before the popup was on screen (e.g. into a terminal).
                    _ if fresh => {}
                    KeyCode::Enter => self.act(Action::ReqAccept),
                    _ if !askpass => {}
                    KeyCode::Backspace => {
                        if let Some(p) = self.requests.front_mut() {
                            p.pop_secret();
                        }
                    }
                    KeyCode::Char('u') if ctrl => {
                        if let Some(p) = self.requests.front_mut() {
                            p.clear_secret();
                        }
                    }
                    KeyCode::Char(c) if !ctrl => {
                        if let Some(p) = self.requests.front_mut() {
                            p.push_secret(c);
                        }
                    }
                    _ => {}
                }
            }
            Event::Paste(mut text) => {
                if askpass && let Some(p) = self.requests.front_mut() {
                    for c in text.chars().take_while(|c| *c != '\n' && *c != '\r') {
                        p.push_secret(c);
                    }
                }
                ipc::wipe(&mut text);
            }
            Event::Mouse(m) if m.kind == MouseEventKind::Down(MouseButton::Left) => {
                let pos = Position::new(m.column, m.row);
                if let Some(a @ (Action::ReqAccept | Action::ReqDeny)) = self
                    .hits
                    .buttons
                    .iter()
                    .find(|(r, _)| r.contains(pos))
                    .map(|b| b.1)
                {
                    self.act(a);
                }
            }
            _ => {}
        }
    }

    fn key_terminal(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Char('q') if ctrl => self.act(Action::Leave),
            KeyCode::F(12) => self.act(Action::Leave),
            KeyCode::F(10) => self.act(Action::Usage),
            KeyCode::PageUp if shift => {
                self.scroll_main(-(self.hits.main_inner.height as isize / 2))
            }
            KeyCode::PageDown if shift => {
                self.scroll_main(self.hits.main_inner.height as isize / 2)
            }
            _ => {
                if let Some(p) = self.live_pane_mut() {
                    p.scroll_to_bottom();
                    p.send_key(k);
                }
            }
        }
    }

    fn key_fork_input(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Some(input) = &mut self.fork_input else {
            return;
        };
        match k.code {
            KeyCode::Esc => self.fork_input = None,
            KeyCode::Enter => self.start_fork(),
            KeyCode::Backspace if ctrl => {
                let t = input.text.trim_end();
                let cut = t.rfind(' ').map_or(0, |i| i + 1);
                input.text.truncate(cut);
            }
            KeyCode::Backspace => {
                input.text.pop();
            }
            KeyCode::Char('u') if ctrl => input.text.clear(),
            KeyCode::Char(c) if !ctrl => input.text.push(c),
            _ => {}
        }
    }

    fn key_search(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => {
                self.search.clear();
                self.searching = false;
            }
            KeyCode::Enter | KeyCode::Down | KeyCode::Up => {
                self.searching = false;
                if k.code != KeyCode::Enter {
                    self.move_sel(if k.code == KeyCode::Down { 1 } else { -1 });
                }
            }
            KeyCode::Backspace => {
                self.search.pop();
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => self.search.push(c),
            _ => {}
        }
        self.rebuild_rows();
    }

    fn tree_event(&mut self, ev: TreeEvent) {
        if let TreeEvent::OpenFile(path) = ev {
            self.open_diff(path);
        }
    }

    fn open_diff(&mut self, path: String) {
        let root = self.changes.snapshot().root.clone();
        let diff = changes::file_diff(&root, &path);
        let view = match self.diff.take() {
            Some(d) if d.path == path && d.root == root => d.view,
            _ => DiffView::new(),
        };
        self.diff = Some(OpenDiff {
            root,
            path,
            diff,
            view,
        });
        self.diff_active = true;
        self.diff_loaded = Instant::now();
        self.mode = Mode::Browse;
    }

    fn reload_diff(&mut self) {
        self.changes.refresh();
        if let Some(d) = &mut self.diff {
            d.diff = changes::file_diff(&d.root, &d.path);
        }
        self.diff_loaded = Instant::now();
    }

    fn key_browse(&mut self, k: KeyEvent) {
        if self.help {
            self.help = false;
            return;
        }
        if self.searching {
            return self.key_search(k);
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.hits.main_inner.height.max(2) as isize - 1;
        if self.tree_focus && self.show_tree {
            match k.code {
                KeyCode::Esc | KeyCode::Char('t') if !ctrl => {
                    self.tree_focus = false;
                    return;
                }
                KeyCode::Char('p') if !ctrl => {
                    self.act(Action::PinTree);
                    return;
                }
                KeyCode::Char('q' | '?' | 'u' | '!' | '/') | KeyCode::Tab => {}
                _ if ctrl => {}
                _ => {
                    let snap = self.changes.snapshot();
                    let rows = self.tree_hits.rows.len().max(1);
                    let ev = self.tree.key(&snap, k, rows);
                    self.tree_event(ev);
                    return;
                }
            }
        } else if self.diff_active {
            if k.code == KeyCode::Esc {
                self.diff_active = false;
                return;
            }
            if let Some(d) = &mut self.diff
                && d.view.key(k, page.max(1) as usize)
            {
                return;
            }
        }
        match k.code {
            KeyCode::Char('t') if !ctrl => self.act(Action::Tree),
            KeyCode::Char('p') if !ctrl => self.act(Action::PinTree),
            KeyCode::Char('u') if ctrl => self.act(Action::Usage),
            KeyCode::Char('q') => self.act(Action::Quit),
            KeyCode::Char('/') => {
                self.searching = true;
                self.rebuild_rows();
            }
            KeyCode::Esc if !self.search.is_empty() => {
                self.search.clear();
                self.rebuild_rows();
            }
            KeyCode::Char('!') => self.act(Action::NextNeedsInput),
            KeyCode::Char('u') => self.act(Action::Usage),
            KeyCode::Char('U') if self.update_ready => self.act(Action::Upgrade),
            KeyCode::Char('c') if ctrl => self.act(Action::Quit),
            KeyCode::Char('?') => self.act(Action::Help),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Enter => self.act(Action::Open),
            KeyCode::Char('n') => self.act(Action::New),
            KeyCode::Char('f') => self.act(Action::Fork),
            KeyCode::Char('b') => self.act(Action::SendBack),
            KeyCode::Char('x') => self.act(Action::Close),
            KeyCode::Char('e') => self.act(Action::Expand),
            KeyCode::Char('s') if !ctrl => self.act(Action::NewShell),
            KeyCode::Char('S') if !ctrl => self.act(Action::ToggleShare),
            KeyCode::Tab if matches!(self.sel, Some(Key::Shell(_))) => {
                self.act(Action::ShowTerminal)
            }
            KeyCode::Tab => {
                if let Some(Key::Session(id)) = &self.sel
                    && self.pane(id).is_some()
                {
                    let a = if self.show_log.contains(id) {
                        Action::ShowTerminal
                    } else {
                        Action::ShowLog
                    };
                    self.act(a);
                }
            }
            KeyCode::PageDown => self.scroll_main(page),
            KeyCode::PageUp => self.scroll_main(-page),
            KeyCode::End => self.act(Action::Live),
            _ => {}
        }
    }

    fn mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        let inner = self.hits.main_inner;
        let in_main = inner.contains(pos);
        let rel = (
            m.column.saturating_sub(inner.x),
            m.row.saturating_sub(inner.y),
        );

        // A child app that asked for the mouse (e.g. a full-screen TUI) gets it.
        if in_main
            && self.mode == Mode::Terminal
            && self.showing_terminal()
            && let Some(p) = self.live_pane_mut()
            && p.send_mouse(m.kind, m.modifiers, rel.0, rel.1)
        {
            return;
        }

        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d = if m.kind == MouseEventKind::ScrollUp {
                    -WHEEL_LINES
                } else {
                    WHEEL_LINES
                };
                if self.hits.tree.contains(pos) {
                    let snap = self.changes.snapshot();
                    self.tree.scroll(&snap, d as i32);
                } else if self.hits.list.contains(pos) {
                    let max = self
                        .list_len()
                        .saturating_sub(self.hits.list.height as usize);
                    self.list_offset =
                        (self.list_offset as isize + d).clamp(0, max as isize) as usize;
                    self.keep_sel_visible = false;
                } else if self.hits.main.contains(pos) {
                    if self.diff_active
                        && let Some(o) = &mut self.diff
                    {
                        o.view.scroll(d as i32);
                    } else {
                        self.scroll_main(d);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.show_usage {
                    self.show_usage = false;
                    return;
                }
                if self.help {
                    self.help = false;
                    return;
                }
                if self.fork_input.is_some() {
                    // Only the prompt's own buttons respond; a click elsewhere cancels.
                    match self
                        .hits
                        .buttons
                        .iter()
                        .find(|(r, _)| r.contains(pos))
                        .map(|b| b.1)
                    {
                        Some(a @ (Action::ForkStart | Action::ForkCancel)) => self.act(a),
                        _ => self.fork_input = None,
                    }
                    return;
                }
                if let Some(a) = self
                    .hits
                    .buttons
                    .iter()
                    .find(|(r, _)| r.contains(pos))
                    .map(|b| b.1)
                {
                    self.act(a);
                    return;
                }
                if self.hits.tree.contains(pos) {
                    self.tree_focus = true;
                    self.mode = Mode::Browse;
                    let ev = self.tree.click(&self.tree_hits, m.column, m.row);
                    self.tree_event(ev);
                    return;
                }
                if self.diff_active && in_main {
                    self.mode = Mode::Browse;
                    if let Some(o) = &mut self.diff {
                        o.view.click(m.column, m.row);
                    }
                    return;
                }
                if self.hits.list.contains(pos) {
                    self.tree_focus = false;
                    self.mode = Mode::Browse;
                    let hit = self
                        .hits
                        .list_rows
                        .iter()
                        .find(|(y, _)| *y == m.row)
                        .map(|r| r.1.clone());
                    if let Some(k) = hit {
                        let double = self
                            .last_click
                            .as_ref()
                            .is_some_and(|(t, prev)| *prev == k && t.elapsed() < DOUBLE_CLICK);
                        self.select(k.clone());
                        self.keep_sel_visible = false;
                        if matches!(k, Key::Finished(_) | Key::Older) {
                            self.toggle_group();
                            self.last_click = None;
                        } else if double {
                            self.last_click = None;
                            self.act(Action::Open);
                        } else {
                            self.last_click = Some((Instant::now(), k));
                        }
                    }
                    return;
                }
                if in_main {
                    if self.showing_terminal() {
                        if self.live_pane().is_some() {
                            self.mode = Mode::Terminal;
                        }
                    } else if self.hits.expand_rows.contains(&m.row) {
                        self.act(Action::Expand);
                    }
                }
            }
            _ => {}
        }
    }

    fn list_len(&self) -> usize {
        self.rows
            .iter()
            .map(|k| {
                if matches!(k, Key::Session(_) | Key::Shell(_)) {
                    2
                } else {
                    1
                }
            })
            .sum::<usize>()
            + sections(&self.rows).len()
    }

    // ---------- drawing ----------

    fn draw(&mut self, f: &mut Frame) {
        self.hits.buttons.clear();
        let a = f.area();
        if a.width < 60 || a.height < 12 {
            self.hits = Hits::default();
            let msg = vec![
                Line::from("King's Gambit").fg(ACCENT).bold(),
                Line::from(format!(
                    "needs at least 60×12, this is {}×{}",
                    a.width, a.height
                ))
                .fg(DIM),
                Line::from("q quits").fg(DIM),
            ];
            let y = a.y + a.height.saturating_sub(3) / 2;
            f.render_widget(
                Paragraph::new(msg).centered(),
                Rect::new(a.x, y, a.width, a.height.min(3)),
            );
            return;
        }
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .areas(f.area());
        let list_w = (body.width * 32 / 100).clamp(30, 56).min(body.width / 2);
        let [left, right] =
            Layout::horizontal([Constraint::Length(list_w), Constraint::Min(10)]).areas(body);
        let tree_h = if self.show_tree && left.height >= 18 {
            (left.height * 2 / 5).max(8)
        } else {
            0
        };
        let [list_area, tree_area] =
            Layout::vertical([Constraint::Min(6), Constraint::Length(tree_h)]).areas(left);
        self.draw_header(f, header);
        self.draw_list(f, list_area);
        self.draw_tree(f, tree_area);
        self.draw_main(f, right);
        self.draw_footer(f, footer);
        if self.help {
            draw_help(f, body);
        }
        if self.fork_input.is_some() {
            self.draw_fork_input(f, body);
        }
        if self.show_usage {
            self.draw_usage(f, body);
        }
        if !self.requests.is_empty() {
            self.draw_request(f, body);
        }
    }

    fn draw_tree(&mut self, f: &mut Frame, area: Rect) {
        let shell_cwd = match &self.sel {
            Some(Key::Shell(n)) => self.shell(n).map(|s| s.cwd.clone()),
            _ => None,
        };
        let root = if self.tree.pinned {
            self.launch_dir.clone()
        } else if let Some(cwd) = shell_cwd {
            cwd
        } else {
            self.sel_session_id()
                .and_then(|id| self.session(&id).map(|s| PathBuf::from(&s.cwd)))
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| self.launch_dir.clone())
        };
        self.changes.set_root(Some(root.clone()));
        if self.diff.as_ref().is_some_and(|d| d.root != root) {
            self.diff = None;
            self.diff_active = false;
        }
        if area.height == 0 {
            self.hits.tree = Rect::default();
            self.tree_hits = TreeHits::default();
            return;
        }
        let snap = self.changes.snapshot();
        self.hits.tree = area;
        self.tree_hits = tree::draw(f, area, &mut self.tree, &snap, self.tree_focus);
    }

    fn draw_fork_input(&mut self, f: &mut Frame, area: Rect) {
        let Some(input) = &self.fork_input else {
            return;
        };
        let parent = self
            .session(&input.parent)
            .map(|s| s.title.clone())
            .unwrap_or_default();
        let text = input.text.clone();
        let w = 72.min(area.width);
        let h = 11.min(area.height);
        let r = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT))
            .title(" ⑂ Fork session ".bold());
        let inner = block.inner(r);
        f.render_widget(Clear, r);
        f.render_widget(block, r);
        let iw = inner.width.saturating_sub(4) as usize;
        let lines = vec![
            Line::from(vec![
                Span::styled("Copy of ", Style::default().fg(DIM)),
                Span::raw(parent).bold(),
            ]),
            Line::from("Same context, runs in parallel; the main session is told about it.")
                .fg(DIM),
            Line::from(""),
            Line::from("Task for the fork (leave empty for an open side conversation):"),
        ];
        f.render_widget(
            Paragraph::new(lines),
            Rect::new(inner.x + 1, inner.y, inner.width - 2, 4),
        );
        // The text field: show the end of long input.
        let shown: String = {
            let mut v: Vec<char> = text.chars().collect();
            let mut wsum = 0;
            let mut start = v.len();
            while start > 0 && wsum + v[start - 1].width().unwrap_or(0) < iw {
                start -= 1;
                wsum += v[start].width().unwrap_or(0);
            }
            v.drain(..start);
            v.into_iter().collect()
        };
        let field = Rect::new(inner.x + 1, inner.y + 5, inner.width - 2, 1);
        f.render_widget(
            Line::from(format!(" {shown:<iw$} ")).style(Style::default().bg(BTN_BG)),
            field,
        );
        f.set_cursor_position((field.x + 1 + shown.width() as u16, field.y));
        let by = inner.y + inner.height.saturating_sub(1);
        let mut x = inner.x + 1;
        x = self.button(f, x, by, " Start fork ", Action::ForkStart, true) + 1;
        x = self.button(f, x, by, " Cancel ", Action::ForkCancel, false) + 2;
        f.render_widget(
            Line::from("Enter start · Esc cancel").fg(DIM),
            Rect::new(x, by, inner.right().saturating_sub(x), 1),
        );
    }

    /// The modal for the request on top: a masked sudo password field, or the approval
    /// of a `kg run` command. The password itself is never drawn, only one • per char.
    fn draw_request(&mut self, f: &mut Frame, area: Rect) {
        let more = self.requests.len().saturating_sub(1);
        let Some(p) = self.requests.front_mut() else {
            return;
        };
        p.shown.get_or_insert_with(Instant::now);
        let typed = p.secret.chars().count();
        let req = p.req.clone();
        let w = 76.min(area.width);
        let tw = w.saturating_sub(4) as usize; // text width inside border + margin
        let label = |k: &str, v: String| -> Vec<Line<'static>> {
            let mut out = Vec::new();
            for (i, l) in wrap(&sanitize(&v), tw.saturating_sub(10).max(8))
                .into_iter()
                .enumerate()
            {
                let k = if i == 0 { k } else { "" };
                out.push(Line::from(vec![
                    Span::styled(format!("{k:<10}"), Style::default().fg(DIM)),
                    Span::raw(l),
                ]));
            }
            out
        };
        let (title, mut lines, accept) = match &req {
            Request::Askpass {
                prompt,
                command,
                session,
            } => {
                let mut l = vec![Line::from(sanitize(prompt).trim().to_string()).bold()];
                l.push(Line::from(""));
                l.extend(label(
                    "command",
                    command.clone().unwrap_or_else(|| "unknown".into()),
                ));
                l.extend(label("session", self.session_label(session.as_deref())));
                (" sudo password ", l, " Send ")
            }
            Request::Run { argv, cwd, session } => {
                let mut l =
                    vec![Line::from("Claude asks to run this command in a new terminal:").bold()];
                l.push(Line::from(""));
                let cmd = wrap(&quote_command(argv), tw.saturating_sub(2).max(8));
                let max_cmd = (area.height as usize).saturating_sub(14).max(3);
                let cut = cmd.len().saturating_sub(max_cmd);
                for (i, c) in cmd.into_iter().take(max_cmd).enumerate() {
                    let lead = if i == 0 { "$ " } else { "  " };
                    l.push(Line::from(vec![
                        Span::styled(lead, Style::default().fg(GOLD).bold()),
                        Span::styled(c, Style::default().fg(GOLD).bold()),
                    ]));
                }
                if cut > 0 {
                    l.push(Line::from(format!("  … +{cut} more lines")).fg(DIM));
                }
                l.push(Line::from(""));
                l.extend(label("in", cwd.to_string_lossy().to_string()));
                l.extend(label("session", self.session_label(session.as_deref())));
                l.push(Line::from(""));
                l.push(
                    Line::from("Its output is shared: Claude can read it with kg shell tail.")
                        .fg(DIM),
                );
                (" Run command? ", l, " Run ")
            }
        };
        let askpass = matches!(req, Request::Askpass { .. });
        if askpass {
            lines.push(Line::from(""));
        }
        let field_y = lines.len() as u16; // password field row (askpass only)
        let extra = if askpass { 3 } else { 2 }; // field, gap, buttons
        let h = (lines.len() as u16 + extra + 2).min(area.height);
        let r = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(ACCENT))
            .title(title.bold());
        if more > 0 {
            block = block.title_bottom(Line::from(format!(" +{more} more waiting ")).fg(GOLD));
        }
        let inner = block.inner(r);
        f.render_widget(Clear, r);
        f.render_widget(block, r);
        let body = Rect::new(
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        );
        f.render_widget(Paragraph::new(lines), body);
        if askpass && field_y < inner.height {
            let fw = body.width as usize;
            let dots: String = "•".repeat(typed.min(fw.saturating_sub(3)));
            let shown = if typed == 0 {
                Line::from(vec![
                    Span::raw(" "),
                    Span::styled(
                        format!("{:<w$}", "type the password", w = fw.saturating_sub(1)),
                        Style::default().fg(DIM),
                    ),
                ])
            } else {
                Line::from(format!(" {dots:<w$}", w = fw.saturating_sub(1)))
            };
            let field = Rect::new(body.x, inner.y + field_y, body.width, 1);
            f.render_widget(shown.style(Style::default().bg(BTN_BG)), field);
            f.set_cursor_position((field.x + 1 + dots.width() as u16, field.y));
        }
        let by = inner.y + inner.height.saturating_sub(1);
        let mut x = body.x;
        x = self.button(f, x, by, accept, Action::ReqAccept, true) + 1;
        let deny = if askpass { " Cancel " } else { " Deny " };
        x = self.button(f, x, by, deny, Action::ReqDeny, false) + 2;
        let hint = if askpass {
            "Enter send · Esc cancel"
        } else {
            "Enter run · Esc deny"
        };
        f.render_widget(
            Line::from(hint).fg(DIM),
            Rect::new(x, by, inner.right().saturating_sub(x), 1),
        );
    }

    fn draw_header(&mut self, f: &mut Frame, area: Rect) {
        let subs = self.sessions.iter().flat_map(|s| &s.subs);
        let working = self
            .sessions
            .iter()
            .filter(|s| s.state == State::Working)
            .count()
            + subs.clone().filter(|s| s.state == State::Working).count();
        let waiting = self.sessions.iter().filter(|s| self.needs_input(s)).count()
            + subs.filter(|s| s.state == State::Waiting).count();
        let mut spans = vec![
            Span::styled(
                " KING'S GAMBIT ",
                Style::default().fg(Color::Black).bg(ACCENT).bold(),
            ),
            Span::raw("   "),
        ];
        if working > 0 {
            spans.push(Span::styled("● ", Style::default().fg(Color::Green)));
            spans.push(Span::raw(format!("{working} working   ")));
        }
        if let Some(p) = self.requests.front() {
            let what = match p.req {
                Request::Askpass { .. } => "sudo password",
                Request::Run { .. } => "run approval",
            };
            let more = self.requests.len() - 1;
            let more = if more > 0 {
                format!(" +{more}")
            } else {
                String::new()
            };
            spans.push(Span::styled(
                format!(" ● {what} waiting{more} "),
                Style::default().fg(Color::Black).bg(GOLD).bold(),
            ));
            spans.push(Span::raw("  "));
        }
        if waiting > 0 {
            // Clickable: jumps to the next session that needs you.
            let x = area.x + Line::from(spans.clone()).width() as u16;
            let label = format!(" ● {waiting} needs input ↵ ");
            let w = label.width() as u16;
            spans.push(Span::styled(
                label,
                Style::default().fg(Color::Black).bg(GOLD).bold(),
            ));
            spans.push(Span::raw("  "));
            self.hits
                .buttons
                .push((Rect::new(x, area.y, w, 1), Action::NextNeedsInput));
        }
        let left = Line::from(spans);
        let used = left.width() as u16;
        f.render_widget(left, area);
        // Right side only gets the space that is left over, least important first.
        let hooks = if self.hooks_on {
            Span::styled("● live  ", Style::default().fg(Color::Green))
        } else {
            Span::styled("hooks off (see ?)  ", Style::default().fg(DIM))
        };
        let dir = Span::styled(
            format!("{} ", short_path(&self.launch_dir.to_string_lossy())),
            Style::default().fg(DIM),
        );
        let room = area.width.saturating_sub(used + 2) as usize;
        let mut right = vec![hooks, dir];
        let chip = self.usage_chip();
        if let Some((text, color)) = &chip {
            right.insert(
                0,
                Span::styled(format!("{text}  "), Style::default().fg(*color).bold()),
            );
        }
        if self.update_ready {
            let label = " ⬆ Update kg (U) ";
            let w = label.width() as u16;
            if (used as usize) + (w as usize) + 2 <= area.width as usize {
                let r = Rect::new(area.right() - w, area.y, w, 1);
                f.render_widget(
                    Line::from(label).style(Style::default().fg(Color::Black).bg(GOLD).bold()),
                    r,
                );
                self.hits.buttons.push((r, Action::Upgrade));
                right.clear();
            }
        }
        while !right.is_empty() && right.iter().map(|s| s.width()).sum::<usize>() > room {
            right.pop();
        }
        let has_chip = chip.is_some() && right.len() > 2;
        let total: usize = right.iter().map(|s| s.width()).sum();
        if has_chip && !self.update_ready {
            let w = right[0].width() as u16;
            let x = area.right().saturating_sub(total as u16);
            self.hits
                .buttons
                .push((Rect::new(x, area.y, w, 1), Action::Usage));
        }
        f.render_widget(Line::from(right).right_aligned(), area);
    }

    /// Compact plan-limit summary for the header, colored by how full the 5h window is.
    fn usage_chip(&self) -> Option<(String, Color)> {
        let plan = self.plan.as_ref()?;
        let now = SystemTime::now();
        let five = plan.five_hour.as_ref();
        let seven = plan.seven_day.as_ref();
        let worst = five
            .map(|l| l.used_percentage)
            .into_iter()
            .chain(seven.map(|l| l.used_percentage))
            .fold(0.0, f64::max);
        let mut text = String::new();
        if let Some(l) = five {
            text.push_str(&format!("5h {:.0}%", l.used_percentage));
        }
        if let Some(l) = seven {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            text.push_str(&format!("7d {:.0}%", l.used_percentage));
        }
        let _ = now;
        if text.is_empty() {
            return None;
        }
        let color = if worst >= 90.0 {
            Color::Red
        } else if worst >= 70.0 {
            Color::Yellow
        } else {
            Color::Green
        };
        Some((text, color))
    }

    fn draw_usage(&mut self, f: &mut Frame, area: Rect) {
        let now = SystemTime::now();
        let mut lines: Vec<Line> = Vec::new();
        let head = |t: &str| Line::from(format!(" {t}")).fg(ACCENT).bold();
        lines.push(head("Plan limits"));
        match &self.plan {
            Some(plan) if plan.five_hour.is_some() || plan.seven_day.is_some() => {
                for (name, l) in [("5-hour", &plan.five_hour), ("7-day", &plan.seven_day)] {
                    let Some(l) = l else { continue };
                    let pct = l.used_percentage.clamp(0.0, 100.0);
                    let filled = (pct / 100.0 * 24.0).round() as usize;
                    let color = if pct >= 90.0 {
                        Color::Red
                    } else if pct >= 70.0 {
                        Color::Yellow
                    } else {
                        Color::Green
                    };
                    let reset = l
                        .resets_at
                        .duration_since(now)
                        .map(|d| format!("resets in {}", short_dur(d)))
                        .unwrap_or_else(|_| "reset".into());
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {name:<7}"), Style::default().fg(GOLD)),
                        Span::styled("█".repeat(filled), Style::default().fg(color)),
                        Span::styled("░".repeat(24 - filled), Style::default().fg(DIM)),
                        Span::raw(format!(" {pct:>3.0}%  {reset}")),
                    ]));
                }
                lines.push(Line::from(format!("  updated {} ago", ago(plan.updated))).fg(DIM));
            }
            _ => {
                lines.push(Line::from("  no data yet").fg(DIM));
                if !self.status_line_on {
                    lines.push(
                        Line::from("  run `kg hooks install` (adds a status line), restart claude")
                            .fg(DIM),
                    );
                }
                lines.push(
                    Line::from("  limits appear after Claude's first reply (Pro/Max/Ultra only)")
                        .fg(DIM),
                );
            }
        }
        let u = self.local_usage.usage().clone();
        lines.push(Line::from(""));
        let computed = if u.computed == SystemTime::UNIX_EPOCH {
            "computing…".to_string()
        } else {
            format!("{} ago", ago(u.computed))
        };
        lines.push(head(&format!(
            "Tokens on this machine (from transcripts, {computed})"
        )));
        for (name, t) in [
            ("last 5h", &u.last_5h),
            ("today", &u.today),
            ("last 7d", &u.last_7d),
        ] {
            lines.push(Line::from(vec![
                Span::styled(format!("  {name:<8}"), Style::default().fg(GOLD)),
                Span::raw(format!(
                    "{:>8} total · {} in · {} out · {} cached · {} msgs",
                    usage::fmt_tokens(t.total()),
                    usage::fmt_tokens(t.input),
                    usage::fmt_tokens(t.output),
                    usage::fmt_tokens(t.cache_read + t.cache_write),
                    t.messages
                )),
            ]));
        }
        if !u.by_model_7d.is_empty() {
            lines.push(Line::from(""));
            lines.push(head("By model (7d)"));
            for (m, t) in u.by_model_7d.iter().take(4) {
                lines.push(Line::from(format!(
                    "  {m:<28} {:>8}",
                    usage::fmt_tokens(t.total())
                )));
            }
        }
        if !u.top_sessions_today.is_empty() {
            lines.push(Line::from(""));
            lines.push(head("Top sessions today"));
            for (id, n) in u.top_sessions_today.iter().take(5) {
                let title = self
                    .sessions
                    .iter()
                    .find(|s| &s.id == id)
                    .map(|s| s.title.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or(id);
                lines.push(Line::from(format!(
                    "  {:<40} {:>8}",
                    clip(title, 40),
                    usage::fmt_tokens(*n)
                )));
            }
        }
        let w = 84.min(area.width);
        let h = (lines.len() as u16 + 2).min(area.height);
        let r = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(ACCENT))
                    .title(" Usage ".bold())
                    .title_bottom(Line::from(" any key or click closes ").fg(DIM)),
            ),
            r,
        );
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let focused = self.mode == Mode::Browse;
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
            .title(if self.search.is_empty() && !self.searching {
                Line::from(" Sessions ").bold()
            } else {
                let cursor = if self.searching { "▏" } else { "" };
                Line::from(vec![
                    Span::raw(" Sessions ").bold(),
                    Span::styled(
                        format!(" / {}{cursor} ", self.search),
                        Style::default().fg(Color::Black).bg(ACCENT),
                    ),
                ])
            });
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.hits.list = inner;
        self.hits.list_rows.clear();

        // Lay out every row, then show the window that contains the selection.
        let w = inner.width as usize;
        let mut lines: Vec<(Line<'static>, Option<Key>)> = Vec::new();
        let mut sel_range = (0, 0);
        let heads = sections(&self.rows);
        for (i, key) in self.rows.iter().enumerate() {
            // A section title scrolls into view together with its first row.
            let start = lines.len();
            if let Some((_, title)) = heads.iter().find(|(j, _)| *j == i) {
                let head = Line::from(Span::styled(
                    format!(" {title}"),
                    Style::default().fg(ACCENT).bold(),
                ));
                lines.push((head, None));
            }
            let selected = Some(key) == self.sel.as_ref();
            for l in self.row_lines(key, w) {
                lines.push((pad(l, w, selected), Some(key.clone())));
            }
            if selected {
                sel_range = (start, lines.len());
            }
        }
        if lines.is_empty() {
            let empty = vec![
                Line::from(""),
                Line::from(" No sessions yet.").fg(DIM),
                Line::from(" Press n or click New.").fg(DIM),
            ];
            f.render_widget(Paragraph::new(empty), inner);
            return;
        }
        let h = inner.height as usize;
        if self.keep_sel_visible {
            if sel_range.0 < self.list_offset {
                self.list_offset = sel_range.0;
            } else if sel_range.1 > self.list_offset + h {
                self.list_offset = sel_range.1 - h;
            }
        }
        self.list_offset = self.list_offset.min(lines.len().saturating_sub(h));
        let visible: Vec<Line> = lines
            .iter()
            .skip(self.list_offset)
            .take(h)
            .enumerate()
            .map(|(i, (l, k))| {
                if let Some(k) = k {
                    self.hits.list_rows.push((inner.y + i as u16, k.clone()));
                }
                l.clone()
            })
            .collect();
        f.render_widget(Paragraph::new(visible), inner);
    }

    fn row_lines(&self, key: &Key, width: usize) -> Vec<Line<'static>> {
        match key {
            Key::Session(id)
                if self
                    .fork_of(id)
                    .is_some_and(|f| self.session(&f.parent).is_some()) =>
            {
                let (Some(s), Some(fork)) = (self.session(id), self.fork_of(id)) else {
                    return vec![];
                };
                let last = self.last_child.contains(key);
                let (branch, rail) = if last {
                    ("└─", "   ")
                } else {
                    ("├─", "│  ")
                };
                let name = if fork.task.is_empty() {
                    "side conversation".to_string()
                } else {
                    fork.task.clone()
                };
                let l1 = fit(
                    vec![
                        Span::styled(format!("   {branch} "), Style::default().fg(DIM)),
                        Span::styled("⑂ ", Style::default().fg(ACCENT).bold()),
                        Span::styled(name, Style::default().fg(ACCENT)),
                    ],
                    width,
                    2,
                );
                let mut l2 = vec![
                    Span::styled(format!("   {rail}  "), Style::default().fg(DIM)),
                    Span::styled("● ", Style::default().fg(state_color(s.state))),
                    Span::styled(
                        state_label(s.state),
                        Style::default().fg(state_color(s.state)),
                    ),
                    Span::styled(
                        format!(" · fork · {}", ago(s.mtime)),
                        Style::default().fg(DIM),
                    ),
                ];
                if self.pane(id).is_some_and(|p| p.exited.is_none()) {
                    l2.push(Span::styled(" · in kg", Style::default().fg(ACCENT)));
                }
                vec![Line::from(l1), Line::from(fit(l2, width, 3))]
            }
            Key::Session(id) => {
                let Some(s) = self.session(id) else {
                    return vec![];
                };
                let pane = self.pane(id);
                let mut l1 = vec![
                    Span::styled(" ● ", Style::default().fg(state_color(s.state))),
                    Span::styled(s.title.clone(), Style::default().bold()),
                ];
                if self.needs_input(s) && s.state != State::Waiting {
                    l1.push(Span::styled("  needs input", Style::default().fg(GOLD)));
                }
                let l1 = fit(l1, width, 1);
                let label = match self.hook_states.get(id) {
                    Some((HookState::NeedsInput, _, Some(msg))) if s.state == State::Waiting => {
                        crate::transcript::truncate(msg, 48)
                    }
                    _ => state_label(s.state),
                };
                let mut l2 = vec![
                    Span::raw("   "),
                    Span::styled(label, Style::default().fg(state_color(s.state))),
                    Span::styled(
                        if s.cwd.is_empty() {
                            format!(" · {}", ago(s.mtime))
                        } else {
                            format!(" · {} · {}", ago(s.mtime), short_path(&s.cwd))
                        },
                        Style::default().fg(DIM),
                    ),
                ];
                if let Some(p) = pane {
                    let tag = if p.exited.is_some() {
                        " · exited"
                    } else {
                        " · in kg"
                    };
                    l2.push(Span::styled(tag, Style::default().fg(ACCENT)));
                }
                let l2 = fit(l2, width, 2);
                vec![Line::from(l1), Line::from(l2)]
            }
            Key::Sub(sid, aid) => {
                let Some(s) = self.session(sid) else {
                    return vec![];
                };
                let Some(sub) = s.subs.iter().find(|x| &x.id == aid) else {
                    return vec![];
                };
                let branch = if self.last_child.contains(key) {
                    "└─"
                } else {
                    "├─"
                };
                let indent = "  ".repeat(sub.depth.saturating_sub(1) as usize);
                // Working subagents show what they are doing right now.
                let meta = match (&sub.activity, sub.state) {
                    (Some(a), State::Working | State::Waiting) => Span::styled(
                        format!("  {}", crate::transcript::truncate(a, 36)),
                        Style::default().fg(ACCENT),
                    ),
                    _ if sub.outcome.is_failure() => Span::styled(
                        format!("  ✗ {} · {}", sub.outcome.label(), ago(sub.mtime)),
                        Style::default().fg(Color::Red),
                    ),
                    _ => Span::styled(format!("  {}", ago(sub.mtime)), Style::default().fg(DIM)),
                };
                vec![Line::from(fit(
                    vec![
                        Span::styled(
                            format!("{}{indent}{branch} ", self.lead(sid)),
                            Style::default().fg(DIM),
                        ),
                        Span::styled(
                            if sub.outcome.is_failure() {
                                "✗ "
                            } else {
                                "● "
                            },
                            Style::default().fg(if sub.outcome.is_failure() {
                                Color::Red
                            } else {
                                state_color(sub.state)
                            }),
                        ),
                        Span::styled(sub.description.clone(), Style::default()),
                        meta,
                    ],
                    width,
                    2,
                ))]
            }
            Key::Task(sid, tid) => {
                let Some(t) = self
                    .session(sid)
                    .and_then(|s| s.tasks.iter().find(|x| &x.info.id == tid))
                else {
                    return vec![];
                };
                let branch = if self.last_child.contains(key) {
                    "└─"
                } else {
                    "├─"
                };
                let (icon, color) = task_look(t);
                let meta = task_meta(t);
                vec![Line::from(fit(
                    vec![
                        Span::styled(
                            format!("{}{branch} ", self.lead(sid)),
                            Style::default().fg(DIM),
                        ),
                        Span::styled(format!("{icon} "), Style::default().fg(color).bold()),
                        Span::styled(t.info.description.clone(), Style::default()),
                        Span::styled(format!("  {meta}"), Style::default().fg(color)),
                    ],
                    width,
                    2,
                ))]
            }
            Key::Finished(sid) => {
                let Some(s) = self.session(sid) else {
                    return vec![];
                };
                let subs = s.subs.iter().filter(|x| !sub_visible(x)).count();
                let tasks = s.tasks.iter().filter(|t| !task_visible(t)).count();
                let n = subs + tasks;
                let open = self.open_finished.contains(sid);
                let branch = if self.last_child.contains(key) && !open {
                    "└─"
                } else {
                    "├─"
                };
                let word = match (subs, tasks) {
                    (_, 0) if n == 1 => "subagent",
                    (_, 0) => "subagents",
                    (0, _) if n == 1 => "task",
                    (0, _) => "tasks",
                    _ => "subagents and tasks",
                };
                vec![Line::from(vec![
                    Span::styled(
                        format!("{}{branch} ", self.lead(sid)),
                        Style::default().fg(DIM),
                    ),
                    Span::styled(if open { "▾ " } else { "▸ " }, Style::default().fg(ACCENT)),
                    Span::styled(
                        format!("{n} finished {word}"),
                        Style::default().fg(DIM).italic(),
                    ),
                ])]
            }
            Key::Shell(name) => {
                let Some(s) = self.shell(name) else {
                    return vec![];
                };
                let icon = if s.argv.is_empty() { " $ " } else { " ▶ " };
                let l1 = fit(
                    vec![
                        Span::styled(icon, Style::default().fg(ACCENT).bold()),
                        Span::styled(s.name.clone(), Style::default().bold()),
                        Span::styled(format!("  {}", s.title), Style::default().fg(DIM)),
                    ],
                    width,
                    2,
                );
                let (state, color) = match s.pane.exit_code {
                    _ if s.pane.exited.is_none() => ("running".to_string(), Color::Green),
                    Some(0) => ("exited 0".to_string(), DIM),
                    Some(c) => (format!("exited {c}"), Color::Red),
                    None => ("exited".to_string(), DIM),
                };
                let mut l2 = vec![
                    Span::raw("   "),
                    Span::styled(state, Style::default().fg(color)),
                ];
                if s.shared {
                    l2.push(Span::raw(" "));
                    l2.push(Span::styled(
                        " shared ",
                        Style::default().fg(Color::Black).bg(GOLD).bold(),
                    ));
                }
                l2.push(Span::styled(
                    format!(
                        " · {} · {}",
                        ago(s.started),
                        short_path(&s.cwd.to_string_lossy())
                    ),
                    Style::default().fg(DIM),
                ));
                let flex = l2.len() - 1;
                vec![Line::from(l1), Line::from(fit(l2, width, flex))]
            }
            Key::Older => {
                let n = self.older_count();
                vec![Line::from(vec![
                    Span::styled(
                        if self.show_older { " ▾ " } else { " ▸ " },
                        Style::default().fg(ACCENT),
                    ),
                    Span::styled(
                        format!(
                            "{n} inactive {}",
                            if n == 1 { "session" } else { "sessions" }
                        ),
                        Style::default().fg(DIM).italic(),
                    ),
                ])]
            }
        }
    }

    fn older_count(&self) -> usize {
        self.sessions.iter().filter(|s| self.is_older(s)).count()
    }

    /// Quiet, or idle for a while, and not running inside kg.
    fn is_older(&self, s: &Session) -> bool {
        const IDLE_HIDE: Duration = Duration::from_secs(5 * 60);
        let idle_long = s.state == State::YourTurn
            && SystemTime::now()
                .duration_since(s.mtime)
                .unwrap_or_default()
                > IDLE_HIDE;
        (matches!(s.state, State::Quiet | State::Done) || idle_long) && self.pane(&s.id).is_none()
    }

    /// Detail view of a background task: its command, state and the live output tail
    /// (background commands) or the monitor's events.
    fn draw_task(&mut self, f: &mut Frame, inner: Rect, sid: &str, tid: &str) {
        let Some(t) = self
            .session(sid)
            .and_then(|s| s.tasks.iter().find(|x| x.info.id == tid))
            .cloned()
        else {
            return;
        };
        let (icon, color) = task_look(&t);
        let mut lines: Vec<Line> = vec![Line::from(vec![
            Span::styled(format!("{icon} "), Style::default().fg(color).bold()),
            Span::styled(t.info.description.clone(), Style::default().bold()),
        ])];
        let mut status = format!(
            "{} · last activity {} ago",
            t.state.label(),
            ago(t.activity)
        );
        if !t.summary.is_empty() {
            status = format!("{} · {}", t.summary, status);
        }
        lines.push(Line::from(format!("  {status}")).fg(color));
        for (i, l) in t.info.command.lines().take(6).enumerate() {
            let prefix = if i == 0 { "  $ " } else { "    " };
            lines.push(Line::from(format!("{prefix}{l}")).fg(DIM));
        }
        lines.push(Line::from(""));
        let mut body: Vec<Line> = Vec::new();
        match t.info.kind {
            crate::transcript::BgKind::Shell => match &t.info.output {
                Some(p) => {
                    for l in tail_text(p, 64 * 1024).lines() {
                        body.push(Line::from(l.to_string()));
                    }
                    if body.is_empty() {
                        body.push(Line::from("  (no output yet)").fg(DIM));
                    }
                }
                None => body.push(Line::from("  (output file unknown)").fg(DIM)),
            },
            crate::transcript::BgKind::Monitor => {
                if t.info.events.is_empty() {
                    body.push(Line::from("  (no events yet)").fg(DIM));
                }
                let omitted = t.info.events_total as usize
                    - t.info.events.len().min(t.info.events_total as usize);
                if omitted > 0 {
                    body.push(Line::from(format!("  … {omitted} earlier events")).fg(DIM));
                }
                for (at, text) in &t.info.events {
                    let when = at.map(ago).unwrap_or_default();
                    let mut first = true;
                    for l in text.lines().take(8) {
                        let head = if first {
                            format!("{when:>5} ago  ")
                        } else {
                            " ".repeat(11)
                        };
                        first = false;
                        body.push(Line::from(vec![
                            Span::styled(head, Style::default().fg(DIM)),
                            Span::raw(l.to_string()),
                        ]));
                    }
                }
            }
        }
        // Show the newest part when it does not all fit.
        let room = (inner.height as usize).saturating_sub(lines.len());
        let skip = body.len().saturating_sub(room);
        lines.extend(body.into_iter().skip(skip));
        f.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_main(&mut self, f: &mut Frame, area: Rect) {
        let typing = self.mode == Mode::Terminal;
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if typing { GOLD } else { DIM }));
        let inner = block.inner(area);
        self.hits.main = area;
        self.hits.main_inner = inner;
        self.hits.expand_rows.clear();
        self.term_size = (inner.height.max(2), inner.width.max(10));
        let (rows, cols) = self.term_size;
        for p in &mut self.panes {
            p.resize(rows, cols);
        }
        for s in &mut self.shells {
            s.pane.resize(rows, cols);
        }

        // Title: session name, then clickable Terminal | Log tabs for kg sessions.
        let (name, meta) = self.titles();
        f.render_widget(block, area);
        let mut x = area.x + 2;
        let title = format!(" {name} ");
        let tw = (title.width() as u16).min(area.width.saturating_sub(30));
        f.render_widget(Line::from(title).bold(), Rect::new(x, area.y, tw, 1));
        x += tw + 1;
        if let Some(Key::Session(id)) = &self.sel
            && self.pane(id).is_some()
        {
            let on_log = self.show_log.contains(id);
            for (label, act, active) in [
                (
                    " Terminal ",
                    Action::ShowTerminal,
                    !on_log && !self.diff_active,
                ),
                (" Log ", Action::ShowLog, on_log && !self.diff_active),
            ] {
                x = self.button(f, x, area.y, label, act, active) + 1;
            }
        }
        if matches!(&self.sel, Some(Key::Shell(n)) if self.shell(n).is_some()) {
            let active = !self.diff_active;
            x = self.button(f, x, area.y, " Terminal ", Action::ShowTerminal, active) + 1;
        }
        if let Some(d) = &self.diff {
            let name = d.path.rsplit('/').next().unwrap_or(&d.path).to_string();
            let label = format!(" Diff: {} ", clip(&name, 24));
            x = self.button(f, x, area.y, &label, Action::ShowDiff, self.diff_active) + 1;
        }
        let _ = x;
        if !meta.is_empty() {
            let mw = (meta.width() as u16).min(area.width.saturating_sub(4));
            let r = Rect::new(
                area.right().saturating_sub(mw + 2),
                area.bottom() - 1,
                mw,
                1,
            );
            f.render_widget(Line::from(meta).fg(DIM), r);
        }

        if self.diff_active
            && let Some(d) = &mut self.diff
        {
            let snap = self.changes.snapshot();
            let (a, r) = snap
                .entries
                .iter()
                .find(|e| e.path == d.path)
                .map(|e| (e.added, e.removed))
                .unwrap_or((0, 0));
            d.view.draw(f, inner, &d.diff, a, r);
            return;
        }
        if self.showing_terminal() {
            let who = match &self.sel {
                Some(Key::Shell(n)) => n.clone(),
                _ => "claude".to_string(),
            };
            if let Some(p) = self.sel_pane() {
                p.signals.dirty.store(false, Ordering::Relaxed);
                if typing {
                    p.signals.bell.store(false, Ordering::Relaxed);
                }
                let cursor = p.render(inner, f.buffer_mut());
                if typing && let Some(c) = cursor {
                    f.set_cursor_position(c);
                }
                let back = p.scrolled_back();
                let exited = p.exited.clone();
                if back > 0 {
                    self.live_button(f, area, &format!(" ↑{back} lines · ↓ live "));
                } else if let Some(e) = exited {
                    let mut msg = format!(" {who} {e} · press x to remove ");
                    if matches!(self.sel, Some(Key::Shell(_))) {
                        // Covers the status on the right (it says the same).
                        let w = (area.width as usize).saturating_sub(4);
                        msg = format!("{msg:<w$}");
                    }
                    f.render_widget(
                        Line::from(msg).fg(GOLD),
                        Rect::new(area.x + 2, area.bottom() - 1, area.width - 4, 1),
                    );
                } else if !typing {
                    let hint = " click or Enter to type ";
                    let w = hint.width() as u16;
                    f.render_widget(
                        Line::from(hint).fg(DIM),
                        Rect::new(area.x + 2, area.bottom() - 1, w, 1),
                    );
                }
            }
            return;
        }

        if let Some(Key::Task(sid, tid)) = self.sel.clone() {
            self.draw_task(f, inner, &sid, &tid);
            return;
        }

        let Some(path) = self.transcript_path() else {
            let msg = if self.rows.is_empty() {
                vec![
                    Line::from(""),
                    Line::from("  King's Gambit").fg(ACCENT).bold(),
                    Line::from("  Run and watch many Claude Code sessions and their subagents.")
                        .fg(DIM),
                    Line::from(""),
                    Line::from("  n / New    start a Claude session here"),
                    Line::from("  ? / Help   all controls"),
                ]
            } else {
                if self.sel == Some(Key::Older) {
                    let mut v = vec![
                        Line::from("  Sessions idle for more than 5 minutes, or finished.").fg(DIM),
                        Line::from(
                            "  Click the row or press Enter to show or hide them in the list.",
                        )
                        .fg(DIM),
                        Line::from(""),
                    ];
                    for s in self.sessions.iter().filter(|s| self.is_older(s)) {
                        v.push(Line::from(vec![
                            Span::styled("  ● ", Style::default().fg(DIM)),
                            Span::raw(s.title.clone()),
                            Span::styled(
                                format!("  {} ago · {}", ago(s.mtime), short_path(&s.cwd)),
                                Style::default().fg(DIM),
                            ),
                        ]));
                    }
                    v
                } else {
                    vec![Line::from("  waiting for the first message…").fg(DIM)]
                }
            };
            f.render_widget(Paragraph::new(msg), inner);
            return;
        };
        self.render_cache(&path, inner.width.saturating_sub(1));
        let Some(c) = &self.cache else { return };
        let h = inner.height as usize;
        let max_top = c.lines.len().saturating_sub(h);
        let top = self.scroll_top.map_or(max_top, |t| t.min(max_top));
        let visible: Vec<Line> = c.lines.iter().skip(top).take(h).cloned().collect();
        self.hits.expand_rows = c
            .notes
            .iter()
            .filter(|&&n| n >= top && n < top + h)
            .map(|&n| inner.y + (n - top) as u16)
            .collect();
        f.render_widget(Paragraph::new(visible), inner);
        if self.scroll_top.is_some() {
            let pct = (top * 100).checked_div(max_top).unwrap_or(100);
            self.live_button(f, area, &format!(" {pct}% · ↓ live "));
        }
    }

    fn live_button(&mut self, f: &mut Frame, area: Rect, label: &str) {
        let w = label.width() as u16;
        let x = area.x + 2;
        f.render_widget(
            Line::from(label.to_string()).style(Style::default().fg(Color::Black).bg(GOLD)),
            Rect::new(x, area.bottom() - 1, w, 1),
        );
        self.hits
            .buttons
            .push((Rect::new(x, area.bottom() - 1, w, 1), Action::Live));
    }

    /// Draw a clickable button; returns the x after it.
    fn button(
        &mut self,
        f: &mut Frame,
        x: u16,
        y: u16,
        label: &str,
        act: Action,
        active: bool,
    ) -> u16 {
        let w = label.width() as u16;
        let style = if active {
            Style::default().fg(Color::Black).bg(ACCENT).bold()
        } else {
            Style::default().fg(Color::White).bg(BTN_BG)
        };
        let r = Rect::new(x, y, w, 1).intersection(f.area());
        f.render_widget(Line::from(label.to_string()).style(style), r);
        self.hits.buttons.push((r, act));
        x + w
    }

    fn titles(&self) -> (String, String) {
        let tokens = |p: &PathBuf| self.transcripts.get(p).map_or(0, |t| t.output_tokens());
        let model = |p: &PathBuf| self.transcripts.get(p).and_then(|t| t.model.clone());
        match &self.sel {
            Some(Key::Session(id)) | Some(Key::Finished(id)) => {
                let Some(s) = self.session(id) else {
                    return Default::default();
                };
                let m = model(&s.path)
                    .map(|m| format!("{m} · "))
                    .unwrap_or_default();
                let name = match self.fork_of(id) {
                    Some(f) => {
                        let parent = self
                            .session(&f.parent)
                            .map_or("session".into(), |p| p.title.clone());
                        let task = if f.task.is_empty() {
                            "side conversation"
                        } else {
                            &f.task
                        };
                        format!("⑂ {task} · fork of {parent}")
                    }
                    None => s.title.clone(),
                };
                (
                    name,
                    format!(
                        " {m}{} output tokens · {} ",
                        fmt_k(tokens(&s.path)),
                        &s.id[..8]
                    ),
                )
            }
            Some(Key::Sub(sid, aid)) => {
                let Some(sub) = self
                    .session(sid)
                    .and_then(|s| s.subs.iter().find(|x| &x.id == aid))
                else {
                    return Default::default();
                };
                let m = model(&sub.path)
                    .or(sub.model.clone())
                    .map(|m| format!("{m} · "))
                    .unwrap_or_default();
                (
                    format!(
                        "{} · {} · {}",
                        sub.agent_type,
                        sub.description,
                        if sub.outcome.is_failure() {
                            format!("done ✗ {}", sub.outcome.label())
                        } else {
                            state_label(sub.state)
                        }
                    ),
                    format!(
                        " {m}{} output tokens · {} ",
                        fmt_k(tokens(&sub.path)),
                        sub.id
                    ),
                )
            }
            Some(Key::Task(sid, tid)) => {
                let Some(t) = self
                    .session(sid)
                    .and_then(|s| s.tasks.iter().find(|x| &x.info.id == tid))
                else {
                    return Default::default();
                };
                let kind = match t.info.kind {
                    crate::transcript::BgKind::Shell => "background command",
                    crate::transcript::BgKind::Monitor => "monitor",
                };
                (
                    format!("{} · {kind} · {}", t.info.description, t.state.label()),
                    format!(" {} ", t.info.id),
                )
            }
            Some(Key::Older) => ("Inactive sessions".into(), String::new()),
            Some(Key::Shell(n)) => {
                let Some(s) = self.shell(n) else {
                    return Default::default();
                };
                let state = match (&s.pane.exited, s.pane.exit_code) {
                    (None, _) => "running".to_string(),
                    (Some(_), Some(c)) => format!("exited {c}"),
                    (Some(e), None) => e.clone(),
                };
                let shared = if s.shared {
                    format!(" · shared: kg shell tail {}", s.name)
                } else {
                    " · private (S shares it)".to_string()
                };
                (
                    format!("{} · {}", s.name, s.title),
                    format!(
                        " {state} · {}{shared} ",
                        short_path(&s.cwd.to_string_lossy())
                    ),
                )
            }
            None => Default::default(),
        }
    }

    fn render_cache(&mut self, path: &PathBuf, width: u16) {
        let Some(t) = self.transcripts.get(path) else {
            self.cache = None;
            return;
        };
        if let Some(c) = &self.cache
            && &c.path == path
            && c.generation == t.generation
            && c.width == width
            && c.expand == self.expand
        {
            return;
        }
        let (lines, notes) = render_items(&t.items, width as usize, self.expand);
        self.cache = Some(RenderCache {
            path: path.clone(),
            generation: t.generation,
            width,
            expand: self.expand,
            lines,
            notes,
        });
    }

    fn draw_footer(&mut self, f: &mut Frame, area: Rect) {
        let mut x = area.x;
        if self.mode == Mode::Terminal {
            x = self.button(f, x, area.y, " ◂ Back ", Action::Leave, false) + 2;
            let into = match &self.sel {
                Some(Key::Shell(n)) => n.clone(),
                _ => "Claude".to_string(),
            };
            let msg = match &self.status {
                Some((m, at)) if at.elapsed() < Duration::from_secs(4) => {
                    Line::from(m.clone()).fg(GOLD)
                }
                _ => Line::from(format!(
                    "typing into {into} · Ctrl+Q back · Shift+PgUp scroll"
                ))
                .fg(DIM),
            };
            f.render_widget(
                msg,
                Rect::new(x, area.y, area.width.saturating_sub(x - area.x), 1),
            );
            return;
        }
        let buttons = [
            (" New ", Action::New),
            (" Shell ", Action::NewShell),
            (" Open ", Action::Open),
            (" Fork ", Action::Fork),
            (" Close ", Action::Close),
            (
                if self.expand {
                    " Collapse "
                } else {
                    " Expand "
                },
                Action::Expand,
            ),
            (" Files ", Action::Tree),
            (" Help ", Action::Help),
            (" Quit ", Action::Quit),
        ];
        for (label, act) in buttons {
            x = self.button(f, x, area.y, label, act, false) + 1;
        }
        if matches!(&self.sel, Some(Key::Session(id)) if self.fork_of(id).is_some()) {
            x = self.button(f, x, area.y, " ⇧ Send back ", Action::SendBack, true) + 1;
        }
        if let Some(Key::Shell(n)) = &self.sel
            && let Some(shared) = self.shell(n).map(|s| s.shared)
        {
            let label = if shared { " Unshare " } else { " Share " };
            x = self.button(f, x, area.y, label, Action::ToggleShare, !shared) + 1;
        }
        let msg = match &self.status {
            Some((m, at)) if at.elapsed() < Duration::from_secs(4) => {
                Line::from(format!(" {m}")).fg(GOLD)
            }
            _ if self.searching => Line::from(" type to filter · Enter keep · Esc clear").fg(DIM),
            _ if matches!(self.sel, Some(Key::Finished(_) | Key::Older)) => {
                Line::from(" Enter or click: show / hide this group").fg(DIM)
            }
            _ if matches!(self.sel, Some(Key::Shell(_))) => {
                Line::from(" Enter type · S share with Claude · x close · ? help").fg(DIM)
            }
            _ if matches!(self.sel, Some(Key::Task(..))) => {
                Line::from(" background task of a session · ↑↓ select · ? help").fg(DIM)
            }
            _ => Line::from(
                " ↑↓ select · Enter open · n new · s shell · x close · Tab terminal/log · ? help",
            )
            .fg(DIM),
        };
        f.render_widget(
            msg,
            Rect::new(x + 1, area.y, area.right().saturating_sub(x + 1), 1),
        );
    }
}

fn draw_help(f: &mut Frame, area: Rect) {
    let rows = [
        ("Mouse", ""),
        ("  click", "select a session or subagent"),
        ("  double-click", "open the session (type into it)"),
        ("  click right pane", "type into a kg session"),
        ("  click left pane", "stop typing, back to the list"),
        ("  wheel", "scroll whatever is under the pointer"),
        ("  … +N lines", "click to show full tool output"),
        ("  ▸ rows", "click to show folded subagents / sessions"),
        (
            "  $ / ◉ rows",
            "background commands / monitors of a session",
        ),
        ("", ""),
        ("Keys", ""),
        ("  ↑ ↓", "select"),
        ("  Enter", "open: type into it / resume it inside kg"),
        ("  n", "new Claude session"),
        ("  s", "new terminal: your $SHELL in the launch directory"),
        (
            "  S",
            "share / unshare a terminal's output with Claude (kg shell tail)",
        ),
        ("  f", "fork: a copy with the same context, in parallel"),
        ("  b", "send a fork's result back to its main session"),
        ("  x  x", "close a kg session"),
        ("  Tab", "switch Terminal / Log"),
        ("  PgUp PgDn · End", "scroll · back to live"),
        ("  e", "full / short tool output"),
        ("  /", "search sessions and subagents (Esc clears)"),
        ("  !", "jump to the next session that needs input"),
        (
            "  Ctrl+U · u · F10",
            "usage: plan limits and token totals (F10 while typing)",
        ),
        (
            "  t",
            "file tree: focus, unfocus, hide (↑↓ ←→ Enter, c = changed only)",
        ),
        (
            "  p",
            "pin the Files panel to the launch directory (press again to follow the session)",
        ),
        (
            "  tree Enter",
            "open the file's diff as a tab (Esc closes; s split, n/p hunk)",
        ),
        ("  Ctrl+Q", "while typing: back to the list"),
        ("  q  q", "quit"),
        ("", ""),
        ("Requests from Claude (popups take every key)", ""),
        (
            "  sudo password",
            "kg askpass (sudo -A): type it, Enter sends, Esc cancels",
        ),
        (
            "  run approval",
            "kg run: Enter / Run starts it in a shared terminal, Esc denies",
        ),
        ("", ""),
        ("Hooks", ""),
        ("  kg hooks install", "exact states + desktop notifications"),
    ];
    let w = 70.min(area.width);
    let h = (rows.len() as u16 + 4).min(area.height);
    let r = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::from(format!(" {k}")).fg(ACCENT).bold()
            } else {
                Line::from(vec![
                    Span::styled(format!(" {k:<20}"), Style::default().fg(GOLD)),
                    Span::raw(*d),
                ])
            }
        })
        .collect();
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(ACCENT))
                .title(" Help ".bold())
                .title_bottom(
                    Line::from(" click or press any key to close ")
                        .fg(DIM)
                        .right_aligned(),
                ),
        ),
        r,
    );
}

/// Pad a line to the full width so the selection background spans the row.
/// Shorten the span at `flex` (with "…") so the whole row fits in `width`,
/// keeping the spans after it (state, age) visible.
/// The last `max` bytes of a text file with escape sequences removed (empty when unreadable).
fn tail_text(path: &std::path::Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max);
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(start)).is_err() || f.take(len - start).read_to_end(&mut buf).is_err()
    {
        return String::new();
    }
    let mut text = crate::shelllog::strip(&buf);
    if start > 0 {
        // The first line is probably cut in the middle.
        if let Some(i) = text.find('\n') {
            text.drain(..=i);
        }
    }
    text
}

fn short_dur(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + c.width().unwrap_or(0) + 1 > max {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

fn fit(mut spans: Vec<Span<'static>>, width: usize, flex: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|s| s.width()).sum();
    if total <= width || flex >= spans.len() {
        return spans;
    }
    let others = total - spans[flex].width();
    let room = width.saturating_sub(others);
    if room >= 2 {
        let text: String = spans[flex].content.to_string();
        let mut out = String::new();
        let mut w = 0;
        for ch in text.chars() {
            let cw = ch.width().unwrap_or(0);
            if w + cw + 1 > room {
                break;
            }
            out.push(ch);
            w += cw;
        }
        out.push('…');
        spans[flex].content = out.into();
    } else {
        spans.truncate(flex + 1);
    }
    spans
}

fn pad(mut l: Line<'static>, width: usize, selected: bool) -> Line<'static> {
    let used = l.width();
    if used < width {
        l.spans.push(Span::raw(" ".repeat(width - used)));
    }
    if selected {
        l.style(Style::default().bg(SEL_BG))
    } else {
        l
    }
}

/// Running subagents, and ones that finished in the last two minutes, stay in
/// view; older finished ones fold into "▸ N finished subagents".
/// A background task stays in the list while it runs and for two minutes after; then it
/// folds into the session's "finished" row, like a subagent.
fn task_visible(t: &Task) -> bool {
    !t.state.is_finished()
        || SystemTime::now()
            .duration_since(t.activity)
            .unwrap_or_default()
            < Duration::from_secs(120)
}

const TASK_FG: Color = Color::Rgb(110, 200, 220);

/// Icon and colour of a task row: `$` for a background command, `◉` for a monitor.
fn task_look(t: &Task) -> (&'static str, Color) {
    let icon = match (t.info.kind, t.state.is_failure()) {
        (_, true) => "✗",
        (crate::transcript::BgKind::Shell, _) => "$",
        (crate::transcript::BgKind::Monitor, _) => "◉",
    };
    let color = match t.state {
        TaskState::Running => TASK_FG,
        TaskState::Failed | TaskState::Killed => Color::Red,
        _ => DIM,
    };
    (icon, color)
}

/// The short status text after a task's description.
fn task_meta(t: &Task) -> String {
    let age = ago(t.activity);
    let events = t.info.events_total;
    match (t.info.kind, t.state) {
        (crate::transcript::BgKind::Monitor, TaskState::Running) => {
            format!("watching · {events} events · {age}")
        }
        (crate::transcript::BgKind::Monitor, s) => {
            format!("{} · {events} events · {age}", s.label())
        }
        (_, TaskState::Running) => format!("running · {age}"),
        (_, s) => format!("{} · {age}", s.label()),
    }
}

fn sub_visible(x: &crate::discovery::Sub) -> bool {
    matches!(x.state, State::Working | State::Waiting)
        || SystemTime::now()
            .duration_since(x.mtime)
            .unwrap_or_default()
            < Duration::from_secs(120)
}

fn state_color(s: State) -> Color {
    match s {
        State::Working => Color::Green,
        State::Waiting => GOLD,
        State::YourTurn => Color::Cyan,
        State::Done | State::Quiet => DIM,
    }
}

fn state_label(s: State) -> String {
    s.label().to_string()
}

fn fmt_k(n: u64) -> String {
    if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

// ---------- transcript rendering ----------

/// Returns the lines and the indices of "… +N lines" notes (clickable).
pub fn render_items(
    items: &[Item],
    width: usize,
    expand: bool,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    let max = |n: usize| if expand { None } else { Some(n) };
    for item in items {
        let (prefix, pstyle, text, tstyle, limit, gap): (
            &str,
            Style,
            String,
            Style,
            Option<usize>,
            bool,
        ) = match item {
            Item::Prompt(t) => (
                "❯ ",
                Style::default().fg(Color::Cyan).bold(),
                t.clone(),
                Style::default().bold(),
                max(30),
                true,
            ),
            Item::Text(t) => (
                "● ",
                Style::default().fg(Color::White),
                t.clone(),
                Style::default(),
                None,
                true,
            ),
            Item::Thinking(t) => (
                "∴ ",
                Style::default().fg(ACCENT),
                t.clone(),
                Style::default().fg(DIM).add_modifier(Modifier::ITALIC),
                max(4),
                false,
            ),
            Item::Tool { name, summary } => (
                "⏺ ",
                Style::default().fg(Color::Green).bold(),
                if summary.is_empty() {
                    name.clone()
                } else {
                    format!("{name}  {summary}")
                },
                Style::default().fg(Color::Green),
                max(3),
                false,
            ),
            Item::Result { text, is_error } => (
                "  ⎿ ",
                Style::default().fg(DIM),
                if text.trim().is_empty() {
                    "(no output)".into()
                } else {
                    text.trim_end().to_string()
                },
                if *is_error {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default().fg(DIM)
                },
                max(6),
                false,
            ),
        };
        if gap {
            out.push(Line::from(""));
        }
        if block(&mut out, prefix, pstyle, &text, tstyle, width, limit) {
            notes.push(out.len() - 1);
        }
    }
    (out, notes)
}

/// Append a wrapped block; returns true if it was cut short (last line is the note).
fn block(
    out: &mut Vec<Line<'static>>,
    prefix: &str,
    pstyle: Style,
    text: &str,
    tstyle: Style,
    width: usize,
    max: Option<usize>,
) -> bool {
    let pw = prefix.width();
    let indent = " ".repeat(pw);
    let wrapped = wrap(&sanitize(text), width.saturating_sub(pw).max(8));
    let total = wrapped.len();
    let keep = max.map_or(total, |m| m.min(total));
    for (i, l) in wrapped.into_iter().take(keep).enumerate() {
        let p = if i == 0 {
            Span::styled(prefix.to_string(), pstyle)
        } else {
            Span::raw(indent.clone())
        };
        out.push(Line::from(vec![p, Span::styled(l, tstyle)]));
    }
    if keep < total {
        out.push(Line::from(vec![
            Span::raw(indent),
            Span::styled(
                format!("… +{} lines (click to expand)", total - keep),
                Style::default().fg(ACCENT).italic(),
            ),
        ]));
        return true;
    }
    false
}

/// Strip ANSI escapes and control characters that would corrupt the screen.
fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        let mut w = 0;
        for word in raw.split_inclusive(' ') {
            let ww = word.width();
            if w + ww > width && w > 0 {
                out.push(std::mem::take(&mut line).trim_end().to_string());
                w = 0;
            }
            if ww > width {
                for ch in word.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if w + cw > width {
                        out.push(std::mem::take(&mut line));
                        w = 0;
                    }
                    line.push(ch);
                    w += cw;
                }
            } else {
                line.push_str(word);
                w += ww;
            }
        }
        out.push(line.trim_end().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A fake client: records replies, can hang up.
    #[derive(Clone, Default)]
    struct Fake {
        got: Arc<Mutex<Vec<Reply>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl Peer for Fake {
        fn send(&mut self, r: &Reply) -> bool {
            self.got.lock().unwrap().push(r.clone());
            !*self.closed.lock().unwrap()
        }
        fn hung_up(&self) -> bool {
            *self.closed.lock().unwrap()
        }
    }

    fn askpass() -> Request {
        Request::Askpass {
            prompt: "[sudo] password: ".into(),
            command: Some("sudo true".into()),
            session: None,
        }
    }

    fn run() -> Request {
        Request::Run {
            argv: vec!["make".into(), "install".into()],
            cwd: PathBuf::from("/tmp"),
            session: Some("abc".into()),
        }
    }

    #[test]
    fn queue_drops_hung_up_clients() {
        let mut q = Requests::default();
        let (a, b, c) = (Fake::default(), Fake::default(), Fake::default());
        q.push(askpass(), Box::new(a.clone()));
        q.push(run(), Box::new(b.clone()));
        q.push(askpass(), Box::new(c.clone()));
        assert_eq!(q.prune(), 0);
        *a.closed.lock().unwrap() = true;
        *c.closed.lock().unwrap() = true;
        assert_eq!(q.prune(), 2);
        assert_eq!(q.len(), 1);
        assert!(matches!(q.front().unwrap().req, Request::Run { .. }));
        // Nothing was sent to the ones that left.
        assert!(a.got.lock().unwrap().is_empty());
    }

    #[test]
    fn secret_is_sent_once_and_edited_in_place() {
        let mut q = Requests::default();
        let f = Fake::default();
        q.push(askpass(), Box::new(f.clone()));
        let p = q.front_mut().unwrap();
        let cap = p.secret.capacity();
        for c in "hunter2ä".chars() {
            p.push_secret(c);
        }
        p.push_secret('\u{7}'); // control characters are ignored
        p.pop_secret(); // removes the whole 'ä'
        assert_eq!(p.secret, "hunter2");
        // Edited inside the same buffer.
        assert_eq!(p.secret.capacity(), cap);
        p.clear_secret();
        assert!(p.secret.is_empty());
        p.push_secret('x');
        assert!(q.send_secret());
        assert!(q.is_empty());
        assert_eq!(*f.got.lock().unwrap(), vec![Reply::Secret("x".into())]);
    }

    #[test]
    fn secret_never_grows_past_its_buffer() {
        let mut q = Requests::default();
        q.push(askpass(), Box::new(Fake::default()));
        let p = q.front_mut().unwrap();
        for _ in 0..MAX_SECRET + 10 {
            p.push_secret('a');
        }
        assert_eq!(p.secret.len(), p.secret.capacity());
        assert!(p.secret.len() >= MAX_SECRET && p.secret.len() < MAX_SECRET + 10);
    }

    #[test]
    fn deny_and_take_front() {
        let mut q = Requests::default();
        let (a, b) = (Fake::default(), Fake::default());
        q.push(askpass(), Box::new(a.clone()));
        q.push(run(), Box::new(b.clone()));
        assert!(q.answer(&Reply::Denied("cancelled".into())));
        assert_eq!(
            *a.got.lock().unwrap(),
            vec![Reply::Denied("cancelled".into())]
        );
        let (req, mut peer) = q.take_front().unwrap();
        assert_eq!(req, run());
        assert!(q.is_empty());
        peer.send(&Reply::Started {
            shell: "run-1".into(),
        });
        assert_eq!(b.got.lock().unwrap().len(), 1);
        assert!(!q.answer(&Reply::Denied("x".into())));
    }

    #[test]
    fn names_are_unique_and_safe() {
        assert_eq!(alloc_name("run", |_| false), "run-1");
        let taken = ["shell-1", "shell-2", "shell-4"];
        assert_eq!(alloc_name("shell", |n| taken.contains(&n)), "shell-3");
        assert_eq!(alloc_name("a b", |_| false), "a-b-1");
    }

    #[test]
    fn command_quoting_for_display() {
        let q = |a: &[&str]| quote_command(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(q(&["sudo", "pacman", "-Syu"]), "sudo pacman -Syu");
        assert_eq!(
            q(&["sh", "-c", "echo hi; read x"]),
            "sh -c 'echo hi; read x'"
        );
        assert_eq!(q(&["echo", "it's", ""]), r"echo 'it'\''s' ''");
        assert_eq!(q(&["printf", "a\nb\x1b[2J"]), r"printf $'a\nb\e[2J'");
        assert_eq!(q(&["x", "a'\\\u{7}"]), r"x $'a\'\\\u0007'");
        assert_eq!(q(&["cp", "/a/b.txt", "~/x y"]), "cp /a/b.txt '~/x y'");
    }

    #[test]
    fn rows_with_shells() {
        let shells = vec![
            (
                "shell-1".to_string(),
                "zsh".to_string(),
                "/home/u".to_string(),
            ),
            (
                "run-1".to_string(),
                "sudo make install".to_string(),
                "/tmp/p".to_string(),
            ),
        ];
        let all = shell_rows(&shells, "");
        assert_eq!(
            all,
            vec![Key::Shell("shell-1".into()), Key::Shell("run-1".into())]
        );
        assert_eq!(
            shell_rows(&shells, "make"),
            vec![Key::Shell("run-1".into())]
        );
        assert_eq!(
            shell_rows(&shells, "/home"),
            vec![Key::Shell("shell-1".into())]
        );
        assert!(shell_rows(&shells, "nothing").is_empty());

        // Section titles only appear when terminals are listed.
        let mut rows = all.clone();
        rows.push(Key::Session("s1".into()));
        rows.push(Key::Older);
        assert_eq!(sections(&rows), vec![(0, "Terminals"), (2, "Sessions")]);
        assert_eq!(sections(&all), vec![(0, "Terminals")]);
        assert!(sections(&[Key::Session("s1".into()), Key::Older]).is_empty());
    }
}
