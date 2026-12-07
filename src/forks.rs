//! Forks: parallel copies of a session that share its context
//! (`claude --resume <parent> --fork-session --session-id <fork>`).
//! The registry lives in `hooks::state_dir()/forks.json` so that `kg hook`
//! (a separate process) can tell the parent about its forks.
//! (Owned by the forks agent; interface fixed.)
//!
//! Registry format: a JSON array of objects
//! `{"id","parent","task","cwd","created_ms","state","updated_ms",
//!   "result"?, "announced"?: {"state","updated_ms"}}`, state one of
//! `working`, `needs_input`, `done`, `ended`. Read-modify-write cycles are
//! serialized with `forks.lock` (create_new; stale after 2 s) and the file is
//! replaced atomically (temp + rename), so readers never need the lock.
//!
//! In `kg hook` (see `on_hook_event`):
//! - events of a fork session update its state (Stop stores its last message);
//! - UserPromptSubmit / SessionStart / PostToolUse of a parent session may
//!   return a `hookSpecificOutput.additionalContext` JSON object telling the
//!   parent about its forks (PostToolUse only when a fork is new or finished).
#![allow(dead_code)]

use crate::hooks::HookEvent;
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkState {
    Working,
    NeedsInput,
    /// Finished its turn; `result` holds its last message.
    Done,
    Ended,
}

#[derive(Clone, Debug)]
pub struct Fork {
    pub id: String,
    pub parent: String,
    /// What the fork was asked to do; empty for an open side conversation.
    pub task: String,
    pub cwd: String,
    pub created: SystemTime,
    pub state: ForkState,
    pub updated: SystemTime,
    /// The fork's last assistant message (from its Stop hook).
    pub result: Option<String>,
    /// Last (state, updated) the parent was told about, to avoid repeats.
    pub announced: Option<(ForkState, SystemTime)>,
}

/// Max bytes of a fork's stored result.
pub const RESULT_MAX: usize = 4000;
/// Max chars of a result quoted to the parent.
const SUMMARY_MAX: usize = 1500;
/// Total budget for the injected context (Claude Code caps it at 10,000 chars).
const CONTEXT_BUDGET: usize = 9000;
const TASK_MAX: usize = 160;
const LOCK_WAIT: Duration = Duration::from_millis(200);
const LOCK_STALE: Duration = Duration::from_secs(2);
/// Finished forks older than this are dropped whenever the registry is written.
pub const PRUNE_AFTER: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn registry_path() -> PathBuf {
    crate::hooks::state_dir().join("forks.json")
}

/// All forks (missing/corrupt file = empty).
pub fn load() -> Vec<Fork> {
    load_from(&registry_path())
}

/// Record a new fork (state Working). Atomic write; tolerates concurrent hooks.
pub fn add(id: &str, parent: &str, task: &str, cwd: &str) -> anyhow::Result<()> {
    add_at(&registry_path(), id, parent, task, cwd, SystemTime::now())
}

/// Remove a fork from the registry (the TUI's "close").
pub fn remove(id: &str) -> anyhow::Result<()> {
    remove_at(&registry_path(), id)
}

/// The first prompt given to a fork with a task.
pub fn fork_prompt(parent: &str, task: &str) -> String {
    format!(
        "[King's Gambit fork] You are a fork of session {}: you share its full conversation up to \
         this point. The main session keeps working in parallel and will be told about your result. \
         Your task: {}\n\n\
         Stay within this task. Avoid editing files the main session is likely working on unless \
         the task requires it. When done, end with a short summary (what you did, what you found, \
         files changed): it is passed back to the main session.",
        short(parent),
        task.trim()
    )
}

/// Apply `f` to one fork under the lock; Ok(false) if there is no such fork.
pub fn update(id: &str, f: impl FnOnce(&mut Fork)) -> Result<bool> {
    update_at(&registry_path(), |forks| {
        match forks.iter_mut().find(|k| k.id == id) {
            Some(k) => {
                f(k);
                true
            }
            None => false,
        }
    })
}

/// The fork whose id equals or starts with `prefix` (unique match only).
pub fn find(prefix: &str) -> Option<Fork> {
    find_in(&load(), prefix)
}

pub fn find_in(forks: &[Fork], prefix: &str) -> Option<Fork> {
    if prefix.is_empty() {
        return None;
    }
    if let Some(f) = forks.iter().find(|f| f.id == prefix) {
        return Some(f.clone());
    }
    let mut it = forks.iter().filter(|f| f.id.starts_with(prefix));
    match (it.next(), it.next()) {
        (Some(f), None) => Some(f.clone()),
        _ => None,
    }
}

/// `kg hook` entry point: update fork state for `ev` and return the JSON
/// object to print on stdout for the parent, if any. `last_assistant_message`
/// is the field of the Stop hook input. Never panics on bad files; errors
/// mean "do nothing".
pub fn on_hook_event(ev: &HookEvent, last_assistant_message: Option<&str>) -> Option<String> {
    on_hook_event_at(&registry_path(), ev, last_assistant_message)
}

// ---------------------------------------------------------------- hook logic

pub fn on_hook_event_at(path: &Path, ev: &HookEvent, last_msg: Option<&str>) -> Option<String> {
    if ev.session_id.is_empty() {
        return None;
    }
    // Fast path without the lock: most sessions have nothing to do with forks.
    let mut forks = load_from(path);
    if forks.is_empty() {
        return None;
    }
    let fork_changed = apply_event(&mut forks, ev, last_msg);
    let ann = announcement(&forks, &ev.session_id, &ev.event);
    if !fork_changed && ann.is_none() {
        return None;
    }
    // Redo it under the lock on fresh data.
    let ctx = update_at(path, |forks| {
        let mut changed = apply_event(forks, ev, last_msg);
        let ann = announcement(forks, &ev.session_id, &ev.event);
        if let Some((_, ids)) = &ann {
            for f in forks.iter_mut().filter(|f| ids.contains(&f.id)) {
                f.announced = Some((f.state, f.updated));
            }
            changed = true;
        }
        (changed, ann.map(|(text, _)| text))
    })
    .ok()
    .flatten()?;
    Some(hook_output(&ev.event, &ctx))
}

/// The stdout JSON that injects `context` for `event`.
pub fn hook_output(event: &str, context: &str) -> String {
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": context}})
        .to_string()
}

/// What `ev` means for a fork's state; None = no change.
fn fork_transition(ev: &HookEvent) -> Option<ForkState> {
    use ForkState::*;
    match ev.event.as_str() {
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure" => Some(Working),
        "PermissionRequest" => Some(NeedsInput),
        "Notification" => match ev.notification_type.as_deref() {
            // idle_prompt fires ~60 s after a finished turn: keep Done.
            Some(
                "idle_prompt"
                | "auth_success"
                | "auth_storage_failure"
                | "elicitation_complete"
                | "elicitation_response"
                | "agent_completed"
                | "plugin_notification"
                | "quota_auto_resume_fired"
                | "quota_auto_resume_disabled",
            ) => None,
            _ => Some(NeedsInput),
        },
        "Stop" | "StopFailure" => Some(Done),
        "SessionEnd" => Some(Ended),
        _ => None,
    }
}

/// Fold a hook event into the fork it belongs to. Returns true if anything
/// changed. `updated` only moves when the state changes or a turn finishes,
/// so repeated tool events cause no writes.
pub fn apply_event(forks: &mut [Fork], ev: &HookEvent, last_msg: Option<&str>) -> bool {
    let Some(f) = forks.iter_mut().find(|f| f.id == ev.session_id) else {
        return false;
    };
    let Some(new) = fork_transition(ev) else {
        return false;
    };
    if ev.ts < f.updated {
        return false;
    }
    match ev.event.as_str() {
        "Stop" => {
            f.result = last_msg
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(|m| truncate(m, RESULT_MAX));
        }
        "StopFailure" => {
            let err = ev.message.as_deref().unwrap_or("unknown error");
            f.result = Some(truncate(&format!("[failed] {err}"), RESULT_MAX));
        }
        _ if new == f.state => return false,
        _ => {}
    }
    f.state = new;
    f.updated = ev.ts;
    true
}

/// True if the parent hasn't been told about the fork's current state.
fn needs_announce(f: &Fork) -> bool {
    match f.announced {
        None => true,
        // Closing a fork whose result was already delivered is not news.
        Some((ForkState::Done, _)) if f.state == ForkState::Ended => false,
        Some(a) => a != (f.state, f.updated),
    }
}

/// The context text for parent `sid` on `event`, with the ids it mentions.
/// UserPromptSubmit / SessionStart: every active fork plus any with news.
/// PostToolUse: only forks that are new or have finished/ended since the
/// last announcement. Other events: nothing.
pub fn announcement(forks: &[Fork], sid: &str, event: &str) -> Option<(String, Vec<String>)> {
    use ForkState::*;
    let mine = forks.iter().filter(|f| f.parent == sid && f.id != sid);
    let listed: Vec<&Fork> = match event {
        "UserPromptSubmit" | "SessionStart" => mine
            .filter(|f| matches!(f.state, Working | NeedsInput) || needs_announce(f))
            .collect(),
        "PostToolUse" => mine
            .filter(|f| {
                needs_announce(f) && (f.announced.is_none() || matches!(f.state, Done | Ended))
            })
            .collect(),
        _ => return None,
    };
    if listed.is_empty() {
        return None;
    }
    let with_summary = listed
        .iter()
        .filter(|f| needs_announce(f) && f.result.is_some())
        .count();
    let budget = CONTEXT_BUDGET
        .saturating_sub(600 + listed.len() * 250)
        .checked_div(with_summary)
        .map_or(SUMMARY_MAX, |b| b.clamp(200, SUMMARY_MAX));
    let mut text = String::from(
        "[King's Gambit] Parallel forks of this session (they share your context up to the fork point):",
    );
    for f in &listed {
        let id = short(&f.id);
        let task = if f.task.trim().is_empty() {
            "open side conversation".to_owned()
        } else {
            truncate_chars(&one_line(&f.task), TASK_MAX)
        };
        let summary = |verb: &str| match (&f.result, needs_announce(f)) {
            (Some(r), true) => format!(
                "{verb}. Summary: {}. Full: `kg result {id}`",
                truncate_chars(r.trim().trim_end_matches('.'), budget)
            ),
            (Some(_), false) => format!("{verb}. Result: `kg result {id}`"),
            (None, _) => format!("{verb} (no summary)"),
        };
        let status = match f.state {
            Working => "working".to_owned(),
            NeedsInput => "waiting for the user (input or permission)".to_owned(),
            Done => summary("finished"),
            Ended => summary("closed"),
        };
        text.push_str(&format!(
            "\n- fork {id} \"{}\": {status}",
            task.replace('"', "'")
        ));
    }
    text.push_str("\nCoordinate: don't duplicate their work; use their results.");
    let text = truncate_chars(&text, CONTEXT_BUDGET);
    Some((text, listed.iter().map(|f| f.id.clone()).collect()))
}

// ---------------------------------------------------------------- registry

fn short(id: &str) -> &str {
    match id.char_indices().nth(8) {
        Some((i, _)) => &id[..i],
        None => id,
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate to at most `max` bytes on a char boundary.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s[..cut].to_owned()
}

/// Truncate to at most `max` chars, marking the cut with "…".
fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max.saturating_sub(1)) {
        Some((i, _)) if s[i..].chars().nth(1).is_some() => format!("{}…", &s[..i]),
        _ => s.to_owned(),
    }
}

fn to_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn from_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn state_str(s: ForkState) -> &'static str {
    match s {
        ForkState::Working => "working",
        ForkState::NeedsInput => "needs_input",
        ForkState::Done => "done",
        ForkState::Ended => "ended",
    }
}

fn parse_state(s: &str) -> Option<ForkState> {
    Some(match s {
        "working" => ForkState::Working,
        "needs_input" => ForkState::NeedsInput,
        "done" => ForkState::Done,
        "ended" => ForkState::Ended,
        _ => return None,
    })
}

fn to_json(f: &Fork) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(f.id));
    m.insert("parent".into(), json!(f.parent));
    m.insert("task".into(), json!(f.task));
    m.insert("cwd".into(), json!(f.cwd));
    m.insert("created_ms".into(), json!(to_ms(f.created)));
    m.insert("state".into(), json!(state_str(f.state)));
    m.insert("updated_ms".into(), json!(to_ms(f.updated)));
    if let Some(r) = &f.result {
        m.insert("result".into(), json!(r));
    }
    if let Some((s, t)) = f.announced {
        m.insert(
            "announced".into(),
            json!({"state": state_str(s), "updated_ms": to_ms(t)}),
        );
    }
    Value::Object(m)
}

fn from_json(v: &Value) -> Option<Fork> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let ms = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).map(from_ms);
    let id = s("id").filter(|i| !i.is_empty())?;
    let announced = v.get("announced").and_then(|a| {
        Some((
            parse_state(a.get("state")?.as_str()?)?,
            ms(a, "updated_ms")?,
        ))
    });
    let created = ms(v, "created_ms").unwrap_or(UNIX_EPOCH);
    Some(Fork {
        id,
        parent: s("parent").unwrap_or_default(),
        task: s("task").unwrap_or_default(),
        cwd: s("cwd").unwrap_or_default(),
        created,
        state: s("state")
            .as_deref()
            .and_then(parse_state)
            .unwrap_or(ForkState::Working),
        updated: ms(v, "updated_ms").unwrap_or(created),
        result: s("result"),
        announced,
    })
}

/// Forks in the registry at `path` (missing/corrupt = empty; bad entries skipped).
pub fn load_from(path: &Path) -> Vec<Fork> {
    let Ok(data) = fs::read(path) else {
        return Vec::new();
    };
    match serde_json::from_slice::<Value>(&data) {
        Ok(Value::Array(a)) => a.iter().filter_map(from_json).collect(),
        _ => Vec::new(),
    }
}

/// Atomically replace the registry (0600 temp file + rename, dir 0700).
fn write_to(path: &Path, forks: &[Fork]) -> Result<()> {
    let mut text =
        serde_json::to_string_pretty(&Value::Array(forks.iter().map(to_json).collect()))?;
    text.push('\n');
    crate::hooks::write_private(path, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// Drop finished (Done/Ended) forks whose last update is older than
/// PRUNE_AFTER. Returns true if any were removed.
pub fn prune(forks: &mut Vec<Fork>, now: SystemTime) -> bool {
    let before = forks.len();
    forks.retain(|f| {
        let old = now
            .duration_since(f.updated)
            .is_ok_and(|age| age > PRUNE_AFTER);
        !(old && matches!(f.state, ForkState::Done | ForkState::Ended))
    });
    forks.len() != before
}

pub fn lock_path(registry: &Path) -> PathBuf {
    registry.with_extension("lock")
}

/// Held lock file; removed on drop.
pub struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Take the lock for `registry`: create_new on `forks.lock`, retrying with
/// backoff for up to `wait`; a lock older than LOCK_STALE is removed.
pub fn lock(registry: &Path, wait: Duration) -> Result<Lock> {
    let path = lock_path(registry);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        crate::hooks::ensure_private_dir(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let start = std::time::Instant::now();
    let mut pause = Duration::from_millis(1);
    loop {
        match crate::hooks::open_private(OpenOptions::new().write(true).create_new(true), &path) {
            Ok(mut f) => {
                let _ = write!(f, "{}", std::process::id());
                return Ok(Lock(path));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| SystemTime::now().duration_since(t).ok())
                    .is_some_and(|age| age > LOCK_STALE);
                if stale {
                    let _ = fs::remove_file(&path);
                    continue;
                }
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
        if start.elapsed() >= wait {
            bail!("{} is held by another process", path.display());
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Locked read-modify-write. `f` returns (changed, value); the file is only
/// rewritten when `changed` (and then old finished forks are pruned too).
pub fn update_at<R>(path: &Path, f: impl FnOnce(&mut Vec<Fork>) -> R) -> Result<R::Out>
where
    R: Changed,
{
    let _lock = lock(path, LOCK_WAIT)?;
    let mut forks = load_from(path);
    let (changed, out) = f(&mut forks).split();
    if changed {
        prune(&mut forks, SystemTime::now());
        write_to(path, &forks)?;
    }
    Ok(out)
}

/// Return type of an `update_at` closure: a bare `bool` ("changed") or
/// `(bool, T)`.
pub trait Changed {
    type Out;
    fn split(self) -> (bool, Self::Out);
}

impl Changed for bool {
    type Out = bool;
    fn split(self) -> (bool, bool) {
        (self, self)
    }
}

impl<T> Changed for (bool, T) {
    type Out = T;
    fn split(self) -> (bool, T) {
        self
    }
}

pub fn add_at(
    path: &Path,
    id: &str,
    parent: &str,
    task: &str,
    cwd: &str,
    now: SystemTime,
) -> Result<()> {
    if id.is_empty() {
        bail!("empty fork id");
    }
    let now = from_ms(to_ms(now));
    update_at(path, |forks| {
        forks.retain(|f| f.id != id);
        forks.push(Fork {
            id: id.to_owned(),
            parent: parent.to_owned(),
            task: task.to_owned(),
            cwd: cwd.to_owned(),
            created: now,
            state: ForkState::Working,
            updated: now,
            result: None,
            announced: None,
        });
        true
    })?;
    Ok(())
}

pub fn remove_at(path: &Path, id: &str) -> Result<()> {
    update_at(path, |forks| {
        let before = forks.len();
        forks.retain(|f| f.id != id);
        forks.len() != before
    })?;
    Ok(())
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Test timestamps are small offsets from a recent base, so that pruning
    /// (relative to the real clock) leaves them alone. Shadows `super::from_ms`.
    fn from_ms(ms: u64) -> SystemTime {
        static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        super::from_ms(*BASE.get_or_init(|| to_ms(SystemTime::now()) - 60_000) + ms)
    }

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "kg-forks-test-{}-{}-{}-{}",
            tag,
            std::process::id(),
            to_ms(SystemTime::now()),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn ev(event: &str, sid: &str, ms: u64) -> HookEvent {
        HookEvent {
            ts: from_ms(ms),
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

    const P: &str = "parent00-0000-0000-0000-000000000000";
    const F1: &str = "fork1111-1111-1111-1111-111111111111";
    const F2: &str = "fork2222-2222-2222-2222-222222222222";

    fn setup(tag: &str) -> PathBuf {
        let p = tmpdir(tag).join("forks.json");
        add_at(&p, F1, P, "find the bug in parser.rs", "/w", from_ms(1000)).unwrap();
        p
    }

    #[test]
    fn registry_add_load_remove() {
        let d = tmpdir("reg");
        let p = d.join("sub/forks.json");
        assert!(load_from(&p).is_empty(), "missing file");
        add_at(&p, F1, P, "task one", "/w", from_ms(1234)).unwrap();
        add_at(&p, F2, P, "", "/w", from_ms(1300)).unwrap();
        let fs_ = load_from(&p);
        assert_eq!(fs_.len(), 2);
        assert_eq!(fs_[0].id, F1);
        assert_eq!(fs_[0].task, "task one");
        assert_eq!(fs_[0].state, ForkState::Working);
        assert_eq!(fs_[0].created, from_ms(1234));
        assert_eq!(fs_[0].announced, None);
        // Re-adding replaces instead of duplicating.
        add_at(&p, F1, P, "task one b", "/w", from_ms(1400)).unwrap();
        let fs_ = load_from(&p);
        assert_eq!(fs_.len(), 2);
        assert_eq!(find_in(&fs_, "fork1").unwrap().task, "task one b");
        assert!(find_in(&fs_, "fork").is_none(), "ambiguous prefix");
        remove_at(&p, F1).unwrap();
        remove_at(&p, "nope").unwrap();
        let fs_ = load_from(&p);
        assert_eq!(fs_.len(), 1);
        assert_eq!(fs_[0].id, F2);
        assert!(!lock_path(&p).exists(), "lock released");
        // No temp files left behind.
        assert_eq!(fs::read_dir(d.join("sub")).unwrap().count(), 1);
    }

    #[test]
    fn roundtrip_all_fields() {
        let p = tmpdir("rt").join("forks.json");
        let f = Fork {
            id: F1.into(),
            parent: P.into(),
            task: "t \"q\"".into(),
            cwd: "/w".into(),
            created: from_ms(1),
            state: ForkState::Done,
            updated: from_ms(5),
            result: Some("ünïcode".into()),
            announced: Some((ForkState::NeedsInput, from_ms(3))),
        };
        write_to(&p, std::slice::from_ref(&f)).unwrap();
        let g = &load_from(&p)[0];
        assert_eq!(format!("{f:?}"), format!("{g:?}"));
    }

    #[test]
    fn corrupt_file_is_empty_and_recoverable() {
        let p = tmpdir("corrupt").join("forks.json");
        fs::write(&p, "{ not json").unwrap();
        assert!(load_from(&p).is_empty());
        fs::write(&p, r#"{"id":"x"}"#).unwrap();
        assert!(load_from(&p).is_empty(), "not an array");
        fs::write(&p, r#"[{"id":"a","state":"bogus"},{"nope":1},{"id":""}]"#).unwrap();
        let v = load_from(&p);
        assert_eq!(v.len(), 1, "bad entries skipped");
        assert_eq!(v[0].state, ForkState::Working);
        add_at(&p, F1, P, "t", "/w", from_ms(1)).unwrap();
        assert_eq!(load_from(&p).len(), 2);
        assert!(
            on_hook_event_at(
                &p.with_file_name("missing.json"),
                &ev("UserPromptSubmit", P, 2),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn lock_waits_times_out_and_breaks_stale() {
        let p = tmpdir("lock").join("forks.json");
        let l = lock(&p, LOCK_WAIT).unwrap();
        let t = std::time::Instant::now();
        assert!(lock(&p, Duration::from_millis(50)).is_err(), "held");
        assert!(t.elapsed() >= Duration::from_millis(50));
        assert!(
            add_at(&p, F1, P, "t", "/w", from_ms(1)).is_err(),
            "writers give up"
        );
        drop(l);
        assert!(!lock_path(&p).exists());
        // A stale lock (crashed writer) is broken.
        fs::write(lock_path(&p), "999999").unwrap();
        let old = SystemTime::now() - Duration::from_secs(10);
        File::options()
            .write(true)
            .open(lock_path(&p))
            .unwrap()
            .set_modified(old)
            .unwrap();
        add_at(&p, F1, P, "t", "/w", from_ms(1)).unwrap();
        assert_eq!(load_from(&p).len(), 1);
        assert!(!lock_path(&p).exists());
    }

    #[test]
    fn concurrent_writers_lose_nothing() {
        let p = tmpdir("conc").join("forks.json");
        let hs: Vec<_> = (0..8)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for j in 0..5 {
                        let id = format!("f{i}-{j}");
                        // Retry on lock timeout like a caller might; it should be rare.
                        let mut ok = false;
                        for _ in 0..20 {
                            if add_at(&p, &id, P, "t", "/w", from_ms(1)).is_ok() {
                                ok = true;
                                break;
                            }
                        }
                        assert!(ok);
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(load_from(&p).len(), 40);
    }

    #[test]
    fn fork_state_transitions() {
        use ForkState::*;
        let p = setup("trans");
        let st = |p: &Path| load_from(p)[0].clone();
        on_hook_event_at(&p, &ev("UserPromptSubmit", F1, 2000), None);
        assert_eq!(st(&p).state, Working);
        on_hook_event_at(
            &p,
            &HookEvent {
                tool_name: Some("Bash".into()),
                ..ev("PermissionRequest", F1, 2100)
            },
            None,
        );
        assert_eq!(st(&p).state, NeedsInput);
        assert_eq!(st(&p).updated, from_ms(2100));
        on_hook_event_at(&p, &ev("PostToolUse", F1, 2200), None);
        assert_eq!(st(&p).state, Working);
        // Repeated same-state events don't touch the file.
        on_hook_event_at(&p, &ev("PreToolUse", F1, 2300), None);
        assert_eq!(st(&p).updated, from_ms(2200));
        on_hook_event_at(
            &p,
            &HookEvent {
                notification_type: Some("permission_prompt".into()),
                ..ev("Notification", F1, 2400)
            },
            None,
        );
        assert_eq!(st(&p).state, NeedsInput);
        let long = "x".repeat(10_000);
        on_hook_event_at(&p, &ev("Stop", F1, 2500), Some(&long));
        let f = st(&p);
        assert_eq!((f.state, f.updated), (Done, from_ms(2500)));
        assert_eq!(f.result.as_ref().unwrap().len(), RESULT_MAX);
        // idle_prompt after a finished turn keeps Done; older events are ignored.
        on_hook_event_at(
            &p,
            &HookEvent {
                notification_type: Some("idle_prompt".into()),
                ..ev("Notification", F1, 2600)
            },
            None,
        );
        on_hook_event_at(&p, &ev("PreToolUse", F1, 2450), None);
        assert_eq!(st(&p).state, Done);
        // Another turn, then an API failure.
        on_hook_event_at(&p, &ev("UserPromptSubmit", F1, 2700), None);
        assert_eq!(st(&p).state, Working);
        on_hook_event_at(
            &p,
            &HookEvent {
                message: Some("API Error: Rate limit reached".into()),
                ..ev("StopFailure", F1, 2800)
            },
            None,
        );
        let f = st(&p);
        assert_eq!(f.state, Done);
        assert_eq!(
            f.result.as_deref(),
            Some("[failed] API Error: Rate limit reached")
        );
        on_hook_event_at(&p, &ev("SessionEnd", F1, 2900), None);
        assert_eq!(st(&p).state, Ended);
        assert!(st(&p).result.is_some(), "result kept");
        // Unrelated sessions don't change anything.
        let before = fs::read_to_string(&p).unwrap();
        assert!(on_hook_event_at(&p, &ev("Stop", "other", 3000), Some("x")).is_none());
        assert_eq!(fs::read_to_string(&p).unwrap(), before);
    }

    #[test]
    fn prompt_submit_announces_and_finished_fork_only_once() {
        let p = setup("ann");
        add_at(&p, F2, P, "", "/w", from_ms(1100)).unwrap();
        // First prompt in the parent: both forks, working.
        let out = on_hook_event_at(&p, &ev("UserPromptSubmit", P, 1500), None).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.starts_with("[King's Gambit] Parallel forks of this session"));
        assert!(ctx.contains("- fork fork1111 \"find the bug in parser.rs\": working"));
        assert!(ctx.contains("- fork fork2222 \"open side conversation\": working"));
        assert!(ctx.ends_with("Coordinate: don't duplicate their work; use their results."));
        assert_eq!(v.as_object().unwrap().len(), 1);

        // PostToolUse: silent while nothing changed.
        assert!(on_hook_event_at(&p, &ev("PostToolUse", P, 1600), None).is_none());
        // Fork 1 finishes.
        assert!(
            on_hook_event_at(
                &p,
                &ev("Stop", F1, 1700),
                Some("Found it: off-by-one in lexer.rs:42. Fixed.")
            )
            .is_none()
        );
        let out = on_hook_event_at(&p, &ev("PostToolUse", P, 1800), None).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.contains("- fork fork1111 \"find the bug in parser.rs\": finished. Summary: Found it: off-by-one in lexer.rs:42. Fixed. Full: `kg result fork1111`"), "{ctx}");
        assert!(!ctx.contains("fork2222"), "PostToolUse lists only news");
        assert!(
            on_hook_event_at(&p, &ev("PostToolUse", P, 1900), None).is_none(),
            "announced once"
        );

        // Next prompt: the finished fork drops out, the working one stays.
        let out = on_hook_event_at(&p, &ev("UserPromptSubmit", P, 2000), None).unwrap();
        assert!(!out.contains("fork1111") && out.contains("fork2222"));
        // Closing an already-reported fork is not news.
        on_hook_event_at(&p, &ev("SessionEnd", F1, 2100), None);
        assert!(on_hook_event_at(&p, &ev("PostToolUse", P, 2200), None).is_none());
        // Fork 2 ends; nothing else left after it's announced.
        on_hook_event_at(&p, &ev("Stop", F2, 2300), Some("side answer"));
        let out = on_hook_event_at(&p, &ev("UserPromptSubmit", P, 2400), None).unwrap();
        assert!(
            out.contains("fork2222 \\\"open side conversation\\\": finished. Summary: side answer"),
            "{out}"
        );
        assert!(on_hook_event_at(&p, &ev("UserPromptSubmit", P, 2500), None).is_none());
        assert!(on_hook_event_at(&p, &ev("SessionStart", P, 2600), None).is_none());
        // Other parent events never print.
        on_hook_event_at(&p, &ev("UserPromptSubmit", F2, 2700), None);
        assert!(on_hook_event_at(&p, &ev("PreToolUse", P, 2800), None).is_none());
        assert!(on_hook_event_at(&p, &ev("Stop", P, 2900), None).is_none());
    }

    #[test]
    fn post_tool_use_announces_new_fork_but_not_flapping() {
        let p = setup("new");
        let out = on_hook_event_at(&p, &ev("PostToolUse", P, 1500), None).unwrap();
        assert!(out.contains("fork1111") && out.contains("working"));
        on_hook_event_at(&p, &ev("PermissionRequest", F1, 1600), None);
        assert!(
            on_hook_event_at(&p, &ev("PostToolUse", P, 1700), None).is_none(),
            "NeedsInput is not urgent"
        );
        let out = on_hook_event_at(&p, &ev("UserPromptSubmit", P, 1800), None).unwrap();
        assert!(out.contains("waiting for the user"));
        // A second finished turn is announced again with its new result.
        on_hook_event_at(&p, &ev("Stop", F1, 1900), Some("first"));
        assert!(
            on_hook_event_at(&p, &ev("PostToolUse", P, 2000), None)
                .unwrap()
                .contains("Summary: first")
        );
        on_hook_event_at(&p, &ev("UserPromptSubmit", F1, 2100), None);
        on_hook_event_at(&p, &ev("Stop", F1, 2200), Some("second"));
        assert!(
            on_hook_event_at(&p, &ev("PostToolUse", P, 2300), None)
                .unwrap()
                .contains("Summary: second")
        );
    }

    #[test]
    fn summaries_are_truncated_and_context_bounded() {
        let p = tmpdir("big").join("forks.json");
        for i in 0..12 {
            let id = format!("f{i:07}-x");
            add_at(&p, &id, P, &"task ".repeat(100), "/w", from_ms(1)).unwrap();
            on_hook_event_at(&p, &ev("Stop", &id, 2), Some(&"é".repeat(5000)));
        }
        let out = on_hook_event_at(&p, &ev("UserPromptSubmit", P, 3), None).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let ctx = v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(ctx.chars().count() <= CONTEXT_BUDGET);
        assert!(ctx.contains('…'));
        assert!(ctx.contains("f0000011"));

        let one = tmpdir("one").join("forks.json");
        add_at(&one, F1, P, "line1\nline2", "/w", from_ms(1)).unwrap();
        on_hook_event_at(&one, &ev("Stop", F1, 2), Some(&"a".repeat(3000)));
        let (ctx, ids) = announcement(&load_from(&one), P, "UserPromptSubmit").unwrap();
        assert_eq!(ids, vec![F1.to_owned()]);
        assert!(ctx.contains("\"line1 line2\""));
        assert!(ctx.contains(&format!("Summary: {}…", "a".repeat(SUMMARY_MAX - 1))));
    }

    #[test]
    fn old_finished_forks_are_pruned_on_write() {
        use ForkState::*;
        let p = tmpdir("prune").join("forks.json");
        let now = SystemTime::now();
        let ago = |days: u64| now - Duration::from_secs(days * 24 * 3600);
        let mk = |id: &str, state, updated| Fork {
            id: id.into(),
            parent: P.into(),
            task: String::new(),
            cwd: "/w".into(),
            created: updated,
            state,
            updated,
            result: None,
            announced: None,
        };
        let forks = vec![
            mk("old-done", Done, ago(8)),
            mk("old-ended", Ended, ago(30)),
            mk("old-working", Working, ago(30)),
            mk("old-waiting", NeedsInput, ago(30)),
            mk("recent-done", Done, ago(6)),
        ];
        let mut v = forks.clone();
        assert!(prune(&mut v, now));
        assert!(!prune(&mut v, now));
        let ids = |v: &[Fork]| v.iter().map(|f| f.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&v), ["old-working", "old-waiting", "recent-done"]);
        // Reading never prunes; the next write does.
        write_to(&p, &forks).unwrap();
        assert_eq!(load_from(&p).len(), 5);
        add_at(&p, F1, P, "t", "/w", now).unwrap();
        assert_eq!(
            ids(&load_from(&p)),
            ["old-working", "old-waiting", "recent-done", F1]
        );
    }

    #[cfg(unix)]
    #[test]
    fn registry_and_lock_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let d = tmpdir("perm");
        let p = d.join("kg/forks.json");
        add_at(&p, F1, P, "t", "/w", from_ms(1)).unwrap();
        assert_eq!((mode(p.parent().unwrap()), mode(&p)), (0o700, 0o600));
        let l = lock(&p, LOCK_WAIT).unwrap();
        assert_eq!(mode(&lock_path(&p)), 0o600);
        drop(l);
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        remove_at(&p, F1).unwrap();
        assert_eq!(mode(&p), 0o600);
    }

    #[test]
    fn output_shape_and_prompt() {
        let out = hook_output("SessionStart", "hi \"x\"\nnext");
        assert!(!out.contains('\n'), "one line");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            v,
            json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "hi \"x\"\nnext"}})
        );
        let pr = fork_prompt(P, "  write tests  ");
        assert!(pr.starts_with("[King's Gambit fork] You are a fork of session parent00:"));
        assert!(pr.contains("Your task: write tests\n\nStay within this task."));
        assert_eq!(short("abc"), "abc");
        assert_eq!(truncate("héllo", 2), "h");
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hello!", 5), "hell…");
    }
}
