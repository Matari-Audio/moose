//! Unified standalone audio backend catalog, negotiated runtime state,
//! generation-ID switching, and external backend provider seam.
//!
//! This module provides:
//! - Passive backend metadata listing ([`list_audio_backends`], zero driver
//!   DLL loading and zero audio/PCM handle probing) alongside explicit
//!   device-capability inspection ([`inspect_audio_catalog`]) across built-in
//!   `cpal` hosts and externally registered
//!   [`StandaloneAudioBackendProvider`]s, reporting actual channel counts,
//!   sample-rate ranges, disjoint buffer-frame ranges, defaults, duplex
//!   coupling, and control-panel capabilities.
//! - Explicit separation of requested configuration ([`AudioRequestedState`])
//!   from the live negotiated effective stream ([`AudioDeviceStatus`]) inside
//!   [`AudioRuntimeState`], together with observed callback geometry
//!   (`measured_period_frames` / `measured_period_ms`), monotonic
//!   `switch_generation` IDs, and `last_switch_error`.
//! - A minimal, mirror-safe [`StandaloneAudioBackendProvider`] extension seam
//!   so downstream standalone binaries can register optional custom backends
//!   (for example native exclusive-mode or duplex low-latency drivers) that
//!   participate seamlessly in [`AudioCatalog`] and the serialized switch and
//!   rollback pipeline.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::audio::{ChannelRoute, MAX_BUFFER_FRAMES, MAX_SAMPLE_RATE};

/// Standard audio sample rates probed against advertised device ranges when
/// populating [`AudioRatePeriodSupport::supported_sample_rates`].
pub(crate) const STANDARD_SAMPLE_RATES: &[u32] = &[
    44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 352_800, 384_000,
];

/// Standard power-of-two period sizes probed against an advertised, valid
/// [`BufferFrameRange`] when populating
/// [`AudioRatePeriodSupport::supported_buffer_frames`].
pub(crate) const STANDARD_BUFFER_FRAMES: &[u32] = &[32, 64, 128, 256, 512, 1024, 2048, 4096];

fn lock_unpoisoned<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Catalog types
// ---------------------------------------------------------------------------

/// Identifier for a built-in or externally registered standalone audio backend.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum AudioApi {
    /// Windows WASAPI (built-in shared mode).
    Wasapi,
    /// Windows WASAPI (built-in exclusive mode).
    WasapiExclusive,
    /// macOS `CoreAudio`.
    CoreAudio,
    /// Linux ALSA.
    Alsa,
    /// JACK Audio Connection Kit.
    Jack,
    /// An externally registered or other platform backend identified by its
    /// stable lowercase ID.
    Custom(String),
}

impl AudioApi {
    /// Parse a case-insensitive backend identifier into an [`AudioApi`].
    #[must_use]
    pub fn from_id(id: &str) -> Self {
        let trimmed = id.trim();
        if trimmed.eq_ignore_ascii_case("wasapi") {
            Self::Wasapi
        } else if trimmed.eq_ignore_ascii_case("wasapi-exclusive")
            || trimmed.eq_ignore_ascii_case("wasapi_exclusive")
            || trimmed.eq_ignore_ascii_case("exclusive")
            || trimmed.eq_ignore_ascii_case("wasapi (exclusive)")
        {
            Self::WasapiExclusive
        } else if trimmed.eq_ignore_ascii_case("coreaudio") {
            Self::CoreAudio
        } else if trimmed.eq_ignore_ascii_case("alsa") {
            Self::Alsa
        } else if trimmed.eq_ignore_ascii_case("jack") {
            Self::Jack
        } else {
            Self::Custom(trimmed.to_ascii_lowercase())
        }
    }

    /// Stable lowercase backend identifier string (e.g. `"wasapi"`,
    /// `"wasapi-exclusive"`, `"alsa"`, `"coreaudio"`, `"jack"`, or a custom
    /// backend ID).
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Wasapi => "wasapi",
            Self::WasapiExclusive => "wasapi-exclusive",
            Self::CoreAudio => "coreaudio",
            Self::Alsa => "alsa",
            Self::Jack => "jack",
            Self::Custom(id) => id.as_str(),
        }
    }

    /// Human-readable display name for built-in backends, or the custom ID.
    #[must_use]
    pub fn display_name(&self) -> &str {
        match self {
            Self::Wasapi => "WASAPI",
            Self::WasapiExclusive => "WASAPI (Exclusive)",
            Self::CoreAudio => "CoreAudio",
            Self::Alsa => "ALSA",
            Self::Jack => "JACK",
            Self::Custom(id) => id.as_str(),
        }
    }
}

impl fmt::Display for AudioApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Availability status of a compiled or registered standalone audio backend.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioBackendAvailability {
    /// Backend is ready to enumerate devices and open audio streams.
    Available,
    /// Backend is compiled or registered, but currently unavailable on this
    /// system (for example a stopped audio server or missing driver runtime).
    Unavailable {
        /// Human-readable reason explaining why the backend cannot be used.
        reason: String,
    },
}

impl AudioBackendAvailability {
    /// Returns `true` when this backend is available for use.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// Returns the unavailability reason when unavailable, or `None` if available.
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<&str> {
        match self {
            Self::Available => None,
            Self::Unavailable { reason } => Some(reason.as_str()),
        }
    }
}

/// Metadata describing one audio backend in an [`AudioCatalog`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioBackendEntry {
    /// Typed backend identifier.
    pub api: AudioApi,
    /// Stable lowercase backend ID string (matches `api.id()`).
    pub id: String,
    /// Human-readable backend display name (e.g. `"WASAPI"`, `"CoreAudio"`).
    pub display_name: String,
    /// Whether the backend is currently available or unavailable with a reason.
    pub availability: AudioBackendAvailability,
    /// `true` when the backend couples input and output into a single duplex
    /// device (for example duplex low-latency drivers); `false` when input and
    /// output endpoints are selected independently (WASAPI Shared, `CoreAudio`,
    /// ALSA).
    pub coupled_duplex: bool,
    /// `true` when this backend is the platform default backend.
    pub is_default: bool,
    /// `true` when the backend runs on an externally controlled clock (e.g. JACK).
    pub fixed_clock: bool,
}

/// Audio stream directions supported by a cataloged device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioDeviceDirections {
    /// Capture-only device endpoint.
    Input,
    /// Playback-only device endpoint.
    Output,
    /// Combined capture and playback (duplex) device.
    Duplex,
}

impl AudioDeviceDirections {
    /// Returns `true` if the device supports audio input capture.
    #[must_use]
    pub const fn has_input(self) -> bool {
        matches!(self, Self::Input | Self::Duplex)
    }

    /// Returns `true` if the device supports audio output playback.
    #[must_use]
    pub const fn has_output(self) -> bool {
        matches!(self, Self::Output | Self::Duplex)
    }

    /// Returns `true` if the device supports both capture and playback.
    #[must_use]
    pub const fn is_duplex(self) -> bool {
        matches!(self, Self::Duplex)
    }
}

/// Inclusive sample-rate range in Hz reported by a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SampleRateRange {
    /// Minimum supported sample rate in Hz.
    pub min_hz: u32,
    /// Maximum supported sample rate in Hz.
    pub max_hz: u32,
}

impl SampleRateRange {
    /// Returns `true` if `hz` lies within `min_hz..=max_hz`.
    #[must_use]
    pub const fn contains(self, hz: u32) -> bool {
        hz >= self.min_hz && hz <= self.max_hz
    }
}

/// Advertised buffer-frame (period) range reported by a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferFrameRange {
    /// Minimum supported buffer size in frames.
    pub min_frames: u32,
    /// Maximum supported buffer size in frames.
    pub max_frames: u32,
    /// Optional buffer step granularity in frames, when reported by the driver.
    pub granularity: Option<u32>,
}

impl BufferFrameRange {
    /// Returns `true` if `frames` lies within `min_frames..=max_frames` and
    /// honors `granularity` when specified.
    #[must_use]
    pub const fn contains(self, frames: u32) -> bool {
        if frames < self.min_frames || frames > self.max_frames {
            return false;
        }
        match self.granularity {
            Some(step) if step > 0 => (frames - self.min_frames).is_multiple_of(step),
            _ => true,
        }
    }
}

/// Sample-rate and buffer-frame capabilities advertised by a device.
///
/// Built strictly from backend-reported capabilities — never populated with
/// fabricated placeholder values such as hardcoded `48_000` Hz or `512` frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioRatePeriodSupport {
    /// Sorted, deduplicated sample rates (in Hz) confirmed to be supported by
    /// the device's advertised rate ranges or discrete list.
    pub supported_sample_rates: Vec<u32>,
    /// Raw advertised inclusive sample-rate ranges.
    pub sample_rate_ranges: Vec<SampleRateRange>,
    /// Device's reported default sample rate in Hz, if advertised.
    pub default_sample_rate: Option<u32>,
    /// Advertised buffer-frame range when the device reports a single
    /// contiguous range. `None` when the backend reports no range or multiple
    /// disjoint ranges (see [`Self::buffer_frame_ranges`]).
    pub buffer_frame_range: Option<BufferFrameRange>,
    /// Sorted, merged non-overlapping buffer-frame ranges advertised by the
    /// device. Disjoint ranges are preserved faithfully rather than collapsed
    /// into a synthetic spanning min..max interval.
    pub buffer_frame_ranges: Vec<BufferFrameRange>,
    /// Sorted, deduplicated buffer sizes (in frames) confirmed within an
    /// advertised range or discrete driver list. Empty when the backend does
    /// not expose buffer-size capabilities.
    pub supported_buffer_frames: Vec<u32>,
    /// Device's reported default/preferred buffer size in frames, if known.
    pub default_buffer_frames: Option<u32>,
}

impl AudioRatePeriodSupport {
    /// Returns `true` when `hz` is reported as supported either in
    /// `supported_sample_rates` or within any entry of `sample_rate_ranges`.
    #[must_use]
    pub fn supports_sample_rate(&self, hz: u32) -> bool {
        self.supported_sample_rates.contains(&hz)
            || self.sample_rate_ranges.iter().any(|r| r.contains(hz))
    }

    /// Returns `true` when `frames` is reported as supported either in
    /// `supported_buffer_frames`, within any entry of `buffer_frame_ranges`,
    /// or within `buffer_frame_range`.
    #[must_use]
    pub fn supports_buffer_frames(&self, frames: u32) -> bool {
        self.supported_buffer_frames.contains(&frames)
            || self.buffer_frame_ranges.iter().any(|r| r.contains(frames))
            || self.buffer_frame_range.is_some_and(|r| r.contains(frames))
    }
}

/// Read-only capability entry for one audio device under a selected backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceEntry {
    /// Stable device identifier within its backend (falls back to `name` when
    /// the OS backend exposes no separate identifier).
    pub id: String,
    /// Human-readable device display name.
    pub name: String,
    /// Directions supported by this device (`Input`, `Output`, or `Duplex`).
    pub directions: AudioDeviceDirections,
    /// Actual reported maximum input channel count (`0` for output-only devices).
    pub input_channels: u16,
    /// Actual reported maximum output channel count (`0` for input-only devices).
    pub output_channels: u16,
    /// Reported input sample-rate and buffer-frame capabilities, if applicable.
    pub input_support: Option<AudioRatePeriodSupport>,
    /// Reported output sample-rate and buffer-frame capabilities, if applicable.
    pub output_support: Option<AudioRatePeriodSupport>,
    /// Primary rate and period capabilities (output support when present,
    /// otherwise input support).
    pub support: AudioRatePeriodSupport,
    /// `true` if this device is the backend's default input device.
    pub is_default_input: bool,
    /// `true` if this device is the backend's default output device.
    pub is_default_output: bool,
    /// `true` if this device/backend exposes a native driver control panel.
    pub has_control_panel: bool,
}

impl AudioDeviceEntry {
    /// Convenience default flag: `true` if this device is the default input or
    /// default output device.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.is_default_input || self.is_default_output
    }
}

/// Read-only snapshot of available audio backends and the enumerated devices
/// of one selected backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioCatalog {
    /// Every compiled built-in backend and registered external backend.
    pub backends: Vec<AudioBackendEntry>,
    /// Stable ID of the backend whose devices were enumerated in `devices`.
    pub selected_backend: Option<String>,
    /// Devices reported by `selected_backend` (empty if unavailable or none).
    pub devices: Vec<AudioDeviceEntry>,
}

impl AudioCatalog {
    /// All compiled and registered backends.
    #[must_use]
    pub fn backends(&self) -> &[AudioBackendEntry] {
        &self.backends
    }

    /// Look up a backend entry by case-insensitive ID or display name.
    #[must_use]
    pub fn backend(&self, id_or_name: &str) -> Option<&AudioBackendEntry> {
        let needle = id_or_name.trim();
        let canonical = AudioApi::from_id(needle);
        self.backends.iter().find(|b| {
            b.id.eq_ignore_ascii_case(needle)
                || b.id.eq_ignore_ascii_case(canonical.id())
                || b.display_name.eq_ignore_ascii_case(needle)
        })
    }

    /// Metadata entry for [`Self::selected_backend`], if any.
    #[must_use]
    pub fn selected_backend_entry(&self) -> Option<&AudioBackendEntry> {
        let id = self.selected_backend.as_deref()?;
        self.backend(id)
    }

    /// Iterate over all enumerated devices that support audio input capture
    /// (`Input` and `Duplex`).
    pub fn input_devices(&self) -> impl Iterator<Item = &AudioDeviceEntry> {
        self.devices.iter().filter(|d| d.directions.has_input())
    }

    /// Iterate over all enumerated devices that support audio output playback
    /// (`Output` and `Duplex`).
    pub fn output_devices(&self) -> impl Iterator<Item = &AudioDeviceEntry> {
        self.devices.iter().filter(|d| d.directions.has_output())
    }

    /// Iterate over all enumerated duplex devices (`Duplex`).
    pub fn duplex_devices(&self) -> impl Iterator<Item = &AudioDeviceEntry> {
        self.devices.iter().filter(|d| d.directions.is_duplex())
    }

    /// Find a device by exact ID, exact case-insensitive name, or substring.
    #[must_use]
    pub fn find_device(&self, id_or_name: &str) -> Option<&AudioDeviceEntry> {
        let needle = id_or_name.trim();
        self.devices
            .iter()
            .find(|d| d.id == needle)
            .or_else(|| {
                self.devices
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(needle))
            })
            .or_else(|| {
                let lower = needle.to_lowercase();
                self.devices
                    .iter()
                    .find(|d| d.name.to_lowercase().contains(&lower))
            })
    }
}

// ---------------------------------------------------------------------------
// Requested vs Effective runtime state & typed switch requests
// ---------------------------------------------------------------------------

/// What the caller/user requested in the latest standalone audio configuration
/// attempt. Kept strictly separate from [`AudioDeviceStatus`] so unacknowledged
/// or failed requests are never confused with the running stream.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioRequestedState {
    /// Requested backend ID (`None` = platform default).
    pub backend_id: Option<String>,
    /// Requested output device ID or name (`None` = backend default).
    pub output_device: Option<String>,
    /// Requested input device ID or name (`None` = backend default when
    /// `input_enabled` is `true`).
    pub input_device: Option<String>,
    /// Requested sample rate in Hz (`None` = device default).
    pub requested_sample_rate: Option<u32>,
    /// Requested buffer size in frames (`None` = device default).
    pub requested_buffer_frames: Option<u32>,
    /// Requested plugin bus-layout index.
    pub bus_layout: usize,
    /// Requested capture state (`false` = input strictly OFF).
    pub input_enabled: bool,
    /// Requested speaker mute state (`true` = unmuted).
    pub output_enabled: bool,
}

/// Negotiated, live effective stream status currently running on the standalone
/// audio backend.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent read-only backend and stream state flags"
)]
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct AudioDeviceStatus {
    /// Active backend ID (e.g. `"wasapi"`, `"coreaudio"`, `"alsa"`, `"jack"`,
    /// or a registered custom backend ID).
    pub backend_id: String,
    /// Active backend human-readable display name.
    pub backend_display_name: String,
    /// Active output device name / ID, when reported by the backend.
    pub output_device: Option<String>,
    /// Active input device name / ID; `None` when input is OFF.
    pub input_device: Option<String>,
    /// Whether the active backend couples input and output into one duplex stream.
    pub coupled_duplex: bool,
    /// Whether the active backend runs on an externally fixed clock (e.g. JACK).
    pub fixed_clock: bool,
    /// Actual running sample rate in Hz negotiated with the backend/device.
    pub effective_sample_rate: u32,
    /// Actual running buffer/period size in frames (confirmed by the backend
    /// or observed from live callbacks), when known. `None` when the backend
    /// cannot confirm the period before callbacks run.
    pub effective_buffer_frames: Option<u32>,
    /// Observed callback period in frames recorded lock-free from live audio
    /// callbacks. `None` until at least one callback has run on the current
    /// stream.
    pub measured_period_frames: Option<u32>,
    /// Measured callback period in milliseconds (`frames * 1000.0 / sample_rate`),
    /// derived from live audio callbacks when running or from confirmed
    /// `effective_buffer_frames` when reported.
    pub measured_period_ms: Option<f64>,
    /// Hardware/driver latency in frames, when reported by the backend.
    pub hardware_latency_frames: Option<u32>,
    /// Active output stream channel count.
    pub output_channels: u16,
    /// Active capture stream channel count; `None` when input is OFF.
    pub input_channels: Option<u16>,
    /// Active plugin bus-layout index.
    pub bus_layout: usize,
    /// Whether output audio is unmuted.
    pub output_enabled: bool,
    /// Whether capture input is currently active.
    pub input_enabled: bool,
}

/// Observable runtime state of the standalone audio engine, separating
/// requested parameters from effective running stream parameters and surfacing
/// monotonic generation tracking plus any `last_switch_error`.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct AudioRuntimeState {
    /// Monotonic generation ID of the most recently completed switch attempt.
    pub switch_generation: u64,
    /// Monotonic generation ID of the latest submitted switch request
    /// (`>= switch_generation` while a switch is in flight).
    pub pending_generation: u64,
    /// `true` while a switch request is actively executing on the audio worker.
    pub switching: bool,
    /// Full requested configuration from the latest switch attempt.
    pub requested: AudioRequestedState,
    /// Shortcut mirroring `requested.requested_sample_rate`.
    pub requested_sample_rate: Option<u32>,
    /// Shortcut mirroring `requested.requested_buffer_frames`.
    pub requested_buffer_frames: Option<u32>,
    /// Currently running effective stream status, if audio is active.
    pub effective: Option<AudioDeviceStatus>,
    /// Shortcut mirroring `effective.effective_sample_rate`.
    pub effective_sample_rate: Option<u32>,
    /// Shortcut mirroring `effective.effective_buffer_frames`.
    pub effective_buffer_frames: Option<u32>,
    /// Shortcut mirroring `effective.measured_period_frames`.
    pub measured_period_frames: Option<u32>,
    /// Shortcut mirroring `effective.measured_period_ms`.
    pub measured_period_ms: Option<f64>,
    /// Shortcut mirroring `effective.hardware_latency_frames`.
    pub hardware_latency_frames: Option<u32>,
    /// Exact failure reason from the most recent failed switch or cold-launch
    /// fallback. Cleared on the next clean switch. While `Some`, `effective`
    /// remains completely honest about the actually running stream.
    pub last_switch_error: Option<String>,
    /// `true` when the active stream is a cold-launch degraded fallback
    /// (output-only default Shared output with input strictly OFF).
    pub fallback_active: bool,
}

impl AudioRuntimeState {
    /// Synchronize top-level convenience fields from `requested` and `effective`.
    pub(crate) fn sync_shortcuts(&mut self) {
        self.requested_sample_rate = self.requested.requested_sample_rate;
        self.requested_buffer_frames = self.requested.requested_buffer_frames;
        if let Some(eff) = &self.effective {
            self.effective_sample_rate = Some(eff.effective_sample_rate);
            self.effective_buffer_frames = eff.effective_buffer_frames;
            self.measured_period_frames = eff.measured_period_frames;
            self.measured_period_ms = eff.measured_period_ms;
            self.hardware_latency_frames = eff.hardware_latency_frames;
        } else {
            self.effective_sample_rate = None;
            self.effective_buffer_frames = None;
            self.measured_period_frames = None;
            self.measured_period_ms = None;
            self.hardware_latency_frames = None;
        }
    }

    /// Overlay live lock-free measured callback frames onto a snapshot without
    /// modifying negotiated fields when no callback has fired yet.
    pub(crate) fn apply_measured_frames(&mut self, measured_frames: u32) {
        if measured_frames == 0 {
            return;
        }
        if let Some(eff) = &mut self.effective
            && eff.effective_sample_rate > 0
        {
            eff.measured_period_frames = Some(measured_frames);
            if eff.effective_buffer_frames.is_none() {
                eff.effective_buffer_frames = Some(measured_frames);
            }
            eff.measured_period_ms = Some(period_ms(measured_frames, eff.effective_sample_rate));
        }
        self.sync_shortcuts();
    }
}

/// Compute callback period in milliseconds from `frames` and `sample_rate`.
#[must_use]
pub fn period_ms(frames: u32, sample_rate: u32) -> f64 {
    if frames == 0 || sample_rate == 0 {
        return 0.0;
    }
    (f64::from(frames) * 1000.0) / f64::from(sample_rate)
}

/// Strongly typed device/backend switch request submitted to the standalone
/// audio worker via [`crate::audio::request_audio_switch`].
///
/// Fields that are `None` keep the current setting for sample rate (unless
/// `reset_sample_rate` is `true`), buffer frames (unless `reset_buffer_frames`
/// is `true`), bus layout, routes, and enable flags; `backend_id`,
/// `output_device`, and `input_device` always apply (`None` selects the
/// default).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioSwitchRequest {
    /// Target backend ID (`None` = platform default backend).
    pub backend_id: Option<String>,
    /// Target output device ID or name (`None` = backend default output).
    pub output_device: Option<String>,
    /// Target input device ID or name (`None` = backend default input when
    /// `input_enabled` is `Some(true)`).
    pub input_device: Option<String>,
    /// Target sample rate in Hz (`None` = keep running rate unless
    /// `reset_sample_rate` is `true`, which resets back to device default /
    /// Auto).
    pub sample_rate: Option<u32>,
    /// When `true` and `sample_rate` is `None`, clears any previously pinned
    /// sample rate back to `None` (device default / Auto) instead of retaining
    /// the running value.
    pub reset_sample_rate: bool,
    /// Target buffer size in frames (`None` = keep running buffer unless
    /// `reset_buffer_frames` is `true`, which resets back to device default /
    /// Auto).
    pub buffer_frames: Option<u32>,
    /// When `true` and `buffer_frames` is `None`, clears any previously pinned
    /// buffer size back to `None` (device default / Auto) instead of retaining
    /// the running value.
    pub reset_buffer_frames: bool,
    /// Target plugin bus-layout index (`None` = keep running layout).
    pub bus_layout: Option<usize>,
    /// Target output channel route (`None` = keep running route).
    pub output_route: Option<ChannelRoute>,
    /// Target input channel route (`None` = keep running route).
    pub input_route: Option<ChannelRoute>,
    /// Target output mute state (`None` = keep running mute state).
    pub output_enabled: Option<bool>,
    /// Target capture enable state (`None` = keep running capture state).
    pub input_enabled: Option<bool>,
}

/// Lock-free generation-tagged measured audio callback period.
///
/// Published directly from the real-time audio callback thread without taking
/// any mutexes, and read lock-free via [`crate::audio::audio_measured_period`]
/// or [`SwitchCoordinator::measured_period`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasuredCallbackPeriod {
    /// Monotonic switch generation that produced this callback measurement.
    pub switch_generation: u64,
    /// Measured callback length in sample frames (`> 0`).
    pub frames: u32,
}

/// Low 24 bits hold callback frames (`1..=16_777_215`; `0` = not yet measured).
/// High 40 bits hold monotonic `switch_generation` (`0` = idle / no session).
const MEASURED_FRAMES_BITS: u32 = 24;
pub(crate) const MEASURED_MAX_PACKED_FRAMES: u32 = (1u32 << MEASURED_FRAMES_BITS) - 1;
const MEASURED_FRAMES_MASK: u64 = MEASURED_MAX_PACKED_FRAMES as u64;
pub(crate) const MEASURED_MAX_GENERATION: u64 = u64::MAX >> MEASURED_FRAMES_BITS;
/// Fixed CAS retry bound keeping RT audio callback publication O(1) wait-free.
const MEASURED_PUBLISH_MAX_CAS_ATTEMPTS: usize = 8;

const _: () = assert!(
    MAX_BUFFER_FRAMES < (1u32 << MEASURED_FRAMES_BITS),
    "MAX_BUFFER_FRAMES must fit in the 24-bit packed measured-period field"
);

/// Pack `(generation, frames)` into a single `u64`, returning `None` when
/// either field is zero or exceeds its bit-packed domain (rejecting
/// unrepresentable values instead of silently clamping or aliasing).
#[must_use]
pub(crate) const fn pack_measured_period(generation: u64, frames: u32) -> Option<u64> {
    if generation == 0
        || generation > MEASURED_MAX_GENERATION
        || frames == 0
        || frames > MEASURED_MAX_PACKED_FRAMES
    {
        return None;
    }
    Some((generation << MEASURED_FRAMES_BITS) | (frames as u64))
}

/// Measured-period update applied atomically inside
/// [`SwitchCoordinator::commit_completion_with_measured_transition`] before
/// releasing the runtime-state lock.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MeasuredPeriodTransition {
    /// Leave the measured-period slot untouched.
    None,
    /// Advance the floor to `generation` with `frames = 0` if strictly older,
    /// clearing stale measurements from earlier streams.
    ClearTo(u64),
    /// Re-tag an intact kept stream from `expected_old_gen` to `new_gen`,
    /// preserving its measured frames while clearing any unrelated stream.
    Retag { expected_old_gen: u64, new_gen: u64 },
}

/// Single-atomic bounded wait-free storage for `(switch_generation, frames)`.
///
/// Packs a 40-bit monotonic generation and 24-bit frame count into one
/// `AtomicU64` so RT writers and UI readers never tear, never block, and a
/// late callback from an older generation can never overwrite a newer
/// generation's measurement.
pub(crate) struct AtomicMeasuredPeriod(AtomicU64);

impl AtomicMeasuredPeriod {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[must_use]
    pub(crate) fn load(&self) -> Option<MeasuredCallbackPeriod> {
        let raw = self.0.load(Ordering::Acquire);
        let switch_generation = raw >> MEASURED_FRAMES_BITS;
        let frames =
            u32::try_from(raw & MEASURED_FRAMES_MASK).unwrap_or(MEASURED_MAX_PACKED_FRAMES);
        if switch_generation == 0 || frames == 0 {
            None
        } else {
            Some(MeasuredCallbackPeriod {
                switch_generation,
                frames,
            })
        }
    }

    /// Publish a callback measurement for `generation` with a strictly bounded
    /// CAS retry cap so the RT audio thread remains O(1) wait-free.
    ///
    /// Returns `false` if `(generation, frames)` is unrepresentable, if a
    /// strictly newer generation already owns the slot, or if contention
    /// persisted across the bounded retry budget (the next callback will
    /// publish cleanly).
    pub(crate) fn publish(&self, generation: u64, frames: u32) -> bool {
        let Some(packed) = pack_measured_period(generation, frames) else {
            return false;
        };
        let mut cur = self.0.load(Ordering::Acquire);
        for _ in 0..MEASURED_PUBLISH_MAX_CAS_ATTEMPTS {
            let cur_gen = cur >> MEASURED_FRAMES_BITS;
            if cur_gen > generation {
                return false;
            }
            if cur == packed {
                return true;
            }
            match self
                .0
                .compare_exchange_weak(cur, packed, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(observed) => cur = observed,
            }
        }
        false
    }

    /// Advance the floor to `generation` with `frames = 0` when the stored
    /// generation is strictly older (`cur_gen < generation`), clearing stale
    /// measurements while preserving any callback already recorded by
    /// `generation` or newer. Ignores unrepresentable generations (`0` or
    /// `> MEASURED_MAX_GENERATION`).
    pub(crate) fn advance_generation_clear(&self, generation: u64) {
        if generation == 0 || generation > MEASURED_MAX_GENERATION {
            return;
        }
        let sentinel = generation << MEASURED_FRAMES_BITS;
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let cur_gen = cur >> MEASURED_FRAMES_BITS;
            if cur_gen >= generation {
                return;
            }
            match self
                .0
                .compare_exchange_weak(cur, sentinel, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(observed) => cur = observed,
            }
        }
    }

    /// Re-tag an intact kept stream's measurement from `expected_old_gen` to
    /// `new_gen`, preserving its measured frames if they came from
    /// `expected_old_gen` and clearing frames from any other older stream.
    /// Returns the authoritative frame count preserved under `new_gen` (if any)
    /// so any mirrored global slot can be updated with the exact same value.
    /// Ignores unrepresentable `new_gen` (`0` or `> MEASURED_MAX_GENERATION`).
    pub(crate) fn retag_generation(&self, expected_old_gen: u64, new_gen: u64) -> Option<u32> {
        if new_gen == 0 || new_gen > MEASURED_MAX_GENERATION {
            return None;
        }
        let old_valid = expected_old_gen > 0 && expected_old_gen <= MEASURED_MAX_GENERATION;
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let cur_gen = cur >> MEASURED_FRAMES_BITS;
            if cur_gen >= new_gen {
                return (cur_gen == new_gen)
                    .then(|| u32::try_from(cur & MEASURED_FRAMES_MASK).unwrap_or(0))
                    .filter(|&f| f > 0);
            }
            let kept_frames = if old_valid && cur_gen == expected_old_gen {
                cur & MEASURED_FRAMES_MASK
            } else {
                0
            };
            let next = (new_gen << MEASURED_FRAMES_BITS) | kept_frames;
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return u32::try_from(kept_frames).ok().filter(|&f| f > 0),
                Err(observed) => cur = observed,
            }
        }
    }

    /// Monotonically synchronize this slot to `(generation, frames)` (`0`
    /// frames when `frames` is `None`), never regressing a strictly newer
    /// generation (`cur_gen > generation`).
    pub(crate) fn set_generation_frames(&self, generation: u64, frames: Option<u32>) {
        if generation == 0 || generation > MEASURED_MAX_GENERATION {
            return;
        }
        let packed_frames = match frames {
            Some(f) if f > 0 && f <= MEASURED_MAX_PACKED_FRAMES => u64::from(f),
            None => 0,
            Some(_) => return,
        };
        let next = (generation << MEASURED_FRAMES_BITS) | packed_frames;
        let mut cur = self.0.load(Ordering::Acquire);
        loop {
            let cur_gen = cur >> MEASURED_FRAMES_BITS;
            if cur_gen > generation || cur == next {
                return;
            }
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(observed) => cur = observed,
            }
        }
    }

    /// Reset back to idle (`None`). Used only after all session audio
    /// callbacks have stopped.
    pub(crate) fn clear(&self) {
        self.0.store(0, Ordering::Release);
    }
}

/// Process-global lock-free measured callback period for the active standalone
/// audio session.
pub(crate) static GLOBAL_MEASURED_PERIOD: AtomicMeasuredPeriod = AtomicMeasuredPeriod::new();

/// Cloneable lock-free handle handed to the RT audio callback to publish
/// generation-tagged callback periods without taking any mutexes.
#[derive(Clone)]
pub(crate) struct MeasuredPeriodPublisher {
    local: Arc<AtomicMeasuredPeriod>,
    mirror_global: bool,
}

impl MeasuredPeriodPublisher {
    #[cfg(test)]
    pub(crate) fn isolated() -> Self {
        Self {
            local: Arc::new(AtomicMeasuredPeriod::new()),
            mirror_global: false,
        }
    }

    pub(crate) fn publish(&self, generation: u64, frames: u32) -> bool {
        let local_ok = self.local.publish(generation, frames);
        if self.mirror_global {
            let _ = GLOBAL_MEASURED_PERIOD.publish(generation, frames);
        }
        local_ok
    }

    #[cfg(test)]
    pub(crate) fn publish_local_only(&self, generation: u64, frames: u32) -> bool {
        self.local.publish(generation, frames)
    }
}

/// Result of attempting to commit a switch completion against a
/// [`SwitchCoordinator`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchCompletionOutcome {
    /// Completion matched the latest generation and was committed.
    Applied {
        /// The committed generation ID.
        generation: u64,
    },
    /// Completion belonged to an older superseded generation and was rejected.
    RejectedStale {
        /// Generation of the stale completion.
        generation: u64,
        /// Current latest generation that superseded it.
        latest_generation: u64,
    },
}

/// Monotonic generation-ID coordinator and runtime-state holder shared between
/// the audio worker and UI observers.
///
/// Guarantees that every switch request receives a strictly increasing
/// `u64` generation ID and any completion with `generation < latest_generation`
/// is rejected without clobbering the latest state.
pub struct SwitchCoordinator {
    latest_generation: AtomicU64,
    measured_period: Arc<AtomicMeasuredPeriod>,
    mirror_global: bool,
    state: Mutex<AudioRuntimeState>,
}

impl Default for SwitchCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl SwitchCoordinator {
    /// Create a fresh coordinator starting at generation `0`.
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_global_mirror(false)
    }

    pub(crate) fn new_with_global_mirror(mirror_global: bool) -> Self {
        Self {
            latest_generation: AtomicU64::new(0),
            measured_period: Arc::new(AtomicMeasuredPeriod::new()),
            mirror_global,
            state: Mutex::new(AudioRuntimeState::default()),
        }
    }

    /// Reserve the next monotonic `switch_generation` ID and mark the engine as
    /// switching.
    ///
    /// Both the generation increment and the `pending_generation` / `switching`
    /// state update happen inside the same mutex critical section so concurrent
    /// submitters can never overwrite a newer `pending_generation` with an
    /// older one.
    #[must_use]
    pub fn begin_switch(&self) -> u64 {
        let mut state = lock_unpoisoned(&self.state);
        let generation = self.latest_generation.fetch_add(1, Ordering::AcqRel) + 1;
        state.pending_generation = generation;
        state.switching = true;
        generation
    }

    /// Current latest requested generation ID.
    #[must_use]
    pub fn latest_generation(&self) -> u64 {
        self.latest_generation.load(Ordering::Acquire)
    }

    /// Returns `true` if `generation` has already been superseded by a newer
    /// switch request.
    #[must_use]
    pub fn is_stale(&self, generation: u64) -> bool {
        generation < self.latest_generation.load(Ordering::Acquire)
    }

    /// Lock-free generation-tagged callback period most recently measured on
    /// this coordinator's active output stream.
    #[must_use]
    pub fn measured_period(&self) -> Option<MeasuredCallbackPeriod> {
        self.measured_period.load()
    }

    /// Shared lock-free publisher where the real-time audio callback records
    /// each block's `(switch_generation, frames)` pair without locking or
    /// allocating.
    #[must_use]
    pub(crate) fn measured_period_publisher(&self) -> MeasuredPeriodPublisher {
        MeasuredPeriodPublisher {
            local: Arc::clone(&self.measured_period),
            mirror_global: self.mirror_global,
        }
    }

    /// Advance the measured-period generation floor when reopening/closing a
    /// stream, discarding older-generation measurements while preserving any
    /// callback already recorded under `generation` or newer.
    pub(crate) fn advance_measured_generation_clear(&self, generation: u64) {
        self.measured_period.advance_generation_clear(generation);
        if self.mirror_global {
            GLOBAL_MEASURED_PERIOD.advance_generation_clear(generation);
        }
    }

    /// Re-tag an intact kept stream's measurement from `expected_old_gen` to
    /// `new_gen`, writing the coordinator's single authoritative preserved
    /// frame count into `GLOBAL_MEASURED_PERIOD` so local and global never
    /// diverge.
    pub(crate) fn retag_measured_generation(&self, expected_old_gen: u64, new_gen: u64) {
        let preserved = self
            .measured_period
            .retag_generation(expected_old_gen, new_gen);
        if self.mirror_global {
            GLOBAL_MEASURED_PERIOD.set_generation_frames(new_gen, preserved);
        }
    }

    /// Commit a switch completion if and only if `generation >= latest_generation`.
    ///
    /// Stale completions (`generation < latest_generation`) are cleanly rejected
    /// and leave the runtime state untouched.
    pub fn commit_completion(
        &self,
        generation: u64,
        requested: AudioRequestedState,
        effective: Option<AudioDeviceStatus>,
        last_switch_error: Option<String>,
        fallback_active: bool,
    ) -> (SwitchCompletionOutcome, Option<AudioRuntimeState>) {
        self.commit_completion_with_measured_transition(
            generation,
            requested,
            effective,
            last_switch_error,
            fallback_active,
            MeasuredPeriodTransition::None,
            None,
        )
    }

    /// Commit a switch completion while applying `measured_transition` and
    /// arming `arm_stream_generation` atomically BEFORE releasing `self.state`.
    ///
    /// Guarantees that any observer seeing `state.switch_generation == generation`
    /// immediately observes a consistent `audio_measured_period()`, and that no
    /// staged or stale stream ever publishes before commit succeeds.
    #[expect(
        clippy::too_many_arguments,
        reason = "internal atomic commit boundary coupling state, measured-period transition, and stream arming"
    )]
    pub(crate) fn commit_completion_with_measured_transition(
        &self,
        generation: u64,
        requested: AudioRequestedState,
        effective: Option<AudioDeviceStatus>,
        last_switch_error: Option<String>,
        fallback_active: bool,
        measured_transition: MeasuredPeriodTransition,
        arm_stream_generation: Option<&AtomicU64>,
    ) -> (SwitchCompletionOutcome, Option<AudioRuntimeState>) {
        let latest = self.latest_generation.load(Ordering::Acquire);
        if generation < latest {
            return (
                SwitchCompletionOutcome::RejectedStale {
                    generation,
                    latest_generation: latest,
                },
                None,
            );
        }
        let mut state = lock_unpoisoned(&self.state);
        let latest_after_lock = self.latest_generation.load(Ordering::Acquire);
        if generation < latest_after_lock {
            return (
                SwitchCompletionOutcome::RejectedStale {
                    generation,
                    latest_generation: latest_after_lock,
                },
                None,
            );
        }
        state.switch_generation = generation;
        state.pending_generation = latest_after_lock;
        state.switching = latest_after_lock > generation;
        state.requested = requested;
        state.effective = effective;
        state.last_switch_error = last_switch_error;
        state.fallback_active = fallback_active;
        state.sync_shortcuts();
        match measured_transition {
            MeasuredPeriodTransition::None => {}
            MeasuredPeriodTransition::ClearTo(target_gen) => {
                self.advance_measured_generation_clear(target_gen);
            }
            MeasuredPeriodTransition::Retag {
                expected_old_gen,
                new_gen,
            } => {
                self.retag_measured_generation(expected_old_gen, new_gen);
            }
        }
        if let Some(stream_gen) = arm_stream_generation {
            stream_gen.store(generation, Ordering::Release);
        }
        let mut snapshot = state.clone();
        if let Some(period) = self.measured_period.load()
            && period.switch_generation == snapshot.switch_generation
        {
            snapshot.apply_measured_frames(period.frames);
        }
        drop(state);
        (
            SwitchCompletionOutcome::Applied { generation },
            Some(snapshot),
        )
    }

    /// Update only the mute flag on the current effective stream status.
    pub(crate) fn set_output_enabled(&self, enabled: bool) {
        let mut state = lock_unpoisoned(&self.state);
        state.requested.output_enabled = enabled;
        if let Some(eff) = &mut state.effective {
            eff.output_enabled = enabled;
        }
    }

    /// Read a fresh snapshot of [`AudioRuntimeState`], incorporating the latest
    /// lock-free measured callback frame count when its generation matches the
    /// committed `switch_generation`.
    #[must_use]
    pub fn snapshot(&self) -> AudioRuntimeState {
        let mut snapshot = lock_unpoisoned(&self.state).clone();
        if let Some(period) = self.measured_period.load()
            && period.switch_generation == snapshot.switch_generation
        {
            snapshot.apply_measured_frames(period.frames);
        }
        snapshot
    }
}

// ---------------------------------------------------------------------------
// Public Extension Seam: StandaloneAudioBackendProvider
// ---------------------------------------------------------------------------

type RenderCallbackFn = Box<dyn FnMut(Option<&[f32]>, usize, &mut [f32]) + Send + 'static>;
type CaptureCallbackFn = Box<dyn FnMut(&[f32], usize) + Send + 'static>;

/// Audio render (or coupled duplex) callback handed to a
/// [`StandaloneAudioBackendProvider`] when opening an output/duplex stream.
///
/// Invoked from the backend's real-time audio thread; allocation-free and
/// lock-free on the hot path.
pub struct StandaloneAudioCallback {
    inner: RenderCallbackFn,
}

impl StandaloneAudioCallback {
    /// Wrap a render closure (internal constructor used by `moose-standalone`).
    pub(crate) fn new(f: impl FnMut(Option<&[f32]>, usize, &mut [f32]) + Send + 'static) -> Self {
        Self { inner: Box::new(f) }
    }

    /// Process one audio callback buffer.
    ///
    /// - `duplex_input`: interleaved capture samples (`input_channels` channels)
    ///   for coupled duplex backends when input capture is enabled; pass `None`
    ///   when input is off or fed via an independent [`StandaloneInputCallback`].
    /// - `input_channels`: channel stride of `duplex_input` (ignored if `None`).
    /// - `output`: interleaved output buffer (`output_channels` stride) to fill.
    pub fn render(
        &mut self,
        duplex_input: Option<&[f32]>,
        input_channels: usize,
        output: &mut [f32],
    ) {
        (self.inner)(duplex_input, input_channels, output);
    }
}

/// Capture callback handed to a [`StandaloneAudioBackendProvider`] when opening
/// an independent (non-duplex) input capture stream.
pub struct StandaloneInputCallback {
    inner: CaptureCallbackFn,
}

impl StandaloneInputCallback {
    /// Wrap a capture closure (internal constructor used by `moose-standalone`).
    pub(crate) fn new(f: impl FnMut(&[f32], usize) + Send + 'static) -> Self {
        Self { inner: Box::new(f) }
    }

    /// Deliver one interleaved capture buffer (`input_channels` stride) into
    /// the standalone input ring. Lock-free and allocation-free.
    pub fn capture(&mut self, input: &[f32], input_channels: usize) {
        (self.inner)(input, input_channels);
    }
}

/// Parameters requested when probing or opening an output (or coupled duplex)
/// stream on a [`StandaloneAudioBackendProvider`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendStreamRequest {
    /// Target output device ID or name (`None` = backend default output).
    pub output_device: Option<String>,
    /// Target input device ID or name (`None` = backend default input when
    /// `input_enabled` is `true`).
    pub input_device: Option<String>,
    /// Requested sample rate in Hz (`None` = device default).
    pub sample_rate: Option<u32>,
    /// Requested buffer size in frames (`None` = device default).
    pub buffer_frames: Option<u32>,
    /// Advisory desired output channel count from the active plugin bus layout.
    pub desired_output_channels: Option<u16>,
    /// Advisory desired input channel count from the active plugin bus layout.
    pub desired_input_channels: Option<u16>,
    /// Whether capture input is requested. Backends MUST keep capture strictly
    /// OFF when this is `false`.
    pub input_enabled: bool,
}

/// Authoritative stream parameters actually negotiated and opened by a
/// backend.
///
/// Backends MUST populate these fields with what the driver/hardware actually
/// configured — never echoing back unverified requested values when the driver
/// clamped sample rate, buffer size, or channel counts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NegotiatedStreamConfig {
    /// Actual output device name / ID opened.
    pub output_device: Option<String>,
    /// Actual input device name / ID opened (`None` when input is OFF or opened
    /// separately).
    pub input_device: Option<String>,
    /// Actual running sample rate in Hz.
    pub effective_sample_rate: u32,
    /// Actual running buffer/period size in frames, if known by the backend.
    pub effective_buffer_frames: Option<u32>,
    /// Upper bound on frames per callback used to prepare plugin DSP scratch.
    pub frame_bound: usize,
    /// Provenance of `frame_bound` for [`moose_core::plugin::PreparationConfig`].
    pub frame_bound_provenance: moose_core::plugin::PreparationFrameBound,
    /// Actual output channel count.
    pub output_channels: u16,
    /// Actual input channel count (`None` when input is OFF or handled by a
    /// separate capture stream).
    pub input_channels: Option<u16>,
    /// Reported hardware / driver latency in frames, when known.
    pub hardware_latency_frames: Option<u32>,
}

/// Live stream handle owned by the standalone audio worker thread.
///
/// Does not require `Send` because streams are always created, started, and
/// dropped on the dedicated audio worker thread. Dropping the stream MUST stop
/// audio callbacks cleanly before returning.
pub trait StandaloneAudioStream: 'static {
    /// Begin invoking the stream's audio callback.
    ///
    /// # Errors
    /// Returns a human-readable error if the backend fails to start streaming.
    fn start(&mut self) -> Result<(), String>;

    /// Negotiated stream parameters actually running on this stream.
    fn negotiated(&self) -> NegotiatedStreamConfig;
}

/// Opened independent capture stream returned by
/// [`StandaloneAudioBackendProvider::open_input_stream`].
pub struct OpenedInputStream {
    /// Live capture stream handle.
    pub stream: Box<dyn StandaloneAudioStream>,
    /// Actual capture channel width negotiated with the device.
    pub channels: u16,
    /// Resolved capture device display name, if reported.
    pub device_name: Option<String>,
}

/// Factory invoked by [`StandaloneAudioBackendProvider::open_output_stream`]
/// once the backend has negotiated the actual [`NegotiatedStreamConfig`] so
/// `moose-standalone` can prepare the plugin and preallocate RT-safe callback
/// scratch for the exact negotiated geometry.
pub type StandaloneCallbackFactory<'a> =
    Box<dyn FnOnce(&NegotiatedStreamConfig) -> Result<StandaloneAudioCallback, String> + 'a>;

/// Extension trait for plugging custom standalone audio backends into
/// `moose-standalone` (for example native exclusive-mode or duplex low-latency
/// drivers maintained outside public `moose`).
///
/// Registered providers automatically appear in [`AudioCatalog`], support
/// passive capability enumeration, and participate in generation-ID serialized
/// switching and safe rollback.
///
/// # Passive Inspection Contract
///
/// [`Self::descriptor`] and [`Self::enumerate_devices`] are called during
/// passive catalog inspection (including UI refreshes) and MUST NOT load driver
/// DLLs or open live audio streams.
pub trait StandaloneAudioBackendProvider: Send + Sync + 'static {
    /// Passive backend metadata including availability and duplex coupling.
    fn descriptor(&self) -> AudioBackendEntry;

    /// Static API label for legacy [`crate::audio::AudioOpened::api`].
    /// Defaults to `"Custom"` for dynamic providers.
    fn api_static_name(&self) -> &'static str {
        "Custom"
    }

    /// Passively enumerate devices and their actual reported channel,
    /// sample-rate, and buffer-frame capabilities without opening streams or
    /// loading driver DLLs.
    ///
    /// # Errors
    /// Returns an error if the backend is unavailable or enumeration fails.
    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String>;

    /// Passively resolve expected stream geometry for `req` without opening a
    /// live audio stream (used at cold launch before the worker thread starts).
    ///
    /// # Errors
    /// Returns an error if the backend is unavailable or the requested device
    /// or format cannot be satisfied.
    fn probe_output_config(
        &self,
        req: &BackendStreamRequest,
    ) -> Result<NegotiatedStreamConfig, String>;

    /// Open (but do not start) an output or coupled-duplex stream for `req`.
    ///
    /// The implementation negotiates the real stream geometry, calls
    /// `build_callback(&negotiated)?` to obtain the prepared RT-safe
    /// [`StandaloneAudioCallback`], binds it to the stream, and returns the
    /// handle. When `req.input_enabled` is `false`, capture MUST remain OFF.
    ///
    /// # Errors
    /// Returns an error if the device/format cannot be opened or if
    /// `build_callback` rejects preparation.
    fn open_output_stream(
        &self,
        req: &BackendStreamRequest,
        build_callback: StandaloneCallbackFactory<'_>,
    ) -> Result<Box<dyn StandaloneAudioStream>, String>;

    /// Open (but do not start) an independent capture stream for non-duplex
    /// backends (`descriptor().coupled_duplex == false`).
    ///
    /// Coupled-duplex backends inherit the default error because their input
    /// is carried on the duplex stream opened by [`Self::open_output_stream`].
    ///
    /// # Errors
    /// Returns an error if independent capture streams are unsupported or the
    /// requested input device cannot be opened.
    fn open_input_stream(
        &self,
        _device: Option<&str>,
        _channels: usize,
        _sample_rate: u32,
        _callback: StandaloneInputCallback,
    ) -> Result<OpenedInputStream, String> {
        Err(format!(
            "backend '{}' does not support independent input streams",
            self.descriptor().display_name
        ))
    }

    /// Open the native hardware/driver control panel for `device_id`, when
    /// advertised via [`AudioDeviceEntry::has_control_panel`].
    ///
    /// # Errors
    /// Returns an error if this backend/device has no control panel or opening
    /// it failed.
    fn open_control_panel(&self, _device_id: &str) -> Result<(), String> {
        Err(format!(
            "backend '{}' does not expose a device control panel",
            self.descriptor().display_name
        ))
    }
}

// ---------------------------------------------------------------------------
// External Backend Registry
// ---------------------------------------------------------------------------

type RegisteredExternalBackend = (String, Arc<dyn StandaloneAudioBackendProvider>);

static EXTERNAL_BACKENDS: Mutex<Vec<RegisteredExternalBackend>> = Mutex::new(Vec::new());

/// Register an external [`StandaloneAudioBackendProvider`] so it appears in
/// [`list_audio_backends`] / [`inspect_audio_catalog`] and can be selected via
/// `--audio-api`, [`crate::audio::reopen_audio`], or
/// [`crate::audio::request_audio_switch`] — even after standalone audio has
/// already launched.
///
/// If a provider with the same case-insensitive backend ID is already
/// registered, it is replaced in place. External trait methods (`descriptor`)
/// and replaced provider drops always execute outside the registry mutex to
/// prevent reentrancy deadlocks.
pub fn register_audio_backend(provider: Arc<dyn StandaloneAudioBackendProvider>) {
    let new_id = provider.descriptor().id.trim().to_ascii_lowercase();
    let replaced = {
        let mut reg = lock_unpoisoned(&EXTERNAL_BACKENDS);
        if let Some((_, slot)) = reg.iter_mut().find(|(id, _)| *id == new_id) {
            Some(std::mem::replace(slot, provider))
        } else {
            reg.push((new_id, provider));
            None
        }
    };
    drop(replaced);
}

/// Unregister a previously registered external backend by case-insensitive ID.
/// Returns `true` if a matching backend was removed.
///
/// Removed provider handles are dropped outside the registry mutex so custom
/// `Drop` implementations may safely call registry inspection helpers.
#[must_use]
pub fn unregister_audio_backend(backend_id: &str) -> bool {
    let needle = backend_id.trim().to_ascii_lowercase();
    let mut removed: Vec<Arc<dyn StandaloneAudioBackendProvider>> = Vec::new();
    {
        let mut reg = lock_unpoisoned(&EXTERNAL_BACKENDS);
        let mut idx = 0;
        while idx < reg.len() {
            if reg[idx].0 == needle {
                removed.push(reg.remove(idx).1);
            } else {
                idx += 1;
            }
        }
    }
    let did_remove = !removed.is_empty();
    drop(removed);
    did_remove
}

/// Dynamic view of registered external backends + built-in `cpal` backends.
///
/// [`Self::Global`] resolves from the live `EXTERNAL_BACKENDS` registry on
/// every lookup so backends registered after worker startup both validate and
/// open cleanly. [`Self::Isolated`] supports deterministic hardware-free tests
/// (including dynamic post-startup registration).
#[derive(Clone)]
pub(crate) enum BackendRegistry {
    Global,
    #[cfg(test)]
    Isolated {
        providers: Arc<Mutex<Vec<RegisteredExternalBackend>>>,
        default_backend_id: Option<String>,
    },
}

impl BackendRegistry {
    /// Live handle to all compiled `cpal` hosts plus process-wide registered
    /// external providers.
    pub(crate) fn global() -> Self {
        Self::Global
    }

    /// Build an isolated registry from an explicit provider list (used by
    /// deterministic hardware-free tests).
    #[cfg(test)]
    pub(crate) fn from_providers(
        providers: Vec<Arc<dyn StandaloneAudioBackendProvider>>,
        default_backend_id: Option<String>,
    ) -> Self {
        let keyed = providers
            .into_iter()
            .map(|p| (p.descriptor().id.trim().to_ascii_lowercase(), p))
            .collect();
        Self::Isolated {
            providers: Arc::new(Mutex::new(keyed)),
            default_backend_id,
        }
    }

    /// Register or replace a provider inside an isolated test registry (safe to
    /// call after a test worker has already started).
    #[cfg(test)]
    pub(crate) fn register_isolated(&self, provider: Arc<dyn StandaloneAudioBackendProvider>) {
        if let Self::Isolated { providers, .. } = self {
            let new_id = provider.descriptor().id.trim().to_ascii_lowercase();
            let replaced = {
                let mut reg = lock_unpoisoned(providers);
                if let Some((_, slot)) = reg.iter_mut().find(|(id, _)| *id == new_id) {
                    Some(std::mem::replace(slot, provider))
                } else {
                    reg.push((new_id, provider));
                    None
                }
            };
            drop(replaced);
        }
    }

    /// Take a consistent snapshot of `(canonical_id, provider)` entries plus
    /// default backend ID without invoking any provider methods under a lock.
    fn snapshot(&self) -> (Vec<RegisteredExternalBackend>, Option<String>) {
        match self {
            Self::Global => {
                let default_host_id = cpal::default_host().id();
                let default_backend_id = Some(cpal_backend_id(default_host_id));
                let mut providers: Vec<RegisteredExternalBackend> = cpal::ALL_HOSTS
                    .iter()
                    .map(|&host_id| {
                        (
                            cpal_backend_id(host_id),
                            Arc::new(CpalBackendProvider {
                                host_id,
                                is_default: host_id == default_host_id,
                            })
                                as Arc<dyn StandaloneAudioBackendProvider>,
                        )
                    })
                    .collect();
                #[cfg(target_os = "windows")]
                {
                    providers.push((
                        crate::wasapi_exclusive::WASAPI_EXCLUSIVE_BACKEND_ID.to_owned(),
                        Arc::new(crate::wasapi_exclusive::WasapiExclusiveBackendProvider::new())
                            as Arc<dyn StandaloneAudioBackendProvider>,
                    ));
                    if !providers.iter().any(|(id, _)| id == "asio") {
                        providers.push((
                            "asio".to_owned(),
                            Arc::new(UnavailableAsioBackendProvider)
                                as Arc<dyn StandaloneAudioBackendProvider>,
                        ));
                    }
                }
                let external = lock_unpoisoned(&EXTERNAL_BACKENDS).clone();
                for (ext_id, ext_provider) in external {
                    if let Some((_, slot)) = providers.iter_mut().find(|(id, _)| *id == ext_id) {
                        *slot = ext_provider;
                    } else {
                        providers.push((ext_id, ext_provider));
                    }
                }
                (providers, default_backend_id)
            }
            #[cfg(test)]
            Self::Isolated {
                providers,
                default_backend_id,
            } => (
                lock_unpoisoned(providers).clone(),
                default_backend_id.clone(),
            ),
        }
    }

    /// All backend entries in deterministic registration order.
    pub(crate) fn backend_entries(&self) -> Vec<AudioBackendEntry> {
        let (providers, _) = self.snapshot();
        providers.iter().map(|(_, p)| p.descriptor()).collect()
    }

    /// Look up a backend provider by case-insensitive ID or display name.
    /// `None` resolves the default backend.
    pub(crate) fn resolve(
        &self,
        backend_id: Option<&str>,
    ) -> Result<Arc<dyn StandaloneAudioBackendProvider>, String> {
        let (providers, default_backend_id) = self.snapshot();
        match backend_id {
            None => {
                if let Some(def_id) = &default_backend_id
                    && let Some(p) = find_provider_in(&providers, def_id)
                {
                    return Ok(p);
                }
                providers
                    .iter()
                    .find(|(_, p)| p.descriptor().is_default)
                    .or_else(|| providers.first())
                    .map(|(_, p)| Arc::clone(p))
                    .ok_or_else(|| "no audio backends are available".to_string())
            }
            Some(name) => find_provider_in(&providers, name).ok_or_else(|| {
                let names: Vec<String> = providers
                    .iter()
                    .map(|(_, p)| p.descriptor().display_name)
                    .collect();
                format!(
                    "unknown audio API '{name}'; available: {}",
                    names.join(", ")
                )
            }),
        }
    }

    /// Validate that `backend_id` names a known (compiled or registered)
    /// backend and normalize it to its canonical stable ID.
    pub(crate) fn validate_backend_id(
        &self,
        backend_id: Option<&str>,
    ) -> Result<Option<String>, String> {
        match backend_id {
            None => Ok(None),
            Some(name) => {
                let provider = self.resolve(Some(name))?;
                Ok(Some(provider.descriptor().id))
            }
        }
    }

    /// Build a complete [`AudioCatalog`] for `selected_backend` (`None`
    /// selects the default backend).
    ///
    /// If device enumeration fails for `selected_backend`, that backend's entry
    /// in [`AudioCatalog::backends`] is updated to
    /// [`AudioBackendAvailability::Unavailable`] carrying the exact failure
    /// reason rather than silently returning an empty `Available` catalog.
    pub(crate) fn inspect_catalog(&self, selected_backend: Option<&str>) -> AudioCatalog {
        let (providers, default_backend_id) = self.snapshot();
        let mut backends: Vec<AudioBackendEntry> =
            providers.iter().map(|(_, p)| p.descriptor()).collect();
        let resolved = match selected_backend {
            None => default_backend_id
                .as_deref()
                .and_then(|def_id| find_provider_in(&providers, def_id))
                .or_else(|| {
                    providers
                        .iter()
                        .zip(backends.iter())
                        .find(|(_, desc)| desc.is_default)
                        .or_else(|| providers.first().zip(backends.first()))
                        .map(|((_, p), _)| Arc::clone(p))
                }),
            Some(name) => find_provider_in(&providers, name),
        };
        let (selected_id, devices) = match resolved {
            Some(provider) => {
                let desc = provider.descriptor();
                let devices = if desc.availability.is_available() {
                    match provider.enumerate_devices() {
                        Ok(devices) => devices,
                        Err(reason) => {
                            if let Some(entry) = backends
                                .iter_mut()
                                .find(|b| b.id.eq_ignore_ascii_case(&desc.id))
                            {
                                entry.availability =
                                    AudioBackendAvailability::Unavailable { reason };
                            }
                            Vec::new()
                        }
                    }
                } else {
                    Vec::new()
                };
                (Some(desc.id), devices)
            }
            None => (selected_backend.map(str::to_owned), Vec::new()),
        };
        AudioCatalog {
            backends,
            selected_backend: selected_id,
            devices,
        }
    }
}

fn find_provider_in(
    providers: &[RegisteredExternalBackend],
    id_or_name: &str,
) -> Option<Arc<dyn StandaloneAudioBackendProvider>> {
    let needle = id_or_name.trim();
    let canonical = AudioApi::from_id(needle);
    providers
        .iter()
        .find(|(id, p)| {
            id.eq_ignore_ascii_case(needle)
                || id.eq_ignore_ascii_case(canonical.id())
                || p.descriptor().display_name.eq_ignore_ascii_case(needle)
        })
        .map(|(_, p)| Arc::clone(p))
}

/// Inspect all compiled/registered audio backends and enumerate devices for
/// `backend_id` (`None` selects the platform default backend).
///
/// Backend metadata is collected passively; enumerating devices for the
/// selected backend calls [`StandaloneAudioBackendProvider::enumerate_devices`].
/// Built-in `cpal` hosts (ALSA, JACK, WASAPI, `CoreAudio`) probe OS/audio-server
/// device APIs during enumeration without opening audio streams, whereas custom
/// [`StandaloneAudioBackendProvider`] implementations can provide purely
/// passive registry/metadata discovery without loading driver DLLs. Use
/// [`list_audio_backends`] when only passive backend metadata is needed.
#[must_use]
pub fn inspect_audio_catalog(backend_id: Option<&str>) -> AudioCatalog {
    BackendRegistry::global().inspect_catalog(backend_id)
}

/// Passively list all compiled and registered audio backends with their
/// availability status and duplex characteristics.
///
/// Guarantees zero driver DLL loading and zero audio/PCM handle probing.
#[must_use]
pub fn list_audio_backends() -> Vec<AudioBackendEntry> {
    BackendRegistry::global().backend_entries()
}

/// Open the native driver/hardware control panel for `device_id` on
/// `backend_id`, if supported by that backend.
///
/// # Errors
/// Returns an error if `backend_id` is unknown or does not expose a control
/// panel for `device_id`.
pub fn open_device_control_panel(backend_id: &str, device_id: &str) -> Result<(), String> {
    let provider = BackendRegistry::global().resolve(Some(backend_id))?;
    provider.open_control_panel(device_id)
}

// ---------------------------------------------------------------------------
// Honest ASIO availability placeholder (Windows, overridden by external ASIO)
// ---------------------------------------------------------------------------

#[cfg(any(target_os = "windows", test))]
pub(crate) const ASIO_UNAVAILABLE_REASON: &str =
    "ASIO is unavailable unless an external ASIO backend provider is registered";

/// Built-in Windows placeholder that reports ASIO honestly as
/// [`AudioBackendAvailability::Unavailable`] without shipping or loading any
/// third-party ASIO SDK. Downstream binaries that register a real `"asio"`
/// provider via [`register_audio_backend`] replace this entry in place.
#[cfg(any(target_os = "windows", test))]
pub(crate) struct UnavailableAsioBackendProvider;

#[cfg(any(target_os = "windows", test))]
impl StandaloneAudioBackendProvider for UnavailableAsioBackendProvider {
    fn descriptor(&self) -> AudioBackendEntry {
        AudioBackendEntry {
            api: AudioApi::Custom("asio".to_owned()),
            id: "asio".to_owned(),
            display_name: "ASIO".to_owned(),
            availability: AudioBackendAvailability::Unavailable {
                reason: ASIO_UNAVAILABLE_REASON.to_owned(),
            },
            coupled_duplex: true,
            is_default: false,
            fixed_clock: false,
        }
    }

    fn api_static_name(&self) -> &'static str {
        "ASIO"
    }

    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String> {
        Err(ASIO_UNAVAILABLE_REASON.to_owned())
    }

    fn probe_output_config(
        &self,
        _req: &BackendStreamRequest,
    ) -> Result<NegotiatedStreamConfig, String> {
        Err(ASIO_UNAVAILABLE_REASON.to_owned())
    }

    fn open_output_stream(
        &self,
        _req: &BackendStreamRequest,
        _build_callback: StandaloneCallbackFactory<'_>,
    ) -> Result<Box<dyn StandaloneAudioStream>, String> {
        Err(ASIO_UNAVAILABLE_REASON.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Built-in cpal backend provider
// ---------------------------------------------------------------------------

pub(crate) fn cpal_api_name(id: cpal::HostId) -> &'static str {
    let name = id.name();
    if name.eq_ignore_ascii_case("jack") {
        "JACK"
    } else {
        name
    }
}

fn cpal_backend_id(id: cpal::HostId) -> String {
    AudioApi::from_id(id.name()).id().to_owned()
}

fn cpal_coupled_duplex(id: cpal::HostId) -> bool {
    id.name().eq_ignore_ascii_case("asio")
}

fn cpal_fixed_clock(id: cpal::HostId) -> bool {
    id.name().eq_ignore_ascii_case("jack")
}

struct CpalBackendProvider {
    host_id: cpal::HostId,
    is_default: bool,
}

struct CpalStreamHandle {
    stream: cpal::Stream,
    negotiated: NegotiatedStreamConfig,
}

impl StandaloneAudioStream for CpalStreamHandle {
    fn start(&mut self) -> Result<(), String> {
        self.stream
            .play()
            .map_err(|e| format!("could not start the audio stream: {e}"))
    }

    fn negotiated(&self) -> NegotiatedStreamConfig {
        self.negotiated.clone()
    }
}

impl StandaloneAudioBackendProvider for CpalBackendProvider {
    fn descriptor(&self) -> AudioBackendEntry {
        let display = cpal_api_name(self.host_id);
        let api = AudioApi::from_id(display);
        let available = cpal::available_hosts().contains(&self.host_id);
        let availability = if available {
            AudioBackendAvailability::Available
        } else {
            AudioBackendAvailability::Unavailable {
                reason: format!("{display} audio backend is unavailable"),
            }
        };
        AudioBackendEntry {
            id: api.id().to_owned(),
            api,
            display_name: display.to_owned(),
            availability,
            coupled_duplex: cpal_coupled_duplex(self.host_id),
            is_default: self.is_default,
            fixed_clock: cpal_fixed_clock(self.host_id),
        }
    }

    fn api_static_name(&self) -> &'static str {
        cpal_api_name(self.host_id)
    }

    fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String> {
        let host = cpal::host_from_id(self.host_id)
            .map_err(|e| format!("audio API {} is unavailable: {e}", self.host_id.name()))?;
        enumerate_cpal_devices(&host)
    }

    fn probe_output_config(
        &self,
        req: &BackendStreamRequest,
    ) -> Result<NegotiatedStreamConfig, String> {
        let host = cpal::host_from_id(self.host_id)
            .map_err(|e| format!("audio API {} is unavailable: {e}", self.host_id.name()))?;
        let (device, supported, config) = resolve_cpal_output(&host, req)?;
        Ok(cpal_negotiated_config(&device, &supported, &config))
    }

    fn open_output_stream(
        &self,
        req: &BackendStreamRequest,
        build_callback: StandaloneCallbackFactory<'_>,
    ) -> Result<Box<dyn StandaloneAudioStream>, String> {
        let host = cpal::host_from_id(self.host_id)
            .map_err(|e| format!("audio API {} is unavailable: {e}", self.host_id.name()))?;
        let (device, supported, config) = resolve_cpal_output(&host, req)?;
        if supported.sample_format() != cpal::SampleFormat::F32 {
            return Err(format!(
                "audio output format {:?} is not supported \
                 (moose standalone handles f32 only)",
                supported.sample_format()
            ));
        }
        let negotiated = cpal_negotiated_config(&device, &supported, &config);
        let mut callback = build_callback(&negotiated)?;
        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    callback.render(None, 0, data);
                },
                |err| moose_core::log_line!("Audio error: {err}"),
                None,
            )
            .map_err(|e| format!("could not build the output stream: {e}"))?;
        Ok(Box::new(CpalStreamHandle { stream, negotiated }))
    }

    fn open_input_stream(
        &self,
        device_sel: Option<&str>,
        channels: usize,
        sample_rate: u32,
        mut callback: StandaloneInputCallback,
    ) -> Result<OpenedInputStream, String> {
        let host = cpal::host_from_id(self.host_id)
            .map_err(|e| format!("audio API {} is unavailable: {e}", self.host_id.name()))?;
        let device = resolve_cpal_device(&host, device_sel, false)?;
        let input_config = resolve_cpal_input_config(&device, channels, sample_rate);
        let resolved_name = cpal_device_name(&device);
        let in_channels = input_config.channels;
        let in_stride = usize::from(in_channels);
        let stream = device
            .build_input_stream(
                &input_config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    callback.capture(data, in_stride);
                },
                |err| moose_core::log_line!("Input error: {err}"),
                None,
            )
            .map_err(|e| format!("could not build the input stream: {e}"))?;
        let negotiated = NegotiatedStreamConfig {
            output_device: None,
            input_device: resolved_name.clone(),
            effective_sample_rate: input_config.sample_rate,
            // `cpal::BufferSize::Fixed(n)` is a request hint (e.g. ALSA
            // `set_period_size_near`), not a confirmed runtime period.
            effective_buffer_frames: None,
            frame_bound: 0,
            frame_bound_provenance:
                moose_core::plugin::PreparationFrameBound::UnprovenDeviceFallback,
            output_channels: 0,
            input_channels: Some(in_channels),
            hardware_latency_frames: None,
        };
        Ok(OpenedInputStream {
            stream: Box::new(CpalStreamHandle { stream, negotiated }),
            channels: in_channels,
            device_name: resolved_name,
        })
    }
}

pub(crate) fn cpal_device_name(device: &cpal::Device) -> Option<String> {
    device.description().map(|d| d.name().to_string()).ok()
}

fn cpal_device_id(device: &cpal::Device, fallback_name: &str) -> String {
    device
        .id()
        .map_or_else(|_| fallback_name.to_owned(), |id| id.to_string())
}

fn cpal_negotiated_config(
    device: &cpal::Device,
    supported: &cpal::SupportedStreamConfig,
    config: &cpal::StreamConfig,
) -> NegotiatedStreamConfig {
    let (frame_bound, frame_bound_provenance) =
        crate::audio::preparation_buffer_geometry(config.buffer_size, supported.buffer_size());
    NegotiatedStreamConfig {
        output_device: cpal_device_name(device),
        input_device: None,
        effective_sample_rate: config.sample_rate,
        // CPAL does not expose the post-open negotiated period size (ALSA
        // rounds via `set_period_size_near`, CoreAudio/WASAPI may ignore or
        // adapt fixed hints). Leave `None` until live callbacks report the
        // actual observed period via `measured_period_frames`.
        effective_buffer_frames: None,
        frame_bound,
        frame_bound_provenance,
        output_channels: config.channels,
        input_channels: None,
        hardware_latency_frames: None,
    }
}

/// Extract honest sample-rate, channel-count, and buffer-frame capabilities
/// from a list of `cpal::SupportedStreamConfigRange` values and optional
/// default config. Never fabricates hardcoded placeholder rates or periods,
/// and preserves disjoint buffer-frame ranges rather than merging across gaps.
pub(crate) fn collect_rate_period_support(
    ranges: &[cpal::SupportedStreamConfigRange],
    default_cfg: Option<&cpal::SupportedStreamConfig>,
) -> (u16, AudioRatePeriodSupport) {
    let mut max_channels = default_cfg.map_or(0, cpal::SupportedStreamConfig::channels);
    let mut raw_rate_ranges: Vec<SampleRateRange> = Vec::new();
    let mut discrete_rates: Vec<u32> = Vec::new();
    let mut raw_buf_ranges: Vec<BufferFrameRange> = Vec::new();

    for r in ranges {
        max_channels = max_channels.max(r.channels());
        let min_hz = r.min_sample_rate();
        let max_hz = r.max_sample_rate();
        if min_hz > 0 && max_hz >= min_hz && max_hz <= MAX_SAMPLE_RATE {
            raw_rate_ranges.push(SampleRateRange { min_hz, max_hz });
            if min_hz == max_hz {
                discrete_rates.push(min_hz);
            }
        }
        if let cpal::SupportedBufferSize::Range { min, max } = *r.buffer_size()
            && min >= 1
            && max >= min
            && max <= MAX_BUFFER_FRAMES
        {
            raw_buf_ranges.push(BufferFrameRange {
                min_frames: min,
                max_frames: max,
                granularity: None,
            });
        }
    }

    let default_sample_rate = default_cfg.map(cpal::SupportedStreamConfig::sample_rate);
    if let Some(def_cfg) = default_cfg
        && let cpal::SupportedBufferSize::Range { min, max } = *def_cfg.buffer_size()
        && min >= 1
        && max >= min
        && max <= MAX_BUFFER_FRAMES
    {
        raw_buf_ranges.push(BufferFrameRange {
            min_frames: min,
            max_frames: max,
            granularity: None,
        });
    }

    // Deduplicate and merge overlapping sample-rate ranges.
    raw_rate_ranges.sort_by_key(|r| (r.min_hz, r.max_hz));
    let mut sample_rate_ranges: Vec<SampleRateRange> = Vec::new();
    for r in raw_rate_ranges {
        if let Some(last) = sample_rate_ranges.last_mut()
            && r.min_hz <= last.max_hz.saturating_add(1)
        {
            last.max_hz = last.max_hz.max(r.max_hz);
        } else {
            sample_rate_ranges.push(r);
        }
    }

    let mut supported_sample_rates: Vec<u32> = discrete_rates;
    for &std_rate in STANDARD_SAMPLE_RATES {
        if sample_rate_ranges.iter().any(|r| r.contains(std_rate)) {
            supported_sample_rates.push(std_rate);
        }
    }
    if let Some(def_sr) = default_sample_rate
        && def_sr > 0
    {
        supported_sample_rates.push(def_sr);
    }
    supported_sample_rates.sort_unstable();
    supported_sample_rates.dedup();

    // Merge ONLY overlapping or contiguous buffer-frame ranges; keep disjoint
    // ranges separate so unsupported values in between are never advertised.
    raw_buf_ranges.sort_by_key(|r| (r.min_frames, r.max_frames));
    let mut buffer_frame_ranges: Vec<BufferFrameRange> = Vec::new();
    for r in raw_buf_ranges {
        if let Some(last) = buffer_frame_ranges.last_mut()
            && last.granularity == r.granularity
            && r.min_frames <= last.max_frames.saturating_add(1)
        {
            last.max_frames = last.max_frames.max(r.max_frames);
        } else {
            buffer_frame_ranges.push(r);
        }
    }

    let buffer_frame_range = (buffer_frame_ranges.len() == 1).then(|| buffer_frame_ranges[0]);

    let mut supported_buffer_frames: Vec<u32> = Vec::new();
    if !buffer_frame_ranges.is_empty() {
        for &frames in STANDARD_BUFFER_FRAMES {
            if buffer_frame_ranges.iter().any(|r| r.contains(frames)) {
                supported_buffer_frames.push(frames);
            }
        }
        for range in &buffer_frame_ranges {
            if range.min_frames == range.max_frames {
                supported_buffer_frames.push(range.min_frames);
            }
        }
        supported_buffer_frames.sort_unstable();
        supported_buffer_frames.dedup();
    }

    (
        max_channels,
        AudioRatePeriodSupport {
            supported_sample_rates,
            sample_rate_ranges,
            default_sample_rate,
            buffer_frame_range,
            buffer_frame_ranges,
            supported_buffer_frames,
            default_buffer_frames: None,
        },
    )
}

fn enumerate_cpal_devices(host: &cpal::Host) -> Result<Vec<AudioDeviceEntry>, String> {
    let outputs_res = host.output_devices();
    let inputs_res = host.input_devices();
    let (outputs, inputs) = match (outputs_res, inputs_res) {
        (Ok(o), Ok(i)) => (o, i),
        (Err(e_out), Err(e_in)) => {
            return Err(format!(
                "failed to enumerate audio devices (output: {e_out}; input: {e_in})"
            ));
        }
        (Err(e_out), Ok(_)) => {
            return Err(format!("failed to enumerate output devices: {e_out}"));
        }
        (Ok(_), Err(e_in)) => {
            return Err(format!("failed to enumerate input devices: {e_in}"));
        }
    };

    let default_out_id = host.default_output_device().and_then(|d| {
        let name = cpal_device_name(&d)?;
        Some(cpal_device_id(&d, &name))
    });
    let default_in_id = host.default_input_device().and_then(|d| {
        let name = cpal_device_name(&d)?;
        Some(cpal_device_id(&d, &name))
    });
    // Built-in `cpal` hosts do not expose a native driver control panel hook.
    let has_control_panel = false;

    // Preserve deterministic order keyed by device ID; merge only when input
    // and output report the exact same backend device ID.
    let mut entries: Vec<AudioDeviceEntry> = Vec::new();
    let mut index_by_id: BTreeMap<String, usize> = BTreeMap::new();

    for dev in outputs {
        let Some(name) = cpal_device_name(&dev) else {
            continue;
        };
        let id = cpal_device_id(&dev, &name);
        let default_cfg = dev.default_output_config().ok();
        let ranges: Vec<_> = dev
            .supported_output_configs()
            .map(Iterator::collect)
            .unwrap_or_default();
        let (out_ch, out_support) = collect_rate_period_support(&ranges, default_cfg.as_ref());
        let is_default_output = default_out_id.as_deref() == Some(id.as_str());

        if let Some(&idx) = index_by_id.get(&id) {
            let existing = &mut entries[idx];
            existing.output_channels = existing.output_channels.max(out_ch);
            existing.is_default_output |= is_default_output;
            existing.support = out_support.clone();
            existing.output_support = Some(out_support);
            if existing.directions == AudioDeviceDirections::Input {
                existing.directions = AudioDeviceDirections::Duplex;
            }
        } else {
            let idx = entries.len();
            index_by_id.insert(id.clone(), idx);
            entries.push(AudioDeviceEntry {
                id,
                name,
                directions: AudioDeviceDirections::Output,
                input_channels: 0,
                output_channels: out_ch,
                input_support: None,
                output_support: Some(out_support.clone()),
                support: out_support,
                is_default_input: false,
                is_default_output,
                has_control_panel,
            });
        }
    }

    for dev in inputs {
        let Some(name) = cpal_device_name(&dev) else {
            continue;
        };
        let id = cpal_device_id(&dev, &name);
        let default_cfg = dev.default_input_config().ok();
        let ranges: Vec<_> = dev
            .supported_input_configs()
            .map(Iterator::collect)
            .unwrap_or_default();
        let (in_ch, in_support) = collect_rate_period_support(&ranges, default_cfg.as_ref());
        let is_default_input = default_in_id.as_deref() == Some(id.as_str());

        if let Some(&idx) = index_by_id.get(&id) {
            let existing = &mut entries[idx];
            existing.input_channels = existing.input_channels.max(in_ch);
            existing.is_default_input |= is_default_input;
            existing.input_support = Some(in_support);
            if existing.directions == AudioDeviceDirections::Output {
                existing.directions = AudioDeviceDirections::Duplex;
            }
        } else {
            let idx = entries.len();
            index_by_id.insert(id.clone(), idx);
            entries.push(AudioDeviceEntry {
                id,
                name,
                directions: AudioDeviceDirections::Input,
                input_channels: in_ch,
                output_channels: 0,
                input_support: Some(in_support.clone()),
                output_support: None,
                support: in_support,
                is_default_input,
                is_default_output: false,
                has_control_panel,
            });
        }
    }

    Ok(entries)
}

fn resolve_cpal_device(
    host: &cpal::Host,
    selector: Option<&str>,
    output: bool,
) -> Result<cpal::Device, String> {
    let kind = if output { "output" } else { "input" };
    match selector {
        Some(sel) => find_cpal_device(host, sel, output).ok_or_else(|| {
            format!(
                "no {kind} device matching '{sel}' on {}. \
                 Run with --list-devices to see available devices.",
                host.id().name()
            )
        }),
        None => if output {
            host.default_output_device()
        } else {
            host.default_input_device()
        }
        .ok_or_else(|| format!("no default {kind} device on {}", host.id().name())),
    }
}

fn find_cpal_device(host: &cpal::Host, selector: &str, output: bool) -> Option<cpal::Device> {
    let devices: Vec<cpal::Device> = if output {
        host.output_devices().ok()?.collect()
    } else {
        host.input_devices().ok()?.collect()
    };
    // Prefer exact stable device ID match, then exact case-insensitive name,
    // then legacy case-insensitive substring match.
    if let Some(pos) = devices
        .iter()
        .position(|d| d.id().is_ok_and(|id| id.to_string() == selector))
    {
        return devices.into_iter().nth(pos);
    }
    if let Some(pos) = devices
        .iter()
        .position(|d| cpal_device_name(d).is_some_and(|n| n.eq_ignore_ascii_case(selector)))
    {
        return devices.into_iter().nth(pos);
    }
    let lower = selector.to_lowercase();
    devices
        .into_iter()
        .find(|d| cpal_device_name(d).is_some_and(|n| n.to_lowercase().contains(&lower)))
}

fn device_supports_output_channels(device: &cpal::Device, ch: u16) -> bool {
    device
        .supported_output_configs()
        .is_ok_and(|mut r| r.any(|c| c.channels() == ch))
}

fn resolve_cpal_output(
    host: &cpal::Host,
    req: &BackendStreamRequest,
) -> Result<
    (
        cpal::Device,
        cpal::SupportedStreamConfig,
        cpal::StreamConfig,
    ),
    String,
> {
    let device = resolve_cpal_device(host, req.output_device.as_deref(), true)?;
    let supported = device
        .default_output_config()
        .map_err(|e| format!("could not query the output device's default config: {e}"))?;
    let mut channels = supported.channels();
    if let Some(desired) = req.desired_output_channels.filter(|&c| c > 0)
        && desired != channels
    {
        if device_supports_output_channels(&device, desired) {
            channels = desired;
        } else {
            moose_core::log_line!(
                "bus-layout: device doesn't offer {desired} output channels; \
                 keeping the {channels}-channel device stream and mapping \
                 the plugin's output onto it"
            );
        }
    }
    let sample_rate = match req.sample_rate {
        None => supported.sample_rate(),
        Some(sr) => {
            let is_supported = device.supported_output_configs().is_ok_and(|mut ranges| {
                ranges.any(|r| r.min_sample_rate() <= sr && r.max_sample_rate() >= sr)
            });
            if !is_supported {
                return Err(format!("the output device does not support {sr} Hz"));
            }
            sr
        }
    };
    let config = cpal::StreamConfig {
        channels,
        sample_rate,
        buffer_size: req
            .buffer_frames
            .map_or(cpal::BufferSize::Default, cpal::BufferSize::Fixed),
    };
    Ok((device, supported, config))
}

fn resolve_cpal_input_config(
    device: &cpal::Device,
    channels: usize,
    sample_rate: u32,
) -> cpal::StreamConfig {
    let ideal = cpal::StreamConfig {
        channels: u16::try_from(channels).unwrap_or(u16::MAX),
        sample_rate,
        buffer_size: cpal::BufferSize::Default,
    };
    let counts: Vec<u16> = device
        .supported_input_configs()
        .map(|r| {
            r.filter(|c| c.min_sample_rate() <= sample_rate && c.max_sample_rate() >= sample_rate)
                .map(|c| c.channels())
                .collect()
        })
        .unwrap_or_default();
    if let Some(channels) = crate::audio::capture_channels(&counts, ideal.channels) {
        return cpal::StreamConfig { channels, ..ideal };
    }
    match device.default_input_config() {
        Ok(def) => {
            moose_core::log_line!(
                "mic: device can't open {} ch @ {} Hz; using its default {} ch @ {} Hz",
                ideal.channels,
                ideal.sample_rate,
                def.channels(),
                def.sample_rate(),
            );
            def.config()
        }
        Err(_) => ideal,
    }
}
