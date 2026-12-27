//! Host and editor text entry: display text -> plain value.
//!
//! The derive routes every parameter without a `parse_fn` through
//! [`parse_formatted_value`], so hosts' `text -> value` callbacks work
//! for the whole parameter set, including custom `format_fn` fields.
//! [`ValueParser`] / [`parse_param_value`] provide the unit-aware numeric
//! parser directly for editors and controls.

use crate::{ParamInfo, ParamRange, ParamUnit, ParamValueKind};

/// Upper bound on the discrete values scanned per call, so malformed
/// metadata can't turn a host text query into unbounded work.
const MAX_DISCRETE_SCAN: i64 = 4_096;

/// Unified unit-aware parser turning user-typed parameter text into plain values.
///
/// Supports:
/// - Keywords gated by unit/kind: `"default"` / `"def"`, `"-inf"` / `"-∞"` / `"mute"` (dB or
///   gain/percent with `min <= 0`), `"on"` / `"true"` / `"false"` (bool), `"off"` (dB, bool, or
///   ranges containing `0`), `"C"` / `"center"` (pan)
/// - Unicode minus `−` (`\u{2212}`), decimal commas (`"2,5k"`, `"−6,5 dB"`), and thousands
///   separators (`"1,234.5 Hz"`, `"1,234,567"`)
/// - Frequency k-suffixes (`"2.5k"`, `"2.5 kHz"` -> `2500.0`)
/// - Time auto-conversion (`"500us"`, `"250ms"`, `"0.25s"` across `Milliseconds` and `Seconds`)
/// - Percentages respecting fractional (`0..1`, `-1..1`, `0..2`, ...) vs percentage-point (`0..100`) ranges
/// - Pan notation (`"L 50%"`, `"50 left"`, `"25L"`, `"50R"`, `"C"`) across `[-1, 1]`, `[0, 1]`,
///   and `[-100, 100]` ranges
/// - Scientific pitch names (`"A4"`, `"C#3"`, `"Bb2"`) -> Hz (for `Hz` params) or MIDI note
///   (for `Custom("note" | "midi")` params)
/// - Beat fractions (`"1/8"`, `"1/8T"`, `"1/8D"`)
/// - Custom unit tokens (`"ct"`, `"oct"`, `":1"`, `"dB/oct"`, `"phase"`, `"note"`)
#[derive(Clone, Copy, Debug, Default)]
pub struct ValueParser;

impl ValueParser {
    /// Parses `text` for `info` and clamps the result to `[info.range.min(), info.range.max()]`.
    #[must_use]
    pub fn parse(info: &ParamInfo, text: &str) -> Option<f64> {
        let candidate = parse_display_number(info, text.trim())?;
        Some(candidate.clamp(info.range.min(), info.range.max()))
    }

    /// Parses a scientific pitch name (`"A4"`, `"C#3"`, `"Bb2"`, `"C-1"`) into a MIDI note number
    /// (`C-1 = 0.0`, `C4 = 60.0`, `A4 = 69.0`, `G9 = 127.0`).
    ///
    /// Accepts octaves `-2..=10` so sub-MIDI or extended Hz pitch targets remain representable;
    /// callers mapping to standard MIDI note ranges clamp via `ParamRange` (e.g. `0..=127`).
    #[must_use]
    pub fn parse_note_midi(text: &str) -> Option<f64> {
        let s = text.trim();
        let mut chars = s.chars();
        let letter = chars.next()?;
        let base_semi: i32 = match letter.to_ascii_uppercase() {
            'C' => 0,
            'D' => 2,
            'E' => 4,
            'F' => 5,
            'G' => 7,
            'A' => 9,
            'B' => 11,
            _ => return None,
        };
        let rest = chars.as_str();
        let (accidental, oct_str) = if let Some(after) = rest
            .strip_prefix('#')
            .or_else(|| rest.strip_prefix('\u{266F}'))
        {
            (1_i32, after)
        } else if let Some(after) = rest
            .strip_prefix('b')
            .or_else(|| rest.strip_prefix('B'))
            .or_else(|| rest.strip_prefix('\u{266D}'))
        {
            (-1_i32, after)
        } else {
            (0_i32, rest)
        };
        if oct_str.is_empty() {
            return None;
        }
        let oct_clean = oct_str.replace('\u{2212}', "-");
        let octave: i32 = oct_clean.parse().ok()?;
        if !(-2..=10).contains(&octave) {
            return None;
        }
        let midi = (octave + 1) * 12 + base_semi + accidental;
        Some(f64::from(midi))
    }

    /// Converts a MIDI note number (`A4 = 69.0`) to frequency in Hz (`440.0 * 2^((midi - 69) / 12)`).
    #[must_use]
    pub fn midi_to_hz(midi: f64) -> f64 {
        440.0 * 2.0_f64.powf((midi - 69.0) / 12.0)
    }

    /// Parses a beat/bar fraction (`"1/8"`, `"1/8T"`, `"1/8D"`, `"1/4."`) into a whole-note
    /// fraction (`1/8` -> `0.125`, `1/8T` -> `1/12`, `1/8D` -> `0.1875`).
    #[must_use]
    pub fn parse_beat_fraction(text: &str) -> Option<f64> {
        let trimmed = text.trim();
        let (core, mult) = if let Some(s) = trimmed
            .strip_suffix('t')
            .or_else(|| trimmed.strip_suffix('T'))
        {
            (s.trim(), 2.0 / 3.0)
        } else if let Some(s) = trimmed
            .strip_suffix('d')
            .or_else(|| trimmed.strip_suffix('D'))
            .or_else(|| trimmed.strip_suffix('.'))
        {
            (s.trim(), 1.5)
        } else {
            (trimmed, 1.0)
        };
        let (num_str, den_str) = core.split_once('/')?;
        let num: f64 = num_str.trim().parse().ok()?;
        let den: f64 = den_str.trim().parse().ok()?;
        if !num.is_finite() || !den.is_finite() || num <= 0.0 || den <= 0.0 {
            return None;
        }
        let value = (num / den) * mult;
        value.is_finite().then_some(value)
    }
}

/// Convenience wrapper for [`ValueParser::parse`]: parses `text` into a plain value clamped to
/// `info.range`.
#[must_use]
pub fn parse_param_value(info: &ParamInfo, text: &str) -> Option<f64> {
    ValueParser::parse(info, text)
}

/// Parse host-entered `text` for the parameter described by `info`.
///
/// 1. Discrete params (bool, int, enum): the first value whose
///    `format` output equals `text` (case-insensitive) wins. This makes
///    `parse(format(v)) == v` hold for enum names and custom formatters.
/// 2. Otherwise the text is read as a number with strict unit handling (`kHz`,
///    `us`/`ms`/`s`, `%`, pan `L`/`R`/`C`, note names, beat fractions,
///    `default`, `-inf`, `on`/`off`) and must format back to the same text.
/// 3. With `lenient` (the built-in formatter, whose units are known),
///    a number that doesn't round-trip exactly (`440` for a `440 Hz`
///    display) is still accepted, clamped to the range. Custom
///    formatters don't get this: a bare number may mean something else
///    in their notation, though prefixed/suffixed custom outputs (e.g.
///    `"x4.0"`) are still accepted if they round-trip through `format`.
pub fn parse_formatted_value(
    info: &ParamInfo,
    text: &str,
    mut format: impl FnMut(f64) -> String,
    lenient: bool,
) -> Option<f64> {
    let text = text.trim();
    let mut matches = |candidate: f64| format(candidate).trim().eq_ignore_ascii_case(text);

    let discrete = match (info.kind, &info.range) {
        (ParamValueKind::Bool, _) => Some((0_i64, 1_i64)),
        (_, ParamRange::Discrete { min, max }) => Some((*min, *max)),
        (_, ParamRange::Enum { count }) => i64::try_from(count.saturating_sub(1))
            .ok()
            .map(|max| (0, max)),
        _ => None,
    };
    if let Some((min, max)) = discrete
        && max >= min
        && max.saturating_sub(min) <= MAX_DISCRETE_SCAN
    {
        #[allow(clippy::cast_precision_loss)] // bounded by MAX_DISCRETE_SCAN around i64 range ends
        let hit = (min..=max).map(|v| v as f64).find(|v| matches(*v));
        if hit.is_some() {
            return hit;
        }
    }

    if let Some(candidate) = parse_display_number(info, text) {
        if matches(candidate) {
            return Some(candidate);
        }
        if lenient {
            return Some(candidate.clamp(info.range.min(), info.range.max()));
        }
        return None;
    }

    // Permissive fallback ONLY for custom formatters (e.g. `"x4.0"`), where exact round-trip
    // through `format(candidate)` prevents accepting unrecognized garbage.
    if !lenient
        && let Some(candidate) = extract_permissive_number(text)
        && matches(candidate)
    {
        return Some(candidate);
    }

    None
}

fn custom_unit_is(unit: ParamUnit, aliases: &[&str]) -> bool {
    matches!(
        unit,
        ParamUnit::Custom(u) if aliases.iter().any(|a| u.trim().eq_ignore_ascii_case(a))
    )
}

pub(crate) fn is_unit_normalized_range(info: &ParamInfo) -> bool {
    let min = info.range.min();
    let max = info.range.max();
    min.is_finite() && max.is_finite() && min >= -1.0 - 1e-9 && max <= 1.0 + 1e-9
}

pub(crate) fn is_fractional_percent_range(info: &ParamInfo) -> bool {
    if info.kind == ParamValueKind::Int {
        return false;
    }
    let min = info.range.min();
    let max = info.range.max();
    min.is_finite() && max.is_finite() && min >= -10.0 - 1e-9 && max <= 10.0 + 1e-9
}

/// Normalizes Unicode minus (`−`) and resolves decimal vs thousands separators:
/// - Both `,` and `.` present: whichever occurs last is decimal; the earlier separator is stripped.
/// - Multiple `,` with no `.`: `,` is a thousands separator and is stripped.
/// - Single `,` with no `.`: `,` is a decimal comma and becomes `.`.
fn normalize_number_text(s: &str) -> String {
    let s = s.replace('\u{2212}', "-");
    let has_comma = s.contains(',');
    let has_dot = s.contains('.');
    match (has_comma, has_dot) {
        (true, true) => {
            let last_comma = s.rfind(',').unwrap_or(0);
            let last_dot = s.rfind('.').unwrap_or(0);
            if last_comma < last_dot {
                s.replace(',', "")
            } else {
                s.replace('.', "").replace(',', ".")
            }
        }
        (true, false) => {
            if s.matches(',').count() > 1 {
                s.replace(',', "")
            } else {
                s.replace(',', ".")
            }
        }
        _ => s,
    }
}

/// Splits `lower` into `(prefix, parsed_f64, suffix)` where prefix and suffix are whitespace-free
/// lowercase tokens surrounding exactly one valid floating-point literal.
fn split_number_and_affixes(lower: &str) -> Option<(String, f64, String)> {
    let bytes = lower.as_bytes();
    let mut start = None;
    for i in 0..bytes.len() {
        let b = bytes[i];
        let starts_num = b.is_ascii_digit()
            || (matches!(b, b'+' | b'-')
                && bytes
                    .get(i + 1)
                    .is_some_and(|n| n.is_ascii_digit() || *n == b'.'))
            || (b == b'.' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit));
        if starts_num {
            start = Some(i);
            break;
        }
    }
    let start = start?;
    let mut i = start;
    if matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let mut has_digits = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        has_digits = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            has_digits = true;
            i += 1;
        }
    }
    if !has_digits {
        return None;
    }
    // Optional scientific exponent (`e` / `E` followed by optional sign and >= 1 digit).
    if i < bytes.len() && bytes[i] == b'e' {
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        let exp_start = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > exp_start {
            i = j;
        }
    }

    let value: f64 = lower[start..i].parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    let prefix: String = lower[..start]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let suffix: String = lower[i..].chars().filter(|c| !c.is_whitespace()).collect();
    Some((prefix, value, suffix))
}

fn parse_keyword(info: &ParamInfo, compact: &str) -> Option<f64> {
    match compact {
        "default" | "def" => Some(info.default_plain),
        "-inf" | "-infdb" | "-infinity" | "-∞" | "-∞db" | "mute" => {
            let allow_mute = info.unit == ParamUnit::Db
                || ((info.unit == ParamUnit::Percent || custom_unit_is(info.unit, &["gain"]))
                    && info.range.min() <= 0.0);
            allow_mute.then(|| info.range.min())
        }
        "on" | "true" => (info.kind == ParamValueKind::Bool).then_some(1.0),
        "false" => (info.kind == ParamValueKind::Bool).then_some(0.0),
        "off" => {
            if info.unit == ParamUnit::Db {
                Some(info.range.min())
            } else if info.kind == ParamValueKind::Bool
                || (info.range.min() <= 0.0 && info.range.max() >= 0.0)
            {
                Some(0.0)
            } else {
                None
            }
        }
        "c" | "center" | "centre" if info.unit == ParamUnit::Pan => {
            Some(f64::midpoint(info.range.min(), info.range.max()))
        }
        _ => None,
    }
}

fn apply_unit_affixes(info: &ParamInfo, prefix: &str, value: f64, suffix: &str) -> Option<f64> {
    let scaled = match info.unit {
        ParamUnit::Pan => {
            let min = info.range.min();
            let max = info.range.max();
            let center = f64::midpoint(min, max);
            let half = 0.5 * (max - min);
            let is_left = (matches!(prefix, "l" | "left") && matches!(suffix, "" | "%"))
                || (prefix.is_empty() && matches!(suffix, "l" | "left" | "%l" | "%left"));
            let is_right = (matches!(prefix, "r" | "right") && matches!(suffix, "" | "%"))
                || (prefix.is_empty() && matches!(suffix, "r" | "right" | "%r" | "%right"));
            if is_left {
                center - (value.abs() / 100.0) * half
            } else if is_right {
                center + (value.abs() / 100.0) * half
            } else if prefix.is_empty() && suffix.is_empty() {
                value
            } else if prefix.is_empty() && suffix == "%" {
                if is_unit_normalized_range(info) {
                    value / 100.0
                } else {
                    value
                }
            } else {
                return None;
            }
        }
        ParamUnit::Hz => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" | "hz" => value,
                "k" | "khz" => value * 1_000.0,
                _ => return None,
            }
        }
        ParamUnit::Milliseconds => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" | "ms" | "msec" => value,
                "s" | "sec" | "secs" => value * 1_000.0,
                "us" | "µs" | "μs" => value / 1_000.0,
                _ => return None,
            }
        }
        ParamUnit::Seconds => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" | "s" | "sec" | "secs" => value,
                "ms" | "msec" => value / 1_000.0,
                "us" | "µs" | "μs" => value / 1_000_000.0,
                _ => return None,
            }
        }
        ParamUnit::Db => {
            if !prefix.is_empty() || !matches!(suffix, "" | "db") {
                return None;
            }
            value
        }
        ParamUnit::Percent => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" => value,
                "%" | "pct" => {
                    if is_fractional_percent_range(info) {
                        value / 100.0
                    } else {
                        value
                    }
                }
                _ => return None,
            }
        }
        ParamUnit::Semitones => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" | "st" | "semi" | "semitones" => value,
                "oct" | "octaves" => value * 12.0,
                "ct" | "cents" => value / 100.0,
                _ => return None,
            }
        }
        ParamUnit::Degrees => {
            if !prefix.is_empty() || !matches!(suffix, "" | "°" | "deg" | "degrees") {
                return None;
            }
            value
        }
        ParamUnit::Custom(u) => apply_custom_unit(info, u, prefix, value, suffix)?,
        ParamUnit::None => {
            if !prefix.is_empty() {
                return None;
            }
            match suffix {
                "" => value,
                "%" => {
                    if is_unit_normalized_range(info) {
                        value / 100.0
                    } else {
                        value
                    }
                }
                "khz" => value * 1_000.0,
                _ => return None,
            }
        }
    };
    scaled.is_finite().then_some(scaled)
}

fn apply_custom_unit(
    info: &ParamInfo,
    unit: &str,
    prefix: &str,
    value: f64,
    suffix: &str,
) -> Option<f64> {
    if !prefix.is_empty() {
        return None;
    }
    let u_clean: String = unit
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    match u_clean.as_str() {
        "ct" | "cents" => match suffix {
            "" | "ct" | "cents" => Some(value),
            "st" => Some(value * 100.0),
            _ => None,
        },
        "oct" | "octaves" => match suffix {
            "" | "oct" | "octaves" => Some(value),
            "st" => Some(value / 12.0),
            _ => None,
        },
        ":1" | "ratio" => matches!(suffix, "" | ":1").then_some(value),
        "db/oct" | "slope" => matches!(suffix, "" | "db/oct").then_some(value),
        "phase" => match suffix {
            "°" | "deg" if is_unit_normalized_range(info) => Some(value / 360.0),
            "%" if is_unit_normalized_range(info) => Some(value / 100.0),
            "" | "phase" | "°" | "deg" | "%" => Some(value),
            _ => None,
        },
        "note" | "midi" => matches!(suffix, "" | "note" | "midi").then_some(value),
        other => (suffix.is_empty() || suffix == other).then_some(value),
    }
}

fn parse_display_number(info: &ParamInfo, text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }

    let normalized = normalize_number_text(trimmed);
    let lower = normalized.to_ascii_lowercase();
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();

    if matches!(
        compact.as_str(),
        "nan" | "+nan" | "-nan" | "inf" | "+inf" | "infinity" | "+infinity"
    ) {
        return None;
    }

    if let Some(keyword_val) = parse_keyword(info, compact.as_str()) {
        return Some(keyword_val);
    }

    // Note names ("A4", "C#3", "Bb2"): only on Hz or explicit Custom("note" | "midi") params.
    if (info.unit == ParamUnit::Hz || custom_unit_is(info.unit, &["note", "midi"]))
        && let Some(midi) = ValueParser::parse_note_midi(&normalized)
    {
        return Some(if info.unit == ParamUnit::Hz {
            ValueParser::midi_to_hz(midi)
        } else {
            midi
        });
    }

    // Beat/bar fractions ("1/8", "1/8T", "1/8D"): reject malformed "/" inputs immediately so
    // `"1 / 0"` cannot fall through and parse as `1.0`.
    if compact.contains('/') && !compact.ends_with("db/oct") {
        let frac = ValueParser::parse_beat_fraction(&normalized)?;
        if custom_unit_is(info.unit, &["beat", "beats", "bt"]) {
            return Some(frac * 4.0);
        }
        if info.unit == ParamUnit::None
            || custom_unit_is(info.unit, &["bar", "bars", "div", "sync", "phase"])
        {
            return Some(frac);
        }
        return None;
    }

    // Ratio notation ("4:1", "2.5:1"): reject malformed ":" inputs immediately.
    if compact.contains(':') {
        if !(info.unit == ParamUnit::None || custom_unit_is(info.unit, &[":1", "ratio"])) {
            return None;
        }
        let lhs = compact.strip_suffix(":1")?;
        let v: f64 = lhs.parse().ok()?;
        return v.is_finite().then_some(v);
    }

    let (prefix, value, suffix) = split_number_and_affixes(&lower)?;
    apply_unit_affixes(info, &prefix, value, &suffix)
}

fn extract_permissive_number(text: &str) -> Option<f64> {
    let lower = normalize_number_text(text.trim()).to_ascii_lowercase();
    lower.split_whitespace().find_map(|token| {
        let stripped =
            token.trim_matches(|c: char| !c.is_ascii_digit() && !matches!(c, '+' | '-' | '.'));
        if stripped.is_empty() {
            return None;
        }
        stripped.parse::<f64>().ok().filter(|v| v.is_finite())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParamFlags, format_param_value};

    fn info(kind: ParamValueKind, range: ParamRange, unit: ParamUnit) -> ParamInfo {
        ParamInfo {
            id: 0,
            name: "p",
            short_name: "p",
            group: "",
            range,
            default_plain: 0.0,
            flags: ParamFlags::AUTOMATABLE,
            unit,
            kind,
            midi_map: None,
            midi_channel: None,
        }
    }

    fn parse(info: &ParamInfo, text: &str) -> Option<f64> {
        parse_formatted_value(info, text, |v| format_param_value(info, v), true)
    }

    #[test]
    fn built_in_units_round_trip() {
        let hz = info(
            ParamValueKind::Float,
            ParamRange::Logarithmic {
                min: 20.0,
                max: 20_000.0,
            },
            ParamUnit::Hz,
        );
        assert_eq!(parse(&hz, "2.5 kHz"), Some(2_500.0));
        assert_eq!(parse(&hz, "2.5k"), Some(2_500.0));
        assert_eq!(parse(&hz, "2,5k"), Some(2_500.0));
        assert_eq!(parse(&hz, "440 Hz"), Some(440.0));
        // Lenient: a bare number is still read in the display unit.
        assert_eq!(parse(&hz, "440"), Some(440.0));
        assert_eq!(parse(&hz, "99999"), Some(20_000.0));

        let pan = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -1.0,
                max: 1.0,
            },
            ParamUnit::Pan,
        );
        assert_eq!(parse(&pan, "25L"), Some(-0.25));
        assert_eq!(parse(&pan, "50R"), Some(0.5));
        assert_eq!(parse(&pan, "L 50%"), Some(-0.5));
        assert_eq!(parse(&pan, "R 25%"), Some(0.25));
        assert_eq!(parse(&pan, "50 left"), Some(-0.5));
        assert_eq!(parse(&pan, "50 right"), Some(0.5));
        assert_eq!(parse(&pan, "C"), Some(0.0));

        let pct = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 1.0 },
            ParamUnit::Percent,
        );
        assert_eq!(parse(&pct, "50%"), Some(0.5));
    }

    #[test]
    fn pan_supports_both_bipolar_and_unit_ranges() {
        let pan_bipolar = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -1.0,
                max: 1.0,
            },
            ParamUnit::Pan,
        );
        assert_eq!(parse_param_value(&pan_bipolar, "C"), Some(0.0));
        assert_eq!(parse_param_value(&pan_bipolar, "50L"), Some(-0.5));
        assert_eq!(parse_param_value(&pan_bipolar, "50 left"), Some(-0.5));
        assert_eq!(parse_param_value(&pan_bipolar, "25R"), Some(0.25));

        let pan_unit = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 1.0 },
            ParamUnit::Pan,
        );
        assert_eq!(parse_param_value(&pan_unit, "C"), Some(0.5));
        assert_eq!(parse_param_value(&pan_unit, "center"), Some(0.5));
        assert_eq!(parse_param_value(&pan_unit, "50L"), Some(0.25));
        assert_eq!(parse_param_value(&pan_unit, "L 50%"), Some(0.25));
        assert_eq!(parse_param_value(&pan_unit, "100L"), Some(0.0));
        assert_eq!(parse_param_value(&pan_unit, "50R"), Some(0.75));
        assert_eq!(parse_param_value(&pan_unit, "100R"), Some(1.0));
    }

    #[test]
    fn strict_validation_rejects_junk_suffixes_bad_fractions_and_wrong_keywords() {
        let hz = info(
            ParamValueKind::Float,
            ParamRange::Logarithmic {
                min: 20.0,
                max: 20_000.0,
            },
            ParamUnit::Hz,
        );
        assert_eq!(parse_param_value(&hz, "100foo"), None);
        assert_eq!(parse_param_value(&hz, "1 / 0"), None);
        assert_eq!(parse_param_value(&hz, "-inf"), None);
        assert_eq!(parse_param_value(&hz, "mute"), None);
        assert_eq!(parse_param_value(&hz, "on"), None);
        assert_eq!(parse_param_value(&hz, "off"), None);
        assert_eq!(parse_param_value(&hz, "100 200"), None);

        let db = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -96.0,
                max: 12.0,
            },
            ParamUnit::Db,
        );
        assert_eq!(parse_param_value(&db, "A4"), None);
        assert_eq!(parse_param_value(&db, "a4"), None);
        assert_eq!(parse_param_value(&db, "-6foo"), None);
        assert_eq!(parse_param_value(&db, "on"), None);

        let plain = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 100.0,
            },
            ParamUnit::None,
        );
        // Note names are NOT parsed on arbitrary dimensionless params.
        assert_eq!(parse_param_value(&plain, "A4"), None);
        assert_eq!(parse_param_value(&plain, "1 / 0"), None);
        assert_eq!(parse_param_value(&plain, "100foo"), None);
    }

    #[test]
    fn thousands_separators_and_decimal_commas_parse_cleanly() {
        let hz = info(
            ParamValueKind::Float,
            ParamRange::Logarithmic {
                min: 20.0,
                max: 2_000_000.0,
            },
            ParamUnit::Hz,
        );
        assert_eq!(parse_param_value(&hz, "1,234.5 Hz"), Some(1_234.5));
        assert_eq!(parse_param_value(&hz, "1,234,567"), Some(1_234_567.0));
        assert_eq!(parse_param_value(&hz, "2,5k"), Some(2_500.0));
        assert_eq!(parse_param_value(&hz, "1.234,5 Hz"), Some(1_234.5));

        let db = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -96.0,
                max: 12.0,
            },
            ParamUnit::Db,
        );
        assert_eq!(parse_param_value(&db, "\u{2212}6,5 dB"), Some(-6.5));
    }

    #[test]
    fn percent_respects_zero_to_one_vs_zero_to_hundred_range() {
        let pct_unit = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 1.0 },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&pct_unit, "50%"), Some(0.5));
        assert_eq!(parse_param_value(&pct_unit, "mute"), Some(0.0));
        assert_eq!(parse_param_value(&pct_unit, "off"), Some(0.0));

        let pct_100 = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 100.0,
            },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&pct_100, "50%"), Some(50.0));
        assert_eq!(parse_param_value(&pct_100, "75,5%"), Some(75.5));

        let boost_0_2 = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 2.0 },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&boost_0_2, "0%"), Some(0.0));
        assert_eq!(parse_param_value(&boost_0_2, "51%"), Some(0.51));
        assert_eq!(parse_param_value(&boost_0_2, "100%"), Some(1.0));
        assert_eq!(parse_param_value(&boost_0_2, "200%"), Some(2.0));

        let boost_bipolar = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -2.0,
                max: 2.0,
            },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&boost_bipolar, "-200%"), Some(-2.0));
        assert_eq!(parse_param_value(&boost_bipolar, "-50%"), Some(-0.5));
        assert_eq!(parse_param_value(&boost_bipolar, "150%"), Some(1.5));
        assert_eq!(parse_param_value(&boost_bipolar, "200%"), Some(2.0));

        let int_0_2 = info(
            ParamValueKind::Int,
            ParamRange::Discrete { min: 0, max: 2 },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&int_0_2, "0%"), Some(0.0));
        assert_eq!(parse_param_value(&int_0_2, "1%"), Some(1.0));
        assert_eq!(parse_param_value(&int_0_2, "2%"), Some(2.0));

        let int_0_100 = info(
            ParamValueKind::Int,
            ParamRange::Discrete { min: 0, max: 100 },
            ParamUnit::Percent,
        );
        assert_eq!(parse_param_value(&int_0_100, "0%"), Some(0.0));
        assert_eq!(parse_param_value(&int_0_100, "50%"), Some(50.0));
        assert_eq!(parse_param_value(&int_0_100, "100%"), Some(100.0));
    }

    #[test]
    fn percent_format_parse_format_roundtrip_across_ranges() {
        let assert_roundtrip = |p: &ParamInfo, value: f64, expected_text: Option<&str>| {
            let text1 = format_param_value(p, value);
            if let Some(want) = expected_text {
                assert_eq!(text1, want, "format({value}) for range {:?}", p.range);
            }
            let parsed_lenient = parse(p, &text1).unwrap_or_else(|| {
                panic!("lenient parse failed for {text1:?} (range {:?})", p.range)
            });
            let text2 = format_param_value(p, parsed_lenient);
            assert_eq!(
                text2, text1,
                "lenient roundtrip mismatch for {value} -> {text1:?} -> {parsed_lenient} -> {text2:?} (range {:?})",
                p.range
            );

            let parsed_strict =
                parse_formatted_value(p, &text1, |v| format_param_value(p, v), false)
                    .unwrap_or_else(|| {
                        panic!("strict parse failed for {text1:?} (range {:?})", p.range)
                    });
            assert_eq!(
                format_param_value(p, parsed_strict),
                text1,
                "strict roundtrip mismatch for {value} (range {:?})",
                p.range
            );

            let parsed_direct = parse_param_value(p, &text1).unwrap_or_else(|| {
                panic!("direct parse failed for {text1:?} (range {:?})", p.range)
            });
            assert_eq!(
                format_param_value(p, parsed_direct),
                text1,
                "direct roundtrip mismatch for {value} (range {:?})",
                p.range
            );
        };

        let unit_0_1 = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 1.0 },
            ParamUnit::Percent,
        );
        assert_roundtrip(&unit_0_1, 0.0, Some("0%"));
        assert_roundtrip(&unit_0_1, 0.022_727_27, Some("2%"));
        assert_roundtrip(&unit_0_1, 0.5, Some("50%"));
        assert_roundtrip(&unit_0_1, 1.0, Some("100%"));

        let unit_bipolar = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -1.0,
                max: 1.0,
            },
            ParamUnit::Percent,
        );
        assert_roundtrip(&unit_bipolar, -1.0, Some("-100%"));
        assert_roundtrip(&unit_bipolar, -0.5, Some("-50%"));
        assert_roundtrip(&unit_bipolar, -0.004, Some("0%"));
        assert_roundtrip(&unit_bipolar, 0.0, Some("0%"));
        assert_roundtrip(&unit_bipolar, 0.5, Some("50%"));
        assert_roundtrip(&unit_bipolar, 1.0, Some("100%"));

        let pct_0_100 = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 100.0,
            },
            ParamUnit::Percent,
        );
        // Regression for 0..100 percent ranges (e.g. clap-validator param-conversions).
        assert_roundtrip(&pct_0_100, 0.0, Some("0%"));
        assert_roundtrip(&pct_0_100, 2.272_727, Some("2%"));
        assert_roundtrip(&pct_0_100, 50.0, Some("50%"));
        assert_roundtrip(&pct_0_100, 100.0, Some("100%"));

        let pct_bipolar = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -100.0,
                max: 100.0,
            },
            ParamUnit::Percent,
        );
        assert_roundtrip(&pct_bipolar, -100.0, Some("-100%"));
        assert_roundtrip(&pct_bipolar, -2.272_727, Some("-2%"));
        assert_roundtrip(&pct_bipolar, -0.5, Some("0%"));
        assert_roundtrip(&pct_bipolar, -0.1, Some("0%"));
        assert_roundtrip(&pct_bipolar, 0.0, Some("0%"));
        assert_roundtrip(&pct_bipolar, 2.272_727, Some("2%"));
        assert_roundtrip(&pct_bipolar, 100.0, Some("100%"));

        let boost_0_2 = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 2.0 },
            ParamUnit::Percent,
        );
        assert_roundtrip(&boost_0_2, 0.0, Some("0%"));
        assert_roundtrip(&boost_0_2, 0.505_050_505_050_505_1, Some("51%"));
        assert_eq!(parse(&boost_0_2, "51%"), Some(0.51));
        assert_roundtrip(&boost_0_2, 1.0, Some("100%"));
        assert_roundtrip(&boost_0_2, 2.0, Some("200%"));

        let boost_bipolar = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -2.0,
                max: 2.0,
            },
            ParamUnit::Percent,
        );
        assert_roundtrip(&boost_bipolar, -2.0, Some("-200%"));
        assert_roundtrip(&boost_bipolar, -0.5, Some("-50%"));
        assert_roundtrip(&boost_bipolar, -0.004, Some("0%"));
        assert_roundtrip(&boost_bipolar, 0.0, Some("0%"));
        assert_roundtrip(&boost_bipolar, 1.0, Some("100%"));
        assert_roundtrip(&boost_bipolar, 2.0, Some("200%"));

        let int_0_2 = info(
            ParamValueKind::Int,
            ParamRange::Discrete { min: 0, max: 2 },
            ParamUnit::Percent,
        );
        assert_roundtrip(&int_0_2, 0.0, Some("0%"));
        assert_roundtrip(&int_0_2, 1.0, Some("1%"));
        assert_roundtrip(&int_0_2, 2.0, Some("2%"));

        let int_0_100 = info(
            ParamValueKind::Int,
            ParamRange::Discrete { min: 0, max: 100 },
            ParamUnit::Percent,
        );
        assert_roundtrip(&int_0_100, 0.0, Some("0%"));
        assert_roundtrip(&int_0_100, 50.0, Some("50%"));
        assert_roundtrip(&int_0_100, 100.0, Some("100%"));

        // Dense sweep across all continuous ranges to verify no sample point breaks round-tripping.
        for p in [
            &unit_0_1,
            &unit_bipolar,
            &boost_0_2,
            &boost_bipolar,
            &pct_0_100,
            &pct_bipolar,
        ] {
            let min = p.range.min();
            let max = p.range.max();
            for step in 0..=44 {
                let v = min + (max - min) * (f64::from(step) / 44.0);
                assert_roundtrip(p, v, None);
            }
        }
    }

    #[test]
    fn time_auto_converts_between_us_ms_and_seconds() {
        let ms = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 5_000.0,
            },
            ParamUnit::Milliseconds,
        );
        assert_eq!(parse_param_value(&ms, "500us"), Some(0.5));
        assert_eq!(parse_param_value(&ms, "500 µs"), Some(0.5));
        assert_eq!(parse_param_value(&ms, "250ms"), Some(250.0));
        assert_eq!(parse_param_value(&ms, "0.25s"), Some(250.0));
        assert_eq!(parse_param_value(&ms, "0,5 s"), Some(500.0));

        let sec = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 10.0,
            },
            ParamUnit::Seconds,
        );
        assert_eq!(parse_param_value(&sec, "500us"), Some(0.0005));
        assert_eq!(parse_param_value(&sec, "250ms"), Some(0.25));
        assert_eq!(parse_param_value(&sec, "0.25s"), Some(0.25));
    }

    #[test]
    fn decibels_bool_keywords_unicode_minus_and_default() {
        let mut db = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -96.0,
                max: 12.0,
            },
            ParamUnit::Db,
        );
        db.default_plain = 0.0;
        assert_eq!(parse_param_value(&db, "-6db"), Some(-6.0));
        assert_eq!(parse_param_value(&db, "\u{2212}6,5 dB"), Some(-6.5));
        assert_eq!(parse_param_value(&db, "-inf"), Some(-96.0));
        assert_eq!(parse_param_value(&db, "-inf dB"), Some(-96.0));
        assert_eq!(parse_param_value(&db, "off"), Some(-96.0));
        assert_eq!(parse_param_value(&db, "mute"), Some(-96.0));
        assert_eq!(parse_param_value(&db, "default"), Some(0.0));
        assert_eq!(parse_param_value(&db, "def"), Some(0.0));
        assert_eq!(parse_param_value(&db, "inf"), None);
        assert_eq!(parse_param_value(&db, "NaN"), None);

        let b = info(
            ParamValueKind::Bool,
            ParamRange::Discrete { min: 0, max: 1 },
            ParamUnit::None,
        );
        assert_eq!(parse_param_value(&b, "on"), Some(1.0));
        assert_eq!(parse_param_value(&b, "true"), Some(1.0));
        assert_eq!(parse_param_value(&b, "off"), Some(0.0));
        assert_eq!(parse_param_value(&b, "false"), Some(0.0));
    }

    #[test]
    fn note_names_parse_to_hz_and_midi() {
        let hz = info(
            ParamValueKind::Float,
            ParamRange::Logarithmic {
                min: 20.0,
                max: 20_000.0,
            },
            ParamUnit::Hz,
        );
        let a4 = parse_param_value(&hz, "A4").expect("A4 -> Hz");
        assert!((a4 - 440.0).abs() < 1e-9);
        let csharp3 = parse_param_value(&hz, "C#3").expect("C#3 -> Hz");
        let want_cs3 = 440.0 * 2.0_f64.powf((49.0 - 69.0) / 12.0);
        assert!((csharp3 - want_cs3).abs() < 1e-9);
        let bb2 = parse_param_value(&hz, "Bb2").expect("Bb2 -> Hz");
        let want_bb2 = 440.0 * 2.0_f64.powf((46.0 - 69.0) / 12.0);
        assert!((bb2 - want_bb2).abs() < 1e-9);

        let note = info(
            ParamValueKind::Int,
            ParamRange::Discrete { min: 0, max: 127 },
            ParamUnit::Custom("note"),
        );
        assert_eq!(parse_param_value(&note, "A4"), Some(69.0));
        assert_eq!(parse_param_value(&note, "C#3"), Some(49.0));
        assert_eq!(parse_param_value(&note, "Bb2"), Some(46.0));
    }

    #[test]
    fn beat_fractions_and_custom_units() {
        let div = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 4.0 },
            ParamUnit::None,
        );
        assert_eq!(parse_param_value(&div, "1/8"), Some(0.125));
        let triplet = parse_param_value(&div, "1/8T").expect("1/8T");
        assert!((triplet - (1.0 / 12.0)).abs() < 1e-12);
        assert_eq!(parse_param_value(&div, "1/8D"), Some(0.1875));

        let beats = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 0.0,
                max: 16.0,
            },
            ParamUnit::Custom("beats"),
        );
        assert_eq!(parse_param_value(&beats, "1/8"), Some(0.5));
        assert_eq!(parse_param_value(&beats, "1/8D"), Some(0.75));

        let ratio = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 1.0,
                max: 20.0,
            },
            ParamUnit::Custom(":1"),
        );
        assert_eq!(parse_param_value(&ratio, "4:1"), Some(4.0));

        let slope = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 6.0,
                max: 48.0,
            },
            ParamUnit::Custom("dB/oct"),
        );
        assert_eq!(parse_param_value(&slope, "24 dB/oct"), Some(24.0));

        let phase = info(
            ParamValueKind::Float,
            ParamRange::Linear { min: 0.0, max: 1.0 },
            ParamUnit::Custom("phase"),
        );
        assert_eq!(parse_param_value(&phase, "180°"), Some(0.5));

        let cents = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -100.0,
                max: 100.0,
            },
            ParamUnit::Custom("ct"),
        );
        assert_eq!(parse_param_value(&cents, "-25ct"), Some(-25.0));
        assert_eq!(parse_param_value(&cents, "0.5st"), Some(50.0));

        let oct = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: -4.0,
                max: 4.0,
            },
            ParamUnit::Custom("oct"),
        );
        assert_eq!(parse_param_value(&oct, "-12st"), Some(-1.0));
    }

    #[test]
    fn discrete_search_uses_the_formatter() {
        let mode = info(
            ParamValueKind::Enum,
            ParamRange::Enum { count: 3 },
            ParamUnit::None,
        );
        let names = ["Clean", "Warm", "Hot"];
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let fmt = |v: f64| names[v as usize].to_string();
        assert_eq!(parse_formatted_value(&mode, "warm", fmt, false), Some(1.0));
        assert_eq!(parse_formatted_value(&mode, "Nope", fmt, false), None);
    }

    #[test]
    fn custom_formatter_rejects_non_round_trip_numbers() {
        let ratio = info(
            ParamValueKind::Float,
            ParamRange::Linear {
                min: 1.0,
                max: 20.0,
            },
            ParamUnit::None,
        );
        let fmt = |v: f64| format!("x{v:.1}");
        assert_eq!(parse_formatted_value(&ratio, "x4.0", fmt, false), Some(4.0));
        assert_eq!(parse_formatted_value(&ratio, "4", fmt, false), None);
    }
}
