//! PS/2 mouse driver (IRQ12) with a software cursor.
//!
//! Reads 3-byte PS/2 packets, tracks the cursor position and button state, and
//! renders an arrow cursor directly onto the linear framebuffer using a
//! save-under scheme (the pixels beneath the cursor are saved and restored on
//! each move, so the cursor floats over whatever the compositor drew without
//! requiring a full recomposite).

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;

use crate::drivers::framebuffer as fb;
use crate::drivers::keyboard;

// ── 8042 controller ports ───────────────────────────────────────────────────
const PS2_DATA: u16 = 0x60;
const PS2_CMD: u16 = 0x64; // write = command, read = status

// ── Public cursor/button state (polled by userspace via a syscall) ──────────
static CURSOR_X: AtomicI32 = AtomicI32::new(0);
static CURSOR_Y: AtomicI32 = AtomicI32::new(0);
static BUTTONS: AtomicU8 = AtomicU8::new(0); // bit0 left, bit1 right, bit2 middle
/// Accumulated scroll-wheel delta (+ = up / away from user), consumed by polling.
static WHEEL: AtomicI32 = AtomicI32::new(0);
/// Cursor speed as a percentage (100 = raw 1:1 hardware deltas, as before this
/// setting existed). Applied to each packet's dx/dy before it moves the cursor.
static SPEED_PCT: AtomicI32 = AtomicI32::new(100);
const SPEED_MIN: i32 = 25;
const SPEED_MAX: i32 = 400;

/// Set the cursor speed multiplier, 25..400 (%). Out-of-range values clamp.
pub fn set_speed(percent: i32) {
    SPEED_PCT.store(percent.clamp(SPEED_MIN, SPEED_MAX), Ordering::Relaxed);
}
pub fn speed() -> i32 {
    SPEED_PCT.load(Ordering::Relaxed)
}

/// Left-handed mode: swap the primary/secondary buttons.
static SWAP_BUTTONS: AtomicBool = AtomicBool::new(false);
/// Hold Ctrl and left-click to act as a right-click (common on trackpads).
static CTRL_CLICK_RIGHT: AtomicBool = AtomicBool::new(false);

pub fn set_swap_buttons(swap: bool) {
    SWAP_BUTTONS.store(swap, Ordering::Relaxed);
}
pub fn set_ctrl_click_right(enabled: bool) {
    CTRL_CLICK_RIGHT.store(enabled, Ordering::Relaxed);
}

/// Scroll-wheel speed as a percentage (100 = raw hardware delta) and
/// direction (true = "natural"/reversed, Mac-style).
static SCROLL_PCT: AtomicI32 = AtomicI32::new(100);
static SCROLL_NATURAL: AtomicBool = AtomicBool::new(false);
const SCROLL_MIN: i32 = 25;
const SCROLL_MAX: i32 = 400;

pub fn set_scroll_speed(percent: i32) {
    SCROLL_PCT.store(percent.clamp(SCROLL_MIN, SCROLL_MAX), Ordering::Relaxed);
}
pub fn set_scroll_natural(natural: bool) {
    SCROLL_NATURAL.store(natural, Ordering::Relaxed);
}

/// True once the IntelliMouse 4-byte (scroll-wheel) protocol is enabled.
static WHEEL_MODE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Read and clear the accumulated scroll-wheel delta (consumed once per poll).
pub fn take_wheel() -> i32 {
    WHEEL.swap(0, Ordering::Relaxed)
}
/// Once a userspace compositor presents a frame it owns the display and
/// composites its own cursor; the kernel then stops drawing the arrow overlay
/// (otherwise the save-under fights the compositor's full-screen redraws).
static GFX_OWNED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn cursor_x() -> i32 {
    CURSOR_X.load(Ordering::Relaxed)
}
pub fn cursor_y() -> i32 {
    CURSOR_Y.load(Ordering::Relaxed)
}
pub fn buttons() -> u8 {
    BUTTONS.load(Ordering::Relaxed)
}

/// Button DOWN / UP edges since the last `take_button_edges` (bit0 left, bit1
/// right, bit2 middle). The compositor polls the level state once per frame,
/// so a click whose press and release both land between two polls used to be
/// invisible; latching the edges here makes every click observable.
static PRESSED_EDGES: AtomicU8 = AtomicU8::new(0);
static RELEASED_EDGES: AtomicU8 = AtomicU8::new(0);

/// Publish a new button level state, latching the edges it implies.
fn publish_buttons(new: u8) {
    let old = BUTTONS.swap(new, Ordering::AcqRel);
    let down = new & !old;
    let up = old & !new;
    if down != 0 {
        PRESSED_EDGES.fetch_or(down, Ordering::AcqRel);
    }
    if up != 0 {
        RELEASED_EDGES.fetch_or(up, Ordering::AcqRel);
    }
}

/// Read and clear the latched `(pressed, released)` edge masks.
pub fn take_button_edges() -> (u8, u8) {
    (PRESSED_EDGES.swap(0, Ordering::AcqRel), RELEASED_EDGES.swap(0, Ordering::AcqRel))
}

/// Mark/unmark a userspace compositor as the display owner (stops the kernel
/// cursor overlay). Called by `sys_fb_present`.
pub fn set_graphics_owner(owned: bool) {
    GFX_OWNED.store(owned, Ordering::Relaxed);
}

/// True once a userspace compositor owns the display (so keyboard input is
/// routed to the GUI's stdin queue instead of the kernel shell).
pub fn is_graphics_owned() -> bool {
    GFX_OWNED.load(Ordering::Relaxed)
}

// ── Arrow cursor bitmap (12×19): ' '=transparent, '#'=outline, '.'=fill ──────
const CW: usize = 12;
const CH: usize = 19;
const CURSOR_ROWS: [&[u8; CW]; CH] = [
    b"#           ",
    b"##          ",
    b"#.#         ",
    b"#..#        ",
    b"#...#       ",
    b"#....#      ",
    b"#.....#     ",
    b"#......#    ",
    b"#.......#   ",
    b"#........#  ",
    b"#.....####  ",
    b"#..#..#     ",
    b"#.# #..#    ",
    b"##  #..#    ",
    b"    #..#    ",
    b"    #..#    ",
    b"    #..#    ",
    b"    ####    ",
    b"            ",
];
const COL_OUTLINE: u32 = 0x0000_0000; // black
const COL_FILL: u32 = 0x00FF_FFFF; // white

struct Cursor {
    /// Saved framebuffer pixels under the cursor's current location.
    save: [u32; CW * CH],
    saved: bool,
    save_x: i32,
    save_y: i32,
    /// Packet assembly (3 bytes standard, 4 in IntelliMouse scroll-wheel mode).
    packet: [u8; 4],
    index: usize,
}

static CURSOR: Mutex<Cursor> = Mutex::new(Cursor {
    save: [0; CW * CH],
    saved: false,
    save_x: 0,
    save_y: 0,
    packet: [0; 4],
    index: 0,
});

// ── 8042 wait helpers ───────────────────────────────────────────────────────
fn wait_write() {
    let mut status = Port::<u8>::new(PS2_CMD);
    for _ in 0..100_000 {
        if unsafe { status.read() } & 0x02 == 0 {
            return;
        }
    }
}
fn wait_read() {
    let mut status = Port::<u8>::new(PS2_CMD);
    for _ in 0..100_000 {
        if unsafe { status.read() } & 0x01 != 0 {
            return;
        }
    }
}

fn cmd(byte: u8) {
    wait_write();
    unsafe { Port::<u8>::new(PS2_CMD).write(byte) };
}

/// Send a command byte to the mouse (aux device) and read its ACK.
fn mouse_write(byte: u8) {
    cmd(0xD4); // next byte goes to the aux device
    wait_write();
    unsafe { Port::<u8>::new(PS2_DATA).write(byte) };
    wait_read();
    let _ack: u8 = unsafe { Port::<u8>::new(PS2_DATA).read() };
}

/// Read one data byte from the mouse (after a command that returns data, e.g.
/// 0xF2 get-device-id).
fn mouse_read() -> u8 {
    wait_read();
    unsafe { Port::<u8>::new(PS2_DATA).read() }
}

/// Try to switch the mouse into Intellimouse (scroll-wheel) mode via the magic
/// sample-rate knock (200, 100, 80), then read the device id: 0x03 confirms the
/// wheel. Returns true on success.
fn enable_wheel() -> bool {
    mouse_write(0xF3); mouse_write(200);
    mouse_write(0xF3); mouse_write(100);
    mouse_write(0xF3); mouse_write(80);
    cmd(0xD4);
    wait_write();
    unsafe { Port::<u8>::new(PS2_DATA).write(0xF2) }; // get device id
    wait_read();
    let _ack: u8 = unsafe { Port::<u8>::new(PS2_DATA).read() };
    let id = mouse_read();
    id == 0x03
}

/// Initialise the PS/2 mouse and unmask IRQ12. Call after the framebuffer is up.
pub fn init() {
    // Center the cursor on screen.
    CURSOR_X.store((fb::width() / 2) as i32, Ordering::Relaxed);
    CURSOR_Y.store((fb::height() / 2) as i32, Ordering::Relaxed);

    // Enable the auxiliary (mouse) device.
    cmd(0xA8);

    // Enable IRQ12 in the controller configuration byte (bit 1) and make sure
    // the mouse clock is enabled (clear bit 5).
    cmd(0x20); // read config
    wait_read();
    let mut config: u8 = unsafe { Port::<u8>::new(PS2_DATA).read() };
    config |= 0x02;
    config &= !0x20;
    cmd(0x60); // write config
    wait_write();
    unsafe { Port::<u8>::new(PS2_DATA).write(config) };

    // Use defaults, then try to enable the scroll wheel (4-byte packets), then
    // enable data reporting (streaming packets).
    mouse_write(0xF6);
    let wheel = enable_wheel();
    WHEEL_MODE.store(wheel, Ordering::Relaxed);
    mouse_write(0xF4);

    // Unmask IRQ12: routed through the IO-APIC (or, without one, the slave PIC
    // line + the master cascade).
    crate::kernel::interrupts::unmask_irq(12);

    crate::serial_println!("[mouse] PS/2 mouse initialised (IRQ12), scroll wheel={}", wheel);
    // The cursor is painted on the first movement so its save-under captures the
    // composited desktop (not the kernel's placeholder fill drawn before the
    // compositor runs).
}

/// Called by the IRQ12 handler: read one byte and advance the packet machine.
pub fn on_irq() {
    let byte: u8 = unsafe { Port::<u8>::new(PS2_DATA).read() };
    let mut c = CURSOR.lock();

    // Resync: the first packet byte always has bit 3 set.
    if c.index == 0 && byte & 0x08 == 0 {
        return;
    }

    let wheel_mode = WHEEL_MODE.load(Ordering::Relaxed);
    let pkt_len = if wheel_mode { 4 } else { 3 };
    let idx = c.index;
    c.packet[idx] = byte;
    c.index += 1;
    if c.index < pkt_len {
        return;
    }
    c.index = 0;

    let flags = c.packet[0];
    // Discard packets with overflow set.
    if flags & 0xC0 != 0 {
        return;
    }

    // Sign-extend the movement bytes.
    let raw_dx = c.packet[1] as i32 - if flags & 0x10 != 0 { 256 } else { 0 };
    let raw_dy = c.packet[2] as i32 - if flags & 0x20 != 0 { 256 } else { 0 };
    // Apply the speed multiplier. A single hardware count (dx/dy == ±1) must
    // still move the cursor at low speed settings, not round to zero and feel
    // frozen — so a nonzero raw delta always yields at least ±1 after scaling.
    let scale = |d: i32| -> i32 {
        if d == 0 {
            return 0;
        }
        let scaled = d * SPEED_PCT.load(Ordering::Relaxed) / 100;
        if scaled == 0 {
            d.signum()
        } else {
            scaled
        }
    };
    let dx = scale(raw_dx);
    let dy = scale(raw_dy);
    // Scroll wheel: byte 4's low nibble is a signed -8..7 Z movement.
    if wheel_mode {
        let mut z = (((c.packet[3] & 0x0F) as i8) << 4 >> 4) as i32; // sign-extend 4 bits
        if SCROLL_NATURAL.load(Ordering::Relaxed) {
            z = -z;
        }
        if z != 0 {
            let scaled = z * SCROLL_PCT.load(Ordering::Relaxed) / 100;
            WHEEL.fetch_add(if scaled == 0 { z.signum() } else { scaled }, Ordering::Relaxed);
        }
    }
    drop(c);

    let w = fb::width() as i32;
    let h = fb::height() as i32;
    if w == 0 || h == 0 {
        return;
    }
    // Screen Y grows downward; mouse Y grows upward — invert dy.
    let nx = (CURSOR_X.load(Ordering::Relaxed) + dx).clamp(0, w - 1);
    let ny = (CURSOR_Y.load(Ordering::Relaxed) - dy).clamp(0, h - 1);
    CURSOR_X.store(nx, Ordering::Relaxed);
    CURSOR_Y.store(ny, Ordering::Relaxed);

    let mut left = flags & 0x01 != 0;
    let mut right = flags & 0x02 != 0;
    let middle = flags & 0x04 != 0;
    if CTRL_CLICK_RIGHT.load(Ordering::Relaxed) && left && keyboard::get_modifiers().ctrl {
        left = false;
        right = true;
    }
    if SWAP_BUTTONS.load(Ordering::Relaxed) {
        core::mem::swap(&mut left, &mut right);
    }
    let buttons = (left as u8) | (right as u8) << 1 | (middle as u8) << 2;
    publish_buttons(buttons);

    redraw_cursor();
}

/// Restore the pixels under the old cursor, save those under the new position,
/// and stamp the arrow. A no-op in text mode.
fn redraw_cursor() {
    if !fb::is_active() {
        return;
    }
    // A userspace compositor that presents full frames draws its own cursor;
    // the kernel overlay would only fight its redraws (stale save-under).
    if GFX_OWNED.load(Ordering::Relaxed) {
        return;
    }
    let mut c = CURSOR.lock();
    let cx = CURSOR_X.load(Ordering::Relaxed);
    let cy = CURSOR_Y.load(Ordering::Relaxed);

    // Restore previously saved region.
    if c.saved {
        let (sx, sy) = (c.save_x, c.save_y);
        for j in 0..CH {
            for i in 0..CW {
                let px = c.save[j * CW + i];
                fb::put_pixel((sx + i as i32) as u32, (sy + j as i32) as u32, px);
            }
        }
    }

    // Save the region under the new cursor position.
    for j in 0..CH {
        for i in 0..CW {
            c.save[j * CW + i] = fb::get_pixel((cx + i as i32) as u32, (cy + j as i32) as u32);
        }
    }
    c.saved = true;
    c.save_x = cx;
    c.save_y = cy;

    // Stamp the arrow.
    for (j, row) in CURSOR_ROWS.iter().enumerate() {
        for (i, &ch) in row.iter().enumerate() {
            let color = match ch {
                b'#' => COL_OUTLINE,
                b'.' => COL_FILL,
                _ => continue,
            };
            fb::put_pixel((cx + i as i32) as u32, (cy + j as i32) as u32, color);
        }
    }
}

// ── USB HID pointer injection ───────────────────────────────────────────────
// `drivers::xhci` feeds USB mice (boot protocol, relative) and tablets (report
// protocol, absolute) here. Both end in the same cursor/button/wheel state the
// PS/2 IRQ12 path maintains, with the same speed/scroll/button settings.

/// Apply button remapping (Ctrl-click, left-handed swap) and publish.
/// `raw`: bit0 left, bit1 right, bit2 middle.
fn usb_set_buttons(raw: u8) {
    let mut left = raw & 0x01 != 0;
    let mut right = raw & 0x02 != 0;
    let middle = raw & 0x04 != 0;
    if CTRL_CLICK_RIGHT.load(Ordering::Relaxed) && left && keyboard::get_modifiers().ctrl {
        left = false;
        right = true;
    }
    if SWAP_BUTTONS.load(Ordering::Relaxed) {
        core::mem::swap(&mut left, &mut right);
    }
    publish_buttons((left as u8) | (right as u8) << 1 | (middle as u8) << 2);
}

/// Accumulate a wheel delta (+ = up / away from the user).
fn usb_add_wheel(z: i32) {
    if z == 0 {
        return;
    }
    let z = if SCROLL_NATURAL.load(Ordering::Relaxed) { -z } else { z };
    let scaled = z * SCROLL_PCT.load(Ordering::Relaxed) / 100;
    WHEEL.fetch_add(if scaled == 0 { z.signum() } else { scaled }, Ordering::Relaxed);
}

/// True when the pointer state can be updated from the timer tick without
/// spinning on a lock the interrupted code may hold.
pub fn usb_inject_ready() -> bool {
    !CURSOR.is_locked() && !keyboard::MODIFIERS.is_locked()
}

/// Relative motion from a USB mouse. `dy` grows downward (USB convention).
pub fn usb_inject_relative(dx: i32, dy: i32, wheel: i32, buttons: u8) {
    let w = fb::width() as i32;
    let h = fb::height() as i32;
    let scale = |d: i32| -> i32 {
        if d == 0 {
            return 0;
        }
        let s = d * SPEED_PCT.load(Ordering::Relaxed) / 100;
        if s == 0 { d.signum() } else { s }
    };
    if w > 0 && h > 0 {
        let nx = (CURSOR_X.load(Ordering::Relaxed) + scale(dx)).clamp(0, w - 1);
        let ny = (CURSOR_Y.load(Ordering::Relaxed) + scale(dy)).clamp(0, h - 1);
        CURSOR_X.store(nx, Ordering::Relaxed);
        CURSOR_Y.store(ny, Ordering::Relaxed);
    }
    usb_add_wheel(wheel);
    usb_set_buttons(buttons);
    redraw_cursor();
}

/// Absolute position from a USB tablet, already scaled to screen pixels.
pub fn usb_inject_absolute(x: i32, y: i32, wheel: i32, buttons: u8) {
    let w = fb::width() as i32;
    let h = fb::height() as i32;
    if w > 0 && h > 0 {
        CURSOR_X.store(x.clamp(0, w - 1), Ordering::Relaxed);
        CURSOR_Y.store(y.clamp(0, h - 1), Ordering::Relaxed);
    }
    usb_add_wheel(wheel);
    usb_set_buttons(buttons);
    redraw_cursor();
}
