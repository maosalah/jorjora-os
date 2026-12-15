//! `Terminal` rendering: scrollback/screen cell drawing, the live input
//! line, the settings gear, and the settings overlay panel.

use alloc::string::String;

use crate::i18n::{align_start, is_rtl, tr, trf};
use crate::widget::menu_style;
use crate::widget::DrawCtx;

use super::*;

impl Terminal {
    /// Draw a run of styled cells at (x, y) using PROPORTIONAL text — each glyph
    /// is positioned by its real `advance_f`, not a fixed cell. Groups consecutive
    /// same-style cells into runs: fills any colored background to the run's
    /// measured width, then draws the run text. Overflow past the window is clipped
    /// by the canvas. Returns the x pen after the last glyph.
    pub(super) fn draw_cells(&self, ctx: &mut DrawCtx, x: i32, y: i32, cells: &[Cell]) -> i32 {
        let th = self.theme();
        let px = self.text_px;
        let lh = self.line_h;
        let mut pen = x;
        let mut i = 0usize;
        let mut run = String::new();
        while i < cells.len() {
            let st = cells[i].style;
            run.clear();
            while i < cells.len() && cells[i].style == st {
                run.push(cells[i].ch);
                i += 1;
            }
            // The transcript is left-to-right: a run with no letters (box
            // drawing, arrows, digits) would otherwise take the RTL locale's
            // paragraph direction and come out reversed. LRM is zero-width.
            if !run.is_ascii() && !run.chars().any(char::is_alphabetic) {
                run.insert(0, '\u{200E}');
            }
            let (fg, bg) = th.resolve(st);
            let w = ctx.canvas.measure_text_px(&run, px);
            if bg != th.bg {
                ctx.canvas.fill_rect(pen, y, w as u32, lh, bg);
            }
            ctx.canvas.draw_text_px(pen, y, &run, fg, px);
            pen += w;
        }
        pen
    }

    pub(super) fn draw_scrollback(&mut self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let b = self.bounds;
        let lh = self.line_h as i32;
        let rows = self.visible_rows();

        let total = self.lines.len() + 1;
        let bottom = total.saturating_sub(self.scroll);
        let start = bottom.saturating_sub(rows);

        let mut y = self.content_top() + PAD;
        for idx in start..bottom {
            // Selection highlight (visible rows only) under the row's glyphs.
            self.draw_row_selection(ctx, idx, b.x + PAD, y);
            if idx < self.lines.len() {
                let line = &self.lines[idx];
                self.draw_cells(ctx, b.x + PAD, y, line);
            } else {
                self.draw_live_line(ctx, b.x + PAD, y);
            }
            y += lh;
        }

        if self.scroll > 0 {
            let hint = tr("term.scrolled");
            let w = ctx.canvas.measure_text_px(hint, self.text_px);
            let hx = b.x + b.w as i32 - PAD - w;
            ctx.canvas.draw_text_px(hx, self.content_top() + PAD, hint, th.dim, self.text_px);
        }
    }

    pub(super) fn draw_screen(&self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let Some(scr) = self.screen.as_ref() else { return };
        // Fit 80×25 into the window (below the menu bar), never larger than the
        // cell — laid out by `screen_geom` (computed in `draw`).
        let (gx, gy, cw, ch) = self.scr_geom;
        let sel = self.active_sel().filter(|s| s.screen);
        let sel_bg = self.sel_color();
        let mut run = String::new();
        for r in 0..GRID_ROWS {
            let y = gy + r as i32 * ch;
            let row = &scr.cells[r * GRID_COLS..(r + 1) * GRID_COLS];
            for (col, cell) in row.iter().enumerate() {
                let (_, mut bg) = th.resolve(cell.style);
                if let Some(s) = sel.as_ref() {
                    if self.screen_cell_selected(s, r, col) {
                        bg = sel_bg;
                    }
                }
                if bg != th.bg {
                    ctx.canvas.fill_rect(gx + col as i32 * cw, y, cw as u32, ch as u32, bg);
                }
            }
            // Glyphs go in same-colour runs (one char per cell; spaces join any
            // run) so the canvas can shape Arabic across cells.
            let mut start = 0usize;
            let mut run_fg = None;
            run.clear();
            for (col, cell) in row.iter().enumerate() {
                if cell.ch == ' ' {
                    if run_fg.is_some() {
                        run.push(' ');
                    }
                    continue;
                }
                let fg = th.resolve(cell.style).0;
                if run_fg != Some(fg) {
                    if let Some(f) = run_fg {
                        ctx.canvas.draw_text_mono(gx + start as i32 * cw, y, run.trim_end(), f, cw as u32, ch as u32);
                    }
                    run.clear();
                    run_fg = Some(fg);
                    start = col;
                }
                run.push(cell.ch);
            }
            if let Some(f) = run_fg {
                ctx.canvas.draw_text_mono(gx + start as i32 * cw, y, run.trim_end(), f, cw as u32, ch as u32);
            }
        }
        let cxp = gx + scr.col as i32 * cw;
        let cyp = gy + scr.row as i32 * ch;
        ctx.canvas.fill_rect(cxp, cyp + ch - 2, cw as u32, 2, th.cursor);
    }

    pub(super) fn draw_live_line(&self, ctx: &mut DrawCtx, x: i32, y: i32) {
        let th = self.theme();
        let px = self.text_px;
        let lh = self.line_h;
        if self.running.is_some() {
            if self.pending.is_empty() {
                let pid = self.running.as_ref().map(|c| c.pid).unwrap_or(0);
                let msg = trf("term.running", &alloc::format!("{}", pid));
                ctx.canvas.draw_text_px(x, y, &msg, th.run, px);
            } else {
                let line = &self.pending;
                self.draw_cells(ctx, x, y, line);
            }
            return;
        }

        // Interactive kernel-shell sub-flow (a password prompt): the live line is
        // the shell's own captured prompt + masked `*` input held in `pending`, with
        // a block caret at the end — the terminal's `$` input editor is suspended.
        if self.shell_await {
            let pen = self.draw_cells(ctx, x, y, &self.pending);
            ctx.canvas.fill_rect(pen + 1, y, (px / 2).max(4), lh, th.cursor);
            return;
        }

        // Idle: "$ " prompt + input + caret. The input is drawn in two pieces
        // split at the caret, and the caret goes exactly where the second piece
        // starts — so it can never drift from the glyphs (a separately measured
        // width rounds differently from the drawn one, worst at 2x scale).
        let pw = ctx.canvas.draw_text_px(x, y, "$ ", th.prompt, px);
        let cur = self.cursor.min(self.input.len());
        let (head, tail) = self.input.split_at(cur);
        let cx = x + pw + ctx.canvas.draw_text_px(x + pw, y, head, th.fg, px);
        ctx.canvas.draw_text_px(cx, y, tail, th.fg, px);
        let under = tail.chars().next();
        let mut b4 = [0u8; 4];
        let glyph_w = match under {
            Some(c) => ctx.canvas.measure_text_px(c.encode_utf8(&mut b4), px).max(2),
            None => (px / 2).max(2) as i32,
        };
        if self.caret_hidden() {
            return;
        }
        // Cursor style: block fills the glyph cell (with the glyph redrawn in the
        // background colour so it stays readable), underline a bottom bar, bar a
        // thin vertical stroke at the insertion point (see settings::CURSOR_*).
        match self.cursor_style {
            1 => ctx.canvas.fill_rect(cx, y + lh as i32 - 3, glyph_w as u32, 2, th.cursor),
            2 => ctx.canvas.fill_rect(cx, y + 1, 2, lh - 3, th.cursor),
            _ => {
                ctx.canvas.fill_rect(cx, y, glyph_w as u32, lh - 2, th.cursor);
                if let Some(c) = under {
                    ctx.canvas.draw_text_px(cx, y, c.encode_utf8(&mut b4), th.bg, px);
                }
            }
        }
    }

    /// Draw the right-hand scrollbar (a faint track + a position/size thumb). Only
    /// shown when the scrollback overflows; the thumb brightens while dragging.
    pub(super) fn draw_scrollbar(&self, ctx: &mut DrawCtx) {
        let Some(track) = self.scrollbar_track() else { return };
        let th = self.theme();
        let r = track.w / 2;
        ctx.canvas.fill_round_rect_aa(track.x, track.y, track.w, track.h, r, th.panel);
        let thumb = self.scrollbar_thumb(track);
        let col = if self.sb_drag.is_some() { th.accent } else { th.dim };
        ctx.canvas.fill_round_rect_aa(thumb.x, thumb.y, thumb.w, thumb.h, thumb.w / 2, col);
    }

    /// Draw the menu bar across the top of the window (Shell/Edit/View/Window/Help).
    /// Titles use the system menu-bar look: a soft pill behind the open
    /// (or hovered, while a menu is open) title, the label in the bar's text
    /// colour — no accent fill.
    pub(super) fn draw_menubar(&self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let b = self.bounds;
        // Bar background + a hairline separator under it.
        ctx.canvas.fill_rect(b.x, b.y, b.w, MENU_H as u32, th.panel);
        ctx.canvas.fill_rect(b.x, b.y + MENU_H - 1, b.w, 1, crate::design::mix(th.panel, th.fg, 24));
        for (i, title) in MENU_TITLES.iter().enumerate() {
            let r = self.menu_title_rect(i);
            let open = self.menu_open == i as i32;
            menu_style::draw_bar_title(ctx.canvas, r, tr(*title), 14, th.fg, open, false);
        }
    }

    /// Draw the open dropdown card for `menu` — the system menu card
    /// (`widget::menu_style`): frosted card, soft shadow, hover pill, the
    /// shortcut column on the trailing side; colours follow the system
    /// appearance, not the terminal colour theme.
    pub(super) fn draw_dropdown(&self, ctx: &mut DrawCtx, menu: usize) {
        let card = self.menu_card_rect(menu);
        let rows = menu_style_rows(menu);
        let pal = menu_style::MenuPalette::system(crate::apptheme::dark());
        menu_style::draw(ctx.canvas, card, &rows, self.menu_hover, &pal);
    }

    /// Draw the top-right gear/"tune" button.
    pub(super) fn draw_gear(&self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let g = self.gear_rect();
        // Same soft pill as an open menu title (no accent fill).
        if self.settings_open {
            ctx.canvas.fill_round_rect_blend(g.x, g.y, g.w, g.h, 6, 0x2400_0000 | (th.fg & 0xFF_FFFF));
        }
        // Three slider rows (a "tune" icon), each with a knob at a different x.
        let col = th.fg;
        let cx = g.x + 5;
        let cw = g.w as i32 - 10;
        for (i, knob) in [cw / 3, cw * 2 / 3, cw / 2].iter().enumerate() {
            let ly = g.y + 7 + i as i32 * 5;
            ctx.canvas.fill_rect(cx, ly, cw as u32, 1, col);
            ctx.canvas.fill_circle(cx + knob, ly, 2, col);
        }
    }

    pub(super) fn draw_settings(&mut self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let l = self.settings_layout();
        let p = l.panel;
        let b = self.bounds;
        // Dim the terminal behind the sheet.
        ctx.canvas.fill_rect_alpha(b.x, b.y, b.w, b.h, 0x70_000000);
        ctx.canvas.soft_shadow_round(p.x, p.y, p.w, p.h, 16, 8, 22, 0x58);
        ctx.canvas.fill_round_rect_aa(p.x, p.y, p.w, p.h, 16, th.panel);
        ctx.canvas.stroke_round_rect_aa(p.x, p.y, p.w, p.h, 16, crate::design::mix(th.panel, th.fg, 28));
        let pad = 18;
        let pw = p.w as i32;
        // Text at the sheet's leading edge (right-aligned in RTL).
        let lead = |ctx: &mut DrawCtx, y: i32, text: &str, fg: u32, px: u32| {
            let w = ctx.canvas.measure_text_px(text, px);
            ctx.canvas.draw_text_px(align_start(p.x, pw, w, pad), y, text, fg, px);
        };
        lead(ctx, p.y + 15, tr("term.prefs.title"), th.fg, 17);
        // Close ×.
        let c = l.close;
        let (cx, cy) = (c.x + c.w as i32 / 2, c.y + c.h as i32 / 2);
        ctx.canvas.stroke_line_aa(cx - 5, cy - 5, cx + 5, cy + 5, 2, th.dim);
        ctx.canvas.stroke_line_aa(cx + 5, cy - 5, cx - 5, cy + 5, 2, th.dim);

        // Theme cards: Auto (half light / half dark) + one per theme.
        lead(ctx, l.themes[0].y - 22, tr("term.prefs.theme"), th.dim, 12);
        for (i, r) in l.themes.iter().enumerate() {
            let sel = if i == 0 { self.theme_auto } else { !self.theme_auto && self.theme_idx == i - 1 };
            if sel {
                ctx.canvas.fill_round_rect_aa(r.x - 2, r.y - 2, r.w + 4, r.h + 4, 9, th.accent);
            }
            if i == 0 {
                let (d, lt) = (&THEMES[0], &THEMES[1]);
                ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 7, lt.bg);
                ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w / 2 + 4, r.h, 7, d.bg);
                ctx.canvas.fill_rect(r.x + r.w as i32 / 2, r.y, 4, r.h, d.bg);
                ctx.canvas.fill_rect(r.x + 6, r.y + 10, 10, 3, d.fg);
                ctx.canvas.fill_rect(r.x + r.w as i32 / 2 + 8, r.y + 10, 10, 3, lt.fg);
            } else {
                let t = &THEMES[i - 1];
                ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 7, t.bg);
                ctx.canvas.fill_rect(r.x + 7, r.y + 10, 8, 3, t.prompt);
                ctx.canvas.fill_rect(r.x + 18, r.y + 10, 16, 3, t.fg);
                ctx.canvas.fill_rect(r.x + 7, r.y + 19, 22, 3, t.fg);
                ctx.canvas.fill_rect(r.x + 7, r.y + 28, 6, 3, t.cursor);
            }
            let name = tr(if i == 0 { "term.prefs.auto" } else { THEMES[i - 1].label });
            let w = ctx.canvas.measure_text_px(name, 11);
            ctx.canvas.draw_text_px(r.x + (r.w as i32 - w) / 2, r.y + r.h as i32 + 5, name, if sel { th.fg } else { th.dim }, 11);
        }

        // Label | segmented-control rows.
        let row = |ctx: &mut DrawCtx, rects: &[Rect], title: &str, labels: &[&str], cur: usize| {
            let Some(first) = rects.first() else { return };
            lead(ctx, first.y + (first.h as i32 - 13) / 2, title, th.fg, 13);
            // One track behind the cells, the selected cell raised in the accent.
            // (Cells run right to left in RTL, so take the outer extent.)
            let x0 = rects.iter().map(|r| r.x).min().unwrap_or(first.x);
            let x1 = rects.iter().map(|r| r.x + r.w as i32).max().unwrap_or(first.x);
            let track = Rect::new(x0 - 3, first.y - 3, (x1 - x0 + 6) as u32, first.h + 6);
            ctx.canvas.fill_round_rect_aa(track.x, track.y, track.w, track.h, 10, th.bg);
            for (i, r) in rects.iter().enumerate() {
                let sel = i == cur;
                if sel {
                    ctx.canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 8, th.accent);
                }
                let w = ctx.canvas.measure_text_px(labels[i], 12);
                let fg = if sel { th.bg } else { th.fg };
                ctx.canvas.draw_text_px(r.x + (r.w as i32 - w) / 2, r.y + (r.h as i32 - 12) / 2, labels[i], fg, 12);
            }
        };
        let fonts = FONT_LABELS.map(tr);
        let sizes = SIZE_NAMES.map(tr);
        let cursors = ["term.cursor.block", "term.cursor.underline", "term.cursor.bar"].map(tr);
        let opacity = opacity_labels();
        let opacity: alloc::vec::Vec<&str> = opacity.iter().map(|s| s.as_str()).collect();
        row(ctx, &l.fonts, tr("term.prefs.font"), &fonts, self.font_idx);
        row(ctx, &l.sizes, tr("term.prefs.text_size"), &sizes, self.size_idx);
        row(ctx, &l.cursors, tr("term.prefs.cursor"), &cursors, (self.cursor_style as usize).min(2));
        row(ctx, &l.opacity, tr("term.prefs.background"), &opacity, self.opacity_idx);

        // Blink switch (the "on" knob sits at the trailing end: left in RTL).
        let s = l.blink;
        lead(ctx, s.y + (s.h as i32 - 13) / 2, tr("term.prefs.blink"), th.fg, 13);
        ctx.canvas.fill_round_rect_aa(s.x, s.y, s.w, s.h, s.h / 2, if self.cursor_blink { th.accent } else { th.dim });
        let kx = if self.cursor_blink != is_rtl() { s.x + s.w as i32 - s.h as i32 + 3 } else { s.x + 3 };
        ctx.canvas.fill_circle_aa(kx + (s.h as i32 - 6) / 2, s.y + s.h as i32 / 2, (s.h - 6) / 2, 0xFFFFFF);
        lead(ctx, p.y + p.h as i32 - 26, tr("term.prefs.footer"), th.dim, 11);
    }
}

/// Displayed Background-opacity choices: "Opaque", then each level of
/// `settings::OPACITY_ALPHA` as a localized percentage.
fn opacity_labels() -> alloc::vec::Vec<String> {
    let f = crate::i18n::fmt();
    crate::settings::OPACITY_ALPHA
        .iter()
        .map(|&a| if a == 255 { String::from(tr("term.opacity.opaque")) } else { f.percent((a as i64 * 100 + 127) / 255) })
        .collect()
}
