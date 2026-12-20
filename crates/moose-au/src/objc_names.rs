//! Deterministic version- and hash-suffixed Objective-C class names for `AUv2`.
//!
//! Shared between `build.rs` (`#[path = "src/objc_names.rs"]`) and unit tests
//! in `moose-au`. Every installed `.component` bundle loads into the same host
//! process (`libobjc` keeps a single global class table), so colliding class
//! names across plugins, Moose versions, or sanitized plugin IDs cause
//! `[NSBundle classNamed:]` to return `nil` for the losing plugin.

/// Deterministic 64-bit FNV-1a hash over `(plugin_id, pkg_version, shim_salt)`.
#[must_use]
pub(crate) fn fnv1a_hash_parts(parts: &[&[u8]]) -> u64 {
    const OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01B3;
    let mut hash = OFFSET_BASIS;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
        // Domain separator between parts so ("ab", "c") != ("a", "bc").
        hash ^= 0xFF;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn sanitize_objc_component(input: &str, fallback: &str) -> String {
    if input.is_empty() {
        return fallback.to_string();
    }
    input
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Generate unique Objective-C class names `(view_factory, fixed_container)`
/// incorporating the sanitized plugin ID, crate version, and a 12-hex-digit
/// deterministic hash of `(plugin_id, pkg_version, shim_source)`.
#[must_use]
pub(crate) fn objc_class_names(
    plugin_id: &str,
    pkg_version: &str,
    shim_source: &[u8],
) -> (String, String) {
    let id_part = sanitize_objc_component(plugin_id, "default");
    let ver_part = sanitize_objc_component(pkg_version, "0");
    let hash = fnv1a_hash_parts(&[plugin_id.as_bytes(), pkg_version.as_bytes(), shim_source]);
    let suffix = format!("{id_part}_v{ver_part}_{:012x}", hash & 0xFFFF_FFFF_FFFF);
    (
        format!("MooseAUCocoaViewProxy_{suffix}"),
        format!("MooseAuFixedContainer_{suffix}"),
    )
}
