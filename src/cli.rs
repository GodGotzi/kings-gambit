//! Non-interactive subcommands: `kg ls`, `kg tail`, `kg wait`, `kg result`.

use crate::discovery::{Outcome, Scanner, Session, State, Sub, Task, ago, short_path};
use crate::transcript::{BgKind, Item, Transcript, truncate};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

/// How far back id resolution (`tail`, `wait`, `result`, `ls --session`) looks.
const TAIL_WINDOW: Duration = Duration::from_secs(30 * 86400);
/// Lines of a tool result / thinking block shown unless `--full`.
const MAX_LINES: usize = 8;
/// Environment variables that may hold the caller's own session id, in order.
/// Claude Code sets `CLAUDE_CODE_SESSION_ID` for every Bash tool call (also in
/// subagents, where it is the parent session); kg sets `KG_SESSION` for sessions it launches.
const SELF_ENV: [&str; 2] = ["CLAUDE_CODE_SESSION_ID", "KG_SESSION"];

/// ANSI styling, enabled only when stdout is a terminal.
#[derive(Clone, Copy)]
struct Style {
    on: bool,
}

impl Style {
    fn detect() -> Self {
        Self {
            on: std::io::stdout().is_terminal(),
        }
    }
    fn paint(self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn dim(self, s: &str) -> String {
        self.paint("2", s)
    }
    fn bold(self, s: &str) -> String {
        self.paint("1", s)
    }
    fn state(self, st: State, s: &str) -> String {
        let code = match st {
            State::Working => "32",   // working: green
            State::Waiting => "1;33", // needs input: gold
            State::YourTurn => "36",  // idle: cyan
            State::Done => "90",      // done: dim gray
            State::Quiet => "2",      // inactive: dim
        };
        self.paint(code, s)
    }
    /// " ✗ failed" / " ✗ killed" after a subagent's state, else nothing.
    fn outcome(self, o: Outcome) -> String {
        if o.is_failure() {
            format!(" {}", self.paint("31", &format!("✗ {}", o.label())))
        } else {
            String::new()
        }
    }
}

/// A closed stdout (`kg ls | head`) is not an error worth reporting.
fn quiet_pipe<T: Default>(r: Result<T>) -> Result<T> {
    match r {
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            Ok(T::default())
        }
        r => r,
    }
}

fn secs_ago(t: SystemTime) -> u64 {
    SystemTime::now()
        .duration_since(t)
        .unwrap_or_default()
        .as_secs()
}

fn short_id(id: &str, n: usize) -> &str {
    match id.char_indices().nth(n) {
        Some((i, _)) => &id[..i],
        None => id,
    }
}

// ---------------------------------------------------------------- id resolution

/// The caller's own session id from the environment, if any.
fn env_self_id() -> Option<String> {
    SELF_ENV
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

/// Resolve `self`: the env id if set, else the most recently modified session
/// whose cwd is `cwd` (`sessions` is sorted newest first).
fn self_session_id(env: Option<String>, sessions: &[Session], cwd: &str) -> Option<String> {
    env.or_else(|| sessions.iter().find(|s| s.cwd == cwd).map(|s| s.id.clone()))
}

fn current_dir_string() -> String {
    std::env::current_dir()
        .map(|d| d.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Scan the resolution window; the env self id is always included.
fn scan_for_resolve(scanner: &mut Scanner) -> Vec<Session> {
    let always: Vec<String> = env_self_id().into_iter().collect();
    scanner.scan(TAIL_WINDOW, &always)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Session,
    Subagent,
}

/// What an id resolved to.
#[derive(Clone, Debug)]
struct Target {
    kind: Kind,
    id: String,
    session_id: String,
    path: PathBuf,
    state: State,
    /// Subagents only; sessions are always `Unknown`.
    outcome: Outcome,
    /// Session title or subagent description.
    label: String,
    /// One-line description used in ambiguity errors.
    line: String,
    /// Header printed by `kg tail`.
    header: String,
}

impl Target {
    fn of_session(s: &Session) -> Self {
        Target {
            kind: Kind::Session,
            id: s.id.clone(),
            session_id: s.id.clone(),
            path: s.path.clone(),
            state: s.state,
            outcome: Outcome::Unknown,
            label: s.title.clone(),
            line: format!("session {}  {}", s.id, s.title),
            header: format!("Session {}  {}  {}", s.id, s.title, short_path(&s.cwd)),
        }
    }

    fn of_sub(s: &Session, sub: &Sub) -> Self {
        let desc = if sub.description.is_empty() {
            "(no description)"
        } else {
            &sub.description
        };
        Target {
            kind: Kind::Subagent,
            id: sub.id.clone(),
            session_id: s.id.clone(),
            path: sub.path.clone(),
            state: sub.state,
            outcome: sub.outcome,
            label: desc.to_string(),
            line: format!("subagent {}  {} · {}", sub.id, sub.agent_type, desc),
            header: format!(
                "Subagent {}  {} · {}  (session {})",
                sub.id,
                sub.agent_type,
                desc,
                short_id(&s.id, 8)
            ),
        }
    }

    fn short(&self) -> &str {
        short_id(&self.id, if self.kind == Kind::Session { 8 } else { 10 })
    }

    /// Finished as far as `kg wait` is concerned.
    fn finished(&self) -> bool {
        finished(self.kind, self.state)
    }
}

fn finished(kind: Kind, state: State) -> bool {
    match kind {
        // Discovery already maps "meta says finished" to Done.
        Kind::Subagent => state == State::Done,
        Kind::Session => matches!(state, State::YourTurn | State::Quiet),
    }
}

/// Pick the one match for `q`: unique prefix, or an exact id among several.
fn pick(mut matches: Vec<Target>, q: &str, original: &str, what: &str) -> Result<Target> {
    match matches.len() {
        0 => bail!("no {what} matches '{original}' (searched the last 30 days)"),
        1 => Ok(matches.pop().unwrap()),
        n => {
            if let Some(i) = matches.iter().position(|t| t.id == q) {
                return Ok(matches.swap_remove(i));
            }
            const SHOW: usize = 15;
            let mut list: Vec<String> = matches
                .iter()
                .take(SHOW)
                .map(|t| format!("  {}", t.line))
                .collect();
            if n > SHOW {
                list.push(format!("  … and {} more", n - SHOW));
            }
            bail!(
                "'{original}' is ambiguous ({n} matches); use a longer prefix:\n{}",
                list.join("\n")
            )
        }
    }
}

/// Resolve a session or subagent id (unique prefix, `agent-` prefix allowed,
/// or `self` for the caller's own session) among `sessions`.
fn resolve_in(sessions: &[Session], id: &str, sessions_only: bool) -> Result<Target> {
    let q = id.trim();
    let q = q.strip_prefix("agent-").unwrap_or(q);
    if q.is_empty() {
        bail!("empty id");
    }
    if q == "self" {
        let Some(own) = self_session_id(env_self_id(), sessions, &current_dir_string()) else {
            bail!(
                "cannot tell which session is 'self': $CLAUDE_CODE_SESSION_ID and $KG_SESSION are unset and no session ran in this directory"
            );
        };
        return match sessions.iter().find(|s| s.id == own) {
            Some(s) => Ok(Target::of_session(s)),
            None => bail!("own session {own} has no transcript yet"),
        };
    }
    let mut matches = Vec::new();
    for s in sessions {
        if s.id.starts_with(q) {
            matches.push(Target::of_session(s));
        }
        if !sessions_only {
            matches.extend(
                s.subs
                    .iter()
                    .filter(|sub| sub.id.starts_with(q))
                    .map(|sub| Target::of_sub(s, sub)),
            );
        }
    }
    pick(
        matches,
        q,
        id,
        if sessions_only {
            "session"
        } else {
            "session or subagent"
        },
    )
}

fn resolve(id: &str) -> Result<Target> {
    let sessions = scan_for_resolve(&mut Scanner::default());
    resolve_in(&sessions, id, false)
}

// ---------------------------------------------------------------- ls

/// A `kg ls --state` value: a state, or `failed` (subagents that are done but
/// failed or were killed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateFilter {
    Is(State),
    Failed,
}

impl StateFilter {
    fn matches(self, state: State, outcome: Outcome) -> bool {
        match self {
            StateFilter::Is(s) => s == state,
            StateFilter::Failed => state == State::Done && outcome.is_failure(),
        }
    }
}

/// Parse a `--state` value (clap value parser).
pub fn parse_state(s: &str) -> std::result::Result<StateFilter, String> {
    let st = match s
        .trim()
        .to_ascii_lowercase()
        .replace(['_', ' '], "-")
        .as_str()
    {
        "working" => State::Working,
        "needs-input" | "waiting" => State::Waiting,
        "idle" => State::YourTurn,
        "done" => State::Done,
        "inactive" | "quiet" => State::Quiet,
        "failed" | "killed" => return Ok(StateFilter::Failed),
        other => {
            return Err(format!(
                "unknown state '{other}' (expected working, needs-input, idle, done, inactive or failed)"
            ));
        }
    };
    Ok(StateFilter::Is(st))
}

/// `kg ls` options beyond the history window.
#[derive(Default)]
pub struct LsOpts {
    pub json: bool,
    pub flat: bool,
    pub states: Vec<StateFilter>,
    pub session: Option<String>,
    pub needle: Option<String>,
}

/// `--state` / `--match` filtering.
#[derive(Default)]
struct Filter {
    states: Vec<StateFilter>,
    /// Lowercased.
    needle: Option<String>,
}

impl Filter {
    fn new(states: &[StateFilter], needle: Option<&str>) -> Self {
        Filter {
            states: states.to_vec(),
            needle: needle
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_lowercase),
        }
    }

    /// Sessions have no outcome, so `failed` never matches one.
    fn state_ok(&self, s: State, o: Outcome) -> bool {
        self.states.is_empty() || self.states.iter().any(|f| f.matches(s, o))
    }

    fn text_ok(&self, hay: &[&str]) -> bool {
        match &self.needle {
            None => true,
            Some(n) => hay.iter().any(|h| h.to_lowercase().contains(n.as_str())),
        }
    }

    /// Keep subagents that pass both filters (a session title hit counts for
    /// its subagents too); keep sessions that pass, or that still have subagents.
    fn apply(&self, sessions: Vec<Session>) -> Vec<Session> {
        sessions
            .into_iter()
            .filter_map(|mut s| {
                let title_hit = self.text_ok(&[&s.title]);
                s.subs.retain(|sub| {
                    self.state_ok(sub.state, sub.outcome)
                        && (title_hit || self.text_ok(&[&sub.description, &sub.agent_type]))
                });
                (self.state_ok(s.state, Outcome::Unknown) && title_hit || !s.subs.is_empty())
                    .then_some(s)
            })
            .collect()
    }
}

pub fn ls(window: Duration, opts: &LsOpts) -> Result<()> {
    quiet_pipe(ls_inner(window, opts))
}

fn ls_inner(window: Duration, opts: &LsOpts) -> Result<()> {
    let mut scanner = Scanner::default();
    let sessions = match &opts.session {
        Some(q) => {
            let all = scan_for_resolve(&mut scanner);
            let id = resolve_in(&all, q, true)?.id;
            all.into_iter().filter(|s| s.id == id).collect()
        }
        None => scanner.scan(window, &[]),
    };
    let filtered = opts.states.len() + opts.needle.iter().len() > 0;
    let sessions = Filter::new(&opts.states, opts.needle.as_deref()).apply(sessions);
    let mut out = std::io::stdout().lock();
    if opts.json {
        let arr = if opts.flat {
            flat_json(&sessions)
        } else {
            sessions.iter().map(session_json).collect()
        };
        writeln!(out, "{}", serde_json::to_string_pretty(&Value::Array(arr))?)?;
        return Ok(());
    }
    let st = Style::detect();
    let empty = if opts.flat {
        sessions.iter().all(|s| s.subs.is_empty())
    } else {
        sessions.is_empty()
    };
    if empty {
        let what = if opts.flat { "subagents" } else { "sessions" };
        let hint = if filtered || opts.session.is_some() {
            "match the filters"
        } else {
            "in the window (try --hours)"
        };
        writeln!(out, "{}", st.dim(&format!("no {what} {hint}")))?;
        return Ok(());
    }
    for s in &sessions {
        if opts.flat {
            for sub in &s.subs {
                writeln!(
                    out,
                    "{} {}  {}  {}{}  {}{}  {}",
                    st.state(sub.state, "●"),
                    st.bold(short_id(&sub.id, 10)),
                    st.dim(short_id(&s.id, 8)),
                    st.dim(&sub.agent_type),
                    desc_suffix(sub),
                    st.state(sub.state, sub.state.label()),
                    st.outcome(sub.outcome),
                    st.dim(&ago(sub.mtime)),
                )?;
            }
            continue;
        }
        writeln!(
            out,
            "{} {}  {}  {}  {}  {}",
            st.state(s.state, "●"),
            st.bold(short_id(&s.id, 8)),
            s.title,
            st.dim(&short_path(&s.cwd)),
            st.state(s.state, s.state.label()),
            st.dim(&ago(s.mtime)),
        )?;
        for (i, sub) in s.subs.iter().enumerate() {
            let branch = if i + 1 == s.subs.len() && s.tasks.is_empty() {
                "└─"
            } else {
                "├─"
            };
            writeln!(
                out,
                "  {} {} {}  {}{}  {}{}  {}",
                st.dim(branch),
                st.state(sub.state, "●"),
                short_id(&sub.id, 10),
                st.dim(&sub.agent_type),
                desc_suffix(sub),
                st.state(sub.state, sub.state.label()),
                st.outcome(sub.outcome),
                st.dim(&ago(sub.mtime)),
            )?;
        }
        for (i, t) in s.tasks.iter().enumerate() {
            let branch = if i + 1 == s.tasks.len() {
                "└─"
            } else {
                "├─"
            };
            let icon = match t.info.kind {
                BgKind::Shell => "$",
                BgKind::Monitor => "◉",
            };
            let events = if t.info.kind == BgKind::Monitor && t.info.events_total > 0 {
                format!(" · {} events", t.info.events_total)
            } else {
                String::new()
            };
            writeln!(
                out,
                "  {} {} {}  {}{}  {}  {}",
                st.dim(branch),
                st.bold(icon),
                short_id(&t.info.id, 10),
                truncate(&t.info.description, 70),
                st.dim(&events),
                t.state.label(),
                st.dim(&ago(t.activity)),
            )?;
        }
    }
    Ok(())
}

fn task_json(t: &Task) -> Value {
    json!({
        "id": t.info.id,
        "kind": match t.info.kind { BgKind::Shell => "shell", BgKind::Monitor => "monitor" },
        "description": t.info.description,
        "command": t.info.command,
        "state": t.state.label(),
        "summary": t.summary,
        "output_file": t.info.output.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "events": t.info.events_total,
        "last_event": t.info.events.last().map(|e| e.1.clone()),
        "last_activity_secs_ago": secs_ago(t.activity),
    })
}

fn desc_suffix(sub: &Sub) -> String {
    if sub.description.is_empty() {
        String::new()
    } else {
        format!(" · {}", truncate(&sub.description, 70))
    }
}

fn session_json(s: &Session) -> Value {
    json!({
        "id": s.id,
        "title": s.title,
        "cwd": s.cwd,
        "state": s.state.label(),
        "last_active_secs_ago": secs_ago(s.mtime),
        "transcript": s.path.to_string_lossy(),
        "subagents": s.subs.iter().map(sub_json).collect::<Vec<_>>(),
        "tasks": s.tasks.iter().map(task_json).collect::<Vec<_>>(),
    })
}

fn sub_json(s: &Sub) -> Value {
    json!({
        "id": s.id,
        "agent_type": s.agent_type,
        "description": s.description,
        "model": s.model,
        "depth": s.depth,
        "state": s.state.label(),
        "outcome": s.outcome.label(),
        "last_active_secs_ago": secs_ago(s.mtime),
        "transcript": s.path.to_string_lossy(),
    })
}

/// `ls --flat --json`: every subagent, with its parent's id in `session_id`.
fn flat_json(sessions: &[Session]) -> Vec<Value> {
    sessions
        .iter()
        .flat_map(|s| {
            s.subs.iter().map(move |sub| {
                let mut v = sub_json(sub);
                v["session_id"] = json!(s.id);
                v
            })
        })
        .collect()
}

// ---------------------------------------------------------------- wait

/// How `kg wait` ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaitEnd {
    /// Everything finished and no subagent failed or was killed.
    #[default]
    AllOk,
    /// Everything finished, but at least one subagent failed or was killed.
    Failures,
    /// Timed out (the still-running ones were printed).
    TimedOut,
}

impl WaitEnd {
    /// 0 all ok, 2 timeout, 3 finished with failures (1 is any error, e.g. not found).
    pub fn exit_code(self) -> i32 {
        match self {
            WaitEnd::AllOk => 0,
            WaitEnd::TimedOut => 2,
            WaitEnd::Failures => 3,
        }
    }
}

/// Block until every target is finished.
pub fn wait(ids: &[String], timeout: Option<Duration>, poll: Duration) -> Result<WaitEnd> {
    quiet_pipe(wait_inner(ids, timeout, poll))
}

/// The word `kg wait` prints for a finished target.
fn finish_word(o: Outcome) -> &'static str {
    if o.is_failure() { o.label() } else { "done" }
}

fn wait_inner(ids: &[String], timeout: Option<Duration>, poll: Duration) -> Result<WaitEnd> {
    if ids.is_empty() {
        bail!("give at least one session or subagent id");
    }
    let start = Instant::now();
    let mut scanner = Scanner::default();
    let sessions = scan_for_resolve(&mut scanner);
    let mut pending: Vec<Target> = Vec::new();
    for id in ids {
        let t = resolve_in(&sessions, id, false)?;
        if t.kind == Kind::Session && env_self_id().as_deref() == Some(t.id.as_str()) {
            bail!("'{id}' is your own session; waiting on it would never finish");
        }
        if !pending.iter().any(|p| p.path == t.path) {
            pending.push(t);
        }
    }
    let parents: Vec<String> = pending.iter().map(|t| t.session_id.clone()).collect();
    let mut first = true;
    let mut failures = false;
    loop {
        if !first {
            // Only the parents of the targets are re-read (Duration::ZERO window).
            let now = scanner.scan(Duration::ZERO, &parents);
            for t in &mut pending {
                if let Some(s) = now.iter().find(|s| s.id == t.session_id) {
                    match t.kind {
                        Kind::Session => t.state = s.state,
                        Kind::Subagent => {
                            if let Some(sub) = s.subs.iter().find(|x| x.id == t.id) {
                                t.state = sub.state;
                                t.outcome = sub.outcome;
                            }
                        }
                    }
                }
            }
        }
        first = false;
        let mut out = std::io::stdout().lock();
        let mut i = 0;
        while i < pending.len() {
            if pending[i].finished() {
                let t = pending.remove(i);
                failures |= t.outcome.is_failure();
                writeln!(
                    out,
                    "{}  {}  {}",
                    finish_word(t.outcome),
                    t.short(),
                    t.label
                )?;
            } else {
                i += 1;
            }
        }
        out.flush()?;
        if pending.is_empty() {
            return Ok(if failures {
                WaitEnd::Failures
            } else {
                WaitEnd::AllOk
            });
        }
        if let Some(limit) = timeout
            && start.elapsed() >= limit
        {
            for t in &pending {
                writeln!(
                    out,
                    "running  {}  {}  {}",
                    t.short(),
                    t.state.label(),
                    t.label
                )?;
            }
            out.flush()?;
            eprintln!(
                "kg wait: timed out after {}s; {} still running",
                limit.as_secs_f64(),
                pending.len()
            );
            return Ok(WaitEnd::TimedOut);
        }
        drop(out);
        let mut nap = poll;
        if let Some(limit) = timeout {
            nap = nap.min(limit.saturating_sub(start.elapsed()));
        }
        std::thread::sleep(nap);
    }
}

// ---------------------------------------------------------------- result

/// Final answer in a transcript body: the last non-empty assistant text block,
/// or the message of a `SubagentHandback` call (how background subagents report).
fn final_answer(body: &str) -> Option<String> {
    let mut last = None;
    for line in body.lines() {
        if !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["type"] != "assistant" {
            continue;
        }
        let Some(blocks) = v["message"]["content"].as_array() else {
            continue;
        };
        for b in blocks {
            let text = match b["type"].as_str() {
                Some("text") => b["text"].as_str(),
                Some("tool_use") if b["name"] == "SubagentHandback" => {
                    b["input"]["message"].as_str()
                }
                _ => None,
            };
            if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty()) {
                last = Some(t.to_string());
            }
        }
    }
    last
}

pub fn result(id: &str, json: bool) -> Result<()> {
    quiet_pipe(result_inner(id, json))
}

fn result_inner(id: &str, json: bool) -> Result<()> {
    let t = resolve(id)?;
    let body = std::fs::read(&t.path)?;
    let Some(text) = final_answer(&String::from_utf8_lossy(&body)) else {
        if t.outcome.is_failure() {
            bail!(
                "{} {} before writing any assistant text",
                t.id,
                t.outcome.label()
            );
        }
        bail!("{} has no assistant text yet ({})", t.id, t.state.label());
    };
    let done = t.finished();
    let mut out = std::io::stdout().lock();
    if json {
        let v = json!({
            "id": t.id,
            "kind": if t.kind == Kind::Session { "session" } else { "subagent" },
            "session_id": t.session_id,
            "state": t.state.label(),
            "outcome": t.outcome.label(),
            "finished": done,
            "text": text,
        });
        writeln!(out, "{v}")?;
    } else {
        writeln!(out, "{text}")?;
        if !done {
            eprintln!(
                "kg result: {} is still {}; this may not be its final answer",
                t.id,
                t.state.label()
            );
        } else if t.outcome.is_failure() {
            eprintln!(
                "kg result: {} {}; this is its last text, not a finished answer",
                t.id,
                t.outcome.label()
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- tail

pub fn tail(id: &str, follow: bool, items: usize, full: bool, json: bool) -> Result<()> {
    quiet_pipe(tail_inner(id, follow, items, full, json))
}

fn emit(out: &mut impl Write, st: Style, it: &Item, full: bool, json: bool) -> Result<()> {
    if json {
        writeln!(out, "{}", item_json(it, full))?;
        Ok(())
    } else {
        print_item(out, st, it, full)
    }
}

fn tail_inner(id: &str, follow: bool, items: usize, full: bool, json: bool) -> Result<()> {
    let target = resolve(id)?;
    let st = Style::detect();
    let mut t = Transcript::new(target.path.clone());
    t.refresh();

    let mut out = std::io::stdout().lock();
    let start = if items == 0 {
        0
    } else {
        t.items.len().saturating_sub(items)
    };
    if !json {
        let model = t.model.as_deref().unwrap_or("?");
        writeln!(out, "{}", st.bold(&target.header))?;
        writeln!(
            out,
            "{}",
            st.dim(&format!(
                "  model {model} · {} output tokens · {} items · {}",
                t.output_tokens(),
                t.items.len(),
                target.path.display()
            ))
        )?;
        if start > 0 {
            writeln!(out, "{}", st.dim(&format!("  … {start} earlier items")))?;
        }
        writeln!(out)?;
    }
    for it in &t.items[start..] {
        emit(&mut out, st, it, full, json)?;
    }
    out.flush()?;
    if !follow {
        return Ok(());
    }
    drop(out);

    let mut shown = t.items.len();
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let before_gen = t.generation;
        t.refresh();
        if t.items.len() < shown {
            // Transcript was replaced/truncated: Transcript restarted from zero.
            shown = 0;
        }
        if t.generation == before_gen && t.items.len() == shown {
            continue;
        }
        let mut out = std::io::stdout().lock();
        for it in &t.items[shown..] {
            emit(&mut out, st, it, full, json)?;
        }
        out.flush()?;
        shown = t.items.len();
    }
}

/// One `kg tail --json` line. Thinking and results are clipped like the text
/// output unless `--full`; `more_lines` counts what was cut.
fn item_json(it: &Item, full: bool) -> Value {
    let clipped = |s: &str| {
        let (lines, more) = clip(s, full);
        (lines.join("\n"), more)
    };
    let mut v = match it {
        Item::Prompt(p) => json!({"kind": "prompt", "text": p}),
        Item::Text(t) => json!({"kind": "text", "text": t}),
        Item::Thinking(t) => {
            let (text, more) = clipped(t);
            json!({"kind": "thinking", "text": text, "more_lines": more})
        }
        Item::Tool { name, summary } => json!({"kind": "tool", "name": name, "summary": summary}),
        Item::Result { text, is_error } => {
            let (text, more) = clipped(text);
            json!({"kind": "result", "text": text, "is_error": is_error, "more_lines": more})
        }
    };
    if v["more_lines"] == 0
        && let Some(o) = v.as_object_mut()
    {
        o.remove("more_lines");
    }
    v
}

fn print_item(out: &mut impl Write, st: Style, it: &Item, full: bool) -> Result<()> {
    match it {
        Item::Prompt(p) => {
            let mut lines = p.lines();
            writeln!(
                out,
                "{} {}",
                st.paint("1;36", "❯"),
                st.bold(lines.next().unwrap_or(""))
            )?;
            for l in lines {
                writeln!(out, "  {}", st.bold(l))?;
            }
        }
        Item::Text(t) => {
            let mut lines = t.lines();
            writeln!(
                out,
                "{} {}",
                st.paint("37", "●"),
                lines.next().unwrap_or("")
            )?;
            for l in lines {
                writeln!(out, "  {l}")?;
            }
        }
        Item::Thinking(t) => {
            let (lines, more) = clip(t, full);
            for (i, l) in lines.iter().enumerate() {
                let lead = if i == 0 { "∴ " } else { "  " };
                writeln!(out, "{}", st.dim(&format!("{lead}{l}")))?;
            }
            if more > 0 {
                writeln!(out, "{}", st.dim(&format!("  … +{more} lines")))?;
            }
        }
        Item::Tool { name, summary } => {
            writeln!(
                out,
                "{} {}({})",
                st.paint("35", "⏺"),
                st.bold(name),
                summary
            )?;
        }
        Item::Result { text, is_error } => {
            let (lines, more) = clip(text, full);
            if lines.is_empty() {
                writeln!(out, "  {}", st.dim("⎿ (empty)"))?;
            }
            for (i, l) in lines.iter().enumerate() {
                let lead = if i == 0 { "  ⎿ " } else { "    " };
                let body = if *is_error {
                    st.paint("31", l)
                } else {
                    st.dim(l)
                };
                writeln!(out, "{}{body}", st.dim(lead))?;
            }
            if more > 0 {
                writeln!(out, "{}", st.dim(&format!("    … +{more} lines")))?;
            }
        }
    }
    Ok(())
}

/// Lines to show and how many were hidden.
fn clip(s: &str, full: bool) -> (Vec<String>, usize) {
    let all: Vec<&str> = s.trim_end().lines().collect();
    if full {
        return (all.into_iter().map(str::to_string).collect(), 0);
    }
    let hidden = all.len().saturating_sub(MAX_LINES);
    let shown = all
        .into_iter()
        .take(MAX_LINES)
        .map(|l| truncate(l, 240))
        .collect();
    (shown, hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub(id: &str, agent_type: &str, desc: &str, state: State) -> Sub {
        Sub {
            id: id.into(),
            agent_type: agent_type.into(),
            description: desc.into(),
            model: None,
            depth: 1,
            path: PathBuf::from(format!("/x/subagents/agent-{id}.jsonl")),
            mtime: SystemTime::now(),
            state,
            activity: None,
            outcome: if state == State::Done {
                Outcome::Ok
            } else {
                Outcome::Unknown
            },
        }
    }

    fn session(id: &str, title: &str, cwd: &str, state: State, subs: Vec<Sub>) -> Session {
        Session {
            id: id.into(),
            path: PathBuf::from(format!("/x/{id}.jsonl")),
            cwd: cwd.into(),
            title: title.into(),
            mtime: SystemTime::now(),
            state,
            subs,
            tasks: Vec::new(),
        }
    }

    fn fixture() -> Vec<Session> {
        vec![
            session(
                "aaaa1111-0000-0000-0000-000000000000",
                "Refactor auth middleware",
                "/p/one",
                State::Working,
                vec![
                    sub(
                        "a1b2c3d4e5f6",
                        "Explore",
                        "find where tokens are verified",
                        State::Done,
                    ),
                    sub(
                        "a1b2ffff0000",
                        "general-purpose",
                        "write tests",
                        State::Working,
                    ),
                ],
            ),
            session(
                "aaaa2222-0000-0000-0000-000000000000",
                "Fix docs",
                "/p/two",
                State::YourTurn,
                vec![],
            ),
            session(
                "bbbb0000-0000-0000-0000-000000000000",
                "Benchmark",
                "/p/one",
                State::Quiet,
                vec![sub("cc00", "Plan", "Plan the release", State::Waiting)],
            ),
        ]
    }

    fn ids(sessions: &[Session]) -> Vec<(String, Vec<String>)> {
        sessions
            .iter()
            .map(|s| {
                (
                    s.id[..4].to_string(),
                    s.subs.iter().map(|x| x.id.clone()).collect(),
                )
            })
            .collect()
    }

    use StateFilter::Is;

    #[test]
    fn parse_state_names() {
        assert_eq!(parse_state("working"), Ok(Is(State::Working)));
        assert_eq!(parse_state("needs-input"), Ok(Is(State::Waiting)));
        assert_eq!(parse_state("needs input"), Ok(Is(State::Waiting)));
        assert_eq!(parse_state("Needs_Input"), Ok(Is(State::Waiting)));
        assert_eq!(parse_state("idle"), Ok(Is(State::YourTurn)));
        assert_eq!(parse_state(" DONE "), Ok(Is(State::Done)));
        assert_eq!(parse_state("inactive"), Ok(Is(State::Quiet)));
        assert_eq!(parse_state("failed"), Ok(StateFilter::Failed));
        assert_eq!(parse_state("Killed"), Ok(StateFilter::Failed));
        let e = parse_state("finished").unwrap_err();
        assert!(e.contains("unknown state") && e.contains("failed"), "{e}");
        // Every label round-trips.
        for s in [
            State::Working,
            State::Waiting,
            State::YourTurn,
            State::Done,
            State::Quiet,
        ] {
            assert_eq!(parse_state(s.label()), Ok(Is(s)));
        }
    }

    #[test]
    fn failed_filter_keeps_failed_and_killed_subagents_only() {
        let mut f = fixture();
        f[0].subs[0].outcome = Outcome::Failed;
        f[0].subs
            .push(sub("dd00", "Explore", "killed one", State::Done));
        f[0].subs[2].outcome = Outcome::Killed;
        f[2].subs.push(sub("ee00", "Plan", "fine", State::Done));
        // Unknown outcome while not done never counts as failed.
        f[2].subs[0].outcome = Outcome::Failed;
        let m = Filter::new(&[StateFilter::Failed], None).apply(f.clone());
        assert_eq!(
            ids(&m),
            vec![("aaaa".into(), vec!["a1b2c3d4e5f6".into(), "dd00".into()])]
        );
        // Combined with a state: union.
        let m = Filter::new(&[StateFilter::Failed, Is(State::Working)], None).apply(f);
        assert_eq!(
            ids(&m),
            vec![(
                "aaaa".into(),
                vec!["a1b2c3d4e5f6".into(), "a1b2ffff0000".into(), "dd00".into()]
            )]
        );
    }

    #[test]
    fn outcome_in_json_and_text() {
        let mut s = sub("a1", "Explore", "x", State::Done);
        assert_eq!(sub_json(&s)["outcome"], "ok");
        s.outcome = Outcome::Killed;
        assert_eq!(sub_json(&s)["outcome"], "killed");
        assert_eq!(
            sub_json(&sub("a2", "Explore", "x", State::Working))["outcome"],
            "unknown"
        );
        let plain = Style { on: false };
        assert_eq!(plain.outcome(Outcome::Failed), " ✗ failed");
        assert_eq!(plain.outcome(Outcome::Killed), " ✗ killed");
        assert_eq!(plain.outcome(Outcome::Ok), "");
        assert_eq!(plain.outcome(Outcome::Unknown), "");
    }

    #[test]
    fn wait_words_and_exit_codes() {
        assert_eq!(finish_word(Outcome::Ok), "done");
        assert_eq!(finish_word(Outcome::Unknown), "done");
        assert_eq!(finish_word(Outcome::Failed), "failed");
        assert_eq!(finish_word(Outcome::Killed), "killed");
        assert_eq!(WaitEnd::AllOk.exit_code(), 0);
        assert_eq!(WaitEnd::TimedOut.exit_code(), 2);
        assert_eq!(WaitEnd::Failures.exit_code(), 3);
        assert_eq!(WaitEnd::default(), WaitEnd::AllOk);
        // Targets carry the outcome; sessions never fail.
        let f = fixture();
        assert_eq!(Target::of_sub(&f[0], &f[0].subs[0]).outcome, Outcome::Ok);
        assert_eq!(Target::of_session(&f[0]).outcome, Outcome::Unknown);
    }

    #[test]
    fn no_filter_keeps_everything() {
        let all = Filter::new(&[], None).apply(fixture());
        assert_eq!(ids(&all), ids(&fixture()));
        // A blank --match is no filter.
        assert_eq!(
            ids(&Filter::new(&[], Some("  ")).apply(fixture())),
            ids(&fixture())
        );
    }

    #[test]
    fn state_filter() {
        let done = Filter::new(&[Is(State::Done)], None).apply(fixture());
        assert_eq!(
            ids(&done),
            vec![("aaaa".into(), vec!["a1b2c3d4e5f6".into()])]
        );

        let idle_or_waiting =
            Filter::new(&[Is(State::YourTurn), Is(State::Waiting)], None).apply(fixture());
        assert_eq!(
            ids(&idle_or_waiting),
            vec![
                ("aaaa".into(), vec![]),
                ("bbbb".into(), vec!["cc00".into()])
            ]
        );
        assert_eq!(idle_or_waiting[0].title, "Fix docs");
    }

    #[test]
    fn match_filter() {
        // Case-insensitive on description.
        let m = Filter::new(&[], Some("TOKENS")).apply(fixture());
        assert_eq!(ids(&m), vec![("aaaa".into(), vec!["a1b2c3d4e5f6".into()])]);
        // On agent type.
        let m = Filter::new(&[], Some("plan")).apply(fixture());
        assert_eq!(ids(&m), vec![("bbbb".into(), vec!["cc00".into()])]);
        // A title hit keeps the session and all its subagents...
        let m = Filter::new(&[], Some("auth")).apply(fixture());
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].subs.len(), 2);
        // ...but --state still applies to them.
        let m = Filter::new(&[Is(State::Working)], Some("auth")).apply(fixture());
        assert_eq!(ids(&m), vec![("aaaa".into(), vec!["a1b2ffff0000".into()])]);
        assert!(
            Filter::new(&[], Some("nothing like this"))
                .apply(fixture())
                .is_empty()
        );
    }

    #[test]
    fn flat_json_shape() {
        let v = flat_json(&fixture());
        assert_eq!(v.len(), 3);
        assert_eq!(v[0]["id"], "a1b2c3d4e5f6");
        assert_eq!(v[0]["session_id"], "aaaa1111-0000-0000-0000-000000000000");
        assert_eq!(v[2]["session_id"], "bbbb0000-0000-0000-0000-000000000000");
        assert_eq!(v[2]["state"], "needs input");
        let mut keys: Vec<&str> = v[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "agent_type",
                "depth",
                "description",
                "id",
                "last_active_secs_ago",
                "model",
                "outcome",
                "session_id",
                "state",
                "transcript"
            ]
        );
        // Tree JSON keeps its keys and has no session_id on subagents.
        let s = session_json(&fixture()[0]);
        assert!(s["subagents"][0].get("session_id").is_none());
        assert_eq!(s["subagents"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn resolve_prefix_exact_and_ambiguous() {
        let s = fixture();
        let t = resolve_in(&s, "a1b2c3", false).unwrap();
        assert_eq!((t.kind, t.id.as_str()), (Kind::Subagent, "a1b2c3d4e5f6"));
        assert_eq!(t.session_id, s[0].id);
        assert_eq!(resolve_in(&s, "agent-cc00", false).unwrap().id, "cc00");
        let t = resolve_in(&s, "bbbb", false).unwrap();
        assert_eq!(t.kind, Kind::Session);
        // Ambiguous between two subagents.
        let e = resolve_in(&s, "a1b2", false).unwrap_err().to_string();
        assert!(e.contains("ambiguous (2 matches)"), "{e}");
        // Ambiguous between two sessions; sessions_only ignores subagents.
        assert!(resolve_in(&s, "aaaa", true).is_err());
        assert!(resolve_in(&s, "a1b2c3", true).is_err());
        assert!(
            resolve_in(&s, "zzz", false)
                .unwrap_err()
                .to_string()
                .contains("no session or subagent")
        );
        assert!(resolve_in(&s, " ", false).is_err());
        // Exact id wins over a longer id sharing the prefix.
        let mut s2 = fixture();
        s2[2].subs.push(sub("cc00ff", "Plan", "", State::Done));
        assert_eq!(resolve_in(&s2, "cc00", false).unwrap().id, "cc00");
    }

    #[test]
    fn self_resolution() {
        let s = fixture();
        assert_eq!(
            self_session_id(Some("x".into()), &s, "/p/one").as_deref(),
            Some("x")
        );
        // Newest (first) session in the cwd.
        assert_eq!(
            self_session_id(None, &s, "/p/one").as_deref(),
            Some(s[0].id.as_str())
        );
        assert_eq!(
            self_session_id(None, &s, "/p/two").as_deref(),
            Some(s[1].id.as_str())
        );
        assert_eq!(self_session_id(None, &s, "/elsewhere"), None);
    }

    #[test]
    fn finished_rules() {
        assert!(finished(Kind::Subagent, State::Done));
        assert!(!finished(Kind::Subagent, State::Quiet));
        assert!(!finished(Kind::Subagent, State::YourTurn));
        assert!(finished(Kind::Session, State::YourTurn));
        assert!(finished(Kind::Session, State::Quiet));
        assert!(!finished(Kind::Session, State::Working));
        assert!(!finished(Kind::Session, State::Waiting));
    }

    #[test]
    fn final_answer_picks_last_text_or_handback() {
        let a = |content: Value| {
            json!({"type": "assistant", "message": {"content": content}}).to_string()
        };
        let body = [
            json!({"type": "user", "message": {"content": "do it"}}).to_string(),
            a(json!([{"type": "text", "text": "first"}])),
            a(json!([{"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}])),
            a(json!([{"type": "text", "text": "  second  "}, {"type": "text", "text": ""}])),
            "{not json \"assistant\"".to_string(),
        ]
        .join("\n");
        assert_eq!(final_answer(&body).as_deref(), Some("second"));

        let hb = format!(
            "{body}\n{}",
            a(
                json!([{"type": "tool_use", "name": "SubagentHandback", "input": {"message": "report"}}])
            )
        );
        assert_eq!(final_answer(&hb).as_deref(), Some("report"));

        assert_eq!(
            final_answer(&a(json!([{"type": "thinking", "thinking": "hm"}]))),
            None
        );
        assert_eq!(final_answer(""), None);
    }

    #[test]
    fn item_json_kinds() {
        assert_eq!(
            item_json(&Item::Prompt("p".into()), false),
            json!({"kind": "prompt", "text": "p"})
        );
        assert_eq!(
            item_json(&Item::Text("t".into()), false),
            json!({"kind": "text", "text": "t"})
        );
        assert_eq!(
            item_json(
                &Item::Tool {
                    name: "Bash".into(),
                    summary: "ls".into()
                },
                false
            ),
            json!({"kind": "tool", "name": "Bash", "summary": "ls"})
        );
        let long: String = (0..20).map(|i| format!("l{i}\n")).collect();
        let r = item_json(
            &Item::Result {
                text: long.clone(),
                is_error: true,
            },
            false,
        );
        assert_eq!(r["kind"], "result");
        assert_eq!(r["is_error"], true);
        assert_eq!(r["more_lines"], 12);
        assert_eq!(r["text"].as_str().unwrap().lines().count(), MAX_LINES);
        let r = item_json(&Item::Thinking(long), true);
        assert_eq!(r["kind"], "thinking");
        assert!(r.get("more_lines").is_none());
        assert_eq!(r["text"].as_str().unwrap().lines().count(), 20);
    }
}
