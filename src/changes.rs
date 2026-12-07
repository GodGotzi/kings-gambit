//! Data layer for the project file tree with git line diffs.
//!
//! A background thread (see [`Collector`]) runs the git CLI every couple of
//! seconds and publishes an immutable [`Snapshot`]. [`file_diff`] produces a
//! parsed unified diff for a single file on demand.

use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const MAX_ENTRIES: usize = 20_000;
const MAX_UNTRACKED_BYTES: u64 = 2 * 1024 * 1024;
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// '/'-separated, relative to root.
    pub path: String,
    pub is_dir: bool,
    /// Always `None` for directories.
    pub status: Option<Status>,
    /// For directories: sum over descendants.
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub root: PathBuf,
    /// True when git information (status, line counts) is available for at least one repository.
    pub is_repo: bool,
    /// Complete project tree, dirs first then name, depth-first (parent precedes children).
    pub entries: Vec<Entry>,
    pub total_files_changed: u32,
    pub total_added: u32,
    pub total_removed: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Context,
    Add,
    Del,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Default)]
pub struct FileDiff {
    pub path: String,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

// ---------------------------------------------------------------------------
// Collector
// ---------------------------------------------------------------------------

struct State {
    root: Option<PathBuf>,
    dirty: bool,
    stop: bool,
    snapshot: Arc<Snapshot>,
}

struct Inner {
    state: Mutex<State>,
    cv: Condvar,
}

pub struct Collector {
    inner: Arc<Inner>,
}

impl Collector {
    pub fn new() -> Self {
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                root: None,
                dirty: false,
                stop: false,
                snapshot: Arc::default(),
            }),
            cv: Condvar::new(),
        });
        let worker = inner.clone();
        // If spawning fails the collector simply stays empty.
        let _ = std::thread::Builder::new()
            .name("kg-changes".into())
            .spawn(move || worker_loop(&worker));
        Self { inner }
    }

    /// Change the project root; triggers a refresh when it differs.
    pub fn set_root(&self, root: Option<PathBuf>) {
        let Ok(mut st) = self.inner.state.lock() else {
            return;
        };
        if st.root == root {
            return;
        }
        st.snapshot = Arc::new(Snapshot {
            root: root.clone().unwrap_or_default(),
            ..Snapshot::default()
        });
        st.root = root;
        st.dirty = true;
        self.inner.cv.notify_all();
    }

    /// Non-blocking request for a fresh snapshot.
    pub fn refresh(&self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.dirty = true;
            self.inner.cv.notify_all();
        }
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.inner
            .state
            .lock()
            .map(|s| s.snapshot.clone())
            .unwrap_or_default()
    }
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.stop = true;
        }
        self.inner.cv.notify_all();
    }
}

fn worker_loop(inner: &Inner) {
    let mut first = true;
    // Big trees take long to scan; wait at least 8x as long as the last scan between refreshes.
    let mut wait = REFRESH_INTERVAL;
    loop {
        let root = {
            let Ok(mut st) = inner.state.lock() else {
                return;
            };
            if !st.dirty && !st.stop && !first {
                match inner.cv.wait_timeout(st, wait) {
                    Ok((g, _)) => st = g,
                    Err(_) => return,
                }
            }
            first = false;
            if st.stop {
                return;
            }
            st.dirty = false;
            st.root.clone()
        };
        let Some(root) = root else { continue };
        let started = std::time::Instant::now();
        let snap = Arc::new(collect(&root));
        wait = REFRESH_INTERVAL
            .max(started.elapsed() * 8)
            .min(Duration::from_secs(30));
        let Ok(mut st) = inner.state.lock() else {
            return;
        };
        // Drop the result if the root changed while git was running.
        if st.root.as_ref() == Some(&root) {
            st.snapshot = snap;
        }
    }
}

// ---------------------------------------------------------------------------
// git plumbing
// ---------------------------------------------------------------------------

fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("git")
        .args(["-c", "core.quotepath=off", "--no-optional-locks"])
        .args(args)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status.success().then_some(out.stdout)
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Diff base: `HEAD`, or the empty tree in a repo without commits.
fn diff_base(root: &Path) -> Option<String> {
    if git(root, &["rev-parse", "--verify", "-q", "HEAD"]).is_some() {
        return Some("HEAD".into());
    }
    // stdin is null, i.e. empty input, which hashes to the empty tree.
    let out = git(root, &["hash-object", "-t", "tree", "--stdin"])?;
    let h = text(&out).trim().to_string();
    (!h.is_empty()).then_some(h)
}

/// Most git repositories whose status is read below a folder that is not a repo itself.
const MAX_REPOS: usize = 40;
/// Deepest level of a plain (non-repo) tree.
const MAX_TREE_DEPTH: usize = 12;

/// Files of the repository containing `root` (paths relative to `root`) with status and line
/// counts, or `None` when `root` is not inside a git repository.
fn repo_files(root: &Path) -> Option<BTreeMap<String, FileInfo>> {
    let prefix = text(&git(root, &["rev-parse", "--show-prefix"])?)
        .trim()
        .to_string();
    let listed = git(root, &["ls-files", "-co", "--exclude-standard", "-z"])?;

    let statuses = git(root, &["status", "--porcelain=v2", "-z", "-uall"])
        .map(|o| parse_porcelain_v2(&o))
        .unwrap_or_default();
    let counts = diff_base(root)
        .and_then(|base| {
            git(
                root,
                &[
                    "diff",
                    &base,
                    "--numstat",
                    "-z",
                    "--no-ext-diff",
                    "--relative",
                ],
            )
        })
        .map(|o| parse_numstat(&o))
        .unwrap_or_default();

    let mut files: BTreeMap<String, FileInfo> = BTreeMap::new();
    for p in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        files.entry(text(p)).or_default();
    }
    for (p, st) in statuses {
        let Some(rel) = p.strip_prefix(prefix.as_str()) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        files.entry(rel.to_string()).or_default().status = Some(st);
    }
    for (p, (a, r, bin)) in counts {
        if let Some(f) = files.get_mut(&p) {
            f.added = a;
            f.removed = r;
            f.binary = bin;
        }
    }
    for (p, f) in files.iter_mut() {
        if f.status == Some(Status::Untracked) {
            let (a, bin) = count_untracked(&root.join(p));
            f.added = a;
            f.binary = bin;
        }
    }
    Some(files)
}

/// Hidden folders that are still worth showing in a plain tree.
const SHOWN_HIDDEN_DIRS: &[&str] = &[".github", ".gitlab", ".vscode", ".devcontainer", ".claude"];

/// One walk of the tree down to `depth` levels (files, repositories, folders at exactly `depth`).
/// Stops early once more than `MAX_ENTRIES` files were seen (`over` is then set).
struct Walked {
    files: BTreeMap<String, FileInfo>,
    repos: Vec<String>,
    edge_dirs: Vec<String>,
    over: bool,
}

fn walk_to(root: &Path, depth: usize) -> Walked {
    let mut w = Walked {
        files: BTreeMap::new(),
        repos: Vec::new(),
        edge_dirs: Vec::new(),
        over: false,
    };
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .max_depth(Some(depth))
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if name == ".git" || name == "node_modules" {
                return false;
            }
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            !(is_dir
                && e.depth() > 0
                && name.starts_with('.')
                && !SHOWN_HIDDEN_DIRS.contains(&name.as_ref()))
        })
        .build();
    for ent in walker.flatten() {
        if w.files.len() > MAX_ENTRIES {
            w.over = true;
            break;
        }
        let Ok(rel) = ent.path().strip_prefix(root) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let rel = rel.to_string_lossy().replace('\\', "/");
        match ent.file_type() {
            Some(t) if t.is_dir() => {
                if w.repos.len() < MAX_REPOS && ent.path().join(".git").exists() {
                    w.repos.push(rel.clone());
                }
                if ent.depth() == depth {
                    w.edge_dirs.push(rel);
                }
            }
            Some(t) if t.is_file() => {
                w.files.insert(rel, FileInfo::default());
            }
            _ => {}
        }
    }
    w
}

/// Plain directory tree below `root` for folders that are not inside a git repository: every
/// file that `.gitignore` files (and the global git ignore) do not exclude, plus the repositories
/// found on the way (relative '/'-separated paths), whose status and line counts get overlaid.
///
/// Levels are scanned one by one until the tree would exceed `MAX_ENTRIES` files, so shallow
/// folders always show (e.g. in a home directory); folders cut off at the last level get a `…`
/// entry. Hidden folders such as `.cache` are skipped.
fn walk_tree(root: &Path) -> (BTreeMap<String, FileInfo>, Vec<String>) {
    let mut best: Option<Walked> = None;
    let mut cut = false;
    for depth in 1..=MAX_TREE_DEPTH {
        let w = walk_to(root, depth);
        if w.over {
            cut = true;
            if best.is_none() {
                best = Some(w);
            }
            break;
        }
        let grew = best.as_ref().is_none_or(|b| w.files.len() > b.files.len());
        let done = !grew && best.is_some();
        best = Some(w);
        if done {
            break;
        }
        if depth == MAX_TREE_DEPTH {
            cut = true;
        }
    }
    let Some(mut w) = best else {
        return (BTreeMap::new(), Vec::new());
    };
    if cut {
        for d in &w.edge_dirs {
            w.files.entry(format!("{d}/…")).or_default();
        }
    }
    (w.files, w.repos)
}

/// The repository that holds `path` and the path relative to it. Inside a repo that is `root`
/// itself; in a parent folder of several repos it is the nearest ancestor containing `.git`.
fn resolve_repo(root: &Path, path: &str) -> (PathBuf, String) {
    if git(root, &["rev-parse", "--show-prefix"]).is_some() {
        return (root.to_path_buf(), path.to_string());
    }
    let mut dir = Path::new(path).parent();
    while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
        if root.join(d).join(".git").exists() {
            let rel = Path::new(path)
                .strip_prefix(d)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| path.to_string());
            return (root.join(d), rel);
        }
        dir = d.parent();
    }
    (root.to_path_buf(), path.to_string())
}

fn collect(root: &Path) -> Snapshot {
    let mut snap = Snapshot {
        root: root.to_path_buf(),
        ..Snapshot::default()
    };
    // Inside a repository: its own file list. Elsewhere: a plain tree (honouring .gitignore),
    // with the status of every repository found below overlaid.
    let files = if let Some(f) = repo_files(root) {
        snap.is_repo = true;
        f
    } else {
        let (mut all, repos) = walk_tree(root);
        for rel in repos {
            if let Some(f) = repo_files(&root.join(&rel)) {
                snap.is_repo = true;
                all.extend(f.into_iter().map(|(p, i)| (format!("{rel}/{p}"), i)));
            }
        }
        all
    };

    snap.entries = build_tree(files.into_iter().collect());
    for e in snap.entries.iter().filter(|e| !e.is_dir) {
        if e.status.is_some() {
            snap.total_files_changed += 1;
        }
        snap.total_added = snap.total_added.saturating_add(e.added);
        snap.total_removed = snap.total_removed.saturating_add(e.removed);
    }
    snap
}

/// Returns (line count, binary) for an untracked file.
fn count_untracked(path: &Path) -> (u32, bool) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, false);
    };
    if !meta.is_file() {
        return (0, false);
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return (0, false);
    };
    let mut head = vec![0u8; 8192];
    let n = f.read(&mut head).unwrap_or(0);
    if head[..n].contains(&0) {
        return (0, true);
    }
    if meta.len() > MAX_UNTRACKED_BYTES {
        return (0, false);
    }
    match std::fs::read(path) {
        Ok(b) => (count_lines(&b), false),
        Err(_) => (0, false),
    }
}

fn count_lines(b: &[u8]) -> u32 {
    let nl = b.iter().filter(|c| **c == b'\n').count() as u32;
    nl + u32::from(!b.is_empty() && b.last() != Some(&b'\n'))
}

// ---------------------------------------------------------------------------
// Parsing: porcelain v2, numstat
// ---------------------------------------------------------------------------

/// Parse `git status --porcelain=v2 -z` into (path, status). Ignored entries
/// and headers are skipped. Paths are relative to the repository root.
fn parse_porcelain_v2(out: &[u8]) -> Vec<(String, Status)> {
    let mut res = Vec::new();
    let mut it = out.split(|b| *b == 0).filter(|t| !t.is_empty());
    while let Some(tok) = it.next() {
        let s = text(tok);
        match s.as_bytes().first() {
            Some(b'1') => {
                let f: Vec<&str> = s.splitn(9, ' ').collect();
                if f.len() == 9 {
                    res.push((f[8].to_string(), xy_status(f[1], false)));
                }
            }
            Some(b'2') => {
                let f: Vec<&str> = s.splitn(10, ' ').collect();
                // The original path follows as a separate NUL-terminated token.
                let _orig = it.next();
                if f.len() == 10 {
                    res.push((f[9].to_string(), xy_status(f[1], true)));
                }
            }
            Some(b'u') => {
                let f: Vec<&str> = s.splitn(11, ' ').collect();
                if f.len() == 11 {
                    res.push((f[10].to_string(), Status::Conflict));
                }
            }
            Some(b'?') => {
                if let Some(p) = s.strip_prefix("? ") {
                    res.push((p.to_string(), Status::Untracked));
                }
            }
            _ => {}
        }
    }
    res
}

fn xy_status(xy: &str, renamed: bool) -> Status {
    let mut c = xy.chars();
    let (x, y) = (c.next().unwrap_or('.'), c.next().unwrap_or('.'));
    if x == 'D' || y == 'D' {
        Status::Deleted
    } else if renamed || x == 'R' || x == 'C' || y == 'R' || y == 'C' {
        Status::Renamed
    } else if x == 'A' {
        Status::Added
    } else {
        Status::Modified
    }
}

/// Parse `git diff --numstat -z` into path -> (added, removed, binary).
/// For renames the new path is used.
fn parse_numstat(out: &[u8]) -> HashMap<String, (u32, u32, bool)> {
    let mut res = HashMap::new();
    let mut it = out.split(|b| *b == 0);
    while let Some(tok) = it.next() {
        if tok.is_empty() {
            continue;
        }
        let s = text(tok);
        let mut f = s.splitn(3, '\t');
        let (Some(a), Some(r), Some(p)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let path = if p.is_empty() {
            let _old = it.next();
            match it.next() {
                Some(n) => text(n),
                None => continue,
            }
        } else {
            p.to_string()
        };
        let val = match (a.parse::<u32>(), r.parse::<u32>()) {
            (Ok(a), Ok(r)) => (a, r, false),
            _ => (0, 0, true),
        };
        res.insert(path, val);
    }
    res
}

// ---------------------------------------------------------------------------
// Tree building
// ---------------------------------------------------------------------------

#[derive(Clone, Default, Debug)]
struct FileInfo {
    status: Option<Status>,
    added: u32,
    removed: u32,
    binary: bool,
}

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    file: Option<FileInfo>,
}

impl Node {
    fn sums(&self) -> (u32, u32) {
        match &self.file {
            Some(f) => (f.added, f.removed),
            None => self.children.values().fold((0, 0), |acc, c| {
                let (a, r) = c.sums();
                (acc.0.saturating_add(a), acc.1.saturating_add(r))
            }),
        }
    }
}

fn build_tree(files: Vec<(String, FileInfo)>) -> Vec<Entry> {
    let mut root = Node::default();
    for (path, info) in files.into_iter().take(MAX_ENTRIES) {
        let mut node = &mut root;
        for part in path.split('/').filter(|p| !p.is_empty()) {
            node = node.children.entry(part.to_string()).or_default();
        }
        node.file = Some(info);
    }
    let mut out = Vec::new();
    flatten(&root, "", &mut out);
    out.truncate(MAX_ENTRIES);
    out
}

fn flatten(node: &Node, prefix: &str, out: &mut Vec<Entry>) {
    let mut kids: Vec<(&String, &Node)> = node.children.iter().collect();
    kids.sort_by(|(an, a), (bn, b)| {
        let (ad, bd) = (a.file.is_none(), b.file.is_none());
        bd.cmp(&ad)
            .then_with(|| an.to_lowercase().cmp(&bn.to_lowercase()))
            .then_with(|| an.cmp(bn))
    });
    for (name, child) in kids {
        if out.len() >= MAX_ENTRIES {
            return;
        }
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        match &child.file {
            Some(f) => out.push(Entry {
                path,
                is_dir: false,
                status: f.status,
                added: f.added,
                removed: f.removed,
                binary: f.binary,
            }),
            None => {
                let (added, removed) = child.sums();
                out.push(Entry {
                    path: path.clone(),
                    is_dir: true,
                    status: None,
                    added,
                    removed,
                    binary: false,
                });
                flatten(child, &path, out);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Per-file diff
// ---------------------------------------------------------------------------

/// Diff of one file against HEAD (staged and unstaged combined). Untracked
/// files are shown as all additions. Blocking, intended for single files.
pub fn file_diff(root: &Path, path: &str) -> FileDiff {
    let (repo, rel) = resolve_repo(root, path);
    let mut d = repo_file_diff(&repo, &rel);
    d.path = path.to_string();
    d
}

fn repo_file_diff(root: &Path, path: &str) -> FileDiff {
    let empty = || FileDiff {
        path: path.to_string(),
        ..FileDiff::default()
    };
    let Some(base) = diff_base(root) else {
        return untracked_diff(root, path);
    };
    let out = git(
        root,
        &[
            "diff",
            &base,
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "-U3",
            "--relative",
            "--",
            path,
        ],
    );
    match out {
        Some(o) if !o.is_empty() => parse_unified(path, &text(&o)),
        Some(_) => {
            let tracked = git(root, &["ls-files", "--error-unmatch", "-z", "--", path]).is_some();
            if tracked {
                empty()
            } else {
                untracked_diff(root, path)
            }
        }
        None => empty(),
    }
}

fn untracked_diff(root: &Path, path: &str) -> FileDiff {
    let mut d = FileDiff {
        path: path.to_string(),
        ..FileDiff::default()
    };
    let full = root.join(path);
    let Ok(meta) = std::fs::metadata(&full) else {
        return d;
    };
    if !meta.is_file() || meta.len() > MAX_UNTRACKED_BYTES {
        return d;
    }
    let Ok(bytes) = std::fs::read(&full) else {
        return d;
    };
    if bytes.is_empty() {
        return d;
    }
    if bytes[..bytes.len().min(8192)].contains(&0) {
        d.binary = true;
        return d;
    }
    let s = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = s.split('\n').collect();
    if s.ends_with('\n') {
        lines.pop();
    }
    d.hunks.push(Hunk {
        header: format!("@@ -0,0 +1,{} @@", lines.len()),
        lines: lines
            .iter()
            .enumerate()
            .map(|(i, l)| DiffLine {
                kind: LineKind::Add,
                old_no: None,
                new_no: Some(i as u32 + 1),
                text: l.trim_end_matches('\r').to_string(),
            })
            .collect(),
    });
    d
}

fn parse_hunk_header(h: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = h.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let range = |s: &str| -> Option<(u32, u32)> {
        match s.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((s.parse().ok()?, 1)),
        }
    };
    let (os, ol) = range(old)?;
    let (ns, nl) = range(new)?;
    Some((os, ol, ns, nl))
}

/// Parse unified diff text (as produced by `git diff`) for a single file.
pub fn parse_unified(path: &str, text: &str) -> FileDiff {
    let mut diff = FileDiff {
        path: path.to_string(),
        ..FileDiff::default()
    };
    let mut cur: Option<Hunk> = None;
    // Remaining old/new lines expected in the current hunk, and next line numbers.
    let (mut rem_old, mut rem_new) = (0u32, 0u32);
    let (mut old_no, mut new_no) = (0u32, 0u32);

    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    for line in lines {
        let in_hunk = cur.is_some() && (rem_old > 0 || rem_new > 0);
        if !in_hunk {
            if line.starts_with("@@ ") {
                if let Some(h) = cur.take() {
                    diff.hunks.push(h);
                }
                if let Some((os, ol, ns, nl)) = parse_hunk_header(line) {
                    (rem_old, rem_new, old_no, new_no) = (ol, nl, os, ns);
                    cur = Some(Hunk {
                        header: line.to_string(),
                        lines: Vec::new(),
                    });
                }
            } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                diff.binary = true;
            }
            // Everything else (file headers, "\ No newline" markers) is skipped.
            continue;
        }
        let Some(h) = cur.as_mut() else { continue };
        let (kind, body) = match line.as_bytes().first() {
            Some(b'+') => (LineKind::Add, &line[1..]),
            Some(b'-') => (LineKind::Del, &line[1..]),
            Some(b' ') => (LineKind::Context, &line[1..]),
            None => (LineKind::Context, ""),
            Some(_) => continue, // "\ No newline at end of file"
        };
        let (o, n) = match kind {
            LineKind::Add => (None, Some(new_no)),
            LineKind::Del => (Some(old_no), None),
            LineKind::Context => (Some(old_no), Some(new_no)),
        };
        if o.is_some() {
            old_no += 1;
            rem_old = rem_old.saturating_sub(1);
        }
        if n.is_some() {
            new_no += 1;
            rem_new = rem_new.saturating_sub(1);
        }
        h.lines.push(DiffLine {
            kind,
            old_no: o,
            new_no: n,
            text: body.to_string(),
        });
    }
    if let Some(h) = cur.take() {
        diff.hunks.push(h);
    }
    diff
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn nul(parts: &[&str]) -> Vec<u8> {
        let mut v = Vec::new();
        for p in parts {
            v.extend_from_slice(p.as_bytes());
            v.push(0);
        }
        v
    }

    #[test]
    fn porcelain_parsing() {
        let h = "0000000000000000000000000000000000000000";
        let ord = |xy: &str, p: &str| format!("1 {xy} N... 100644 100644 100644 {h} {h} {p}");
        let out = nul(&[
            &ord(".M", "src/a b.rs"),
            &ord("A.", "new.rs"),
            &ord(".D", "gone.rs"),
            &ord("D.", "gone2.rs"),
            &ord("MM", "both.rs"),
            &format!("2 R. N... 100644 100644 100644 {h} {h} R100 renamed.rs"),
            "old.rs",
            &format!("u UU N... 100644 100644 100644 100644 {h} {h} {h} conflict.rs"),
            "? untracked.txt",
            "! ignored.txt",
        ]);
        let r = parse_porcelain_v2(&out);
        assert_eq!(
            r,
            vec![
                ("src/a b.rs".into(), Status::Modified),
                ("new.rs".into(), Status::Added),
                ("gone.rs".into(), Status::Deleted),
                ("gone2.rs".into(), Status::Deleted),
                ("both.rs".into(), Status::Modified),
                ("renamed.rs".into(), Status::Renamed),
                ("conflict.rs".into(), Status::Conflict),
                ("untracked.txt".into(), Status::Untracked),
            ]
        );
    }

    #[test]
    fn numstat_parsing() {
        let out = nul(&[
            "3\t1\tsrc/a.rs",
            "-\t-\timg.png",
            "0\t0\t",
            "old name.rs",
            "new name.rs",
            "10\t0\tlast.rs",
        ]);
        let m = parse_numstat(&out);
        assert_eq!(m["src/a.rs"], (3, 1, false));
        assert_eq!(m["img.png"], (0, 0, true));
        assert_eq!(m["new name.rs"], (0, 0, false));
        assert!(!m.contains_key("old name.rs"));
        assert_eq!(m["last.rs"], (10, 0, false));
    }

    #[test]
    fn unified_multiple_hunks_and_marker() {
        let t = "diff --git a/f.txt b/f.txt\nindex 1..2 100644\n--- a/f.txt\n+++ b/f.txt\n\
@@ -1,3 +1,3 @@ fn x\n a\n-b\n+B\n c\n\
@@ -10,2 +10,3 @@\n k\n+new\n l\n\
@@ -20 +21 @@\n-- dashes\n\\ No newline at end of file\n++plus\n\\ No newline at end of file\n";
        let d = parse_unified("f.txt", t);
        assert!(!d.binary);
        assert_eq!(d.hunks.len(), 3);
        assert_eq!(d.hunks[0].header, "@@ -1,3 +1,3 @@ fn x");
        let l = &d.hunks[0].lines;
        assert_eq!(l.len(), 4);
        assert_eq!((l[0].old_no, l[0].new_no), (Some(1), Some(1)));
        assert_eq!(
            (l[1].kind, l[1].old_no, l[1].new_no),
            (LineKind::Del, Some(2), None)
        );
        assert_eq!(
            (l[2].kind, l[2].old_no, l[2].new_no),
            (LineKind::Add, None, Some(2))
        );
        assert_eq!((l[3].old_no, l[3].new_no), (Some(3), Some(3)));
        let l = &d.hunks[1].lines;
        assert_eq!(l[1].new_no, Some(11));
        assert_eq!(l[2].old_no, Some(11));
        assert_eq!(l[2].new_no, Some(12));
        let l = &d.hunks[2].lines;
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].text, "- dashes");
        assert_eq!(l[0].kind, LineKind::Del);
        assert_eq!(l[1].text, "+plus");
        assert_eq!(l[1].new_no, Some(21));
    }

    #[test]
    fn unified_binary_and_rename() {
        let d = parse_unified(
            "i.png",
            "diff --git a/i.png b/i.png\nBinary files a/i.png and b/i.png differ\n",
        );
        assert!(d.binary);
        assert!(d.hunks.is_empty());
        let d = parse_unified(
            "i.png",
            "diff --git a/i.png b/i.png\nGIT binary patch\nliteral 3\n",
        );
        assert!(d.binary);

        let t = "diff --git a/old.rs b/new.rs\nsimilarity index 90%\nrename from old.rs\nrename to new.rs\nindex 1..2 100644\n--- a/old.rs\n+++ b/new.rs\n@@ -1 +1 @@\n-x\n+y\n";
        let d = parse_unified("new.rs", t);
        assert_eq!(d.hunks.len(), 1);
        assert_eq!(d.hunks[0].lines.len(), 2);

        let d = parse_unified("x", "");
        assert!(d.hunks.is_empty() && !d.binary);
    }

    #[test]
    fn unified_empty_context_line() {
        // Some tools strip the trailing space of blank context lines.
        let d = parse_unified("f", "@@ -1,3 +1,3 @@\n a\n\n-c\n+d\n");
        let l = &d.hunks[0].lines;
        assert_eq!(l.len(), 4);
        assert_eq!(l[1].kind, LineKind::Context);
        assert_eq!(l[1].text, "");
    }

    #[test]
    fn tree_ordering_and_sums() {
        let f = |s: Option<Status>, a, r| FileInfo {
            status: s,
            added: a,
            removed: r,
            binary: false,
        };
        let entries = build_tree(vec![
            ("zeta.txt".into(), f(None, 0, 0)),
            ("Alpha.txt".into(), f(None, 0, 0)),
            ("src/b.rs".into(), f(Some(Status::Modified), 2, 1)),
            ("src/a.rs".into(), f(Some(Status::Added), 5, 0)),
            ("src/deep/x.rs".into(), f(Some(Status::Modified), 1, 1)),
            ("docs/r.md".into(), f(None, 0, 0)),
        ]);
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "docs",
                "docs/r.md",
                "src",
                "src/deep",
                "src/deep/x.rs",
                "src/a.rs",
                "src/b.rs",
                "Alpha.txt",
                "zeta.txt"
            ]
        );
        let src = &entries[2];
        assert!(src.is_dir && src.status.is_none());
        assert_eq!((src.added, src.removed), (8, 2));
        assert_eq!((entries[3].added, entries[3].removed), (1, 1));
    }

    #[test]
    fn line_counting() {
        assert_eq!(count_lines(b""), 0);
        assert_eq!(count_lines(b"a\n"), 1);
        assert_eq!(count_lines(b"a\nb"), 2);
        assert_eq!(count_lines(b"a\n\nb\n"), 3);
    }

    // -- integration ------------------------------------------------------

    fn have_git() -> bool {
        Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let p =
                std::env::temp_dir().join(format!("kg-changes-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} failed");
    }

    fn write(dir: &Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    fn find<'a>(s: &'a Snapshot, p: &str) -> &'a Entry {
        s.entries
            .iter()
            .find(|e| e.path == p)
            .unwrap_or_else(|| panic!("missing {p}: {:?}", s.entries))
    }

    #[test]
    fn not_a_repo() {
        if !have_git() {
            return;
        }
        let t = TempDir::new("norepo");
        write(&t.0, "a.txt", "x\n");
        // Only assert when the temp dir is not itself inside some repo.
        if git(&t.0, &["rev-parse", "--show-prefix"]).is_none() {
            let s = collect(&t.0);
            assert!(!s.is_repo);
            assert_eq!(find(&s, "a.txt").status, None);
        }
    }

    #[test]
    fn repo_integration() {
        if !have_git() {
            eprintln!("git missing, skipping");
            return;
        }
        let t = TempDir::new("repo");
        let d = &t.0;
        run(d, &["init", "-q"]);
        write(d, ".gitignore", "ignored.txt\n");
        write(d, "a.txt", "1\n2\n3\n");
        write(d, "sub/b.txt", "x\ny\n");
        write(d, "sub/keep.txt", "k\n");
        write(d, "bin.dat", "ab\0cd");
        run(d, &["add", "-A"]);
        run(d, &["commit", "-q", "-m", "init"]);

        write(d, "a.txt", "1\ntwo\n3\n4\n");
        std::fs::remove_file(d.join("sub/b.txt")).unwrap();
        write(d, "sub/new.txt", "n1\nn2\nn3\n");
        write(d, "ignored.txt", "nope\n");
        write(d, "blob.bin", "\0\0\0");
        write(d, "bin.dat", "ab\0cd\0ef");

        let s = collect(d);
        assert!(s.is_repo);
        assert!(s.entries.iter().all(|e| e.path != "ignored.txt"));
        let a = find(&s, "a.txt");
        assert_eq!(a.status, Some(Status::Modified));
        assert_eq!((a.added, a.removed), (2, 1));
        let b = find(&s, "sub/b.txt");
        assert_eq!(b.status, Some(Status::Deleted));
        assert_eq!((b.added, b.removed), (0, 2));
        let n = find(&s, "sub/new.txt");
        assert_eq!(n.status, Some(Status::Untracked));
        assert_eq!(n.added, 3);
        assert!(find(&s, "blob.bin").binary);
        assert!(find(&s, "bin.dat").binary);
        let sub = find(&s, "sub");
        assert!(sub.is_dir);
        assert_eq!((sub.added, sub.removed), (3, 2));
        assert_eq!(find(&s, "sub/keep.txt").status, None);
        let pos = |p: &str| s.entries.iter().position(|e| e.path == p).unwrap();
        assert!(pos("sub") < pos("sub/b.txt"));
        assert!(pos("sub") < pos("a.txt"));
        assert_eq!(s.total_files_changed, 5);
        assert_eq!((s.total_added, s.total_removed), (5, 3));

        let fd = file_diff(d, "a.txt");
        assert_eq!(fd.hunks.len(), 1);
        let adds = fd.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind == LineKind::Add)
            .count();
        assert_eq!(adds, 2);
        let fd = file_diff(d, "sub/new.txt");
        assert_eq!(fd.hunks[0].lines.len(), 3);
        assert!(fd.hunks[0].lines.iter().all(|l| l.kind == LineKind::Add));
        let fd = file_diff(d, "sub/b.txt");
        assert!(fd.hunks[0].lines.iter().all(|l| l.kind == LineKind::Del));
        assert!(file_diff(d, "bin.dat").binary);
        assert!(file_diff(d, "blob.bin").binary);
        assert!(file_diff(d, "sub/keep.txt").hunks.is_empty());

        // A subdirectory as root.
        let s2 = collect(&d.join("sub"));
        assert!(s2.is_repo);
        assert_eq!(find(&s2, "new.txt").status, Some(Status::Untracked));
        let b2 = find(&s2, "b.txt");
        assert_eq!(b2.added + b2.removed, 2);
        assert!(s2.entries.iter().all(|e| e.path != "a.txt"));
    }

    #[test]
    fn parent_folder_of_several_repos() {
        if !have_git() {
            return;
        }
        let t = TempDir::new("multi");
        let d = &t.0;
        for name in ["api", "web/app"] {
            let r = d.join(name);
            std::fs::create_dir_all(&r).unwrap();
            run(&r, &["init", "-q"]);
            write(&r, "src/main.rs", "one\n");
            run(&r, &["add", "."]);
            run(&r, &["commit", "-q", "-m", "init"]);
        }
        write(d, "api/src/main.rs", "one\ntwo\nthree\n");
        write(d, "web/app/new.txt", "x\ny\n");
        write(d, "stray.txt", "not in a repo\n");
        write(d, ".gitignore", "skipme/\n");
        write(d, "skipme/big.bin", "x");
        write(d, "docs/readme.md", "hi\n");
        std::fs::create_dir_all(d.join("node_modules/dep/.git")).unwrap();

        let s = collect(d);
        assert!(s.is_repo);
        assert_eq!(find(&s, "api/src/main.rs").added, 2);
        assert_eq!(find(&s, "web/app/new.txt").status, Some(Status::Untracked));
        assert_eq!(find(&s, "web").added, 2);
        assert!(
            s.entries
                .iter()
                .all(|e| !e.path.starts_with("node_modules"))
        );
        // A plain file outside any repo is listed (without status); ignored paths are not.
        assert_eq!(find(&s, "stray.txt").status, None);
        assert!(s.entries.iter().all(|e| e.path != "skipme/big.bin"));
        assert_eq!(find(&s, "docs/readme.md").status, None);
        assert_eq!(s.total_files_changed, 2);

        // The diff is routed to the repository that owns the file.
        let df = file_diff(d, "api/src/main.rs");
        assert_eq!(df.path, "api/src/main.rs");
        assert_eq!(df.hunks.len(), 1);
        let un = file_diff(d, "web/app/new.txt");
        assert_eq!(un.hunks[0].lines.len(), 2);
    }

    #[test]
    fn plain_folder_without_git_is_a_tree() {
        let t = TempDir::new("nogit");
        let d = &t.0;
        write(d, "src/lib.rs", "a\n");
        write(d, "README.md", "r\n");
        write(d, ".gitignore", "*.log\nbuild/\n");
        write(d, "run.log", "noise");
        write(d, "build/out.o", "x");
        write(d, "src/deep/mod.rs", "m\n");
        write(d, ".cache/junk.bin", "j");
        write(d, ".github/ci.yml", "on: push\n");
        let s = collect(d);
        assert!(!s.is_repo);
        assert!(s.entries.iter().all(|e| !e.path.starts_with(".cache")));
        find(&s, ".github/ci.yml");
        for p in [
            "src",
            "src/lib.rs",
            "src/deep/mod.rs",
            "README.md",
            ".gitignore",
        ] {
            let e = find(&s, p);
            assert!(e.status.is_none());
        }
        assert!(find(&s, "src").is_dir);
        assert!(
            s.entries
                .iter()
                .all(|e| e.path != "run.log" && !e.path.starts_with("build"))
        );
        assert_eq!(s.total_files_changed, 0);
    }

    #[test]
    fn repo_without_commits_and_collector() {
        if !have_git() {
            return;
        }
        let t = TempDir::new("nocommit");
        let d = &t.0;
        run(d, &["init", "-q"]);
        write(d, "a.txt", "1\n2\n");
        write(d, "u.txt", "z\n");
        run(d, &["add", "a.txt"]);

        let s = collect(d);
        assert!(s.is_repo);
        let a = find(&s, "a.txt");
        assert_eq!(a.status, Some(Status::Added));
        assert_eq!(a.added, 2);
        assert_eq!(find(&s, "u.txt").status, Some(Status::Untracked));
        let fd = file_diff(d, "a.txt");
        assert_eq!(fd.hunks.len(), 1);
        assert_eq!(file_diff(d, "u.txt").hunks[0].lines.len(), 1);

        let c = Collector::new();
        assert!(!c.snapshot().is_repo);
        c.set_root(Some(d.clone()));
        let mut ok = false;
        for _ in 0..100 {
            if c.snapshot().entries.len() == 2 {
                ok = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(ok, "collector never produced a snapshot");
        c.set_root(None);
        assert!(c.snapshot().entries.is_empty());
    }
}
