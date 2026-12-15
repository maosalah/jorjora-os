//! The desktop widgets' data side. The compositor draws the widgets but may
//! not read the user's files, so this agent (running as the user) reads the
//! PIM stores for it (`mikro_gui::pim`: notes, events, reminders), sends a
//! compact text feed (`DCONF_FEED_*`), applies the widgets' edits through the
//! same stores (so the Notes / Reminders apps see them), migrates the old
//! sticky note into a real note once, and decodes the photo-frame picture at
//! widget size into a shared-memory buffer (`DCONF_PHOTO`).
//!
//! Feed text: one record per line, fields separated by U+001F:
//!   `N id color pinned index count truncated` — the featured note, followed
//!   by `T title` and `B line` per body line; `I id title pinned color` per
//!   note (cycling / list order);
//!   `E start end all_day color title` (events, yesterday … +8 days);
//!   `R id due done priority title` (open reminders, soonest first; then
//!   recently completed ones when the widget shows them);
//!   `O count` (open reminders).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::i18n::tr;
use mikro_gui::pim;
use mikro_gui::sys;
use mikro_gui::wsproto as ws;

/// PIM store poll interval (ms).
const POLL_MS: i64 = 2000;
/// Note text carried in the feed / accepted from a widget edit (bytes).
const NOTE_FEED_MAX: usize = 1500;
const NOTE_EDIT_MAX: usize = 4096;
/// Photo-frame limits: file size and decoded pixel count (heap budget).
const PHOTO_MAX_FILE: u32 = 6 * 1024 * 1024;
const PHOTO_MAX_PX: u64 = 2_400_000;
const PHOTO_MAX_W: i16 = 1600;
const PHOTO_MAX_H: i16 = 1200;
const SYSTEM_PICTURES: &str = "/etc/system/assets/pictures";

#[derive(Default)]
pub struct Feed {
    home: String,
    /// Feeds the compositor asked for (DOP_FEED_CONF).
    notes: bool,
    cal: bool,
    rem: bool,
    /// The Reminders widget lists completed reminders too.
    rem_done: bool,
    /// The note to feature ("" = the default: most recent pinned / modified).
    note_sel: String,
    gen_notes: u64,
    gen_events: u64,
    gen_rem: u64,
    last_poll: i64,
    last_day: i64,
    /// Hash of the last feed sent.
    sig: u64,
    /// A note edit being received in chunks: (note id, bytes).
    edit: Option<(String, Vec<u8>)>,
    // Photo frame.
    photo_w: u32,
    photo_h: u32,
    photo_every_min: u32,
    photo_idx: usize,
    photo_last: i64,
    photo_seq: u32,
    /// Our shared picture buffer: (segment id, mapped address, bytes).
    shm: Option<(u64, u64, usize)>,
}

fn cpath(s: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{}{}", dir, name) } else { format!("{}/{}", dir, name) }
}

fn send(server: u64, m: &ws::Msg) {
    if server != 0 {
        let _ = sys::msgsend(server, m.as_slice());
    }
}

fn now_utc() -> i64 {
    sys::gettime()
}

impl Feed {
    pub fn new(home: &str) -> Feed {
        let f = Feed { home: String::from(home), photo_every_min: 5, ..Feed::default() };
        f.migrate_sticky_note();
        f
    }

    /// The old single sticky note (`~/.config/desktop-note`) becomes a note in
    /// the Notes store once; the file is kept as `desktop-note.migrated`.
    fn migrate_sticky_note(&self) {
        let conf = join(&self.home, ".config");
        let p = join(&conf, "desktop-note");
        let Some(b) = sys::read_file(&cpath(&p)) else { return };
        let text = String::from(core::str::from_utf8(&b).unwrap_or("").trim_matches('\0').trim());
        if text.is_empty() {
            let _ = sys::unlink(&cpath(&p));
            return;
        }
        if pim::notes::create(&text).is_some() {
            let _ = sys::rename(&cpath(&p), &cpath(&join(&conf, "desktop-note.migrated")));
        }
    }

    /// A (restarted) compositor connected: it re-sends DOP_FEED_CONF once it
    /// has the widget list; resend everything then.
    pub fn reconnected(&mut self) {
        self.sig = 0;
        self.photo_seq = 0;
    }

    /// Handle a widget DESK_OP. Returns false for ops that aren't ours.
    pub fn op(&mut self, server: u64, op: u8, col: i16, row: i16, a: &str, b: &[u8]) -> bool {
        match op {
            ws::DOP_FEED_CONF => self.conf(server, col, row, a, core::str::from_utf8(b).unwrap_or("")),
            ws::DOP_NOTE_EDIT => self.note_edit(server, col, row == 1, a, b),
            ws::DOP_REMINDER_DONE => self.reminder_done(server, a, col == 1),
            ws::DOP_REMINDER_ADD => self.reminder_add(server, a),
            ws::DOP_REMINDER_TITLE => self.reminder_title(server, a, core::str::from_utf8(b).unwrap_or("")),
            ws::DOP_NOTE_TOGGLE => self.note_toggle(server, a, col),
            ws::DOP_NOTE_COLOR => {
                if (col as usize) < pim::notes::NOTE_COLORS.len() && !pim::notes::set_color(a, col as u8) {
                    send(server, &ws::desk_result(-5, tr("desk.note_save_failed").as_bytes()));
                }
                self.notes_changed(server);
            }
            ws::DOP_NOTE_PIN => {
                if !pim::notes::set_pinned(a, col == 1) {
                    send(server, &ws::desk_result(-5, tr("desk.note_save_failed").as_bytes()));
                }
                self.notes_changed(server);
            }
            ws::DOP_PHOTO_NEXT => {
                if col > 0 {
                    self.photo_every_min = col as u32;
                }
                self.photo_idx = self.photo_idx.wrapping_add(1);
                self.photo_show(server, sys::vdso_uptime_ms());
            }
            _ => return false,
        }
        true
    }

    fn text(&self) -> String {
        let mut s = String::new();
        let rec = |s: &mut String, fields: &[&str]| {
            for (i, f) in fields.iter().enumerate() {
                if i > 0 {
                    s.push('\u{1f}');
                }
                for ch in f.chars() {
                    s.push(if ch == '\n' || ch == '\u{1f}' || ch == '\r' { ' ' } else { ch });
                }
            }
            s.push('\n');
        };
        if self.notes {
            let notes = pim::notes::list();
            let idx = notes.iter().position(|n| !self.note_sel.is_empty() && n.id == self.note_sel).unwrap_or(0);
            if let Some(n) = notes.get(idx) {
                // `list()` may carry only a preview: load the full note.
                let full = pim::notes::load(&n.id).unwrap_or_else(|| n.clone());
                let truncated = full.body.len() > NOTE_FEED_MAX;
                let mut cut = full.body.len().min(NOTE_FEED_MAX);
                while !full.body.is_char_boundary(cut) {
                    cut -= 1;
                }
                let (color, index, count) = (format!("{}", full.color), format!("{}", idx), format!("{}", notes.len()));
                rec(&mut s, &["N", &full.id, &color, if full.pinned { "1" } else { "0" }, &index, &count, if truncated { "1" } else { "0" }]);
                rec(&mut s, &["T", &full.title]);
                for l in full.body[..cut].split('\n') {
                    rec(&mut s, &["B", l]);
                }
            }
            for n in notes.iter().take(40) {
                let title = n.display_title();
                let color = format!("{}", n.color);
                rec(&mut s, &["I", &n.id, &title, if n.pinned { "1" } else { "0" }, &color]);
            }
        }
        if self.cal {
            let now = now_utc();
            let mut evs = pim::events::list_range(now - 86400, now + 8 * 86400);
            evs.sort_by_key(|e| e.start);
            for e in evs.iter().take(12) {
                let (st, en, co) = (format!("{}", e.start), format!("{}", e.end), format!("{}", e.color));
                rec(&mut s, &["E", &st, &en, if e.all_day { "1" } else { "0" }, &co, &e.title]);
            }
        }
        if self.cal || self.rem {
            let mut open: Vec<pim::reminders::Reminder> = pim::reminders::list().into_iter().filter(|r| !r.done).collect();
            // Dated ones first (soonest), then undated in store order.
            open.sort_by_key(|r| if r.due == 0 { i64::MAX } else { r.due });
            for r in open.iter().take(12) {
                let (id, due, pr) = (format!("{}", r.id), format!("{}", r.due), format!("{}", r.priority));
                rec(&mut s, &["R", &id, &due, "0", &pr, &r.title]);
            }
            if self.rem_done {
                // The most recently added completed ones (store order).
                let done: Vec<pim::reminders::Reminder> = pim::reminders::list().into_iter().filter(|r| r.done).collect();
                for r in done.iter().rev().take(12) {
                    let (id, due, pr) = (format!("{}", r.id), format!("{}", r.due), format!("{}", r.priority));
                    rec(&mut s, &["R", &id, &due, "1", &pr, &r.title]);
                }
            }
            rec(&mut s, &["O", &format!("{}", open.len())]);
        }
        s
    }

    /// Send the feed if it changed (or `force`), in DCONF_FEED_* chunks.
    fn publish(&mut self, server: u64, force: bool) {
        if !(self.notes || self.cal || self.rem) {
            return;
        }
        let text = self.text();
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in text.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
        if !force && h == self.sig {
            return;
        }
        self.sig = h;
        let bytes = text.as_bytes();
        let mut off = 0;
        loop {
            let end = (off + ws::DCONF_MAX).min(bytes.len());
            let last = end >= bytes.len();
            send(server, &ws::desk_conf(if last { ws::DCONF_FEED_END } else { ws::DCONF_FEED_PART }, &bytes[off..end]));
            if last {
                break;
            }
            off = end;
        }
    }

    /// Per loop pass: poll the stores (cheap generation checks, every 2 s),
    /// republish on change, and advance the photo frame on its interval.
    pub fn tick(&mut self, server: u64, now: i64) {
        if now - self.last_poll < POLL_MS {
            return;
        }
        self.last_poll = now;
        let mut changed = false;
        if self.notes {
            changed |= pim::notes::changed_since(&mut self.gen_notes);
        }
        if self.cal {
            changed |= pim::events::changed_since(&mut self.gen_events);
        }
        if self.cal || self.rem {
            changed |= pim::reminders::changed_since(&mut self.gen_rem);
        }
        // A new day: the event window moves on.
        let day = now_utc().div_euclid(86400);
        if day != self.last_day {
            self.last_day = day;
            changed = true;
        }
        if changed {
            self.publish(server, false);
        }
        if self.photo_w > 0 && self.photo_every_min > 0 && now - self.photo_last >= self.photo_every_min as i64 * 60_000 {
            self.photo_idx = self.photo_idx.wrapping_add(1);
            self.photo_show(server, now);
        }
    }

    /// DOP_FEED_CONF: which feeds, the featured note, the photo-frame size
    /// (physical px; 0 = none) and `p<minutes>` slideshow interval.
    fn conf(&mut self, server: u64, w: i16, h: i16, note: &str, flags: &str) {
        self.notes = flags.contains('n');
        self.cal = flags.contains('c');
        self.rem = flags.contains('r');
        self.rem_done = flags.split(' ').next().map_or(false, |f| f.contains('d'));
        self.note_sel = String::from(note);
        let every = flags.split(' ').find_map(|t| t.strip_prefix('p')).and_then(|m| m.parse::<u32>().ok()).unwrap_or(5);
        self.photo_every_min = every.min(24 * 60);
        // Prime the generations so the next poll only reports real changes.
        let _ = pim::notes::changed_since(&mut self.gen_notes);
        let _ = pim::events::changed_since(&mut self.gen_events);
        let _ = pim::reminders::changed_since(&mut self.gen_rem);
        self.publish(server, true);
        let (w, h) = (w.clamp(0, PHOTO_MAX_W) as u32, h.clamp(0, PHOTO_MAX_H) as u32);
        if w == 0 || h == 0 {
            self.photo_w = 0;
            self.photo_h = 0;
        } else if (w, h) != (self.photo_w, self.photo_h) || self.photo_seq == 0 {
            self.photo_w = w;
            self.photo_h = h;
            self.photo_show(server, sys::vdso_uptime_ms());
        }
    }

    /// One chunk of a note edit (`chunk` 0 starts it); the last one saves.
    fn note_edit(&mut self, server: u64, chunk: i16, last: bool, id: &str, bytes: &[u8]) {
        if chunk == 0 || self.edit.as_ref().map_or(true, |(i, _)| i != id) {
            self.edit = Some((String::from(id), Vec::new()));
        }
        if let Some((_, buf)) = &mut self.edit {
            if buf.len() + bytes.len() <= NOTE_EDIT_MAX {
                buf.extend_from_slice(bytes);
            }
        }
        if !last {
            return;
        }
        let Some((id, buf)) = self.edit.take() else { return };
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut n = if id.is_empty() { None } else { pim::notes::load(&id) }.unwrap_or_default();
        if n.id.is_empty() && text.trim().is_empty() {
            return; // an empty new note: nothing to keep
        }
        n.set_text(&text);
        if pim::notes::save(&mut n) {
            self.note_sel = n.id.clone();
        } else {
            send(server, &ws::desk_result(-5, tr("desk.note_save_failed").as_bytes()));
        }
        let _ = pim::notes::changed_since(&mut self.gen_notes);
        self.publish(server, true);
    }

    fn reminder_done(&mut self, server: u64, id: &str, done: bool) {
        let Ok(id) = id.parse::<u32>() else { return };
        let _ = pim::reminders::set_done(id, done);
        let _ = pim::reminders::changed_since(&mut self.gen_rem);
        self.publish(server, true);
    }

    fn reminder_title(&mut self, server: u64, id: &str, title: &str) {
        let (Ok(id), title) = (id.parse::<u32>(), title.trim()) else { return };
        if title.is_empty() {
            return;
        }
        if let Some(mut r) = pim::reminders::get(id) {
            r.title = String::from(title);
            if !pim::reminders::save(&mut r) {
                send(server, &ws::desk_result(-5, tr("desk.reminder_save_failed").as_bytes()));
            }
        }
        let _ = pim::reminders::changed_since(&mut self.gen_rem);
        self.publish(server, true);
    }

    /// Toggle the checklist item on body line `line` of note `id`.
    fn note_toggle(&mut self, server: u64, id: &str, line: i16) {
        let Some(mut n) = pim::notes::load(id) else { return };
        let mut lines: Vec<String> = n.body.split('\n').map(String::from).collect();
        let Some(l) = lines.get_mut(line.max(0) as usize) else { return };
        let Some(t) = pim::notes::toggle_todo_line(l) else { return };
        *l = t;
        n.body = lines.join("\n");
        if !pim::notes::save(&mut n) {
            send(server, &ws::desk_result(-5, tr("desk.note_save_failed").as_bytes()));
        }
        self.notes_changed(server);
    }

    fn notes_changed(&mut self, server: u64) {
        let _ = pim::notes::changed_since(&mut self.gen_notes);
        self.publish(server, true);
    }

    fn reminder_add(&mut self, server: u64, title: &str) {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let mut r = pim::reminders::Reminder { title: String::from(title), ..Default::default() };
        if !pim::reminders::save(&mut r) {
            send(server, &ws::desk_result(-5, tr("desk.reminder_save_failed").as_bytes()));
        }
        let _ = pim::reminders::changed_since(&mut self.gen_rem);
        self.publish(server, true);
    }

    // ── Photo frame ─────────────────────────────────────────────────────────
    /// Pictures for the frame: `~/Pictures`, then the system pictures.
    fn photo_files(&self) -> Vec<String> {
        let mut v = Vec::new();
        for dir in [join(&self.home, "Pictures"), String::from(SYSTEM_PICTURES)] {
            let c = cpath(&dir);
            let mut names: Vec<String> = Vec::new();
            let mut idx = 0u64;
            loop {
                let mut de = sys::DirEntry::zeroed();
                if sys::readdir(&c, idx, &mut de) <= 0 || idx > 400 {
                    break;
                }
                idx += 1;
                let n = de.name_str();
                let l = n.to_lowercase();
                if de.file_type != 2 && !n.starts_with('.') && [".png", ".jpg", ".jpeg", ".bmp", ".gif"].iter().any(|e| l.ends_with(e)) {
                    names.push(String::from(n));
                }
            }
            names.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
            v.extend(names.into_iter().map(|n| join(&dir, &n)));
        }
        v
    }

    /// Decode picture `photo_idx` (skipping ones that fail) cover-cropped to
    /// the frame size into the shared buffer and tell the compositor.
    fn photo_show(&mut self, server: u64, now: i64) {
        self.photo_last = now;
        let (w, h) = (self.photo_w, self.photo_h);
        if w == 0 || h == 0 {
            return;
        }
        let files = self.photo_files();
        if files.is_empty() {
            send(server, &ws::desk_conf(ws::DCONF_PHOTO, b"0 0 0 0"));
            return;
        }
        for k in 0..files.len().min(6) {
            let i = (self.photo_idx + k) % files.len();
            let Some(px) = decode_cover(&files[i], w, h) else { continue };
            self.photo_idx = i;
            let bytes = px.len() * 4;
            // (Re)create the shared buffer when the size changed.
            if self.shm.map_or(true, |(_, _, n)| n != bytes) {
                if let Some((id, _, _)) = self.shm.take() {
                    let _ = sys::shm_detach(id);
                }
                let id = sys::shm_create(bytes);
                if id <= 0 {
                    return;
                }
                let Some(m) = sys::shm_attach(id as u64) else { return };
                if (m.size as usize) < bytes {
                    return;
                }
                self.shm = Some((id as u64, m.ptr, bytes));
            }
            let Some((id, ptr, _)) = self.shm else { return };
            // SAFETY: `ptr` maps at least `bytes` bytes of our own segment.
            unsafe { core::ptr::copy_nonoverlapping(px.as_ptr(), ptr as *mut u32, px.len()) };
            self.photo_seq = self.photo_seq.wrapping_add(1).max(1);
            let msg = format!("{} {} {} {}", id, w, h, self.photo_seq);
            send(server, &ws::desk_conf(ws::DCONF_PHOTO, msg.as_bytes()));
            return;
        }
    }
}

/// Image size from its header (PNG / JPEG / GIF / BMP), without decoding.
fn image_dims(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |o: usize| b.get(o..o + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
    let be16 = |o: usize| b.get(o..o + 2).map(|s| u16::from_be_bytes([s[0], s[1]]) as u32);
    let le16 = |o: usize| b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]]) as u32);
    let le32 = |o: usize| b.get(o..o + 4).map(|s| i32::from_le_bytes([s[0], s[1], s[2], s[3]]).unsigned_abs());
    if b.starts_with(b"\x89PNG") {
        return Some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.starts_with(b"BM") {
        return Some((le32(18)?, le32(22)?));
    }
    if b.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let m = b[i + 1];
            if m == 0xFF || m == 0x01 || (0xD0..=0xD8).contains(&m) {
                i += if m == 0xFF { 1 } else { 2 };
                continue;
            }
            // SOF0..SOF15, except DHT (C4), JPG (C8) and DAC (CC).
            if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
                return Some((be16(i + 7)?, be16(i + 5)?));
            }
            i += 2 + be16(i + 2)? as usize;
        }
    }
    None
}

/// Decode `path` (reduced-scale for JPEGs) and box-resample it to cover
/// `w`×`h` (centre crop), opaque.
fn decode_cover(path: &str, w: u32, h: u32) -> Option<Vec<u32>> {
    let mut st = sys::Stat::zeroed();
    if sys::stat(&cpath(path), &mut st) < 0 || st.size == 0 || st.size as u64 > PHOTO_MAX_FILE as u64 {
        return None;
    }
    let bytes = sys::read_file_all(&cpath(path))?;
    let (iw, ih) = image_dims(&bytes)?;
    if iw == 0 || ih == 0 || iw as u64 * ih as u64 > PHOTO_MAX_PX {
        return None;
    }
    // At the frame's pixel size: JPEGs decode at the smallest DCT scale that
    // still covers `w`×`h`, which is what the cover crop below needs.
    let img = mikro_gui::image::decode_thumbnail(&bytes, w, h).ok()?;
    drop(bytes);
    let (sw, sh) = (img.w as u64, img.h as u64);
    if sw == 0 || sh == 0 || (img.px.len() as u64) < sw * sh {
        return None;
    }
    let (w64, h64) = (w as u64, h as u64);
    // The centred source window with the frame's aspect ratio.
    let (cw, ch) = if sw * h64 > sh * w64 { ((sh * w64 / h64).max(1), sh) } else { (sw, (sw * h64 / w64).max(1)) };
    let (ox, oy) = ((sw - cw) / 2, (sh - ch) / 2);
    let mut out = alloc::vec![0u32; (w64 * h64) as usize];
    for y in 0..h64 {
        let y0 = oy + y * ch / h64;
        let y1 = (oy + (y + 1) * ch / h64).max(y0 + 1).min(sh);
        for x in 0..w64 {
            let x0 = ox + x * cw / w64;
            let x1 = (ox + (x + 1) * cw / w64).max(x0 + 1).min(sw);
            // Average (at most) a 4×4 sample grid of the covered block.
            let (stx, sty) = (((x1 - x0) / 4).max(1), ((y1 - y0) / 4).max(1));
            let (mut r, mut g, mut bl, mut n) = (0u64, 0u64, 0u64, 0u64);
            let mut yy = y0;
            while yy < y1 {
                let mut xx = x0;
                while xx < x1 {
                    let p = img.px[(yy * sw + xx) as usize];
                    let a = (p >> 24) as u64;
                    // Transparent pixels composite over a light grey.
                    let mixc = |c: u64| (c * a + 0xE8 * (255 - a)) / 255;
                    r += mixc(((p >> 16) & 0xFF) as u64);
                    g += mixc(((p >> 8) & 0xFF) as u64);
                    bl += mixc((p & 0xFF) as u64);
                    n += 1;
                    xx += stx;
                }
                yy += sty;
            }
            let n = n.max(1);
            out[(y * w64 + x) as usize] = 0xFF00_0000 | ((r / n) as u32) << 16 | ((g / n) as u32) << 8 | (bl / n) as u32;
        }
    }
    Some(out)
}
