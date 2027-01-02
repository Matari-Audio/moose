#![forbid(unsafe_code)]

//! Opt-in audio file decoding into planar `f32` channel buffers.
//!
//! Covers WAV, FLAC, MP3, OGG Vorbis, and AIFF (individually selectable via
//! additive Cargo features) through a single API without leaking decoder
//! backend types. All decoding functions perform I/O and heap allocation and
//! are intended for off-audio-thread loading.

use std::fs::File;
use std::io::{Cursor, ErrorKind};
use std::path::Path;

use symphonia::core::audio::{Channels, SampleBuffer};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Cap initial per-channel pre-allocation hint from untrusted container
/// headers (1M frames = 4 MiB/ch) so a malformed `n_frames` cannot OOM before
/// any packet is decoded.
const MAX_INITIAL_FRAME_RESERVE: usize = 1 << 20;

/// Error returned when decoding audio files or converting channel layouts.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum AudioIoError {
    /// Underlying filesystem read failure.
    #[error("audio i/o error: {0}")]
    Io(#[from] std::io::Error),
    /// Input file or byte buffer was empty.
    #[error("audio input is empty")]
    EmptyInput,
    /// Container format or codec is unrecognized or disabled at compile time.
    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),
    /// Container had no decodable audio track.
    #[error("container has no supported audio track")]
    NoAudioTrack,
    /// Stream metadata or decoded packets had invalid or inconsistent parameters.
    #[error("invalid audio stream: {0}")]
    InvalidStream(&'static str),
    /// Codec failed while decoding a packet.
    #[error("audio decode error: {0}")]
    Decode(String),
    /// Stream exceeded caller-configured [`DecodeLimits`].
    #[error("audio {kind} limit exceeded ({actual} > {limit})")]
    LimitExceeded {
        /// Which bound was exceeded (`"channels"` or `"frames"`).
        kind: &'static str,
        /// Observed count.
        actual: usize,
        /// Configured upper limit.
        limit: usize,
    },
    /// Invalid channel count or mismatched buffer lengths in a layout helper.
    #[error("invalid audio channel layout: {0}")]
    InvalidLayout(&'static str),
}

/// Optional upper bounds enforced while decoding untrusted audio inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum decoded frames per channel (`None` = unbounded).
    pub max_frames: Option<usize>,
    /// Maximum audio channels (`None` = unbounded).
    pub max_channels: Option<usize>,
}

/// Decoded audio stored in planar `f32` layout (`channels[ch][frame]`).
///
/// Every channel vector has the same length ([`Self::num_frames`]).
#[derive(Clone, Debug, PartialEq)]
pub struct DecodedAudio {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Planar channel sample buffers, nominally in `[-1.0, 1.0]`.
    pub channels: Vec<Vec<f32>>,
}

impl DecodedAudio {
    /// Number of audio channels.
    #[must_use]
    pub fn num_channels(&self) -> usize {
        self.channels.len()
    }

    /// Number of sample frames per channel (`0` if there are no channels).
    #[must_use]
    pub fn num_frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    /// Returns `true` if the decoded audio contains zero frames.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.num_frames() == 0
    }

    /// Duration in seconds (`0.0` when empty or `sample_rate == 0`).
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.num_frames() as f64 / f64::from(self.sample_rate)
    }

    /// Downmix all channels to mono via equal-weight arithmetic averaging.
    #[must_use]
    pub fn to_mono(&self) -> Vec<f32> {
        mix_to_mono(&self.channels)
    }

    /// Interleave all planar channels into a single frame-major `Vec<f32>`.
    ///
    /// # Errors
    ///
    /// Returns [`AudioIoError::InvalidLayout`] if channels have unequal lengths.
    pub fn to_interleaved(&self) -> Result<Vec<f32>, AudioIoError> {
        interleave(&self.channels)
    }
}

/// Decode an audio file on disk into planar `f32` channels.
///
/// Uses the filename extension (when present) as a format hint alongside
/// container probing.
///
/// # Errors
///
/// Returns an [`AudioIoError`] if the file cannot be opened, is empty, uses an
/// unsupported container/codec, or fails decoding.
pub fn decode_file(path: impl AsRef<Path>) -> Result<DecodedAudio, AudioIoError> {
    decode_file_with_limits(path, DecodeLimits::default())
}

/// Decode an audio file on disk while enforcing [`DecodeLimits`].
///
/// # Errors
///
/// Returns an [`AudioIoError`] on I/O failure, unsupported format, decode
/// error, or limit violation.
pub fn decode_file_with_limits(
    path: impl AsRef<Path>,
    limits: DecodeLimits,
) -> Result<DecodedAudio, AudioIoError> {
    let path = path.as_ref();
    let file = File::open(path)?;
    if file.metadata()?.len() == 0 {
        return Err(AudioIoError::EmptyInput);
    }
    let ext = path.extension().and_then(|s| s.to_str());
    decode_media_source(Box::new(file), ext, limits)
}

/// Decode an in-memory audio file buffer into planar `f32` channels.
///
/// Pass an optional file extension `hint` (such as `Some("wav")` or
/// `Some("flac")`); when `None`, container format is detected by probing bytes.
///
/// # Errors
///
/// Returns an [`AudioIoError`] if `bytes` is empty, uses an unsupported
/// container/codec, or fails decoding.
pub fn decode_bytes(bytes: &[u8], hint: Option<&str>) -> Result<DecodedAudio, AudioIoError> {
    decode_bytes_with_limits(bytes, hint, DecodeLimits::default())
}

/// Decode an in-memory audio file buffer while enforcing [`DecodeLimits`].
///
/// # Errors
///
/// Returns an [`AudioIoError`] if `bytes` is empty, uses an unsupported
/// container/codec, fails decoding, or exceeds `limits`.
pub fn decode_bytes_with_limits(
    bytes: &[u8],
    hint: Option<&str>,
    limits: DecodeLimits,
) -> Result<DecodedAudio, AudioIoError> {
    if bytes.is_empty() {
        return Err(AudioIoError::EmptyInput);
    }
    decode_owned(bytes.to_vec(), hint, limits)
}

/// Decode an owned audio byte buffer without making an extra copy.
///
/// # Errors
///
/// Returns an [`AudioIoError`] if `bytes` is empty, uses an unsupported
/// container/codec, fails decoding, or exceeds `limits`.
pub fn decode_owned(
    bytes: Vec<u8>,
    hint: Option<&str>,
    limits: DecodeLimits,
) -> Result<DecodedAudio, AudioIoError> {
    if bytes.is_empty() {
        return Err(AudioIoError::EmptyInput);
    }
    decode_media_source(Box::new(Cursor::new(bytes)), hint, limits)
}

/// Downmix planar channels to mono via equal-weight arithmetic averaging.
///
/// Returns an empty `Vec` if `channels` is empty or contains zero frames, and
/// clones channel 0 verbatim for mono inputs. When channel lengths differ,
/// downmixes across `min_ch(ch.len())` frames.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn mix_to_mono<S: AsRef<[f32]>>(channels: &[S]) -> Vec<f32> {
    match channels.len() {
        0 => Vec::new(),
        1 => channels[0].as_ref().to_vec(),
        n => {
            let frames = channels
                .iter()
                .map(|ch| ch.as_ref().len())
                .min()
                .unwrap_or(0);
            if frames == 0 {
                return Vec::new();
            }
            let inv = (n as f32).recip();
            let mut mono = vec![0.0_f32; frames];
            for ch in channels {
                let slice = &ch.as_ref()[..frames];
                for (dst, &s) in mono.iter_mut().zip(slice) {
                    *dst += s;
                }
            }
            for s in &mut mono {
                *s *= inv;
            }
            mono
        }
    }
}

/// Deinterleave a frame-major `f32` slice into `channels` planar vectors.
///
/// # Errors
///
/// Returns [`AudioIoError::InvalidLayout`] if `channels == 0` or
/// `interleaved.len()` is not an exact multiple of `channels`.
pub fn deinterleave(interleaved: &[f32], channels: usize) -> Result<Vec<Vec<f32>>, AudioIoError> {
    if channels == 0 {
        return Err(AudioIoError::InvalidLayout(
            "channel count must be at least 1",
        ));
    }
    if !interleaved.len().is_multiple_of(channels) {
        return Err(AudioIoError::InvalidLayout(
            "interleaved sample count must be divisible by channel count",
        ));
    }
    let frames = interleaved.len() / channels;
    let mut planar: Vec<Vec<f32>> = (0..channels).map(|_| Vec::with_capacity(frames)).collect();
    deinterleave_into(interleaved, &mut planar)?;
    Ok(planar)
}

/// Append frames from a frame-major interleaved slice into existing planar
/// channel buffers.
///
/// # Errors
///
/// Returns [`AudioIoError::InvalidLayout`] if `out` is empty or
/// `interleaved.len()` is not an exact multiple of `out.len()`.
pub fn deinterleave_into(interleaved: &[f32], out: &mut [Vec<f32>]) -> Result<(), AudioIoError> {
    let ch_count = out.len();
    if ch_count == 0 {
        return Err(AudioIoError::InvalidLayout(
            "destination channel slice must not be empty",
        ));
    }
    if !interleaved.len().is_multiple_of(ch_count) {
        return Err(AudioIoError::InvalidLayout(
            "interleaved sample count must be divisible by channel count",
        ));
    }
    let frames = interleaved.len() / ch_count;
    for ch in out.iter_mut() {
        ch.reserve(frames);
    }
    if ch_count == 1 {
        out[0].extend_from_slice(interleaved);
        return Ok(());
    }
    for frame in interleaved.chunks_exact(ch_count) {
        for (dst, &sample) in out.iter_mut().zip(frame) {
            dst.push(sample);
        }
    }
    Ok(())
}

/// Interleave planar channel slices into a single frame-major `Vec<f32>`.
///
/// # Errors
///
/// Returns [`AudioIoError::InvalidLayout`] if channels have unequal frame
/// counts.
pub fn interleave<S: AsRef<[f32]>>(channels: &[S]) -> Result<Vec<f32>, AudioIoError> {
    let ch_count = channels.len();
    if ch_count == 0 {
        return Ok(Vec::new());
    }
    let frames = channels[0].as_ref().len();
    if channels.iter().any(|ch| ch.as_ref().len() != frames) {
        return Err(AudioIoError::InvalidLayout(
            "all channels must have the same frame count",
        ));
    }
    if ch_count == 1 {
        return Ok(channels[0].as_ref().to_vec());
    }
    let total = frames
        .checked_mul(ch_count)
        .ok_or(AudioIoError::InvalidLayout("interleaved length overflow"))?;
    let mut out = Vec::with_capacity(total);
    for frame in 0..frames {
        for ch in channels {
            out.push(ch.as_ref()[frame]);
        }
    }
    Ok(out)
}

struct StreamParams {
    track_id: u32,
    sample_rate: Option<u32>,
    channels: Option<usize>,
    initial_cap: usize,
}

fn inspect_track(
    format: &dyn symphonia::core::formats::FormatReader,
    limits: DecodeLimits,
) -> Result<(StreamParams, symphonia::core::codecs::CodecParameters), AudioIoError> {
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL && t.codec_params.sample_rate.is_some())
        .or_else(|| {
            format
                .default_track()
                .filter(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        })
        .ok_or(AudioIoError::NoAudioTrack)?;

    let header_sr = track.codec_params.sample_rate;
    let header_ch = track.codec_params.channels.map(Channels::count);
    if let Some(0) = header_sr {
        return Err(AudioIoError::InvalidStream("sample rate must be non-zero"));
    }
    if let Some(ch) = header_ch {
        if ch == 0 {
            return Err(AudioIoError::InvalidStream(
                "channel count must be non-zero",
            ));
        }
        if let Some(max_ch) = limits.max_channels
            && ch > max_ch
        {
            return Err(AudioIoError::LimitExceeded {
                kind: "channels",
                actual: ch,
                limit: max_ch,
            });
        }
    }

    let initial_cap = track
        .codec_params
        .n_frames
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| {
            let capped = n.min(MAX_INITIAL_FRAME_RESERVE);
            limits.max_frames.map_or(capped, |limit| capped.min(limit))
        });

    Ok((
        StreamParams {
            track_id: track.id,
            sample_rate: header_sr,
            channels: header_ch,
            initial_cap,
        },
        track.codec_params.clone(),
    ))
}

fn append_decoded_packet(
    decoded: symphonia::core::audio::AudioBufferRef<'_>,
    limits: DecodeLimits,
    initial_cap: usize,
    sample_rate: &mut Option<u32>,
    channels: &mut Option<Vec<Vec<f32>>>,
    scratch: &mut Option<SampleBuffer<f32>>,
) -> Result<(), AudioIoError> {
    let n_frames = decoded.frames();
    if n_frames == 0 {
        return Ok(());
    }

    let spec = *decoded.spec();
    let pkt_ch = spec.channels.count();
    if spec.rate == 0 || pkt_ch == 0 {
        return Err(AudioIoError::InvalidStream(
            "packet reported zero sample rate or zero channels",
        ));
    }
    if let Some(max_ch) = limits.max_channels
        && pkt_ch > max_ch
    {
        return Err(AudioIoError::LimitExceeded {
            kind: "channels",
            actual: pkt_ch,
            limit: max_ch,
        });
    }

    match *sample_rate {
        Some(sr) if sr != spec.rate => {
            return Err(AudioIoError::InvalidStream(
                "sample rate changed mid-stream",
            ));
        }
        None => *sample_rate = Some(spec.rate),
        Some(_) => {}
    }

    let planar = channels.get_or_insert_with(|| {
        (0..pkt_ch)
            .map(|_| Vec::with_capacity(initial_cap))
            .collect()
    });
    if planar.len() != pkt_ch {
        return Err(AudioIoError::InvalidStream(
            "channel count changed mid-stream",
        ));
    }

    let new_frames = planar[0]
        .len()
        .checked_add(n_frames)
        .ok_or(AudioIoError::InvalidStream("frame count overflow"))?;
    if let Some(max_frames) = limits.max_frames
        && new_frames > max_frames
    {
        return Err(AudioIoError::LimitExceeded {
            kind: "frames",
            actual: new_frames,
            limit: max_frames,
        });
    }

    let needed_samples = n_frames
        .checked_mul(pkt_ch)
        .ok_or(AudioIoError::InvalidStream("sample count overflow"))?;
    let buf = match scratch.as_mut() {
        Some(existing) if existing.capacity() >= needed_samples => existing,
        _ => scratch.insert(SampleBuffer::new(
            u64::try_from(decoded.capacity()).unwrap_or(u64::MAX),
            spec,
        )),
    };
    buf.copy_planar_ref(decoded);
    let samples = buf.samples();
    for (ch_idx, dst) in planar.iter_mut().enumerate() {
        let start = ch_idx * n_frames;
        dst.extend_from_slice(&samples[start..start + n_frames]);
    }
    Ok(())
}

fn decode_media_source(
    source: Box<dyn MediaSource>,
    hint_ext: Option<&str>,
    limits: DecodeLimits,
) -> Result<DecodedAudio, AudioIoError> {
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    if let Some(ext) = hint_ext {
        let trimmed = ext.trim().trim_start_matches('.');
        if !trimmed.is_empty() {
            hint.with_extension(trimmed);
        }
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| AudioIoError::UnsupportedFormat(e.to_string()))?;

    let mut format = probed.format;
    let (params, codec_params) = inspect_track(format.as_ref(), limits)?;
    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|e| AudioIoError::UnsupportedFormat(e.to_string()))?;

    let mut sample_rate = params.sample_rate;
    let mut channels = params.channels.map(|ch| {
        (0..ch)
            .map(|_| Vec::with_capacity(params.initial_cap))
            .collect()
    });
    let mut scratch: Option<SampleBuffer<f32>> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                return Err(AudioIoError::InvalidStream(
                    "chained streams requiring decoder reset are not supported",
                ));
            }
            Err(err) => return Err(AudioIoError::Decode(err.to_string())),
        };

        if packet.track_id() != params.track_id {
            continue;
        }

        let audio = match decoder.decode(&packet) {
            Ok(audio) => audio,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                return Err(AudioIoError::InvalidStream(
                    "chained streams requiring decoder reset are not supported",
                ));
            }
            Err(err) => return Err(AudioIoError::Decode(err.to_string())),
        };

        append_decoded_packet(
            audio,
            limits,
            params.initial_cap,
            &mut sample_rate,
            &mut channels,
            &mut scratch,
        )?;
    }

    let sample_rate = sample_rate
        .filter(|&sr| sr > 0)
        .ok_or(AudioIoError::InvalidStream("unknown sample rate"))?;
    let channels = channels
        .filter(|ch| !ch.is_empty())
        .ok_or(AudioIoError::InvalidStream("unknown channel count"))?;

    Ok(DecodedAudio {
        sample_rate,
        channels,
    })
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DecodedAudio>();
    assert_send_sync::<DecodeLimits>();
    assert_send_sync::<AudioIoError>();
};

#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn encode_hound_wav_f32(sample_rate: u32, channels: &[&[f32]]) -> Vec<u8> {
        let ch_u16 = u16::try_from(channels.len()).expect("channel count fits u16");
        let frames = channels[0].len();
        let spec = hound::WavSpec {
            channels: ch_u16,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("wav writer");
            for f in 0..frames {
                for ch in channels {
                    writer.write_sample(ch[f]).expect("write f32 sample");
                }
            }
            writer.finalize().expect("finalize wav");
        }
        cursor.into_inner()
    }

    #[allow(clippy::cast_possible_truncation)]
    fn encode_hound_wav_pcm16(sample_rate: u32, channels: &[&[f32]]) -> Vec<u8> {
        let ch_u16 = u16::try_from(channels.len()).expect("channel count fits u16");
        let frames = channels[0].len();
        let spec = hound::WavSpec {
            channels: ch_u16,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("wav writer");
            for f in 0..frames {
                for ch in channels {
                    let q = (ch[f].clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
                    writer.write_sample(q).expect("write i16 sample");
                }
            }
            writer.finalize().expect("finalize wav");
        }
        cursor.into_inner()
    }

    #[allow(clippy::cast_possible_truncation)]
    fn encode_hound_wav_pcm24(sample_rate: u32, channels: &[&[f32]]) -> Vec<u8> {
        let ch_u16 = u16::try_from(channels.len()).expect("channel count fits u16");
        let frames = channels[0].len();
        let spec = hound::WavSpec {
            channels: ch_u16,
            sample_rate,
            bits_per_sample: 24,
            sample_format: hound::SampleFormat::Int,
        };
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("wav writer");
            let scale = f64::from((1_i32 << 23) - 1);
            for f in 0..frames {
                for ch in channels {
                    let q = (f64::from(ch[f].clamp(-1.0, 1.0)) * scale).round() as i32;
                    writer.write_sample(q).expect("write i24 sample");
                }
            }
            writer.finalize().expect("finalize wav");
        }
        cursor.into_inner()
    }

    /// Encode a minimal valid 16-bit big-endian uncompressed AIFF buffer for
    /// round-trip verification of the `aiff` feature without binary fixtures.
    #[allow(clippy::cast_possible_truncation)]
    fn encode_aiff_pcm16_48k_stereo(left: &[f32], right: &[f32]) -> Vec<u8> {
        assert_eq!(left.len(), right.len());
        let frames = u32::try_from(left.len()).unwrap();
        let ssnd_payload_bytes = 8 + frames * 4;
        // FORM header (12) + COMM chunk (26) + SSND chunk (8 + ssnd_payload_bytes)
        let form_size = 4 + 26 + 8 + ssnd_payload_bytes;
        let mut buf = Vec::with_capacity(usize::try_from(form_size).unwrap() + 8);
        buf.extend_from_slice(b"FORM");
        buf.extend_from_slice(&form_size.to_be_bytes());
        buf.extend_from_slice(b"AIFF");
        // COMM chunk: 18 bytes payload
        buf.extend_from_slice(b"COMM");
        buf.extend_from_slice(&18_u32.to_be_bytes());
        buf.extend_from_slice(&2_u16.to_be_bytes()); // channels
        buf.extend_from_slice(&frames.to_be_bytes()); // sample frames
        buf.extend_from_slice(&16_u16.to_be_bytes()); // sample size
        // 80-bit IEEE 754 extended representation of 48_000.0:
        // exponent = 16383 + 15 = 16398 = 0x400E, mantissa = 48000 << 48 = 0xBB80_0000_0000_0000
        buf.extend_from_slice(&[0x40, 0x0E, 0xBB, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // SSND chunk
        buf.extend_from_slice(b"SSND");
        buf.extend_from_slice(&ssnd_payload_bytes.to_be_bytes());
        buf.extend_from_slice(&0_u32.to_be_bytes()); // offset
        buf.extend_from_slice(&0_u32.to_be_bytes()); // block size
        for (&l, &r) in left.iter().zip(right) {
            let ql = (l.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
            let qr = (r.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
            buf.extend_from_slice(&ql.to_be_bytes());
            buf.extend_from_slice(&qr.to_be_bytes());
        }
        buf
    }

    #[test]
    fn round_trip_f32_wav_bytes_and_file_is_bit_exact() {
        let left: Vec<f32> = (0..512)
            .map(|i| (core::f32::consts::TAU * 440.0 * i as f32 / 48_000.0).sin() * 0.75)
            .collect();
        let right: Vec<f32> = (0..512)
            .map(|i| (core::f32::consts::TAU * 880.0 * i as f32 / 48_000.0).cos() * 0.5)
            .collect();

        let wav = encode_hound_wav_f32(48_000, &[&left, &right]);

        for hint in [Some("wav"), Some(".wav"), None] {
            let decoded = decode_bytes(&wav, hint).expect("decode f32 wav");
            assert_eq!(decoded.sample_rate, 48_000);
            assert_eq!(decoded.num_channels(), 2);
            assert_eq!(decoded.num_frames(), 512);
            assert!(!decoded.is_empty());
            assert!((decoded.duration_secs() - 512.0 / 48_000.0).abs() < 1e-12);

            for (i, (&got, &want)) in decoded.channels[0].iter().zip(&left).enumerate() {
                assert_eq!(got.to_bits(), want.to_bits(), "L sample {i} hint={hint:?}");
            }
            for (i, (&got, &want)) in decoded.channels[1].iter().zip(&right).enumerate() {
                assert_eq!(got.to_bits(), want.to_bits(), "R sample {i} hint={hint:?}");
            }

            let mono = decoded.to_mono();
            assert_eq!(mono.len(), 512);
            for (i, &m) in mono.iter().enumerate() {
                let want = f32::midpoint(left[i], right[i]);
                assert!((m - want).abs() < 1e-6, "mono sample {i}: {m} vs {want}");
            }
        }

        // Real file round-trip on disk via unique temp path.
        let tmp_path = std::env::temp_dir().join(format!(
            "moose_audio_io_roundtrip_{}.wav",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &wav).expect("write temp wav");
        let file_res = decode_file(&tmp_path);
        let _ = std::fs::remove_file(&tmp_path);
        let from_file = file_res.expect("decode_file");
        assert_eq!(from_file.sample_rate, 48_000);
        assert_eq!(from_file.channels, vec![left, right]);
    }

    #[test]
    fn round_trip_pcm16_and_pcm24_multichannel_wav() {
        let frames = 256;
        let ch0: Vec<f32> = (0..frames)
            .map(|i| (i as f32 / frames as f32) * 2.0 - 1.0)
            .collect();
        let ch1: Vec<f32> = (0..frames)
            .map(|i| 0.5 - (i as f32 / frames as f32))
            .collect();
        let ch2: Vec<f32> = (0..frames)
            .map(|i| if i % 2 == 0 { 0.25 } else { -0.25 })
            .collect();
        let ch3: Vec<f32> = vec![0.125; frames];

        // 16-bit PCM 4-channel @ 44.1 kHz
        let wav16 = encode_hound_wav_pcm16(44_100, &[&ch0, &ch1, &ch2, &ch3]);
        let d16 = decode_bytes(&wav16, Some("wav")).expect("decode pcm16");
        assert_eq!(d16.sample_rate, 44_100);
        assert_eq!(d16.num_channels(), 4);
        assert_eq!(d16.num_frames(), frames);
        for (c, want_ch) in [&ch0, &ch1, &ch2, &ch3].iter().enumerate() {
            for (i, (&got, &want)) in d16.channels[c].iter().zip(want_ch.iter()).enumerate() {
                assert!(
                    (got - want).abs() < 1e-4,
                    "pcm16 ch {c} frame {i}: got {got}, want {want}"
                );
            }
        }
        let mono16 = d16.to_mono();
        for (i, &m) in mono16.iter().enumerate() {
            let want = 0.25 * (ch0[i] + ch1[i] + ch2[i] + ch3[i]);
            assert!((m - want).abs() < 1e-4, "4ch mono {i}: {m} vs {want}");
        }

        // 24-bit PCM mono @ 96 kHz
        let wav24 = encode_hound_wav_pcm24(96_000, &[&ch0]);
        let d24 = decode_bytes(&wav24, None).expect("decode pcm24");
        assert_eq!(d24.sample_rate, 96_000);
        assert_eq!(d24.num_channels(), 1);
        assert_eq!(d24.num_frames(), frames);
        for (i, (&got, &want)) in d24.channels[0].iter().zip(&ch0).enumerate() {
            assert!(
                (got - want).abs() < 1e-6,
                "pcm24 frame {i}: got {got}, want {want}"
            );
        }
        assert_eq!(d24.to_mono(), d24.channels[0]);
    }

    #[test]
    fn round_trip_aiff_pcm16_stereo() {
        let left: Vec<f32> = (0..128)
            .map(|i| (core::f32::consts::TAU * 500.0 * i as f32 / 48_000.0).sin() * 0.8)
            .collect();
        let right: Vec<f32> = left.iter().map(|&x| -0.5 * x).collect();
        let aiff = encode_aiff_pcm16_48k_stereo(&left, &right);

        let decoded = decode_bytes(&aiff, Some("aiff")).expect("decode aiff");
        assert_eq!(decoded.sample_rate, 48_000);
        assert_eq!(decoded.num_channels(), 2);
        assert_eq!(decoded.num_frames(), 128);
        for i in 0..128 {
            assert!((decoded.channels[0][i] - left[i]).abs() < 1e-4);
            assert!((decoded.channels[1][i] - right[i]).abs() < 1e-4);
        }
    }

    #[test]
    fn decode_limits_and_error_paths_fail_cleanly() {
        assert!(matches!(
            decode_bytes(&[], Some("wav")),
            Err(AudioIoError::EmptyInput)
        ));
        assert!(matches!(
            decode_bytes(b"not an audio container", Some("wav")),
            Err(AudioIoError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            decode_file("/nonexistent/moose_audio_io_missing_file.wav"),
            Err(AudioIoError::Io(_))
        ));

        let data = vec![0.25_f32; 200];
        let wav = encode_hound_wav_f32(48_000, &[&data, &data]);
        assert!(matches!(
            decode_bytes_with_limits(
                &wav,
                Some("wav"),
                DecodeLimits {
                    max_frames: Some(100),
                    max_channels: None,
                }
            ),
            Err(AudioIoError::LimitExceeded {
                kind: "frames",
                actual: 200,
                limit: 100,
            })
        ));
        assert!(matches!(
            decode_bytes_with_limits(
                &wav,
                Some("wav"),
                DecodeLimits {
                    max_frames: None,
                    max_channels: Some(1),
                }
            ),
            Err(AudioIoError::LimitExceeded {
                kind: "channels",
                actual: 2,
                limit: 1,
            })
        ));
    }

    #[test]
    fn deinterleave_interleave_and_mono_helpers_round_trip() {
        let planar = vec![
            vec![1.0_f32, 2.0, 3.0, 4.0],
            vec![-1.0, -2.0, -3.0, -4.0],
            vec![0.5, 0.25, -0.25, -0.5],
        ];
        let interleaved = interleave(&planar).expect("interleave");
        assert_eq!(
            interleaved,
            vec![
                1.0, -1.0, 0.5, 2.0, -2.0, 0.25, 3.0, -3.0, -0.25, 4.0, -4.0, -0.5
            ]
        );
        let back = deinterleave(&interleaved, 3).expect("deinterleave");
        assert_eq!(back, planar);

        let audio = DecodedAudio {
            sample_rate: 48_000,
            channels: planar.clone(),
        };
        assert_eq!(audio.to_interleaved().unwrap(), interleaved);

        // Incremental deinterleave_into appends cleanly across chunks.
        let mut accum = vec![Vec::new(); 3];
        deinterleave_into(&interleaved[..6], &mut accum).unwrap();
        deinterleave_into(&interleaved[6..], &mut accum).unwrap();
        assert_eq!(accum, planar);

        // Invalid layouts return typed errors rather than panicking.
        assert!(matches!(
            deinterleave(&[1.0, 2.0], 0),
            Err(AudioIoError::InvalidLayout(_))
        ));
        assert!(matches!(
            deinterleave(&[1.0, 2.0, 3.0], 2),
            Err(AudioIoError::InvalidLayout(_))
        ));
        assert!(matches!(
            interleave(&[vec![1.0, 2.0], vec![1.0]]),
            Err(AudioIoError::InvalidLayout(_))
        ));
        let empty: &[Vec<f32>] = &[];
        assert_eq!(mix_to_mono(empty), [] as [f32; 0]);
        assert_eq!(interleave(empty).unwrap(), [] as [f32; 0]);
    }
}
