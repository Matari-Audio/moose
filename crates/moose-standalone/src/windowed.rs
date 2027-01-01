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
use moose_core::export::PluginExport;
use moose_core::info::PluginCategory;
use moose_core::snapshot::SnapshotSlot;
use moose_core::tasks::AnyTaskSpawner;
use moose_params::Params;

use crate::audio::{self, InputController, MidiEvent, OutputController, StateLoader};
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
    // Before the audio device opens: that is where a broken setup fails on every start.
    moose_core::diagnostics::auto_dispatch_pending_reports(&diagnostics.plugin_id());
    let diag_handle = diagnostics.handle();

    #[cfg_attr(not(feature = "playback"), allow(unused_mut))]
    let mut audio_handles = match audio::start_audio_with_diagnostics::<P>(opts, &diag_handle) {
        Ok(h) => h,
        Err(e) => {
            moose_core::log_line!("Error: {e}");
            diag_handle.record_editor_close_ok();
            drop(diagnostics);
            // The reports of earlier failures are on their way; this may fail on every start.
            moose_core::diagnostics::wait_for_report_delivery(std::time::Duration::from_secs(3));
            std::process::exit(1);
        }
    };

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
        moose_core::log_line!("Plugin returned no editor - falling back to headless mode.");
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
    let qwerty_pending = Arc::clone(&audio_handles.qwerty_pending);
    let state_loader = audio_handles.state.clone();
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
            moose_core::log_line!("warning: could not install Ctrl-C handler: {e}");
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
            pending: Arc::clone(&qwerty_pending),
            transport: transport.clone(),
            input_ctrl: input_ctrl.clone(),
            output_ctrl: output_ctrl.clone(),
            is_effect,
            qwerty_enabled: Arc::clone(&qwerty_enabled),
            qwerty: keyboard::QwertyMidiState::new(),
            presets: crate::presets::PresetController::with_state_loader::<P>(
                Arc::clone(&plugin),
                opts.presets_dir.clone(),
                Some(state_loader.clone()),
            ),
        };
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<WaylandWake>();
        let key_tx = wake_tx.clone();
        let resize_tx = wake_tx.clone();
        let ctx = synthesize_editor_context::<P>(
            &plugin,
            &transport,
            state_loader.clone(),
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
                |event| match event {
                    WaylandLoopEvent::Key(kb) => keys.key(kb),
                    WaylandLoopEvent::Tick => {
                        keys.sync_and_drain();
                        false
                    }
                },
                std::time::Duration::from_millis(50),
            );
        } else {
            moose_core::log_line!("Error: could not open a Wayland window");
        }
        keys.release_all_held();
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
        moose_core::log_line!(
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
            let preset_ctrl = crate::presets::PresetController::with_state_loader::<P>(
                Arc::clone(&plugin),
                presets_dir,
                Some(state_loader.clone()),
            );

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
                state_loader.clone(),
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
                    pending: qwerty_pending,
                    transport,
                    input_ctrl,
                    output_ctrl,
                    is_effect,
                    qwerty_enabled,
                    qwerty: keyboard::QwertyMidiState::new(),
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
        Err(e) => moose_core::log_line!("Error: standalone window failed: {e}"),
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
        self.keys.sync_and_drain();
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
                self.keys.release_all_held();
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
            StandaloneWindowEvent::FocusChanged(false) => {
                self.keys.release_all_held();
                false
            }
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
enum WaylandLoopEvent<'a> {
    Key(&'a KeyboardEvent),
    Tick,
}

#[cfg(target_os = "linux")]
fn run_wayland_loop(
    editor: &mut dyn Editor,
    pending_resize: &PendingSize,
    wake_rx: &std::sync::mpsc::Receiver<WaylandWake>,
    mut on_event: impl FnMut(WaylandLoopEvent<'_>) -> bool,
    idle_interval: std::time::Duration,
) {
    let _ = on_event(WaylandLoopEvent::Tick);
    apply_wayland_pending_resize(editor, pending_resize);
    editor.idle();
    apply_wayland_pending_resize(editor, pending_resize);
    loop {
        match wake_rx.recv_timeout(idle_interval) {
            Ok(WaylandWake::Key(kb, reply)) => {
                let _ = reply.send(on_event(WaylandLoopEvent::Key(&kb)));
                let _ = on_event(WaylandLoopEvent::Tick);
                apply_wayland_pending_resize(editor, pending_resize);
                editor.idle();
                apply_wayland_pending_resize(editor, pending_resize);
            }
            Ok(WaylandWake::Resize) => {
                let _ = on_event(WaylandLoopEvent::Tick);
                apply_wayland_pending_resize(editor, pending_resize);
            }
            Ok(WaylandWake::Closed) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let _ = on_event(WaylandLoopEvent::Tick);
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
    qwerty: keyboard::QwertyMidiState,
    presets: crate::presets::PresetController,
}

impl Drop for Shortcuts {
    fn drop(&mut self) {
        self.release_all_held();
    }
}

impl Shortcuts {
    /// Release all currently held QWERTY notes (targeted Note-Offs only) and
    /// drain any deferred releases into the audio queue.
    fn release_all_held(&mut self) {
        self.qwerty.release_all_held(&self.pending);
    }

    /// Flush any deferred Note-Offs and release held notes if QWERTY mode was
    /// toggled off externally (e.g. via the native Settings menu).
    fn sync_and_drain(&mut self) {
        if !self.qwerty_enabled.load(Ordering::Relaxed) && self.qwerty.has_held_notes() {
            self.qwerty.release_all_held(&self.pending);
        } else {
            self.qwerty.drain_pending_releases(&self.pending);
        }
    }

    fn key(&mut self, kb: &KeyboardEvent) -> bool {
        self.qwerty.drain_pending_releases(&self.pending);

        // Always release a latched QWERTY note on key-up before checking
        // modifier shortcuts (e.g. holding KeyK, then pressing Ctrl, then
        // releasing KeyK must still emit Note-Off for the latched note).
        if kb.state == KeyState::Up && self.qwerty.release_held_key(kb.code, &self.pending) {
            return true;
        }

        if kb.state == KeyState::Down && kb.code == Code::KeyS && is_mod_pressed(kb.modifiers) {
            if !kb.repeat {
                if kb.modifiers.contains(Modifiers::SHIFT) {
                    self.presets.save_as();
                } else {
                    self.presets.save();
                }
            }
            return true;
        }

        if kb.state == KeyState::Down && kb.code == Code::Space {
            if !kb.repeat {
                self.transport.toggle_playing();
                vlog!(
                    "transport: {}",
                    if self.transport.is_playing() {
                        "playing"
                    } else {
                        "stopped"
                    }
                );
            }
            return true;
        }

        if kb.code == Code::KeyI && self.is_effect && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down && !kb.repeat {
                let want = !self.input_ctrl.is_enabled();
                if let Err(e) = self.input_ctrl.set_enabled(want) {
                    moose_core::log_line!("audio: {e}");
                }
                vlog!("mic: {} (request)", if want { "ON" } else { "OFF" });
            }
            return true;
        }

        if kb.code == Code::KeyO && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down && !kb.repeat {
                let want = !self.output_ctrl.is_enabled();
                self.output_ctrl.set_enabled(want);
                vlog!("output: {} (request)", if want { "ON" } else { "OFF" });
            }
            return true;
        }

        if kb.code == Code::KeyK && is_mod_pressed(kb.modifiers) {
            if kb.state == KeyState::Down && !kb.repeat {
                let want = !self.qwerty_enabled.load(Ordering::Relaxed);
                self.qwerty_enabled.store(want, Ordering::Relaxed);
                if !want {
                    self.release_all_held();
                }
                vlog!(
                    "computer keyboard: {} (request)",
                    if want { "ON" } else { "OFF" }
                );
            }
            return true;
        }

        let enabled = self.qwerty_enabled.load(Ordering::Relaxed);
        self.qwerty.handle_key(kb, enabled, &self.pending)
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
    snapshot_slot: Arc<SnapshotSlot>,
    transport: Transport,
    state: StateLoader,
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
        self.state.read_state(&self.plugin, &self.snapshot_slot)
    }

    fn set_state(&self, data: Vec<u8>) {
        self.state.enqueue(data);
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
    state: StateLoader,
    pending_resize: Arc<PendingSize>,
    resize_wake: Option<ResizeWake>,
    unhandled_key: Option<UnhandledKey>,
) -> PluginContext
where
    P::Params: 'static,
{
    let (params, tasks, snapshot_slot): (
        Arc<P::Params>,
        Option<AnyTaskSpawner>,
        Arc<SnapshotSlot>,
    ) = {
        let guard = plugin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            guard.params_arc(),
            guard.task_spawner(),
            guard.snapshot_slot(),
        )
    };
    let host = StandaloneHost {
        plugin: Arc::clone(plugin),
        params: Arc::clone(&params),
        snapshot_slot,
        transport: transport.clone(),
        state,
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
        let mut tick_count = 0usize;
        run_wayland_loop(
            &mut editor,
            &pending_resize,
            &rx,
            |event| match event {
                WaylandLoopEvent::Key(_) => {
                    key_count += 1;
                    true
                }
                WaylandLoopEvent::Tick => {
                    tick_count += 1;
                    false
                }
            },
            std::time::Duration::from_millis(10),
        );
        driver.join().expect("driver join");
        assert_eq!(key_count, 1);
        assert!(
            tick_count >= 3,
            "Wayland loop must run periodic tick/drain callbacks on wakeups and timeouts, got {tick_count}"
        );
        assert_eq!(editor.size(), (1280, 720));
        assert!(
            idle_calls.load(Ordering::Acquire) >= 3,
            "expected startup + timeout + key-wake idle() calls, got {}",
            idle_calls.load(Ordering::Acquire)
        );
    }
}

#[cfg(test)]
mod state_host_tests {
    use super::*;
    use std::sync::Condvar;

    struct LoadGate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl LoadGate {
        fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            }
        }

        fn enter_and_wait(&self, timeout: std::time::Duration) {
            let mut g = self.state.lock().unwrap();
            g.0 = true;
            self.cv.notify_all();
            let deadline = std::time::Instant::now() + timeout;
            while !g.1 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
                if res.timed_out() {
                    break;
                }
            }
        }

        fn wait_entered(&self, timeout: std::time::Duration) -> bool {
            let mut g = self.state.lock().unwrap();
            let deadline = std::time::Instant::now() + timeout;
            while !g.0 {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                if rem.is_zero() {
                    return false;
                }
                let (next, res) = self.cv.wait_timeout(g, rem).unwrap();
                g = next;
                if res.timed_out() {
                    return g.0;
                }
            }
            true
        }

        fn release(&self) {
            let mut g = self.state.lock().unwrap();
            g.1 = true;
            self.cv.notify_all();
        }
    }

    struct TestStatePlugin {
        params: Arc<moose_params::DynamicParams<0>>,
        meters: Arc<moose_core::meters::MeterStore>,
        snapshots: Arc<moose_core::snapshot::SnapshotSlot>,
        state: Vec<u8>,
        load_gate: Option<Arc<LoadGate>>,
        load_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
    }

    impl moose_core::plugin::PluginRuntime for TestStatePlugin {
        type Sample = f32;
        fn info() -> moose_core::info::PluginInfo {
            moose_core::info::PluginInfo {
                name: "StateHostTest",
                vendor: "Test",
                url: "",
                version: "0.0.1",
                category: moose_core::info::PluginCategory::Effect,
                description: None,
                clap_manual_url: None,
                clap_support_url: None,
                clap_features: &[],
                accepts_midi_in: false,
                emits_midi: false,
                midi_input_dialect: moose_core::info::MidiDialect::default(),
                midi_output_dialect: moose_core::info::MidiDialect::default(),
                midi_input_ports: 0,
                midi_output_ports: 0,
                bundle_id: "test.statehost",
                vst3_id: "test.statehost",
                clap_id: "test.statehost",
                fourcc: *b"StHs",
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
                automation: moose_core::info::Automation::DEFAULT,
                legacy_au_keys: &[],
                legacy_aax_chunks: &[],
            }
        }
        fn bus_layouts() -> Vec<moose_core::bus::BusLayout> {
            vec![moose_core::bus::BusLayout::stereo()]
        }
        fn reset(&mut self, _: &moose_core::config::AudioConfig) {}
        fn process(
            &mut self,
            _buffer: &mut moose_core::buffer::AudioBuffer<f32>,
            _events: &moose_core::events::EventList,
            _ctx: &mut moose_core::process::ProcessContext,
        ) -> moose_core::process::ProcessStatus {
            moose_core::process::ProcessStatus::Normal
        }
        fn save_state(&self) -> Vec<u8> {
            self.state.clone()
        }
        fn load_state(&mut self, data: &[u8]) -> Result<(), moose_core::state::StateLoadError> {
            *self.load_thread.lock().unwrap() = Some(std::thread::current().id());
            if let Some(gate) = self.load_gate.take() {
                gate.enter_and_wait(std::time::Duration::from_secs(5));
            }
            self.state = data.to_vec();
            Ok(())
        }
    }

    impl PluginExport for TestStatePlugin {
        type Params = moose_params::DynamicParams<0>;
        fn create() -> Self {
            Self {
                params: Arc::new(moose_params::DynamicParams::default()),
                meters: moose_core::meters::MeterStore::new(),
                snapshots: moose_core::snapshot::SnapshotSlot::new(),
                state: b"initial-host-state".to_vec(),
                load_gate: None,
                load_thread: Arc::new(Mutex::new(None)),
            }
        }
        fn params(&self) -> &Self::Params {
            &self.params
        }
        fn params_arc(&self) -> Arc<Self::Params> {
            Arc::clone(&self.params)
        }
        fn meter_store(&self) -> Arc<moose_core::meters::MeterStore> {
            Arc::clone(&self.meters)
        }
        fn snapshot_slot(&self) -> Arc<moose_core::snapshot::SnapshotSlot> {
            Arc::clone(&self.snapshots)
        }
    }

    #[test]
    fn get_state_does_not_block_or_return_empty_when_plugin_locked() {
        let plugin = Arc::new(Mutex::new(TestStatePlugin::create()));
        let initial = moose_core::export::read_custom_state_offthread(&*plugin.lock().unwrap());
        let (state_loader, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(moose_core::wrapper::PanicLatch::new()),
            initial,
        )
        .expect("spawn state worker");
        let transport = Transport::new(120.0, 48_000.0);
        let pending_resize = Arc::new(PendingSize::default());
        let ctx = synthesize_editor_context::<TestStatePlugin>(
            &plugin,
            &transport,
            state_loader.clone(),
            pending_resize,
            None,
            None,
        );

        let held = Arc::clone(&plugin);
        let release_gate = Arc::new(LoadGate::new());
        let holder_gate = Arc::clone(&release_gate);
        let holder = std::thread::spawn(move || {
            let _guard = held.lock().unwrap();
            holder_gate.enter_and_wait(std::time::Duration::from_secs(5));
        });
        assert!(release_gate.wait_entered(std::time::Duration::from_secs(2)));

        let start = std::time::Instant::now();
        let got = ctx.get_state();
        let elapsed = start.elapsed();
        // Bounded fallback must return promptly (~AUDIO_HANDSHAKE_WAIT = 50 ms)
        // while the holder is STILL holding the lock (well below the 5 s gate).
        assert!(
            !holder.is_finished(),
            "get_state must fall back without waiting for the long lock holder"
        );
        release_gate.release();
        holder.join().unwrap();

        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "StandaloneHost::get_state blocked UI thread for {elapsed:?}"
        );
        assert_eq!(got, b"initial-host-state");

        state_loader.shutdown();
        state_worker.join().unwrap();
    }

    #[test]
    fn standalone_host_slow_load_state_round_trips_without_blocking_ui() {
        let plugin = Arc::new(Mutex::new(TestStatePlugin::create()));
        let gate = Arc::new(LoadGate::new());
        let (initial, load_thread) = {
            let mut p = plugin.lock().unwrap();
            p.load_gate = Some(Arc::clone(&gate));
            (
                moose_core::export::read_custom_state_offthread(&*p),
                Arc::clone(&p.load_thread),
            )
        };
        let (state_loader, state_worker) = StateLoader::spawn(
            Arc::clone(&plugin),
            Arc::new(moose_core::wrapper::PanicLatch::new()),
            initial,
        )
        .expect("spawn state worker");
        let transport = Transport::new(120.0, 48_000.0);
        let pending_resize = Arc::new(PendingSize::default());
        let ctx = synthesize_editor_context::<TestStatePlugin>(
            &plugin,
            &transport,
            state_loader.clone(),
            pending_resize,
            None,
            None,
        );

        let ui_tid = std::thread::current().id();
        ctx.set_state(b"preset-v2".to_vec());
        assert!(
            gate.wait_entered(std::time::Duration::from_secs(2)),
            "state worker must start load_state off the UI thread"
        );

        // While the slow load_state holds the plugin mutex, get_state on the UI
        // thread must return promptly with the real state (never empty).
        let start = std::time::Instant::now();
        let during = ctx.get_state();
        let elapsed = start.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "get_state stalled UI thread for {elapsed:?} during slow load_state"
        );
        assert_eq!(during, b"preset-v2");

        gate.release();
        assert!(state_loader.wait_idle(std::time::Duration::from_secs(2)));
        assert_ne!(
            *load_thread.lock().unwrap(),
            Some(ui_tid),
            "load_state must not execute on the UI thread"
        );
        assert_eq!(ctx.get_state(), b"preset-v2");
        assert_eq!(plugin.lock().unwrap().state, b"preset-v2");

        state_loader.shutdown();
        state_worker.join().unwrap();
    }
}
