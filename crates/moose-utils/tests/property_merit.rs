//! Fuzz and round-trip properties for the state and preset wire formats:
//! arbitrary, truncated or bit-flipped bytes never panic, and every blob the
//! writers produce parses back to exactly what went in.

use moose_utils::preset::{PresetMeta, parse_preset_file, parse_preset_meta, write_preset_file};
use moose_utils::state::{deserialize_state, parse_state, serialize_state, serialize_state_v2};
use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

const PLUGIN: u64 = 0x0123_4567_89ab_cdef;

fn fuzz_config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        ..ProptestConfig::default()
    }
}

fn any_f64_bits() -> impl Strategy<Value = f64> {
    any::<u64>().prop_map(f64::from_bits)
}

fn wire_char() -> impl Strategy<Value = char> {
    prop_oneof![
        4 => any::<char>(),
        2 => proptest::sample::select(vec!['\n', '\r', ',', '=', '[', ']', '"', '\\', ' ', '\t']),
        2 => proptest::char::range(' ', '~'),
    ]
}

fn any_string(max_len: usize) -> impl Strategy<Value = String> {
    proptest::collection::vec(wire_char(), 0..=max_len)
        .prop_map(|chars| chars.into_iter().collect())
}

fn v2_key() -> impl Strategy<Value = String> {
    prop_oneof![
        1 => Just(String::new()),
        3 => any_string(32),
        1 => proptest::collection::vec(wire_char(), 33..=512)
            .prop_map(|chars| chars.into_iter().collect()),
    ]
}

proptest! {
    #![proptest_config(fuzz_config())]

    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..=512)) {
        let _ = parse_state(&bytes, PLUGIN);
        let _ = deserialize_state(&bytes, PLUGIN);
        let _ = parse_preset_file(&bytes);
        let _ = parse_preset_meta(&bytes);
    }

    /// Valid headers with garbage after them reach the deep parsing paths that
    /// purely random bytes almost never do.
    #[test]
    fn garbage_behind_valid_headers_never_panics(
        version in any::<u8>(),
        tail in proptest::collection::vec(any::<u8>(), 0..=256),
    ) {
        let mut state = b"OAST".to_vec();
        state.extend_from_slice(&u32::from(version % 3).to_le_bytes());
        state.extend_from_slice(&PLUGIN.to_le_bytes());
        state.extend_from_slice(&tail);
        let _ = parse_state(&state, PLUGIN);
        let mut preset = write_preset_file(&PresetMeta::default(), &[]);
        preset.truncate(12);
        preset.extend_from_slice(&tail);
        let _ = parse_preset_file(&preset);
    }

    #[test]
    fn v1_state_round_trips_losslessly(
        params in proptest::collection::vec((any::<u32>(), any_f64_bits()), 0..=32),
        extra in proptest::collection::vec(any::<u8>(), 0..=128),
        persist in proptest::collection::vec(any::<u8>(), 0..=128),
    ) {
        let ids: Vec<u32> = params.iter().map(|p| p.0).collect();
        let values: Vec<f64> = params.iter().map(|p| p.1).collect();
        let blob = serialize_state(PLUGIN, &ids, &values, &extra, &persist);
        let got = deserialize_state(&blob, PLUGIN).expect("own v1 blob must parse");
        let bits =
            |v: &[(u32, f64)]| v.iter().map(|&(i, x)| (i, x.to_bits())).collect::<Vec<_>>();
        prop_assert_eq!(bits(&got.params), bits(&params));
        prop_assert_eq!(got.named_params, []);
        prop_assert_eq!(got.schema_version, 0);
        // An empty extra block is encoded as "absent".
        prop_assert_eq!(got.extra.as_deref().unwrap_or(&[]), &extra[..]);
        prop_assert_eq!(&got.persist, &persist);
        // Wrong plugin id never yields a strict success.
        prop_assert!(deserialize_state(&blob, !PLUGIN).is_none());
        // Every strict prefix that cuts into the mandatory blocks fails
        // cleanly; none panics.
        for cut in 0..blob.len() {
            let _ = parse_state(&blob[..cut], PLUGIN);
        }
    }

    #[test]
    fn v2_state_round_trips_losslessly(
        schema in any::<u32>(),
        entries in proptest::collection::vec((v2_key(), any::<u32>(), any_f64_bits()), 0..=24),
        extra in proptest::collection::vec(any::<u8>(), 0..=128),
        persist in proptest::collection::vec(any::<u8>(), 0..=128),
    ) {
        let named: Vec<(&str, u32, f64)> = entries
            .iter()
            .filter(|e| u16::try_from(e.0.len()).is_ok())
            .map(|(k, i, v)| (k.as_str(), *i, *v))
            .collect();
        let blob = serialize_state_v2(PLUGIN, schema, &named, &extra, &persist);
        let got = deserialize_state(&blob, PLUGIN).expect("own v2 blob must parse");
        prop_assert_eq!(got.schema_version, schema);
        // Empty keys come back as numeric entries, the rest as named ones.
        let want_numeric: Vec<(u32, u64)> = named
            .iter()
            .filter(|e| e.0.is_empty())
            .map(|&(_, i, v)| (i, v.to_bits()))
            .collect();
        let want_named: Vec<(&str, Option<u32>, u64)> = named
            .iter()
            .filter(|e| !e.0.is_empty())
            .map(|&(k, i, v)| (k, Some(i), v.to_bits()))
            .collect();
        let got_numeric: Vec<(u32, u64)> =
            got.params.iter().map(|&(i, v)| (i, v.to_bits())).collect();
        let got_named: Vec<(&str, Option<u32>, u64)> = got
            .named_params
            .iter()
            .map(|p| (p.key.as_str(), p.fallback_id, p.value.to_bits()))
            .collect();
        prop_assert_eq!(got_numeric, want_numeric);
        prop_assert_eq!(got_named, want_named);
        prop_assert_eq!(got.extra.as_deref().unwrap_or(&[]), &extra[..]);
        prop_assert_eq!(&got.persist, &persist);
        // v2 is exact-length: any strict prefix is rejected.
        for cut in 0..blob.len() {
            prop_assert!(
                deserialize_state(&blob[..cut], PLUGIN).is_none(),
                "v2 prefix of {cut}/{} bytes parsed",
                blob.len()
            );
        }
    }

    #[test]
    fn preset_round_trips_up_to_documented_normalization(
        uuid in any_string(32),
        name in any_string(32),
        category in any_string(32),
        author in any_string(32),
        comment in any_string(64),
        tags in proptest::collection::vec(any_string(16), 0..=8),
        default in any::<bool>(),
        blob in proptest::collection::vec(any::<u8>(), 0..=128),
    ) {
        let meta = PresetMeta {
            uuid: uuid.clone(),
            name: name.clone(),
            category: category.clone(),
            author: author.clone(),
            comment: comment.clone(),
            tags: tags.clone(),
            default,
        };
        let file = write_preset_file(&meta, &blob);
        let (got, got_blob) = parse_preset_file(&file).expect("own preset must parse");
        prop_assert_eq!(&got_blob, &blob);
        // Documented lossy steps: line breaks are dropped from values,
        // commas from tags, and empty tags vanish.
        let line = |s: &str| {
            s.chars()
                .filter(|c| !matches!(c, '\n' | '\r'))
                .collect::<String>()
        };
        let want = PresetMeta {
            uuid: line(&uuid),
            name: line(&name),
            category: line(&category),
            author: line(&author),
            comment: line(&comment),
            tags: tags
                .iter()
                .map(|t| line(&t.replace(',', "")))
                .filter(|t| !t.is_empty())
                .collect(),
            default,
        };
        prop_assert_eq!(&got, &want);
        prop_assert_eq!(parse_preset_meta(&file), Some(got));
        for cut in 0..file.len() {
            prop_assert!(
                parse_preset_file(&file[..cut]).is_none(),
                "prefix {cut} parsed"
            );
        }
    }
}
