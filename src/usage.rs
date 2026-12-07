//! Local token usage, computed read-only from Claude Code's transcripts.
//!
//! Assistant entries carry `message.id` and `message.usage`. The same id shows
//! up several times (one line per streamed content block, and again in resumed
//! or forked sessions) with identical usage, so messages are de-duplicated by
//! id across ALL files, keeping the earliest timestamp and the largest usage.
//! `cost-state` entries are deliberately ignored: they carry no timestamp and
//! are cumulative per session, so a windowed cost cannot be derived correctly.
//! The cost fields therefore stay `None`.

use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY: i64 = 86_400;
/// Records older than this are never kept (window is 7 days plus margin).
const KEEP_SECS: i64 = 8 * DAY;
const DEFAULT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Totals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub messages: u64,
}

impl Totals {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }

    fn add(&mut self, t: &[u64; 4]) {
        self.input += t[0];
        self.output += t[1];
        self.cache_read += t[2];
        self.cache_write += t[3];
        self.messages += 1;
    }
}

#[derive(Clone, Debug)]
pub struct LocalUsage {
    pub last_5h: Totals,
    pub today: Totals,
    pub last_7d: Totals,
    pub by_model_7d: Vec<(String, Totals)>,
    pub top_sessions_today: Vec<(String, u64)>,
    pub computed: SystemTime,
}

impl Default for LocalUsage {
    fn default() -> Self {
        Self {
            last_5h: Totals::default(),
            today: Totals::default(),
            last_7d: Totals::default(),
            by_model_7d: Vec::new(),
            top_sessions_today: Vec::new(),
            computed: UNIX_EPOCH,
        }
    }
}

/// Compact token count: 950, 1.2k, 3.4M, 1.1G.
pub fn fmt_tokens(n: u64) -> String {
    let f = |v: f64, s: &str| {
        let r = format!("{v:.1}");
        format!("{}{s}", r.strip_suffix(".0").unwrap_or(&r))
    };
    match n {
        0..=999 => n.to_string(),
        1_000..=999_949 => f(n as f64 / 1e3, "k"),
        1_000_000..=999_949_999 => f(n as f64 / 1e6, "M"),
        _ => f(n as f64 / 1e9, "G"),
    }
}

struct Rec {
    ts: i64,
    model: String,
    tok: [u64; 4],
}

#[derive(Default)]
struct FileAgg {
    mtime: Option<SystemTime>,
    len: u64,
    /// Bytes consumed so far (always ends after a newline).
    offset: u64,
    session: String,
    msgs: HashMap<String, Rec>,
}

#[derive(Default)]
struct Scanner {
    files: HashMap<PathBuf, FileAgg>,
}

fn secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// Days since 1970-01-01 for a civil date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse `2026-11-26T00:58:22.888Z` (also `+00:00`) to epoch seconds.
fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b' ') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    let mut off = 0;
    let rest = &s[19..];
    let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    if rest.len() >= 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let oh: i64 = rest.get(1..3)?.parse().ok()?;
        let om: i64 = rest.get(4..6)?.parse().ok()?;
        off = sign * (oh * 3600 + om * 60);
    }
    Some(days_from_civil(y, mo, d) * DAY + h * 3600 + mi * 60 + se - off)
}

fn session_of(path: &Path) -> String {
    let stem = |p: &Path| {
        p.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    // <proj>/<session>/subagents/agent-x.jsonl belongs to <session>.
    let mut anc = path.ancestors().skip(1);
    if let (Some(d), Some(p)) = (anc.next(), anc.next())
        && d.file_name().is_some_and(|n| n == "subagents")
    {
        return p
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    stem(path)
}

fn parse_line(line: &str, key_fallback: &str, min_ts: i64) -> Option<(String, Rec)> {
    // Cheap pre-check before JSON parsing.
    if !line.contains("\"usage\"") || !line.contains("\"assistant\"") {
        return None;
    }
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "assistant" {
        return None;
    }
    let ts = parse_iso(v.get("timestamp")?.as_str()?)?;
    if ts < min_ts {
        return None;
    }
    let m = v.get("message")?;
    let model = m.get("model")?.as_str()?;
    if model.is_empty() || model.starts_with('<') {
        return None; // "<synthetic>"
    }
    let u = m.get("usage")?;
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let tok = [
        g("input_tokens"),
        g("output_tokens"),
        g("cache_read_input_tokens"),
        g("cache_creation_input_tokens"),
    ];
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| v.get("uuid").and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| key_fallback.to_owned());
    Some((
        id,
        Rec {
            ts,
            model: model.to_owned(),
            tok,
        },
    ))
}

fn merge(msgs: &mut HashMap<String, Rec>, id: String, r: Rec) {
    match msgs.get_mut(&id) {
        Some(old) => {
            old.ts = old.ts.min(r.ts);
            for (a, b) in old.tok.iter_mut().zip(r.tok) {
                *a = (*a).max(b);
            }
        }
        None => {
            msgs.insert(id, r);
        }
    }
}

fn list_files(
    dir: &Path,
    depth: u32,
    min_mtime: SystemTime,
    out: &mut Vec<(PathBuf, SystemTime, u64)>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            if depth < 4 {
                list_files(&p, depth + 1, min_mtime, out);
            }
        } else if p.extension().is_some_and(|x| x == "jsonl")
            && let Ok(mt) = md.modified()
            && mt >= min_mtime
        {
            out.push((p, mt, md.len()));
        }
    }
}

impl Scanner {
    fn collect(&mut self, root: &Path, now: SystemTime, midnight: SystemTime) -> LocalUsage {
        let now_s = secs(now);
        let min_ts = now_s - KEEP_SECS;
        let min_mtime = now - Duration::from_secs(KEEP_SECS as u64);
        let mut listed = Vec::new();
        list_files(root, 0, min_mtime, &mut listed);
        self.files
            .retain(|p, _| listed.iter().any(|(q, ..)| q == p));

        for (path, mtime, len) in listed {
            let agg = self.files.entry(path.clone()).or_default();
            if agg.mtime == Some(mtime) && agg.len == len {
                continue;
            }
            if len < agg.offset {
                *agg = FileAgg::default(); // truncated or rewritten
            }
            if agg.session.is_empty() {
                agg.session = session_of(&path);
            }
            agg.mtime = Some(mtime);
            agg.len = len;
            let Ok(mut f) = File::open(&path) else {
                continue;
            };
            if f.seek(SeekFrom::Start(agg.offset)).is_err() {
                continue;
            }
            let mut buf = Vec::new();
            if f.take(len.saturating_sub(agg.offset))
                .read_to_end(&mut buf)
                .is_err()
            {
                continue;
            }
            // Only whole lines; a partial trailing line is read next time.
            let Some(end) = buf.iter().rposition(|&c| c == b'\n') else {
                continue;
            };
            let mut pos = agg.offset;
            for raw in buf[..end].split(|&c| c == b'\n') {
                let fb = format!("{}:{pos}", path.display());
                pos += raw.len() as u64 + 1;
                if let Ok(line) = std::str::from_utf8(raw)
                    && let Some((id, r)) = parse_line(line, &fb, min_ts)
                {
                    merge(&mut agg.msgs, id, r);
                }
            }
            agg.offset += end as u64 + 1;
            agg.msgs.retain(|_, r| r.ts >= min_ts);
        }
        self.aggregate(now, midnight)
    }

    fn aggregate(&self, now: SystemTime, midnight: SystemTime) -> LocalUsage {
        let (now_s, mid_s) = (secs(now), secs(midnight));
        // Global dedupe by id: earliest timestamp, largest usage.
        let mut all: HashMap<&str, (i64, &str, [u64; 4], &str)> = HashMap::new();
        for agg in self.files.values() {
            for (id, r) in &agg.msgs {
                all.entry(id.as_str())
                    .and_modify(|e| {
                        if r.ts < e.0 || (r.ts == e.0 && agg.session.as_str() < e.3) {
                            e.0 = r.ts;
                            e.1 = &r.model;
                            e.3 = &agg.session;
                        }
                        for (a, b) in e.2.iter_mut().zip(r.tok) {
                            *a = (*a).max(b);
                        }
                    })
                    .or_insert((r.ts, &r.model, r.tok, &agg.session));
            }
        }
        let mut u = LocalUsage {
            computed: now,
            ..Default::default()
        };
        let mut models: HashMap<&str, Totals> = HashMap::new();
        let mut sessions: HashMap<&str, u64> = HashMap::new();
        for &(ts, model, tok, session) in all.values() {
            // ts > now (clock skew) still counts toward every window.
            if ts < now_s - 7 * DAY {
                continue;
            }
            u.last_7d.add(&tok);
            models.entry(model).or_default().add(&tok);
            if ts >= now_s - 5 * 3600 {
                u.last_5h.add(&tok);
            }
            if ts >= mid_s {
                u.today.add(&tok);
                *sessions.entry(session).or_default() += tok.iter().sum::<u64>();
            }
        }
        let mut bm: Vec<(String, Totals)> =
            models.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        bm.sort_by(|a, b| b.1.total().cmp(&a.1.total()).then_with(|| a.0.cmp(&b.0)));
        u.by_model_7d = bm;
        let mut ss: Vec<(String, u64)> = sessions
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        ss.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ss.truncate(5);
        u.top_sessions_today = ss;
        u
    }
}

/// One-shot, pure computation (no caching, no threads).
#[cfg(test)]
pub fn collect_all(root: &Path, now: SystemTime, local_midnight: SystemTime) -> LocalUsage {
    Scanner::default().collect(root, now, local_midnight)
}

/// Start of the current local day, from the local UTC offset.
fn local_midnight(now: SystemTime) -> SystemTime {
    let n = secs(now);
    #[cfg(unix)]
    let off = {
        let t: libc::time_t = n as libc::time_t;
        // SAFETY: both pointers are valid for the call; localtime_r is thread-safe.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            0
        } else {
            tm.tm_gmtoff as i64
        }
    };
    #[cfg(not(unix))]
    let off = 0i64;
    let mid = (n + off).div_euclid(DAY) * DAY - off;
    UNIX_EPOCH + Duration::from_secs(mid.max(0) as u64)
}

pub struct Collector {
    root: PathBuf,
    usage: LocalUsage,
    scanner: Arc<Mutex<Scanner>>,
    result: Arc<Mutex<Option<LocalUsage>>>,
    running: Arc<AtomicBool>,
    last_start: Option<Instant>,
}

impl Collector {
    pub fn new() -> Self {
        Self::with_root(crate::discovery::projects_root())
    }

    fn with_root(root: PathBuf) -> Self {
        Self {
            root,
            usage: LocalUsage::default(),
            scanner: Arc::default(),
            result: Arc::default(),
            running: Arc::default(),
            last_start: None,
        }
    }

    pub fn usage(&self) -> &LocalUsage {
        &self.usage
    }

    /// Swap in the latest finished result and start a new pass when stale.
    pub fn refresh(&mut self) -> &LocalUsage {
        self.refresh_if_stale(DEFAULT_INTERVAL);
        &self.usage
    }

    /// Returns true when a newer result was swapped in by this call.
    pub fn refresh_if_stale(&mut self, min_interval: Duration) -> bool {
        let mut changed = false;
        if let Ok(mut r) = self.result.lock()
            && let Some(u) = r.take()
        {
            self.usage = u;
            changed = true;
        }
        let stale = self.last_start.is_none_or(|t| t.elapsed() >= min_interval);
        if stale && !self.running.swap(true, Ordering::SeqCst) {
            self.last_start = Some(Instant::now());
            let (root, scanner, result, running) = (
                self.root.clone(),
                self.scanner.clone(),
                self.result.clone(),
                self.running.clone(),
            );
            let spawned = std::thread::Builder::new()
                .name("kg-usage".into())
                .spawn(move || {
                    let now = SystemTime::now();
                    let u = match scanner.lock() {
                        Ok(mut s) => Some(s.collect(&root, now, local_midnight(now))),
                        Err(_) => None,
                    };
                    if let (Some(u), Ok(mut r)) = (u, result.lock()) {
                        *r = Some(u);
                    }
                    running.store(false, Ordering::SeqCst);
                });
            if spawned.is_err() {
                self.running.store(false, Ordering::SeqCst);
            }
        }
        changed
    }
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn now_s() -> i64 {
        secs(SystemTime::now())
    }

    fn iso(t: i64) -> String {
        let d = t.div_euclid(DAY);
        let s = t.rem_euclid(DAY);
        // civil_from_days
        let z = d + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let dd = doy - (153 * mp + 2) / 5 + 1;
        let mm = if mp < 10 { mp + 3 } else { mp - 9 };
        let yy = yoe + era * 400 + i64::from(mm <= 2);
        format!(
            "{yy:04}-{mm:02}-{dd:02}T{:02}:{:02}:{:02}.123Z",
            s / 3600,
            s % 3600 / 60,
            s % 60
        )
    }

    fn line(id: &str, model: &str, t: i64, out: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"id":"{id}","model":"{model}","usage":{{"input_tokens":1,"output_tokens":{out},"cache_read_input_tokens":10,"cache_creation_input_tokens":100}}}}}}"#,
            iso(t)
        )
    }

    fn write(p: &Path, lines: &[String]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut f = File::create(p).unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kg-usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn at(t: i64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(t as u64)
    }

    #[test]
    fn iso_roundtrip() {
        assert_eq!(parse_iso(&iso(now_s())), Some(now_s()));
        assert_eq!(
            parse_iso("2026-11-26T02:58:22+02:00"),
            parse_iso("2026-11-26T00:58:22Z")
        );
        assert_eq!(parse_iso("garbage"), None);
    }

    #[test]
    fn dedupe_synthetic_and_windows() {
        let d = tmp("win");
        let mid = now_s() - 3 * 3600;
        write(
            &d.join("p/s1.jsonl"),
            &[
                line("a", "m1", now_s() - 60, 5),
                line("a", "m1", now_s() - 59, 5), // streaming duplicate
                line("b", "m1", now_s() - 5 * 3600 - 1, 7), // outside 5h, inside today? before midnight
                line("c", "<synthetic>", now_s() - 10, 99),
                line("d", "m2", now_s() - 7 * DAY - 1, 50), // outside 7d
                line("e", "m2", now_s() - 2 * DAY, 20),
                "not json".into(),
                r#"{"type":"user","usage":1}"#.into(),
            ],
        );
        let u = collect_all(&d, at(now_s()), at(mid));
        assert_eq!(u.last_5h.messages, 1);
        assert_eq!(u.last_5h.output, 5);
        assert_eq!(u.today.messages, 1);
        assert_eq!(u.last_7d.messages, 3);
        assert_eq!(u.last_7d.output, 32);
        assert_eq!(u.last_7d.total(), 3 + 32 + 30 + 300);
        assert_eq!(u.by_model_7d[0].0, "m1");
        assert_eq!(u.by_model_7d.len(), 2);
        assert_eq!(u.top_sessions_today, vec![("s1".to_string(), 116)]);
    }

    #[test]
    fn subagents_included_and_cross_file_dedupe() {
        let d = tmp("sub");
        write(&d.join("p/s1.jsonl"), &[line("a", "m1", now_s() - 10, 5)]);
        write(
            &d.join("p/s1/subagents/agent-x.jsonl"),
            &[line("z", "m1", now_s() - 5, 8)],
        );
        write(&d.join("p/s2.jsonl"), &[line("a", "m1", now_s() - 10, 5)]); // resumed copy
        let u = collect_all(&d, at(now_s()), at(now_s() - 3600));
        assert_eq!(u.today.messages, 2);
        assert_eq!(u.today.output, 13);
        let s1 = u.top_sessions_today.iter().find(|s| s.0 == "s1").unwrap();
        assert_eq!(s1.1, 116 + 119);
    }

    #[test]
    fn incremental_append_and_partial_line() {
        let d = tmp("inc");
        let p = d.join("p/s1.jsonl");
        write(&p, &[line("a", "m1", now_s() - 10, 5)]);
        let mut sc = Scanner::default();
        assert_eq!(
            sc.collect(&d, at(now_s()), at(now_s() - 100))
                .today
                .messages,
            1
        );
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        let l = line("b", "m1", now_s() - 5, 6);
        write!(f, "{}", &l[..20]).unwrap(); // partial
        drop(f);
        assert_eq!(
            sc.collect(&d, at(now_s()), at(now_s() - 100))
                .today
                .messages,
            1
        );
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{}", &l[20..]).unwrap();
        drop(f);
        let u = sc.collect(&d, at(now_s()), at(now_s() - 100));
        assert_eq!(u.today.messages, 2);
        assert_eq!(u.today.output, 11);
    }

    #[test]
    fn old_files_skipped() {
        let d = tmp("old");
        let p = d.join("p/s1.jsonl");
        write(&p, &[line("a", "m1", now_s() - 10, 5)]);
        // "now" is 30 days after the file's mtime, so it is skipped.
        let now = SystemTime::now() + Duration::from_secs(30 * 86_400);
        let u = collect_all(&d, now, now);
        assert_eq!(u.last_7d.messages, 0);
    }

    #[test]
    fn collector_background() {
        let d = tmp("bg");
        let now = now_s();
        write(&d.join("p/s1.jsonl"), &[line("a", "m1", now - 10, 5)]);
        let mut c = Collector::with_root(d);
        c.refresh();
        for _ in 0..200 {
            if c.refresh_if_stale(Duration::from_secs(3600)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(c.usage().last_7d.messages, 1);
    }

    #[test]
    fn fmt() {
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(1200), "1.2k");
        assert_eq!(fmt_tokens(1000), "1k");
        assert_eq!(fmt_tokens(3_400_000), "3.4M");
        assert_eq!(fmt_tokens(2_000_000_000), "2G");
    }

    #[test]
    fn midnight_is_within_a_day() {
        let n = SystemTime::now();
        let m = local_midnight(n);
        let d = n.duration_since(m).unwrap().as_secs();
        assert!(d < 25 * 3600);
    }

    #[test]
    #[ignore]
    fn real_data() {
        let root = crate::discovery::projects_root();
        let now = SystemTime::now();
        let t = Instant::now();
        let u = collect_all(&root, now, local_midnight(now));
        eprintln!("first pass {:?}", t.elapsed());
        eprintln!("{u:#?}");
        let mut sc = Scanner::default();
        sc.collect(&root, now, local_midnight(now));
        let t = Instant::now();
        sc.collect(&root, now, local_midnight(now));
        eprintln!("cached pass {:?}", t.elapsed());
    }
}
