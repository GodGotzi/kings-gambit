//! Read-only diff viewer drawn in the main area (unified or side-by-side).
#![allow(dead_code)]

use crate::changes::{DiffLine, FileDiff, LineKind};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

const ADD_BG: Color = Color::Rgb(22, 52, 30);
const DEL_BG: Color = Color::Rgb(62, 26, 30);
const ADD_HL: Color = Color::Rgb(38, 98, 52);
const DEL_HL: Color = Color::Rgb(118, 42, 48);
const GUTTER: Color = Color::Rgb(110, 110, 120);
const GREEN: Color = Color::Rgb(120, 210, 130);
const RED: Color = Color::Rgb(240, 120, 120);
const DIMC: Color = Color::Rgb(130, 130, 145);
const SPLIT_MIN_WIDTH: u16 = 100;
const HSTEP: usize = 8;

/// One display row of the body.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    Sep(usize),
    Line(usize, usize),
    Pair(usize, Option<usize>, Option<usize>),
}

/// Pair deletions with additions for side-by-side display. Context lines pair
/// with themselves; a del run and the add run after it are zipped.
pub fn pair_runs(lines: &[DiffLine]) -> Vec<(Option<usize>, Option<usize>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind == LineKind::Context {
            out.push((Some(i), Some(i)));
            i += 1;
            continue;
        }
        let ds = i;
        while i < lines.len() && lines[i].kind == LineKind::Del {
            i += 1;
        }
        let as_ = i;
        while i < lines.len() && lines[i].kind == LineKind::Add {
            i += 1;
        }
        let (dels, adds) = (as_ - ds, i - as_);
        for k in 0..dels.max(adds) {
            out.push(((k < dels).then_some(ds + k), (k < adds).then_some(as_ + k)));
        }
    }
    out
}

/// Changed char ranges of `a` and `b` after trimming the common prefix/suffix.
pub fn word_span(a: &str, b: &str) -> (Range<usize>, Range<usize>) {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..]
        .iter()
        .rev()
        .zip(b[pre..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    (pre..a.len() - suf, pre..b.len() - suf)
}

/// Clamp a scroll offset so the last page stays filled.
pub fn clamp_scroll(scroll: usize, total: usize, height: usize) -> usize {
    scroll.min(total.saturating_sub(height))
}

/// Move a hunk cursor by `delta`, clamped to `0..n`.
pub fn step_hunk(cur: usize, n: usize, delta: i32) -> usize {
    if n == 0 {
        return 0;
    }
    (cur as i64 + delta as i64).clamp(0, n as i64 - 1) as usize
}

/// Expand tabs and replace control characters.
fn sanitize(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => o.push_str("    "),
            c if c.is_control() => o.push('·'),
            c => o.push(c),
        }
    }
    o
}

fn digits(n: u32) -> usize {
    n.max(1).ilog10() as usize + 1
}

fn text_width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Cut `text` to `width` columns after skipping `skip` columns, highlighting
/// char range `hl`. Appends `…` when more text follows.
fn styled_slice(
    text: &str,
    hl: Option<Range<usize>>,
    skip: usize,
    width: usize,
    base: Style,
    hl_style: Style,
) -> Vec<Span<'static>> {
    let total = text_width(text);
    let more = total > skip + width;
    let limit = if more { width.saturating_sub(1) } else { width };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let (mut col, mut used) = (0usize, 0usize);
    let mut cur = String::new();
    let mut cur_hl = false;
    for (idx, c) in text.chars().enumerate() {
        let w = c.width().unwrap_or(0);
        let start = col;
        col += w;
        if start < skip {
            continue;
        }
        if used + w > limit {
            break;
        }
        used += w;
        let is_hl = hl.as_ref().is_some_and(|r| r.contains(&idx));
        if is_hl != cur_hl && !cur.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut cur),
                if cur_hl { hl_style } else { base },
            ));
        }
        cur_hl = is_hl;
        cur.push(c);
    }
    if !cur.is_empty() {
        spans.push(Span::styled(cur, if cur_hl { hl_style } else { base }));
    }
    if more && width > 0 {
        spans.push(Span::styled("…", base.fg(DIMC)));
    }
    spans
}

pub struct DiffView {
    scroll: usize,
    hscroll: usize,
    side_by_side: bool,
    hunk: usize,
    // From the last draw.
    total: usize,
    body_h: usize,
    hunk_starts: Vec<usize>,
    mode_btn: Rect,
    prev_btn: Rect,
    next_btn: Rect,
}

impl Default for DiffView {
    fn default() -> Self {
        Self::new()
    }
}

impl DiffView {
    pub fn new() -> Self {
        Self {
            scroll: 0,
            hscroll: 0,
            side_by_side: false,
            hunk: 0,
            total: 0,
            body_h: 0,
            hunk_starts: Vec::new(),
            mode_btn: Rect::default(),
            prev_btn: Rect::default(),
            next_btn: Rect::default(),
        }
    }

    fn max_scroll(&self) -> usize {
        self.total.saturating_sub(self.body_h)
    }

    fn goto_hunk(&mut self, delta: i32) {
        self.hunk = step_hunk(self.hunk, self.hunk_starts.len(), delta);
        if let Some(&s) = self.hunk_starts.get(self.hunk) {
            self.scroll = clamp_scroll(s, self.total, self.body_h);
        }
    }

    fn toggle_mode(&mut self) {
        self.side_by_side = !self.side_by_side;
        self.hscroll = 0;
    }

    /// Mouse wheel / programmatic scroll.
    pub fn scroll(&mut self, delta: i32) {
        let t = (self.scroll as i64 + delta as i64).max(0) as usize;
        self.scroll = t.min(self.max_scroll());
    }

    /// Handle a key; returns true if consumed.
    pub fn key(&mut self, k: KeyEvent, page: usize) -> bool {
        if k.kind == KeyEventKind::Release
            || k.modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let page = page.clamp(1, i32::MAX as usize) as i32;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll(page),
            KeyCode::Home | KeyCode::Char('g') => self.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => self.scroll = self.max_scroll(),
            KeyCode::Left | KeyCode::Char('h') => {
                self.hscroll = self.hscroll.saturating_sub(HSTEP);
            }
            KeyCode::Right | KeyCode::Char('l') => self.hscroll += HSTEP,
            KeyCode::Char('s') => self.toggle_mode(),
            KeyCode::Char('n') => self.goto_hunk(1),
            KeyCode::Char('p') => self.goto_hunk(-1),
            _ => return false,
        }
        true
    }

    /// Click on the toolbar buttons; returns true if one was hit.
    pub fn click(&mut self, x: u16, y: u16) -> bool {
        let p = Position::new(x, y);
        if self.mode_btn.contains(p) {
            self.toggle_mode();
        } else if self.prev_btn.contains(p) {
            self.goto_hunk(-1);
        } else if self.next_btn.contains(p) {
            self.goto_hunk(1);
        } else {
            return false;
        }
        true
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect, diff: &FileDiff, added: u32, removed: u32) {
        self.mode_btn = Rect::default();
        self.prev_btn = Rect::default();
        self.next_btn = Rect::default();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let split = self.side_by_side && area.width >= SPLIT_MIN_WIDTH;
        let n = diff.hunks.len();
        self.hunk = self.hunk.min(n.saturating_sub(1));

        // Toolbar.
        let bar = Rect::new(area.x, area.y, area.width, 1);
        let mode = if split { "split" } else { "unified" };
        let right = format!(" [{mode}] [◀] {}/{} [▶] ", n.min(self.hunk + 1), n);
        let left = vec![
            Span::styled(
                format!(" {} ", sanitize(&diff.path)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("+{added}"), Style::default().fg(GREEN)),
            Span::raw(" "),
            Span::styled(format!("−{removed}"), Style::default().fg(RED)),
        ];
        f.render_widget(Paragraph::new(Line::from(left)), bar);
        let rw = right.chars().count() as u16;
        if rw + 12 <= area.width && n > 0 {
            let rx = area.right() - rw;
            f.render_widget(
                Line::from(right.clone()).style(Style::default().fg(DIMC)),
                Rect::new(rx, area.y, rw, 1),
            );
            let off = |s: &str| right.find(s).map_or(0, |b| right[..b].chars().count()) as u16;
            let mw = mode.len() as u16 + 2;
            self.mode_btn = Rect::new(rx + off("["), area.y, mw, 1);
            self.prev_btn = Rect::new(rx + off("[◀]"), area.y, 3, 1);
            self.next_btn = Rect::new(rx + off("[▶]"), area.y, 3, 1);
        }

        // Body.
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        self.body_h = body.height as usize;
        if body.height == 0 {
            return;
        }
        let msg = if diff.binary {
            Some("binary file changed")
        } else if n == 0 {
            Some("no changes")
        } else {
            None
        };
        if let Some(m) = msg {
            self.total = 0;
            self.scroll = 0;
            self.hunk_starts.clear();
            f.render_widget(
                Paragraph::new(Line::from(format!("  {m}")).style(Style::default().fg(DIMC))),
                body,
            );
            return;
        }

        let (rows, starts) = build_rows(diff, split);
        self.total = rows.len();
        self.hunk_starts = starts;
        self.scroll = clamp_scroll(self.scroll, self.total, self.body_h);
        let bar_w = u16::from(self.total > self.body_h && body.width > 8);
        let text_area = Rect::new(body.x, body.y, body.width - bar_w, body.height);
        let max_no = diff
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .flat_map(|l| [l.old_no, l.new_no])
            .flatten()
            .max()
            .unwrap_or(0);
        let nw = digits(max_no).max(3);

        let mut max_text = 0usize;
        for (i, row) in rows.iter().skip(self.scroll).take(self.body_h).enumerate() {
            let r = Rect::new(text_area.x, text_area.y + i as u16, text_area.width, 1);
            let line = match *row {
                Row::Sep(h) => {
                    let hdr = sanitize(&diff.hunks[h].header);
                    let t: String = format!("── {hdr} ")
                        .chars()
                        .chain(std::iter::repeat('─'))
                        .take(r.width as usize)
                        .collect();
                    Line::from(Span::styled(t, Style::default().fg(DIMC)))
                }
                Row::Line(h, li) => {
                    let l = &diff.hunks[h].lines[li];
                    let hl = pair_hl(&diff.hunks[h].lines, li);
                    let (mark, st, hs) = style_for(l.kind);
                    let mut spans = vec![
                        Span::styled(
                            format!("{} {} ", num(l.old_no, nw), num(l.new_no, nw)),
                            Style::default().fg(GUTTER),
                        ),
                        Span::styled(format!("{mark} "), st),
                    ];
                    let gw = 2 * nw + 4;
                    let t = sanitize(&l.text);
                    max_text = max_text.max(text_width(&t));
                    spans.extend(styled_slice(
                        &t,
                        hl,
                        self.hscroll,
                        (r.width as usize).saturating_sub(gw),
                        st,
                        hs,
                    ));
                    f.buffer_mut().set_style(r, st);
                    Line::from(spans)
                }
                Row::Pair(h, a, b) => {
                    let half = (r.width as usize).saturating_sub(1) / 2;
                    let lines = &diff.hunks[h].lines;
                    let hl = match (a, b) {
                        (Some(x), Some(y)) if lines[x].kind != lines[y].kind => {
                            let (ra, rb) =
                                word_span(&sanitize(&lines[x].text), &sanitize(&lines[y].text));
                            (Some(ra), Some(rb))
                        }
                        _ => (None, None),
                    };
                    let mut spans = side_half(
                        f,
                        Rect::new(r.x, r.y, half as u16, 1),
                        nw,
                        a.map(|i| &lines[i]),
                        true,
                        hl.0,
                        self.hscroll,
                        &mut max_text,
                    );
                    spans.push(Span::styled("│", Style::default().fg(GUTTER)));
                    let rx = r.x + half as u16 + 1;
                    let rw = r.width.saturating_sub(half as u16 + 1);
                    spans.extend(side_half(
                        f,
                        Rect::new(rx, r.y, rw, 1),
                        nw,
                        b.map(|i| &lines[i]),
                        false,
                        hl.1,
                        self.hscroll,
                        &mut max_text,
                    ));
                    Line::from(spans)
                }
            };
            f.render_widget(Paragraph::new(line), r);
        }
        // Don't let horizontal scroll run far past the longest visible line.
        self.hscroll = self.hscroll.min(max_text.saturating_sub(1));

        if bar_w == 1 {
            let mut st = ScrollbarState::new(self.max_scroll()).position(self.scroll);
            f.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None)
                    .style(Style::default().fg(GUTTER)),
                body,
                &mut st,
            );
        }
    }
}

/// Highlight range for a unified line paired with its counterpart.
fn pair_hl(lines: &[DiffLine], li: usize) -> Option<Range<usize>> {
    for (a, b) in pair_runs(lines) {
        if let (Some(a), Some(b)) = (a, b)
            && (a == li || b == li)
            && lines[a].kind != lines[b].kind
        {
            let (ra, rb) = word_span(&sanitize(&lines[a].text), &sanitize(&lines[b].text));
            return Some(if a == li { ra } else { rb });
        }
    }
    None
}

fn num(n: Option<u32>, w: usize) -> String {
    n.map_or(" ".repeat(w), |n| format!("{n:>w$}"))
}

fn style_for(k: LineKind) -> (char, Style, Style) {
    match k {
        LineKind::Context => (' ', Style::default(), Style::default()),
        LineKind::Add => (
            '+',
            Style::default().bg(ADD_BG),
            Style::default().bg(ADD_HL).add_modifier(Modifier::BOLD),
        ),
        LineKind::Del => (
            '−',
            Style::default().bg(DEL_BG),
            Style::default().bg(DEL_HL).add_modifier(Modifier::BOLD),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn side_half(
    f: &mut Frame,
    r: Rect,
    nw: usize,
    l: Option<&DiffLine>,
    old: bool,
    hl: Option<Range<usize>>,
    hscroll: usize,
    max_text: &mut usize,
) -> Vec<Span<'static>> {
    let width = r.width as usize;
    let Some(l) = l else {
        return vec![Span::raw(" ".repeat(width))];
    };
    let (mark, st, hs) = style_for(l.kind);
    f.buffer_mut().set_style(r, st);
    let no = if old { l.old_no } else { l.new_no };
    let mut spans = vec![
        Span::styled(format!("{} ", num(no, nw)), Style::default().fg(GUTTER)),
        Span::styled(format!("{mark} "), st),
    ];
    let t = sanitize(&l.text);
    *max_text = (*max_text).max(text_width(&t));
    let avail = width.saturating_sub(nw + 3 + 1);
    let body = styled_slice(&t, hl, hscroll, avail, st, hs);
    let used: usize = body.iter().map(|s| text_width(&s.content)).sum();
    spans.extend(body);
    spans.push(Span::styled(" ".repeat(avail.saturating_sub(used) + 1), st));
    spans
}

fn build_rows(diff: &FileDiff, split: bool) -> (Vec<Row>, Vec<usize>) {
    let mut rows = Vec::new();
    let mut starts = Vec::new();
    for (h, hunk) in diff.hunks.iter().enumerate() {
        starts.push(rows.len());
        rows.push(Row::Sep(h));
        if split {
            rows.extend(
                pair_runs(&hunk.lines)
                    .into_iter()
                    .map(|(a, b)| Row::Pair(h, a, b)),
            );
        } else {
            rows.extend((0..hunk.lines.len()).map(|i| Row::Line(h, i)));
        }
    }
    (rows, starts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::Hunk;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn dl(kind: LineKind, t: &str) -> DiffLine {
        DiffLine {
            kind,
            old_no: Some(1),
            new_no: Some(1),
            text: t.into(),
        }
    }

    fn sample() -> FileDiff {
        use LineKind::*;
        FileDiff {
            path: "a/b.rs".into(),
            binary: false,
            hunks: vec![
                Hunk {
                    header: "@@ -1,4 +1,4 @@".into(),
                    lines: vec![
                        dl(Context, "fn x() {"),
                        dl(Del, "\tlet a = 1;"),
                        dl(Del, "let b = 2;"),
                        dl(Add, "let a = 10;"),
                        dl(Context, "}\u{1b}"),
                        dl(Add, "日本語の長い行".repeat(40).as_str()),
                    ],
                },
                Hunk {
                    header: "@@ -20 +20 @@".into(),
                    lines: vec![dl(Del, "x"), dl(Add, "y")],
                },
            ],
        }
    }

    #[test]
    fn pairing() {
        let d = sample();
        let p = pair_runs(&d.hunks[0].lines);
        assert_eq!(
            p,
            vec![
                (Some(0), Some(0)),
                (Some(1), Some(3)),
                (Some(2), None),
                (Some(4), Some(4)),
                (None, Some(5)),
            ]
        );
    }

    #[test]
    fn spans() {
        assert_eq!(word_span("let a = 1;", "let a = 10;"), (9..9, 9..10));
        assert_eq!(word_span("same", "same"), (4..4, 4..4));
        assert_eq!(word_span("", "abc"), (0..0, 0..3));
    }

    #[test]
    fn clamping_and_hunks() {
        assert_eq!(clamp_scroll(50, 20, 5), 15);
        assert_eq!(clamp_scroll(3, 2, 5), 0);
        assert_eq!(step_hunk(0, 3, -1), 0);
        assert_eq!(step_hunk(1, 3, 5), 2);
        assert_eq!(step_hunk(0, 0, 1), 0);
        let mut v = DiffView::new();
        v.total = 30;
        v.body_h = 10;
        v.scroll(100);
        assert_eq!(v.scroll, 20);
        v.scroll(-100);
        assert_eq!(v.scroll, 0);
        v.hunk_starts = vec![0, 7];
        v.goto_hunk(1);
        assert_eq!((v.hunk, v.scroll), (1, 7));
    }

    #[test]
    fn render_sizes() {
        let d = sample();
        let bin = FileDiff {
            binary: true,
            ..d.clone()
        };
        for (w, h) in [(1, 1), (10, 3), (120, 40), (120, 4), (0, 0), (30, 1)] {
            for split in [false, true] {
                let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
                let mut v = DiffView::new();
                v.side_by_side = split;
                for _ in 0..2 {
                    t.draw(|f| v.draw(f, f.area(), &d, 3, 3)).unwrap();
                    v.key(KeyEvent::from(KeyCode::Char('n')), 5);
                    v.key(KeyEvent::from(KeyCode::Right), 5);
                }
                t.draw(|f| v.draw(f, f.area(), &bin, 0, 0)).unwrap();
                t.draw(|f| v.draw(f, f.area(), &FileDiff::default(), 0, 0))
                    .unwrap();
            }
        }
    }

    #[test]
    fn keys() {
        let mut v = DiffView::new();
        assert!(v.key(KeyEvent::from(KeyCode::Char('s')), 5));
        assert!(v.side_by_side);
        assert!(!v.key(KeyEvent::from(KeyCode::Char('z')), 5));
    }
}
