//! Output logs of *shared* shell panes, so Claude can read what happened in them
//! (`kg shell tail`). Only terminal output is written, never keystrokes; password
//! prompts do not echo, so passwords never reach a log.
//!
//! Layout under `state_dir()/shells/` (dir 0700, files 0600):
//! - `<name>.log`: ANSI-stripped output, rotated to `<name>.log.1` above `MAX_LOG_BYTES`;
//! - `<name>.json`: [`Meta`] (title, command, cwd, start, exit code, asking session).

use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// Logs of shells not touched for this long are removed by [`prune`].
pub const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn dir() -> PathBuf {
    crate::hooks::state_dir().join("shells")
}

/// A safe file name: `[A-Za-z0-9_-]`, anything else becomes `-`.
pub fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if s.is_empty() { "shell".into() } else { s }
}

pub fn log_path_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.log", sanitize(name)))
}

#[allow(dead_code)] // part of the log API; only tests use it directly
pub fn log_path(name: &str) -> PathBuf {
    log_path_in(&dir(), name)
}

fn meta_path_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize(name)))
}

// ---------------------------------------------------------------- ANSI stripping

#[derive(Default, Clone, Copy, PartialEq, Debug)]
enum St {
    #[default]
    Text,
    Esc,
    /// ESC followed by an intermediate byte (e.g. `ESC ( B`): skip one more byte.
    EscInter,
    Csi,
    /// OSC / DCS / APC / PM / SOS string: ends at BEL or `ESC \`.
    Str,
    StrEsc,
    Cr,
}

/// Turns a raw terminal byte stream into plain text: drops escape sequences and control
/// characters, keeps `\n` and `\t`, and turns `\r\n` into `\n`. A lone `\r` (progress
/// bars redrawing a line) starts a new line, so the last state of a line is kept.
#[derive(Default)]
pub struct AnsiStripper {
    st: St,
}

impl AnsiStripper {
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) {
        for &b in input {
            self.st = match (self.st, b) {
                (St::Cr, b'\n') => {
                    out.push(b'\n');
                    St::Text
                }
                (St::Cr, _) => {
                    out.push(b'\n');
                    self.text(b, out)
                }
                (St::Text, _) => self.text(b, out),
                (St::Esc, b'[') => St::Csi,
                (St::Esc, b']' | b'P' | b'_' | b'^' | b'X') => St::Str,
                (St::Esc, 0x20..=0x2f) => St::EscInter,
                (St::Esc, _) | (St::EscInter, _) => St::Text,
                (St::Csi, 0x40..=0x7e) => St::Text,
                (St::Csi, _) => St::Csi,
                (St::Str, 0x07) => St::Text,
                (St::Str, 0x1b) => St::StrEsc,
                (St::Str, _) => St::Str,
                (St::StrEsc, b'\\') => St::Text,
                (St::StrEsc, _) => St::Str,
            };
        }
    }

    fn text(&mut self, b: u8, out: &mut Vec<u8>) -> St {
        match b {
            0x1b => St::Esc,
            b'\r' => St::Cr,
            b'\n' | b'\t' => {
                out.push(b);
                St::Text
            }
            0x00..=0x1f | 0x7f => St::Text,
            _ => {
                out.push(b);
                St::Text
            }
        }
    }
}

/// Strip a whole buffer at once.
#[cfg(test)]
pub fn strip(input: &[u8]) -> String {
    let mut out = Vec::new();
    AnsiStripper::default().feed(input, &mut out);
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- writer

/// Appends stripped output to a shell's log, rotating it above `MAX_LOG_BYTES`.
pub struct LogWriter {
    path: PathBuf,
    file: File,
    len: u64,
    stripper: AnsiStripper,
    buf: Vec<u8>,
}

impl LogWriter {
    pub fn create(name: &str) -> io::Result<LogWriter> {
        Self::create_in(&dir(), name)
    }

    pub fn create_in(dir: &Path, name: &str) -> io::Result<LogWriter> {
        crate::hooks::ensure_private_dir(dir)?;
        let path = log_path_in(dir, name);
        let file = crate::hooks::open_private(OpenOptions::new().create(true).append(true), &path)?;
        let len = file.metadata()?.len();
        Ok(LogWriter {
            path,
            file,
            len,
            stripper: AnsiStripper::default(),
            buf: Vec::new(),
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Raw terminal output (escape sequences are removed here).
    pub fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.buf.clear();
        self.stripper.feed(bytes, &mut self.buf);
        let buf = std::mem::take(&mut self.buf);
        let r = self.write_plain(&buf);
        self.buf = buf;
        r
    }

    /// Already plain text, e.g. the current screen when sharing starts.
    pub fn write_plain(&mut self, text: &[u8]) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.len + text.len() as u64 > MAX_LOG_BYTES {
            self.file.flush()?;
            let old = self.path.with_extension("log.1");
            std::fs::rename(&self.path, &old)?;
            self.file = crate::hooks::open_private(
                OpenOptions::new().create(true).append(true),
                &self.path,
            )?;
            self.len = 0;
        }
        self.file.write_all(text)?;
        self.len += text.len() as u64;
        Ok(())
    }
}

// ---------------------------------------------------------------- metadata

#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    pub name: String,
    /// Shown in the list, e.g. the command or "shell".
    pub title: String,
    /// The command for `kg run` shells; empty for an interactive shell.
    pub argv: Vec<String>,
    pub cwd: String,
    pub started: SystemTime,
    /// Exit code once the process ended (`None` while running or unknown).
    pub exit: Option<i32>,
    /// The Claude session that asked for it (`kg run`), if any.
    pub session: Option<String>,
}

fn ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Meta {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name, "title": self.title, "argv": self.argv, "cwd": self.cwd,
            "started_ms": ms(self.started), "exit": self.exit, "session": self.session,
        })
    }

    fn from_json(v: &Value) -> Option<Meta> {
        Some(Meta {
            name: v.get("name")?.as_str()?.to_owned(),
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            argv: v
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            cwd: v
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            started: UNIX_EPOCH
                + Duration::from_millis(v.get("started_ms").and_then(Value::as_u64).unwrap_or(0)),
            exit: v
                .get("exit")
                .and_then(Value::as_i64)
                .and_then(|c| i32::try_from(c).ok()),
            session: v.get("session").and_then(Value::as_str).map(str::to_owned),
        })
    }
}

pub fn write_meta(meta: &Meta) -> io::Result<()> {
    write_meta_in(&dir(), meta)
}

pub fn write_meta_in(dir: &Path, meta: &Meta) -> io::Result<()> {
    crate::hooks::ensure_private_dir(dir)?;
    let mut text = serde_json::to_string_pretty(&meta.to_json()).unwrap_or_default();
    text.push('\n');
    crate::hooks::write_private(&meta_path_in(dir, &meta.name), text.as_bytes())
}

pub fn read_meta_in(dir: &Path, name: &str) -> Option<Meta> {
    let data = std::fs::read(meta_path_in(dir, name)).ok()?;
    Meta::from_json(&serde_json::from_slice(&data).ok()?)
}

// ---------------------------------------------------------------- reading

#[derive(Clone, Debug)]
pub struct ShellInfo {
    pub meta: Meta,
    pub log: PathBuf,
    /// Last write to the log.
    pub mtime: SystemTime,
    pub size: u64,
}

/// Shared shells with a log, most recently written first.
#[allow(dead_code)] // `kg shell list` uses list_in with the state dir
pub fn list() -> Vec<ShellInfo> {
    list_in(&dir())
}

pub fn list_in(dir: &Path) -> Vec<ShellInfo> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<ShellInfo> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.strip_suffix(".log")?.to_owned();
            let md = e.metadata().ok()?;
            let meta = read_meta_in(dir, &name).unwrap_or_else(|| Meta {
                name: name.clone(),
                title: name.clone(),
                argv: Vec::new(),
                cwd: String::new(),
                started: md.modified().unwrap_or(UNIX_EPOCH),
                exit: None,
                session: None,
            });
            Some(ShellInfo {
                meta,
                log: e.path(),
                mtime: md.modified().unwrap_or(UNIX_EPOCH),
                size: md.len(),
            })
        })
        .collect();
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime).then(a.meta.name.cmp(&b.meta.name)));
    out
}

/// Find a shell by exact name or unique prefix; `None` picks the most recent one.
pub fn find_in(dir: &Path, name: Option<&str>) -> Result<ShellInfo, String> {
    let all = list_in(dir);
    let Some(name) = name else {
        return all
            .into_iter()
            .next()
            .ok_or_else(|| "no shared shells yet".to_string());
    };
    if let Some(s) = all.iter().find(|s| s.meta.name == name) {
        return Ok(s.clone());
    }
    let hits: Vec<&ShellInfo> = all
        .iter()
        .filter(|s| s.meta.name.starts_with(name))
        .collect();
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!("no shared shell named {name}")),
        _ => Err(format!("{name} is ambiguous")),
    }
}

/// The last `n` lines of a log (`0` = everything), including the rotated part if needed.
pub fn tail_lines(log: &Path, n: usize) -> String {
    const CHUNK: u64 = 256 * 1024;
    let read_end = |p: &Path, max: u64| -> Vec<u8> {
        let Ok(mut f) = File::open(p) else {
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = if max == 0 { 0 } else { len.saturating_sub(max) };
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(start)).is_ok() {
            let _ = f.take(len - start).read_to_end(&mut buf);
        }
        buf
    };
    let limit = if n == 0 { 0 } else { CHUNK };
    let mut data = read_end(log, limit);
    let lines = data.iter().filter(|b| **b == b'\n').count();
    if n == 0 || lines < n {
        let mut older = read_end(&log.with_extension("log.1"), limit);
        older.extend_from_slice(&data);
        data = older;
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    if n == 0 {
        return text;
    }
    let all: Vec<&str> = text.split_inclusive('\n').collect();
    all[all.len().saturating_sub(n)..].concat()
}

/// Delete one shell's log (with its rotated part) and metadata, e.g. when sharing stops.
pub fn remove(name: &str) {
    remove_in(&dir(), name)
}

pub fn remove_in(dir: &Path, name: &str) {
    let log = log_path_in(dir, name);
    let _ = std::fs::remove_file(log.with_extension("log.1"));
    let _ = std::fs::remove_file(&log);
    let _ = std::fs::remove_file(meta_path_in(dir, name));
}

/// True if a log or metadata file for `name` exists (the name is taken on disk).
pub fn exists_in(dir: &Path, name: &str) -> bool {
    log_path_in(dir, name).exists() || meta_path_in(dir, name).exists()
}

pub fn exists(name: &str) -> bool {
    exists_in(&dir(), name)
}

/// Remove logs and metadata of shells untouched for `KEEP`.
pub fn prune_in(dir: &Path, now: SystemTime) {
    for s in list_in(dir) {
        if now.duration_since(s.mtime).unwrap_or_default() > KEEP {
            let _ = std::fs::remove_file(&s.log);
            let _ = std::fs::remove_file(s.log.with_extension("log.1"));
            let _ = std::fs::remove_file(meta_path_in(dir, &s.meta.name));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("kg-shelllog-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn strips_escapes_and_controls() {
        let raw = b"\x1b[1;32mok\x1b[0m done\r\n\x1b]0;title\x07next\x1b(B line\ttab\x08\r\n";
        assert_eq!(strip(raw), "ok done\nnext line\ttab\n");
        // OSC ended by ESC \, DCS, and a progress bar redrawn with \r.
        assert_eq!(strip(b"a\x1b]8;;http://x\x1b\\b\x1bPq#0\x1b\\c"), "abc");
        assert_eq!(strip(b" 10%\r 50%\r100%\n"), " 10%\n 50%\n100%\n");
        // UTF-8 passes through.
        assert_eq!(strip("päßwörd ✓\n".as_bytes()), "päßwörd ✓\n");
    }

    #[test]
    fn stripper_state_survives_chunk_boundaries() {
        let raw = b"x\x1b[31my\x1b[0m\r\nz";
        let mut out = Vec::new();
        let mut s = AnsiStripper::default();
        for b in raw.iter() {
            s.feed(std::slice::from_ref(b), &mut out);
        }
        assert_eq!(String::from_utf8(out).unwrap(), "xy\nz");
    }

    #[test]
    fn writer_meta_list_tail_rotate() {
        let d = tmp("w");
        let mut w = LogWriter::create_in(&d, "run-1").unwrap();
        w.write_raw(b"\x1b[32mline1\x1b[0m\r\nline2\r\n").unwrap();
        let meta = Meta {
            name: "run-1".into(),
            title: "sudo pacman -Syu".into(),
            argv: vec!["sudo".into(), "pacman".into(), "-Syu".into()],
            cwd: "/tmp".into(),
            started: UNIX_EPOCH + Duration::from_secs(5),
            exit: Some(0),
            session: Some("s1".into()),
        };
        write_meta_in(&d, &meta).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(w.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let all = list_in(&d);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].meta, meta);
        assert_eq!(tail_lines(&all[0].log, 1), "line2\n");
        assert_eq!(tail_lines(&all[0].log, 0), "line1\nline2\n");
        assert_eq!(find_in(&d, Some("run")).unwrap().meta.name, "run-1");
        assert!(find_in(&d, Some("zzz")).is_err());
        assert_eq!(find_in(&d, None).unwrap().meta.name, "run-1");

        // Rotation keeps the previous part readable.
        let big = vec![b'a'; MAX_LOG_BYTES as usize - 5];
        w.write_plain(&big).unwrap();
        w.write_plain(b"\nafter\n").unwrap();
        assert!(d.join("run-1.log.1").exists());
        assert_eq!(tail_lines(&log_path_in(&d, "run-1"), 1), "after\n");
        assert!(tail_lines(&log_path_in(&d, "run-1"), 3).contains("after"));

        assert!(exists_in(&d, "run-1"));
        remove_in(&d, "run-1");
        assert!(!exists_in(&d, "run-1") && !d.join("run-1.log.1").exists());
        write_meta_in(&d, &meta).unwrap();
        LogWriter::create_in(&d, "run-1").unwrap();
        prune_in(&d, SystemTime::now() + KEEP + Duration::from_secs(60));
        assert!(list_in(&d).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sanitize_names() {
        assert_eq!(sanitize("run-1"), "run-1");
        assert_eq!(sanitize("../../etc"), "------etc");
        assert_eq!(sanitize(""), "shell");
    }
}
