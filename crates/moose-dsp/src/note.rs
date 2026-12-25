//! Names of notes.

/// The twelve notes of an octave, with sharps.
pub const NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// `A4` for MIDI key 69 if `middle_c`, the octave number of key 60, is 4. Some hosts and samplers
/// count from 3.
#[must_use]
pub fn name(key: i32, middle_c: i32) -> String {
    let octave = key.div_euclid(12) - 5 + middle_c;
    format!("{}{octave}", NAMES[key.rem_euclid(12) as usize])
}
