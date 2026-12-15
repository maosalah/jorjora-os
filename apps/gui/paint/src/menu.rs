//! The menu bar (File / Edit / Image / Adjust / View): command list, the
//! drop-down menus and their geometry. Geometry comes from one function used
//! by both the painter and hit-testing, mirrored for right-to-left locales
//! (titles run from the right, a drop-down hangs from its title's right
//! edge, labels sit on the right and shortcuts on the left).

use crate::raster::IRect;
use crate::ui::{self, Pen};
use mikro_gui::i18n::{is_rtl, tr};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    New,
    Open,
    Save,
    SaveAs,
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
    Deselect,
    Crop,
    ResizeImage,
    CanvasSize,
    RotCw,
    RotCcw,
    Rot180,
    FlipH,
    FlipV,
    Invert,
    Grayscale,
    Sepia,
    BrightCon,
    Blur,
    Sharpen,
    ZoomIn,
    ZoomOut,
    ZoomFit,
    Zoom100,
    Grid,
}

#[derive(Clone, Copy)]
pub enum Item {
    Cmd(Cmd, &'static str, &'static str),
    Sep,
}

pub struct Menu {
    pub title: &'static str,
    pub items: &'static [Item],
}

use Item::{Cmd as C, Sep};

pub const MENUS: [Menu; 5] = [
    Menu {
        title: "paint2.menu_file",
        items: &[
            C(Cmd::New, "paint2.m_new", "Ctrl+N"),
            C(Cmd::Open, "paint2.m_open", "Ctrl+O"),
            Sep,
            C(Cmd::Save, "common.save", "Ctrl+S"),
            C(Cmd::SaveAs, "paint2.m_save_as", "Ctrl+Shift+S"),
            Sep,
            C(Cmd::Quit, "paint2.m_quit", "Ctrl+Q"),
        ],
    },
    Menu {
        title: "paint2.menu_edit",
        items: &[
            C(Cmd::Undo, "paint2.m_undo", "Ctrl+Z"),
            C(Cmd::Redo, "paint2.m_redo", "Ctrl+Y"),
            Sep,
            C(Cmd::Cut, "paint2.m_cut", "Ctrl+X"),
            C(Cmd::Copy, "paint2.m_copy", "Ctrl+C"),
            C(Cmd::Paste, "paint2.m_paste", "Ctrl+V"),
            C(Cmd::Delete, "paint2.m_delete", "Del"),
            Sep,
            C(Cmd::SelectAll, "paint2.m_select_all", "Ctrl+A"),
            C(Cmd::Deselect, "paint2.m_deselect", "Ctrl+D"),
            C(Cmd::Crop, "paint2.m_crop", "Ctrl+Shift+X"),
        ],
    },
    Menu {
        title: "paint2.menu_image",
        items: &[
            C(Cmd::ResizeImage, "paint2.m_resize", "Ctrl+R"),
            C(Cmd::CanvasSize, "paint2.m_canvas", "Ctrl+Shift+R"),
            C(Cmd::Crop, "paint2.m_crop", "Ctrl+Shift+X"),
            Sep,
            C(Cmd::RotCw, "paint2.m_rot_cw", "Ctrl+]"),
            C(Cmd::RotCcw, "paint2.m_rot_ccw", "Ctrl+["),
            C(Cmd::Rot180, "paint2.m_rot_180", ""),
            C(Cmd::FlipH, "paint2.m_flip_h", "Ctrl+Shift+H"),
            C(Cmd::FlipV, "paint2.m_flip_v", "Ctrl+Shift+V"),
        ],
    },
    Menu {
        title: "paint2.menu_adjust",
        items: &[
            C(Cmd::Invert, "paint2.m_invert", "Ctrl+I"),
            C(Cmd::Grayscale, "paint2.m_gray", "Ctrl+Shift+U"),
            C(Cmd::Sepia, "paint2.m_sepia", ""),
            Sep,
            C(Cmd::BrightCon, "paint2.m_bc", "Ctrl+B"),
            C(Cmd::Blur, "paint2.m_blur", ""),
            C(Cmd::Sharpen, "paint2.m_sharpen", ""),
        ],
    },
    Menu {
        title: "paint2.menu_view",
        items: &[
            C(Cmd::ZoomIn, "paint2.m_zoom_in", "Ctrl++"),
            C(Cmd::ZoomOut, "paint2.m_zoom_out", "Ctrl+-"),
            C(Cmd::ZoomFit, "paint2.m_zoom_fit", "Ctrl+0"),
            C(Cmd::Zoom100, "paint2.m_zoom_100", "Ctrl+1"),
            Sep,
            C(Cmd::Grid, "paint2.m_grid", "Ctrl+G"),
        ],
    },
];

pub const ITEM_H: i32 = 28;
pub const SEP_H: i32 = 9;
const TITLE_PAD: i32 = 12;

/// Menu-bar title rects (logical), in menu order.
pub fn title_rects(p: &mut Pen, ww: i32) -> [IRect; 5] {
    let mut out = [IRect::EMPTY; 5];
    let mut x = 6;
    for (i, m) in MENUS.iter().enumerate() {
        let w = p.measure(tr(m.title), 13) + 2 * TITLE_PAD;
        out[i] = IRect::new(ui::mx(x, w, ww), 2, w, ui::MENU_H - 4);
        x += w + 2;
    }
    out
}

/// The drop-down card of menu `i` and the rect of each item (None = separator).
pub fn dropdown(p: &mut Pen, i: usize, ww: i32, wh: i32) -> (IRect, alloc::vec::Vec<Option<IRect>>) {
    let t = title_rects(p, ww)[i];
    let m = &MENUS[i];
    let mut w = 180;
    for it in m.items {
        if let C(_, k, sc) = it {
            let sw = if sc.is_empty() { 0 } else { p.measure(sc, 12) + 28 };
            w = w.max(p.measure(tr(k), 13) + sw + 40);
        }
    }
    let h: i32 = m.items.iter().map(|it| if matches!(it, Sep) { SEP_H } else { ITEM_H }).sum::<i32>() + 12;
    let x = if is_rtl() { t.x1() - w } else { t.x };
    let x = x.clamp(4, (ww - w - 4).max(4));
    let y = ui::MENU_H;
    let card = IRect::new(x, y, w, h.min(wh - y - 4));
    let mut items = alloc::vec::Vec::new();
    let mut yy = y + 6;
    for it in m.items {
        match it {
            Sep => {
                items.push(None);
                yy += SEP_H;
            }
            _ => {
                items.push(Some(IRect::new(x + 6, yy, w - 12, ITEM_H)));
                yy += ITEM_H;
            }
        }
    }
    (card, items)
}

/// Paint the open drop-down `i` with `hover` highlighted; `enabled(cmd)` greys
/// out unavailable commands and `checked(cmd)` draws a check mark.
pub fn render_dropdown(p: &mut Pen, i: usize, hover: Option<usize>, ww: i32, wh: i32, enabled: &dyn Fn(Cmd) -> bool, checked: &dyn Fn(Cmd) -> bool) {
    let (card, items) = dropdown(p, i, ww, wh);
    p.c.soft_shadow_round(card.x, card.y, card.w as u32, card.h as u32, 10, 4, 8, 60);
    p.rrect(card.x, card.y, card.w, card.h, 10, ui::POPUP_BG());
    p.c.stroke_round_rect_aa(card.x, card.y, card.w as u32, card.h as u32, 10, ui::DIVIDER());
    let rtl = is_rtl();
    for (k, it) in MENUS[i].items.iter().enumerate() {
        match (it, items[k]) {
            (C(cmd, key, sc), Some(r)) => {
                let en = enabled(*cmd);
                if hover == Some(k) && en {
                    p.rrect(r.x, r.y, r.w, r.h, 6, ui::ACCENT());
                }
                let fg = if hover == Some(k) && en { 0xFFFFFF } else if en { ui::FG() } else { ui::FAINT() };
                let ty = r.y + (r.h - ui::th(13)) / 2;
                let label = tr(key);
                let lw = p.measure(label, 13);
                let lx = if rtl { r.x1() - 26 - lw } else { r.x + 26 };
                p.text(lx, ty, label, fg, 13);
                if checked(*cmd) {
                    let cx = if rtl { r.x1() - 14 } else { r.x + 13 };
                    let cy = r.y + r.h / 2;
                    p.c.stroke_line_aa(cx - 4, cy, cx - 1, cy + 3, 2, fg);
                    p.c.stroke_line_aa(cx - 1, cy + 3, cx + 5, cy - 4, 2, fg);
                }
                if !sc.is_empty() {
                    let sw = p.measure(sc, 12);
                    let sx = if rtl { r.x + 10 } else { r.x1() - 10 - sw };
                    let sfg = if hover == Some(k) && en { 0xE8E8FF } else { ui::FAINT() };
                    p.text(sx, r.y + (r.h - ui::th(12)) / 2, sc, sfg, 12);
                }
            }
            _ => {
                if let Some(Some(prev)) = items.get(k.wrapping_sub(1)) {
                    p.rect(card.x + 12, prev.y1() + SEP_H / 2, card.w - 24, 1, ui::DIVIDER());
                }
            }
        }
    }
}


/// The command of item `k` of menu `i`.
pub fn cmd_of(i: usize, k: usize) -> Option<Cmd> {
    match MENUS.get(i)?.items.get(k)? {
        C(c, _, _) => Some(*c),
        Sep => None,
    }
}
