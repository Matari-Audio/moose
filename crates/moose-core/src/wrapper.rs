//! Helpers shared across format wrappers (CLAP, VST3, AU, standalone).
//!
//! Each wrapper still owns its format-specific descriptor types and
//! callback tables; those don't unify cleanly. What unifies is the
//! "boring" boundary glue: building `CStrings` from `ParamInfo`
//! fields, picking the default bus layout, and resolving install-time
//! name overrides.
//!
//! Each helper is a single small function so the wrappers stay
//! greppable - the per-format vtable construction code reads as
//! "for each param, get cstrings, build descriptor" without inlined
//! `CString::new(...).unwrap_or_default()` boilerplate.
//!
//! Adding a new format wrapper? Reach for these first; only fall back
//! to direct `CString::new` etc. when the format genuinely needs
//! something none of the other formats does.

use std::any::type_name;
use std::ffi::CString;
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};

use moose_params::ParamInfo;

use crate::diagnostics::{
    SessionGuard, SessionInfo, auto_dispatch_pending_reports, with_active_session,
};
use crate::events::{EventBody, RawMidi1};
use crate::export::PluginExport;

pub(crate) use plugin_cell::thread_token as current_thread_token;
pub use plugin_cell::{PluginCell, PluginGuard};

/// Length of a fixed-size MIDI 1 message, excluding `SysEx` and undefined statuses.
#[must_use]
pub fn midi1_message_len(status: u8) -> Option<usize> {
    match status {
        0xC0..=0xDF | 0xF1 | 0xF3 => Some(2),
        0x80..=0xBF | 0xE0..=0xEF | 0xF2 => Some(3),
        0xF6 | 0xF8 | 0xFA | 0xFB | 0xFC | 0xFE | 0xFF => Some(1),
        _ => None,
    }
}

/// Check the declared length and data bits without interpreting note semantics.
#[must_use]
pub fn raw_midi1_valid(message: RawMidi1) -> bool {
    let bytes = message.bytes();
    midi1_message_len(bytes[0]) == Some(bytes.len())
        && bytes.iter().skip(1).all(|byte| byte & 0x80 == 0)
}

/// Check representability before the MIDI 1 encoder masks out-of-range fields.
/// Byte transports cannot carry a nonzero UMP group.
#[must_use]
pub fn valid_midi1_channel_voice(body: &EventBody) -> bool {
    match *body {
        EventBody::NoteOn {
            group: 0,
            channel,
            note: data1,
            velocity: data2,
        }
        | EventBody::NoteOff {
            group: 0,
            channel,
            note: data1,
            velocity: data2,
        }
        | EventBody::Aftertouch {
            group: 0,
            channel,
            note: data1,
            pressure: data2,
        }
        | EventBody::ControlChange {
            group: 0,
            channel,
            cc: data1,
            value: data2,
        } => channel < 16 && data1 < 128 && data2 < 128,
        EventBody::ChannelPressure {
            group: 0,
            channel,
            pressure: data1,
        }
        | EventBody::ProgramChange {
            group: 0,
            channel,
            program: data1,
        } => channel < 16 && data1 < 128,
        EventBody::PitchBend {
            group: 0,
            channel,
            value,
        } => channel < 16 && value < 16_384,
        _ => false,
    }
}

/// Take ownership of the plugin for a **non-real-time** lifecycle callback
/// (host main thread). Uncontended entry takes no OS lock; if a misbehaving
/// host overlaps audio processing, this waits politely for the in-flight block
/// to finish. Real-time audio callbacks (`process`, audio-thread `reset`) MUST
/// use [`PluginCell::try_enter`] instead so the audio thread never parks.
pub fn enter_plugin<P>(plugin: &PluginCell<P>) -> PluginGuard<'_, P> {
    plugin.enter()
}

/// Read the plugin's custom-state blob for a host state save.
///
/// Reads the lock-free [`SnapshotSlot`](crate::snapshot::SnapshotSlot)
/// the audio thread publishes each block, and never takes the plugin
/// lock: a host save must not stall the audio thread, which holds that
/// lock for the whole block. A plugin with custom state publishes it
/// through `snapshot_into`; one that publishes nothing has no custom
/// state to save, so an empty blob is correct. The wrapper republishes
/// the snapshot after any state change applied outside `process` (an
/// inactive load), so an inactive save still returns live state. Params
/// are serialized separately (also lock-free).
#[must_use]
pub fn save_extra(snapshot: &crate::snapshot::SnapshotSlot) -> Vec<u8> {
    snapshot.read().unwrap_or_default()
}

/// How long a host-thread save or load waits for an **actively streaming**
/// audio thread to serve it at the next block boundary before falling back.
/// Sleeping, bypassed, suspended, or single-threaded hosts do not stall for
/// this duration (the wrapper checks the audio heartbeat and ownership cell
/// first and returns immediately when no other thread is pumping blocks).
pub const AUDIO_HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// Pop and apply one queued state load on the thread that owns the plugin,
/// record the result for a waiting host thread, and ask the shell for a
/// fresh snapshot at the end of the next `process`. `None` when nothing was
/// queued.
///
/// When the plugin opted into off-thread decoding
/// ([`PluginRuntime::decode_state`](crate::plugin::PluginRuntime::decode_state)),
/// the swap runs inside an [`RtSection`](crate::rt::RtSection) with zero
/// audio-thread allocations or deallocations: the displaced old state is
/// pushed into `queue`'s lock-free retirement channel to drop off the audio
/// thread. Otherwise `load_state` runs outside the real-time section for
/// backwards compatibility.
pub fn apply_queued_state<P: PluginExport>(
    plugin: &mut P,
    queue: &crate::state::StateLoadQueue,
) -> Option<Result<(), crate::state::StateLoadError>> {
    use moose_params::Params;

    let queued = queue.pop_queued()?;
    let load_id = queued.id;
    if queued.decoded.is_some() || queued.decoded_persist.is_some() {
        let slot = plugin.snapshot_slot();
        let has_extra = queued.state.extra.is_some();
        let mut decoded = queued.decoded;
        let mut decoded_persist = queued.decoded_persist;
        if decoded.is_some() || !has_extra {
            {
                let _rt = crate::rt::RtSection::enter();
                plugin.params().restore_values(&queued.state.params);
                plugin.params().snap_smoothers();
                if let Some(mut dp) = decoded_persist.take() {
                    plugin.apply_decoded_persist(&mut dp, queued.context);
                    queue.retire_decoded(dp);
                }
                if let Some(mut dec) = decoded.take() {
                    plugin.apply_decoded_state_with_context(&mut dec, queued.context);
                    queue.retire_decoded(dec);
                }
                if has_extra {
                    slot.mark_state_loaded();
                    queue.set_accepted_custom(load_id);
                }
                let ticket = slot.request_fresh();
                slot.record_load_ticket(load_id, ticket);
                queue.mark_applied_id(load_id, true);
            }
            return Some(Ok(()));
        }
        // Extra bytes still use legacy `load_state`, while persist decoded off-thread.
        if let Some(mut dp) = decoded_persist.take() {
            let _rt = crate::rt::RtSection::enter();
            plugin.apply_decoded_persist(&mut dp, queued.context);
            queue.retire_decoded(dp);
        }
    }
    let result = crate::state::try_apply_state_with_context(plugin, &queued.state, queued.context);
    // A rejected load is NOT rolled back here: restoring `#[persist]` takes
    // locks and allocates. `mark_applied_id(.., false)` records it, and the
    // host thread undoes it with `StateLoadQueue::rollback_failed`, keeping
    // any parameter edits made since the load.
    let slot = plugin.snapshot_slot();
    if result.is_ok() && queued.state.extra.is_some() {
        slot.mark_state_loaded();
        queue.set_accepted_custom(load_id);
    }
    let ticket = slot.request_fresh();
    slot.record_load_ticket(load_id, ticket);
    queue.mark_applied_id(load_id, result.is_ok());
    if result.is_err() {
        queue.request_rescan();
    }
    Some(result)
}

/// Settle a recall while the host owns the stopped plugin. A rejected
/// load may be left over from the last render block or discovered here.
/// Restore its parameters before publishing anything to the editor or host.
/// Formats with newer buffered edits can replay them after a successful load.
pub fn finish_queued_state<P: PluginExport>(
    plugin: &mut P,
    queue: &crate::state::StateLoadQueue,
    replay: impl FnOnce(u64),
) -> Option<Result<(), crate::state::StateLoadError>> {
    let applied = apply_queued_state(plugin, queue);
    let restored = queue.rollback_and_rescan(plugin.params());
    if matches!(applied, Some(Ok(()))) {
        replay(queue.applied_generation());
    }
    if restored || applied.is_some() {
        plugin.republish_snapshot();
    }
    applied
}

/// Load a host state into the plugin. With `can_own` (the wrapper is not
/// processing) the host thread takes the plugin and applies it now;
/// otherwise the state is queued for the audio thread. If another thread is
/// actively pumping audio blocks (measured via the audio heartbeat and
/// [`PluginCell::is_held_by_other_thread`]), this waits up to
/// [`AUDIO_HANDSHAKE_WAIT`] (woken immediately when the block finishes) so an
/// editor notified next reads the new state. On a sleeping, bypassed,
/// suspended, or single-threaded host, this returns `Ok(())` immediately
/// without stalling.
///
/// Params and `#[persist]` must already be applied (`read_and_apply_params`
/// / `apply_params`); `backup` is what they were before. When the plugin's
/// [`validate_state`](crate::plugin::PluginRuntime::validate_state),
/// [`decode_state`](crate::plugin::PluginRuntime::decode_state), or
/// `load_state` rejects the state, they are restored from `backup`, so the
/// load fails as a unit and the error is returned for the host. A load still
/// queued when this returns `Ok` reports its custom bytes on saves until it
/// lands (see [`custom_state_view`]).
///
/// # Errors
///
/// The plugin's `validate_state`, `decode_state`, or `load_state` error, when
/// it ran before this returned.
pub fn apply_or_queue_state<P: PluginExport>(
    plugin: &PluginCell<P>,
    params: &P::Params,
    slot: &crate::snapshot::SnapshotSlot,
    queue: &crate::state::StateLoadQueue,
    state: crate::state::DeserializedState,
    backup: &crate::state::ParamsBackup,
    can_own: bool,
) -> Result<(), crate::state::StateLoadError> {
    apply_or_queue_state_with_context(
        plugin,
        params,
        slot,
        queue,
        state,
        backup,
        can_own,
        crate::state::StateContext::Unknown,
    )
}

/// Context-aware variant of [`apply_or_queue_state`], passing the host-reported
/// [`StateContext`](crate::state::StateContext) to `validate_state_with_context`,
/// `decode_state_with_context`, `apply_decoded_state_with_context`, and
/// `load_state_with_context`.
///
/// # Errors
///
/// The plugin's validation, decode, or load error when it ran before returning.
#[allow(clippy::too_many_arguments)]
pub fn apply_or_queue_state_with_context<P: PluginExport>(
    plugin: &PluginCell<P>,
    params: &P::Params,
    slot: &crate::snapshot::SnapshotSlot,
    queue: &crate::state::StateLoadQueue,
    state: crate::state::DeserializedState,
    backup: &crate::state::ParamsBackup,
    can_own: bool,
    context: crate::state::StateContext,
) -> Result<(), crate::state::StateLoadError> {
    use moose_params::Params;

    // A load the audio thread rejected since the last host call is owed its
    // rollback before this one lands on top of it.
    queue.rollback_failed(params);
    // Host thread, before anything is applied or queued: a queued load may
    // answer the host before the audio thread runs, so validation and
    // off-thread decoding both run synchronously here.
    let decoded = if let Some(extra) = &state.extra {
        if let Err(err) = P::validate_state_with_context(extra, context) {
            backup.restore(params);
            return Err(err);
        }
        match P::decode_state_with_context(extra, context) {
            Ok(decoded) => decoded,
            Err(err) => {
                backup.restore(params);
                return Err(err);
            }
        }
    } else {
        None
    };
    // Off-thread decode for persisted (`#[persist]`) state so `moose::Plugin`
    // (`Lifecycle`) plugins—whose `state.extra` is `None`—can build derived DSP
    // state heap-in-place off-thread and swap it RT-safely on the audio thread.
    let decoded_persist = match P::decode_persist_state(params, &state.persist, context) {
        Ok(decoded_persist) => decoded_persist,
        Err(err) => {
            backup.restore(params);
            return Err(err);
        }
    };
    // `try_enter`: a CLAP `reset` may hold the cell on the audio thread
    // while stopped; then queue instead of panicking on an overlap.
    if can_own && let Some(mut instance) = plugin.try_enter() {
        // An older queued load is superseded by this one.
        if let Some(stale) = queue.pop() {
            queue.mark_applied(&stale, true);
        }
        queue.reclaim_retired();
        let has_custom_extra = state.extra.is_some();

        let result = if let Some(mut decoded) = decoded {
            instance.params().restore_values(&state.params);
            instance.params().snap_smoothers();
            if let Some(mut dp) = decoded_persist {
                instance.apply_decoded_persist(&mut dp, context);
            }
            instance.apply_decoded_state_with_context(&mut decoded, context);
            // `decoded` (holding the swapped-out old state) drops here on the host thread.
            Ok(())
        } else if !has_custom_extra && let Some(mut dp) = decoded_persist {
            instance.params().restore_values(&state.params);
            instance.params().snap_smoothers();
            instance.apply_decoded_persist(&mut dp, context);
            Ok(())
        } else {
            if let Some(mut dp) = decoded_persist {
                instance.apply_decoded_persist(&mut dp, context);
            }
            crate::state::try_apply_state_with_context(&mut *instance, &state, context)
        };
        if result.is_err() {
            backup.restore(params);
        } else if has_custom_extra {
            slot.mark_state_loaded();
            queue.set_accepted_custom(0);
        }
        instance.republish_snapshot();
        if result.is_ok()
            && let Some(extra) = state.extra
            && slot.read_current().is_none()
        {
            slot.store_pending_extra(extra);
        }
        return result;
    }
    let handle = queue.push_with_backup_decoded_persist_and_context(
        state,
        Some(backup.clone()),
        decoded,
        decoded_persist,
        context,
    );
    let audio_active = plugin.is_held_by_other_thread()
        || queue.is_audio_active_on_other_thread()
        || slot.is_audio_active_on_other_thread();
    if !audio_active {
        return Ok(());
    }
    match queue.wait_applied(&handle, AUDIO_HANDSHAKE_WAIT) {
        Some(false) => {
            queue.reclaim_retired();
            queue.rollback_failed(params);
            Err(crate::state::StateLoadError::Other(
                "plugin load_state rejected the state".into(),
            ))
        }
        // Applied: the audio thread requested a fresh snapshot right after
        // the apply and recorded its ticket before marking completion. Wait on
        // that original ticket so we don't wait for a second block if the
        // snapshot was already served.
        Some(true) => {
            queue.reclaim_retired();
            let ticket = slot
                .ticket_for_load(queue.id_of(&handle).unwrap_or(0))
                .unwrap_or_else(|| slot.request_fresh());
            // A late snapshot only delays freshness; the load itself landed.
            let _ = slot.wait_served(ticket, AUDIO_HANDSHAKE_WAIT);
            Ok(())
        }
        None => Ok(()),
    }
}

/// Custom state for a host save. With `can_own` the host thread takes the
/// plugin, applies any queued load, and serializes live state. Otherwise, if
/// another thread is actively pumping audio blocks, it asks the audio thread
/// for a fresh snapshot and waits up to [`AUDIO_HANDSHAKE_WAIT`]; if the host
/// is sleeping/bypassed/single-threaded or no block runs in time, it falls
/// back immediately to [`custom_state_view`].
///
/// Why a request instead of a lock: the audio thread never waits, and a
/// running audio thread serves the request within one block, so the host
/// gets live state without a dropout. Serializing on the audio thread only
/// happens on request, not every block.
pub fn custom_state_for_save<P: PluginExport>(
    plugin: &PluginCell<P>,
    slot: &crate::snapshot::SnapshotSlot,
    queue: &crate::state::StateLoadQueue,
    can_own: bool,
) -> Vec<u8> {
    custom_state_for_save_with_context(
        plugin,
        slot,
        queue,
        can_own,
        crate::state::StateContext::Unknown,
    )
}

/// Context-aware variant of [`custom_state_for_save`].
///
/// When the host thread owns the plugin (`can_own` or audio inactive with no
/// pending queued load), calls `save_state_with_context(context)` directly on
/// the host thread. While audio is actively processing, reads any pre-published
/// off-thread contextual snapshot (`SnapshotPublisher::publish_for_context`)
/// without touching the audio thread (zero audio-thread locks or allocations),
/// falling back to the ordinary snapshot lane when none is published.
pub fn custom_state_for_save_with_context<P: PluginExport>(
    plugin: &PluginCell<P>,
    slot: &crate::snapshot::SnapshotSlot,
    queue: &crate::state::StateLoadQueue,
    can_own: bool,
    context: crate::state::StateContext,
) -> Vec<u8> {
    if can_own && let Some(mut instance) = plugin.try_enter() {
        finish_queued_state(&mut *instance, queue, |_| {});
        queue.reclaim_retired();
        return crate::export::current_custom_state_with_context(&*instance, context)
            .or_else(|| slot.read_current())
            .or_else(|| queue.accepted_extra())
            .unwrap_or_default();
    }
    let audio_active = plugin.is_held_by_other_thread()
        || queue.is_audio_active_on_other_thread()
        || slot.is_audio_active_on_other_thread();
    // Stopped audio with a free cell: the live hook beats any cached
    // contextual snapshot, which may predate the current state.
    if !audio_active
        && context != crate::state::StateContext::Unknown
        && queue.unapplied().is_none()
        && let Some(instance) = plugin.try_enter()
        && let Some(contextual) = instance.save_state_with_context(context)
    {
        return contextual;
    }
    if context != crate::state::StateContext::Unknown
        && queue.unapplied().is_none()
        && let Some(contextual) = slot.read_context_offthread(context)
    {
        return contextual;
    }
    if !audio_active {
        return custom_state_view(slot, queue);
    }
    // If an off-thread snapshot is already published for the current load
    // generation and no queued load is waiting, return it directly without
    // touching the audio thread.
    if queue.unapplied().is_none()
        && let Some(offthread) = slot.read_offthread()
    {
        return offthread;
    }
    let wait_timeout = slot.handshake_timeout(AUDIO_HANDSHAKE_WAIT);
    let ticket = slot.request_fresh();
    let _ = slot.wait_served(ticket, wait_timeout);
    custom_state_view(slot, queue)
}

/// Custom state without touching the plugin: the bytes of a load still
/// waiting for the audio thread, else the last published snapshot. For
/// the editor's `get_state` and as the save fallback.
#[must_use]
pub fn custom_state_view(
    slot: &crate::snapshot::SnapshotSlot,
    queue: &crate::state::StateLoadQueue,
) -> Vec<u8> {
    match queue.unapplied() {
        Some(state) => state.extra.clone().unwrap_or_default(),
        None => slot
            .read_current()
            .or_else(|| queue.accepted_extra())
            .unwrap_or_default(),
    }
}

/// Plugin ownership cell, uniform across platforms: the audio thread owns
/// the plugin while processing, the host thread while stopped. Ownership
/// is one atomic flag plus a release-acquire handoff, so an uncontended
/// `enter` takes no OS lock. A spec-compliant host never overlaps the two
/// owners; when one does, `enter` parks until the other releases rather
/// than dropping the call (audit finding 8).
mod plugin_cell {
    use crate::sync::{AtomicBool, AtomicU64, Ordering};
    use std::cell::UnsafeCell;
    use std::marker::PhantomData;
    use std::ops::{Deref, DerefMut};
    use std::sync::Mutex;
    use std::thread::{self, Thread};

    /// Longest a waiting [`PluginCell::enter`] parks before it re-checks the
    /// cell on its own. The releasing owner unparks the waiter, so this only
    /// bounds a wake-up lost to a `try_lock` race on the waker slot.
    #[cfg(not(all(test, feature = "loom")))]
    const WAKE_BACKSTOP: std::time::Duration = std::time::Duration::from_millis(2);

    pub struct PluginCell<T> {
        data: UnsafeCell<T>,
        /// Release-acquire handoff counter. Each owner `Acquire`s on
        /// entry (observing the previous owner's writes) and `Release`s
        /// on exit (publishing its own), carrying the happens-before edge
        /// between the audio thread and the host thread.
        handoff: AtomicU64,
        /// Ownership flag; the only arbiter of who holds the cell.
        held: AtomicBool,
        /// Token of the thread holding the cell (0 when free), so `enter`
        /// can tell same-thread re-entry (a bug that would deadlock) from
        /// another thread's overlap (worth waiting out).
        owner: AtomicU64,
        /// A thread is parked in `enter` waiting for the cell.
        waiting: AtomicBool,
        /// The parked thread to wake. Written by waiters; the releasing
        /// owner only `try_lock`s it, so release never blocks.
        waker: Mutex<Option<Thread>>,
    }

    /// A never-zero per-thread token. `0` is reserved for "cell free", so
    /// the counter starts at 1.
    pub(crate) fn thread_token() -> u64 {
        // loom runs its model threads on one OS thread, so the token must
        // be per loom thread there or every thread would look like the owner.
        #[cfg(all(test, feature = "loom"))]
        use loom::thread_local;
        thread_local! {
            static TOKEN: u64 = {
                static NEXT: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            };
        }
        TOKEN.with(|&t| t)
    }

    // SAFETY: `T` is reached only through a guard, and `held` admits one
    // guard at a time - the same guarantee `Mutex<T>` gives, so
    // `Send`/`Sync` need only `T: Send`.
    unsafe impl<T: Send> Send for PluginCell<T> {}
    // SAFETY: Same as `Send`: shared access to `T` goes through a single guard at a time, so
    // `&PluginCell<T>` across threads only needs `T: Send`, like `Mutex<T>`.
    unsafe impl<T: Send> Sync for PluginCell<T> {}

    impl<T> PluginCell<T> {
        pub fn new(value: T) -> Self {
            Self {
                data: UnsafeCell::new(value),
                handoff: AtomicU64::new(0),
                held: AtomicBool::new(false),
                owner: AtomicU64::new(0),
                waiting: AtomicBool::new(false),
                waker: Mutex::new(None),
            }
        }

        /// Take ownership, waiting while another thread holds the cell.
        ///
        /// Intended for **non-real-time** lifecycle callbacks (host main thread).
        /// Real-time audio callbacks (`process`, audio-thread `reset`) MUST use
        /// [`Self::try_enter`] so a misbehaving host overlapping a lifecycle call
        /// can never park the audio thread. Under `rt-paranoid`, calling `enter()`
        /// inside an [`RtSection`](crate::rt::RtSection) is flagged as a lock
        /// violation.
        ///
        /// # Panics
        /// Panics when this thread already holds the cell: author code
        /// (e.g. `request_resize` from `set_size` / `state_changed`) reached
        /// back into it while the wrapper held it, which can never be
        /// waited out. Use [`Self::try_enter`] on such paths.
        pub fn enter(&self) -> PluginGuard<'_, T> {
            self.enter_unless_reentrant().expect(
                "plugin ownership cell re-entered on the same thread: author \
                 editor code (e.g. request_resize called from set_size / \
                 state_changed) reached back into the cell while the wrapper \
                 still held it",
            )
        }

        /// Take ownership, waiting while another thread holds the cell, or
        /// return `None` when **this** thread already holds the cell.
        ///
        /// Intended for non-real-time teardown callbacks (e.g. VST3
        /// `gui_close`) that must wait out cross-thread contention rather than
        /// silently skipping cleanup, while tolerating same-thread re-entry
        /// (e.g. `removed()` invoked re-entrantly inside `gui_open`) without
        /// panicking.
        pub fn enter_unless_reentrant(&self) -> Option<PluginGuard<'_, T>> {
            crate::rt::note_lock();
            let me = thread_token();
            loop {
                if let Some(guard) = self.try_enter() {
                    return Some(guard);
                }
                if self.owner.load(Ordering::Relaxed) == me {
                    return None;
                }
                self.park_until_released();
            }
        }

        /// Park this thread until the current owner releases (or the
        /// backstop elapses). Spurious returns are fine: `enter` re-checks.
        fn park_until_released(&self) {
            *self.waker.lock().expect("plugin cell waker slot poisoned") = Some(thread::current());
            // SeqCst pairs with the guard's drop: either the owner sees
            // `waiting` after clearing `held`, or this load sees `held` clear.
            self.waiting.store(true, Ordering::SeqCst);
            if self.held.load(Ordering::SeqCst) {
                // loom threads can't OS-park; yielding lets the model run
                // the owner to its release.
                #[cfg(all(test, feature = "loom"))]
                loom::thread::yield_now();
                #[cfg(not(all(test, feature = "loom")))]
                thread::park_timeout(WAKE_BACKSTOP);
            }
            self.waiting.store(false, Ordering::Relaxed);
        }

        /// Take ownership only if the cell is free, returning `None` when it
        /// is already held. Never waits and never asserts: the primitive for
        /// paths where author code may re-enter the cell, and for the audio
        /// thread's lock-free checks. Callers defer the work (stash it and
        /// apply on the next entry) when they get `None`.
        pub fn try_enter(&self) -> Option<PluginGuard<'_, T>> {
            self.handoff.load(Ordering::Acquire);
            if self
                .held
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                return None;
            }
            self.owner.store(thread_token(), Ordering::Relaxed);
            Some(PluginGuard {
                cell: self,
                _not_send: PhantomData,
            })
        }

        /// Whether another thread currently holds this cell. Wait-free.
        #[must_use]
        pub fn is_held_by_other_thread(&self) -> bool {
            if !self.held.load(Ordering::Acquire) {
                return false;
            }
            let owner = self.owner.load(Ordering::Relaxed);
            owner != 0 && owner != thread_token()
        }

        /// Wake a thread parked in [`Self::enter`], if any. Never blocks:
        /// a waiter still registering is caught by its own `held` re-check.
        fn wake_waiter(&self) {
            if self.waiting.load(Ordering::SeqCst)
                && let Ok(slot) = self.waker.try_lock()
                && let Some(waiter) = slot.as_ref()
            {
                waiter.unpark();
            }
        }
    }

    /// Guard handing out the exclusive `&mut T`; releases the handoff on
    /// drop so the next owner's `Acquire` sees this owner's writes.
    pub struct PluginGuard<'a, T> {
        cell: &'a PluginCell<T>,
        /// The acquiring thread must also release, for the handoff edge
        /// to mean anything - so the guard can't cross threads.
        _not_send: PhantomData<*const ()>,
    }

    impl<T> Deref for PluginGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: `held` admits one guard at a time, so no other
            // reference to `data` exists while this guard lives.
            unsafe { &*self.cell.data.get() }
        }
    }

    impl<T> DerefMut for PluginGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: as in `deref` - sole owner, so this `&mut` is unique.
            unsafe { &mut *self.cell.data.get() }
        }
    }

    impl<T> Drop for PluginGuard<'_, T> {
        fn drop(&mut self) {
            self.cell.owner.store(0, Ordering::Relaxed);
            // Release: publish this owner's writes to the next `Acquire`.
            self.cell.handoff.fetch_add(1, Ordering::Release);
            self.cell.held.store(false, Ordering::SeqCst);
            self.cell.wake_waiter();
        }
    }
}

/// `CStrings` derived from a single `ParamInfo`. All four conversions
/// follow the same pattern (`unwrap_or_default()` so a `\0` in metadata
/// degrades to an empty C string instead of panicking the host); pulling
/// them into one struct keeps the per-format vtable loops uniform.
pub struct ParamCStrings {
    pub name: CString,
    pub short_name: CString,
    pub unit: CString,
    pub group: CString,
}

impl ParamCStrings {
    /// Build all four `CStrings` for one parameter.
    #[must_use]
    pub fn from_info(info: &ParamInfo) -> Self {
        Self {
            name: CString::new(info.name).unwrap_or_default(),
            short_name: CString::new(info.short_name).unwrap_or_default(),
            unit: CString::new(info.unit.as_str()).unwrap_or_default(),
            group: CString::new(info.group).unwrap_or_default(),
        }
    }
}

/// `(input_channels, output_channels)` for the plugin's default bus
/// layout, or `None` when the plugin declares no layouts.
/// Used by every format's vtable / descriptor to advertise channel
/// counts at registration time.
///
/// MIDI-only plugins declare `bus_layouts: [BusLayout::new()]` (zero
/// input and output channels), for which this returns `Some((0, 0))`.
///
/// `None` indicates a plugin-author bug: zero-bus plugins must return
/// `vec![BusLayout::new()]` explicitly. Callers should log a
/// diagnostic and skip registration (see how each `register_*` entry
/// point handles this) rather than substitute a silent default that
/// would misreport channel counts to the host.
#[must_use]
pub fn default_io_channels<P: PluginExport>() -> Option<(u32, u32)> {
    P::bus_layouts()
        .first()
        .map(|l| (l.total_input_channels(), l.total_output_channels()))
}

/// Find the `bus_layouts()` index whose total input/output channel counts
/// match `(inputs, outputs)`. Wrappers that negotiate a layout from a
/// host-proposed arrangement (VST3 `setBusArrangements`, AU channel-config
/// selection, the standalone device match) use
/// this to map a request onto a supported layout. `None` when nothing
/// matches; the caller then rejects the arrangement or falls back to the
/// first layout.
#[must_use]
pub fn find_bus_layout<P: PluginExport>(inputs: u32, outputs: u32) -> Option<usize> {
    P::bus_layouts()
        .iter()
        .position(|l| l.total_input_channels() == inputs && l.total_output_channels() == outputs)
}

/// Standard diagnostic emitted by `register_*` when
/// [`default_io_channels`] returns `None`. Centralised so every
/// wrapper prints the same actionable message.
pub fn log_missing_bus_layout<P: PluginExport>(format: &str) {
    crate::log_line!(
        "[moose {format}] {}::bus_layouts() returned an empty list - \
         plugin will not register. Plugins with no audio I/O (e.g. \
         MIDI effects) should return vec![BusLayout::new()] \
         explicitly.",
        type_name::<P>(),
    );
}

/// Run a `register_*` body under [`std::panic::catch_unwind`].
///
/// Format wrappers' `register_*` entry points run during plugin
/// registration - some from `extern "C" fn init` static
/// initializers (`.init_array` / `__mod_init_func` / `.CRT$XCU`),
/// others lazily on the first host query (AAX, to keep the Windows
/// loader-lock window empty during Pro Tools' scan). A panic that
/// escapes them crosses an `extern "C"`
/// boundary and aborts the host process - a `panic = "abort"`
/// configuration would do the same. Catching the unwind here turns
/// any panic during registration into a logged diagnostic plus
/// "host sees no plugin," which is the same outcome a plugin author
/// would expect from a missing `bus_layouts` declaration.
///
/// `AssertUnwindSafe` is applied internally - the panic is treated
/// as fatal-for-this-plugin, so leaving an `Arc` ref-count or
/// `OnceLock` half-set is acceptable: the host won't load the
/// plugin and the process will exit shortly after registration
/// finishes anyway.
pub fn run_register<P>(format: &str, body: impl FnOnce()) {
    let result = catch_unwind(AssertUnwindSafe(body));
    if let Err(payload) = result {
        crate::log_line!(
            "[moose {format}] panic during register for {}: {}",
            type_name::<P>(),
            extract_panic_msg(&payload),
        );
    }
}

/// Bytes kept of a `process` panic message; the slot never grows.
const PANIC_MESSAGE_CAP: usize = 256;

/// Per-instance "process panicked" latch (audit finding 5). After the
/// first caught panic the wrapper stops calling the plugin, outputs
/// silence and reports the error status once; the next successful
/// prepare / activate clears it. Creating a latch installs a chained panic
/// hook that keeps `process` panics off stderr. The message goes into a preallocated
/// slot on the audio thread and is printed from a host thread
/// ([`Self::report`], [`Self::clear`], or drop).
pub struct PanicLatch {
    failed: std::sync::atomic::AtomicBool,
    message: std::sync::Mutex<String>,
    location: std::sync::Mutex<String>,
    #[cfg(not(miri))]
    stack: std::sync::Mutex<crate::diagnostics::stack::RawStack>,
    /// Watchdog probe covering each realtime audio block (`diagnostics` `hang` report on a stall).
    hang: crate::diagnostics::HangProbe,
    /// Watchdog probe covering each offline audio block (higher threshold for freewheeling renders).
    offline_hang: crate::diagnostics::HangProbe,
    /// Wait-free atomic audio callback duration and deadline-overrun tracker.
    audio_perf: std::sync::Arc<crate::diagnostics::AudioPerfTracker>,
}

/// RAII timing guard returned by [`PanicLatch::begin_audio_block_timing`] and
/// [`PanicLatch::begin_audio_block_timing_for_mode`].
///
/// In realtime/buffered modes, measures the enclosed audio block and records elapsed
/// duration against the block deadline budget (`frames / sample_rate`) using strictly
/// wait-free atomics (zero allocations, zero locks). In [`crate::config::ProcessMode::Offline`],
/// records offline block completion without polluting realtime deadline-overrun or CPU%
/// counters.
#[must_use = "audio block duration is measured until this guard is dropped"]
pub struct AudioBlockTimingGuard<'a> {
    tracker: &'a crate::diagnostics::AudioPerfTracker,
    #[cfg(not(miri))]
    start: Option<std::time::Instant>,
    frames: usize,
    sample_rate: f64,
    offline: bool,
}

impl Drop for AudioBlockTimingGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.offline {
            self.tracker
                .record_audio_format(self.frames, self.sample_rate);
            self.tracker.record_offline_block();
            return;
        }
        #[cfg(not(miri))]
        if let Some(start) = self.start {
            self.tracker
                .record_block_duration(start.elapsed(), self.frames, self.sample_rate);
        }
        #[cfg(miri)]
        let _ = (self.tracker, self.frames, self.sample_rate);
    }
}

impl Default for PanicLatch {
    fn default() -> Self {
        Self::new()
    }
}

impl PanicLatch {
    #[must_use]
    pub fn new() -> Self {
        quiet_panic_hook::install();
        Self {
            failed: std::sync::atomic::AtomicBool::new(false),
            message: std::sync::Mutex::new(String::with_capacity(PANIC_MESSAGE_CAP)),
            location: std::sync::Mutex::new(String::with_capacity(quiet_panic_hook::LOCATION_CAP)),
            #[cfg(not(miri))]
            stack: std::sync::Mutex::new(crate::diagnostics::stack::RawStack::empty()),
            hang: crate::diagnostics::HangProbe::new(
                "audio.process",
                crate::diagnostics::AUDIO_HANG_MS,
            ),
            offline_hang: crate::diagnostics::HangProbe::new(
                "audio.process.offline",
                crate::diagnostics::OFFLINE_AUDIO_HANG_MS,
            ),
            audio_perf: std::sync::Arc::new(crate::diagnostics::AudioPerfTracker::new()),
        }
    }

    /// Binds this latch's audio hang probes and deadline-overrun tracker to its owning
    /// plugin diagnostics session. Cold path only.
    pub fn bind_session(&self, session: &crate::diagnostics::SessionHandle) {
        self.hang.bind_session(session);
        self.offline_hang.bind_session(session);
        session.attach_audio_perf(std::sync::Arc::clone(&self.audio_perf));
    }

    /// Starts measuring one realtime audio block on the audio thread. Strictly wait-free;
    /// zero allocations, zero locks.
    #[inline]
    pub fn begin_audio_block_timing(
        &self,
        frames: usize,
        sample_rate: f64,
    ) -> AudioBlockTimingGuard<'_> {
        self.begin_audio_block_timing_for_mode(
            frames,
            sample_rate,
            crate::config::ProcessMode::Realtime,
        )
    }

    /// Starts measuring one audio block for `process_mode` on the audio thread.
    ///
    /// In [`crate::config::ProcessMode::Offline`], skips realtime deadline-overrun and
    /// CPU% accounting while still counting completed offline blocks so the startup
    /// sentinel disarms after the first clean offline block. Strictly wait-free; zero
    /// allocations, zero locks.
    #[inline]
    pub fn begin_audio_block_timing_for_mode(
        &self,
        frames: usize,
        sample_rate: f64,
        process_mode: crate::config::ProcessMode,
    ) -> AudioBlockTimingGuard<'_> {
        let offline = process_mode.is_offline();
        AudioBlockTimingGuard {
            tracker: &self.audio_perf,
            #[cfg(not(miri))]
            start: (!offline).then(std::time::Instant::now),
            frames,
            sample_rate,
            offline,
        }
    }

    /// Records a measured audio block duration against its deadline budget
    /// (`frames / sample_rate`). Strictly wait-free; zero allocations, zero locks.
    #[inline]
    pub fn record_audio_block_timing(
        &self,
        elapsed: std::time::Duration,
        frames: usize,
        sample_rate: f64,
    ) {
        self.audio_perf
            .record_block_duration(elapsed, frames, sample_rate);
    }

    /// Records a host-reported audio xrun/dropout strictly separately from callback
    /// deadline overruns. Strictly wait-free; zero allocations, zero locks.
    #[inline]
    pub fn record_host_xrun(&self) {
        self.audio_perf.record_host_xrun();
    }

    /// Captures a point-in-time [`crate::diagnostics::DspPerfSnapshot`] from this
    /// latch's wait-free audio callback counters.
    #[must_use]
    pub fn dsp_perf_snapshot(&self) -> crate::diagnostics::DspPerfSnapshot {
        self.audio_perf.snapshot()
    }

    /// The plugin panicked in `process` since the last prepare.
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.failed.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Audio thread: latch and keep the message, location and panic stack without allocating
    /// (`try_lock`, then truncated to each slot's preallocated capacity).
    fn record(&self, location: &str, parts: &[&str]) {
        if let Ok(mut slot) = self.message.try_lock() {
            slot.clear();
            for part in parts {
                let room = slot.capacity() - slot.len();
                let mut end = part.len().min(room);
                while !part.is_char_boundary(end) {
                    end -= 1;
                }
                slot.push_str(&part[..end]);
            }
        }
        if let Ok(mut loc_slot) = self.location.try_lock() {
            loc_slot.clear();
            let trimmed = location.trim();
            let clean = trimmed.strip_prefix("at ").unwrap_or(trimmed);
            let mut end = clean.len().min(loc_slot.capacity());
            while !clean.is_char_boundary(end) {
                end -= 1;
            }
            loc_slot.push_str(&clean[..end]);
        }
        #[cfg(not(miri))]
        if let Ok(mut stack) = self.stack.try_lock() {
            *stack = quiet_panic_hook::last_stack();
        }
        self.failed
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Host thread: take any recorded panic message once and pass it to `f`.
    ///
    /// Wrappers that expose a host logging API (such as CLAP `clap.log`) use
    /// this to forward the message to the host instead of printing to stderr.
    pub fn report_with(&self, f: impl FnOnce(&str)) {
        let msg = {
            let mut slot = self
                .message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.is_empty() {
                String::new()
            } else {
                // Clone out and clear rather than `mem::take` so the slot
                // keeps its preallocated `PANIC_MESSAGE_CAP` capacity for
                // future audio-thread `record` calls (which never allocate).
                let out = slot.clone();
                slot.clear();
                out
            }
        };
        let location = {
            let mut loc_slot = self
                .location
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if loc_slot.is_empty() {
                String::new()
            } else {
                let out = loc_slot.clone();
                loc_slot.clear();
                out
            }
        };
        if !msg.is_empty() {
            #[cfg(not(miri))]
            {
                let bt = self
                    .stack
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .render();
                if let Some(session) = self.hang.bound_session() {
                    session.record_panic("panic_latch", &location, &msg, &bt);
                } else {
                    crate::diagnostics::record_caught_panic("panic_latch", &location, &msg, &bt);
                }
            }
            #[cfg(miri)]
            let _ = location;
            f(&msg);
        }
    }

    /// Host thread: print a recorded message, once.
    pub fn report(&self) {
        self.report_with(|msg| crate::log_line!("{msg}"));
    }

    /// Host thread, after a successful prepare / activate: report any
    /// pending message through `f` and let `process` call the plugin again.
    pub fn clear_with(&self, f: impl FnOnce(&str)) {
        self.report_with(f);
        self.failed
            .store(false, std::sync::atomic::Ordering::Release);
    }

    /// Host thread, after a successful prepare / activate: report any
    /// pending message and let `process` call the plugin again.
    pub fn clear(&self) {
        self.clear_with(|msg| crate::log_line!("{msg}"));
    }
}

impl Drop for PanicLatch {
    fn drop(&mut self) {
        self.report();
    }
}

/// [`run_extern_callback_with`] with a [`PanicLatch`]: `None` when `body`
/// panicked (the latch is now set and holds the message; nothing is
/// printed on the audio thread). Wrappers check
/// [`PanicLatch::is_failed`] inside `body` and output silence without
/// calling the plugin.
///
/// Assumes [`crate::config::ProcessMode::Realtime`]. Format wrappers that know
/// the active render mode should call [`run_audio_block_latched_for_mode`].
pub fn run_audio_block_latched<P, R>(
    latch: &PanicLatch,
    format: &str,
    body: impl FnOnce() -> R,
) -> Option<R> {
    run_audio_block_latched_for_mode::<P, R>(
        latch,
        format,
        crate::config::ProcessMode::Realtime,
        body,
    )
}

/// Like [`run_audio_block_latched`], selecting the offline watchdog probe
/// (`audio.process.offline`, [`crate::diagnostics::OFFLINE_AUDIO_HANG_MS`]) when
/// `process_mode.is_offline()` so legitimate slower-than-realtime bounces do not
/// trigger false-positive realtime hang reports while genuine offline deadlocks
/// are still caught.
pub fn run_audio_block_latched_for_mode<P, R>(
    latch: &PanicLatch,
    format: &str,
    process_mode: crate::config::ProcessMode,
    body: impl FnOnce() -> R,
) -> Option<R> {
    // Two wait-free atomics; the watchdog thread reports a block stuck past
    // AUDIO_HANG_MS (realtime/buffered) or OFFLINE_AUDIO_HANG_MS (offline).
    let _busy = if process_mode.is_offline() {
        latch.offline_hang.enter()
    } else {
        latch.hang.enter()
    };
    let blocks_before = if latch.audio_perf.is_first_block_ok_marked() {
        None
    } else {
        Some(latch.audio_perf.completed_block_count())
    };
    let result = run_extern_callback_latched::<P, R>(latch, format, "process()", body);
    if let Some(before) = blocks_before
        && result.is_some()
        && !latch.is_failed()
        && latch.audio_perf.completed_block_count() > before
    {
        latch.audio_perf.mark_first_block_ok();
    }
    result
}

/// Like [`run_audio_block_latched`], naming the exact FFI `action` in the
/// latched diagnostic message (for example `"param_set"` or `"state_save"`).
pub fn run_extern_callback_latched<P, R>(
    latch: &PanicLatch,
    format: &str,
    action: &str,
    body: impl FnOnce() -> R,
) -> Option<R> {
    let result = quiet_panic_hook::silenced(|| catch_unwind(AssertUnwindSafe(body)));
    match result {
        Ok(r) => Some(r),
        Err(payload) => {
            quiet_panic_hook::with_location(|location| {
                latch.record(
                    location,
                    &[
                        "[moose ",
                        format,
                        "] panic in ",
                        action,
                        " for ",
                        type_name::<P>(),
                        location,
                        ": ",
                        extract_panic_msg(&payload),
                        " (plugin silenced until the next activate)",
                    ],
                );
            });
            None
        }
    }
}

/// A process-wide panic hook that keeps `process` panics off stderr.
///
/// std's default hook formats and prints the panic on the panicking thread,
/// which for `process` is the audio thread. The hook installed here wraps
/// whatever hook was set before it: outside [`silenced`] it calls that hook
/// unchanged, inside it only copies the panic location into a fixed
/// thread-local buffer, which [`PanicLatch::report`] later prints from a
/// host thread together with the message.
///
/// A host or plugin that replaces the hook afterwards wins; then its hook
/// prints, as before this existed.
pub(crate) mod quiet_panic_hook {
    use std::cell::{Cell, RefCell};
    use std::fmt::Write as _;
    use std::sync::Once;

    use crate::diagnostics::stack::RawStack;

    /// Bytes kept of `" at <file>:<line>:<col>"`; longer paths are cut.
    pub(super) const LOCATION_CAP: usize = 160;

    /// A fixed-capacity, non-allocating text buffer.
    struct Location {
        bytes: [u8; LOCATION_CAP],
        len: usize,
    }

    impl Location {
        fn as_str(&self) -> &str {
            // Only `write_str` fills the buffer, and it cuts on char boundaries.
            std::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
        }
    }

    impl std::fmt::Write for Location {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let mut end = s.len().min(LOCATION_CAP - self.len);
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            self.bytes[self.len..self.len + end].copy_from_slice(&s.as_bytes()[..end]);
            self.len += end;
            Ok(())
        }
    }

    thread_local! {
        static SILENCED: Cell<bool> = const { Cell::new(false) };
        static LOCATION: RefCell<Location> =
            const { RefCell::new(Location { bytes: [0; LOCATION_CAP], len: 0 }) };
        /// Where the last silenced panic was raised. A catch boundary has already unwound past it.
        static STACK: RefCell<RawStack> = const { RefCell::new(RawStack::empty()) };
    }

    /// Install the hook once per process. Host thread only: it allocates.
    pub(crate) fn install() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            // The first capture may load a library; do that here and not on an audio thread.
            RawStack::empty().capture();
            let previous = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if SILENCED.get() {
                    LOCATION.with_borrow_mut(|buf| {
                        buf.len = 0;
                        if let Some(at) = info.location() {
                            let _ = write!(buf, " at {}:{}:{}", at.file(), at.line(), at.column());
                        }
                    });
                    STACK.with_borrow_mut(RawStack::capture);
                } else {
                    #[cfg(not(miri))]
                    record_unbounded(info);
                    previous(info);
                }
            }));
        });
    }

    /// A panic no moose boundary will record (plugin worker threads, `catch_unwind` in plugin
    /// code, editor threads): report it once per source location per process.
    #[cfg(not(miri))]
    fn record_unbounded(info: &std::panic::PanicHookInfo<'_>) {
        use std::collections::HashSet;
        use std::sync::Mutex;
        thread_local! {
            static IN_HOOK: Cell<bool> = const { Cell::new(false) };
        }
        static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);
        if IN_HOOK.replace(true) {
            return;
        }
        let location = info
            .location()
            .map(|at| format!("{}:{}:{}", at.file(), at.line(), at.column()))
            .unwrap_or_default();
        let first = SEEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(HashSet::new)
            .insert(location.clone());
        if first {
            let message = info
                .payload_as_str()
                .unwrap_or("<non-string panic payload>");
            let mut stack = RawStack::empty();
            stack.capture();
            crate::diagnostics::record_caught_panic(
                "thread_panic",
                &location,
                message,
                &stack.render(),
            );
        }
        IN_HOOK.set(false);
    }

    /// Run `f` with this thread's panics kept off stderr.
    pub(crate) fn silenced<R>(f: impl FnOnce() -> R) -> R {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                SILENCED.set(self.0);
            }
        }
        // Clear any prior panic location on this thread before running `f` so a caught panic
        // cannot inherit a stale location from an earlier silenced panic.
        LOCATION.with(|cell| {
            if let Ok(mut buf) = cell.try_borrow_mut() {
                buf.len = 0;
            }
        });
        STACK.with(|cell| {
            if let Ok(mut stack) = cell.try_borrow_mut() {
                stack.clear();
            }
        });
        let _restore = Restore(SILENCED.replace(true));
        f()
    }

    /// The location of this thread's last silenced panic (empty if none).
    pub(crate) fn with_location<R>(f: impl FnOnce(&str) -> R) -> R {
        LOCATION.with_borrow(|buf| f(buf.as_str()))
    }

    /// The stack of this thread's last silenced panic (empty if none).
    #[cfg(not(miri))]
    pub(crate) fn last_stack() -> RawStack {
        STACK.with_borrow(|stack| *stack)
    }
}

/// Run a generic `extern "C"` callback body under
/// [`std::panic::catch_unwind`]. Returns `body`'s value on a clean
/// exit, `fallback` if the body panicked.
///
/// Parameterized on `action` (e.g. `"save_state"`, `"load_state"`) so the panic log
/// pinpoints which callback boundary fired. Use this for non-process
/// FFI surfaces - state save / load, param formatting, anything the
/// host calls through an `extern "C" fn` where a panic would unwind
/// across an ABI that doesn't promise abort-on-unwind.
///
/// Audio-thread process bodies use [`run_audio_block_latched`] instead,
/// which never prints on the audio thread.
pub fn run_extern_callback_with<P, R>(
    format: &str,
    action: &str,
    fallback: R,
    body: impl FnOnce() -> R,
) -> R {
    // A plugin's constructor may panic before anything else installs it.
    quiet_panic_hook::install();
    let _busy = crate::diagnostics::enter_host_callback_probe();
    // Silenced: this boundary records the panic itself, so the global hook must not.
    match quiet_panic_hook::silenced(|| catch_unwind(AssertUnwindSafe(body))) {
        Ok(r) => r,
        Err(payload) => {
            let msg = extract_panic_msg(&payload);
            #[cfg(not(miri))]
            {
                let bt = quiet_panic_hook::last_stack().render();
                let location = quiet_panic_hook::with_location(|loc| {
                    let trimmed = loc.trim();
                    if trimmed.is_empty() {
                        format!("{format}::{}", type_name::<P>())
                    } else {
                        format!("{format}::{} ({trimmed})", type_name::<P>())
                    }
                });
                crate::diagnostics::record_caught_panic(action, &location, msg, &bt);
            }
            crate::log_line!(
                "[moose {format}] panic in {action} for {}: {msg}",
                type_name::<P>(),
            );
            fallback
        }
    }
}

/// [`run_extern_callback_with`] for a format's instance constructor, inside a diagnostics session
/// that opens before any plugin code runs. A panic, crash or hang in the plugin's constructor is
/// then attributed to it, and reports left by earlier runs are sent even when it fails.
///
/// `body` takes the guard out of its argument to keep the session with the finished instance. A
/// guard it leaves behind closes the session once its panic is recorded.
pub fn run_extern_create<P: PluginExport, R>(
    format: &str,
    action: &str,
    host: &crate::info::HostIdentity,
    fallback: R,
    body: impl FnOnce(&mut Option<SessionGuard>) -> R,
) -> R {
    let mut session = run_extern_callback_with::<P, _>(format, action, None, || {
        let session = SessionGuard::begin(SessionInfo::from_plugin_info(&P::info(), host));
        auto_dispatch_pending_reports(&session.plugin_id());
        Some(session)
    });
    let Some(handle) = session.as_ref().map(SessionGuard::handle) else {
        return fallback;
    };
    with_active_session(&handle, || {
        run_extern_callback_with::<P, R>(format, action, fallback, || body(&mut session))
    })
}

fn extract_panic_msg(payload: &Box<dyn std::any::Any + Send>) -> &str {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

/// Copy `text` into the host's C-string buffer `out` of capacity `out_len`
/// bytes (including the trailing NUL), NUL-terminate, and return the number
/// of content bytes written (excluding the NUL).
///
/// Truncates on a UTF-8 char boundary: audio param display strings are full
/// of multi-byte characters (`°`, `µs`, `−12 dB`, `Δ`, `♯`), and cutting one
/// mid-codepoint yields an invalid C string that strict host readers reject
/// wholesale. Every format wrapper's `format_value` path funnels through
/// here so the truncation rule lives in one place, not five copies.
///
/// # Safety
/// `out` must be valid for writes of `out_len` bytes, and `out_len` must be
/// `> 0`. Callers guard `out_len == 0` / a null `out` as "host wants
/// nothing" before calling.
#[must_use]
pub unsafe fn copy_c_str(out: *mut c_char, out_len: usize, text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut len = bytes.len().min(out_len - 1);
    // Walk back off a torn multi-byte tail. `is_char_boundary(bytes.len())`
    // is always true, so a string that fits untouched never loops.
    while len > 0 && !text.is_char_boundary(len) {
        len -= 1;
    }
    // SAFETY: `len < out_len` (so `out.add(len)` is in bounds for the NUL),
    // and `out` is valid for `out_len` writes per the contract. Reinterpreting
    // the `u8` bytes as `c_char` is a bit-preserving copy on every platform
    // (`c_char` is `i8` or `u8`).
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), out, len);
        *out.add(len) = 0;
    }
    len
}

#[cfg(test)]
mod plugin_cell_tests {
    use std::sync::Arc;

    use super::{PluginCell, enter_plugin};

    #[test]
    fn try_enter_declines_while_held_then_accepts_when_free() {
        // The request_resize re-entry guard: `try_enter` must return `None`
        // while the cell is held (so the closure defers instead of aliasing)
        // and `Some` once released.
        let cell = PluginCell::new(0u32);
        let guard = cell.enter();
        assert!(cell.try_enter().is_none(), "held cell declines try_enter");
        drop(guard);
        assert!(cell.try_enter().is_some(), "freed cell accepts try_enter");
    }

    #[test]
    #[should_panic(expected = "re-entered on the same thread")]
    fn enter_while_held_reports_same_thread_reentry() {
        // Author editor code calling back into the cell (request_resize from
        // set_size) must be blamed accurately, not reported as a host overlap.
        let cell = PluginCell::new(0u32);
        let _held = cell.enter();
        let _reenter = cell.enter();
    }

    /// A host that overlaps two owners gets the call served late, not
    /// dropped: `enter` from another thread waits for the release.
    #[test]
    fn enter_from_another_thread_waits_for_the_owner() {
        let cell = std::sync::Arc::new(PluginCell::new(0u32));
        let mut held = cell.enter();
        let waiter = {
            let cell = std::sync::Arc::clone(&cell);
            std::thread::spawn(move || {
                let mut guard = cell.enter();
                *guard += 1;
                *guard
            })
        };
        // The waiter can't get in while this thread holds the cell.
        std::thread::sleep(std::time::Duration::from_millis(20));
        *held = 41;
        drop(held);
        assert_eq!(
            waiter.join().expect("waiter finished"),
            42,
            "saw the owner's write"
        );
    }

    #[test]
    fn enter_unless_reentrant_declines_same_thread_and_waits_for_other_thread() {
        let cell = std::sync::Arc::new(PluginCell::new(0u32));
        let mut held = cell.enter();
        assert!(
            cell.enter_unless_reentrant().is_none(),
            "same-thread re-entry must return None without panicking"
        );
        let waiter = {
            let cell = std::sync::Arc::clone(&cell);
            std::thread::spawn(move || {
                let mut guard = cell
                    .enter_unless_reentrant()
                    .expect("cross-thread call must wait and acquire");
                *guard += 1;
                *guard
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(20));
        *held = 41;
        drop(held);
        assert_eq!(waiter.join().expect("waiter finished"), 42);
    }

    #[test]
    fn lock_round_trips_data() {
        let plugin = PluginCell::new(41);
        *enter_plugin(&plugin) += 1;
        assert_eq!(*enter_plugin(&plugin), 42);
    }

    #[test]
    fn repeated_ownership_publishes_writes() {
        // Models the audio thread owning the cell block after block:
        // each release-acquire cycle observes the previous cycle's write.
        let plugin = PluginCell::new(0u64);
        for _ in 0..1000 {
            *enter_plugin(&plugin) += 1;
        }
        assert_eq!(*enter_plugin(&plugin), 1000);
    }

    #[test]
    fn handoff_carries_writes_across_a_thread() {
        // A non-overlapping handoff (the host contract): the worker owns
        // the cell, writes, and releases; only after it joins does the
        // main thread acquire. The cell's `Acquire` makes the worker's
        // write visible - no overlap, so the detector never trips.
        let plugin = Arc::new(PluginCell::new(0u32));
        let worker = {
            let plugin = Arc::clone(&plugin);
            std::thread::spawn(move || {
                *enter_plugin(&plugin) = 99;
            })
        };
        worker.join().unwrap();
        assert_eq!(*enter_plugin(&plugin), 99);
    }

    #[test]
    fn panicking_owner_does_not_wedge_the_cell() {
        // A panic in an owner unwinds through the guard's `Drop`, which
        // releases the handoff (and clears the debug overlap flag), so
        // the cell stays usable - one bad block can't wedge it.
        let plugin = Arc::new(PluginCell::new(7));
        let for_panic = Arc::clone(&plugin);
        let _ = std::thread::spawn(move || {
            let _guard = enter_plugin(&for_panic);
            panic!("wedge attempt");
        })
        .join();
        assert_eq!(*enter_plugin(&plugin), 7);
    }

    /// The first panic of a process is often a plugin's constructor.
    #[test]
    #[cfg(not(miri))]
    fn the_first_caught_panic_has_its_place_and_stack() {
        super::run_extern_callback_with::<(), ()>("test", "create", (), || panic!("boom"));
        super::quiet_panic_hook::with_location(|at| assert!(at.contains("wrapper.rs"), "{at:?}"));
        assert!(
            !super::quiet_panic_hook::last_stack().render().is_empty(),
            "no stack"
        );
    }

    /// The `extern "C"` firewall: a body that panics returns the fallback
    /// (so a panic can't unwind across the ABI and abort the caller), and
    /// a clean body returns its value. The generated `__moose_screenshot`
    /// symbol relies on this.
    #[test]
    fn run_extern_callback_with_catches_panic_and_returns_fallback() {
        let ok = super::run_extern_callback_with::<(), u32>("test", "clean", 9, || 3);
        assert_eq!(ok, 3, "a clean body returns its own value");

        let caught =
            super::run_extern_callback_with::<(), u32>("test", "boom", 9, || panic!("boom"));
        assert_eq!(caught, 9, "a panicking body returns the fallback");
    }
}

#[cfg(test)]
mod copy_c_str_tests {
    use super::copy_c_str;
    use std::os::raw::c_char;

    /// Copy `text` into a `cap`-byte buffer; return `(written_len, content)`
    /// where `content` is the NUL-terminated bytes read back as a `String`.
    fn run(text: &str, cap: usize) -> (usize, String) {
        let mut buf = vec![0 as c_char; cap];
        // SAFETY: `buf` is `cap` `c_char`, and `cap > 0` in every case here.
        let n = unsafe { copy_c_str(buf.as_mut_ptr(), cap, text) };
        // `c_char` -> `u8` is the bit-preserving inverse of the copy.
        #[allow(clippy::cast_sign_loss)]
        let bytes: Vec<u8> = buf[..n].iter().map(|&c| c as u8).collect();
        (n, String::from_utf8(bytes).unwrap())
    }

    #[test]
    fn copies_when_it_fits() {
        let (n, s) = run("-6 dB", 32);
        assert_eq!(n, 5);
        assert_eq!(s, "-6 dB");
    }

    #[test]
    fn writes_the_trailing_nul() {
        let mut buf = [1 as c_char; 8];
        // SAFETY: 8-byte buffer, capacity 8.
        let n = unsafe { copy_c_str(buf.as_mut_ptr(), 8, "ab") };
        assert_eq!(n, 2);
        assert_eq!(buf[2], 0, "NUL terminator written after the content");
    }

    #[test]
    fn truncates_ascii_to_capacity() {
        // cap 4 -> 3 content bytes + NUL.
        let (n, s) = run("abcdef", 4);
        assert_eq!(n, 3);
        assert_eq!(s, "abc");
    }

    #[test]
    fn truncates_on_a_char_boundary() {
        // "12°" is [0x31, 0x32, 0xC2, 0xB0]. cap 4 -> 3 content bytes would
        // cut '°' (U+00B0) mid-codepoint; the guard backs off to 2 so the
        // result is valid UTF-8, not a torn tail a strict host rejects.
        let (n, s) = run("12°", 4);
        assert_eq!(n, 2, "dropped the half-written degree sign");
        assert_eq!(s, "12");
    }

    #[test]
    fn multibyte_that_fits_is_untouched() {
        // U+2212 MINUS SIGN (3 bytes) plus " 12 dB".
        let text = "−12 dB";
        let (n, s) = run(text, 32);
        assert_eq!(n, text.len());
        assert_eq!(s, text);
    }
}

#[cfg(test)]
mod panic_latch_tests {
    use super::*;

    #[test]
    fn latch_keeps_a_bounded_message_and_clears() {
        let latch = PanicLatch::new();
        let long = "é".repeat(400);
        let out = run_audio_block_latched::<(), ()>(&latch, "TEST", || {
            std::panic::panic_any(long.clone())
        });
        assert!(out.is_none() && latch.is_failed());
        {
            let slot = latch.message.lock().unwrap();
            assert!(slot.len() <= PANIC_MESSAGE_CAP && slot.starts_with("[moose TEST]"));
            // The quiet hook kept the panic off stderr and handed its location to the latch.
            assert!(
                slot.contains(" at ") && slot.contains("wrapper.rs:"),
                "{slot}"
            );
            assert_eq!(slot.capacity(), PANIC_MESSAGE_CAP, "the slot never grows");
        }
        latch.clear();
        {
            let slot = latch.message.lock().unwrap();
            assert!(!latch.is_failed() && slot.is_empty());
            assert_eq!(
                slot.capacity(),
                PANIC_MESSAGE_CAP,
                "clear/report must preserve preallocated capacity for future audio panics"
            );
        }
        // A second panic after clear still captures its message without allocating.
        let out2 = run_audio_block_latched::<(), ()>(&latch, "TEST", || {
            std::panic::panic_any("second panic")
        });
        assert!(out2.is_none() && latch.is_failed());
        let mut reported = String::new();
        latch.clear_with(|msg| reported.push_str(msg));
        assert!(reported.contains("second panic"), "{reported}");
        assert_eq!(latch.message.lock().unwrap().capacity(), PANIC_MESSAGE_CAP);
    }
}

#[cfg(test)]
mod state_handshake_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::{PluginCell, apply_or_queue_state, apply_queued_state, custom_state_for_save};
    use crate::buffer::AudioBuffer;
    use crate::config::AudioConfig;
    use crate::events::EventList;
    use crate::export::PluginExport;
    use crate::info::{MidiDialect, PluginCategory, PluginInfo};
    use crate::meters::MeterStore;
    use crate::plugin::PluginRuntime;
    use crate::process::{ProcessContext, ProcessStatus};
    use crate::snapshot::SnapshotSlot;
    use crate::state::{
        DecodedState, DeserializedState, ParamsBackup, StateLoadError, StateLoadQueue,
    };
    use moose_params::{DynamicParams, Params, SlotDef, SlotRange};

    struct TrackedTable {
        tag: u32,
        _buf: Vec<f32>,
        drops: Arc<AtomicUsize>,
        dropped_on_audio: Arc<AtomicBool>,
        audio_tid: std::thread::ThreadId,
    }

    impl Drop for TrackedTable {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::Relaxed);
            if std::thread::current().id() == self.audio_tid {
                self.dropped_on_audio.store(true, Ordering::Release);
            }
        }
    }

    struct SwapPlugin {
        params: Arc<DynamicParams<1>>,
        meters: Arc<MeterStore>,
        snapshot: Arc<SnapshotSlot>,
        table: Option<TrackedTable>,
        tag: Option<u32>,
        observed_tag: Arc<std::sync::atomic::AtomicU32>,
        raw_extra: Vec<u8>,
    }

    impl PluginRuntime for SwapPlugin {
        type Sample = f32;
        fn info() -> PluginInfo {
            PluginInfo {
                name: "Swap",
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
                bundle_id: "swap",
                vst3_id: "com.test.swap",
                clap_id: "com.test.swap",
                fourcc: *b"Swap",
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
            if let Some(table) = &self.table {
                table.tag.to_le_bytes().to_vec()
            } else if let Some(tag) = self.tag {
                tag.to_le_bytes().to_vec()
            } else {
                self.raw_extra.clone()
            }
        }
        fn save_state_with_context(&self, context: crate::state::StateContext) -> Option<Vec<u8>> {
            (context == crate::state::StateContext::Project && !self.raw_extra.is_empty())
                .then(|| self.raw_extra.clone())
        }
        fn decode_state(data: &[u8]) -> Result<Option<DecodedState>, StateLoadError> {
            if data == b"BAD!" {
                return Err(StateLoadError::Malformed("bad decoded state"));
            }
            if data.len() == 4 {
                let tag = u32::from_le_bytes(data.try_into().unwrap());
                return Ok(Some(DecodedState::new(tag)));
            }
            Ok(None)
        }
        fn load_state(&mut self, data: &[u8]) -> Result<(), StateLoadError> {
            if data == b"REJECT" {
                return Err(StateLoadError::Malformed("rejected on the audio thread"));
            }
            Ok(())
        }
        fn apply_decoded_state(&mut self, decoded: &mut DecodedState) {
            if let Some(table) = &mut self.table {
                decoded.swap_with(table);
                return;
            }
            if let Some(&tag) = decoded.downcast_ref::<u32>() {
                self.tag = Some(tag);
                self.observed_tag.store(tag, Ordering::Release);
            }
        }
    }

    impl PluginExport for SwapPlugin {
        type Params = DynamicParams<1>;
        fn create() -> Self {
            let params = DynamicParams::<1>::new();
            let slot0 = params.slot(0).unwrap();
            params.edit(|e| {
                e.bind(
                    slot0,
                    SlotDef::new("Gain", SlotRange::Linear { min: 0.0, max: 1.0 }),
                );
            });
            Self {
                params: Arc::new(params),
                meters: MeterStore::new(),
                snapshot: SnapshotSlot::new(),
                table: None,
                tag: None,
                observed_tag: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                raw_extra: Vec::new(),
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
    }

    #[test]
    fn sleeping_host_does_not_stall_50ms_on_load_or_save() {
        let plugin = PluginCell::new(SwapPlugin::create());
        let params = plugin.enter().params_arc();
        let slot = plugin.enter().snapshot_slot();
        let queue = StateLoadQueue::new(1);
        let backup = ParamsBackup::capture(&*params);

        let start = Instant::now();
        let state = DeserializedState {
            extra: Some(42u32.to_le_bytes().to_vec()),
            ..Default::default()
        };
        apply_or_queue_state(&plugin, &*params, &slot, &queue, state, &backup, false)
            .expect("queued load succeeds");
        let saved = custom_state_for_save(&plugin, &slot, &queue, false);
        let elapsed = start.elapsed();

        assert_eq!(saved, 42u32.to_le_bytes().to_vec());
        if !cfg!(miri) {
            assert!(
                elapsed < Duration::from_millis(20),
                "sleeping host stalled for {elapsed:?} (must not hit 50 ms AUDIO_HANDSHAKE_WAIT)"
            );
        }
    }

    #[test]
    fn decode_state_error_rolls_back_params_even_when_processing() {
        let plugin = PluginCell::new(SwapPlugin::create());
        let params = plugin.enter().params_arc();
        let slot = plugin.enter().snapshot_slot();
        let queue = StateLoadQueue::new(1);
        let gain_id = params.param_infos()[0].id;

        params.set_plain(gain_id, 0.25);
        let backup = ParamsBackup::capture(&*params);
        params.set_plain(gain_id, 0.99);

        let bad = DeserializedState {
            extra: Some(b"BAD!".to_vec()),
            ..Default::default()
        };
        let err = apply_or_queue_state(&plugin, &*params, &slot, &queue, bad, &backup, false);
        assert!(err.is_err(), "decode_state failure rejects load up front");
        assert!(
            (params.get_plain(gain_id).unwrap() - 0.25).abs() < 1e-6,
            "failed decode_state restored backup params"
        );
        assert!(queue.unapplied().is_none(), "failed load was not queued");
    }

    /// A load the audio thread rejects is not rolled back there; the host
    /// rolls it back, and only parameters nobody moved since the load.
    #[test]
    fn rejected_queued_load_rolls_back_on_host_and_keeps_newer_edits() {
        for user_edits_after_failure in [false, true] {
            let plugin = PluginCell::new(SwapPlugin::create());
            let params = plugin.enter().params_arc();
            let slot = plugin.enter().snapshot_slot();
            let queue = StateLoadQueue::new(1);
            let gain = params.param_infos()[0].id;

            params.set_plain(gain, 0.25);
            let backup = ParamsBackup::capture(&*params);
            // The host applied the load's params before queueing it.
            params.set_plain(gain, 0.9);
            let state = DeserializedState {
                params: vec![(gain, 0.9)],
                extra: Some(b"REJECT".to_vec()),
                ..Default::default()
            };
            apply_or_queue_state(&plugin, &*params, &slot, &queue, state, &backup, false)
                .expect("queued");

            let res = apply_queued_state(&mut *plugin.enter(), &queue);
            assert!(matches!(res, Some(Err(_))));
            assert!(
                (params.get_plain(gain).unwrap() - 0.9).abs() < 1e-9,
                "audio thread must not roll back"
            );
            if user_edits_after_failure {
                params.set_plain(gain, 0.5);
            }
            assert!(queue.rollback_failed(&*params));
            let expected = if user_edits_after_failure { 0.5 } else { 0.25 };
            assert!(
                (params.get_plain(gain).unwrap() - expected).abs() < 1e-9,
                "edits after failure: {user_edits_after_failure}"
            );
            assert!(!queue.rollback_failed(&*params), "rollback runs once");
        }
    }

    #[test]
    fn params_rollback_guard_restores_params_on_unwind() {
        let plugin = PluginCell::new(SwapPlugin::create());
        let params = plugin.enter().params_arc();
        let gain_id = params.param_infos()[0].id;
        params.set_plain(gain_id, 0.25);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let backup = ParamsBackup::capture(&*params);
            let _rollback = crate::state::ParamsRollbackGuard::new(&backup, &*params);
            params.set_plain(gain_id, 0.99);
            panic!("simulated context decoder panic");
        }));
        assert!(result.is_err());
        // The owning form behaves the same and can hand its backup on.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _rollback = crate::state::ParamsRollbackGuard::capture(&*params);
            params.set_plain(gain_id, 0.77);
            panic!("simulated owned-guard panic");
        }));
        assert!(result.is_err());
        assert!(
            (params.get_plain(gain_id).unwrap() - 0.25).abs() < 1e-6,
            "unwind must restore pre-load parameter values"
        );
    }

    #[test]
    fn off_thread_decoded_state_swaps_on_audio_and_drops_old_state_off_audio() {
        let plugin = Arc::new(PluginCell::new(SwapPlugin::create()));
        let queue = Arc::new(StateLoadQueue::new(1));
        let drops = Arc::new(AtomicUsize::new(0));
        let dropped_on_audio = Arc::new(AtomicBool::new(false));

        let (tx_tid, rx_tid) = std::sync::mpsc::channel();
        let (tx_go, rx_go) = std::sync::mpsc::channel();
        let (tx_done, rx_done) = std::sync::mpsc::channel();

        let audio_plugin = Arc::clone(&plugin);
        let audio_queue = Arc::clone(&queue);
        let audio = std::thread::spawn(move || {
            tx_tid.send(std::thread::current().id()).unwrap();
            rx_go.recv().unwrap();
            audio_queue.record_audio_block();
            let mut guard = audio_plugin.try_enter().expect("audio owns plugin");
            let applied = apply_queued_state(&mut *guard, &audio_queue);
            assert!(matches!(applied, Some(Ok(()))));
            assert_eq!(guard.table.as_ref().unwrap().tag, 2);
            tx_done.send(()).unwrap();
        });

        let audio_tid = rx_tid.recv().unwrap();
        plugin.enter().table = Some(TrackedTable {
            tag: 1,
            _buf: vec![1.0; 1024],
            drops: Arc::clone(&drops),
            dropped_on_audio: Arc::clone(&dropped_on_audio),
            audio_tid,
        });

        let new_table = TrackedTable {
            tag: 2,
            _buf: vec![2.0; 1024],
            drops: Arc::clone(&drops),
            dropped_on_audio: Arc::clone(&dropped_on_audio),
            audio_tid,
        };
        let _handle = queue.push_with_backup_and_decoded(
            DeserializedState::default(),
            None,
            Some(DecodedState::new(new_table)),
        );
        tx_go.send(()).unwrap();
        rx_done.recv().unwrap();
        audio.join().unwrap();

        assert!(
            !dropped_on_audio.load(Ordering::Acquire),
            "old heap state must NEVER drop on the audio thread"
        );
        assert_eq!(
            drops.load(Ordering::Relaxed),
            0,
            "old state waits in retirement queue until host reclaims"
        );
        queue.reclaim_retired();
        assert_eq!(
            drops.load(Ordering::Relaxed),
            1,
            "old state dropped on host thread after reclaim"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "wall-clock latency bound; Miri is ~100x slower")]
    fn live_audio_thread_handshake_wakes_immediately_without_50ms_wait() {
        let plugin = Arc::new(PluginCell::new(SwapPlugin::create()));
        let params = plugin.enter().params_arc();
        let slot = plugin.enter().snapshot_slot();
        let observed_tag = Arc::clone(&plugin.enter().observed_tag);
        let queue = Arc::new(StateLoadQueue::new(1));
        let stop = Arc::new(AtomicBool::new(false));
        let started = Arc::new(AtomicBool::new(false));

        let audio = {
            let plugin = Arc::clone(&plugin);
            let queue = Arc::clone(&queue);
            let stop = Arc::clone(&stop);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    {
                        let mut guard = plugin.enter();
                        queue.record_audio_block();
                        let _ = apply_queued_state(&mut *guard, &queue);
                        if let Some(ticket) = guard.snapshot_slot().pending_request() {
                            let bytes = guard.save_state();
                            guard.snapshot_slot().serve(ticket, |buf| {
                                buf.extend_from_slice(&bytes);
                            });
                        }
                    }
                    started.store(true, Ordering::Release);
                    std::thread::yield_now();
                }
            })
        };

        while !started.load(Ordering::Acquire) {
            std::thread::yield_now();
        }

        let expected = 42u32.to_le_bytes().to_vec();
        let backup = ParamsBackup::capture(&*params);
        let t0 = Instant::now();
        let load_res = apply_or_queue_state(
            &plugin,
            &*params,
            &slot,
            &queue,
            DeserializedState {
                extra: Some(expected.clone()),
                ..Default::default()
            },
            &backup,
            false,
        );
        let unapplied_after_load = queue.unapplied();
        let tag_after_load = observed_tag.load(Ordering::Acquire);
        let saved = custom_state_for_save(&plugin, &slot, &queue, false);
        let elapsed = t0.elapsed();

        // Stop and join the audio worker BEFORE asserting so a failure cannot
        // leave the background thread running.
        stop.store(true, Ordering::Release);
        audio.join().unwrap();

        load_res.expect("live audio thread applies queued state synchronously");
        assert!(
            unapplied_after_load.is_none(),
            "live audio handshake must apply load before returning"
        );
        assert_eq!(
            tag_after_load, 42,
            "processor must hold decoded tag immediately after live apply_or_queue_state"
        );
        assert_eq!(saved, expected);
        if !cfg!(miri) {
            assert!(
                elapsed < Duration::from_millis(35),
                "live audio handshake should finish quickly via atomic polling, took {elapsed:?}"
            );
        }
    }

    #[test]
    fn completed_waits_succeed_after_stop() {
        let queue = Arc::new(StateLoadQueue::new(1));
        let slot = SnapshotSlot::new();

        // Already-completed requests keep their result even if audio stops after.
        let done_handle = queue.push_tracked(DeserializedState::default());
        queue.mark_applied(&done_handle, true);
        queue.mark_audio_inactive();
        assert_eq!(
            queue.wait_applied(&done_handle, Duration::from_millis(50)),
            Some(true)
        );
        let done_ticket = slot.request_fresh();
        slot.serve(done_ticket, |buf| buf.extend_from_slice(b"ok"));
        slot.mark_audio_inactive();
        assert!(slot.wait_served(done_ticket, Duration::from_millis(50)));
    }

    #[test]
    fn stop_during_poll_interrupts_each_wait() {
        let queue = StateLoadQueue::new(1);
        let slot = SnapshotSlot::new();
        queue.record_audio_block();
        let _ = slot.pending_request();
        let pending = queue.push_tracked(DeserializedState::default());
        let ticket = slot.request_fresh();
        let mut queue_polls = 0;
        assert_eq!(
            queue.wait_applied_poll(&pending, Duration::from_secs(2), || {
                queue_polls += 1;
                assert_eq!(queue_polls, 1);
                queue.mark_audio_inactive();
            }),
            None
        );
        assert_eq!(queue_polls, 1);
        let mut slot_polls = 0;
        assert!(!slot.wait_served_poll(ticket, Duration::from_secs(2), || {
            slot_polls += 1;
            assert_eq!(slot_polls, 1);
            slot.mark_audio_inactive();
        }));
        assert_eq!(slot_polls, 1);
        assert!(
            queue.unapplied().is_some(),
            "pending state remains available for the next block after stop"
        );
    }

    #[test]
    fn stopped_contextual_save_prefers_live_hook_over_stale_cache() {
        use crate::state::StateContext;
        let plugin = PluginCell::new(SwapPlugin::create());
        let slot = plugin.enter().snapshot_slot();
        let queue = StateLoadQueue::new(1);

        // Project=A published, then live state moves to B; audio stopped,
        // cell free, but the wrapper reports it cannot own (`can_own=false`).
        crate::snapshot::SnapshotPublisher::new(&slot)
            .publish_for_context(StateContext::Project, b"A".to_vec());
        plugin.enter().raw_extra = b"B".to_vec();
        assert_eq!(
            super::custom_state_for_save_with_context(
                &plugin,
                &slot,
                &queue,
                false,
                StateContext::Project
            ),
            b"B".to_vec()
        );
        // Hook declines: the contextual cache still answers.
        plugin.enter().raw_extra.clear();
        assert_eq!(
            super::custom_state_for_save_with_context(
                &plugin,
                &slot,
                &queue,
                false,
                StateContext::Project
            ),
            b"A".to_vec()
        );
    }

    #[test]
    fn param_only_load_preserves_offthread_publisher_snapshot() {
        let plugin = Arc::new(PluginCell::new(SwapPlugin::create()));
        let params = plugin.enter().params_arc();
        let slot = plugin.enter().snapshot_slot();
        let queue = Arc::new(StateLoadQueue::new(1));
        let backup = ParamsBackup::capture(&*params);

        crate::snapshot::SnapshotPublisher::new(&slot).publish(b"PUB_CUSTOM".to_vec());
        assert_eq!(super::save_extra(&slot), b"PUB_CUSTOM".to_vec());

        // Host-owned param-only load (`extra: None`) must NOT invalidate publisher bytes.
        apply_or_queue_state(
            &plugin,
            &*params,
            &slot,
            &queue,
            DeserializedState {
                extra: None,
                ..Default::default()
            },
            &backup,
            true,
        )
        .expect("param-only host-owned load succeeds");
        assert_eq!(
            custom_state_for_save(&plugin, &slot, &queue, true),
            b"PUB_CUSTOM".to_vec()
        );
        assert_eq!(slot.read_offthread(), Some(b"PUB_CUSTOM".to_vec()));

        // Queued audio-thread param-only load (`extra: None`) also preserves publisher bytes.
        let handle = queue.push_tracked(DeserializedState {
            extra: None,
            ..Default::default()
        });
        {
            let mut guard = plugin.enter();
            assert!(matches!(
                apply_queued_state(&mut *guard, &queue),
                Some(Ok(()))
            ));
        }
        assert_eq!(queue.wait_applied(&handle, Duration::ZERO), Some(true));
        assert_eq!(super::save_extra(&slot), b"PUB_CUSTOM".to_vec());
        assert_eq!(slot.read_offthread(), Some(b"PUB_CUSTOM".to_vec()));
    }

    #[test]
    #[cfg_attr(miri, ignore = "wall-clock latency bound; Miri is ~100x slower")]
    fn queued_load_reuses_original_snapshot_ticket_without_extra_block() {
        let plugin = Arc::new(PluginCell::new(SwapPlugin::create()));
        let params = plugin.enter().params_arc();
        let slot = plugin.enter().snapshot_slot();
        let queue = Arc::new(StateLoadQueue::new(1));
        let backup = ParamsBackup::capture(&*params);

        let (tx_ready, rx_ready) = std::sync::mpsc::channel();
        let (tx_run_one, rx_run_one) = std::sync::mpsc::channel();
        let audio_plugin = Arc::clone(&plugin);
        let audio_queue = Arc::clone(&queue);
        let audio = std::thread::spawn(move || {
            // Stamp active heartbeat, then wait for host to push load and serve
            // ONLY ONE block (applying load + serving its own ticket N), then stop
            // producing blocks without marking inactive.
            audio_queue.record_audio_block();
            let _ = audio_plugin.enter().snapshot_slot().pending_request();
            tx_ready.send(()).unwrap();
            rx_run_one.recv_timeout(Duration::from_secs(2)).unwrap();
            let mut guard = audio_plugin.enter();
            audio_queue.record_audio_block();
            let _ = apply_queued_state(&mut *guard, &audio_queue);
            if let Some(ticket) = guard.snapshot_slot().pending_request() {
                let bytes = guard.save_state();
                guard
                    .snapshot_slot()
                    .serve(ticket, |buf| buf.extend_from_slice(&bytes));
            }
        });
        rx_ready.recv_timeout(Duration::from_secs(2)).unwrap();

        let trigger_queue = Arc::clone(&queue);
        let trigger = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while trigger_queue.unapplied().is_none() {
                assert!(Instant::now() < deadline, "load was never queued");
                std::thread::yield_now();
            }
            tx_run_one.send(()).unwrap();
        });

        let expected = 77u32.to_le_bytes().to_vec();
        let t0 = Instant::now();
        let res = apply_or_queue_state(
            &plugin,
            &*params,
            &slot,
            &queue,
            DeserializedState {
                extra: Some(expected.clone()),
                ..Default::default()
            },
            &backup,
            false,
        );
        let elapsed = t0.elapsed();
        trigger.join().unwrap();
        audio.join().unwrap();

        res.expect("single block applies load and serves its ticket");
        assert_eq!(super::save_extra(&slot), expected);
        if !cfg!(miri) {
            assert!(
                elapsed < Duration::from_millis(35),
                "host must reuse load's served ticket N rather than stalling 50ms for N+1, took {elapsed:?}"
            );
        }
    }

    #[test]
    fn host_owned_pre_activation_decoded_load_remains_visible_to_save() {
        // Plugin whose `save_state` returns empty while inactive (like `Lifecycle`).
        struct InactiveDecodedPlugin {
            params: Arc<DynamicParams<1>>,
            meters: Arc<MeterStore>,
            snapshot: Arc<SnapshotSlot>,
            pending_tag: Option<u32>,
            active_tag: Option<u32>,
        }
        impl PluginRuntime for InactiveDecodedPlugin {
            type Sample = f32;
            fn info() -> PluginInfo {
                SwapPlugin::info()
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
                self.active_tag
                    .map_or_else(Vec::new, |t| t.to_le_bytes().to_vec())
            }
            fn decode_state(data: &[u8]) -> Result<Option<DecodedState>, StateLoadError> {
                if data.len() == 4 {
                    let tag = u32::from_le_bytes(data.try_into().unwrap());
                    return Ok(Some(DecodedState::new(tag)));
                }
                Ok(None)
            }
            fn apply_decoded_state(&mut self, decoded: &mut DecodedState) {
                if let Some(&tag) = decoded.downcast_ref::<u32>() {
                    self.pending_tag = Some(tag);
                }
            }
        }
        impl PluginExport for InactiveDecodedPlugin {
            type Params = DynamicParams<1>;
            fn create() -> Self {
                Self {
                    params: Arc::new(DynamicParams::<1>::new()),
                    meters: MeterStore::new(),
                    snapshot: SnapshotSlot::new(),
                    pending_tag: None,
                    active_tag: None,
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
        }

        for can_own in [true, false] {
            let plugin = PluginCell::new(InactiveDecodedPlugin::create());
            let params = plugin.enter().params_arc();
            let slot = plugin.enter().snapshot_slot();
            let queue = StateLoadQueue::new(1);
            let backup = ParamsBackup::capture(&*params);
            let expected = 42u32.to_le_bytes().to_vec();

            // 1. Host-owned pre-activation load (`can_own = true`).
            apply_or_queue_state(
                &plugin,
                &*params,
                &slot,
                &queue,
                DeserializedState {
                    extra: Some(expected.clone()),
                    ..Default::default()
                },
                &backup,
                can_own,
            )
            .expect("pre-activation load succeeds");

            // 2. Save BEFORE activation (both host-owned and non-owned views) sees `expected`.
            assert_eq!(
                custom_state_for_save(&plugin, &slot, &queue, true),
                expected
            );
            assert_eq!(super::custom_state_view(&slot, &queue), expected);

            // 3. Activate consumes pending tag; live save continues returning `expected`.
            {
                let mut guard = plugin.enter();
                assert_eq!(guard.pending_tag.take(), Some(42));
                guard.active_tag = Some(43);
            }
            assert_eq!(
                custom_state_for_save(&plugin, &slot, &queue, true),
                43u32.to_le_bytes()
            );
        }
    }

    #[test]
    fn older_publisher_snapshot_does_not_override_decoded_state_load() {
        let plugin = Arc::new(PluginCell::new(SwapPlugin::create()));
        let slot = plugin.enter().snapshot_slot();
        let queue = Arc::new(StateLoadQueue::new(1));

        slot.store_inline(|buf| buf.push(1));
        // Background publisher publishes A before any load.
        crate::snapshot::SnapshotPublisher::new(&slot).publish(b"OLD_A".to_vec());
        assert_eq!(slot.read(), Some(b"OLD_A".to_vec()));

        // Queued decoded load swaps in B (tag = 99) on the audio thread.
        let expected_b = 99u32.to_le_bytes().to_vec();
        let handle = queue.push_with_backup_and_decoded(
            DeserializedState {
                extra: Some(expected_b.clone()),
                ..Default::default()
            },
            None,
            Some(DecodedState::new(99u32)),
        );
        {
            let mut guard = plugin.enter();
            assert!(matches!(
                apply_queued_state(&mut *guard, &queue),
                Some(Ok(()))
            ));
            assert_eq!(super::custom_state_view(&slot, &queue), expected_b);
            let ticket = guard
                .snapshot_slot()
                .pending_request()
                .expect("fresh requested");
            let bytes = guard.save_state();
            guard
                .snapshot_slot()
                .serve(ticket, |buf| buf.extend_from_slice(&bytes));
        }
        assert_eq!(queue.wait_applied(&handle, Duration::ZERO), Some(true));

        // Active save and off-thread save must both see B, not pre-load publisher A.
        assert_eq!(super::save_extra(&slot), expected_b);
        assert!(slot.read_offthread().is_none());
        assert_eq!(
            crate::export::read_custom_state_offthread(&*plugin.enter()),
            expected_b
        );

        // A new publisher snapshot C belonging to the current generation wins again.
        crate::snapshot::SnapshotPublisher::new(&slot).publish(b"NEW_C".to_vec());
        assert_eq!(super::save_extra(&slot), b"NEW_C".to_vec());
        assert_eq!(slot.read_offthread(), Some(b"NEW_C".to_vec()));
        crate::snapshot::SnapshotPublisher::new(&slot).publish(Vec::new());
        assert_eq!(
            custom_state_for_save(&plugin, &slot, &queue, true),
            Vec::<u8>::new()
        );
        assert_eq!(super::custom_state_view(&slot, &queue), Vec::<u8>::new());
    }

    #[test]
    fn negotiated_block_interval_expands_heartbeat_active_window() {
        let queue = Arc::new(StateLoadQueue::new(1));
        let slot = SnapshotSlot::new();
        // 8,192 frames @ 44.1 kHz ≈ 186 ms (exceeds the 150 ms default window).
        queue.set_block_interval(44_100.0, 8192);
        slot.set_block_interval(44_100.0, 8192);

        // Never processed -> still immediately inactive.
        assert!(!queue.is_audio_active_on_other_thread());
        assert!(!slot.is_audio_active_on_other_thread());

        let q = Arc::clone(&queue);
        let s = Arc::clone(&slot);
        std::thread::spawn(move || {
            crate::state::with_test_time(1_000, || {
                q.record_audio_block();
                let _ = s.pending_request();
            });
        })
        .join()
        .unwrap();

        // 175 ms later (> 150 ms default, < 186 ms + 50 ms margin): still active!
        crate::state::with_test_time(176_000, || {
            assert!(queue.is_audio_active_on_other_thread());
            assert!(slot.is_audio_active_on_other_thread());
        });

        // Explicit stop clears activity immediately.
        queue.mark_audio_inactive();
        slot.mark_audio_inactive();
        assert!(!queue.is_audio_active_on_other_thread());
        assert!(!slot.is_audio_active_on_other_thread());
    }
}

#[cfg(all(test, feature = "loom"))]
mod plugin_cell_loom_tests {
    use super::PluginCell;
    use loom::cell::UnsafeCell;
    use loom::sync::Arc;
    use loom::thread;

    /// Two owners take turns through `enter`. The plugin state is a loom
    /// `UnsafeCell`, so loom reports any interleaving where the handoff
    /// fails to order one owner's writes before the other's access, and the
    /// final count proves neither increment was lost.
    #[test]
    fn loom_handoff_orders_each_owners_writes() {
        loom::model(|| {
            let cell = Arc::new(PluginCell::new(UnsafeCell::new(0u32)));
            let other = Arc::clone(&cell);
            let audio = thread::spawn(move || {
                let guard = other.enter();
                // SAFETY: the guard is the only access to the state.
                guard.with_mut(|n| unsafe { *n += 1 });
            });
            {
                let guard = cell.enter();
                // SAFETY: as above.
                guard.with_mut(|n| unsafe { *n += 1 });
            }
            audio.join().unwrap();
            let guard = cell.enter();
            // SAFETY: both other owners have released.
            assert_eq!(guard.with(|n| unsafe { *n }), 2);
        });
    }

    /// `try_enter` never hands out a second guard while one is live.
    #[test]
    fn loom_try_enter_admits_one_owner() {
        loom::model(|| {
            let cell = Arc::new(PluginCell::new(UnsafeCell::new(0u32)));
            let other = Arc::clone(&cell);
            let audio = thread::spawn(move || {
                if let Some(guard) = other.try_enter() {
                    // SAFETY: the guard is the only access to the state.
                    guard.with_mut(|n| unsafe { *n += 1 });
                }
            });
            if let Some(guard) = cell.try_enter() {
                // SAFETY: as above.
                guard.with_mut(|n| unsafe { *n += 1 });
            }
            audio.join().unwrap();
        });
    }
}
