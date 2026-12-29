//! Canonical plugin-state wire format.
//!
//! Lives in `moose-utils` (rather than `moose-core`) so build-time
//! tools - `cargo-moose` emits factory-preset files containing this
//! envelope at install time - can produce byte-identical blobs
//! without inheriting `moose-core`'s runtime dependency chain.
//! `moose-core::state` re-exports everything here and layers the
//! plugin-coupled helpers (`apply_state`, `snapshot_plugin`, ...)
//! on top.

use crate::state_stream::Rows;

/// Magic bytes for state identification.
pub(crate) const STATE_MAGIC: &[u8; 4] = b"OAST";
/// Envelope v1: numeric-ID parameter entries.
pub const STATE_VERSION_V1: u32 = 1;
/// Envelope v2: schema-versioned, string-keyed parameter entries with numeric fallback IDs.
pub const STATE_VERSION_V2: u32 = 2;

/// Serialize plugin state in canonical OAST v1 format: numeric parameter IDs + extra + persist.
/// Empty `extra` slice serializes as the same `0u64` length-prefix that an
/// absent extra block would, so callers don't need an `Option`
/// wrapper to express "no extra state".
#[must_use]
pub fn serialize_state(
    plugin_id_hash: u64,
    param_ids: &[u32],
    param_values: &[f64],
    extra: &[u8],
    persist: &[u8],
) -> Vec<u8> {
    Rows::Numeric(param_ids, param_values).serialize(plugin_id_hash, extra, persist)
}

/// Serialize plugin state in OAST v2 format: schema version + string-keyed
/// parameter entries (carrying both stable string ID and fallback numeric ID)
/// + extra + persist.
///
/// # Panics
/// Panics if any parameter string key exceeds `u16::MAX` bytes.
#[must_use]
pub fn serialize_state_v2(
    plugin_id_hash: u64,
    schema_version: u32,
    named_params: &[(&str, u32, f64)],
    extra: &[u8],
    persist: &[u8],
) -> Vec<u8> {
    Rows::Entries(Some(schema_version), named_params).serialize(plugin_id_hash, extra, persist)
}

/// Serialize the envelope a plugin's state schema calls for - the one
/// writer every preset and session save goes through.
///
/// `schema_version == 0` writes OAST v1, byte-identical to
/// [`serialize_state`] (string IDs are dropped), so plugins that never opted
/// into schema versioning keep producing files older builds can read.
/// `schema_version >= 1` writes OAST v2 via [`serialize_state_v2`], carrying
/// the schema version and each entry's stable string ID beside its numeric
/// fallback ID. Entries are `(string_id, numeric_id, value)`; an empty
/// string ID round-trips by numeric ID only.
///
/// # Panics
/// On the v2 path, panics if a string ID exceeds `u16::MAX` bytes.
#[must_use]
pub fn serialize_state_for_schema(
    plugin_id_hash: u64,
    schema_version: u32,
    entries: &[(&str, u32, f64)],
    extra: &[u8],
    persist: &[u8],
) -> Vec<u8> {
    Rows::Entries((schema_version != 0).then_some(schema_version), entries).serialize(
        plugin_id_hash,
        extra,
        persist,
    )
}

/// A string-keyed parameter entry decoded from an OAST v2 envelope, keeping
/// its optional numeric fallback ID attached so resolving the string key never
/// leaks the fallback onto another parameter that later reused the old ID.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedParam {
    pub key: String,
    pub fallback_id: Option<u32>,
    pub value: f64,
}

impl NamedParam {
    /// Construct a named parameter with no numeric fallback (e.g. from a
    /// schema migration step).
    #[must_use]
    pub fn new(key: impl Into<String>, value: f64) -> Self {
        Self {
            key: key.into(),
            fallback_id: None,
            value,
        }
    }
}

/// Deserialized state.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeserializedState {
    /// Numeric-ID parameter entries (OAST v1 entries, unnamed OAST v2 entries,
    /// or the resolved output of `resolve_named_params`).
    pub params: Vec<(u32, f64)>,
    /// String-keyed parameter entries decoded from OAST v2 envelopes. Empty
    /// for v1 envelopes and after `resolve_named_params`.
    pub named_params: Vec<NamedParam>,
    /// Plugin-defined state schema version from OAST v2 (`0` for v1 envelopes).
    pub schema_version: u32,
    pub extra: Option<Vec<u8>>,
    /// `#[persist]`-field bytes (a keyed blob the `Params` derive
    /// produces). Empty when the plugin has no persist fields, or the
    /// envelope predates persistence.
    pub persist: Vec<u8>,
}

/// Outcome of [`parse_state`]: what the bytes turned out to be.
/// Splits the causes [`deserialize_state`] collapses into one `None`
/// so callers can route each one differently (fail the load, offer
/// the bytes to the plugin's `migrate_state` hook, ...).
pub enum StateParse {
    Ok(DeserializedState),
    /// Wrong magic / too short to carry the header: not a moose
    /// envelope at all. Candidate for legacy-state migration.
    NotAnEnvelope,
    /// Valid magic, `version` field newer than this build understands.
    /// Reserved for moose-side envelope evolution: never handed to
    /// the plugin, the load fails with a distinct log line.
    UnknownVersion(u32),
    /// Structurally valid envelope whose `plugin_id_hash` isn't the
    /// expected one - a renamed / re-identified plugin. Params and
    /// extra are already decoded; the caller decides whether to
    /// offer them to the plugin.
    WrongPlugin {
        found: u64,
        state: DeserializedState,
    },
    /// Magic + version matched but the param / extra blocks are
    /// truncated or inconsistent. Never migrated, the load fails.
    Corrupt,
}

/// Deserialize plugin state. Thin wrapper over [`parse_state`] for
/// callers that only care about the strict-success case (preset
/// codecs, tests).
#[must_use]
pub fn deserialize_state(data: &[u8], expected_plugin_id: u64) -> Option<DeserializedState> {
    match parse_state(data, expected_plugin_id) {
        StateParse::Ok(state) => Some(state),
        _ => None,
    }
}

/// Parse a state blob, distinguishing every failure cause. See
/// [`StateParse`] for the routing each variant is meant for.
#[must_use]
pub fn parse_state(data: &[u8], expected_plugin_id: u64) -> StateParse {
    if data.len() < 8 || !data.starts_with(STATE_MAGIC) {
        return StateParse::NotAnEnvelope;
    }
    crate::state_stream::parse_envelope(&data[4..], expected_plugin_id)
}

/// Compute a simple hash of the plugin ID string for state identification.
///
/// Uses FNV-1a-64. **Do not change this without bumping the envelope's
/// `STATE_VERSION` and writing a migration:** the returned hash is
/// stored verbatim in every `.pluginstate` blob the host has saved,
/// and a different algorithm here would invalidate every shipped
/// session. If a stronger hash is ever needed, it must be selected via
/// the version byte in the envelope, not by replacing this function in
/// place.
#[must_use]
pub fn hash_plugin_id(id: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
    for byte in id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3); // FNV prime
    }
    hash
}

/// The 16-byte VST3 class ID for a plugin ID string.
///
/// FNV-1a-128, per <http://www.isthe.com/chongo/tech/comp/fnv/>.
/// Standard constants - DAWs persist this CID as the plugin's identity
/// in saved sessions and `.vstpreset` files, so the algorithm and
/// constants must stay stable across releases. `moose-vst3` reports
/// this as the component's TUID; `cargo-moose` stamps the same bytes
/// (hex-encoded) into emitted `.vstpreset` headers.
#[must_use]
pub fn vst3_cid(id: &str) -> [u8; 16] {
    const FNV_OFFSET_BASIS: u128 = 0x6C62_272E_07BB_0142_62B8_2175_6295_C58D;
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013B;
    let mut hash = FNV_OFFSET_BASIS;
    for byte in id.bytes() {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash.to_le_bytes()
}

/// Resolve an optional exact VST3 class ID, preserving the historical
/// [`vst3_cid`] derivation when no override is declared.
#[must_use]
pub fn resolve_vst3_cid(explicit: Option<[u8; 16]>, id: &str) -> [u8; 16] {
    explicit.unwrap_or_else(|| vst3_cid(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_state() {
        let plugin_id = hash_plugin_id("com.test.plugin");
        let ids = [0u32, 1, 2];
        let values = [0.5f64, 1.0, -12.0];
        let extra = b"hello extra state";

        let data = serialize_state(plugin_id, &ids, &values, extra, &[]);
        let state = deserialize_state(&data, plugin_id).unwrap();

        assert_eq!(state.params.len(), 3);
        assert_eq!(state.params[0], (0, 0.5));
        assert_eq!(state.params[1], (1, 1.0));
        assert_eq!(state.params[2], (2, -12.0));
        assert_eq!(state.extra.unwrap(), b"hello extra state");
    }

    #[test]
    fn wrong_plugin_id_fails() {
        let plugin_id = hash_plugin_id("com.test.plugin");
        let data = serialize_state(plugin_id, &[], &[], &[], &[]);
        assert!(deserialize_state(&data, 12345).is_none());
    }

    #[test]
    fn parse_distinguishes_foreign_bytes() {
        assert!(matches!(
            parse_state(b"{\"legacy\":true}", 1),
            StateParse::NotAnEnvelope
        ));
        assert!(matches!(parse_state(b"", 1), StateParse::NotAnEnvelope));
        assert!(matches!(parse_state(b"OAS", 1), StateParse::NotAnEnvelope));
    }

    #[test]
    fn parse_distinguishes_future_version() {
        let mut data = serialize_state(1, &[], &[], &[], &[]);
        data[4..8].copy_from_slice(&99u32.to_le_bytes());
        assert!(matches!(
            parse_state(&data, 1),
            StateParse::UnknownVersion(99)
        ));
    }

    #[test]
    fn round_trip_state_v2_with_string_keys_and_schema_version() {
        let plugin_id = hash_plugin_id("com.test.v2");
        let entries = [("osc1.cutoff", 10u32, 440.0), ("mix", 20u32, 0.5)];
        let data = serialize_state_v2(plugin_id, 3, &entries, b"extra-v2", b"persist-v2");
        let state = deserialize_state(&data, plugin_id).expect("v2 envelope parses");
        assert_eq!(state.schema_version, 3);
        assert_eq!(state.params, Vec::new());
        assert_eq!(
            state.named_params,
            vec![
                NamedParam {
                    key: "osc1.cutoff".to_string(),
                    fallback_id: Some(10),
                    value: 440.0,
                },
                NamedParam {
                    key: "mix".to_string(),
                    fallback_id: Some(20),
                    value: 0.5,
                },
            ]
        );
        assert_eq!(state.extra.as_deref(), Some(&b"extra-v2"[..]));
        assert_eq!(state.persist, b"persist-v2");

        // Trailing bytes after a v2 envelope are rejected as Corrupt.
        let mut trailing = data.clone();
        trailing.push(0x00);
        assert!(matches!(
            parse_state(&trailing, plugin_id),
            StateParse::Corrupt
        ));

        // Corrupt UTF-8 key is rejected as Corrupt.
        let mut bad = data;
        bad[26] = 0xFF;
        assert!(matches!(parse_state(&bad, plugin_id), StateParse::Corrupt));
    }

    #[test]
    fn parse_decodes_wrong_plugin_envelope() {
        let data = serialize_state(99, &[7], &[0.25], b"extra", &[]);
        match parse_state(&data, 1) {
            StateParse::WrongPlugin { found, state } => {
                assert_eq!(found, 99);
                assert_eq!(state.params, vec![(7, 0.25)]);
                assert_eq!(state.extra.as_deref(), Some(&b"extra"[..]));
            }
            _ => panic!("expected WrongPlugin"),
        }
    }

    #[test]
    fn parse_flags_truncated_envelope_as_corrupt() {
        let data = serialize_state(1, &[7, 8], &[0.25, 0.5], b"extra", &[]);
        // Cut inside the param block: valid header, broken body.
        assert!(matches!(parse_state(&data[..22], 1), StateParse::Corrupt));
    }
}
