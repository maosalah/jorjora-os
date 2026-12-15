//! Notes store: one UTF-8 text file per note under `~/Notes` (the first line
//! is the title), so notes are also ordinary files that Notepad, Files or a
//! shell can open, edit, copy or drop in. Owned by the Notes app; the desktop
//! notes widget reads and writes through the same API.
//!
//! On disk (`dir()` = `~/Notes`):
//!
//! * `<id>.txt` — the note text: title line, then the body. LF line endings,
//!   one trailing newline. The id is the file stem; new notes are named after
//!   their title (`Shopping.txt`, `Shopping 2.txt`, …) and a note whose file
//!   name follows its title is renamed when the title changes (`save` updates
//!   `Note::id`). Files named otherwise keep their name.
//! * `.index` — metadata the text can't carry, one line per note:
//!   `pinned \t color \t modified \t id` under a `mikro-notes-index 1`
//!   header. Notes without a line are unpinned, colour 0. Lines of files
//!   that vanished are dropped on the next write.
//! * `.gen` — a counter bumped on every change made through this API; it and
//!   the directory listing (names + sizes) feed [`fingerprint`], which
//!   [`changed_since`] compares — cheap enough to poll every second or two.
//!
//! Checklists and bullets are plain text conventions: a line starting with
//! `[ ] ` / `[x] ` (also Markdown `- [ ] `) is a to-do item, `- ` / `* ` /
//! `• ` a bullet ([`line_kind`]).
//!
//! The pure helpers (parsing, index format, ids, sorting, search) have host
//! unit tests in `tests/gui-host/tests/notes_store.rs`, which also runs the
//! whole store against a temporary directory.

use alloc::string::String;
use alloc::vec::Vec;

use crate::sys;

/// Sticky-note paper colours (light appearance), indexed by `Note::color`.
/// 0 is the default (classic yellow) — the Notes app shows no colour label
/// for it; the desktop widget paints sticky notes with these.
pub const NOTE_COLORS: [u32; 7] = [
    0xFFF1A6, // yellow (default)
    0xFFD9AE, // orange
    0xFFCADB, // pink
    0xE4D7FF, // purple
    0xCBE4FF, // blue
    0xCFF0C6, // green
    0xE6E7EC, // grey
];

/// The same papers for the dark appearance (deep tints, light text on top).
pub const NOTE_COLORS_DARK: [u32; 7] = [0x4F4518, 0x55391C, 0x542A3B, 0x3B305A, 0x1F3A57, 0x25432A, 0x34373F];

/// Saturated "ink" of each colour: label dots, swatches, accents.
pub const NOTE_INKS: [u32; 7] = [0xE9B10A, 0xF08A24, 0xE5508A, 0x8E6CEF, 0x3D8FE8, 0x3AAA55, 0x8A8F9C];

/// i18n keys naming each colour (defined in `strings_notes.rs`).
pub const COLOR_KEYS: [&str; 7] = [
    "notes.color_yellow",
    "notes.color_orange",
    "notes.color_pink",
    "notes.color_purple",
    "notes.color_blue",
    "notes.color_green",
    "notes.color_grey",
];

/// Paper colour for `color` in the current appearance (out-of-range → 0).
pub fn paper(color: u8, dark: bool) -> u32 {
    let i = (color as usize).min(NOTE_COLORS.len() - 1);
    if dark { NOTE_COLORS_DARK[i] } else { NOTE_COLORS[i] }
}

/// Notes bigger than this are not listed (not a note, probably a log).
pub const MAX_NOTE_BYTES: u64 = 1024 * 1024;
/// At most this many notes are listed.
pub const MAX_NOTES: usize = 1000;

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Note {
    /// File stem inside `dir()` ("" for a note not saved yet).
    pub id: String,
    pub title: String,
    pub body: String,
    /// Last modification, UTC Unix seconds.
    pub modified: i64,
    pub pinned: bool,
    /// Index into the sticky-note palette (0 = default).
    pub color: u8,
}

impl Note {
    /// A note (not saved) holding `text` — first line title, rest body.
    pub fn from_text(text: &str) -> Note {
        let mut n = Note::default();
        n.set_text(text);
        n
    }

    /// The whole note as one text: the title line, then the body.
    pub fn text(&self) -> String {
        if self.body.is_empty() {
            self.title.clone()
        } else {
            let mut s = String::with_capacity(self.title.len() + 1 + self.body.len());
            s.push_str(&self.title);
            s.push('\n');
            s.push_str(&self.body);
            s
        }
    }

    /// Replace the content from one text (`\r` dropped).
    pub fn set_text(&mut self, text: &str) {
        let (t, b) = split_text(text);
        self.title = t;
        self.body = b;
    }

    /// True when the note holds nothing but whitespace.
    pub fn is_blank(&self) -> bool {
        self.title.trim().is_empty() && self.body.trim().is_empty()
    }

    /// The title to show: the first non-blank line, without to-do / bullet /
    /// heading markers, at most 80 chars. "" for a blank note (show "New Note").
    pub fn display_title(&self) -> String {
        match first_content_line(&self.title, &self.body) {
            Some((line, _)) => clip_chars(clean_line(line), 80),
            None => String::new(),
        }
    }

    /// A one-line preview of the text after the display title: the following
    /// non-blank lines (markers stripped) joined with spaces, at most
    /// `max_chars` chars.
    pub fn snippet(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let Some((_, skip)) = first_content_line(&self.title, &self.body) else { return out };
        let text = self.text();
        for line in text.lines().skip(skip + 1) {
            let l = clean_line(line);
            if l.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(l);
            if out.chars().count() >= max_chars {
                break;
            }
        }
        clip_chars(&out, max_chars)
    }

    /// Case-insensitive search across title and body (every
    /// whitespace-separated word of `query` must appear).
    pub fn matches(&self, query: &str) -> bool {
        let hay = fold(&self.text());
        query.split_whitespace().all(|w| hay.contains(&fold(w)))
    }

    /// (done, total) to-do items.
    pub fn todo_progress(&self) -> (usize, usize) {
        todo_progress(&self.text())
    }
}

// ── Text conventions ──────────────────────────────────────────────────────────

/// What a line is, by its leading marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Plain,
    Bullet,
    /// A to-do item; `true` when checked.
    Todo(bool),
}

/// The kind of `line` and the byte length of its marker (incl. the space):
/// `[ ] `, `[x] ` / `[X] `, `- [ ] ` / `- [x] ` / `* [ ] ` (to-do); `- `,
/// `* `, `• ` (bullet). Leading spaces/tabs are allowed (nested items) and
/// counted in the marker length.
pub fn line_kind(line: &str) -> (LineKind, usize) {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let s = &line[indent..];
    let todo = |s: &str| -> Option<(bool, usize)> {
        if s.starts_with("[ ] ") || s == "[ ]" {
            Some((false, 4.min(s.len())))
        } else if s.starts_with("[x] ") || s.starts_with("[X] ") || s == "[x]" || s == "[X]" {
            Some((true, 4.min(s.len())))
        } else {
            None
        }
    };
    if let Some((done, n)) = todo(s) {
        return (LineKind::Todo(done), indent + n);
    }
    for b in ["- ", "* "] {
        if let Some(rest) = s.strip_prefix(b) {
            if let Some((done, n)) = todo(rest) {
                return (LineKind::Todo(done), indent + 2 + n);
            }
            return (LineKind::Bullet, indent + 2);
        }
    }
    if s.starts_with("• ") {
        return (LineKind::Bullet, indent + "• ".len());
    }
    (LineKind::Plain, 0)
}

/// `line` with its to-do item toggled (None when it isn't one).
pub fn toggle_todo_line(line: &str) -> Option<String> {
    let (k, n) = line_kind(line);
    let LineKind::Todo(done) = k else { return None };
    // The box is the last 3–4 bytes of the marker: "[ ]" / "[x]".
    let marker = &line[..n];
    let at = marker.rfind('[')?;
    let mut s = String::with_capacity(line.len());
    s.push_str(&line[..at]);
    s.push_str(if done { "[ ]" } else { "[x]" });
    s.push_str(&line[(at + 3).min(line.len())..]);
    Some(s)
}

/// (done, total) to-do items in `text`.
pub fn todo_progress(text: &str) -> (usize, usize) {
    let mut done = 0;
    let mut total = 0;
    for l in text.lines() {
        if let (LineKind::Todo(d), _) = line_kind(l) {
            total += 1;
            done += d as usize;
        }
    }
    (done, total)
}

/// Words in `text` (whitespace-separated runs; markers don't count).
pub fn word_count(text: &str) -> usize {
    text.lines()
        .map(|l| {
            let (_, n) = line_kind(l);
            l[n..].split_whitespace().filter(|w| *w != "[" && *w != "]" && *w != "•").count()
        })
        .sum()
}

// ── Editor display form ──────────────────────────────────────────────────────

/// Glyphs an editor shows for the markers (files keep `[ ] ` / `[x] ` / `- `).
pub const GLYPH_TODO: char = '□';
pub const GLYPH_DONE: char = '✓';
pub const GLYPH_BULLET: char = '•';

fn indent_of(l: &str) -> usize {
    l.len() - l.trim_start_matches([' ', '\t']).len()
}

/// File text → display text: to-do / bullet markers become □ ✓ • (indent kept).
pub fn to_display(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for (i, l) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let (k, n) = line_kind(l);
        let g = match k {
            LineKind::Todo(false) => GLYPH_TODO,
            LineKind::Todo(true) => GLYPH_DONE,
            LineKind::Bullet => GLYPH_BULLET,
            LineKind::Plain => {
                out.push_str(l);
                continue;
            }
        };
        out.push_str(&l[..indent_of(l)]);
        out.push(g);
        out.push(' ');
        out.push_str(&l[n..]);
    }
    out
}

/// Display text → file text (the inverse of [`to_display`]).
pub fn from_display(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for (i, l) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let ind = indent_of(l);
        let mut chars = l[ind..].chars();
        let m = match chars.next() {
            Some(GLYPH_TODO) => "[ ]",
            Some(GLYPH_DONE) => "[x]",
            Some(GLYPH_BULLET) => "-",
            _ => "",
        };
        let rest = chars.as_str();
        if !m.is_empty() && (rest.is_empty() || rest.starts_with(' ')) {
            out.push_str(&l[..ind]);
            out.push_str(m);
            out.push_str(rest);
        } else {
            out.push_str(l);
        }
    }
    out
}

/// The display glyph a line starts with: (char column, glyph).
pub fn disp_marker(line: &str) -> Option<(usize, char)> {
    let ind = line[..indent_of(line)].chars().count();
    let g = line.chars().nth(ind)?;
    matches!(g, GLYPH_TODO | GLYPH_DONE | GLYPH_BULLET).then_some((ind, g))
}

/// Split a note text into (title line, body) — `\r` dropped, one trailing
/// newline ignored.
pub fn split_text(text: &str) -> (String, String) {
    let t: String = text.chars().filter(|&c| c != '\r').collect();
    let t = t.strip_suffix('\n').unwrap_or(&t);
    match t.split_once('\n') {
        Some((a, b)) => (String::from(a), String::from(b)),
        None => (String::from(t), String::new()),
    }
}

/// The first non-blank line of title + body and its line index.
fn first_content_line<'a>(title: &'a str, body: &'a str) -> Option<(&'a str, usize)> {
    if !clean_line(title).is_empty() {
        return Some((title, 0));
    }
    body.lines().enumerate().find(|(_, l)| !clean_line(l).is_empty()).map(|(i, l)| (l, i + 1))
}

/// A line without its to-do / bullet marker or Markdown heading hashes, trimmed.
fn clean_line(line: &str) -> &str {
    let (_, n) = line_kind(line);
    let s = line[n..].trim();
    let h = s.trim_start_matches('#');
    if h.len() != s.len() && (h.is_empty() || h.starts_with(' ')) {
        h.trim()
    } else {
        s
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return String::from(s);
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    while out.ends_with(' ') {
        out.pop();
    }
    out.push('…');
    out
}

/// Lower-case for matching.
pub fn fold(s: &str) -> String {
    s.chars().flat_map(|c| c.to_lowercase()).collect()
}

// ── Ids / file names ─────────────────────────────────────────────────────────

/// A file-name-safe stem for a note titled `title`: path separators and
/// control chars become spaces, runs of spaces collapse, no leading dot, at
/// most 48 chars; "Note" when nothing is left.
pub fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut space = false;
    for c in title.chars() {
        let c = if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') { ' ' } else { c };
        if c.is_whitespace() {
            space = !out.is_empty();
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        out.push(c);
        if out.chars().count() >= 48 {
            break;
        }
    }
    let out = String::from(out.trim_start_matches('.').trim());
    if out.is_empty() {
        String::from("Note")
    } else {
        out
    }
}

/// `id` without a ` <n>` de-duplication suffix (n ≥ 2): "Todo 3" → "Todo".
pub fn base_id(id: &str) -> &str {
    if let Some((head, n)) = id.rsplit_once(' ') {
        if !head.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().map_or(false, |v| v >= 2) {
            return head;
        }
    }
    id
}

/// First of `base`, `base 2`, `base 3`, … for which `taken` is false.
pub fn unique_id(base: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(base) {
        return String::from(base);
    }
    let mut n = 2u32;
    loop {
        let c = alloc::format!("{} {}", base, n);
        if !taken(&c) || n > 9999 {
            return c;
        }
        n += 1;
    }
}

// ── Index ────────────────────────────────────────────────────────────────────

const INDEX_HEADER: &str = "mikro-notes-index 1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub id: String,
    pub pinned: bool,
    pub color: u8,
    pub modified: i64,
}

/// Parse `.index` text (unknown / malformed lines are skipped).
pub fn parse_index(s: &str) -> Vec<IndexEntry> {
    let mut v: Vec<IndexEntry> = Vec::new();
    for line in s.lines() {
        if line == INDEX_HEADER || line.is_empty() {
            continue;
        }
        let mut f = line.splitn(4, '\t');
        let (Some(p), Some(c), Some(m), Some(id)) = (f.next(), f.next(), f.next(), f.next()) else { continue };
        if id.is_empty() || v.iter().any(|e| e.id == id) {
            continue;
        }
        v.push(IndexEntry {
            id: String::from(id),
            pinned: p == "1",
            color: c.parse::<u8>().unwrap_or(0).min(NOTE_COLORS.len() as u8 - 1),
            modified: m.parse().unwrap_or(0),
        });
    }
    v
}

/// Serialize index entries (entries with default metadata are kept: they
/// carry the modification time).
pub fn format_index(entries: &[IndexEntry]) -> String {
    let mut s = String::from(INDEX_HEADER);
    s.push('\n');
    for e in entries {
        if e.id.contains('\n') || e.id.is_empty() {
            continue;
        }
        s.push_str(&alloc::format!("{}\t{}\t{}\t{}\n", e.pinned as u8, e.color, e.modified, e.id));
    }
    s
}

// ── Sorting ──────────────────────────────────────────────────────────────────

/// Pinned first; then newest first (or by title, A→Z, when `by_title`).
pub fn sort_notes(notes: &mut [Note], by_title: bool) {
    notes.sort_by(|a, b| {
        b.pinned.cmp(&a.pinned).then_with(|| {
            if by_title {
                fold(&a.display_title()).cmp(&fold(&b.display_title())).then_with(|| b.modified.cmp(&a.modified))
            } else {
                b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id))
            }
        })
    });
}

// ── Storage ──────────────────────────────────────────────────────────────────

/// `~/Notes`.
pub fn dir() -> String {
    let mut h = super::home();
    while h.ends_with('/') {
        h.pop();
    }
    alloc::format!("{}/Notes", h)
}

/// Full path of note `id`'s file.
pub fn path_of(id: &str) -> String {
    Store::at(dir()).note(id)
}

fn cpath(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

fn exists(path: &str) -> bool {
    let mut st = sys::Stat::zeroed();
    sys::stat(&cpath(path), &mut st) >= 0
}

/// Is `name` (a directory entry) a note file? Returns its id.
pub fn id_of_file(name: &str) -> Option<&str> {
    if name.starts_with('.') {
        return None;
    }
    let stem = name.strip_suffix(".txt").or_else(|| name.strip_suffix(".TXT"))?;
    (!stem.is_empty()).then_some(stem)
}

/// The notes folder, resolved once per public call (resolving the home
/// folder costs a few syscalls).
struct Store {
    d: String,
}

impl Store {
    fn at(d: String) -> Store {
        Store { d }
    }
    fn open() -> Store {
        Store::at(dir())
    }
    fn file(&self, name: &str) -> String {
        alloc::format!("{}/{}", self.d, name)
    }
    fn note(&self, id: &str) -> String {
        alloc::format!("{}/{}.txt", self.d, id)
    }
    fn has(&self, id: &str) -> bool {
        exists(&self.note(id))
    }
    /// Create the folder if needed. True when it exists afterwards.
    fn ensure(&self) -> bool {
        let c = cpath(&self.d);
        let mut st = sys::Stat::zeroed();
        if sys::stat(&c, &mut st) >= 0 {
            return st.is_dir();
        }
        sys::mkdir(&c, 0o755) >= 0 || exists(&self.d)
    }
    fn read_index(&self) -> Vec<IndexEntry> {
        match sys::read_file_all(&cpath(&self.file(".index"))) {
            Some(b) => parse_index(&String::from_utf8_lossy(&b)),
            None => Vec::new(),
        }
    }
    fn write_index(&self, entries: &[IndexEntry]) -> bool {
        sys::write_file(&cpath(&self.file(".index")), format_index(entries).as_bytes())
    }
    fn bump_gen(&self) {
        let p = cpath(&self.file(".gen"));
        let n: u64 = sys::read_file(&p).and_then(|b| core::str::from_utf8(&b).ok().and_then(|s| s.trim().parse().ok())).unwrap_or(0);
        sys::write_file(&p, alloc::format!("{}\n", n.wrapping_add(1)).as_bytes());
    }
    /// Read note `id` with `meta` (pinned, colour, index time).
    fn read(&self, id: &str, meta: Option<&IndexEntry>) -> Option<Note> {
        let cp = cpath(&self.note(id));
        let mut st = sys::Stat::zeroed();
        if sys::stat(&cp, &mut st) < 0 || st.is_dir() || st.size > MAX_NOTE_BYTES {
            return None;
        }
        // `read_file_all` returns None for an empty file too.
        let text = match sys::read_file_all(&cp) {
            Some(b) => String::from_utf8_lossy(&b).into_owned(),
            None => String::new(),
        };
        let mut n = Note::from_text(&text);
        n.id = String::from(id);
        n.modified = (st.mtime as i64).max(meta.map_or(0, |m| m.modified));
        if let Some(m) = meta {
            n.pinned = m.pinned;
            n.color = m.color;
        }
        Some(n)
    }
    /// Ids of the note files (unsorted, at most `MAX_NOTES`).
    fn ids(&self) -> Vec<String> {
        let mut v = Vec::new();
        let d = cpath(&self.d);
        let mut idx = 0u64;
        while v.len() < MAX_NOTES {
            let mut de = sys::DirEntry::zeroed();
            if sys::readdir(&d, idx, &mut de) <= 0 {
                break;
            }
            idx += 1;
            if de.is_dir() || de.size > MAX_NOTE_BYTES {
                continue;
            }
            if let Some(id) = id_of_file(de.name_str()) {
                v.push(String::from(id));
            }
        }
        v
    }
    /// Drop index lines of files that no longer exist.
    fn prune(&self, index: &mut Vec<IndexEntry>) {
        if index.len() > 8 {
            let ids = self.ids();
            index.retain(|e| ids.iter().any(|i| *i == e.id));
        } else {
            index.retain(|e| self.has(&e.id));
        }
    }
    /// Change only the metadata (no file rewrite, `modified` kept).
    fn set_meta(&self, id: &str, f: impl FnOnce(&mut IndexEntry)) -> bool {
        if id.is_empty() || !self.has(id) {
            return false;
        }
        let mut index = self.read_index();
        if !index.iter().any(|e| e.id == id) {
            let modified = self.read(id, None).map_or(0, |n| n.modified);
            index.push(IndexEntry { id: String::from(id), pinned: false, color: 0, modified });
        }
        if let Some(e) = index.iter_mut().find(|e| e.id == id) {
            f(e);
        }
        let ok = self.write_index(&index);
        self.bump_gen();
        ok
    }
}

/// Create `~/Notes` if needed. True when it exists afterwards.
pub fn ensure_dir() -> bool {
    Store::open().ensure()
}

/// All notes, pinned first, then most recently modified.
pub fn list() -> Vec<Note> {
    list_sorted(false)
}

/// All notes, pinned first, then newest first (or A→Z by title).
pub fn list_sorted(by_title: bool) -> Vec<Note> {
    let s = Store::open();
    if !s.ensure() {
        return Vec::new();
    }
    let index = s.read_index();
    let mut notes: Vec<Note> = s.ids().iter().filter_map(|id| s.read(id, index.iter().find(|e| e.id == *id))).collect();
    sort_notes(&mut notes, by_title);
    notes
}

pub fn load(id: &str) -> Option<Note> {
    if id.is_empty() {
        return None;
    }
    let s = Store::open();
    let index = s.read_index();
    s.read(id, index.iter().find(|e| e.id == id))
}

/// Create (empty `id`) or update a note; sets `id` and `modified`.
///
/// A new note's file is named after its title; an existing note whose file
/// name followed its old title is renamed to follow the new one (so `id`
/// can change). Pinned / colour are stored too. Last writer wins: a note
/// changed elsewhere since it was loaded is overwritten.
pub fn save(note: &mut Note) -> bool {
    let s = Store::open();
    if !s.ensure() {
        return false;
    }
    let now = sys::gettime();
    let want = slug(&note.display_title());
    let mut index = s.read_index();
    let taken = |id: &str| s.has(id);
    if note.id.is_empty() || !taken(&note.id) {
        // New (or its file was removed meanwhile): a fresh name.
        let base = if note.id.is_empty() { want.clone() } else { String::from(base_id(&note.id)) };
        note.id = unique_id(&base, taken);
    } else if base_id(&note.id) != want {
        // Rename only a file whose name followed its (old) title.
        let old_title = s.read(&note.id, None).map(|n| slug(&n.display_title()));
        if old_title.as_deref() == Some(base_id(&note.id)) {
            let new_id = unique_id(&want, taken);
            if sys::rename(&cpath(&s.note(&note.id)), &cpath(&s.note(&new_id))) >= 0 {
                index.retain(|e| e.id != new_id);
                for e in index.iter_mut().filter(|e| e.id == note.id) {
                    e.id = new_id.clone();
                }
                note.id = new_id;
            }
        }
    }
    let mut text = note.text();
    text.push('\n');
    if !sys::write_file(&cpath(&s.note(&note.id)), text.as_bytes()) {
        return false;
    }
    note.modified = now;
    match index.iter_mut().find(|e| e.id == note.id) {
        Some(e) => {
            e.pinned = note.pinned;
            e.color = note.color;
            e.modified = note.modified;
        }
        None => index.push(IndexEntry { id: note.id.clone(), pinned: note.pinned, color: note.color, modified: note.modified }),
    }
    s.prune(&mut index);
    s.write_index(&index);
    s.bump_gen();
    true
}

/// Pin / unpin note `id` (metadata only).
pub fn set_pinned(id: &str, pinned: bool) -> bool {
    Store::open().set_meta(id, |e| e.pinned = pinned)
}

/// Set note `id`'s colour label (metadata only).
pub fn set_color(id: &str, color: u8) -> bool {
    let c = color.min(NOTE_COLORS.len() as u8 - 1);
    Store::open().set_meta(id, |e| e.color = c)
}

/// Create a note holding `text` (e.g. an imported file). Returns it saved.
pub fn create(text: &str) -> Option<Note> {
    let mut n = Note::from_text(text);
    save(&mut n).then_some(n)
}

pub fn delete(id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    let s = Store::open();
    let ok = sys::unlink(&cpath(&s.note(id))) >= 0;
    let mut index = s.read_index();
    let before = index.len();
    index.retain(|e| e.id != id);
    if index.len() != before {
        s.write_index(&index);
    }
    s.bump_gen();
    ok
}

/// A hash of the store's visible state: the `.gen` counter plus every
/// directory entry's name and size. One small read + one readdir per entry.
pub fn fingerprint() -> u64 {
    let s = Store::open();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xFF;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    if let Some(g) = sys::read_file(&cpath(&s.file(".gen"))) {
        mix(&g);
    }
    let d = cpath(&s.d);
    let mut idx = 0u64;
    while idx < MAX_NOTES as u64 + 8 {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&d, idx, &mut de) <= 0 {
            break;
        }
        idx += 1;
        mix(de.name_bytes());
        mix(&de.size.to_le_bytes());
    }
    h | 1
}

/// Cheap change check for pollers (e.g. the desktop widget): true when the
/// store changed since the generation stored in `*gen` (updates it). Start
/// with `*gen = 0` (the first call reports a change).
pub fn changed_since(gen: &mut u64) -> bool {
    let f = fingerprint();
    if f != *gen {
        *gen = f;
        true
    } else {
        false
    }
}
