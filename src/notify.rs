//! Desktop notifications (owned by the notify agent; interface fixed).
//!
//! `on_event` runs inside the short-lived `kg hook` process. It decides
//! whether an event deserves a desktop notification and, if so, spawns a
//! detached `sh` helper that runs `notify-send` and never waits for it.
//!
//! Environment:
//! - `KG_NOTIFY=0`       disables all notifications.
//! - `KG_NOTIFY_STOP=1`  also notify when a turn finishes ("Stop").
//!
//! Files in the state dir (`hooks::state_dir()`):
//! - `notify-last.json`  `{ "<session id>": <unix millis> }`, rate limiting
//!   (one notification per session per 20 s). Corruption is tolerated.
//! - `active`            written by the TUI: plain session id text (no
//!   newline needed) of the session currently typed into. Refreshed every
//!   second while focused; considered fresh for 5 s. Suppresses notifications
//!   for that session.
//! - `focus`             written by the click helper: plain session id text.
//!   The TUI consumes it via `take_focus_request()`.
//!
//! Click-to-focus: when notify-send supports `--action`, the helper runs
//! `notify-send --action=default=Open --wait ...`; on click it writes the
//! session id to `focus` and, on Hyprland, focuses the window whose title
//! starts with `WINDOW_TITLE` (legacy `focuswindow` dispatcher first, then
//! the Lua `hl.dsp.focus` form used by Lua-configured Hyprland).
#![allow(dead_code)]

use crate::hooks::HookEvent;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Terminal window title kg sets, so the window can be found and focused.
pub const WINDOW_TITLE: &str = "King's Gambit";

const APP_NAME: &str = "King's Gambit";
const RATE_LIMIT: Duration = Duration::from_secs(20);
const ACTIVE_FRESH: Duration = Duration::from_secs(5);
/// Entries older than this are dropped from notify-last.json.
const LAST_KEEP: Duration = Duration::from_secs(3600);
const MAX_MESSAGE_CHARS: usize = 300;

/// Hyprland window regex for WINDOW_TITLE (the apostrophe becomes `.` so the
/// regex never needs shell or Lua quoting). Must stay in sync with
/// `WINDOW_TITLE`; a test checks it.
const TITLE_REGEX: &str = "^King.s Gambit";

/// Detached helper. Arguments ("$@") are the notify-send arguments built by
/// `notify_args`; session id and focus file come via env. Untrusted text is
/// never interpolated into this script.
const HELPER_SCRIPT: &str = r#"command -v notify-send >/dev/null 2>&1 || exit 0
if notify-send --help 2>/dev/null | grep -q -- '--action'; then
  if command -v timeout >/dev/null 2>&1; then
    r=$(timeout 3600 notify-send --action=default=Open --wait "$@" 2>/dev/null)
  else
    r=$(notify-send --action=default=Open --wait "$@" 2>/dev/null)
  fi
  [ "$r" = default ] || exit 0
  [ -n "$KG_FOCUS_FILE" ] && printf %s "$KG_SID" > "$KG_FOCUS_FILE"
  if [ -n "$HYPRLAND_INSTANCE_SIGNATURE" ] && command -v hyprctl >/dev/null 2>&1; then
    hyprctl dispatch focuswindow 'title:^King.s Gambit' >/dev/null 2>&1 ||
      hyprctl dispatch 'hl.dsp.focus({ window = "title:^King.s Gambit" })' >/dev/null 2>&1
  fi
else
  exec notify-send "$@" >/dev/null 2>&1
fi
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Permission,
    Input,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub enabled: bool,
    pub notify_stop: bool,
}

impl Config {
    fn from_env() -> Self {
        Self::from_values(
            std::env::var("KG_NOTIFY").ok().as_deref(),
            std::env::var("KG_NOTIFY_STOP").ok().as_deref(),
        )
    }

    fn from_values(notify: Option<&str>, notify_stop: Option<&str>) -> Self {
        let off = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off");
        let on = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        Config { enabled: !notify.is_some_and(off), notify_stop: notify_stop.is_some_and(on) }
    }
}

/// What kind of notification (if any) an event calls for, ignoring rate
/// limiting and suppression.
pub(crate) fn classify(ev: &HookEvent, cfg: Config) -> Option<Kind> {
    if !cfg.enabled {
        return None;
    }
    match ev.event.as_str() {
        "Notification" => {
            let ty = ev.notification_type.as_deref().unwrap_or("").to_ascii_lowercase();
            // Only types that mean "a human is needed"; unknown/missing types count.
            const NEEDS_YOU: [&str; 5] =
                ["", "permission_prompt", "idle_prompt", "elicitation_dialog", "agent_needs_input"];
            if !NEEDS_YOU.contains(&ty.as_str()) {
                return None;
            }
            let msg = ev.message.as_deref().unwrap_or("").to_ascii_lowercase();
            if ty.contains("permission") || msg.contains("permission") {
                Some(Kind::Permission)
            } else {
                Some(Kind::Input)
            }
        }
        "Stop" if cfg.notify_stop => Some(Kind::Finished),
        _ => None,
    }
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// True if `session` was notified less than RATE_LIMIT before `now_ms`.
pub(crate) fn rate_limited(last: &HashMap<String, u64>, session: &str, now_ms: u64) -> bool {
    match last.get(session) {
        // A timestamp in the future (clock jump) also counts as recent.
        Some(&t) => now_ms < t.saturating_add(RATE_LIMIT.as_millis() as u64),
        None => false,
    }
}

/// True if the TUI's active file says the user is typing into `session`.
/// `active` is (file content, age of the file).
pub(crate) fn suppressed_by_active(active: Option<(&str, Duration)>, session: &str) -> bool {
    match active {
        Some((content, age)) => {
            let id = content.trim();
            !id.is_empty() && id == session && age < ACTIVE_FRESH
        }
        None => false,
    }
}

/// Full decision: Some(kind) if a notification should be sent now.
pub(crate) fn should_notify(
    ev: &HookEvent,
    cfg: Config,
    last: &HashMap<String, u64>,
    active: Option<(&str, Duration)>,
    now_ms: u64,
) -> Option<Kind> {
    let kind = classify(ev, cfg)?;
    if suppressed_by_active(active, &ev.session_id) {
        return None;
    }
    if rate_limited(last, &ev.session_id, now_ms) {
        return None;
    }
    Some(kind)
}

fn project_name(cwd: Option<&str>) -> String {
    let Some(cwd) = cwd.map(str::trim).filter(|c| !c.is_empty()) else {
        return "unknown project".to_string();
    };
    Path::new(cwd)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string())
}

/// Escape for the freedesktop body-markup subset.
fn escape_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c if c.is_control() && c != '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// notify-send arguments (without the program name). Summary and body come
/// after `--`, so text starting with `-` is never parsed as an option.
pub(crate) fn notify_args(kind: Kind, ev: &HookEvent) -> Vec<String> {
    let project = project_name(ev.cwd.as_deref());
    let (summary, urgency, body) = match kind {
        Kind::Permission | Kind::Input => {
            let summary = if kind == Kind::Permission { "Claude needs permission" } else { "Claude needs input" };
            let urgency = if kind == Kind::Permission { "critical" } else { "normal" };
            let msg = ev.message.as_deref().map(str::trim).filter(|m| !m.is_empty());
            let body = match msg {
                Some(m) => format!("{project}: {}", truncate_chars(m, MAX_MESSAGE_CHARS)),
                None => project.clone(),
            };
            (summary, urgency, body)
        }
        Kind::Finished => ("Claude finished", "normal", project.clone()),
    };
    let mut args = vec![
        format!("--app-name={APP_NAME}"),
        format!("--urgency={urgency}"),
        "--icon=utilities-terminal".to_string(),
    ];
    if !ev.session_id.is_empty() {
        // Lets daemons that honour it (swaync, dunst) replace this session's
        // previous notification instead of stacking.
        args.push(format!("--hint=string:x-canonical-private-synchronous:kg-{}", ev.session_id));
    }
    args.push("--".to_string());
    args.push(summary.to_string());
    args.push(escape_markup(&body));
    args
}

// ---------------------------------------------------------------- files

fn state_dir() -> PathBuf {
    crate::hooks::state_dir()
}

fn last_path() -> PathBuf {
    state_dir().join("notify-last.json")
}

/// File the TUI writes (plain session id text) while the user is typing into
/// that session; refresh it at least every few seconds (fresh = < 5 s old).
pub fn active_path() -> PathBuf {
    state_dir().join("active")
}

fn parse_last(s: &str) -> HashMap<String, u64> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(s) else {
        return HashMap::new();
    };
    map.into_iter().filter_map(|(k, v)| v.as_u64().map(|t| (k, t))).collect()
}

fn serialize_last(last: &HashMap<String, u64>, now_ms: u64) -> String {
    let keep = LAST_KEEP.as_millis() as u64;
    let map: serde_json::Map<String, serde_json::Value> = last
        .iter()
        .filter(|&(_, &t)| t.saturating_add(keep) > now_ms)
        .map(|(k, &t)| (k.clone(), serde_json::Value::from(t)))
        .collect();
    serde_json::Value::Object(map).to_string()
}

fn read_last(path: &Path) -> HashMap<String, u64> {
    std::fs::read_to_string(path).map(|s| parse_last(&s)).unwrap_or_default()
}

/// Atomic-ish write: temp file + rename, so readers never see a torn file.
fn write_last(path: &Path, last: &HashMap<String, u64>, now_ms: u64) {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, serialize_last(last, now_ms)).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn read_active(path: &Path) -> Option<(String, Duration)> {
    let meta = std::fs::metadata(path).ok()?;
    let age = meta.modified().ok().map(|m| SystemTime::now().duration_since(m).unwrap_or(Duration::ZERO))?;
    let content = std::fs::read_to_string(path).ok()?;
    Some((content, age))
}

#[cfg(not(unix))]
fn spawn_helper(_args: &[String], _session_id: &str, _focus_file: &Path) {
    // Desktop notifications are Linux-only for now (notify-send).
}

#[cfg(unix)]
fn spawn_helper(args: &[String], session_id: &str, focus_file: &Path) {
    use std::os::unix::process::CommandExt;
    let _ = Command::new("sh")
        .arg("-c")
        .arg(HELPER_SCRIPT)
        .arg("kg-notify") // $0
        .args(args)
        .env("KG_SID", session_id)
        .env("KG_FOCUS_FILE", focus_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    // The child is deliberately not waited for; it is reparented to init
    // when the hook process exits.
}

fn on_event_inner(ev: &HookEvent) {
    let cfg = Config::from_env();
    // Cheap early exit before touching any files.
    if classify(ev, cfg).is_none() {
        return;
    }
    let dir = state_dir();
    let _ = std::fs::create_dir_all(&dir);
    let last_file = dir.join("notify-last.json");
    let now_ms = millis(SystemTime::now());
    let mut last = read_last(&last_file);
    let active = read_active(&dir.join("active"));
    let active_ref = active.as_ref().map(|(c, a)| (c.as_str(), *a));
    let Some(kind) = should_notify(ev, cfg, &last, active_ref, now_ms) else {
        return;
    };
    last.insert(ev.session_id.clone(), now_ms);
    write_last(&last_file, &last, now_ms);
    spawn_helper(&notify_args(kind, ev), &ev.session_id, &dir.join("focus"));
}

/// Called by `kg hook` for every event. Decides whether to notify and does so
/// without blocking (spawn detached). Never panics.
pub fn on_event(ev: &HookEvent) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| on_event_inner(ev)));
}

/// File where a clicked notification asks the TUI to select a session.
pub fn focus_request_path() -> PathBuf {
    state_dir().join("focus")
}

/// Read and delete a pending focus request (session id), if any.
pub fn take_focus_request() -> Option<String> {
    take_from(&focus_request_path())
}

fn take_from(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    let id = content.trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(event: &str, msg: Option<&str>) -> HookEvent {
        HookEvent {
            ts: SystemTime::now(),
            event: event.to_string(),
            session_id: "sess-1".to_string(),
            cwd: Some("/home/u/Projects/my-app".to_string()),
            transcript_path: None,
            message: msg.map(str::to_string),
            notification_type: None,
            agent_id: None,
            agent_type: None,
            tool_name: None,
        }
    }

    const ON: Config = Config { enabled: true, notify_stop: false };
    const ON_STOP: Config = Config { enabled: true, notify_stop: true };
    const OFF: Config = Config { enabled: false, notify_stop: true };

    #[test]
    fn config_from_values() {
        assert_eq!(Config::from_values(None, None), ON);
        assert!(!Config::from_values(Some("0"), None).enabled);
        assert!(Config::from_values(Some("1"), None).enabled);
        assert!(Config::from_values(Some(""), None).enabled);
        assert!(Config::from_values(None, Some("1")).notify_stop);
        assert!(!Config::from_values(None, Some("0")).notify_stop);
    }

    #[test]
    fn classify_notification() {
        let e = ev("Notification", Some("Claude needs your permission to use Bash"));
        assert_eq!(classify(&e, ON), Some(Kind::Permission));
        let e = ev("Notification", Some("Claude is waiting for your input"));
        assert_eq!(classify(&e, ON), Some(Kind::Input));
        let mut e = ev("Notification", None);
        e.notification_type = Some("permission_prompt".into());
        assert_eq!(classify(&e, ON), Some(Kind::Permission));
        e.notification_type = Some("auth_success".into());
        assert_eq!(classify(&e, ON), None);
        for quiet in ["plugin_notification", "agent_completed", "elicitation_complete", "quota_auto_resume_fired"] {
            e.notification_type = Some(quiet.into());
            assert_eq!(classify(&e, ON), None, "{quiet}");
        }
        e.notification_type = Some("idle_prompt".into());
        assert_eq!(classify(&e, ON), Some(Kind::Input));
        assert_eq!(classify(&ev("Notification", Some("x")), OFF), None);
    }

    #[test]
    fn classify_stop_and_others() {
        assert_eq!(classify(&ev("Stop", None), ON), None);
        assert_eq!(classify(&ev("Stop", None), ON_STOP), Some(Kind::Finished));
        assert_eq!(classify(&ev("SubagentStop", None), ON_STOP), None);
        assert_eq!(classify(&ev("PreToolUse", None), ON_STOP), None);
    }

    #[test]
    fn rate_limit() {
        let mut last = HashMap::new();
        assert!(!rate_limited(&last, "sess-1", 100_000));
        last.insert("sess-1".to_string(), 100_000);
        assert!(rate_limited(&last, "sess-1", 100_000));
        assert!(rate_limited(&last, "sess-1", 119_999));
        assert!(!rate_limited(&last, "sess-1", 120_000));
        assert!(!rate_limited(&last, "other", 100_001));
        // future timestamp (clock jump back) still limits
        assert!(rate_limited(&last, "sess-1", 50_000));
    }

    #[test]
    fn active_suppression() {
        let s = Duration::from_secs;
        assert!(suppressed_by_active(Some(("sess-1\n", s(1))), "sess-1"));
        assert!(!suppressed_by_active(Some(("sess-1", s(6))), "sess-1"));
        assert!(!suppressed_by_active(Some(("sess-2", s(0))), "sess-1"));
        assert!(!suppressed_by_active(Some(("  ", s(0))), ""));
        assert!(!suppressed_by_active(None, "sess-1"));
    }

    #[test]
    fn should_notify_combines() {
        let e = ev("Notification", Some("needs permission"));
        let mut last = HashMap::new();
        assert_eq!(should_notify(&e, ON, &last, None, 1_000_000), Some(Kind::Permission));
        assert_eq!(should_notify(&e, OFF, &last, None, 1_000_000), None);
        assert_eq!(should_notify(&e, ON, &last, Some(("sess-1", Duration::from_secs(1))), 1_000_000), None);
        assert_eq!(
            should_notify(&e, ON, &last, Some(("sess-1", Duration::from_secs(10))), 1_000_000),
            Some(Kind::Permission)
        );
        last.insert("sess-1".into(), 990_000);
        assert_eq!(should_notify(&e, ON, &last, None, 1_000_000), None);
        assert_eq!(should_notify(&e, ON, &last, None, 1_010_000), Some(Kind::Permission));
    }

    #[test]
    fn args_permission() {
        let e = ev("Notification", Some("Claude needs your permission to use Bash"));
        let a = notify_args(Kind::Permission, &e);
        assert!(a.contains(&"--app-name=King's Gambit".to_string()));
        assert!(a.contains(&"--urgency=critical".to_string()));
        let dd = a.iter().position(|x| x == "--").unwrap();
        assert_eq!(a.len(), dd + 3);
        assert_eq!(a[dd + 1], "Claude needs permission");
        assert_eq!(a[dd + 2], "my-app: Claude needs your permission to use Bash");
    }

    #[test]
    fn args_input_and_finished() {
        let e = ev("Notification", Some("Claude is waiting for your input"));
        let a = notify_args(Kind::Input, &e);
        assert!(a.contains(&"--urgency=normal".to_string()));
        assert_eq!(a[a.len() - 2], "Claude needs input");
        let a = notify_args(Kind::Finished, &ev("Stop", None));
        assert_eq!(a[a.len() - 2], "Claude finished");
        assert_eq!(a[a.len() - 1], "my-app");
    }

    #[test]
    fn args_untrusted_text_is_argv_only() {
        let evil = "-u low $(rm -rf ~); `id` \"' <b>&";
        let mut e = ev("Notification", Some(evil));
        e.cwd = Some("/tmp/-weird".into());
        let a = notify_args(Kind::Input, &e);
        // Text only after `--`, markup escaped, never in the script.
        let dd = a.iter().position(|x| x == "--").unwrap();
        assert!(a[..dd].iter().all(|x| !x.contains("rm -rf")));
        assert_eq!(a[dd + 2], "-weird: -u low $(rm -rf ~); `id` \"' &lt;b&gt;&amp;");
        assert!(!HELPER_SCRIPT.contains("rm -rf"));
    }

    #[test]
    fn helper_script_is_static_and_matches_title() {
        // The script uses only "$@" and env vars for dynamic data.
        assert!(HELPER_SCRIPT.contains("\"$@\""));
        assert!(HELPER_SCRIPT.contains("$KG_SID") && HELPER_SCRIPT.contains("$KG_FOCUS_FILE"));
        assert!(HELPER_SCRIPT.contains(TITLE_REGEX));
        assert_eq!(TITLE_REGEX, format!("^{}", WINDOW_TITLE.replace('\'', ".")));
    }

    #[test]
    fn long_message_truncated() {
        let long = "ä".repeat(1000);
        let a = notify_args(Kind::Input, &ev("Notification", Some(&long)));
        let body = a.last().unwrap();
        assert!(body.chars().count() <= MAX_MESSAGE_CHARS + 10);
        assert!(body.ends_with('…'));
    }

    #[test]
    fn project_names() {
        assert_eq!(project_name(Some("/a/b/c")), "c");
        assert_eq!(project_name(Some("/a/b/c/")), "c");
        assert_eq!(project_name(Some("/")), "/");
        assert_eq!(project_name(None), "unknown project");
    }

    #[test]
    fn last_roundtrip_and_corruption() {
        assert!(parse_last("garbage{").is_empty());
        assert!(parse_last("[1,2]").is_empty());
        let m = parse_last(r#"{"a": 5, "b": "x", "c": 7}"#);
        assert_eq!(m.len(), 2);
        let mut last = HashMap::new();
        last.insert("new".to_string(), 10_000_000u64);
        last.insert("old".to_string(), 1u64);
        let back = parse_last(&serialize_last(&last, 10_000_000));
        assert_eq!(back.get("new"), Some(&10_000_000));
        assert!(!back.contains_key("old"));
    }

    #[test]
    fn take_from_file() {
        let dir = std::env::temp_dir().join(format!("kg-notify-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("focus");
        assert_eq!(take_from(&p), None);
        std::fs::write(&p, "  sess-9\n").unwrap();
        assert_eq!(take_from(&p).as_deref(), Some("sess-9"));
        assert!(!p.exists());
        std::fs::write(&p, "\n").unwrap();
        assert_eq!(take_from(&p), None);
        assert!(!p.exists());
        let last = dir.join("notify-last.json");
        let mut m = HashMap::new();
        m.insert("s".to_string(), 42_000u64);
        write_last(&last, &m, 42_000);
        assert_eq!(read_last(&last).get("s"), Some(&42_000));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
