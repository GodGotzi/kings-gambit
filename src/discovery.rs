//! Finds Claude Code sessions and their subagents under ~/.claude/projects.
//!
//! Layout (Claude Code 2.x):
//!   ~/.claude/projects/<encoded-cwd>/<session-id>.jsonl                 main transcript
//!   ~/.claude/projects/<encoded-cwd>/<session-id>/subagents/agent-<id>.jsonl
//!   ~/.claude/projects/<encoded-cwd>/<session-id>/subagents/agent-<id>.meta.json

use crate::transcript::{read_head, read_tail, truncate, Tail, TailInfo};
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
}

pub fn projects_root() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir).join("projects"),
        _ => dirs::home_dir().unwrap_or_default().join(".claude").join("projects"),
    }
}

/// Changed within this long counts as working.
const ACTIVE: Duration = Duration::from_secs(20);
/// A pending tool quiet for this long is likely waiting on a human.
const WAITING_AFTER: Duration = Duration::from_secs(6);

fn age(t: SystemTime) -> Duration {
    SystemTime::now().duration_since(t).unwrap_or_default()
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

#[derive(Default)]
pub struct Scanner {
    heads: HashMap<PathBuf, (Option<String>, Option<String>)>,
    tails: HashMap<PathBuf, (SystemTime, TailInfo)>,
}

impl Scanner {
    /// All sessions touched within `window`, plus any in `always` (kg's own).
    pub fn scan(&mut self, window: Duration, always: &[String]) -> Vec<Session> {
        let mut out = Vec::new();
        let Ok(projects) = std::fs::read_dir(projects_root()) else { return out };
        for proj in projects.flatten() {
            let pdir = proj.path();
            let Ok(files) = std::fs::read_dir(&pdir) else { continue };
            for f in files.flatten() {
                let path = f.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Some(id) = path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
                else {
                    continue;
                };
                if id.len() != 36 {
                    continue;
                }
                let Ok(mtime) = f.metadata().and_then(|m| m.modified()) else { continue };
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
        }
    }

    fn tail(&mut self, path: &Path, mtime: SystemTime) -> TailInfo {
        if let Some((t, info)) = self.tails.get(path)
            && *t == mtime {
                return info.clone();
            }
        let info = read_tail(path);
        self.tails.insert(path.to_path_buf(), (mtime, info.clone()));
        info
    }

    pub fn subagents(&mut self, session_dir: &Path) -> Vec<Sub> {
    let mut subs = Vec::new();
    let Ok(entries) = std::fs::read_dir(session_dir.join("subagents")) else { return subs };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_prefix("agent-").and_then(|n| n.strip_suffix(".jsonl")) else {
            continue;
        };
        if id.contains("compact") {
            continue;
        }
        let path = e.path();
        let Ok(mtime) = e.metadata().and_then(|m| m.modified()) else { continue };
        let meta: Value = std::fs::read(path.with_file_name(format!("agent-{id}.meta.json")))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let tail_info = self.tail(&path, mtime);
        let tail = tail_info.tail;
        let state = if meta["finished"].as_bool() == Some(true) || tail == Tail::EndTurn {
            State::Done
        } else {
            classify(mtime, tail)
        };
        subs.push(Sub {
            id: id.to_string(),
            agent_type: meta["agentType"].as_str().unwrap_or("agent").to_string(),
            description: meta["description"].as_str().unwrap_or("").to_string(),
            model: meta["model"].as_str().map(str::to_string),
            depth: meta["spawnDepth"].as_u64().unwrap_or(1),
            path,
            mtime,
            activity: if state == State::Done { None } else { tail_info.activity },
            state,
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
    let home = dirs::home_dir().map(|h| h.to_string_lossy().to_string()).unwrap_or_default();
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
                SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(p.join("subagents")).unwrap();
            TempDir(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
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
            &[prompt("task two"), asst(Some("end_turn"), json!([{"type": "text", "text": "ok"}]))],
            None,
            200,
        );
        // Pending tool, quiet a while: Waiting.
        write_agent(
            &d.0,
            "a3",
            &[prompt("task three"), asst(Some("tool_use"), tool.clone())],
            Some(json!({"agentType": "general-purpose", "description": "Three", "finished": false})),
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
        assert!(sc.subagents(Path::new("/nonexistent/kg/session")).is_empty());
    }
}
