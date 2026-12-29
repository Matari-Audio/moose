//! Token builders for parameter ranges, units, flags and literals.

#[cfg(test)]
use crate::fields::DefaultExpr;
use crate::fields::F64_CONSTS;
use crate::fields::ParamField;
use crate::fields::ParamKind;
use crate::fields::SnapKind;

use quote::quote;

/// Parse a range string like "linear(-60, 24)" into tokens.
/// Emit an `f64` as a decimal literal (`60.0`, `-60.0`) rather than the
/// suffixed-integer form `quote! { #f64 }` produces for whole numbers
/// (`60f64`). rustc accepts `60f64`, but rust-analyzer's proc-macro
/// expansion (reported on 1.96) rejects it with "expected Expr". The
/// decimal form round-trips cleanly and matches the hand-written
/// `0.0` / `1.0` literals the range-less default path emits.
pub(crate) fn f64_lit(v: f64) -> proc_macro2::TokenStream {
    // A `default = std::f64::consts::X` comes back out as the path: its
    // shortest decimal is exact, but it trips clippy's `approx_constant`
    // in every crate that expands the derive.
    for (value, name) in F64_CONSTS {
        if v.abs().to_bits() == value.to_bits() {
            let ident = syn::Ident::new(name, proc_macro2::Span::call_site());
            return if v < 0.0 {
                quote! { -::core::f64::consts::#ident }
            } else {
                quote! { ::core::f64::consts::#ident }
            };
        }
    }
    if v < 0.0 {
        let abs = proc_macro2::Literal::f64_unsuffixed(-v);
        quote! { -#abs }
    } else {
        let lit = proc_macro2::Literal::f64_unsuffixed(v);
        quote! { #lit }
    }
}

/// Like [`f64_lit`] for `i64` - emits `12` / `-12`, not `12i64`.
pub(crate) fn i64_lit(v: i64) -> proc_macro2::TokenStream {
    let abs = proc_macro2::Literal::u64_unsuffixed(v.unsigned_abs());
    if v < 0 {
        quote! { -#abs }
    } else {
        quote! { #abs }
    }
}

/// Like [`f64_lit`] for `usize` - emits `2`, not `2usize`.
pub(crate) fn usize_lit(v: usize) -> proc_macro2::TokenStream {
    let lit = proc_macro2::Literal::usize_unsuffixed(v);
    quote! { #lit }
}

/// Strip `<name>(...)` and return the inner argument slice.
fn strip_call<'a>(input: &'a str, name: &str) -> Option<&'a str> {
    input
        .strip_prefix(name)?
        .strip_prefix('(')?
        .strip_suffix(')')
}

fn compile_err(msg: &str) -> proc_macro2::TokenStream {
    quote! { compile_error!(#msg) }
}

/// Parse `N` comma-separated arguments of a range constructor, preserving
/// exact arity and per-argument diagnostic messages.
fn parse_named_args<T: std::str::FromStr, const N: usize>(
    kind: &str,
    inner: &str,
    labels: [&str; N],
    noun: &str,
) -> Result<[T; N], String> {
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != N {
        let count = match N {
            2 => "two",
            3 => "three",
            4 => "four",
            _ => unreachable!("only 2..=4 argument ranges exist"),
        };
        let sig = labels.join(", ");
        return Err(format!(
            "{kind} range needs {count} arguments `{kind}({sig})`, got `{kind}({inner})`"
        ));
    }
    let mut parsed = Vec::with_capacity(N);
    for (raw, label) in parts.iter().zip(labels) {
        let value = raw
            .parse::<T>()
            .map_err(|_| format!("{kind} range {label} `{raw}` is not {noun}"))?;
        parsed.push(value);
    }
    Ok(parsed.try_into().unwrap_or_else(|_| unreachable!()))
}

fn parse_three_f64(range: &str, name: &str, sig: &str) -> Option<Result<[f64; 3], String>> {
    let inner = strip_call(range, name)?;
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    let nums: Vec<f64> = parts.iter().filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 || nums.len() != 3 {
        return Some(Err(format!(
            "{name} range needs three numbers `{name}({sig})`, got `{range}`"
        )));
    }
    Some(Ok([nums[0], nums[1], nums[2]]))
}

/// Parse `offset_log(min, max, offset)` and `pivoted_log(min, max, mid)`.
/// `None` when neither prefix matches; `Some(compile_error!)` on a
/// malformed match.
pub(crate) fn parse_log_range(range: &str) -> Option<proc_macro2::TokenStream> {
    if let Some(res) = parse_three_f64(range, "offset_log", "min, max, offset") {
        let [min, max, offset] = match res {
            Ok(v) => v,
            Err(msg) => return Some(compile_err(&msg)),
        };
        if !min.is_finite()
            || !max.is_finite()
            || !offset.is_finite()
            || min >= max
            || min + offset <= 0.0
            || !(min + offset).is_finite()
            || !(max + offset).is_finite()
        {
            return Some(compile_err(&format!(
                "offset_log range needs finite min < max and finite shifted bounds with min + offset > 0, got `{range}`"
            )));
        }
        let (min, max, offset) = (f64_lit(min), f64_lit(max), f64_lit(offset));
        return Some(quote! {
            ::moose::params::ParamRange::OffsetLog { min: #min, max: #max, offset: #offset }
        });
    }
    if let Some(res) = parse_three_f64(range, "pivoted_log", "min, max, mid") {
        let [min, max, mid] = match res {
            Ok(v) => v,
            Err(msg) => return Some(compile_err(&msg)),
        };
        if !min.is_finite()
            || !max.is_finite()
            || !mid.is_finite()
            || min <= 0.0
            || mid <= min
            || max <= mid
        {
            return Some(compile_err(&format!(
                "pivoted_log range needs finite 0 < min < mid < max, got `{range}`"
            )));
        }
        let (min, max, mid) = (f64_lit(min), f64_lit(max), f64_lit(mid));
        return Some(quote! {
            ::moose::params::ParamRange::PivotedLog { min: #min, max: #max, mid: #mid }
        });
    }
    None
}

/// Parse the two power-law taper shapes (`skewed(min, max, factor)` and
/// `sym_skewed(min, max, factor, center)`). `None` when neither prefix
/// matches; `Some(compile_error!)` on a malformed match.
pub(crate) fn parse_skew_range(range: &str) -> Option<proc_macro2::TokenStream> {
    let (kind, parsed) = if let Some(inner) = strip_call(range, "skewed") {
        (
            "skewed",
            parse_named_args::<f64, 3>("skewed", inner, ["min", "max", "factor"], "a number")
                .map(|[min, max, factor]| (min, max, factor, None)),
        )
    } else {
        let inner = strip_call(range, "sym_skewed")?;
        (
            "sym_skewed",
            parse_named_args::<f64, 4>(
                "sym_skewed",
                inner,
                ["min", "max", "factor", "center"],
                "a number",
            )
            .map(|[min, max, factor, center]| (min, max, factor, Some(center))),
        )
    };

    let (min, max, factor, center) = match parsed {
        Ok(v) => v,
        Err(msg) => return Some(compile_err(&msg)),
    };
    if !min.is_finite() || !max.is_finite() || min >= max {
        let got = match center {
            Some(c) => format!("{min}, {max}, {factor}, {c}"),
            None => format!("{min}, {max}, {factor}"),
        };
        return Some(compile_err(&format!(
            "{kind} range needs finite min < max, got `{kind}({got})`"
        )));
    }
    // Reject non-positive and non-finite factors without `!(x > 0.0)`.
    if factor <= 0.0 || !factor.is_finite() {
        return Some(compile_err(&format!(
            "{kind} range needs a finite, strictly positive factor, got `{factor}`"
        )));
    }
    if let Some(center) = center {
        if !center.is_finite() || center <= min || center >= max {
            return Some(compile_err(&format!(
                "sym_skewed center must be finite and strictly between min and max, got center={center} \
                 for [{min}, {max}]"
            )));
        }
        let (min, max, factor, center) =
            (f64_lit(min), f64_lit(max), f64_lit(factor), f64_lit(center));
        return Some(quote! {
            ::moose::params::ParamRange::SymmetricalSkewed {
                min: #min, max: #max, factor: #factor, center: #center
            }
        });
    }
    let (min, max, factor) = (f64_lit(min), f64_lit(max), f64_lit(factor));
    Some(quote! {
        ::moose::params::ParamRange::Skewed { min: #min, max: #max, factor: #factor }
    })
}

pub(crate) fn parse_range_tokens(range: &str) -> proc_macro2::TokenStream {
    if let Some(inner) = strip_call(range, "linear") {
        let [min, max]: [f64; 2] =
            match parse_named_args("linear", inner, ["min", "max"], "a number") {
                Ok(v) => v,
                Err(msg) => return compile_err(&msg),
            };
        if !min.is_finite() || !max.is_finite() || min >= max {
            return compile_err(&format!(
                "linear range needs finite min < max, got `linear({min}, {max})`"
            ));
        }
        let (min, max) = (f64_lit(min), f64_lit(max));
        return quote! { ::moose::params::ParamRange::Linear { min: #min, max: #max } };
    }
    if let Some(inner) = strip_call(range, "stepped") {
        let [min, max, step]: [f64; 3] =
            match parse_named_args("stepped", inner, ["min", "max", "step"], "a number") {
                Ok(v) => v,
                Err(msg) => return compile_err(&msg),
            };
        if !min.is_finite() || !max.is_finite() || !step.is_finite() || min >= max || step <= 0.0 {
            return compile_err(&format!(
                "stepped range needs finite min < max and step > 0, got `stepped({min}, {max}, {step})`"
            ));
        }
        let (min, max, step) = (f64_lit(min), f64_lit(max), f64_lit(step));
        return quote! { ::moose::params::ParamRange::Stepped { min: #min, max: #max, step: #step } };
    }
    if let Some(inner) = strip_call(range, "log") {
        let [min, max]: [f64; 2] = match parse_named_args("log", inner, ["min", "max"], "a number")
        {
            Ok(v) => v,
            Err(msg) => return compile_err(&msg),
        };
        if !min.is_finite() || !max.is_finite() || min <= 0.0 || max <= 0.0 {
            return compile_err(&format!(
                "log range needs finite, strictly positive bounds, got `log({min}, {max})`"
            ));
        }
        if min >= max {
            return compile_err(&format!(
                "log range needs min < max, got `log({min}, {max})`"
            ));
        }
        let (min, max) = (f64_lit(min), f64_lit(max));
        return quote! { ::moose::params::ParamRange::Logarithmic { min: #min, max: #max } };
    }
    if let Some(inner) = strip_call(range, "discrete") {
        let [min, max]: [i64; 2] =
            match parse_named_args("discrete", inner, ["min", "max"], "an integer") {
                Ok(v) => v,
                Err(msg) => return compile_err(&msg),
            };
        if min >= max {
            return compile_err(&format!(
                "discrete range needs min < max, got `discrete({min}, {max})`"
            ));
        }
        let (min, max) = (i64_lit(min), i64_lit(max));
        return quote! { ::moose::params::ParamRange::Discrete { min: #min, max: #max } };
    }
    if let Some(inner) = strip_call(range, "enum") {
        let Ok(count) = inner.trim().parse::<usize>() else {
            return compile_err(&format!(
                "enum count `{}` is not a non-negative integer",
                inner.trim()
            ));
        };
        if count < 2 {
            return compile_err(&format!(
                "enum range needs at least 2 variants, got `enum({count})`"
            ));
        }
        let count = usize_lit(count);
        return quote! { ::moose::params::ParamRange::Enum { count: #count } };
    }
    if let Some(tokens) = parse_log_range(range) {
        return tokens;
    }
    if let Some(tokens) = parse_skew_range(range) {
        return tokens;
    }
    if let Some(inner) = strip_call(range, "reversed") {
        // Recursively parse the wrapped shape and flip it. The inner is a
        // const expression, so `&` promotes it to the `&'static` the
        // `Reversed` variant holds.
        let inner_tokens = parse_range_tokens(inner.trim());
        return quote! { ::moose::params::ParamRange::Reversed(&#inner_tokens) };
    }
    compile_err(&format!(
        "unknown range `{range}` - supported: linear(min, max), log(min, max), \
         stepped(min, max, step), offset_log(min, max, offset), pivoted_log(min, max, mid), skewed(min, max, factor), sym_skewed(min, max, factor, center), \
         discrete(min, max), enum(count), reversed(<range>)"
    ))
}

/// The concrete `(min, max)` a range string spans, for expansion-time
/// default validation. `None` when the bounds aren't statically known -
/// a rangeless param, or an `enum(N)` whose count comes from a
/// cross-crate sidecar rather than a literal.
pub(crate) fn range_bounds(range: &str) -> Option<(f64, f64)> {
    let range = range.trim();
    if let Some(inner) = strip_call(range, "reversed") {
        // Reversal flips only the mapping; the numeric bounds are the same.
        return range_bounds(inner);
    }
    for name in [
        "linear",
        "stepped",
        "log",
        "offset_log",
        "pivoted_log",
        "skewed",
        "sym_skewed",
    ] {
        if let Some(inner) = strip_call(range, name) {
            let mut parts = inner.split(',').map(str::trim);
            let lo = parts.next()?.parse::<f64>().ok()?;
            let hi = parts.next()?.parse::<f64>().ok()?;
            return (lo.is_finite() && hi.is_finite()).then(|| (lo.min(hi), lo.max(hi)));
        }
    }
    if let Some(inner) = strip_call(range, "discrete") {
        let mut parts = inner.split(',').map(str::trim);
        let lo = parts.next()?.parse::<i64>().ok()?;
        let hi = parts.next()?.parse::<i64>().ok()?;
        #[allow(clippy::cast_precision_loss)]
        return Some((lo.min(hi) as f64, lo.max(hi) as f64));
    }
    if let Some(inner) = strip_call(range, "enum") {
        let count = inner.trim().parse::<u32>().ok()?;
        return (count >= 1).then(|| (0.0, f64::from(count - 1)));
    }
    None
}

/// Compile-time range-containment check for a field's default. `Some`
/// message when the default (explicit, or the omitted `0.0` fallback)
/// sits outside the declared range - which panics at instantiation for
/// Int / Enum / Bool and ships mis-displayed DSP for Float. `None` for
/// enum *path* defaults (in range by construction) and shapes whose
/// bounds aren't statically known.
pub(crate) fn default_range_error(f: &ParamField) -> Option<String> {
    let a = &f.attrs;
    let (lo, hi) = range_bounds(a.range.as_deref()?)?;
    let effective = a.default.as_ref().map_or(0.0, |d| d.value);
    if !effective.is_finite() || (effective >= lo && effective <= hi) {
        return None;
    }
    let name = a.name.as_deref().unwrap_or("Unnamed");
    Some(if a.default.is_some() {
        format!("`{name}` default {effective} is outside its range [{lo}, {hi}]")
    } else {
        format!(
            "`{name}` has no `default` and its range [{lo}, {hi}] doesn't contain 0.0 - \
             add `default = <value in range>`"
        )
    })
}

/// Parse a unit string into `ParamUnit` tokens.
pub(crate) fn parse_unit_tokens(unit: &str) -> proc_macro2::TokenStream {
    if let Some(suffix) = unit.strip_prefix("custom:") {
        return quote! { ::moose::params::ParamUnit::Custom(#suffix) };
    }
    let variant = match unit {
        "dB" | "Db" | "db" => "Db",
        "Hz" | "hz" => "Hz",
        "ms" => "Milliseconds",
        "s" => "Seconds",
        "%" => "Percent",
        "st" => "Semitones",
        "pan" => "Pan",
        "deg" | "°" => "Degrees",
        "" | "none" => "None",
        // Loud compile-error rather than silent fallback - typos like
        // `"hz "` (trailing space) or `"DB"` (uppercase) shouldn't map
        // to `ParamUnit::None` and surface only as "0.5" instead of
        // "0.5 Hz" in the host.
        other => {
            return compile_err(&format!(
                "unknown unit `{other}` - supported: dB, Hz, ms, s, %, st, pan, deg, none, custom:<suffix>"
            ));
        }
    };
    let ident = syn::Ident::new(variant, proc_macro2::Span::call_site());
    quote! { ::moose::params::ParamUnit::#ident }
}

/// Parse a flags string into `ParamFlags` tokens.
pub(crate) fn parse_flags_tokens(flags: &str) -> proc_macro2::TokenStream {
    let mut parts = Vec::new();
    for flag in flags.split('|').map(|s| s.trim().to_lowercase()) {
        match flag.as_str() {
            "automatable" => parts.push(quote! { ::moose::params::ParamFlags::AUTOMATABLE }),
            "none" | "non_automatable" => {
                parts.push(quote! { ::moose::params::ParamFlags::empty() });
            }
            "hidden" => parts.push(quote! { ::moose::params::ParamFlags::HIDDEN }),
            "readonly" => parts.push(quote! { ::moose::params::ParamFlags::READONLY }),
            "bypass" => parts.push(quote! { ::moose::params::ParamFlags::IS_BYPASS }),
            "modulatable" => parts.push(quote! { ::moose::params::ParamFlags::MODULATABLE }),
            // Per-note modulation implies mono modulation.
            "modulatable_per_note" => parts.push(quote! {
                ::moose::params::ParamFlags::MODULATABLE
                    | ::moose::params::ParamFlags::MODULATABLE_PER_NOTE
            }),
            // Tolerate empty segments (a trailing `|`); reject typos loudly
            // like every sibling parser, so a `read_only` -> `readonly`
            // slip can't silently ship an automatable "read-only" param.
            "" => {}
            other => {
                return compile_err(&format!(
                    "unknown param flag `{other}` - supported: none, automatable, non_automatable, hidden, \
                     readonly, bypass, modulatable, modulatable_per_note",
                ));
            }
        }
    }
    if parts.is_empty() {
        quote! { ::moose::params::ParamFlags::AUTOMATABLE }
    } else {
        quote! { #(#parts)|* }
    }
}

/// Parse a smoothing string into `SmoothingStyle` tokens. Same
/// loud-on-malformed contract as `parse_unit_tokens` /
/// `parse_range_tokens`: every typo emits a `compile_error!` instead
/// of silently swallowing the bad value.
pub(crate) fn parse_smooth_tokens(smooth: &str) -> proc_macro2::TokenStream {
    if smooth == "none" {
        return quote! { ::moose::params::SmoothingStyle::None };
    }
    for (name, variant, example) in [
        ("linear", "Linear", "e.g. `smooth = \"linear(20)\"`"),
        ("exp", "Exponential", "e.g. `smooth = \"exp(5)\"`"),
        (
            "log",
            "Logarithmic",
            "e.g. `smooth = \"log(20)\"` for multiplicative smoothing",
        ),
    ] {
        if let Some(inner) = strip_call(smooth, name) {
            return match inner.trim().parse::<f64>() {
                Ok(ms) => {
                    let variant = syn::Ident::new(variant, proc_macro2::Span::call_site());
                    quote! { ::moose::params::SmoothingStyle::#variant(#ms) }
                }
                Err(_) => compile_err(&format!(
                    "smooth = \"{name}({inner})\" expects a numeric milliseconds value ({example})",
                )),
            };
        }
    }
    compile_err(&format!(
        "unknown smoothing style `{smooth}` - supported: \"none\", \"linear(<ms>)\", \
         \"exp(<ms>)\", \"log(<ms>)\"",
    ))
}

/// Build the `ParamHints { ... }` literal for a field that declares at least one non-default
/// hint (`desc`, `detents`, or non-`Auto` `snap`). Returns `None` when all hints are default.
pub(crate) fn gen_param_hints_literal(f: &ParamField) -> Option<proc_macro2::TokenStream> {
    let a = &f.attrs;
    let has_desc = a.desc.as_deref().is_some_and(|d| !d.is_empty());
    let has_detents = a.detents.as_ref().is_some_and(|d| !d.is_empty());
    let has_non_auto_snap = a.snap.is_some_and(|s| s != SnapKind::Auto);
    if !has_desc && !has_detents && !has_non_auto_snap {
        return None;
    }
    let desc = a.desc.as_deref().unwrap_or("");
    let detents: Vec<proc_macro2::TokenStream> = a
        .detents
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|&v| f64_lit(v))
        .collect();
    let snap = a.snap.unwrap_or(SnapKind::Auto).to_tokens();
    Some(quote! {
        ::moose::params::ParamHints {
            description: #desc,
            detents: &[#(#detents),*],
            snap: #snap,
        }
    })
}

/// Validate a field's `default = ...` against its parameter kind. Shared
/// between [`gen_param_info_literal`] and [`gen_field_constructor`] so
/// the two checks can never diverge.
fn default_value_error(f: &ParamField) -> Option<String> {
    let d = f.attrs.default.as_ref()?.value;
    let name = f.attrs.name.as_deref().unwrap_or("Unnamed");
    // Integer round-trip exactness checks - an epsilon-based
    // comparison would silently accept fractional defaults like
    // `2.5` for an `Int` / `Enum` param. The `as i64` / `as u32`
    // truncations are the round-trip's whole point.
    #[allow(
        clippy::float_cmp,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
    )]
    match f.kind {
        ParamKind::Bool if d != 0.0 && d != 1.0 => {
            Some(format!("BoolParam default {name} must be 0 or 1; got {d}"))
        }
        ParamKind::Int if !d.is_finite() || (d as i64 as f64) != d => Some(format!(
            "IntParam '{name}' default must be an integer literal; got {d}"
        )),
        ParamKind::Enum | ParamKind::ValueList
            if !d.is_finite() || d < 0.0 || f64::from(d as u32) != d =>
        {
            Some(format!(
                "EnumParam/ValueListParam '{name}' default must be a non-negative integer (variant index); got {d}"
            ))
        }
        ParamKind::Float if !d.is_finite() => Some(format!(
            "FloatParam '{name}' default must be finite; got {d}"
        )),
        _ => None,
    }
}

/// Build the `ParamInfo { ... }` literal for a `#[param(...)]` field.
///
/// Shared between [`gen_field_constructor`] (which wraps it in a
/// `FloatParam`/`BoolParam`/etc. constructor at runtime) and the
/// derive's static-metadata path
/// ([`Params::param_infos_static`](moose_params::Params::param_infos_static)),
/// which lifts the same literal into a `LazyLock<Vec<ParamInfo>>` so
/// format wrappers can read parameter metadata without constructing a
/// plugin instance. Returns `None` when a compile-time validation
/// (default-out-of-range etc.) failed; the caller's `compile_error!`
/// path handles that branch.
pub(crate) fn gen_param_info_literal(f: &ParamField) -> Option<proc_macro2::TokenStream> {
    if default_value_error(f).is_some() {
        return None;
    }
    let a = &f.attrs;
    let id = f.id();
    let name = a.name.as_deref().unwrap_or("Unnamed");
    let short_name = a.short_name.as_deref().unwrap_or(name);
    let group = a.group.as_deref().unwrap_or("");

    let default_plain = a
        .default
        .as_ref()
        .map_or_else(|| quote! { 0.0 }, |d| f64_lit(d.value));

    let range = match &a.range {
        Some(r) => parse_range_tokens(r),
        None => match f.kind {
            ParamKind::Bool => quote! { ::moose::params::ParamRange::Discrete { min: 0, max: 1 } },
            ParamKind::Enum => {
                if let Some(ref enum_ty) = f.enum_type {
                    quote! { ::moose::params::ParamRange::Enum { count: <#enum_ty as ::moose::params::ParamEnum>::variant_count() } }
                } else {
                    quote! { ::moose::params::ParamRange::Enum { count: 2 } }
                }
            }
            ParamKind::ValueList => quote! { ::moose::params::ParamRange::Enum { count: 1 } },
            _ => quote! { ::moose::params::ParamRange::Linear { min: 0.0, max: 1.0 } },
        },
    };

    let unit = a.unit.as_deref().map_or_else(
        || quote! { ::moose::params::ParamUnit::None },
        parse_unit_tokens,
    );

    // The explicit-flags path lets a plugin pass `flags = "hidden |
    // bypass"` to override AUTOMATABLE; OR in CHUNKED on the default
    // path (and on the explicit path unless the plugin opted out via
    // `chunk = false`) so the wrapper-side chunker treats every param
    // as a split point by default. See the
    // `parameter-dependent-chunking.md` design doc.
    let base_flags = a.flags.as_deref().map_or_else(
        || quote! { ::moose::params::ParamFlags::AUTOMATABLE },
        parse_flags_tokens,
    );
    let flags = if a.chunk.unwrap_or(true) {
        quote! { (#base_flags).union(::moose::params::ParamFlags::CHUNKED) }
    } else {
        base_flags
    };

    let kind = match f.kind {
        ParamKind::Float => quote! { ::moose::params::ParamValueKind::Float },
        ParamKind::Int => quote! { ::moose::params::ParamValueKind::Int },
        ParamKind::Bool => quote! { ::moose::params::ParamValueKind::Bool },
        ParamKind::Enum => quote! { ::moose::params::ParamValueKind::Enum },
        ParamKind::ValueList => quote! { ::moose::params::ParamValueKind::ValueList },
    };

    let midi_map = a.midi_map.map_or_else(
        || quote! { None },
        |k| {
            let src = k.to_tokens();
            quote! { Some(#src) }
        },
    );
    let midi_channel = a.midi_channel.map_or_else(
        || quote! { None },
        |ch| {
            let lit = proc_macro2::Literal::u8_unsuffixed(ch);
            quote! { Some(#lit) }
        },
    );

    Some(quote! {
        ::moose::params::ParamInfo {
            id: #id,
            name: #name,
            short_name: #short_name,
            group: #group,
            range: #range,
            default_plain: #default_plain,
            flags: #flags,
            unit: #unit,
            kind: #kind,
            midi_map: #midi_map,
            midi_channel: #midi_channel,
        }
    })
}

/// Generate a constructor call for a field with `#[param(...)]` attributes.
///
/// `f.id()` carries the `expect`-guarded "must run after auto-assign"
/// invariant; using it here surfaces the order-of-call contract at
/// construction time instead of silently minting `id = 0`. Today every
/// caller drives this via `assign_param_ids` first, but a future
/// refactor that calls `gen_field_constructor` out of order panics
/// with a precise message rather than producing colliding id=0 params.
pub(crate) fn gen_field_constructor(f: &ParamField, slot: usize) -> proc_macro2::TokenStream {
    // Compile-time sanity check on `default = ...` and range containment.
    // Lands in `field: <expr>` position, so no trailing `;`.
    if let Some(msg) = default_value_error(f).or_else(|| default_range_error(f)) {
        return compile_err(&msg);
    }
    let _ = f.id();
    // The metadata lives in the struct's static table (see `new()`);
    // the param borrows its slot and carries only its id.
    let info = quote! { &__MOOSE_PARAM_INFOS[#slot] };

    match f.kind {
        ParamKind::Float => {
            let smooth = f.attrs.smooth.as_deref().map_or_else(
                || quote! { ::moose::params::SmoothingStyle::None },
                parse_smooth_tokens,
            );
            quote! { ::moose::params::FloatParam::new(#info, #smooth) }
        }
        ParamKind::Bool => quote! { ::moose::params::BoolParam::new(#info) },
        ParamKind::Int => quote! { ::moose::params::IntParam::new(#info) },
        ParamKind::Enum => quote! { ::moose::params::EnumParam::new(#info) },
        ParamKind::ValueList => quote! { ::moose::params::ValueListParam::new(#info) },
    }
}

#[cfg(test)]
mod parse_default_tests {
    use super::*;
    use crate::fields::parse_default_expr;

    fn eval(src: &str) -> Option<f64> {
        let expr: syn::Expr = syn::parse_str(src).expect("test input must parse as Expr");
        parse_default_expr(&expr)
    }

    #[test]
    fn numeric_literals() {
        assert_eq!(eval("0.5"), Some(0.5));
        assert_eq!(eval("3"), Some(3.0));
        assert_eq!(eval("-1"), Some(-1.0));
        assert_eq!(eval("-0.25"), Some(-0.25));
        assert_eq!(eval("true"), Some(1.0));
        assert_eq!(eval("false"), Some(0.0));
    }

    #[test]
    fn f64_lit_emits_std_consts_as_paths() {
        let lit = |v: f64| f64_lit(v).to_string().replace(' ', "");
        assert_eq!(
            lit(std::f64::consts::FRAC_1_SQRT_2),
            "::core::f64::consts::FRAC_1_SQRT_2"
        );
        assert_eq!(lit(-std::f64::consts::PI), "-::core::f64::consts::PI");
        assert_eq!(lit(0.5), "0.5");
    }

    #[test]
    fn flags_none_is_empty() {
        let tokens = parse_flags_tokens("none").to_string().replace(' ', "");
        assert_eq!(tokens, "::moose::params::ParamFlags::empty()");
    }

    #[test]
    fn std_f64_const_paths() {
        // All three accepted prefixes resolve to the same value.
        let pi = std::f64::consts::PI;
        assert_eq!(eval("std::f64::consts::PI"), Some(pi));
        assert_eq!(eval("core::f64::consts::PI"), Some(pi));
        assert_eq!(eval("f64::consts::PI"), Some(pi));
        // Negation composes with `Expr::Unary`.
        assert_eq!(eval("-std::f64::consts::PI"), Some(-pi));
        // A handful of others to confirm the table.
        assert_eq!(eval("std::f64::consts::TAU"), Some(std::f64::consts::TAU));
        assert_eq!(
            eval("std::f64::consts::SQRT_2"),
            Some(std::f64::consts::SQRT_2)
        );
        assert_eq!(
            eval("std::f64::consts::FRAC_PI_2"),
            Some(std::f64::consts::FRAC_PI_2)
        );
        assert_eq!(eval("std::f64::consts::LN_2"), Some(std::f64::consts::LN_2));
    }

    #[test]
    fn rejected_shapes() {
        // Unknown const ident under an accepted prefix.
        assert_eq!(eval("std::f64::consts::DOES_NOT_EXIST"), None);
        // Bare ident: ambiguous with crate-local consts, so not accepted.
        assert_eq!(eval("PI"), None);
        // Arbitrary crate path.
        assert_eq!(eval("crate::FOO"), None);
        // `f32::consts::*` is out of scope - the macro embeds `f64`.
        assert_eq!(eval("std::f32::consts::PI"), None);
        // Function calls and arithmetic expressions are not const-evaluated.
        assert_eq!(eval("some_fn()"), None);
        assert_eq!(eval("1 + 2"), None);
    }

    #[test]
    fn non_finite_range_args_produce_compile_error() {
        for bad in [
            "linear(NaN, 1.0)",
            "linear(-inf, 1.0)",
            "linear(0.0, inf)",
            "log(1.0, inf)",
            "offset_log(0.0, inf, 1.0)",
            "offset_log(0.0, 1.0, inf)",
            "pivoted_log(1.0, inf, 2.0)",
            "skewed(0.0, 1.0, inf)",
            "skewed(0.0, inf, 1.0)",
            "sym_skewed(0.0, 1.0, inf, 0.5)",
            "sym_skewed(0.0, 1.0, 1.0, NaN)",
        ] {
            let rendered = parse_range_tokens(bad).to_string();
            assert!(
                rendered.contains("compile_error"),
                "expected compile_error for `{bad}`, got `{rendered}`"
            );
        }
    }

    #[test]
    fn range_bounds_cover_offset_and_pivoted_log() {
        assert_eq!(
            range_bounds("offset_log(0.0, 20000.0, 10.0)"),
            Some((0.0, 20000.0))
        );
        assert_eq!(
            range_bounds("pivoted_log(20.0, 20000.0, 1000.0)"),
            Some((20.0, 20000.0))
        );
        assert_eq!(
            range_bounds("reversed(pivoted_log(20.0, 20000.0, 1000.0))"),
            Some((20.0, 20000.0))
        );
        assert_eq!(range_bounds("linear(-inf, 1.0)"), None);
    }

    #[test]
    fn default_range_error_checks_const_paths_and_log_variants() {
        use crate::fields::ParamAttrs;
        let make_field = |range: &str, default: Option<DefaultExpr>| ParamField {
            ident: syn::Ident::new("p", proc_macro2::Span::call_site()),
            kind: ParamKind::Float,
            enum_type: None,
            index: None,
            attrs: ParamAttrs {
                name: Some("P".into()),
                range: Some(range.into()),
                default,
                ..ParamAttrs::default()
            },
        };
        let mut nonfinite = make_field(
            "linear(0, 1)",
            Some(DefaultExpr {
                value: f64::INFINITY,
            }),
        );
        nonfinite.attrs.id = Some(0);
        assert!(gen_param_info_literal(&nonfinite).is_none());
        assert!(
            gen_field_constructor(&nonfinite, 0)
                .to_string()
                .contains("must be finite")
        );
        for range in [
            "offset_log(1e308, 1.5e308, 1e308)",
            "offset_log(1, 1.5e308, 1e308)",
        ] {
            assert!(
                parse_log_range(range)
                    .unwrap()
                    .to_string()
                    .contains("compile_error")
            );
        }
        let pi_path = DefaultExpr {
            value: std::f64::consts::PI,
        };
        assert!(default_range_error(&make_field("linear(0.0, 1.0)", Some(pi_path))).is_some());
        let ok_const = DefaultExpr {
            value: std::f64::consts::FRAC_1_SQRT_2,
        };
        assert!(default_range_error(&make_field("linear(0.0, 1.0)", Some(ok_const))).is_none());
        // Omitted default (0.0) is outside pivoted_log(20, 20000, 1000)
        assert!(
            default_range_error(&make_field("pivoted_log(20.0, 20000.0, 1000.0)", None)).is_some()
        );
        // Out-of-bounds default on offset_log
        let bad_off = DefaultExpr { value: -5.0 };
        assert!(
            default_range_error(&make_field("offset_log(0.0, 100.0, 1.0)", Some(bad_off)))
                .is_some()
        );
    }

    #[test]
    fn snap_kind_and_param_hints_literal() {
        use crate::fields::ParamAttrs;
        assert_eq!(SnapKind::parse_str("cutoff"), Ok(SnapKind::Cutoff));
        assert_eq!(
            SnapKind::parse_str("divisions(12)"),
            Ok(SnapKind::Divisions(12))
        );
        assert!(SnapKind::parse_str("divisions(0)").is_err());
        assert!(SnapKind::parse_str("bogus").is_err());

        let auto_only = ParamField {
            ident: syn::Ident::new("gain", proc_macro2::Span::call_site()),
            kind: ParamKind::Float,
            enum_type: None,
            index: None,
            attrs: ParamAttrs {
                snap: Some(SnapKind::Auto),
                ..ParamAttrs::default()
            },
        };
        assert!(gen_param_hints_literal(&auto_only).is_none());

        let hinted = ParamField {
            ident: syn::Ident::new("gain", proc_macro2::Span::call_site()),
            kind: ParamKind::Float,
            enum_type: None,
            index: None,
            attrs: ParamAttrs {
                desc: Some("Output gain".into()),
                detents: Some(vec![-6.0, 0.0, 6.0]),
                snap: Some(SnapKind::Db),
                ..ParamAttrs::default()
            },
        };
        let tokens = gen_param_hints_literal(&hinted)
            .expect("hinted field emits ParamHints")
            .to_string();
        assert!(tokens.contains("Output gain"));
        assert!(tokens.contains("- 6.0"));
        assert!(tokens.contains("ParamSnap :: Db"));
    }
}
