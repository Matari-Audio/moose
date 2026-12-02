//! The flattened param index the preset tooling reads.
//!
//! `#[derive(Params)]` emits [`Params::param_index_static`] beside
//! `param_infos_static`. Both walk the same nested groups with the same
//! base expressions, so the ids here are the runtime ids. No macro writes
//! a file: `moose::plugin!` exports `__moose_param_index`, which renders
//! [`param_index_toml`], and `cargo moose` writes `param_index.toml`.

use crate::Params;
use std::fmt::Write as _;

/// One row of the preset tooling's index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamIndexRow {
    /// The global (rebased) param id.
    pub id: u32,
    /// The Rust field path inside its own struct: `cutoff` or `slots[2]`.
    /// A nested group's rows keep their leaf path, with no slot prefix.
    pub field: &'static str,
    /// `#[param(name = "..")]`, or the field path when it has no name.
    pub name: &'static str,
    /// `#[param(unit = "..")]` as written, or `""`.
    pub unit: &'static str,
}

/// The flattened index of `P`, in declaration order: own params first,
/// then each `#[nested]` group. Projected and dynamic slots are not in it.
#[must_use]
pub fn param_index<P: Params>() -> Vec<ParamIndexRow> {
    P::param_index_static()
}

/// `param_index::<P>()` as the `param_index.toml` text `cargo moose`
/// writes and `moose_build::presets::read_param_annotations` reads.
#[must_use]
pub fn param_index_toml<P: Params>() -> String {
    render_param_index_toml(&param_index::<P>())
}

/// Render rows as `param_index.toml` text.
#[must_use]
pub fn render_param_index_toml(rows: &[ParamIndexRow]) -> String {
    let mut buf = String::new();
    for row in rows {
        buf.push_str("[[param]]\n");
        let _ = writeln!(buf, "id = {}", row.id);
        let _ = writeln!(buf, "field = \"{}\"", toml_escape(row.field));
        let _ = writeln!(buf, "name = \"{}\"", toml_escape(row.name));
        if !row.unit.is_empty() {
            let _ = writeln!(buf, "unit = \"{}\"", toml_escape(row.unit));
        }
        buf.push('\n');
    }
    buf
}

fn toml_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_escapes_and_skips_empty_unit() {
        let rows = [
            ParamIndexRow {
                id: 3,
                field: "gain",
                name: "Gain \"dB\"",
                unit: "dB",
            },
            ParamIndexRow {
                id: 9,
                field: "slots[1]",
                name: "a\\b",
                unit: "",
            },
        ];
        let text = render_param_index_toml(&rows);
        let doc: Vec<&str> = text.lines().collect();
        assert_eq!(
            doc,
            [
                "[[param]]",
                "id = 3",
                "field = \"gain\"",
                "name = \"Gain \\\"dB\\\"\"",
                "unit = \"dB\"",
                "",
                "[[param]]",
                "id = 9",
                "field = \"slots[1]\"",
                "name = \"a\\\\b\"",
                "",
            ]
        );
    }
}
