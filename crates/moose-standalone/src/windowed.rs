//! Windowed standalone host.
//!
//! Opens an outer top-level window through [`StandaloneWindowHost`] and hosts
//! the plugin's own editor (obtained via `plugin.editor()`) as a child of it -
//! same contract CLAP / VST3 / AU follow. The plugin library is unchanged;
//! standalone is a "host" like any other.
//!
//! The outer window captures keyboard input so QWERTY keystrokes can be
//! translated into MIDI note events and `SPACE` / `S` / `Z` / `X` / `I` / `O` /
//! `K` hotkeys drive transport / presets / octave-shift / audio routing.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_queue::ArrayQueue;
use keyboard_types::{Code, KeyState, KeyboardEvent, Modifiers};

#[cfg(any(target_os = "windows", all(test, target_os = "linux")))]
use moose_core::editor::RawWindowHandle;
use moose_core::editor::{
    Editor, EditorBridge, EditorNotificationDelivery, HostContext, HostKeyModifiers, PendingSize,
    PluginContext, StandaloneKeyCode, StandaloneKeyEvent, StandaloneResizeLimits,
    StandaloneWindowContext, StandaloneWindowEvent, StandaloneWindowHandler, StandaloneWindowHost,
    StandaloneWindowOptions, default_standalone_window_host,
};
use moose_core::events::EventBody;
use moose_core::export::{PluginExport, read_custom_state_offthread};
use moose_core::info::PluginCategory;
use moose_core::tasks::AnyTaskSpawner;
use moose_params::Params;

use crate::audio::{self, InputController, MidiEvent, OutputController};
use crate::cli::Options;
use crate::keyboard;
use crate::midi::{MidiController, MidiInputThread};
use crate::transport::Transport;
use crate::vlog;

fn category_label(category: PluginCategory) -> &'static str {
    match category {
        PluginCategory::Effect => "effect",
        PluginCategory::Instrument => "instrument",
        PluginCategory::NoteEffect => "midi effect",
        PluginCategory::Analyzer => "analyzer",
        PluginCategory::Tool => "tool",
    }
}

fn editor_resize_limits(editor: &dyn Editor) -> StandaloneResizeLimits {
    let min = editor.min_size();
    let max = editor.max_size();
    StandaloneResizeLimits {
        min_size: (min.0 > 0 || min.1 > 0).then_some(min),
        max_size: (max.0 != u32::MAX || max.1 != u32::MAX).then_some(max),
        size_increment: editor.size_increment(),
        aspect_ratio: editor.aspect_ratio(),
    }
}

/// Run the plugin with a window, using the editor's [`StandaloneWindowHost`].
/// Blocks until the window closes.
pub fn run<P: PluginExport>(opts: &Options)
where
    P::Params: 'static,
{
    run_with_host::<P>(opts, None);
}

/// Run the plugin with a window using `window_host` (or the editor's default
/// [`StandaloneWindowHost`] when `None`). Blocks until the window closes.
///
/// # Panics
///
/// Panics if the audio start / transport / MIDI threads return a fatal error
/// with no recovery path.
#[allow(clippy::too_many_lines)]
pub fn run_with_host<P: PluginExport>(
    opts: &Options,
    window_host: Option<Box<dyn StandaloneWindowHost>>,
) where
    P::Params: 'static,
{
    vlog!("Plugin: {}", P::info().name);
    vlog!("Category: {}", category_label(P::info().category));

    let diagnostics = moose_core::diagnostics::SessionGuard::begin(
        moose_core::diagnostics::SessionInfo::from_plugin_info(
            &P::info(),
            &moose_core::info::HostIdentity::from_process(moose_core::info::HostFormat::Standalone),
        ),
    );
    let diag_handle = diagnostics.handle();

    #[cfg_attr(not(feature = "playback"), allow(unused_mut))]
    let mut audio_handles = match audio::start_audio_with_diagnostics::<P>(opts, &diag_handle) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Error: {e}");
            diag_handle.record_editor_close_ok();
            drop(diagnostics);
            std::process::exit(1);
        }
    };
    moose_core::diagnostics::auto_dispatch_pending_reports(&diagnostics.plugin_id());

    let (midi_thread, midi_ctrl) = MidiInputThread::start(
        opts,
        usize::from(P::info().midi_input_ports),
        Arc::clone(&audio_handles.pending),
    );

    let editor: Option<Box<dyn Editor>> = {
        let (build, params) = {
            let plugin = audio_handles
                .plugin
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (plugin.editor_builder(), plugin.params_arc())
        };
        build(params)
    };
    let Some(mut editor) = editor.filter(|editor| editor.has_ui()) else {
        eprintln!("Plugin returned no editor - falling back to headless mode.");
        drop((midi_thread, midi_ctrl));
        drop(audio_handles);
        drop(diagnostics);
        crate::headless::run::<P>(opts);
        return;
    };

    let (lw, lh) = editor.size();
    let editor_can_resize = editor.can_resize();
    let editor_can_maximize = editor.can_maximize();
    let initial_limits = editor_resize_limits(editor.as_ref());
    #[cfg(target_os = "macos")]
    let editor_min_max = (editor.min_size(), editor.max_size());

    let pending_resize = Arc::new(PendingSize::default());

    let plugin = Arc::clone(&audio_handles.plugin);
    let pending = Arc::clone(&audio_handles.pending);
    let pending_state = Arc::clone(&audio_handles.pending_state);
    let transport = audio_handles.transport.clone();

    let input_ctrl = audio_handles.input.clone();
    let output_ctrl = audio_handles.output.clone();
    let qwerty_enabled = Arc::new(AtomicBool::new(opts.qwerty_midi));
    let is_effect = audio_handles.is_effect;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let channels = audio_handles.channels;
    #[cfg(feature = "playback")]
    let capture = audio_handles.capture.take();

    #[cfg(feature = "playback")]
    {
        let shutdown = capture
            .as_ref()
            .map(super::playback::CaptureSink::shutdown_handle);
        let ctrlc_diag = diag_handle.clone();
        if let Err(e) = ctrlc::set_handler(move || {
            unsafe extern "C" {
                fn _exit(status: i32) -> !;
            }
            ctrlc_diag.record_editor_close_ok();
            if let Some(shutdown) = &shutdown {
                shutdown.finalize_blocking();
            }
            // SAFETY: immediate process termination from the ctrlc
            // thread once diagnostics are disarmed and any WAV capture
            // is byte-complete; nothing to unwind.
            unsafe { _exit(0) };
        }) {
            eprintln!("warning: could not install Ctrl-C handler: {e}");
        }
    }

    // No X server (a Wayland-only session): open the editor as a native
    // Wayland toplevel directly, forwarding unhandled keys to Shortcuts.
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && editor.supports_floating_wayland()
    {
        let mut keys = Shortcuts {
            pending: Arc::clone(&pending),
            transport: transport.clone(),
            input_ctrl: input_ctrl.clone(),
            output_ctrl: output_ctrl.clone(),
            is_effect,
            qwerty_enabled: Arc::clone(&qwerty_enabled),
            octave_offset: 0,
            presets: crate::presets::PresetController::new::<P>(
                Arc::clone(&plugin),
                opts.presets_dir.clone(),
            ),
        };
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<WaylandWake>();
        let key_tx = wake_tx.clone();
        let resize_tx = wake_tx.clone();
        let ctx = synthesize_editor_context::<P>(
            &plugin,
            &transport,
            Arc::clone(&pending_state),
            Arc::clone(&pending_resize),
            Some(Box::new(move || {
                let _ = resize_tx.send(WaylandWake::Resize);
            })),
            Some(Box::new(move |kb| {
                let (reply, answer) = std::sync::mpsc::sync_channel(1);
                key_tx.send(WaylandWake::Key(kb.clone(), reply)).is_ok()
                    && answer.recv().unwrap_or(false)
            })),
        );
        let closed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_tx.send(WaylandWake::Closed);
        });
        diag_handle.record_milestone(
            moose_core::diagnostics::Milestone::EditorOpenEnter,
            "standalone_wayland",
        );
        let wayland_opened = moose_core::diagnostics::with_active_session(&diag_handle, || {
            editor.open_floating_wayland(ctx, P::info().name, closed)
        });
        if wayland_opened {
            run_wayland_loop(
                editor.as_mut(),
                &pending_resize,
                &wake_rx,
                |kb| keys.key(kb),
                std::time::Duration::from_millis(50),
            );
        } else {
            eprintln!("Error: could not open a Wayland window");
        }
        drop(wake_rx);
        moose_core::diagnostics::with_active_session(&diag_handle, || {
            editor.close();
        });
        diag_handle.record_editor_close_ok();
        #[cfg(feature = "playback")]
        if let Some(capture) = capture {
            capture.finalize();
        }
        drop((midi_thread, midi_ctrl, input_ctrl, output_ctrl));
        drop(audio_handles);
        vlog!("Goodbye!");
        return;
    }

    let Some(host) = window_host
        .or_else(|| editor.standalone_window_host())
        .or_else(default_standalone_window_host)
    else {
        eprintln!(
            "Error: no standalone window host available for this editor - falling back to headless mode."
        );
        drop((editor, midi_thread, midi_ctrl, input_ctrl, output_ctrl));
        #[cfg(feature = "playback")]
        if let Some(capture) = capture {
            capture.finalize();
        }
        drop(audio_handles);
        drop(diagnostics);
        crate::headless::run::<P>(opts);
        return;
    };

    let window_options = StandaloneWindowOptions {
        title: P::info().name.to_owned(),
        size: (lw, lh),
        resizable: editor_can_resize,
        maximizable: editor_can_maximize,
        limits: initial_limits,
    };

    let presets_dir = opts.presets_dir.clone();
    let result = host.open_and_run(
        window_options,
        Box::new(move |window: &mut dyn StandaloneWindowContext| {
            let moose_parent = window.raw_window_handle();
            let preset_ctrl =
                crate::presets::PresetController::new::<P>(Arc::clone(&plugin), presets_dir);

            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let bus_layouts: Vec<(u16, u16)> = {
                let c16 = |c: u32| u16::try_from(c).unwrap_or(u16::MAX);
                P::bus_layouts()
                    .iter()
                    .map(|l| {
                        (
                            c16(l.total_input_channels()),
                            c16(l.total_output_channels()),
                        )
                    })
                    .collect()
            };

            #[cfg(target_os = "macos")]
            {
                crate::menu_macos::install(
                    P::info().name,
                    is_effect,
                    channels,
                    &input_ctrl,
                    &output_ctrl,
                    &midi_ctrl,
                    &preset_ctrl,
                    &qwerty_enabled,
                    &bus_layouts,
                );
            }

            #[cfg(target_os = "windows")]
            if let RawWindowHandle::Win32(hwnd) = moose_parent {
                crate::menu_windows::install(
                    hwnd,
                    P::info().name,
                    is_effect,
                    channels,
                    input_ctrl.clone(),
                    output_ctrl.clone(),
                    midi_ctrl.clone(),
                    preset_ctrl.clone(),
                    qwerty_enabled.clone(),
                    bus_layouts,
                );
            }

            let ctx = synthesize_editor_context::<P>(
                &plugin,
                &transport,
                Arc::clone(&pending_state),
                Arc::clone(&pending_resize),
                None,
                None,
            );

            // Inform the embedded editor of the window's Per-Monitor DPI scale before `open()`
            // on Windows so its child HWND fills the full DPI-scaled client area.
            #[cfg(target_os = "windows")]
            let initial_scale = {
                let scale = window.scale_factor();
                let scale = if scale.is_finite() && scale > 0.0 {
                    scale
                } else {
                    1.0
                };
                editor.set_scale_factor(scale);
                scale
            };

            diag_handle.record_milestone(
                moose_core::diagnostics::Milestone::EditorOpenEnter,
                "standalone",
            );
            moose_core::diagnostics::with_active_session(&diag_handle, || {
                editor.open(moose_parent, ctx);
            });

            Box::new(StandaloneHandler {
                editor,
                pending_resize,
                current_size: (lw, lh),
                #[cfg(target_os = "windows")]
                current_scale: initial_scale,
                #[cfg(target_os = "macos")]
                editor_reports_size: true,
                #[cfg(target_os = "macos")]
                editor_min_max,
                #[cfg(target_os = "linux")]
                last_limits: initial_limits,
                _plugin: plugin,
                keys: Shortcuts {
                    pending,
                    transport,
                    input_ctrl,
                    output_ctrl,
                    is_effect,
                    qwerty_enabled,
                    octave_offset: 0,
                    presets: preset_ctrl,
                },
                _midi_thread: midi_thread,
                _midi_ctrl: midi_ctrl,
                #[cfg(feature = "playback")]
                _capture: capture,
                diagnostics: diag_handle,
            })
        }),
    );

    match result {
        Ok(()) => diagnostics.record_editor_close_ok(),
        Err(e) => eprintln!("Error: standalone window failed: {e}"),
    }

    drop(audio_handles);
    vlog!("Goodbye!");
}

struct StandaloneHandler<P: PluginExport + 'static>
where
    P::Params: 'static,
{
    editor: Box<dyn Editor>,
    pending_resize: Arc<PendingSize>,
    current_size: (u32, u32),
    #[cfg(target_os = "windows")]
    current_scale: f64,
    #[cfg(target_os = "macos")]
    editor_reports_size: bool,
    #[cfg(target_os = "macos")]
    editor_min_max: ((u32, u32), (u32, u32)),
    #[cfg(target_os = "linux")]
    last_limits: StandaloneResizeLimits,
    _plugin: Arc<Mutex<P>>,
    keys: Shortcuts,
    _midi_thread: MidiInputThread,
    _midi_ctrl: MidiController,
    #[cfg(feature = "playback")]
    _capture: Option<crate::playback::CaptureSink>,
    #[cfg_attr(
        not(target_os = "linux"),
        allow(dead_code, reason = "explicitly cleared on Linux before _exit(0)")
    )]
    diagnostics: moose_core::diagnostics::SessionHandle,
}

impl<P: PluginExport + 'static> StandaloneWindowHandler for StandaloneHandler<P>
where
    P::Params: 'static,
{
    fn on_frame(&mut self, window: &mut dyn StandaloneWindowContext) {
        self.editor.idle();

        if let Some((w, h)) = self.pending_resize.take()
            && (w, h) != self.current_size
        {
            window.resize_logical(w, h);
            self.current_size = (w, h);
            let accepted = self.editor.set_size(w, h);
            #[cfg(target_os = "macos")]
            {
                self.editor_reports_size = accepted;
            }
            #[cfg(not(target_os = "macos"))]
            let _ = accepted;
        }

        #[cfg(target_os = "macos")]
        {
            let os_size = window.content_logical_size();
            if os_size.0 > 0 && os_size.1 > 0 {
                let ((min_w, min_h), (max_w, max_h)) = self.editor_min_max;
                let (min_w, min_h) = (min_w.max(1), min_h.max(1));
                let clamped = (
                    os_size.0.clamp(min_w, max_w.max(min_w)),
                    os_size.1.clamp(min_h, max_h.max(min_h)),
                );
                if clamped != os_size {
                    window.resize_logical(clamped.0, clamped.1);
                }
                if clamped != self.current_size {
                    self.current_size = clamped;
                    self.editor_reports_size = self.editor.set_size(clamped.0, clamped.1);
                }
                if self.editor.can_resize() {
                    let child_size = if self.editor_reports_size {
                        self.editor.size()
                    } else {
                        clamped
                    };
                    if child_size.0 > 0 && child_size.1 > 0 {
                        window.center_child(child_size);
                    }
                }
            }
        }

        #[cfg(target_os = "linux")]
        if self.editor.can_resize() {
            let limits = editor_resize_limits(self.editor.as_ref());
            if limits != self.last_limits {
                window.set_resize_limits(limits);
                self.last_limits = limits;
            }
            let child_size = self.editor.size();
            if child_size.0 > 0 && child_size.1 > 0 {
                window.center_child(child_size);
            }
        }
    }

    #[allow(clippy::items_after_statements)]
    fn on_event(
        &mut self,
        window: &mut dyn StandaloneWindowContext,
        event: StandaloneWindowEvent,
    ) -> bool {
        match event {
            StandaloneWindowEvent::CloseRequested => {
                // On Linux X11 + NVIDIA, letting XCloseDisplay unwind after a wgpu child
                // thread ran can segfault in the driver's Xlib extension teardown callback.
                // Finalize diagnostics and any WAV capture, then terminate cleanly via `_exit(0)`.
                #[cfg(target_os = "linux")]
                {
                    vlog!("Goodbye!");
                    self.diagnostics.record_editor_close_ok();
                    #[cfg(feature = "playback")]
                    #[allow(clippy::used_underscore_binding)]
                    if let Some(capture) = self._capture.take() {
                        capture.finalize();
                    }
                    unsafe extern "C" {
                        fn _exit(status: i32) -> !;
                    }
                    // SAFETY: `_exit` terminates the process immediately once diagnostics and
                    // WAV capture are finalized.
                    unsafe { _exit(0) };
                }
                #[cfg(not(target_os = "linux"))]
                {
                    true
                }
            }
            StandaloneWindowEvent::ScaleChanged(scale) => {
                #[cfg(target_os = "windows")]
                if scale.is_finite() && scale > 0.0 && (scale - self.current_scale).abs() > 1e-4 {
                    self.current_scale = scale;
                    self.editor.set_scale_factor(scale);
                    let (lw, lh) = self.current_size;
                    if lw > 0 && lh > 0 {
                        let _ = self.editor.set_size(lw, lh);
                    }
                }
                #[cfg(not(target_os = "windows"))]
                let _ = scale;
                false
            }
            StandaloneWindowEvent::Resized {
                physical_width,
                physical_height,
                scale_factor,
            } => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let (lw, lh) = if scale_factor.is_finite() && scale_factor > 0.0 {
                    (
                        (f64::from(physical_width) / scale_factor).round() as u32,
                        (f64::from(physical_height) / scale_factor).round() as u32,
                    )
                } else {
                    (physical_width, physical_height)
                };
                #[cfg(target_os = "windows")]
                let scale_changed = if scale_factor.is_finite()
                    && scale_factor > 0.0
                    && (scale_factor - self.current_scale).abs() > 1e-4
                {
                    self.current_scale = scale_factor;
                    self.editor.set_scale_factor(scale_factor);
                    true
                } else {
                    false
                };
                #[cfg(not(target_os = "windows"))]
                let scale_changed = false;

                if ((lw, lh) != self.current_size || scale_changed) && lw > 0 && lh > 0 {
                    self.current_size = (lw, lh);
                    let accepted = self.editor.set_size(lw, lh);
                    #[cfg(target_os = "macos")]
                    {
                        self.editor_reports_size = accepted;
                    }
                    #[cfg(not(target_os = "linux"))]
                    if accepted {
                        let (ew, eh) = self.editor.size();
                        if (ew, eh) != (lw, lh) && ew > 0 && eh > 0 {
                            self.current_size = (ew, eh);
                            window.resize_logical(ew, eh);
                        }
                    }
                    #[cfg(target_os = "linux")]
                    let _ = (accepted, window);
                }
                false
            }
            StandaloneWindowEvent::Key(ev) => self.keys.key(&standalone_key_to_kb(ev)),
            _ => false,
        }
    }
}

fn standalone_key_to_kb(ev: StandaloneKeyEvent) -> KeyboardEvent {
    let code = match ev.code {
        StandaloneKeyCode::KeyA => Code::KeyA,
        StandaloneKeyCode::KeyB => Code::KeyB,
        StandaloneKeyCode::KeyC => Code::KeyC,
        StandaloneKeyCode::KeyD => Code::KeyD,
        StandaloneKeyCode::KeyE => Code::KeyE,
        StandaloneKeyCode::KeyF => Code::KeyF,
        StandaloneKeyCode::KeyG => Code::KeyG,
        StandaloneKeyCode::KeyH => Code::KeyH,
        StandaloneKeyCode::KeyI => Code::KeyI,
        StandaloneKeyCode::KeyJ => Code::KeyJ,
        StandaloneKeyCode::KeyK => Code::KeyK,
        StandaloneKeyCode::KeyL => Code::KeyL,
        StandaloneKeyCode::KeyM => Code::KeyM,
        StandaloneKeyCode::KeyN => Code::KeyN,
        StandaloneKeyCode::KeyO => Code::KeyO,
        StandaloneKeyCode::KeyP => Code::KeyP,
        StandaloneKeyCode::KeyQ => Code::KeyQ,
        StandaloneKeyCode::KeyR => Code::KeyR,
        StandaloneKeyCode::KeyS => Code::KeyS,
        StandaloneKeyCode::KeyT => Code::KeyT,
        StandaloneKeyCode::KeyU => Code::KeyU,
        StandaloneKeyCode::KeyV => Code::KeyV,
        StandaloneKeyCode::KeyW => Code::KeyW,
        StandaloneKeyCode::KeyX => Code::KeyX,
        StandaloneKeyCode::KeyY => Code::KeyY,
        StandaloneKeyCode::KeyZ => Code::KeyZ,
        StandaloneKeyCode::Semicolon => Code::Semicolon,
        StandaloneKeyCode::Space => Code::Space,
        _ => Code::Unidentified,
    };
    KeyboardEvent {
        state: if ev.pressed {
            KeyState::Down
        } else {
            KeyState::Up
        },
        code,
        modifiers: host_mods_to_kb(ev.modifiers),
        repeat: ev.repeat,
        ..KeyboardEvent::default()
    }
}

fn host_mods_to_kb(mods: HostKeyModifiers) -> Modifiers {
    let mut out = Modifiers::empty();
    if mods.shift {
        out |= Modifiers::SHIFT;
    }
    if mods.ctrl {
        out |= Modifiers::CONTROL;
    }
    if mods.alt {
        out |= Modifiers::ALT;
    }
    if mods.command {
        out |= Modifiers::META;
    }
    out
}

/// What the native Wayland window's thread tells the main thread.
#[cfg(target_os = "linux")]
enum WaylandWake {
    Key(KeyboardEvent, std::sync::mpsc::SyncSender<bool>),
    Resize,
    Closed,
}

#[cfg(target_os = "linux")]
fn apply_wayland_pending_resize(editor: &mut dyn Editor, pending_resize: &PendingSize) {
    if let Some((w, h)) = pending_resize.take() {
        let _ = editor.set_size(w, h);
    }
}

#[cfg(target_os = "linux")]
fn run_wayland_loop(
    editor: &mut dyn Editor,
    pending_resize: &PendingSize,
    wake_rx: &std::sync::mpsc::Receiver<WaylandWake>,
    mut on_key: impl FnMut(&KeyboardEvent) -> bool,
    idle_interval: std::time::Duration,
) {
    apply_wayland_pending_resize(editor, pending_resize);
    editor.idle();
    apply_wayland_pending_resize(editor, pending_resize);
    loop {
        match wake_rx.recv_timeout(idle_interval) {
            Ok(WaylandWake::Key(kb, reply)) => {
                let _ = reply.send(on_key(&kb));
                apply_wayland_pending_resize(editor, pending_resize);
                editor.idle();
                apply_wayland_pending_resize(editor, pending_resize);
            }
            Ok(WaylandWake::Resize) => {
                apply_wayland_pending_resize(editor, pending_resize);
            }
            Ok(WaylandWake::Closed) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                apply_wayland_pending_resize(editor, pending_resize);
                editor.idle();
                apply_wayland_pending_resize(editor, pending_resize);
                if !editor.is_open() {
                    break;
                }
            }
        }
    }
}

/// The standalone's keyboard: shortcuts (save, transport, mic, output,
/// QWERTY toggle) and, when on, the QWERTY note keys.
struct Shortcuts {
    pending: Arc<ArrayQueue<MidiEvent>>,
    transport: Transport,
    input_ctrl: InputController,
    output_ctrl: OutputController,
    is_effect: bool,
    qwerty_enabled: Arc<AtomicBool>,
    octave_offset: i8,
    presets: crate::presets::PresetController,
}

impl Shortcuts {
    fn key(&mut self, kb: &KeyboardEvent) -> bool {
        if kb.state == KeyState::Down && kb.repeat {
            return true;
        }

        if kb.state == KeyState::Down && kb.code == Code::KeyS && is_mod_pressed(kb.modifiers) {
            if kb.modifiers.contains(Modifiers::SHIFT) {
                self.presets.save_as();
            } else {
                self.presets.save();
            }
            return true;
        }

        if kb.state == KeyState::Down && kb.code == Code::Space {
            self.transport.toggle_playing();
            vlog!(
                "transport: {}",
                if self.transport.is_playing() {
                    "playing"
                } else {
                    "stopped"
                }
            );
            return true;
        }

        if kb.code == Code::KeyI && self.is_effect && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down {
                let want = !self.input_ctrl.is_enabled();
                if let Err(e) = self.input_ctrl.set_enabled(want) {
                    eprintln!("audio: {e}");
                }
                vlog!("mic: {} (request)", if want { "ON" } else { "OFF" });
            }
            return true;
        }

        if kb.code == Code::KeyO && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down {
                let want = !self.output_ctrl.is_enabled();
                self.output_ctrl.set_enabled(want);
                vlog!("output: {} (request)", if want { "ON" } else { "OFF" });
            }
            return true;
        }

        if kb.code == Code::KeyK && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down {
                let want = !self.qwerty_enabled.load(Ordering::Relaxed);
                self.qwerty_enabled.store(want, Ordering::Relaxed);
                vlog!(
                    "computer keyboard: {} (request)",
                    if want { "ON" } else { "OFF" }
                );
            }
            return true;
        }

        if !self.qwerty_enabled.load(Ordering::Relaxed) {
            return false;
        }

        if kb.state == KeyState::Down
            && let Some(shift) = keyboard::code_to_octave_shift(kb.code)
        {
            self.octave_offset = (self.octave_offset + shift).clamp(-3, 3);
            return true;
        }

        if let Some(note) = keyboard::code_to_midi_note(kb.code, self.octave_offset) {
            let body = match kb.state {
                KeyState::Down => EventBody::NoteOn {
                    group: 0,
                    channel: 0,
                    note,
                    velocity: 102,
                },
                KeyState::Up => EventBody::NoteOff {
                    group: 0,
                    channel: 0,
                    note,
                    velocity: 0,
                },
            };
            let _ = self.pending.force_push(MidiEvent { body, port: 0 });
            return true;
        }
        false
    }
}

/// macOS uses Cmd (`meta`); Linux/Windows use Ctrl.
fn is_mod_pressed(mods: Modifiers) -> bool {
    if cfg!(target_os = "macos") {
        mods.contains(Modifiers::META)
    } else {
        mods.contains(Modifiers::CONTROL)
    }
}

type UnhandledKey = Box<dyn Fn(&KeyboardEvent) -> bool + Send + Sync>;
type ResizeWake = Box<dyn Fn() + Send + Sync>;

struct StandaloneHost<P: PluginExport> {
    plugin: Arc<Mutex<P>>,
    params: Arc<P::Params>,
    transport: Transport,
    pending_state: Arc<ArrayQueue<Vec<u8>>>,
    pending_resize: Arc<PendingSize>,
    resize_wake: Option<ResizeWake>,
    unhandled_key: Option<UnhandledKey>,
}

impl<P: PluginExport> EditorBridge for StandaloneHost<P> {
    fn begin_edit(&self, _id: u32) {}

    fn set_param(&self, id: u32, normalized: f64) {
        self.params.set_normalized(id, normalized);
    }

    fn end_edit(&self, _id: u32) {}

    fn request_resize(&self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        self.pending_resize.stash(w, h);
        if let Some(wake) = &self.resize_wake {
            wake();
        }
        true
    }

    fn get_param(&self, id: u32) -> f64 {
        self.params.get_normalized(id).unwrap_or(0.0)
    }

    fn get_param_plain(&self, id: u32) -> f64 {
        self.params.get_plain(id).unwrap_or(0.0)
    }

    fn format_param(&self, id: u32) -> String {
        let value = self.params.get_plain(id).unwrap_or(0.0);
        self.params.format_value(id, value).unwrap_or_default()
    }

    fn get_meter(&self, id: u32) -> f32 {
        self.plugin.try_lock().map_or(0.0, |p| p.get_meter(id))
    }

    fn get_state(&self) -> Vec<u8> {
        self.plugin
            .lock()
            .map(|p| read_custom_state_offthread(&*p))
            .unwrap_or_default()
    }

    fn set_state(&self, data: Vec<u8>) {
        let _ = self.pending_state.force_push(data);
    }

    fn transport(&self) -> Option<moose_core::events::TransportInfo> {
        Some(self.transport.snapshot())
    }
}

impl<P: PluginExport> HostContext for StandaloneHost<P> {
    fn delivery(&self) -> EditorNotificationDelivery {
        EditorNotificationDelivery::QueuedAll
    }

    fn unhandled_key(&self, key: &KeyboardEvent) -> bool {
        self.unhandled_key.as_ref().is_some_and(|f| f(key))
    }
}

fn synthesize_editor_context<P: PluginExport>(
    plugin: &Arc<Mutex<P>>,
    transport: &Transport,
    pending_state: Arc<ArrayQueue<Vec<u8>>>,
    pending_resize: Arc<PendingSize>,
    resize_wake: Option<ResizeWake>,
    unhandled_key: Option<UnhandledKey>,
) -> PluginContext
where
    P::Params: 'static,
{
    let (params, tasks): (Arc<P::Params>, Option<AnyTaskSpawner>) = {
        let guard = plugin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (guard.params_arc(), guard.task_spawner())
    };
    let host = StandaloneHost {
        plugin: Arc::clone(plugin),
        params: Arc::clone(&params),
        transport: transport.clone(),
        pending_state,
        pending_resize,
        resize_wake,
        unhandled_key,
    };
    PluginContext::from_host(Arc::new(host), params as Arc<dyn Params>).with_tasks(tasks)
}

#[cfg(all(test, target_os = "linux"))]
mod wayland_idle_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct IdleCountingEditor {
        idle_calls: Arc<AtomicUsize>,
        size: Arc<Mutex<(u32, u32)>>,
    }

    impl Editor for IdleCountingEditor {
        fn size(&self) -> (u32, u32) {
            *self.size.lock().unwrap()
        }

        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}

        fn close(&mut self) {}

        fn idle(&mut self) {
            self.idle_calls.fetch_add(1, Ordering::Release);
        }

        fn set_size(&mut self, width: u32, height: u32) -> bool {
            *self.size.lock().unwrap() = (width, height);
            true
        }
    }

    #[test]
    fn run_wayland_loop_calls_idle_and_applies_pending_resize() {
        let idle_calls = Arc::new(AtomicUsize::new(0));
        let size = Arc::new(Mutex::new((800, 600)));
        let pending_resize = Arc::new(PendingSize::default());
        let mut editor = IdleCountingEditor {
            idle_calls: Arc::clone(&idle_calls),
            size: Arc::clone(&size),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let idle_ref = Arc::clone(&idle_calls);
        let size_ref = Arc::clone(&size);
        let pending_ref = Arc::clone(&pending_resize);

        let driver = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while idle_ref.load(Ordering::Acquire) < 2 {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(2),
                    "timeout waiting for idle()"
                );
                std::thread::yield_now();
            }
            assert_eq!(*size_ref.lock().unwrap(), (800, 600));
            pending_ref.stash(1024, 768);
            while *size_ref.lock().unwrap() != (1024, 768) {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(2),
                    "timeout waiting for Wayland pending_resize poll"
                );
                std::thread::yield_now();
            }
            pending_ref.stash(1280, 720);
            tx.send(WaylandWake::Resize).expect("send resize");
            while *size_ref.lock().unwrap() != (1280, 720) {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(2),
                    "timeout waiting for WaylandWake::Resize"
                );
                std::thread::yield_now();
            }
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let kb = KeyboardEvent::default();
            tx.send(WaylandWake::Key(kb, reply_tx)).expect("send key");
            assert!(reply_rx.recv().expect("key reply"));
            tx.send(WaylandWake::Closed).expect("send closed");
        });

        let mut key_count = 0usize;
        run_wayland_loop(
            &mut editor,
            &pending_resize,
            &rx,
            |_| {
                key_count += 1;
                true
            },
            std::time::Duration::from_millis(10),
        );
        driver.join().expect("driver join");
        assert_eq!(key_count, 1);
        assert_eq!(editor.size(), (1280, 720));
        assert!(
            idle_calls.load(Ordering::Acquire) >= 3,
            "expected startup + timeout + key-wake idle() calls, got {}",
            idle_calls.load(Ordering::Acquire)
        );
    }
}
