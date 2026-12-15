//! Incremental directory scanner: walks a folder tree one `readdir` at a
//! time into a [`Tree`], doing a bounded amount of work per call so the UI
//! keeps painting progress (paths under fsd cost one RPC per entry).

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::sys;

use crate::model::{self, Tree, ROOT};

/// Stop adding nodes past this many (memory bound); the result is marked
/// partial.
pub const MAX_NODES: usize = 200_000;
/// Directory depth cap (symlink-free trees are shallow; guards loops).
const MAX_DEPTH: usize = 48;

struct Pending {
    node: u32,
    path: Vec<u8>, // NUL-terminated
    index: u64,
    depth: usize,
}

pub struct Scanner {
    pub tree: Tree,
    stack: Vec<Pending>,
    pub done: bool,
    pub partial: bool,
    /// Directories that could not be read (permission, I/O).
    pub unreadable: u32,
    /// Only descend into / record entries for which this returns true.
    filter: fn(&str) -> bool,
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn accept_all(_: &str) -> bool {
    true
}

impl Scanner {
    pub fn new(root: &str) -> Scanner {
        Scanner::with_filter(root, accept_all)
    }

    pub fn with_filter(root: &str, filter: fn(&str) -> bool) -> Scanner {
        let tree = Tree::new(root);
        let mut st = Vec::new();
        st.push(Pending { node: ROOT, path: cpath(root), index: 0, depth: 0 });
        Scanner { tree, stack: st, done: false, partial: false, unreadable: 0, filter }
    }

    /// Do up to `budget` readdir calls (or until `deadline_ms` uptime).
    /// Returns true if anything changed.
    pub fn step(&mut self, budget: usize, deadline_ms: i64) -> bool {
        if self.done {
            return false;
        }
        let mut changed = false;
        let mut ent = sys::DirEntry::zeroed();
        for _ in 0..budget {
            if sys::vdso_uptime_ms() >= deadline_ms {
                break;
            }
            let Some(top) = self.stack.last_mut() else {
                self.done = true;
                return true;
            };
            let r = sys::readdir(&top.path, top.index, &mut ent);
            if r <= 0 {
                if r < 0 && top.index == 0 {
                    self.unreadable += 1;
                }
                self.stack.pop();
                changed = true;
                continue;
            }
            top.index += 1;
            changed = true;
            let name_len = ent.name.iter().position(|&c| c == 0).unwrap_or(ent.name.len());
            let Ok(name) = core::str::from_utf8(&ent.name[..name_len]) else { continue };
            if name.is_empty() || name == "." || name == ".." || name.contains('/') {
                continue;
            }
            if self.tree.len() >= MAX_NODES {
                self.partial = true;
                self.stack.clear();
                self.done = true;
                return true;
            }
            let (node, depth) = (top.node, top.depth);
            let dir_path = String::from_utf8_lossy(&top.path[..top.path.len() - 1]).into_owned();
            let full = model::join(&dir_path, name);
            if !(self.filter)(&full) {
                continue;
            }
            let (mut ftype, mut size, mut uid) = (ent.file_type, ent.size, ent.uid);
            if ftype == sys::FT_REGULAR && size == 0 {
                // fsd-served folders list names only (type "regular", size 0):
                // ask stat for the real type and size.
                let mut st = sys::Stat::zeroed();
                if sys::stat(&cpath(&full), &mut st) == 0 {
                    ftype = st.file_type;
                    size = st.size;
                    uid = st.uid;
                }
            }
            match ftype {
                2 | 6 => {
                    let idx = self.tree.add(node, name, 0, true, uid);
                    if depth < MAX_DEPTH && !model::skip_scan(&full) {
                        self.stack.push(Pending { node: idx, path: cpath(&full), index: 0, depth: depth + 1 });
                    }
                }
                1 => {
                    self.tree.add(node, name, size, false, uid);
                }
                _ => {} // symlinks, devices: not counted
            }
        }
        changed
    }
}
