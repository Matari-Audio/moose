//! Headless GUI rendering for plugins.
//!
//! Drives a fresh plugin instance through `Editor::screenshot()` and
//! saves the resulting RGBA bytes as a PNG. No comparison, no
//! platform gating - that machinery lives in `moose-test`.
//!
//! Useful both as the render half of `moose_test::assert_screenshot`
//! and as a standalone capture path for `cargo moose screenshot` and
//! similar tooling that needs to produce a PNG without running through
//! the test harness.

#[cfg(feature = "screenshot")]
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::export::PluginExport;
use crate::state::restore_plugin;

/// Default scale factor used by all screenshot rendering when no
/// explicit override is supplied. Pinned to a `HiDPI` value so a
/// reference PNG baked on one host (CI runner, dev machine, headless
/// container) renders at the same physical dimensions on any other.
pub const DEFAULT_SCREENSHOT_SCALE: f64 = 2.0;

/// Process-wide screenshot scale override (f64 bits). Zero means "no
/// override active"; any non-zero value is consulted by editors during
/// headless screenshot capture.
static SCREENSHOT_SCALE_BITS: AtomicU64 = AtomicU64::new(0);

/// Read the active screenshot-scale override, if any.
#[must_use]
pub fn override_scale() -> Option<f64> {
    let bits = SCREENSHOT_SCALE_BITS.load(Ordering::Relaxed);
    if bits == 0 {
        return None;
    }
    let v = f64::from_bits(bits);
    (v.is_finite() && v > 0.0).then_some(v)
}

/// Scoped screenshot-scale override. Drop clears the override so live
/// (non-screenshot) editor construction afterwards goes back to the
/// host's main-screen DPI. Panic-safe: the override is cleared even
/// if rendering panics partway through.
struct ScreenshotScaleGuard;

impl ScreenshotScaleGuard {
    fn set(scale: f64) -> Self {
        let bits = if scale.is_finite() && scale > 0.0 {
            scale.to_bits()
        } else {
            0
        };
        SCREENSHOT_SCALE_BITS.store(bits, Ordering::Relaxed);
        Self
    }
}

impl Drop for ScreenshotScaleGuard {
    fn drop(&mut self) {
        SCREENSHOT_SCALE_BITS.store(0, Ordering::Relaxed);
    }
}

/// Drive a fresh plugin through `Editor::screenshot()` at the
/// default screenshot scale. See [`render_pixels_for_at_scale`] for
/// an explicit-scale entry point.
#[must_use]
pub fn render_pixels<P: PluginExport>() -> (Vec<u8>, u32, u32) {
    let mut plugin = P::create();
    plugin.init();
    render_pixels_for::<P>(&mut plugin)
}

/// Construct `P`, optionally restore a saved-state envelope
/// (`.pluginstate` bytes), then render at the default screenshot
/// scale. Used by the `__moose_screenshot` FFI so `cargo moose
/// screenshot --state` can capture the editor under arbitrary
/// pre-saved state without needing a test harness.
///
/// # Panics
///
/// Panics if restoring `state` fails, if `PluginExport::editor_builder()`
/// returns `None`, or if the editor's `screenshot()` method returns `None`.
#[must_use]
pub fn render_with_state<P: PluginExport>(state: Option<&[u8]>) -> (Vec<u8>, u32, u32) {
    render_with_state_at_scale::<P>(state, DEFAULT_SCREENSHOT_SCALE)
}

/// `render_with_state` variant that pins the render to an explicit
/// scale. Plumbed through the `__moose_screenshot` FFI so the CLI's
/// `--scale` flag and `ScreenshotTest::scale` can both reach the
/// editor's construction-time `EditorScale`.
///
/// # Panics
///
/// Panics if restoring `state` fails, if `PluginExport::editor_builder()`
/// returns `None`, or if the editor's `screenshot()` method returns `None`.
#[must_use]
pub fn render_with_state_at_scale<P: PluginExport>(
    state: Option<&[u8]>,
    scale: f64,
) -> (Vec<u8>, u32, u32) {
    let mut plugin = P::create();
    plugin.init();
    // `state` is a full `.pluginstate` envelope (magic + version +
    // plugin-id + param block + extra + persist), not the bare
    // `save_state` extra blob. `restore_plugin` parses the envelope
    // and restores params + persist before forwarding the extra to
    // `load_state`; passing the raw bytes to `load_state` would render
    // parameter defaults and reject the envelope as malformed.
    if let Some(bytes) = state
        && let Err(e) = restore_plugin(&mut plugin, bytes)
    {
        panic!("moose: screenshot state restore failed: {e}");
    }
    render_pixels_for_at_scale::<P>(&mut plugin, scale)
}

/// Render the given (already-mutated) plugin's editor at the
/// default screenshot scale. See [`render_pixels_for_at_scale`] for
/// an explicit-scale entry point.
///
/// # Panics
///
/// Panics if `PluginExport::editor_builder()` returns `None` or the
/// editor's `screenshot()` method returns `None`. Both panics name the
/// concrete `P` and point at the trait method to implement.
pub fn render_pixels_for<P: PluginExport>(plugin: &mut P) -> (Vec<u8>, u32, u32) {
    render_pixels_for_at_scale::<P>(plugin, DEFAULT_SCREENSHOT_SCALE)
}

/// Render the given (already-mutated) plugin's editor at an explicit
/// scale. The scale is published via [`override_scale`] for the
/// duration of the call so the editor picks up the screenshot scale
/// rather than the host's main-screen DPI. The override is cleared on
/// return - including on panic - so any subsequent live-editor
/// construction sees the regular platform scale.
///
/// Lets callers prepare plugin state - set params, load a state
/// blob, drive a `process()` block to populate meters - before the
/// editor renders. The `moose-test` `ScreenshotTest::setup` /
/// `state_file` paths and the `cargo moose screenshot --state` flag
/// both ride on this entry point.
///
/// # Panics
///
/// Panics if `PluginExport::editor_builder()` returns `None` or the
/// editor's `screenshot()` method returns `None`. Both panics name the
/// concrete `P` and point at the trait method to implement.
pub fn render_pixels_for_at_scale<P: PluginExport>(
    plugin: &mut P,
    scale: f64,
) -> (Vec<u8>, u32, u32) {
    let _scale_guard = ScreenshotScaleGuard::set(scale);
    let mut editor = plugin.editor_builder()(plugin.params_arc()).unwrap_or_else(|| {
        panic!(
            "plugin {} returned no editor: PluginExport::editor_builder() returned None. \
             Implement `fn editor(params)` on your plugin (for example with \
             `moose::morf::MorfEditor`) so screenshot rendering has something to draw.",
            std::any::type_name::<P>()
        )
    });
    // `PluginExport::Params` is the concrete params type the
    // `plugin!` macro wired up. Hand the editor the live params Arc
    // (so any state we pre-loaded into `plugin` flows through), erased
    // to the dyn `Params` trait the editor expects.
    let params: Arc<dyn moose_params::Params> = plugin.params_arc();
    editor.screenshot(params).unwrap_or_else(|| {
        panic!(
            "editor for {} returned None from Editor::screenshot(). \
             If this is a custom editor implementation, override \
             Editor::screenshot() to return RGBA pixels (`moose::morf::MorfEditor` \
             implements it automatically).",
            std::any::type_name::<P>()
        )
    })
}

/// Read an RGBA PNG from disk. Panics on I/O / decode error - the
/// caller (test or CLI) is expected to surface a meaningful message
/// in that case, so a crash here is sufficient for callers that
/// already failed `Path::exists()`.
///
/// # Panics
///
/// Panics if the file cannot be opened, the PNG header / info block
/// cannot be parsed, or the frame fails to decode. All panics include
/// the underlying error string and (where available) the path.
#[cfg(feature = "screenshot")]
#[must_use]
pub fn load_png(path: &Path) -> (Vec<u8>, u32, u32) {
    let file = std::fs::File::open(path)
        .unwrap_or_else(|e| panic!("Failed to open {}: {e}", path.display()));
    let decoder = png::Decoder::new(std::io::BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .unwrap_or_else(|e| panic!("Failed to read PNG info: {e}"));
    // `output_buffer_size()` is `None` for some interlaced PNGs the
    // png crate refuses to size up-front. Fall back to a generous
    // worst-case estimate (4 bytes/pixel × declared dimensions); the
    // subsequent `next_frame` will surface any real decode error.
    let info = reader.info();
    let buf_size = reader
        .output_buffer_size()
        .unwrap_or_else(|| (info.width as usize) * (info.height as usize) * 4);
    let mut buf = vec![0u8; buf_size];
    let info = reader
        .next_frame(&mut buf)
        .unwrap_or_else(|e| panic!("Failed to decode PNG frame: {e}"));
    buf.truncate(info.buffer_size());
    (buf, info.width, info.height)
}

/// Write RGBA bytes to a PNG with 144 DPI metadata so the file
/// renders at half pixel size in viewers and on GitHub.
///
/// # Panics
///
/// Panics if the file cannot be created, the PNG header cannot be
/// written, or the encoder rejects `pixels` (typically a length
/// mismatch versus `w * h * 4`).
#[cfg(feature = "screenshot")]
pub fn save_png(path: &Path, pixels: &[u8], w: u32, h: u32) {
    let file = std::fs::File::create(path)
        .unwrap_or_else(|e| panic!("Failed to create {}: {e}", path.display()));
    let mut encoder = png::Encoder::new(file, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_pixel_dims(Some(png::PixelDimensions {
        xppu: 5669, // 144 DPI in pixels per meter
        yppu: 5669,
        unit: png::Unit::Meter,
    }));
    let mut writer = encoder
        .write_header()
        .unwrap_or_else(|e| panic!("Failed to write PNG header: {e}"));
    writer
        .write_image_data(pixels)
        .unwrap_or_else(|e| panic!("Failed to write PNG data: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::AudioBuffer;
    use crate::config::AudioConfig;
    use crate::editor::{Editor, EditorBuilder, PluginContext, RawWindowHandle};
    use crate::events::EventList;
    use crate::info::{MidiDialect, PluginCategory, PluginInfo};
    use crate::meters::MeterStore;
    use crate::plugin::PluginRuntime;
    use crate::process::{ProcessContext, ProcessStatus};
    use crate::snapshot::SnapshotSlot;
    use crate::state::{StateLoadError, snapshot_plugin};
    use moose_params::{DynamicParams, Params, SlotDef, SlotRange};
    use std::sync::atomic::AtomicU32;

    const DEFAULT_GAIN: f64 = 0.25;
    const RESTORED_GAIN: f64 = 0.75;
    const RESTORED_CUSTOM_TAG: u32 = 0x5A17_C0DE;

    struct ScreenshotTestEditor {
        custom_tag: Arc<AtomicU32>,
    }

    impl Editor for ScreenshotTestEditor {
        fn size(&self) -> (u32, u32) {
            (5, 1)
        }

        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}

        fn close(&mut self) {}

        fn screenshot(&mut self, params: Arc<dyn Params>) -> Option<(Vec<u8>, u32, u32)> {
            let gain_id = params.param_infos()[0].id;
            let gain = params.get_normalized(gain_id).expect("gain param present");
            let tag = self.custom_tag.load(Ordering::Acquire);
            let scale = override_scale().unwrap_or(0.0);

            let mut pixels = Vec::with_capacity(20);
            pixels.extend_from_slice(&gain.to_le_bytes());
            pixels.extend_from_slice(&tag.to_le_bytes());
            pixels.extend_from_slice(&scale.to_le_bytes());
            Some((pixels, 5, 1))
        }
    }

    struct ScreenshotTestPlugin {
        params: Arc<DynamicParams<1>>,
        meters: Arc<MeterStore>,
        snapshot: Arc<SnapshotSlot>,
        custom_tag: Arc<AtomicU32>,
    }

    impl PluginRuntime for ScreenshotTestPlugin {
        type Sample = f32;

        fn info() -> PluginInfo {
            PluginInfo {
                name: "ScreenshotTest",
                vendor: "Test",
                url: "",
                version: "0.0.1",
                category: PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: MidiDialect::Midi1,
                midi_output_dialect: MidiDialect::Midi1,
                midi_input_ports: 0,
                midi_output_ports: 0,
                bundle_id: "com.test.screenshot",
                vst3_id: "com.test.screenshot",
                clap_id: "com.test.screenshot",
                fourcc: *b"Shot",
                au_type: *b"aufx",
                au_manufacturer: *b"Test",
                vst3_subcategory: None,
                preset_user_dir: None,
                preset_extension: "preset",
                vst3_name: None,
                clap_name: None,
                au_name: None,
                au3_name: None,
                mute_preview_output: false,
                automation: crate::Automation::DEFAULT,
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }

        fn reset(&mut self, _config: &AudioConfig) {}

        fn process(
            &mut self,
            _buffer: &mut AudioBuffer<f32>,
            _events: &EventList,
            _context: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }

        fn save_state(&self) -> Vec<u8> {
            self.custom_tag
                .load(Ordering::Acquire)
                .to_le_bytes()
                .to_vec()
        }

        fn load_state(&mut self, data: &[u8]) -> Result<(), StateLoadError> {
            let bytes: [u8; 4] = data
                .try_into()
                .map_err(|_| StateLoadError::Malformed("expected 4-byte custom tag"))?;
            self.custom_tag
                .store(u32::from_le_bytes(bytes), Ordering::Release);
            Ok(())
        }
    }

    impl PluginExport for ScreenshotTestPlugin {
        type Params = DynamicParams<1>;

        fn create() -> Self {
            let params = DynamicParams::<1>::new();
            let slot0 = params.slot(0).expect("slot 0 available");
            params.edit(|e| {
                e.bind(
                    slot0,
                    SlotDef::new("Gain", SlotRange::Linear { min: 0.0, max: 1.0 })
                        .with_default(DEFAULT_GAIN),
                );
            });
            Self {
                params: Arc::new(params),
                meters: MeterStore::new(),
                snapshot: SnapshotSlot::new(),
                custom_tag: Arc::new(AtomicU32::new(0)),
            }
        }

        fn params(&self) -> &DynamicParams<1> {
            &self.params
        }

        fn params_arc(&self) -> Arc<DynamicParams<1>> {
            Arc::clone(&self.params)
        }

        fn meter_store(&self) -> Arc<MeterStore> {
            Arc::clone(&self.meters)
        }

        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            Arc::clone(&self.snapshot)
        }

        fn editor_builder(&self) -> EditorBuilder<Self::Params> {
            let custom_tag = Arc::clone(&self.custom_tag);
            Box::new(move |_params| {
                Some(Box::new(ScreenshotTestEditor {
                    custom_tag: Arc::clone(&custom_tag),
                }))
            })
        }
    }

    fn decode_observation(pixels: &[u8]) -> (f64, u32, f64) {
        assert_eq!(pixels.len(), 20, "expected 5 RGBA pixels (20 bytes)");
        let gain = f64::from_le_bytes(pixels[0..8].try_into().unwrap());
        let tag = u32::from_le_bytes(pixels[8..12].try_into().unwrap());
        let scale = f64::from_le_bytes(pixels[12..20].try_into().unwrap());
        (gain, tag, scale)
    }

    #[test]
    fn render_with_state_restores_valid_pluginstate() {
        let mut src = ScreenshotTestPlugin::create();
        src.init();
        let gain_id = src.params().param_infos()[0].id;
        src.params().set_normalized(gain_id, RESTORED_GAIN);
        src.custom_tag.store(RESTORED_CUSTOM_TAG, Ordering::Release);
        let blob = snapshot_plugin(&src);

        let (default_pixels, w, h) = render_with_state::<ScreenshotTestPlugin>(None);
        assert_eq!((w, h), (5, 1));
        let (default_gain, default_tag, default_scale) = decode_observation(&default_pixels);
        assert!((default_gain - DEFAULT_GAIN).abs() < 1e-6);
        assert_eq!(default_tag, 0);
        assert!((default_scale - DEFAULT_SCREENSHOT_SCALE).abs() < 1e-6);

        let (restored_pixels, w, h) =
            render_with_state_at_scale::<ScreenshotTestPlugin>(Some(&blob), 1.5);
        assert_eq!((w, h), (5, 1));
        let (restored_gain, restored_tag, restored_scale) = decode_observation(&restored_pixels);
        assert!(
            (restored_gain - RESTORED_GAIN).abs() < 1e-6,
            "expected restored gain {RESTORED_GAIN}, got {restored_gain}"
        );
        assert_eq!(restored_tag, RESTORED_CUSTOM_TAG);
        assert!(
            (restored_scale - 1.5).abs() < 1e-6,
            "expected explicit scale 1.5, got {restored_scale}"
        );
    }

    #[test]
    #[should_panic(expected = "moose: screenshot state restore failed")]
    fn render_with_state_panics_on_corrupt_pluginstate() {
        let _ = render_with_state::<ScreenshotTestPlugin>(Some(b"not-a-valid-pluginstate"));
    }

    #[test]
    #[should_panic(expected = "moose: screenshot state restore failed")]
    fn render_with_state_at_scale_panics_on_truncated_pluginstate() {
        let mut src = ScreenshotTestPlugin::create();
        src.init();
        let blob = snapshot_plugin(&src);
        let truncated = &blob[..blob.len().min(12)];
        let _ = render_with_state_at_scale::<ScreenshotTestPlugin>(
            Some(truncated),
            DEFAULT_SCREENSHOT_SCALE,
        );
    }
}
