//! Checked 32-bit packed `SemVer` encoding for Audio Unit and AAX plugins.
//!
//! Both Apple Core Audio Audio Units (`AudioComponentDescription.version` /
//! `AudioComponents[].version`) and Avid AAX (`version_packed`) encode a
//! `MAJOR.MINOR.PATCH` version into a 32-bit unsigned integer:
//!
//! ```text
//! ((major as u32) << 16) | ((minor as u32) << 8) | (patch as u32)
//! ```
//!
//! Because `minor` and `patch` occupy 8 bits each and `major` occupies 16 bits,
//! any value outside `major <= 65535`, `minor <= 255`, `patch <= 255` would
//! silently wrap or clamp and break host validation caches. This module parses
//! strict `SemVer` 2.0.0 strings (`MAJOR.MINOR.PATCH[-prerelease][+build]`)
//! and rejects out-of-range or malformed inputs explicitly.

use std::fmt;

/// Maximum major version representable in the 16-bit packed field.
pub const MAX_PACKED_MAJOR: u32 = 0xFFFF;
/// Maximum minor version representable in the 8-bit packed field.
pub const MAX_PACKED_MINOR: u32 = 0xFF;
/// Maximum patch version representable in the 8-bit packed field.
pub const MAX_PACKED_PATCH: u32 = 0xFF;

/// Failure returned by [`try_pack_semver`] when a version string cannot be
/// losslessly encoded into a 32-bit AU/AAX packed version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PackedVersionError {
    /// Input is not a valid `SemVer` 2.0.0 string
    /// (`MAJOR.MINOR.PATCH[-prerelease][+build]`).
    InvalidFormat,
    /// `major` exceeds [`MAX_PACKED_MAJOR`] (`65535`).
    MajorOutOfRange {
        /// Parsed major version component (saturated to `u32::MAX` on overflow).
        major: u32,
    },
    /// `minor` exceeds [`MAX_PACKED_MINOR`] (`255`).
    MinorOutOfRange {
        /// Parsed minor version component (saturated to `u32::MAX` on overflow).
        minor: u32,
    },
    /// `patch` exceeds [`MAX_PACKED_PATCH`] (`255`).
    PatchOutOfRange {
        /// Parsed patch version component (saturated to `u32::MAX` on overflow).
        patch: u32,
    },
}

impl fmt::Display for PackedVersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::InvalidFormat => {
                f.write_str("invalid SemVer string (expected MAJOR.MINOR.PATCH)")
            }
            Self::MajorOutOfRange { major } => {
                write!(
                    f,
                    "major version {major} exceeds packed 16-bit maximum ({MAX_PACKED_MAJOR})"
                )
            }
            Self::MinorOutOfRange { minor } => {
                write!(
                    f,
                    "minor version {minor} exceeds packed 8-bit maximum ({MAX_PACKED_MINOR})"
                )
            }
            Self::PatchOutOfRange { patch } => {
                write!(
                    f,
                    "patch version {patch} exceeds packed 8-bit maximum ({MAX_PACKED_PATCH})"
                )
            }
        }
    }
}

impl std::error::Error for PackedVersionError {}

/// Parse one non-empty `SemVer` numeric component from `bytes[start..end]`.
/// Rejects empty segments, non-ASCII digits, and leading zeros (per `SemVer`
/// 2.0.0 §2: `"0"` is valid, `"01"` / `"00"` are rejected).
/// Saturates at `u32::MAX` so huge numbers report `*OutOfRange` rather than
/// wrapping or misreporting `InvalidFormat`.
const fn parse_semver_u32(bytes: &[u8], start: usize, end: usize) -> Option<u32> {
    if start >= end {
        return None;
    }
    if end - start > 1 && bytes[start] == b'0' {
        return None;
    }
    let mut acc: u32 = 0;
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.saturating_mul(10).saturating_add((b - b'0') as u32);
        i += 1;
    }
    Some(acc)
}

/// Validate a dot-separated list of non-empty `[0-9A-Za-z-]+` `SemVer`
/// identifiers in `bytes[start..end]`.
///
/// When `disallow_numeric_leading_zero` is true (prerelease identifiers per
/// `SemVer` 2.0.0 §9), purely numeric segments longer than 1 digit must not
/// start with `'0'`. Build metadata (§10) allows leading zeros.
const fn validate_semver_identifiers(
    bytes: &[u8],
    start: usize,
    end: usize,
    disallow_numeric_leading_zero: bool,
) -> bool {
    if start >= end {
        return false;
    }
    let mut seg_start = start;
    let mut i = start;
    while i <= end {
        if i == end || bytes[i] == b'.' {
            if seg_start >= i {
                // Empty segment (leading `.`, trailing `.`, or `..`).
                return false;
            }
            let mut all_digits = true;
            let mut k = seg_start;
            while k < i {
                let b = bytes[k];
                if !b.is_ascii_alphanumeric() && b != b'-' {
                    return false;
                }
                if !b.is_ascii_digit() {
                    all_digits = false;
                }
                k += 1;
            }
            if disallow_numeric_leading_zero
                && all_digits
                && i - seg_start > 1
                && bytes[seg_start] == b'0'
            {
                return false;
            }
            seg_start = i + 1;
        }
        i += 1;
    }
    true
}

/// Validate optional `-<prerelease>` and `+<build>` metadata in
/// `bytes[suffix_start..bytes.len()]` per `SemVer` 2.0.0 §9–§10.
const fn validate_semver_suffix(bytes: &[u8], suffix_start: usize) -> bool {
    let end = bytes.len();
    if suffix_start >= end {
        return true;
    }
    match bytes[suffix_start] {
        b'-' => {
            // Optional `+build` may follow `-prerelease`.
            let mut plus_pos: Option<usize> = None;
            let mut i = suffix_start + 1;
            while i < end {
                if bytes[i] == b'+' {
                    plus_pos = Some(i);
                    break;
                }
                i += 1;
            }
            match plus_pos {
                Some(p) => {
                    validate_semver_identifiers(bytes, suffix_start + 1, p, true)
                        && validate_semver_identifiers(bytes, p + 1, end, false)
                }
                None => validate_semver_identifiers(bytes, suffix_start + 1, end, true),
            }
        }
        b'+' => validate_semver_identifiers(bytes, suffix_start + 1, end, false),
        _ => false,
    }
}

/// Parse a `SemVer` 2.0.0 string (`MAJOR.MINOR.PATCH[-prerelease][+build]`) and
/// pack it into `(major << 16) | (minor << 8) | patch`.
///
/// Validates optional `-prerelease` and `+build` metadata suffixes per `SemVer`
/// 2.0.0 and strips them before encoding numeric components, so
/// `"1.2.3-beta.1"` encodes `(1, 2, 3)`. Leading/trailing whitespace and
/// leading zeros in numeric components are rejected.
///
/// # Errors
///
/// Returns [`PackedVersionError::InvalidFormat`] if the string is not a valid
/// `SemVer` 2.0.0 string, and [`PackedVersionError::MajorOutOfRange`],
/// [`PackedVersionError::MinorOutOfRange`], or
/// [`PackedVersionError::PatchOutOfRange`] when any component exceeds the
/// 16/8/8-bit packed bounds (`65535.255.255`).
pub const fn try_pack_semver(version: &str) -> Result<u32, PackedVersionError> {
    let bytes = version.as_bytes();
    let end = bytes.len();
    if end == 0 {
        return Err(PackedVersionError::InvalidFormat);
    }

    // Locate optional `-prerelease` or `+build` metadata before splitting on `.`,
    // because prerelease/build identifiers commonly contain dots (e.g. `1.2.3-beta.1`).
    let mut core_end = end;
    let mut i = 0;
    while i < end {
        if bytes[i] == b'-' || bytes[i] == b'+' {
            core_end = i;
            break;
        }
        i += 1;
    }

    if !validate_semver_suffix(bytes, core_end) {
        return Err(PackedVersionError::InvalidFormat);
    }

    // Locate the two `.` separators in `bytes[0..core_end]`.
    let mut dot1: Option<usize> = None;
    let mut dot2: Option<usize> = None;
    let mut j = 0;
    while j < core_end {
        if bytes[j] == b'.' {
            if dot1.is_none() {
                dot1 = Some(j);
            } else if dot2.is_none() {
                dot2 = Some(j);
            } else {
                // More than 3 numeric components (e.g. `1.2.3.4`).
                return Err(PackedVersionError::InvalidFormat);
            }
        }
        j += 1;
    }

    let (Some(d1), Some(d2)) = (dot1, dot2) else {
        return Err(PackedVersionError::InvalidFormat);
    };

    let Some(major) = parse_semver_u32(bytes, 0, d1) else {
        return Err(PackedVersionError::InvalidFormat);
    };
    let Some(minor) = parse_semver_u32(bytes, d1 + 1, d2) else {
        return Err(PackedVersionError::InvalidFormat);
    };
    let Some(patch) = parse_semver_u32(bytes, d2 + 1, core_end) else {
        return Err(PackedVersionError::InvalidFormat);
    };

    if major > MAX_PACKED_MAJOR {
        return Err(PackedVersionError::MajorOutOfRange { major });
    }
    if minor > MAX_PACKED_MINOR {
        return Err(PackedVersionError::MinorOutOfRange { minor });
    }
    if patch > MAX_PACKED_PATCH {
        return Err(PackedVersionError::PatchOutOfRange { patch });
    }

    Ok((major << 16) | (minor << 8) | patch)
}

/// Const-evaluable wrapper around [`try_pack_semver`] that fails compilation
/// when evaluated in a `const` context (or panics at runtime) if `version` is
/// malformed or overflows `65535.255.255`.
///
/// # Panics
///
/// Panics if `version` is not a valid `MAJOR.MINOR.PATCH[-prerelease][+build]`
/// string or if `major > 65535`, `minor > 255`, or `patch > 255`.
#[must_use]
pub const fn pack_semver_const(version: &str) -> u32 {
    match try_pack_semver(version) {
        Ok(packed) => packed,
        Err(PackedVersionError::InvalidFormat) => {
            panic!("invalid SemVer string for packed AU/AAX version (expected MAJOR.MINOR.PATCH)")
        }
        Err(PackedVersionError::MajorOutOfRange { .. }) => {
            panic!("plugin major version exceeds 65535 (16-bit packed AU/AAX limit)")
        }
        Err(PackedVersionError::MinorOutOfRange { .. }) => {
            panic!("plugin minor version exceeds 255 (8-bit packed AU/AAX limit)")
        }
        Err(PackedVersionError::PatchOutOfRange { .. }) => {
            panic!("plugin patch version exceeds 255 (8-bit packed AU/AAX limit)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONST_PACKED_SAMPLE: u32 = pack_semver_const("1.4.0");
    const CONST_PACKED_MAX: u32 = pack_semver_const("65535.255.255");
    const CONST_PACKED_PRERELEASE: u32 = pack_semver_const("1.2.3-beta.1");

    #[test]
    fn packs_valid_and_boundary_versions() {
        assert_eq!(CONST_PACKED_SAMPLE, (1 << 16) | (4 << 8));
        assert_eq!(CONST_PACKED_MAX, 0xFFFF_FFFF);
        assert_eq!(CONST_PACKED_PRERELEASE, 0x0001_0203);

        assert_eq!(try_pack_semver("0.0.0"), Ok(0));
        assert_eq!(try_pack_semver("1.4.0"), Ok((1 << 16) | (4 << 8)));
        assert_eq!(try_pack_semver("2.10.5"), Ok(0x0002_0A05));
        assert_eq!(try_pack_semver("65535.255.255"), Ok(0xFFFF_FFFF));
    }

    #[test]
    fn validates_and_strips_prerelease_and_build_metadata() {
        for valid in [
            "1.2.3-beta",
            "1.2.3-beta.1",
            "1.2.3-0",
            "1.2.3-0a",
            "1.2.3-beta-1",
            "1.2.3+build.42",
            "1.2.3+build-with-dash",
            "1.2.3+001",
            "1.2.3-rc.1+2026",
            "1.2.3-rc.1+20261225.abc",
        ] {
            assert_eq!(
                try_pack_semver(valid),
                Ok(0x0001_0203),
                "input {valid:?} should be accepted"
            );
        }
    }

    #[test]
    fn rejects_overflowing_components() {
        assert_eq!(
            try_pack_semver("65536.0.0"),
            Err(PackedVersionError::MajorOutOfRange { major: 65536 })
        );
        assert_eq!(
            try_pack_semver("0.256.0"),
            Err(PackedVersionError::MinorOutOfRange { minor: 256 })
        );
        assert_eq!(
            try_pack_semver("0.7.256"),
            Err(PackedVersionError::PatchOutOfRange { patch: 256 })
        );
        assert_eq!(
            try_pack_semver("0.99999999999999999.0"),
            Err(PackedVersionError::MinorOutOfRange { minor: u32::MAX })
        );
    }

    #[test]
    fn rejects_malformed_leading_zero_whitespace_and_bad_suffix_versions() {
        for bad in [
            "",
            "   ",
            " 1.4.2 ",
            " 1.4.2",
            "1.4.2 ",
            "1.4.2\n",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "00.0.0",
            "1.2.3-01",
            "1.2.3-beta.01",
            "1",
            "1.2",
            "1.2.3.4",
            "1..3",
            "1.2.a",
            "1.2.3-",
            "1.2.3+",
            "1.2.3-+",
            "1.2.3-rc+",
            "1.2.3-beta..1",
            "1.2.3-.1",
            "1.2.3-beta.",
            "1.2.3-foo bar",
            "1.2.3-é",
            "1.2.3-<bad>&",
            "1.2.3+a..b",
            "1.2.3+a+b",
            "1.2.3+foo bar",
            "1.2.3+<bad>&",
            "-1.2.3",
            "1.-2.3",
            "1.2.-3",
            "v1.2.3",
        ] {
            assert_eq!(
                try_pack_semver(bad),
                Err(PackedVersionError::InvalidFormat),
                "input {bad:?} should fail format validation"
            );
        }
    }
}
