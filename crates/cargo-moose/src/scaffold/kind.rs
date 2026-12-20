//! Plugin kind - drives the per-kind text fragments injected into
//! the scaffold's lib.rs (params struct, process body, layout knob,
//! plugin macro args, effect-only tests).
//!
//! Every per-kind axis lives as a method on `PluginKind` so adding
//! a fourth variant (or tweaking one variant's `process` template)
//! is a one-place change.

use super::statefulness::Statefulness;

#[derive(Clone, Copy, PartialEq)]
pub enum PluginKind {
    Effect,
    Instrument,
    Midi,
}

impl std::str::FromStr for PluginKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "effect" => Ok(Self::Effect),
            "instrument" => Ok(Self::Instrument),
            "midi" => Ok(Self::Midi),
            other => Err(format!(
                "Unknown plugin type: {other} (expected effect, instrument, or midi)"
            )),
        }
    }
}

impl std::fmt::Display for PluginKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.category())
    }
}

impl PluginKind {
    #[must_use]
    pub fn category(self) -> &'static str {
        match self {
            Self::Instrument => "instrument",
            Self::Midi => "midi",
            Self::Effect => "effect",
        }
    }

    #[must_use]
    pub fn au_tag(self) -> &'static str {
        match self {
            Self::Instrument => "Synthesizer",
            Self::Midi => "MIDI",
            Self::Effect => "Effects",
        }
    }

    /// Default VST3 secondary subcategory baked into the scaffolded
    /// `moose.toml`. Without it, hosts like Cubase bucket the plug-in
    /// under "Other". The user is expected to tighten this to the
    /// actual effect kind (`Delay`, `Reverb`, `Distortion`, …) once
    /// the DSP shape is settled; `Tools` is the safe placeholder for
    /// generic effects. `NoteEffect` / Midi plug-ins get a value too,
    /// but `moose-vst3` overrides them to `Fx|Event` regardless.
    #[must_use]
    pub fn vst3_subcategory(self) -> &'static str {
        match self {
            Self::Instrument => "Synth",
            Self::Effect | Self::Midi => "Tools",
        }
    }

    /// `Plugin::bus_layouts()` method body for non-stereo
    /// kinds. Empty string for stereo (the trait default), so
    /// the scaffold doesn't emit a redundant override.
    #[must_use]
    pub fn bus_layouts_method(self) -> &'static str {
        match self {
            Self::Instrument => {
                "    fn bus_layouts() -> Vec<BusLayout> {\n        \
                 vec![BusLayout::new().with_output(\"Main\", ChannelConfig::Stereo)]\n    \
                 }\n\n"
            }
            _ => "",
        }
    }

    /// Per-kind `Params` struct, with `{struct_name}` substituted.
    #[must_use]
    pub fn params_struct(self, struct_name: &str) -> String {
        let tpl = match self {
            Self::Midi => MIDI_PARAMS_STRUCT,
            _ => DEFAULT_PARAMS_STRUCT,
        };
        tpl.replace("{struct_name}", struct_name)
    }

    #[must_use]
    pub fn layout_knob(self) -> &'static str {
        match self {
            Self::Midi => {
                "bridge.bind(ui, P::Semitones, |ui, id, v| knob(ui, id, \"Semitones\", v, 0.0..=1.0).size(L))"
            }
            _ => {
                "bridge.bind(ui, P::Gain, |ui, id, v| knob(ui, id, \"Gain\", v, 0.0..=1.0).size(L))"
            }
        }
    }

    /// Per-kind `process` body. A stateful effect ramps its gain with
    /// the `ParamSmoother` its processor owns; a pure one has nowhere to
    /// keep a ramp and reads the target.
    #[must_use]
    pub fn process_body(self, statefulness: Statefulness) -> String {
        let processor_arg = match (self, statefulness) {
            (_, Statefulness::Pure) => "_processor: &mut ()",
            (Self::Effect, Statefulness::Stateful) => "processor: &mut Self::Processor",
            (_, Statefulness::Stateful) => "_processor: &mut Self::Processor",
        };
        let body = match (self, statefulness) {
            (Self::Instrument, _) => INSTRUMENT_PROCESS_BODY,
            (Self::Midi, _) => MIDI_PROCESS_BODY,
            (Self::Effect, Statefulness::Pure) => PURE_EFFECT_PROCESS_BODY,
            (Self::Effect, Statefulness::Stateful) => STATEFUL_EFFECT_PROCESS_BODY,
        };
        body.replace("{processor_arg}", processor_arg)
    }

    /// Fields of a stateful plugin's processor: the effect's gain
    /// smoother and the rate to re-seat it at, nothing for the other kinds.
    #[must_use]
    pub fn state_fields(self) -> &'static str {
        match self {
            Self::Effect => {
                "    gain: ParamSmoother,\n    \
                 /// Rate the processor was activated at, for re-seating `gain` in `reset`.\n    \
                 sample_rate: f64,\n"
            }
            Self::Instrument | Self::Midi => "    // Voices, filters and ramps go here.\n",
        }
    }

    /// `activate`, ending in a blank line. A pure plugin builds nothing;
    /// a stateful one builds its processor (the place to size buffers).
    #[must_use]
    pub fn activate_method(self, statefulness: Statefulness, struct_name: &str) -> String {
        let (shared, config, ret, body) = match (self, statefulness) {
            (_, Statefulness::Pure) => {
                ("_shared", "_config", "()".to_string(), "Ok(())".to_string())
            }
            (Self::Effect, Statefulness::Stateful) => (
                "shared",
                "config",
                format!("{struct_name}Processor"),
                format!(
                    "let mut gain = ParamSmoother::default();\n        \
                     gain.reset(&shared.gain, config.sample_rate);\n        \
                     Ok({struct_name}Processor {{\n            \
                     gain,\n            \
                     sample_rate: config.sample_rate,\n        }})"
                ),
            ),
            (_, Statefulness::Stateful) => (
                "_shared",
                "_config",
                format!("{struct_name}Processor"),
                format!("Ok({struct_name}Processor {{}})"),
            ),
        };
        format!(
            "    fn activate(\n        {shared}: &Self::Shared,\n        \
             {config}: &AudioConfig,\n        \
             _cx: &InitContext,\n    ) -> Result<{ret}, PreparationError> {{\n        \
             {body}\n    }}\n\n"
        )
    }

    /// `reset` for a stateful plugin: jumps the effect's gain ramp to
    /// its target. Audio-thread code, so it only writes existing fields.
    /// Empty (the trait default) for the other kinds and for pure.
    #[must_use]
    pub fn reset_method(self, statefulness: Statefulness) -> &'static str {
        match (self, statefulness) {
            (Self::Effect, Statefulness::Stateful) => {
                "    fn reset(processor: &mut Self::Processor, shared: &Self::Shared) {\n        \
                 processor.gain.reset(&shared.gain, processor.sample_rate);\n    \
                 }\n\n"
            }
            _ => "",
        }
    }

    /// `moose::plugin!` invocation. Same shape across kinds; bus
    /// layouts come from `Plugin::bus_layouts()` (see
    /// [`Self::bus_layouts_method`]).
    #[must_use]
    pub fn plugin_macro(self, struct_name: &str) -> String {
        let _ = self;
        format!(
            "moose::plugin! {{\n    \
             plugin: {struct_name},\n    \
             params: {struct_name}Params,\n\
             }}"
        )
    }
}

// ---------------------------------------------------------------------------
// Per-kind text fragments
// ---------------------------------------------------------------------------

const DEFAULT_PARAMS_STRUCT: &str = r#"#[derive(Params)]
pub struct {struct_name}Params {
    #[param(
        name = "Gain",
        range = "linear(-60, 6)",
        unit = "dB",
        smooth = "exp(5)"
    )]
    pub gain: FloatParam,
}"#;

const MIDI_PARAMS_STRUCT: &str = r#"#[derive(Params)]
pub struct {struct_name}Params {
    #[param(name = "Semitones", range = "discrete(-12, 12)")]
    pub semitones: IntParam,
}"#;

const PURE_EFFECT_PROCESS_BODY: &str = r"    fn process(
        {processor_arg},
        params: &Self::Shared,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        // A pure plugin has no state to keep a ramp in, so the gain
        // steps at block edges. Scaffold with `--stateful` to smooth it.
        let gain = db_to_linear(params.gain.value());
        for i in 0..buffer.num_samples() {
            for ch in 0..buffer.channels() {
                let (inp, out) = buffer.io(ch);
                out[i] = inp[i] * gain;
            }
        }
        ProcessStatus::Normal
    }";

const STATEFUL_EFFECT_PROCESS_BODY: &str = r"    fn process(
        {processor_arg},
        params: &Self::Shared,
        buffer: &mut AudioBuffer,
        _events: &EventList,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        for i in 0..buffer.num_samples() {
            let gain = db_to_linear(processor.gain.next(&params.gain));
            for ch in 0..buffer.channels() {
                let (inp, out) = buffer.io(ch);
                out[i] = inp[i] * gain;
            }
        }
        ProcessStatus::Normal
    }";

const INSTRUMENT_PROCESS_BODY: &str = r"    fn process(
        {processor_arg},
        _params: &Self::Shared,
        buffer: &mut AudioBuffer,
        events: &EventList,
        _context: &mut ProcessContext,
    ) -> ProcessStatus {
        // Trigger / release your voices here. Note events arrive at
        // sample-accurate offsets via `event.frame_offset`; in-block
        // dispatch is up to you.
        for event in events.iter() {
            match &event.body {
                EventBody::NoteOn { note, velocity, .. } => {
                    let _ = (note, velocity);
                }
                EventBody::NoteOff { note, .. } => {
                    let _ = note;
                }
                _ => {}
            }
        }

        // Render your voices into the output channels here. The
        // scaffold ships silence so a fresh `cargo moose run` is
        // immediately audible (and visibly silent) for sanity-checking.
        for ch in 0..buffer.num_output_channels() {
            for i in 0..buffer.num_samples() {
                buffer.output(ch)[i] = 0.0;
            }
        }
        ProcessStatus::Normal
    }";

const MIDI_PROCESS_BODY: &str = r"    fn process(
        {processor_arg},
        params: &Self::Shared,
        buffer: &mut AudioBuffer,
        events: &EventList,
        context: &mut ProcessContext,
    ) -> ProcessStatus {
        let semitones = params.semitones.value_i32();
        // Clamped to the MIDI note domain, so the narrowing cast is
        // lossless.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let shift = |note: u8| (i32::from(note) + semitones).clamp(0, 127) as u8;
        for event in events.iter() {
            match &event.body {
                EventBody::NoteOn {
                    group,
                    channel,
                    note,
                    velocity,
                } => {
                    context.output_events.push(Event::new(
                        event.sample_offset,
                        EventBody::NoteOn {
                            group: *group,
                            channel: *channel,
                            note: shift(*note),
                            velocity: *velocity,
                        },
                    ));
                }
                EventBody::NoteOff {
                    group,
                    channel,
                    note,
                    velocity,
                } => {
                    context.output_events.push(Event::new(
                        event.sample_offset,
                        EventBody::NoteOff {
                            group: *group,
                            channel: *channel,
                            note: shift(*note),
                            velocity: *velocity,
                        },
                    ));
                }
                _ => {}
            }
        }
        // Pass any audio through untouched so hosts that route audio
        // through a note effect (and validators checking output buffers)
        // never observe unwritten samples.
        for ch in 0..buffer.channels() {
            let (inp, out) = buffer.io(ch);
            out.copy_from_slice(inp);
        }
        for ch in buffer.channels()..buffer.num_output_channels() {
            buffer.output(ch).fill(0.0);
        }
        ProcessStatus::Normal
    }";
