//! Host-invisible param stores: project settings saved in plugin state and
//! per-user prefs in a file. Expected values are set by hand in each test.
#![allow(clippy::float_cmp)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use moose::core::editor::EditorBridge;
use moose::core::events::TransportInfo;
use moose::core::local_params::LocalParams;
use moose::core::prefs::Prefs;
use moose::params::{BoolParam, EnumParam, FloatParam, FloatParamReadF64, ParamEnum, Params};
use moose_derive::{ParamEnum, Params};

#[derive(ParamEnum, Debug)]
enum Theme {
    Dark,
    #[id = "light"]
    Light,
}

#[derive(Params)]
struct Settings {
    #[param(name = "Retention", range = "linear(1, 90)", default = 7.0)]
    retention_days: FloatParam,
    #[param(name = "Theme")]
    theme: EnumParam<Theme>,
    #[param(name = "Snap", default = true)]
    snap: BoolParam,
}

/// The host-facing struct: one host param, the settings only as persist.
#[derive(Params)]
struct HostParams {
    #[param(id = 0, name = "Trim", range = "linear(-24, 24)", default = 0.0)]
    trim: FloatParam,
    #[persist = "settings"]
    settings: LocalParams<Settings>,
}

fn key_id(params: &dyn Params, key: &str) -> u32 {
    params
        .param_string_ids()
        .into_iter()
        .find(|(_, k)| k == key)
        .unwrap_or_else(|| panic!("no param {key}"))
        .0
}

#[test]
fn settings_are_not_host_params() {
    let host = HostParams::new();
    let ids: Vec<u32> = host.param_infos().iter().map(|i| i.id).collect();
    assert_eq!(ids, [0], "only the trim reaches the host");
}

#[test]
fn settings_round_trip_through_the_persist_block() {
    let saved = HostParams::new();
    let s = saved.settings.params();
    saved
        .settings
        .set_plain(key_id(&**s, "retention_days"), 30.0);
    saved.settings.set_plain(key_id(&**s, "theme"), 1.0);
    saved.settings.set_plain(key_id(&**s, "snap"), 0.0);

    let loaded = HostParams::new();
    loaded.load_persist(&saved.serialize_persist());
    let l = loaded.settings.params();
    assert_eq!(l.retention_days.value(), 30.0);
    assert_eq!(l.theme.value(), Theme::Light);
    assert!(!l.snap.value());
}

#[test]
fn load_text_skips_unknown_keys_and_garbage_and_clamps() {
    let store = LocalParams::<Settings>::default();
    let applied = store
        .load_text("# comment\nretention_days = 500\nremoved_field = 3\nsnap = nope\ntheme 1\n\n");
    assert_eq!(applied, 1);
    assert_eq!(
        store.params().retention_days.value(),
        90.0,
        "clamped to range"
    );
    assert!(store.params().snap.value(), "default kept");
}

/// Records what reached the host.
#[derive(Default)]
struct Host {
    sets: AtomicUsize,
}
impl EditorBridge for Host {
    fn begin_edit(&self, _: u32) {}
    fn set_param(&self, _: u32, _: f64) {
        self.sets.fetch_add(1, Ordering::Relaxed);
    }
    fn end_edit(&self, _: u32) {}
    fn request_resize(&self, _: u32, _: u32) -> bool {
        false
    }
    fn get_param(&self, _: u32) -> f64 {
        0.0
    }
    fn get_param_plain(&self, _: u32) -> f64 {
        0.0
    }
    fn format_param(&self, _: u32) -> String {
        String::new()
    }
    fn get_meter(&self, _: u32) -> f32 {
        0.0
    }
    fn get_state(&self) -> Vec<u8> {
        Vec::new()
    }
    fn set_state(&self, _: Vec<u8>) {}
    fn transport(&self) -> Option<TransportInfo> {
        None
    }
}

#[test]
fn bridge_edits_the_store_not_the_host_and_commits_per_gesture() {
    let store = LocalParams::<Settings>::default();
    let host = Arc::new(Host::default());
    let commits = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&commits);
    let bridge = store.bridge(host.clone(), move || {
        c.fetch_add(1, Ordering::Relaxed);
    });
    let theme = key_id(&**store.params(), "theme");
    bridge.begin_edit(theme);
    bridge.set_param(theme, 1.0);
    bridge.end_edit(theme);
    assert_eq!(store.params().theme.value(), Theme::Light);
    assert_eq!(bridge.get_param(theme), 1.0);
    assert_eq!(host.sets.load(Ordering::Relaxed), 0, "the host saw no edit");
    assert_eq!(commits.load(Ordering::Relaxed), 1);
    assert_eq!(Theme::Light.stable_id(), "light");
}

fn temp_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("moose-prefs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("vendor").join("plugin").join("prefs.txt")
}

/// Two instances change different keys; neither save loses the other's.
#[test]
fn prefs_save_merges_per_key_across_instances() {
    let path = temp_path("merge");
    let a = Prefs::<Settings>::at(&path).expect("open a");
    let b = Prefs::<Settings>::at(&path).expect("open b");
    let retention = key_id(&**a.store().params(), "retention_days");
    let snap = key_id(&**b.store().params(), "snap");

    a.store().set_plain(retention, 14.0);
    a.save().expect("save a");
    b.store().set_plain(snap, 0.0);
    b.save().expect("save b");

    assert_eq!(
        b.store().params().retention_days.value(),
        14.0,
        "b picked up a's key"
    );
    let fresh = Prefs::<Settings>::at(&path).expect("reopen");
    assert_eq!(fresh.store().params().retention_days.value(), 14.0);
    assert!(!fresh.store().params().snap.value());
    let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap().parent().unwrap());
}

/// A key a newer build wrote survives a save by this build.
#[test]
fn prefs_save_keeps_unknown_keys() {
    let path = temp_path("unknown");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "future_key = 3\nretention_days = 20\n").unwrap();
    let p = Prefs::<Settings>::at(&path).expect("open");
    assert_eq!(p.store().params().retention_days.value(), 20.0);
    p.save().expect("save");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.lines().any(|l| l == "future_key = 3"), "{text}");
    let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap().parent().unwrap());
}
