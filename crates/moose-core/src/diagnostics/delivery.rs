//! Sends every saved report and keeps each one until the server confirms it.
//!
//! The folder of saved reports is shared by every Matari plugin, so one sender empties all of it.
//! A plugin that crashes while it loads can never send its own report; the next plugin that does
//! load sends it. A report leaves the folder only when the server answers with the same report id,
//! or refuses it for good. After any other answer it stays, and the watchdog asks again, at
//! growing intervals, for as long as the process lives. While reporting is off, nothing is read or
//! sent.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::transport::{self, Delivery};
use super::{
    PendingCrashReport, lock_recover, platform, report_allowed_for_host_in,
    take_pending_crash_reports_in, upload_pending_report_item,
};

/// The wait after the first failed attempt. It doubles up to [`LONGEST_WAIT`].
const FIRST_WAIT: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_hours(6);

static WANTED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static RETRY: Mutex<Retry> = Mutex::new(Retry {
    at: None,
    wait: FIRST_WAIT,
});

struct Retry {
    at: Option<Instant>,
    wait: Duration,
}

/// Sends what is saved, on a background thread. Calls while one is running are not lost.
pub(super) fn request() {
    if !transport::auto_upload_allowed() || transport::resolved_endpoint().is_none() {
        return;
    }
    // `SeqCst` here and in `run`: each side writes one flag and reads the other, and one of them
    // must see the other's write.
    WANTED.store(true, Ordering::SeqCst);
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    // The host may unload the plugin while the thread is sending.
    if !crate::tasks::pin_module_for_shared_workers() {
        RUNNING.store(false, Ordering::SeqCst);
        return;
    }
    let started = std::thread::Builder::new()
        .name("moose-diag-upload".into())
        .spawn(run);
    if started.is_err() {
        RUNNING.store(false, Ordering::SeqCst);
        schedule(false);
    }
}

/// Watchdog thread: asks again once a failed attempt's wait is over.
pub(super) fn tick() {
    let due = {
        let mut retry = lock_recover(&RETRY);
        let due = retry.at.is_some_and(|at| Instant::now() >= at);
        if due {
            retry.at = None;
        }
        due
    };
    if due {
        request();
    }
}

fn run() {
    loop {
        WANTED.store(false, Ordering::SeqCst);
        let sent = transport::resolved_endpoint().is_none_or(|endpoint| {
            drain(&super::default_diagnostics_root(), false, |body, id| {
                transport::post_report(&endpoint, body, id)
            })
        });
        schedule(sent);
        RUNNING.store(false, Ordering::SeqCst);
        if !WANTED.load(Ordering::SeqCst) || RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
    }
}

/// Waits until nothing is being sent, for at most `limit`.
pub(super) fn wait(limit: Duration) {
    let end = Instant::now() + limit;
    while RUNNING.load(Ordering::SeqCst) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn schedule(sent: bool) {
    let mut retry = lock_recover(&RETRY);
    if sent {
        *retry = Retry {
            at: None,
            wait: FIRST_WAIT,
        };
    } else {
        retry.at = Some(Instant::now() + retry.wait);
        retry.wait = (retry.wait * 2).min(LONGEST_WAIT);
    }
}

/// Sends the reports of every plugin under `root`. `false` when some are still waiting.
///
/// One process at a time holds the folder, so two hosts never promote or send the same file.
/// After the user opts out it touches nothing, and stops at the next report if that happens while
/// it runs.
pub(super) fn drain(
    root: &Path,
    allow_test_harness: bool,
    mut send: impl FnMut(&[u8], &str) -> Delivery,
) -> bool {
    if !root.is_dir() || !transport::is_auto_upload_enabled_in(root) {
        return true;
    }
    let Ok(_lock) = crate::file::lock(&root.join("upload"), Duration::ZERO) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    let mut all_sent = true;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(plugin_id) = name.to_str() else {
            continue;
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || platform::sanitize_plugin_id(plugin_id) != plugin_id
        {
            continue;
        }
        if !transport::is_auto_upload_enabled_in(root) {
            return true;
        }
        for item in take_pending_crash_reports_in(root, plugin_id) {
            match send_one(root, item, allow_test_harness, &mut send) {
                Delivery::Confirmed | Delivery::Refused => {}
                // One report the server fails on must not hold back the rest.
                Delivery::Later => all_sent = false,
                Delivery::Unreachable => return false,
            }
        }
    }
    all_sent
}

fn send_one(
    root: &Path,
    item: PendingCrashReport,
    allow_test_harness: bool,
    send: impl FnOnce(&[u8], &str) -> Delivery,
) -> Delivery {
    // Read again before every request: the user may have turned reporting off since the last one.
    if !report_allowed_for_host_in(root, &item.report.host_process, allow_test_harness) {
        return Delivery::Refused;
    }
    // The folder can hold panics that plugin tests caused on purpose, from builds that did not yet
    // keep them out of it.
    if platform::is_test_harness_process_name(&item.report.host_process) {
        let _ = item.discard();
        return Delivery::Refused;
    }
    let epoch = transport::ui_health_consent_epoch();
    upload_pending_report_item(root, item, allow_test_harness, epoch, || {}, send)
}
