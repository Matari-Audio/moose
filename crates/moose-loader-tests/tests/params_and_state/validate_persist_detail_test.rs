//! Integration tests for `Params::validate_persist_detail`,
//! `#[params(validate_persist_detail = "...")]`, and backward-compatible
//! `#[params(validate_persist = "...")]`.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use moose::core::buffer::AudioBuffer;
use moose::core::config::AudioConfig;
use moose::core::events::EventList;
use moose::core::export::PluginExport;
use moose::core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
use moose::core::meters::MeterStore;
use moose::core::plugin::PluginRuntime;
use moose::core::process::{ProcessContext, ProcessStatus};
use moose::core::snapshot::SnapshotSlot;
use moose::core::state::{DeserializedState, StateLoadError, apply_params, migrate_to_current};
use moose::params::{FloatParam, ParamInfo, Params};
use moose::prelude::*;

fn test_state(gain: f64, persist: Vec<u8>) -> DeserializedState {
    DeserializedState {
        schema_version: 0,
        params: vec![(1, gain)],
        named_params: Vec::new(),
        extra: None,
        persist,
    }
}

fn fixture_info(id: &'static str) -> PluginInfo {
    PluginInfo {
        name: "Persist Detail Fixture",
        vendor: "moose",
        url: "https://example.com",
        version: "0.0.0",
        category: PluginCategory::Effect,
        description: None,
        clap_manual_url: None,
        clap_support_url: None,
        clap_features: &[],
        accepts_midi_in: false,
        emits_midi: false,
        midi_input_dialect: MidiDialect::Midi1,
        midi_output_dialect: MidiDialect::Midi1,
        midi_input_ports: 0,
        midi_output_ports: 0,
        bundle_id: "persist-detail-fixture",
        vst3_id: id,
        clap_id: id,
        fourcc: *b"PdFx",
        au_type: *b"aufx",
        au_manufacturer: *b"Moos",
        vst3_subcategory: None,
        preset_user_dir: None,
        preset_extension: "preset",
        vst3_name: None,
        clap_name: None,
        au_name: None,
        au3_name: None,
        mute_preview_output: false,
        automation: Automation::DEFAULT,
        legacy_au_keys: &[],
        legacy_aax_chunks: &[],
    }
}

macro_rules! dummy_plugin {
    ($plugin_ty:ident, $params_ty:ty, $id:literal) => {
        struct $plugin_ty {
            params: Arc<$params_ty>,
            meters: Arc<MeterStore>,
            snapshot: Arc<SnapshotSlot>,
        }

        impl PluginRuntime for $plugin_ty {
            type Sample = f32;
            fn info() -> PluginInfo {
                fixture_info($id)
            }
            fn reset(&mut self, _config: &AudioConfig) {}
            fn process(
                &mut self,
                _buffer: &mut AudioBuffer<f32>,
                _events: &EventList,
                _context: &mut ProcessContext,
            ) -> ProcessStatus {
                ProcessStatus::Normal
            }
        }

        impl PluginExport for $plugin_ty {
            type Params = $params_ty;
            fn create() -> Self {
                Self {
                    params: Arc::new(<$params_ty>::default()),
                    meters: MeterStore::new(),
                    snapshot: SnapshotSlot::new(),
                }
            }
            fn params(&self) -> &Self::Params {
                &self.params
            }
            fn params_arc(&self) -> Arc<Self::Params> {
                Arc::clone(&self.params)
            }
            fn meter_store(&self) -> Arc<MeterStore> {
                Arc::clone(&self.meters)
            }
            fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
                Arc::clone(&self.snapshot)
            }
        }
    };
}

// ---------------------------------------------------------------------------
// 1. Static `&'static str` rejection -> `StateLoadError::Malformed`
// ---------------------------------------------------------------------------

#[derive(Params)]
#[params(validate_persist_detail = "validate_static")]
struct StaticDetailParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.5)]
    gain: FloatParam,
    #[persist]
    tag: Mutex<String>,
}

impl StaticDetailParams {
    fn validate_static(data: &[u8]) -> Result<(), &'static str> {
        if data == b"BAD" {
            Err("custom_static_tag")
        } else {
            Ok(())
        }
    }
}

dummy_plugin!(
    StaticDetailPlugin,
    StaticDetailParams,
    "com.example.validate_static"
);

#[test]
fn validate_persist_detail_static_str_maps_to_malformed_and_blocks_apply() {
    let params = StaticDetailParams::new();
    // Object-safety check: `Params` remains usable as `&dyn Params`.
    let dyn_params: &dyn Params = &params;
    assert_eq!(dyn_params.count(), 1);

    assert_eq!(
        StaticDetailParams::validate_persist_detail(b"BAD"),
        Err(Cow::Borrowed("custom_static_tag"))
    );
    assert!(!StaticDetailParams::validate_persist(b"BAD"));

    let mut bad = test_state(0.9, b"BAD".to_vec());
    let err = migrate_to_current::<StaticDetailPlugin>(&mut bad)
        .expect_err("static validation failure must fail migrate_to_current");
    assert!(
        matches!(err, StateLoadError::Malformed("custom_static_tag")),
        "expected Malformed(\"custom_static_tag\"), got {err:?}"
    );

    // `apply_params` must leave live parameters and persisted fields untouched.
    *params.tag.lock().expect("tag lock") = "initial".to_owned();
    apply_params(&params, &bad);
    assert!((params.get_plain(1).unwrap() - 0.5).abs() < 1e-9);
    assert_eq!(params.tag.lock().expect("tag lock").as_str(), "initial");

    // Valid persist blob passes both `migrate_to_current` and `apply_params`.
    let donor = StaticDetailParams::new();
    donor.set_plain(1, 0.8);
    *donor.tag.lock().expect("tag lock") = "restored".to_owned();
    let valid_persist = donor.serialize_persist();
    let mut good = test_state(0.8, valid_persist);
    assert!(StaticDetailParams::validate_persist(&good.persist));
    migrate_to_current::<StaticDetailPlugin>(&mut good).expect("valid state must migrate");
    apply_params(&params, &good);
    assert!((params.get_plain(1).unwrap() - 0.8).abs() < 1e-9);
    assert_eq!(params.tag.lock().expect("tag lock").as_str(), "restored");
}

// ---------------------------------------------------------------------------
// 2. Dynamic `String` rejection -> `StateLoadError::Other`
// ---------------------------------------------------------------------------

#[derive(Params)]
#[params(validate_persist_detail = "validate_dynamic")]
struct DynamicDetailParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.25)]
    gain: FloatParam,
}

impl DynamicDetailParams {
    fn validate_dynamic(data: &[u8]) -> Result<(), String> {
        if data.len() == 28 {
            Err(format!("dynamic_len={}", data.len()))
        } else {
            Ok(())
        }
    }
}

dummy_plugin!(
    DynamicDetailPlugin,
    DynamicDetailParams,
    "com.example.validate_dynamic"
);

#[test]
fn validate_persist_detail_owned_string_maps_to_other_and_blocks_apply() {
    let bad_blob = vec![0xAA; 28];
    assert_eq!(
        DynamicDetailParams::validate_persist_detail(&bad_blob),
        Err(Cow::Owned("dynamic_len=28".to_owned()))
    );
    assert!(!DynamicDetailParams::validate_persist(&bad_blob));

    let mut bad = test_state(0.95, bad_blob);
    let err = migrate_to_current::<DynamicDetailPlugin>(&mut bad)
        .expect_err("dynamic validation failure must fail migrate_to_current");
    assert!(
        matches!(err, StateLoadError::Other(ref msg) if msg == "dynamic_len=28"),
        "expected Other(\"dynamic_len=28\"), got {err:?}"
    );

    let params = DynamicDetailParams::new();
    apply_params(&params, &bad);
    assert!((params.get_plain(1).unwrap() - 0.25).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// 3. `Cow<'static, str>` rejection -> Borrowed => Malformed, Owned => Other
// ---------------------------------------------------------------------------

#[derive(Params)]
#[params(validate_persist_detail = "validate_cow")]
struct CowDetailParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.5)]
    gain: FloatParam,
}

impl CowDetailParams {
    fn validate_cow(data: &[u8]) -> Result<(), Cow<'static, str>> {
        match data {
            b"STATIC" => Err(Cow::Borrowed("static_cow_reason")),
            other if other.starts_with(b"DYN:") => {
                Err(Cow::Owned(format!("dyn_len={}", other.len())))
            }
            _ => Ok(()),
        }
    }
}

dummy_plugin!(CowDetailPlugin, CowDetailParams, "com.example.validate_cow");

#[test]
fn validate_persist_detail_cow_preserves_borrowed_and_owned_variants() {
    let mut static_bad = test_state(0.7, b"STATIC".to_vec());
    let err_static = migrate_to_current::<CowDetailPlugin>(&mut static_bad).unwrap_err();
    assert!(matches!(
        err_static,
        StateLoadError::Malformed("static_cow_reason")
    ));

    let mut owned_bad = test_state(0.7, b"DYN:123".to_vec());
    let err_owned = migrate_to_current::<CowDetailPlugin>(&mut owned_bad).unwrap_err();
    assert!(matches!(
        err_owned,
        StateLoadError::Other(ref msg) if msg == "dyn_len=7"
    ));
}

// ---------------------------------------------------------------------------
// 4. Legacy `#[params(validate_persist = "...")]` remains 100% compatible
// ---------------------------------------------------------------------------

#[derive(Params)]
#[params(validate_persist = "validate_legacy")]
struct LegacyBoolParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.4)]
    gain: FloatParam,
}

impl LegacyBoolParams {
    fn validate_legacy(data: &[u8]) -> bool {
        data != b"REJECT"
    }
}

dummy_plugin!(
    LegacyBoolPlugin,
    LegacyBoolParams,
    "com.example.validate_legacy"
);

#[test]
fn legacy_validate_persist_attribute_keeps_exact_behavior() {
    assert!(!LegacyBoolParams::validate_persist(b"REJECT"));
    assert_eq!(
        LegacyBoolParams::validate_persist_detail(b"REJECT"),
        Err(Cow::Borrowed("saved #[persist] state failed validation"))
    );

    let mut bad = test_state(0.9, b"REJECT".to_vec());
    let err = migrate_to_current::<LegacyBoolPlugin>(&mut bad).unwrap_err();
    assert!(matches!(
        err,
        StateLoadError::Malformed("saved #[persist] state failed validation")
    ));

    let params = LegacyBoolParams::new();
    apply_params(&params, &bad);
    assert!((params.get_plain(1).unwrap() - 0.4).abs() < 1e-9);

    let mut good = test_state(0.9, Vec::new());
    migrate_to_current::<LegacyBoolPlugin>(&mut good).expect("valid legacy state");
    apply_params(&params, &good);
    assert!((params.get_plain(1).unwrap() - 0.9).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// 5. Manual `impl Params` overriding only `validate_persist_detail`
// ---------------------------------------------------------------------------

#[derive(Params)]
struct InnerPlainParams {
    #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.3)]
    gain: FloatParam,
}

#[derive(Default)]
struct ManualDetailOnlyParams(InnerPlainParams);

impl moose::params::__private::Sealed for ManualDetailOnlyParams {}

impl Params for ManualDetailOnlyParams {
    fn count(&self) -> usize {
        self.0.count()
    }
    fn param_infos(&self) -> Vec<ParamInfo> {
        self.0.param_infos()
    }
    fn get_plain(&self, id: u32) -> Option<f64> {
        self.0.get_plain(id)
    }
    fn get_normalized(&self, id: u32) -> Option<f64> {
        self.0.get_normalized(id)
    }
    fn set_plain(&self, id: u32, value: f64) {
        self.0.set_plain(id, value);
    }
    fn set_normalized(&self, id: u32, value: f64) {
        self.0.set_normalized(id, value);
    }
    fn format_value(&self, id: u32, value: f64) -> Option<String> {
        self.0.format_value(id, value)
    }
    fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
        self.0.parse_value(id, text)
    }
    fn snap_smoothers(&self) {
        self.0.snap_smoothers();
    }
    fn set_sample_rate(&self, sample_rate: f64) {
        self.0.set_sample_rate(sample_rate);
    }
    fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
        self.0.collect_values()
    }
    fn restore_values(&self, values: &[(u32, f64)]) {
        self.0.restore_values(values);
    }
    fn validate_persist_detail(data: &[u8]) -> Result<(), Cow<'static, str>>
    where
        Self: Sized,
    {
        if data == b"NOPE" {
            Err(Cow::Borrowed("manual_detail_only"))
        } else {
            Ok(())
        }
    }
}

dummy_plugin!(
    ManualDetailOnlyPlugin,
    ManualDetailOnlyParams,
    "com.example.validate_manual"
);

#[test]
fn manual_impl_overriding_only_validate_persist_detail_rejects_in_both_migrate_and_apply() {
    let mut bad = test_state(0.75, b"NOPE".to_vec());
    let err = migrate_to_current::<ManualDetailOnlyPlugin>(&mut bad).unwrap_err();
    assert!(matches!(
        err,
        StateLoadError::Malformed("manual_detail_only")
    ));

    let params = ManualDetailOnlyParams::default();
    apply_params(&params, &bad);
    assert!(
        (params.get_plain(1).unwrap() - 0.3).abs() < 1e-9,
        "apply_params must use validate_persist_detail even when validate_persist was left default"
    );
}
