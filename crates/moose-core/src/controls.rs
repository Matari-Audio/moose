//! Machine-readable parameter descriptions for host tools and offline renderers.
//! Query on the main thread after a presentation change, never from `process()`.

use crate::diagnostics::json::push_escaped;
use crate::info::{Automation, PluginInfo};
use moose_params::{ParamFlags, ParamRange, ParamValueKind, Params};
use std::fmt::Write as _;

fn quoted(out: &mut String, s: &str) {
    out.push('"');
    push_escaped(out, s);
    out.push('"');
}

fn write_range(out: &mut String, mut range: ParamRange, value: f64) -> Result<(), &'static str> {
    let normalized = range.normalize(value);
    let mut reversed = false;
    while let ParamRange::Reversed(inner) = range {
        reversed = !reversed;
        range = *inner;
    }
    let (shape, fields): (_, &[(&str, f64)]) = match range {
        ParamRange::Linear { .. } => ("linear", &[]),
        ParamRange::Stepped { step, .. } => ("stepped", &[("step", step)]),
        ParamRange::Logarithmic { .. } => ("logarithmic", &[]),
        ParamRange::OffsetLog { offset, .. } => ("offset-log", &[("offset", offset)]),
        ParamRange::PivotedLog { mid, .. } => ("pivoted-log", &[("mid", mid)]),
        ParamRange::Skewed { factor, .. } => ("skewed", &[("factor", factor)]),
        ParamRange::SymmetricalSkewed { factor, center, .. } => (
            "symmetrical-skewed",
            &[("factor", factor), ("center", center)],
        ),
        ParamRange::Discrete { .. } => ("discrete", &[]),
        ParamRange::Enum { .. } => ("enum", &[]),
        ParamRange::Reversed(_) => unreachable!(),
    };
    if !normalized.is_finite() || fields.iter().any(|(_, n)| !n.is_finite()) {
        return Err("nonfinite control range");
    }
    let _ = write!(
        out,
        r#","normalized":{normalized},"taper":"{shape}","reversed":{reversed}"#
    );
    for (key, n) in fields {
        let _ = write!(out, r#","{key}":{n}"#);
    }
    if let Some(steps) = range.step_count() {
        let _ = write!(out, r#","steps":{steps}"#);
    }
    Ok(())
}

/// Capture the current control presentation without changing parameter values.
/// The caller owns the instance and must keep edits quiescent during the read.
/// Values, defaults, bounds and detents are plain values. Display text can use
/// different units. Dynamic assignments must be resolved again after a rescan.
///
/// # Errors
/// Rejects nonfinite metadata or values, missing parameters and a presentation
/// change during enumeration. No partial document is returned.
pub fn controls_json(info: &PluginInfo, params: &dyn Params) -> Result<String, &'static str> {
    let revision = params.parameter_presentation_revision();
    let catalog = params.param_catalog();
    let mut out = String::from(r#"{"schema":1,"plugin":"#);
    quoted(&mut out, info.clap_id);
    out.push_str(r#","version":"#);
    quoted(&mut out, info.version);
    let _ = write!(out, r#","revision":{revision},"automation":"#);
    match info.automation {
        Automation::BlockSplit { min } => {
            let _ = write!(out, r#"{{"mode":"block-split","min_samples":{min}}}"#);
        }
        Automation::PerSample => out.push_str(r#"{"mode":"per-sample"}"#),
    }
    out.push_str(r#","controls":["#);
    for (index, p) in catalog.iter().enumerate() {
        let id = p.id;
        let presentation = params.parameter_presentation(id);
        let (name, group, hidden, available) = presentation.as_ref().map_or(
            (p.name, p.group, p.flags.contains(ParamFlags::HIDDEN), true),
            |v| (v.name.as_str(), v.group.as_str(), v.hidden, v.available),
        );
        let hints = params.param_hints(id);
        let range = params.live_param_range(id).unwrap_or(p.range);
        let (min, max) = (range.min(), range.max());
        if min > max || !min.is_finite() || !max.is_finite() {
            return Err("invalid control range");
        }
        // A live value list may have shrunk since the catalog was built.
        let default = p.default_plain.clamp(min, max);
        let value = params.get_plain(id).ok_or("missing control")?;
        if !p.default_plain.is_finite()
            || !value.is_finite()
            || !hints.detents.iter().copied().all(f64::is_finite)
        {
            return Err("nonfinite control data");
        }
        if index != 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            r#"{{"id":{id},"min":{min},"max":{max},"default":{default},"value":{value},"available":{available},"hidden":{hidden}"#
        );
        write_range(&mut out, range, value)?;
        let kind = match p.kind {
            ParamValueKind::Float => "float",
            ParamValueKind::Int => "int",
            ParamValueKind::Bool => "bool",
            ParamValueKind::Enum => "enum",
            ParamValueKind::ValueList => "list",
        };
        let display = params.format_value(id, value);
        for (key, text) in [
            ("key", catalog.string_id(id)),
            ("name", Some(name)),
            ("kind", Some(kind)),
            ("group", Some(group)),
            ("unit", Some(p.unit.as_str())),
            ("description", Some(hints.description)),
            ("display", display.as_deref()),
        ] {
            if let Some(s) = text.filter(|s| !s.is_empty()) {
                let _ = write!(out, r#","{key}":"#);
                quoted(&mut out, s);
            }
        }
        for (key, flag) in [
            ("automatable", ParamFlags::AUTOMATABLE),
            ("read_only", ParamFlags::READONLY),
            ("bypass", ParamFlags::IS_BYPASS),
            ("modulatable", ParamFlags::MODULATABLE),
            ("per_note", ParamFlags::MODULATABLE_PER_NOTE),
            ("chunked", ParamFlags::CHUNKED),
        ] {
            let _ = write!(out, r#","{key}":{}"#, p.flags.contains(flag));
        }
        if !hints.detents.is_empty() {
            out.push_str(r#","detents":["#);
            for (pos, n) in hints.detents.iter().enumerate() {
                if pos != 0 {
                    out.push(',');
                }
                let _ = write!(out, "{n}");
            }
            out.push(']');
        }
        if let Some(labels) = params.value_list_labels(id) {
            out.push_str(r#","choices":["#);
            for (pos, label) in labels.iter().enumerate() {
                if pos != 0 {
                    out.push(',');
                }
                quoted(&mut out, label);
            }
            out.push(']');
        }
        out.push('}');
    }
    out.push_str("]}");
    if revision != params.parameter_presentation_revision() {
        return Err("presentation changed while reading controls");
    }
    Ok(out)
}
