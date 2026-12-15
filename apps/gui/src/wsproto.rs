//! Window-server wire protocol, shared by the compositor (server) and client
//! apps (e.g. the terminal). Messages travel over the kernel mailbox IPC
//! (`sys::msgsend`/`msgrecv_from`); pixel data never crosses IPC — it lives in a
//! shared-memory surface (`sys::shm_*`). Every message is a small fixed byte
//! layout, little-endian, with `buf[0]` = opcode tag, so the receiver dispatches
//! on the first byte. All messages fit in a 64-byte buffer (well under the 4 KiB
//! mailbox limit).

#![allow(dead_code)]

extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;

// ── Opcodes ──────────────────────────────────────────────────────────────────
// client → server
pub const REGISTER: u8 = 1; // { w:u16, h:u16, stride:u16, shm_id:u64, title:[u8;48],
                           //   [flags:u16, prev_wid:u32, parent_wid:u32] }
                           //   The bracketed tail is optional (an old client sends
                           //   only the first 63 bytes): `flags` = REG_*, `prev_wid`
                           //   = the id this window had before a compositor restart
                           //   (honoured if free), `parent_wid` = transient-for
                           //   parent (0 = none; must be the sender's own window).
pub const COMMIT: u8 = 2; //   { window_id:u32, x:u16, y:u16, w:u16, h:u16 }
pub const CLOSE: u8 = 3; //    { window_id:u32 }
pub const TABS: u8 = 4; //     { window_id:u32, count:u8, active:u8, [live:u8, label:[u8;12]]* }
pub const NOTIFY: u8 = 5; //   { title:[u8;48], body:[u8;160] } — push a tray notification.
                           //   Not tied to any window_id: any process (the sender need not
                           //   own or even have a window) can send this straight to the
                           //   compositor's pid to post a real notification.
pub const CURSOR: u8 = 6; //   { window_id:u32, shape:u8 } — pointer shape (CURSOR_*) to
                          //   show while the pointer is over this window's content.
pub const WINCTL: u8 = 7; //   { window_id:u32, op:u8 } — the app asks for a window-manager
                          //   action on its own window (WINCTL_*), e.g. a View menu's
                          //   "Full Screen" item.
// server → client
pub const SET_WALLPAPER: u8 = 8; // { len:u8, path:[u8; len ≤ 127] } — any process asks the
                                //   shell to use `path` as the desktop wallpaper (Photos'
                                //   "Set as Wallpaper"); the shell persists and reloads it.
pub const REGISTERED: u8 = 128; // { window_id:u32 }
pub const MOUSE: u8 = 129; //     { kind:u8, window_id:u32, x:i16, y:i16, buttons:u8 }
                           //   `buttons` is a bitmask (MOUSE_LEFT|MOUSE_RIGHT|MOUSE_MIDDLE)
                           //   of the buttons held; for the AUX kinds it is the one
                           //   button whose edge this event reports.
pub const KEY: u8 = 130; //       { len:u8, window_id:u32, bytes:[u8;32] }
pub const FOCUS: u8 = 131; //     { gained:u8, window_id:u32 }
pub const CLOSEREQ: u8 = 132; //  { window_id:u32 }
pub const RESIZE: u8 = 133; //    { window_id:u32, w:u16, h:u16 } — re-render at new size.
                            //   The compositor shows at most `stride` columns and
                            //   `cap/stride` rows of the surface (clamped, never
                            //   skewed); a client should allocate its SHM for the
                            //   whole screen (stride = screen width) and re-layout
                            //   at `clamp_resize(w, h, stride, rows)` — see below.
pub const SETTINGS: u8 = 134; //  { window_id:u32 } — title-bar gear clicked; open settings
pub const TABACTION: u8 = 135; // { window_id:u32, action:u8, index:u8 } — a title-bar tab was clicked
pub const SCROLL: u8 = 136; //    { window_id:u32, x:i16, y:i16, delta:i16 } — mouse wheel over the window
pub const RECONNECT: u8 = 137; // {} — a (restarted) display server asks every surviving
                               //   client to re-REGISTER its windows. Handled inside
                               //   `sys::msgrecv_from_server`; apps never see it.
pub const KEYEV: u8 = 138; //     { window_id:u32, code:u8, flags:u8, mods:u8, len:u8, ch:u32,
                           //   bytes:[u8;8] } — a raw key down/up (`mikro_abi::KEY_*`
                           //   code, KEYF_DOWN in flags, KMOD_* mods, the decoded
                           //   char and the bytes it types). Sent INSTEAD of KEY to
                           //   windows registered with REG_KEY_EVENTS.

// REGISTER flags.
/// Deliver keys as KEYEV (keycode + key-up) instead of the legacy KEY bytes.
pub const REG_KEY_EVENTS: u16 = 1;
/// With a `parent_wid`: modal — the parent takes no input while this is open;
/// it stays above the parent and is centred on it.
pub const REG_MODAL: u16 = 2;
/// Re-registration after a compositor restart (set by the client library).
pub const REG_RECONNECT: u16 = 4;

// WINCTL ops.
pub const WINCTL_FULLSCREEN: u8 = 1; // toggle full screen
pub const WINCTL_MAXIMIZE: u8 = 2; //   toggle maximized
pub const WINCTL_OPACITY: u8 = 3; //   { …, alpha:u8 } composite the content at alpha (255 = opaque)

// CURSOR shapes.
pub const CURSOR_ARROW: u8 = 0;
pub const CURSOR_TEXT: u8 = 1;
pub const CURSOR_POINTER: u8 = 2;
pub const CURSOR_RESIZE_EW: u8 = 3;
pub const CURSOR_RESIZE_NS: u8 = 4;
pub const CURSOR_RESIZE_NWSE: u8 = 5;
pub const CURSOR_RESIZE_NESW: u8 = 6;
pub const CURSOR_CROSSHAIR: u8 = 7; // precise selection / drawing (screenshot area, editors)

// Mouse event kinds.
pub const MOUSE_MOVE: u8 = 0;
pub const MOUSE_PRESS: u8 = 1;
pub const MOUSE_RELEASE: u8 = 2;
// Right/middle button edges. A separate kind (not MOUSE_PRESS) so a client that
// only understands left clicks can never mistake a right-click for one.
pub const MOUSE_AUX_PRESS: u8 = 3;
pub const MOUSE_AUX_RELEASE: u8 = 4;

// MOUSE `buttons` bits.
pub const MOUSE_LEFT: u8 = 1;
pub const MOUSE_RIGHT: u8 = 2;
pub const MOUSE_MIDDLE: u8 = 4;

// Tab actions (server → client, via TABACTION).
pub const TAB_SELECT: u8 = 0;
pub const TAB_CLOSE: u8 = 1;
pub const TAB_NEW: u8 = 2;

pub const MAX_TABS: usize = 8; // tabs carried in one TABS message
pub const TAB_LABEL: usize = 12; // bytes per tab label (NUL-padded)

/// A small message builder (fixed 256-byte backing — large enough for a full
/// TABS payload; most messages use only the first few bytes).
pub struct Msg {
    pub buf: [u8; 256],
    pub len: usize,
}

impl Msg {
    pub fn new(tag: u8) -> Self {
        let mut m = Msg { buf: [0; 256], len: 0 };
        m.u8(tag);
        m
    }
    pub fn u8(&mut self, v: u8) {
        self.buf[self.len] = v;
        self.len += 1;
    }
    pub fn u16(&mut self, v: u16) {
        self.buf[self.len..self.len + 2].copy_from_slice(&v.to_le_bytes());
        self.len += 2;
    }
    pub fn i16(&mut self, v: i16) {
        self.u16(v as u16);
    }
    pub fn u32(&mut self, v: u32) {
        self.buf[self.len..self.len + 4].copy_from_slice(&v.to_le_bytes());
        self.len += 4;
    }
    pub fn u64(&mut self, v: u64) {
        self.buf[self.len..self.len + 8].copy_from_slice(&v.to_le_bytes());
        self.len += 8;
    }
    pub fn bytes(&mut self, b: &[u8], pad: usize) {
        let n = b.len().min(pad);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += pad; // zero-padded tail
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

// ── Field readers (offsets are after the 1-byte tag) ──────────────────────────
pub fn tag(b: &[u8]) -> u8 {
    if b.is_empty() {
        0
    } else {
        b[0]
    }
}
pub fn rd_u16(b: &[u8], o: usize) -> u16 {
    if o + 2 <= b.len() {
        u16::from_le_bytes([b[o], b[o + 1]])
    } else {
        0
    }
}
pub fn rd_i16(b: &[u8], o: usize) -> i16 {
    rd_u16(b, o) as i16
}
pub fn rd_u32(b: &[u8], o: usize) -> u32 {
    if o + 4 <= b.len() {
        u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
    } else {
        0
    }
}
pub fn rd_u64(b: &[u8], o: usize) -> u64 {
    if o + 8 <= b.len() {
        u64::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3], b[o + 4], b[o + 5], b[o + 6], b[o + 7]])
    } else {
        0
    }
}

// ── Encoders ─────────────────────────────────────────────────────────────────
pub fn register(w: u16, h: u16, stride: u16, shm_id: u64, title: &[u8]) -> Msg {
    let mut m = Msg::new(REGISTER);
    m.u16(w);
    m.u16(h);
    m.u16(stride);
    m.u64(shm_id);
    m.bytes(title, 48);
    m
}
/// REGISTER with the optional tail: `flags` (REG_*), and the transient-for
/// `parent_wid` (0 = none). Use for dialogs (`REG_MODAL`) and for clients that
/// want KEYEV (`REG_KEY_EVENTS`).
pub fn register_ex(w: u16, h: u16, stride: u16, shm_id: u64, title: &[u8], flags: u16, parent_wid: u32) -> Msg {
    let mut m = register(w, h, stride, shm_id, title);
    m.u16(flags);
    m.u32(0); // prev_wid (filled in by the client library on reconnect)
    m.u32(parent_wid);
    m
}
/// REGISTER tail → (flags, prev_wid, parent_wid); zeros for an old 63-byte REGISTER.
pub fn parse_register_ext(b: &[u8]) -> (u16, u32, u32) {
    (rd_u16(b, 63), rd_u32(b, 65), rd_u32(b, 69))
}
/// CURSOR → ask the compositor for a pointer shape over this window's content.
pub fn cursor(window_id: u32, shape: u8) -> Msg {
    let mut m = Msg::new(CURSOR);
    m.u32(window_id);
    m.u8(shape);
    m
}
/// CURSOR → (window_id, shape).
pub fn parse_cursor(b: &[u8]) -> (u32, u8) {
    (rd_u32(b, 1), b.get(5).copied().unwrap_or(0))
}
/// RECONNECT (server → client).
pub fn reconnect() -> Msg {
    Msg::new(RECONNECT)
}
/// KEYEV (server → client): one key down/up event.
pub fn keyev(window_id: u32, ev: &mikro_abi::KeyEvent) -> Msg {
    let mut m = Msg::new(KEYEV);
    m.u32(window_id);
    m.u8(ev.code);
    m.u8(ev.flags);
    m.u8(ev.mods);
    m.u8(ev.len.min(8));
    m.u32(ev.ch);
    m.bytes(&ev.bytes, 8);
    m
}
/// KEYEV → (window_id, event).
pub fn parse_keyev(b: &[u8]) -> (u32, mikro_abi::KeyEvent) {
    let mut ev = mikro_abi::KeyEvent::zeroed();
    ev.code = b.get(5).copied().unwrap_or(0);
    ev.flags = b.get(6).copied().unwrap_or(0);
    ev.mods = b.get(7).copied().unwrap_or(0);
    ev.len = b.get(8).copied().unwrap_or(0).min(8);
    ev.ch = rd_u32(b, 9);
    if b.len() >= 21 {
        ev.bytes.copy_from_slice(&b[13..21]);
    }
    (rd_u32(b, 1), ev)
}
/// Byte offset of the window id inside a window-scoped message, by tag (None
/// for messages that carry no window id). Used by the client library to
/// translate ids after a compositor restart re-numbered a window.
pub fn window_id_offset(tag: u8) -> Option<usize> {
    match tag {
        MOUSE | KEY | FOCUS => Some(2),
        COMMIT | CLOSE | TABS | CURSOR | WINCTL | REGISTERED | CLOSEREQ | RESIZE | SETTINGS | TABACTION | SCROLL | KEYEV
        | DND_START | DND_OVER | DND_LEAVE | DND_DROP | DND_DONE => Some(1),
        _ => None,
    }
}

pub fn winctl(window_id: u32, op: u8) -> Msg {
    let mut m = Msg::new(WINCTL);
    m.u32(window_id);
    m.u8(op);
    m
}
/// WINCTL → (window_id, op).
pub fn parse_winctl(b: &[u8]) -> (u32, u8) {
    (rd_u32(b, 1), b.get(5).copied().unwrap_or(0))
}

/// WINCTL with a one-byte argument (e.g. `WINCTL_OPACITY` + alpha).
pub fn winctl_arg(window_id: u32, op: u8, arg: u8) -> Msg {
    let mut m = winctl(window_id, op);
    m.u8(arg);
    m
}
/// The argument byte of a `winctl_arg` message (0 when absent).
pub fn parse_winctl_arg(b: &[u8]) -> u8 {
    b.get(6).copied().unwrap_or(0)
}

pub fn resize(window_id: u32, w: u16, h: u16) -> Msg {
    let mut m = Msg::new(RESIZE);
    m.u32(window_id);
    m.u16(w);
    m.u16(h);
    m
}
pub fn commit(window_id: u32, x: u16, y: u16, w: u16, h: u16) -> Msg {
    let mut m = Msg::new(COMMIT);
    m.u32(window_id);
    m.u16(x);
    m.u16(y);
    m.u16(w);
    m.u16(h);
    m
}
pub fn close(window_id: u32) -> Msg {
    let mut m = Msg::new(CLOSE);
    m.u32(window_id);
    m
}
/// NOTIFY → push a tray notification. `title`/`body` are truncated to fit
/// (48 / 160 bytes) — this is a small tray toast, not a document.
pub fn set_wallpaper(path: &str) -> Msg {
    let p = &path.as_bytes()[..path.len().min(127)];
    let mut m = Msg::new(SET_WALLPAPER);
    m.u8(p.len() as u8);
    m.bytes(p, p.len());
    m
}
/// SET_WALLPAPER → the path (lossy UTF-8, ≤ 127 bytes).
pub fn parse_set_wallpaper(b: &[u8]) -> String {
    let n = b.get(1).copied().unwrap_or(0) as usize;
    let end = (2 + n).min(b.len());
    String::from_utf8_lossy(b.get(2..end).unwrap_or(&[])).into_owned()
}
pub fn notify(title: &str, body: &str) -> Msg {
    let mut m = Msg::new(NOTIFY);
    m.bytes(title.as_bytes(), 48);
    m.bytes(body.as_bytes(), 160);
    m
}
pub fn registered(window_id: u32) -> Msg {
    let mut m = Msg::new(REGISTERED);
    m.u32(window_id);
    m
}
pub fn mouse(kind: u8, window_id: u32, x: i16, y: i16, buttons: u8) -> Msg {
    let mut m = Msg::new(MOUSE);
    m.u8(kind);
    m.u32(window_id);
    m.i16(x);
    m.i16(y);
    m.u8(buttons);
    m
}
pub fn key(window_id: u32, bytes: &[u8]) -> Msg {
    let mut m = Msg::new(KEY);
    m.u8(bytes.len().min(32) as u8);
    m.u32(window_id);
    m.bytes(bytes, 32);
    m
}
pub fn focus(window_id: u32, gained: bool) -> Msg {
    let mut m = Msg::new(FOCUS);
    m.u8(gained as u8);
    m.u32(window_id);
    m
}
pub fn closereq(window_id: u32) -> Msg {
    let mut m = Msg::new(CLOSEREQ);
    m.u32(window_id);
    m
}
/// SETTINGS → notify a client that its title-bar gear was clicked.
pub fn settings(window_id: u32) -> Msg {
    let mut m = Msg::new(SETTINGS);
    m.u32(window_id);
    m
}
/// TABS → a client publishes its tab strip to the compositor (drawn in the title
/// bar). Each tab is a (live, label) pair; `active` is the selected index.
pub fn tabs(window_id: u32, active: u8, items: &[(bool, &str)]) -> Msg {
    let mut m = Msg::new(TABS);
    m.u32(window_id);
    m.u8(items.len().min(MAX_TABS) as u8);
    m.u8(active);
    for (live, label) in items.iter().take(MAX_TABS) {
        m.u8(*live as u8);
        m.bytes(label.as_bytes(), TAB_LABEL);
    }
    m
}
/// TABACTION → tell a client one of its title-bar tabs was clicked.
pub fn tabaction(window_id: u32, action: u8, index: u8) -> Msg {
    let mut m = Msg::new(TABACTION);
    m.u32(window_id);
    m.u8(action);
    m.u8(index);
    m
}

// ── Decoders (return owned/simple values) ─────────────────────────────────────
/// REGISTER → (w, h, stride, shm_id, title bytes up to first NUL).
pub fn parse_register(b: &[u8]) -> (u16, u16, u16, u64, &[u8]) {
    let w = rd_u16(b, 1);
    let h = rd_u16(b, 3);
    let stride = rd_u16(b, 5);
    let shm_id = rd_u64(b, 7);
    let title_full = if b.len() >= 15 { &b[15..b.len().min(15 + 48)] } else { &[] };
    let end = title_full.iter().position(|&c| c == 0).unwrap_or(title_full.len());
    (w, h, stride, shm_id, &title_full[..end])
}
/// RESIZE → (window_id, w, h).
pub fn parse_resize(b: &[u8]) -> (u32, u16, u16) {
    (rd_u32(b, 1), rd_u16(b, 5), rd_u16(b, 7))
}
/// Clamp a RESIZE request to what a client's surface can hold: `stride` columns
/// and `rows` rows (rows = shm_bytes / 4 / stride). Never returns 0.
pub fn clamp_resize(w: u16, h: u16, stride: u32, rows: u32) -> (u32, u32) {
    ((w as u32).clamp(1, stride.max(1)), (h as u32).clamp(1, rows.max(1)))
}
/// COMMIT → (window_id, x, y, w, h).
pub fn parse_commit(b: &[u8]) -> (u32, u16, u16, u16, u16) {
    (rd_u32(b, 1), rd_u16(b, 5), rd_u16(b, 7), rd_u16(b, 9), rd_u16(b, 11))
}
/// NOTIFY → (title, body), each trimmed at the first NUL.
pub fn parse_notify(b: &[u8]) -> (String, String) {
    let title_full = if b.len() >= 1 { &b[1..b.len().min(1 + 48)] } else { &[] };
    let t_end = title_full.iter().position(|&c| c == 0).unwrap_or(title_full.len());
    let bo = 1 + 48;
    let body_full = if b.len() >= bo { &b[bo..b.len().min(bo + 160)] } else { &[] };
    let b_end = body_full.iter().position(|&c| c == 0).unwrap_or(body_full.len());
    (
        String::from_utf8_lossy(&title_full[..t_end]).into_owned(),
        String::from_utf8_lossy(&body_full[..b_end]).into_owned(),
    )
}
/// window_id-only messages (CLOSE / REGISTERED / CLOSEREQ).
pub fn parse_window_id(b: &[u8]) -> u32 {
    rd_u32(b, 1)
}
/// MOUSE → (kind, window_id, x, y, buttons).
pub fn parse_mouse(b: &[u8]) -> (u8, u32, i16, i16, u8) {
    (b.get(1).copied().unwrap_or(0), rd_u32(b, 2), rd_i16(b, 6), rd_i16(b, 8), b.get(10).copied().unwrap_or(0))
}

/// SCROLL (server → client): mouse wheel over the window. `delta` > 0 = up/away.
pub fn scroll(window_id: u32, x: i16, y: i16, delta: i16) -> Msg {
    let mut m = Msg::new(SCROLL);
    m.u32(window_id);
    m.i16(x);
    m.i16(y);
    m.i16(delta);
    m
}
pub fn parse_scroll(b: &[u8]) -> (u32, i16, i16, i16) {
    (rd_u32(b, 1), rd_i16(b, 5), rd_i16(b, 7), rd_i16(b, 9))
}
/// KEY → (window_id, key bytes).
pub fn parse_key(b: &[u8]) -> (u32, &[u8]) {
    let len = b.get(1).copied().unwrap_or(0) as usize;
    let wid = rd_u32(b, 2);
    let start = 6;
    let end = (start + len).min(b.len());
    (wid, if start <= end { &b[start..end] } else { &[] })
}
/// FOCUS → (window_id, gained).
pub fn parse_focus(b: &[u8]) -> (u32, bool) {
    (rd_u32(b, 2), b.get(1).copied().unwrap_or(0) != 0)
}
/// TABS → (window_id, active, [(live, label)]).
pub fn parse_tabs(b: &[u8]) -> (u32, usize, Vec<(bool, String)>) {
    let wid = rd_u32(b, 1);
    let count = b.get(5).copied().unwrap_or(0) as usize;
    let active = b.get(6).copied().unwrap_or(0) as usize;
    let mut out = Vec::new();
    let mut o = 7;
    for _ in 0..count.min(MAX_TABS) {
        if o + 1 + TAB_LABEL > b.len() {
            break;
        }
        let live = b[o] != 0;
        let lab = &b[o + 1..o + 1 + TAB_LABEL];
        let end = lab.iter().position(|&c| c == 0).unwrap_or(TAB_LABEL);
        out.push((live, String::from(core::str::from_utf8(&lab[..end]).unwrap_or(""))));
        o += 1 + TAB_LABEL;
    }
    (wid, active, out)
}
/// TABACTION → (window_id, action, index).
pub fn parse_tabaction(b: &[u8]) -> (u32, u8, u8) {
    (rd_u32(b, 1), b.get(5).copied().unwrap_or(0), b.get(6).copied().unwrap_or(0))
}

// ── Desktop agent ────────────────────────────────────────────────────────────
// The compositor draws the desktop (icons, widgets) but runs under a service
// uid that may not touch the user's files. `/Applications/desktop` — spawned at
// login, so it runs AS the user — lists `~/Desktop`, performs the file
// operations and keeps the layout / widget / note settings. Each side only
// accepts these messages from the other (kernel-reported sender pid).
// agent → compositor
pub const DESK_ENTRY: u8 = 20; //  { gen:u32, kind:u8, col:i16, row:i16, name_len:u8, name }
pub const DESK_END: u8 = 21; //    { gen:u32, count:u16 } — the listing `gen` is complete
pub const DESK_CONF: u8 = 22; //   { key:u8, len:u16, text } — a stored setting (DCONF_*)
pub const DESK_RESULT: u8 = 23; // { status:i32, len:u8, text } — an operation failed
// compositor → agent
pub const DESK_OP: u8 = 150; //    { op:u8, col:i16, row:i16, a_len:u8, a, b_len:u8, b }
pub const DESK_SETCONF: u8 = 151; // { key:u8, len:u16, text } — persist a setting

// DESK_ENTRY kinds.
pub const DK_FOLDER: u8 = 1;
pub const DK_FILE: u8 = 2;
pub const DK_HOME: u8 = 3; // pinned: the home folder
pub const DK_TRASH: u8 = 4; // pinned: the Trash
/// Entry names of the pinned items (never valid file names: they start with
/// a control character).
pub const DESK_HOME_NAME: &str = "\u{1}home";
pub const DESK_TRASH_NAME: &str = "\u{1}trash";

// DESK_OP operations. `a`/`b` are names inside ~/Desktop (or the pinned names).
pub const DOP_OPEN: u8 = 1; //       open `a` with its app (folders → Files)
pub const DOP_MKDIR: u8 = 2; //      new folder named like `a` (made unique) at col,row
pub const DOP_MKFILE: u8 = 3; //     new empty file named like `a` at col,row
pub const DOP_RENAME: u8 = 4; //     rename `a` → `b`
pub const DOP_TRASH: u8 = 5; //      move `a` to the Trash
pub const DOP_MOVE_INTO: u8 = 6; //  move `a` into folder `b` (or the pinned Home)
pub const DOP_PLACE: u8 = 7; //      remember `a` at col,row
pub const DOP_EMPTY_TRASH: u8 = 8;
pub const DOP_REVEAL: u8 = 9; //     show `a` in Files (its folder)
pub const DOP_RESCAN: u8 = 10;
pub const DOP_SORT: u8 = 11; //      forget all positions (re-flow by name)
pub const DOP_IMPORT: u8 = 12; //    move (col = 0) or copy (col = 1) absolute path `a` into
                               //   desktop folder `b` ("" = ~/Desktop itself)
// Desktop widgets (the agent reads / writes the user's PIM stores for them):
pub const DOP_FEED_CONF: u8 = 20; // widgets shown: col = photo frame width, row = height (physical
                                  //   px, 0 = no photo frame), `a` = note id to feature ("" = default),
                                  //   `b` = "n c r [d]" — which feeds are wanted (notes, calendar, reminders
                                  //   [+ completed ones])
pub const DOP_NOTE_EDIT: u8 = 21; // save note `a` ("" = create): chunk `col` (0 = first) of its
                                  //   text ("title\nbody"), `b` = the chunk bytes, row = 1 on the last
pub const DOP_REMINDER_DONE: u8 = 22; // reminder id `a` (decimal): col = 1 done / 0 not done
pub const DOP_REMINDER_ADD: u8 = 23; //  new reminder titled `a`
pub const DOP_PHOTO_NEXT: u8 = 24; //    show the next picture now (col = interval minutes, 0 = keep)
pub const DOP_NOTE_TOGGLE: u8 = 25; //   note `a`: toggle the checklist item on body line `col`
pub const DOP_NOTE_COLOR: u8 = 26; //    note `a`: paper colour `col` (pim::notes::NOTE_COLORS index)
pub const DOP_NOTE_PIN: u8 = 27; //      note `a`: col = 1 pin / 0 unpin
pub const DOP_REMINDER_TITLE: u8 = 28; // reminder id `a` (decimal): rename to `b`

// DESK_CONF / DESK_SETCONF keys.
pub const DCONF_WIDGETS: u8 = 1; // "kind x y\n" lines
pub const DCONF_NOTE: u8 = 2; //    sticky-note text
pub const DCONF_FEED_PART: u8 = 3; // a chunk of the widget feed text (see desktop agent `feed`)
pub const DCONF_FEED_END: u8 = 4; //  the last chunk: the feed is complete
pub const DCONF_PHOTO: u8 = 5; //     "shm_id w h seq" — the photo-frame picture (0xAARRGGBB, w×h, agent's shm)
/// Longest setting text one message carries.
pub const DCONF_MAX: usize = 240;

pub fn desk_entry(gen: u32, kind: u8, col: i16, row: i16, name: &[u8]) -> Msg {
    let mut m = Msg::new(DESK_ENTRY);
    m.u32(gen);
    m.u8(kind);
    m.i16(col);
    m.i16(row);
    let n = name.len().min(200);
    m.u8(n as u8);
    m.bytes(&name[..n], n);
    m
}
/// DESK_ENTRY → (gen, kind, col, row, name).
pub fn parse_desk_entry(b: &[u8]) -> (u32, u8, i16, i16, &[u8]) {
    let n = b.get(10).copied().unwrap_or(0) as usize;
    let end = (11 + n).min(b.len());
    (rd_u32(b, 1), b.get(5).copied().unwrap_or(0), rd_i16(b, 6), rd_i16(b, 8), &b[11.min(end)..end])
}
pub fn desk_end(gen: u32, count: u16) -> Msg {
    let mut m = Msg::new(DESK_END);
    m.u32(gen);
    m.u16(count);
    m
}
pub fn parse_desk_end(b: &[u8]) -> (u32, u16) {
    (rd_u32(b, 1), rd_u16(b, 5))
}
fn conf_msg(tag: u8, key: u8, text: &[u8]) -> Msg {
    let mut m = Msg::new(tag);
    m.u8(key);
    let n = text.len().min(DCONF_MAX);
    m.u16(n as u16);
    m.bytes(&text[..n], n);
    m
}
pub fn desk_conf(key: u8, text: &[u8]) -> Msg {
    conf_msg(DESK_CONF, key, text)
}
pub fn desk_setconf(key: u8, text: &[u8]) -> Msg {
    conf_msg(DESK_SETCONF, key, text)
}
/// DESK_CONF / DESK_SETCONF → (key, text).
pub fn parse_desk_conf(b: &[u8]) -> (u8, &[u8]) {
    let n = rd_u16(b, 2) as usize;
    let end = (4 + n).min(b.len());
    (b.get(1).copied().unwrap_or(0), &b[4.min(end)..end])
}
pub fn desk_result(status: i32, text: &[u8]) -> Msg {
    let mut m = Msg::new(DESK_RESULT);
    m.u32(status as u32);
    let n = text.len().min(200);
    m.u8(n as u8);
    m.bytes(&text[..n], n);
    m
}
pub fn parse_desk_result(b: &[u8]) -> (i32, &[u8]) {
    let n = b.get(5).copied().unwrap_or(0) as usize;
    let end = (6 + n).min(b.len());
    (rd_u32(b, 1) as i32, &b[6.min(end)..end])
}
pub fn desk_op(op: u8, col: i16, row: i16, a: &[u8], b: &[u8]) -> Msg {
    let mut m = Msg::new(DESK_OP);
    m.u8(op);
    m.i16(col);
    m.i16(row);
    let (na, nb) = (a.len().min(120), b.len().min(120));
    m.u8(na as u8);
    m.bytes(&a[..na], na);
    m.u8(nb as u8);
    m.bytes(&b[..nb], nb);
    m
}
/// DESK_OP → (op, col, row, a, b).
pub fn parse_desk_op(b: &[u8]) -> (u8, i16, i16, &[u8], &[u8]) {
    let na = b.get(6).copied().unwrap_or(0) as usize;
    let a_end = (7 + na).min(b.len());
    let nb = b.get(a_end).copied().unwrap_or(0) as usize;
    let b_end = (a_end + 1 + nb).min(b.len());
    (b.get(1).copied().unwrap_or(0), rd_i16(b, 2), rd_i16(b, 4), &b[7.min(a_end)..a_end], &b[(a_end + 1).min(b_end)..b_end])
}

// ── Drag and drop ────────────────────────────────────────────────────────────
// A client starts a drag while its button is held (DND_START, then the payload
// in DND_DATA chunks: newline-separated absolute paths). From then on the
// compositor owns the pointer: it draws the drag ghost, tells the window under
// the pointer (DND_OVER / DND_LEAVE, content coordinates) and, on release,
// sends that window the payload (DND_PAYLOAD chunks) and DND_DROP — or, over
// the desktop, moves the files into ~/Desktop. The source then gets DND_DONE.
// client → server
pub const DND_START: u8 = 30; //  { window_id:u32, count:u16, label:[u8;48] }
pub const DND_DATA: u8 = 31; //   { len:u16, bytes } — appended to the sender's drag
// server → client
pub const DND_OVER: u8 = 152; //  { window_id:u32, x:i16, y:i16 }
pub const DND_LEAVE: u8 = 153; // { window_id:u32 }
pub const DND_PAYLOAD: u8 = 154; // { len:u16, bytes } — dropped data, before DND_DROP
pub const DND_DROP: u8 = 155; //  { window_id:u32, x:i16, y:i16, copy:u8, count:u16 }
pub const DND_DONE: u8 = 156; //  { window_id:u32 } — to the source: the drag ended
/// Bytes of payload per DND_DATA / DND_PAYLOAD message.
pub const DND_CHUNK: usize = 240;
/// Largest drag payload.
pub const DND_MAX: usize = 16 * 1024;

pub fn dnd_start(window_id: u32, count: u16, label: &[u8]) -> Msg {
    let mut m = Msg::new(DND_START);
    m.u32(window_id);
    m.u16(count);
    m.bytes(label, 48);
    m
}
/// DND_START → (window_id, count, label).
pub fn parse_dnd_start(b: &[u8]) -> (u32, u16, String) {
    let l = if b.len() >= 7 { &b[7..b.len().min(7 + 48)] } else { &[] };
    let end = l.iter().position(|&c| c == 0).unwrap_or(l.len());
    (rd_u32(b, 1), rd_u16(b, 5), String::from_utf8_lossy(&l[..end]).into_owned())
}
fn chunk_msg(tag: u8, bytes: &[u8]) -> Msg {
    let mut m = Msg::new(tag);
    let n = bytes.len().min(DND_CHUNK);
    m.u16(n as u16);
    m.bytes(&bytes[..n], n);
    m
}
/// The DND_DATA messages carrying `payload`.
pub fn dnd_data(payload: &[u8]) -> Vec<Msg> {
    payload.chunks(DND_CHUNK).map(|c| chunk_msg(DND_DATA, c)).collect()
}
/// The DND_PAYLOAD messages carrying `payload`.
pub fn dnd_payload(payload: &[u8]) -> Vec<Msg> {
    payload.chunks(DND_CHUNK).map(|c| chunk_msg(DND_PAYLOAD, c)).collect()
}
/// DND_DATA / DND_PAYLOAD → the chunk.
pub fn parse_dnd_chunk(b: &[u8]) -> &[u8] {
    let n = rd_u16(b, 1) as usize;
    let end = (3 + n).min(b.len());
    &b[3.min(end)..end]
}
pub fn dnd_over(window_id: u32, x: i16, y: i16) -> Msg {
    let mut m = Msg::new(DND_OVER);
    m.u32(window_id);
    m.i16(x);
    m.i16(y);
    m
}
pub fn dnd_leave(window_id: u32) -> Msg {
    let mut m = Msg::new(DND_LEAVE);
    m.u32(window_id);
    m
}
pub fn dnd_drop(window_id: u32, x: i16, y: i16, copy: bool, count: u16) -> Msg {
    let mut m = Msg::new(DND_DROP);
    m.u32(window_id);
    m.i16(x);
    m.i16(y);
    m.u8(copy as u8);
    m.u16(count);
    m
}
/// DND_OVER / DND_DROP → (window_id, x, y, copy).
pub fn parse_dnd_pos(b: &[u8]) -> (u32, i16, i16, bool) {
    (rd_u32(b, 1), rd_i16(b, 5), rd_i16(b, 7), b.get(9).copied().unwrap_or(0) != 0)
}
pub fn dnd_done(window_id: u32) -> Msg {
    let mut m = Msg::new(DND_DONE);
    m.u32(window_id);
    m
}
/// Newline-separated paths of a drag payload.
pub fn dnd_paths(payload: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(payload).lines().map(|l| String::from(l.trim())).filter(|l| l.starts_with('/')).collect()
}
