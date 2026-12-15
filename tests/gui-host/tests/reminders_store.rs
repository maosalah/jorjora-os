//! Reminders store model: parsing, serialization and edits
//! (`apps/gui/src/pim/reminders_codec.rs`, pure — included directly).

extern crate alloc;

#[path = "../../../apps/gui/src/pim/reminders_codec.rs"]
#[allow(dead_code)]
mod codec;

use codec::{Reminder, Store};

fn rem(title: &str, due: i64) -> Reminder {
    Reminder { title: title.into(), due, ..Default::default() }
}

#[test]
fn escape_roundtrip() {
    for s in ["plain", "tab\there", "line\nbreak\r\n", "back\\slash\\t", "عربي\tété", "", "\\"] {
        let mut e = String::new();
        codec::escape(s, &mut e);
        assert!(!e.contains('\t') && !e.contains('\n') && !e.contains('\r'), "{e:?}");
        assert_eq!(codec::unescape(&e), s);
    }
}

#[test]
fn roundtrip_store() {
    let mut st = Store::default();
    st.add_list("Work");
    st.add_list("Courses");
    let mut a = Reminder { title: "Call\tBob".into(), notes: "line1\nline2".into(), due: 2_000_000_000, priority: 3, list: "Work".into(), ..Default::default() };
    st.upsert(&mut a, 1_900_000_000);
    let mut b = rem("Milk", 0);
    b.done = true;
    st.upsert(&mut b, 1_900_000_000);
    assert_eq!((a.id, b.id), (1, 2));
    let text = st.serialize();
    assert!(text.starts_with(codec::MAGIC));
    let back = Store::parse(&text);
    assert_eq!(back, st);
}

#[test]
fn tolerant_parse() {
    let text = "garbage line\r\nnext x\nlist Home\nr 5\t100\nr 5\t200\t1\nr abc\t0\t0\t9\t0\t\tNo id\nr 7\tz\t1\t2\t1\tWork\tT\\tx\nlist \n";
    let st = Store::parse(text);
    // Duplicate id 5 keeps the first record; the id-less one gets a fresh id.
    assert_eq!(st.items.len(), 3);
    let five = st.items.iter().find(|r| r.id == 5).unwrap();
    assert_eq!((five.due, five.done, five.title.as_str()), (100, false, ""));
    let seven = st.items.iter().find(|r| r.id == 7).unwrap();
    assert_eq!((seven.due, seven.done, seven.priority, seven.notified, seven.title.as_str()), (0, true, 2, true, "T\tx"));
    let orphan = st.items.iter().find(|r| r.title == "No id").unwrap();
    assert_eq!(orphan.id, 8);
    assert_eq!(orphan.priority, 3); // clamped
    assert_eq!(st.next_id, 9);
    // "Work" only appears on a reminder: it becomes a list too.
    assert_eq!(st.lists, vec!["Home".to_string(), "Work".to_string()]);
    assert_eq!(Store::parse(""), Store { next_id: 1, ..Default::default() });
}

#[test]
fn upsert_arms_alerts() {
    let now = 1_800_000_000;
    let mut st = Store::default();
    let mut past = rem("past", now - 3600);
    st.upsert(&mut past, now);
    assert!(past.notified, "a due time well in the past never alerts");
    let mut soon = rem("soon", now + 600);
    st.upsert(&mut soon, now);
    assert!(!soon.notified);
    // Alert shown, then the reminder is moved to the future: re-armed.
    st.items.iter_mut().find(|r| r.id == soon.id).unwrap().notified = true;
    let mut moved = st.items.iter().find(|r| r.id == soon.id).unwrap().clone();
    moved.due = now + 7200;
    st.upsert(&mut moved, now);
    assert!(!st.items.iter().find(|r| r.id == soon.id).unwrap().notified);
    // A title edit keeps the flag.
    let mut edit = st.items.iter().find(|r| r.id == past.id).unwrap().clone();
    edit.title = "renamed".into();
    st.upsert(&mut edit, now);
    assert!(st.items.iter().find(|r| r.id == past.id).unwrap().notified);
}

#[test]
fn lists_rename_delete() {
    let mut st = Store::default();
    assert!(st.add_list("  Work  "));
    assert!(!st.add_list("Work"));
    assert!(!st.add_list("   "));
    let mut r = rem("x", 0);
    r.list = "Work".into();
    st.upsert(&mut r, 0);
    let mut d = rem("y", 0);
    st.upsert(&mut d, 0);
    assert!(st.add_list("Home"));
    assert!(!st.rename_list("Work", "Home"));
    assert!(st.rename_list("Work", "Job"));
    assert_eq!(st.items.iter().find(|i| i.id == r.id).unwrap().list, "Job");
    assert!(st.delete_list("Job"));
    assert!(st.items.iter().all(|i| i.id != r.id));
    assert_eq!(st.items.len(), 1);
    assert_eq!(st.lists, vec!["Home".to_string()]);
}

#[test]
fn sort_order() {
    let mut v = vec![
        Reminder { id: 1, due: 0, ..Default::default() },
        Reminder { id: 2, due: 500, ..Default::default() },
        Reminder { id: 3, due: 100, done: true, ..Default::default() },
        Reminder { id: 4, due: 500, priority: 3, ..Default::default() },
        Reminder { id: 5, due: 50, done: true, ..Default::default() },
        Reminder { id: 6, due: 200, ..Default::default() },
    ];
    codec::sort(&mut v);
    let ids: Vec<u32> = v.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![6, 4, 2, 1, 5, 3]);
}

#[test]
fn local_day_offsets() {
    // 2026-10-15 23:30 UTC is the 16th at UTC+1.
    let t = 1_792_107_000;
    assert_eq!(codec::local_day(t, 60), codec::local_day(t, 0) + 1);
    assert_eq!(codec::local_day(-1, 0), -1);
}
