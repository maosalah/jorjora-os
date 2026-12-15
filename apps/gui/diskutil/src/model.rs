//! Pure helpers for Disk Utility — no syscalls, no drawing, so they compile
//! (and are unit-tested) on the host too: the size tree the usage analyzer
//! and the cleanup scanner build, the squarified treemap layout, path
//! helpers and the cleanup / scan path filters, FAT label rules.

use alloc::string::String;
use alloc::vec::Vec;

// ── Paths ───────────────────────────────────────────────────────────────────

pub fn join(dir: &str, name: &str) -> String {
    let mut s = String::from(dir);
    if !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(name);
    s
}

pub fn parent(path: &str) -> String {
    match path.trim_end_matches('/').rfind('/') {
        Some(0) | None => String::from("/"),
        Some(i) => String::from(&path[..i]),
    }
}

pub fn base_name(path: &str) -> &str {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// `path` is `dir` or inside it.
pub fn is_under(path: &str, dir: &str) -> bool {
    let d = dir.trim_end_matches('/');
    if d.is_empty() {
        return path.starts_with('/');
    }
    path == d || (path.starts_with(d) && path.as_bytes().get(d.len()) == Some(&b'/'))
}

/// Pseudo filesystems and device trees a usage scan never descends into.
pub fn skip_scan(path: &str) -> bool {
    ["/proc", "/dev", "/sys"].iter().any(|d| is_under(path, d))
}

/// A rotated / archived log file name (`x.log.1`, `x.old`, `x.gz`, ...):
/// the only logs Cleanup offers to delete (live logs are held open).
pub fn is_rotated_log(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if n.ends_with(".old") || n.ends_with(".gz") || n.ends_with(".bak") {
        return true;
    }
    match n.rsplit_once('.') {
        Some((stem, num)) => !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) && stem.contains(".log"),
        None => false,
    }
}

/// Paths Cleanup must never delete, whatever a scan found: the system trees
/// and the user's top-level folders themselves.
pub fn cleanup_protected(path: &str, home: &str) -> bool {
    let p = path.trim_end_matches('/');
    if p.is_empty() || p == "/" || p == home.trim_end_matches('/') {
        return true;
    }
    for sys in ["/System", "/Applications", "/etc", "/bin", "/boot", "/Library", "/Recovery", "/Developer", "/dev", "/proc", "/sys"] {
        if is_under(p, sys) {
            return true;
        }
    }
    // The container folders themselves stay; only their contents go.
    for keep in [".Trash", ".cache", ".Trash/.info", "Library/Caches"] {
        if p == join(home, keep).as_str() {
            return true;
        }
    }
    p == "/tmp" || p == "/var/log" || p == "/var" || p == "/Users"
}

// ── FAT volume names ────────────────────────────────────────────────────────

/// Characters a FAT volume name may hold here (the kernel enforces the same).
pub fn label_char_ok(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ' '
}

/// A typed volume name, upper-cased and validated (1-11 allowed chars).
pub fn clean_label(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.len() > 11 || !t.chars().all(label_char_ok) {
        return None;
    }
    Some(t.to_ascii_uppercase())
}

// ── Percentages ─────────────────────────────────────────────────────────────

/// `part / total` in permille (0..=1000), saturating, 0 for an empty total.
pub fn permille(part: u64, total: u64) -> u32 {
    if total == 0 {
        return 0;
    }
    ((part.min(total) as u128 * 1000 / total as u128) as u32).min(1000)
}

// ── Size tree ───────────────────────────────────────────────────────────────

pub const ROOT: u32 = 0;
pub const NONE: u32 = u32::MAX;

#[derive(Clone)]
pub struct Node {
    pub name: String,
    pub parent: u32,
    /// Total bytes (files: own size; folders: everything below).
    pub size: u64,
    /// Files below (1 for a file).
    pub files: u32,
    pub is_dir: bool,
    pub uid: u32,
    pub children: Vec<u32>,
}

/// An arena of nodes rooted at index 0. Adding a node adds its size and file
/// count to every ancestor, so totals are always current while a scan runs.
pub struct Tree {
    pub nodes: Vec<Node>,
    pub root_path: String,
}

impl Tree {
    pub fn new(root_path: &str) -> Tree {
        Tree {
            nodes: alloc::vec![Node { name: String::from(root_path), parent: NONE, size: 0, files: 0, is_dir: true, uid: 0, children: Vec::new() }],
            root_path: String::from(root_path),
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn add(&mut self, parent: u32, name: &str, size: u64, is_dir: bool, uid: u32) -> u32 {
        let idx = self.nodes.len() as u32;
        self.nodes.push(Node {
            name: String::from(name),
            parent,
            size: 0,
            files: 0,
            is_dir,
            uid,
            children: Vec::new(),
        });
        if let Some(p) = self.nodes.get_mut(parent as usize) {
            p.children.push(idx);
        }
        if !is_dir {
            self.grow(idx, size, 1);
        }
        idx
    }

    /// Add `bytes` / `files` to `idx` and all its ancestors.
    fn grow(&mut self, idx: u32, bytes: u64, files: u32) {
        let mut i = idx;
        let mut guard = 0;
        while i != NONE && guard < 4096 {
            let n = &mut self.nodes[i as usize];
            n.size = n.size.saturating_add(bytes);
            n.files = n.files.saturating_add(files);
            i = n.parent;
            guard += 1;
        }
    }

    /// Remove `idx`'s weight from its ancestors and detach it (after it was
    /// deleted on disk). The arena slot stays (indices are stable).
    pub fn detach(&mut self, idx: u32) {
        if idx == ROOT || idx as usize >= self.nodes.len() {
            return;
        }
        let (size, files, parent) = {
            let n = &self.nodes[idx as usize];
            (n.size, n.files, n.parent)
        };
        let mut i = parent;
        let mut guard = 0;
        while i != NONE && guard < 4096 {
            let n = &mut self.nodes[i as usize];
            n.size = n.size.saturating_sub(size);
            n.files = n.files.saturating_sub(files);
            i = n.parent;
            guard += 1;
        }
        if parent != NONE {
            self.nodes[parent as usize].children.retain(|&c| c != idx);
        }
        self.nodes[idx as usize].parent = NONE;
    }

    /// Absolute path of `idx`.
    pub fn path(&self, idx: u32) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let mut i = idx;
        let mut guard = 0;
        while i != ROOT && i != NONE && guard < 4096 {
            parts.push(&self.nodes[i as usize].name);
            i = self.nodes[i as usize].parent;
            guard += 1;
        }
        let mut p = String::from(self.root_path.trim_end_matches('/'));
        for s in parts.iter().rev() {
            p.push('/');
            p.push_str(s);
        }
        if p.is_empty() {
            p.push('/');
        }
        p
    }

    /// Children of `idx`, biggest first (ties by name).
    pub fn sorted_children(&self, idx: u32) -> Vec<u32> {
        let mut v = self.nodes[idx as usize].children.clone();
        v.sort_by(|&a, &b| {
            let (na, nb) = (&self.nodes[a as usize], &self.nodes[b as usize]);
            nb.size.cmp(&na.size).then_with(|| na.name.cmp(&nb.name))
        });
        v
    }

    /// The `n` biggest files anywhere below `idx`, biggest first.
    pub fn largest_files(&self, idx: u32, n: usize, min_size: u64) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        let mut stack = alloc::vec![idx];
        while let Some(i) = stack.pop() {
            let node = &self.nodes[i as usize];
            if node.is_dir {
                stack.extend_from_slice(&node.children);
            } else if node.size >= min_size {
                out.push(i);
            }
        }
        out.sort_by(|&a, &b| self.nodes[b as usize].size.cmp(&self.nodes[a as usize].size));
        out.truncate(n);
        out
    }

    /// Post-order list of `idx` and everything below it (children before
    /// their folder): the order a recursive delete must follow.
    pub fn post_order(&self, idx: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut stack: Vec<(u32, bool)> = alloc::vec![(idx, false)];
        while let Some((i, expanded)) = stack.pop() {
            if expanded || !self.nodes[i as usize].is_dir {
                out.push(i);
                continue;
            }
            stack.push((i, true));
            for &c in self.nodes[i as usize].children.iter() {
                stack.push((c, false));
            }
        }
        out
    }
}

// ── Squarified treemap ──────────────────────────────────────────────────────

/// Lay out `sizes` (biggest first for best results) in the rectangle
/// (x, y, w, h) with the squarified algorithm (Bruls, Huizing & van Wijk).
/// Returns one integer rect per input, in input order; zero sizes get empty
/// rects. Rects tile the area without overlap (rounding is absorbed by the
/// last item of each strip).
pub fn squarify(sizes: &[u64], x: i32, y: i32, w: i32, h: i32) -> Vec<(i32, i32, i32, i32)> {
    let mut out = alloc::vec![(x, y, 0, 0); sizes.len()];
    let total: u128 = sizes.iter().map(|&s| s as u128).sum();
    if total == 0 || w <= 0 || h <= 0 {
        return out;
    }
    // Work in f64-free fixed point: areas scaled to the rect's pixel area.
    let area = (w as u128) * (h as u128);
    let scaled: Vec<u128> = sizes.iter().map(|&s| s as u128 * area * 1024 / total).collect();
    let (mut rx, mut ry, mut rw, mut rh) = (x, y, w, h);
    let mut i = 0usize;
    let n = sizes.len();
    while i < n && rw > 0 && rh > 0 {
        if scaled[i] == 0 {
            i += 1;
            continue;
        }
        let side = rw.min(rh) as u128;
        // Grow the strip while the worst aspect ratio improves.
        let mut end = i + 1;
        let mut sum = scaled[i];
        let mut best = worst(&scaled[i..end], sum, side);
        while end < n && scaled[end] > 0 {
            let s2 = sum + scaled[end];
            let w2 = worst(&scaled[i..end + 1], s2, side);
            if w2 > best {
                break;
            }
            best = w2;
            sum = s2;
            end += 1;
        }
        // Strip thickness = sum / side (in px; areas are ×1024).
        let horizontal = rw >= rh; // strip runs along the shorter side
        let thick_full = if horizontal { rw } else { rh };
        let last_strip = end >= n || scaled[end..].iter().all(|&s| s == 0);
        let thick = if last_strip {
            thick_full
        } else {
            ((sum / 1024 / side.max(1)) as i32).clamp(1, thick_full)
        };
        let mut off = 0i32;
        for k in i..end {
            let len_full = side as i32;
            let len = if k + 1 == end {
                len_full - off
            } else {
                ((scaled[k] * side / sum.max(1)) as i32).clamp(0, len_full - off)
            };
            out[k] = if horizontal { (rx, ry + off, thick, len) } else { (rx + off, ry, len, thick) };
            off += len;
        }
        if horizontal {
            rx += thick;
            rw -= thick;
        } else {
            ry += thick;
            rh -= thick;
        }
        i = end;
    }
    out
}

/// Worst aspect ratio (×1000) of a strip of `items` (summing to `sum`) laid
/// along a side of length `side`.
fn worst(items: &[u128], sum: u128, side: u128) -> u128 {
    if sum == 0 || side == 0 {
        return u128::MAX;
    }
    let s2 = side * side * 1024;
    let mut w = 0u128;
    for &r in items {
        if r == 0 {
            continue;
        }
        // max(side²·r / sum², sum² / (side²·r)), all ×1024 scaled.
        let a = s2 * r * 1000 / (sum * sum).max(1);
        let b = sum * sum * 1000 / (s2 * r).max(1);
        w = w.max(a.max(b));
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/Users/x", "b"), "/Users/x/b");
        assert_eq!(parent("/Users/x/b"), "/Users/x");
        assert_eq!(parent("/a"), "/");
        assert_eq!(base_name("/Users/x/b/"), "b");
        assert!(is_under("/tmp/a", "/tmp"));
        assert!(!is_under("/tmpx", "/tmp"));
        assert!(is_under("/tmp", "/tmp"));
        assert!(skip_scan("/proc/1"));
        assert!(!skip_scan("/process"));
    }

    #[test]
    fn logs_and_protection() {
        assert!(is_rotated_log("kernel.log.1"));
        assert!(is_rotated_log("x.old"));
        assert!(!is_rotated_log("kernel.log"));
        assert!(!is_rotated_log("data.1"));
        let home = "/Users/u";
        assert!(cleanup_protected("/Users/u", home));
        assert!(cleanup_protected("/Users/u/.Trash", home));
        assert!(!cleanup_protected("/Users/u/.Trash/file", home));
        assert!(cleanup_protected("/System/bin/ls", home));
        assert!(cleanup_protected("/tmp", home));
        assert!(!cleanup_protected("/tmp/junk", home));
    }

    #[test]
    fn labels() {
        assert_eq!(clean_label(" usb stick ").as_deref(), Some("USB STICK"));
        assert_eq!(clean_label(""), None);
        assert_eq!(clean_label("ABCDEFGHIJKL"), None);
        assert_eq!(clean_label("a/b"), None);
    }

    #[test]
    fn tree_aggregates() {
        let mut t = Tree::new("/r");
        let d = t.add(ROOT, "d", 0, true, 0);
        let f1 = t.add(d, "f1", 100, false, 0);
        let f2 = t.add(ROOT, "f2", 50, false, 0);
        let e = t.add(d, "e", 0, true, 0);
        let f3 = t.add(e, "f3", 25, false, 0);
        assert_eq!(t.nodes[ROOT as usize].size, 175);
        assert_eq!(t.nodes[d as usize].size, 125);
        assert_eq!(t.nodes[ROOT as usize].files, 3);
        assert_eq!(t.path(f1), "/r/d/f1");
        assert_eq!(t.sorted_children(ROOT), alloc::vec![d, f2]);
        let big = t.largest_files(ROOT, 2, 0);
        assert_eq!(big, alloc::vec![f1, f2]);
        let po = t.post_order(d);
        assert_eq!(*po.last().unwrap(), d);
        assert!(po.iter().position(|&x| x == e).unwrap() > po.iter().position(|&x| x == f3).unwrap());
        t.detach(d);
        assert_eq!(t.nodes[ROOT as usize].size, 50);
        assert_eq!(t.nodes[ROOT as usize].files, 1);
        assert_eq!(t.nodes[ROOT as usize].children.len(), 1);
        let root_tree = Tree::new("/");
        assert_eq!(root_tree.path(ROOT), "/");
    }

    #[test]
    fn permille_math() {
        assert_eq!(permille(1, 0), 0);
        assert_eq!(permille(50, 100), 500);
        assert_eq!(permille(200, 100), 1000);
        assert_eq!(permille(u64::MAX / 2, u64::MAX), 499);
    }

    fn area(r: &(i32, i32, i32, i32)) -> i64 {
        r.2 as i64 * r.3 as i64
    }

    #[test]
    fn treemap_tiles_without_overlap() {
        let sizes = [600u64, 300, 200, 100, 50, 25, 0, 10];
        let (w, h) = (400, 300);
        let rects = squarify(&sizes, 10, 20, w, h);
        assert_eq!(rects.len(), sizes.len());
        let total: i64 = rects.iter().map(area).sum();
        assert_eq!(total, (w * h) as i64, "rects must tile the whole area");
        for r in &rects {
            assert!(r.0 >= 10 && r.1 >= 20 && r.0 + r.2 <= 10 + w && r.1 + r.3 <= 20 + h, "{:?} outside", r);
        }
        for i in 0..rects.len() {
            for j in i + 1..rects.len() {
                let (a, b) = (rects[i], rects[j]);
                let overlap = a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3;
                assert!(!overlap || area(&a) == 0 || area(&b) == 0, "{:?} overlaps {:?}", a, b);
            }
        }
        assert_eq!(area(&rects[6]), 0);
        // Bigger items get (roughly) bigger rects.
        assert!(area(&rects[0]) > area(&rects[1]));
        assert!(area(&rects[1]) > area(&rects[3]));
        // Proportional within a few percent for the biggest item.
        let want = (w * h) as i64 * 600 / 1285;
        assert!((area(&rects[0]) - want).abs() < want / 10, "{} vs {}", area(&rects[0]), want);
    }

    #[test]
    fn treemap_degenerate() {
        assert!(squarify(&[], 0, 0, 10, 10).is_empty());
        let r = squarify(&[0, 0], 0, 0, 10, 10);
        assert_eq!(r.iter().map(area).sum::<i64>(), 0);
        let r = squarify(&[5], 0, 0, 0, 10);
        assert_eq!(area(&r[0]), 0);
        let r = squarify(&[7], 3, 4, 10, 10);
        assert_eq!(r[0], (3, 4, 10, 10));
    }
}
