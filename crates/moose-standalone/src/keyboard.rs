//! QWERTY keyboard to MIDI note mapping.
//!
//! Two rows of keys map to a piano keyboard starting at C3 (MIDI 48):
//!
//! ```text
//!  Upper: W E   T Y U   O P
//!        C#D#  F#G#A#  C#D#
//! Lower: A S D F G H J K L ;
//!        C D E F G A B C D E
//! ```
//!
//! Keys are matched by physical `keyboard_types::Code` so the mapping
//! is keyboard-layout-independent. AZERTY / Dvorak / etc. all hit the
//! same physical piano layout.

#[cfg(feature = "gui")]
use crossbeam_queue::ArrayQueue;
#[cfg(feature = "gui")]
use keyboard_types::{Code, KeyState, KeyboardEvent};
#[cfg(feature = "gui")]
use moose_core::events::EventBody;

#[cfg(feature = "gui")]
use crate::audio::MidiEvent;

/// Default velocity emitted for QWERTY keyboard Note-On events.
#[cfg(feature = "gui")]
const QWERTY_VELOCITY: u8 = 102;

/// Minimum octave shift supported by `Z` / `X`.
#[cfg(feature = "gui")]
const MIN_OCTAVE_OFFSET: i8 = -3;

/// Maximum octave shift supported by `Z` / `X`.
#[cfg(feature = "gui")]
const MAX_OCTAVE_OFFSET: i8 = 3;

/// Map a physical QWERTY key (by `keyboard_types::Code`) to a MIDI
/// note number, shifted by `octave_offset` octaves. Returns `None`
/// for keys not on the piano layout.
#[cfg(feature = "gui")]
#[must_use]
pub fn code_to_midi_note(code: Code, octave_offset: i8) -> Option<u8> {
    let base: i16 = 48 + (i16::from(octave_offset) * 12); // C3 default

    let offset: i16 = match code {
        // Lower row: white keys C D E F G A B C D E
        Code::KeyA => 0,
        Code::KeyS => 2,
        Code::KeyD => 4,
        Code::KeyF => 5,
        Code::KeyG => 7,
        Code::KeyH => 9,
        Code::KeyJ => 11,
        Code::KeyK => 12,
        Code::KeyL => 14,
        Code::Semicolon => 16,

        // Upper row: black keys
        Code::KeyW => 1,
        Code::KeyE => 3,
        Code::KeyT => 6,
        Code::KeyY => 8,
        Code::KeyU => 10,
        Code::KeyO => 13,
        Code::KeyP => 15,

        _ => return None,
    };

    let note = base + offset;
    if (0..=127).contains(&note) {
        // `note` is in `0..=127` per the if-check.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let n = note as u8;
        Some(n)
    } else {
        None
    }
}

/// Map `Z` / `X` to `-1` / `+1` octave shift.
#[cfg(feature = "gui")]
#[must_use]
pub fn code_to_octave_shift(code: Code) -> Option<i8> {
    match code {
        Code::KeyZ => Some(-1),
        Code::KeyX => Some(1),
        _ => None,
    }
}

/// A physical key whose emitted `(note, channel)` is latched on key-down so
/// key-up always releases the exact note that was triggered, even after an
/// octave shift or mode toggle.
#[cfg(feature = "gui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldKey {
    code: Code,
    note: u8,
    channel: u8,
}

/// Stateful QWERTY-to-MIDI mapper for standalone windows.
///
/// Guarantees:
/// - Latches the exact `(note, channel)` per physical key on key-down and
///   releases that latched pair on key-up (immune to mid-hold `Z`/`X` octave
///   changes).
/// - Always honors key-up for latched keys even after QWERTY mode is toggled
///   off mid-hold.
/// - Flushes targeted Note-Offs only for QWERTY-owned held notes on focus
///   loss, disarm, or teardown (never channel-wide All-Notes-Off that would
///   cut off unrelated hardware MIDI sources).
/// - Never calls `force_push` (which can evict pending Note-Offs from the
///   shared MIDI queue): reserves Note-Off headroom before pushing Note-Ons
///   and buffers any temporarily unpushable Note-Offs in an explicit FIFO
///   drain queue.
#[cfg(feature = "gui")]
#[derive(Debug)]
pub struct QwertyMidiState {
    octave_offset: i8,
    channel: u8,
    held: Vec<HeldKey>,
    pending_releases: Vec<MidiEvent>,
}

#[cfg(feature = "gui")]
impl Default for QwertyMidiState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "gui")]
impl QwertyMidiState {
    /// Construct a fresh mapper at C3 (`octave_offset = 0`, MIDI channel `0`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            octave_offset: 0,
            channel: 0,
            held: Vec::with_capacity(24),
            pending_releases: Vec::with_capacity(24),
        }
    }

    /// Current octave offset (`-3..=3`).
    #[must_use]
    pub fn octave_offset(&self) -> i8 {
        self.octave_offset
    }

    /// True if any physical keys currently hold QWERTY-originated notes.
    #[must_use]
    pub fn has_held_notes(&self) -> bool {
        !self.held.is_empty()
    }

    /// Number of currently queued Note-Offs waiting for queue space.
    #[must_use]
    pub fn pending_release_count(&self) -> usize {
        self.pending_releases.len()
    }

    /// Attempt to push any previously deferred Note-Off events into `queue`
    /// in strict FIFO order without evicting existing events.
    pub fn drain_pending_releases(&mut self, queue: &ArrayQueue<MidiEvent>) {
        if self.pending_releases.is_empty() {
            return;
        }
        let mut drained = 0usize;
        for &ev in &self.pending_releases {
            if queue.push(ev).is_ok() {
                drained += 1;
            } else {
                break;
            }
        }
        if drained > 0 {
            self.pending_releases.drain(..drained);
        }
    }

    /// Emit targeted Note-Off events for every currently held QWERTY note and
    /// clear the held table. Safe to call on blur, disarm, or teardown without
    /// affecting unrelated hardware MIDI notes.
    pub fn release_all_held(&mut self, queue: &ArrayQueue<MidiEvent>) {
        self.drain_pending_releases(queue);
        let mut released: Vec<(u8, u8)> = Vec::with_capacity(self.held.len());
        let held = std::mem::take(&mut self.held);
        for h in held {
            let key = (h.note, h.channel);
            if !released.contains(&key) {
                released.push(key);
                self.enqueue_note_off(queue, h.note, h.channel);
            }
        }
    }

    /// Release the latched note for physical key `code`, if held. Returns
    /// `true` if `code` was latched (and released), `false` otherwise.
    pub fn release_held_key(&mut self, code: Code, queue: &ArrayQueue<MidiEvent>) -> bool {
        self.drain_pending_releases(queue);
        let Some(pos) = self.held.iter().position(|h| h.code == code) else {
            return false;
        };
        let released = self.held.swap_remove(pos);
        let still_held = self
            .held
            .iter()
            .any(|h| h.note == released.note && h.channel == released.channel);
        if !still_held {
            self.enqueue_note_off(queue, released.note, released.channel);
        }
        true
    }

    /// Process a keyboard event. Returns `true` if the event was consumed by
    /// the QWERTY MIDI mapper.
    pub fn handle_key(
        &mut self,
        kb: &KeyboardEvent,
        enabled: bool,
        queue: &ArrayQueue<MidiEvent>,
    ) -> bool {
        self.drain_pending_releases(queue);

        // Key-up for an already-latched physical key is ALWAYS honored, even
        // if QWERTY mode was toggled off mid-hold or the octave shifted.
        if kb.state == KeyState::Up {
            if self.release_held_key(kb.code, queue) {
                return true;
            }
            if !enabled {
                return false;
            }
            return code_to_midi_note(kb.code, self.octave_offset).is_some()
                || code_to_octave_shift(kb.code).is_some();
        }

        if !enabled {
            if !self.held.is_empty() {
                self.release_all_held(queue);
            }
            return false;
        }

        // Suppress OS key-repeat for QWERTY piano and octave keys.
        if kb.repeat {
            return code_to_midi_note(kb.code, self.octave_offset).is_some()
                || code_to_octave_shift(kb.code).is_some();
        }

        if let Some(shift) = code_to_octave_shift(kb.code) {
            self.octave_offset =
                (self.octave_offset + shift).clamp(MIN_OCTAVE_OFFSET, MAX_OCTAVE_OFFSET);
            return true;
        }

        if let Some(note) = code_to_midi_note(kb.code, self.octave_offset) {
            // Suppress duplicate key-down for a physical key already latched
            // (guards against platforms that omit `kb.repeat`).
            if self.held.iter().any(|h| h.code == kb.code) {
                return true;
            }

            let channel = self.channel;
            // If another physical key already holds `(note, channel)` (e.g.
            // holding `K` at octave 0 = C4, shifting octave up, then pressing
            // `A` = C4), latch this key as an additional holder WITHOUT
            // emitting a duplicate Note-On so every emitted Note-On has an
            // exact 1:1 matching Note-Off when the final holder releases.
            let already_sounding = self
                .held
                .iter()
                .any(|h| h.note == note && h.channel == channel);
            if already_sounding {
                self.held.push(HeldKey {
                    code: kb.code,
                    note,
                    channel,
                });
                return true;
            }

            // Never push a Note-On if pending Note-Offs are backed up or if
            // the queue lacks headroom to release all active notes plus this one.
            let reserve = self.unique_held_note_count() + 1;
            let free_slots = queue.capacity().saturating_sub(queue.len());
            if !self.pending_releases.is_empty() || free_slots <= reserve {
                return true;
            }

            let ev = MidiEvent {
                body: EventBody::NoteOn {
                    group: 0,
                    channel,
                    note,
                    velocity: QWERTY_VELOCITY,
                },
                port: 0,
            };
            if queue.push(ev).is_ok() {
                self.held.push(HeldKey {
                    code: kb.code,
                    note,
                    channel,
                });
            }
            return true;
        }

        false
    }

    fn unique_held_note_count(&self) -> usize {
        let mut count = 0usize;
        for (idx, h) in self.held.iter().enumerate() {
            let seen = self.held[..idx]
                .iter()
                .any(|prev| prev.note == h.note && prev.channel == h.channel);
            if !seen {
                count += 1;
            }
        }
        count
    }

    fn enqueue_note_off(&mut self, queue: &ArrayQueue<MidiEvent>, note: u8, channel: u8) {
        let ev = MidiEvent {
            body: EventBody::NoteOff {
                group: 0,
                channel,
                note,
                velocity: 0,
            },
            port: 0,
        };
        if self.pending_releases.is_empty() && queue.push(ev).is_ok() {
            return;
        }
        self.pending_releases.push(ev);
    }
}

#[cfg(all(test, feature = "gui"))]
mod tests {
    use super::*;

    fn key_event(code: Code, state: KeyState, repeat: bool) -> KeyboardEvent {
        KeyboardEvent {
            code,
            state,
            repeat,
            ..KeyboardEvent::default()
        }
    }

    fn drain_all(queue: &ArrayQueue<MidiEvent>) -> Vec<EventBody> {
        let mut out = Vec::new();
        while let Some(ev) = queue.pop() {
            out.push(ev.body);
        }
        out
    }

    #[test]
    fn octave_change_while_held_releases_original_latched_note() {
        let q = ArrayQueue::new(32);
        let mut state = QwertyMidiState::new();

        // Press A at default octave (C3 = 48).
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        // Shift octave up (+1 -> C4 = 60) while A is still held.
        assert!(state.handle_key(&key_event(Code::KeyX, KeyState::Down, false), true, &q));
        assert_eq!(state.octave_offset(), 1);
        // Release A -> must release 48 (C3), NOT 60 (C4).
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Up, false), true, &q));
        assert!(!state.has_held_notes());

        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note: 48,
                    velocity: QWERTY_VELOCITY,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 48,
                    velocity: 0,
                },
            ]
        );
    }

    #[test]
    fn disable_while_held_honors_key_up_for_latched_note() {
        let q = ArrayQueue::new(32);
        let mut state = QwertyMidiState::new();

        assert!(state.handle_key(&key_event(Code::KeyS, KeyState::Down, false), true, &q));
        // Mode is now disabled (`enabled = false`), but releasing S must still
        // emit Note-Off for D3 (50) and consume the event.
        assert!(state.handle_key(&key_event(Code::KeyS, KeyState::Up, false), false, &q));
        assert!(!state.has_held_notes());
        // Unrelated keys while disabled are not consumed.
        assert!(!state.handle_key(&key_event(Code::KeyD, KeyState::Down, false), false, &q));

        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note: 50,
                    velocity: QWERTY_VELOCITY,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 50,
                    velocity: 0,
                },
            ]
        );
    }

    #[test]
    fn duplicate_key_repeat_and_retrigger_are_suppressed() {
        let q = ArrayQueue::new(32);
        let mut state = QwertyMidiState::new();

        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        // OS key-repeat event.
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, true), true, &q));
        // Duplicate non-repeat key-down while already held.
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Up, false), true, &q));

        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note: 48,
                    velocity: QWERTY_VELOCITY,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 48,
                    velocity: 0,
                },
            ]
        );
    }

    #[test]
    fn focus_loss_flush_emits_only_targeted_note_offs_and_drains_on_full_queue() {
        // Small queue to verify headroom reservation and explicit release drain
        // without ever evicting unrelated hardware MIDI events.
        let q = ArrayQueue::new(4);
        let mut state = QwertyMidiState::new();

        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        assert!(state.handle_key(&key_event(Code::KeyD, KeyState::Down, false), true, &q));
        // Drain the two Note-Ons as the audio thread would.
        assert_eq!(drain_all(&q).len(), 2);

        // Simulate hardware MIDI filling the entire queue to capacity (4/4).
        let hw_note = MidiEvent {
            body: EventBody::NoteOn {
                group: 0,
                channel: 0,
                note: 72,
                velocity: 100,
            },
            port: 0,
        };
        for _ in 0..4 {
            assert!(q.push(hw_note).is_ok());
        }

        // Window loses focus: release_all_held() must NOT drop Note-Offs or
        // evict the hardware events; it buffers the targeted Note-Offs until
        // queue space opens up.
        state.release_all_held(&q);
        assert!(!state.has_held_notes());
        assert_eq!(state.pending_release_count(), 2);
        assert_eq!(q.len(), 4);

        // Audio thread drains hardware events -> all 4 remain intact.
        let hw_drained = drain_all(&q);
        assert_eq!(hw_drained.len(), 4);
        assert!(hw_drained.iter().all(|b| *b == hw_note.body));

        // Next drain delivers the two targeted Note-Offs (48 and 52), never CC 123.
        state.drain_pending_releases(&q);
        assert_eq!(state.pending_release_count(), 0);
        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 48,
                    velocity: 0,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 52,
                    velocity: 0,
                },
            ]
        );
    }

    #[test]
    fn overlapping_note_across_octave_shift_keeps_balanced_note_on_off() {
        let q = ArrayQueue::new(32);
        let mut state = QwertyMidiState::new();

        // Hold K at octave 0 -> MIDI 60 (C4).
        assert!(state.handle_key(&key_event(Code::KeyK, KeyState::Down, false), true, &q));
        // Shift octave up (+1).
        assert!(state.handle_key(&key_event(Code::KeyX, KeyState::Down, false), true, &q));
        assert_eq!(state.octave_offset(), 1);
        // Press A at octave +1 -> also MIDI 60 (C4): must NOT emit a duplicate Note-On.
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        // Release K -> A still holds MIDI 60, so Note-Off must wait.
        assert!(state.handle_key(&key_event(Code::KeyK, KeyState::Up, false), true, &q));
        assert!(state.has_held_notes());
        // Release A -> final holder released, emitting the single matching Note-Off.
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Up, false), true, &q));
        assert!(!state.has_held_notes());

        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note: 60,
                    velocity: QWERTY_VELOCITY,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 60,
                    velocity: 0,
                },
            ]
        );

        // Same overlap flushed via release_all_held() also produces exact 1:1 pair.
        assert!(state.handle_key(&key_event(Code::KeyZ, KeyState::Down, false), true, &q));
        assert!(state.handle_key(&key_event(Code::KeyK, KeyState::Down, false), true, &q));
        assert!(state.handle_key(&key_event(Code::KeyX, KeyState::Down, false), true, &q));
        assert!(state.handle_key(&key_event(Code::KeyA, KeyState::Down, false), true, &q));
        state.release_all_held(&q);
        assert_eq!(
            drain_all(&q),
            vec![
                EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note: 60,
                    velocity: QWERTY_VELOCITY,
                },
                EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note: 60,
                    velocity: 0,
                },
            ]
        );
    }
}
