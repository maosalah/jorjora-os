#!/usr/bin/env python3
"""Generate the MikroOS sample PDF (a short user guide) used by Preview.

Writes apps/gui/assets/docs/MikroOS-Guide.pdf (installed to
/etc/system/assets/docs/MikroOS-Guide.pdf). Dependency-free: the PDF is
assembled by hand with the standard 14 fonts (Helvetica, Helvetica-Bold,
Courier, Times-Italic; WinAnsiEncoding, so the text is extractable), vector
graphics, a Flate-compressed RGB image and a document information dictionary.
The content is original, so the file carries no third-party licence.

Usage: scripts/gen-sample-pdf.py [output.pdf]
"""
import os
import sys
import zlib

W, H = 612, 792  # US Letter, points
MARGIN = 64

# Approximate Helvetica advance widths (1/1000 em) for line breaking only;
# the viewer uses the real font metrics.
_NARROW = set("iljtfI.,;:'!|()[] ")
_WIDE = set("mwMW@%")


def text_width(s, size, bold=False):
    w = 0
    for c in s:
        if c in _NARROW:
            w += 278
        elif c in _WIDE:
            w += 833
        elif c.isupper() or c.isdigit():
            w += 667 if c.isupper() else 556
        else:
            w += 556
    if bold:
        w *= 1.06
    return w * size / 1000.0


def esc(s):
    b = s.encode("cp1252")
    out = bytearray()
    for ch in b:
        if ch in (0x28, 0x29, 0x5C):
            out += b"\\" + bytes([ch])
        elif ch < 32 or ch > 126:
            out += b"\\%03o" % ch
        else:
            out.append(ch)
    return out.decode("latin-1")


class Page:
    def __init__(self, number):
        self.ops = []
        self.y = H - MARGIN
        self.number = number
        self.images = {}

    def text(self, x, y, s, font="F1", size=11, color=(0.11, 0.13, 0.19)):
        self.ops.append("BT %.3f %.3f %.3f rg /%s %g Tf %.2f %.2f Td (%s) Tj ET"
                        % (color + (font, size, x, y, esc(s))))

    def rect(self, x, y, w, h, color, stroke=None):
        self.ops.append("%.3f %.3f %.3f rg %.2f %.2f %.2f %.2f re f" % (color + (x, y, w, h)))
        if stroke:
            self.ops.append("%.3f %.3f %.3f RG 0.8 w %.2f %.2f %.2f %.2f re S" % (stroke + (x, y, w, h)))

    def line(self, x0, y0, x1, y1, color=(0.8, 0.82, 0.86), width=0.8):
        self.ops.append("%.3f %.3f %.3f RG %g w %.2f %.2f m %.2f %.2f l S" % (color + (width, x0, y0, x1, y1)))

    def heading(self, s, size=18):
        self.y -= size * 0.6
        self.text(MARGIN, self.y - size, s, "F2", size, (0.12, 0.33, 0.78))
        self.y -= size + 10

    def para(self, s, size=11, font="F1", indent=0, gap=8):
        maxw = W - 2 * MARGIN - indent
        words = s.split()
        line = ""
        lines = []
        for wd in words:
            cand = (line + " " + wd).strip()
            if text_width(cand, size, font == "F2") > maxw and line:
                lines.append(line)
                line = wd
            else:
                line = cand
        if line:
            lines.append(line)
        lead = size * 1.45
        for ln in lines:
            self.text(MARGIN + indent, self.y - size, ln, font, size)
            self.y -= lead
        self.y -= gap

    def bullet(self, s, size=11):
        self.rect(MARGIN + 4, self.y - size * 0.78, 4, 4, (0.12, 0.33, 0.78))
        self.para(s, size, indent=16, gap=3)

    def footer(self, total):
        self.line(MARGIN, 48, W - MARGIN, 48)
        self.text(MARGIN, 34, "MikroOS User Guide", "F1", 9, (0.45, 0.48, 0.55))
        s = "Page %d of %d" % (self.number, total)
        self.text(W - MARGIN - text_width(s, 9), 34, s, "F1", 9, (0.45, 0.48, 0.55))


def gradient_image(w, h):
    rows = bytearray()
    for y in range(h):
        for x in range(w):
            t = x / (w - 1)
            u = y / (h - 1)
            r = int(30 + 200 * t)
            g = int(90 + 120 * (1 - u))
            b = int(200 - 120 * t * u)
            rows += bytes((r, g, b))
    return bytes(rows)


def build():
    pages = []

    # ── Page 1: title ────────────────────────────────────────────────────
    p = Page(1)
    p.rect(0, H - 250, W, 250, (0.12, 0.33, 0.78))
    p.rect(0, H - 262, W, 12, (0.36, 0.62, 0.98))
    p.text(MARGIN, H - 140, "MikroOS", "F2", 44, (1, 1, 1))
    p.text(MARGIN, H - 180, "User Guide", "F1", 26, (0.88, 0.92, 1))
    p.text(MARGIN, H - 215, "A small operating system written in Rust", "F4", 14, (0.85, 0.9, 1))
    p.y = H - 300
    p.heading("Welcome")
    p.para("MikroOS is a hobby operating system for x86_64 computers. It boots into a "
           "graphical desktop with a dock, a launcher, windows you can move, resize and "
           "snap, and a set of everyday applications: Files, Terminal, Settings, Notes, "
           "Calendar, Reminders, Photos, Paint, Notepad, Preview and more.")
    p.para("This guide is itself a PDF document. Open it in Preview to try the PDF "
           "features: page thumbnails, zoom, rotation, continuous scrolling, text "
           "selection and copy, and Find.")
    p.heading("What is inside", 14)
    for b in ["A preemptive multitasking kernel with SMP support, per-task FPU/SSE state "
              "and strict W^X memory protection.",
              "A Ring-3 window server (compositor) with a shared-memory surface per window.",
              "A toolkit with buttons, menus, text fields, lists and a file dialog, "
              "localized in English, French and Arabic (right-to-left).",
              "Signed executables, users and accounts, and a sandbox for applications."]:
        p.bullet(b)
    pages.append(p)

    # ── Page 2: the desktop + a diagram ──────────────────────────────────
    p = Page(2)
    p.heading("The desktop")
    p.para("After logging in at the greeter you arrive at the desktop. The menu bar at "
           "the top shows the active application, the clock and the status icons. The "
           "dock at the bottom starts applications; the desktop switcher sits at its "
           "centre.")
    # Diagram: screen with a menu bar, two windows and a dock.
    x0, y0, dw, dh = MARGIN + 30, p.y - 230, W - 2 * MARGIN - 60, 210
    p.rect(x0, y0, dw, dh, (0.93, 0.95, 0.98), (0.55, 0.6, 0.7))
    p.rect(x0, y0 + dh - 16, dw, 16, (0.2, 0.22, 0.3))
    p.text(x0 + 8, y0 + dh - 12, "Menu bar", "F1", 8, (1, 1, 1))
    p.rect(x0 + 30, y0 + 70, 170, 100, (1, 1, 1), (0.6, 0.64, 0.72))
    p.rect(x0 + 30, y0 + 150, 170, 20, (0.85, 0.88, 0.93))
    p.text(x0 + 40, y0 + 156, "Files", "F2", 9)
    p.rect(x0 + 230, y0 + 50, 190, 110, (1, 1, 1), (0.6, 0.64, 0.72))
    p.rect(x0 + 230, y0 + 140, 190, 20, (0.85, 0.88, 0.93))
    p.text(x0 + 240, y0 + 146, "Preview", "F2", 9)
    p.rect(x0 + dw / 2 - 110, y0 + 8, 220, 26, (0.2, 0.22, 0.3))
    for i in range(7):
        p.rect(x0 + dw / 2 - 100 + i * 30, y0 + 13, 18, 16, (0.36 + i * 0.07, 0.62, 0.98 - i * 0.08))
    p.text(x0 + dw / 2 - 12, y0 - 14, "Dock", "F1", 9, (0.4, 0.43, 0.5))
    p.y = y0 - 34
    p.heading("Keyboard shortcuts", 14)
    rows = [("Super", "Open the launcher"),
            ("Alt+Tab", "Switch between windows"),
            ("Alt+F4", "Close the active window"),
            ("Ctrl+C / Ctrl+V", "Copy and paste"),
            ("Print Screen", "Take a screenshot")]
    tx, tw, rh = MARGIN, W - 2 * MARGIN, 22
    p.rect(tx, p.y - rh, tw, rh, (0.9, 0.93, 0.98))
    p.text(tx + 10, p.y - 15, "Shortcut", "F2", 10)
    p.text(tx + 180, p.y - 15, "Action", "F2", 10)
    p.y -= rh
    for k, a in rows:
        p.line(tx, p.y, tx + tw, p.y)
        p.text(tx + 10, p.y - 15, k, "F3", 10)
        p.text(tx + 180, p.y - 15, a, "F1", 10)
        p.y -= rh
    p.line(tx, p.y, tx + tw, p.y)
    pages.append(p)

    # ── Page 3: Preview ──────────────────────────────────────────────────
    p = Page(3)
    p.heading("Viewing documents with Preview")
    p.para("Preview opens pictures (PNG, JPEG, GIF, BMP, ICO, SVG) and PDF documents. "
           "Double-click a file in Files, drop it on the Preview window, or use "
           "Open (Ctrl+O).")
    for b in ["Page Up / Page Down or the arrow keys move between pages; type a page "
              "number in the toolbar field to jump to it.",
              "Zoom with + and -, Ctrl + mouse wheel, or choose Fit Width / Fit Page.",
              "Drag over text to select it; Ctrl+A selects the whole page and Ctrl+C "
              "copies the selection to the clipboard.",
              "Ctrl+F finds text in the document; Enter jumps to the next match.",
              "R rotates the pages; the thumbnails on the side show every page."]:
        p.bullet(b)
    p.y -= 6
    p.heading("A picture", 14)
    iw, ih = 160, 90
    p.ops.append("q %d 0 0 %d %d %d cm /Im1 Do Q" % (iw * 2, ih * 2, MARGIN, p.y - ih * 2))
    p.images["Im1"] = (iw, ih)
    p.text(MARGIN + iw * 2 + 16, p.y - 20, "An RGB image, Flate-compressed,", "F1", 10)
    p.text(MARGIN + iw * 2 + 16, p.y - 34, "drawn at twice its pixel size.", "F1", 10)
    p.y -= ih * 2 + 20
    p.heading("Langues", 14)
    p.para("Le système est traduit en français : les menus, les boîtes de dialogue et "
           "les messages s'affichent dans la langue choisie dans Réglages.")
    pages.append(p)

    # ── Page 4: technical notes ──────────────────────────────────────────
    p = Page(4)
    p.heading("Technical notes")
    p.para("Applications are static ELF programs running in Ring 3. Most are built for "
           "a soft-float target; Preview is built for a hard-float (SSE2) target because "
           "PDF rasterization is floating-point heavy. The kernel saves and restores "
           "the SSE registers of every task on each context switch.")
    p.para("The PDF engine is hayro, a pure-Rust PDF interpreter and rasterizer, "
           "adapted to run without the Rust standard library.")
    p.heading("Example", 14)
    code = ["$ ls /Applications",
            "calculator  calendar  filemanager  notepad",
            "paint       photos    preview      terminal",
            "$ preview /etc/system/assets/docs/MikroOS-Guide.pdf"]
    bh = len(code) * 15 + 16
    p.rect(MARGIN, p.y - bh, W - 2 * MARGIN, bh, (0.12, 0.13, 0.17))
    yy = p.y - 20
    for c in code:
        p.text(MARGIN + 12, yy, c, "F3", 10, (0.75, 0.95, 0.75))
        yy -= 15
    p.y -= bh + 16
    p.para("Thank you for trying MikroOS.", 12, "F4")
    pages.append(p)

    return pages


def write_pdf(pages, path):
    objs = []

    def add(body):
        objs.append(body)
        return len(objs)

    fonts = {"F1": "Helvetica", "F2": "Helvetica-Bold", "F3": "Courier", "F4": "Times-Italic"}
    font_ids = {k: add(("<< /Type /Font /Subtype /Type1 /BaseFont /%s "
                        "/Encoding /WinAnsiEncoding >>" % v).encode()) for k, v in fonts.items()}
    iw, ih = 160, 90
    raw = zlib.compress(gradient_image(iw, ih), 9)
    img_id = add(b"<< /Type /XObject /Subtype /Image /Width %d /Height %d /ColorSpace /DeviceRGB "
                 b"/BitsPerComponent 8 /Filter /FlateDecode /Length %d >>\nstream\n" % (iw, ih, len(raw))
                 + raw + b"\nendstream")
    font_res = " ".join("/%s %d 0 R" % (k, i) for k, i in font_ids.items())
    pages_id_placeholder = len(objs) + 1 + 2 * len(pages)
    page_ids = []
    for pg in pages:
        pg.footer(len(pages))
        content = zlib.compress("\n".join(pg.ops).encode("latin-1"), 9)
        cid = add(b"<< /Length %d /Filter /FlateDecode >>\nstream\n" % len(content) + content + b"\nendstream")
        xo = " /XObject << /Im1 %d 0 R >>" % img_id if pg.images else ""
        pid = add(("<< /Type /Page /Parent %d 0 R /MediaBox [0 0 %d %d] /Contents %d 0 R "
                   "/Resources << /Font << %s >>%s >> >>"
                   % (pages_id_placeholder, W, H, cid, font_res, xo)).encode())
        page_ids.append(pid)
    pages_id = add(("<< /Type /Pages /Count %d /Kids [%s] >>"
                    % (len(page_ids), " ".join("%d 0 R" % i for i in page_ids))).encode())
    assert pages_id == pages_id_placeholder
    catalog = add(("<< /Type /Catalog /Pages %d 0 R >>" % pages_id).encode())
    info = add(b"<< /Title (MikroOS User Guide) /Author (The MikroOS project) "
               b"/Subject (Getting started with MikroOS) /Creator (scripts/gen-sample-pdf.py) "
               b"/Producer (MikroOS) /CreationDate (D:20261016120000Z) >>")

    out = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for i, body in enumerate(objs, 1):
        offsets.append(len(out))
        out += b"%d 0 obj\n" % i + body + b"\nendobj\n"
    xref = len(out)
    out += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objs) + 1)
    for off in offsets:
        out += b"%010d 00000 n \n" % off
    out += b"trailer\n<< /Size %d /Root %d 0 R /Info %d 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (
        len(objs) + 1, catalog, info, xref)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(out)


if __name__ == "__main__":
    here = os.path.dirname(os.path.abspath(__file__))
    dst = sys.argv[1] if len(sys.argv) > 1 else os.path.join(
        here, "..", "apps", "gui", "assets", "docs", "MikroOS-Guide.pdf")
    write_pdf(build(), dst)
    print("wrote", os.path.normpath(dst))
