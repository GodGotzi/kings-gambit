//! Non-interactive subcommands: `kg ls`, `kg tail`.

use crate::discovery::{ago, short_path, Scanner, Session, State, Sub};
use crate::transcript::{truncate, Item, Transcript};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// How far back `kg tail` looks when resolving an id.
const TAIL_WINDOW: Duration = Duration::from_secs(30 * 86400);
/// Lines of a tool result / thinking block shown unless `--full`.
const MAX_LINES: usize = 8;

/// ANSI styling, enabled only when stdout is a terminal.
#[derive(Clone, Copy)]
struct Style {
    on: bool,
}

impl Style {
    fn detect() -> Self {
        Self { on: std::io::stdout().is_terminal() }
    }
    fn paint(self, code: &str, s: &str) -> String {
        if self.on { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
    fn dim(self, s: &str) -> String {
        self.paint("2", s)
    }
    fn bold(self, s: &str) -> String {
        self.paint("1", s)
    }
    fn state(self, st: State, s: &str) -> String {
        let code = match st {
            State::Working => "32",     // working: green
            State::Waiting => "1;33",   // needs input: gold
            State::YourTurn => "36",    // idle: cyan
            State::Done => "90",        // done: dim gray
            State::Quiet => "2",        // inactive: dim
        };
        self.paint(code, s)
    }
}

/// A closed stdout (`kg ls | head`) is not an error worth reporting.
fn quiet_pipe(r: Result<()>) -> Result<()> {
    match r {
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        r => r,
    }
}

fn secs_ago(t: SystemTime) -> u64 {
    SystemTime::now().duration_since(t).unwrap_or_default().as_secs()
}

fn short_id(id: &str, n: usize) -> &str {
    match id.char_indices().nth(n) {
        Some((i, _)) => &id[..i],
        None => id,
    }
}

// ---------------------------------------------------------------- ls

pub fn ls(window: Duration, json: bool) -> Result<()> {
    quiet_pipe(ls_inner(window, json))
}

fn ls_inner(window: Duration, json: bool) -> Result<()> {
    let sessions = Scanner::default().scan(window, &[]);
    let mut out = std::io::stdout().lock();
    if json {
        let arr: Vec<Value> = sessions.iter().map(session_json).collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&Value::Array(arr))?)?;
        return Ok(());
    }
    let st = Style::detect();
    if sessions.is_empty() {
        writeln!(out, "{}", st.dim("no sessions in the window (try --hours)"))?;
        return Ok(());
    }
    for s in &sessions {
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
            let branch = if i + 1 == s.subs.len() { "└─" } else { "├─" };
            let desc = if sub.description.is_empty() {
                String::new()
            } else {
                format!(" · {}", truncate(&sub.description, 70))
            };
            writeln!(
                out,
                "  {} {} {}  {}{}  {}  {}",
                st.dim(branch),
                st.state(sub.state, "●"),
                short_id(&sub.id, 10),
                st.dim(&sub.agent_type),
                desc,
                st.state(sub.state, sub.state.label()),
                st.dim(&ago(sub.mtime)),
            )?;
        }
    }
    Ok(())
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
        "last_active_secs_ago": secs_ago(s.mtime),
        "transcript": s.path.to_string_lossy(),
    })
}

// ---------------------------------------------------------------- tail

/// What an id resolved to.
struct Target {
    path: PathBuf,
    header: String,
}

fn resolve(id: &str) -> Result<Target> {
    let q = id.trim();
    let q = q.strip_prefix("agent-").unwrap_or(q);
    if q.is_empty() {
        bail!("empty id");
    }
    let sessions = Scanner::default().scan(TAIL_WINDOW, &[]);
    let mut matches: Vec<(String, Target)> = Vec::new();
    for s in &sessions {
        if s.id.starts_with(q) {
            matches.push((
                format!("session {}  {}", s.id, s.title),
                Target {
                    path: s.path.clone(),
                    header: format!("Session {}  {}  {}", s.id, s.title, short_path(&s.cwd)),
                },
            ));
        }
        for sub in &s.subs {
            if sub.id.starts_with(q) {
                let desc = if sub.description.is_empty() { "(no description)" } else { &sub.description };
                matches.push((
                    format!("subagent {}  {} · {}", sub.id, sub.agent_type, desc),
                    Target {
                        path: sub.path.clone(),
                        header: format!(
                            "Subagent {}  {} · {}  (session {})",
                            sub.id,
                            sub.agent_type,
                            desc,
                            short_id(&s.id, 8)
                        ),
                    },
                ));
            }
        }
    }
    match matches.len() {
        0 => bail!("no session or subagent matches '{id}' (searched the last 30 days)"),
        1 => Ok(matches.pop().unwrap().1),
        n => {
            if let Some(i) = matches.iter().position(|(_, t)| {
                t.path.file_stem().and_then(|s| s.to_str()).map(|s| s.trim_start_matches("agent-"))
                    == Some(q)
            }) {
                return Ok(matches.swap_remove(i).1);
            }
            const SHOW: usize = 15;
            let mut list: Vec<String> =
                matches.iter().take(SHOW).map(|(l, _)| format!("  {l}")).collect();
            if n > SHOW {
                list.push(format!("  … and {} more", n - SHOW));
            }
            bail!("'{id}' is ambiguous ({n} matches); use a longer prefix:\n{}", list.join("\n"))
        }
    }
}

pub fn tail(id: &str, follow: bool, items: usize, full: bool) -> Result<()> {
    quiet_pipe(tail_inner(id, follow, items, full))
}

fn tail_inner(id: &str, follow: bool, items: usize, full: bool) -> Result<()> {
    let target = resolve(id)?;
    let st = Style::detect();
    let mut t = Transcript::new(target.path.clone());
    t.refresh();

    let mut out = std::io::stdout().lock();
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
    let start = if items == 0 { 0 } else { t.items.len().saturating_sub(items) };
    if start > 0 {
        writeln!(out, "{}", st.dim(&format!("  … {start} earlier items")))?;
    }
    writeln!(out)?;
    for it in &t.items[start..] {
        print_item(&mut out, st, it, full)?;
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
            print_item(&mut out, st, it, full)?;
        }
        out.flush()?;
        shown = t.items.len();
    }
}

fn print_item(out: &mut impl Write, st: Style, it: &Item, full: bool) -> Result<()> {
    match it {
        Item::Prompt(p) => {
            let mut lines = p.lines();
            writeln!(out, "{} {}", st.paint("1;36", "❯"), st.bold(lines.next().unwrap_or("")))?;
            for l in lines {
                writeln!(out, "  {}", st.bold(l))?;
            }
        }
        Item::Text(t) => {
            let mut lines = t.lines();
            writeln!(out, "{} {}", st.paint("37", "●"), lines.next().unwrap_or(""))?;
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
            writeln!(out, "{} {}({})", st.paint("35", "⏺"), st.bold(name), summary)?;
        }
        Item::Result { text, is_error } => {
            let (lines, more) = clip(text, full);
            if lines.is_empty() {
                writeln!(out, "  {}", st.dim("⎿ (empty)"))?;
            }
            for (i, l) in lines.iter().enumerate() {
                let lead = if i == 0 { "  ⎿ " } else { "    " };
                let body = if *is_error { st.paint("31", l) } else { st.dim(l) };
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
    let shown = all.into_iter().take(MAX_LINES).map(|l| truncate(l, 240)).collect();
    (shown, hidden)
}
