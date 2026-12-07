//! The TUI: sessions and their subagents on the left, the selected one's live
//! terminal or transcript on the right. Everything works by keyboard and mouse.

use crate::discovery::{ago, short_path, Scanner, Session, State};
use crate::hooks::{self, EventLog, HookState};
use crate::notify;
use crate::pane::Pane;
use crate::transcript::{Item, Transcript};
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
use std::collections::{HashMap, HashSet};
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
    /// Collapsible row holding a session's finished subagents.
    Finished(String),
    /// Collapsible row holding sessions that have gone quiet.
    Older,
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
    Leave,
    ShowTerminal,
    ShowLog,
    Live,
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
}

/// A hook state older than this, with no other sign of life, is not trusted.
const HOOK_STALE: Duration = Duration::from_secs(30 * 60);

struct RenderCache {
    path: PathBuf,
    generation: u64,
    width: u16,
    expand: bool,
    lines: Vec<Line<'static>>,
    notes: Vec<usize>,
}

pub fn run(window: Duration, dir: PathBuf, claude_args: Vec<String>) -> Result<()> {
    let mut terminal = ratatui::init();
    let enhanced = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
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
    let mut app = App::new(window, dir, claude_args);
    let result = app.run(&mut terminal);
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    drop(app); // ends sessions started inside kg
    result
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
            for p in &mut self.panes {
                p.poll_exit();
            }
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
        if self.mode != Mode::Terminal || self.last_active_write.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_active_write = Instant::now();
        if let Some(id) = self.sel_session_id() {
            let path = notify::active_path();
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, id);
        }
    }

    /// Prefer the exact state from hooks over the transcript-based guess.
    fn apply_hook_state(&self, s: &mut Session) {
        let Some((st, ts, _)) = self.hook_states.get(&s.id) else { return };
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
                }),
            }
        }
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
        let mut rows = Vec::new();
        let mut last = HashSet::new();
        let is_older = |s: &Session| self.is_older(s);
        let (live, older): (Vec<&Session>, Vec<&Session>) = self.sessions.iter().partition(|s| !is_older(s));
        let mut push = |s: &Session, rows: &mut Vec<Key>| {
            rows.push(Key::Session(s.id.clone()));
            let (active, finished): (Vec<_>, Vec<_>) =
                s.subs.iter().partition(|x| matches!(x.state, State::Working | State::Waiting));
            let mut children: Vec<Key> = active.iter().map(|x| Key::Sub(s.id.clone(), x.id.clone())).collect();
            if !finished.is_empty() {
                children.push(Key::Finished(s.id.clone()));
                if self.open_finished.contains(&s.id) {
                    children.extend(finished.iter().map(|x| Key::Sub(s.id.clone(), x.id.clone())));
                }
            }
            if let Some(k) = children.last() {
                last.insert(k.clone());
            }
            rows.extend(children);
        };
        for s in live {
            push(s, &mut rows);
        }
        if !older.is_empty() {
            rows.push(Key::Older);
            if self.show_older {
                for s in older {
                    push(s, &mut rows);
                }
            }
        }
        self.rows = rows;
        self.last_child = last;
        if self.sel.as_ref().is_none_or(|k| !self.rows.contains(k)) {
            // A hidden subagent's place is taken by its session.
            let parent = match &self.sel {
                Some(Key::Sub(s, _)) | Some(Key::Finished(s)) => Some(Key::Session(s.clone())),
                _ => None,
            };
            self.sel = parent.filter(|p| self.rows.contains(p)).or_else(|| self.rows.first().cloned());
        }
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
            Some(Key::Session(s)) | Some(Key::Sub(s, _)) | Some(Key::Finished(s)) => Some(s.clone()),
            _ => None,
        }
    }

    /// The selected session's terminal, if it runs inside kg and is alive.
    fn live_pane(&self) -> Option<&Pane> {
        match &self.sel {
            Some(Key::Session(s)) => self.pane(s).filter(|p| p.exited.is_none()),
            _ => None,
        }
    }

    fn live_pane_mut(&mut self) -> Option<&mut Pane> {
        let Some(Key::Session(id)) = self.sel.clone() else { return None };
        self.panes.iter_mut().find(|p| p.session_id == id && p.exited.is_none())
    }

    fn showing_terminal(&self) -> bool {
        matches!(&self.sel, Some(Key::Session(s)) if self.pane(s).is_some() && !self.show_log.contains(s))
    }

    fn transcript_path(&self) -> Option<PathBuf> {
        match &self.sel {
            Some(Key::Session(s)) | Some(Key::Finished(s)) => {
                let p = &self.session(s)?.path;
                (!p.as_os_str().is_empty()).then(|| p.clone())
            }
            Some(Key::Sub(s, a)) => Some(self.session(s)?.subs.iter().find(|x| &x.id == a)?.path.clone()),
            _ => None,
        }
    }

    fn needs_input(&self, s: &Session) -> bool {
        s.state == State::Waiting
            || self.pane(&s.id).is_some_and(|p| p.signals.bell.load(Ordering::Relaxed))
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    /// Destructive actions need a second press (or click) within 3 s.
    fn confirm(&mut self, what: &'static str, prompt: &str) -> bool {
        if let Some(a) = &self.armed
            && a.what == what && a.at.elapsed() < Duration::from_secs(3) {
                self.armed = None;
                return true;
            }
        self.armed = Some(Armed { what, at: Instant::now() });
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
        let i = self.sel.as_ref().and_then(|k| self.rows.iter().position(|r| r == k)).unwrap_or(0);
        let j = (i as isize + delta).clamp(0, self.rows.len() as isize - 1) as usize;
        self.select(self.rows[j].clone());
    }

    // ---------- actions ----------

    fn act(&mut self, a: Action) {
        if !matches!(a, Action::Close | Action::Quit | Action::Open) {
            self.armed = None;
        }
        match a {
            Action::New => self.launch(self.launch_dir.clone(), None),
            Action::Open => self.open(),
            Action::Close => self.close(),
            Action::Expand => {
                self.expand = !self.expand;
                self.flash(if self.expand { "showing full tool output" } else { "tool output shortened" });
            }
            Action::Help => self.help = !self.help,
            Action::Quit => {
                let live = self.panes.iter().filter(|p| p.exited.is_none()).count();
                if live == 0
                    || self.confirm("quit", &format!("quit again to confirm: ends {live} session(s) running in kg"))
                {
                    self.quit = true;
                }
            }
            Action::Leave => self.mode = Mode::Browse,
            Action::ShowTerminal | Action::ShowLog => {
                if let Some(Key::Session(id)) = self.sel.clone() {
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

    fn launch(&mut self, dir: PathBuf, resume: Option<String>) {
        let (rows, cols) = self.term_size;
        match Pane::spawn(dir, resume, &self.claude_args, rows, cols) {
            Ok(p) => {
                let id = p.session_id.clone();
                self.panes.retain(|q| q.session_id != id);
                self.panes.push(p);
                self.rescan();
                self.select(Key::Session(id.clone()));
                self.show_log.remove(&id);
                self.mode = Mode::Terminal;
                self.flash("session started · Ctrl+Q or click the list to go back");
            }
            Err(e) => self.flash(format!("could not start claude: {e:#}")),
        }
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
                let Some(s) = self.session(&id).cloned() else { return };
                if s.state == State::Working
                    && !self.confirm("open", "this session is busy in another terminal: open again to resume it here anyway")
                {
                    return;
                }
                let dir = PathBuf::from(&s.cwd);
                let dir = if dir.is_dir() { dir } else { self.launch_dir.clone() };
                self.launch(dir, Some(id));
            }
            Some(Key::Sub(..)) => self.flash("subagents are read-only: their log is shown on the right"),
            _ => {}
        }
    }

    fn close(&mut self) {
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
            self.mode = Mode::Browse;
            self.flash("session ended");
            self.rescan();
        }
    }

    /// Positive = down (towards newer output).
    fn scroll_main(&mut self, delta: isize) {
        if self.showing_terminal() {
            let id = self.sel_session_id().unwrap_or_default();
            if let Some(p) = self.panes.iter_mut().find(|p| p.session_id == id) {
                p.scroll(-delta);
            }
            return;
        }
        let total = self.cache.as_ref().map_or(0, |c| c.lines.len());
        let page = self.hits.main_inner.height as usize;
        let max_top = total.saturating_sub(page);
        let top = (self.scroll_top.unwrap_or(max_top) as isize + delta).clamp(0, max_top as isize) as usize;
        self.scroll_top = if top >= max_top { None } else { Some(top) };
    }

    // ---------- input ----------

    fn handle(&mut self, ev: Event) {
        match ev {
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
                    && let Some(p) = self.live_pane_mut() {
                        p.paste(&text);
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
            KeyCode::PageUp if shift => self.scroll_main(-(self.hits.main_inner.height as isize / 2)),
            KeyCode::PageDown if shift => self.scroll_main(self.hits.main_inner.height as isize / 2),
            _ => {
                if let Some(p) = self.live_pane_mut() {
                    p.scroll_to_bottom();
                    p.send_key(k);
                }
            }
        }
    }

    fn key_browse(&mut self, k: KeyEvent) {
        if self.help {
            self.help = false;
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.hits.main_inner.height.max(2) as isize - 1;
        match k.code {
            KeyCode::Char('q') => self.act(Action::Quit),
            KeyCode::Char('c') if ctrl => self.act(Action::Quit),
            KeyCode::Char('?') => self.act(Action::Help),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Enter => self.act(Action::Open),
            KeyCode::Char('n') => self.act(Action::New),
            KeyCode::Char('x') => self.act(Action::Close),
            KeyCode::Char('e') => self.act(Action::Expand),
            KeyCode::Tab => {
                if let Some(Key::Session(id)) = &self.sel
                    && self.pane(id).is_some() {
                        let a = if self.show_log.contains(id) { Action::ShowTerminal } else { Action::ShowLog };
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
        let rel = (m.column.saturating_sub(inner.x), m.row.saturating_sub(inner.y));

        // A child app that asked for the mouse (e.g. a full-screen TUI) gets it.
        if in_main && self.mode == Mode::Terminal && self.showing_terminal()
            && let Some(p) = self.live_pane_mut()
                && p.send_mouse(m.kind, m.modifiers, rel.0, rel.1) {
                    return;
                }

        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let d = if m.kind == MouseEventKind::ScrollUp { -WHEEL_LINES } else { WHEEL_LINES };
                if self.hits.list.contains(pos) {
                    let max = self.list_len().saturating_sub(self.hits.list.height as usize);
                    self.list_offset = (self.list_offset as isize + d).clamp(0, max as isize) as usize;
                    self.keep_sel_visible = false;
                } else if self.hits.main.contains(pos) {
                    self.scroll_main(d);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.help {
                    self.help = false;
                    return;
                }
                if let Some(a) = self.hits.buttons.iter().find(|(r, _)| r.contains(pos)).map(|b| b.1) {
                    self.act(a);
                    return;
                }
                if self.hits.list.contains(pos) {
                    self.mode = Mode::Browse;
                    let hit = self.hits.list_rows.iter().find(|(y, _)| *y == m.row).map(|r| r.1.clone());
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
        self.rows.iter().map(|k| if matches!(k, Key::Session(_)) { 2 } else { 1 }).sum()
    }

    // ---------- drawing ----------

    fn draw(&mut self, f: &mut Frame) {
        self.hits.buttons.clear();
        let [header, body, footer] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
        let list_w = (body.width * 32 / 100).clamp(30, 56).min(body.width / 2);
        let [left, right] = Layout::horizontal([Constraint::Length(list_w), Constraint::Min(10)]).areas(body);
        self.draw_header(f, header);
        self.draw_list(f, left);
        self.draw_main(f, right);
        self.draw_footer(f, footer);
        if self.help {
            draw_help(f, body);
        }
    }

    fn draw_header(&self, f: &mut Frame, area: Rect) {
        let subs = self.sessions.iter().flat_map(|s| &s.subs);
        let working = self.sessions.iter().filter(|s| s.state == State::Working).count()
            + subs.clone().filter(|s| s.state == State::Working).count();
        let waiting = self.sessions.iter().filter(|s| self.needs_input(s)).count()
            + subs.filter(|s| s.state == State::Waiting).count();
        let mut spans = vec![
            Span::styled(" KING'S GAMBIT ", Style::default().fg(Color::Black).bg(ACCENT).bold()),
            Span::raw("   "),
        ];
        if working > 0 {
            spans.push(Span::styled("● ", Style::default().fg(Color::Green)));
            spans.push(Span::raw(format!("{working} working   ")));
        }
        if waiting > 0 {
            spans.push(Span::styled("● ", Style::default().fg(GOLD)));
            spans.push(Span::styled(format!("{waiting} needs input   "), Style::default().fg(GOLD).bold()));
        }
        f.render_widget(Line::from(spans), area);
        let hooks = if self.hooks_on {
            Span::styled("hooks on  ", Style::default().fg(Color::Green))
        } else {
            Span::styled("hooks off: run kg hooks install  ", Style::default().fg(GOLD))
        };
        let dir = Span::styled(format!("{} ", short_path(&self.launch_dir.to_string_lossy())), Style::default().fg(DIM));
        f.render_widget(Line::from(vec![hooks, dir]).right_aligned(), area);
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        let focused = self.mode == Mode::Browse;
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
            .title(" Sessions ".bold());
        let inner = block.inner(area);
        f.render_widget(block, area);
        self.hits.list = inner;
        self.hits.list_rows.clear();

        // Lay out every row, then show the window that contains the selection.
        let w = inner.width as usize;
        let mut lines: Vec<(Line<'static>, Key)> = Vec::new();
        let mut sel_range = (0, 0);
        for key in &self.rows {
            let start = lines.len();
            let selected = Some(key) == self.sel.as_ref();
            for l in self.row_lines(key) {
                lines.push((pad(l, w, selected), key.clone()));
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
                self.hits.list_rows.push((inner.y + i as u16, k.clone()));
                l.clone()
            })
            .collect();
        f.render_widget(Paragraph::new(visible), inner);
    }

    fn row_lines(&self, key: &Key) -> Vec<Line<'static>> {
        match key {
            Key::Session(id) => {
                let Some(s) = self.session(id) else { return vec![] };
                let pane = self.pane(id);
                let mut l1 = vec![
                    Span::styled(" ● ", Style::default().fg(state_color(s.state))),
                    Span::styled(s.title.clone(), Style::default().bold()),
                ];
                if self.needs_input(s) && s.state != State::Waiting {
                    l1.push(Span::styled("  needs input", Style::default().fg(GOLD)));
                }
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
                        if s.cwd.is_empty() { format!(" · {}", ago(s.mtime)) } else { format!(" · {} · {}", ago(s.mtime), short_path(&s.cwd)) },
                        Style::default().fg(DIM),
                    ),
                ];
                if let Some(p) = pane {
                    let tag = if p.exited.is_some() { " · exited" } else { " · in kg" };
                    l2.push(Span::styled(tag, Style::default().fg(ACCENT)));
                }
                vec![Line::from(l1), Line::from(l2)]
            }
            Key::Sub(sid, aid) => {
                let Some(s) = self.session(sid) else { return vec![] };
                let Some(sub) = s.subs.iter().find(|x| &x.id == aid) else { return vec![] };
                let branch = if self.last_child.contains(key) { "└─" } else { "├─" };
                let indent = "  ".repeat(sub.depth.saturating_sub(1) as usize);
                vec![Line::from(vec![
                    Span::styled(format!("   {indent}{branch} "), Style::default().fg(DIM)),
                    Span::styled("● ", Style::default().fg(state_color(sub.state))),
                    Span::styled(sub.description.clone(), Style::default()),
                    Span::styled(format!("  {} · {}", sub.agent_type, ago(sub.mtime)), Style::default().fg(DIM)),
                ])]
            }
            Key::Finished(sid) => {
                let Some(s) = self.session(sid) else { return vec![] };
                let n = s.subs.iter().filter(|x| !matches!(x.state, State::Working | State::Waiting)).count();
                let open = self.open_finished.contains(sid);
                let branch = if self.last_child.contains(key) && !open { "└─" } else { "├─" };
                let word = if n == 1 { "subagent" } else { "subagents" };
                vec![Line::from(vec![
                    Span::styled(format!("   {branch} "), Style::default().fg(DIM)),
                    Span::styled(if open { "▾ " } else { "▸ " }, Style::default().fg(ACCENT)),
                    Span::styled(format!("{n} finished {word}"), Style::default().fg(DIM).italic()),
                ])]
            }
            Key::Older => {
                let n = self.older_count();
                vec![Line::from(vec![
                    Span::styled(if self.show_older { " ▾ " } else { " ▸ " }, Style::default().fg(ACCENT)),
                    Span::styled(format!("{n} inactive sessions"), Style::default().fg(DIM).italic()),
                ])]
            }
        }
    }

    fn older_count(&self) -> usize {
        self.sessions.iter().filter(|s| self.is_older(s)).count()
    }

    /// Quiet, or idle for a while, and not running inside kg.
    fn is_older(&self, s: &Session) -> bool {
        const IDLE_HIDE: Duration = Duration::from_secs(30 * 60);
        let idle_long = s.state == State::YourTurn
            && SystemTime::now().duration_since(s.mtime).unwrap_or_default() > IDLE_HIDE;
        (matches!(s.state, State::Quiet | State::Done) || idle_long) && self.pane(&s.id).is_none()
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

        // Title: session name, then clickable Terminal | Log tabs for kg sessions.
        let (name, meta) = self.titles();
        f.render_widget(block, area);
        let mut x = area.x + 2;
        let title = format!(" {name} ");
        let tw = (title.width() as u16).min(area.width.saturating_sub(30));
        f.render_widget(Line::from(title).bold(), Rect::new(x, area.y, tw, 1));
        x += tw + 1;
        if let Some(Key::Session(id)) = &self.sel
            && self.pane(id).is_some() {
                let on_log = self.show_log.contains(id);
                for (label, act, active) in
                    [(" Terminal ", Action::ShowTerminal, !on_log), (" Log ", Action::ShowLog, on_log)]
                {
                    x = self.button(f, x, area.y, label, act, active) + 1;
                }
            }
        if !meta.is_empty() {
            let mw = (meta.width() as u16).min(area.width.saturating_sub(4));
            let r = Rect::new(area.right().saturating_sub(mw + 2), area.bottom() - 1, mw, 1);
            f.render_widget(Line::from(meta).fg(DIM), r);
        }

        if self.showing_terminal() {
            let id = self.sel_session_id().unwrap_or_default();
            if let Some(p) = self.pane(&id) {
                p.signals.dirty.store(false, Ordering::Relaxed);
                if typing {
                    p.signals.bell.store(false, Ordering::Relaxed);
                }
                let cursor = p.render(inner, f.buffer_mut());
                if typing
                    && let Some(c) = cursor {
                        f.set_cursor_position(c);
                    }
                let back = p.scrolled_back();
                let exited = p.exited.clone();
                if back > 0 {
                    self.live_button(f, area, &format!(" ↑{back} lines · ↓ live "));
                } else if let Some(e) = exited {
                    let msg = format!(" claude {e} · press x to remove ");
                    f.render_widget(Line::from(msg).fg(GOLD), Rect::new(area.x + 2, area.bottom() - 1, area.width - 4, 1));
                } else if !typing {
                    let hint = " click or Enter to type ";
                    let w = hint.width() as u16;
                    f.render_widget(Line::from(hint).fg(DIM), Rect::new(area.x + 2, area.bottom() - 1, w, 1));
                }
            }
            return;
        }

        let Some(path) = self.transcript_path() else {
            let msg = if self.rows.is_empty() {
                vec![
                    Line::from(""),
                    Line::from("  King's Gambit").fg(ACCENT).bold(),
                    Line::from("  Run and watch many Claude Code sessions and their subagents.").fg(DIM),
                    Line::from(""),
                    Line::from("  n / New    start a Claude session here"),
                    Line::from("  ? / Help   all controls"),
                ]
            } else {
                if self.sel == Some(Key::Older) {
                    vec![
                        Line::from(format!("  {} sessions have been quiet for a while.", self.older_count())).fg(DIM),
                        Line::from("  Click the row or press Enter to show or hide them.").fg(DIM),
                    ]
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
            let pct = if max_top == 0 { 100 } else { top * 100 / max_top };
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
        self.hits.buttons.push((Rect::new(x, area.bottom() - 1, w, 1), Action::Live));
    }

    /// Draw a clickable button; returns the x after it.
    fn button(&mut self, f: &mut Frame, x: u16, y: u16, label: &str, act: Action, active: bool) -> u16 {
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
                let Some(s) = self.session(id) else { return Default::default() };
                let m = model(&s.path).map(|m| format!("{m} · ")).unwrap_or_default();
                (s.title.clone(), format!(" {m}{} output tokens · {} ", fmt_k(tokens(&s.path)), &s.id[..8]))
            }
            Some(Key::Sub(sid, aid)) => {
                let Some(sub) = self.session(sid).and_then(|s| s.subs.iter().find(|x| &x.id == aid)) else {
                    return Default::default();
                };
                let m = model(&sub.path).or(sub.model.clone()).map(|m| format!("{m} · ")).unwrap_or_default();
                (
                    format!("{} · {} · {}", sub.agent_type, sub.description, state_label(sub.state)),
                    format!(" {m}{} output tokens · {} ", fmt_k(tokens(&sub.path)), sub.id),
                )
            }
            Some(Key::Older) => ("Inactive sessions".into(), String::new()),
            None => Default::default(),
        }
    }

    fn render_cache(&mut self, path: &PathBuf, width: u16) {
        let Some(t) = self.transcripts.get(path) else {
            self.cache = None;
            return;
        };
        if let Some(c) = &self.cache
            && &c.path == path && c.generation == t.generation && c.width == width && c.expand == self.expand {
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
            f.render_widget(
                Line::from("typing into Claude · Ctrl+Q back · Shift+PgUp scroll").fg(DIM),
                Rect::new(x, area.y, area.width.saturating_sub(x - area.x), 1),
            );
            return;
        }
        let buttons = [
            (" New ", Action::New),
            (" Open ", Action::Open),
            (" Close ", Action::Close),
            (if self.expand { " Collapse " } else { " Expand " }, Action::Expand),
            (" Help ", Action::Help),
            (" Quit ", Action::Quit),
        ];
        for (label, act) in buttons {
            x = self.button(f, x, area.y, label, act, false) + 1;
        }
        let msg = match &self.status {
            Some((m, at)) if at.elapsed() < Duration::from_secs(4) => Line::from(format!(" {m}")).fg(GOLD),
            _ => Line::from(" ↑↓ select · Enter open · n new · x close · Tab terminal/log · ? help").fg(DIM),
        };
        f.render_widget(msg, Rect::new(x + 1, area.y, area.right().saturating_sub(x + 1), 1));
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
        ("", ""),
        ("Keys", ""),
        ("  ↑ ↓", "select"),
        ("  Enter", "open: type into it / resume it inside kg"),
        ("  n", "new Claude session"),
        ("  x  x", "close a kg session"),
        ("  Tab", "switch Terminal / Log"),
        ("  PgUp PgDn · End", "scroll · back to live"),
        ("  e", "full / short tool output"),
        ("  Ctrl+Q", "while typing: back to the list"),
        ("  q  q", "quit"),
    ];
    let w = 68.min(area.width);
    let h = (rows.len() as u16 + 4).min(area.height);
    let r = Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            if d.is_empty() {
                Line::from(format!(" {k}")).fg(ACCENT).bold()
            } else {
                Line::from(vec![Span::styled(format!(" {k:<20}"), Style::default().fg(GOLD)), Span::raw(*d)])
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
                .title_bottom(Line::from(" click or press any key to close ").fg(DIM).right_aligned()),
        ),
        r,
    );
}

/// Pad a line to the full width so the selection background spans the row.
fn pad(mut l: Line<'static>, width: usize, selected: bool) -> Line<'static> {
    let used = l.width();
    if used < width {
        l.spans.push(Span::raw(" ".repeat(width - used)));
    }
    if selected { l.style(Style::default().bg(SEL_BG)) } else { l }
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
    if n >= 1000 { format!("{:.1}k", n as f64 / 1000.0) } else { n.to_string() }
}

// ---------- transcript rendering ----------

/// Returns the lines and the indices of "… +N lines" notes (clickable).
pub fn render_items(items: &[Item], width: usize, expand: bool) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut out = Vec::new();
    let mut notes = Vec::new();
    let max = |n: usize| if expand { None } else { Some(n) };
    for item in items {
        let (prefix, pstyle, text, tstyle, limit, gap): (&str, Style, String, Style, Option<usize>, bool) = match item {
            Item::Prompt(t) => ("❯ ", Style::default().fg(Color::Cyan).bold(), t.clone(), Style::default().bold(), max(30), true),
            Item::Text(t) => ("● ", Style::default().fg(Color::White), t.clone(), Style::default(), None, true),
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
                if summary.is_empty() { name.clone() } else { format!("{name}  {summary}") },
                Style::default().fg(Color::Green),
                max(3),
                false,
            ),
            Item::Result { text, is_error } => (
                "  ⎿ ",
                Style::default().fg(DIM),
                if text.trim().is_empty() { "(no output)".into() } else { text.trim_end().to_string() },
                if *is_error { Style::default().fg(Color::Red) } else { Style::default().fg(DIM) },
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
fn block(out: &mut Vec<Line<'static>>, prefix: &str, pstyle: Style, text: &str, tstyle: Style, width: usize, max: Option<usize>) -> bool {
    let pw = prefix.width();
    let indent = " ".repeat(pw);
    let wrapped = wrap(&sanitize(text), width.saturating_sub(pw).max(8));
    let total = wrapped.len();
    let keep = max.map_or(total, |m| m.min(total));
    for (i, l) in wrapped.into_iter().take(keep).enumerate() {
        let p = if i == 0 { Span::styled(prefix.to_string(), pstyle) } else { Span::raw(indent.clone()) };
        out.push(Line::from(vec![p, Span::styled(l, tstyle)]));
    }
    if keep < total {
        out.push(Line::from(vec![
            Span::raw(indent),
            Span::styled(format!("… +{} lines (click to expand)", total - keep), Style::default().fg(ACCENT).italic()),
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
