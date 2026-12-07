//! `kg run` (a command in a kg shell pane, approved and answered by the user in kg) and
//! `kg shell list / tail` (read the shells the user shared, see `shelllog`).

use crate::shelllog::{self, ShellInfo};
use anyhow::Result;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often logs are polled for new output.
const POLL: Duration = Duration::from_millis(200);
/// `kg shell tail -f` stops this long after an ended shell's last output.
const FOLLOW_IDLE: Duration = Duration::from_secs(1);

/// `argv` as one shell-quoted line.
pub fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| crate::hooks::shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- log follower

/// Reads what is appended to a shell log, across rotations (`<name>.log` is renamed to
/// `<name>.log.1` and a new one started).
pub struct LogFollower {
    path: PathBuf,
    offset: u64,
    id: Option<u64>,
}

#[cfg(unix)]
fn file_id(md: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(md.ino())
}

#[cfg(not(unix))]
fn file_id(_: &std::fs::Metadata) -> Option<u64> {
    None
}

fn copy_from(f: &mut File, offset: u64, out: &mut Vec<u8>) -> io::Result<u64> {
    f.seek(SeekFrom::Start(offset))?;
    let n = f.read_to_end(out)?;
    Ok(n as u64)
}

impl LogFollower {
    /// Follow from the start of the log (it may not exist yet).
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn new(path: PathBuf) -> Self {
        LogFollower {
            path,
            offset: 0,
            id: None,
        }
    }

    /// Follow only what is written from now on.
    pub fn at_end(path: PathBuf) -> Self {
        let md = std::fs::metadata(&path).ok();
        LogFollower {
            offset: md.as_ref().map_or(0, |m| m.len()),
            id: md.as_ref().and_then(file_id),
            path,
        }
    }

    /// New bytes since the last call.
    pub fn read_new(&mut self) -> Vec<u8> {
        let mut buf = Vec::new();
        let Ok(mut f) = File::open(&self.path) else {
            return buf;
        };
        let Ok(md) = f.metadata() else {
            return buf;
        };
        let id = file_id(&md);
        let replaced = self.id.is_some() && id.is_some() && id != self.id;
        if md.len() < self.offset || replaced {
            // Rotated: the rest of what we were reading is now in `.log.1`.
            let old = self.path.with_extension("log.1");
            if let Ok(mut o) = File::open(&old)
                && let Ok(omd) = o.metadata()
                && (self.id.is_none() || file_id(&omd) == self.id)
                && omd.len() >= self.offset
            {
                let _ = copy_from(&mut o, self.offset, &mut buf);
            }
            self.offset = 0;
        }
        self.id = id;
        if let Ok(n) = copy_from(&mut f, self.offset, &mut buf) {
            self.offset += n;
        }
        buf
    }
}

/// Split off the longest valid UTF-8 prefix of `pending` (an incomplete character at the
/// end stays for the next chunk; invalid bytes become U+FFFD).
fn take_utf8(pending: &mut Vec<u8>) -> String {
    let keep = match std::str::from_utf8(pending) {
        Ok(_) => 0,
        Err(e) if e.error_len().is_none() => pending.len() - e.valid_up_to(),
        Err(_) => {
            // Invalid in the middle: find an incomplete tail, if any, after the last error.
            let mut keep = 0;
            for k in 1..=3.min(pending.len()) {
                let tail = &pending[pending.len() - k..];
                if tail[0] & 0xC0 == 0xC0 && std::str::from_utf8(tail).is_err() {
                    keep = k;
                    break;
                }
            }
            keep
        }
    };
    let rest = pending.split_off(pending.len() - keep);
    let text = String::from_utf8_lossy(pending).into_owned();
    *pending = rest;
    text
}

// ---------------------------------------------------------------- kg run

pub struct RunOpts {
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub session: Option<String>,
    pub timeout: Option<Duration>,
}

fn env_session() -> Option<String> {
    std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// `kg run [--timeout SECS] [--cwd DIR] -- CMD...`; returns the exit code.
pub fn run(argv: Vec<String>, cwd: Option<PathBuf>, timeout: Option<f64>) -> Result<i32> {
    let here = std::env::current_dir()?;
    let cwd = match cwd {
        Some(d) if d.is_absolute() => d,
        Some(d) => here.join(d),
        None => here,
    };
    if !cwd.is_dir() {
        anyhow::bail!("{} is not a directory", cwd.display());
    }
    let opts = RunOpts {
        argv,
        cwd,
        session: env_session(),
        timeout: timeout
            .filter(|t| t.is_finite() && *t > 0.0)
            .map(|t| Duration::from_secs_f64(t.min(1e9))),
    };
    run_platform(&opts)
}

#[cfg(unix)]
fn run_platform(opts: &RunOpts) -> Result<i32> {
    let code = run_at(
        &crate::ipc::socket_path(),
        &shelllog::dir(),
        opts,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    );
    let _ = io::stdout().flush();
    Ok(code)
}

#[cfg(not(unix))]
fn run_platform(opts: &RunOpts) -> Result<i32> {
    let _ = (&opts.argv, &opts.cwd, &opts.session, opts.timeout);
    eprintln!("kg run: not supported on this platform");
    Ok(1)
}

/// Pass new log output to `out` until a short quiet spell (output written just before the
/// process ended may still be on its way into the log).
#[cfg(unix)]
fn drain(f: &mut LogFollower, out: &mut dyn Write) {
    for _ in 0..10 {
        let new = f.read_new();
        let _ = out.write_all(&new);
        let _ = out.flush();
        if new.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Core of `kg run` against the TUI on `sock`, reading shell logs from `logdir`.
#[cfg(unix)]
pub fn run_at(
    sock: &Path,
    logdir: &Path,
    opts: &RunOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    use crate::ipc::{Client, Reply, Request};
    use crate::sudo::is_timeout;

    let cmd = display_argv(&opts.argv);
    let Ok(mut client) = Client::connect_to(sock) else {
        let _ = writeln!(
            err,
            "kg: kg is not running, so nobody can approve `{cmd}`; ask the user to start kg (or to run the command themselves)"
        );
        return 1;
    };
    let req = Request::Run {
        argv: opts.argv.clone(),
        cwd: opts.cwd.clone(),
        session: opts.session.clone(),
    };
    if let Err(e) = client.send(&req) {
        let _ = writeln!(err, "kg: could not reach kg: {e}");
        return 1;
    }
    let deadline = opts.timeout.map(|t| Instant::now() + t);
    let left = || deadline.map(|d| d.saturating_duration_since(Instant::now()));

    // Wait for the user's approval.
    let shell = loop {
        if left().is_some_and(|l| l.is_zero()) {
            let _ = writeln!(
                err,
                "kg: timed out waiting for approval in kg; nothing was run"
            );
            return 124;
        }
        match client.recv(left()) {
            Ok(Some(Reply::Started { shell })) => break shell,
            Ok(Some(Reply::Denied(reason))) => {
                let why = if reason.trim().is_empty() {
                    String::new()
                } else {
                    format!(" ({})", reason.trim())
                };
                let _ = writeln!(err, "kg: the user denied running {cmd}{why}");
                return 126;
            }
            Ok(Some(Reply::Exit { code })) => return code,
            Ok(Some(Reply::Secret(mut s))) => crate::ipc::wipe(&mut s),
            Ok(None) => {
                let _ = writeln!(err, "kg: kg closed before the command was approved");
                return 125;
            }
            Err(e) if is_timeout(&e) => continue,
            Err(e) => {
                let _ = writeln!(err, "kg: lost the connection to kg: {e}");
                return 125;
            }
        }
    };
    let _ = writeln!(
        err,
        "kg: running in shell {shell} (approve/answer prompts in kg)"
    );
    let _ = err.flush();

    let mut log = LogFollower::new(shelllog::log_path_in(logdir, &shell));
    loop {
        let new = log.read_new();
        if !new.is_empty() {
            let _ = out.write_all(&new);
            let _ = out.flush();
        }
        let wait = match left() {
            Some(l) if l.is_zero() => {
                let _ = writeln!(
                    err,
                    "kg: still running in shell {shell}; follow it with: kg shell tail {shell} -f"
                );
                return 124;
            }
            Some(l) => l.min(POLL),
            None => POLL,
        };
        match client.recv(Some(wait)) {
            Err(e) if is_timeout(&e) => {}
            Ok(Some(Reply::Exit { code })) => {
                drain(&mut log, out);
                return code;
            }
            Ok(Some(Reply::Denied(_))) => {
                drain(&mut log, out);
                let _ = writeln!(err, "kg: the command in shell {shell} was stopped in kg");
                return 125;
            }
            Ok(Some(Reply::Secret(mut s))) => crate::ipc::wipe(&mut s),
            Ok(Some(Reply::Started { .. })) => {}
            Ok(None) | Err(_) => {
                drain(&mut log, out);
                let _ = writeln!(
                    err,
                    "kg: kg exited before the command in shell {shell} finished"
                );
                return 125;
            }
        }
    }
}

// ---------------------------------------------------------------- kg shell

fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn info_json(s: &ShellInfo) -> Value {
    let m = &s.meta;
    json!({
        "name": m.name,
        "title": m.title,
        "argv": m.argv,
        "command": if m.argv.is_empty() { Value::Null } else { json!(display_argv(&m.argv)) },
        "cwd": m.cwd,
        "started_ms": ms(m.started),
        "exit": m.exit,
        "running": m.exit.is_none(),
        "session": m.session,
        "last_write_ms": ms(s.mtime),
        "size": s.size,
        "log": s.log.to_string_lossy(),
    })
}

fn state_word(s: &ShellInfo) -> String {
    match s.meta.exit {
        Some(c) => format!("exit {c}"),
        None => "running".into(),
    }
}

fn list_to(dir: &Path, json: bool, out: &mut dyn Write) -> io::Result<()> {
    let all = shelllog::list_in(dir);
    if json {
        let v: Vec<Value> = all.iter().map(info_json).collect();
        return writeln!(out, "{}", Value::Array(v));
    }
    if all.is_empty() {
        return writeln!(
            out,
            "no shared shells (in kg, share a shell pane; `kg run` shells are shared too)"
        );
    }
    let w = all
        .iter()
        .map(|s| s.meta.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    writeln!(out, "{:<w$}  {:<9}  {:>5}  TITLE", "NAME", "STATE", "LAST")?;
    for s in &all {
        let title = if s.meta.title.is_empty() {
            display_argv(&s.meta.argv)
        } else {
            s.meta.title.clone()
        };
        let mut line = format!(
            "{:<w$}  {:<9}  {:>5}  {}",
            s.meta.name,
            state_word(s),
            crate::discovery::ago(s.mtime),
            title
        );
        if !s.meta.cwd.is_empty() {
            line.push_str(&format!(
                "  ({})",
                crate::discovery::short_path(&s.meta.cwd)
            ));
        }
        if let Some(sess) = &s.meta.session {
            let short: String = sess.chars().take(8).collect();
            line.push_str(&format!("  [session {short}]"));
        }
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// `kg shell list [--json]`.
pub fn shell_list(json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    match list_to(&shelllog::dir(), json, &mut out) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => Ok(r?),
    }
}

pub struct TailOpts {
    pub lines: usize,
    pub follow: bool,
    pub json: bool,
}

/// When to stop following: the shell ended and was quiet for `FOLLOW_IDLE`.
struct FollowLimits {
    poll: Duration,
    idle: Duration,
    /// Stop regardless after this long (tests); `None` = until the shell ends.
    max: Option<Duration>,
}

fn tail_to(
    dir: &Path,
    name: Option<&str>,
    opts: &TailOpts,
    limits: &FollowLimits,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let info = shelllog::find_in(dir, name).map_err(anyhow::Error::msg)?;
    let name = info.meta.name.clone();
    let text = shelllog::tail_lines(&info.log, opts.lines);
    let mut follower = LogFollower::at_end(info.log.clone());
    if opts.json {
        let mut v = info_json(&info);
        v["text"] = json!(text);
        writeln!(out, "{v}")?;
    } else {
        out.write_all(text.as_bytes())?;
    }
    out.flush()?;
    let mut exit = info.meta.exit;
    if opts.follow {
        let start = Instant::now();
        let mut quiet_since = Instant::now();
        let mut pending = Vec::new();
        loop {
            let new = follower.read_new();
            if !new.is_empty() {
                quiet_since = Instant::now();
                if opts.json {
                    pending.extend_from_slice(&new);
                    let chunk = take_utf8(&mut pending);
                    if !chunk.is_empty() {
                        writeln!(out, "{}", json!({"name": name, "text": chunk}))?;
                    }
                } else {
                    out.write_all(&new)?;
                }
                out.flush()?;
            }
            exit = shelllog::read_meta_in(dir, &name).map_or(exit, |m| m.exit);
            if exit.is_some() && quiet_since.elapsed() >= limits.idle {
                break;
            }
            if limits.max.is_some_and(|m| start.elapsed() >= m) {
                break;
            }
            std::thread::sleep(limits.poll);
        }
        if opts.json && !pending.is_empty() {
            let chunk = String::from_utf8_lossy(&pending).into_owned();
            writeln!(out, "{}", json!({"name": name, "text": chunk}))?;
        }
    }
    match (exit, opts.json) {
        (Some(code), true) if opts.follow => {
            writeln!(out, "{}", json!({"name": name, "exit": code}))?
        }
        (Some(code), false) => writeln!(err, "kg: shell {name} exited with code {code}")?,
        (None, false) if !opts.follow => writeln!(
            err,
            "kg: shell {name} is still running (follow it with: kg shell tail {name} -f)"
        )?,
        _ => {}
    }
    Ok(())
}

/// `kg shell tail [NAME] [-n N] [-f] [--json]`.
pub fn shell_tail(name: Option<&str>, opts: &TailOpts) -> Result<()> {
    let limits = FollowLimits {
        poll: POLL,
        idle: FOLLOW_IDLE,
        max: None,
    };
    let r = tail_to(
        &shelllog::dir(),
        name,
        opts,
        &limits,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    );
    match r {
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        r => r,
    }
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shelllog::{LogWriter, MAX_LOG_BYTES, Meta, write_meta_in};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tmpdir(tag: &str) -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "kg-shellcmd-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn meta(name: &str, exit: Option<i32>) -> Meta {
        Meta {
            name: name.into(),
            title: "sudo pacman -Syu".into(),
            argv: vec!["sudo".into(), "pacman".into(), "-Syu".into()],
            cwd: "/tmp".into(),
            started: UNIX_EPOCH + Duration::from_secs(5),
            exit,
            session: Some("abcdef1234".into()),
        }
    }

    #[test]
    fn argv_display() {
        let a = |v: &[&str]| display_argv(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["sudo", "pacman", "-Syu"]), "sudo pacman -Syu");
        assert_eq!(a(&["echo", "a b", "it's"]), r"echo 'a b' 'it'\''s'");
        assert_eq!(a(&["x", ""]), "x ''");
    }

    #[test]
    fn follower_reads_appends_and_survives_rotation() {
        let d = tmpdir("follow");
        let path = shelllog::log_path_in(&d, "run-1");
        let mut f = LogFollower::new(path.clone());
        assert!(f.read_new().is_empty(), "missing log is fine");
        let mut w = LogWriter::create_in(&d, "run-1").unwrap();
        w.write_raw(b"\x1b[1mone\x1b[0m\r\n").unwrap();
        assert_eq!(f.read_new(), b"one\n");
        assert!(f.read_new().is_empty());
        w.write_plain(b"two\n").unwrap();
        // This write rotates: "two\n" + the big block stay in .log.1, "three" starts anew.
        let big = vec![b'a'; MAX_LOG_BYTES as usize - 10];
        w.write_plain(&big).unwrap();
        w.write_plain(b"\nthree\n").unwrap();
        assert!(d.join("run-1.log.1").exists());
        let got = f.read_new();
        assert_eq!(got.len(), 4 + big.len() + 7);
        assert!(got.starts_with(b"two\naaa"));
        assert!(got.ends_with(b"a\nthree\n"));
        w.write_plain(b"four\n").unwrap();
        assert_eq!(f.read_new(), b"four\n");

        // Rotation where the new file already outgrew the old offset (inode check).
        #[cfg(unix)]
        {
            let p2 = shelllog::log_path_in(&d, "x");
            std::fs::write(&p2, b"12345").unwrap();
            let mut f2 = LogFollower::new(p2.clone());
            assert_eq!(f2.read_new(), b"12345");
            std::fs::rename(&p2, d.join("x.log.1")).unwrap();
            std::fs::OpenOptions::new()
                .append(true)
                .open(d.join("x.log.1"))
                .unwrap()
                .write_all(b"678")
                .unwrap();
            std::fs::write(&p2, b"abcdefghij").unwrap();
            assert_eq!(f2.read_new(), b"678abcdefghij");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn follower_at_end_skips_existing() {
        let d = tmpdir("atend");
        let p = d.join("s.log");
        std::fs::write(&p, "old\n").unwrap();
        let mut f = LogFollower::at_end(p.clone());
        assert!(f.read_new().is_empty());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&p)
            .unwrap()
            .write_all(b"new\n")
            .unwrap();
        assert_eq!(f.read_new(), b"new\n");
    }

    #[test]
    fn utf8_chunks() {
        let mut p = "aé".as_bytes().to_vec();
        let last = p.pop().unwrap();
        assert_eq!(take_utf8(&mut p), "a");
        assert_eq!(p.len(), 1);
        p.push(last);
        p.extend_from_slice(b"b");
        assert_eq!(take_utf8(&mut p), "éb");
        assert!(p.is_empty());
        let mut p = vec![b'x', 0xff, b'y', 0xc3];
        assert_eq!(take_utf8(&mut p), "x\u{fffd}y");
        assert_eq!(p, vec![0xc3]);
    }

    #[test]
    fn list_and_tail() {
        let d = tmpdir("list");
        let mut out = Vec::new();
        list_to(&d, false, &mut out).unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .starts_with("no shared shells")
        );
        let mut w = LogWriter::create_in(&d, "run-1").unwrap();
        w.write_plain(b"l1\nl2\nl3\n").unwrap();
        write_meta_in(&d, &meta("run-1", Some(3))).unwrap();
        let mut w2 = LogWriter::create_in(&d, "shell-2").unwrap();
        w2.write_plain(b"$ ls\n").unwrap();

        let mut out = Vec::new();
        list_to(&d, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("run-1") && text.contains("exit 3"), "{text}");
        assert!(text.contains("sudo pacman -Syu") && text.contains("[session abcdef12]"));
        assert!(text.contains("shell-2") && text.contains("running"));

        let mut out = Vec::new();
        list_to(&d, true, &mut out).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        let run = v
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "run-1")
            .unwrap();
        assert_eq!(run["exit"], 3);
        assert_eq!(run["command"], "sudo pacman -Syu");
        assert_eq!(run["session"], "abcdef1234");
        assert_eq!(run["running"], false);

        let limits = FollowLimits {
            poll: Duration::from_millis(20),
            idle: Duration::from_millis(100),
            max: Some(Duration::from_secs(5)),
        };
        let opts = |lines, follow, json| TailOpts {
            lines,
            follow,
            json,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        tail_to(
            &d,
            Some("run"),
            &opts(2, false, false),
            &limits,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out), "l2\nl3\n");
        assert_eq!(
            String::from_utf8_lossy(&err),
            "kg: shell run-1 exited with code 3\n"
        );

        let (mut out, mut err) = (Vec::new(), Vec::new());
        tail_to(
            &d,
            Some("run-1"),
            &opts(0, false, true),
            &limits,
            &mut out,
            &mut err,
        )
        .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["text"], "l1\nl2\nl3\n");
        assert_eq!(v["exit"], 3);

        assert!(
            tail_to(
                &d,
                Some("nope"),
                &opts(5, false, false),
                &limits,
                &mut out,
                &mut err
            )
            .is_err()
        );

        // Still running, no -f: a hint on stderr.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        tail_to(
            &d,
            Some("shell"),
            &opts(5, false, false),
            &limits,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&out), "$ ls\n");
        assert!(String::from_utf8_lossy(&err).contains("still running"));
    }

    #[test]
    fn tail_follow_until_exit() {
        let d = tmpdir("tailf");
        let mut w = LogWriter::create_in(&d, "run-2").unwrap();
        w.write_plain(b"start\n").unwrap();
        write_meta_in(&d, &meta("run-2", None)).unwrap();
        let d2 = d.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            w.write_raw("more é\r\n".as_bytes()).unwrap();
            std::thread::sleep(Duration::from_millis(100));
            write_meta_in(&d2, &meta("run-2", Some(0))).unwrap();
        });
        let limits = FollowLimits {
            poll: Duration::from_millis(20),
            idle: Duration::from_millis(300),
            max: Some(Duration::from_secs(10)),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let t = Instant::now();
        let opts = TailOpts {
            lines: 10,
            follow: true,
            json: false,
        };
        tail_to(&d, None, &opts, &limits, &mut out, &mut err).unwrap();
        writer.join().unwrap();
        assert!(t.elapsed() < Duration::from_secs(5), "stopped after exit");
        assert_eq!(String::from_utf8_lossy(&out), "start\nmore é\n");
        assert_eq!(
            String::from_utf8_lossy(&err),
            "kg: shell run-2 exited with code 0\n"
        );

        // JSON lines.
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let opts = TailOpts {
            lines: 1,
            follow: true,
            json: true,
        };
        tail_to(&d, Some("run-2"), &opts, &limits, &mut out, &mut err).unwrap();
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["text"], "more é\n");
        assert_eq!(lines.last().unwrap()["exit"], 0);
        assert!(err.is_empty());
    }
}

#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use crate::ipc::{Reply, Request, Server};
    use crate::shelllog::LogWriter;
    use std::sync::mpsc;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kg-run-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn opts(timeout: Option<Duration>) -> RunOpts {
        RunOpts {
            argv: vec!["sudo".into(), "make install".into()],
            cwd: "/tmp".into(),
            session: Some("s1".into()),
            timeout,
        }
    }

    #[test]
    fn run_end_to_end_with_fake_tui() {
        let d = tmpdir("e2e");
        let sock = d.join("kg.sock");
        let logs = d.join("shells");
        let (tx, rx) = mpsc::channel();
        let server = Server::start_at(sock.clone(), tx).unwrap();
        let logs2 = logs.clone();
        let tui = std::thread::spawn(move || {
            // 1: approved, prints output, exits 3.
            let mut inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(
                inc.request,
                Request::Run {
                    argv: vec!["sudo".into(), "make install".into()],
                    cwd: "/tmp".into(),
                    session: Some("s1".into()),
                }
            );
            let mut w = LogWriter::create_in(&logs2, "run-1").unwrap();
            w.write_raw(b"[sudo] password for al: \r\n").unwrap();
            inc.conn
                .reply(&Reply::Started {
                    shell: "run-1".into(),
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            w.write_raw(b"\x1b[32minstalled\x1b[0m\r\n").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            w.write_raw(b"bye\r\n").unwrap();
            inc.conn.reply(&Reply::Exit { code: 3 }).unwrap();
            drop(inc);
            // 2: denied.
            let mut inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            inc.conn.reply(&Reply::Denied(String::new())).unwrap();
            // 3: started, then kg quits.
            let mut inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            inc.conn
                .reply(&Reply::Started {
                    shell: "run-2".into(),
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(100));
            drop(inc);
            // 4: started, never ends (client times out).
            let mut inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            inc.conn
                .reply(&Reply::Started {
                    shell: "run-3".into(),
                })
                .unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            // 5: never approved (client times out).
            let _inc = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            std::thread::sleep(Duration::from_millis(1000));
        });

        let run = |t| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_at(&sock, &logs, &opts(t), &mut out, &mut err);
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };
        let (code, out, err) = run(None);
        assert_eq!(code, 3);
        assert_eq!(out, "[sudo] password for al: \ninstalled\nbye\n");
        assert_eq!(
            err,
            "kg: running in shell run-1 (approve/answer prompts in kg)\n"
        );
        let (code, out, err) = run(None);
        assert_eq!((code, out.as_str()), (126, ""));
        assert_eq!(err, "kg: the user denied running sudo 'make install'\n");
        let (code, _, err) = run(None);
        assert_eq!(code, 125);
        assert!(err.contains("kg exited before"), "{err}");
        let (code, _, err) = run(Some(Duration::from_millis(500)));
        assert_eq!(code, 124);
        assert!(
            err.ends_with(
                "kg: still running in shell run-3; follow it with: kg shell tail run-3 -f\n"
            ),
            "{err}"
        );
        let (code, _, err) = run(Some(Duration::from_millis(300)));
        assert_eq!(code, 124);
        assert!(err.contains("waiting for approval"), "{err}");
        tui.join().unwrap();
        drop(server);

        let (code, _, err) = run(None);
        assert_eq!(code, 1);
        assert!(err.contains("kg is not running"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
