//! Advanced search: filters (kind, size, date modified), glob patterns
//! (`*.txt`, `report-??`) or plain substring matching on names, and a bounded
//! recursive walk for "include subfolders". Results of a recursive search are
//! listed with paths RELATIVE to the folder searched (`sub/dir/file.txt`), so
//! every file action (open, rename, delete, drag) keeps working through
//! `join_path(cwd, name)`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::fsops::{self, base_name, join_path, Entry};
use crate::look;
use crate::ui;

/// Kind filter: 0 any, 1 folders, 2 images, 3 documents, 4 programs.
pub const KIND_LABELS: [&str; 5] = ["files.kind_any", "files.kind.folder", "files.kind.image", "files.kind_docs", "files.kind.program"];
/// Size filter: 0 any, 1 empty, 2 < 100 KB, 3 100 KB – 1 MB, 4 > 1 MB, 5 > 10 MB.
pub const SIZE_LABELS: [&str; 6] = ["files.size_any", "files.size_empty", "files.size_small", "files.size_medium", "files.size_large", "files.size_huge"];
/// Date filter: 0 any, 1 last 24 h, 2 last 7 days, 3 last 30 days, 4 last year.
pub const DATE_LABELS: [&str; 5] = ["files.date_any", "files.date_today", "files.date_week", "files.date_month", "files.date_year"];

/// Bounds of a recursive search.
const MAX_DEPTH: u32 = 16;
const MAX_VISITED: usize = 6000;
pub const MAX_RESULTS: usize = 1000;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Filters {
    pub kind: u8,
    pub size: u8,
    pub date: u8,
}

impl Filters {
    pub fn active(&self) -> bool {
        self.kind != 0 || self.size != 0 || self.date != 0
    }

    /// Whether `e` passes the kind / size / date filters (`now` = Unix secs).
    pub fn accept(&self, e: &Entry, now: i64) -> bool {
        let name = base_name(&e.name);
        let kind_ok = match self.kind {
            1 => e.is_dir,
            2 => !e.is_dir && look::is_image(name),
            3 => !e.is_dir && (look::is_text(name) || name.to_ascii_lowercase().ends_with(".pdf")),
            4 => !e.is_dir && e.mode & 0o111 != 0 && !look::is_text(name) && !look::is_image(name),
            _ => true,
        };
        if !kind_ok {
            return false;
        }
        let size_ok = e.is_dir && self.size == 0
            || match self.size {
                0 => true,
                1 => !e.is_dir && e.size == 0,
                2 => !e.is_dir && e.size < 100 * 1024,
                3 => !e.is_dir && e.size >= 100 * 1024 && e.size < 1024 * 1024,
                4 => !e.is_dir && e.size >= 1024 * 1024,
                _ => !e.is_dir && e.size >= 10 * 1024 * 1024,
            };
        if !size_ok {
            return false;
        }
        let age = |days: i64| e.mtime != 0 && now - (e.mtime as i64) <= days * 86400;
        match self.date {
            1 => age(1),
            2 => age(7),
            3 => age(30),
            4 => age(365),
            _ => true,
        }
    }
}

/// Case-insensitive glob (`*`, `?`) when the query has wildcards, else a
/// case-insensitive substring match. An empty query matches everything.
pub fn name_matches(name: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if query.contains('*') || query.contains('?') {
        let n: Vec<char> = name.to_lowercase().chars().collect();
        let p: Vec<char> = query.to_lowercase().chars().collect();
        glob(&n, &p)
    } else {
        fsops::contains_ci(name, query)
    }
}

fn glob(n: &[char], p: &[char]) -> bool {
    // Iterative matcher with backtracking to the last '*'.
    let (mut i, mut j) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while i < n.len() {
        if j < p.len() && (p[j] == '?' || p[j] == n[i]) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == '*' {
            star = j;
            mark = i;
            j += 1;
        } else if star != usize::MAX {
            j = star + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == '*' {
        j += 1;
    }
    j == p.len()
}

/// Walk `root` (breadth first, bounded) collecting entries whose name matches
/// `query` and that pass `filters`. Names in the result are relative to `root`.
/// Returns the results and whether the walk stopped early (limits hit).
pub fn recursive(root: &str, query: &str, filters: &Filters, show_hidden: bool, skip: &str) -> (Vec<Entry>, bool) {
    let now = mikro_gui::sys::gettime();
    let mut out: Vec<Entry> = Vec::new();
    let mut queue: Vec<(String, u32)> = alloc::vec![(String::new(), 0)];
    let mut visited = 0usize;
    let mut truncated = false;
    let mut qi = 0;
    while qi < queue.len() {
        let (rel, depth) = queue[qi].clone();
        qi += 1;
        let dir = if rel.is_empty() { String::from(root) } else { join_path(root, &rel) };
        if !skip.is_empty() && dir == skip {
            continue; // never descend into the Trash from elsewhere
        }
        let Ok(list) = fsops::load_dir(&dir) else { continue };
        for e in list {
            visited += 1;
            if visited > MAX_VISITED || out.len() >= MAX_RESULTS {
                truncated = true;
                break;
            }
            if e.name.starts_with('.') && !show_hidden {
                continue;
            }
            let rel_name = if rel.is_empty() { e.name.clone() } else { alloc::format!("{}/{}", rel, e.name) };
            if e.is_dir && depth + 1 < MAX_DEPTH {
                queue.push((rel_name.clone(), depth + 1));
            } else if e.is_dir {
                truncated = true;
            }
            let mut r = e;
            let matched = name_matches(&r.name, query) && filters.accept(&r, now);
            if matched {
                r.name = rel_name;
                out.push(r);
            }
        }
        if truncated {
            break;
        }
    }
    let _ = ui::n;
    (out, truncated)
}
