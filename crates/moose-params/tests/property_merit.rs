//! Model-based property tests: `DynamicParams` slot edits, `ValueListParam`
//! index invariants and `ParamRange` taper monotonicity. Every expectation
//! comes from an independent model of the documented contract, never from
//! the code under test.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "oracles cast small, range-checked counts and compare exact endpoints"
)]

use moose_params::{
    CatalogChange, DynamicParams, ParamFlags, ParamInfo, ParamRange, ParamUnit, ParamValueKind,
    Params, ResizeValuePolicy, SlotDef, SlotRange, ValueListParam,
};
use proptest::prelude::*;

const N: usize = 4;

// ---------------------------------------------------------------- slot edits

#[derive(Clone, Debug)]
enum Op {
    Bind(usize, SlotRange, f64),
    Rename(usize, u8),
    Move(usize, u8),
    Reorder(usize, Option<u32>),
    Hide(usize, bool),
    Resize(usize, SlotRange, ResizeValuePolicy),
    Unbind(usize),
    Replace(usize, SlotRange),
    SetPlain(usize, f64),
    Modulate(usize, f64),
}

fn continuous() -> impl Strategy<Value = SlotRange> {
    prop_oneof![
        (-100.0..100.0f64, 0.001..200.0f64).prop_map(|(min, span)| SlotRange::Linear {
            min,
            max: min + span
        }),
        (0.001..100.0f64, 1.001..1000.0f64).prop_map(|(min, ratio)| SlotRange::Log {
            min,
            max: min * ratio
        }),
    ]
}

fn range() -> impl Strategy<Value = SlotRange> {
    prop_oneof![
        3 => continuous(),
        1 => (1usize..6).prop_map(|n| SlotRange::Choice((0..n).map(|i| format!("c{i}")).collect())),
        1 => Just(SlotRange::Toggle),
    ]
}

fn op() -> impl Strategy<Value = Op> {
    let slot = 0..N;
    prop_oneof![
        (slot.clone(), range(), -1000.0..1000.0f64).prop_map(|(s, r, d)| Op::Bind(s, r, d)),
        (slot.clone(), any::<u8>()).prop_map(|(s, n)| Op::Rename(s, n % 4)),
        (slot.clone(), any::<u8>()).prop_map(|(s, g)| Op::Move(s, g % 3)),
        (slot.clone(), proptest::option::of(0u32..8)).prop_map(|(s, o)| Op::Reorder(s, o)),
        (slot.clone(), any::<bool>()).prop_map(|(s, h)| Op::Hide(s, h)),
        (
            slot.clone(),
            range(),
            prop_oneof![
                Just(ResizeValuePolicy::PreservePlain),
                Just(ResizeValuePolicy::PreserveNormalized)
            ]
        )
            .prop_map(|(s, r, p)| Op::Resize(s, r, p)),
        slot.clone().prop_map(Op::Unbind),
        (slot.clone(), range()).prop_map(|(s, r)| Op::Replace(s, r)),
        (slot.clone(), -1000.0..1000.0f64).prop_map(|(s, v)| Op::SetPlain(s, v)),
        (slot, -5.0..5.0f64).prop_map(|(s, m)| Op::Modulate(s, m)),
    ]
}

/// Independent model of a slot's value range (bounds only).
fn bounds(r: &SlotRange) -> (f64, f64) {
    match r {
        SlotRange::Linear { min, max } | SlotRange::Log { min, max } => (*min, *max),
        SlotRange::Int { min, max } => (f64::from(*min), f64::from(*max)),
        SlotRange::Toggle => (0.0, 1.0),
        SlotRange::Choice(l) => (0.0, (l.len().max(1) - 1) as f64),
    }
}

fn is_continuous(r: &SlotRange) -> bool {
    matches!(r, SlotRange::Linear { .. } | SlotRange::Log { .. })
}

/// Normalized position of `plain` in `r`, computed from first principles.
fn norm(r: &SlotRange, plain: f64) -> f64 {
    let (min, max) = bounds(r);
    let t = match r {
        SlotRange::Log { .. } => (plain.max(min).ln() - min.ln()) / (max.ln() - min.ln()),
        _ if max == min => 0.0,
        _ => (plain - min) / (max - min),
    };
    t.clamp(0.0, 1.0)
}

fn denorm(r: &SlotRange, t: f64) -> f64 {
    let (min, max) = bounds(r);
    match r {
        SlotRange::Log { .. } => (min.ln() + t * (max.ln() - min.ln())).exp(),
        SlotRange::Linear { .. } => min + t * (max - min),
        _ => (min + t * (max - min)).round(),
    }
}

fn close(a: f64, b: f64, scale: f64) -> bool {
    (a - b).abs() <= 1e-9 * scale.abs().max(1.0)
}

fn same_kind(a: &SlotRange, b: &SlotRange) -> bool {
    is_continuous(a) && is_continuous(b)
        || std::mem::discriminant(a) == std::mem::discriminant(b) && !is_continuous(a)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Each op runs in its own transaction. Only an unbind, an explicit
    /// destructive replace, or a `bind` that changes the bound slot's shape
    /// may report a removed id; every other edit keeps id and modulation.
    #[test]
    fn slot_edits_obey_destructiveness_model(ops in proptest::collection::vec(op(), 1..40)) {
        let params = DynamicParams::<N>::new();
        let slots: Vec<_> = params.slots().collect();
        let ids: Vec<u32> = slots.iter().map(|&s| params.id(s)).collect();
        // Model: bound range per slot.
        let mut model: Vec<Option<SlotRange>> = vec![None; N];

        for op in ops {
            let before_plain: Vec<f64> = slots.iter().map(|&s| params.plain(s)).collect();
            let before_mod: Vec<f64> = slots.iter().map(|&s| params.modulation(s)).collect();
            let _ = params.take_catalog_changes();

            let (target, expect_removed, non_destructive) = match &op {
                Op::Bind(s, r, d) => {
                    let old = model[*s].replace(r.clone());
                    params.edit(|tx| tx.bind(slots[*s], SlotDef::new("p", r.clone()).with_default(*d)));
                    // Same range & function as before = metadata-only update.
                    let removed = old.as_ref().is_some_and(|o| o != r);
                    (*s, removed, old.as_ref() == Some(r))
                }
                Op::Rename(s, n) => {
                    params.edit(|tx| tx.rename(slots[*s], format!("n{n}")));
                    (*s, false, true)
                }
                Op::Move(s, g) => {
                    params.edit(|tx| tx.move_to_group(slots[*s], format!("g{g}")));
                    (*s, false, true)
                }
                Op::Reorder(s, o) => {
                    params.edit(|tx| tx.reorder(slots[*s], *o));
                    (*s, false, true)
                }
                Op::Hide(s, h) => {
                    params.edit(|tx| tx.set_hidden(slots[*s], *h));
                    (*s, false, true)
                }
                Op::Resize(s, r, policy) => {
                    let res = params.edit(|tx| tx.resize_range_in_place(slots[*s], r.clone(), None, *policy));
                    match &model[*s] {
                        None => prop_assert!(res.is_err(), "resize of a free slot must fail"),
                        Some(old) if !same_kind(old, r) => {
                            prop_assert!(res.is_err(), "kind change {old:?} -> {r:?} must fail");
                        }
                        Some(old) => {
                            prop_assert!(res.is_ok());
                            let got = params.plain(slots[*s]);
                            let cur = before_plain[*s];
                            let (min, max) = bounds(r);
                            match policy {
                                ResizeValuePolicy::PreservePlain => {
                                    let want = if is_continuous(r) { cur.clamp(min, max) } else { cur.clamp(min, max).round() };
                                    prop_assert!(close(got, want, max), "PreservePlain {old:?}->{r:?}: {cur} -> {got}, want {want}");
                                }
                                ResizeValuePolicy::PreserveNormalized => {
                                    let want = denorm(r, norm(old, cur));
                                    if is_continuous(r) {
                                        prop_assert!(close(got, want, max), "PreserveNormalized {old:?}->{r:?}: {cur} -> {got}, want {want}");
                                    } else {
                                        prop_assert!(got == got.round() && (min..=max).contains(&got), "{got} not an index of {r:?}");
                                    }
                                }
                            }
                            model[*s] = Some(r.clone());
                        }
                    }
                    (*s, false, true)
                }
                Op::Unbind(s) => {
                    let old = model[*s].take();
                    params.edit(|tx| tx.unbind(slots[*s]));
                    (*s, old.is_some(), false)
                }
                Op::Replace(s, r) => {
                    let old = model[*s].replace(r.clone());
                    params.edit(|tx| tx.replace_destructive(slots[*s], SlotDef::new("p", r.clone())));
                    (*s, old.is_some(), false)
                }
                Op::SetPlain(s, v) => {
                    params.set_plain(ids[*s], *v);
                    if let Some(r) = &model[*s] {
                        let (min, max) = bounds(r);
                        let got = params.plain(slots[*s]);
                        prop_assert!(got >= min - 1e-9 * max.abs().max(1.0) && got <= max + 1e-9 * max.abs().max(1.0));
                    }
                    (*s, false, true)
                }
                Op::Modulate(s, m) => {
                    params.set_modulation(ids[*s], *m);
                    prop_assert_eq!(params.modulation(slots[*s]).to_bits(), m.to_bits());
                    continue;
                }
            };

            let changes = params.take_catalog_changes();
            let want_removed: Vec<u32> = if expect_removed { vec![ids[target]] } else { vec![] };
            prop_assert_eq!(&changes.removed, &want_removed, "op {:?}", op);
            // Ids are never reassigned.
            for (&s, &id) in slots.iter().zip(&ids) {
                prop_assert_eq!(params.id(s), id);
            }
            if non_destructive {
                prop_assert!(!changes.flags.contains(CatalogChange::STRUCTURE), "op {op:?} flagged STRUCTURE");
                prop_assert_eq!(params.modulation(slots[target]).to_bits(), before_mod[target].to_bits(), "modulation lost by {:?}", op);
            }
            // Untouched slots keep value and modulation bit-for-bit.
            for i in (0..N).filter(|&i| i != target) {
                prop_assert_eq!(params.plain(slots[i]).to_bits(), before_plain[i].to_bits());
                prop_assert_eq!(params.modulation(slots[i]).to_bits(), before_mod[i].to_bits());
            }
        }
    }
}

// --------------------------------------------------------------- value list

fn info(range: ParamRange, kind: ParamValueKind) -> &'static ParamInfo {
    Box::leak(Box::new(ParamInfo {
        id: 7,
        name: "p",
        short_name: "p",
        group: "",
        range,
        default_plain: 0.0,
        flags: ParamFlags::AUTOMATABLE,
        unit: ParamUnit::None,
        kind,
        midi_map: None,
        midi_channel: None,
    }))
}

#[derive(Clone, Debug)]
enum ListOp {
    Labels(usize),
    Index(u32),
    Normalized(f64),
}

proptest! {
    /// The selected index stays below the label count through any sequence,
    /// follows a model (clamp on set, clamp on shrink), and the normalized
    /// value round-trips to the same index.
    #[test]
    fn value_list_index_always_in_range(ops in proptest::collection::vec(prop_oneof![
        (0usize..12).prop_map(ListOp::Labels),
        any::<u32>().prop_map(|i| ListOp::Index(i % 16)),
        prop_oneof![-0.5..1.5f64, Just(f64::NAN), Just(f64::INFINITY)].prop_map(ListOp::Normalized),
    ], 1..60)) {
        let p = ValueListParam::new(info(ParamRange::Enum { count: 3 }, ParamValueKind::ValueList));
        let (mut count, mut index) = (3u32, 0u32);
        for op in ops {
            match op {
                ListOp::Labels(n) => {
                    let ok = p.set_labels((0..n).map(|i| format!("v{i}")));
                    prop_assert_eq!(ok, n > 0);
                    if n > 0 {
                        count = n as u32;
                        index = index.min(count - 1);
                    }
                }
                ListOp::Index(i) => {
                    p.set_index(i);
                    index = i.min(count - 1);
                }
                ListOp::Normalized(n) => {
                    p.set_normalized(n);
                    if n.is_finite() {
                        let n = n.clamp(0.0, 1.0);
                        // Nearest index of `count` evenly spaced positions.
                        index = (n * f64::from(count - 1)).round() as u32;
                    }
                }
            }
            prop_assert_eq!(p.len() as u32, count);
            prop_assert_eq!(p.index(), index);
            prop_assert!(p.index() < count);
            let before = p.index();
            p.set_normalized(p.get_normalized());
            prop_assert_eq!(p.index(), before, "normalized round trip moved the index");
        }
    }
}

// ------------------------------------------------------------------ tapers

fn taper() -> impl Strategy<Value = ParamRange> {
    prop_oneof![
        (-1e4..1e4f64, 1e-3..1e4f64).prop_map(|(min, span)| ParamRange::Linear {
            min,
            max: min + span
        }),
        (1e-4..1e3f64, 1.001..1e5f64).prop_map(|(min, ratio)| ParamRange::Logarithmic {
            min,
            max: min * ratio
        }),
        (-1e3..1e3f64, 1e-3..1e4f64, 0.05..20.0f64).prop_map(|(min, span, factor)| {
            ParamRange::Skewed {
                min,
                max: min + span,
                factor,
            }
        }),
    ]
}

/// Round-trip error budget from conditioning, not a fudge factor: storing
/// `min + t * span` rounds `t` by up to `4 eps (|min| + |max|) / span`, and
/// the skew maps that through `d n / d t = factor * t^(factor - 1)`.
fn round_trip_tol(r: &ParamRange, n: f64) -> f64 {
    let (min, max, factor) = match *r {
        ParamRange::Linear { min, max } => (min, max, 1.0),
        ParamRange::Skewed { min, max, factor } => (min, max, factor),
        // ln/exp round trip: a few ulp of the log-domain position.
        _ => return 1e-12,
    };
    let dt = 4.0 * f64::EPSILON * (min.abs() + max.abs()) / (max - min);
    let t = n.powf(factor.recip());
    if t <= dt {
        // `t` itself is below storage resolution; any n mapping there is
        // indistinguishable after the round trip.
        return (2.0 * dt).powf(factor) + 1e-15;
    }
    2.0 * f64::EPSILON + 2.0 * factor * t.powf(factor - 1.0) * dt
}

fn taper_config() -> ProptestConfig {
    let default_cases = if cfg!(debug_assertions) { 128 } else { 1024 };
    ProptestConfig {
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|c| c.parse().ok())
            .unwrap_or(default_cases),
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(taper_config())]

    /// `n1 <= n2 => plain(n1) <= plain(n2)`, plain stays inside the bounds
    /// (to rounding), and normalize(denormalize(n)) returns n.
    #[test]
    fn tapers_are_monotone_bounded_and_round_trip(r in taper(), a in 0.0..=1.0f64, b in 0.0..=1.0f64) {
        let (n1, n2) = if a <= b { (a, b) } else { (b, a) };
        let (p1, p2) = (r.denormalize(n1), r.denormalize(n2));
        prop_assert!(p1.is_finite() && p2.is_finite());
        prop_assert!(p1 <= p2, "{r:?}: plain({n1}) = {p1} > plain({n2}) = {p2}");
        let tol = 1e-12 * r.max().abs().max(r.min().abs()).max(1.0);
        for p in [p1, p2] {
            prop_assert!(p >= r.min() - tol && p <= r.max() + tol, "{r:?}: {p} out of bounds");
        }
        for n in [n1, n2] {
            let back = r.normalize(r.denormalize(n));
            prop_assert!((back - n).abs() <= round_trip_tol(&r, n), "{r:?}: {n} -> {back}");
        }
        prop_assert_eq!(r.denormalize(0.0), r.min());
        prop_assert!((r.denormalize(1.0) - r.max()).abs() <= tol);
    }
}
