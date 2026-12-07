//! Finds Claude Code sessions and their subagents under ~/.claude/projects.
//!
//! Layout (Claude Code 2.x):
//!   ~/.claude/projects/<encoded-cwd>/<session-id>.jsonl                 main transcript
//!   ~/.claude/projects/<encoded-cwd>/<session-id>/subagents/agent-<id>.jsonl
//!   ~/.claude/projects/<encoded-cwd>/<session-id>/subagents/agent-<id>.meta.json

use crate::transcript::{
    BgKind, BgTask, BgTasks, Tail, TailInfo, TaskNote, TaskNotes, read_head, read_tail, truncate,
};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Transcript changed recently ("working").
    Working,
    /// Asked for a tool and has been quiet since: often a permission prompt ("needs input").
    Waiting,
    /// Finished its turn ("idle").
    YourTurn,
    /// Subagent reported completion ("done").
    Done,
    /// Nothing for a while and not finished ("inactive").
    Quiet,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "needs input",
            State::YourTurn => "idle",
            State::Done => "done",
            State::Quiet => "inactive",
        }
    }
}

/// How a finished subagent ended. Only meaningful once its state is `Done`;
/// `Unknown` while it runs, and whenever the signals are unclear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Finished normally (Claude Code reported "completed", or it ended its turn).
    Ok,
    /// Terminated by an error, e.g. an API error or usage limit.
    Failed,
    /// Stopped by the user or its parent (TaskStop, Esc).
    Killed,
    Unknown,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Killed => "killed",
            Outcome::Unknown => "unknown",
        }
    }

    /// Failed or killed.
    pub fn is_failure(self) -> bool {
        matches!(self, Outcome::Failed | Outcome::Killed)
    }
}

#[derive(Clone, Debug)]
pub struct Sub {
    pub id: String,
    pub agent_type: String,
    pub description: String,
    pub model: Option<String>,
    pub depth: u64,
    pub path: PathBuf,
    pub mtime: SystemTime,
    pub state: State,
    /// Current tool call while working, from the transcript tail.
    pub activity: Option<String>,
    /// How it ended; anything but `Unknown` implies `state == Done`.
    pub outcome: Outcome,
}

/// How a background task of a session stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Running,
    Done,
    Failed,
    Killed,
    /// A monitor that reached its time limit.
    Expired,
    /// Still "running" by the transcript, but its session has been quiet for long: probably gone.
    Stale,
}

impl TaskState {
    pub fn label(self) -> &'static str {
        match self {
            TaskState::Running => "running",
            TaskState::Done => "done",
            TaskState::Failed => "failed",
            TaskState::Killed => "killed",
            TaskState::Expired => "expired",
            TaskState::Stale => "stale",
        }
    }

    pub fn is_finished(self) -> bool {
        !matches!(self, TaskState::Running)
    }

    pub fn is_failure(self) -> bool {
        matches!(self, TaskState::Failed | TaskState::Killed)
    }
}

/// A background shell command or monitor a session started.
#[derive(Clone, Debug)]
pub struct Task {
    pub info: BgTask,
    pub state: TaskState,
    /// Claude Code's closing summary, e.g. "... failed with exit code 1".
    pub summary: String,
    /// Last sign of life: output written, latest monitor event, or the start.
    pub activity: SystemTime,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub path: PathBuf,
    pub cwd: String,
    pub title: String,
    pub mtime: SystemTime,
    pub state: State,
    pub subs: Vec<Sub>,
    /// Background commands and monitors, in start order.
    pub tasks: Vec<Task>,
}

pub fn projects_root() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("projects"),
        _ => dirs::home_dir()
            .unwrap_or_default()
            .join(".claude")
            .join("projects"),
    }
}

/// Changed within this long counts as working.
const ACTIVE: Duration = Duration::from_secs(20);
/// A pending tool quiet for this long is likely waiting on a human.
const WAITING_AFTER: Duration = Duration::from_secs(6);

/// A task notification describes the agent's latest run only if its transcript
/// has not changed (much) since: later writes mean it was resumed.
const NOTE_GRACE: Duration = Duration::from_secs(5);

fn age(t: SystemTime) -> Duration {
    SystemTime::now().duration_since(t).unwrap_or_default()
}

/// A background task counts as stale when nothing says it ended but its session is this old.
const TASK_STALE: Duration = Duration::from_secs(12 * 3600);

fn task_state(
    info: &BgTask,
    note: Option<&TaskNote>,
    session_mtime: SystemTime,
    now: SystemTime,
) -> TaskState {
    if let Some(n) = note {
        return match n.status.as_str() {
            "failed" => TaskState::Failed,
            "killed" | "stopped" => TaskState::Killed,
            _ => TaskState::Done,
        };
    }
    if let (BgKind::Monitor, Some(t), Some(start)) = (info.kind, info.timeout, info.started)
        && now.duration_since(start).unwrap_or_default() > t
    {
        return TaskState::Expired;
    }
    if now.duration_since(session_mtime).unwrap_or_default() > TASK_STALE {
        return TaskState::Stale;
    }
    TaskState::Running
}

fn classify(mtime: SystemTime, tail: Tail) -> State {
    let a = age(mtime);
    match tail {
        Tail::EndTurn => State::YourTurn,
        Tail::PendingTool if a > WAITING_AFTER && a < Duration::from_secs(3600) => State::Waiting,
        _ if a < ACTIVE => State::Working,
        _ => State::Quiet,
    }
}

/// How a subagent ended, from (in this order of trust):
/// 1. the `<task-notification>` its parent received ("completed", "failed",
///    "killed"), if the agent has not written anything since;
/// 2. its own transcript tail: a synthetic API error message means failed, a
///    "[Request interrupted…]" entry means killed;
/// 3. `finished` in its meta file or a normal end of turn means ok.
fn outcome(note: Option<&TaskNote>, mtime: SystemTime, tail: &TailInfo, finished: bool) -> Outcome {
    if let Some(n) = note
        && n.at.is_none_or(|at| mtime <= at + NOTE_GRACE)
    {
        match n.status.as_str() {
            "completed" => return Outcome::Ok,
            "failed" => return Outcome::Failed,
            "killed" => return Outcome::Killed,
            _ => {}
        }
    }
    if tail.api_error {
        Outcome::Failed
    } else if tail.interrupted {
        Outcome::Killed
    } else if finished || tail.tail == Tail::EndTurn {
        Outcome::Ok
    } else {
        Outcome::Unknown
    }
}

#[derive(Default)]
pub struct Scanner {
    heads: HashMap<PathBuf, (Option<String>, Option<String>)>,
    tails: HashMap<PathBuf, (SystemTime, TailInfo)>,
    /// Task notifications per parent transcript (session or parent agent).
    notes: HashMap<PathBuf, TaskNotes>,
    /// Background tasks per session transcript.
    bgs: HashMap<PathBuf, BgTasks>,
}

impl Scanner {
    /// All sessions touched within `window`, plus any in `always` (kg's own).
    pub fn scan(&mut self, window: Duration, always: &[String]) -> Vec<Session> {
        let mut out = Vec::new();
        let Ok(projects) = std::fs::read_dir(projects_root()) else {
            return out;
        };
        for proj in projects.flatten() {
            let pdir = proj.path();
            let Ok(files) = std::fs::read_dir(&pdir) else {
                continue;
            };
            for f in files.flatten() {
                let path = f.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                else {
                    continue;
                };
                if id.len() != 36 {
                    continue;
                }
                let Ok(mtime) = f.metadata().and_then(|m| m.modified()) else {
                    continue;
                };
                let sub_dir = pdir.join(&id).join("subagents");
                let newest_sub = std::fs::metadata(&sub_dir).and_then(|m| m.modified()).ok();
                let last = newest_sub.map_or(mtime, |s| s.max(mtime));
                if age(last) > window && !always.contains(&id) {
                    continue;
                }
                let subs = self.subagents(&pdir.join(&id));
                out.push(self.session(id, path, mtime, subs));
            }
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.mtime));
        out
    }

    fn session(&mut self, id: String, path: PathBuf, mtime: SystemTime, subs: Vec<Sub>) -> Session {
        let (cwd, prompt) = self
            .heads
            .entry(path.clone())
            .or_insert_with(|| read_head(&path))
            .clone();
        // Re-read the head later if it had no prompt yet (brand-new session).
        if prompt.is_none() {
            self.heads.remove(&path);
        }
        let tail = self.tail(&path, mtime);
        let tasks = self.tasks(&path, mtime);
        let mut state = classify(mtime, tail.tail);
        if state == State::Quiet && subs.iter().any(|s| s.state == State::Working) {
            state = State::Working; // parent idles while its subagents work
        }
        let title = tail
            .ai_title
            .or(prompt.map(|p| truncate(p.lines().next().unwrap_or(""), 60)))
            .unwrap_or_else(|| "(new session)".into());
        Session {
            id,
            path,
            cwd: cwd.unwrap_or_default(),
            title,
            mtime,
            state,
            subs,
            tasks,
        }
    }

    /// The background tasks the session at `path` started, with their current state.
    fn tasks(&mut self, path: &Path, session_mtime: SystemTime) -> Vec<Task> {
        let bg = self.bgs.entry(path.to_path_buf()).or_default();
        bg.refresh(path);
        let infos = bg.tasks.clone();
        let now = SystemTime::now();
        infos
            .into_iter()
            .map(|info| {
                let note = self.note(path, &info.id);
                let state = task_state(&info, note.as_ref(), session_mtime, now);
                let activity = match info.kind {
                    BgKind::Shell => info
                        .output
                        .as_ref()
                        .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()),
                    BgKind::Monitor => info.events.last().and_then(|e| e.0),
                }
                .or(info.started)
                .unwrap_or(session_mtime);
                let summary = note.map(|n| n.summary).unwrap_or_default();
                Task {
                    info,
                    state,
                    summary,
                    activity,
                }
            })
            .collect()
    }

    fn tail(&mut self, path: &Path, mtime: SystemTime) -> TailInfo {
        if let Some((t, info)) = self.tails.get(path)
            && *t == mtime
        {
            return info.clone();
        }
        let info = read_tail(path);
        self.tails.insert(path.to_path_buf(), (mtime, info.clone()));
        info
    }

    /// The latest task notification about agent `id`, from the transcript at `parent`.
    fn note(&mut self, parent: &Path, id: &str) -> Option<TaskNote> {
        let notes = self.notes.entry(parent.to_path_buf()).or_default();
        notes.refresh(parent);
        notes.by_task.get(id).cloned()
    }

    pub fn subagents(&mut self, session_dir: &Path) -> Vec<Sub> {
        let mut subs = Vec::new();
        let Ok(entries) = std::fs::read_dir(session_dir.join("subagents")) else {
            return subs;
        };
        let main = session_dir.with_extension("jsonl");
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(id) = name
                .strip_prefix("agent-")
                .and_then(|n| n.strip_suffix(".jsonl"))
            else {
                continue;
            };
            if id.contains("compact") {
                continue;
            }
            let path = e.path();
            let Ok(mtime) = e.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            let meta: Value = std::fs::read(path.with_file_name(format!("agent-{id}.meta.json")))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
            let tail_info = self.tail(&path, mtime);
            // Nested agents are reported to their parent agent, others to the session.
            let parent_agent = meta["parentAgentId"]
                .as_str()
                .map(|p| path.with_file_name(format!("agent-{p}.jsonl")));
            let note = match parent_agent {
                Some(p) => self.note(&p, id).or_else(|| self.note(&main, id)),
                None => self.note(&main, id),
            };
            let finished = meta["finished"].as_bool() == Some(true);
            let outcome = outcome(note.as_ref(), mtime, &tail_info, finished);
            let state =
                if finished || tail_info.tail == Tail::EndTurn || outcome != Outcome::Unknown {
                    State::Done
                } else {
                    classify(mtime, tail_info.tail)
                };
            subs.push(Sub {
                id: id.to_string(),
                agent_type: meta["agentType"].as_str().unwrap_or("agent").to_string(),
                description: meta["description"].as_str().unwrap_or("").to_string(),
                model: meta["model"].as_str().map(str::to_string),
                depth: meta["spawnDepth"].as_u64().unwrap_or(1),
                path,
                mtime,
                activity: if state == State::Done {
                    None
                } else {
                    tail_info.activity
                },
                state,
                outcome,
            });
        }
        subs.sort_by_key(|a| a.mtime);
        subs
    }
}

pub fn ago(t: SystemTime) -> String {
    let s = age(t).as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

pub fn short_path(p: &str) -> String {
    let home = dirs::home_dir()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    match p.strip_prefix(&home) {
        // Only at a path-component boundary: /home/al must not shorten /home/alice.
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => p.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn ago_secs(s: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(s)
    }

    #[test]
    fn ago_buckets() {
        assert_eq!(ago(SystemTime::now()), "0s");
        assert_eq!(ago(ago_secs(5)), "5s");
        assert_eq!(ago(ago_secs(59)), "59s");
        assert_eq!(ago(ago_secs(60)), "1m");
        assert_eq!(ago(ago_secs(3599)), "59m");
        assert_eq!(ago(ago_secs(3600)), "1h");
        assert_eq!(ago(ago_secs(86399)), "23h");
        assert_eq!(ago(ago_secs(86400)), "1d");
        assert_eq!(ago(ago_secs(10 * 86400 + 5)), "10d");
        // Clock skew: a future mtime reads as "0s", not a panic.
        assert_eq!(ago(SystemTime::now() + Duration::from_secs(100)), "0s");
    }

    #[test]
    fn short_path_home() {
        let home = dirs::home_dir().unwrap().to_string_lossy().to_string();
        assert_eq!(short_path(&home), "~");
        assert_eq!(short_path(&format!("{home}/Projects/kg")), "~/Projects/kg");
        assert_eq!(short_path("/etc/hosts"), "/etc/hosts");
        assert_eq!(short_path(""), "");
        // A sibling directory sharing the prefix must not be shortened.
        let sibling = format!("{home}2/x");
        assert_eq!(short_path(&sibling), sibling);
    }

    #[test]
    fn classify_states() {
        assert_eq!(classify(ago_secs(0), Tail::EndTurn), State::YourTurn);
        assert_eq!(classify(ago_secs(99_999), Tail::EndTurn), State::YourTurn);

        assert_eq!(classify(ago_secs(1), Tail::PendingTool), State::Working);
        assert_eq!(classify(ago_secs(10), Tail::PendingTool), State::Waiting);
        assert_eq!(classify(ago_secs(3000), Tail::PendingTool), State::Waiting);
        assert_eq!(classify(ago_secs(4000), Tail::PendingTool), State::Quiet);

        assert_eq!(classify(ago_secs(1), Tail::Other), State::Working);
        assert_eq!(classify(ago_secs(19), Tail::Other), State::Working);
        assert_eq!(classify(ago_secs(30), Tail::Other), State::Quiet);
        assert_eq!(classify(ago_secs(1), Tail::Empty), State::Working);
        assert_eq!(classify(ago_secs(300), Tail::Empty), State::Quiet);
    }

    #[test]
    fn state_labels() {
        assert_eq!(State::Working.label(), "working");
        assert_eq!(State::Waiting.label(), "needs input");
        assert_eq!(State::YourTurn.label(), "idle");
        assert_eq!(State::Done.label(), "done");
        assert_eq!(State::Quiet.label(), "inactive");
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "kg-discovery-test-{}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(p.join("subagents")).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("jsonl"));
        }
    }

    fn write_agent(dir: &Path, id: &str, lines: &[Value], meta: Option<Value>, age_s: u64) {
        let sub = dir.join("subagents");
        let mut body = String::new();
        for l in lines {
            body.push_str(&l.to_string());
            body.push('\n');
        }
        let p = sub.join(format!("agent-{id}.jsonl"));
        std::fs::write(&p, body).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(ago_secs(age_s)).unwrap();
        if let Some(m) = meta {
            std::fs::write(sub.join(format!("agent-{id}.meta.json")), m.to_string()).unwrap();
        }
    }

    fn prompt(s: &str) -> Value {
        json!({"isSidechain": true, "type": "user", "message": {"role": "user", "content": s}})
    }

    fn asst(stop: Option<&str>, content: Value) -> Value {
        json!({"type": "assistant", "message": {"id": "m", "model": "claude-opus-5-5",
            "stop_reason": stop, "content": content, "usage": {"output_tokens": 1}}})
    }

    #[test]
    fn subagents_from_fabricated_dir() {
        let d = TempDir::new();
        let tool = json!([{"type": "tool_use", "name": "Bash", "input": {"command": "ls"}}]);

        // Finished per meta, even though its tail says a tool is pending.
        write_agent(
            &d.0,
            "a1",
            &[prompt("task one"), asst(Some("tool_use"), tool.clone())],
            Some(json!({"agentType": "Explore", "description": "Find things",
                        "spawnDepth": 2, "model": "claude-opus-5-5", "finished": true})),
            300,
        );
        // Ended its turn, no meta at all: Done with defaults.
        write_agent(
            &d.0,
            "a2",
            &[
                prompt("task two"),
                asst(Some("end_turn"), json!([{"type": "text", "text": "ok"}])),
            ],
            None,
            200,
        );
        // Pending tool, quiet a while: Waiting.
        write_agent(
            &d.0,
            "a3",
            &[prompt("task three"), asst(Some("tool_use"), tool.clone())],
            Some(
                json!({"agentType": "general-purpose", "description": "Three", "finished": false}),
            ),
            100,
        );
        // Fresh tool result: Working.
        write_agent(
            &d.0,
            "a4",
            &[
                prompt("task four"),
                asst(Some("tool_use"), tool),
                json!({"type": "user", "message": {"content": [
                    {"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}}),
            ],
            Some(json!({"agentType": "general-purpose", "description": "Four"})),
            0,
        );
        // Compaction transcripts are skipped.
        write_agent(&d.0, "acompact-123", &[prompt("summary")], None, 50);
        // Unrelated files are ignored.
        std::fs::write(d.0.join("subagents").join("notes.txt"), "x").unwrap();
        std::fs::write(d.0.join("subagents").join("agent-zz.meta.json"), "{}").unwrap();

        let mut sc = Scanner::default();
        let subs = sc.subagents(&d.0);
        let ids: Vec<&str> = subs.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a1", "a2", "a3", "a4"], "sorted oldest first");

        let a1 = &subs[0];
        assert_eq!(a1.state, State::Done);
        assert_eq!(a1.agent_type, "Explore");
        assert_eq!(a1.description, "Find things");
        assert_eq!(a1.depth, 2);
        assert_eq!(a1.model.as_deref(), Some("claude-opus-5-5"));
        assert!(a1.path.ends_with("subagents/agent-a1.jsonl"));

        let a2 = &subs[1];
        assert_eq!(a2.state, State::Done);
        assert_eq!(a2.agent_type, "agent");
        assert_eq!(a2.description, "");
        assert_eq!(a2.depth, 1);
        assert!(a2.model.is_none());

        assert_eq!(subs[2].state, State::Waiting);
        assert_eq!(subs[3].state, State::Working);

        // Second call hits the tail cache and gives the same answer.
        let again = sc.subagents(&d.0);
        assert_eq!(
            again.iter().map(|s| s.state).collect::<Vec<_>>(),
            subs.iter().map(|s| s.state).collect::<Vec<_>>()
        );
    }

    #[test]
    fn subagents_missing_dir_is_empty() {
        let mut sc = Scanner::default();
        assert!(
            sc.subagents(Path::new("/nonexistent/kg/session"))
                .is_empty()
        );
    }

    fn rfc3339(t: SystemTime) -> String {
        // Seconds precision is enough here; format via days-to-civil inverse.
        let secs = t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + i64::from(m <= 2);
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            rem / 3600,
            rem % 3600 / 60,
            rem % 60
        )
    }

    fn note(status: &str, at: Option<SystemTime>) -> TaskNote {
        TaskNote {
            status: status.into(),
            at,
            summary: String::new(),
        }
    }

    #[test]
    fn outcome_rules() {
        let now = SystemTime::now();
        let plain = TailInfo::default();
        let end = TailInfo {
            tail: Tail::EndTurn,
            ..Default::default()
        };
        let api = TailInfo {
            api_error: true,
            ..Default::default()
        };
        let int = TailInfo {
            interrupted: true,
            ..Default::default()
        };

        // The parent's notification decides.
        assert_eq!(
            outcome(Some(&note("completed", Some(now))), now, &plain, false),
            Outcome::Ok
        );
        assert_eq!(
            outcome(Some(&note("failed", Some(now))), now, &end, true),
            Outcome::Failed
        );
        assert_eq!(
            outcome(Some(&note("killed", None)), now, &plain, false),
            Outcome::Killed
        );
        // ...unless the agent wrote more after it (resumed): then the tail decides.
        let old = Some(now - Duration::from_secs(60));
        assert_eq!(
            outcome(Some(&note("failed", old)), now, &plain, false),
            Outcome::Unknown
        );
        assert_eq!(
            outcome(Some(&note("failed", old)), now, &end, false),
            Outcome::Ok
        );
        // A write within the grace period still counts as the same run.
        let just = Some(now - Duration::from_secs(2));
        assert_eq!(
            outcome(Some(&note("killed", just)), now, &plain, false),
            Outcome::Killed
        );
        // An unknown status falls through to the tail.
        assert_eq!(
            outcome(Some(&note("paused", Some(now))), now, &api, false),
            Outcome::Failed
        );

        // Tail only.
        assert_eq!(outcome(None, now, &api, true), Outcome::Failed);
        assert_eq!(outcome(None, now, &int, false), Outcome::Killed);
        assert_eq!(outcome(None, now, &end, false), Outcome::Ok);
        assert_eq!(outcome(None, now, &plain, true), Outcome::Ok);
        assert_eq!(outcome(None, now, &plain, false), Outcome::Unknown);
    }

    #[test]
    fn outcome_labels() {
        assert_eq!(Outcome::Ok.label(), "ok");
        assert_eq!(Outcome::Failed.label(), "failed");
        assert_eq!(Outcome::Killed.label(), "killed");
        assert_eq!(Outcome::Unknown.label(), "unknown");
        assert!(Outcome::Failed.is_failure() && Outcome::Killed.is_failure());
        assert!(!Outcome::Ok.is_failure() && !Outcome::Unknown.is_failure());
    }

    fn notification(id: &str, status: &str, at: SystemTime) -> Value {
        json!({"type": "queue-operation", "operation": "enqueue", "timestamp": rfc3339(at),
            "content": format!("<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n\
                <summary>Agent \"x\" {status}</summary>\n</task-notification>")})
    }

    fn write_lines(p: &Path, lines: &[Value]) {
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(p, body).unwrap();
    }

    /// Shapes taken from real transcripts: a background agent that reports via
    /// SubagentHandback, one that dies on a usage limit, one stopped by its parent,
    /// one resumed after failing, and a nested agent reported to its parent agent.
    #[test]
    fn subagent_outcomes_from_fabricated_session() {
        let d = TempDir::new();
        let handback = json!([{"type": "tool_use", "id": "h", "name": "SubagentHandback",
            "input": {"message": "report"}}]);
        let handback_ok = json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "h", "content": "{\"success\":true}"}]}});
        let api_error = json!({"type": "assistant", "isApiErrorMessage": true,
            "apiError": "usage_limit_reached", "error": "rate_limit",
            "message": {"id": "e", "model": "<synthetic>", "stop_reason": "stop_sequence",
                "content": [{"type": "text", "text": "You've hit your 5-hour limit"}]}});
        let interrupted = json!({"type": "user", "message": {"content": [
            {"type": "text", "text": "[Request interrupted by user]"}]}});
        let tool =
            json!([{"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": "ls"}}]);
        let bg = |extra: Value| {
            let mut m = json!({"agentType": "general-purpose", "description": "d",
                "requestShape": "background"});
            m.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Some(m)
        };

        // ok: handback + finished + completed note.
        write_agent(
            &d.0,
            "aok",
            &[prompt("a"), asst(Some("tool_use"), handback), handback_ok],
            bg(json!({"finished": true})),
            400,
        );
        // failed: API error tail, finished true, failed note.
        write_agent(
            &d.0,
            "afail",
            &[
                prompt("b"),
                asst(Some("tool_use"), tool.clone()),
                json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]}}),
                api_error,
            ],
            bg(json!({"finished": true})),
            300,
        );
        // killed: interrupt tail, no "finished" in meta; also a killed note.
        write_agent(
            &d.0,
            "akill",
            &[
                prompt("c"),
                asst(Some("tool_use"), tool.clone()),
                interrupted.clone(),
            ],
            bg(json!({})),
            200,
        );
        // killed with only the note: the tail looks like it is mid-tool.
        write_agent(
            &d.0,
            "anote",
            &[prompt("d"), asst(Some("tool_use"), tool.clone())],
            bg(json!({})),
            150,
        );
        // failed earlier, then resumed and working now: the old note does not apply.
        write_agent(
            &d.0,
            "aresumed",
            &[
                prompt("e"),
                asst(Some("tool_use"), tool.clone()),
                json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]}}),
            ],
            bg(json!({})),
            0,
        );
        // nested: reported to its parent agent's transcript, not the session's.
        write_agent(
            &d.0,
            "anested",
            &[prompt("f"), asst(Some("tool_use"), tool.clone())],
            bg(json!({"parentAgentId": "aparent", "spawnDepth": 2})),
            100,
        );
        // the parent agent itself, still running, with the nested agent's note.
        write_lines(
            &d.0.join("subagents").join("agent-aparent.jsonl"),
            &[
                prompt("g"),
                json!({"type": "attachment", "timestamp": rfc3339(SystemTime::now()),
                "attachment": {"type": "queued_command", "prompt":
                    "<task-notification>\n<task-id>anested</task-id>\n<status>failed</status>\n</task-notification>"}}),
            ],
        );
        // no signals at all, quiet: unknown and inactive.
        write_agent(
            &d.0,
            "aquiet",
            &[
                prompt("h"),
                json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "x"}]}}),
            ],
            bg(json!({})),
            5000,
        );

        let now = SystemTime::now();
        write_lines(
            &d.0.with_extension("jsonl"),
            &[
                json!({"type": "user", "message": {"content": "start"}}),
                notification("aok", "completed", now),
                notification("afail", "failed", now),
                notification("akill", "killed", now),
                notification("anote", "killed", now),
                notification("aresumed", "failed", now - Duration::from_secs(600)),
                // A background Bash command's notification is irrelevant.
                notification("bsvbjfv12", "failed", now),
            ],
        );

        let mut sc = Scanner::default();
        let subs = sc.subagents(&d.0);
        let got = |id: &str| {
            let s = subs
                .iter()
                .find(|s| s.id == id)
                .unwrap_or_else(|| panic!("{id}"));
            (s.state, s.outcome)
        };
        assert_eq!(got("aok"), (State::Done, Outcome::Ok));
        assert_eq!(got("afail"), (State::Done, Outcome::Failed));
        assert_eq!(got("akill"), (State::Done, Outcome::Killed));
        assert_eq!(got("anote"), (State::Done, Outcome::Killed));
        assert_eq!(got("aresumed"), (State::Working, Outcome::Unknown));
        assert_eq!(got("anested"), (State::Done, Outcome::Failed));
        assert_eq!(got("aparent").1, Outcome::Unknown);
        assert_eq!(got("aquiet"), (State::Quiet, Outcome::Unknown));
        assert!(
            subs.iter()
                .filter(|s| s.state == State::Done)
                .all(|s| s.activity.is_none())
        );

        // A note appended later is picked up by the same scanner (incremental read).
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(d.0.with_extension("jsonl"))
            .unwrap();
        use std::io::Write as _;
        writeln!(
            f,
            "{}",
            notification("aquiet", "completed", SystemTime::now())
        )
        .unwrap();
        drop(f);
        let again = sc.subagents(&d.0);
        let q = again.iter().find(|s| s.id == "aquiet").unwrap();
        assert_eq!((q.state, q.outcome), (State::Done, Outcome::Ok));

        // Without the session transcript, the tail rules still catch failure and kill.
        std::fs::remove_file(d.0.with_extension("jsonl")).unwrap();
        let tail_only = Scanner::default().subagents(&d.0);
        let t = |id: &str| tail_only.iter().find(|s| s.id == id).unwrap().outcome;
        assert_eq!(t("aok"), Outcome::Ok);
        assert_eq!(t("afail"), Outcome::Failed);
        assert_eq!(t("akill"), Outcome::Killed);
        assert_eq!(t("anote"), Outcome::Unknown);
    }
}
