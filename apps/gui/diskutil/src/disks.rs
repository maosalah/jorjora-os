//! The Disks page: sidebar tree of disks → partitions / volumes, the
//! selection's capacity bar and details, and the action toolbar. Also drives
//! format jobs (`disk_job`) started from the sheets.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::tr;
use mikro_gui::sys;
use mikro_gui::widget::Rect;

use mikro_gui::sys::{
    DiskEntry, DiskJobInfo, StatFs, DISK_BUS_IDE, DISK_BUS_NVME, DISK_BUS_SATA, DISK_BUS_VIRTIO, DISK_FS_FAT12,
    DISK_FS_FAT16, DISK_FS_FAT32, DISK_FS_FSD2, DISK_FS_MIKROFS, DISK_FS_NONE, DISK_F_BUSY, DISK_F_CALLER_ADMIN,
    DISK_F_HAS_PARTS, DISK_F_MOUNTABLE, DISK_F_MOUNTED, DISK_F_READ_ONLY, DISK_F_SYSTEM, DISK_F_USAGE, DISK_JOB_DONE,
    DISK_JOB_RUNNING, DISK_KIND_DISK, DISK_KIND_PARTITION, DISK_KIND_VOLUME, DISK_SCHEME_GPT, DISK_SCHEME_MBR,
};

use crate::model::permille;
use crate::sheet::{self, Sheet};
use crate::ui::*;
use crate::{bytes, count, cstr_field, err_text, fill, now_ms, pct, Act, App, Hit, JobRun, FOOTER_H, HEADER_H};

pub const SIDE_W: i32 = 236;
const DISK_ROW_H: i32 = 46;
const PART_ROW_H: i32 = 40;
const TOOL_H: i32 = 52;

pub struct DisksPage {
    pub list: Vec<DiskEntry>,
    pub sel: usize,
    pub scroll: i32,
    pub data: Option<StatFs>,
}

impl DisksPage {
    pub fn new() -> DisksPage {
        DisksPage { list: Vec::new(), sel: 0, scroll: 0, data: None }
    }
    pub fn selected(&self) -> Option<&DiskEntry> {
        self.list.get(self.sel)
    }
}

pub fn name(e: &DiskEntry) -> &str {
    cstr_field(&e.name)
}
pub fn parent(e: &DiskEntry) -> &str {
    cstr_field(&e.parent)
}
pub fn label(e: &DiskEntry) -> &str {
    cstr_field(&e.label)
}
pub fn mounted_on(e: &DiskEntry) -> &str {
    cstr_field(&e.mounted_on)
}

/// What the sidebar / title shows for an entry.
pub fn display_name(e: &DiskEntry) -> String {
    match (e.kind, e.fs) {
        (DISK_KIND_VOLUME, DISK_FS_MIKROFS) => String::from(tr("disk.vol.system")),
        (DISK_KIND_VOLUME, DISK_FS_FSD2) => String::from(tr("disk.vol.data")),
        (DISK_KIND_DISK, _) => {
            let m = cstr_field(&e.model);
            String::from(if m.is_empty() { name(e) } else { m })
        }
        _ => {
            let l = label(e);
            String::from(if l.is_empty() { tr("disk.untitled") } else { l })
        }
    }
}

pub fn fs_name(fs: u32) -> &'static str {
    match fs {
        DISK_FS_NONE => tr("disk.fs.none"),
        DISK_FS_FAT12 => "FAT12",
        DISK_FS_FAT16 => "FAT16",
        DISK_FS_FAT32 => "FAT32",
        DISK_FS_MIKROFS => "MikroFS",
        DISK_FS_FSD2 => tr("disk.fs.fsd2"),
        _ => tr("disk.fs.unknown"),
    }
}

fn bus_name(b: u32) -> &'static str {
    match b {
        DISK_BUS_IDE => "IDE (ATA)",
        DISK_BUS_SATA => "SATA (AHCI)",
        DISK_BUS_NVME => "NVMe",
        DISK_BUS_VIRTIO => "VirtIO",
        _ => tr("disk.fs.unknown"),
    }
}

fn is_fat(fs: u32) -> bool {
    matches!(fs, DISK_FS_FAT12 | DISK_FS_FAT16 | DISK_FS_FAT32)
}

fn size_of(e: &DiskEntry) -> u64 {
    e.sectors.saturating_mul(e.sector_size.max(1) as u64)
}

/// Re-read the disk list (keeps the selection by device name).
pub fn refresh(app: &mut App) {
    let keep = app.disks.selected().map(|e| String::from(name(e)));
    let mut list = sys::disk_list();
    if list.iter().any(|e| e.fs == DISK_FS_FSD2) {
        app.disks.data = sys::disk_data_usage();
        if let (Some(st), Some(e)) = (app.disks.data, list.iter_mut().find(|e| e.fs == DISK_FS_FSD2)) {
            e.total_bytes = st.total_bytes;
            e.used_bytes = st.used_bytes;
            e.free_bytes = st.free_bytes;
            e.flags |= DISK_F_USAGE;
        }
    }
    app.disks.list = list;
    app.disks.sel = keep
        .and_then(|k| app.disks.list.iter().position(|e| name(e) == k))
        .unwrap_or(0)
        .min(app.disks.list.len().saturating_sub(1));
}

/// Does the disk have partitions or (system) volumes listed under it?
fn has_children(app: &App, e: &DiskEntry) -> bool {
    let n = name(e);
    app.disks.list.iter().any(|o| parent(o) == n)
}

fn caller_admin(app: &App) -> bool {
    app.disks.list.iter().any(|e| e.flags & DISK_F_CALLER_ADMIN != 0)
}

/// Is this entry (or its disk / any partition of it) mounted?
fn family_mounted(app: &App, e: &DiskEntry) -> bool {
    let n = name(e);
    let p = parent(e);
    app.disks.list.iter().any(|o| {
        o.flags & DISK_F_MOUNTED != 0 && o.kind != DISK_KIND_VOLUME && (name(o) == n || parent(o) == n || (!p.is_empty() && name(o) == p))
    })
}

/// Ok, or why the action is unavailable for the selection.
pub fn action_state(app: &App, act: Act) -> Result<(), &'static str> {
    if matches!(act, Act::Refresh) {
        return Ok(());
    }
    let Some(e) = app.disks.selected() else { return Err(tr("disk.why.no_selection")) };
    if act == Act::Info {
        return Ok(());
    }
    if app.job.is_some() || e.flags & DISK_F_BUSY != 0 {
        return Err(tr("disk.why.busy"));
    }
    match act {
        Act::Info | Act::Refresh => Ok(()),
        Act::Mount => {
            if e.flags & DISK_F_SYSTEM != 0 {
                Err(tr("disk.why.system_volume"))
            } else if e.kind == DISK_KIND_DISK && e.flags & DISK_F_HAS_PARTS != 0 {
                Err(tr("disk.why.pick_partition"))
            } else if e.flags & DISK_F_MOUNTABLE == 0 {
                Err(tr("disk.why.not_fat"))
            } else {
                Ok(())
            }
        }
        Act::Unmount => {
            if e.flags & DISK_F_SYSTEM != 0 {
                Err(tr("disk.why.system_volume"))
            } else if !caller_admin(app) {
                Err(tr("disk.why.not_admin"))
            } else {
                Ok(())
            }
        }
        Act::Erase | Act::Partition => {
            if e.flags & DISK_F_SYSTEM != 0 {
                Err(tr("disk.why.system"))
            } else if e.kind == DISK_KIND_VOLUME {
                Err(tr("disk.why.system"))
            } else if act == Act::Partition && e.kind != DISK_KIND_DISK {
                Err(tr("disk.why.pick_disk"))
            } else if e.flags & DISK_F_READ_ONLY != 0 {
                Err(tr("disk.why.read_only"))
            } else if !caller_admin(app) {
                Err(tr("disk.why.not_admin"))
            } else if family_mounted(app, e) {
                Err(tr("disk.why.mounted"))
            } else {
                Ok(())
            }
        }
    }
}

/// The footer explanation for a hovered, unavailable action.
pub fn why_disabled(app: &App, hit: Hit) -> Option<&'static str> {
    match hit {
        Hit::Action(a) if app.tab == 0 && matches!(app.sheet, Sheet::None) => action_state(app, a).err(),
        _ => None,
    }
}

// ── Layout ──────────────────────────────────────────────────────────────────

fn row_h(e: &DiskEntry) -> i32 {
    if e.kind == DISK_KIND_DISK { DISK_ROW_H } else { PART_ROW_H }
}

fn side_top() -> i32 {
    HEADER_H + 34
}

fn toolbar_acts(app: &App) -> [Act; 4] {
    let mounted = app.disks.selected().map_or(false, |e| e.flags & DISK_F_MOUNTED != 0);
    [if mounted { Act::Unmount } else { Act::Mount }, Act::Erase, Act::Partition, Act::Info]
}

fn act_label(a: Act, app: &App) -> &'static str {
    match a {
        Act::Mount => tr("disk.act.mount"),
        Act::Unmount => tr("disk.act.unmount"),
        Act::Erase => {
            if app.disks.selected().map_or(false, |e| e.kind == DISK_KIND_DISK) { tr("disk.act.erase") } else { tr("disk.act.format") }
        }
        Act::Partition => tr("disk.act.partition"),
        Act::Info => tr("disk.act.info"),
        Act::Refresh => tr("disk.act.refresh"),
    }
}

// ── Rendering ───────────────────────────────────────────────────────────────

pub fn render(c: &mut Canvas, app: &mut App) {
    let (cw, ch) = (w(), h());
    let body_h = ch - HEADER_H - FOOTER_H;
    // Sidebar.
    rect(c, 0, HEADER_H, SIDE_W, body_h, panel());
    rect(c, SIDE_W - 1, HEADER_H, 1, body_h, border());
    t(c, 18, HEADER_H + 12, tr("disk.side.devices"), faint(), 11);
    let old = clip(c, 0, side_top(), SIDE_W - 1, ch - FOOTER_H - side_top());
    let mut y = side_top() - app.disks.scroll;
    let n = app.disks.list.len();
    for i in 0..n {
        let e = app.disks.list[i];
        let rh = row_h(&e);
        if y + rh > side_top() && y < ch - FOOTER_H {
            draw_side_row(c, app, i, &e, y, rh);
            let vis_y = y.max(side_top());
            let vis_h = (y + rh).min(ch - FOOTER_H) - vis_y;
            if vis_h > 0 {
                app.region(Rect::new(0, vis_y, (SIDE_W - 1) as u32, vis_h as u32), Hit::Side(i));
            }
        }
        y += rh;
    }
    c.restore_clip(old);
    if n == 0 {
        t(c, 18, side_top() + 8, tr("disk.none"), muted(), 13);
    }

    // Toolbar.
    let x0 = SIDE_W + 16;
    let ty = HEADER_H + 10;
    let mut x = x0;
    let acts = toolbar_acts(app);
    let rl = act_label(Act::Refresh, app);
    let rw = button_w(c, rl).max(84);
    let avail = cw - x0 - 16;
    let mut widths: Vec<i32> = acts.iter().map(|&a| button_w(c, act_label(a, app)).max(84)).collect();
    let need: i32 = widths.iter().sum::<i32>() + 8 * (acts.len() as i32 - 1);
    let show_refresh = need + 12 + rw <= avail;
    if need > avail {
        let each = (avail - 8 * (acts.len() as i32 - 1)) / acts.len() as i32;
        widths.iter_mut().for_each(|w_| *w_ = each.max(40));
    }
    for (ai, a) in acts.into_iter().enumerate() {
        let label = act_label(a, app);
        let bw = widths[ai];
        let r = Rect::new(x, ty, bw as u32, 32);
        let ok = action_state(app, a).is_ok();
        let kind = if matches!(a, Act::Erase) && ok { Btn::Danger } else { Btn::Normal };
        button(c, r, label, kind, ok, app.hovered(Hit::Action(a)));
        app.region(r, Hit::Action(a));
        x += bw + 8;
    }
    let r = Rect::new(cw - 16 - rw, ty, rw as u32, 32);
    if show_refresh {
        button(c, r, rl, Btn::Normal, true, app.hovered(Hit::Action(Act::Refresh)));
        app.region(r, Hit::Action(Act::Refresh));
    }
    rect(c, SIDE_W, HEADER_H + TOOL_H, cw - SIDE_W, 1, border());

    let Some(e) = app.disks.selected().copied() else {
        let msg = tr("disk.none_hint");
        t_mid(c, SIDE_W, cw - SIDE_W, HEADER_H + body_h / 2, msg, muted(), 14);
        return;
    };
    render_detail(c, app, &e);
}

fn draw_drive_glyph(c: &mut Canvas, x: i32, y: i32, s: i32, col: u32, kind: u32) {
    if kind == DISK_KIND_DISK {
        rrect(c, x, y + s / 6, s, s * 2 / 3, s / 6, col);
        rect(c, x + 3, y + s / 2, s - 6, 1, mix(col, 0xFFFFFF, 120));
        dot(c, x + s - 6, y + s * 2 / 3, 2, 0xFFFFFF);
    } else {
        frame(c, x + 2, y + s / 5, s - 4, s * 3 / 5, 4, mix(col, 0xFFFFFF, 200), col);
        rect(c, x + 5, y + s / 2 - 1, (s - 10) / 2, 2, col);
    }
}

fn draw_side_row(c: &mut Canvas, app: &App, i: usize, e: &DiskEntry, y: i32, rh: i32) {
    let selected = app.disks.sel == i;
    let indent = if e.kind == DISK_KIND_DISK { 0 } else { 18 };
    if selected {
        rrect(c, 8, y + 2, SIDE_W - 17, rh - 4, 8, sel_bg());
    } else if app.hovered(Hit::Side(i)) {
        rrect(c, 8, y + 2, SIDE_W - 17, rh - 4, 8, hover_bg());
    }
    let gcol = if e.flags & DISK_F_SYSTEM != 0 { muted() } else if e.kind == DISK_KIND_DISK { accent() } else { series(1) };
    draw_drive_glyph(c, 16 + indent, y + (rh - 22) / 2, 22, gcol, e.kind);
    let tx = 16 + indent + 30;
    let maxw = SIDE_W - tx - 14;
    let title = fit(c, &display_name(e), 13, maxw);
    let sub = if e.kind == DISK_KIND_DISK {
        fill("{} · {}", &[&bytes(size_of(e)), bus_name(e.bus)])
    } else {
        fill("{} · {}", &[fs_name(e.fs), &bytes(size_of(e))])
    };
    let sub = fit(c, &sub, 11, maxw);
    t(c, tx, y + rh / 2 - 15, &title, ink(), 13);
    t(c, tx, y + rh / 2 + 2, &sub, muted(), 11);
    if e.flags & DISK_F_MOUNTED != 0 && e.kind != DISK_KIND_DISK {
        dot(c, SIDE_W - 20, y + rh / 2, 3, GREEN);
    }
}

fn render_detail(c: &mut Canvas, app: &mut App, e: &DiskEntry) {
    let cw = w();
    let x0 = SIDE_W + 24;
    let span = cw - x0 - 24;
    let mut y = HEADER_H + TOOL_H + 20;
    // Hero: glyph, name, one-line summary.
    let gcol = if e.flags & DISK_F_SYSTEM != 0 { muted() } else { accent() };
    draw_drive_glyph(c, x0, y, 44, gcol, e.kind);
    let title = fit(c, &display_name(e), 18, span - 60);
    t(c, x0 + 58, y + 2, &title, ink(), 18);
    let mut sub = fill("{} · {}", &[&bytes(size_of(e)), if e.kind == DISK_KIND_DISK { bus_name(e.bus) } else { fs_name(e.fs) }]);
    if e.flags & DISK_F_SYSTEM != 0 {
        sub = fill("{} · {}", &[&sub, tr("disk.system_badge")]);
    }
    let sub = fit(c, &sub, 12, span - 60);
    t(c, x0 + 58, y + 28, &sub, muted(), 12);
    y += 66;

    // Capacity bar.
    let bar_h = 22;
    if e.kind == DISK_KIND_DISK && has_children(app, e) {
        y = render_partition_map(c, app, e, x0, y, span, bar_h);
    } else {
        y = render_usage_bar(c, e, x0, y, span, bar_h);
    }
    y += 18;

    // Details grid (two columns of label / value).
    let rows = detail_rows(app, e);
    let col_w = span / 2;
    let line_h = 40;
    for (k, (key, val)) in rows.iter().enumerate() {
        let cx = x0 + (k as i32 % 2) * col_w;
        let cy = y + (k as i32 / 2) * line_h;
        if cy + line_h > h() - FOOTER_H {
            break;
        }
        if k % 2 == 0 {
            rect(c, x0, cy - 4, span, 1, border());
        }
        let k_s = fit(c, key, 11, col_w - 12);
        let v_s = fit(c, val, 13, col_w - 12);
        t(c, cx, cy + 2, &k_s, muted(), 11);
        t(c, cx, cy + 17, &v_s, ink(), 13);
    }
}

fn legend(c: &mut Canvas, x: i32, y: i32, col: u32, text: &str, maxw: i32) -> i32 {
    dot(c, x + 5, y + 7, 5, col);
    let s = fit(c, text, 12, maxw - 16);
    16 + t(c, x + 16, y, &s, ink(), 12) + 18
}

fn render_usage_bar(c: &mut Canvas, e: &DiskEntry, x: i32, y: i32, span: i32, bar_h: i32) -> i32 {
    if e.flags & DISK_F_USAGE != 0 && e.total_bytes > 0 {
        let pm = permille(e.used_bytes, e.total_bytes);
        let col = if pm >= 900 { RED } else if pm >= 750 { AMBER } else { accent() };
        meter(c, x, y, span, bar_h, pm, col);
        let mut lx = x;
        let used = fill(tr("disk.used_of"), &[&bytes(e.used_bytes), &pct(pm)]);
        lx += legend(c, lx, y + bar_h + 10, col, &used, span / 2);
        let free = fill(tr("disk.free_n"), &[&bytes(e.free_bytes)]);
        legend(c, lx, y + bar_h + 10, track(), &free, span / 2);
    } else {
        rrect(c, x, y, span, bar_h, bar_h / 2, track());
        let msg = if e.fs == DISK_FS_NONE {
            tr("disk.not_formatted")
        } else if e.flags & DISK_F_MOUNTED == 0 && e.kind != DISK_KIND_VOLUME {
            tr("disk.usage_when_mounted")
        } else {
            tr("disk.usage_unknown")
        };
        let msg = fit(c, msg, 12, span);
        t(c, x, y + bar_h + 10, &msg, muted(), 12);
    }
    y + bar_h + 30
}

fn render_partition_map(c: &mut Canvas, app: &App, e: &DiskEntry, x: i32, y: i32, span: i32, bar_h: i32) -> i32 {
    let disk = name(e);
    let total = e.sectors.max(1);
    rrect(c, x, y, span, bar_h, 6, track());
    let parts: Vec<DiskEntry> = app.disks.list.iter().filter(|p| parent(p) == disk).copied().collect();
    // System volumes are regions, not table entries: lay them out one after
    // the other by size; partitions sit at their real offsets.
    let sequential = parts.iter().any(|p| p.kind == DISK_KIND_VOLUME);
    let old = clip(c, x, y, span, bar_h);
    let mut seq_lba = 0u64;
    for (k, p) in parts.iter().enumerate() {
        let start = if sequential { seq_lba } else { p.start_lba };
        seq_lba += p.sectors;
        let px = x + (start.min(total) as i64 * span as i64 / total as i64) as i32;
        let pw = ((p.sectors.min(total) as i64 * span as i64 / total as i64) as i32).max(2);
        rect(c, px, y, pw - 1, bar_h, series(k));
    }
    c.restore_clip(old);
    let mut lx = x;
    let mut ly = y + bar_h + 10;
    for (k, p) in parts.iter().enumerate() {
        let text = fill("{} · {}", &[&display_name(p), &bytes(size_of(p))]);
        let need = c.measure_text_px(&text, 12) + 34;
        if lx > x && lx + need > x + span {
            lx = x;
            ly += 20;
        }
        lx += legend(c, lx, ly, series(k), &text, span);
    }
    ly + 20
}

fn detail_rows(app: &App, e: &DiskEntry) -> Vec<(&'static str, String)> {
    let mut v: Vec<(&'static str, String)> = Vec::new();
    let dev = if e.kind == DISK_KIND_VOLUME { String::from(name(e)) } else { String::from("/dev/") + name(e) };
    v.push((tr("disk.d.device"), dev));
    if e.kind == DISK_KIND_DISK {
        v.push((tr("disk.d.model"), String::from(cstr_field(&e.model))));
        v.push((tr("disk.d.bus"), String::from(bus_name(e.bus))));
        v.push((tr("disk.d.capacity"), fill(tr("disk.bytes_sectors"), &[&bytes(size_of(e)), &count(e.sectors)])));
        v.push((tr("disk.d.sector"), fill(tr("disk.n_bytes"), &[&count(e.sector_size as u64)])));
        let scheme = match e.scheme {
            DISK_SCHEME_GPT => "GPT",
            DISK_SCHEME_MBR => "MBR",
            _ => tr("disk.scheme.none"),
        };
        v.push((tr("disk.d.scheme"), String::from(scheme)));
        let n = app.disks.list.iter().filter(|p| parent(p) == name(e) && p.kind == DISK_KIND_PARTITION).count();
        v.push((tr("disk.d.partitions"), count(n as u64)));
        if !has_children(app, e) {
            v.push((tr("disk.d.fs"), String::from(fs_name(e.fs))));
        }
    } else {
        let l = label(e);
        v.push((tr("disk.d.name"), String::from(if l.is_empty() { tr("disk.untitled") } else { l })));
        v.push((tr("disk.d.fs"), String::from(fs_name(e.fs))));
        let tn = cstr_field(&e.type_name);
        if !tn.is_empty() {
            v.push((tr("disk.d.type"), String::from(tn)));
        }
        v.push((tr("disk.d.capacity"), bytes(size_of(e))));
        if e.flags & DISK_F_USAGE != 0 {
            v.push((tr("disk.d.used"), bytes(e.used_bytes)));
            v.push((tr("disk.d.free"), bytes(e.free_bytes)));
        }
        let mp = mounted_on(e);
        v.push((tr("disk.d.mount"), String::from(if mp.is_empty() { tr("disk.not_mounted") } else { mp })));
        v.push((tr("disk.d.parent"), String::from("/dev/") + parent(e)));
    }
    let access = if e.flags & DISK_F_READ_ONLY != 0 {
        tr("disk.access.ro_device")
    } else if is_fat(e.fs) && e.flags & DISK_F_MOUNTED != 0 {
        tr("disk.access.ro_mount")
    } else if e.flags & DISK_F_SYSTEM != 0 {
        tr("disk.access.system")
    } else {
        tr("disk.access.rw")
    };
    v.push((tr("disk.d.access"), String::from(access)));
    v
}

/// Technical facts for the Info sheet.
pub fn info_rows(app: &App) -> Vec<(&'static str, String)> {
    let Some(e) = app.disks.selected().copied() else { return Vec::new() };
    let mut v = detail_rows(app, &e);
    if e.kind != DISK_KIND_DISK {
        v.push((tr("disk.d.start"), count(e.start_lba)));
    }
    v.push((tr("disk.d.sectors"), count(e.sectors)));
    if e.flags & DISK_F_USAGE != 0 && e.total_bytes > 0 {
        v.push((tr("disk.d.fs_capacity"), bytes(e.total_bytes)));
    }
    v
}

// ── Input ───────────────────────────────────────────────────────────────────

pub fn on_hit(app: &mut App, hit: Hit) {
    match hit {
        Hit::Side(i) => {
            if i < app.disks.list.len() {
                app.disks.sel = i;
                app.status.clear();
            }
        }
        Hit::Action(a) => {
            if let Err(why) = action_state(app, a) {
                app.say(String::from(why), true);
                return;
            }
            run_action(app, a);
        }
        _ => {}
    }
}

fn run_action(app: &mut App, a: Act) {
    let Some(e) = app.disks.selected().copied() else {
        if a == Act::Refresh {
            refresh(app);
        }
        return;
    };
    let dev = String::from(name(&e));
    match a {
        Act::Refresh => {
            refresh(app);
            app.say(String::from(tr("disk.refreshed")), false);
        }
        Act::Mount => {
            let r = sys::disk_mount(&dev);
            refresh(app);
            if r == 0 {
                let mp = app.disks.list.iter().find(|x| name(x) == dev).map(|x| String::from(mounted_on(x))).unwrap_or_default();
                app.say(fill(tr("disk.mounted_at"), &[&mp]), false);
            } else {
                app.say(fill(tr("disk.mount_failed"), &[err_text(r)]), true);
            }
        }
        Act::Unmount => {
            let r = sys::disk_unmount(&dev);
            refresh(app);
            if r == 0 {
                app.say(fill(tr("disk.unmounted"), &[&display_name(&e)]), false);
            } else if r == -16 {
                app.say(String::from(tr("disk.unmount_busy")), true);
            } else {
                app.say(fill(tr("disk.unmount_failed"), &[err_text(r)]), true);
            }
        }
        Act::Erase => app.sheet = Sheet::Erase(sheet::EraseSheet::new(&e)),
        Act::Partition => app.sheet = Sheet::Partition(sheet::PartSheet::new(&e)),
        Act::Info => app.sheet = Sheet::Info,
    }
}

pub fn on_key(app: &mut App, k: &sys::KeyEvent) {
    let n = app.disks.list.len();
    if n == 0 {
        return;
    }
    match k.code {
        sys::KEY_UP => app.disks.sel = app.disks.sel.saturating_sub(1),
        sys::KEY_DOWN => app.disks.sel = (app.disks.sel + 1).min(n - 1),
        sys::KEY_HOME => app.disks.sel = 0,
        sys::KEY_END => app.disks.sel = n - 1,
        sys::KEY_ENTER => run_action(app, Act::Info),
        _ => {
            if k.code == sys::KEY_A + (b'R' - b'A') && k.mods & sys::KMOD_CTRL != 0 {
                run_action(app, Act::Refresh);
            }
        }
    }
    keep_visible(app);
}

fn keep_visible(app: &mut App) {
    let mut top = 0;
    for (i, e) in app.disks.list.iter().enumerate() {
        let rh = row_h(e);
        if i == app.disks.sel {
            let view = h() - FOOTER_H - side_top();
            if top < app.disks.scroll {
                app.disks.scroll = top;
            } else if top + rh > app.disks.scroll + view {
                app.disks.scroll = top + rh - view;
            }
            return;
        }
        top += rh;
    }
}

pub fn on_scroll(app: &mut App, delta: i32) {
    let total: i32 = app.disks.list.iter().map(row_h).sum();
    let view = h() - FOOTER_H - side_top();
    app.disks.scroll = (app.disks.scroll - delta * 40).clamp(0, (total - view).max(0));
}

// ── Format jobs ─────────────────────────────────────────────────────────────

/// Start the first format of `queue` (device, label, fs); the rest run after.
pub fn begin_formats(app: &mut App, title: String, mut queue: Vec<(String, String, u32)>) {
    if queue.is_empty() {
        refresh(app);
        app.sheet = Sheet::None;
        return;
    }
    let (dev, lbl, fs) = queue.remove(0);
    let r = sys::disk_format(&dev, &lbl, fs);
    if r < 0 {
        app.sheet = Sheet::None;
        refresh(app);
        app.say(fill(tr("disk.erase_failed"), &[err_text(r)]), true);
        return;
    }
    app.job = Some(JobRun { title, done: 0, total: 1, queue, finished: Vec::new() });
    app.sheet = Sheet::Progress;
}

/// Erase `dev`: a whole disk as GPT + one partition (`gpt`) or as one
/// unpartitioned volume; a partition in place.
pub fn start_erase(app: &mut App, dev: &str, whole: bool, gpt: bool, lbl: &str, fs: u32) {
    let title = fill(tr("disk.erasing"), &[lbl]);
    if whole && gpt {
        let r = sys::disk_partition(dev, &[lbl]);
        if r < 0 {
            app.sheet = Sheet::None;
            refresh(app);
            app.say(fill(tr("disk.partition_failed"), &[err_text(r)]), true);
            return;
        }
        let p1 = String::from(dev) + "p1";
        begin_formats(app, title, alloc::vec![(p1, String::from(lbl), fs)]);
    } else {
        begin_formats(app, title, alloc::vec![(String::from(dev), String::from(lbl), fs)]);
    }
}

/// New GPT with `count` partitions, each formatted as `fs` when `format`.
pub fn start_partition(app: &mut App, dev: &str, count: u8, format: bool, base: &str, fs: u32) {
    let labels: Vec<String> = (1..=count)
        .map(|i| {
            if i == 1 {
                String::from(base)
            } else {
                let mut b = String::from(base);
                b.truncate(9);
                fill("{}_{}", &[b.trim_end(), &alloc::format!("{}", i)])
            }
        })
        .collect();
    let names: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
    let r = sys::disk_partition(dev, &names);
    if r < 0 {
        app.sheet = Sheet::None;
        refresh(app);
        app.say(fill(tr("disk.partition_failed"), &[err_text(r)]), true);
        return;
    }
    if !format {
        app.sheet = Sheet::None;
        refresh(app);
        app.say(fill(tr("disk.partitioned"), &[&crate::count(count as u64)]), false);
        return;
    }
    let queue = labels.iter().enumerate().map(|(i, l)| (alloc::format!("{}p{}", dev, i + 1), l.clone(), fs)).collect();
    begin_formats(app, fill(tr("disk.erasing"), &[dev]), queue);
}

/// One frame of the running format job. True if the screen changed.
pub fn drive_job(app: &mut App) -> bool {
    let deadline = now_ms() + 12;
    let mut info = DiskJobInfo::zeroed();
    loop {
        let r = sys::disk_job(&mut info);
        let Some(job) = app.job.as_mut() else { return false };
        if r == DISK_JOB_RUNNING {
            job.done = info.done_sectors;
            job.total = info.total_sectors.max(1);
            if now_ms() >= deadline {
                return true;
            }
            continue;
        }
        if r == DISK_JOB_DONE && info.error == 0 {
            job.finished.push(String::from(cstr_field(&info.device)));
            if !job.queue.is_empty() {
                let (dev, lbl, fs) = job.queue.remove(0);
                let r2 = sys::disk_format(&dev, &lbl, fs);
                if r2 < 0 {
                    finish_job(app, Some(r2));
                    return true;
                }
                job.done = 0;
                job.total = 1;
                return true;
            }
            finish_job(app, None);
            return true;
        }
        let code = if r == DISK_JOB_DONE { info.error } else if r < 0 { r } else { -5 };
        finish_job(app, Some(code));
        return true;
    }
}

fn finish_job(app: &mut App, err: Option<i64>) {
    let job = app.job.take();
    app.sheet = Sheet::None;
    if let Some(code) = err {
        refresh(app);
        app.say(fill(tr("disk.erase_failed"), &[err_text(code)]), true);
        return;
    }
    // Mount what was just created so it shows up in /Volumes right away.
    let mut mounted = Vec::new();
    if let Some(j) = job {
        for dev in j.finished.iter() {
            if sys::disk_mount(dev) == 0 {
                mounted.push(dev.clone());
            }
        }
    }
    refresh(app);
    let where_ = mounted
        .first()
        .and_then(|d| app.disks.list.iter().find(|e| name(e) == d.as_str()))
        .map(|e| String::from(mounted_on(e)))
        .unwrap_or_default();
    if where_.is_empty() {
        app.say(String::from(tr("disk.erase_done")), false);
    } else {
        app.say(fill(tr("disk.erase_done_at"), &[&where_]), false);
    }
}
