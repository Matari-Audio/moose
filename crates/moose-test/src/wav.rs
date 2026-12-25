//! Minimal dependency-free RIFF/WAVE reader and writer for DSP tests.
//!
//! Supports PCM 16-bit, PCM 24-bit (read), and IEEE 32-bit float WAV files,
//! including `WAVE_FORMAT_EXTENSIBLE` headers when reading.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

const FORMAT_PCM: u16 = 1;
const FORMAT_IEEE_FLOAT: u16 = 3;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Decoded de-interleaved multi-channel WAV audio.
#[derive(Debug, Clone, PartialEq)]
pub struct WavData {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Per-channel sample vectors (`channels[ch][frame]`), normalized to `[-1.0, 1.0]`.
    pub channels: Vec<Vec<f32>>,
}

impl WavData {
    /// Number of channels.
    #[must_use]
    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    /// Number of sample frames per channel.
    #[must_use]
    pub fn num_frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    /// Borrow a single channel's samples.
    #[must_use]
    pub fn channel(&self, index: usize) -> Option<&[f32]> {
        self.channels.get(index).map(Vec::as_slice)
    }

    /// Interleave all channels (`[L0, R0, L1, R1, ...]`).
    #[must_use]
    pub fn interleaved(&self) -> Vec<f32> {
        let frames = self.num_frames();
        let chs = self.num_channels();
        let mut out = Vec::with_capacity(frames * chs);
        for frame in 0..frames {
            for ch in &self.channels {
                out.push(ch[frame]);
            }
        }
        out
    }
}

/// Errors returned while reading or writing WAV data.
#[derive(Debug)]
pub enum WavError {
    /// Underlying filesystem error.
    Io(io::Error),
    /// Malformed or truncated RIFF/WAVE stream, or invalid write parameters.
    InvalidFormat(String),
    /// Valid WAV header using an unsupported sample format or bit depth.
    UnsupportedFormat(String),
}

impl fmt::Display for WavError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "wav i/o error: {err}"),
            Self::InvalidFormat(msg) => write!(f, "invalid wav format: {msg}"),
            Self::UnsupportedFormat(msg) => write!(f, "unsupported wav format: {msg}"),
        }
    }
}

impl std::error::Error for WavError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidFormat(_) | Self::UnsupportedFormat(_) => None,
        }
    }
}

impl From<io::Error> for WavError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

fn validate_write_args(sample_rate: u32, channels: &[&[f32]]) -> Result<(u16, usize), WavError> {
    if sample_rate == 0 {
        return Err(WavError::InvalidFormat(
            "sample rate must be non-zero".into(),
        ));
    }
    if channels.is_empty() {
        return Err(WavError::InvalidFormat(
            "at least one channel is required".into(),
        ));
    }
    let ch_u16 = u16::try_from(channels.len())
        .map_err(|_| WavError::InvalidFormat("channel count exceeds u16::MAX".into()))?;
    let frames = channels[0].len();
    for (idx, ch) in channels.iter().enumerate().skip(1) {
        if ch.len() != frames {
            return Err(WavError::InvalidFormat(format!(
                "channel {idx} has {} frames, expected {frames}",
                ch.len()
            )));
        }
    }
    Ok((ch_u16, frames))
}

fn write_header(
    out: &mut Vec<u8>,
    format_tag: u16,
    channels: u16,
    sample_rate: u32,
    bits_per_sample: u16,
    data_bytes: u32,
) -> Result<(), WavError> {
    let block_align = channels
        .checked_mul(bits_per_sample / 8)
        .ok_or_else(|| WavError::InvalidFormat("block align overflow".into()))?;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| WavError::InvalidFormat("byte rate overflow".into()))?;
    let riff_size = 36_u32
        .checked_add(data_bytes)
        .ok_or_else(|| WavError::InvalidFormat("wav exceeds 4 GiB RIFF limit".into()))?;

    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");

    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&format_tag.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());

    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    Ok(())
}

/// Encode de-interleaved `f32` channels as an IEEE 32-bit float WAV buffer.
///
/// # Errors
///
/// Returns [`WavError::InvalidFormat`] if `sample_rate == 0`, `channels` is
/// empty, channel lengths differ, or the encoded size exceeds the 4 GiB RIFF
/// limit.
pub fn encode_wav_f32(sample_rate: u32, channels: &[&[f32]]) -> Result<Vec<u8>, WavError> {
    let (ch_u16, frames) = validate_write_args(sample_rate, channels)?;
    let data_len = frames
        .checked_mul(channels.len())
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| WavError::InvalidFormat("data size overflow".into()))?;
    let data_bytes = u32::try_from(data_len)
        .map_err(|_| WavError::InvalidFormat("wav exceeds 4 GiB RIFF limit".into()))?;

    let mut out = Vec::with_capacity(44 + data_len);
    write_header(
        &mut out,
        FORMAT_IEEE_FLOAT,
        ch_u16,
        sample_rate,
        32,
        data_bytes,
    )?;
    for frame in 0..frames {
        for ch in channels {
            out.extend_from_slice(&ch[frame].to_le_bytes());
        }
    }
    Ok(out)
}

/// Encode de-interleaved `f32` channels as a 16-bit signed PCM WAV buffer.
///
/// Samples are clamped to `[-1.0, 1.0]` before quantization.
///
/// # Errors
///
/// Returns [`WavError::InvalidFormat`] if `sample_rate == 0`, `channels` is
/// empty, channel lengths differ, or the encoded size exceeds the 4 GiB RIFF
/// limit.
#[allow(clippy::cast_possible_truncation)]
pub fn encode_wav_pcm16(sample_rate: u32, channels: &[&[f32]]) -> Result<Vec<u8>, WavError> {
    let (ch_u16, frames) = validate_write_args(sample_rate, channels)?;
    let data_len = frames
        .checked_mul(channels.len())
        .and_then(|n| n.checked_mul(2))
        .ok_or_else(|| WavError::InvalidFormat("data size overflow".into()))?;
    let data_bytes = u32::try_from(data_len)
        .map_err(|_| WavError::InvalidFormat("wav exceeds 4 GiB RIFF limit".into()))?;

    let mut out = Vec::with_capacity(44 + data_len);
    write_header(&mut out, FORMAT_PCM, ch_u16, sample_rate, 16, data_bytes)?;
    for frame in 0..frames {
        for ch in channels {
            let clamped = ch[frame].clamp(-1.0, 1.0);
            let scaled = (clamped * 32_767.0).round() as i16;
            out.extend_from_slice(&scaled.to_le_bytes());
        }
    }
    Ok(out)
}

/// Write de-interleaved `f32` channels to `path` as an IEEE 32-bit float WAV.
///
/// # Errors
///
/// Returns [`WavError::InvalidFormat`] on invalid arguments or [`WavError::Io`]
/// if writing the file fails.
pub fn write_wav_f32(
    path: impl AsRef<Path>,
    sample_rate: u32,
    channels: &[&[f32]],
) -> Result<(), WavError> {
    let bytes = encode_wav_f32(sample_rate, channels)?;
    fs::write(path, bytes)?;
    Ok(())
}

/// Write de-interleaved `f32` channels to `path` as a 16-bit signed PCM WAV.
///
/// # Errors
///
/// Returns [`WavError::InvalidFormat`] on invalid arguments or [`WavError::Io`]
/// if writing the file fails.
pub fn write_wav_pcm16(
    path: impl AsRef<Path>,
    sample_rate: u32,
    channels: &[&[f32]],
) -> Result<(), WavError> {
    let bytes = encode_wav_pcm16(sample_rate, channels)?;
    fs::write(path, bytes)?;
    Ok(())
}

/// Read and decode a WAV file from disk.
///
/// # Errors
///
/// Returns [`WavError::Io`] if reading the file fails, or
/// [`WavError::InvalidFormat`] / [`WavError::UnsupportedFormat`] if the file is
/// malformed or uses an unsupported sample encoding.
pub fn read_wav(path: impl AsRef<Path>) -> Result<WavData, WavError> {
    let bytes = fs::read(path)?;
    decode_wav(&bytes)
}

/// Decode a WAV buffer in memory.
///
/// Supports PCM 16-bit, PCM 24-bit, IEEE 32-bit float, and
/// `WAVE_FORMAT_EXTENSIBLE` wrappers around those encodings. Unknown RIFF
/// chunks (`JUNK`, `LIST`, `fact`, `bext`, ...) are skipped.
///
/// # Errors
///
/// Returns [`WavError::InvalidFormat`] if the buffer is truncated or missing
/// required chunks, or [`WavError::UnsupportedFormat`] for unsupported
/// encodings.
#[allow(clippy::cast_precision_loss)]
pub fn decode_wav(bytes: &[u8]) -> Result<WavData, WavError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(WavError::InvalidFormat("missing RIFF/WAVE header".into()));
    }

    let mut fmt_info: Option<(u16, u16, u32, u16)> = None;
    let mut data_slice: Option<&[u8]> = None;

    let mut pos = 12_usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes(
            bytes[pos + 4..pos + 8]
                .try_into()
                .map_err(|_| WavError::InvalidFormat("truncated chunk size".into()))?,
        ) as usize;
        pos += 8;
        let end = pos
            .checked_add(chunk_size)
            .ok_or_else(|| WavError::InvalidFormat("chunk size overflow".into()))?;
        if end > bytes.len() {
            return Err(WavError::InvalidFormat(format!(
                "chunk {:?} truncated (needs {end} bytes, have {})",
                String::from_utf8_lossy(id),
                bytes.len()
            )));
        }
        let body = &bytes[pos..end];
        // RIFF chunks are word-aligned (odd sizes carry one pad byte).
        pos = end.saturating_add(chunk_size & 1);

        if id == b"fmt " {
            if body.len() < 16 {
                return Err(WavError::InvalidFormat(
                    "fmt chunk shorter than 16 bytes".into(),
                ));
            }
            let mut format_tag = u16::from_le_bytes([body[0], body[1]]);
            let num_channels = u16::from_le_bytes([body[2], body[3]]);
            let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
            if format_tag == FORMAT_EXTENSIBLE {
                if body.len() < 40 {
                    return Err(WavError::InvalidFormat(
                        "WAVE_FORMAT_EXTENSIBLE fmt chunk shorter than 40 bytes".into(),
                    ));
                }
                format_tag = u16::from_le_bytes([body[24], body[25]]);
            }
            if num_channels == 0 || sample_rate == 0 {
                return Err(WavError::InvalidFormat(
                    "zero channels or sample rate in fmt chunk".into(),
                ));
            }
            fmt_info = Some((format_tag, num_channels, sample_rate, bits_per_sample));
        } else if id == b"data" {
            data_slice = Some(body);
        }
    }

    let (format_tag, num_channels, sample_rate, bits_per_sample) =
        fmt_info.ok_or_else(|| WavError::InvalidFormat("missing fmt chunk".into()))?;
    let raw = data_slice.ok_or_else(|| WavError::InvalidFormat("missing data chunk".into()))?;

    let bytes_per_sample: usize = match (format_tag, bits_per_sample) {
        (FORMAT_PCM, 16) => 2,
        (FORMAT_PCM, 24) => 3,
        (FORMAT_IEEE_FLOAT, 32) => 4,
        _ => {
            return Err(WavError::UnsupportedFormat(format!(
                "format_tag={format_tag}, bits_per_sample={bits_per_sample}"
            )));
        }
    };

    let ch_count = usize::from(num_channels);
    let frame_bytes = ch_count * bytes_per_sample;
    if raw.len() % frame_bytes != 0 {
        return Err(WavError::InvalidFormat(format!(
            "data length {} is not a multiple of frame size {frame_bytes}",
            raw.len()
        )));
    }
    let frames = raw.len() / frame_bytes;
    let mut channels: Vec<Vec<f32>> = (0..ch_count).map(|_| Vec::with_capacity(frames)).collect();

    for frame in raw.chunks_exact(frame_bytes) {
        for (ch, sample_bytes) in frame.chunks_exact(bytes_per_sample).enumerate() {
            let sample = match (format_tag, bits_per_sample) {
                (FORMAT_PCM, 16) => {
                    let s = i16::from_le_bytes([sample_bytes[0], sample_bytes[1]]);
                    f32::from(s) / 32_768.0
                }
                (FORMAT_PCM, 24) => {
                    let sign = if sample_bytes[2] & 0x80 != 0 {
                        0xFF
                    } else {
                        0x00
                    };
                    let s = i32::from_le_bytes([
                        sample_bytes[0],
                        sample_bytes[1],
                        sample_bytes[2],
                        sign,
                    ]);
                    (s as f32) / 8_388_608.0
                }
                (FORMAT_IEEE_FLOAT, 32) => f32::from_le_bytes([
                    sample_bytes[0],
                    sample_bytes[1],
                    sample_bytes[2],
                    sample_bytes[3],
                ]),
                _ => unreachable!(),
            };
            channels[ch].push(sample);
        }
    }

    Ok(WavData {
        sample_rate,
        channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TempDir;

    #[test]
    fn float32_round_trip_is_bit_exact() {
        let dir = TempDir::new("moose-wav-f32");
        let path = dir.child("stereo.wav");
        let left = vec![0.0_f32, 0.25, -0.5, 1.0, -1.0];
        let right = vec![-0.125_f32, 0.75, 0.0, -0.25, 0.5];

        write_wav_f32(&path, 48_000, &[&left, &right]).expect("write f32 wav");
        let decoded = read_wav(&path).expect("read f32 wav");
        assert_eq!(decoded.sample_rate, 48_000);
        assert_eq!(decoded.num_channels(), 2);
        assert_eq!(decoded.num_frames(), 5);
        assert_eq!(decoded.channel(0), Some(left.as_slice()));
        assert_eq!(decoded.channel(1), Some(right.as_slice()));
    }

    #[test]
    fn pcm16_round_trip_within_quantization_tolerance() {
        let left = vec![0.0_f32, 0.5, -0.5, 0.999, -0.999];
        let bytes = encode_wav_pcm16(44_100, &[&left]).expect("encode pcm16");
        let decoded = decode_wav(&bytes).expect("decode pcm16");
        assert_eq!(decoded.sample_rate, 44_100);
        assert_eq!(decoded.num_channels(), 1);
        for (&want, &got) in left.iter().zip(decoded.channels[0].iter()) {
            assert!((want - got).abs() < 1e-4, "want {want}, got {got}");
        }
    }

    #[test]
    fn decoder_skips_odd_sized_unknown_chunk() {
        let mut bytes = encode_wav_f32(48_000, &[&[0.5_f32, -0.25]]).expect("encode");
        // Splice a 3-byte `JUNK` chunk (+ 1 pad byte = 12 bytes total) right after "WAVE".
        let mut junk = Vec::new();
        junk.extend_from_slice(b"JUNK");
        junk.extend_from_slice(&3_u32.to_le_bytes());
        junk.extend_from_slice(&[1, 2, 3, 0]);
        bytes.splice(12..12, junk);

        let decoded = decode_wav(&bytes).expect("decode with JUNK chunk");
        assert_eq!(decoded.channels[0], vec![0.5_f32, -0.25]);
    }

    #[test]
    fn rejects_mismatched_channels_and_bad_headers() {
        assert!(encode_wav_f32(48_000, &[&[0.0], &[0.0, 1.0]]).is_err());
        assert!(encode_wav_f32(0, &[&[0.0]]).is_err());
        assert!(decode_wav(b"NOT_A_WAV").is_err());
    }
}
