//! Parsing Claude Code JSONL transcripts into displayable items, with
//! incremental tailing so a live agent's file is only read once.

use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub enum Item {
    /// A prompt sent to the agent (the user, or the parent agent's task).
    Prompt(String),
    Text(String),
    Thinking(String),
    Tool { name: String, summary: String },
    Result { text: String, is_error: bool },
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
        let Ok(mut f) = File::open(&self.path) else { return };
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
                                let tool = b["tool_use_id"].as_str().and_then(|id| self.tool_names.get(id));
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
                    && !m.starts_with('<') {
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
                                if let (Some(id), Some(name)) = (b["id"].as_str(), b["name"].as_str()) {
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
        "description", "command", "file_path", "path", "pattern", "url", "query", "prompt",
        "skill", "subagent_type",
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tail {
    /// The last assistant turn ended normally: it is the human's (or parent's) turn.
    EndTurn,
    /// The last assistant message asked for a tool that has no result yet.
    PendingTool,
    /// Something else (a tool result, a prompt): the model is presumably working.
    Other,
    Empty,
}

#[derive(Clone)]
pub struct TailInfo {
    pub tail: Tail,
    pub ai_title: Option<String>,
    /// The tool call in flight, e.g. "Bash  cargo test" (only while working).
    pub activity: Option<String>,
}

/// Read the last chunk of a JSONL file and classify it.
pub fn read_tail(path: &Path) -> TailInfo {
    const CHUNK: u64 = 96 * 1024;
    let mut info = TailInfo { tail: Tail::Empty, ai_title: None, activity: None };
    let Ok(mut f) = File::open(path) else { return info };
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
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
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
                        if has_tool { Tail::PendingTool } else { Tail::Other }
                    }
                };
                let last_tool = v["message"]["content"].as_array().and_then(|a| {
                    a.iter().rev().find(|b| b["type"] == "tool_use").map(|b| {
                        let name = b["name"].as_str().unwrap_or("?");
                        truncate(&format!("{name}  {}", tool_summary(&b["input"])), 80)
                    })
                });
                info.activity = if info.tail == Tail::EndTurn { None } else { last_tool };
            }
            Some("user") if v.get("isMeta").and_then(Value::as_bool) != Some(true) => {
                info.tail = Tail::Other;
            }
            _ => {}
        }
    }
    info
}

/// Read the first part of a session file for its cwd and first prompt.
pub fn read_head(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(f) = File::open(path) else { return (None, None) };
    let mut buf = Vec::new();
    if f.take(256 * 1024).read_to_end(&mut buf).is_err() {
        return (None, None);
    }
    let text = String::from_utf8_lossy(&buf);
    let (mut cwd, mut prompt) = (None, None);
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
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
            let mut f = std::fs::OpenOptions::new().append(true).open(&self.0).unwrap();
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
        let mut block = json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": content});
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
        f.append_lines(&[json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "text", "text": "<command-name>/clear</command-name>"},
            {"type": "text", "text": "[Request interrupted by user]"},
            {"type": "text", "text": "  real prompt  "}
        ]}})]);
        let mut t = Transcript::new(f.0.clone());
        t.refresh();
        assert_eq!(t.items.len(), 1);
        assert!(matches!(&t.items[0], Item::Prompt(p) if p == "real prompt"));
    }

    #[test]
    fn synthetic_model_is_ignored() {
        let f = TempFile::new();
        f.append_lines(&[
            assistant("a", Some("end_turn"), json!([{"type": "text", "text": "hi"}]), 1),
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
            assistant("m1", Some("end_turn"), json!([{"type": "text", "text": "a"}]), 10),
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
        assert!(t.generation > gen_before, "generation must stay monotonic across a reset");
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
            assistant("m1", None, json!([{"type": "thinking", "thinking": "hm"}]), 5),
            assistant("m1", None, json!([{"type": "text", "text": "x"}]), 5),
            assistant("m1", Some("tool_use"), json!([{"type": "tool_use", "name": "Read", "input": {}}]), 120),
            assistant("m2", Some("end_turn"), json!([{"type": "text", "text": "y"}]), 30),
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
            assistant("m", Some("end_turn"), json!([{"type": "text", "text": "done"}]), 1),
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
                vec![assistant("m", Some("tool_use"), json!([{"type": "tool_use", "name": "Bash", "input": {}}]), 1)],
                Tail::PendingTool,
            ),
            // No stop_reason (streamed line), but contains tool_use.
            (
                vec![assistant("m", None, json!([{"type": "tool_use", "name": "Bash", "input": {}}]), 1)],
                Tail::PendingTool,
            ),
            (vec![assistant("m", None, json!([{"type": "text", "text": "…"}]), 1)], Tail::Other),
            (vec![assistant("m", Some("stop_sequence"), json!([]), 0)], Tail::EndTurn),
            (vec![assistant("m", Some("max_tokens"), json!([]), 0)], Tail::EndTurn),
            (
                vec![
                    assistant("m", Some("tool_use"), json!([{"type": "tool_use", "name": "Bash", "input": {}}]), 1),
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
        assert_eq!(read_tail(Path::new("/nonexistent/kg/x.jsonl")).tail, Tail::Empty);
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
        assert_eq!(read_head(Path::new("/nonexistent/kg/y.jsonl")), (None, None));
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
        assert_eq!(tool_summary(&json!({"subagent_type": "Explore", "prompt": "find"})), "find");
        assert_eq!(tool_summary(&json!({"subagent_type": "Explore"})), "Explore");
        // Only the first line.
        assert_eq!(tool_summary(&json!({"command": "echo a\necho b"})), "echo a");
        // Non-string value for a key is skipped.
        assert_eq!(tool_summary(&json!({"description": 5, "url": "https://x"})), "https://x");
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
}
