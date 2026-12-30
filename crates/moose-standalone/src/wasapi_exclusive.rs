//! Native Windows WASAPI Exclusive standalone audio backend.
//!
//! Structured in two clean layers:
//! 1. **Cross-platform pure-Rust core** (compiled and tested on all OSes):
//!    - Format priority & `WAVEFORMATEXTENSIBLE` / `WAVEFORMATEX` serialization
//!      and parsing (`IEEE_FLOAT 32-bit`, `PCM 32-bit`, `PCM 24-in-32`,
//!      `PCM 24-bit packed`, `PCM 16-bit`).
//!    - `frames <-> REFERENCE_TIME` (100 ns) conversion, clamping, and exact
//!      `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED` aligned-duration recomputation
//!      (`ceil(frames * 10_000_000 / sample_rate)`) with fresh `IAudioClient`
//!      re-activation.
//!    - Zero-allocation, RT-safe sample conversion kernels between native
//!      hardware buffers and interleaved `f32` plugin buffers, preserving
//!      full-width capture and Direct trailing-channel zero-fill for CV safety.
//!    - Explicit, user-actionable Windows `HRESULT` diagnostics.
//! 2. **Windows COM / Win32 implementation** (`#[cfg(target_os = "windows")]`):
//!    - Passive endpoint discovery via `IMMDeviceEnumerator`, `IsFormatSupported`,
//!      and `GetDevicePeriod` (never calling `IAudioClient::Initialize` during
//!      enumeration).
//!    - Event-driven exclusive render and capture streams on dedicated MTA RT
//!      worker threads elevated via MMCSS (`AvSetMmThreadCharacteristicsW("Pro Audio")`),
//!      waiting via `WaitForMultipleObjects([stop_event, buffer_event])` with
//!      zero allocations, zero locks, and zero logging on the RT hot path.

#![cfg_attr(
    not(target_os = "windows"),
    allow(
        dead_code,
        reason = "pure-Rust WASAPI Exclusive negotiation, timing, and conversion kernels are compiled and unit-tested on all platforms"
    )
)]

use crate::audio::{MAX_BUFFER_FRAMES, MAX_SAMPLE_RATE};
use crate::backend::{
    AudioRatePeriodSupport, BufferFrameRange, STANDARD_BUFFER_FRAMES, STANDARD_SAMPLE_RATES,
};

/// Stable lowercase backend identifier for native Windows WASAPI Exclusive.
pub(crate) const WASAPI_EXCLUSIVE_BACKEND_ID: &str = "wasapi-exclusive";

/// Human-readable display name for native Windows WASAPI Exclusive.
pub(crate) const WASAPI_EXCLUSIVE_DISPLAY_NAME: &str = "WASAPI (Exclusive)";

/// Number of 100-nanosecond `REFERENCE_TIME` ticks per second.
pub(crate) const HNS_PER_SECOND: u64 = 10_000_000;

/// Upper safety bound on exclusive-mode buffer duration (200 ms in 100 ns units).
pub(crate) const MAX_EXCLUSIVE_PERIOD_HNS: i64 = 2_000_000;

// ---------------------------------------------------------------------------
// WAVEFORMATEX / WAVEFORMATEXTENSIBLE constants
// ---------------------------------------------------------------------------

const WAVE_FORMAT_TAG_PCM: u16 = 0x0001;
const WAVE_FORMAT_TAG_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_TAG_EXTENSIBLE: u16 = 0xFFFE;

const WAVEFORMATEX_SIZE: usize = 18;
const WAVEFORMATEXTENSIBLE_SIZE: usize = 40;
const WAVEFORMATEXTENSIBLE_CB_SIZE: u16 = 22;

/// `KSDATAFORMAT_SUBTYPE_PCM` (`00000001-0000-0010-8000-00aa00389b71`) in Win32
/// little-endian `GUID` byte order.
const SUBTYPE_PCM_GUID_BYTES: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`00000003-0000-0010-8000-00aa00389b71`)
/// in Win32 little-endian `GUID` byte order.
const SUBTYPE_IEEE_FLOAT_GUID_BYTES: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

// Speaker position bitmasks matching Win32 `ksmedia.h`.
const SPEAKER_FRONT_LEFT: u32 = 0x0000_0001;
const SPEAKER_FRONT_RIGHT: u32 = 0x0000_0002;
const SPEAKER_FRONT_CENTER: u32 = 0x0000_0004;
const SPEAKER_LOW_FREQUENCY: u32 = 0x0000_0008;
const SPEAKER_BACK_LEFT: u32 = 0x0000_0010;
const SPEAKER_BACK_RIGHT: u32 = 0x0000_0020;
const SPEAKER_SIDE_LEFT: u32 = 0x0000_0200;
const SPEAKER_SIDE_RIGHT: u32 = 0x0000_0400;

// ---------------------------------------------------------------------------
// Cross-platform WASAPI HRESULT constants & user-actionable diagnostics
// ---------------------------------------------------------------------------

pub(crate) const HR_AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_BUFFER_TOO_LARGE: i32 = 0x8889_0006_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_UNSUPPORTED_FORMAT: i32 = 0x8889_0008_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_DEVICE_IN_USE: i32 = 0x8889_000A_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: i32 = 0x8889_000E_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED: i32 = 0x8889_000F_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_SERVICE_NOT_RUNNING: i32 = 0x8889_0010_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL: i32 = 0x8889_0013_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_BUFFER_SIZE_ERROR: i32 = 0x8889_0016_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_BUFFER_ERROR: i32 = 0x8889_0018_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED: i32 = 0x8889_0019_u32.cast_signed();
pub(crate) const HR_AUDCLNT_E_INVALID_DEVICE_PERIOD: i32 = 0x8889_0020_u32.cast_signed();
pub(crate) const HR_AUDCLNT_S_BUFFER_EMPTY: i32 = 0x0889_0001_u32.cast_signed();
pub(crate) const HR_E_ACCESSDENIED: i32 = 0x8007_0005_u32.cast_signed();
pub(crate) const HR_E_NOTFOUND: i32 = 0x8007_0490_u32.cast_signed();

/// Disposition for a WASAPI Exclusive `GetBuffer` call on the RT audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BufferAcquireAction {
    /// Buffer acquired cleanly; process audio and release.
    Process,
    /// Transient condition (`AUDCLNT_E_BUFFER_ERROR`, `AUDCLNT_E_BUFFER_TOO_LARGE`,
    /// or `AUDCLNT_S_BUFFER_EMPTY`): skip this pass and wait for the next buffer
    /// event without tearing down the stream.
    RetryNextEvent,
    /// Fatal error (`AUDCLNT_E_DEVICE_INVALIDATED`, null render pointer on
    /// success, or another unrecoverable negative `HRESULT`): terminate the
    /// stream loop cleanly.
    Terminate,
}

/// Classify the `HRESULT` (and returned pointer nullability) from
/// `IAudioRenderClient::GetBuffer` in event-driven WASAPI Exclusive mode.
///
/// Per Microsoft's `IAudioRenderClient::GetBuffer` documentation,
/// `AUDCLNT_E_BUFFER_ERROR` and spurious `AUDCLNT_E_BUFFER_TOO_LARGE` wakes are
/// transient and must skip to the next buffer event rather than killing the
/// stream.
#[must_use]
pub(crate) const fn classify_render_get_buffer(hr: i32, ptr_is_null: bool) -> BufferAcquireAction {
    if hr == HR_AUDCLNT_E_BUFFER_ERROR || hr == HR_AUDCLNT_E_BUFFER_TOO_LARGE {
        BufferAcquireAction::RetryNextEvent
    } else if hr < 0 || ptr_is_null {
        BufferAcquireAction::Terminate
    } else {
        BufferAcquireAction::Process
    }
}

/// Classify the `HRESULT` from `IAudioCaptureClient::GetBuffer` in event-driven
/// WASAPI Exclusive mode.
///
/// Per Microsoft's `IAudioCaptureClient::GetBuffer` documentation, both
/// `AUDCLNT_S_BUFFER_EMPTY` and `AUDCLNT_E_BUFFER_ERROR` are transient and
/// must wait for the next buffer event rather than terminating capture.
#[must_use]
pub(crate) const fn classify_capture_get_buffer(hr: i32) -> BufferAcquireAction {
    if hr == HR_AUDCLNT_S_BUFFER_EMPTY || hr == HR_AUDCLNT_E_BUFFER_ERROR {
        BufferAcquireAction::RetryNextEvent
    } else if hr < 0 {
        BufferAcquireAction::Terminate
    } else {
        BufferAcquireAction::Process
    }
}

/// Map a Windows `HRESULT` from a WASAPI Exclusive operation into an explicit,
/// user-actionable diagnostic message preserving the exact symbolic code and
/// hexadecimal value.
#[must_use]
pub(crate) fn map_wasapi_hresult(hr: i32, context: &str) -> String {
    let hex = hr.cast_unsigned();
    match hr {
        HR_AUDCLNT_E_DEVICE_IN_USE => format!(
            "{context}: audio device is currently in exclusive use by another application; \
             close the other audio application or switch to WASAPI Shared \
             (AUDCLNT_E_DEVICE_IN_USE, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => format!(
            "{context}: exclusive mode is disabled for this audio device; enable \
             'Allow applications to take exclusive control of this device' in Windows \
             Sound Settings -> Device Properties -> Advanced \
             (AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_UNSUPPORTED_FORMAT => format!(
            "{context}: the audio device does not support the requested sample rate, \
             channel count, or sample format in WASAPI Exclusive mode \
             (AUDCLNT_E_UNSUPPORTED_FORMAT, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_DEVICE_INVALIDATED => format!(
            "{context}: the audio device was disconnected, disabled, or reconfigured \
             (AUDCLNT_E_DEVICE_INVALIDATED, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED => format!(
            "{context}: Windows could not create an exclusive audio endpoint for this device; \
             check device connection, driver status, and exclusive-mode permissions \
             (AUDCLNT_E_ENDPOINT_CREATE_FAILED, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => format!(
            "{context}: requested buffer duration is not aligned to the hardware DMA boundary \
             (AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_BUFFER_SIZE_ERROR => format!(
            "{context}: requested exclusive buffer duration is outside the range supported by \
             this audio driver (AUDCLNT_E_BUFFER_SIZE_ERROR, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL => format!(
            "{context}: event-driven WASAPI Exclusive requires equal buffer duration and \
             periodicity (AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_INVALID_DEVICE_PERIOD => format!(
            "{context}: requested device period is below the hardware minimum period \
             (AUDCLNT_E_INVALID_DEVICE_PERIOD, 0x{hex:08X})"
        ),
        HR_AUDCLNT_E_SERVICE_NOT_RUNNING => format!(
            "{context}: the Windows Audio service is not running \
             (AUDCLNT_E_SERVICE_NOT_RUNNING, 0x{hex:08X})"
        ),
        HR_E_ACCESSDENIED => format!(
            "{context}: Windows denied access to the audio device; check microphone or audio \
             privacy permissions (E_ACCESSDENIED, 0x{hex:08X})"
        ),
        HR_E_NOTFOUND => format!(
            "{context}: no matching active Windows audio endpoint was found \
             (E_NOTFOUND, 0x{hex:08X})"
        ),
        _ => format!("{context}: Windows WASAPI error (HRESULT 0x{hex:08X})"),
    }
}

// ---------------------------------------------------------------------------
// Hardware sample format priority & WAVEFORMATEXTENSIBLE builder/parser
// ---------------------------------------------------------------------------

/// Native hardware sample formats negotiated for WASAPI Exclusive streams,
/// ordered from highest to lowest quality in [`Self::PRIORITY`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WasapiSampleFormat {
    /// 32-bit IEEE 754 floating-point (`KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`).
    F32,
    /// 32-bit signed integer PCM (`KSDATAFORMAT_SUBTYPE_PCM`, 32 valid bits).
    I32,
    /// 24-bit signed integer PCM left-justified inside a 32-bit container
    /// (`wBitsPerSample = 32`, `wValidBitsPerSample = 24`, low 8 bits zero).
    I24In32,
    /// 24-bit signed integer PCM packed into 3 little-endian bytes per sample.
    I24Packed,
    /// 16-bit signed integer PCM (`wBitsPerSample = 16`).
    I16,
}

impl WasapiSampleFormat {
    /// Strict descending negotiation priority for WASAPI Exclusive streams.
    pub(crate) const PRIORITY: [Self; 5] = [
        Self::F32,
        Self::I32,
        Self::I24In32,
        Self::I24Packed,
        Self::I16,
    ];

    /// Container bit width (`wBitsPerSample`).
    #[must_use]
    pub(crate) const fn container_bits(self) -> u16 {
        match self {
            Self::F32 | Self::I32 | Self::I24In32 => 32,
            Self::I24Packed => 24,
            Self::I16 => 16,
        }
    }

    /// Significant bits per sample (`wValidBitsPerSample`).
    #[must_use]
    pub(crate) const fn valid_bits(self) -> u16 {
        match self {
            Self::F32 | Self::I32 => 32,
            Self::I24In32 | Self::I24Packed => 24,
            Self::I16 => 16,
        }
    }

    /// Container byte width per sample.
    #[must_use]
    pub(crate) const fn bytes_per_sample(self) -> usize {
        match self {
            Self::F32 | Self::I32 | Self::I24In32 => 4,
            Self::I24Packed => 3,
            Self::I16 => 2,
        }
    }

    /// `true` for IEEE floating-point formats; `false` for integer PCM.
    #[must_use]
    pub(crate) const fn is_float(self) -> bool {
        matches!(self, Self::F32)
    }

    /// Little-endian 16-byte `SubFormat` GUID for `WAVEFORMATEXTENSIBLE`.
    #[must_use]
    pub(crate) const fn subformat_guid_bytes(self) -> [u8; 16] {
        if self.is_float() {
            SUBTYPE_IEEE_FLOAT_GUID_BYTES
        } else {
            SUBTYPE_PCM_GUID_BYTES
        }
    }
}

/// Wire layout of a serialized `WAVEFORMATEX` / `WAVEFORMATEXTENSIBLE` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WaveFormatLayout {
    /// 40-byte `WAVEFORMATEXTENSIBLE` (`wFormatTag = 0xFFFE`, `cbSize = 22`).
    Extensible,
    /// 18-byte plain `WAVEFORMATEX` (`wFormatTag = PCM` or `IEEE_FLOAT`, `cbSize = 0`).
    Plain,
}

/// Cross-platform descriptor of a WASAPI stream format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct WaveFormatSpec {
    pub(crate) channels: u16,
    pub(crate) sample_rate: u32,
    pub(crate) sample_format: WasapiSampleFormat,
    pub(crate) channel_mask: u32,
    pub(crate) layout: WaveFormatLayout,
}

/// Fixed-size stack buffer holding a serialized `WAVEFORMATEX` (18 bytes) or
/// `WAVEFORMATEXTENSIBLE` (40 bytes) in exact Windows ABI layout.
#[repr(C, align(4))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WaveFormatBytes {
    bytes: [u8; WAVEFORMATEXTENSIBLE_SIZE],
    len: usize,
}

impl WaveFormatBytes {
    /// Active serialized header bytes (`18` for plain, `40` for extensible).
    #[must_use]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// Standard Windows `dwChannelMask` for `channels`.
///
/// Uses canonical speaker geometry for mono, stereo, quad, 5.1, and 7.1, and
/// returns `0` (`KSAUDIO_SPEAKER_DIRECTOUT`) for arbitrary multi-channel
/// studio interfaces where channels are unmapped direct outputs.
#[must_use]
pub(crate) const fn default_channel_mask(channels: u16) -> u32 {
    match channels {
        1 => SPEAKER_FRONT_CENTER,
        2 => SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        4 => SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT | SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT,
        6 => {
            SPEAKER_FRONT_LEFT
                | SPEAKER_FRONT_RIGHT
                | SPEAKER_FRONT_CENTER
                | SPEAKER_LOW_FREQUENCY
                | SPEAKER_BACK_LEFT
                | SPEAKER_BACK_RIGHT
        }
        8 => {
            SPEAKER_FRONT_LEFT
                | SPEAKER_FRONT_RIGHT
                | SPEAKER_FRONT_CENTER
                | SPEAKER_LOW_FREQUENCY
                | SPEAKER_BACK_LEFT
                | SPEAKER_BACK_RIGHT
                | SPEAKER_SIDE_LEFT
                | SPEAKER_SIDE_RIGHT
        }
        _ => 0,
    }
}

/// Serialize `spec` into exact little-endian Windows `WAVEFORMATEX` or
/// `WAVEFORMATEXTENSIBLE` bytes.
///
/// # Errors
/// Returns an error if `channels == 0`, `sample_rate` is outside
/// `1..=MAX_SAMPLE_RATE`, `Plain` layout is requested for `I24In32`, or
/// `nBlockAlign` / `nAvgBytesPerSec` would overflow.
pub(crate) fn build_wave_format_bytes(spec: WaveFormatSpec) -> Result<WaveFormatBytes, String> {
    if spec.channels == 0 {
        return Err("WAVEFORMAT channel count must be at least 1".to_owned());
    }
    if spec.sample_rate == 0 || spec.sample_rate > MAX_SAMPLE_RATE {
        return Err(format!(
            "WAVEFORMAT sample rate {} Hz is outside 1..={MAX_SAMPLE_RATE}",
            spec.sample_rate
        ));
    }
    if spec.layout == WaveFormatLayout::Plain && spec.sample_format == WasapiSampleFormat::I24In32 {
        return Err(
            "24-in-32 PCM requires WAVEFORMATEXTENSIBLE to carry wValidBitsPerSample = 24"
                .to_owned(),
        );
    }

    let container_bits = spec.sample_format.container_bits();
    let bytes_per_sample = container_bits / 8;
    let block_align = spec
        .channels
        .checked_mul(bytes_per_sample)
        .ok_or_else(|| "WAVEFORMAT nBlockAlign overflow".to_owned())?;
    let avg_bytes_per_sec = spec
        .sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| "WAVEFORMAT nAvgBytesPerSec overflow".to_owned())?;

    let (format_tag, cb_size, len) = match spec.layout {
        WaveFormatLayout::Extensible => (
            WAVE_FORMAT_TAG_EXTENSIBLE,
            WAVEFORMATEXTENSIBLE_CB_SIZE,
            WAVEFORMATEXTENSIBLE_SIZE,
        ),
        WaveFormatLayout::Plain => {
            let tag = if spec.sample_format.is_float() {
                WAVE_FORMAT_TAG_IEEE_FLOAT
            } else {
                WAVE_FORMAT_TAG_PCM
            };
            (tag, 0, WAVEFORMATEX_SIZE)
        }
    };

    let mut bytes = [0u8; WAVEFORMATEXTENSIBLE_SIZE];
    bytes[0..2].copy_from_slice(&format_tag.to_le_bytes());
    bytes[2..4].copy_from_slice(&spec.channels.to_le_bytes());
    bytes[4..8].copy_from_slice(&spec.sample_rate.to_le_bytes());
    bytes[8..12].copy_from_slice(&avg_bytes_per_sec.to_le_bytes());
    bytes[12..14].copy_from_slice(&block_align.to_le_bytes());
    bytes[14..16].copy_from_slice(&container_bits.to_le_bytes());
    bytes[16..18].copy_from_slice(&cb_size.to_le_bytes());

    if spec.layout == WaveFormatLayout::Extensible {
        let valid_bits = spec.sample_format.valid_bits();
        bytes[18..20].copy_from_slice(&valid_bits.to_le_bytes());
        bytes[20..24].copy_from_slice(&spec.channel_mask.to_le_bytes());
        bytes[24..40].copy_from_slice(&spec.sample_format.subformat_guid_bytes());
    }

    Ok(WaveFormatBytes { bytes, len })
}

/// Parse a serialized Windows `WAVEFORMATEX` (18 bytes) or
/// `WAVEFORMATEXTENSIBLE` (40 bytes) header into a [`WaveFormatSpec`].
///
/// # Errors
/// Returns an error if the slice is truncated, has zero channels/sample rate,
/// has inconsistent `nBlockAlign`, or carries an unsupported format tag,
/// subtype GUID, or bit depth.
pub(crate) fn parse_wave_format_bytes(bytes: &[u8]) -> Result<WaveFormatSpec, String> {
    if bytes.len() < WAVEFORMATEX_SIZE {
        return Err(format!(
            "WAVEFORMATEX buffer too short ({} bytes, need at least {WAVEFORMATEX_SIZE})",
            bytes.len()
        ));
    }
    let format_tag = u16::from_le_bytes([bytes[0], bytes[1]]);
    let channels = u16::from_le_bytes([bytes[2], bytes[3]]);
    let sample_rate = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let block_align = u16::from_le_bytes([bytes[12], bytes[13]]);
    let bits_per_sample = u16::from_le_bytes([bytes[14], bytes[15]]);
    let cb_size = u16::from_le_bytes([bytes[16], bytes[17]]);

    if channels == 0 {
        return Err("WAVEFORMATEX reports 0 channels".to_owned());
    }
    if sample_rate == 0 || sample_rate > MAX_SAMPLE_RATE {
        return Err(format!(
            "WAVEFORMATEX sample rate {sample_rate} Hz is outside 1..={MAX_SAMPLE_RATE}"
        ));
    }

    let expected_block_align = channels.checked_mul(bits_per_sample / 8).unwrap_or(0);
    if !bits_per_sample.is_multiple_of(8) || block_align != expected_block_align {
        return Err(format!(
            "WAVEFORMATEX inconsistent block alignment: nBlockAlign={block_align}, \
             nChannels={channels}, wBitsPerSample={bits_per_sample}"
        ));
    }

    match format_tag {
        WAVE_FORMAT_TAG_EXTENSIBLE => {
            if cb_size < WAVEFORMATEXTENSIBLE_CB_SIZE || bytes.len() < WAVEFORMATEXTENSIBLE_SIZE {
                return Err(format!(
                    "WAVEFORMATEXTENSIBLE truncated (cbSize={cb_size}, len={})",
                    bytes.len()
                ));
            }
            let valid_bits = u16::from_le_bytes([bytes[18], bytes[19]]);
            let channel_mask = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            let subformat = &bytes[24..40];
            let effective_valid = if valid_bits == 0 {
                bits_per_sample
            } else {
                valid_bits
            };
            let sample_format = if subformat == SUBTYPE_IEEE_FLOAT_GUID_BYTES {
                if bits_per_sample == 32 && effective_valid == 32 {
                    WasapiSampleFormat::F32
                } else {
                    return Err(format!(
                        "unsupported IEEE float bit depth {effective_valid}/{bits_per_sample}"
                    ));
                }
            } else if subformat == SUBTYPE_PCM_GUID_BYTES {
                match (bits_per_sample, effective_valid) {
                    (32, 32) => WasapiSampleFormat::I32,
                    (32, 24) => WasapiSampleFormat::I24In32,
                    (24, 24) => WasapiSampleFormat::I24Packed,
                    (16, 16) => WasapiSampleFormat::I16,
                    _ => {
                        return Err(format!(
                            "unsupported PCM bit depth {effective_valid}/{bits_per_sample}"
                        ));
                    }
                }
            } else {
                return Err("unsupported WAVEFORMATEXTENSIBLE SubFormat GUID".to_owned());
            };
            Ok(WaveFormatSpec {
                channels,
                sample_rate,
                sample_format,
                channel_mask,
                layout: WaveFormatLayout::Extensible,
            })
        }
        WAVE_FORMAT_TAG_IEEE_FLOAT => {
            if bits_per_sample != 32 {
                return Err(format!(
                    "unsupported plain IEEE float bit depth {bits_per_sample}"
                ));
            }
            Ok(WaveFormatSpec {
                channels,
                sample_rate,
                sample_format: WasapiSampleFormat::F32,
                channel_mask: default_channel_mask(channels),
                layout: WaveFormatLayout::Plain,
            })
        }
        WAVE_FORMAT_TAG_PCM => {
            let sample_format = match bits_per_sample {
                32 => WasapiSampleFormat::I32,
                24 => WasapiSampleFormat::I24Packed,
                16 => WasapiSampleFormat::I16,
                _ => {
                    return Err(format!("unsupported plain PCM bit depth {bits_per_sample}"));
                }
            };
            Ok(WaveFormatSpec {
                channels,
                sample_rate,
                sample_format,
                channel_mask: default_channel_mask(channels),
                layout: WaveFormatLayout::Plain,
            })
        }
        other => Err(format!("unsupported WAVEFORMATEX wFormatTag 0x{other:04X}")),
    }
}

/// Build the ordered list of format candidates to probe with
/// `IAudioClient::IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, ...)` for
/// `(channels, sample_rate)`.
///
/// Follows strict descending format quality (`F32 -> I32 -> I24In32 ->
/// I24Packed -> I16`). For each format, tries `WAVEFORMATEXTENSIBLE` with the
/// canonical speaker mask first, then direct-out (`dwChannelMask = 0`) if the
/// canonical mask is nonzero, and finally plain `WAVEFORMATEX` for legacy 1–2
/// channel drivers when the format permits plain encoding.
#[must_use]
pub(crate) fn format_probe_candidates(channels: u16, sample_rate: u32) -> Vec<WaveFormatSpec> {
    if channels == 0 || sample_rate == 0 || sample_rate > MAX_SAMPLE_RATE {
        return Vec::new();
    }
    let mask = default_channel_mask(channels);
    let mut out = Vec::with_capacity(WasapiSampleFormat::PRIORITY.len() * 3);
    for sample_format in WasapiSampleFormat::PRIORITY {
        out.push(WaveFormatSpec {
            channels,
            sample_rate,
            sample_format,
            channel_mask: mask,
            layout: WaveFormatLayout::Extensible,
        });
        if mask != 0 {
            out.push(WaveFormatSpec {
                channels,
                sample_rate,
                sample_format,
                channel_mask: 0,
                layout: WaveFormatLayout::Extensible,
            });
        }
        if channels <= 2 && sample_format != WasapiSampleFormat::I24In32 {
            out.push(WaveFormatSpec {
                channels,
                sample_rate,
                sample_format,
                channel_mask: mask,
                layout: WaveFormatLayout::Plain,
            });
        }
    }
    out
}

/// Ordered candidate channel counts to attempt when negotiating a stream.
#[must_use]
pub(crate) fn select_channel_candidates(desired: Option<u16>, mix_channels: u16) -> Vec<u16> {
    let mut out = Vec::with_capacity(4);
    let mut push_unique = |ch: u16| {
        if ch > 0 && !out.contains(&ch) {
            out.push(ch);
        }
    };
    if let Some(d) = desired {
        push_unique(d);
    }
    push_unique(mix_channels);
    push_unique(2);
    push_unique(1);
    out
}

/// Ordered candidate sample rates to attempt when negotiating a stream.
///
/// When `requested` is `Some(sr)`, ONLY `sr` is returned so explicit sample-rate
/// requests (including exclusive capture rate-matching) never silently drift to
/// another rate.
#[must_use]
pub(crate) fn select_sample_rate_candidates(requested: Option<u32>, mix_rate: u32) -> Vec<u32> {
    if let Some(sr) = requested {
        return if sr > 0 && sr <= MAX_SAMPLE_RATE {
            vec![sr]
        } else {
            Vec::new()
        };
    }
    let mut out = Vec::with_capacity(STANDARD_SAMPLE_RATES.len() + 1);
    if mix_rate > 0 && mix_rate <= MAX_SAMPLE_RATE {
        out.push(mix_rate);
    }
    for &rate in &[
        48_000, 44_100, 96_000, 88_200, 192_000, 176_400, 384_000, 352_800,
    ] {
        if !out.contains(&rate) {
            out.push(rate);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Period / duration conversion & AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED retry math
// ---------------------------------------------------------------------------

/// Convert `frames` at `sample_rate` Hz into `REFERENCE_TIME` (100 ns units),
/// rounding UP (`ceil(frames * 10_000_000 / sample_rate)`).
///
/// Rounding up guarantees that WASAPI's internal truncation
/// `floor(hns * sample_rate / 10_000_000)` recovers `frames` identically for
/// every `sample_rate <= MAX_SAMPLE_RATE < 10_000_000` (for example 64 frames
/// at 44,100 Hz -> 14,513 hns -> 64 frames, whereas rounding to nearest gives
/// 14,512 hns -> 63 unaligned frames).
#[must_use]
pub(crate) fn frames_to_hns_ceil(frames: u32, sample_rate: u32) -> Option<i64> {
    if frames == 0 || sample_rate == 0 {
        return None;
    }
    let num = u128::from(frames)
        .checked_mul(u128::from(HNS_PER_SECOND))?
        .checked_add(u128::from(sample_rate) - 1)?;
    let hns = num / u128::from(sample_rate);
    i64::try_from(hns).ok()
}

/// Exact aligned `REFERENCE_TIME` recomputation after
/// `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`: `ceil(aligned_frames * 10_000_000 / sample_rate)`.
#[must_use]
pub(crate) fn aligned_buffer_duration_hns(aligned_frames: u32, sample_rate: u32) -> Option<i64> {
    frames_to_hns_ceil(aligned_frames, sample_rate)
}

/// Convert `REFERENCE_TIME` (100 ns units) to frames at `sample_rate` Hz,
/// rounding UP (used for minimum device period so we never advertise a buffer
/// smaller than `min_device_period`).
#[must_use]
pub(crate) fn hns_to_frames_ceil(hns: i64, sample_rate: u32) -> Option<u32> {
    if hns <= 0 || sample_rate == 0 {
        return None;
    }
    let hns_u = u128::try_from(hns).ok()?;
    let sr_u = u128::from(sample_rate);
    let denom = u128::from(HNS_PER_SECOND);
    let frames = hns_u.checked_mul(sr_u)?.checked_add(denom - 1)? / denom;
    u32::try_from(frames).ok()
}

/// Convert `REFERENCE_TIME` (100 ns units) to frames at `sample_rate` Hz,
/// rounding to nearest integer (used for default device period and hardware
/// latency reporting).
#[must_use]
pub(crate) fn hns_to_frames_round(hns: i64, sample_rate: u32) -> Option<u32> {
    if hns <= 0 || sample_rate == 0 {
        return None;
    }
    let hns_u = u128::try_from(hns).ok()?;
    let sr_u = u128::from(sample_rate);
    let denom = u128::from(HNS_PER_SECOND);
    let frames = hns_u.checked_mul(sr_u)?.checked_add(denom / 2)? / denom;
    u32::try_from(frames).ok()
}

/// Convert `REFERENCE_TIME` (100 ns units) to frames at `sample_rate` Hz,
/// rounding DOWN (used for maximum period upper bounds and verifying WASAPI's
/// internal frame truncation).
#[must_use]
pub(crate) fn hns_to_frames_floor(hns: i64, sample_rate: u32) -> Option<u32> {
    if hns <= 0 || sample_rate == 0 {
        return None;
    }
    let hns_u = u128::try_from(hns).ok()?;
    let sr_u = u128::from(sample_rate);
    let frames = hns_u.checked_mul(sr_u)? / u128::from(HNS_PER_SECOND);
    u32::try_from(frames).ok()
}

/// Maximum reasonable exclusive period duration in 100 ns units at
/// `sample_rate`, bounded by both [`MAX_EXCLUSIVE_PERIOD_HNS`] and
/// [`MAX_BUFFER_FRAMES`], and never smaller than `min_device_period_hns`.
#[must_use]
pub(crate) fn max_reasonable_period_hns(
    sample_rate: u32,
    min_device_period_hns: i64,
) -> Option<i64> {
    let max_by_frames = frames_to_hns_ceil(MAX_BUFFER_FRAMES, sample_rate)?;
    let floor_min = min_device_period_hns.max(1);
    Some(max_by_frames.min(MAX_EXCLUSIVE_PERIOD_HNS).max(floor_min))
}

/// Clamp `requested_hns` into `[min_device_period_hns.max(1), max_reasonable_hns]`.
#[must_use]
pub(crate) fn clamp_duration_hns(
    requested_hns: i64,
    min_device_period_hns: i64,
    max_reasonable_hns: i64,
) -> i64 {
    let min_hns = min_device_period_hns.max(1);
    let max_hns = max_reasonable_hns.max(min_hns);
    requested_hns.clamp(min_hns, max_hns)
}

/// Build an honest [`AudioRatePeriodSupport`] from passively verified exclusive
/// sample rates and optional `IAudioClient::GetDevicePeriod` timings.
///
/// Honesty guarantees:
/// - `default_sample_rate` is NEVER set to an unverified shared mix rate: it
///   uses `mix_sample_rate` only when `supported_sample_rates` confirms it is
///   supported in exclusive mode, otherwise falls back to the first confirmed
///   exclusive rate (or `None` when none passed `IsFormatSupported`).
/// - When `device_periods` is `None` or reports non-positive durations, no
///   synthetic `BufferFrameRange` or default period is fabricated.
/// - Because Windows `GetDevicePeriod` exposes `[min_device_period,
///   default_device_period]` without a hard maximum exclusive period, the
///   advertised [`BufferFrameRange`] faithfully reports `[min_frames,
///   default_frames]` as the guaranteed driver-advertised exclusive window.
#[must_use]
pub(crate) fn build_rate_period_support(
    mut supported_sample_rates: Vec<u32>,
    mix_sample_rate: Option<u32>,
    device_periods: Option<(i64, i64)>,
) -> AudioRatePeriodSupport {
    supported_sample_rates.retain(|&sr| sr > 0 && sr <= MAX_SAMPLE_RATE);
    supported_sample_rates.sort_unstable();
    supported_sample_rates.dedup();

    let confirmed_default_rate = mix_sample_rate
        .filter(|sr| supported_sample_rates.contains(sr))
        .or_else(|| supported_sample_rates.first().copied());

    let mut buffer_frame_range = None;
    let mut buffer_frame_ranges = Vec::new();
    let mut supported_buffer_frames = Vec::new();
    let mut default_buffer_frames = None;

    if let Some(sr) = confirmed_default_rate
        && let Some((default_period_hns, min_period_hns)) = device_periods
        && (default_period_hns > 0 || min_period_hns > 0)
    {
        let effective_min_hns = if min_period_hns > 0 {
            min_period_hns
        } else {
            default_period_hns
        };
        let effective_def_hns = if default_period_hns > 0 {
            default_period_hns.max(effective_min_hns)
        } else {
            effective_min_hns
        };

        let min_frames = hns_to_frames_ceil(effective_min_hns, sr)
            .unwrap_or(1)
            .clamp(1, MAX_BUFFER_FRAMES);
        let def_frames = hns_to_frames_round(effective_def_hns, sr)
            .unwrap_or(min_frames)
            .clamp(min_frames, MAX_BUFFER_FRAMES);

        let range = BufferFrameRange {
            min_frames,
            max_frames: def_frames,
            granularity: None,
        };
        buffer_frame_range = Some(range);
        buffer_frame_ranges.push(range);
        for &frames in STANDARD_BUFFER_FRAMES {
            if range.contains(frames) {
                supported_buffer_frames.push(frames);
            }
        }
        for frames in [min_frames, def_frames] {
            if !supported_buffer_frames.contains(&frames) {
                supported_buffer_frames.push(frames);
            }
        }
        supported_buffer_frames.sort_unstable();
        default_buffer_frames = Some(def_frames);
    }

    AudioRatePeriodSupport {
        supported_sample_rates,
        sample_rate_ranges: Vec::new(),
        default_sample_rate: confirmed_default_rate,
        buffer_frame_range,
        buffer_frame_ranges,
        supported_buffer_frames,
        default_buffer_frames,
    }
}

/// Execute WASAPI Exclusive `IAudioClient::Initialize` with exact single-retry
/// handling for `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`.
///
/// On `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`:
/// 1. Queries `GetBufferSize()` on the failed client to discover the hardware's
///    aligned frame count.
/// 2. Explicitly drops the failed client before activating a brand-new client
///    (MSDN forbids reusing an `IAudioClient` after a failed `Initialize`).
/// 3. Recomputes the exact aligned `REFERENCE_TIME` via
///    [`aligned_buffer_duration_hns`] (`ceil(frames * 10_000_000 / sample_rate)`).
/// 4. Initializes the fresh client once with the aligned duration.
///
/// # Errors
/// Returns a user-actionable diagnostic string if activation, buffer-size
/// query, or initialization fails.
pub(crate) fn initialize_with_alignment_retry<C, FAct, FInit, FBuf>(
    sample_rate: u32,
    initial_hns: i64,
    mut activate_client: FAct,
    mut initialize_client: FInit,
    mut get_buffer_size: FBuf,
) -> Result<(C, i64), String>
where
    FAct: FnMut() -> Result<C, String>,
    FInit: FnMut(&C, i64) -> i32,
    FBuf: FnMut(&C) -> Result<u32, String>,
{
    let client = activate_client()?;
    let hr = initialize_client(&client, initial_hns);
    if hr >= 0 {
        return Ok((client, initial_hns));
    }
    if hr != HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
        drop(client);
        return Err(map_wasapi_hresult(
            hr,
            "WASAPI Exclusive stream initialization failed",
        ));
    }

    let aligned_frames = get_buffer_size(&client)?;
    // Explicitly drop the failed IAudioClient BEFORE re-activating a fresh one.
    drop(client);

    let aligned_hns =
        aligned_buffer_duration_hns(aligned_frames, sample_rate).ok_or_else(|| {
            format!(
                "WASAPI Exclusive reported invalid aligned buffer size {aligned_frames} frames \
             at {sample_rate} Hz"
            )
        })?;

    let fresh_client = activate_client()?;
    let hr2 = initialize_client(&fresh_client, aligned_hns);
    if hr2 >= 0 {
        Ok((fresh_client, aligned_hns))
    } else {
        drop(fresh_client);
        Err(map_wasapi_hresult(
            hr2,
            "WASAPI Exclusive stream initialization failed after DMA buffer alignment retry",
        ))
    }
}

// ---------------------------------------------------------------------------
// Zero-allocation, RT-safe sample conversion kernels + CV safety contract
// ---------------------------------------------------------------------------

#[inline]
fn sanitize_unit_f32(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn sanitize_finite_f32(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "value is explicitly clamped to i16::MIN..=i16::MAX in f64 before truncation"
)]
fn f32_to_i16(s: f32) -> i16 {
    let x = f64::from(sanitize_unit_f32(s));
    (x * 32_768.0).round().clamp(-32_768.0, 32_767.0) as i16
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "value is explicitly clamped to -2^23..=(2^23 - 1) in f64 before truncation"
)]
fn f32_to_i24(s: f32) -> i32 {
    let x = f64::from(sanitize_unit_f32(s));
    (x * 8_388_608.0).round().clamp(-8_388_608.0, 8_388_607.0) as i32
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "value is explicitly clamped to i32::MIN..=i32::MAX in f64 before truncation"
)]
fn f32_to_i32(s: f32) -> i32 {
    let x = f64::from(sanitize_unit_f32(s));
    (x * 2_147_483_648.0)
        .round()
        .clamp(-2_147_483_648.0, 2_147_483_647.0) as i32
}

#[inline]
fn write_sample_to_hw(sample: f32, dst: &mut [u8], format: WasapiSampleFormat) {
    match format {
        WasapiSampleFormat::F32 => {
            dst.copy_from_slice(&sanitize_finite_f32(sample).to_le_bytes());
        }
        WasapiSampleFormat::I32 => {
            dst.copy_from_slice(&f32_to_i32(sample).to_le_bytes());
        }
        WasapiSampleFormat::I24In32 => {
            // MSB-aligned 24-bit in 32-bit container: low 8 padding bits are 0.
            let shifted = f32_to_i24(sample).wrapping_shl(8);
            dst.copy_from_slice(&shifted.to_le_bytes());
        }
        WasapiSampleFormat::I24Packed => {
            let le = f32_to_i24(sample).to_le_bytes();
            dst[0] = le[0];
            dst[1] = le[1];
            dst[2] = le[2];
        }
        WasapiSampleFormat::I16 => {
            dst.copy_from_slice(&f32_to_i16(sample).to_le_bytes());
        }
    }
}

#[inline]
#[expect(
    clippy::cast_precision_loss,
    reason = "signed 24-bit integer fits losslessly in f32's 24-bit significand"
)]
fn i24_to_f32(v: i32) -> f32 {
    (v as f32) * (1.0 / 8_388_608.0)
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "f64->f32 narrowing after exact 2^-31 scaling is intentional for 32-bit PCM capture"
)]
fn i32_to_f32(v: i32) -> f32 {
    (f64::from(v) * (1.0 / 2_147_483_648.0)) as f32
}

#[inline]
fn read_sample_from_hw(src: &[u8], format: WasapiSampleFormat) -> f32 {
    match format {
        WasapiSampleFormat::F32 => {
            sanitize_finite_f32(f32::from_le_bytes([src[0], src[1], src[2], src[3]]))
        }
        WasapiSampleFormat::I32 => i32_to_f32(i32::from_le_bytes([src[0], src[1], src[2], src[3]])),
        WasapiSampleFormat::I24In32 => {
            // Arithmetic shift right by 8 drops low 8 padding bits and sign-extends 24-bit PCM.
            let raw = i32::from_le_bytes([src[0], src[1], src[2], src[3]]) >> 8;
            i24_to_f32(raw)
        }
        WasapiSampleFormat::I24Packed => {
            let raw = i32::from_le_bytes([0, src[0], src[1], src[2]]) >> 8;
            i24_to_f32(raw)
        }
        WasapiSampleFormat::I16 => {
            f32::from(i16::from_le_bytes([src[0], src[1]])) * (1.0 / 32_768.0)
        }
    }
}

/// Encode interleaved `f32` samples into a native WASAPI hardware render buffer
/// with matching channel width. Zero allocations, zero locks, non-panicking.
pub(crate) fn encode_f32_to_hw(src: &[f32], dst: &mut [u8], format: WasapiSampleFormat) {
    let bps = format.bytes_per_sample();
    let sample_count = src.len().min(dst.len() / bps);
    match format {
        WasapiSampleFormat::F32 => {
            for (&s, out) in src[..sample_count].iter().zip(dst.chunks_exact_mut(4)) {
                out.copy_from_slice(&sanitize_finite_f32(s).to_le_bytes());
            }
        }
        WasapiSampleFormat::I32 => {
            for (&s, out) in src[..sample_count].iter().zip(dst.chunks_exact_mut(4)) {
                out.copy_from_slice(&f32_to_i32(s).to_le_bytes());
            }
        }
        WasapiSampleFormat::I24In32 => {
            for (&s, out) in src[..sample_count].iter().zip(dst.chunks_exact_mut(4)) {
                out.copy_from_slice(&f32_to_i24(s).wrapping_shl(8).to_le_bytes());
            }
        }
        WasapiSampleFormat::I24Packed => {
            for (&s, out) in src[..sample_count].iter().zip(dst.chunks_exact_mut(3)) {
                let le = f32_to_i24(s).to_le_bytes();
                out[0] = le[0];
                out[1] = le[1];
                out[2] = le[2];
            }
        }
        WasapiSampleFormat::I16 => {
            for (&s, out) in src[..sample_count].iter().zip(dst.chunks_exact_mut(2)) {
                out.copy_from_slice(&f32_to_i16(s).to_le_bytes());
            }
        }
    }
}

/// Encode interleaved `f32` plugin frames (`src_channels` wide) into a native
/// WASAPI hardware buffer (`dst_channels` wide) honoring Moose's Direct CV
/// safety contract:
/// - Mono source (`src_channels == 1`) onto multi-channel hardware
///   (`dst_channels >= 2`) folds channel `0` onto channels `0..2` and strictly
///   zero-fills trailing channels `2..dst_channels`.
/// - All other channel geometries map `0..min(src_channels, dst_channels)` 1:1
///   and strictly zero-fill trailing hardware channels `src_channels..dst_channels`.
///
/// Zero allocations, zero locks, non-panicking.
pub(crate) fn encode_f32_to_hw_direct(
    src: &[f32],
    src_channels: usize,
    dst: &mut [u8],
    dst_channels: usize,
    frames: usize,
    format: WasapiSampleFormat,
) {
    if dst_channels == 0 || frames == 0 {
        return;
    }
    let bps = format.bytes_per_sample();
    let dst_frame_bytes = dst_channels.saturating_mul(bps);
    if dst_frame_bytes == 0 {
        return;
    }
    let max_dst_frames = dst.len() / dst_frame_bytes;
    let total_frames = frames.min(max_dst_frames);
    if src_channels == 0 {
        dst[..total_frames * dst_frame_bytes].fill(0);
        return;
    }
    if src_channels == dst_channels {
        let count = total_frames.min(src.len() / src_channels);
        encode_f32_to_hw(
            &src[..count * src_channels],
            &mut dst[..count * dst_frame_bytes],
            format,
        );
        if count < total_frames {
            dst[count * dst_frame_bytes..total_frames * dst_frame_bytes].fill(0);
        }
        return;
    }

    let max_src_frames = src.len() / src_channels;
    let avail_frames = total_frames.min(max_src_frames);
    for frame in 0..avail_frames {
        let src_frame = &src[frame * src_channels..(frame + 1) * src_channels];
        let dst_frame = &mut dst[frame * dst_frame_bytes..(frame + 1) * dst_frame_bytes];
        for ch in 0..dst_channels {
            let sample = if src_channels == 1 && dst_channels >= 2 {
                if ch < 2 { src_frame[0] } else { 0.0 }
            } else if ch < src_channels {
                src_frame[ch]
            } else {
                0.0
            };
            write_sample_to_hw(sample, &mut dst_frame[ch * bps..(ch + 1) * bps], format);
        }
    }
    if avail_frames < total_frames {
        dst[avail_frames * dst_frame_bytes..total_frames * dst_frame_bytes].fill(0);
    }
}

/// Decode a full-width native WASAPI hardware capture buffer into interleaved
/// `f32` samples with zero channel truncation, zero allocations, and zero
/// locks.
pub(crate) fn decode_hw_to_f32(src: &[u8], dst: &mut [f32], format: WasapiSampleFormat) {
    let bps = format.bytes_per_sample();
    let sample_count = dst.len().min(src.len() / bps);
    for (chunk, out) in src.chunks_exact(bps).zip(dst[..sample_count].iter_mut()) {
        *out = read_sample_from_hw(chunk, format);
    }
}

// ---------------------------------------------------------------------------
// Native Windows COM / Win32 WASAPI Exclusive Backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};

    use windows_sys::Win32::Foundation::{
        CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL, AUDCLNT_E_BUFFER_ERROR,
        AUDCLNT_E_BUFFER_SIZE_ERROR, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_BUFFER_TOO_LARGE,
        AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_ENDPOINT_CREATE_FAILED,
        AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_E_INVALID_DEVICE_PERIOD,
        AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_E_UNSUPPORTED_FORMAT, AUDCLNT_S_BUFFER_EMPTY,
        AUDCLNT_SHAREMODE, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
        DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, MMDeviceEnumerator, WAVEFORMATEX,
        eCapture, eConsole, eRender,
    };
    use windows_sys::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
    use windows_sys::Win32::System::Com::{
        CLSCTX, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM, STGM_READ,
    };
    use windows_sys::Win32::System::Threading::{
        AVRT_PRIORITY_CRITICAL, AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
        AvSetMmThreadPriority, CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
    };
    use windows_sys::Win32::System::Variant::VT_LPWSTR;
    use windows_sys::core::{GUID, HRESULT, IUnknown_Vtbl, PCWSTR, PWSTR};

    use super::{
        BufferAcquireAction, HR_AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL, HR_AUDCLNT_E_BUFFER_ERROR,
        HR_AUDCLNT_E_BUFFER_SIZE_ERROR, HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
        HR_AUDCLNT_E_BUFFER_TOO_LARGE, HR_AUDCLNT_E_DEVICE_IN_USE, HR_AUDCLNT_E_DEVICE_INVALIDATED,
        HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED, HR_AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED,
        HR_AUDCLNT_E_INVALID_DEVICE_PERIOD, HR_AUDCLNT_E_SERVICE_NOT_RUNNING,
        HR_AUDCLNT_E_UNSUPPORTED_FORMAT, HR_AUDCLNT_S_BUFFER_EMPTY, WASAPI_EXCLUSIVE_BACKEND_ID,
        WASAPI_EXCLUSIVE_DISPLAY_NAME, WAVE_FORMAT_TAG_EXTENSIBLE, WAVEFORMATEX_SIZE,
        WAVEFORMATEXTENSIBLE_SIZE, WaveFormatSpec, build_rate_period_support,
        build_wave_format_bytes, clamp_duration_hns, classify_capture_get_buffer,
        classify_render_get_buffer, decode_hw_to_f32, encode_f32_to_hw_direct,
        format_probe_candidates, frames_to_hns_ceil, hns_to_frames_floor, hns_to_frames_round,
        initialize_with_alignment_retry, map_wasapi_hresult, max_reasonable_period_hns,
        parse_wave_format_bytes, select_channel_candidates, select_sample_rate_candidates,
    };
    use crate::audio::{MAX_BUFFER_FRAMES, MAX_SAMPLE_RATE};
    use crate::backend::{
        AudioApi, AudioBackendAvailability, AudioBackendEntry, AudioDeviceDirections,
        AudioDeviceEntry, BackendStreamRequest, NegotiatedStreamConfig, OpenedInputStream,
        STANDARD_SAMPLE_RATES, StandaloneAudioBackendProvider, StandaloneAudioCallback,
        StandaloneAudioStream, StandaloneCallbackFactory, StandaloneInputCallback,
    };

    // Compile-time cross-check between our cross-platform HRESULT table and
    // Windows SDK constants.
    const _: () = {
        assert!(HR_AUDCLNT_E_DEVICE_INVALIDATED == AUDCLNT_E_DEVICE_INVALIDATED);
        assert!(HR_AUDCLNT_E_BUFFER_TOO_LARGE == AUDCLNT_E_BUFFER_TOO_LARGE);
        assert!(HR_AUDCLNT_E_UNSUPPORTED_FORMAT == AUDCLNT_E_UNSUPPORTED_FORMAT);
        assert!(HR_AUDCLNT_E_DEVICE_IN_USE == AUDCLNT_E_DEVICE_IN_USE);
        assert!(HR_AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED);
        assert!(HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED == AUDCLNT_E_ENDPOINT_CREATE_FAILED);
        assert!(HR_AUDCLNT_E_SERVICE_NOT_RUNNING == AUDCLNT_E_SERVICE_NOT_RUNNING);
        assert!(
            HR_AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL == AUDCLNT_E_BUFDURATION_PERIOD_NOT_EQUAL
        );
        assert!(HR_AUDCLNT_E_BUFFER_SIZE_ERROR == AUDCLNT_E_BUFFER_SIZE_ERROR);
        assert!(HR_AUDCLNT_E_BUFFER_ERROR == AUDCLNT_E_BUFFER_ERROR);
        assert!(HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED);
        assert!(HR_AUDCLNT_E_INVALID_DEVICE_PERIOD == AUDCLNT_E_INVALID_DEVICE_PERIOD);
        assert!(HR_AUDCLNT_S_BUFFER_EMPTY == AUDCLNT_S_BUFFER_EMPTY);
    };

    // -----------------------------------------------------------------------
    // Exact Windows COM IIDs & vtable ABI definitions (verified against WinMD)
    // -----------------------------------------------------------------------

    const IID_IMM_DEVICE_ENUMERATOR: GUID =
        GUID::from_u128(0xa956_64d2_9614_4f35_a746_de8d_b636_17e6);
    const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9_ad4c_dbfa_4c32_b178_c2f5_68a7_03b2);
    const IID_IAUDIO_RENDER_CLIENT: GUID =
        GUID::from_u128(0xf294_acfc_3146_4483_a7bf_addc_a7c2_60e2);
    const IID_IAUDIO_CAPTURE_CLIENT: GUID =
        GUID::from_u128(0xc8ad_bd64_e71e_48a0_a4de_185c_395c_d317);

    const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
        pid: 14,
    };

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IMMDeviceEnumeratorVtbl {
        base: IUnknown_Vtbl,
        EnumAudioEndpoints: unsafe extern "system" fn(
            *mut c_void,
            EDataFlow,
            DEVICE_STATE,
            *mut *mut c_void,
        ) -> HRESULT,
        GetDefaultAudioEndpoint:
            unsafe extern "system" fn(*mut c_void, EDataFlow, ERole, *mut *mut c_void) -> HRESULT,
        GetDevice: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut c_void) -> HRESULT,
        RegisterEndpointNotificationCallback:
            unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
        UnregisterEndpointNotificationCallback:
            unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IMMDeviceCollectionVtbl {
        base: IUnknown_Vtbl,
        GetCount: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        Item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IMMDeviceVtbl {
        base: IUnknown_Vtbl,
        Activate: unsafe extern "system" fn(
            *mut c_void,
            *const GUID,
            CLSCTX,
            *const PROPVARIANT,
            *mut *mut c_void,
        ) -> HRESULT,
        OpenPropertyStore:
            unsafe extern "system" fn(*mut c_void, STGM, *mut *mut c_void) -> HRESULT,
        GetId: unsafe extern "system" fn(*mut c_void, *mut PWSTR) -> HRESULT,
        GetState: unsafe extern "system" fn(*mut c_void, *mut DEVICE_STATE) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IPropertyStoreVtbl {
        base: IUnknown_Vtbl,
        GetCount: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        GetAt: unsafe extern "system" fn(*mut c_void, u32, *mut PROPERTYKEY) -> HRESULT,
        GetValue:
            unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> HRESULT,
        SetValue: unsafe extern "system" fn(
            *mut c_void,
            *const PROPERTYKEY,
            *const PROPVARIANT,
        ) -> HRESULT,
        Commit: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IAudioClientVtbl {
        base: IUnknown_Vtbl,
        Initialize: unsafe extern "system" fn(
            *mut c_void,
            AUDCLNT_SHAREMODE,
            u32,
            i64,
            i64,
            *const WAVEFORMATEX,
            *const GUID,
        ) -> HRESULT,
        GetBufferSize: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        GetStreamLatency: unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
        GetCurrentPadding: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
        IsFormatSupported: unsafe extern "system" fn(
            *mut c_void,
            AUDCLNT_SHAREMODE,
            *const WAVEFORMATEX,
            *mut *mut WAVEFORMATEX,
        ) -> HRESULT,
        GetMixFormat: unsafe extern "system" fn(*mut c_void, *mut *mut WAVEFORMATEX) -> HRESULT,
        GetDevicePeriod: unsafe extern "system" fn(*mut c_void, *mut i64, *mut i64) -> HRESULT,
        Start: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        Stop: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        Reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
        SetEventHandle: unsafe extern "system" fn(*mut c_void, HANDLE) -> HRESULT,
        GetService:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IAudioRenderClientVtbl {
        base: IUnknown_Vtbl,
        GetBuffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> HRESULT,
        ReleaseBuffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT,
    }

    #[repr(C)]
    #[allow(non_snake_case, reason = "exact Win32 COM vtable field names")]
    struct IAudioCaptureClientVtbl {
        base: IUnknown_Vtbl,
        GetBuffer: unsafe extern "system" fn(
            *mut c_void,
            *mut *mut u8,
            *mut u32,
            *mut u32,
            *mut u64,
            *mut u64,
        ) -> HRESULT,
        ReleaseBuffer: unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        GetNextPacketSize: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
    }

    // -----------------------------------------------------------------------
    // RAII Guards (COM apartment, COM interfaces, CoTaskMem, PROPVARIANT,
    // Win32 events, MMCSS Pro Audio priority)
    // -----------------------------------------------------------------------

    /// Balanced COM apartment guard. Calls `CoUninitialize` on drop ONLY when
    /// `CoInitializeEx` returned `S_OK` or `S_FALSE` — NEVER when it returned
    /// `RPC_E_CHANGED_MODE` (existing STA on the calling thread).
    struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        fn enter() -> Result<Self, String> {
            // SAFETY: `CoInitializeEx` is thread-local and safe to call with
            // null reserved pointer and `COINIT_MULTITHREADED`.
            let hr = unsafe { CoInitializeEx(ptr::null(), COINIT_MULTITHREADED.cast_unsigned()) };
            if hr == S_OK || hr == S_FALSE {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(map_wasapi_hresult(hr, "COM initialization failed"))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Balanced with `CoInitializeEx` returning `S_OK` or
                // `S_FALSE` on the same thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// Owning RAII wrapper for a non-null COM interface pointer whose vtable
    /// begins with `IUnknown_Vtbl`. Never `Send`/`Sync` (stays strictly on its
    /// creating COM apartment thread).
    struct ComPtr<V> {
        raw: *mut c_void,
        _vtbl: std::marker::PhantomData<*const V>,
    }

    impl<V> ComPtr<V> {
        /// # Safety
        /// `raw` must be a valid, owned COM interface pointer whose first word
        /// points to a valid vtable of layout `V` starting with `IUnknown_Vtbl`.
        unsafe fn from_raw(raw: *mut c_void) -> Option<Self> {
            if raw.is_null() {
                None
            } else {
                Some(Self {
                    raw,
                    _vtbl: std::marker::PhantomData,
                })
            }
        }

        #[inline]
        fn as_raw(&self) -> *mut c_void {
            self.raw
        }

        #[inline]
        fn vtbl(&self) -> &V {
            // SAFETY: Valid COM objects store a non-null pointer to their
            // static vtable at offset 0.
            unsafe {
                let vtbl_ptr = *self.raw.cast::<*const V>();
                &*vtbl_ptr
            }
        }
    }

    impl<V> Drop for ComPtr<V> {
        fn drop(&mut self) {
            // SAFETY: Every COM vtable begins with `IUnknown_Vtbl`, and `self`
            // holds one owned reference count to release.
            unsafe {
                let unknown_vtbl = *self.raw.cast::<*const IUnknown_Vtbl>();
                ((*unknown_vtbl).Release)(self.raw);
            }
        }
    }

    struct CoTaskMemGuard<T>(*mut T);

    impl<T> Drop for CoTaskMemGuard<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Pointer was allocated by COM task allocator.
                unsafe { CoTaskMemFree(self.0.cast()) };
            }
        }
    }

    struct PropVariantGuard(PROPVARIANT);

    impl PropVariantGuard {
        fn new() -> Self {
            Self(PROPVARIANT::default())
        }
    }

    impl Drop for PropVariantGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` was zero-initialized or populated by
            // `IPropertyStore::GetValue`.
            unsafe {
                let _ = PropVariantClear(&raw mut self.0);
            }
        }
    }

    /// Owning RAII handle for a Win32 event kernel object.
    struct EventHandle(HANDLE);

    // SAFETY: Win32 event `HANDLE`s are process-wide kernel object handles that
    // may be signaled via `SetEvent` and waited on via `WaitForMultipleObjects`
    // across threads. Wrapping in `Arc` guarantees `CloseHandle` runs only after
    // every holder (main stream handle and RT thread) has exited.
    unsafe impl Send for EventHandle {}
    // SAFETY: See `Send` impl above; kernel event signaling is thread-safe.
    unsafe impl Sync for EventHandle {}

    impl EventHandle {
        fn create(manual_reset: bool) -> Result<Self, String> {
            // SAFETY: Standard Win32 unnamed event creation.
            let handle =
                unsafe { CreateEventW(ptr::null(), i32::from(manual_reset), 0, ptr::null()) };
            if handle.is_null() {
                Err("failed to create Win32 event handle for WASAPI Exclusive stream".to_owned())
            } else {
                Ok(Self(handle))
            }
        }

        #[inline]
        fn raw(&self) -> HANDLE {
            self.0
        }

        #[inline]
        fn signal(&self) {
            // SAFETY: `self.0` is a valid live Win32 event handle.
            unsafe {
                let _ = SetEvent(self.0);
            }
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self` owns this Win32 handle exclusively.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    /// RAII guard for MMCSS `"Pro Audio"` real-time thread priority elevation.
    struct MmcssGuard(HANDLE);

    impl MmcssGuard {
        fn enter_pro_audio() -> Self {
            // UTF-16 null-terminated "Pro Audio".
            const PRO_AUDIO: [u16; 10] = [
                b'P' as u16,
                b'r' as u16,
                b'o' as u16,
                b' ' as u16,
                b'A' as u16,
                b'u' as u16,
                b'd' as u16,
                b'i' as u16,
                b'o' as u16,
                0,
            ];
            let mut task_index: u32 = 0;
            // SAFETY: `PRO_AUDIO` is a valid null-terminated UTF-16 string and
            // `task_index` is a valid writable `u32`.
            let handle =
                unsafe { AvSetMmThreadCharacteristicsW(PRO_AUDIO.as_ptr(), &raw mut task_index) };
            if !handle.is_null() {
                // SAFETY: `handle` was just returned by `AvSetMmThreadCharacteristicsW`.
                unsafe {
                    let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_CRITICAL);
                }
            }
            Self(handle)
        }
    }

    impl Drop for MmcssGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Balanced with `AvSetMmThreadCharacteristicsW` on the
                // same RT worker thread.
                unsafe {
                    let _ = AvRevertMmThreadCharacteristics(self.0);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // COM helper wrappers
    // -----------------------------------------------------------------------

    fn create_device_enumerator() -> Result<ComPtr<IMMDeviceEnumeratorVtbl>, String> {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: COM is initialized on the calling thread (`ComGuard`), and
        // `raw` receives an owned `IMMDeviceEnumerator` interface pointer.
        let hr = unsafe {
            CoCreateInstance(
                ptr::from_ref(&MMDeviceEnumerator),
                ptr::null_mut(),
                CLSCTX_ALL,
                ptr::from_ref(&IID_IMM_DEVICE_ENUMERATOR),
                &raw mut raw,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "could not create Windows MMDeviceEnumerator",
            ));
        }
        // SAFETY: `CoCreateInstance` succeeded with `IID_IMM_DEVICE_ENUMERATOR`.
        unsafe { ComPtr::from_raw(raw) }
            .ok_or_else(|| "MMDeviceEnumerator returned a null interface pointer".to_owned())
    }

    fn utf16_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: Win32 `PWSTR` returned by COM is null-terminated.
        unsafe {
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            String::from_utf16_lossy(slice)
        }
    }

    fn device_id(device: &ComPtr<IMMDeviceVtbl>) -> Result<String, String> {
        let mut raw_id: PWSTR = ptr::null_mut();
        // SAFETY: `device` is a valid `IMMDevice` COM object.
        let hr = unsafe { (device.vtbl().GetId)(device.as_raw(), &raw mut raw_id) };
        let _guard = CoTaskMemGuard(raw_id);
        if hr < 0 {
            return Err(map_wasapi_hresult(hr, "IMMDevice::GetId failed"));
        }
        Ok(utf16_ptr_to_string(raw_id))
    }

    fn device_friendly_name(device: &ComPtr<IMMDeviceVtbl>) -> Option<String> {
        let mut store_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `device` is a valid `IMMDevice` COM object.
        let hr = unsafe {
            (device.vtbl().OpenPropertyStore)(device.as_raw(), STGM_READ, &raw mut store_raw)
        };
        if hr < 0 {
            return None;
        }
        // SAFETY: `OpenPropertyStore` succeeded and returned an owned `IPropertyStore`.
        let store = unsafe { ComPtr::<IPropertyStoreVtbl>::from_raw(store_raw) }?;
        let mut pv = PropVariantGuard::new();
        // SAFETY: `store` is a valid `IPropertyStore` and `pv.0` is zero-initialized.
        let hr = unsafe {
            (store.vtbl().GetValue)(
                store.as_raw(),
                ptr::from_ref(&PKEY_DEVICE_FRIENDLY_NAME),
                &raw mut pv.0,
            )
        };
        if hr < 0 {
            return None;
        }
        // SAFETY: `GetValue` succeeded; reading the discriminant `vt` is always
        // valid and `pwszVal` is active when `vt == VT_LPWSTR`.
        unsafe {
            let inner = &pv.0.Anonymous.Anonymous;
            if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                let name = utf16_ptr_to_string(inner.Anonymous.pwszVal);
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
        None
    }

    fn activate_audio_client(
        device: &ComPtr<IMMDeviceVtbl>,
    ) -> Result<ComPtr<IAudioClientVtbl>, String> {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `device` is a valid `IMMDevice`; `Activate` returns an owned
        // `IAudioClient` pointer.
        let hr = unsafe {
            (device.vtbl().Activate)(
                device.as_raw(),
                ptr::from_ref(&IID_IAUDIO_CLIENT),
                CLSCTX_ALL,
                ptr::null(),
                &raw mut raw,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "could not activate WASAPI IAudioClient",
            ));
        }
        // SAFETY: `Activate` succeeded for `IID_IAUDIO_CLIENT`.
        unsafe { ComPtr::from_raw(raw) }
            .ok_or_else(|| "IMMDevice::Activate returned a null IAudioClient".to_owned())
    }

    fn get_mix_format_spec(client: &ComPtr<IAudioClientVtbl>) -> Option<WaveFormatSpec> {
        let mut wfx_ptr: *mut WAVEFORMATEX = ptr::null_mut();
        // SAFETY: `client` is a valid `IAudioClient`.
        let hr = unsafe { (client.vtbl().GetMixFormat)(client.as_raw(), &raw mut wfx_ptr) };
        let _guard = CoTaskMemGuard(wfx_ptr);
        if hr < 0 || wfx_ptr.is_null() {
            return None;
        }
        // SAFETY: `wfx_ptr` is a valid `WAVEFORMATEX` allocated by WASAPI.
        let header = unsafe { ptr::read_unaligned(wfx_ptr) };
        let total_len = if header.wFormatTag == WAVE_FORMAT_TAG_EXTENSIBLE && header.cbSize >= 22 {
            WAVEFORMATEXTENSIBLE_SIZE
        } else {
            WAVEFORMATEX_SIZE
        };
        // SAFETY: WASAPI guarantees `WAVEFORMATEX` holds `WAVEFORMATEX_SIZE + cbSize`
        // readable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(wfx_ptr.cast::<u8>(), total_len) };
        parse_wave_format_bytes(bytes).ok()
    }

    fn get_device_period(client: &ComPtr<IAudioClientVtbl>) -> Result<(i64, i64), String> {
        let mut default_hns: i64 = 0;
        let mut min_hns: i64 = 0;
        // SAFETY: `client` is a valid `IAudioClient`.
        let hr = unsafe {
            (client.vtbl().GetDevicePeriod)(client.as_raw(), &raw mut default_hns, &raw mut min_hns)
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IAudioClient::GetDevicePeriod failed",
            ));
        }
        Ok((default_hns, min_hns))
    }

    fn is_exclusive_format_supported(
        client: &ComPtr<IAudioClientVtbl>,
        spec: WaveFormatSpec,
    ) -> bool {
        let Ok(bytes) = build_wave_format_bytes(spec) else {
            return false;
        };
        // SAFETY: `bytes` holds a valid little-endian `WAVEFORMATEX` /
        // `WAVEFORMATEXTENSIBLE`; MSDN requires `ppClosestMatch == NULL` for
        // `AUDCLNT_SHAREMODE_EXCLUSIVE`.
        let hr = unsafe {
            (client.vtbl().IsFormatSupported)(
                client.as_raw(),
                AUDCLNT_SHAREMODE_EXCLUSIVE,
                bytes.as_bytes().as_ptr().cast::<WAVEFORMATEX>(),
                ptr::null_mut(),
            )
        };
        hr == S_OK
    }

    fn get_buffer_size(client: &ComPtr<IAudioClientVtbl>) -> Result<u32, String> {
        let mut frames: u32 = 0;
        // SAFETY: `client` is a valid `IAudioClient`.
        let hr = unsafe { (client.vtbl().GetBufferSize)(client.as_raw(), &raw mut frames) };
        if hr < 0 {
            return Err(map_wasapi_hresult(hr, "IAudioClient::GetBufferSize failed"));
        }
        Ok(frames)
    }

    fn get_stream_latency_hns(client: &ComPtr<IAudioClientVtbl>) -> Option<i64> {
        let mut latency_hns: i64 = 0;
        // SAFETY: `client` is a valid `IAudioClient`.
        let hr = unsafe { (client.vtbl().GetStreamLatency)(client.as_raw(), &raw mut latency_hns) };
        (hr >= 0 && latency_hns > 0).then_some(latency_hns)
    }

    fn default_endpoint_id(
        enumerator: &ComPtr<IMMDeviceEnumeratorVtbl>,
        flow: EDataFlow,
    ) -> Option<String> {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `enumerator` is a valid `IMMDeviceEnumerator`.
        let hr = unsafe {
            (enumerator.vtbl().GetDefaultAudioEndpoint)(
                enumerator.as_raw(),
                flow,
                eConsole,
                &raw mut raw,
            )
        };
        if hr < 0 {
            return None;
        }
        // SAFETY: `GetDefaultAudioEndpoint` succeeded with an owned `IMMDevice`.
        let device = unsafe { ComPtr::<IMMDeviceVtbl>::from_raw(raw) }?;
        device_id(&device).ok()
    }

    fn enum_active_endpoints(
        enumerator: &ComPtr<IMMDeviceEnumeratorVtbl>,
        flow: EDataFlow,
    ) -> Result<Vec<ComPtr<IMMDeviceVtbl>>, String> {
        let mut coll_raw: *mut c_void = ptr::null_mut();
        // SAFETY: `enumerator` is a valid `IMMDeviceEnumerator`.
        let hr = unsafe {
            (enumerator.vtbl().EnumAudioEndpoints)(
                enumerator.as_raw(),
                flow,
                DEVICE_STATE_ACTIVE,
                &raw mut coll_raw,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IMMDeviceEnumerator::EnumAudioEndpoints failed",
            ));
        }
        // SAFETY: `EnumAudioEndpoints` succeeded with an owned `IMMDeviceCollection`.
        let Some(coll) = (unsafe { ComPtr::<IMMDeviceCollectionVtbl>::from_raw(coll_raw) }) else {
            return Ok(Vec::new());
        };
        let mut count: u32 = 0;
        // SAFETY: `coll` is a valid `IMMDeviceCollection`.
        let hr = unsafe { (coll.vtbl().GetCount)(coll.as_raw(), &raw mut count) };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IMMDeviceCollection::GetCount failed",
            ));
        }
        let mut devices = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
        for idx in 0..count {
            let mut dev_raw: *mut c_void = ptr::null_mut();
            // SAFETY: `idx < count` on valid `IMMDeviceCollection`.
            let hr = unsafe { (coll.vtbl().Item)(coll.as_raw(), idx, &raw mut dev_raw) };
            if hr >= 0 {
                // SAFETY: `IMMDeviceCollection::Item` succeeded with an owned `IMMDevice`.
                if let Some(dev) = unsafe { ComPtr::<IMMDeviceVtbl>::from_raw(dev_raw) } {
                    devices.push(dev);
                }
            }
        }
        Ok(devices)
    }

    fn resolve_endpoint(
        enumerator: &ComPtr<IMMDeviceEnumeratorVtbl>,
        flow: EDataFlow,
        selector: Option<&str>,
    ) -> Result<(ComPtr<IMMDeviceVtbl>, String, String), String> {
        let dir_label = if flow == eRender { "output" } else { "input" };
        let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) else {
            let mut raw: *mut c_void = ptr::null_mut();
            // SAFETY: `enumerator` is a valid `IMMDeviceEnumerator`.
            let hr = unsafe {
                (enumerator.vtbl().GetDefaultAudioEndpoint)(
                    enumerator.as_raw(),
                    flow,
                    eConsole,
                    &raw mut raw,
                )
            };
            if hr < 0 {
                return Err(map_wasapi_hresult(
                    hr,
                    &format!("no default Windows {dir_label} audio device available"),
                ));
            }
            // SAFETY: `GetDefaultAudioEndpoint` succeeded with an owned `IMMDevice`.
            let dev = unsafe { ComPtr::<IMMDeviceVtbl>::from_raw(raw) }.ok_or_else(|| {
                format!("Windows returned a null default {dir_label} audio device")
            })?;
            let id = device_id(&dev)?;
            let name = device_friendly_name(&dev).unwrap_or_else(|| id.clone());
            return Ok((dev, id, name));
        };

        // Scan active endpoints of the requested direction (`flow`) so an output
        // device ID can never accidentally resolve on a capture lookup or vice versa.
        let endpoints = enum_active_endpoints(enumerator, flow)?;
        let mut candidates: Vec<(ComPtr<IMMDeviceVtbl>, String, String)> = Vec::new();
        for dev in endpoints {
            let Ok(id) = device_id(&dev) else {
                continue;
            };
            let name = device_friendly_name(&dev).unwrap_or_else(|| id.clone());
            candidates.push((dev, id, name));
        }

        if let Some(pos) = candidates.iter().position(|(_, id, _)| id == sel) {
            return Ok(candidates.swap_remove(pos));
        }
        if let Some(pos) = candidates
            .iter()
            .position(|(_, _, name)| name.eq_ignore_ascii_case(sel))
        {
            return Ok(candidates.swap_remove(pos));
        }
        let lower = sel.to_lowercase();
        if let Some(pos) = candidates
            .iter()
            .position(|(_, _, name)| name.to_lowercase().contains(&lower))
        {
            return Ok(candidates.swap_remove(pos));
        }

        Err(format!(
            "no active WASAPI Exclusive {dir_label} device matching '{sel}'"
        ))
    }

    /// Passively probe an endpoint's exclusive-mode sample rates, channel count,
    /// and buffer-frame range without ever calling `IAudioClient::Initialize`.
    fn probe_endpoint_entry(
        device: &ComPtr<IMMDeviceVtbl>,
        flow: EDataFlow,
        default_id: Option<&str>,
    ) -> Option<AudioDeviceEntry> {
        let id = device_id(device).ok()?;
        let name = device_friendly_name(device).unwrap_or_else(|| id.clone());
        let client = activate_audio_client(device).ok()?;
        let mix_spec = get_mix_format_spec(&client);
        let device_periods = get_device_period(&client).ok();

        let mix_channels = mix_spec.map_or(2, |s| s.channels);
        let mix_rate = mix_spec
            .map(|s| s.sample_rate)
            .filter(|&r| r > 0 && r <= MAX_SAMPLE_RATE);

        let mut rates_to_probe: Vec<u32> = STANDARD_SAMPLE_RATES.to_vec();
        if let Some(mr) = mix_rate
            && !rates_to_probe.contains(&mr)
        {
            rates_to_probe.push(mr);
        }

        let channel_candidates = select_channel_candidates(None, mix_channels);
        let mut reported_channels: u16 = 0;
        let mut supported_rates: Vec<u32> = Vec::new();

        for &ch in &channel_candidates {
            let mut ch_supported = false;
            for &rate in &rates_to_probe {
                let any_fmt = format_probe_candidates(ch, rate)
                    .into_iter()
                    .any(|spec| is_exclusive_format_supported(&client, spec));
                if any_fmt {
                    ch_supported = true;
                    if !supported_rates.contains(&rate) {
                        supported_rates.push(rate);
                    }
                }
            }
            if ch_supported {
                reported_channels = reported_channels.max(ch);
                // Once we find support at the device's native mix channel width,
                // avoid redundant fallback probing on narrower widths.
                if ch == mix_channels {
                    break;
                }
            }
        }

        let support = build_rate_period_support(supported_rates, mix_rate, device_periods);
        let is_default = default_id.is_some_and(|def| def == id);

        let is_output = flow == eRender;
        Some(AudioDeviceEntry {
            id,
            name,
            directions: if is_output {
                AudioDeviceDirections::Output
            } else {
                AudioDeviceDirections::Input
            },
            input_channels: if is_output { 0 } else { reported_channels },
            output_channels: if is_output { reported_channels } else { 0 },
            input_support: (!is_output).then(|| support.clone()),
            output_support: is_output.then(|| support.clone()),
            support,
            is_default_input: !is_output && is_default,
            is_default_output: is_output && is_default,
            has_control_panel: false,
        })
    }

    fn negotiate_exclusive_format(
        client: &ComPtr<IAudioClientVtbl>,
        device_name: &str,
        desired_channels: Option<u16>,
        requested_sample_rate: Option<u32>,
        is_capture: bool,
    ) -> Result<WaveFormatSpec, String> {
        let mix_spec = get_mix_format_spec(client);
        let mix_channels = mix_spec.map_or(2, |s| s.channels);
        let mix_rate = mix_spec.map_or(48_000, |s| s.sample_rate);

        let rate_candidates = select_sample_rate_candidates(requested_sample_rate, mix_rate);
        let channel_candidates = select_channel_candidates(desired_channels, mix_channels);

        for &rate in &rate_candidates {
            for &ch in &channel_candidates {
                for spec in format_probe_candidates(ch, rate) {
                    if is_exclusive_format_supported(client, spec) {
                        return Ok(spec);
                    }
                }
            }
        }

        if let Some(sr) = requested_sample_rate {
            if is_capture {
                return Err(format!(
                    "WASAPI Exclusive capture device '{device_name}' does not support {sr} Hz \
                     (WASAPI Exclusive requires capture and render endpoints to run at the same \
                     sample rate)"
                ));
            }
            return Err(format!(
                "WASAPI Exclusive device '{device_name}' does not support {sr} Hz in exclusive mode"
            ));
        }

        Err(format!(
            "WASAPI Exclusive device '{device_name}' rejected all supported PCM/float formats"
        ))
    }

    fn initialize_exclusive_client(
        device: &ComPtr<IMMDeviceVtbl>,
        spec: WaveFormatSpec,
        requested_buffer_frames: Option<u32>,
    ) -> Result<(ComPtr<IAudioClientVtbl>, u32, Option<u32>), String> {
        let wfx_bytes = build_wave_format_bytes(spec)?;
        let probe_client = activate_audio_client(device)?;
        let (default_period_hns, min_period_hns) = get_device_period(&probe_client)?;
        drop(probe_client);

        let max_hns = max_reasonable_period_hns(spec.sample_rate, min_period_hns)
            .ok_or_else(|| "invalid exclusive sample rate for period calculation".to_owned())?;
        let desired_hns = match requested_buffer_frames {
            Some(frames) => frames_to_hns_ceil(frames, spec.sample_rate).ok_or_else(|| {
                format!(
                    "invalid requested buffer size {frames} frames at {} Hz",
                    spec.sample_rate
                )
            })?,
            None => default_period_hns.max(min_period_hns),
        };
        let initial_hns = clamp_duration_hns(desired_hns, min_period_hns, max_hns);

        let (client, _final_hns) = initialize_with_alignment_retry(
            spec.sample_rate,
            initial_hns,
            || activate_audio_client(device),
            |c, hns| {
                // SAFETY: `c` is a freshly activated `IAudioClient` and
                // `wfx_bytes` is a valid `WAVEFORMATEX`/`WAVEFORMATEXTENSIBLE`.
                unsafe {
                    (c.vtbl().Initialize)(
                        c.as_raw(),
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        hns,
                        hns,
                        wfx_bytes.as_bytes().as_ptr().cast::<WAVEFORMATEX>(),
                        ptr::null(),
                    )
                }
            },
            get_buffer_size,
        )?;

        let buffer_frames = get_buffer_size(&client)?;
        if buffer_frames == 0 {
            return Err("WASAPI Exclusive GetBufferSize returned 0 frames".to_owned());
        }
        let latency_frames = get_stream_latency_hns(&client)
            .and_then(|hns| hns_to_frames_round(hns, spec.sample_rate));
        Ok((client, buffer_frames, latency_frames))
    }

    fn set_event_handle(
        client: &ComPtr<IAudioClientVtbl>,
        event: &EventHandle,
    ) -> Result<(), String> {
        // SAFETY: `client` is an initialized event-driven `IAudioClient` and
        // `event` is a valid auto-reset Win32 event handle.
        let hr = unsafe { (client.vtbl().SetEventHandle)(client.as_raw(), event.raw()) };
        if hr < 0 {
            Err(map_wasapi_hresult(
                hr,
                "IAudioClient::SetEventHandle failed",
            ))
        } else {
            Ok(())
        }
    }

    fn get_render_client(
        client: &ComPtr<IAudioClientVtbl>,
    ) -> Result<ComPtr<IAudioRenderClientVtbl>, String> {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `client` is an initialized render `IAudioClient`.
        let hr = unsafe {
            (client.vtbl().GetService)(
                client.as_raw(),
                ptr::from_ref(&IID_IAUDIO_RENDER_CLIENT),
                &raw mut raw,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IAudioClient::GetService(IAudioRenderClient) failed",
            ));
        }
        // SAFETY: `GetService` succeeded for `IID_IAUDIO_RENDER_CLIENT`.
        unsafe { ComPtr::from_raw(raw) }
            .ok_or_else(|| "GetService returned a null IAudioRenderClient".to_owned())
    }

    fn get_capture_client(
        client: &ComPtr<IAudioClientVtbl>,
    ) -> Result<ComPtr<IAudioCaptureClientVtbl>, String> {
        let mut raw: *mut c_void = ptr::null_mut();
        // SAFETY: `client` is an initialized capture `IAudioClient`.
        let hr = unsafe {
            (client.vtbl().GetService)(
                client.as_raw(),
                ptr::from_ref(&IID_IAUDIO_CAPTURE_CLIENT),
                &raw mut raw,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IAudioClient::GetService(IAudioCaptureClient) failed",
            ));
        }
        // SAFETY: `GetService` succeeded for `IID_IAUDIO_CAPTURE_CLIENT`.
        unsafe { ComPtr::from_raw(raw) }
            .ok_or_else(|| "GetService returned a null IAudioCaptureClient".to_owned())
    }

    fn prefill_render_silence(
        render_client: &ComPtr<IAudioRenderClientVtbl>,
        buffer_frames: u32,
        frame_bytes: usize,
    ) -> Result<(), String> {
        let mut data_ptr: *mut u8 = ptr::null_mut();
        // SAFETY: `render_client` is valid and `buffer_frames` equals `GetBufferSize()`.
        let hr = unsafe {
            (render_client.vtbl().GetBuffer)(
                render_client.as_raw(),
                buffer_frames,
                &raw mut data_ptr,
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IAudioRenderClient::GetBuffer failed during initial silence pre-fill",
            ));
        }
        let byte_len = usize::try_from(buffer_frames)
            .ok()
            .and_then(|f| f.checked_mul(frame_bytes))
            .unwrap_or(0);
        if !data_ptr.is_null() && byte_len > 0 {
            // SAFETY: WASAPI granted exclusive write access to `buffer_frames`
            // frames (`byte_len` bytes) until `ReleaseBuffer`.
            unsafe {
                ptr::write_bytes(data_ptr, 0, byte_len);
            }
        }
        // SAFETY: Balances the preceding `GetBuffer(buffer_frames)` call.
        let hr = unsafe {
            (render_client.vtbl().ReleaseBuffer)(
                render_client.as_raw(),
                buffer_frames,
                AUDCLNT_BUFFERFLAGS_SILENT.cast_unsigned(),
            )
        };
        if hr < 0 {
            return Err(map_wasapi_hresult(
                hr,
                "IAudioRenderClient::ReleaseBuffer failed during initial silence pre-fill",
            ));
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Live stream handles (Output & Input)
    // -----------------------------------------------------------------------

    /// Paired atomic flag + manual-reset Win32 event for deterministic,
    /// starvation-free RT worker shutdown.
    struct StopSignal {
        flag: AtomicBool,
        event: EventHandle,
    }

    impl StopSignal {
        fn create() -> Result<Self, String> {
            Ok(Self {
                flag: AtomicBool::new(false),
                event: EventHandle::create(true)?,
            })
        }

        #[inline]
        fn request_stop(&self) {
            self.flag.store(true, Ordering::Release);
            self.event.signal();
        }

        #[inline]
        fn is_stopped(&self) -> bool {
            self.flag.load(Ordering::Acquire)
        }

        #[inline]
        fn event_raw(&self) -> HANDLE {
            self.event.raw()
        }
    }

    struct WasapiExclusiveStream<C> {
        negotiated: NegotiatedStreamConfig,
        stop: Arc<StopSignal>,
        start_tx: Option<mpsc::SyncSender<C>>,
        started_rx: Option<mpsc::Receiver<Result<(), String>>>,
        callback: Option<C>,
        worker: Option<JoinHandle<()>>,
    }

    impl<C: 'static> StandaloneAudioStream for WasapiExclusiveStream<C> {
        fn start(&mut self) -> Result<(), String> {
            let Some(tx) = self.start_tx.take() else {
                return Err("WASAPI Exclusive stream was already started".to_owned());
            };
            let Some(cb) = self.callback.take() else {
                return Err("WASAPI Exclusive stream callback is unavailable".to_owned());
            };
            tx.send(cb)
                .map_err(|_| "WASAPI Exclusive worker exited before start".to_owned())?;
            let Some(rx) = self.started_rx.take() else {
                return Err("WASAPI Exclusive start handshake missing".to_owned());
            };
            rx.recv()
                .map_err(|_| "WASAPI Exclusive worker terminated during start".to_owned())?
        }

        fn negotiated(&self) -> NegotiatedStreamConfig {
            self.negotiated.clone()
        }
    }

    impl<C> Drop for WasapiExclusiveStream<C> {
        fn drop(&mut self) {
            // Drop `start_tx` and signal `stop` (atomic flag + manual-reset
            // Win32 event) so both pre-start workers and active RT loops exit
            // immediately and deterministically before `join()`.
            self.start_tx.take();
            self.stop.request_stop();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    struct OutputWorkerSetup {
        render_client: ComPtr<IAudioRenderClientVtbl>,
        client: ComPtr<IAudioClientVtbl>,
        buffer_event: EventHandle,
        com: ComGuard,
        spec: WaveFormatSpec,
        buffer_frames: u32,
        negotiated: NegotiatedStreamConfig,
    }

    struct InputInitMeta {
        negotiated: NegotiatedStreamConfig,
        channels: u16,
        device_name: Option<String>,
    }

    struct InputWorkerSetup {
        capture_client: ComPtr<IAudioCaptureClientVtbl>,
        client: ComPtr<IAudioClientVtbl>,
        buffer_event: EventHandle,
        com: ComGuard,
        spec: WaveFormatSpec,
        buffer_frames: u32,
        meta: InputInitMeta,
    }

    fn setup_output_worker(req: &BackendStreamRequest) -> Result<OutputWorkerSetup, String> {
        let com = ComGuard::enter()?;
        let buffer_event = EventHandle::create(false)?;
        let enumerator = create_device_enumerator()?;
        let (device, _id, name) =
            resolve_endpoint(&enumerator, eRender, req.output_device.as_deref())?;
        let probe_client = activate_audio_client(&device)?;
        let spec = negotiate_exclusive_format(
            &probe_client,
            &name,
            req.desired_output_channels,
            req.sample_rate,
            false,
        )?;
        drop(probe_client);

        let (client, buffer_frames, latency_frames) =
            initialize_exclusive_client(&device, spec, req.buffer_frames)?;
        set_event_handle(&client, &buffer_event)?;
        let render_client = get_render_client(&client)?;

        let frame_bytes = usize::from(spec.channels) * spec.sample_format.bytes_per_sample();
        prefill_render_silence(&render_client, buffer_frames, frame_bytes)?;

        let negotiated = NegotiatedStreamConfig {
            output_device: Some(name),
            input_device: None,
            effective_sample_rate: spec.sample_rate,
            effective_buffer_frames: Some(buffer_frames),
            frame_bound: usize::try_from(buffer_frames).unwrap_or(usize::MAX),
            frame_bound_provenance: moose_core::plugin::PreparationFrameBound::ExplicitDriver,
            output_channels: spec.channels,
            input_channels: None,
            hardware_latency_frames: latency_frames,
        };

        Ok(OutputWorkerSetup {
            render_client,
            client,
            buffer_event,
            com,
            spec,
            buffer_frames,
            negotiated,
        })
    }

    fn run_output_worker(
        req: &BackendStreamRequest,
        stop: &StopSignal,
        init_tx: &mpsc::SyncSender<Result<NegotiatedStreamConfig, String>>,
        start_rx: &mpsc::Receiver<StandaloneAudioCallback>,
        started_tx: &mpsc::SyncSender<Result<(), String>>,
    ) {
        let setup = match setup_output_worker(req) {
            Ok(parts) => parts,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };
        // Bind locals in reverse teardown order so `_com` drops LAST and
        // `buffer_event` outlives `client` on every early return.
        let _com = setup.com;
        let buffer_event = setup.buffer_event;
        let client = setup.client;
        let render_client = setup.render_client;
        let spec = setup.spec;
        let buffer_frames = setup.buffer_frames;
        let negotiated = setup.negotiated;

        // Pre-allocate the interleaved f32 render scratch ONCE before streaming
        // so the RT loop performs strictly zero heap allocations.
        let hw_channels = usize::from(spec.channels);
        let frames_usize = usize::try_from(buffer_frames).unwrap_or(0);
        let mut f32_scratch = vec![0.0_f32; frames_usize * hw_channels];
        let frame_bytes = hw_channels * spec.sample_format.bytes_per_sample();
        let buffer_byte_len = frames_usize * frame_bytes;

        if init_tx.send(Ok(negotiated)).is_err() {
            return;
        }

        // Wait for `StandaloneAudioStream::start()` (or `Drop` closing `start_tx`).
        let Ok(mut callback) = start_rx.recv() else {
            return;
        };

        // Elevate RT thread priority via MMCSS before starting audio clocks.
        let _mmcss = MmcssGuard::enter_pro_audio();

        // SAFETY: `client` is an initialized, pre-filled exclusive `IAudioClient`.
        let start_hr = unsafe { (client.vtbl().Start)(client.as_raw()) };
        if start_hr < 0 {
            let _ = started_tx.send(Err(map_wasapi_hresult(
                start_hr,
                "IAudioClient::Start failed on WASAPI Exclusive output stream",
            )));
            return;
        }
        let _ = started_tx.send(Ok(()));

        // Index 0 = stop_event so teardown can never be starved by rapid audio wakes.
        let wait_handles = [stop.event_raw(), buffer_event.raw()];

        // --- REAL-TIME HOT LOOP: ZERO allocations, ZERO locks, ZERO logging ---
        loop {
            if stop.is_stopped() {
                break;
            }
            // SAFETY: `wait_handles` contains two valid live Win32 event handles.
            let waited = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
            if waited == WAIT_OBJECT_0 || stop.is_stopped() {
                // Stop requested.
                break;
            }
            if waited != WAIT_OBJECT_0 + 1 {
                // Unexpected wait error.
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            // SAFETY: `render_client` is active and `buffer_frames` matches `GetBufferSize()`.
            let hr = unsafe {
                (render_client.vtbl().GetBuffer)(
                    render_client.as_raw(),
                    buffer_frames,
                    &raw mut data_ptr,
                )
            };
            match classify_render_get_buffer(hr, data_ptr.is_null()) {
                BufferAcquireAction::Process => {}
                BufferAcquireAction::RetryNextEvent => continue,
                BufferAcquireAction::Terminate => break,
            }

            callback.render(None, 0, &mut f32_scratch);

            // SAFETY: `GetBuffer(buffer_frames)` granted exclusive write access
            // to `buffer_byte_len` bytes until `ReleaseBuffer`.
            let hw_bytes = unsafe { std::slice::from_raw_parts_mut(data_ptr, buffer_byte_len) };
            encode_f32_to_hw_direct(
                &f32_scratch,
                hw_channels,
                hw_bytes,
                hw_channels,
                frames_usize,
                spec.sample_format,
            );

            // SAFETY: Matches the preceding `GetBuffer(buffer_frames)` call.
            let rel_hr = unsafe {
                (render_client.vtbl().ReleaseBuffer)(render_client.as_raw(), buffer_frames, 0)
            };
            if rel_hr < 0 {
                break;
            }
        }

        // SAFETY: Clean stop on the exact MTA thread that started `client`.
        unsafe {
            let _ = (client.vtbl().Stop)(client.as_raw());
        }
        // RAII drop order: `_mmcss` reverts MMCSS -> `render_client` releases ->
        // `client` releases -> `buffer_event` closes -> `_com` calls `CoUninitialize`.
    }

    fn setup_input_worker(
        device_sel: Option<&str>,
        channels: usize,
        sample_rate: u32,
    ) -> Result<InputWorkerSetup, String> {
        let com = ComGuard::enter()?;
        let buffer_event = EventHandle::create(false)?;
        let enumerator = create_device_enumerator()?;
        let (device, _id, name) = resolve_endpoint(&enumerator, eCapture, device_sel)?;
        let probe_client = activate_audio_client(&device)?;
        let desired_ch = u16::try_from(channels).ok().filter(|&c| c > 0);
        let spec =
            negotiate_exclusive_format(&probe_client, &name, desired_ch, Some(sample_rate), true)?;
        drop(probe_client);

        let (client, buffer_frames, latency_frames) =
            initialize_exclusive_client(&device, spec, None)?;
        set_event_handle(&client, &buffer_event)?;
        let capture_client = get_capture_client(&client)?;

        let negotiated = NegotiatedStreamConfig {
            output_device: None,
            input_device: Some(name.clone()),
            effective_sample_rate: spec.sample_rate,
            effective_buffer_frames: Some(buffer_frames),
            frame_bound: 0,
            frame_bound_provenance: moose_core::plugin::PreparationFrameBound::ExplicitDriver,
            output_channels: 0,
            input_channels: Some(spec.channels),
            hardware_latency_frames: latency_frames,
        };

        Ok(InputWorkerSetup {
            capture_client,
            client,
            buffer_event,
            com,
            spec,
            buffer_frames,
            meta: InputInitMeta {
                negotiated,
                channels: spec.channels,
                device_name: Some(name),
            },
        })
    }

    fn run_input_worker(
        device_sel: Option<&str>,
        channels: usize,
        sample_rate: u32,
        stop: &StopSignal,
        init_tx: &mpsc::SyncSender<Result<InputInitMeta, String>>,
        start_rx: &mpsc::Receiver<StandaloneInputCallback>,
        started_tx: &mpsc::SyncSender<Result<(), String>>,
    ) {
        let setup = match setup_input_worker(device_sel, channels, sample_rate) {
            Ok(parts) => parts,
            Err(err) => {
                let _ = init_tx.send(Err(err));
                return;
            }
        };
        // Bind locals in reverse teardown order so `_com` drops LAST and
        // `buffer_event` outlives `client` on every early return.
        let _com = setup.com;
        let buffer_event = setup.buffer_event;
        let client = setup.client;
        let capture_client = setup.capture_client;
        let spec = setup.spec;
        let buffer_frames = setup.buffer_frames;
        let meta = setup.meta;

        let hw_channels = usize::from(spec.channels);
        let scratch_max_frames = usize::try_from(buffer_frames).unwrap_or(1).max(1);
        let mut f32_scratch = vec![0.0_f32; scratch_max_frames * hw_channels];
        let frame_bytes = hw_channels * spec.sample_format.bytes_per_sample();

        if init_tx.send(Ok(meta)).is_err() {
            return;
        }

        let Ok(mut callback) = start_rx.recv() else {
            return;
        };

        let _mmcss = MmcssGuard::enter_pro_audio();

        // SAFETY: `client` is an initialized exclusive capture `IAudioClient`.
        let start_hr = unsafe { (client.vtbl().Start)(client.as_raw()) };
        if start_hr < 0 {
            let _ = started_tx.send(Err(map_wasapi_hresult(
                start_hr,
                "IAudioClient::Start failed on WASAPI Exclusive capture stream",
            )));
            return;
        }
        let _ = started_tx.send(Ok(()));

        let wait_handles = [stop.event_raw(), buffer_event.raw()];

        // --- REAL-TIME HOT LOOP: ZERO allocations, ZERO locks, ZERO logging ---
        // In event-driven WASAPI Exclusive capture, each signaled buffer event
        // corresponds 1:1 to a single exclusive hardware DMA buffer. Processing
        // one buffer per event (and checking `stop.is_stopped()` before/after
        // wait) prevents both shutdown starvation and redundant second
        // `GetBuffer` calls that trigger transient `AUDCLNT_E_BUFFER_ERROR`.
        loop {
            if stop.is_stopped() {
                break;
            }
            // SAFETY: `wait_handles` contains two valid live Win32 event handles.
            let waited = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };
            if waited == WAIT_OBJECT_0 || stop.is_stopped() {
                break;
            }
            if waited != WAIT_OBJECT_0 + 1 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut packet_frames: u32 = 0;
            let mut flags: u32 = 0;
            let mut dev_pos: u64 = 0;
            let mut qpc_pos: u64 = 0;
            // SAFETY: `capture_client` is active on this MTA thread.
            let hr = unsafe {
                (capture_client.vtbl().GetBuffer)(
                    capture_client.as_raw(),
                    &raw mut data_ptr,
                    &raw mut packet_frames,
                    &raw mut flags,
                    &raw mut dev_pos,
                    &raw mut qpc_pos,
                )
            };
            match classify_capture_get_buffer(hr) {
                BufferAcquireAction::Process => {}
                BufferAcquireAction::RetryNextEvent => continue,
                BufferAcquireAction::Terminate => break,
            }

            let total_frames = usize::try_from(packet_frames).unwrap_or(0);
            if total_frames > 0 {
                let is_silent =
                    (flags & AUDCLNT_BUFFERFLAGS_SILENT.cast_unsigned()) != 0 || data_ptr.is_null();
                let mut done = 0usize;
                while done < total_frames {
                    let chunk_frames = (total_frames - done).min(scratch_max_frames);
                    let samples = chunk_frames * hw_channels;
                    if is_silent {
                        f32_scratch[..samples].fill(0.0);
                    } else {
                        let byte_offset = done * frame_bytes;
                        let byte_len = chunk_frames * frame_bytes;
                        // SAFETY: `GetBuffer` returned `packet_frames` valid
                        // frames starting at `data_ptr` until `ReleaseBuffer`.
                        let hw_bytes = unsafe {
                            std::slice::from_raw_parts(data_ptr.add(byte_offset), byte_len)
                        };
                        decode_hw_to_f32(hw_bytes, &mut f32_scratch[..samples], spec.sample_format);
                    }
                    callback.capture(&f32_scratch[..samples], hw_channels);
                    done += chunk_frames;
                }
            }

            // SAFETY: Balances the preceding `GetBuffer` call.
            let rel_hr = unsafe {
                (capture_client.vtbl().ReleaseBuffer)(capture_client.as_raw(), packet_frames)
            };
            if rel_hr < 0 {
                break;
            }
        }

        // SAFETY: Clean stop on the exact MTA thread that started `client`.
        unsafe {
            let _ = (client.vtbl().Stop)(client.as_raw());
        }
    }

    // -----------------------------------------------------------------------
    // Built-in StandaloneAudioBackendProvider
    // -----------------------------------------------------------------------

    /// Native Windows WASAPI Exclusive [`StandaloneAudioBackendProvider`].
    pub(crate) struct WasapiExclusiveBackendProvider;

    impl WasapiExclusiveBackendProvider {
        pub(crate) const fn new() -> Self {
            Self
        }
    }

    impl StandaloneAudioBackendProvider for WasapiExclusiveBackendProvider {
        fn descriptor(&self) -> AudioBackendEntry {
            AudioBackendEntry {
                api: AudioApi::WasapiExclusive,
                id: WASAPI_EXCLUSIVE_BACKEND_ID.to_owned(),
                display_name: WASAPI_EXCLUSIVE_DISPLAY_NAME.to_owned(),
                availability: AudioBackendAvailability::Available,
                coupled_duplex: false,
                is_default: false,
                fixed_clock: false,
            }
        }

        fn api_static_name(&self) -> &'static str {
            WASAPI_EXCLUSIVE_DISPLAY_NAME
        }

        fn enumerate_devices(&self) -> Result<Vec<AudioDeviceEntry>, String> {
            let _com = ComGuard::enter()?;
            let enumerator = create_device_enumerator()?;
            let def_out = default_endpoint_id(&enumerator, eRender);
            let def_in = default_endpoint_id(&enumerator, eCapture);

            let outputs_res = enum_active_endpoints(&enumerator, eRender);
            let inputs_res = enum_active_endpoints(&enumerator, eCapture);
            let (outputs, inputs) = match (outputs_res, inputs_res) {
                (Ok(o), Ok(i)) => (o, i),
                (Ok(o), Err(_)) => (o, Vec::new()),
                (Err(_), Ok(i)) => (Vec::new(), i),
                (Err(eo), Err(_)) => return Err(eo),
            };

            let mut entries = Vec::with_capacity(outputs.len() + inputs.len());
            for dev in &outputs {
                if let Some(entry) = probe_endpoint_entry(dev, eRender, def_out.as_deref()) {
                    entries.push(entry);
                }
            }
            for dev in &inputs {
                if let Some(entry) = probe_endpoint_entry(dev, eCapture, def_in.as_deref()) {
                    entries.push(entry);
                }
            }
            Ok(entries)
        }

        fn probe_output_config(
            &self,
            req: &BackendStreamRequest,
        ) -> Result<NegotiatedStreamConfig, String> {
            let _com = ComGuard::enter()?;
            let enumerator = create_device_enumerator()?;
            let (device, _id, name) =
                resolve_endpoint(&enumerator, eRender, req.output_device.as_deref())?;
            let client = activate_audio_client(&device)?;
            let spec = negotiate_exclusive_format(
                &client,
                &name,
                req.desired_output_channels,
                req.sample_rate,
                false,
            )?;
            let device_periods = get_device_period(&client).ok();
            let support = build_rate_period_support(
                vec![spec.sample_rate],
                Some(spec.sample_rate),
                device_periods,
            );
            let min_period_hns = device_periods.map_or(0, |(_, min_hns)| min_hns);
            let max_request_frames = max_reasonable_period_hns(spec.sample_rate, min_period_hns)
                .and_then(|hns| hns_to_frames_floor(hns, spec.sample_rate))
                .unwrap_or(MAX_BUFFER_FRAMES);
            let (effective_buffer_frames, frame_bound, provenance) = match req.buffer_frames {
                Some(f) => {
                    let min_frames = support.buffer_frame_range.map_or(1, |r| r.min_frames);
                    let clamped = f.clamp(min_frames, max_request_frames.max(min_frames));
                    (
                        Some(clamped),
                        usize::try_from(clamped).unwrap_or(8192),
                        moose_core::plugin::PreparationFrameBound::RequestedFixedDevice,
                    )
                }
                None => match support.default_buffer_frames {
                    Some(def) => (
                        Some(def),
                        usize::try_from(def).unwrap_or(8192),
                        moose_core::plugin::PreparationFrameBound::AdvertisedDeviceMaximum,
                    ),
                    None => (
                        None,
                        8192,
                        moose_core::plugin::PreparationFrameBound::UnprovenDeviceFallback,
                    ),
                },
            };
            Ok(NegotiatedStreamConfig {
                output_device: Some(name),
                input_device: None,
                effective_sample_rate: spec.sample_rate,
                effective_buffer_frames,
                frame_bound,
                frame_bound_provenance: provenance,
                output_channels: spec.channels,
                input_channels: None,
                hardware_latency_frames: None,
            })
        }

        fn open_output_stream(
            &self,
            req: &BackendStreamRequest,
            build_callback: StandaloneCallbackFactory<'_>,
        ) -> Result<Box<dyn StandaloneAudioStream>, String> {
            let stop = Arc::new(StopSignal::create()?);
            let (init_tx, init_rx) = mpsc::sync_channel(1);
            let (start_tx, start_rx) = mpsc::sync_channel(1);
            let (started_tx, started_rx) = mpsc::sync_channel(1);

            let req_owned = req.clone();
            let worker_stop = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("moose-wasapi-ex-out".to_owned())
                .spawn(move || {
                    run_output_worker(&req_owned, &worker_stop, &init_tx, &start_rx, &started_tx);
                })
                .map_err(|e| format!("could not spawn WASAPI Exclusive output thread: {e}"))?;

            let negotiated = match init_rx.recv() {
                Ok(Ok(neg)) => neg,
                Ok(Err(err)) => {
                    stop.request_stop();
                    let _ = worker.join();
                    return Err(err);
                }
                Err(_) => {
                    stop.request_stop();
                    let _ = worker.join();
                    return Err(
                        "WASAPI Exclusive output thread exited before completing initialization"
                            .to_owned(),
                    );
                }
            };

            let callback = match build_callback(&negotiated) {
                Ok(cb) => cb,
                Err(err) => {
                    drop(start_tx);
                    stop.request_stop();
                    let _ = worker.join();
                    return Err(err);
                }
            };

            Ok(Box::new(WasapiExclusiveStream {
                negotiated,
                stop,
                start_tx: Some(start_tx),
                started_rx: Some(started_rx),
                callback: Some(callback),
                worker: Some(worker),
            }))
        }

        fn open_input_stream(
            &self,
            device: Option<&str>,
            channels: usize,
            sample_rate: u32,
            callback: StandaloneInputCallback,
        ) -> Result<OpenedInputStream, String> {
            let stop = Arc::new(StopSignal::create()?);
            let (init_tx, init_rx) = mpsc::sync_channel(1);
            let (start_tx, start_rx) = mpsc::sync_channel(1);
            let (started_tx, started_rx) = mpsc::sync_channel(1);

            let device_owned = device.map(str::to_owned);
            let worker_stop = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("moose-wasapi-ex-in".to_owned())
                .spawn(move || {
                    run_input_worker(
                        device_owned.as_deref(),
                        channels,
                        sample_rate,
                        &worker_stop,
                        &init_tx,
                        &start_rx,
                        &started_tx,
                    );
                })
                .map_err(|e| format!("could not spawn WASAPI Exclusive input thread: {e}"))?;

            let InputInitMeta {
                negotiated,
                channels: in_channels,
                device_name,
            } = match init_rx.recv() {
                Ok(Ok(meta)) => meta,
                Ok(Err(err)) => {
                    stop.request_stop();
                    let _ = worker.join();
                    return Err(err);
                }
                Err(_) => {
                    stop.request_stop();
                    let _ = worker.join();
                    return Err(
                        "WASAPI Exclusive input thread exited before completing initialization"
                            .to_owned(),
                    );
                }
            };

            Ok(OpenedInputStream {
                stream: Box::new(WasapiExclusiveStream {
                    negotiated,
                    stop,
                    start_tx: Some(start_tx),
                    started_rx: Some(started_rx),
                    callback: Some(callback),
                    worker: Some(worker),
                }),
                channels: in_channels,
                device_name,
            })
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use win32::WasapiExclusiveBackendProvider;

// ---------------------------------------------------------------------------
// Cross-platform unit tests (WAVEFORMATEXTENSIBLE, period alignment, RT-safe
// sample conversions, CV safety zero-fill, HRESULT mapping, backend catalog)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use super::*;
    use crate::backend::{
        ASIO_UNAVAILABLE_REASON, AudioApi, AudioBackendAvailability, AudioBackendEntry,
        AudioCatalog, BackendRegistry, StandaloneAudioBackendProvider,
        UnavailableAsioBackendProvider,
    };

    #[test]
    fn wave_format_extensible_roundtrip_all_formats_and_channel_masks() {
        for &channels in &[1u16, 2, 4, 6, 8, 12, 16] {
            let mask = default_channel_mask(channels);
            for format in WasapiSampleFormat::PRIORITY {
                let spec = WaveFormatSpec {
                    channels,
                    sample_rate: 96_000,
                    sample_format: format,
                    channel_mask: mask,
                    layout: WaveFormatLayout::Extensible,
                };
                let encoded = build_wave_format_bytes(spec).expect("valid extensible spec");
                assert_eq!(encoded.as_bytes().len(), WAVEFORMATEXTENSIBLE_SIZE);
                let decoded =
                    parse_wave_format_bytes(encoded.as_bytes()).expect("round-trip parse");
                assert_eq!(decoded, spec, "channels={channels}, format={format:?}");
            }
        }
        assert_eq!(default_channel_mask(1), SPEAKER_FRONT_CENTER);
        assert_eq!(
            default_channel_mask(2),
            SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT
        );
        assert_eq!(default_channel_mask(6), 0x003F);
        assert_eq!(default_channel_mask(8), 0x063F);
        assert_eq!(default_channel_mask(10), 0);
    }

    #[test]
    fn wave_format_plain_and_validation_rejections() {
        for format in [
            WasapiSampleFormat::F32,
            WasapiSampleFormat::I32,
            WasapiSampleFormat::I24Packed,
            WasapiSampleFormat::I16,
        ] {
            let spec = WaveFormatSpec {
                channels: 2,
                sample_rate: 48_000,
                sample_format: format,
                channel_mask: default_channel_mask(2),
                layout: WaveFormatLayout::Plain,
            };
            let encoded = build_wave_format_bytes(spec).expect("valid plain spec");
            assert_eq!(encoded.as_bytes().len(), WAVEFORMATEX_SIZE);
            let decoded = parse_wave_format_bytes(encoded.as_bytes()).expect("parse plain");
            assert_eq!(decoded, spec);
        }

        // 24-in-32 must reject Plain layout because wValidBitsPerSample requires Extensible.
        let bad_24_in_32 = WaveFormatSpec {
            channels: 2,
            sample_rate: 48_000,
            sample_format: WasapiSampleFormat::I24In32,
            channel_mask: default_channel_mask(2),
            layout: WaveFormatLayout::Plain,
        };
        assert!(build_wave_format_bytes(bad_24_in_32).is_err());

        // Zero channels or zero/excessive sample rate must fail cleanly.
        assert!(
            build_wave_format_bytes(WaveFormatSpec {
                channels: 0,
                sample_rate: 48_000,
                sample_format: WasapiSampleFormat::F32,
                channel_mask: 0,
                layout: WaveFormatLayout::Extensible,
            })
            .is_err()
        );
        assert!(
            build_wave_format_bytes(WaveFormatSpec {
                channels: 2,
                sample_rate: 0,
                sample_format: WasapiSampleFormat::F32,
                channel_mask: 3,
                layout: WaveFormatLayout::Extensible,
            })
            .is_err()
        );
        assert!(parse_wave_format_bytes(&[0u8; 10]).is_err());
    }

    #[test]
    fn format_probe_priority_order_is_strictly_descending() {
        let candidates = format_probe_candidates(2, 48_000);
        let mut seen = Vec::new();
        for c in &candidates {
            if seen.last() != Some(&c.sample_format) {
                seen.push(c.sample_format);
            }
        }
        assert_eq!(seen, WasapiSampleFormat::PRIORITY.to_vec());
        // First candidate is F32 Extensible with stereo mask.
        assert_eq!(candidates[0].sample_format, WasapiSampleFormat::F32);
        assert_eq!(candidates[0].layout, WaveFormatLayout::Extensible);
        assert_eq!(candidates[0].channel_mask, default_channel_mask(2));
        // Direct-out fallback mask 0 is also included.
        assert!(candidates.iter().any(|c| c.channel_mask == 0));
    }

    #[test]
    fn frames_to_hns_ceil_preserves_exact_frame_count_under_wasapi_truncation() {
        for &sr in STANDARD_SAMPLE_RATES {
            for &frames in &[
                16u32, 32, 48, 64, 96, 128, 192, 256, 441, 480, 512, 1024, 2048, 4096,
            ] {
                let hns = frames_to_hns_ceil(frames, sr).expect("valid conversion");
                // WASAPI computes frame count via floor(hns * sr / 10_000_000);
                // ceiling conversion MUST guarantee exact recovery of `frames`.
                let recovered = hns_to_frames_floor(hns, sr).expect("floor recovery");
                assert_eq!(
                    recovered, frames,
                    "sr={sr}, frames={frames}, hns={hns}, recovered={recovered}"
                );
            }
        }
        // Specific regression case: 64 @ 44.1 kHz -> 14512.4716... -> ceil = 14513 -> 64 frames.
        // (Nearest rounding gives 14512 -> 63 frames, breaking DMA alignment!)
        assert_eq!(frames_to_hns_ceil(64, 44_100), Some(14_513));
        assert_eq!(hns_to_frames_floor(14_512, 44_100), Some(63));
        assert_eq!(hns_to_frames_floor(14_513, 44_100), Some(64));
    }

    #[test]
    fn duration_clamping_and_device_period_support_are_honest() {
        let min_hns = 30_000; // 3 ms
        let def_hns = 100_000; // 10 ms
        let max_hns = max_reasonable_period_hns(48_000, min_hns).unwrap();
        assert_eq!(clamp_duration_hns(5_000, min_hns, max_hns), min_hns);
        assert_eq!(clamp_duration_hns(5_000_000, min_hns, max_hns), max_hns);
        assert_eq!(clamp_duration_hns(def_hns, min_hns, max_hns), def_hns);

        // Confirmed exclusive rates + valid GetDevicePeriod -> honest [min, default] window.
        let support = build_rate_period_support(
            vec![44_100, 48_000, 96_000],
            Some(48_000),
            Some((def_hns, min_hns)),
        );
        assert_eq!(support.supported_sample_rates, vec![44_100, 48_000, 96_000]);
        assert_eq!(support.default_sample_rate, Some(48_000));
        assert_eq!(support.default_buffer_frames, Some(480));
        let range = support.buffer_frame_range.expect("period range present");
        assert_eq!(range.min_frames, 144); // 3 ms @ 48 kHz
        assert_eq!(range.max_frames, 480); // 10 ms @ 48 kHz (guaranteed driver-advertised window)
        assert!(!support.supported_buffer_frames.contains(&64));
        assert!(!support.supported_buffer_frames.contains(&128));
        assert!(support.supported_buffer_frames.contains(&144));
        assert!(support.supported_buffer_frames.contains(&256));
        assert!(support.supported_buffer_frames.contains(&480));
        assert!(!support.supported_buffer_frames.contains(&4096));

        // Failed GetDevicePeriod (None or (0, 0)) MUST NOT fabricate BufferFrameRange.
        for missing_periods in [None, Some((0, 0)), Some((-1, 0))] {
            let no_periods =
                build_rate_period_support(vec![44_100, 48_000], Some(48_000), missing_periods);
            assert_eq!(no_periods.default_sample_rate, Some(48_000));
            assert_eq!(no_periods.buffer_frame_range, None);
            assert_eq!(no_periods.buffer_frame_ranges, Vec::new());
            assert_eq!(no_periods.supported_buffer_frames, Vec::<u32>::new());
            assert_eq!(no_periods.default_buffer_frames, None);
        }

        // Shared mix rate NOT confirmed in exclusive mode MUST NOT leak as default_sample_rate.
        let unverified_mix =
            build_rate_period_support(vec![44_100, 96_000], Some(48_000), Some((def_hns, min_hns)));
        assert_eq!(unverified_mix.default_sample_rate, Some(44_100));
        assert_eq!(
            unverified_mix.buffer_frame_range,
            Some(BufferFrameRange {
                min_frames: 133, // ceil(3 ms @ 44.1 kHz)
                max_frames: 441, // round(10 ms @ 44.1 kHz)
                granularity: None,
            })
        );

        // No exclusive rates supported -> default_sample_rate is None and no fabricated periods.
        let unsupported =
            build_rate_period_support(Vec::new(), Some(48_000), Some((def_hns, min_hns)));
        assert_eq!(unsupported.default_sample_rate, None);
        assert_eq!(unsupported.buffer_frame_range, None);
        assert_eq!(unsupported.buffer_frame_ranges, Vec::new());
    }

    #[test]
    fn buffer_acquire_disposition_retries_transient_errors_and_terminates_on_fatal() {
        // Render dispositions.
        assert_eq!(
            classify_render_get_buffer(0, false),
            BufferAcquireAction::Process
        );
        assert_eq!(
            classify_render_get_buffer(0, true),
            BufferAcquireAction::Terminate
        );
        assert_eq!(
            classify_render_get_buffer(HR_AUDCLNT_E_BUFFER_ERROR, true),
            BufferAcquireAction::RetryNextEvent
        );
        assert_eq!(
            classify_render_get_buffer(HR_AUDCLNT_E_BUFFER_TOO_LARGE, true),
            BufferAcquireAction::RetryNextEvent
        );
        assert_eq!(
            classify_render_get_buffer(HR_AUDCLNT_E_DEVICE_INVALIDATED, true),
            BufferAcquireAction::Terminate
        );
        assert_eq!(
            classify_render_get_buffer(HR_AUDCLNT_E_SERVICE_NOT_RUNNING, false),
            BufferAcquireAction::Terminate
        );

        // Capture dispositions.
        assert_eq!(classify_capture_get_buffer(0), BufferAcquireAction::Process);
        assert_eq!(
            classify_capture_get_buffer(HR_AUDCLNT_S_BUFFER_EMPTY),
            BufferAcquireAction::RetryNextEvent
        );
        assert_eq!(
            classify_capture_get_buffer(HR_AUDCLNT_E_BUFFER_ERROR),
            BufferAcquireAction::RetryNextEvent
        );
        assert_eq!(
            classify_capture_get_buffer(HR_AUDCLNT_E_DEVICE_INVALIDATED),
            BufferAcquireAction::Terminate
        );
        assert_eq!(
            classify_capture_get_buffer(HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED),
            BufferAcquireAction::Terminate
        );
    }

    #[test]
    fn alignment_retry_drops_failed_client_before_fresh_activation() {
        #[derive(Debug)]
        struct FakeClient {
            id: usize,
            events: Rc<RefCell<Vec<String>>>,
        }
        impl Drop for FakeClient {
            fn drop(&mut self) {
                self.events.borrow_mut().push(format!("drop:{}", self.id));
            }
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let mut next_id = 0usize;
        let initial_hns = frames_to_hns_ceil(100, 44_100).unwrap();

        let (client, aligned_hns) = initialize_with_alignment_retry(
            44_100,
            initial_hns,
            || {
                next_id += 1;
                events.borrow_mut().push(format!("activate:{next_id}"));
                Ok(FakeClient {
                    id: next_id,
                    events: Rc::clone(&events),
                })
            },
            |c, hns| {
                events.borrow_mut().push(format!("init:{}:{hns}", c.id));
                if c.id == 1 {
                    HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
                } else {
                    0
                }
            },
            |c| {
                events.borrow_mut().push(format!("bufsize:{}", c.id));
                Ok(128)
            },
        )
        .expect("aligned retry should succeed on fresh client");

        let expected_aligned_hns = aligned_buffer_duration_hns(128, 44_100).unwrap();
        assert_eq!(aligned_hns, expected_aligned_hns);
        assert_eq!(client.id, 2);
        assert_eq!(
            *events.borrow(),
            vec![
                "activate:1".to_owned(),
                format!("init:1:{initial_hns}"),
                "bufsize:1".to_owned(),
                "drop:1".to_owned(),
                "activate:2".to_owned(),
                format!("init:2:{expected_aligned_hns}"),
            ]
        );
    }

    #[test]
    fn alignment_retry_fails_cleanly_without_looping_if_second_attempt_fails() {
        let mut attempts = 0usize;
        let err = initialize_with_alignment_retry(
            48_000,
            50_000,
            || {
                attempts += 1;
                Ok(attempts)
            },
            |_, _| HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
            |_| Ok(256),
        )
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert!(err.contains("AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED"));
    }

    #[test]
    fn sample_conversion_roundtrip_edge_cases_and_padding_all_formats() {
        let inputs = [
            -1.0_f32,
            -0.5,
            -0.25,
            0.0,
            0.25,
            0.5,
            0.999_969_5,
            1.0,
            1.5,      // clamps to +1.0 for integer PCM
            -2.0,     // clamps to -1.0 for integer PCM
            f32::NAN, // sanitizes to 0.0
            f32::INFINITY,
            f32::NEG_INFINITY,
        ];

        for format in WasapiSampleFormat::PRIORITY {
            let bps = format.bytes_per_sample();
            let mut hw = vec![0xAA_u8; inputs.len() * bps];
            let mut decoded = vec![99.0_f32; inputs.len()];

            encode_f32_to_hw(&inputs, &mut hw, format);

            // For I24In32, verify low padding byte is strictly 0x00 on every sample.
            if format == WasapiSampleFormat::I24In32 {
                for (i, chunk) in hw.chunks_exact(4).enumerate() {
                    assert_eq!(chunk[0], 0, "I24In32 sample {i} low padding byte must be 0");
                }
            }

            decode_hw_to_f32(&hw, &mut decoded, format);

            let tol = match format {
                WasapiSampleFormat::F32 => 1e-7,
                WasapiSampleFormat::I32 => 1e-6,
                WasapiSampleFormat::I24In32 | WasapiSampleFormat::I24Packed => 2e-7,
                WasapiSampleFormat::I16 => 1.0 / 32_768.0 + 1e-6,
            };

            for (idx, (&orig, &got)) in inputs.iter().zip(decoded.iter()).enumerate() {
                assert!(got.is_finite(), "format={format:?}, idx={idx}, got={got}");
                let expected = if !orig.is_finite() {
                    0.0
                } else if format == WasapiSampleFormat::F32 {
                    orig
                } else {
                    orig.clamp(-1.0, 1.0)
                };
                assert!(
                    (got - expected).abs() <= tol,
                    "format={format:?}, idx={idx}, orig={orig}, expected={expected}, got={got}"
                );
            }
        }

        // Verify I24In32 decode ignores garbage in low 8 padding bits.
        let mut noisy = [0u8; 8];
        encode_f32_to_hw(&[0.5, -0.5], &mut noisy, WasapiSampleFormat::I24In32);
        noisy[0] = 0xFF;
        noisy[4] = 0xA5;
        let mut out = [0.0_f32; 2];
        decode_hw_to_f32(&noisy, &mut out, WasapiSampleFormat::I24In32);
        assert!((out[0] - 0.5).abs() < 1e-6);
        assert!((out[1] + 0.5).abs() < 1e-6);
    }

    #[test]
    fn direct_cv_safety_zero_fills_trailing_channels_and_preserves_full_width_capture() {
        for format in WasapiSampleFormat::PRIORITY {
            let bps = format.bytes_per_sample();

            // Case 1: Mono plugin (1 ch) onto 4-ch DC-coupled interface:
            // ch 0..2 get mono fold, ch 2..4 MUST be strictly zero (0V CV).
            let mono_src = [0.75_f32, -0.5];
            let mut hw_4ch = vec![0xFF_u8; 2 * 4 * bps];
            encode_f32_to_hw_direct(&mono_src, 1, &mut hw_4ch, 4, 2, format);
            let mut decoded_4ch = vec![1.0_f32; 2 * 4];
            decode_hw_to_f32(&hw_4ch, &mut decoded_4ch, format);
            for frame in 0..2 {
                assert!((decoded_4ch[frame * 4] - mono_src[frame]).abs() < 1e-3);
                assert!((decoded_4ch[frame * 4 + 1] - mono_src[frame]).abs() < 1e-3);
                assert_eq!(
                    decoded_4ch[frame * 4 + 2],
                    0.0,
                    "ch2 must be 0V ({format:?})"
                );
                assert_eq!(
                    decoded_4ch[frame * 4 + 3],
                    0.0,
                    "ch3 must be 0V ({format:?})"
                );
            }

            // Case 2: Stereo plugin (2 ch) onto 8-ch interface:
            // ch 0..2 mapped 1:1, ch 2..8 strictly zero.
            let stereo_src = [0.5_f32, -0.25];
            let mut hw_8ch = vec![0xFF_u8; 8 * bps];
            encode_f32_to_hw_direct(&stereo_src, 2, &mut hw_8ch, 8, 1, format);
            let mut decoded_8ch = vec![1.0_f32; 8];
            decode_hw_to_f32(&hw_8ch, &mut decoded_8ch, format);
            assert!((decoded_8ch[0] - 0.5).abs() < 1e-3);
            assert!((decoded_8ch[1] + 0.25).abs() < 1e-3);
            for (ch, &v) in decoded_8ch[2..].iter().enumerate() {
                assert_eq!(v, 0.0, "trailing ch {} must be 0V ({format:?})", ch + 2);
            }

            // Case 3: Full-width 8-ch capture preserves all 8 channels without truncation.
            let full_8ch = [0.125_f32, -0.125, 0.25, -0.25, 0.5, -0.5, 0.75, -0.75];
            let mut hw_cap = vec![0u8; 8 * bps];
            encode_f32_to_hw(&full_8ch, &mut hw_cap, format);
            let mut cap_out = [0.0_f32; 8];
            decode_hw_to_f32(&hw_cap, &mut cap_out, format);
            for ch in 0..8 {
                assert!(
                    (cap_out[ch] - full_8ch[ch]).abs() < 1e-3,
                    "full-width capture ch {ch} mismatch ({format:?})"
                );
            }
        }
    }

    /// Audits the WASAPI Exclusive backend's RT-thread sample conversion kernels
    /// (all 5 native hardware formats + Direct CV zero-fill) and `GetBuffer`
    /// disposition classifiers for strictly zero heap allocations. (The shared
    /// `moose-standalone` plugin callback `try_lock` boundary is audited
    /// separately in `audio.rs`.)
    #[cfg(feature = "rt-paranoid")]
    #[test]
    fn rt_conversion_and_buffer_disposition_helpers_are_allocation_free() {
        let frames = 256;
        let channels = 8;
        let src = vec![0.25_f32; frames * channels];
        let mut hw = vec![0u8; frames * channels * 4];
        let mut dst = vec![0.0_f32; frames * channels];

        for format in WasapiSampleFormat::PRIORITY {
            let bps = format.bytes_per_sample();
            let hw_slice = &mut hw[..frames * channels * bps];
            let ((), allocs) = moose_core::rt::audit(|| {
                let _rt = moose_core::rt::RtSection::enter();
                let _ = classify_render_get_buffer(0, false);
                let _ = classify_render_get_buffer(HR_AUDCLNT_E_BUFFER_ERROR, true);
                let _ = classify_capture_get_buffer(HR_AUDCLNT_S_BUFFER_EMPTY);
                let _ = classify_capture_get_buffer(HR_AUDCLNT_E_BUFFER_ERROR);
                encode_f32_to_hw(&src, hw_slice, format);
                decode_hw_to_f32(hw_slice, &mut dst, format);
                encode_f32_to_hw_direct(&src[..frames * 2], 2, hw_slice, channels, frames, format);
            });
            assert_eq!(
                allocs, 0,
                "WASAPI Exclusive RT helper allocated for {format:?}"
            );
        }
    }

    #[test]
    fn hresult_mapping_covers_all_required_exclusive_errors() {
        let cases = [
            (
                HR_AUDCLNT_E_DEVICE_IN_USE,
                "AUDCLNT_E_DEVICE_IN_USE",
                "exclusive use",
            ),
            (
                HR_AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED,
                "AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED",
                "exclusive control",
            ),
            (
                HR_AUDCLNT_E_UNSUPPORTED_FORMAT,
                "AUDCLNT_E_UNSUPPORTED_FORMAT",
                "does not support",
            ),
            (
                HR_AUDCLNT_E_DEVICE_INVALIDATED,
                "AUDCLNT_E_DEVICE_INVALIDATED",
                "disconnected",
            ),
            (
                HR_AUDCLNT_E_ENDPOINT_CREATE_FAILED,
                "AUDCLNT_E_ENDPOINT_CREATE_FAILED",
                "exclusive audio endpoint",
            ),
            (
                HR_AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
                "AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED",
                "DMA boundary",
            ),
        ];
        for (hr, code_name, hint) in cases {
            let msg = map_wasapi_hresult(hr, "open");
            assert!(msg.contains(code_name), "missing {code_name} in: {msg}");
            assert!(
                msg.to_lowercase().contains(&hint.to_lowercase()),
                "missing actionable hint '{hint}' in: {msg}"
            );
        }
    }

    #[test]
    fn audio_api_wasapi_exclusive_parses_aliases_and_roundtrips_cli_and_catalog() {
        for alias in [
            "wasapi-exclusive",
            "WASAPI-EXCLUSIVE",
            "wasapi_exclusive",
            "exclusive",
            "WASAPI (Exclusive)",
            "  wasapi_exclusive  ",
        ] {
            let api = AudioApi::from_id(alias);
            assert_eq!(api, AudioApi::WasapiExclusive, "alias={alias}");
            assert_eq!(api.id(), "wasapi-exclusive");
            assert_eq!(api.display_name(), "WASAPI (Exclusive)");
        }
        assert_eq!(AudioApi::from_id("wasapi"), AudioApi::Wasapi);
        assert_eq!(AudioApi::Wasapi.id(), "wasapi");

        // CLI flag round-trip.
        let opts = crate::cli::parse_from(["app", "--audio-api", "wasapi-exclusive"]).unwrap();
        assert_eq!(opts.audio_api.as_deref(), Some("wasapi-exclusive"));
        assert_eq!(
            AudioApi::from_id(opts.audio_api.as_deref().unwrap()),
            AudioApi::WasapiExclusive
        );

        // Catalog lookup accepts all aliases cleanly.
        let catalog = AudioCatalog {
            backends: vec![AudioBackendEntry {
                api: AudioApi::WasapiExclusive,
                id: WASAPI_EXCLUSIVE_BACKEND_ID.to_owned(),
                display_name: WASAPI_EXCLUSIVE_DISPLAY_NAME.to_owned(),
                availability: AudioBackendAvailability::Available,
                coupled_duplex: false,
                is_default: false,
                fixed_clock: false,
            }],
            selected_backend: Some(WASAPI_EXCLUSIVE_BACKEND_ID.to_owned()),
            devices: Vec::new(),
        };
        assert_eq!(
            catalog.backend("wasapi-exclusive").map(|b| b.api.clone()),
            Some(AudioApi::WasapiExclusive)
        );
        assert_eq!(
            catalog.backend("wasapi_exclusive").map(|b| b.api.clone()),
            Some(AudioApi::WasapiExclusive)
        );
        assert_eq!(
            catalog.backend("exclusive").map(|b| b.api.clone()),
            Some(AudioApi::WasapiExclusive)
        );
        assert_eq!(
            catalog.backend("WASAPI (Exclusive)").map(|b| b.api.clone()),
            Some(AudioApi::WasapiExclusive)
        );
    }

    #[test]
    fn unavailable_asio_placeholder_is_honest_and_replaceable_in_registry() {
        let asio = Arc::new(UnavailableAsioBackendProvider);
        let desc = asio.descriptor();
        assert_eq!(desc.id, "asio");
        assert_eq!(desc.display_name, "ASIO");
        assert!(desc.coupled_duplex);
        assert!(!desc.is_default);
        assert_eq!(
            desc.availability,
            AudioBackendAvailability::Unavailable {
                reason: ASIO_UNAVAILABLE_REASON.to_owned()
            }
        );
        assert!(asio.enumerate_devices().is_err());

        let registry = BackendRegistry::from_providers(
            vec![asio as Arc<dyn StandaloneAudioBackendProvider>],
            None,
        );
        let catalog = registry.inspect_catalog(Some("asio"));
        assert_eq!(catalog.devices, Vec::new());
        assert!(!catalog.backend("asio").unwrap().availability.is_available());
    }

    #[test]
    fn select_sample_rate_candidates_preserves_explicit_rate_strictly() {
        assert_eq!(
            select_sample_rate_candidates(Some(96_000), 48_000),
            vec![96_000]
        );
        assert_eq!(
            select_sample_rate_candidates(Some(0), 48_000),
            Vec::<u32>::new()
        );
        let defaults = select_sample_rate_candidates(None, 44_100);
        assert_eq!(defaults[0], 44_100);
        assert!(defaults.contains(&48_000));
    }

    #[test]
    fn backend_registry_resolves_wasapi_exclusive_aliases_to_canonical_id() {
        struct StubExclusiveProvider;
        impl StandaloneAudioBackendProvider for StubExclusiveProvider {
            fn descriptor(&self) -> AudioBackendEntry {
                AudioBackendEntry {
                    api: AudioApi::WasapiExclusive,
                    id: WASAPI_EXCLUSIVE_BACKEND_ID.to_owned(),
                    display_name: WASAPI_EXCLUSIVE_DISPLAY_NAME.to_owned(),
                    availability: AudioBackendAvailability::Available,
                    coupled_duplex: false,
                    is_default: false,
                    fixed_clock: false,
                }
            }
            fn api_static_name(&self) -> &'static str {
                WASAPI_EXCLUSIVE_DISPLAY_NAME
            }
            fn enumerate_devices(&self) -> Result<Vec<crate::backend::AudioDeviceEntry>, String> {
                Ok(Vec::new())
            }
            fn probe_output_config(
                &self,
                _req: &crate::backend::BackendStreamRequest,
            ) -> Result<crate::backend::NegotiatedStreamConfig, String> {
                Err("stub".to_owned())
            }
            fn open_output_stream(
                &self,
                _req: &crate::backend::BackendStreamRequest,
                _build_callback: crate::backend::StandaloneCallbackFactory<'_>,
            ) -> Result<Box<dyn crate::backend::StandaloneAudioStream>, String> {
                Err("stub".to_owned())
            }
        }

        let registry = BackendRegistry::from_providers(
            vec![Arc::new(StubExclusiveProvider) as Arc<dyn StandaloneAudioBackendProvider>],
            None,
        );
        for alias in [
            "wasapi-exclusive",
            "wasapi_exclusive",
            "exclusive",
            "WASAPI (Exclusive)",
        ] {
            assert_eq!(
                registry.validate_backend_id(Some(alias)).unwrap(),
                Some(WASAPI_EXCLUSIVE_BACKEND_ID.to_owned()),
                "alias={alias}"
            );
            let catalog = registry.inspect_catalog(Some(alias));
            assert_eq!(
                catalog.selected_backend.as_deref(),
                Some(WASAPI_EXCLUSIVE_BACKEND_ID)
            );
        }
    }
}
