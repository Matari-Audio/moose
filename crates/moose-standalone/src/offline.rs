//! Offline render - `--no-playback --input-file in.wav --output-file out.wav`.
//!
//! Decodes the input WAV to channel-major buffers, hands the whole
//! thing to [`moose_driver::PluginDriver`] as an
//! [`InputSource::Buffer`] for a fixed duration, then writes the
//! captured output via [`moose_driver::DriverResult::write_wav`]. No threads, no
//! mpsc, no cpal. Disk slowness stretches render time but never
//! causes glitches. An optional `--sidechain-file` decodes into the
//! plugin's sidechain bus via the driver's `sidechain` source.
//!
//! Gated on `feature = "playback"`; called from `lib.rs::run_with`
//! when the user's flag combination resolves to offline mode (see
//! `cli.rs::HELP_PLAYBACK`).
//!
//! The driver lives in `moose-driver` so the same engine powers
//! tests (`moose-test::driver!`) and plugin authors writing custom
//! `main.rs` bins. This module just adapts the CLI input/output
//! shape to the driver's builder.
//!
//! Instrument support is disabled because instruments need a MIDI
//! input source (e.g. a MIDI file driver), which this offline path
//! doesn't expose.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use moose_core::bus::BusLayout;
use moose_core::cast::frame_count_f64;
use moose_core::config::ProcessMode;
use moose_core::export::PluginExport;
use moose_core::state::{
    RestoreError, deserialize_state, hash_plugin_id, migrate_to_current, restore_plugin,
};
use moose_driver::{InputSource, PluginDriver};
use moose_params::Params;

use crate::cli::Options;

/// Block size when `--buffer` isn't supplied. 1024 frames at
/// 48 kHz is ~21 ms - plenty of room for plugin work, small
/// enough that a tail-truncation loss is bounded.
const DEFAULT_BLOCK_SIZE: usize = 1024;

/// Drive the plugin against the input file and write the result
/// to the output file. Caller has already validated that both
/// `opts.input_file` and `opts.output_file` are `Some`.
///
/// # Errors
///
/// Returns `Err(String)` if `--input-file` / `--output-file` are
/// missing, the plugin declares no usable main input bus, reading or
/// restoring `--state` fails, or any `hound::WavReader` / `WavWriter`
/// step fails (open, decode, channel-count negotiation, write,
/// finalize).
pub fn render<P: PluginExport>(opts: &Options) -> Result<(), String>
where
    P::Params: 'static,
{
    let input_path = opts
        .input_file
        .as_deref()
        .ok_or("offline render requires --input-file")?;
    let output_path = opts
        .output_file
        .as_deref()
        .ok_or("offline render requires --output-file")?;
    let state_path = opts.state_path.as_deref();
    let state_bytes = state_path.map(load_state_bytes::<P>).transpose()?;

    let (file_sr, file_channels) = peek_wav_spec(input_path)?;
    let sample_rate = opts
        .sample_rate
        .map_or_else(|| f64::from(file_sr), f64::from);
    // Render in a declared plugin layout and adapt the input file to that
    // layout's MAIN width - never let the file's own width become the
    // main-bus width. The sidechain bus is appended right after the main
    // channels, so a file narrower or wider than the plugin's main bus
    // would otherwise shift the sidechain to the wrong flat offset (a mono
    // file into a stereo-main plugin would route sidechain L as the main
    // right channel). Prefer a layout whose main width already matches the
    // file so the common case never remixes; fall back to the first
    // declared layout otherwise. `channels` also drives the sidechain
    // offset and the output width.
    let layouts = P::bus_layouts();
    let (channels, sidechain_width) = resolve_render_layout(&layouts, file_channels)
        .ok_or("plugin declares no bus layout; cannot offline-render")?;
    if channels == 0 {
        return Err("plugin's main input bus has no channels; cannot offline-render".into());
    }
    let block_size = opts.buffer_size.map_or(DEFAULT_BLOCK_SIZE, |b| b as usize);

    eprintln!(
        "Offline render: {} → {} ({} Hz, {} ch main, block {} frames)",
        input_path.display(),
        output_path.display(),
        sample_rate,
        channels,
        block_size,
    );

    let input_buf = decode_wav_channel_major(input_path, sample_rate, channels)?;
    let total_frames = input_buf.first().map_or(0, std::vec::Vec::len);
    let duration = Duration::from_secs_f64(frame_count_f64(total_frames) / sample_rate);

    let sidechain_buf = match opts.sidechain_file.as_deref() {
        Some(path) if sidechain_width > 0 => {
            eprintln!(
                "Offline sidechain: {} → sidechain bus ({} ch)",
                path.display(),
                sidechain_width,
            );
            Some(decode_wav_channel_major(
                path,
                sample_rate,
                sidechain_width,
            )?)
        }
        Some(path) => {
            eprintln!(
                "--sidechain-file {} ignored: plugin has no sidechain input bus",
                path.display(),
            );
            None
        }
        None => None,
    };

    let started = Instant::now();

    let mut driver = PluginDriver::<P>::new()
        .sample_rate(sample_rate)
        .channels(channels)
        // Pin the sidechain width to the layout we selected, so the
        // driver's flat input matches even when that isn't layout 0.
        .sidechain_channels(sidechain_width)
        .block_size(block_size)
        .duration(duration)
        .process_mode(ProcessMode::Offline)
        .bpm(opts.bpm.unwrap_or(120.0))
        .input(InputSource::Buffer(input_buf));

    if let Some(sc) = sidechain_buf {
        driver = driver.sidechain(InputSource::Buffer(sc));
    }

    let restore_error: Rc<RefCell<Option<RestoreError>>> = Rc::new(RefCell::new(None));
    let preset = opts.preset.clone();
    if state_bytes.is_some() || preset.is_some() {
        let presets_dir = opts.presets_dir.clone();
        let restore_error_slot = Rc::clone(&restore_error);
        driver = driver.setup(move |plugin, _ctx| {
            if let Some(bytes) = state_bytes {
                if let Err(err) = restore_plugin(plugin, &bytes) {
                    *restore_error_slot.borrow_mut() = Some(err);
                    return;
                }
                // Match `PluginDriver::run` (which snaps after `state_file`)
                // and `audio.rs` so the first rendered block sees restored
                // parameter values rather than smoothers ramping from defaults.
                plugin.params().snap_smoothers();
            }
            // `--preset` layers on top of `--state` (full envelope, same as
            // windowed / headless).
            if let Some(sel) = preset {
                let store = crate::presets::store::<P>(presets_dir.as_deref());
                crate::presets::apply_selected(&store, plugin, &sel);
            }
        });
    }

    let result = driver.run();
    if let Some((path, err)) = state_path.zip(restore_error.borrow_mut().take()) {
        return Err(format!(
            "failed to restore state '{}': {err}",
            path.display()
        ));
    }
    result
        .write_wav(output_path)
        .map_err(|e| format!("WAV write failed: {e}"))?;

    let elapsed = started.elapsed();
    let render_secs = frame_count_f64(total_frames) / sample_rate;
    let speedup = render_secs / elapsed.as_secs_f64().max(1e-9);
    eprintln!(
        "Offline render: wrote {} frames in {:.2}s ({:.1}× real-time)",
        total_frames,
        elapsed.as_secs_f32(),
        speedup
    );

    Ok(())
}

/// Read and pre-validate a `--state` file before allocating audio
/// buffers or running [`PluginDriver`]. Accepts `.moosepreset` (and
/// legacy `.trucepreset`) containers and bare `.pluginstate` envelopes,
/// matching [`crate::state::load_into`].
fn load_state_bytes<P: PluginExport>(path: &Path) -> Result<Vec<u8>, String> {
    let raw = std::fs::read(path)
        .map_err(|e| format!("failed to read state file '{}': {e}", path.display()))?;
    let bytes = moose_utils::preset::parse_preset_file(&raw).map_or(raw, |(_, envelope)| envelope);
    let id = hash_plugin_id(P::info().clap_id);
    let mut parsed = deserialize_state(&bytes, id).ok_or_else(|| {
        format!(
            "failed to restore state '{}': {}",
            path.display(),
            RestoreError::Invalid
        )
    })?;
    migrate_to_current::<P>(&mut parsed).map_err(|e| {
        format!(
            "failed to restore state '{}': {}",
            path.display(),
            RestoreError::LoadState(e)
        )
    })?;
    Ok(bytes)
}

/// Channels of a layout's main (first) input bus.
fn main_bus_width(layout: &BusLayout) -> usize {
    layout
        .inputs
        .first()
        .map_or(0, |b| b.channels.channel_count() as usize)
}

/// Summed channels of a layout's non-main (sidechain / aux) input buses.
fn sidechain_bus_width(layout: &BusLayout) -> usize {
    layout
        .inputs
        .iter()
        .skip(1)
        .map(|b| b.channels.channel_count() as usize)
        .sum()
}

/// Pick the layout to render in and return `(main_width, sidechain_width)`.
/// Prefers a declared layout whose main width already equals the file's,
/// so the common case never up/down-mixes; falls back to the first
/// declared layout otherwise. The file is then adapted to `main_width`, so
/// the sidechain (appended after the main channels) always lands at the
/// right flat offset regardless of the file's own width. `None` only when
/// the plugin declares no layout at all.
fn resolve_render_layout(layouts: &[BusLayout], file_channels: usize) -> Option<(usize, usize)> {
    let layout = layouts
        .iter()
        .find(|l| main_bus_width(l) == file_channels)
        .or_else(|| layouts.first())?;
    Some((main_bus_width(layout), sidechain_bus_width(layout)))
}

/// Minimal WAV spec read - open, grab `(sample_rate, channels)`,
/// drop. Avoids decoding the entire file just to figure out
/// what target SR / channels to render at.
fn peek_wav_spec(path: &Path) -> Result<(u32, usize), String> {
    let reader = hound::WavReader::open(path)
        .map_err(|e| format!("could not open '{}': {e}", path.display()))?;
    let spec = reader.spec();
    Ok((spec.sample_rate, spec.channels as usize))
}

/// Decode `path` to channel-major `Vec<Vec<f32>>`, adapted to
/// `target_sr` / `target_channels`. Reuses [`crate::playback::PlaybackSource`]
/// for the format/SR/channel adapter logic - this drains the source
/// once into per-channel buffers sized to the file length.
fn decode_wav_channel_major(
    path: &Path,
    target_sr: f64,
    target_channels: usize,
) -> Result<Vec<Vec<f32>>, String> {
    use crate::playback::PlaybackSource;

    let source = PlaybackSource::from_wav(path, target_sr, target_channels)?;
    let total = source.total_frames();
    let mut out: Vec<Vec<f32>> = (0..target_channels).map(|_| vec![0.0_f32; total]).collect();
    source.mix_into(&mut out, total);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::resolve_render_layout;
    use moose_core::bus::{BusLayout, ChannelConfig};

    /// A mono source into a stereo-main + stereo-sidechain plugin must
    /// render at the plugin's declared main width (2), not the file's
    /// width (1) - otherwise the sidechain, appended after the main
    /// channels, would start at flat index 1 and alias the main right
    /// channel. The main file is up-mixed to stereo; the sidechain lands
    /// at index 2.
    #[test]
    fn mono_source_stereo_main_keeps_declared_width() {
        let layouts =
            [BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo)];
        assert_eq!(resolve_render_layout(&layouts, 1), Some((2, 2)));
    }

    /// A stereo source into a mono-main + stereo-sidechain plugin renders
    /// at the declared main width (1): the file is down-mixed to mono and
    /// the sidechain starts at flat index 1, not 2.
    #[test]
    fn stereo_source_mono_main_keeps_declared_width() {
        let layouts = [BusLayout::new()
            .with_input("Main", ChannelConfig::Mono)
            .with_output("Main", ChannelConfig::Mono)
            .with_sidechain_input("Sidechain", ChannelConfig::Stereo)];
        assert_eq!(resolve_render_layout(&layouts, 2), Some((1, 2)));
    }

    /// When a declared layout's main width already matches the file, it's
    /// preferred over the first layout so the common case never remixes.
    #[test]
    fn prefers_layout_matching_file_width() {
        let layouts = [
            BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo),
            BusLayout::new()
                .with_input("Main", ChannelConfig::Mono)
                .with_output("Main", ChannelConfig::Mono)
                .with_sidechain_input("Sidechain", ChannelConfig::Mono),
        ];
        // Mono file matches the second layout: main 1, sidechain 1.
        assert_eq!(resolve_render_layout(&layouts, 1), Some((1, 1)));
        // Stereo file matches the first layout: main 2, sidechain 2.
        assert_eq!(resolve_render_layout(&layouts, 2), Some((2, 2)));
    }

    /// No compatible layout: fall back to the first declared layout and
    /// adapt the file to its main width.
    #[test]
    fn falls_back_to_first_layout() {
        let layouts =
            [BusLayout::stereo().with_sidechain_input("Sidechain", ChannelConfig::Stereo)];
        // 6-channel file, no 6ch layout: use the first (stereo) layout.
        assert_eq!(resolve_render_layout(&layouts, 6), Some((2, 2)));
    }

    /// No declared layout at all yields `None` (render is rejected).
    #[test]
    fn no_layout_is_none() {
        assert_eq!(resolve_render_layout(&[], 2), None);
    }

    mod state_restore {
        use std::path::{Path, PathBuf};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        use moose_core::buffer::AudioBuffer;
        use moose_core::bus::BusLayout;
        use moose_core::config::AudioConfig;
        use moose_core::events::EventList;
        use moose_core::export::PluginExport;
        use moose_core::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
        use moose_core::meters::MeterStore;
        use moose_core::plugin::PluginRuntime;
        use moose_core::process::{ProcessContext, ProcessStatus};
        use moose_core::snapshot::SnapshotSlot;
        use moose_core::state::{StateLoadError, hash_plugin_id, serialize_state, snapshot_plugin};
        use moose_utils::preset::{PresetMeta, write_preset_file};

        use super::super::render;
        use crate::cli::Options;

        const GAIN_MAGIC: &[u8; 4] = b"GAIN";

        struct OfflineStateTestPlugin {
            params: Arc<moose_params::DynamicParams<0>>,
            meters: Arc<MeterStore>,
            snapshots: Arc<SnapshotSlot>,
            gain: f32,
        }

        impl PluginRuntime for OfflineStateTestPlugin {
            type Sample = f32;

            fn info() -> PluginInfo {
                PluginInfo {
                    name: "offline-state-test",
                    vendor: "test",
                    url: "test",
                    version: "0.0.0",
                    category: PluginCategory::Effect,
                    description: None,
                    clap_manual_url: None,
                    clap_support_url: None,
                    clap_features: &[],
                    accepts_midi_in: false,
                    emits_midi: false,
                    midi_input_dialect: MidiDialect::default(),
                    midi_output_dialect: MidiDialect::default(),
                    midi_input_ports: 0,
                    midi_output_ports: 0,
                    bundle_id: "test.offline.state",
                    vst3_id: "test.offline.state",
                    clap_id: "test.offline.state",
                    fourcc: *b"OfSt",
                    au_type: *b"aufx",
                    au_manufacturer: *b"Test",
                    vst3_subcategory: None,
                    preset_user_dir: None,
                    preset_extension: "test",
                    vst3_name: None,
                    clap_name: None,
                    au_name: None,
                    au3_name: None,
                    mute_preview_output: false,
                    automation: Automation::DEFAULT,
                    legacy_au_keys: &[],
                    legacy_aax_chunks: &[],
                }
            }

            fn bus_layouts() -> Vec<BusLayout> {
                vec![BusLayout::stereo()]
            }

            fn reset(&mut self, _: &AudioConfig) {}

            fn process(
                &mut self,
                buffer: &mut AudioBuffer<f32>,
                _events: &EventList,
                _ctx: &mut ProcessContext,
            ) -> ProcessStatus {
                let channels = buffer
                    .num_input_channels()
                    .min(buffer.num_output_channels());
                let frames = buffer.num_samples();
                for ch in 0..channels {
                    for i in 0..frames {
                        let sample = buffer.input(ch)[i];
                        buffer.output(ch)[i] = sample * self.gain;
                    }
                }
                ProcessStatus::Normal
            }

            fn save_state(&self) -> Vec<u8> {
                let mut out = Vec::with_capacity(8);
                out.extend_from_slice(GAIN_MAGIC);
                out.extend_from_slice(&self.gain.to_le_bytes());
                out
            }

            fn load_state(&mut self, data: &[u8]) -> Result<(), StateLoadError> {
                if data.len() != 8 || &data[..4] != GAIN_MAGIC {
                    return Err(StateLoadError::Malformed("bad gain blob"));
                }
                let bytes: [u8; 4] = data[4..8]
                    .try_into()
                    .map_err(|_| StateLoadError::Malformed("bad gain bytes"))?;
                self.gain = f32::from_le_bytes(bytes);
                Ok(())
            }
        }

        impl PluginExport for OfflineStateTestPlugin {
            type Params = moose_params::DynamicParams<0>;

            fn create() -> Self {
                Self {
                    params: Arc::new(moose_params::DynamicParams::default()),
                    meters: MeterStore::new(),
                    snapshots: SnapshotSlot::new(),
                    gain: 1.0,
                }
            }

            fn params(&self) -> &Self::Params {
                &self.params
            }

            fn params_arc(&self) -> Arc<Self::Params> {
                Arc::clone(&self.params)
            }

            fn meter_store(&self) -> Arc<MeterStore> {
                Arc::clone(&self.meters)
            }

            fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
                Arc::clone(&self.snapshots)
            }
        }

        struct TempDir {
            path: PathBuf,
        }

        impl TempDir {
            fn new(label: &str) -> Self {
                static NEXT_ID: AtomicU64 = AtomicU64::new(0);
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "moose-standalone-offline-{label}-{}-{id}",
                    std::process::id()
                ));
                std::fs::create_dir_all(&path).expect("create temp test dir");
                Self { path }
            }

            fn join(&self, name: &str) -> PathBuf {
                self.path.join(name)
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.path);
            }
        }

        fn write_stereo_f32_wav(path: &Path, frames: usize, sample: f32) {
            let spec = hound::WavSpec {
                channels: 2,
                sample_rate: 48_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(path, spec).expect("create input wav");
            for _ in 0..frames {
                writer.write_sample(sample).expect("write L");
                writer.write_sample(sample).expect("write R");
            }
            writer.finalize().expect("finalize input wav");
        }

        fn read_f32_samples(path: &Path) -> Vec<f32> {
            let mut reader = hound::WavReader::open(path).expect("open output wav");
            reader
                .samples::<f32>()
                .collect::<Result<Vec<_>, _>>()
                .expect("decode output wav")
        }

        fn offline_opts(
            input_path: PathBuf,
            output_path: PathBuf,
            state_path: Option<PathBuf>,
        ) -> Options {
            Options {
                headless: true,
                no_playback: true,
                input_file: Some(input_path),
                output_file: Some(output_path),
                state_path,
                ..Options::default()
            }
        }

        #[test]
        fn missing_state_file_returns_error_without_writing_wav() {
            let dir = TempDir::new("missing");
            let input_path = dir.join("in.wav");
            let output_path = dir.join("out.wav");
            let missing_state = dir.join("does-not-exist.pluginstate");
            write_stereo_f32_wav(&input_path, 64, 1.0);

            let opts = offline_opts(input_path, output_path.clone(), Some(missing_state.clone()));
            let err = render::<OfflineStateTestPlugin>(&opts)
                .expect_err("missing --state must return Err, not panic");
            assert!(
                err.contains(&missing_state.display().to_string()),
                "error should include the missing state path: {err}"
            );
            assert!(
                !output_path.exists(),
                "no output WAV should be written when --state is missing"
            );
        }

        #[test]
        fn corrupt_state_file_returns_error_without_writing_wav() {
            let dir = TempDir::new("corrupt");
            let input_path = dir.join("in.wav");
            let output_path = dir.join("out.wav");
            let corrupt_state = dir.join("corrupt.pluginstate");
            write_stereo_f32_wav(&input_path, 64, 1.0);
            std::fs::write(&corrupt_state, b"definitely-not-a-moose-envelope")
                .expect("write corrupt state");

            let opts = offline_opts(input_path, output_path.clone(), Some(corrupt_state.clone()));
            let err = render::<OfflineStateTestPlugin>(&opts)
                .expect_err("corrupt --state must return Err, not panic");
            assert!(
                err.contains(&corrupt_state.display().to_string()),
                "error should include the corrupt state path: {err}"
            );
            assert!(
                !output_path.exists(),
                "no output WAV should be written when --state is corrupt"
            );
        }

        #[test]
        fn rejected_extra_state_returns_error_without_writing_wav() {
            let dir = TempDir::new("rejected-extra");
            let input_path = dir.join("in.wav");
            let output_path = dir.join("out.wav");
            let bad_extra_state = dir.join("bad-extra.pluginstate");
            write_stereo_f32_wav(&input_path, 64, 1.0);
            let blob = serialize_state(
                hash_plugin_id(OfflineStateTestPlugin::info().clap_id),
                &[],
                &[],
                b"BAD!",
                &[],
            );
            std::fs::write(&bad_extra_state, blob).expect("write bad-extra state");

            let opts = offline_opts(
                input_path,
                output_path.clone(),
                Some(bad_extra_state.clone()),
            );
            let err = render::<OfflineStateTestPlugin>(&opts)
                .expect_err("plugin load_state rejection must return Err, not panic");
            assert!(
                err.contains(&bad_extra_state.display().to_string()),
                "error should include the state path: {err}"
            );
            assert!(
                err.contains("bad gain blob"),
                "error should surface the plugin's load_state reason: {err}"
            );
            assert!(
                !output_path.exists(),
                "no output WAV should be written when load_state rejects --state"
            );
        }

        #[test]
        fn valid_state_file_restores_and_renders_wav() {
            let dir = TempDir::new("valid");
            let input_path = dir.join("in.wav");
            let output_path = dir.join("out.wav");
            let state_path = dir.join("quarter.pluginstate");
            // 480 frames at 48 kHz is an exact 10 ms duration (no sub-ns rounding).
            write_stereo_f32_wav(&input_path, 480, 1.0);

            let mut plugin = OfflineStateTestPlugin::create();
            plugin.gain = 0.25;
            let blob = snapshot_plugin(&plugin);
            std::fs::write(&state_path, blob).expect("write valid state");

            let opts = offline_opts(input_path, output_path.clone(), Some(state_path));
            render::<OfflineStateTestPlugin>(&opts).expect("valid --state must render cleanly");

            let samples = read_f32_samples(&output_path);
            assert_eq!(samples.len(), 960);
            for (i, &sample) in samples.iter().enumerate() {
                assert!(
                    (sample - 0.25).abs() < 1e-6,
                    "sample {i}: expected restored gain 0.25, got {sample}"
                );
            }
        }

        #[test]
        fn valid_preset_container_state_file_restores_and_renders_wav() {
            let dir = TempDir::new("preset-container");
            let input_path = dir.join("in.wav");
            write_stereo_f32_wav(&input_path, 480, 1.0);

            let mut plugin = OfflineStateTestPlugin::create();
            plugin.gain = 0.25;
            let envelope = snapshot_plugin(&plugin);
            let meta = PresetMeta {
                name: "Quarter".to_string(),
                ..Default::default()
            };
            for ext in ["moosepreset", "trucepreset"] {
                let output_path = dir.join(&format!("out-{ext}.wav"));
                let state_path = dir.join(&format!("quarter.{ext}"));
                std::fs::write(&state_path, write_preset_file(&meta, &envelope))
                    .expect("write preset container state");

                let opts = offline_opts(input_path.clone(), output_path.clone(), Some(state_path));
                render::<OfflineStateTestPlugin>(&opts)
                    .expect("valid preset container --state must render cleanly");

                let samples = read_f32_samples(&output_path);
                assert_eq!(samples.len(), 960);
                for (i, &sample) in samples.iter().enumerate() {
                    assert!(
                        (sample - 0.25).abs() < 1e-6,
                        "ext={ext} sample {i}: expected restored gain 0.25, got {sample}"
                    );
                }
            }
        }

        #[test]
        fn state_file_is_preserved_when_preset_flag_is_also_set() {
            let dir = TempDir::new("state-and-preset");
            let input_path = dir.join("in.wav");
            let output_path = dir.join("out.wav");
            let state_path = dir.join("quarter.pluginstate");
            write_stereo_f32_wav(&input_path, 480, 1.0);

            let mut plugin = OfflineStateTestPlugin::create();
            plugin.gain = 0.25;
            std::fs::write(&state_path, snapshot_plugin(&plugin)).expect("write valid state");

            let mut opts = offline_opts(input_path, output_path.clone(), Some(state_path));
            // Preset does not match anything in the empty dir, so state must remain intact
            // (a second `driver.setup(...)` call would have overwritten the state restore closure).
            opts.preset = Some("nonexistent-preset".to_string());
            opts.presets_dir = Some(dir.path.clone());

            render::<OfflineStateTestPlugin>(&opts)
                .expect("valid --state + --preset must render cleanly");

            let samples = read_f32_samples(&output_path);
            assert_eq!(samples.len(), 960);
            for (i, &sample) in samples.iter().enumerate() {
                assert!(
                    (sample - 0.25).abs() < 1e-6,
                    "sample {i}: expected restored gain 0.25, got {sample}"
                );
            }
        }
    }
}
