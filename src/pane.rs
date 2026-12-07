//! A Claude Code process running inside kg, on its own pseudo-terminal.

use crate::shelllog::LogWriter;
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vt100::{MouseProtocolEncoding, MouseProtocolMode};

#[derive(Default)]
pub struct Signals {
    /// The program rang the bell: it wants attention.
    pub bell: AtomicBool,
    /// New output arrived since the last frame.
    pub dirty: AtomicBool,
    /// The reader thread reached the end of the output (all of it was processed).
    pub eof: AtomicBool,
}

/// Where a shared shell's raw output goes besides the screen (see `Pane::start_capture`).
type Capture = Arc<Mutex<Option<LogWriter>>>;

pub struct Bell(Arc<Signals>);

impl vt100::Callbacks for Bell {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.0.bell.store(true, Ordering::Relaxed);
    }
    fn visual_bell(&mut self, _: &mut vt100::Screen) {
        self.0.bell.store(true, Ordering::Relaxed);
    }
}

/// What to start in a pane: Claude (new, resumed, forked) or a plain terminal.
pub enum Launch {
    New,
    Resume(String),
    /// Copy the parent's conversation into a new session running in parallel.
    Fork {
        parent: String,
        prompt: Option<String>,
    },
    /// A command (`kg run`), its output captured into `log` from the first byte.
    Command {
        name: String,
        argv: Vec<String>,
        log: Option<LogWriter>,
    },
    /// The user's interactive shell (see `default_shell`).
    Shell {
        name: String,
        log: Option<LogWriter>,
    },
}

/// The user's shell: `$SHELL` (else /bin/sh); on Windows `COMSPEC` (else cmd.exe).
pub fn default_shell() -> String {
    let (var, fallback) = if cfg!(windows) {
        ("COMSPEC", "cmd.exe")
    } else {
        ("SHELL", "/bin/sh")
    };
    std::env::var(var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

pub struct Pane {
    /// The Claude session id, or the name of a shell pane.
    pub session_id: String,
    pub cwd: PathBuf,
    pub parser: Arc<Mutex<vt100::Parser<Bell>>>,
    pub signals: Arc<Signals>,
    writer: Box<dyn Write + Send>,
    master: Master,
    child: Proc,
    pub exited: Option<String>,
    /// Exit code once the process ended: its code, 128+N when killed by signal N,
    /// -1 when unknown.
    pub exit_code: Option<i32>,
    capture: Capture,
    size: (u16, u16),
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).unwrap()
}

impl Pane {
    /// Start `claude` in `cwd`. With `resume`, reopen that session; otherwise
    /// start a fresh one whose id we choose, so we can find its transcript.
    pub fn spawn(
        cwd: PathBuf,
        launch: Launch,
        extra_args: &[String],
        rows: u16,
        cols: u16,
    ) -> Result<Self> {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("opening a pseudo-terminal")?;
        let claude = || std::env::var("KG_CLAUDE").unwrap_or_else(|_| "claude".into());
        let mut first_prompt = None;
        let mut log = None;
        let mut is_claude = true;
        let mut cmd = match &launch {
            Launch::Command { argv, .. } => {
                let Some((prog, args)) = argv.split_first() else {
                    anyhow::bail!("empty command");
                };
                let mut c = CommandBuilder::new(prog);
                c.args(args);
                c
            }
            Launch::Shell { .. } => CommandBuilder::new(default_shell()),
            _ => CommandBuilder::new(claude()),
        };
        let session_id = match launch {
            Launch::New => {
                let id = uuid::Uuid::new_v4().to_string();
                cmd.args(["--session-id", &id]);
                id
            }
            Launch::Resume(id) => {
                cmd.args(["--resume", &id]);
                id
            }
            Launch::Fork { parent, prompt } => {
                // A new session id that starts with the parent's full conversation.
                let id = uuid::Uuid::new_v4().to_string();
                cmd.args(["--resume", &parent, "--fork-session", "--session-id", &id]);
                first_prompt = prompt;
                id
            }
            Launch::Command { name, log: l, .. } | Launch::Shell { name, log: l } => {
                log = l;
                is_claude = false;
                name
            }
        };
        if is_claude {
            cmd.args(extra_args);
            if let Some(p) = first_prompt {
                cmd.arg(p);
            }
            cmd.env("KG_SESSION", &session_id);
        }
        cmd.cwd(&cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env_remove("KG_HANDOVER");
        let what = if is_claude {
            "starting claude"
        } else {
            "starting the command"
        };
        let child = pty.slave.spawn_command(cmd).context(what)?;
        drop(pty.slave);

        let signals = Arc::new(Signals::default());
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nz(rows),
            nz(cols),
            5000,
            Bell(signals.clone()),
        )));
        let reader = pty.master.try_clone_reader()?;
        let writer = pty.master.take_writer()?;
        let capture: Capture = Arc::new(Mutex::new(log));
        start_reader(reader, parser.clone(), signals.clone(), capture.clone());
        Ok(Self {
            session_id,
            cwd,
            parser,
            signals,
            writer,
            master: Master::Portable(pty.master),
            child: Proc::Portable(child),
            exited: None,
            exit_code: None,
            capture,
            size: (rows, cols),
        })
    }

    /// Prepare to hand this terminal to a new kg process (in-place update):
    /// a duplicate of the PTY master without close-on-exec, plus the child pid.
    #[cfg(unix)]
    pub fn handover(&self) -> Option<Handover> {
        if self.exited.is_some() {
            return None;
        }
        let fd = match &self.master {
            Master::Portable(m) => m.as_raw_fd()?,
            Master::Raw(f) => std::os::fd::AsRawFd::as_raw_fd(f),
        };
        let pid = match &self.child {
            Proc::Portable(c) => c.process_id()? as i32,
            Proc::Pid(p) => *p,
        };
        // dup() gives a descriptor without FD_CLOEXEC, so it survives exec.
        let dup = unsafe { libc::dup(fd) };
        (dup >= 0).then(|| Handover {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            fd: dup,
            pid,
            rows: self.size.0,
            cols: self.size.1,
        })
    }

    /// Take over a terminal handed over by the previous kg process.
    #[cfg(unix)]
    pub fn adopt(h: Handover) -> Result<Self> {
        use std::os::fd::{FromRawFd, OwnedFd};
        let fd = unsafe { OwnedFd::from_raw_fd(h.fd) };
        unsafe {
            let flags = libc::fcntl(h.fd, libc::F_GETFD);
            libc::fcntl(h.fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
        let reader = std::fs::File::from(fd.try_clone()?);
        let writer = std::fs::File::from(fd.try_clone()?);
        let signals = Arc::new(Signals::default());
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nz(h.rows),
            nz(h.cols),
            5000,
            Bell(signals.clone()),
        )));
        let capture: Capture = Arc::new(Mutex::new(None));
        start_reader(
            Box::new(reader),
            parser.clone(),
            signals.clone(),
            capture.clone(),
        );
        let pane = Self {
            session_id: h.session_id,
            cwd: h.cwd,
            parser,
            signals,
            writer: Box::new(writer),
            master: Master::Raw(fd),
            child: Proc::Pid(h.pid),
            exited: None,
            exit_code: None,
            capture,
            size: (h.rows, h.cols),
        };
        // Our screen starts blank: a size change makes Claude redraw itself.
        set_winsize(&pane.master, h.rows, h.cols.saturating_sub(1).max(1));
        std::thread::sleep(std::time::Duration::from_millis(30));
        set_winsize(&pane.master, h.rows, h.cols);
        Ok(pane)
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size || rows == 0 || cols == 0 {
            return;
        }
        self.size = (rows, cols);
        self.parser.lock().unwrap().set_size(nz(rows), nz(cols));
        set_winsize(&self.master, rows, cols);
    }

    pub fn poll_exit(&mut self) {
        if self.exited.is_some() {
            return;
        }
        match &mut self.child {
            Proc::Portable(c) => {
                if let Ok(Some(status)) = c.try_wait() {
                    let code = match status.signal() {
                        Some(name) => signal_number(name).map_or(-1, |n| 128 + n),
                        None => i32::try_from(status.exit_code()).unwrap_or(-1),
                    };
                    self.exit_code = Some(code);
                    self.exited = Some(format!("exited ({code})"));
                }
            }
            #[cfg(unix)]
            Proc::Pid(pid) => {
                let mut status = 0;
                let r = unsafe { libc::waitpid(*pid, &mut status, libc::WNOHANG) };
                if r == *pid {
                    let code = if libc::WIFEXITED(status) {
                        libc::WEXITSTATUS(status)
                    } else if libc::WIFSIGNALED(status) {
                        128 + libc::WTERMSIG(status)
                    } else {
                        -1
                    };
                    self.exit_code = Some(code);
                    self.exited = Some(format!("exited ({code})"));
                } else if r < 0 {
                    self.exit_code = Some(-1);
                    self.exited = Some("exited".into());
                }
            }
        }
    }

    /// Also send the output to `log` (raw bytes, as they arrive). With `dump_screen`,
    /// the current screen text is written first, so the log starts with what the user
    /// sees now; nothing is lost or doubled in between.
    pub fn start_capture(&self, mut log: LogWriter, dump_screen: bool) -> std::io::Result<()> {
        let mut cap = self.capture.lock().unwrap();
        if dump_screen {
            let mut text = self.parser.lock().unwrap().screen().contents();
            let trimmed = text.trim_end().len();
            text.truncate(trimmed);
            if !text.is_empty() {
                text.push('\n');
                log.write_plain(text.as_bytes())?;
            }
        }
        *cap = Some(log);
        Ok(())
    }

    /// Stop sending output to the log (the log file itself is left alone).
    pub fn stop_capture(&self) {
        *self.capture.lock().unwrap() = None;
    }

    pub fn kill(&mut self) {
        match &mut self.child {
            Proc::Portable(c) => {
                let _ = c.kill();
            }
            #[cfg(unix)]
            Proc::Pid(pid) => unsafe {
                libc::kill(*pid, libc::SIGHUP);
            },
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    pub fn paste(&mut self, text: &str) {
        let bracketed = self.parser.lock().unwrap().screen().bracketed_paste();
        if bracketed {
            self.write(b"\x1b[200~");
            self.write(text.as_bytes());
            self.write(b"\x1b[201~");
        } else {
            self.write(text.as_bytes());
        }
    }

    pub fn send_key(&mut self, key: KeyEvent) {
        let app_cursor = self.parser.lock().unwrap().screen().application_cursor();
        if let Some(bytes) = encode_key(key, app_cursor) {
            self.write(&bytes);
        }
    }

    /// True when the program inside asked for mouse reporting.
    #[allow(dead_code)]
    pub fn wants_mouse(&self) -> bool {
        self.parser.lock().unwrap().screen().mouse_protocol_mode() != MouseProtocolMode::None
    }

    /// Forward a mouse event to the program, in the mode and encoding it asked
    /// for. `col`/`row` are 0-based and relative to the pane's inner area.
    /// Returns true when bytes were written.
    pub fn send_mouse(
        &mut self,
        kind: MouseEventKind,
        modifiers: KeyModifiers,
        col: u16,
        row: u16,
    ) -> bool {
        let (mode, encoding) = {
            let p = self.parser.lock().unwrap();
            let s = p.screen();
            (s.mouse_protocol_mode(), s.mouse_protocol_encoding())
        };
        match encode_mouse(mode, encoding, kind, modifiers, col, row) {
            Some(bytes) => {
                self.write(&bytes);
                true
            }
            None => false,
        }
    }

    /// Move the view `delta` rows: positive goes further back into history.
    /// vt100 clamps at the available scrollback.
    pub fn scroll(&mut self, delta: isize) {
        let mut p = self.parser.lock().unwrap();
        let cur = p.screen().scrollback();
        p.screen_mut()
            .set_scrollback(cur.saturating_add_signed(delta));
    }

    pub fn scroll_to_bottom(&mut self) {
        self.parser.lock().unwrap().screen_mut().set_scrollback(0);
    }

    pub fn scrolled_back(&self) -> usize {
        self.parser.lock().unwrap().screen().scrollback()
    }

    /// Draw the terminal screen into `area`. Returns the cursor position if visible.
    pub fn render(&self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        let p = self.parser.lock().unwrap();
        let screen = p.screen();
        for row in 0..area.height {
            for col in 0..area.width {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let Some(out) = buf.cell_mut((area.x + col, area.y + row)) else {
                    continue;
                };
                let sym = cell.contents();
                out.set_symbol(if sym.is_empty() { " " } else { sym });
                let mut style = Style::default()
                    .fg(color(cell.fgcolor()))
                    .bg(color(cell.bgcolor()));
                let mut m = Modifier::empty();
                if cell.bold() {
                    m |= Modifier::BOLD;
                }
                if cell.dim() {
                    m |= Modifier::DIM;
                }
                if cell.italic() {
                    m |= Modifier::ITALIC;
                }
                if cell.underline() {
                    m |= Modifier::UNDERLINED;
                }
                if cell.inverse() {
                    m |= Modifier::REVERSED;
                }
                style = style.add_modifier(m);
                out.set_style(style);
            }
        }
        if screen.hide_cursor() || screen.scrollback() > 0 {
            return None;
        }
        let (r, c) = screen.cursor_position();
        (r < area.height && c < area.width).then_some((area.x + c, area.y + r))
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.kill();
    }
}

enum Master {
    Portable(Box<dyn MasterPty + Send>),
    /// A PTY master inherited from the previous kg process.
    #[cfg(unix)]
    Raw(std::os::fd::OwnedFd),
}

enum Proc {
    Portable(Box<dyn Child + Send + Sync>),
    /// A child inherited across exec (still our child, so waitpid works).
    #[cfg(unix)]
    Pid(i32),
}

/// What a new kg process needs to take over a running session.
#[cfg(unix)]
pub struct Handover {
    pub session_id: String,
    pub cwd: PathBuf,
    pub fd: i32,
    pub pid: i32,
    pub rows: u16,
    pub cols: u16,
}

fn set_winsize(master: &Master, rows: u16, cols: u16) {
    match master {
        Master::Portable(m) => {
            let _ = m.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        #[cfg(unix)]
        Master::Raw(fd) => {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            unsafe {
                libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(fd), libc::TIOCSWINSZ, &ws);
            }
        }
    }
}

fn start_reader(
    mut reader: Box<dyn Read + Send>,
    parser: Arc<Mutex<vt100::Parser<Bell>>>,
    signals: Arc<Signals>,
    capture: Capture,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // Capture lock first (same order as start_capture), so a screen
                    // dump and the stream after it never overlap or miss bytes.
                    let mut cap = capture.lock().unwrap();
                    parser.lock().unwrap().process(&buf[..n]);
                    if let Some(log) = cap.as_mut()
                        && log.write_raw(&buf[..n]).is_err()
                    {
                        *cap = None; // disk full or log removed: stop quietly
                    }
                    drop(cap);
                    signals.dirty.store(true, Ordering::Relaxed);
                }
            }
        }
        signals.eof.store(true, Ordering::Relaxed);
    });
}

/// The signal number behind a name from `strsignal` (how portable-pty reports it).
#[cfg(unix)]
fn signal_number(name: &str) -> Option<i32> {
    if let Some(n) = name.strip_prefix("Signal ").and_then(|n| n.parse().ok()) {
        return Some(n);
    }
    (1..65).find(|&n| {
        // SAFETY: strsignal returns a pointer to a static or thread-local string.
        let p = unsafe { libc::strsignal(n) };
        !p.is_null() && unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy() == name
    })
}

#[cfg(not(unix))]
fn signal_number(_name: &str) -> Option<i32> {
    None
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Translate a key press into the bytes a terminal would send.
pub fn encode_key(key: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let csi = |s: &str| format!("\x1b[{s}").into_bytes();
    let arrow = |c: char| {
        if app_cursor && key.modifiers.is_empty() {
            format!("\x1bO{c}").into_bytes()
        } else if key.modifiers.is_empty() {
            format!("\x1b[{c}").into_bytes()
        } else {
            let m = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8;
            format!("\x1b[1;{m}{c}").into_bytes()
        }
    };
    let mut bytes = match key.code {
        KeyCode::Char(c) if ctrl => {
            let b = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 - b'a' + 1,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 27,
                '\\' | '4' => 28,
                ']' | '5' => 29,
                '^' | '6' => 30,
                '_' | '7' | '/' => 31,
                _ => return None,
            };
            vec![b]
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        // Shift/Alt+Enter: Claude Code treats ESC CR as "newline in prompt".
        KeyCode::Enter if shift || alt => return Some(b"\x1b\r".to_vec()),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace if ctrl => vec![0x17],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => csi("Z"),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => arrow('A'),
        KeyCode::Down => arrow('B'),
        KeyCode::Right => arrow('C'),
        KeyCode::Left => arrow('D'),
        KeyCode::Home => arrow('H'),
        KeyCode::End => arrow('F'),
        KeyCode::PageUp => csi("5~"),
        KeyCode::PageDown => csi("6~"),
        KeyCode::Delete => csi("3~"),
        KeyCode::Insert => csi("2~"),
        KeyCode::F(n) => match n {
            1 => b"\x1bOP".to_vec(),
            2 => b"\x1bOQ".to_vec(),
            3 => b"\x1bOR".to_vec(),
            4 => b"\x1bOS".to_vec(),
            5 => csi("15~"),
            6 => csi("17~"),
            7 => csi("18~"),
            8 => csi("19~"),
            9 => csi("20~"),
            10 => csi("21~"),
            11 => csi("23~"),
            12 => csi("24~"),
            _ => return None,
        },
        _ => return None,
    };
    if alt && matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace) {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

/// Translate a mouse event into the bytes the program asked for, or None when
/// its mouse mode does not report this kind of event. `col`/`row` are 0-based.
pub fn encode_mouse(
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
    kind: MouseEventKind,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
) -> Option<Vec<u8>> {
    use MouseProtocolMode as M;
    let btn = |b: MouseButton| match b {
        MouseButton::Left => 0u32,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    // (button code, is release)
    let (mut code, release) = match kind {
        MouseEventKind::Down(b) => (btn(b), false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
        MouseEventKind::Up(b) => match mode {
            M::None | M::Press => return None,
            _ => (btn(b), true),
        },
        MouseEventKind::Drag(b) => match mode {
            M::ButtonMotion | M::AnyMotion => (btn(b) + 32, false),
            _ => return None,
        },
        MouseEventKind::Moved => match mode {
            M::AnyMotion => (3 + 32, false),
            _ => return None,
        },
    };
    if mode == M::None {
        return None;
    }
    // X10 mode reports no modifiers.
    if mode != M::Press {
        if modifiers.contains(KeyModifiers::SHIFT) {
            code += 4;
        }
        if modifiers.contains(KeyModifiers::ALT) {
            code += 8;
        }
        if modifiers.contains(KeyModifiers::CONTROL) {
            code += 16;
        }
    }
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);
    match encoding {
        MouseProtocolEncoding::Sgr => {
            let end = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes())
        }
        MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => {
            if release {
                // Legacy encodings cannot say which button was released.
                code = (code & !0b11) | 3;
            }
            let mut out = b"\x1b[M".to_vec();
            if encoding == MouseProtocolEncoding::Default {
                out.extend([code, x.min(223), y.min(223)].map(|v| (32 + v) as u8));
            } else {
                for v in [code, x.min(2015), y.min(2015)] {
                    let c = char::from_u32(32 + v).unwrap_or(' ');
                    let mut b = [0; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                }
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(code: KeyCode, mods: KeyModifiers) -> Option<Vec<u8>> {
        encode_key(KeyEvent::new(code, mods), false)
    }

    fn enc_app(code: KeyCode, mods: KeyModifiers) -> Option<Vec<u8>> {
        encode_key(KeyEvent::new(code, mods), true)
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

    #[test]
    fn plain_chars() {
        assert_eq!(enc(KeyCode::Char('a'), NONE).unwrap(), b"a");
        assert_eq!(enc(KeyCode::Char('A'), SHIFT).unwrap(), b"A");
        assert_eq!(enc(KeyCode::Char(' '), NONE).unwrap(), b" ");
        assert_eq!(enc(KeyCode::Char('ä'), NONE).unwrap(), "ä".as_bytes());
        assert_eq!(enc(KeyCode::Char('🚀'), NONE).unwrap(), "🚀".as_bytes());
    }

    #[test]
    fn ctrl_letters() {
        for (i, c) in ('a'..='z').enumerate() {
            assert_eq!(
                enc(KeyCode::Char(c), CTRL).unwrap(),
                vec![i as u8 + 1],
                "ctrl+{c}"
            );
            let upper = c.to_ascii_uppercase();
            assert_eq!(
                enc(KeyCode::Char(upper), CTRL | SHIFT).unwrap(),
                vec![i as u8 + 1],
                "ctrl+shift+{c}"
            );
        }
        assert_eq!(enc(KeyCode::Char('c'), CTRL).unwrap(), vec![0x03]);
    }

    #[test]
    fn ctrl_symbols() {
        assert_eq!(enc(KeyCode::Char('['), CTRL).unwrap(), vec![0x1b]);
        assert_eq!(enc(KeyCode::Char(' '), CTRL).unwrap(), vec![0x00]);
        assert_eq!(enc(KeyCode::Char('@'), CTRL).unwrap(), vec![0x00]);
        assert_eq!(enc(KeyCode::Char('\\'), CTRL).unwrap(), vec![0x1c]);
        assert_eq!(enc(KeyCode::Char(']'), CTRL).unwrap(), vec![0x1d]);
        assert_eq!(enc(KeyCode::Char('^'), CTRL).unwrap(), vec![0x1e]);
        assert_eq!(enc(KeyCode::Char('_'), CTRL).unwrap(), vec![0x1f]);
        assert_eq!(enc(KeyCode::Char('/'), CTRL).unwrap(), vec![0x1f]);
        assert_eq!(enc(KeyCode::Char('1'), CTRL), None);
        assert_eq!(enc(KeyCode::Char('ä'), CTRL), None);
    }

    #[test]
    fn enter_and_editing_keys() {
        assert_eq!(enc(KeyCode::Enter, NONE).unwrap(), b"\r");
        assert_eq!(enc(KeyCode::Enter, SHIFT).unwrap(), b"\x1b\r");
        assert_eq!(enc(KeyCode::Enter, ALT).unwrap(), b"\x1b\r");
        assert_eq!(enc(KeyCode::Backspace, NONE).unwrap(), vec![0x7f]);
        assert_eq!(enc(KeyCode::Backspace, CTRL).unwrap(), vec![0x17]);
        assert_eq!(enc(KeyCode::Backspace, ALT).unwrap(), vec![0x1b, 0x7f]);
        assert_eq!(enc(KeyCode::Tab, NONE).unwrap(), b"\t");
        assert_eq!(enc(KeyCode::BackTab, SHIFT).unwrap(), b"\x1b[Z");
        assert_eq!(enc(KeyCode::Esc, NONE).unwrap(), vec![0x1b]);
        assert_eq!(enc(KeyCode::Delete, NONE).unwrap(), b"\x1b[3~");
        assert_eq!(enc(KeyCode::Insert, NONE).unwrap(), b"\x1b[2~");
        assert_eq!(enc(KeyCode::PageUp, NONE).unwrap(), b"\x1b[5~");
        assert_eq!(enc(KeyCode::PageDown, NONE).unwrap(), b"\x1b[6~");
    }

    #[test]
    fn alt_prefixes_esc() {
        assert_eq!(enc(KeyCode::Char('x'), ALT).unwrap(), b"\x1bx");
        assert_eq!(enc(KeyCode::Char('B'), ALT | SHIFT).unwrap(), b"\x1bB");
        assert_eq!(
            enc(KeyCode::Char('c'), ALT | CTRL).unwrap(),
            vec![0x1b, 0x03]
        );
        // Alt on non-char keys does not prefix (it uses the modifier form instead).
        assert_eq!(enc(KeyCode::Up, ALT).unwrap(), b"\x1b[1;3A");
    }

    #[test]
    fn arrows_normal_vs_application_cursor() {
        assert_eq!(enc(KeyCode::Up, NONE).unwrap(), b"\x1b[A");
        assert_eq!(enc(KeyCode::Down, NONE).unwrap(), b"\x1b[B");
        assert_eq!(enc(KeyCode::Right, NONE).unwrap(), b"\x1b[C");
        assert_eq!(enc(KeyCode::Left, NONE).unwrap(), b"\x1b[D");
        assert_eq!(enc(KeyCode::Home, NONE).unwrap(), b"\x1b[H");
        assert_eq!(enc(KeyCode::End, NONE).unwrap(), b"\x1b[F");

        assert_eq!(enc_app(KeyCode::Up, NONE).unwrap(), b"\x1bOA");
        assert_eq!(enc_app(KeyCode::Down, NONE).unwrap(), b"\x1bOB");
        assert_eq!(enc_app(KeyCode::Right, NONE).unwrap(), b"\x1bOC");
        assert_eq!(enc_app(KeyCode::Left, NONE).unwrap(), b"\x1bOD");
        assert_eq!(enc_app(KeyCode::Home, NONE).unwrap(), b"\x1bOH");
        assert_eq!(enc_app(KeyCode::End, NONE).unwrap(), b"\x1bOF");
        // Application mode does not affect non-cursor keys.
        assert_eq!(enc_app(KeyCode::PageUp, NONE).unwrap(), b"\x1b[5~");
    }

    #[test]
    fn modified_arrows() {
        assert_eq!(enc(KeyCode::Up, CTRL).unwrap(), b"\x1b[1;5A");
        assert_eq!(enc(KeyCode::Left, CTRL).unwrap(), b"\x1b[1;5D");
        assert_eq!(enc(KeyCode::Right, SHIFT).unwrap(), b"\x1b[1;2C");
        assert_eq!(enc(KeyCode::Down, CTRL | SHIFT).unwrap(), b"\x1b[1;6B");
        assert_eq!(enc(KeyCode::Up, CTRL | ALT | SHIFT).unwrap(), b"\x1b[1;8A");
        assert_eq!(enc(KeyCode::End, CTRL).unwrap(), b"\x1b[1;5F");
        // Modified arrows use CSI form even in application-cursor mode.
        assert_eq!(enc_app(KeyCode::Up, CTRL).unwrap(), b"\x1b[1;5A");
    }

    #[test]
    fn function_keys() {
        assert_eq!(enc(KeyCode::F(1), NONE).unwrap(), b"\x1bOP");
        assert_eq!(enc(KeyCode::F(2), NONE).unwrap(), b"\x1bOQ");
        assert_eq!(enc(KeyCode::F(4), NONE).unwrap(), b"\x1bOS");
        assert_eq!(enc(KeyCode::F(5), NONE).unwrap(), b"\x1b[15~");
        assert_eq!(enc(KeyCode::F(6), NONE).unwrap(), b"\x1b[17~");
        assert_eq!(enc(KeyCode::F(11), NONE).unwrap(), b"\x1b[23~");
        assert_eq!(enc(KeyCode::F(12), NONE).unwrap(), b"\x1b[24~");
        assert_eq!(enc(KeyCode::F(13), NONE), None);
        assert_eq!(enc(KeyCode::F(0), NONE), None);
    }

    #[test]
    fn unsupported_keys() {
        assert_eq!(enc(KeyCode::Null, NONE), None);
        assert_eq!(enc(KeyCode::CapsLock, NONE), None);
    }

    use MouseButton::{Left, Middle, Right};
    use MouseEventKind as K;
    use MouseProtocolEncoding as E;
    use MouseProtocolMode as M;

    fn sgr(mode: M, kind: K, mods: KeyModifiers, col: u16, row: u16) -> Option<String> {
        encode_mouse(mode, E::Sgr, kind, mods, col, row).map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn mouse_none_mode_sends_nothing() {
        for kind in [
            K::Down(Left),
            K::Up(Left),
            K::ScrollUp,
            K::Drag(Left),
            K::Moved,
        ] {
            assert_eq!(encode_mouse(M::None, E::Sgr, kind, NONE, 0, 0), None);
            assert_eq!(encode_mouse(M::None, E::Default, kind, NONE, 0, 0), None);
        }
    }

    #[test]
    fn mouse_sgr_press_release() {
        let m = M::PressRelease;
        assert_eq!(sgr(m, K::Down(Left), NONE, 0, 0).unwrap(), "\x1b[<0;1;1M");
        assert_eq!(
            sgr(m, K::Down(Middle), NONE, 4, 9).unwrap(),
            "\x1b[<1;5;10M"
        );
        assert_eq!(
            sgr(m, K::Down(Right), NONE, 79, 23).unwrap(),
            "\x1b[<2;80;24M"
        );
        assert_eq!(sgr(m, K::Up(Left), NONE, 0, 0).unwrap(), "\x1b[<0;1;1m");
        assert_eq!(sgr(m, K::Up(Right), NONE, 2, 3).unwrap(), "\x1b[<2;3;4m");
        // SGR has no coordinate limit.
        assert_eq!(
            sgr(m, K::Down(Left), NONE, 499, 299).unwrap(),
            "\x1b[<0;500;300M"
        );
    }

    #[test]
    fn mouse_sgr_wheel() {
        let m = M::PressRelease;
        assert_eq!(sgr(m, K::ScrollUp, NONE, 0, 0).unwrap(), "\x1b[<64;1;1M");
        assert_eq!(sgr(m, K::ScrollDown, NONE, 0, 0).unwrap(), "\x1b[<65;1;1M");
        assert_eq!(sgr(m, K::ScrollLeft, NONE, 0, 0).unwrap(), "\x1b[<66;1;1M");
        assert_eq!(sgr(m, K::ScrollRight, NONE, 0, 0).unwrap(), "\x1b[<67;1;1M");
        // Wheel is reported even in X10 press mode.
        assert_eq!(
            sgr(M::Press, K::ScrollDown, NONE, 1, 1).unwrap(),
            "\x1b[<65;2;2M"
        );
    }

    #[test]
    fn mouse_sgr_modifiers() {
        let m = M::PressRelease;
        assert_eq!(sgr(m, K::Down(Left), SHIFT, 0, 0).unwrap(), "\x1b[<4;1;1M");
        assert_eq!(sgr(m, K::Down(Left), ALT, 0, 0).unwrap(), "\x1b[<8;1;1M");
        assert_eq!(sgr(m, K::Down(Left), CTRL, 0, 0).unwrap(), "\x1b[<16;1;1M");
        assert_eq!(
            sgr(m, K::Down(Right), CTRL | SHIFT, 0, 0).unwrap(),
            "\x1b[<22;1;1M"
        );
        assert_eq!(sgr(m, K::ScrollUp, CTRL, 0, 0).unwrap(), "\x1b[<80;1;1M");
        assert_eq!(sgr(m, K::Up(Left), ALT, 0, 0).unwrap(), "\x1b[<8;1;1m");
    }

    #[test]
    fn mouse_sgr_drag_and_motion() {
        assert_eq!(
            sgr(M::ButtonMotion, K::Drag(Left), NONE, 5, 6).unwrap(),
            "\x1b[<32;6;7M"
        );
        assert_eq!(
            sgr(M::AnyMotion, K::Drag(Right), CTRL, 0, 0).unwrap(),
            "\x1b[<50;1;1M"
        );
        assert_eq!(
            sgr(M::AnyMotion, K::Moved, NONE, 2, 2).unwrap(),
            "\x1b[<35;3;3M"
        );
        assert_eq!(
            sgr(M::AnyMotion, K::Moved, SHIFT, 0, 0).unwrap(),
            "\x1b[<39;1;1M"
        );
    }

    #[test]
    fn mouse_mode_filtering() {
        // Moved only in AnyMotion.
        for m in [M::Press, M::PressRelease, M::ButtonMotion] {
            assert_eq!(sgr(m, K::Moved, NONE, 0, 0), None, "{m:?}");
        }
        // Drag only in ButtonMotion / AnyMotion.
        for m in [M::Press, M::PressRelease] {
            assert_eq!(sgr(m, K::Drag(Left), NONE, 0, 0), None, "{m:?}");
        }
        // X10 press mode: no releases, no modifiers.
        assert_eq!(sgr(M::Press, K::Up(Left), NONE, 0, 0), None);
        assert_eq!(
            sgr(M::Press, K::Down(Left), CTRL, 0, 0).unwrap(),
            "\x1b[<0;1;1M"
        );
        // Every mode above None reports presses and wheel.
        for m in [M::Press, M::PressRelease, M::ButtonMotion, M::AnyMotion] {
            assert!(sgr(m, K::Down(Left), NONE, 0, 0).is_some(), "{m:?}");
            assert!(sgr(m, K::ScrollUp, NONE, 0, 0).is_some(), "{m:?}");
        }
        // Releases from PressRelease upward.
        for m in [M::PressRelease, M::ButtonMotion, M::AnyMotion] {
            assert!(sgr(m, K::Up(Left), NONE, 0, 0).is_some(), "{m:?}");
        }
    }

    #[test]
    fn mouse_legacy_default_encoding() {
        let enc =
            |kind, mods, c, r| encode_mouse(M::AnyMotion, E::Default, kind, mods, c, r).unwrap();
        assert_eq!(enc(K::Down(Left), NONE, 0, 0), b"\x1b[M\x20\x21\x21");
        assert_eq!(
            enc(K::Down(Right), NONE, 9, 4),
            vec![0x1b, b'[', b'M', 34, 42, 37]
        );
        // Release is button 3, keeping modifiers.
        assert_eq!(enc(K::Up(Right), NONE, 0, 0), b"\x1b[M\x23\x21\x21");
        assert_eq!(
            enc(K::Up(Left), CTRL, 0, 0),
            vec![0x1b, b'[', b'M', 32 + 19, 33, 33]
        );
        assert_eq!(
            enc(K::ScrollUp, NONE, 0, 0),
            vec![0x1b, b'[', b'M', 32 + 64, 33, 33]
        );
        assert_eq!(
            enc(K::ScrollDown, NONE, 0, 0),
            vec![0x1b, b'[', b'M', 32 + 65, 33, 33]
        );
        assert_eq!(
            enc(K::Drag(Left), NONE, 0, 0),
            vec![0x1b, b'[', b'M', 32 + 32, 33, 33]
        );
        assert_eq!(
            enc(K::Moved, NONE, 0, 0),
            vec![0x1b, b'[', b'M', 32 + 35, 33, 33]
        );
        // Coordinates clamp at 223 so each byte stays <= 255.
        assert_eq!(
            enc(K::Down(Left), NONE, 222, 0),
            vec![0x1b, b'[', b'M', 32, 255, 33]
        );
        assert_eq!(
            enc(K::Down(Left), NONE, 1000, 500),
            vec![0x1b, b'[', b'M', 32, 255, 255]
        );
    }

    #[test]
    fn mouse_legacy_utf8_encoding() {
        let enc = |kind, c, r| encode_mouse(M::PressRelease, E::Utf8, kind, NONE, c, r).unwrap();
        // Small values are identical to the default encoding.
        assert_eq!(enc(K::Down(Left), 0, 0), b"\x1b[M\x20\x21\x21");
        // Large coordinates become multi-byte UTF-8 characters.
        let mut want = b"\x1b[M ".to_vec();
        want.extend("\u{14d}".as_bytes()); // 32 + 300 + 1 = 333
        want.extend("\u{a1}".as_bytes()); // 32 + 128 + 1 = 161
        assert_eq!(enc(K::Down(Left), 300, 128), want);
        let mut want = b"\x1b[M#".to_vec();
        want.extend("\u{7ff}".as_bytes()); // clamped: 32 + 2015
        want.extend("!".as_bytes());
        assert_eq!(enc(K::Up(Left), 5000, 0), want);
    }

    #[test]
    fn vt100_clamps_scrollback() {
        let mut p = vt100::Parser::new(nz(3), nz(10), 100);
        for i in 0..10 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        p.screen_mut().set_scrollback(1000);
        let max = p.screen().scrollback();
        assert!(
            max > 0 && max < 100,
            "clamped to available history, got {max}"
        );
        p.screen_mut().set_scrollback(0);
        assert_eq!(p.screen().scrollback(), 0);
    }
}
