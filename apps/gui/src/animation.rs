//! A tiny fixed-point animation engine for compositor effects (window open /
//! close / minimize). No floating point: progress and eased output are Q8 — i.e.
//! integers in `0..=256` representing `0.0..=1.0` — so easing is a few integer
//! multiplies per animating window per frame.
//!
//! Animations are frame-driven: each compositor frame calls [`Anim::step`],
//! which advances progress by a fixed per-frame increment. (The PIT ticks at only
//! ~18 Hz, far too coarse for 60 fps, and the compositor loop has no real frame
//! clock — so stepping per rendered frame gives the smoothest motion available.
//! Durations are therefore expressed in frames.)

#![allow(dead_code)]

/// Q8 unit: 256 == 1.0.
pub const ONE: i32 = 256;

/// Easing curves. Each maps Q8 progress `0..=256` to a Q8 output (`0..=256`).
#[derive(Clone, Copy)]
pub enum Easing {
    Linear,
    EaseOutCubic,
    EaseInOutQuad,
    EaseOutBack,
}

fn ease(e: Easing, t: i32) -> i32 {
    let t = t.clamp(0, ONE);
    match e {
        Easing::Linear => t,
        Easing::EaseOutCubic => {
            // 1 - (1 - t)^3
            let inv = ONE - t;
            ONE - inv * inv / ONE * inv / ONE
        }
        Easing::EaseInOutQuad => {
            if t < ONE / 2 {
                // 2 t^2
                2 * t * t / ONE
            } else {
                // 1 - (2 - 2t)^2 / 2
                let a = 2 * (ONE - t); // Q8 of (2 - 2t)
                ONE - a * a / ONE / 2
            }
        }
        Easing::EaseOutBack => {
            // 1 + c3 (t-1)^3 + c1 (t-1)^2, with c1=1.70158, c3=c1+1.
            // c1*256≈436, c3*256≈692.
            let p = t - ONE; // -256..=0
            let p2 = p * p / ONE;
            let p3 = p2 * p / ONE;
            ONE + 692 * p3 / ONE + 436 * p2 / ONE
        }
    }
}

/// A single in-flight animation: integer progress advanced once per frame.
#[derive(Clone, Copy)]
pub struct Anim {
    t: i32,     // progress, 0..=256
    speed: i32, // added to `t` each frame
    easing: Easing,
    active: bool,
}

impl Anim {
    /// An already-finished animation (value pinned at 1.0).
    pub const fn done() -> Self {
        Anim { t: ONE, speed: 0, easing: Easing::Linear, active: false }
    }

    /// Start an animation that runs over `frames` frames.
    pub fn start(frames: i32, easing: Easing) -> Self {
        Anim { t: 0, speed: (ONE / frames.max(1)).max(1), easing, active: true }
    }

    /// Advance one frame. Returns true while still running (caller should keep
    /// redrawing). The frame on which it reaches the end returns true once more.
    pub fn step(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.t += self.speed;
        if self.t >= ONE {
            self.t = ONE;
            self.active = false;
        }
        true
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// Eased progress, Q8 `0..=256`.
    pub fn value(&self) -> i32 {
        ease(self.easing, self.t)
    }
}
