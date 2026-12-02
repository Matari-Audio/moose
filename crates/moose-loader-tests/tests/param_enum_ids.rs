//! `#[id]` stable ids on `#[derive(ParamEnum)]`, and `ParamIndex` from
//! `#[derive(ParamIndex)]` and `#[derive(Params)]`. Expected values are
//! written out by hand: they are what a saved prefs file or editor slot
//! table relies on, not what the derive happens to emit.

use moose::params::{EnumParam, FloatParam, MeterSlot, ParamEnum, ParamIndex};
use moose_derive::{ParamEnum, ParamIndex, Params};

/// `Smooth` was once called `Soft`; its id keeps the old spelling, so text
/// saved before the rename still resolves.
#[derive(ParamEnum, Debug)]
enum Curve {
    Linear,
    #[name = "Smooth (S)"]
    #[id = "Soft"]
    Smooth,
    #[id = "exp"]
    Exponential,
}

#[test]
fn stable_ids_default_to_the_identifier_and_follow_the_attribute() {
    assert_eq!(Curve::variant_ids(), ["Linear", "Soft", "exp"]);
    assert_eq!(Curve::Linear.stable_id(), "Linear");
    assert_eq!(Curve::Smooth.stable_id(), "Soft");
    assert_eq!(Curve::Exponential.stable_id(), "exp");
    // Display names are independent of ids.
    assert_eq!(Curve::Smooth.name(), "Smooth (S)");
}

#[test]
fn from_stable_id_inverts_stable_id_and_rejects_the_rest() {
    assert_eq!(Curve::from_stable_id("Linear"), Some(Curve::Linear));
    assert_eq!(Curve::from_stable_id("Soft"), Some(Curve::Smooth));
    assert_eq!(Curve::from_stable_id("exp"), Some(Curve::Exponential));
    for unknown in ["Smooth", "Exponential", "", "linear", "Soft "] {
        assert_eq!(Curve::from_stable_id(unknown), None, "{unknown:?}");
    }
}

#[derive(ParamIndex, Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Gain,
    Mix,
    Tone,
}

#[test]
fn derived_param_index_is_declaration_order() {
    assert_eq!(Slot::COUNT, 3);
    assert_eq!(
        [Slot::Gain.index(), Slot::Mix.index(), Slot::Tone.index()],
        [0, 1, 2]
    );
}

#[derive(Params)]
struct Strip {
    #[param(id = 40, name = "Gain", range = "linear(0, 1)", default = 0.5)]
    gain: FloatParam,
    #[param(id = 7, name = "Curve")]
    curve: EnumParam<Curve>,
    #[param(id = 12, name = "Mix", range = "linear(0, 1)", default = 1.0)]
    mix: FloatParam,
    #[meter]
    level: MeterSlot,
}

/// The generated `StripParamId` gets a dense index whatever its sparse host
/// ids are: params in field order, then meters.
#[test]
fn params_derive_implements_param_index_on_its_id_enum() {
    assert_eq!(<StripParamId as ParamIndex>::COUNT, 4);
    let order = [
        (StripParamId::Gain, Some(40)),
        (StripParamId::Curve, Some(7)),
        (StripParamId::Mix, Some(12)),
        (StripParamId::Level, None),
    ];
    for (slot, (id, host_id)) in order.into_iter().enumerate() {
        assert_eq!(id.index(), slot, "{id:?}");
        if let Some(host_id) = host_id {
            assert_eq!(u32::from(id), host_id, "{id:?}");
        }
    }
    let _ = Strip::new();
}
