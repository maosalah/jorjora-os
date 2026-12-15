//! `/MIKRO/BOOTSTATE` parsing, the A/B slot rules and serialization
//! (format and rules: `mikro_handoff`, "EFI System Partition layout").

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use mikro_handoff::{BOOTSTATE_MAX, DEFAULT_TRIES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    Good,
    Trial,
    Bad,
    Empty,
}

impl SlotState {
    fn parse(v: &str) -> Option<SlotState> {
        Some(match v {
            "good" => SlotState::Good,
            "trial" => SlotState::Trial,
            "bad" => SlotState::Bad,
            "empty" => SlotState::Empty,
            _ => return None,
        })
    }
    pub fn as_str(self) -> &'static str {
        match self {
            SlotState::Good => "good",
            SlotState::Trial => "trial",
            SlotState::Bad => "bad",
            SlotState::Empty => "empty",
        }
    }
}

pub fn slot_letter(slot: usize) -> char {
    if slot == 0 { 'A' } else { 'B' }
}

/// The parsed file. Unknown keys and comment lines are kept verbatim so a
/// write-back never loses what another component (the updater) put there.
#[derive(Clone, Debug)]
pub struct BootState {
    lines: Vec<String>,
    pub active: usize,
    pub tries: u8,
    pub state: [SlotState; 2],
    pub recovery: bool,
    /// The file existed and parsed (else: defaults `active=A state_A=good`).
    pub present: bool,
}

impl BootState {
    pub fn default_state() -> BootState {
        BootState {
            lines: Vec::new(),
            active: 0,
            tries: DEFAULT_TRIES,
            state: [SlotState::Good, SlotState::Empty],
            recovery: false,
            present: false,
        }
    }

    pub fn parse(text: &[u8]) -> BootState {
        let mut st = BootState::default_state();
        st.present = true;
        let text = &text[..text.len().min(BOOTSTATE_MAX)];
        let text = core::str::from_utf8(text).unwrap_or("");
        for raw in text.split('\n') {
            let line = raw.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            st.lines.push(line.to_string());
            let Some((k, v)) = line.split_once('=') else { continue };
            let k = k.trim();
            // `key=value   trailing words` — the value is the first token.
            let v = v.split_whitespace().next().unwrap_or("");
            match k {
                "active" => match v {
                    "A" | "a" => st.active = 0,
                    "B" | "b" => st.active = 1,
                    _ => {}
                },
                "tries" => {
                    if let Ok(n) = v.parse::<u32>() {
                        st.tries = n.min(255) as u8;
                    }
                }
                "state_A" => {
                    if let Some(s) = SlotState::parse(v) {
                        st.state[0] = s;
                    }
                }
                "state_B" => {
                    if let Some(s) = SlotState::parse(v) {
                        st.state[1] = s;
                    }
                }
                "recovery" => st.recovery = v == "1",
                _ => {}
            }
        }
        st
    }

    fn set_line(&mut self, key: &str, val: &str) {
        let mut line = String::new();
        let _ = write!(line, "{}={}", key, val);
        for l in self.lines.iter_mut() {
            if l.split_once('=').map(|(k, _)| k.trim() == key).unwrap_or(false) {
                *l = line;
                return;
            }
        }
        self.lines.push(line);
    }

    /// The file contents with every known key updated from the fields.
    pub fn serialize(&self) -> Vec<u8> {
        let mut me = self.clone();
        let mut num = String::new();
        let _ = write!(num, "{}", self.tries);
        if !me.lines.iter().any(|l| l.starts_with("version=")) {
            me.lines.insert(0, "version=1".to_string());
        }
        me.set_line("active", if self.active == 0 { "A" } else { "B" });
        me.set_line("tries", &num);
        me.set_line("state_A", self.state[0].as_str());
        me.set_line("state_B", self.state[1].as_str());
        me.set_line("recovery", if self.recovery { "1" } else { "0" });
        let mut out = Vec::new();
        for l in &me.lines {
            out.extend_from_slice(l.as_bytes());
            out.push(b'\n');
        }
        out.truncate(BOOTSTATE_MAX);
        out
    }
}

/// What to boot, and the state to write back before booting it.
#[derive(Clone, Debug)]
pub struct Plan {
    pub slot: usize,
    pub recovery: bool,
    /// The state as it must be on disk before the kernel starts.
    pub new_state: BootState,
    /// The previous attempt of the active slot failed (or the active slot was
    /// unusable): show the boot menu right away.
    pub prev_failed: bool,
    /// Human-readable decisions, printed by the loader.
    pub notes: Vec<String>,
}

fn usable(s: SlotState) -> bool {
    matches!(s, SlotState::Good | SlotState::Trial)
}

/// Apply the A/B rules to boot the active slot (`force_recovery`: the user
/// picked recovery mode).
pub fn plan_default(st: &BootState, force_recovery: bool) -> Plan {
    let mut ns = st.clone();
    let mut notes = Vec::new();
    let mut prev_failed = false;
    let mut recovery = force_recovery || st.recovery;
    if st.recovery {
        notes.push("BOOTSTATE requests a one-time recovery boot".to_string());
        ns.recovery = false;
    }
    let mut slot = st.active;
    let mut chosen = None;
    for _ in 0..2 {
        match ns.state[slot] {
            SlotState::Good => {
                chosen = Some(slot);
                break;
            }
            SlotState::Trial if ns.tries > 0 => {
                if ns.tries < DEFAULT_TRIES {
                    // A trial boot already happened and never reached the
                    // kernel's milestone.
                    prev_failed = true;
                }
                ns.tries -= 1;
                notes.push(format!(
                    "slot {} is on trial: {} boot(s) left after this one",
                    slot_letter(slot),
                    ns.tries
                ));
                chosen = Some(slot);
                break;
            }
            SlotState::Trial => {
                prev_failed = true;
                ns.state[slot] = SlotState::Bad;
                notes.push(format!("slot {} used up its trial boots: marked bad", slot_letter(slot)));
                let other = 1 - slot;
                if ns.state[other] == SlotState::Good {
                    ns.active = other;
                    notes.push(format!("rolling back to slot {}", slot_letter(other)));
                    slot = other;
                } else {
                    break;
                }
            }
            SlotState::Bad | SlotState::Empty => {
                prev_failed = true;
                let other = 1 - slot;
                notes.push(format!(
                    "active slot {} is {}",
                    slot_letter(slot),
                    ns.state[slot].as_str()
                ));
                if usable(ns.state[other]) {
                    ns.active = other;
                    notes.push(format!("falling back to slot {}", slot_letter(other)));
                    slot = other;
                } else {
                    break;
                }
            }
        }
    }
    let slot = match chosen {
        Some(s) => s,
        None => {
            // No usable slot: boot the active one anyway, in recovery mode.
            notes.push(format!(
                "no good slot left; trying slot {} in recovery mode",
                slot_letter(ns.active)
            ));
            recovery = true;
            ns.active
        }
    };
    Plan { slot, recovery, new_state: ns, prev_failed, notes }
}

/// One-time boot of `slot` chosen in the menu (the slot the rules did not
/// pick): the state on disk is left alone, except that a pending one-time
/// recovery request is consumed.
pub fn plan_slot(st: &BootState, slot: usize) -> Plan {
    let mut ns = st.clone();
    ns.recovery = false;
    Plan {
        slot,
        recovery: st.recovery,
        new_state: ns,
        prev_failed: false,
        notes: Vec::new(),
    }
}
