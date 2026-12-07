//! TEMPORARY copy of the types only; replaced on merge by the real module.
#![allow(dead_code)]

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
    pub path: String,
    pub is_dir: bool,
    pub status: Option<Status>,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub root: std::path::PathBuf,
    pub is_repo: bool,
    pub entries: Vec<Entry>,
    pub total_files_changed: u32,
    pub total_added: u32,
    pub total_removed: u32,
}
