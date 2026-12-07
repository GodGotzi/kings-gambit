//! Claude plan limits (what `/usage` shows) via Claude Code's `statusLine` hook.
//!
//! Claude Code runs the configured status line command and pipes a JSON
//! document to it. For claude.ai Pro/Max/Ultra subscribers it contains
//! `rate_limits.five_hour` / `rate_limits.seven_day` with `used_percentage`
//! (0-100) and `resets_at` (unix seconds). `kg statusline` stores those in
//! `<state dir>/usage.json` for the TUI. No credentials are ever read.

use crate::hooks;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const STDIN_CAP: u64 = 1 << 20;
/// An empty payload does not replace a file younger than this.
const KEEP_FRESH: Duration = Duration::from_secs(10 * 60);
const THEN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub used_percentage: f64,
    pub resets_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub five_hour: Option<Limit>,
    pub seven_day: Option<Limit>,
    pub updated: SystemTime,
    pub session_id: Option<String>,
    pub model: Option<String>,
}

pub fn usage_path() -> PathBuf {
    hooks::state_dir().join("usage.json")
}

pub fn load() -> Option<Plan> {
    load_from(&usage_path(), SystemTime::now())
}

fn from_secs(s: f64) -> Option<SystemTime> {
    (s.is_finite() && (0.0..4e12).contains(&s)).then(|| UNIX_EPOCH + Duration::from_secs_f64(s))
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_limit(v: Option<&Value>) -> Option<Limit> {
    let v = v?;
    let pct = v.get("used_percentage")?.as_f64()?;
    let at = from_secs(v.get("resets_at")?.as_f64()?)?;
    pct.is_finite().then_some(Limit {
        used_percentage: pct.clamp(0.0, 100.0),
        resets_at: at,
    })
}

/// Parse either Claude's statusLine payload (`rate_limits.*`) or our own
/// usage.json (windows at top level). `updated` comes from `updated_ms`
/// when present, else `fallback`.
fn parse_plan(v: &Value, fallback: SystemTime) -> Plan {
    let src = v.get("rate_limits").unwrap_or(v);
    let model = v.get("model");
    let model = match model {
        Some(Value::String(s)) => Some(s.clone()),
        Some(m) => ["display_name", "id"]
            .iter()
            .find_map(|k| m.get(*k).and_then(Value::as_str))
            .map(str::to_owned),
        None => None,
    };
    Plan {
        five_hour: parse_limit(src.get("five_hour")),
        seven_day: parse_limit(src.get("seven_day")),
        updated: v
            .get("updated_ms")
            .and_then(Value::as_u64)
            .map(|m| UNIX_EPOCH + Duration::from_millis(m))
            .unwrap_or(fallback),
        session_id: v
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        model,
    }
}

fn drop_expired(plan: &mut Plan, now: SystemTime) {
    for w in [&mut plan.five_hour, &mut plan.seven_day] {
        if w.as_ref().is_some_and(|l| l.resets_at <= now) {
            *w = None;
        }
    }
}

pub fn load_from(path: &Path, now: SystemTime) -> Option<Plan> {
    let text = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if !v.is_object() {
        return None;
    }
    let mut plan = parse_plan(&v, now);
    drop_expired(&mut plan, now);
    Some(plan)
}

// ---------------------------------------------------------------- format

fn fmt_remaining(d: Duration) -> String {
    let m = d.as_secs().div_ceil(60);
    let (days, hours, mins) = (m / 1440, m % 1440 / 60, m % 60);
    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else {
        format!("{mins}m")
    }
}

/// `5h 23% ↻2h10m · 7d 41% ↻3d`; empty when no window is current.
pub fn format_line(plan: &Plan, now: SystemTime) -> String {
    let mut parts = Vec::new();
    for (label, w) in [("5h", &plan.five_hour), ("7d", &plan.seven_day)] {
        if let Some(l) = w
            && let Ok(left) = l.resets_at.duration_since(now)
            && !left.is_zero()
        {
            parts.push(format!(
                "{label} {:.0}% ↻{}",
                l.used_percentage,
                fmt_remaining(left)
            ));
        }
    }
    parts.join(" · ")
}

// ---------------------------------------------------------------- run

fn read_capped(r: &mut impl Read) -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = r.take(STDIN_CAP).read_to_end(&mut buf);
    let _ = std::io::copy(r, &mut std::io::sink());
    buf
}

/// Run `cmd` via `sh -c` with `input` on stdin; its stdout, trimmed. None on
/// failure, timeout or empty output.
fn run_then(cmd: &str, input: &[u8]) -> Option<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let data = input.to_vec();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = stdout.read_to_end(&mut s);
        s
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() < THEN_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    let out = reader.join().ok()?;
    let s = String::from_utf8_lossy(&out).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

/// Core of `kg statusline`, with injectable IO. Stores usage.json (unless the
/// payload has no windows and the file is fresh) and writes one line to `out`.
fn statusline_io(
    input: &[u8],
    then: Option<&str>,
    path: &Path,
    now: SystemTime,
    out: &mut impl Write,
) -> Result<()> {
    let parsed: Option<Value> = serde_json::from_slice(input).ok().filter(Value::is_object);
    let mut current = parsed.as_ref().map(|v| parse_plan(v, now));
    if let Some(p) = &mut current {
        p.updated = now;
        drop_expired(p, now);
    }
    let has_windows = current
        .as_ref()
        .is_some_and(|p| p.five_hour.is_some() || p.seven_day.is_some());

    let plan = if has_windows {
        let p = current.expect("has windows");
        let w = |l: &Option<Limit>| {
            l.as_ref().map(
                |l| json!({"used_percentage": l.used_percentage, "resets_at": secs(l.resets_at)}),
            )
        };
        let mut doc = json!({"updated_ms": ms(now)});
        let o = doc.as_object_mut().expect("object");
        if let Some(x) = w(&p.five_hour) {
            o.insert("five_hour".into(), x);
        }
        if let Some(x) = w(&p.seven_day) {
            o.insert("seven_day".into(), x);
        }
        if let Some(s) = &p.session_id {
            o.insert("session_id".into(), json!(s));
        }
        if let Some(m) = &p.model {
            o.insert("model".into(), json!(m));
        }
        let _ = hooks::write_private(path, doc.to_string().as_bytes());
        Some(p)
    } else {
        // Nothing to learn: keep a recent file, display what it has.
        let prev = load_from(path, now);
        let fresh = prev
            .as_ref()
            .is_some_and(|p| now.duration_since(p.updated).is_ok_and(|a| a < KEEP_FRESH));
        if !fresh && current.is_some() {
            let _ =
                hooks::write_private(path, json!({"updated_ms": ms(now)}).to_string().as_bytes());
        }
        prev
    };

    let ours = plan.map(|p| format_line(&p, now)).unwrap_or_default();
    let theirs = then.and_then(|c| run_then(c, input));
    let line = match (theirs, ours.is_empty()) {
        (Some(t), false) => format!("{t} │ {ours}"),
        (Some(t), true) => t,
        (None, _) => ours,
    };
    if !line.is_empty() {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// `kg statusline [--then CMD]`. Never fails the status bar: errors are ignored.
pub fn run_statusline(then: Option<&str>) -> Result<()> {
    let input = read_capped(&mut std::io::stdin().lock());
    let mut out = std::io::stdout().lock();
    let _ = statusline_io(&input, then, &usage_path(), SystemTime::now(), &mut out);
    let _ = out.flush();
    Ok(())
}

// ---------------------------------------------------------------- install

#[derive(Debug, PartialEq, Eq)]
pub enum StatusInstall {
    Installed,
    AlreadyInstalled,
    KeptExisting(String),
}

/// Split a shell command into (program, rest) for a leading plain, '…' or "…" word.
fn split_program(cmd: &str) -> Option<(String, &str)> {
    let cmd = cmd.trim_start();
    let first = cmd.chars().next()?;
    if first == '\'' {
        let mut prog = String::new();
        let mut rest = &cmd[1..];
        loop {
            let end = rest.find('\'')?;
            prog.push_str(&rest[..end]);
            rest = &rest[end + 1..];
            if let Some(r) = rest.strip_prefix("\\''") {
                prog.push('\'');
                rest = r;
            } else {
                break;
            }
        }
        Some((prog, rest))
    } else if first == '"' {
        let end = cmd[1..].find('"')? + 1;
        Some((cmd[1..end].to_owned(), &cmd[end + 1..]))
    } else {
        let end = cmd.find(char::is_whitespace).unwrap_or(cmd.len());
        Some((cmd[..end].to_owned(), &cmd[end..]))
    }
}

/// kg's own entry: program file name `kg` (or `bin_name`), first arg `statusline`.
/// Returns (program, args after the program).
fn kg_status_command<'a>(cmd: &'a str, bin_name: &str) -> Option<(String, &'a str)> {
    let (prog, rest) = split_program(cmd)?;
    let name = Path::new(&prog).file_name()?.to_str()?;
    if name != "kg" && name != bin_name {
        return None;
    }
    let args = rest.trim();
    let first = args.split_whitespace().next()?;
    (first == "statusline").then_some((prog, args))
}

fn status_entry(root: &Value) -> Option<&Value> {
    root.get("statusLine")
}

fn entry_command(entry: &Value) -> Option<&str> {
    entry.get("command").and_then(Value::as_str)
}

fn is_kg_entry(entry: &Value, bin_name: &str) -> bool {
    entry_command(entry).is_some_and(|c| kg_status_command(c, bin_name).is_some())
}

pub fn install_statusline(settings: &Path, kg_bin: &Path) -> Result<StatusInstall> {
    let existed = fs::symlink_metadata(settings).is_ok();
    let orig = hooks::load_settings(settings)?;
    let mut root = orig.clone().unwrap_or_else(|| json!({}));
    let bin_name = kg_bin
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("kg")
        .to_owned();
    let quoted = hooks::shell_quote(&kg_bin.to_string_lossy());

    let command = match status_entry(&root) {
        None | Some(Value::Null) => format!("{quoted} statusline"),
        Some(e) if is_kg_entry(e, &bin_name) => {
            let (_, args) = kg_status_command(entry_command(e).expect("kg entry"), &bin_name)
                .expect("kg entry");
            format!("{quoted} {args}") // keeps a user's --then chain
        }
        Some(e) => {
            let what = entry_command(e).unwrap_or("<non-command statusLine>");
            return Ok(StatusInstall::KeptExisting(what.to_owned()));
        }
    };
    let obj = root.as_object_mut().expect("checked object");
    match obj.get_mut("statusLine").and_then(Value::as_object_mut) {
        Some(e) => {
            e.insert("type".into(), json!("command"));
            e.insert("command".into(), json!(command));
        }
        None => {
            obj.insert(
                "statusLine".into(),
                json!({"type": "command", "command": command}),
            );
        }
    }
    if orig.as_ref() == Some(&root) {
        return Ok(StatusInstall::AlreadyInstalled);
    }
    let backup = hooks::backup_path(settings);
    if existed && !backup.exists() {
        fs::copy(hooks::real_path(settings), &backup)?;
    }
    hooks::write_settings(settings, &root)?;
    Ok(StatusInstall::Installed)
}

/// Remove kg's statusLine only. True if the file changed.
pub fn uninstall_statusline(settings: &Path) -> Result<bool> {
    let Some(mut root) = hooks::load_settings(settings)? else {
        return Ok(false);
    };
    if !status_entry(&root).is_some_and(|e| is_kg_entry(e, "kg")) {
        return Ok(false);
    }
    let Some(obj) = root.as_object_mut() else {
        bail!("settings is not an object");
    };
    obj.remove("statusLine");
    hooks::write_settings(settings, &root)?;
    Ok(true)
}

pub fn is_installed(settings: &Path) -> bool {
    matches!(hooks::load_settings(settings), Ok(Some(r)) if status_entry(&r).is_some_and(|e| is_kg_entry(e, "kg")))
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmpdir() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "kg-status-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn at(s: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(s)
    }

    const NOW: u64 = 1_700_000_000;

    fn payload(five: bool, seven: bool) -> Vec<u8> {
        let mut rl = serde_json::Map::new();
        if five {
            rl.insert(
                "five_hour".into(),
                json!({"used_percentage": 23.5, "resets_at": NOW + 2 * 3600 + 600}),
            );
        }
        if seven {
            rl.insert(
                "seven_day".into(),
                json!({"used_percentage": 41.2, "resets_at": NOW + 3 * 86400}),
            );
        }
        let mut v =
            json!({"session_id": "abc", "model": {"id": "claude-x", "display_name": "Opus"}});
        if five || seven {
            v["rate_limits"] = Value::Object(rl);
        }
        v.to_string().into_bytes()
    }

    fn run(input: &[u8], then: Option<&str>, path: &Path, now: u64) -> String {
        let mut out = Vec::new();
        statusline_io(input, then, path, at(now), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn parse_full_partial_none_garbage() {
        let v: Value = serde_json::from_slice(&payload(true, true)).unwrap();
        let p = parse_plan(&v, at(NOW));
        assert_eq!(p.five_hour.unwrap().used_percentage, 23.5);
        assert_eq!(p.seven_day.unwrap().resets_at, at(NOW + 3 * 86400));
        assert_eq!(p.model.as_deref(), Some("Opus"));
        assert_eq!(p.session_id.as_deref(), Some("abc"));
        let v: Value = serde_json::from_slice(&payload(true, false)).unwrap();
        let p = parse_plan(&v, at(NOW));
        assert!(p.five_hour.is_some() && p.seven_day.is_none());
        let v: Value = serde_json::from_slice(&payload(false, false)).unwrap();
        let p = parse_plan(&v, at(NOW));
        assert!(p.five_hour.is_none() && p.seven_day.is_none());
        let v = json!({"rate_limits": {"five_hour": {"used_percentage": "x", "resets_at": -5}, "seven_day": 3}});
        let p = parse_plan(&v, at(NOW));
        assert!(p.five_hour.is_none() && p.seven_day.is_none());
    }

    #[test]
    fn garbage_input_prints_nothing_and_writes_nothing() {
        let d = tmpdir();
        let f = d.join("usage.json");
        assert_eq!(run(b"not json", None, &f, NOW), "");
        assert_eq!(run(b"", None, &f, NOW), "");
        assert!(!f.exists());
        assert!(load_from(&f, at(NOW)).is_none());
    }

    #[test]
    fn run_writes_private_file_and_prints_line() {
        let d = tmpdir();
        let f = d.join("sub/usage.json");
        let out = run(&payload(true, true), None, &f, NOW);
        assert_eq!(out, "5h 24% ↻2h10m · 7d 41% ↻3d\n");
        let v: Value = serde_json::from_str(&fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({
                "updated_ms": NOW * 1000,
                "five_hour": {"used_percentage": 23.5, "resets_at": NOW + 7800},
                "seven_day": {"used_percentage": 41.2, "resets_at": NOW + 259200},
                "session_id": "abc",
                "model": "Opus"
            })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&f).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let p = load_from(&f, at(NOW + 10)).unwrap();
        assert_eq!(p.model.as_deref(), Some("Opus"));
        assert_eq!(p.updated, at(NOW));
    }

    #[test]
    fn expired_windows_are_dropped_on_load() {
        let d = tmpdir();
        let f = d.join("usage.json");
        run(&payload(true, true), None, &f, NOW);
        let p = load_from(&f, at(NOW + 8000)).unwrap();
        assert!(p.five_hour.is_none() && p.seven_day.is_some());
        let p = load_from(&f, at(NOW + 4 * 86400)).unwrap();
        assert!(p.five_hour.is_none() && p.seven_day.is_none());
        assert_eq!(format_line(&p, at(NOW + 4 * 86400)), "");
    }

    #[test]
    fn empty_payload_keeps_fresh_file() {
        let d = tmpdir();
        let f = d.join("usage.json");
        run(&payload(true, true), None, &f, NOW);
        let before = fs::read_to_string(&f).unwrap();
        let out = run(&payload(false, false), None, &f, NOW + 300);
        assert_eq!(fs::read_to_string(&f).unwrap(), before);
        assert!(out.starts_with("5h 24%"), "{out}");
        // Older than 10 minutes: the (empty) payload is recorded.
        run(&payload(false, false), None, &f, NOW + 700);
        let p = load_from(&f, at(NOW + 700)).unwrap();
        assert!(p.five_hour.is_none() && p.seven_day.is_none());
    }

    #[test]
    fn then_command_goes_first_and_gets_stdin() {
        let d = tmpdir();
        let f = d.join("usage.json");
        let out = run(&payload(true, false), Some("grep -o Opus"), &f, NOW);
        assert_eq!(out, "Opus │ 5h 24% ↻2h10m\n");
        let out = run(&payload(true, false), Some("exit 3"), &f, NOW);
        assert_eq!(out, "5h 24% ↻2h10m\n");
        let out = run(
            &payload(false, false),
            Some("echo hi"),
            &d.join("none.json"),
            NOW,
        );
        assert_eq!(out, "hi\n");
    }

    #[test]
    fn format_lines() {
        let l = |p: f64, s: u64| {
            Some(Limit {
                used_percentage: p,
                resets_at: at(s),
            })
        };
        let mut p = Plan {
            five_hour: l(23.0, NOW + 7800),
            seven_day: l(41.0, NOW + 3 * 86400),
            updated: at(NOW),
            session_id: None,
            model: None,
        };
        assert_eq!(format_line(&p, at(NOW)), "5h 23% ↻2h10m · 7d 41% ↻3d");
        p.five_hour = l(100.0, NOW + 90);
        p.seven_day = l(5.0, NOW + 86400 + 3 * 3600);
        assert_eq!(format_line(&p, at(NOW)), "5h 100% ↻2m · 7d 5% ↻1d3h");
        p.five_hour = None;
        assert_eq!(format_line(&p, at(NOW)), "7d 5% ↻1d3h");
        p.seven_day = None;
        assert_eq!(format_line(&p, at(NOW)), "");
    }

    fn read_json(p: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }

    #[test]
    fn install_uninstall_idempotent() {
        let d = tmpdir();
        let s = d.join("settings.json");
        let bin = Path::new("/opt/my tools/kg");
        fs::write(&s, r#"{"model":"opus","hooks":{"Stop":[]}}"#).unwrap();
        assert!(!is_installed(&s));
        assert_eq!(
            install_statusline(&s, bin).unwrap(),
            StatusInstall::Installed
        );
        assert!(is_installed(&s));
        let v = read_json(&s);
        assert_eq!(v["statusLine"]["type"], "command");
        assert_eq!(v["statusLine"]["command"], "'/opt/my tools/kg' statusline");
        assert_eq!(v["model"], "opus");
        assert!(hooks::backup_path(&s).exists());
        assert_eq!(
            install_statusline(&s, bin).unwrap(),
            StatusInstall::AlreadyInstalled
        );
        assert!(uninstall_statusline(&s).unwrap());
        assert!(read_json(&s).get("statusLine").is_none());
        assert_eq!(read_json(&s)["model"], "opus");
        assert!(!uninstall_statusline(&s).unwrap());
    }

    #[test]
    fn install_into_missing_file_and_path_update_keeps_chain() {
        let d = tmpdir();
        let s = d.join("settings.json");
        install_statusline(&s, Path::new("/a/kg")).unwrap();
        assert_eq!(read_json(&s)["statusLine"]["command"], "/a/kg statusline");
        fs::write(
            &s,
            r#"{"statusLine":{"type":"command","command":"/old/kg statusline --then 'ccline'","padding":1}}"#,
        )
        .unwrap();
        assert_eq!(
            install_statusline(&s, Path::new("/new/kg")).unwrap(),
            StatusInstall::Installed
        );
        let v = read_json(&s);
        assert_eq!(
            v["statusLine"]["command"],
            "/new/kg statusline --then 'ccline'"
        );
        assert_eq!(v["statusLine"]["padding"], 1);
    }

    #[test]
    fn existing_foreign_statusline_is_kept() {
        let d = tmpdir();
        let s = d.join("settings.json");
        let text = r#"{"statusLine":{"type":"command","command":"~/bin/mine.sh"}}"#;
        fs::write(&s, text).unwrap();
        assert_eq!(
            install_statusline(&s, Path::new("/a/kg")).unwrap(),
            StatusInstall::KeptExisting("~/bin/mine.sh".into())
        );
        assert_eq!(fs::read_to_string(&s).unwrap(), text);
        assert!(!is_installed(&s));
        assert!(!uninstall_statusline(&s).unwrap());
        assert_eq!(fs::read_to_string(&s).unwrap(), text);
        // A non-kg tool that merely has a statusline subcommand is foreign too.
        fs::write(
            &s,
            r#"{"statusLine":{"type":"command","command":"ccusage statusline"}}"#,
        )
        .unwrap();
        assert!(matches!(
            install_statusline(&s, Path::new("/a/kg")).unwrap(),
            StatusInstall::KeptExisting(_)
        ));
    }

    #[test]
    fn invalid_json_untouched() {
        let d = tmpdir();
        let s = d.join("settings.json");
        fs::write(&s, "{ nope").unwrap();
        assert!(install_statusline(&s, Path::new("/a/kg")).is_err());
        assert!(uninstall_statusline(&s).is_err());
        assert_eq!(fs::read_to_string(&s).unwrap(), "{ nope");
    }

    #[test]
    fn kg_command_detection() {
        assert!(kg_status_command("/x/kg statusline", "kg").is_some());
        assert!(kg_status_command("'/x y/kg' statusline --then 'a b'", "kg").is_some());
        assert!(kg_status_command("\"/x y/kg\" statusline", "kg").is_some());
        assert!(kg_status_command("/x/kg hook", "kg").is_none());
        assert!(kg_status_command("/x/kg statuslines", "kg").is_none());
        assert!(kg_status_command("/x/other statusline", "kg").is_none());
        assert!(kg_status_command("/x/kg-dev statusline", "kg-dev").is_some());
    }
}
