//! The project file tree (bottom-left panel): every file, with changed ones
//! marked by status letter and `+N −M` line counts, directories summed.

use crate::changes::{Entry, Snapshot, Status};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph};
use std::collections::HashSet;
use std::path::PathBuf;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: Color = Color::Rgb(180, 140, 255);
const DIM: Color = Color::DarkGray;
const GOLD: Color = Color::Rgb(232, 185, 35);
const SEL_BG: Color = Color::Rgb(45, 40, 62);
const BTN_BG: Color = Color::Rgb(50, 50, 64);
const DIR_FG: Color = Color::Rgb(130, 170, 255);
/// Narrowest the name column may get before the right-hand columns are dropped.
const NAME_MIN: usize = 8;

#[derive(Default)]
pub struct TreeState {
    expanded: HashSet<String>,
    /// Directories already seen (so auto-expansion happens only once).
    seen: HashSet<String>,
    selected: Option<String>,
    offset: usize,
    only_changed: bool,
    /// Show the launch directory instead of the selected session's (toggled in the app).
    pub pinned: bool,
    /// Scroll the selection into view at the next draw.
    follow: bool,
    last_h: usize,
    root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeEvent {
    None,
    OpenFile(String),
    Toggled,
}

#[derive(Default)]
pub struct TreeHits {
    pub rows: Vec<(Rect, String, bool)>,
    pub toggle_changed: Option<Rect>,
}

/// One visible line of the tree.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    /// Path of the entry (for compacted chains: the deepest directory).
    pub path: String,
    pub label: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    pub status: Option<Status>,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

fn depth_of(p: &str) -> usize {
    p.matches('/').count()
}

fn basename(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn is_changed(e: &Entry, cd: &HashSet<&str>) -> bool {
    e.status.is_some() || e.added > 0 || e.removed > 0 || (e.is_dir && cd.contains(e.path.as_str()))
}

/// Directories that contain at least one changed entry.
fn changed_dirs(snap: &Snapshot) -> HashSet<&str> {
    let mut set = HashSet::new();
    for e in &snap.entries {
        if e.status.is_some() || e.added > 0 || e.removed > 0 {
            let mut p = e.path.as_str();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                if !set.insert(p) {
                    break;
                }
            }
        }
    }
    set
}

/// If directory `i` has exactly one child and it is a directory, its index.
fn single_child_dir(ents: &[Entry], depths: &[usize], i: usize) -> Option<usize> {
    if !ents[i].is_dir {
        return None;
    }
    let d = depths[i];
    let j = i + 1;
    if j >= ents.len() || depths[j] != d + 1 || !ents[j].is_dir {
        return None;
    }
    for &dk in &depths[j + 1..] {
        if dk <= d {
            break;
        }
        if dk == d + 1 {
            return None;
        }
    }
    Some(j)
}

pub fn build_rows(snap: &Snapshot, expanded: &HashSet<String>, only_changed: bool) -> Vec<Row> {
    let ents = &snap.entries;
    let depths: Vec<usize> = ents.iter().map(|e| depth_of(&e.path)).collect();
    let cd = changed_dirs(snap);
    let mut rows = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < ents.len() {
        let e = &ents[i];
        let d = depths[i];
        if only_changed && !is_changed(e, &cd) {
            i += 1;
            continue;
        }
        let mut last = i;
        let mut label = basename(&e.path).to_string();
        while let Some(next) = single_child_dir(ents, &depths, last) {
            last = next;
            label.push('/');
            label.push_str(basename(&ents[next].path));
        }
        while stack.last().is_some_and(|&t| t >= d) {
            stack.pop();
        }
        let le = &ents[last];
        let open = le.is_dir && expanded.contains(&le.path);
        rows.push(Row {
            path: le.path.clone(),
            label,
            depth: stack.len(),
            is_dir: le.is_dir,
            expanded: open,
            status: le.status,
            added: le.added,
            removed: le.removed,
            binary: le.binary,
        });
        i = last + 1;
        if le.is_dir {
            stack.push(d);
            if !open {
                while i < ents.len() && depths[i] > depths[last] {
                    i += 1;
                }
            }
        }
    }
    rows
}

impl TreeState {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn selected_path(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Forget expansion/selection/scroll (the project root changed).
    pub fn reset(&mut self) {
        let (only_changed, pinned) = (self.only_changed, self.pinned);
        *self = Self::new();
        self.only_changed = only_changed;
        self.pinned = pinned;
    }

    /// Notice a changed root and auto-expand directories with changes once.
    fn sync(&mut self, snap: &Snapshot) {
        if snap.root != self.root {
            self.reset();
            self.root = snap.root.clone();
        }
        let cd = changed_dirs(snap);
        for e in snap.entries.iter().filter(|e| e.is_dir) {
            if !self.seen.contains(&e.path) {
                self.seen.insert(e.path.clone());
                if is_changed(e, &cd) {
                    self.expanded.insert(e.path.clone());
                }
            }
        }
    }

    fn rows(&mut self, snap: &Snapshot) -> Vec<Row> {
        self.sync(snap);
        build_rows(snap, &self.expanded, self.only_changed)
    }

    /// Index of the selected row; falls back to a compacted chain, an ancestor, or 0.
    fn sel_index(&self, rows: &[Row]) -> usize {
        let Some(sel) = self.selected.as_deref() else {
            return 0;
        };
        if let Some(i) = rows.iter().position(|r| r.path == sel) {
            return i;
        }
        let prefix = format!("{sel}/");
        if let Some(i) = rows.iter().position(|r| r.path.starts_with(&prefix)) {
            return i;
        }
        let mut p = sel;
        while let Some(i) = p.rfind('/') {
            p = &p[..i];
            if let Some(i) = rows.iter().position(|r| r.path == p) {
                return i;
            }
        }
        0
    }

    fn ensure_visible(&mut self, idx: usize, h: usize) {
        let h = h.max(1);
        if idx < self.offset {
            self.offset = idx;
        } else if idx >= self.offset + h {
            self.offset = idx + 1 - h;
        }
    }

    fn move_to(&mut self, rows: &[Row], idx: usize, h: usize) {
        self.selected = Some(rows[idx].path.clone());
        self.follow = true;
        self.ensure_visible(idx, h);
    }

    fn toggle(&mut self, path: &str) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_string());
        }
    }

    pub fn key(&mut self, snap: &Snapshot, k: KeyEvent, visible_rows: usize) -> TreeEvent {
        if k.kind == KeyEventKind::Release
            || k.modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return TreeEvent::None;
        }
        if k.code == KeyCode::Char('c') {
            self.sync(snap);
            self.only_changed = !self.only_changed;
            self.follow = true;
            return TreeEvent::Toggled;
        }
        let rows = self.rows(snap);
        if rows.is_empty() {
            return TreeEvent::None;
        }
        let idx = self.sel_index(&rows);
        let last = rows.len() - 1;
        let page = visible_rows.max(1);
        let row = &rows[idx];
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_to(&rows, idx.saturating_sub(1), page),
            KeyCode::Down | KeyCode::Char('j') => self.move_to(&rows, (idx + 1).min(last), page),
            KeyCode::PageUp => self.move_to(&rows, idx.saturating_sub(page), page),
            KeyCode::PageDown => self.move_to(&rows, (idx + page).min(last), page),
            KeyCode::Home => self.move_to(&rows, 0, page),
            KeyCode::End => self.move_to(&rows, last, page),
            KeyCode::Left | KeyCode::Char('h') => {
                if row.is_dir && row.expanded {
                    self.selected = Some(row.path.clone());
                    self.expanded.remove(&row.path);
                    return TreeEvent::Toggled;
                }
                if let Some(j) = (0..idx).rev().find(|&j| rows[j].depth < row.depth) {
                    self.move_to(&rows, j, page);
                } else {
                    self.move_to(&rows, idx, page);
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if row.is_dir && !row.expanded {
                    self.selected = Some(row.path.clone());
                    self.expanded.insert(row.path.clone());
                    return TreeEvent::Toggled;
                }
                if row.is_dir && idx < last && rows[idx + 1].depth > row.depth {
                    self.move_to(&rows, idx + 1, page);
                } else {
                    self.move_to(&rows, idx, page);
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.move_to(&rows, idx, page);
                if row.is_dir {
                    self.toggle(&row.path);
                    return TreeEvent::Toggled;
                }
                return TreeEvent::OpenFile(row.path.clone());
            }
            KeyCode::Char('n') => self.jump_next_changed(snap, page),
            _ => {}
        }
        TreeEvent::None
    }

    /// Select the next changed file after the selection (wrapping), expanding
    /// its parents.
    fn jump_next_changed(&mut self, snap: &Snapshot, page: usize) {
        let ents = &snap.entries;
        let start = self
            .selected
            .as_deref()
            .and_then(|s| ents.iter().position(|e| e.path == s))
            .map_or(0, |i| i + 1);
        let hit = (0..ents.len())
            .map(|o| (start + o) % ents.len())
            .find(|&i| !ents[i].is_dir && ents[i].status.is_some());
        let Some(i) = hit else { return };
        let path = ents[i].path.clone();
        let mut p = path.as_str();
        while let Some(j) = p.rfind('/') {
            p = &p[..j];
            self.expanded.insert(p.to_string());
        }
        self.selected = Some(path);
        self.follow = true;
        let rows = build_rows(snap, &self.expanded, self.only_changed);
        let idx = self.sel_index(&rows);
        self.ensure_visible(idx, page);
    }

    pub fn click(&mut self, hits: &TreeHits, x: u16, y: u16) -> TreeEvent {
        let pos = Position::new(x, y);
        if hits.toggle_changed.is_some_and(|r| r.contains(pos)) {
            self.only_changed = !self.only_changed;
            return TreeEvent::Toggled;
        }
        let Some((_, path, is_dir)) = hits.rows.iter().find(|(r, _, _)| r.contains(pos)) else {
            return TreeEvent::None;
        };
        self.selected = Some(path.clone());
        if *is_dir {
            self.toggle(path);
            TreeEvent::Toggled
        } else {
            TreeEvent::OpenFile(path.clone())
        }
    }

    pub fn scroll(&mut self, snap: &Snapshot, delta: i32) {
        let n = self.rows(snap).len();
        let max = n.saturating_sub(self.last_h.max(1));
        let off = (self.offset as i64 + delta as i64).clamp(0, max as i64);
        self.offset = off as usize;
        self.follow = false;
    }
}

fn status_letter(s: Status) -> char {
    match s {
        Status::Modified => 'M',
        Status::Added => 'A',
        Status::Deleted => 'D',
        Status::Renamed => 'R',
        Status::Untracked => '?',
        Status::Conflict => 'U',
    }
}

fn status_color(s: Status) -> Color {
    match s {
        Status::Modified => Color::Yellow,
        Status::Added => Color::Green,
        Status::Deleted => Color::Red,
        Status::Renamed => Color::Cyan,
        Status::Untracked => Color::LightMagenta,
        Status::Conflict => Color::LightRed,
    }
}

/// Truncate to `max` display columns, ending in `…` when cut.
fn ellipsize(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// Column widths shared by every row so the `+N −M` columns line up.
struct Cols {
    wa: usize,
    wr: usize,
    bin: bool,
    letter: bool,
}

impl Cols {
    fn of(rows: &[Row]) -> Cols {
        let digits = |n: u32| n.to_string().len();
        Cols {
            wa: rows
                .iter()
                .filter(|r| r.added > 0)
                .map(|r| digits(r.added))
                .max()
                .unwrap_or(0),
            wr: rows
                .iter()
                .filter(|r| r.removed > 0)
                .map(|r| digits(r.removed))
                .max()
                .unwrap_or(0),
            bin: rows.iter().any(|r| r.binary),
            letter: rows.iter().any(|r| r.status.is_some()),
        }
    }

    fn counts_w(&self) -> usize {
        let a = if self.wa > 0 { self.wa + 1 } else { 0 };
        let r = if self.wr > 0 { self.wr + 1 } else { 0 };
        let both = if a > 0 && r > 0 { 1 } else { 0 };
        (a + both + r).max(if self.bin { 3 } else { 0 })
    }

    fn letter_w(&self) -> usize {
        if self.letter { 2 } else { 0 }
    }

    /// Width of the right-hand block at a detail level (2 full, 1 letter, 0 none).
    fn right_w(&self, level: u8) -> usize {
        match level {
            2 => self.counts_w() + self.letter_w(),
            1 => self.letter_w(),
            _ => 0,
        }
    }

    fn spans(&self, row: &Row, level: u8) -> Vec<Span<'static>> {
        let mut out = Vec::new();
        if level >= 2 && self.counts_w() > 0 {
            let cw = self.counts_w();
            if row.binary {
                out.push(Span::styled(
                    format!("{:>cw$}", "bin"),
                    Style::default().fg(DIM),
                ));
            } else {
                let a = if self.wa == 0 {
                    String::new()
                } else if row.added > 0 {
                    format!("+{:>w$}", row.added, w = self.wa)
                } else {
                    " ".repeat(self.wa + 1)
                };
                let r = if self.wr == 0 {
                    String::new()
                } else if row.removed > 0 {
                    format!("−{:>w$}", row.removed, w = self.wr)
                } else {
                    " ".repeat(self.wr + 1)
                };
                let sep = if self.wa > 0 && self.wr > 0 { " " } else { "" };
                let used = a.width() + sep.len() + r.width();
                out.push(Span::raw(" ".repeat(cw.saturating_sub(used))));
                out.push(Span::styled(a, Style::default().fg(Color::Green)));
                out.push(Span::raw(sep));
                out.push(Span::styled(r, Style::default().fg(Color::Red)));
            }
        }
        if level >= 1 && self.letter_w() > 0 {
            match row.status {
                Some(s) => out.push(Span::styled(
                    format!(" {}", status_letter(s)),
                    Style::default().fg(status_color(s)).bold(),
                )),
                None => out.push(Span::raw("  ")),
            }
        }
        out
    }
}

fn row_line(row: &Row, w: usize, cols: &Cols, level: u8, selected: bool) -> Line<'static> {
    let right_w = cols.right_w(level);
    let right_reserve = if right_w > 0 { right_w + 1 } else { 0 };
    let indent = (row.depth * 2).min(w.saturating_sub(2 + 4 + right_reserve)) / 2 * 2;
    let name_room = w.saturating_sub(indent + 2 + right_reserve);
    let name = ellipsize(&row.label, name_room);

    let name_style = if row.is_dir {
        Style::default().fg(DIR_FG)
    } else {
        match row.status {
            Some(Status::Deleted) => Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::CROSSED_OUT),
            Some(s) => Style::default().fg(status_color(s)),
            None => Style::default().fg(Color::Gray),
        }
    };
    let marker = if row.is_dir {
        if row.expanded { "▾ " } else { "▸ " }
    } else {
        "  "
    };
    let mut spans = vec![
        Span::styled("│ ".repeat(indent / 2), Style::default().fg(DIM)),
        Span::styled(marker, Style::default().fg(DIM)),
        Span::styled(name, name_style),
    ];
    let used: usize = spans.iter().map(|s| s.width()).sum();
    if right_w > 0 {
        spans.push(Span::raw(" ".repeat(w.saturating_sub(used + right_w))));
        spans.extend(cols.spans(row, level));
    }
    let mut line = Line::from(spans);
    let used = line.width();
    if used < w {
        line.spans.push(Span::raw(" ".repeat(w - used)));
    }
    if selected {
        line.style(Style::default().bg(SEL_BG))
    } else {
        line
    }
}

fn title_spans(snap: &Snapshot, full: bool, counts: bool, pinned: bool) -> Vec<Span<'static>> {
    let mut v = vec![Span::raw(" Files ").bold()];
    if pinned {
        v.push(Span::styled("⌂ launch dir ", Style::default().fg(GOLD)));
    }
    if full && snap.total_files_changed > 0 {
        v.push(Span::styled(
            format!(" {} changed", snap.total_files_changed),
            Style::default().fg(Color::Gray),
        ));
        if counts {
            v.push(Span::styled(
                format!(" +{}", snap.total_added),
                Style::default().fg(Color::Green),
            ));
            v.push(Span::styled(
                format!(" −{} ", snap.total_removed),
                Style::default().fg(Color::Red),
            ));
        } else {
            v.push(Span::raw(" "));
        }
    }
    v
}

fn spans_width(v: &[Span<'_>]) -> usize {
    v.iter().map(|s| s.width()).sum()
}

pub fn draw(
    f: &mut Frame,
    area: Rect,
    state: &mut TreeState,
    snap: &Snapshot,
    focused: bool,
) -> TreeHits {
    let mut hits = TreeHits::default();
    // Longest title that still leaves room for the smallest chip.
    let min_chip = 3 + 2;
    let title = [(true, true), (true, false), (false, false)]
        .into_iter()
        .map(|(a, b)| title_spans(snap, a, b, state.pinned))
        .find(|t| spans_width(t) + min_chip + 2 <= area.width as usize)
        .unwrap_or_else(|| title_spans(snap, false, false, state.pinned));
    let tw = spans_width(&title);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(if focused { ACCENT } else { DIM }))
        .title(Line::from(title));
    let inner = block.inner(area);
    f.render_widget(block, area);

    // "changed only" chip on the top border, right-aligned.
    let chip_style = if state.only_changed {
        Style::default().fg(Color::Black).bg(ACCENT).bold()
    } else {
        Style::default().fg(Color::Gray).bg(BTN_BG)
    };
    for label in [" changed only ", " changed ", " Δ "] {
        let cw = label.width();
        if area.height > 0 && tw + cw + 2 <= area.width as usize {
            let r = Rect::new(area.right() - 1 - cw as u16, area.y, cw as u16, 1);
            f.render_widget(Paragraph::new(Span::styled(label, chip_style)), r);
            hits.toggle_changed = Some(r);
            break;
        }
    }

    if inner.width == 0 || inner.height == 0 {
        return hits;
    }
    let msg = if snap.entries.is_empty() {
        Some(if snap.root.as_os_str().is_empty() {
            "no session selected"
        } else {
            "no files"
        })
    } else {
        None
    };
    state.last_h = inner.height as usize;
    let centered = |f: &mut Frame, m: &'static str| {
        let p =
            Paragraph::new(Line::styled(m, Style::default().fg(DIM))).alignment(Alignment::Center);
        let y = inner.y + inner.height.saturating_sub(1) / 2;
        f.render_widget(p, Rect::new(inner.x, y, inner.width, 1));
    };
    if let Some(m) = msg {
        centered(f, m);
        return hits;
    }

    let rows = state.rows(snap);
    let h = inner.height as usize;
    if rows.is_empty() {
        centered(f, "no changes");
        return hits;
    }
    if state.selected.is_none() {
        state.selected = Some(rows[0].path.clone());
    }
    let sel = state.sel_index(&rows);
    state.offset = state.offset.min(rows.len().saturating_sub(h));
    if state.follow {
        state.ensure_visible(sel, h);
        state.follow = false;
    }

    let w = inner.width as usize;
    let cols = Cols::of(&rows);
    let level = [2u8, 1, 0]
        .into_iter()
        .find(|&l| {
            let rw = cols.right_w(l);
            rw == 0 || 2 + NAME_MIN + 1 + rw <= w
        })
        .unwrap_or(0);
    let mut lines = Vec::new();
    for (i, row) in rows.iter().enumerate().skip(state.offset).take(h) {
        lines.push(row_line(row, w, &cols, level, i == sel));
        hits.rows.push((
            Rect::new(inner.x, inner.y + (i - state.offset) as u16, inner.width, 1),
            row.path.clone(),
            row.is_dir,
        ));
    }
    f.render_widget(Paragraph::new(lines), inner);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventState;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn ent(path: &str, is_dir: bool, st: Option<Status>, a: u32, r: u32) -> Entry {
        Entry {
            path: path.into(),
            is_dir,
            status: st,
            added: a,
            removed: r,
            binary: false,
        }
    }

    fn snap() -> Snapshot {
        let m = Some(Status::Modified);
        Snapshot {
            root: "/p".into(),
            is_repo: true,
            entries: vec![
                ent("docs", true, None, 0, 0),
                ent("docs/guide", true, None, 0, 0),
                ent("docs/guide/a.md", false, None, 0, 0),
                ent("src", true, m, 12, 4),
                ent("src/ui", true, m, 10, 4),
                ent("src/ui/x.rs", false, m, 10, 4),
                ent("src/main.rs", false, Some(Status::Added), 2, 0),
                ent("README.md", false, None, 0, 0),
                ent("old.txt", false, Some(Status::Deleted), 0, 7),
            ],
            total_files_changed: 3,
            total_added: 12,
            total_removed: 11,
        }
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent {
            code: c,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn paths(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.path.as_str()).collect()
    }

    #[test]
    fn auto_expand_changed_and_compaction() {
        let mut st = TreeState::new();
        let rows = st.rows(&snap());
        // docs/guide is compacted and collapsed (unchanged); src expanded.
        assert_eq!(
            paths(&rows),
            [
                "docs/guide",
                "src",
                "src/ui",
                "src/ui/x.rs",
                "src/main.rs",
                "README.md",
                "old.txt"
            ]
        );
        assert_eq!(rows[0].label, "docs/guide");
        assert!(!rows[0].expanded);
        assert_eq!(rows[1].depth, 0);
        assert_eq!(rows[3].depth, 2);
        assert_eq!(rows[4].depth, 1);
        assert_eq!(rows[5].depth, 0);
    }

    #[test]
    fn expansion_and_only_changed() {
        let mut st = TreeState::new();
        let s = snap();
        st.rows(&s);
        st.expanded.insert("docs/guide".into());
        let rows = st.rows(&s);
        assert_eq!(rows[1].path, "docs/guide/a.md");
        assert_eq!(rows[1].depth, 1);
        st.only_changed = true;
        let rows = st.rows(&s);
        assert_eq!(
            paths(&rows),
            ["src", "src/ui", "src/ui/x.rs", "src/main.rs", "old.txt"]
        );
    }

    #[test]
    fn keys_navigate_and_toggle() {
        let mut st = TreeState::new();
        let s = snap();
        assert_eq!(st.key(&s, key(KeyCode::Down), 5), TreeEvent::None);
        assert_eq!(st.selected_path(), Some("src"));
        st.key(&s, key(KeyCode::Char('j')), 5);
        st.key(&s, key(KeyCode::Char('j')), 5);
        assert_eq!(st.selected_path(), Some("src/ui/x.rs"));
        st.key(&s, key(KeyCode::Left), 5);
        assert_eq!(st.selected_path(), Some("src/ui"));
        assert_eq!(st.key(&s, key(KeyCode::Left), 5), TreeEvent::Toggled);
        assert_eq!(st.rows(&s).len(), 6);
        assert_eq!(st.key(&s, key(KeyCode::Right), 5), TreeEvent::Toggled);
        st.key(&s, key(KeyCode::Right), 5);
        assert_eq!(st.selected_path(), Some("src/ui/x.rs"));
        assert_eq!(
            st.key(&s, key(KeyCode::Enter), 5),
            TreeEvent::OpenFile("src/ui/x.rs".into())
        );
        st.key(&s, key(KeyCode::End), 5);
        assert_eq!(st.selected_path(), Some("old.txt"));
        st.key(&s, key(KeyCode::Home), 5);
        assert_eq!(st.selected_path(), Some("docs/guide"));
        assert_eq!(st.key(&s, key(KeyCode::Char(' ')), 5), TreeEvent::Toggled);
        assert_eq!(st.rows(&s)[1].path, "docs/guide/a.md");
        assert_eq!(st.key(&s, key(KeyCode::Char('c')), 5), TreeEvent::Toggled);
        assert!(st.only_changed);
        // selection (hidden dir) falls back gracefully
        let rows = st.rows(&s);
        assert_eq!(st.sel_index(&rows), 0);
    }

    #[test]
    fn next_changed_and_paging() {
        let mut st = TreeState::new();
        let s = snap();
        st.key(&s, key(KeyCode::Char('n')), 3);
        assert_eq!(st.selected_path(), Some("src/ui/x.rs"));
        st.key(&s, key(KeyCode::Char('n')), 3);
        assert_eq!(st.selected_path(), Some("src/main.rs"));
        st.key(&s, key(KeyCode::Char('n')), 3);
        st.key(&s, key(KeyCode::Char('n')), 3);
        assert_eq!(st.selected_path(), Some("src/ui/x.rs"));
        st.key(&s, key(KeyCode::Home), 3);
        st.key(&s, key(KeyCode::PageDown), 3);
        assert_eq!(st.selected_path(), Some("src/ui/x.rs"));
        assert_eq!(st.offset, 1);
        st.key(&s, key(KeyCode::PageDown), 3);
        assert_eq!(st.selected_path(), Some("old.txt"));
        assert_eq!(st.offset, 4);
    }

    #[test]
    fn click_mapping() {
        let mut st = TreeState::new();
        let hits = TreeHits {
            rows: vec![
                (Rect::new(1, 1, 10, 1), "src".into(), true),
                (Rect::new(1, 2, 10, 1), "a.rs".into(), false),
            ],
            toggle_changed: Some(Rect::new(12, 0, 5, 1)),
        };
        st.sync(&snap());
        assert!(st.expanded.contains("src"));
        assert_eq!(st.click(&hits, 3, 1), TreeEvent::Toggled);
        assert!(!st.expanded.contains("src"));
        assert_eq!(st.click(&hits, 3, 2), TreeEvent::OpenFile("a.rs".into()));
        assert_eq!(st.selected_path(), Some("a.rs"));
        assert_eq!(st.click(&hits, 13, 0), TreeEvent::Toggled);
        assert!(st.only_changed);
        assert_eq!(st.click(&hits, 30, 9), TreeEvent::None);
    }

    #[test]
    fn selection_survives_snapshot_change() {
        let mut st = TreeState::new();
        let mut s = snap();
        st.key(&s, key(KeyCode::End), 5);
        s.entries.drain(0..3);
        let rows = st.rows(&s);
        assert_eq!(rows[st.sel_index(&rows)].path, "old.txt");
    }

    fn render(w: u16, h: u16, st: &mut TreeState, s: &Snapshot) -> (String, TreeHits) {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut hits = None;
        t.draw(|f| hits = Some(draw(f, f.area(), st, s, true)))
            .unwrap();
        let b = t.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(b[(x, y)].symbol());
            }
            out.push('\n');
        }
        (out, hits.unwrap())
    }

    #[test]
    fn draw_columns_aligned_and_tiny_sizes() {
        let mut st = TreeState::new();
        let s = snap();
        let (out, hits) = render(40, 12, &mut st, &s);
        assert!(out.contains("Files"));
        assert!(out.contains("+10 −4"));
        assert!(hits.rows.len() >= 7 && hits.toggle_changed.is_some());
        // status letters share one column
        let letters: Vec<usize> = out
            .lines()
            .filter(|l| l.contains("main.rs") || l.contains("old.txt"))
            .map(|l| l.chars().rev().skip(1).position(|c| c != ' ').unwrap())
            .collect();
        assert_eq!(letters.len(), 2);
        assert_eq!(letters[0], letters[1]);
        for (w, h) in [(20, 3), (1, 1), (2, 2), (5, 3), (0, 0), (20, 1)] {
            let mut st = TreeState::new();
            render(w, h, &mut st, &s);
            render(w, h, &mut st, &Snapshot::default());
        }
        let (out, _) = render(30, 3, &mut st, &Snapshot::default());
        assert!(out.contains("no session selected"));
        let mut nr = snap();
        nr.entries.clear();
        let (out, _) = render(30, 3, &mut TreeState::new(), &nr);
        assert!(out.contains("no files"));
    }

    #[test]
    fn ellipsis_is_width_aware() {
        assert_eq!(ellipsize("abcdef", 4), "abc…");
        assert_eq!(ellipsize("日本語テキスト", 5), "日本…");
        assert_eq!(ellipsize("ab", 4), "ab");
    }
}
