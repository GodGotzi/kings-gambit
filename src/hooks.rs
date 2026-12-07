//! Claude Code hook integration (owned by the hooks agent; interface fixed).
//!
//! `kg hook` is registered in ~/.claude/settings.json for Claude Code events.
//! It appends one JSON line per event to `events_path()`; the TUI tails that
//! file for exact, instant session states.
//!
//! Log line format (one compact JSON object per line, null fields omitted):
//! `{"ts_ms":..,"event":..,"session_id":..,"cwd":..,"transcript_path":..,
//!   "message":..,"notification_type":..,"agent_id":..,"agent_type":..,
//!   "tool_name":..}` plus informational extras (`source`, `reason`, `error`).

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One Claude Code hook event, as recorded by `kg hook`.
// Not every field is consumed by the TUI yet (transcript_path, agent_type).
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct HookEvent {
    pub ts: SystemTime,
    /// hook_event_name, e.g. "Notification", "Stop", "SubagentStop".
    pub event: String,
    pub session_id: String,
    pub cwd: Option<String>,
    pub transcript_path: Option<String>,
    /// Notification text, e.g. "Claude needs your permission to use Bash".
    /// For events without a native `message`, kg fills in a detail:
    /// PermissionRequest -> "Claude needs your permission to use <tool>",
    /// SessionStart -> source ("startup", "resume", "clear", "compact", ...),
    /// SessionEnd -> reason, StopFailure -> the API error text.
    pub message: Option<String>,
    pub notification_type: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub tool_name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookState {
    Working,
    NeedsInput,
    Idle,
    Ended,
}

/// Events kg registers, with the matcher to use (`Some` only for tool events,
/// where the docs show a matcher on the tool name; elsewhere omitting the
/// matcher means "all").
const EVENTS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("SessionEnd", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some("*")),
    ("PostToolUse", Some("*")),
    ("PermissionRequest", Some("*")),
    ("Notification", None),
    ("Stop", None),
    ("StopFailure", None),
    ("SubagentStart", None),
    ("SubagentStop", None),
];
const HOOK_TIMEOUT_SECS: u64 = 5;

const STDIN_CAP: u64 = 1 << 20;
const ROTATE_AT: u64 = 4 << 20;
const ROTATE_KEEP: u64 = 1 << 20;

// ---------------------------------------------------------------- paths

/// $XDG_STATE_HOME/kg, else ~/.local/state/kg. Created on demand by writers.
pub fn state_dir() -> PathBuf {
    state_dir_from(std::env::var_os("XDG_STATE_HOME"), dirs::home_dir())
}

fn state_dir_from(xdg: Option<OsString>, home: Option<PathBuf>) -> PathBuf {
    match xdg.filter(|x| !x.is_empty() && Path::new(x).is_absolute()) {
        Some(x) => PathBuf::from(x).join("kg"),
        None => home
            .unwrap_or_else(std::env::temp_dir)
            .join(".local/state/kg"),
    }
}

pub fn events_path() -> PathBuf {
    state_dir().join("events.jsonl")
}

pub fn claude_settings_path() -> PathBuf {
    settings_path_from(std::env::var_os("CLAUDE_CONFIG_DIR"), dirs::home_dir())
}

fn settings_path_from(cfg: Option<OsString>, home: Option<PathBuf>) -> PathBuf {
    match cfg.filter(|c| !c.is_empty()) {
        Some(c) => PathBuf::from(c).join("settings.json"),
        None => home.unwrap_or_default().join(".claude/settings.json"),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- kg hook

/// `kg hook`: read the hook JSON from stdin, append it to the event log, then
/// call `crate::notify::on_event` and update forks (`crate::forks`). Must be
/// fast and never fail. Prints nothing, except one JSON object
/// (`hookSpecificOutput.additionalContext`) when a parent session should be
/// told about its forks, or on SessionStart when kg's sudo askpass is
/// installed (`crate::sudo::add_note`).
pub fn run_hook() -> Result<()> {
    let input = read_stdin_capped();
    let Some(ev) = record(&events_path(), &input, now_ms()) else {
        return Ok(());
    };
    // notify/forks must never take the hook down or write to stderr.
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| crate::notify::on_event(&ev));
    let out = std::panic::catch_unwind(|| {
        let last = if ev.event == "Stop" {
            input_str(&input, "last_assistant_message")
        } else {
            None
        };
        let forks = crate::forks::on_hook_event(&ev, last.as_deref());
        // Tell new (and compacted) sessions how to run sudo / interactive commands.
        let note = if ev.event == "SessionStart" {
            crate::sudo::session_note()
        } else {
            None
        };
        crate::sudo::add_note(&ev.event, forks, note)
    });
    std::panic::set_hook(prev);
    if let Ok(Some(json)) = out {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(json.as_bytes());
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
    }
    Ok(())
}

/// A top-level string field of the raw hook input (salvaged if the JSON was
/// cut at the stdin cap).
fn input_str(input: &[u8], key: &str) -> Option<String> {
    let found = match serde_json::from_slice::<Value>(input) {
        Ok(v) => v.get(key).and_then(Value::as_str).map(str::to_owned),
        Err(_) => salvage_key(&String::from_utf8_lossy(input), key),
    };
    found.filter(|s| !s.is_empty())
}

fn salvage_key(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let i = text.find(&pat)?;
    let rest = text[i + pat.len()..].trim_start().strip_prefix(':')?;
    let mut it = serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<String>();
    it.next()?.ok()
}

/// Read stdin, keeping at most STDIN_CAP bytes but draining the rest so the
/// writer never sees a broken pipe.
fn read_stdin_capped() -> Vec<u8> {
    let mut buf = Vec::new();
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let _ = (&mut lock).take(STDIN_CAP).read_to_end(&mut buf);
    let _ = std::io::copy(&mut lock, &mut std::io::sink());
    buf
}

/// Turn raw hook input into a log line, append it (rotating if needed) and
/// return the event. None if the input carries no event name.
fn record(path: &Path, input: &[u8], ts_ms: u64) -> Option<HookEvent> {
    let line = log_line(input, ts_ms)?;
    let ev = parse_line(&line)?;
    let _ = append_line(path, &line);
    let _ = rotate_if_needed(path, ROTATE_AT, ROTATE_KEEP);
    Some(ev)
}

/// Build the compact log line (without trailing newline) from hook input.
fn log_line(input: &[u8], ts_ms: u64) -> Option<String> {
    let v: Value = match serde_json::from_slice(input) {
        Ok(v) => v,
        // Truncated (huge tool_response) or otherwise broken: salvage the
        // top-level string fields, which Claude Code emits before the bulky ones.
        Err(_) => salvage(input),
    };
    let s = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let event = s("hook_event_name")?;
    let mut message = s("message");
    if message.is_none() {
        message = match event.as_str() {
            "PermissionRequest" => Some(match s("tool_name") {
                Some(t) => format!("Claude needs your permission to use {t}"),
                None => "Claude needs your permission".to_owned(),
            }),
            "SessionStart" => s("source"),
            "SessionEnd" => s("reason"),
            "StopFailure" => s("last_assistant_message").or_else(|| s("error")),
            _ => None,
        };
    }
    let mut m = Map::new();
    m.insert("ts_ms".into(), json!(ts_ms));
    m.insert("event".into(), json!(event));
    m.insert(
        "session_id".into(),
        json!(s("session_id").unwrap_or_default()),
    );
    let mut put = |k: &str, val: Option<String>| {
        if let Some(val) = val {
            m.insert(k.into(), Value::String(val));
        }
    };
    put("message", message.map(|m| truncate(m, 2000)));
    for k in [
        "cwd",
        "transcript_path",
        "notification_type",
        "agent_id",
        "agent_type",
        "tool_name",
        "source",
        "reason",
        "error",
    ] {
        put(k, s(k));
    }
    serde_json::to_string(&Value::Object(m)).ok()
}

fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

/// Best-effort extraction of known top-level string fields from broken JSON.
fn salvage(input: &[u8]) -> Value {
    let text = String::from_utf8_lossy(&input[..input.len().min(256 << 10)]);
    let mut m = Map::new();
    for k in [
        "hook_event_name",
        "session_id",
        "cwd",
        "transcript_path",
        "message",
        "notification_type",
        "agent_id",
        "agent_type",
        "tool_name",
        "source",
        "reason",
        "error",
    ] {
        if let Some(val) = salvage_key(&text, k) {
            m.insert(k.into(), Value::String(val));
        }
    }
    Value::Object(m)
}

/// Append one line with a single write (O_APPEND makes it atomic for small lines).
///
/// Rotation safety (unix): the appender holds a shared `flock` on the log
/// while writing, and the rotator holds an exclusive one while it copies the
/// tail and renames. An appender that opened the old file before a rotation
/// notices (inode changed) once it gets its lock and reopens, so no line is
/// written into the replaced file. The shared lock is uncontended except
/// during a rotation, so it costs one syscall.
fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        ensure_private_dir(dir)?;
    }
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + APPEND_LOCK_WAIT;
        loop {
            let mut f = open_private(OpenOptions::new().create(true).append(true), path)?;
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            // On timeout (rotation stuck, locks unsupported) write anyway.
            if lock_bounded(&f, false, left) && !same_file(&f, path) {
                continue; // rotated while we waited; reopen the new file
            }
            return f.write_all(&buf); // lock released when `f` drops
        }
    }
    #[cfg(not(unix))]
    open_private(OpenOptions::new().create(true).append(true), path)?.write_all(&buf)
}

#[cfg(unix)]
const APPEND_LOCK_WAIT: Duration = Duration::from_secs(1);
#[cfg(unix)]
const ROTATE_LOCK_WAIT: Duration = Duration::from_millis(500);

/// If the log exceeds `max` bytes, keep only the last ~`keep` bytes of whole
/// lines (temp file + rename, so readers see either the old or the new file).
/// Only this path takes the exclusive lock; see `append_line`.
fn rotate_if_needed(path: &Path, max: u64, keep: u64) -> std::io::Result<bool> {
    if fs::metadata(path)?.len() <= max {
        return Ok(false);
    }
    let mut f = File::open(path)?;
    #[cfg(unix)]
    if !lock_bounded(&f, true, ROTATE_LOCK_WAIT) || !same_file(&f, path) {
        // Another process is rotating (or just did); leave it to them.
        return Ok(false);
    }
    let mut data = Vec::new();
    f.read_to_end(&mut data)?;
    if data.len() as u64 <= max {
        return Ok(false);
    }
    let start = data
        .len()
        .saturating_sub(usize::try_from(keep).unwrap_or(usize::MAX));
    let start = if start == 0 {
        0
    } else {
        match data[start - 1..].iter().position(|&b| b == b'\n') {
            Some(i) => start + i, // index of first byte after a newline
            None => data.len(),
        }
    };
    write_private(path, &data[start..])?;
    Ok(true) // exclusive lock on the old file released when `f` drops
}

// ---------------------------------------------------------------- private files

/// Create `dir` (and missing parents) and restrict it to the owner (0700 on
/// unix; an existing dir with looser permissions is tightened). Only `dir`
/// itself is changed, never its parents.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        match fs::metadata(dir) {
            Ok(m) if m.is_dir() => {
                if m.permissions().mode() & 0o777 != 0o700 {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
                Ok(())
            }
            _ => {
                if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent)?;
                }
                match fs::DirBuilder::new().mode(0o700).create(dir) {
                    Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
                    _ => Ok(()),
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Open with `opts`, creating the file as 0600 on unix and tightening the
/// permissions of an existing file that is more open than that.
pub fn open_private(opts: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        opts.mode(0o600);
        let f = opts.open(path)?;
        if let Ok(m) = f.metadata()
            && m.permissions().mode() & 0o777 != 0o600
        {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        Ok(f)
    }
    #[cfg(not(unix))]
    {
        opts.open(path)
    }
}

/// Atomically replace `path` with `data` (0600 temp file in the same dir +
/// rename; the dir is created 0700). Readers see the old or the new file.
pub fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    ensure_private_dir(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.tmp{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = open_private(
            OpenOptions::new().write(true).create(true).truncate(true),
            &tmp,
        )?;
        f.write_all(data)?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Take an advisory `flock` on `f` (exclusive or shared), retrying for up to
/// `wait`. False on timeout or if locking is unsupported.
#[cfg(unix)]
fn lock_bounded(f: &File, exclusive: bool, wait: Duration) -> bool {
    let start = std::time::Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        let r = if exclusive {
            f.try_lock()
        } else {
            f.try_lock_shared()
        };
        match r {
            Ok(()) => return true,
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(_)) => return false,
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// True if the open file `f` is still the file at `path` (not renamed over).
#[cfg(unix)]
fn same_file(f: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (f.metadata(), fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

// ---------------------------------------------------------------- reading

fn parse_line(line: &str) -> Option<HookEvent> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let event = s("event").filter(|e| !e.is_empty())?;
    let ts = v
        .get("ts_ms")
        .and_then(Value::as_u64)
        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms))
        .unwrap_or_else(SystemTime::now);
    Some(HookEvent {
        ts,
        event,
        session_id: s("session_id").unwrap_or_default(),
        cwd: s("cwd"),
        transcript_path: s("transcript_path"),
        message: s("message"),
        notification_type: s("notification_type"),
        agent_id: s("agent_id"),
        agent_type: s("agent_type"),
        tool_name: s("tool_name"),
    })
}

/// Incremental reader of the event log.
pub struct EventLog {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    ino: Option<u64>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self::with_path(events_path())
    }

    /// Reader for an explicit log file (tests, alternative locations).
    pub fn with_path(path: PathBuf) -> Self {
        EventLog {
            path,
            offset: 0,
            partial: Vec::new(),
            ino: None,
        }
    }

    /// Events appended since the last call (all existing ones on first call).
    /// If the file was rotated or truncated, reading restarts from the top.
    pub fn poll(&mut self) -> Vec<HookEvent> {
        let Ok(mut f) = File::open(&self.path) else {
            return Vec::new();
        };
        let Ok(meta) = f.metadata() else {
            return Vec::new();
        };
        let ino = file_id(&meta);
        if meta.len() < self.offset || (ino.is_some() && self.ino.is_some() && ino != self.ino) {
            self.offset = 0;
            self.partial.clear();
        }
        self.ino = ino;
        if meta.len() == self.offset {
            return Vec::new();
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let Ok(n) = f.read_to_end(&mut buf) else {
            return Vec::new();
        };
        self.offset += n as u64;
        self.partial.extend_from_slice(&buf);
        let Some(last_nl) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        let rest = self.partial.split_off(last_nl + 1);
        let complete = std::mem::replace(&mut self.partial, rest);
        complete
            .split(|&b| b == b'\n')
            .filter_map(|l| std::str::from_utf8(l).ok())
            .filter_map(parse_line)
            .collect()
    }
}

#[cfg(unix)]
fn file_id(meta: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.ino())
}
#[cfg(not(unix))]
fn file_id(_: &fs::Metadata) -> Option<u64> {
    None
}

// ---------------------------------------------------------------- state

/// What an event means for its session's state; None = no change.
fn transition(ev: &HookEvent) -> Option<HookState> {
    use HookState::*;
    match ev.event.as_str() {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure"
        | "SubagentStart" | "PreCompact" => Some(Working),
        "PermissionRequest" => Some(NeedsInput),
        "Notification" => match ev.notification_type.as_deref() {
            Some(
                "auth_success"
                | "auth_storage_failure"
                | "elicitation_complete"
                | "elicitation_response"
                | "agent_completed"
                | "plugin_notification",
            ) => None,
            Some("quota_auto_resume_fired") => Some(Working),
            Some("quota_auto_resume_disabled") => Some(Idle),
            // permission_prompt, idle_prompt, elicitation_*_dialog,
            // agent_needs_input, quota_auto_resume_stale, unknown/missing.
            _ => Some(NeedsInput),
        },
        "Stop" | "StopFailure" => Some(Idle),
        // A fresh or resumed session waits for input. "compact" fires mid-turn
        // after auto-compaction, so it does not imply idleness.
        "SessionStart" => match ev.message.as_deref() {
            Some("compact") => None,
            _ => Some(Idle),
        },
        "SessionEnd" => Some(Ended),
        // SubagentStop only concerns the subagent; the parent keeps its state.
        _ => None,
    }
}

/// Fold an event into per-session state: session_id -> (state, when, message).
/// Events older than the stored one for the same session are ignored.
pub fn apply(
    states: &mut HashMap<String, (HookState, SystemTime, Option<String>)>,
    ev: &HookEvent,
) {
    if ev.session_id.is_empty() {
        return;
    }
    let new = match transition(ev) {
        Some(s) => s,
        // "compact" with no prior state: the session exists and is busy.
        None if ev.event == "SessionStart" && !states.contains_key(&ev.session_id) => {
            HookState::Working
        }
        None => return,
    };
    if let Some((_, ts, _)) = states.get(&ev.session_id)
        && ev.ts < *ts
    {
        return;
    }
    let msg = match new {
        HookState::NeedsInput => ev.message.clone(),
        HookState::Idle if ev.event == "StopFailure" => ev.message.clone(),
        _ => None,
    };
    states.insert(ev.session_id.clone(), (new, ev.ts, msg));
}

// ---------------------------------------------------------------- install

fn hook_command(kg_bin: &Path) -> String {
    format!("{} hook", shell_quote(&kg_bin.to_string_lossy()))
}

pub(crate) fn shell_quote(s: &str) -> String {
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./+:,@%=".contains(c));
    if safe {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// True for a hook command that runs `<…/kg> hook` (also matches `bin_name`,
/// the file name of the binary being installed).
fn is_kg_command(cmd: &str, bin_name: &str) -> bool {
    let Some(prog) = cmd.trim().strip_suffix(" hook") else {
        return false;
    };
    let prog = prog.trim();
    let prog = if prog.len() >= 2 && prog.starts_with('\'') && prog.ends_with('\'') {
        prog[1..prog.len() - 1].replace(r"'\''", "'")
    } else if prog.len() >= 2 && prog.starts_with('"') && prog.ends_with('"') {
        prog[1..prog.len() - 1].to_owned()
    } else {
        prog.to_owned()
    };
    match Path::new(&prog).file_name().and_then(|n| n.to_str()) {
        Some(n) => n == "kg" || n == bin_name,
        None => false,
    }
}

fn is_kg_hook(h: &Value, bin_name: &str) -> bool {
    h.get("type")
        .and_then(Value::as_str)
        .is_none_or(|t| t == "command")
        && h.get("command")
            .and_then(Value::as_str)
            .is_some_and(|c| is_kg_command(c, bin_name))
}

pub(crate) fn load_settings(path: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(Some(json!({})));
    }
    let v: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON; not modifying it", path.display()))?;
    if !v.is_object() {
        bail!("{} is not a JSON object; not modifying it", path.display());
    }
    Ok(Some(v))
}

/// Resolve a symlinked settings file (dotfile managers) so we replace the
/// target, not the link.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => {
            fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
        }
        _ => path.to_owned(),
    }
}

pub(crate) fn write_settings(path: &Path, v: &Value) -> Result<()> {
    let path = real_path(path);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut text = serde_json::to_string_pretty(v)?;
    text.push('\n');
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.kg-tmp{}", std::process::id()));
    let res = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        if let Ok(meta) = fs::metadata(&path) {
            let _ = fs::set_permissions(&tmp, meta.permissions());
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

pub(crate) fn backup_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".kg-backup");
    PathBuf::from(s)
}

/// Remove kg's hooks from one event's group array, dropping groups that only
/// became empty through that. Returns true if anything was removed.
fn strip_kg(groups: &mut Vec<Value>, bin_name: &str) -> bool {
    let mut changed = false;
    groups.retain_mut(|g| {
        let Some(hooks) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !is_kg_hook(h, bin_name));
        if hooks.len() == before {
            return true;
        }
        changed = true;
        !hooks.is_empty()
    });
    changed
}

fn desired_group(matcher: Option<&str>, cmd: &str) -> Value {
    let hook = json!({"type": "command", "command": cmd, "timeout": HOOK_TIMEOUT_SECS});
    match matcher {
        Some(m) => json!({"matcher": m, "hooks": [hook]}),
        None => json!({"hooks": [hook]}),
    }
}

/// Add kg's hooks to a Claude settings.json (idempotent, keeps other hooks,
/// writes `settings.json.kg-backup` once before the first change). Returns
/// true if the file changed.
pub fn install(settings: &Path, kg_bin: &Path) -> Result<bool> {
    let existed = fs::symlink_metadata(settings).is_ok();
    let orig = load_settings(settings)?;
    let mut root = orig.clone().unwrap_or_else(|| json!({}));
    let cmd = hook_command(kg_bin);
    let bin_name = kg_bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("kg")
        .to_owned();

    let obj = root.as_object_mut().expect("checked object");
    let hooks = obj.entry("hooks").or_insert_with(|| json!({}));
    let Some(hooks) = hooks.as_object_mut() else {
        bail!(
            "\"hooks\" in {} is not an object; not modifying it",
            settings.display()
        );
    };
    // Drop kg entries from events kg no longer uses.
    let names: Vec<String> = hooks.keys().cloned().collect();
    for name in names {
        if EVENTS.iter().any(|(e, _)| *e == name) {
            continue;
        }
        if let Some(groups) = hooks.get_mut(&name).and_then(Value::as_array_mut)
            && strip_kg(groups, &bin_name)
            && groups.is_empty()
        {
            hooks.remove(&name);
        }
    }
    for (event, matcher) in EVENTS {
        let want = desired_group(*matcher, &cmd);
        let groups = hooks.entry(*event).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            bail!(
                "hooks.{event} in {} is not an array; not modifying it",
                settings.display()
            );
        };
        let kg_groups: Vec<&Value> = groups
            .iter()
            .filter(|g| {
                g.get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hs| hs.iter().any(|h| is_kg_hook(h, &bin_name)))
            })
            .collect();
        if kg_groups.len() == 1 && *kg_groups[0] == want {
            continue;
        }
        strip_kg(groups, &bin_name);
        groups.push(want);
    }

    if orig.as_ref() == Some(&root) {
        return Ok(false);
    }
    let backup = backup_path(settings);
    if existed && !backup.exists() {
        fs::copy(real_path(settings), &backup)
            .with_context(|| format!("writing backup {}", backup.display()))?;
    }
    write_settings(settings, &root)?;
    Ok(true)
}

/// Remove only kg's hooks. Returns true if the file changed.
pub fn uninstall(settings: &Path) -> Result<bool> {
    let Some(mut root) = load_settings(settings)? else {
        return Ok(false);
    };
    let obj = root.as_object_mut().expect("checked object");
    let Some(hooks) = obj.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let mut changed = false;
    let names: Vec<String> = hooks.keys().cloned().collect();
    for name in names {
        if let Some(groups) = hooks.get_mut(&name).and_then(Value::as_array_mut)
            && strip_kg(groups, "kg")
        {
            changed = true;
            if groups.is_empty() {
                hooks.remove(&name);
            }
        }
    }
    if !changed {
        return Ok(false);
    }
    if hooks.is_empty() {
        obj.remove("hooks");
    }
    write_settings(settings, &root)?;
    Ok(true)
}

pub fn is_installed(settings: &Path) -> bool {
    let Ok(Some(root)) = load_settings(settings) else {
        return false;
    };
    ["Notification", "Stop"].iter().all(|event| {
        root.get("hooks")
            .and_then(|h| h.get(*event))
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|g| {
                    g.get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|hs| hs.iter().any(|h| is_kg_hook(h, "kg")))
                })
            })
    })
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "kg-hooks-test-{}-{}-{}-{}",
            tag,
            std::process::id(),
            now_ms(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn read_json(p: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }

    fn kg_count(v: &Value) -> usize {
        let Some(h) = v.get("hooks").and_then(Value::as_object) else {
            return 0;
        };
        h.values()
            .flat_map(|gs| gs.as_array().unwrap())
            .flat_map(|g| g["hooks"].as_array().unwrap())
            .filter(|h| is_kg_hook(h, "kg"))
            .count()
    }

    const BIN: &str = "/opt/kg/bin/kg";

    #[test]
    fn paths() {
        assert_eq!(
            state_dir_from(Some("/x/state".into()), Some("/h".into())),
            PathBuf::from("/x/state/kg")
        );
        assert_eq!(
            state_dir_from(None, Some("/h".into())),
            PathBuf::from("/h/.local/state/kg")
        );
        assert_eq!(
            state_dir_from(Some("".into()), Some("/h".into())),
            PathBuf::from("/h/.local/state/kg")
        );
        assert_eq!(
            settings_path_from(Some("/c".into()), Some("/h".into())),
            PathBuf::from("/c/settings.json")
        );
        assert_eq!(
            settings_path_from(None, Some("/h".into())),
            PathBuf::from("/h/.claude/settings.json")
        );
    }

    #[test]
    fn install_into_missing_file() {
        let d = tmpdir("missing");
        let p = d.join("settings.json");
        assert!(!is_installed(&p));
        assert!(install(&p, Path::new(BIN)).unwrap());
        let v = read_json(&p);
        assert_eq!(kg_count(&v), EVENTS.len());
        assert_eq!(v["hooks"]["PreToolUse"][0]["matcher"], "*");
        assert!(v["hooks"]["Stop"][0].get("matcher").is_none());
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "/opt/kg/bin/kg hook"
        );
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["timeout"], 5);
        assert!(is_installed(&p));
        assert!(!backup_path(&p).exists(), "nothing to back up");
    }

    #[test]
    fn install_into_empty_object() {
        let d = tmpdir("empty");
        let p = d.join("settings.json");
        fs::write(&p, "{}").unwrap();
        assert!(install(&p, Path::new(BIN)).unwrap());
        assert_eq!(fs::read_to_string(backup_path(&p)).unwrap(), "{}");
        assert!(is_installed(&p));
    }

    fn user_settings() -> Value {
        json!({
            "model": "opus",
            "permissions": {"allow": ["Bash(ls:*)"]},
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "say done"}]}],
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "/usr/bin/guard.sh"}]}],
                "PreCompact": [{"hooks": [{"type": "command", "command": "echo hi"}]}]
            }
        })
    }

    #[test]
    fn install_preserves_user_hooks_and_is_idempotent() {
        let d = tmpdir("user");
        let p = d.join("settings.json");
        fs::write(&p, serde_json::to_string_pretty(&user_settings()).unwrap()).unwrap();
        assert!(install(&p, Path::new(BIN)).unwrap());
        let v = read_json(&p);
        assert_eq!(v["model"], "opus");
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls:*)");
        assert_eq!(v["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert_eq!(v["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(
            v["hooks"]["PreCompact"][0]["hooks"][0]["command"],
            "echo hi"
        );
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(kg_count(&v), EVENTS.len());
        assert_eq!(read_json(&backup_path(&p)), user_settings());

        let before = fs::read_to_string(&p).unwrap();
        assert!(
            !install(&p, Path::new(BIN)).unwrap(),
            "second install is a no-op"
        );
        assert_eq!(fs::read_to_string(&p).unwrap(), before);
        assert_eq!(kg_count(&read_json(&p)), EVENTS.len());
    }

    #[test]
    fn install_updates_path_and_dedupes() {
        let d = tmpdir("update");
        let p = d.join("settings.json");
        assert!(install(&p, Path::new("/old/place/kg")).unwrap());
        // A stray duplicate and an entry on an event kg no longer uses.
        let mut v = read_json(&p);
        v["hooks"]["Stop"]
            .as_array_mut()
            .unwrap()
            .push(desired_group(None, "/old/place/kg hook"));
        v["hooks"]["PreCompact"] = json!([desired_group(None, "'/x y/kg' hook")]);
        fs::write(&p, serde_json::to_string(&v).unwrap()).unwrap();

        assert!(install(&p, Path::new("/new dir/kg")).unwrap());
        let v = read_json(&p);
        assert_eq!(kg_count(&v), EVENTS.len());
        assert!(v["hooks"].get("PreCompact").is_none());
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "'/new dir/kg' hook"
        );
        assert!(!install(&p, Path::new("/new dir/kg")).unwrap());
    }

    #[test]
    fn uninstall_leaves_user_hooks() {
        let d = tmpdir("uninstall");
        let p = d.join("settings.json");
        fs::write(&p, serde_json::to_string(&user_settings()).unwrap()).unwrap();
        assert!(install(&p, Path::new(BIN)).unwrap());
        assert!(uninstall(&p).unwrap());
        assert_eq!(read_json(&p), user_settings());
        assert!(!is_installed(&p));
        assert!(!uninstall(&p).unwrap());

        // Only kg hooks: the whole "hooks" key goes away again.
        let p2 = d.join("s2.json");
        fs::write(&p2, r#"{"theme":"dark"}"#).unwrap();
        install(&p2, Path::new(BIN)).unwrap();
        assert!(uninstall(&p2).unwrap());
        assert_eq!(read_json(&p2), json!({"theme": "dark"}));
        assert!(!uninstall(&d.join("nope.json")).unwrap());
    }

    #[test]
    fn invalid_json_is_an_error_and_untouched() {
        let d = tmpdir("invalid");
        let p = d.join("settings.json");
        fs::write(&p, "{ not json").unwrap();
        assert!(install(&p, Path::new(BIN)).is_err());
        assert!(uninstall(&p).is_err());
        assert!(!is_installed(&p));
        assert_eq!(fs::read_to_string(&p).unwrap(), "{ not json");
        assert!(!backup_path(&p).exists());

        fs::write(&p, r#"{"hooks": []}"#).unwrap();
        assert!(install(&p, Path::new(BIN)).is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), r#"{"hooks": []}"#);
    }

    #[test]
    fn kg_command_detection() {
        assert!(is_kg_command("/a/b/kg hook", "kg"));
        assert!(is_kg_command("kg hook", "kg"));
        assert!(is_kg_command("'/a b/kg' hook", "kg"));
        assert!(is_kg_command("/a/b/kg-dev hook", "kg-dev"));
        assert!(!is_kg_command("/a/b/kg hooks", "kg"));
        assert!(!is_kg_command("/a/b/notkg hook", "kg"));
        assert!(!is_kg_command("echo kg hook", "kg"));
    }

    fn hook_input(event: &str, sid: &str, extra: Value) -> Vec<u8> {
        let mut v = json!({"hook_event_name": event, "session_id": sid, "cwd": "/w",
            "transcript_path": "/t.jsonl", "permission_mode": "default"});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        serde_json::to_vec(&v).unwrap()
    }

    #[test]
    fn record_and_poll() {
        let d = tmpdir("log");
        let p = d.join("sub/events.jsonl");
        let mut log = EventLog::with_path(p.clone());
        assert!(log.poll().is_empty(), "missing file");

        let ev = record(&p, &hook_input("Notification", "s1", json!({"message": "Claude needs your permission to use Bash", "notification_type": "permission_prompt"})), 1000).unwrap();
        assert_eq!(ev.notification_type.as_deref(), Some("permission_prompt"));
        record(
            &p,
            &hook_input(
                "PreToolUse",
                "s1",
                json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}),
            ),
            1001,
        );
        assert!(record(&p, b"not json", 1002).is_none());
        assert!(record(&p, br#"{"session_id":"x"}"#, 1002).is_none());

        let line = fs::read_to_string(&p).unwrap();
        assert_eq!(line.lines().count(), 2);
        assert!(
            !line.contains("null")
                && !line.contains("permission_mode")
                && !line.contains("tool_input")
        );

        let evs = log.poll();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].event, "Notification");
        assert_eq!(
            evs[0].message.as_deref(),
            Some("Claude needs your permission to use Bash")
        );
        assert_eq!(evs[0].ts, UNIX_EPOCH + Duration::from_millis(1000));
        assert_eq!(evs[1].tool_name.as_deref(), Some("Bash"));
        assert_eq!(evs[1].cwd.as_deref(), Some("/w"));
        assert!(log.poll().is_empty());

        // Partial line: only delivered once complete.
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(br#"{"ts_ms":5,"event":"Stop","#).unwrap();
        assert!(log.poll().is_empty());
        f.write_all(b"\"session_id\":\"s1\"}\n").unwrap();
        let evs = log.poll();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event, "Stop");

        // Truncation/rotation: start over from the top.
        fs::write(
            &p,
            "{\"ts_ms\":9,\"event\":\"SessionEnd\",\"session_id\":\"s1\"}\n",
        )
        .unwrap();
        let evs = log.poll();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].event, "SessionEnd");
    }

    #[test]
    fn synthesized_messages_and_salvage() {
        let d = tmpdir("synth");
        let p = d.join("events.jsonl");
        let e = record(
            &p,
            &hook_input("PermissionRequest", "s", json!({"tool_name": "Edit"})),
            1,
        )
        .unwrap();
        assert_eq!(
            e.message.as_deref(),
            Some("Claude needs your permission to use Edit")
        );
        let e = record(
            &p,
            &hook_input("SessionStart", "s", json!({"source": "resume"})),
            2,
        )
        .unwrap();
        assert_eq!(e.message.as_deref(), Some("resume"));
        let e = record(
            &p,
            &hook_input(
                "SubagentStop",
                "s",
                json!({"agent_id": "a1", "agent_type": "Explore", "last_assistant_message": "x"}),
            ),
            3,
        )
        .unwrap();
        assert_eq!(e.agent_id.as_deref(), Some("a1"));
        assert_eq!(e.message, None);

        // Truncated input (huge tool_response cut at the stdin cap).
        let mut big = hook_input(
            "PostToolUse",
            "s9",
            json!({"tool_name": "Read", "tool_response": "x".repeat(5000)}),
        );
        big.truncate(big.len() - 100);
        let e = record(&p, &big, 4).unwrap();
        assert_eq!(
            (e.event.as_str(), e.session_id.as_str()),
            ("PostToolUse", "s9")
        );
        assert_eq!(e.tool_name.as_deref(), Some("Read"));
    }

    #[test]
    fn input_str_reads_and_salvages() {
        let full = hook_input(
            "Stop",
            "s",
            json!({"last_assistant_message": "Done: fixed \"x\"", "stop_hook_active": false}),
        );
        assert_eq!(
            input_str(&full, "last_assistant_message").as_deref(),
            Some("Done: fixed \"x\"")
        );
        assert_eq!(input_str(&full, "missing"), None);
        let mut cut = hook_input(
            "Stop",
            "s",
            json!({"last_assistant_message": "summary", "zz": "y".repeat(500)}),
        );
        cut.truncate(cut.len() - 50);
        assert_eq!(
            input_str(&cut, "last_assistant_message").as_deref(),
            Some("summary")
        );
        assert_eq!(
            input_str(
                br#"{"last_assistant_message":""}"#,
                "last_assistant_message"
            ),
            None
        );
    }

    #[test]
    fn rotation_keeps_whole_tail_lines() {
        let d = tmpdir("rotate");
        let p = d.join("events.jsonl");
        let mut log = EventLog::with_path(p.clone());
        for i in 0..200u64 {
            append_line(
                &p,
                &format!(r#"{{"ts_ms":{i},"event":"PreToolUse","session_id":"s"}}"#),
            )
            .unwrap();
        }
        assert_eq!(log.poll().len(), 200);
        assert!(!rotate_if_needed(&p, 1 << 20, 1000).unwrap());
        assert!(rotate_if_needed(&p, 2000, 1000).unwrap());
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.len() <= 1000 && text.len() > 900);
        assert!(text.ends_with("{\"ts_ms\":199,\"event\":\"PreToolUse\",\"session_id\":\"s\"}\n"));
        assert!(text.lines().all(|l| parse_line(l).is_some()));
        // The reader notices the replaced file and replays the kept tail.
        let evs = log.poll();
        assert_eq!(evs.len(), text.lines().count());
        assert_eq!(
            evs.last().unwrap().ts,
            UNIX_EPOCH + Duration::from_millis(199)
        );
        // Default caps: over 4 MiB shrinks to at most 1 MiB.
        let big = format!("{}\n", "x".repeat(999));
        fs::write(&p, big.repeat(4300)).unwrap();
        assert!(rotate_if_needed(&p, ROTATE_AT, ROTATE_KEEP).unwrap());
        let len = fs::metadata(&p).unwrap().len();
        assert!(len <= ROTATE_KEEP && len > ROTATE_KEEP - 1000, "{len}");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "no temp files left");
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn state_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmpdir("perms");
        let dir = d.join("kg");
        let p = dir.join("events.jsonl");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o751)).unwrap();
        record(&p, &hook_input("Stop", "s", json!({})), 1).unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&p), 0o600);
        // Existing files/dirs with loose permissions are fixed on the next write.
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        record(&p, &hook_input("Stop", "s", json!({})), 2).unwrap();
        assert_eq!((mode(&dir), mode(&p)), (0o700, 0o600));
        // A rotated log stays private.
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(rotate_if_needed(&p, 10, 1 << 20).unwrap());
        assert_eq!(mode(&p), 0o600);
        // write_private: atomic replace, 0600.
        let q = dir.join("x.json");
        write_private(&q, b"one").unwrap();
        write_private(&q, b"two").unwrap();
        assert_eq!(fs::read_to_string(&q).unwrap(), "two");
        assert_eq!(mode(&q), 0o600);
        // The parent of the state dir is left alone.
        assert_eq!(mode(&d), 0o751, "parent untouched");
    }

    #[cfg(unix)]
    #[test]
    fn appends_during_rotation_are_not_lost() {
        // keep = everything, so any missing line was lost to the race.
        let d = tmpdir("race");
        let p = d.join("events.jsonl");
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let rot = {
            let (p, done) = (p.clone(), done.clone());
            std::thread::spawn(move || {
                let mut n = 0;
                while !done.load(Ordering::SeqCst) {
                    if rotate_if_needed(&p, 0, u64::MAX).unwrap_or(false) {
                        n += 1;
                    }
                }
                n
            })
        };
        let writers: Vec<_> = (0..4)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for i in 0..300 {
                        append_line(
                            &p,
                            &format!(r#"{{"ts_ms":{i},"event":"E{t}","session_id":"s"}}"#),
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for w in writers {
            w.join().unwrap();
        }
        done.store(true, Ordering::SeqCst);
        let rotations = rot.join().unwrap();
        assert!(rotations > 0, "rotation actually ran");
        let text = fs::read_to_string(&p).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1200, "after {rotations} rotations");
        lines.sort_unstable();
        lines.dedup();
        assert_eq!(lines.len(), 1200, "no duplicates");
    }

    fn ev(event: &str, sid: &str, ms: u64) -> HookEvent {
        HookEvent {
            ts: UNIX_EPOCH + Duration::from_millis(ms),
            event: event.into(),
            session_id: sid.into(),
            cwd: None,
            transcript_path: None,
            message: None,
            notification_type: None,
            agent_id: None,
            agent_type: None,
            tool_name: None,
        }
    }

    fn notif(sid: &str, ms: u64, ty: &str, msg: &str) -> HookEvent {
        HookEvent {
            message: Some(msg.into()),
            notification_type: Some(ty.into()),
            ..ev("Notification", sid, ms)
        }
    }

    #[test]
    fn state_transitions() {
        use HookState::*;
        let mut st = HashMap::new();
        let get = |st: &HashMap<String, (HookState, SystemTime, Option<String>)>| {
            st.get("a").cloned().unwrap()
        };

        apply(&mut st, &ev("SessionStart", "a", 1));
        assert_eq!(get(&st).0, Idle);
        apply(&mut st, &ev("UserPromptSubmit", "a", 2));
        assert_eq!(get(&st).0, Working);
        apply(&mut st, &ev("PreToolUse", "a", 3));
        apply(
            &mut st,
            &notif(
                "a",
                4,
                "permission_prompt",
                "Claude needs your permission to use Bash",
            ),
        );
        assert_eq!(
            get(&st),
            (
                NeedsInput,
                UNIX_EPOCH + Duration::from_millis(4),
                Some("Claude needs your permission to use Bash".into())
            )
        );
        apply(&mut st, &ev("PostToolUse", "a", 5));
        assert_eq!(
            get(&st),
            (Working, UNIX_EPOCH + Duration::from_millis(5), None)
        );
        apply(&mut st, &ev("SubagentStart", "a", 6));
        apply(&mut st, &ev("SubagentStop", "a", 7));
        assert_eq!(get(&st).0, Working, "SubagentStop leaves the parent alone");
        apply(&mut st, &ev("Stop", "a", 8));
        assert_eq!(get(&st).0, Idle);
        apply(
            &mut st,
            &notif("a", 9, "idle_prompt", "Claude is waiting for your input"),
        );
        assert_eq!(get(&st).0, NeedsInput);
        apply(&mut st, &notif("a", 10, "auth_success", "ok"));
        assert_eq!(
            get(&st).0,
            NeedsInput,
            "informational notifications don't change state"
        );
        apply(&mut st, &ev("UserPromptSubmit", "a", 11));
        apply(
            &mut st,
            &HookEvent {
                message: Some("compact".into()),
                ..ev("SessionStart", "a", 12)
            },
        );
        assert_eq!(
            get(&st).0,
            Working,
            "auto-compaction mid-turn stays Working"
        );
        apply(
            &mut st,
            &HookEvent {
                tool_name: Some("Bash".into()),
                message: Some("Claude needs your permission to use Bash".into()),
                ..ev("PermissionRequest", "a", 13)
            },
        );
        assert_eq!(get(&st).0, NeedsInput);
        apply(&mut st, &ev("PreToolUse", "a", 14));
        assert_eq!(get(&st).0, Working);
        apply(
            &mut st,
            &HookEvent {
                message: Some("API Error: Rate limit reached".into()),
                ..ev("StopFailure", "a", 15)
            },
        );
        assert_eq!(
            get(&st),
            (
                Idle,
                UNIX_EPOCH + Duration::from_millis(15),
                Some("API Error: Rate limit reached".into())
            )
        );
        apply(&mut st, &ev("SessionEnd", "a", 16));
        assert_eq!(get(&st).0, Ended);
        apply(
            &mut st,
            &HookEvent {
                message: Some("resume".into()),
                ..ev("SessionStart", "a", 17)
            },
        );
        assert_eq!(get(&st).0, Idle);

        // Empty session ids are ignored; sessions are independent.
        apply(&mut st, &ev("UserPromptSubmit", "", 20));
        apply(&mut st, &ev("UserPromptSubmit", "b", 20));
        assert_eq!(st.len(), 2);
        assert_eq!(get(&st).0, Idle);
    }

    #[test]
    fn out_of_order_events_do_not_override() {
        use HookState::*;
        let mut st = HashMap::new();
        apply(&mut st, &ev("Stop", "a", 100));
        apply(&mut st, &ev("PreToolUse", "a", 90));
        assert_eq!(st["a"].0, Idle);
        assert_eq!(st["a"].1, UNIX_EPOCH + Duration::from_millis(100));
        apply(&mut st, &ev("UserPromptSubmit", "a", 100));
        assert_eq!(st["a"].0, Working, "same timestamp: later in the log wins");
        apply(&mut st, &notif("a", 50, "permission_prompt", "old"));
        assert_eq!(st["a"].0, Working);
    }
}
