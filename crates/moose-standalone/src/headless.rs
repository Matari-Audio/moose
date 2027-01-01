//! Headless standalone: audio + MIDI device input, no window.

use std::sync::Arc;

use moose_core::export::PluginExport;

use crate::audio;
use crate::cli::Options;
use crate::midi;
use crate::vlog;

/// Run audio-only and block until SIGINT (or, when capturing a
/// finite `--input-file` to `--output-file`, until the input file
/// runs dry - at which point the capture sink is finalized and
/// the runner returns cleanly).
pub fn run<P: PluginExport>(opts: &Options) {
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
    let mut handles = match audio::start_audio_with_diagnostics::<P>(opts, &diag_handle) {
        Ok(h) => h,
        Err(e) => {
            moose_core::log_line!("Error: {e}");
            drop(diagnostics);
            // The reports of earlier failures are on their way; this may fail on every start.
            moose_core::diagnostics::wait_for_report_delivery(std::time::Duration::from_secs(3));
            std::process::exit(1);
        }
    };

    // MIDI device input (if requested and available). On success
    // this spawns a background thread that pushes events into
    // `handles.pending`.
    let (_midi_guard, _midi_ctrl) = midi::MidiInputThread::start(
        opts,
        usize::from(P::info().midi_input_ports),
        Arc::clone(&handles.pending),
    );

    let is_instrument = !handles.is_effect;
    vlog!("Plugin: {}", P::info().name);
    if is_instrument && opts.midi_inputs.is_empty() {
        // Soft warning - actionable, so always print.
        moose_core::log_line!(
            "(instrument; no --midi-input specified - plugin will \
             emit silence. Use --list-midi to see available devices.)"
        );
    }

    // Live capture (`--output-file` without a finite `--input-file`)
    // parks the main thread until Ctrl-C. Install a SIGINT handler so
    // that exit runs the capture finalize below - the default
    // disposition would kill the process mid-write and leave the WAV
    // header with placeholder chunk sizes (an unreadable file). The
    // handler runs on ctrlc's own thread, so flipping an atomic and
    // unparking main is safe here.
    #[cfg(feature = "playback")]
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(feature = "playback")]
    {
        let shutdown = Arc::clone(&shutdown);
        let main_thread = std::thread::current();
        if let Err(e) = ctrlc::set_handler(move || {
            shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
            main_thread.unpark();
        }) {
            moose_core::log_line!("warning: could not install Ctrl-C handler: {e}");
        }
    }

    // CI / test shape: real-time render of a finite input WAV to
    // an output WAV. Exit naturally on input EOF so the harness
    // doesn't have to send SIGINT (which would skip the WAV
    // header rewrite and leave a truncated file).
    #[cfg(feature = "playback")]
    let auto_exit_on_eof = opts.input_file.is_some() && opts.output_file.is_some();
    #[cfg(not(feature = "playback"))]
    let auto_exit_on_eof = false;

    if auto_exit_on_eof {
        // The render-to-file flow blocks until the input drains,
        // so a "starting" / "abort with Ctrl-C" hint is useful
        // enough to print unconditionally.
        moose_core::log_line!("Rendering input file to output file in real-time. Ctrl-C to abort.");
    } else {
        vlog!("Ctrl-C to quit.");
    }

    if auto_exit_on_eof {
        // Poll the playback cursor on a coarse cadence - a few
        // hundred ms of post-EOF padding is fine and keeps this
        // loop off the hot path. The audio thread keeps draining
        // the file until it saturates; we wait a little after EOF
        // so the final block makes it through cpal + the capture
        // channel.
        #[cfg(feature = "playback")]
        if let Some(src) = handles.playback.clone() {
            while !src.is_eof() && !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    } else {
        // Block the main thread until SIGINT. cpal drives audio from
        // its own thread, so parking main is enough. The Ctrl-C
        // handler flips `shutdown` and unparks us so the capture
        // finalize below runs.
        #[cfg(feature = "playback")]
        while !shutdown.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::park();
        }
        #[cfg(not(feature = "playback"))]
        loop {
            std::thread::park();
        }
    }

    // Finalize capture first (sets the shutdown flag, joins the
    // writer thread). This has to happen before `drop(handles)`
    // so the writer thread can finish writing whatever the audio
    // callback already submitted; setting the flag also stops
    // any further audio-thread submits, so subsequent cpal
    // callbacks (which may keep firing for a few hundred ms on
    // macOS) become no-ops on the capture path.
    #[cfg(feature = "playback")]
    if let Some(sink) = handles.capture.take() {
        sink.finalize();
    }
    drop(handles);
}
