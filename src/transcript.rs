//! Parsing Claude Code JSONL transcripts into displayable items, with
//! incremental tailing so a live agent's file is only read once.

use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug)]
pub enum Item {
    /// A prompt sent to the agent (the user, or the parent agent's task).
    Prompt(String),
    Text(String),
    Thinking(String),
    Tool {
        name: String,
        summary: String,
    },
    Result {
        text: String,
        is_error: bool,
    },
}

/// A transcript file followed incrementally.
pub struct Transcript {
    pub path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    pub items: Vec<Item>,
    pub model: Option<String>,
    out_tokens: HashMap<String, u64>,
    /// tool_use id -> tool name, to recognise whose result is whose.
    tool_names: HashMap<String, String>,
    /// Bumped whenever `items` changes, for render caching.
    pub generation: u64,
}

/// Tools whose results are bookkeeping (e.g. "Async agent launched…"): one line is enough.
const TERSE_RESULT_TOOLS: [&str; 4] = ["Agent", "Task", "SendMessage", "SubagentHandback"];

impl Transcript {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: Vec::new(),
            items: Vec::new(),
            model: None,
            out_tokens: HashMap::new(),
            tool_names: HashMap::new(),
            generation: 0,
        }
    }

    pub fn output_tokens(&self) -> u64 {
        self.out_tokens.values().sum()
    }

    /// Read whatever was appended since the last call.
    pub fn refresh(&mut self) {
        let Ok(mut f) = File::open(&self.path) else {
            return;
        };
        let Ok(meta) = f.metadata() else { return };
        let len = meta.len();
        if len < self.offset {
            // File was truncated or replaced: start over. Keep `generation`
            // monotonic so render caches keyed on it never see a stale match.
            let generation = self.generation + 1;
            *self = Transcript::new(self.path.clone());
            self.generation = generation;
        }
        if len == self.offset {
            return;
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::with_capacity((len - self.offset) as usize);
        if f.take(len - self.offset).read_to_end(&mut buf).is_err() {
            return;
        }
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);

        let mut start = 0;
        let mut changed = false;
        let data = std::mem::take(&mut self.partial);
        for (i, b) in data.iter().enumerate() {
            if *b == b'\n' {
                if let Ok(v) = serde_json::from_slice::<Value>(&data[start..i]) {
                    changed |= self.ingest(&v);
                }
                start = i + 1;
            }
        }
        self.partial = data[start..].to_vec();
        if changed {
            self.generation += 1;
        }
    }

    fn ingest(&mut self, v: &Value) -> bool {
        let before = self.items.len();
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                    return false;
                }
                let content = &v["message"]["content"];
                if let Some(s) = content.as_str() {
                    if let Some(p) = clean_prompt(s) {
                        self.items.push(Item::Prompt(p));
                    }
                } else if let Some(blocks) = content.as_array() {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(p) = b["text"].as_str().and_then(clean_prompt) {
                                    self.items.push(Item::Prompt(p));
                                }
                            }
                            Some("tool_result") => {
                                let mut text = content_text(&b["content"]);
                                let tool = b["tool_use_id"]
                                    .as_str()
                                    .and_then(|id| self.tool_names.get(id));
                                if tool.is_some_and(|t| TERSE_RESULT_TOOLS.contains(&t.as_str())) {
                                    text = truncate(text.lines().next().unwrap_or("").trim(), 100);
                                }
                                self.items.push(Item::Result {
                                    text,
                                    is_error: b["is_error"].as_bool().unwrap_or(false),
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("assistant") => {
                let msg = &v["message"];
                if let Some(m) = msg["model"].as_str()
                    && !m.starts_with('<')
                {
                    self.model = Some(m.to_string());
                }
                if let (Some(id), Some(t)) =
                    (msg["id"].as_str(), msg["usage"]["output_tokens"].as_u64())
                {
                    self.out_tokens.insert(id.to_string(), t);
                }
                if let Some(blocks) = msg["content"].as_array() {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                let t = b["text"].as_str().unwrap_or("").trim();
                                if !t.is_empty() {
                                    self.items.push(Item::Text(t.to_string()));
                                }
                            }
                            Some("thinking") => {
                                let t = b["thinking"].as_str().unwrap_or("").trim();
                                if !t.is_empty() {
                                    self.items.push(Item::Thinking(t.to_string()));
                                }
                            }
                            Some("tool_use") => {
                                if let (Some(id), Some(name)) =
                                    (b["id"].as_str(), b["name"].as_str())
                                {
                                    self.tool_names.insert(id.to_string(), name.to_string());
                                }
                                self.items.push(Item::Tool {
                                    name: b["name"].as_str().unwrap_or("?").to_string(),
                                    summary: tool_summary(&b["input"]),
                                });
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        self.items.len() != before
    }
}

/// Drop harness-injected wrappers; keep what a human would call the prompt.
fn clean_prompt(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.starts_with('<') || t.starts_with("[Request interrupted") {
        return None;
    }
    Some(t.to_string())
}

fn content_text(c: &Value) -> String {
    if let Some(s) = c.as_str() {
        return s.to_string();
    }
    let mut out = Vec::new();
    if let Some(arr) = c.as_array() {
        for b in arr {
            match b["type"].as_str() {
                Some("text") => out.push(b["text"].as_str().unwrap_or("").to_string()),
                Some("image") => out.push("[image]".into()),
                Some(other) => out.push(format!("[{other}]")),
                None => {}
            }
        }
    }
    out.join("\n")
}

pub fn tool_summary(input: &Value) -> String {
    for key in [
        "description",
        "command",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "prompt",
        "skill",
        "subagent_type",
    ] {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            let one_line = s.lines().next().unwrap_or("").to_string();
            return truncate(&one_line, 160);
        }
    }
    truncate(&input.to_string(), 160)
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// What a transcript's tail says about its agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tail {
    /// The last assistant turn ended normally: it is the human's (or parent's) turn.
    EndTurn,
    /// The last assistant message asked for a tool that has no result yet.
    PendingTool,
    /// Something else (a tool result, a prompt): the model is presumably working.
    Other,
    #[default]
    Empty,
}

#[derive(Clone, Default)]
pub struct TailInfo {
    pub tail: Tail,
    pub ai_title: Option<String>,
    /// The tool call in flight, e.g. "Bash  cargo test" (only while working).
    pub activity: Option<String>,
    /// The last entry is an API error Claude Code gave up on (`isApiErrorMessage`,
    /// e.g. a usage limit): the agent stopped there.
    pub api_error: bool,
    /// The last entry is "[Request interrupted …]": the agent was stopped.
    pub interrupted: bool,
}

/// Whether a user entry is the "[Request interrupted by user…]" marker written
/// when an agent is stopped (Esc, TaskStop, or the parent killing it).
fn is_interrupt(v: &Value) -> bool {
    let c = &v["message"]["content"];
    let starts = |s: &str| s.trim_start().starts_with("[Request interrupted");
    match c {
        Value::String(s) => starts(s),
        Value::Array(a) => a
            .iter()
            .any(|b| b["type"] == "text" && b["text"].as_str().is_some_and(starts)),
        _ => false,
    }
}

/// Whether an assistant entry is a synthetic API error message.
fn is_api_error(v: &Value) -> bool {
    v["isApiErrorMessage"].as_bool() == Some(true)
        || v.get("apiError").is_some_and(|e| !e.is_null())
}

/// Read the last chunk of a JSONL file and classify it.
pub fn read_tail(path: &Path) -> TailInfo {
    const CHUNK: u64 = 96 * 1024;
    let mut info = TailInfo::default();
    let Ok(mut f) = File::open(path) else {
        return info;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(CHUNK);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return info;
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return info;
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        lines.next(); // probably cut in half
    }
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("ai-title") => {
                if let Some(t) = v["aiTitle"].as_str() {
                    info.ai_title = Some(t.to_string());
                }
            }
            Some("assistant") => {
                info.tail = match v["message"]["stop_reason"].as_str() {
                    Some("tool_use") => Tail::PendingTool,
                    Some("end_turn") | Some("max_tokens") | Some("stop_sequence") => Tail::EndTurn,
                    _ => {
                        let has_tool = v["message"]["content"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|b| b["type"] == "tool_use"));
                        if has_tool {
                            Tail::PendingTool
                        } else {
                            Tail::Other
                        }
                    }
                };
                let last_tool = v["message"]["content"].as_array().and_then(|a| {
                    a.iter().rev().find(|b| b["type"] == "tool_use").map(|b| {
                        let name = b["name"].as_str().unwrap_or("?");
                        truncate(&format!("{name}  {}", tool_summary(&b["input"])), 80)
                    })
                });
                info.activity = if info.tail == Tail::EndTurn {
                    None
                } else {
                    last_tool
                };
                info.api_error = is_api_error(&v);
                info.interrupted = false;
            }
            Some("user") if v.get("isMeta").and_then(Value::as_bool) != Some(true) => {
                info.tail = Tail::Other;
                info.api_error = false;
                info.interrupted = is_interrupt(&v);
            }
            _ => {}
        }
    }
    info
}

/// A `<task-notification>` a parent received when one of its background tasks
/// (a subagent, or a background command) stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskNote {
    /// As Claude Code writes it: "completed", "failed" or "killed".
    pub status: String,
    /// When the notification was written (the entry's `timestamp`).
    pub at: Option<SystemTime>,
    /// Claude Code's one-line summary, e.g. `Background command "x" failed with exit code 1`.
    pub summary: String,
}

/// The task notifications in one transcript, read incrementally like [`Transcript`].
/// A task that stops several times (resumed with SendMessage) keeps its latest note.
#[derive(Default)]
pub struct TaskNotes {
    offset: u64,
    partial: Vec<u8>,
    pub by_task: HashMap<String, TaskNote>,
}

const NOTE_TAG: &str = "<task-notification>";

impl TaskNotes {
    /// Read whatever was appended to `path` since the last call.
    pub fn refresh(&mut self, path: &Path) {
        let Ok(mut f) = File::open(path) else { return };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            *self = TaskNotes::default();
        }
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.take(len - self.offset).read_to_end(&mut buf).is_err() {
            return;
        }
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let data = std::mem::take(&mut self.partial);
        let mut start = 0;
        for (i, b) in data.iter().enumerate() {
            if *b == b'\n' {
                let raw = &data[start..i];
                let line = match std::str::from_utf8(raw) {
                    Ok(s) => std::borrow::Cow::Borrowed(s),
                    Err(_) => String::from_utf8_lossy(raw),
                };
                // Cheap pre-filter: almost no line is a notification.
                if line.contains(NOTE_TAG)
                    && let Ok(v) = serde_json::from_str::<Value>(&line)
                {
                    for (id, note) in task_notes(&v) {
                        self.by_task.insert(id, note);
                    }
                }
                start = i + 1;
            }
        }
        self.partial = data[start..].to_vec();
    }
}

/// The notifications delivered by one transcript entry. Only the entries that
/// deliver them count (queued, attached or sent as the user prompt); copies
/// inside request dumps, tool results or the model's own text are ignored.
pub fn task_notes(v: &Value) -> Vec<(String, TaskNote)> {
    let Some(text) = note_text(v) else {
        return Vec::new();
    };
    let at = v["timestamp"].as_str().and_then(parse_timestamp);
    text.split(NOTE_TAG)
        .skip(1)
        .filter_map(|n| {
            let n = n.split("</task-notification>").next().unwrap_or(n);
            let id = xml_tag(n, "task-id")?;
            let status = xml_tag(n, "status")?;
            Some((
                id.to_string(),
                TaskNote {
                    status: status.to_string(),
                    at,
                    summary: truncate(xml_tag(n, "summary").unwrap_or(""), 200),
                },
            ))
        })
        .collect()
}

/// The text of an entry that delivers task notifications, if it is one.
fn note_text(v: &Value) -> Option<&str> {
    match v["type"].as_str() {
        Some("queue-operation") if v["operation"] == "enqueue" => v["content"].as_str(),
        Some("attachment") if v["attachment"]["type"] == "queued_command" => {
            v["attachment"]["prompt"].as_str()
        }
        Some("user") => v["message"]["content"].as_str(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Background tasks of a session: `Bash` with `run_in_background`, and `Monitor`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BgKind {
    /// A background shell command (`Bash` with `run_in_background`).
    Shell,
    /// A `Monitor`: a watcher whose output lines arrive as notifications.
    Monitor,
}

/// A background task a session started, as far as its transcript tells.
#[derive(Clone, Debug)]
pub struct BgTask {
    pub id: String,
    pub kind: BgKind,
    /// Claude's description of it, or the command when there is none.
    pub description: String,
    pub command: String,
    /// Where a background command writes its output (shells only).
    pub output: Option<PathBuf>,
    pub started: Option<SystemTime>,
    /// A monitor stops watching after this long, unless it is persistent.
    pub timeout: Option<Duration>,
    /// The latest monitor events (oldest first, capped); see `events_total` for the count.
    pub events: Vec<(Option<SystemTime>, String)>,
    pub events_total: u32,
}

const MAX_EVENTS: usize = 200;

struct PendingTask {
    kind: BgKind,
    description: String,
    command: String,
    at: Option<SystemTime>,
    timeout: Option<Duration>,
}

/// The background tasks in one session transcript, read incrementally like [`TaskNotes`].
#[derive(Default)]
pub struct BgTasks {
    offset: u64,
    partial: Vec<u8>,
    pending: HashMap<String, PendingTask>,
    /// In the order they were started.
    pub tasks: Vec<BgTask>,
}

impl BgTasks {
    pub fn refresh(&mut self, path: &Path) {
        let Ok(mut f) = File::open(path) else { return };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            *self = BgTasks::default();
        }
        if len == self.offset || f.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut buf = Vec::new();
        if f.take(len - self.offset).read_to_end(&mut buf).is_err() {
            return;
        }
        self.offset += buf.len() as u64;
        self.partial.extend_from_slice(&buf);
        let data = std::mem::take(&mut self.partial);
        let mut start = 0;
        for (i, b) in data.iter().enumerate() {
            if *b == b'\n' {
                let raw = &data[start..i];
                let line = match std::str::from_utf8(raw) {
                    Ok(s) => std::borrow::Cow::Borrowed(s),
                    Err(_) => String::from_utf8_lossy(raw),
                };
                // Cheap pre-filter: most lines have nothing to do with background tasks.
                if (line.contains("run_in_background")
                    || line.contains("Monitor")
                    || line.contains("backgroundTaskId")
                    || line.contains("\"taskId\"")
                    || line.contains(NOTE_TAG))
                    && let Ok(v) = serde_json::from_str::<Value>(&line)
                {
                    self.apply(&v);
                }
                start = i + 1;
            }
        }
        self.partial = data[start..].to_vec();
    }

    fn apply(&mut self, v: &Value) {
        let at = v["timestamp"].as_str().and_then(parse_timestamp);
        match v["type"].as_str() {
            Some("assistant") => {
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] != "tool_use" {
                        continue;
                    }
                    let (Some(id), Some(name)) = (b["id"].as_str(), b["name"].as_str()) else {
                        continue;
                    };
                    let inp = &b["input"];
                    let command = inp["command"].as_str().unwrap_or("").to_string();
                    let kind = match name {
                        "Bash" if inp["run_in_background"].as_bool() == Some(true) => BgKind::Shell,
                        "Monitor" => BgKind::Monitor,
                        _ => continue,
                    };
                    let description = inp["description"]
                        .as_str()
                        .filter(|d| !d.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| truncate(command.lines().next().unwrap_or(""), 80));
                    self.pending.insert(
                        id.to_string(),
                        PendingTask {
                            kind,
                            description,
                            command,
                            at,
                            timeout: inp["timeout_ms"].as_u64().map(Duration::from_millis),
                        },
                    );
                }
            }
            Some("user") => {
                let res = &v["toolUseResult"];
                let tid = res["backgroundTaskId"]
                    .as_str()
                    .or_else(|| res["taskId"].as_str());
                if let Some(task_id) = tid {
                    let use_id = v["message"]["content"]
                        .as_array()
                        .and_then(|a| a.iter().find_map(|b| b["tool_use_id"].as_str()));
                    if let Some(p) = use_id.and_then(|u| self.pending.remove(u))
                        && !self.tasks.iter().any(|t| t.id == task_id)
                    {
                        // `persistent` monitors never expire.
                        let timeout = if res["persistent"].as_bool() == Some(true) {
                            None
                        } else {
                            res["timeoutMs"]
                                .as_u64()
                                .map(Duration::from_millis)
                                .or(p.timeout)
                        };
                        self.tasks.push(BgTask {
                            id: task_id.to_string(),
                            kind: p.kind,
                            description: p.description,
                            command: p.command,
                            output: res["backgroundOutputPath"].as_str().map(PathBuf::from),
                            started: p.at.or(at),
                            timeout,
                            events: Vec::new(),
                            events_total: 0,
                        });
                    }
                }
                self.apply_events(v, at);
            }
            _ => self.apply_events(v, at),
        }
    }

    /// Monitor events arrive as `<task-notification>` without a status.
    fn apply_events(&mut self, v: &Value, at: Option<SystemTime>) {
        let Some(text) = note_text(v) else { return };
        for n in text.split(NOTE_TAG).skip(1) {
            let n = n.split("</task-notification>").next().unwrap_or(n);
            if xml_tag(n, "status").is_some() {
                continue;
            }
            let Some(id) = xml_tag(n, "task-id") else {
                continue;
            };
            let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) else {
                continue;
            };
            let ev = xml_tag(n, "event")
                .or_else(|| xml_tag(n, "summary"))
                .unwrap_or("");
            t.events_total += 1;
            t.events.push((at, truncate(ev.trim(), 1000)));
            if t.events.len() > MAX_EVENTS {
                t.events.remove(0);
            }
        }
    }
}

fn xml_tag<'a>(s: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let rest = &s[s.find(&open)? + open.len()..];
    let v = rest[..rest.find(&format!("</{tag}>"))?].trim();
    (!v.is_empty()).then_some(v)
}

/// Parse an RFC 3339 UTC timestamp as Claude Code writes it ("2026-12-03T16:47:50.380Z").
pub fn parse_timestamp(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    let (date, time) = s.split_once('T')?;
    let mut d = date.splitn(3, '-').map(|x| x.parse::<i64>().ok());
    let (y, mo, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.strip_suffix('Z')?;
    let (hms, frac) = time.split_once('.').unwrap_or((time, ""));
    let mut t = hms.splitn(3, ':').map(|x| x.parse::<u64>().ok());
    let (h, mi, sec) = (t.next()??, t.next()??, t.next()??);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&day) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let millis: u64 = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(3).collect();
        format!("{digits:0<3}").parse().ok()?
    };
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = u64::try_from(era * 146_097 + doe - 719_468).ok()?;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec;
    Some(SystemTime::UNIX_EPOCH + Duration::from_millis(secs * 1000 + millis))
}

/// Read the first part of a session file for its cwd and first prompt.
pub fn read_head(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(f) = File::open(path) else {
        return (None, None);
    };
    let mut buf = Vec::new();
    if f.take(256 * 1024).read_to_end(&mut buf).is_err() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&buf);
    let (mut cwd, mut prompt) = (None, None);
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if cwd.is_none() {
            cwd = v["cwd"].as_str().map(str::to_string);
        }
        if prompt.is_none()
            && v["type"] == "user"
            && v.get("isMeta").and_then(Value::as_bool) != Some(true)
        {
            let c = &v["message"]["content"];
            let s = c.as_str().map(str::to_string).or_else(|| {
                c.as_array()?
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .find(|t| !t.trim_start().starts_with('<'))
                    .map(str::to_string)
            });
            prompt = s.and_then(|s| clean_prompt(&s));
        }
        if cwd.is_some() && prompt.is_some() {
            break;
        }
    }
    (cwd, prompt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A unique temp file, removed on drop.
    struct TempFile(PathBuf);

    impl TempFile {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let name = format!(
                "kg-transcript-test-{}-{}-{}.jsonl",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let p = std::env::temp_dir().join(name);
            std::fs::write(&p, b"").unwrap();
            TempFile(p)
        }

        fn append(&self, s: &str) {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&self.0)
                .unwrap();
            f.write_all(s.as_bytes()).unwrap();
        }

        fn append_lines(&self, vals: &[Value]) {
            let mut s = String::new();
            for v in vals {
                s.push_str(&v.to_string());
                s.push('\n');
            }
            self.append(&s);
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn user_str(s: &str) -> Value {
        json!({
            "parentUuid": null, "isSidechain": true, "type": "user",
            "message": {"role": "user", "content": s},
            "cwd": "/home/u/proj", "sessionId": "s"
        })
    }

    fn assistant(id: &str, stop: Option<&str>, content: Value, out: u64) -> Value {
        json!({
            "type": "assistant",
            "message": {
                "id": id, "model": "claude-opus-5-5", "role": "assistant",
                "stop_reason": stop, "type": "message",
                "usage": {"input_tokens": 3, "output_tokens": out},
                "content": content
            }
        })
    }

    fn tool_result(content: Value, is_error: Option<bool>) -> Value {
        let mut block =
            json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": content});
        if let Some(e) = is_error {
            block["is_error"] = json!(e);
        }
        json!({"type": "user", "message": {"role": "user", "content": [block]}})
    }

    fn full_fixture() -> Vec<Value> {
        vec![
            user_str("Fix the bug in main.rs"),
            user_str("<system-reminder>ignore me</system-reminder>"),
            json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "meta prompt"}}),
            json!({"type": "attachment", "attachment": {"type": "deferred_tools_delta"}}),
            assistant(
                "msg_1",
                Some("tool_use"),
                json!([
                    {"type": "thinking", "thinking": "  let me look  ", "signature": "x"},
                    {"type": "text", "text": "Looking now."},
                    {"type": "text", "text": "   "},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                     "input": {"command": "cargo build\n--release", "description": "Build it"}}
                ]),
                42,
            ),
            tool_result(json!("ok: built"), None),
            tool_result(
                json!([
                    {"type": "text", "text": "line a"},
                    {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
                    {"type": "tool_reference", "tool_name": "X"}
                ]),
                Some(false),
            ),
            tool_result(json!("boom"), Some(true)),
        ]
    }

    #[test]
    fn parses_full_fixture() {
        let f = TempFile::new();
        f.append_lines(&full_fixture());
        let mut t = Transcript::new(f.0.clone());
        t.refresh();

        let items = &t.items;
        assert_eq!(items.len(), 7, "{items:#?}");
        assert!(matches!(&items[0], Item::Prompt(p) if p == "Fix the bug in main.rs"));
        assert!(matches!(&items[1], Item::Thinking(s) if s == "let me look"));
        assert!(matches!(&items[2], Item::Text(s) if s == "Looking now."));
        assert!(
            matches!(&items[3], Item::Tool { name, summary } if name == "Bash" && summary == "Build it")
        );
        assert!(matches!(&items[4], Item::Result { text, is_error: false } if text == "ok: built"));
        assert!(matches!(
            &items[5],
            Item::Result { text, is_error: false } if text == "line a\n[image]\n[tool_reference]"
        ));
        assert!(matches!(&items[6], Item::Result { text, is_error: true } if text == "boom"));
        assert_eq!(t.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(t.output_tokens(), 42);
        assert_eq!(t.generation, 1);

        // No new data: nothing changes.
        t.refresh();
        assert_eq!(t.items.len(), 7);
        assert_eq!(t.generation, 1);
    }

    #[test]
    fn user_array_text_blocks_are_cleaned() {
        let f = TempFile::new();
        f.append_lines(&[
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "text", "text": "<command-name>/clear</command-name>"},
                {"type": "text", "text": "[Request interrupted by user]"},
                {"type": "text", "text": "  real prompt  "}
            ]}}),
        ]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.items.len(), 1);
        assert!(matches!(&t.items[0], Item::Prompt(p) if p == "real prompt"));
    }

    #[test]
    fn synthetic_model_is_ignored() {
        let f = TempFile::new();
        f.append_lines(&[
            assistant(
                "a",
                Some("end_turn"),
                json!([{"type": "text", "text": "hi"}]),
                1,
            ),
            json!({"type": "assistant", "message": {"id": "b", "model": "<synthetic>",
                "content": [{"type": "text", "text": "limit"}]}}),
        ]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.model.as_deref(), Some("claude-opus-5-5"));
    }

    #[test]
    fn partial_line_is_parsed_exactly_once() {
        let f = TempFile::new();
        let line = user_str("hello there").to_string();
        let (a, b) = line.split_at(line.len() / 2);
        let mut t = Transcript::new(f.0.clone());

        f.append(a);
        t.refresh();
        assert!(t.items.is_empty());
        assert_eq!(t.generation, 0);

        f.append(b);
        t.refresh();
        assert!(t.items.is_empty(), "no newline yet, must not parse");

        f.append("\n");
        t.refresh();
        assert_eq!(t.items.len(), 1);
        assert!(matches!(&t.items[0], Item::Prompt(p) if p == "hello there"));

        t.refresh();
        assert_eq!(t.items.len(), 1);

        // Split across a multi-byte character too.
        let line = format!("{}\n", user_str("grüße 🚀"));
        let cut = line.find('🚀').unwrap() + 2;
        let bytes = line.as_bytes();
        {
            let mut h = std::fs::OpenOptions::new().append(true).open(&f.0).unwrap();
            h.write_all(&bytes[..cut]).unwrap();
        }
        t.refresh();
        assert_eq!(t.items.len(), 1);
        {
            let mut h = std::fs::OpenOptions::new().append(true).open(&f.0).unwrap();
            h.write_all(&bytes[cut..]).unwrap();
        }
        t.refresh();
        assert_eq!(t.items.len(), 2);
        assert!(matches!(&t.items[1], Item::Prompt(p) if p == "grüße 🚀"));
    }

    #[test]
    fn garbage_lines_are_skipped() {
        let f = TempFile::new();
        f.append("not json\n\n{\"type\":\n");
        f.append_lines(&[user_str("after garbage")]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.items.len(), 1);
    }

    #[test]
    fn truncation_resets_state() {
        let f = TempFile::new();
        f.append_lines(&[
            user_str("first one"),
            assistant(
                "m1",
                Some("end_turn"),
                json!([{"type": "text", "text": "a"}]),
                10,
            ),
        ]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.items.len(), 2);
        assert_eq!(t.output_tokens(), 10);
        let gen_before = t.generation;

        // Replace with a shorter file.
        std::fs::write(&f.0, format!("{}\n", user_str("new"))).unwrap();
        t.refresh();
        assert_eq!(t.items.len(), 1);
        assert!(matches!(&t.items[0], Item::Prompt(p) if p == "new"));
        assert_eq!(t.output_tokens(), 0);
        assert!(t.model.is_none());
        assert!(
            t.generation > gen_before,
            "generation must stay monotonic across a reset"
        );
    }

    #[test]
    fn missing_file_is_harmless() {
        let mut t = Transcript::new(std::env::temp_dir().join("kg-definitely-missing-xyz.jsonl"));
        t.refresh();
        assert!(t.items.is_empty());
        assert_eq!(t.generation, 0);
    }

    #[test]
    fn output_tokens_dedupe_by_message_id() {
        let f = TempFile::new();
        // Claude Code writes one line per content block, all sharing the message id.
        f.append_lines(&[
            assistant(
                "m1",
                None,
                json!([{"type": "thinking", "thinking": "hm"}]),
                5,
            ),
            assistant("m1", None, json!([{"type": "text", "text": "x"}]), 5),
            assistant(
                "m1",
                Some("tool_use"),
                json!([{"type": "tool_use", "name": "Read", "input": {}}]),
                120,
            ),
            assistant(
                "m2",
                Some("end_turn"),
                json!([{"type": "text", "text": "y"}]),
                30,
            ),
        ]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.output_tokens(), 150);
        // A later update for the same id replaces, not adds.
        f.append_lines(&[assistant("m2", Some("end_turn"), json!([]), 31)]);
        t.refresh();
        assert_eq!(t.output_tokens(), 151);
    }

    #[test]
    fn read_tail_end_turn_and_title() {
        let f = TempFile::new();
        f.append_lines(&[
            user_str("go"),
            json!({"type": "ai-title", "aiTitle": "Fixing the build", "sessionId": "s"}),
            assistant(
                "m",
                Some("end_turn"),
                json!([{"type": "text", "text": "done"}]),
                1,
            ),
            json!({"type": "user", "isMeta": true, "message": {"content": "meta"}}),
            json!({"type": "system", "subtype": "turn_duration"}),
        ]);
        let info = read_tail(&f.0);
        assert_eq!(info.tail, Tail::EndTurn);
        assert_eq!(info.ai_title.as_deref(), Some("Fixing the build"));
    }

    #[test]
    fn read_tail_classification() {
        let cases: Vec<(Vec<Value>, Tail)> = vec![
            (vec![], Tail::Empty),
            (
                vec![assistant(
                    "m",
                    Some("tool_use"),
                    json!([{"type": "tool_use", "name": "Bash", "input": {}}]),
                    1,
                )],
                Tail::PendingTool,
            ),
            // No stop_reason (streamed line), but contains tool_use.
            (
                vec![assistant(
                    "m",
                    None,
                    json!([{"type": "tool_use", "name": "Bash", "input": {}}]),
                    1,
                )],
                Tail::PendingTool,
            ),
            (
                vec![assistant(
                    "m",
                    None,
                    json!([{"type": "text", "text": "…"}]),
                    1,
                )],
                Tail::Other,
            ),
            (
                vec![assistant("m", Some("stop_sequence"), json!([]), 0)],
                Tail::EndTurn,
            ),
            (
                vec![assistant("m", Some("max_tokens"), json!([]), 0)],
                Tail::EndTurn,
            ),
            (
                vec![
                    assistant(
                        "m",
                        Some("tool_use"),
                        json!([{"type": "tool_use", "name": "Bash", "input": {}}]),
                        1,
                    ),
                    tool_result(json!("ok"), None),
                ],
                Tail::Other,
            ),
            (vec![user_str("hi")], Tail::Other),
        ];
        for (i, (lines, want)) in cases.into_iter().enumerate() {
            let f = TempFile::new();
            f.append_lines(&lines);
            let info = read_tail(&f.0);
            assert_eq!(info.tail, want, "case {i}");
            assert!(info.ai_title.is_none());
        }
        assert_eq!(
            read_tail(Path::new("/nonexistent/kg/x.jsonl")).tail,
            Tail::Empty
        );
    }

    #[test]
    fn read_tail_large_file_skips_cut_line() {
        let f = TempFile::new();
        let big = "x".repeat(200 * 1024);
        f.append_lines(&[
            json!({"type": "ai-title", "aiTitle": "old title"}),
            user_str(&big),
            assistant("m", Some("end_turn"), json!([]), 0),
        ]);
        let info = read_tail(&f.0);
        assert_eq!(info.tail, Tail::EndTurn);
        assert!(info.ai_title.is_none(), "title is outside the tail window");
    }

    #[test]
    fn read_head_finds_cwd_and_first_real_prompt() {
        let f = TempFile::new();
        f.append_lines(&[
            json!({"type": "permission-mode", "permissionMode": "default"}),
            json!({"type": "user", "isMeta": true, "cwd": "/home/u/proj",
                   "message": {"content": "<local-command-caveat>x</local-command-caveat>"}}),
            json!({"type": "user", "message": {"content": [
                {"type": "text", "text": "<system-reminder>r</system-reminder>"},
                {"type": "text", "text": "Refactor the parser"}
            ]}}),
            user_str("second prompt"),
        ]);
        let (cwd, prompt) = read_head(&f.0);
        assert_eq!(cwd.as_deref(), Some("/home/u/proj"));
        assert_eq!(prompt.as_deref(), Some("Refactor the parser"));
    }

    #[test]
    fn read_head_skips_wrapped_string_prompts_and_handles_is_meta_false() {
        let f = TempFile::new();
        f.append_lines(&[
            user_str("<system-reminder>skip</system-reminder>"),
            json!({"type": "user", "isMeta": false, "message": {"content": "  actual task  "}}),
        ]);
        let (cwd, prompt) = read_head(&f.0);
        assert_eq!(cwd.as_deref(), Some("/home/u/proj"));
        assert_eq!(prompt.as_deref(), Some("actual task"));

        let empty = TempFile::new();
        assert_eq!(read_head(&empty.0), (None, None));
        assert_eq!(
            read_head(Path::new("/nonexistent/kg/y.jsonl")),
            (None, None)
        );
    }

    #[test]
    fn tool_summary_key_precedence() {
        assert_eq!(
            tool_summary(&json!({"command": "ls -la", "description": "List files"})),
            "List files"
        );
        assert_eq!(
            tool_summary(&json!({"pattern": "*.rs", "file_path": "/a/b.rs"})),
            "/a/b.rs"
        );
        assert_eq!(tool_summary(&json!({"path": "/x", "pattern": "foo"})), "/x");
        assert_eq!(tool_summary(&json!({"query": "q", "prompt": "p"})), "q");
        assert_eq!(
            tool_summary(&json!({"subagent_type": "Explore", "prompt": "find"})),
            "find"
        );
        assert_eq!(
            tool_summary(&json!({"subagent_type": "Explore"})),
            "Explore"
        );
        // Only the first line.
        assert_eq!(
            tool_summary(&json!({"command": "echo a\necho b"})),
            "echo a"
        );
        // Non-string value for a key is skipped.
        assert_eq!(
            tool_summary(&json!({"description": 5, "url": "https://x"})),
            "https://x"
        );
        // Fallback: JSON of the input.
        assert_eq!(tool_summary(&json!({"todos": []})), r#"{"todos":[]}"#);
        assert_eq!(tool_summary(&json!(null)), "null");
        // Long values are truncated to 160 chars.
        let long = "é".repeat(500);
        let s = tool_summary(&json!({"command": long}));
        assert_eq!(s.chars().count(), 160);
        assert!(s.ends_with('…'));
    }

    #[test]
    fn truncate_multibyte() {
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello!", 5), "hell…");
        assert_eq!(truncate("", 3), "");
        assert_eq!(truncate("äöüßé", 5), "äöüßé");
        assert_eq!(truncate("äöüßéx", 5), "äöüß…");
        assert_eq!(truncate("🚀🚀🚀", 2), "🚀…");
        assert_eq!(truncate("日本語テキスト", 4), "日本語…");
        assert_eq!(truncate("ab", 1), "…");
    }

    /// The synthetic line Claude Code writes when an agent dies on an API error
    /// (trimmed from a real usage-limit transcript).
    fn api_error_line() -> Value {
        json!({"isSidechain": true, "agentId": "a4e9", "type": "assistant",
            "timestamp": "2026-12-03T16:47:50.369Z",
            "message": {"id": "03519396", "model": "<synthetic>", "role": "assistant",
                "stop_reason": "stop_sequence", "stop_sequence": "", "type": "message",
                "usage": {"input_tokens": 0, "output_tokens": 0},
                "content": [{"type": "text", "text": "You've hit your 5-hour limit · resets 10pm"}]},
            "error": "rate_limit", "apiError": "usage_limit_reached", "isApiErrorMessage": true})
    }

    fn interrupt_line() -> Value {
        json!({"isSidechain": true, "type": "user", "message": {"role": "user",
            "content": [{"type": "text", "text": "[Request interrupted by user]"}]}})
    }

    #[test]
    fn read_tail_flags_api_error_and_interrupt() {
        let tool = json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]);
        let cases: Vec<(Vec<Value>, bool, bool)> = vec![
            // Normal end: neither.
            (
                vec![
                    user_str("go"),
                    assistant(
                        "m",
                        Some("end_turn"),
                        json!([{"type": "text", "text": "ok"}]),
                        1,
                    ),
                ],
                false,
                false,
            ),
            // Died on an API error.
            (
                vec![
                    user_str("go"),
                    assistant("m", Some("tool_use"), tool.clone(), 1),
                    tool_result(json!("ok"), None),
                    api_error_line(),
                ],
                true,
                false,
            ),
            // Killed mid-tool.
            (
                vec![
                    user_str("go"),
                    assistant("m", Some("tool_use"), tool.clone(), 1),
                    interrupt_line(),
                ],
                false,
                true,
            ),
            // Plain-string variant, as for tool-use interrupts.
            (
                vec![user_str("[Request interrupted by user for tool use]")],
                false,
                true,
            ),
            // Resumed after the error / the kill: the flags clear.
            (
                vec![api_error_line(), user_str("please continue")],
                false,
                false,
            ),
            (
                vec![
                    interrupt_line(),
                    user_str("go on"),
                    assistant("m", Some("tool_use"), tool, 1),
                ],
                false,
                false,
            ),
            // An ordinary error tool result is not an API error.
            (vec![tool_result(json!("boom"), Some(true))], false, false),
        ];
        for (i, (lines, api, int)) in cases.into_iter().enumerate() {
            let f = TempFile::new();
            f.append_lines(&lines);
            let info = read_tail(&f.0);
            assert_eq!((info.api_error, info.interrupted), (api, int), "case {i}");
        }
        // isMeta entries after an interrupt do not hide it.
        let f = TempFile::new();
        f.append_lines(&[
            interrupt_line(),
            json!({"type": "user", "isMeta": true, "message": {"content": "x"}}),
        ]);
        assert!(read_tail(&f.0).interrupted);
    }

    fn notification(id: &str, status: &str, summary: &str) -> String {
        format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<tool-use-id>toolu_01</tool-use-id>\n\
             <output-file>/tmp/x/tasks/{id}.output</output-file>\n<status>{status}</status>\n\
             <summary>{summary}</summary>\n</task-notification>"
        )
    }

    #[test]
    fn task_notes_from_delivering_entries_only() {
        let failed = notification(
            "a4e939c2b051f7978",
            "failed",
            "Agent \"UI\" failed: Agent terminated early due to an API error",
        );
        let enqueue = json!({"type": "queue-operation", "operation": "enqueue",
            "timestamp": "2026-12-03T16:47:50.380Z", "sessionId": "s", "content": failed});
        let notes = task_notes(&enqueue);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, "a4e939c2b051f7978");
        assert_eq!(notes[0].1.status, "failed");
        assert_eq!(notes[0].1.at, parse_timestamp("2026-12-03T16:47:50.380Z"));
        assert!(notes[0].1.at.is_some());

        let killed = notification("a5a0", "killed", "Agent \"X\" was stopped by Claude");
        let attach = json!({"type": "attachment", "timestamp": "2026-12-07T18:15:33.248Z",
            "attachment": {"type": "queued_command", "prompt": killed, "commandMode": "task-notification"}});
        assert_eq!(task_notes(&attach)[0].1.status, "killed");
        let user = json!({"type": "user", "message": {"role": "user", "content": notification("b1", "completed", "done")}});
        let n = task_notes(&user);
        assert_eq!(
            (n[0].0.as_str(), n[0].1.status.as_str(), n[0].1.at),
            ("b1", "completed", None)
        );

        // Copies that do not deliver anything are ignored.
        for v in [
            json!({"type": "queue-operation", "operation": "remove", "content": notification("c", "failed", "")}),
            json!({"type": "api-request-blob", "content": notification("c", "failed", "")}),
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": notification("c", "failed", "")}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": notification("c", "failed", "")}]}}),
            json!({"type": "attachment", "attachment": {"type": "prompt_snapshot", "prompt": notification("c", "failed", "")}}),
            // Malformed: no status.
            json!({"type": "user", "message": {"content": "<task-notification><task-id>c</task-id></task-notification>"}}),
        ] {
            assert!(task_notes(&v).is_empty(), "{v}");
        }
        // Two notifications in one prompt.
        let two = json!({"type": "user", "message": {"content":
            format!("{}\n{}", notification("d1", "completed", ""), notification("d2", "killed", ""))}});
        let n = task_notes(&two);
        assert_eq!(
            n.iter()
                .map(|(i, t)| (i.as_str(), t.status.as_str()))
                .collect::<Vec<_>>(),
            [("d1", "completed"), ("d2", "killed")]
        );
    }

    #[test]
    fn task_notes_incremental_latest_wins() {
        let f = TempFile::new();
        let enq = |id: &str, st: &str, ts: &str| {
            json!({"type": "queue-operation", "operation": "enqueue",
            "timestamp": ts, "content": notification(id, st, "")})
        };
        f.append_lines(&[user_str("go"), enq("a1", "failed", "2026-12-03T10:00:00Z")]);
        let mut n = TaskNotes::default();
        n.refresh(&f.0);
        assert_eq!(n.by_task["a1"].status, "failed");

        // Resumed and finished later: the newest note wins. Half a line is not parsed yet.
        let line = format!("{}\n", enq("a1", "completed", "2026-12-03T11:00:00Z"));
        let (a, b) = line.split_at(line.len() / 2);
        f.append(a);
        n.refresh(&f.0);
        assert_eq!(n.by_task["a1"].status, "failed");
        f.append(b);
        n.refresh(&f.0);
        assert_eq!(n.by_task["a1"].status, "completed");
        assert_eq!(n.by_task.len(), 1);

        // Replaced by a shorter file: start over.
        std::fs::write(
            &f.0,
            format!("{}\n", enq("z9", "killed", "2026-12-03T12:00:00Z")),
        )
        .unwrap();
        n.refresh(&f.0);
        assert!(!n.by_task.contains_key("a1"));
        assert_eq!(n.by_task["z9"].status, "killed");

        let mut missing = TaskNotes::default();
        missing.refresh(Path::new("/nonexistent/kg/notes.jsonl"));
        assert!(missing.by_task.is_empty());
    }

    #[test]
    fn timestamps() {
        let at = |s| {
            parse_timestamp(s).map(|t| {
                t.duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
            })
        };
        assert_eq!(at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(at("2000-03-01T00:00:00.5Z"), Some(951_868_800_500));
        assert_eq!(at("2026-12-03T16:47:50.380Z"), Some(1_796_316_470_380));
        assert_eq!(at("2024-02-29T23:59:59.999Z"), Some(1_709_251_199_999));
        for bad in [
            "",
            "2026-12-03",
            "2026-12-03T16:47:50",
            "2026-13-01T00:00:00Z",
            "x-1-1T00:00:00Z",
            "1969-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_timestamp(bad), None, "{bad}");
        }
    }
    #[test]
    fn bg_tasks_track_commands_monitors_and_events() {
        let f = TempFile::new();
        f.append_lines(&[
            json!({"type":"assistant","timestamp":"2026-01-01T10:00:00.000Z","message":{"content":[
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"npm run dev","description":"Dev","run_in_background":true}},
                {"type":"tool_use","id":"t2","name":"Monitor","input":{"command":"tail -f x","description":"Watch","timeout_ms":60000}},
                {"type":"tool_use","id":"t3","name":"Bash","input":{"command":"ls"}}]}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]},
                "toolUseResult":{"backgroundTaskId":"b1","backgroundOutputPath":"/tmp/o.txt"}}),
            json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2"}]},
                "toolUseResult":{"taskId":"m1","timeoutMs":60000,"persistent":false}}),
            json!({"type":"user","timestamp":"2026-01-01T10:00:05.000Z","message":{"content":
                "<task-notification><task-id>m1</task-id><event>boom</event></task-notification>"}}),
        ]);
        let mut b = BgTasks::default();
        b.refresh(&f.0);
        assert_eq!(b.tasks.len(), 2, "plain foreground Bash is not a task");
        assert_eq!(b.tasks[0].kind, BgKind::Shell);
        assert_eq!(
            b.tasks[0].output.as_deref(),
            Some(std::path::Path::new("/tmp/o.txt"))
        );
        assert_eq!(b.tasks[1].kind, BgKind::Monitor);
        assert_eq!(b.tasks[1].events_total, 1);
        assert_eq!(b.tasks[1].events[0].1, "boom");
        assert_eq!(b.tasks[1].timeout, Some(Duration::from_millis(60000)));
        // Incremental: a later refresh adds only the new lines.
        f.append_lines(&[json!({"type":"user","message":{"content":
            "<task-notification><task-id>m1</task-id><event>again</event></task-notification>"}})]);
        b.refresh(&f.0);
        assert_eq!(b.tasks[1].events_total, 2);
    }
}
