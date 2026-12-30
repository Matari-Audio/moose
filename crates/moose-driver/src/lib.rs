//! Headless driver for moose plugins.
//!
//! Instantiate a plugin, feed it scripted audio + events for a fixed
//! duration, capture the output. Used by:
//!
//! - **Tests** via [`moose-test`](../moose_test) - adds assertion
//!   helpers on top of the captured [`DriverResult`].
//! - **The standalone host's offline-render path** -
//!   `cargo moose run --no-playback` parses CLI flags into an
//!   [`InputSource::Buffer`] + [`Script`], runs [`PluginDriver`],
//!   writes the captured audio out as WAV.
//! - **Plugin authors writing custom `main.rs` bins** - batch CI
//!   renders, demo audio generation, preset rendering pipelines.
//!
//! No cpal, no midir, no live-audio plumbing. The driver does:
//!
//! 1. `P::create()` → `init()` → `reset()` → param `set_sample_rate`
//!    + `snap_smoothers`.
//! 2. Restore the `state_file` envelope via `state::restore_plugin`.
//! 3. Run the `setup` closure (`&mut Plugin`).
//! 4. Loop blocks: pull script events into the block window, run
//!    `plugin.process(...)`, append the output.
//! 5. Capture meters / output events / per-block snapshots
//!    according to [`CaptureSpec`].
//!
//! See [`PluginDriver`] for the builder surface.
//!
//! ```ignore
//! use std::time::Duration;
//! use moose_driver::{InputSource, PluginDriver};
//!
//! let result = PluginDriver::<MyPlugin>::new()
//!     .sample_rate(48_000.0)
//!     .duration(Duration::from_secs(2))
//!     .input(InputSource::Constant(0.5))
//!     .set_param(MyParamId::Gain, 0.7)
//!     .script(|s| {
//!         s.note_on(60, 0.8);
//!         s.wait_ms(500);
//!         s.note_off(60);
//!     })
//!     .run();
//! ```

use std::path::PathBuf;
use std::time::Duration;

use moose_core::buffer::RawBufferScratch;
use moose_core::bus::BusLayout;
use moose_core::bus_routing::{BusActivation, BusRouting, bus_layouts_fit_routing};
#[cfg(feature = "wav")]
use moose_core::cast::sample_rate_u32;
use moose_core::cast::{len_u32, sample_count_usize};
use moose_core::chunked_process::{ChunkedProcess, process_chunked_with_bus_routing_and_catalog};
use moose_core::config::{AudioConfig, ProcessMode};
use moose_core::events::{
    EVENT_LIST_PREALLOC, Event, EventBody, EventList, OutputEventStatus, TransportInfo,
    TransportValidity, finish_output_delivery,
};
use moose_core::export::PluginExport;
use moose_core::plugin::PluginRuntime;
use moose_core::state::restore_plugin;
use moose_core::ump::{decode_ump_channel_voice_2, encode_ump_channel_voice_2};
use moose_params::{ParamCatalog, Params};

fn driver_output_body_valid(body: &EventBody, list: &EventList, params: &ParamCatalog) -> bool {
    match *body {
        EventBody::NoteOn {
            group,
            channel,
            note,
            velocity,
        }
        | EventBody::NoteOff {
            group,
            channel,
            note,
            velocity,
        } => group < 16 && channel < 16 && note < 128 && velocity < 128,
        EventBody::Aftertouch {
            group,
            channel,
            note,
            pressure,
        } => group < 16 && channel < 16 && note < 128 && pressure < 128,
        EventBody::ControlChange {
            group,
            channel,
            cc,
            value,
        } => group < 16 && channel < 16 && cc < 128 && value < 128,
        EventBody::ChannelPressure {
            group,
            channel,
            pressure,
        } => group < 16 && channel < 16 && pressure < 128,
        EventBody::PitchBend {
            group,
            channel,
            value,
        } => group < 16 && channel < 16 && value < 16_384,
        EventBody::ProgramChange {
            group,
            channel,
            program,
        } => group < 16 && channel < 16 && program < 128,
        EventBody::ParamChange { id, value } | EventBody::ParamMod { id, value, .. } => {
            value.is_finite() && params.by_id(id).is_some()
        }
        EventBody::Transport(transport) => {
            transport.tempo.is_finite()
                && transport.position_seconds.is_finite()
                && transport.position_beats.is_finite()
                && transport.bar_start_beats.is_finite()
                && transport.loop_start_beats.is_finite()
                && transport.loop_end_beats.is_finite()
        }
        EventBody::SysEx { .. } => list
            .sysex_bytes_checked(body)
            .is_some_and(|bytes| bytes.iter().all(|byte| byte & 0x80 == 0)),
        _ => encode_ump_channel_voice_2(body)
            .is_some_and(|words| decode_ump_channel_voice_2(words).as_ref() == Some(body)),
    }
}

fn preflight_driver_output(
    events: &EventList,
    params: &ParamCatalog,
    midi_output_ports: u8,
    num_frames: u32,
) -> OutputEventStatus {
    if events.exact_len() != 0 {
        return OutputEventStatus::Unsupported;
    }
    for event in events.iter() {
        let needs_midi_port = !matches!(
            event.body,
            EventBody::ParamChange { .. } | EventBody::ParamMod { .. } | EventBody::Transport(_)
        );
        if event.sample_offset >= num_frames
            || (needs_midi_port && event.port >= midi_output_ports)
            || !driver_output_body_valid(&event.body, events, params)
        {
            return OutputEventStatus::Invalid;
        }
    }
    OutputEventStatus::Success
}

/// Sidechain (non-main) input width for the declared layout whose main
/// input width equals `main_channels`. Reading this from the layout the
/// resolved main width actually belongs to - rather than always layout 0 -
/// keeps `num_in = main + sidechain` a shape the plugin declared: a
/// multi-layout plugin driven at a non-default main width would otherwise
/// pair that width with layout 0's sidechain, an undeclared configuration.
/// Returns 0 when no declared layout has that main width (drive at an
/// arbitrary width and there is no sidechain to borrow).
fn default_sidechain_channels(layouts: &[BusLayout], main_channels: usize) -> usize {
    layouts
        .iter()
        .find(|l| {
            l.inputs.first().map_or(0, |b| {
                if b.enabled {
                    b.channels.channel_count() as usize
                } else {
                    0
                }
            }) == main_channels
        })
        .map_or(0, |l| {
            l.inputs
                .iter()
                .skip(1)
                .filter(|bus| bus.enabled)
                .map(|b| b.channels.channel_count() as usize)
                .sum()
        })
}

// ---------------------------------------------------------------------------
// InputSource
// ---------------------------------------------------------------------------

/// What audio gets fed into the plugin's input bus each block.
///
/// `Silence` is the default. Effects with smoothers / lookahead /
/// modulators usually want one of the non-silent variants to reach
/// steady state during the run.
#[derive(Default)]
pub enum InputSource {
    /// Zero on every channel for the whole run.
    #[default]
    Silence,
    /// Constant DC: every sample is `value` on every channel.
    Constant(f32),
    /// Channel-major buffer (`bufs[ch][frame]`). Length must be
    /// `>= total_frames`; shorter buffers panic at run-time. The
    /// channel count must match the target bus width - the driver's
    /// `channels` for `input`, the sidechain width for `sidechain`.
    Buffer(Vec<Vec<f32>>),
    /// `(frame_idx, sample_rate) -> sample`. Same value goes into
    /// every channel. Useful for sweeps / noise / generators.
    Generator(Box<dyn FnMut(usize, f64) -> f32>),
}

// ---------------------------------------------------------------------------
// TransportSpec
// ---------------------------------------------------------------------------

/// Transport state visible to the plugin's `ProcessContext`.
#[derive(Clone)]
pub struct TransportSpec {
    pub bpm: f64,
    pub playing: bool,
    pub position_beats: f64,
    pub time_signature: (u8, u8),
}

impl Default for TransportSpec {
    fn default() -> Self {
        Self {
            bpm: 120.0,
            playing: false,
            position_beats: 0.0,
            time_signature: (4, 4),
        }
    }
}

// ---------------------------------------------------------------------------
// MeterCapture / CaptureSpec
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
pub enum MeterCapture {
    None,
    /// One snapshot at end-of-run.
    #[default]
    Final,
    /// One snapshot per process block (post-process).
    PerBlock,
}

#[derive(Clone, Copy)]
pub struct CaptureSpec {
    /// Capture the rendered audio. Default true - turning it off
    /// means `DriverResult::output` is empty (use case: a meter-only
    /// run that doesn't care about audio).
    pub audio: bool,
    pub meters: MeterCapture,
    /// Capture events the plugin emits via `ProcessContext::output_events`.
    pub output_events: bool,
    /// Capture each block's `(param_id, plain_value)` map. Off by
    /// default; tests that need it opt in.
    pub block_snapshots: bool,
}

impl Default for CaptureSpec {
    /// Audio + final meters captured; output events + block snapshots
    /// off. Anything else is rarely the right starting point for a
    /// driver test.
    fn default() -> Self {
        Self {
            audio: true,
            meters: MeterCapture::Final,
            output_events: false,
            block_snapshots: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Script
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum ScriptEvent {
    Body(EventBody),
    ParamNormalized(u32, f64),
    SysEx(Vec<u8>),
}

/// Sample-accurate sequence of events fed to the plugin during a
/// run. Cursor advances via `wait_ms` / `wait_samples`; events
/// land at the current cursor position.
#[derive(Default, Clone)]
pub struct Script {
    /// `(sample_offset, event)` in insertion order; stably sorted on `run`
    /// so `SysEx` and regular events keep exact relative order at equal offsets.
    entries: Vec<(usize, ScriptEvent)>,
    cursor_samples: usize,
    sample_rate: f64,
}

impl Script {
    pub fn note_on(&mut self, note: u8, velocity: f32) {
        self.push(EventBody::NoteOn {
            group: 0,
            channel: 0,
            note,
            velocity: moose_core::midi::denorm_7bit(velocity),
        });
    }

    pub fn note_off(&mut self, note: u8) {
        self.push(EventBody::NoteOff {
            group: 0,
            channel: 0,
            note,
            velocity: 0,
        });
    }

    pub fn cc(&mut self, cc: u8, value: f32) {
        self.push(EventBody::ControlChange {
            group: 0,
            channel: 0,
            cc,
            value: moose_core::midi::denorm_7bit(value),
        });
    }

    pub fn pitch_bend(&mut self, normalized: f32) {
        self.push(EventBody::PitchBend {
            group: 0,
            channel: 0,
            value: moose_core::midi::denorm_pitch_bend(normalized),
        });
    }

    pub fn channel_pressure(&mut self, value: f32) {
        self.push(EventBody::ChannelPressure {
            group: 0,
            channel: 0,
            pressure: moose_core::midi::denorm_7bit(value),
        });
    }

    /// Queue a `SysEx` message at the current cursor. `bytes` are the
    /// inner payload, without the `0xF0` start / `0xF7` end framing -
    /// wrappers strip those at the host boundary, so plugins see the
    /// inner bytes (resolved via `EventList::sysex_bytes`).
    pub fn sysex(&mut self, bytes: &[u8]) {
        self.entries
            .push((self.cursor_samples, ScriptEvent::SysEx(bytes.to_vec())));
    }

    /// Set a parameter to a normalized `[0.0, 1.0]` value at the current
    /// cursor, denormalized via its live or declared [`moose_params::ParamRange`]
    /// into [`EventBody::ParamChange`]. Use [`Self::set_param_plain`] for plain units.
    pub fn set_param(&mut self, id: impl Into<u32>, normalized: f64) {
        self.entries.push((
            self.cursor_samples,
            ScriptEvent::ParamNormalized(id.into(), normalized),
        ));
    }

    /// Set a parameter to an explicit plain value (dB, Hz, discrete index, etc.)
    /// at the current cursor without denormalization.
    pub fn set_param_plain(&mut self, id: impl Into<u32>, plain: f64) {
        self.push(EventBody::ParamChange {
            id: id.into(),
            value: plain,
        });
    }

    /// Push an arbitrary `EventBody` at the current cursor (`ParamChange` is plain).
    pub fn raw(&mut self, body: EventBody) {
        self.push(body);
    }

    /// Advance the cursor by `ms` milliseconds at the run's sample
    /// rate. Resolves correctly only after `Script::sample_rate` is
    /// filled in by `PluginDriver::run` - call sites can rely on the
    /// driver wiring it before scanning the script.
    ///
    /// `wait_ms(0)` is *almost always* a copy-paste artifact and
    /// trips a `debug_assert` in dev builds. If you genuinely want
    /// "schedule the next event at the current cursor", that's the
    /// implicit default - drop the call. If you want a typed no-op
    /// for clarity (e.g. mirroring a user-supplied delay variable
    /// that *can* be zero), use `wait_samples(0)` which doesn't
    /// trip the assertion.
    //
    // `ms as f64` for sample-rate math; ms in script wait calls is
    // bounded by test runtime, far below 2^52.
    #[allow(clippy::cast_precision_loss)]
    pub fn wait_ms(&mut self, ms: u64) {
        debug_assert!(
            ms != 0,
            "wait_ms(0) is a no-op - drop the call, or use wait_samples(0) if you mean it"
        );
        let sr = if self.sample_rate.is_finite() && self.sample_rate > 0.0 {
            self.sample_rate
        } else {
            44_100.0
        };
        let samples_f = (sr * ms as f64) / 1000.0;
        let samples = sample_count_usize(samples_f);
        self.cursor_samples = self.cursor_samples.saturating_add(samples);
    }

    /// Advance the cursor by `n` samples.
    pub fn wait_samples(&mut self, n: usize) {
        self.cursor_samples = self.cursor_samples.saturating_add(n);
    }

    /// Remove all scheduled events and `SysEx` messages and reset the cursor to sample 0.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.cursor_samples = 0;
    }

    fn push(&mut self, body: EventBody) {
        self.entries
            .push((self.cursor_samples, ScriptEvent::Body(body)));
    }
}

// ---------------------------------------------------------------------------
// DriverResult
// ---------------------------------------------------------------------------

/// Captured audio + metadata + plugin instance from a
/// [`PluginDriver`] run.
///
/// Holds the post-run plugin instance (`plugin: P`) so post-run
/// assertions can read params or custom state directly. As a side
/// effect, `DriverResult: !Send` whenever `P: !Send` - which is
/// true for plugins built via `moose::plugin!` (the generated
/// `Plugin` alias is `unsafe impl Send` only conditionally on its
/// inner `Params` type). Test code rarely cares; document if you
/// hit it.
pub struct DriverResult<P: PluginExport> {
    /// Channel-major output: `output[ch][frame]`. Empty when
    /// `CaptureSpec::audio == false`.
    pub output: Vec<Vec<f32>>,
    pub sample_rate: f64,
    pub block_size: usize,
    pub total_frames: usize,

    /// Final-or-per-block meter readings.
    pub meters: MeterReadings,

    /// Output events emitted by the plugin. Offsets are absolute
    /// (cumulative across blocks). Empty unless
    /// `CaptureSpec::output_events`.
    pub output_events: Vec<Event>,

    /// Inner `SysEx` payloads the plugin emitted, in order, with their
    /// pool bytes resolved (the `SysEx` entries in `output_events`
    /// only carry pool indices into a list the driver doesn't retain).
    /// Empty unless `CaptureSpec::output_events`.
    pub output_sysex: Vec<Vec<u8>>,

    /// Per-block param snapshots (one Vec per block), each entry
    /// `(param_id, plain_value)`. Empty unless
    /// `CaptureSpec::block_snapshots`.
    pub block_snapshots: Vec<Vec<(u32, f64)>>,

    /// Post-run plugin instance. Read params or custom state from
    /// here when writing assertions over the final state.
    pub plugin: P,
}

#[derive(Default)]
pub enum MeterReadings {
    #[default]
    None,
    Final(Vec<(u32, f32)>),
    PerBlock(Vec<Vec<(u32, f32)>>),
}

#[cfg(feature = "wav")]
impl<P: PluginExport> DriverResult<P> {
    /// Write the captured audio as a 32-bit float WAV. Available
    /// when the `wav` feature is enabled. Convenience shim around
    /// `hound`; if you need a different sample format, drive `hound`
    /// yourself off `result.output` / `result.sample_rate`.
    ///
    /// # Errors
    ///
    /// Returns `InvalidData` if no audio was captured (the driver
    /// was run with `CaptureSpec::audio == false`), or any I/O /
    /// encoder error from `hound` while creating / writing the file.
    pub fn write_wav(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        if self.output.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "no audio captured (CaptureSpec::audio was false)",
            ));
        }
        let channels = u16::try_from(self.output.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "WAV output channel count {} exceeds u16::MAX",
                    self.output.len()
                ),
            )
        })?;
        if !self.sample_rate.is_finite()
            || self.sample_rate <= 0.0
            || self.sample_rate.round() > f64::from(u32::MAX)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid WAV sample rate: {}", self.sample_rate),
            ));
        }
        for (idx, ch) in self.output.iter().enumerate() {
            if ch.len() < self.total_frames {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "output channel {idx} length {} is shorter than total_frames {}",
                        ch.len(),
                        self.total_frames
                    ),
                ));
            }
        }
        let spec = hound::WavSpec {
            channels,
            sample_rate: sample_rate_u32(self.sample_rate),
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut wav = hound::WavWriter::create(path, spec).map_err(io_err)?;
        for frame in 0..self.total_frames {
            for ch in &self.output {
                wav.write_sample(ch[frame]).map_err(io_err)?;
            }
        }
        wav.finalize().map_err(io_err)?;
        Ok(())
    }
}

#[cfg(feature = "wav")]
fn io_err(e: hound::Error) -> std::io::Error {
    std::io::Error::other(e)
}

// ---------------------------------------------------------------------------
// PluginDriver builder
// ---------------------------------------------------------------------------

type SetupFn<P> = Box<dyn FnOnce(&mut P, &SetupContext)>;

/// Context passed to the [`PluginDriver::setup`] closure. Carries the
/// driver state that's been *resolved* by the time setup runs - in
/// particular the auto-detected channel count, which would otherwise
/// be invisible to the closure (the user's `&mut P` doesn't know).
///
/// Test code that needs to size scratch buffers, validate bus layouts,
/// or branch on stereo-vs-mono before the first process block reads
/// these fields directly:
///
/// ```ignore
/// PluginDriver::<MyPlugin>::new()
///     .setup(|plugin, ctx| {
///         assert_eq!(ctx.channels, 2, "stereo run expected");
///         plugin.state_ref_mut().scratch = vec![0.0; ctx.block_size * ctx.channels];
///     })
///     .run();
/// ```
#[derive(Clone, Copy, Debug)]
pub struct SetupContext {
    /// Channels per audio bus that the driver will run with. Either
    /// the value passed to [`PluginDriver::channels`] or the
    /// auto-resolved default from `P::bus_layouts()[0]`.
    pub channels: usize,
    /// Sample rate the upcoming process loop will use.
    pub sample_rate: f64,
    /// Block size the upcoming process loop will use.
    pub block_size: usize,
}

enum StateSource {
    Blob(Vec<u8>),
    File(PathBuf),
}

#[derive(Clone, Copy)]
enum ParamOverride {
    Normalized(u32, f64),
    Plain(u32, f64),
}

pub struct PluginDriver<P: PluginExport> {
    sample_rate: f64,
    channels: Option<usize>,
    block_size: usize,
    duration: Duration,
    /// Processing mode passed to `reset` and every block's
    /// `ProcessContext`. Defaults to realtime; the offline renderer sets
    /// [`ProcessMode::Offline`] so a plugin under test exercises its
    /// offline branch.
    process_mode: ProcessMode,

    transport: TransportSpec,
    input: InputSource,
    /// Audio for the sidechain (non-main) input bus. Independent of
    /// `input`. Ignored for plugins that declare no sidechain bus.
    sidechain: InputSource,
    /// Sidechain bus width override. Auto-detected from the plugin's
    /// first bus layout when `None`.
    sidechain_channels: Option<usize>,
    script: Script,

    /// Pending state source. Either an in-memory blob (set directly by
    /// callers that already have the bytes) or a path to read at
    /// `run()` time. Reading is deferred so a builder that's
    /// constructed but never `.run()`-ed doesn't touch the disk, and
    /// I/O errors surface alongside the rest of the run rather than
    /// inside an unrelated builder method.
    state_source: Option<StateSource>,
    /// Manifest dir for `state_file` path resolution. Set by callers
    /// that pass a relative path; absolute paths bypass.
    manifest_dir: PathBuf,
    /// `.set_param` / `.set_param_plain` shortcuts - applied in
    /// declaration order after state load, before the `setup` closure.
    param_overrides: Vec<ParamOverride>,
    /// `&mut P` closure run after state load + param overrides.
    setup: Option<SetupFn<P>>,

    capture: CaptureSpec,
}

impl<P: PluginExport> Default for PluginDriver<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: PluginExport> PluginDriver<P> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sample_rate: 44_100.0,
            channels: None,
            block_size: 512,
            duration: Duration::from_secs(1),
            process_mode: ProcessMode::Realtime,
            transport: TransportSpec::default(),
            input: InputSource::Silence,
            sidechain: InputSource::Silence,
            sidechain_channels: None,
            script: Script::default(),
            state_source: None,
            manifest_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            param_overrides: Vec::new(),
            setup: None,
            capture: CaptureSpec::default(),
        }
    }

    #[must_use]
    pub fn sample_rate(mut self, sr: f64) -> Self {
        self.sample_rate = sr;
        self
    }
    #[must_use]
    pub fn channels(mut self, n: usize) -> Self {
        self.channels = Some(n);
        self
    }
    #[must_use]
    pub fn block_size(mut self, n: usize) -> Self {
        self.block_size = n;
        self
    }
    #[must_use]
    pub fn duration(mut self, d: Duration) -> Self {
        self.duration = d;
        self
    }
    /// Set the processing mode (defaults to [`ProcessMode::Realtime`]).
    /// The offline renderer passes [`ProcessMode::Offline`] so a plugin
    /// exercises its offline branch and tests can assert the output
    /// differs from a realtime run.
    #[must_use]
    pub fn process_mode(mut self, mode: ProcessMode) -> Self {
        self.process_mode = mode;
        self
    }

    #[must_use]
    pub fn transport(mut self, t: TransportSpec) -> Self {
        self.transport = t;
        self
    }
    #[must_use]
    pub fn bpm(mut self, bpm: f64) -> Self {
        self.transport.bpm = bpm;
        self
    }
    #[must_use]
    pub fn playing(mut self, playing: bool) -> Self {
        self.transport.playing = playing;
        self
    }

    #[must_use]
    pub fn input(mut self, source: InputSource) -> Self {
        self.input = source;
        self
    }

    /// Audio fed into the plugin's sidechain input bus (plugins that
    /// declare one). Independent of [`input`](Self::input): the main
    /// bus and the sidechain run separate sources, so a test can drive
    /// one while the other stays silent. Ignored - with a warning - for
    /// plugins with no sidechain bus. Defaults to silence.
    #[must_use]
    pub fn sidechain(mut self, source: InputSource) -> Self {
        self.sidechain = source;
        self
    }

    /// Override the sidechain bus width. Auto-detected from the sum of
    /// the plugin's non-main input buses (first bus layout) when unset.
    #[must_use]
    pub fn sidechain_channels(mut self, n: usize) -> Self {
        self.sidechain_channels = Some(n);
        self
    }

    /// Build a script via a closure. Each `set_param` / `note_on`
    /// / etc. lands at the cursor's current sample offset; `wait_ms`
    /// advances the cursor.
    //
    // `usize as f64` for the sample-offset rescale. Test runs hold
    // counts well below 2^52.
    #[allow(clippy::cast_precision_loss)]
    #[must_use]
    pub fn script(mut self, f: impl FnOnce(&mut Script)) -> Self {
        // If a previous `.script` call already populated events at a
        // different SR (because `.sample_rate(...)` was called in
        // between two `.script` calls), rescale both the cursor and
        // the existing event offsets to the current SR before
        // appending. The previous shape just overwrote
        // `script.sample_rate` and treated the pre-existing offsets
        // as the new SR's, silently shifting "100 ms at 44.1 kHz"
        // (4410 samples) to "91.875 ms at 48 kHz" once the new SR
        // was painted onto the stale cursor.
        //
        // The single-`.script` case (the common one) is handled by
        // the run-time rescale at `run()` - both safety nets are
        // needed so any builder ordering produces correct offsets.
        let old_sr = self.script.sample_rate;
        let new_sr = self.sample_rate;
        if old_sr.is_finite()
            && old_sr > 0.0
            && new_sr.is_finite()
            && new_sr > 0.0
            && (old_sr - new_sr).abs() > f64::EPSILON
        {
            let scale = new_sr / old_sr;
            self.script.cursor_samples =
                sample_count_usize(((self.script.cursor_samples as f64) * scale).round());
            for (off, _) in &mut self.script.entries {
                *off = sample_count_usize(((*off as f64) * scale).round());
            }
        }
        self.script.sample_rate = new_sr;
        f(&mut self.script);
        self
    }

    /// Discard any previously scheduled script events and reset the script cursor.
    ///
    /// Useful when reusing a shared configuration closure for a zero-frame setup or
    /// state-snapshot run where scripted mid-render events are not meant to execute.
    #[must_use]
    pub fn clear_script(mut self) -> Self {
        self.script.clear();
        self
    }

    /// Set a parameter to a normalized `[0, 1]` value before the run starts.
    /// Composes in declaration order with [`Self::set_param_plain`] before
    /// `snap_smoothers()` and `.setup(...)`.
    #[must_use]
    pub fn set_param(mut self, id: impl Into<u32>, normalized: f64) -> Self {
        self.param_overrides
            .push(ParamOverride::Normalized(id.into(), normalized));
        self
    }

    /// Set a parameter to an explicit plain value before the run starts.
    #[must_use]
    pub fn set_param_plain(mut self, id: impl Into<u32>, plain: f64) -> Self {
        self.param_overrides
            .push(ParamOverride::Plain(id.into(), plain));
        self
    }

    /// Anchor for `state_file` relative paths. Defaults to the
    /// process CWD; callers from `moose-test` override it with the
    /// test crate's `CARGO_MANIFEST_DIR` via the `screenshot!`-style
    /// macro pattern (see `moose-test`'s wrapping macro).
    #[must_use]
    pub fn manifest_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.manifest_dir = dir.into();
        self
    }

    /// Mutate the plugin between init/reset+state-load and the
    /// first process block. Use when the test needs more than
    /// param tweaks - load arbitrary fields, drive a warmup
    /// `process()` call to populate meters / lookahead, etc.
    ///
    /// Composes with `state_file` (state loads first) and
    /// `set_param` (shortcuts apply first); the closure runs last.
    ///
    /// The closure receives a [`SetupContext`] with the resolved
    /// channel count, sample rate, and block size - exactly what the
    /// upcoming process loop will use. Channel resolution happens
    /// before setup runs, so a closure that allocates per-channel
    /// scratch can size correctly without re-querying `P::bus_layouts`.
    #[must_use]
    pub fn setup<F: FnOnce(&mut P, &SetupContext) + 'static>(mut self, f: F) -> Self {
        self.setup = Some(Box::new(f));
        self
    }

    /// Restore an in-memory `.pluginstate` envelope via
    /// `state::restore_plugin` at the same lifecycle point as
    /// [`Self::state_file`] (after init/reset, before `set_param`
    /// shortcuts and `setup`). Use when the test already has the
    /// bytes in hand and doesn't want a temp file round-trip.
    #[must_use]
    pub fn state_blob(mut self, bytes: Vec<u8>) -> Self {
        self.state_source = Some(StateSource::Blob(bytes));
        self
    }

    /// Read a `.pluginstate` file (the standalone host's `Cmd+S`
    /// save format) and restore it via `state::restore_plugin`
    /// after init/reset and before any `set_param` overrides /
    /// `setup` closure. Path is resolved relative to
    /// `manifest_dir`, or used as-is if absolute.
    ///
    /// I/O is deferred to `.run()`. The builder records the path; a
    /// missing or unreadable file panics at run time with the resolved
    /// path in the message, alongside other run-time failures, rather
    /// than from inside this method.
    #[must_use]
    pub fn state_file(mut self, path: impl Into<PathBuf>) -> Self {
        let raw = path.into();
        let resolved = if raw.is_absolute() {
            raw
        } else {
            self.manifest_dir.join(&raw)
        };
        self.state_source = Some(StateSource::File(resolved));
        self
    }

    #[must_use]
    pub fn capture_audio(mut self, on: bool) -> Self {
        self.capture.audio = on;
        self
    }
    #[must_use]
    pub fn capture_meters(mut self, m: MeterCapture) -> Self {
        self.capture.meters = m;
        self
    }
    #[must_use]
    pub fn capture_output_events(mut self, on: bool) -> Self {
        self.capture.output_events = on;
        self
    }
    #[must_use]
    pub fn capture_block_snapshots(mut self, on: bool) -> Self {
        self.capture.block_snapshots = on;
        self
    }

    /// Drive the plugin and return the captured result.
    ///
    /// # Panics
    ///
    /// Panics if a `state_file(...)` path cannot be read, if restoring a
    /// `state_file(...)` / `state_blob(...)` envelope fails, or if preparation
    /// geometry is invalid or refused. Plugin `init` / `reset` / `process` /
    /// `restore_values` panics propagate unchanged so the underlying failure
    /// surfaces with its original stack rather than being wrapped.
    //
    #[must_use]
    pub fn run(self) -> DriverResult<P> {
        let Ok(result) = self.run_with_setup(|_| Ok::<(), std::convert::Infallible>(()));
        result
    }

    /// Run a fallible last setup step after builder setup, before rendering.
    /// The closure may borrow caller data. On failure no audio is processed.
    ///
    /// # Errors
    /// Returns the setup error unchanged.
    ///
    /// # Panics
    /// Same preparation and plugin panics as [`Self::run`].
    // The driver loop widens `usize`-counted sample offsets and
    // `i64` transport positions to `f64`. Driver test runs are
    // bounded well below 2^52 frames.
    //
    // Sequential block-driving pipeline: setup → per-block loop →
    // result assembly. Extracting `prepare_script_events` and
    // `fill_input_block` already split out the largest reusable seams;
    // further extraction would force a 20+ field context struct that
    // hides exactly the linear control flow that makes this readable.
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    pub fn run_with_setup<E>(
        mut self,
        setup: impl FnOnce(&mut P) -> Result<(), E>,
    ) -> Result<DriverResult<P>, E> {
        // Build + activate.
        let mut plugin = P::create();
        plugin.init();
        let preparation = moose_core::plugin::PreparationConfig::new(
            AudioConfig::new(self.sample_rate, self.block_size)
                .with_process_mode(self.process_mode),
            moose_core::plugin::PreparationFrameBound::ExplicitDriver,
        );
        // Validate preparation geometry up front so `block_size == 0` or a
        // non-finite/`<= 0` sample rate cannot infinite-loop the render loop
        // or produce NaN transport timestamps even if a custom
        // `PluginRuntime::prepare` implementation skips `config.validate()`.
        if let Err(error) = preparation.validate() {
            panic!("driver invalid preparation geometry: {error:?}");
        }
        // Driver::run is an assertion-style harness (its IO/state/render errors
        // already fail the run). Refusal happens before the first process and
        // cannot become a successful all-silent DriverResult.
        if let Err(error) = plugin.prepare(&preparation) {
            panic!("driver plugin preparation refused: {error:?}");
        }

        // 1. State load (if any). Reads from disk here rather than at
        // builder time, so the I/O failure (if any) surfaces as a
        // run-time panic at the same lifecycle stage as smoother /
        // process panics.
        let state_bytes =
            match self.state_source.take() {
                Some(StateSource::Blob(b)) => Some(b),
                Some(StateSource::File(path)) => Some(std::fs::read(&path).unwrap_or_else(|e| {
                    panic!("state_file: failed to read {}: {e}", path.display())
                })),
                None => None,
            };
        // `state_bytes` is a full `.pluginstate` envelope, not the bare
        // `save_state` extra blob. Restore through the envelope so
        // params + persist land; handing the raw bytes to `load_state`
        // would render defaults and reject the envelope as malformed.
        if let Some(bytes) = state_bytes.as_deref()
            && let Err(e) = restore_plugin(&mut plugin, bytes)
        {
            panic!("moose-driver: state restore failed: {e}");
        }

        // 2. Param overrides (`.set_param` / `.set_param_plain`).
        for &ov in &self.param_overrides {
            match ov {
                ParamOverride::Normalized(id, v) => plugin.params().set_normalized(id, v),
                ParamOverride::Plain(id, v) => plugin.params().set_plain(id, v),
            }
        }
        plugin.params().snap_smoothers();

        // Resolve channel count *before* the setup closure runs so the
        // closure's `SetupContext` can expose it. The previous order
        // (setup first, channels after) meant a setup closure that
        // wanted to size scratch buffers had to re-query `P::bus_layouts`
        // by hand, which silently disagreed with the driver's auto-pick
        // when callers later passed `.channels(...)`.
        let channels = self.channels.unwrap_or_else(|| {
            // `.first()`, not `[0]`: a plugin that declares no bus layout
            // must not panic the driver. Fall back to stereo, same as a
            // layout with no output channels.
            let outs = P::bus_layouts()
                .first()
                .map_or(0, |l| l.total_output_channels() as usize);
            if outs > 0 { outs } else { 2 }
        });
        assert!(
            bus_layouts_fit_routing(&P::bus_layouts()),
            "moose-driver: plugin bus topology exceeds BusRouting's limit of 32 buses per \
             direction and 65,535 channels per bus"
        );

        // 3. Setup closure (most general). Receives the resolved
        // `SetupContext` so it can size per-channel state, branch on
        // mono/stereo, etc.
        if let Some(f) = self.setup.take() {
            let ctx = SetupContext {
                channels,
                sample_rate: self.sample_rate,
                block_size: self.block_size,
            };
            f(&mut plugin, &ctx);
        }
        setup(&mut plugin)?;

        // Audio routing follows the declared main bus, not the product category.
        let is_effect = P::bus_layouts().iter().any(|layout| {
            layout
                .inputs
                .first()
                .is_some_and(|bus| bus.enabled && bus.channels.channel_count() > 0)
        });
        let total_frames = sample_count_usize(self.duration.as_secs_f64() * self.sample_rate);

        // Sidechain (non-main) input width. Every enabled sidechain bus is
        // present at its declared width - silent when nothing drives it;
        // disabled declarations stay out of the flattened audio buffer.
        // `channels` is the main-bus width; `num_in` = main + sidechain. The default
        // is read from the layout whose main width matches `channels`, not
        // always layout 0, so a plugin driven at a non-default width
        // (`.channels(...)`) doesn't combine a main width and a sidechain
        // width from two different layouts into an undeclared shape.
        let sidechain_channels = if is_effect {
            self.sidechain_channels
                .unwrap_or_else(|| default_sidechain_channels(&P::bus_layouts(), channels))
        } else {
            0
        };
        let num_in = channels + sidechain_channels;
        let mut bus_routing = BusRouting::new();
        if let Some(layout) = P::bus_layouts().into_iter().find(|layout| {
            layout.inputs.first().map_or(!is_effect, |bus| {
                let main_in = if bus.enabled {
                    bus.channels.channel_count() as usize
                } else {
                    0
                };
                if is_effect {
                    main_in == channels
                } else {
                    main_in == 0
                }
            })
        }) {
            let declared_inputs = layout
                .inputs
                .iter()
                .filter(|bus| bus.enabled)
                .map(|bus| bus.channels.channel_count() as usize)
                .sum::<usize>();
            let declared_outputs = layout
                .outputs
                .iter()
                .filter(|bus| bus.enabled)
                .map(|bus| bus.channels.channel_count() as usize)
                .sum::<usize>();
            if declared_inputs == num_in {
                for bus in layout.inputs {
                    assert!(bus_routing.push_input(
                        if bus.enabled {
                            bus.channels.channel_count()
                        } else {
                            0
                        },
                        if bus.enabled {
                            BusActivation::Active
                        } else {
                            BusActivation::Inactive
                        },
                    ));
                }
            }
            if declared_outputs == channels {
                for bus in layout.outputs {
                    assert!(bus_routing.push_output(
                        if bus.enabled {
                            bus.channels.channel_count()
                        } else {
                            0
                        },
                        if bus.enabled {
                            BusActivation::Active
                        } else {
                            BusActivation::Inactive
                        },
                    ));
                }
            }
        }
        if sidechain_channels == 0 && !matches!(self.sidechain, InputSource::Silence) {
            eprintln!("moose-driver: sidechain source ignored - plugin declares no sidechain bus");
        }

        // Capture buffers.
        let mut output: Vec<Vec<f32>> = if self.capture.audio {
            (0..channels)
                .map(|_| Vec::with_capacity(total_frames))
                .collect()
        } else {
            Vec::new()
        };
        let mut output_events_capture: Vec<Event> = Vec::new();
        let mut output_sysex_capture: Vec<Vec<u8>> = Vec::new();
        let mut per_block_meters: Vec<Vec<(u32, f32)>> = Vec::new();
        let mut block_snapshots: Vec<Vec<(u32, f64)>> = Vec::new();

        // Pre-resolve input source into per-block chunks. For
        // Buffer / Generator we lazy-fill per block; for Constant
        // we just produce a single fill-value to broadcast.
        let constant_value: Option<f32> = match &self.input {
            InputSource::Constant(v) => Some(*v),
            InputSource::Silence => Some(0.0),
            _ => None,
        };
        let sc_constant_value: Option<f32> = match &self.sidechain {
            InputSource::Constant(v) => Some(*v),
            InputSource::Silence => Some(0.0),
            _ => None,
        };

        let (script_entries, max_block_events, max_block_sysex_bytes) = prepare_script_events(
            &mut self.script,
            self.sample_rate,
            self.block_size,
            total_frames,
        );

        // Transport tracker.
        let mut transport_pos_beats = self.transport.position_beats;
        let beats_per_second = self.transport.bpm / 60.0;

        let meter_ids: Vec<u32> = plugin.params().meter_ids();

        // Validate `InputSource::Buffer` shape up front so a mismatched
        // channel count panics before the run starts (rather than
        // mid-loop after capture buffers have been partially built).
        if let InputSource::Buffer(bufs) = &self.input {
            assert_eq!(
                bufs.len(),
                channels,
                "InputSource::Buffer channel count {} doesn't match driver channels {channels}",
                bufs.len(),
            );
        }
        if sidechain_channels > 0
            && let InputSource::Buffer(bufs) = &self.sidechain
        {
            assert_eq!(
                bufs.len(),
                sidechain_channels,
                "sidechain InputSource::Buffer channel count {} doesn't match sidechain width {sidechain_channels}",
                bufs.len(),
            );
        }

        // Pre-allocate per-block scratch outside the loop. Reusing the
        // buffers keeps the hot loop allocation-free for `Silence` /
        // `Constant` / `Buffer` and reduces per-block work for
        // `Generator`.
        let mut out_bufs: Vec<Vec<f32>> = (0..channels)
            .map(|_| vec![0.0f32; self.block_size])
            .collect();
        let mut in_bufs: Vec<Vec<f32>> = if is_effect {
            (0..num_in).map(|_| vec![0.0f32; self.block_size]).collect()
        } else {
            Vec::new()
        };

        let mut cursor = 0usize;
        let mut script_cursor = 0usize;
        let mut event_list =
            EventList::with_capacity_and_pool(max_block_events, max_block_sysex_bytes);
        let mut output_events_block = EventList::with_capacity(EVENT_LIST_PREALLOC);
        let mut sub_event_scratch =
            EventList::with_capacity_and_pool(max_block_events, max_block_sysex_bytes);
        let param_catalog = plugin.params().param_catalog();
        let params_arc = plugin.params_arc();
        let plugin_info = P::info();
        let automation = plugin_info.automation;
        let midi_output_ports = plugin_info.midi_output_ports;

        // Routes the offline-render loop through the same
        // `RawBufferScratch::build` helper every format wrapper uses,
        // so `Plugin::Sample = f64` plugins (prelude64) get widening
        // scratch transparently. For `Sample = f32` it's still
        // zero-copy through the host f32 slices.
        let mut scratch: RawBufferScratch<<P as PluginRuntime>::Sample> =
            RawBufferScratch::default();
        scratch.ensure_capacity(in_bufs.len(), out_bufs.len(), self.block_size);
        let mut in_ptrs: Vec<*const f32> = Vec::with_capacity(in_bufs.len());
        let mut out_ptrs: Vec<*mut f32> = Vec::with_capacity(out_bufs.len());
        while cursor < total_frames {
            let block_len = self.block_size.min(total_frames - cursor);
            let block_end = cursor + block_len;

            // Resize scratch to `block_len` (cheap: identical size on
            // every iteration except the final tail block).
            for b in &mut out_bufs {
                b.clear();
                b.resize(block_len, 0.0);
            }

            // Advance the forward cursor over stably sorted entries in `[cursor, block_end)`.
            event_list.clear();
            while let Some((off, ev)) = script_entries.get(script_cursor)
                && *off < block_end
            {
                let rel = len_u32(*off - cursor);
                let res = match ev {
                    ScriptEvent::Body(body) => event_list.try_push(Event::new(rel, *body)),
                    ScriptEvent::ParamNormalized(id, normalized) => {
                        event_list.try_push(Event::new(
                            rel,
                            EventBody::ParamChange {
                                id: *id,
                                value: denormalize_script_param(
                                    params_arc.as_ref(),
                                    &param_catalog,
                                    *id,
                                    *normalized,
                                ),
                            },
                        ))
                    }
                    ScriptEvent::SysEx(bytes) => event_list.push_sysex(rel, bytes),
                };
                assert!(
                    res.is_ok(),
                    "moose-driver: pre-sized EventList overflowed: {res:?}"
                );
                script_cursor += 1;
            }

            if is_effect {
                // Main bus from `input`, sidechain bus from `sidechain` -
                // disjoint slices of the flat `in_bufs`, filled from the
                // two independent sources.
                fill_input_block(
                    &mut in_bufs[..channels],
                    &mut self.input,
                    constant_value,
                    cursor,
                    block_len,
                    self.sample_rate,
                );
                if sidechain_channels > 0 {
                    fill_input_block(
                        &mut in_bufs[channels..],
                        &mut self.sidechain,
                        sc_constant_value,
                        cursor,
                        block_len,
                        self.sample_rate,
                    );
                }
            }

            // Mirror `in_bufs` / `out_bufs` into raw pointer arrays for
            // `RawBufferScratch::build`. Cheap (a handful of pointers
            // per block) and keeps the conversion-aware path single-sourced.
            in_ptrs.clear();
            out_ptrs.clear();
            for b in &in_bufs {
                in_ptrs.push(b.as_ptr());
            }
            for b in &mut out_bufs {
                out_ptrs.push(b.as_mut_ptr());
            }
            let block_u32 = len_u32(block_len);
            let num_in_u32 = len_u32(in_ptrs.len());
            let num_out_u32 = len_u32(out_ptrs.len());
            // SAFETY: pointers borrowed from `in_bufs` / `out_bufs`
            // which outlive `audio`; each `Vec<f32>` was resized to
            // `block_len` above.
            let mut audio = unsafe {
                scratch.build(
                    in_ptrs.as_ptr(),
                    out_ptrs.as_mut_ptr(),
                    num_in_u32,
                    num_out_u32,
                    block_u32,
                    P::supports_in_place(),
                )
            };

            // Transport snapshot for this block.
            let transport_info = TransportInfo {
                playing: self.transport.playing,
                tempo: self.transport.bpm,
                time_sig_num: self.transport.time_signature.0,
                time_sig_den: self.transport.time_signature.1,
                position_seconds: cursor as f64 / self.sample_rate,
                position_beats: transport_pos_beats,
                bar_start_beats: 0.0,
                validity: TransportValidity::PLAYING_STATE
                    | TransportValidity::RECORDING_STATE
                    | TransportValidity::LOOP_ACTIVE
                    | TransportValidity::TEMPO
                    | TransportValidity::TIME_SIGNATURE
                    | TransportValidity::POSITION_SECONDS
                    | TransportValidity::BEAT_POSITION
                    | TransportValidity::BAR_START,
                ..Default::default()
            };
            output_events_block.clear();
            output_events_block.clear_overflow();

            let mut transport_snap = transport_info;
            let chunk_args = ChunkedProcess {
                events: &event_list,
                sub_event_scratch: &mut sub_event_scratch,
                transport: &mut transport_snap,
                sample_rate: self.sample_rate,
                process_mode: self.process_mode,
                output_events: &mut output_events_block,
                params_fn: None,
                meters_fn: None,
                latency_change_request: None,
                param_infos: &param_catalog,
                automation,
            };
            process_chunked_with_bus_routing_and_catalog(
                &mut plugin,
                params_arc.as_ref() as &dyn Params,
                &mut audio,
                chunk_args,
                bus_routing,
                &param_catalog,
            );
            let _ = audio;
            // Narrow rendered f64 output back into the f32 `out_bufs`
            // when the plugin's `Sample = f64`. No-op otherwise.
            // SAFETY: same pointers + counts as the `build` call above.
            unsafe {
                scratch.finish_widening(out_ptrs.as_mut_ptr(), num_out_u32, block_u32);
            }

            // Capture audio. `out_bufs` is reused across iterations,
            // so we copy out rather than consuming.
            if self.capture.audio {
                for (ch, buf) in out_bufs.iter().enumerate() {
                    output[ch].extend_from_slice(buf);
                }
            }

            // Capture output events with absolute offsets. Use
            // `saturating_add` so a long run (~24h at 48 kHz puts
            // `cursor` past `u32::MAX`) clamps the offset rather than
            // wrapping. The captured offsets are still informative
            // up to that point and clamped beyond rather than
            // silently mis-attributed to early frames.
            let host_status = if output_events_block.is_empty() {
                OutputEventStatus::Success
            } else if self.capture.output_events {
                preflight_driver_output(
                    &output_events_block,
                    &param_catalog,
                    midi_output_ports,
                    block_u32,
                )
            } else {
                OutputEventStatus::Unsupported
            };
            if host_status == OutputEventStatus::Success
                && self.capture.output_events
                && output_events_block.overflow().is_none()
            {
                let cursor_u32 = u32::try_from(cursor).unwrap_or(u32::MAX);
                for ev in output_events_block.iter() {
                    let mut e = *ev;
                    e.sample_offset = e.sample_offset.saturating_add(cursor_u32);
                    output_events_capture.push(e);
                    // Resolve SysEx payloads now, while the block's pool
                    // is still populated (the captured `Event` only
                    // carries pool indices into a list we don't keep).
                    if matches!(ev.body, EventBody::SysEx { .. })
                        && let Some(bytes) = output_events_block.sysex_bytes_checked(&ev.body)
                    {
                        output_sysex_capture.push(bytes.to_vec());
                    }
                }
            }

            finish_output_delivery(&mut output_events_block, host_status);

            // Capture per-block meters / param snapshots.
            if matches!(self.capture.meters, MeterCapture::PerBlock) {
                per_block_meters.push(
                    meter_ids
                        .iter()
                        .map(|id| (*id, plugin.get_meter(*id)))
                        .collect(),
                );
            }
            if self.capture.block_snapshots {
                block_snapshots.push(
                    param_catalog
                        .iter()
                        .enumerate()
                        .map(|(idx, pi)| {
                            (
                                pi.id,
                                plugin
                                    .params()
                                    .get_plain_by_index(idx, pi.id)
                                    .unwrap_or(0.0),
                            )
                        })
                        .collect(),
                );
            }

            // Advance transport.
            if self.transport.playing {
                let block_seconds = block_len as f64 / self.sample_rate;
                transport_pos_beats += block_seconds * beats_per_second;
            }

            cursor += block_len;
        }

        let meters = match self.capture.meters {
            MeterCapture::None => MeterReadings::None,
            MeterCapture::Final => MeterReadings::Final(
                meter_ids
                    .iter()
                    .map(|id| (*id, plugin.get_meter(*id)))
                    .collect(),
            ),
            MeterCapture::PerBlock => MeterReadings::PerBlock(per_block_meters),
        };

        Ok(DriverResult {
            output,
            sample_rate: self.sample_rate,
            block_size: self.block_size,
            total_frames,
            meters,
            output_events: output_events_capture,
            output_sysex: output_sysex_capture,
            block_snapshots,
            plugin,
        })
    }
}

fn denormalize_script_param(
    params: &dyn Params,
    catalog: &ParamCatalog,
    id: u32,
    normalized: f64,
) -> f64 {
    assert!(
        (0.0..=1.0).contains(&normalized),
        "moose-driver: Script::set_param({id}, {normalized}) expects normalized [0.0, 1.0]; \
         use set_param_plain for plain values"
    );
    let range = params
        .live_param_range(id)
        .or_else(|| catalog.by_id(id).map(|info| info.range))
        .unwrap_or_else(|| panic!("moose-driver: Script::set_param unknown parameter id {id}"));
    range.denormalize(normalized)
}

#[cfg(test)]
fn count_dropped_script_events(script: &Script, total_frames: usize) -> usize {
    script
        .entries
        .iter()
        .filter(|(off, _)| *off >= total_frames)
        .count()
}

/// Rescale offsets if sample rate changed, stably sort (preserving `SysEx`
/// interleaving), warn on events past `total_frames`, and compute single-block
/// event and `SysEx` pool capacities in one linear pass.
#[allow(clippy::cast_precision_loss)]
fn prepare_script_events(
    script: &mut Script,
    sample_rate: f64,
    block_size: usize,
    total_frames: usize,
) -> (Vec<(usize, ScriptEvent)>, usize, usize) {
    let build_sr = script.sample_rate;
    if build_sr.is_finite()
        && build_sr > 0.0
        && sample_rate.is_finite()
        && sample_rate > 0.0
        && (build_sr - sample_rate).abs() > f64::EPSILON
    {
        let scale = sample_rate / build_sr;
        for (off, _) in &mut script.entries {
            *off = sample_count_usize(((*off as f64) * scale).round());
        }
    }
    script.sample_rate = sample_rate;

    let mut entries = std::mem::take(&mut script.entries);
    if !entries.is_sorted_by_key(|(off, _)| *off) {
        entries.sort_by_key(|(off, _)| *off);
    }

    let deliverable = entries.partition_point(|(off, _)| *off < total_frames);
    let dropped = entries.len() - deliverable;
    if dropped > 0 {
        eprintln!(
            "[moose-driver] warning: {dropped} script event(s) scheduled past \
             total_frames ({total_frames}) - they will not be delivered. Check \
             `.duration(...)` vs `wait_ms`/`wait_samples` calls in your script."
        );
    }
    entries.truncate(deliverable);

    let (mut max_events, mut max_sysex) = (0usize, 0usize);
    for block in entries.chunk_by(|a, b| a.0 / block_size == b.0 / block_size) {
        max_events = max_events.max(block.len());
        let sysex_bytes = block
            .iter()
            .try_fold(0usize, |acc, (_, ev)| match ev {
                ScriptEvent::SysEx(bytes) => acc.checked_add(bytes.len()),
                _ => Some(acc),
            })
            .expect("single-block SysEx payload size exceeds addressable capacity");
        max_sysex = max_sysex.max(sysex_bytes);
    }
    assert!(
        u32::try_from(max_events).is_ok() && u32::try_from(max_sysex).is_ok(),
        "moose-driver: single-block script capacity ({max_events} events, {max_sysex} SysEx bytes) exceeds u32::MAX"
    );

    (entries, max_events, max_sysex)
}

/// Refill effect-input scratch for one block. Constant / Silence
/// collapse to a per-channel memset; Buffer slice-copies; Generator
/// computes into the first channel then broadcasts to the rest, which
/// saves `(N-1) × block_len` closure calls per block.
fn fill_input_block(
    in_bufs: &mut [Vec<f32>],
    input: &mut InputSource,
    constant_value: Option<f32>,
    cursor: usize,
    block_len: usize,
    sample_rate: f64,
) {
    for b in in_bufs.iter_mut() {
        b.resize(block_len, 0.0);
    }
    if let Some(v) = constant_value {
        for b in in_bufs {
            b.fill(v);
        }
        return;
    }
    match input {
        InputSource::Buffer(bufs) => {
            for (dst, src) in in_bufs.iter_mut().zip(bufs.iter()) {
                let start = cursor.min(src.len());
                let end = (cursor + block_len).min(src.len());
                let copied = end - start;
                dst[..copied].copy_from_slice(&src[start..end]);
                // Pad the tail past `src` with zeros if the
                // user-supplied buffer ran short.
                for s in &mut dst[copied..] {
                    *s = 0.0;
                }
            }
        }
        InputSource::Generator(g) => {
            if let Some((first, rest)) = in_bufs.split_first_mut() {
                for (i, slot) in first.iter_mut().enumerate() {
                    *slot = g(cursor + i, sample_rate);
                }
                for ch in rest {
                    ch.copy_from_slice(first);
                }
            }
        }
        // Silence / Constant always come paired with a `Some` in
        // `constant_value`, handled by the early-return above.
        InputSource::Silence | InputSource::Constant(_) => {
            for b in in_bufs {
                b.fill(0.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::default_sidechain_channels;
    use moose_core::bus::{BusLayout, ChannelConfig};

    /// A multi-layout plugin driven at a non-default main width must take
    /// its sidechain width from the layout that width belongs to, not
    /// always layout 0 - otherwise `.channels(1)` on a stereo-first plugin
    /// pairs a mono main with a stereo sidechain (an undeclared 3-in shape).
    #[test]
    fn sidechain_width_follows_the_matching_layout() {
        let layouts = [
            BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo),
            BusLayout::mono().with_sidechain_input("Sidechain", ChannelConfig::Mono),
        ];
        // Stereo main -> stereo layout's stereo sidechain.
        assert_eq!(default_sidechain_channels(&layouts, 2), 2);
        // Mono main -> mono layout's mono sidechain, not layout 0's stereo.
        assert_eq!(default_sidechain_channels(&layouts, 1), 1);
    }

    /// A width no declared layout has yields no sidechain, rather than one
    /// borrowed from an unrelated layout.
    #[test]
    fn unmatched_width_has_no_sidechain() {
        let layouts =
            [BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo)];
        assert_eq!(default_sidechain_channels(&layouts, 6), 0);
    }

    /// A plugin with no sidechain bus resolves to 0 at its declared width.
    #[test]
    fn no_sidechain_bus_is_zero() {
        let layouts = [BusLayout::stereo()];
        assert_eq!(default_sidechain_channels(&layouts, 2), 0);
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use moose_core::{
        buffer::AudioBuffer,
        meters::MeterStore,
        process::{ProcessContext, ProcessStatus},
        snapshot::SnapshotSlot,
    };
    use moose_core::{
        info::{PluginCategory, PluginInfo},
        plugin::PluginRuntime,
    };
    use std::sync::Arc;

    #[derive(moose::Params)]
    struct TestParams {
        #[param(default = false)]
        bypass: moose::params::BoolParam,
    }
    struct Probe<const KIND: u8>(Arc<TestParams>, Arc<MeterStore>, Arc<SnapshotSlot>);
    impl<const KIND: u8> PluginRuntime for Probe<KIND> {
        type Sample = f32;
        fn info() -> PluginInfo {
            PluginInfo {
                name: "routing-test",
                vendor: "routing-test",
                url: "routing-test",
                version: "routing-test",
                category: match KIND {
                    0 => PluginCategory::Effect,
                    1 => PluginCategory::Analyzer,
                    2 => PluginCategory::Tool,
                    _ => PluginCategory::Instrument,
                },
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: moose_core::info::MidiDialect::default(),
                midi_output_dialect: moose_core::info::MidiDialect::default(),
                midi_input_ports: Default::default(),
                midi_output_ports: Default::default(),
                bundle_id: "routing-test",
                vst3_id: "routing-test",
                clap_id: "routing-test",
                fourcc: *b"Test",
                au_type: *b"Test",
                au_manufacturer: *b"Test",
                vst3_subcategory: None,
                preset_user_dir: None,
                preset_extension: "routing-test",
                vst3_name: None,
                clap_name: None,
                au_name: None,
                au3_name: None,
                mute_preview_output: false,
                automation: moose_core::info::Automation::DEFAULT,
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }
        fn bus_layouts() -> Vec<BusLayout> {
            if KIND == 3 {
                vec![BusLayout::new().with_output("Out", moose_core::bus::ChannelConfig::Stereo)]
            } else {
                vec![BusLayout::stereo()]
            }
        }
        fn reset(&mut self, _: &AudioConfig) {}
        fn process(
            &mut self,
            buffer: &mut AudioBuffer,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            assert_eq!(buffer.num_input_channels(), if KIND == 3 { 0 } else { 2 });
            if KIND == 3 {
                buffer.output(0).fill(0.25);
                buffer.output(1).fill(0.25);
            } else {
                buffer.for_each_stereo_frame(|input, output| *output = *input);
            }
            ProcessStatus::Normal
        }
    }
    impl<const KIND: u8> PluginExport for Probe<KIND> {
        type Params = TestParams;
        fn create() -> Self {
            Self(
                Arc::new(TestParams::default()),
                MeterStore::new(),
                SnapshotSlot::new(),
            )
        }
        fn meter_store(&self) -> Arc<MeterStore> {
            Arc::clone(&self.1)
        }
        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            Arc::clone(&self.2)
        }
        fn params(&self) -> &TestParams {
            &self.0
        }
        fn params_arc(&self) -> Arc<TestParams> {
            Arc::clone(&self.0)
        }
    }
    fn check<const KIND: u8>() {
        let result = PluginDriver::<Probe<KIND>>::new()
            .duration(Duration::from_millis(10))
            .input(InputSource::Constant(0.5))
            .run();
        let expected: f32 = if KIND == 3 { 0.25 } else { 0.5 };
        assert_ne!(result.output[0], [] as [f32; 0]);
        assert!(
            result
                .output
                .iter()
                .flatten()
                .all(|&x| x.to_bits() == expected.to_bits())
        );
    }
    #[test]
    fn audio_inputs_follow_buses_for_effect_analyzer_tool_and_instrument() {
        check::<0>();
        check::<1>();
        check::<2>();
        check::<3>();
    }

    #[test]
    fn disabled_main_input_bus_does_not_match_nonzero_width() {
        let mut disabled_main = BusLayout::stereo()
            .with_sidechain_input("Sidechain", moose_core::bus::ChannelConfig::Stereo);
        disabled_main.inputs[0].enabled = false;
        assert_eq!(default_sidechain_channels(&[disabled_main], 2), 0);
    }

    #[test]
    fn wait_samples_saturates_instead_of_overflowing() {
        let mut script = Script::default();
        script.wait_samples(usize::MAX - 4);
        script.wait_samples(16);
        assert_eq!(script.cursor_samples, usize::MAX);
    }

    #[test]
    fn script_rescales_sysex_offsets_across_sample_rate_change() {
        // Calling `.script(...).sample_rate(48_000.0).script(...)` overwrote
        // `script.sample_rate` before `run()` while previously only rescaling
        // `script.events` and forgetting `script.sysex`.
        let driver = PluginDriver::<Probe<0>>::new()
            .sample_rate(44_100.0)
            .script(|s| {
                s.wait_ms(100);
                s.sysex(&[0x7E, 0x01]);
            })
            .sample_rate(48_000.0)
            .script(|_| {});
        assert_eq!(driver.script.entries.len(), 1);
        assert_eq!(driver.script.entries[0].0, 4800);
        assert!(matches!(
            driver.script.entries[0].1,
            ScriptEvent::SysEx(ref bytes) if bytes == &[0x7E, 0x01]
        ));
    }

    #[test]
    fn clear_script_drops_scheduled_events_while_uncleared_zero_frame_script_still_warns() {
        let uncleared = PluginDriver::<Probe<0>>::new()
            .duration(Duration::ZERO)
            .script(|s| {
                s.note_on(60, 0.8);
                s.wait_ms(10);
                s.sysex(&[0x7E, 0x01]);
            });
        assert_eq!(
            count_dropped_script_events(&uncleared.script, 0),
            2,
            "uncleared script on a 0-frame run must still report dropped events"
        );

        let cleared = uncleared.clear_script();
        assert_eq!(cleared.script.cursor_samples, 0);
        assert_eq!(
            count_dropped_script_events(&cleared.script, 0),
            0,
            "clear_script must remove all events and sysex so 0-frame setup runs emit no warning"
        );
    }

    /// Plugin whose `prepare` deliberately skips `config.validate()` so the
    /// test proves `PluginDriver::run` itself enforces preparation geometry
    /// instead of infinite-looping on `block_size == 0` or producing `NaN`
    /// transport timestamps.
    struct UncheckedPrepareProbe(Arc<TestParams>, Arc<MeterStore>, Arc<SnapshotSlot>);
    impl PluginRuntime for UncheckedPrepareProbe {
        type Sample = f32;
        fn info() -> PluginInfo {
            Probe::<0>::info()
        }
        fn bus_layouts() -> Vec<BusLayout> {
            vec![BusLayout::stereo()]
        }
        fn prepare(
            &mut self,
            _config: &moose_core::plugin::PreparationConfig,
        ) -> Result<(), moose_core::plugin::PreparationError> {
            Ok(())
        }
        fn reset(&mut self, _: &AudioConfig) {}
        fn process(
            &mut self,
            _: &mut AudioBuffer,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
    }
    impl PluginExport for UncheckedPrepareProbe {
        type Params = TestParams;
        fn create() -> Self {
            Self(
                Arc::new(TestParams::default()),
                MeterStore::new(),
                SnapshotSlot::new(),
            )
        }
        fn meter_store(&self) -> Arc<MeterStore> {
            Arc::clone(&self.1)
        }
        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            Arc::clone(&self.2)
        }
        fn params(&self) -> &TestParams {
            &self.0
        }
        fn params_arc(&self) -> Arc<TestParams> {
            Arc::clone(&self.0)
        }
    }

    #[test]
    #[should_panic(expected = "driver invalid preparation geometry")]
    fn run_rejects_zero_block_size_even_when_plugin_prepare_skips_validate() {
        let _ = PluginDriver::<UncheckedPrepareProbe>::new()
            .block_size(0)
            .duration(Duration::from_millis(10))
            .run();
    }

    #[test]
    #[should_panic(expected = "driver invalid preparation geometry")]
    fn run_rejects_nan_sample_rate_even_when_plugin_prepare_skips_validate() {
        let _ = PluginDriver::<UncheckedPrepareProbe>::new()
            .sample_rate(f64::NAN)
            .duration(Duration::from_millis(10))
            .run();
    }

    #[test]
    #[should_panic(expected = "moose-driver: state restore failed")]
    fn run_panics_on_corrupt_state_blob() {
        let _ = PluginDriver::<Probe<0>>::new()
            .duration(Duration::from_millis(10))
            .state_blob(b"corrupt-state-envelope".to_vec())
            .run();
    }

    #[test]
    fn run_restores_valid_state_blob() {
        let mut src = Probe::<0>::create();
        src.init();
        src.params()
            .set_normalized(src.params().param_infos()[0].id, 1.0);
        let blob = moose_core::state::snapshot_plugin(&src);

        let result = PluginDriver::<Probe<0>>::new()
            .duration(Duration::from_millis(10))
            .state_blob(blob)
            .run();
        let restored = result
            .plugin
            .params()
            .get_normalized(result.plugin.params().param_infos()[0].id)
            .expect("bypass param present");
        assert!(
            (restored - 1.0).abs() < 1e-6,
            "expected restored bypass=1.0, got {restored}"
        );
    }

    #[cfg(feature = "wav")]
    #[test]
    fn write_wav_rejects_truncated_channel_buffer_and_invalid_sample_rate() {
        let mut result = PluginDriver::<Probe<0>>::new()
            .duration(Duration::from_millis(1))
            .run();
        let tmp =
            std::env::temp_dir().join(format!("moose_driver_wav_test_{}.wav", std::process::id()));

        result.output[0].truncate(1);
        let err = result
            .write_wav(&tmp)
            .expect_err("truncated channel must return InvalidData");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        result.output[0].resize(result.total_frames, 0.0);
        result.sample_rate = f64::NAN;
        let err = result
            .write_wav(&tmp)
            .expect_err("NaN sample_rate must return InvalidData");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let _ = std::fs::remove_file(&tmp);
    }
}
