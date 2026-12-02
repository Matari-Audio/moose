//! `Params::param_index_static` (the preset tooling's index) against the
//! runtime: each row's id must be the id a live instance reports for the
//! same param, in the same order, under every id scheme and base rule.

use moose_derive::Params;
use moose_params::{BoolParam, FloatParam, Params};

#[derive(Params)]
struct Voice {
    #[param(name = "Level", unit = "dB", range = "linear(-60, 0)", default = 0.0)]
    level: FloatParam,
    #[param(name = "Tap {n}", range = "linear(0, 1)", default = 0.0)]
    taps: [FloatParam; 3],
}

/// Hash ids, two slots of one type (two bases), and an explicit base.
#[derive(Params)]
struct HashTree {
    #[param(name = "Out")]
    out: BoolParam,
    #[nested]
    a: Voice,
    #[nested]
    b: Voice,
    #[nested(base = 4000)]
    c: Voice,
}

/// Ordinal ids: nested groups pack after the own params.
#[derive(Params)]
#[params(id_scheme = "ordinal")]
struct OrdinalVoice {
    #[param(name = "Level")]
    level: FloatParam,
    #[param(name = "Pan")]
    pan: FloatParam,
}

#[derive(Params)]
#[params(id_scheme = "ordinal")]
struct OrdinalTree {
    #[param(name = "Out")]
    out: BoolParam,
    #[nested]
    a: OrdinalVoice,
    #[nested]
    b: OrdinalVoice,
}

fn assert_rows_match_runtime<P: Params + Default>() {
    let rows = moose_params::param_index::<P>();
    let live: Vec<u32> = P::default().param_infos().iter().map(|i| i.id).collect();
    let ids: Vec<u32> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, live, "index ids differ from the runtime ids");
    let names: Vec<&str> = P::default().param_infos().iter().map(|i| i.name).collect();
    let row_names: Vec<&str> = rows.iter().map(|r| r.name).collect();
    assert_eq!(
        row_names, names,
        "index names differ from the runtime names"
    );
}

#[test]
fn hash_tree_rows_match_runtime() {
    assert_rows_match_runtime::<HashTree>();
    // Nested rows keep their leaf path, with no slot prefix.
    let fields: Vec<&str> = moose_params::param_index::<HashTree>()
        .iter()
        .map(|r| r.field)
        .collect();
    let one_voice = ["level", "taps[0]", "taps[1]", "taps[2]"];
    let mut expected = vec!["out"];
    for _ in 0..3 {
        expected.extend(one_voice);
    }
    assert_eq!(fields, expected);
}

#[test]
fn ordinal_tree_rows_match_runtime() {
    assert_rows_match_runtime::<OrdinalTree>();
}
