//! Host tests for the notes store (`apps/gui/src/pim/notes.rs`): the pure
//! helpers (title / snippet parsing, to-do lines, ids, index format, sorting,
//! search) and the whole store run against a temporary directory through a
//! std-backed `sys` shim (guest paths are used verbatim as host paths).

#![allow(dead_code)]

extern crate alloc;

/// std-backed stand-in for the syscalls the store uses.
mod sys {
    pub use mikro_abi::{DirEntry, Stat};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, Ordering};

    fn p(path: &[u8]) -> PathBuf {
        let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
        PathBuf::from(std::str::from_utf8(&path[..end]).unwrap())
    }
    /// A fake clock: each call is one second later.
    static NOW: AtomicI64 = AtomicI64::new(1_760_000_000);
    pub fn gettime() -> i64 {
        NOW.fetch_add(1, Ordering::Relaxed)
    }
    pub fn stat(path: &[u8], out: &mut Stat) -> i64 {
        match std::fs::metadata(p(path)) {
            Ok(md) => {
                *out = Stat::zeroed();
                out.file_type = if md.is_dir() { 2 } else { 1 };
                out.size = md.len();
                // The real FS reports mtime; leave 0 so the index time is used.
                0
            }
            Err(_) => -2,
        }
    }
    pub fn mkdir(path: &[u8], _mode: u32) -> i64 {
        if std::fs::create_dir(p(path)).is_ok() { 0 } else { -17 }
    }
    pub fn unlink(path: &[u8]) -> i64 {
        if std::fs::remove_file(p(path)).is_ok() { 0 } else { -2 }
    }
    pub fn rename(old: &[u8], new: &[u8]) -> i64 {
        if std::fs::rename(p(old), p(new)).is_ok() { 0 } else { -2 }
    }
    pub fn read_file_all(path: &[u8]) -> Option<Vec<u8>> {
        let v = std::fs::read(p(path)).ok()?;
        if v.is_empty() { None } else { Some(v) }
    }
    pub fn read_file(path: &[u8]) -> Option<Vec<u8>> {
        read_file_all(path)
    }
    pub fn write_file(path: &[u8], data: &[u8]) -> bool {
        std::fs::write(p(path), data).is_ok()
    }
    pub fn readdir(path: &[u8], index: u64, out: &mut DirEntry) -> i64 {
        let Ok(rd) = std::fs::read_dir(p(path)) else { return -2 };
        let mut v: Vec<(String, std::fs::Metadata)> =
            rd.filter_map(|e| e.ok()).filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok()?))).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        let Some((name, md)) = v.get(index as usize) else { return 0 };
        *out = DirEntry::zeroed();
        out.name[..name.len()].copy_from_slice(name.as_bytes());
        out.file_type = if md.is_dir() { 2 } else { 1 };
        out.size = md.len();
        1
    }
}

// The store calls `super::home()`: at the crate root here.
static HOME: Mutex<String> = Mutex::new(String::new());
fn home() -> String {
    HOME.lock().unwrap().clone()
}
#[path = "../../../apps/gui/src/pim/notes.rs"]
mod notes;

use notes::*;
use std::sync::Mutex;

static SERIAL: Mutex<()> = Mutex::new(());

/// A fresh temporary home for one store test.
fn temp_home(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("mikro-notes-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    *HOME.lock().unwrap() = d.to_str().unwrap().to_string();
    d
}

// ── Pure helpers ─────────────────────────────────────────────────────────────

#[test]
fn split_and_join_text() {
    let n = Note::from_text("Groceries\r\nmilk\neggs\n");
    assert_eq!(n.title, "Groceries");
    assert_eq!(n.body, "milk\neggs");
    assert_eq!(n.text(), "Groceries\nmilk\neggs");
    let t = Note::from_text("Only a title");
    assert_eq!((t.title.as_str(), t.body.as_str()), ("Only a title", ""));
    assert_eq!(t.text(), "Only a title");
    assert!(Note::from_text("  \n \n").is_blank());
}

#[test]
fn display_title_and_snippet() {
    let n = Note::from_text("\n  \n# Trip plan\n\n[ ] book hotel\n- pack   bags\nlast line");
    assert_eq!(n.display_title(), "Trip plan");
    assert_eq!(n.snippet(100), "book hotel pack   bags last line");
    assert_eq!(n.snippet(8), "book ho…");
    let todo = Note::from_text("[x] done thing\nmore");
    assert_eq!(todo.display_title(), "done thing");
    assert_eq!(Note::from_text("").display_title(), "");
    let long: String = "a".repeat(200);
    assert_eq!(Note::from_text(&long).display_title().chars().count(), 80);
    let ar = Note::from_text("قائمة التسوق\nحليب");
    assert_eq!(ar.display_title(), "قائمة التسوق");
    assert_eq!(ar.snippet(50), "حليب");
}

#[test]
fn line_kinds_and_toggle() {
    assert_eq!(line_kind("[ ] a"), (LineKind::Todo(false), 4));
    assert_eq!(line_kind("[x] a"), (LineKind::Todo(true), 4));
    assert_eq!(line_kind("[X] a"), (LineKind::Todo(true), 4));
    assert_eq!(line_kind("- [ ] a"), (LineKind::Todo(false), 6));
    assert_eq!(line_kind("  - [x] a"), (LineKind::Todo(true), 8));
    assert_eq!(line_kind("- a"), (LineKind::Bullet, 2));
    assert_eq!(line_kind("* a"), (LineKind::Bullet, 2));
    assert_eq!(line_kind("• a"), (LineKind::Bullet, "• ".len()));
    assert_eq!(line_kind("[]a"), (LineKind::Plain, 0));
    assert_eq!(line_kind("-a"), (LineKind::Plain, 0));
    assert_eq!(toggle_todo_line("[ ] buy milk").as_deref(), Some("[x] buy milk"));
    assert_eq!(toggle_todo_line("- [x] buy").as_deref(), Some("- [ ] buy"));
    assert_eq!(toggle_todo_line("[ ]").as_deref(), Some("[x]"));
    assert_eq!(toggle_todo_line("plain"), None);
    assert_eq!(todo_progress("[x] a\n[ ] b\n- c\n- [x] d"), (2, 3));
    assert_eq!(word_count("[ ] buy milk\n- two words\n\nthree"), 5);
}

#[test]
fn display_form_round_trip() {
    let file = "Trip\n[ ] book\n[x] pack\n  - [ ] nested\n- milk\n* eggs\nplain - text\n[ ]";
    let disp = to_display(file);
    assert_eq!(disp, "Trip\n□ book\n✓ pack\n  □ nested\n• milk\n• eggs\nplain - text\n□ ");
    assert_eq!(from_display(&disp), "Trip\n[ ] book\n[x] pack\n  [ ] nested\n- milk\n- eggs\nplain - text\n[ ] ");
    // Stable once normalised.
    let norm = from_display(&disp);
    assert_eq!(from_display(&to_display(&norm)), norm);
    assert_eq!(from_display("□x\n✓"), "□x\n[x]");
    assert_eq!(disp_marker("  ✓ done"), Some((2, '✓')));
    assert_eq!(disp_marker("• a"), Some((0, '•')));
    assert_eq!(disp_marker("text"), None);
}

#[test]
fn search_matches_title_and_body() {
    let n = Note::from_text("Shopping List\nBuy Milk and ÉCLAIRS");
    assert!(n.matches("milk"));
    assert!(n.matches("shopping éclairs"));
    assert!(n.matches(""));
    assert!(!n.matches("bread"));
}

#[test]
fn slugs_and_ids() {
    assert_eq!(slug("Groceries / week 3: plan"), "Groceries week 3 plan");
    assert_eq!(slug("   "), "Note");
    assert_eq!(slug("..hidden"), "hidden");
    assert_eq!(slug("ملاحظة"), "ملاحظة");
    assert_eq!(slug(&"x".repeat(100)).chars().count(), 48);
    assert_eq!(base_id("Todo 3"), "Todo");
    assert_eq!(base_id("Todo 1"), "Todo 1");
    assert_eq!(base_id("Week 2024x"), "Week 2024x");
    assert_eq!(base_id("42"), "42");
    let taken = |s: &str| s == "A" || s == "A 2";
    assert_eq!(unique_id("A", taken), "A 3");
    assert_eq!(unique_id("B", taken), "B");
    assert_eq!(id_of_file("Plan.txt"), Some("Plan"));
    assert_eq!(id_of_file(".index"), None);
    assert_eq!(id_of_file("photo.png"), None);
}

#[test]
fn index_round_trip() {
    let e = vec![
        IndexEntry { id: "Plan".into(), pinned: true, color: 3, modified: 1_700_000_000 },
        IndexEntry { id: "With\ttab? no — spaces ok".into(), pinned: false, color: 0, modified: 5 },
    ];
    let s = format_index(&e);
    assert!(s.starts_with("mikro-notes-index 1\n"));
    assert_eq!(parse_index(&s), e);
    // Malformed, duplicate and out-of-range lines.
    let p = parse_index("junk\n1\t99\t7\tX\n0\t1\t2\tX\n\n0\t1\t2\n");
    assert_eq!(p, vec![IndexEntry { id: "X".into(), pinned: true, color: NOTE_COLORS.len() as u8 - 1, modified: 7 }]);
}

#[test]
fn sorting() {
    let mk = |id: &str, t: &str, m: i64, p: bool| Note { id: id.into(), title: t.into(), modified: m, pinned: p, ..Note::default() };
    let mut v = vec![mk("a", "beta", 10, false), mk("b", "Alpha", 5, false), mk("c", "gamma", 1, true), mk("d", "delta", 20, false)];
    sort_notes(&mut v, false);
    assert_eq!(v.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["c", "d", "a", "b"]);
    sort_notes(&mut v, true);
    assert_eq!(v.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(), ["c", "b", "a", "d"]);
}

#[test]
fn palettes_line_up() {
    assert_eq!(NOTE_COLORS.len(), NOTE_COLORS_DARK.len());
    assert_eq!(NOTE_COLORS.len(), NOTE_INKS.len());
    assert_eq!(NOTE_COLORS.len(), COLOR_KEYS.len());
    assert_eq!(paper(200, false), NOTE_COLORS[NOTE_COLORS.len() - 1]);
}

// ── Store ────────────────────────────────────────────────────────────────────

#[test]
fn store_lifecycle() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = temp_home("life");
    let mut gen = 0u64;
    assert!(list().is_empty()); // creates ~/Notes
    assert!(home.join("Notes").is_dir());
    assert!(changed_since(&mut gen));
    assert!(!changed_since(&mut gen));

    let mut a = Note::from_text("Groceries\nmilk");
    assert!(save(&mut a));
    assert_eq!(a.id, "Groceries");
    assert!(a.modified > 0);
    assert_eq!(std::fs::read_to_string(home.join("Notes/Groceries.txt")).unwrap(), "Groceries\nmilk\n");
    assert!(changed_since(&mut gen));
    assert!(!changed_since(&mut gen));

    // Same title → de-duplicated name.
    let mut b = Note::from_text("Groceries\neggs");
    assert!(save(&mut b));
    assert_eq!(b.id, "Groceries 2");

    // Title change renames a file that followed its title.
    b.set_text("Hardware store\nnails");
    assert!(save(&mut b));
    assert_eq!(b.id, "Hardware store");
    assert!(!home.join("Notes/Groceries 2.txt").exists());

    // Pin / colour are metadata only and survive a reload.
    assert!(set_pinned("Groceries", true));
    assert!(changed_since(&mut gen));
    assert!(set_color("Hardware store", 4));
    assert!(changed_since(&mut gen));
    let l = list();
    assert_eq!(l.len(), 2);
    assert_eq!(l[0].id, "Groceries");
    assert!(l[0].pinned);
    assert_eq!(l[1].color, 4);
    // Colour survives a content save that renames.
    let mut h = load("Hardware store").unwrap();
    assert_eq!(h.color, 4);
    h.set_text("Tools\nhammer");
    assert!(save(&mut h));
    assert_eq!(load("Tools").unwrap().color, 4);

    // Newest first among unpinned.
    let mut c = Note::from_text("Zebra");
    assert!(save(&mut c));
    let ids: Vec<String> = list().into_iter().map(|n| n.id).collect();
    assert_eq!(ids, ["Groceries", "Zebra", "Tools"]);
    let by_title: Vec<String> = list_sorted(true).into_iter().map(|n| n.id).collect();
    assert_eq!(by_title, ["Groceries", "Tools", "Zebra"]);

    // Delete.
    assert!(delete("Zebra"));
    assert!(load("Zebra").is_none());
    assert_eq!(list().len(), 2);
    let idx = std::fs::read_to_string(home.join("Notes/.index")).unwrap();
    assert!(!idx.contains("Zebra"));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn store_tolerates_foreign_files() {
    let _g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let home = temp_home("foreign");
    let notes = home.join("Notes");
    std::fs::create_dir_all(notes.join("sub")).unwrap();
    std::fs::write(notes.join("todo.txt"), "Weekend\r\n[ ] laundry\r\n").unwrap();
    std::fs::write(notes.join("empty.txt"), "").unwrap();
    std::fs::write(notes.join("picture.png"), [0u8, 1, 2]).unwrap();
    std::fs::write(notes.join(".index"), "garbage\n").unwrap();
    let mut gen = 0;
    changed_since(&mut gen);
    let l = list();
    let mut ids: Vec<&str> = l.iter().map(|n| n.id.as_str()).collect();
    ids.sort();
    assert_eq!(ids, ["empty", "todo"]);
    let t = load("todo").unwrap();
    assert_eq!(t.title, "Weekend");
    assert_eq!(t.body, "[ ] laundry");
    // A file not named after its title keeps its name on save.
    let mut t2 = t.clone();
    t2.set_text("Weekend chores\n[x] laundry");
    assert!(save(&mut t2));
    assert_eq!(t2.id, "todo");
    // An external edit is noticed.
    assert!(changed_since(&mut gen));
    std::fs::write(notes.join("new from files.txt"), "hello").unwrap();
    assert!(changed_since(&mut gen));
    assert_eq!(create("Imported\nbody").unwrap().id, "Imported");
    let _ = std::fs::remove_dir_all(&home);
}
