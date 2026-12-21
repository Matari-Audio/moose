//! CLAP 1.2 draft extensions wired behind `feature = "clap-draft"`:
//! - `clap.params-origin/1` (plugin visual/bipolar parameter origin)
//! - `clap.gain-adjustment-metering/0` (live mixer-strip gain-reduction metering in dB)
//! - `clap.param-hovered/1` (host notification of hovered parameter control)
//! - `clap.undo/4` + `clap.undo_context/4` (grouped undo boundaries, host undo/redo requests, and host undo context state)

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use clap_sys::ext::params::{CLAP_PARAM_RESCAN_VALUES, clap_host_params};
use clap_sys::id::{CLAP_INVALID_ID, clap_id};
use clap_sys::plugin::clap_plugin;
use moose_core::editor::EditGroup;
use moose_core::export::PluginExport;
use moose_core::wrapper::run_extern_callback_with;
use moose_params::{ParamCatalog, ParamFunction, Params};

#[cfg(test)]
use crate::data_from_plugin;
use crate::draft::{
    clap_host_param_hovered, clap_host_undo, clap_plugin_gain_adjustment_metering,
    clap_plugin_params_origin, clap_plugin_undo_context,
};
use crate::host_handle::{HostHandle, MainThread};
use crate::{run_latched_main_callback, try_data_from_plugin};

/// Host-supplied undo context state delivered through `clap.undo_context/4`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct UndoContextState {
    pub(crate) can_undo: bool,
    pub(crate) can_redo: bool,
    pub(crate) undo_name: String,
    pub(crate) redo_name: String,
}

unsafe extern "C" fn params_origin_get<P: PluginExport>(
    plugin: *const clap_plugin,
    param_id: clap_id,
    out_value: *mut f64,
) -> bool {
    if out_value.is_null() {
        return false;
    }
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return false;
    };
    run_extern_callback_with::<P, bool>("CLAP", "params_origin_get", false, || {
        let Some(origin) = data.params_arc.param_origin(param_id) else {
            return false;
        };
        let exposed = crate::catalog_sync::lock_exposed(&data.exposed);
        let Some(info) = exposed.infos().find(|info| info.id == param_id) else {
            return false;
        };
        if !valid_origin(&info.range, origin) {
            return false;
        }
        // SAFETY: `out_value` is non-null (checked on entry) and writable per CLAP.
        unsafe { ptr::write(out_value, origin) };
        true
    })
}

fn valid_origin(range: &moose_params::ParamRange, origin: f64) -> bool {
    origin.is_finite()
        && (range.min()..=range.max()).contains(&origin)
        && (crate::params_ext::range_flags(range) & clap_sys::ext::params::CLAP_PARAM_IS_STEPPED
            == 0
            || origin.fract() == 0.0)
}

pub(crate) fn make_params_origin_extension<P: PluginExport>() -> clap_plugin_params_origin {
    clap_plugin_params_origin {
        get: Some(params_origin_get::<P>),
    }
}

/// Bit 63 in `ClapPluginData::gain_reduction_param` indicates the declared
/// `ParamFunction::GainReduction` parameter uses a non-negative reduction
/// magnitude range (`min >= 0 && max > 0`), so positive values are negated
/// to CLAP's negative-dB gain-adjustment convention.
const GAIN_REDUCTION_NEGATE_BIT: u64 = 1u64 << 63;

/// Scan `catalog` for the plugin's [`ParamFunction::GainReduction`] parameter
/// and encode it for wait-free audio-thread lookup (`0` when absent).
pub(crate) fn find_gain_reduction_param(catalog: &ParamCatalog, params: &dyn Params) -> u64 {
    for info in catalog.iter() {
        if params.parameter_function(info.id) == Some(ParamFunction::GainReduction) {
            let negate = info.range.min() >= 0.0 && info.range.max() > 0.0;
            let encoded = u64::from(info.id) + 1;
            return if negate {
                encoded | GAIN_REDUCTION_NEGATE_BIT
            } else {
                encoded
            };
        }
    }
    0
}

unsafe extern "C" fn gain_adjustment_metering_get<P: PluginExport>(
    plugin: *const clap_plugin,
) -> f64 {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return 0.0;
    };
    run_extern_callback_with::<P, f64>("CLAP", "gain_adjustment_metering_get", 0.0, || {
        let encoded = data.gain_reduction_param.load(Ordering::Acquire);
        if encoded == 0 {
            return 0.0;
        }
        let negate = (encoded & GAIN_REDUCTION_NEGATE_BIT) != 0;
        let Ok(param_id) = u32::try_from((encoded & !GAIN_REDUCTION_NEGATE_BIT) - 1) else {
            return 0.0;
        };
        let Some(plain) = data.params_arc.get_plain(param_id) else {
            return 0.0;
        };
        if !plain.is_finite() {
            return 0.0;
        }
        if negate {
            if plain == 0.0 { 0.0 } else { -plain }
        } else {
            plain
        }
    })
}

pub(crate) fn make_gain_adjustment_metering_extension<P: PluginExport>()
-> clap_plugin_gain_adjustment_metering {
    clap_plugin_gain_adjustment_metering {
        get: Some(gain_adjustment_metering_get::<P>),
    }
}

unsafe extern "C" fn undo_context_set_can_undo<P: PluginExport>(
    plugin: *const clap_plugin,
    can_undo: bool,
) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "undo_context_set_can_undo", (), || {
        data.undo_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .can_undo = can_undo;
    });
}

unsafe extern "C" fn undo_context_set_can_redo<P: PluginExport>(
    plugin: *const clap_plugin,
    can_redo: bool,
) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "undo_context_set_can_redo", (), || {
        data.undo_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .can_redo = can_redo;
    });
}

unsafe extern "C" fn undo_context_set_undo_name<P: PluginExport>(
    plugin: *const clap_plugin,
    name: *const c_char,
) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "undo_context_set_undo_name", (), || {
        let text = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is non-null (checked above) and NUL-terminated UTF-8 per CLAP.
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
        };
        data.undo_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .undo_name = text;
    });
}

unsafe extern "C" fn undo_context_set_redo_name<P: PluginExport>(
    plugin: *const clap_plugin,
    name: *const c_char,
) {
    // SAFETY: `plugin` is null or our live instance.
    let Some(data) = (unsafe { try_data_from_plugin::<P>(plugin) }) else {
        return;
    };
    run_latched_main_callback::<P, ()>(data, "undo_context_set_redo_name", (), || {
        let text = if name.is_null() {
            String::new()
        } else {
            // SAFETY: `name` is non-null (checked above) and NUL-terminated UTF-8 per CLAP.
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
        };
        data.undo_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .redo_name = text;
    });
}

pub(crate) fn make_undo_context_extension<P: PluginExport>() -> clap_plugin_undo_context {
    clap_plugin_undo_context {
        set_can_undo: Some(undo_context_set_can_undo::<P>),
        set_can_redo: Some(undo_context_set_can_redo::<P>),
        set_undo_name: Some(undo_context_set_undo_name::<P>),
        set_redo_name: Some(undo_context_set_redo_name::<P>),
    }
}

/// `[main-thread]` Forward a pointer-hover change to `clap.param-hovered/1`.
///
/// # Safety
/// `host` and `ext` (if non-null) must still be alive.
pub(crate) unsafe fn notify_param_hovered(
    host: HostHandle<MainThread>,
    ext: *const clap_host_param_hovered,
    id: Option<u32>,
) {
    let raw = host.as_raw();
    if raw.is_null() || ext.is_null() {
        return;
    }
    // SAFETY: `ext` is non-null (checked above) and live per caller contract.
    if let Some(update) = unsafe { (*ext).update } {
        // SAFETY: `raw` is the live host pointer and `update` is `[main-thread]`,
        // proved by `HostHandle<MainThread>`.
        unsafe { update(raw, id.unwrap_or(CLAP_INVALID_ID)) };
    }
}

/// Maximum number of queued edit-group pairs (`Begin` + reserved `End`)
/// waiting for the host main thread. Each admitted `Begin` reserves its
/// matching `End` slot so an open change can never lose its closing edge.
const MAX_PENDING_GROUPS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UndoOp {
    Begin,
    End,
    RequestUndo,
    RequestRedo,
}

/// Frozen state stream, or a capture failure (never substitute later live state).
pub(crate) type UndoSnapshot = Result<std::sync::Arc<Vec<u8>>, ()>;

#[derive(Clone, Debug)]
struct QueuedEdge {
    op: UndoOp,
    gui_seq: u64,
    edge_id: u64,
    /// `Begin` only: `true` when this group's GUI operations are staged until
    /// `begin_change` executes on the host, so zero operations from this group
    /// reside in `gui_changes` while `Begin` is pending.
    staged: bool,
    snapshot: Option<UndoSnapshot>,
    /// `End` only: the action name for `change_made` (`None` = "Edit").
    label: Option<CString>,
}

/// A host-safe undo label: non-empty, no interior NUL.
fn undo_label(label: Option<&str>) -> Option<CString> {
    label
        .filter(|l| !l.is_empty())
        .and_then(|l| CString::new(l).ok())
}

/// Single-atomic packing for `(gate_seq, is_begin)` eliminating TOCTOU between
/// sequence ceiling and `Begin` blocking flag.
const GATE_BEGIN_BIT: u64 = 1u64 << 63;
const GATE_SEQ_MASK: u64 = !GATE_BEGIN_BIT;
const GATE_NONE: u64 = GATE_SEQ_MASK;

#[inline]
const fn pack_gate(entry: Option<(u64, bool)>) -> u64 {
    match entry {
        Some((seq, is_begin)) => (seq & GATE_SEQ_MASK) | if is_begin { GATE_BEGIN_BIT } else { 0 },
        None => GATE_NONE,
    }
}

#[inline]
const fn unpack_gate(raw: u64) -> (u64, bool) {
    (raw & GATE_SEQ_MASK, (raw & GATE_BEGIN_BIT) != 0)
}

/// Cap on staged GUI operations held for back-to-back overflowing undo groups
/// while an earlier overflowing group is still draining.
const MAX_STAGED_GUI_OPS: usize = 4096;

#[derive(Default)]
struct UndoGroupInner {
    pending: VecDeque<QueuedEdge>,
    explicit_reporting: bool,
    /// Currently delivering edge `(gui_seq, is_begin)`. Keeping `is_begin = true`
    /// while `notify_edit_group(EditGroup::Begin)` is in flight prevents audio
    /// flushes from emitting overflow events before `begin_change` returns.
    delivering: Option<(u64, bool)>,
    /// Number of admitted `Begin` edges currently awaiting their matching `End`
    /// (on the editor side) — each reserves one slot in `pending`.
    open_admitted: usize,
    /// Number of `Begin` edges rejected at capacity whose matching `End` must
    /// also be suppressed so we never emit an unpaired `change_made`.
    open_suppressed: usize,
    /// Monotonic identifier assigned to each enqueued edge (`1..`).
    last_enqueued_edge_id: u64,
    /// `edge_id` of the currently open top-level `Begin` while `open_admitted > 0`.
    current_group_begin_edge_id: u64,
    /// Whether the currently open top-level group is staging its GUI ops behind
    /// `current_group_begin_edge_id` until its `begin_change` delivers.
    current_group_staged: bool,
    /// Staged GUI operations `(wait_edge_id, change)` held until the matching
    /// edge finishes delivering on the host main thread, keeping back-to-back
    /// groups and post-group ungrouped edits strictly separated across both
    /// FIFO and overflow channels.
    staged_gui_ops: VecDeque<(u64, crate::data::GuiParamChange)>,
    /// Latest custom-state bytes written while an admitted edit group is open.
    staged_custom_state: Option<Vec<u8>>,
    /// Nesting depth of `begin_change` currently open on the host.
    host_open_depth: usize,
    /// Label given when the open top-level group began, used when its `End`
    /// carries none.
    open_label: Option<CString>,
}

/// Result of pushing a GUI parameter event through [`UndoGroupQueue::push_gui`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GuiPushStatus {
    /// Event was enqueued into `gui_changes` and sequenced with `UndoGroupQueue`.
    Queued,
    /// Enclosing edit group was suppressed at queue capacity; the producer must
    /// NOT mutate params, emit presentation notices, or trigger a rescan so the
    /// suppressed group cannot leak ungrouped edits.
    Suppressed,
    /// `gui_changes` ring buffer was full. When `in_undo_group` is `true`, the
    /// fallback `PARAM_RESCAN` must wait for the undo group boundary instead of
    /// firing out-of-band before `begin_change`.
    Overflow { in_undo_group: bool },
}

/// Ordered, reservation-backed `clap.undo/4` edit-group queue.
///
/// Coordinates `[main-thread]` `clap_host_undo` (`begin_change` / `change_made`
/// / `cancel_change`) with audio/flush-thread `gui_changes` draining via
/// lock-free sequence atomics so every `begin_change` precedes the gestures it
/// encloses and every `change_made` follows them.
pub(crate) struct UndoGroupQueue {
    inner: Mutex<UndoGroupInner>,
    gui_pushed: AtomicU64,
    gui_drained: AtomicU64,
    /// Packed `(gate_seq, is_begin)` boundary (`bit 63 = is_begin`, lower 63
    /// bits = sequence ceiling, `GATE_NONE` = no boundary). Single atomic so
    /// the audio thread never observes a torn gate.
    gui_gate: AtomicU64,
    /// Lowest `gui_seq` of a waiting `End`, or `u64::MAX` when none is waiting.
    /// `flush_gui_changes` signals `HostSignal::UNDO_GROUP` once `gui_drained`
    /// reaches this sequence.
    undo_wait_seq: AtomicU64,
    /// Lock-free mirror of whether any undo group is open, pending, or being
    /// delivered on the host (`flush_gui_changes` checks this without locking).
    has_group_activity: AtomicBool,
}

impl UndoGroupQueue {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(UndoGroupInner::default()),
            gui_pushed: AtomicU64::new(0),
            gui_drained: AtomicU64::new(0),
            gui_gate: AtomicU64::new(GATE_NONE),
            undo_wait_seq: AtomicU64::new(u64::MAX),
            has_group_activity: AtomicBool::new(false),
        }
    }

    fn apply_gui_change(
        gui_changes: &crate::data::GuiChangeQueue,
        change: crate::data::GuiParamChange,
    ) -> crate::gesture_queue::EnqueueOutcome {
        match change {
            crate::data::GuiParamChange::GestureBegin(id) => gui_changes.begin_edit(id),
            crate::data::GuiParamChange::Value(id, plain) => gui_changes.set_value(id, plain),
            crate::data::GuiParamChange::GestureEnd(id) => gui_changes.end_edit(id),
        }
    }

    fn stage_gui_change(
        staged: &mut VecDeque<(u64, crate::data::GuiParamChange)>,
        epoch: u64,
        change: crate::data::GuiParamChange,
    ) {
        if let crate::data::GuiParamChange::Value(id, plain) = change {
            if let Some((last_epoch, crate::data::GuiParamChange::Value(last_id, last_val))) =
                staged.back_mut()
                && *last_epoch == epoch
                && *last_id == id
            {
                *last_val = plain;
                return;
            }
            if staged.len() >= MAX_STAGED_GUI_OPS {
                // Coalesce into an earlier value for the same `(epoch, id)` so
                // gesture brackets are never dropped.
                for (e, existing) in staged.iter_mut().rev() {
                    if *e == epoch
                        && let crate::data::GuiParamChange::Value(existing_id, existing_val) =
                            existing
                        && *existing_id == id
                    {
                        *existing_val = plain;
                        return;
                    }
                }
            }
        }
        staged.push_back((epoch, change));
    }

    /// Serialize editor producers with group edges. The audio consumer never locks.
    ///
    /// When an enclosing edit group was suppressed at capacity
    /// (`open_suppressed > 0`), `make_change` is NOT invoked and
    /// [`GuiPushStatus::Suppressed`] is returned so suppressed groups never leak
    /// ungrouped edits or mutate parameters out-of-band.
    ///
    /// When the current group is staged behind an earlier overflowing group,
    /// `change` is held in `staged_gui_ops` until this group's `begin_change`
    /// opens on the host so back-to-back overflowing groups never merge.
    pub(crate) fn push_gui_change(
        &self,
        gui_changes: &crate::data::GuiChangeQueue,
        make_change: impl FnOnce() -> crate::data::GuiParamChange,
    ) -> (GuiPushStatus, Option<crate::gesture_queue::EnqueueOutcome>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.open_suppressed > 0 {
            return (GuiPushStatus::Suppressed, None);
        }
        let change = make_change();
        if inner.open_admitted > 0 {
            if inner.current_group_staged {
                let wait_edge_id = inner.current_group_begin_edge_id;
                Self::stage_gui_change(&mut inner.staged_gui_ops, wait_edge_id, change);
                return (GuiPushStatus::Queued, None);
            }
        } else if !inner.pending.is_empty()
            || inner.delivering.is_some()
            || inner.host_open_depth > 0
            || !inner.staged_gui_ops.is_empty()
        {
            let wait_edge_id = inner.last_enqueued_edge_id;
            Self::stage_gui_change(&mut inner.staged_gui_ops, wait_edge_id, change);
            return (GuiPushStatus::Queued, None);
        }
        let outcome = Self::apply_gui_change(gui_changes, change);
        if outcome.is_fifo() {
            self.gui_pushed.fetch_add(1, Ordering::Release);
            (GuiPushStatus::Queued, Some(outcome))
        } else {
            let in_undo_group = inner.open_admitted > 0
                || !inner.pending.is_empty()
                || inner.delivering.is_some()
                || inner.host_open_depth > 0;
            (GuiPushStatus::Overflow { in_undo_group }, Some(outcome))
        }
    }

    /// Test-only helper matching direct FIFO pushes inside undo groups.
    #[cfg(test)]
    pub(crate) fn push_gui(&self, push: impl FnOnce() -> bool) -> GuiPushStatus {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.open_suppressed > 0 {
            return GuiPushStatus::Suppressed;
        }
        if push() {
            self.gui_pushed.fetch_add(1, Ordering::Release);
            GuiPushStatus::Queued
        } else {
            let in_undo_group = inner.open_admitted > 0
                || !inner.pending.is_empty()
                || inner.delivering.is_some()
                || inner.host_open_depth > 0;
            GuiPushStatus::Overflow { in_undo_group }
        }
    }

    /// Lock-free audio/flush-thread check: whether any undo group is currently
    /// open, queued, or open on the host.
    #[inline]
    pub(crate) fn has_group_activity(&self) -> bool {
        self.has_group_activity.load(Ordering::Acquire)
    }

    /// Lock-free audio/flush-thread gate: current sequence ceiling before any
    /// undelivered boundary.
    #[inline]
    pub(crate) fn begin_gate(&self) -> u64 {
        unpack_gate(self.gui_gate.load(Ordering::Acquire)).0
    }

    /// Lock-free audio/flush-thread check: number of `gui_changes` drained so far.
    #[inline]
    pub(crate) fn gui_drained(&self) -> u64 {
        self.gui_drained.load(Ordering::Acquire)
    }

    /// Lock-free audio/flush-thread check: atomically inspects the packed
    /// `(gate_seq, is_begin)` word to determine whether an undelivered or
    /// in-flight `UndoOp::Begin` blocks overflow emission at `seq`.
    #[inline]
    pub(crate) fn is_begin_gate_blocking(&self, seq: u64) -> bool {
        let (gate_seq, is_begin) = unpack_gate(self.gui_gate.load(Ordering::Acquire));
        is_begin && seq >= gate_seq
    }

    /// Record that `count` FIFO `GuiParamChange` events were accepted by `flush_gui_changes`.
    #[inline]
    pub(crate) fn note_gui_drained_n(&self, count: u64) {
        if count > 0 {
            self.gui_drained.fetch_add(count, Ordering::AcqRel);
        }
    }

    /// Returns `true` if `gui_drained` has reached a waiting `End` boundary and
    /// the host main thread should be woken (`HostSignal::UNDO_GROUP`).
    #[inline]
    pub(crate) fn should_wake_main_thread(&self) -> bool {
        let wait = self.undo_wait_seq.load(Ordering::Acquire);
        wait != u64::MAX && self.gui_drained.load(Ordering::Acquire) >= wait
    }

    /// Returns `true` if there is any queued undo operation awaiting main-thread
    /// delivery.
    pub(crate) fn has_pending(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .is_empty()
    }

    /// Record custom-state bytes written while an admitted edit group is open
    /// so the matching `End` retains them for `change_made`'s `state.save`.
    /// Suppressed groups drop their custom-state writes atomically so nothing
    /// leaks outside the suppressed group.
    pub(crate) fn push_custom_state(&self, data: Vec<u8>, push: impl FnOnce(Vec<u8>)) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.open_suppressed > 0 {
            return;
        }
        if inner.open_admitted > 0 {
            inner.staged_custom_state = Some(data.clone());
        }
        push(data);
    }

    /// Enqueue an editor edit-group edge or undo/redo request. Returns `true`
    /// when the main thread should be woken.
    pub(crate) fn enqueue(
        &self,
        op: UndoOp,
        label: Option<&str>,
        gui_changes: &crate::data::GuiChangeQueue,
        capture: impl FnOnce(Option<Vec<u8>>) -> UndoSnapshot,
    ) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let seq = self.gui_pushed.load(Ordering::Acquire);
        match op {
            UndoOp::Begin => {
                if inner.open_suppressed > 0 {
                    inner.open_suppressed += 1;
                    return false;
                }
                if inner.open_admitted > 0 {
                    // Already inside an admitted outer group: track nesting depth
                    // without consuming extra queue slots.
                    inner.open_admitted += 1;
                    return false;
                }
                // Keep room for both edges (`Begin` + reserved `End`) of this
                // top-level group.
                let needed = inner.pending.len() + 2;
                if needed > MAX_PENDING_GROUPS * 2 {
                    inner.open_suppressed += 1;
                    return false;
                }
                inner.last_enqueued_edge_id = inner.last_enqueued_edge_id.wrapping_add(1);
                let edge_id = inner.last_enqueued_edge_id;
                let prior_group_live = !inner.pending.is_empty()
                    || inner.delivering.is_some()
                    || inner.host_open_depth > 0;
                // Unconditionally stage this group whenever any earlier edge is
                // still live, any overflow is pending, or prior ops are staged,
                // so neither exact-capacity groups nor overflowing groups can
                // ever leak events across group boundaries.
                let stage_this_group = prior_group_live
                    || gui_changes.has_pending_overflow()
                    || !inner.staged_gui_ops.is_empty();
                inner.explicit_reporting = true;
                inner.open_admitted = 1;
                inner.current_group_begin_edge_id = edge_id;
                inner.current_group_staged = stage_this_group;
                inner.open_label = undo_label(label);
                inner.pending.push_back(QueuedEdge {
                    op: UndoOp::Begin,
                    gui_seq: seq,
                    edge_id,
                    staged: stage_this_group,
                    snapshot: None,
                    label: None,
                });
                self.refresh_state(&inner);
                true
            }
            UndoOp::End => {
                if inner.open_suppressed > 0 {
                    inner.open_suppressed -= 1;
                    return false;
                }
                if inner.open_admitted == 0 {
                    // Unmatched End with no open Begin: never emit a stray
                    // `change_made` to the host.
                    return false;
                }
                inner.open_admitted -= 1;
                if inner.open_admitted > 0 {
                    // Inner nested group ended; outer group remains open.
                    return false;
                }
                inner.last_enqueued_edge_id = inner.last_enqueued_edge_id.wrapping_add(1);
                let edge_id = inner.last_enqueued_edge_id;
                inner.current_group_begin_edge_id = 0;
                inner.current_group_staged = false;
                let snapshot = Some(capture(inner.staged_custom_state.take()));
                let label = undo_label(label).or_else(|| inner.open_label.take());
                inner.open_label = None;
                inner.pending.push_back(QueuedEdge {
                    op: UndoOp::End,
                    gui_seq: seq,
                    edge_id,
                    staged: false,
                    snapshot,
                    label,
                });
                self.refresh_state(&inner);
                true
            }
            UndoOp::RequestUndo | UndoOp::RequestRedo => {
                if !inner.explicit_reporting || inner.open_suppressed > 0 {
                    return false;
                }
                let reserved = usize::from(inner.open_admitted > 0);
                let needed = inner.pending.len() + reserved + 1;
                if needed > MAX_PENDING_GROUPS * 2 {
                    return false;
                }
                inner.last_enqueued_edge_id = inner.last_enqueued_edge_id.wrapping_add(1);
                let edge_id = inner.last_enqueued_edge_id;
                inner.pending.push_back(QueuedEdge {
                    op,
                    gui_seq: seq,
                    edge_id,
                    staged: false,
                    snapshot: None,
                    label: None,
                });
                self.refresh_state(&inner);
                true
            }
        }
    }

    fn refresh_state(&self, inner: &UndoGroupInner) {
        let gate = inner.delivering.or_else(|| {
            inner
                .pending
                .iter()
                .find(|item| matches!(item.op, UndoOp::Begin | UndoOp::End))
                .map(|item| (item.gui_seq, item.op == UndoOp::Begin && !item.staged))
        });
        self.gui_gate.store(pack_gate(gate), Ordering::Release);
        let active = inner.open_admitted > 0
            || !inner.pending.is_empty()
            || inner.delivering.is_some()
            || inner.host_open_depth > 0
            || !inner.staged_gui_ops.is_empty();
        self.has_group_activity.store(active, Ordering::Release);
    }

    fn replay_staged_for_edge(
        &self,
        inner: &mut UndoGroupInner,
        delivered_op: UndoOp,
        delivered_edge_id: u64,
        gui_changes: &crate::data::GuiChangeQueue,
        gui_overflow: &AtomicBool,
    ) -> bool {
        // Replay any GUI ops staged behind this edge now that it has finished
        // delivering on the host main thread.
        let mut replayed_fifo = 0_u64;
        let mut replayed_any = false;
        while let Some(&(wait_edge_id, _)) = inner.staged_gui_ops.front() {
            if wait_edge_id != delivered_edge_id {
                break;
            }
            let Some((_, change)) = inner.staged_gui_ops.pop_front() else {
                break;
            };
            replayed_any = true;
            let outcome = Self::apply_gui_change(gui_changes, change);
            if outcome.is_fifo() {
                replayed_fifo += 1;
            } else if outcome.is_overflow() {
                gui_overflow.store(true, Ordering::Release);
            }
        }
        if delivered_op == UndoOp::Begin && inner.current_group_begin_edge_id == delivered_edge_id {
            // Group is still open on the editor side: subsequent edits now flow
            // straight into `gui_changes` instead of staging behind an
            // already-delivered `Begin`.
            inner.current_group_staged = false;
        }
        if replayed_fifo > 0 {
            let new_pushed =
                self.gui_pushed.fetch_add(replayed_fifo, Ordering::AcqRel) + replayed_fifo;
            for edge in &mut inner.pending {
                if edge.gui_seq < new_pushed {
                    edge.gui_seq = new_pushed;
                }
            }
        }
        replayed_any
    }

    /// `[main-thread]` Drain ready `Begin` / `End` / undo / redo operations into
    /// `clap.undo/4`. Returns `true` if `Begin` unblocked queued `gui_changes`
    /// and the caller should poke `params.request_flush`.
    ///
    /// # Safety
    /// `host`, `ext`, and `host_params` (when non-null) must be live on the host
    /// main thread.
    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn drain_main_thread(
        &self,
        host: HostHandle<MainThread>,
        ext: *const clap_host_undo,
        host_params: *const clap_host_params,
        gui_changes: &crate::data::GuiChangeQueue,
        gui_overflow: &AtomicBool,
        save_override: &moose_core::thread::MainThreadCell<Option<UndoSnapshot>>,
        main: &moose_core::thread::MainThread,
    ) -> bool {
        struct OverrideGuard<'a> {
            slot: &'a moose_core::thread::MainThreadCell<Option<UndoSnapshot>>,
            main: &'a moose_core::thread::MainThread,
        }
        impl Drop for OverrideGuard<'_> {
            fn drop(&mut self) {
                *self.slot.borrow_mut(self.main) = None;
            }
        }

        let mut request_flush = false;
        loop {
            let next = {
                let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
                if inner.delivering.is_some() {
                    break;
                }
                let Some(front) = inner.pending.front() else {
                    self.undo_wait_seq.store(u64::MAX, Ordering::Release);
                    self.refresh_state(&inner);
                    break;
                };
                let wait_seq = front.gui_seq;
                let op = front.op;
                let edge_id = front.edge_id;
                let staged = front.staged;
                // Only wait for overflow/retry when the FIFO has no newer
                // events queued ahead of `wait_seq` (`gui_pushed <= wait_seq`),
                // preventing circular deadlock when later FIFO ops precede
                // overflow behind an earlier boundary.
                let edge_waits_for_overflow = !matches!(op, UndoOp::Begin) || staged;
                let wait_for_overflow = edge_waits_for_overflow
                    && self.gui_pushed.load(Ordering::Acquire) <= wait_seq
                    && (gui_changes.has_pending_overflow() || gui_changes.has_pending_retry());
                if self.gui_drained.load(Ordering::Acquire) < wait_seq || wait_for_overflow {
                    // Publish the wait target, then re-check so a concurrent
                    // flush cannot miss our wait store.
                    self.undo_wait_seq.store(wait_seq, Ordering::Release);
                    let still_waiting = self.gui_drained.load(Ordering::Acquire) < wait_seq
                        || (edge_waits_for_overflow
                            && self.gui_pushed.load(Ordering::Acquire) <= wait_seq
                            && (gui_changes.has_pending_overflow()
                                || gui_changes.has_pending_retry()));
                    if still_waiting {
                        request_flush = true;
                        break;
                    }
                }
                inner.delivering = Some((wait_seq, op == UndoOp::Begin));
                match op {
                    UndoOp::Begin => {
                        let _ = inner.pending.pop_front();
                        inner.host_open_depth += 1;
                        self.refresh_state(&inner);
                        Some((
                            UndoOp::Begin,
                            inner.host_open_depth == 1,
                            edge_id,
                            None,
                            None,
                        ))
                    }
                    UndoOp::End => {
                        let edge = inner.pending.pop_front();
                        self.undo_wait_seq.store(u64::MAX, Ordering::Release);
                        let close_host = if inner.host_open_depth > 0 {
                            inner.host_open_depth -= 1;
                            inner.host_open_depth == 0
                        } else {
                            false
                        };
                        let (snapshot, label) =
                            edge.map_or((None, None), |item| (item.snapshot, item.label));
                        Some((UndoOp::End, close_host, edge_id, snapshot, label))
                    }
                    UndoOp::RequestUndo | UndoOp::RequestRedo => {
                        let _ = inner.pending.pop_front();
                        Some((op, true, edge_id, None, None))
                    }
                }
            };
            let mut delivered_edge = None;
            if let Some((op, notify_host, edge_id, snapshot, label)) = next {
                delivered_edge = Some((op, edge_id));
                if notify_host {
                    match op {
                        UndoOp::Begin => {
                            // SAFETY: `host` and `ext` are live on the host main thread per caller contract.
                            unsafe { notify_edit_group(host, ext, EditGroup::Begin, None) };
                        }
                        UndoOp::End => {
                            // If `gui_changes` overflowed during this group, emit the
                            // fallback `RESCAN_VALUES` strictly inside `begin_change`
                            // .. `change_made` once all FIFO + overflow events have drained.
                            if !gui_changes.has_pending_overflow()
                                && !gui_changes.has_pending_retry()
                                && gui_overflow.swap(false, Ordering::AcqRel)
                            {
                                // SAFETY: `host` and `host_params` are live on the host main thread.
                                unsafe {
                                    host.params_rescan(host_params, CLAP_PARAM_RESCAN_VALUES);
                                };
                            }
                            let _guard = snapshot.map(|bytes| {
                                *save_override.borrow_mut(main) = Some(bytes);
                                OverrideGuard {
                                    slot: save_override,
                                    main,
                                }
                            });
                            // SAFETY: `host` and `ext` are live on the host main thread per caller contract.
                            unsafe {
                                notify_edit_group(host, ext, EditGroup::End, label.as_deref());
                            };
                        }
                        UndoOp::RequestUndo => {
                            // SAFETY: `host` and `ext` are live on the host main thread per caller contract.
                            unsafe { notify_request_undo(host, ext) };
                        }
                        UndoOp::RequestRedo => {
                            // SAFETY: `host` and `ext` are live on the host main thread per caller contract.
                            unsafe { notify_request_redo(host, ext) };
                        }
                    }
                }
            }
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((delivered_op, delivered_edge_id)) = delivered_edge {
                request_flush |= self.replay_staged_for_edge(
                    &mut inner,
                    delivered_op,
                    delivered_edge_id,
                    gui_changes,
                    gui_overflow,
                );
            }
            inner.delivering = None;
            self.refresh_state(&inner);
            request_flush |= self.gui_pushed.load(Ordering::Acquire) > self.gui_drained()
                || gui_changes.has_pending_overflow()
                || gui_changes.has_pending_retry();
        }
        // Safety net: if all groups drained while an overflow flag remained set
        // and the FIFO is now completely empty, rescan values on the host now.
        if !self.has_group_activity()
            && gui_changes.is_empty()
            && gui_overflow.swap(false, Ordering::AcqRel)
        {
            // SAFETY: `host` and `host_params` are live on the host main thread.
            unsafe { host.params_rescan(host_params, CLAP_PARAM_RESCAN_VALUES) };
        }
        request_flush
    }

    /// `[main-thread]` Cancel any still-open host undo transaction on destroy so
    /// the host is never left with an unpaired `begin_change`.
    ///
    /// # Safety
    /// `host` and `ext` (when non-null) must be live on the host main thread.
    pub(crate) unsafe fn cancel_open_on_destroy(
        &self,
        host: HostHandle<MainThread>,
        ext: *const clap_host_undo,
    ) {
        let was_open = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.pending.clear();
            inner.staged_gui_ops.clear();
            inner.open_admitted = 0;
            inner.open_suppressed = 0;
            inner.current_group_begin_edge_id = 0;
            inner.current_group_staged = false;
            self.gui_gate.store(GATE_NONE, Ordering::Release);
            self.undo_wait_seq.store(u64::MAX, Ordering::Release);
            let open = inner.host_open_depth > 0;
            inner.host_open_depth = 0;
            inner.open_label = None;
            self.has_group_activity.store(false, Ordering::Release);
            open
        };
        if was_open {
            let raw = host.as_raw();
            if !raw.is_null() && !ext.is_null() {
                // SAFETY: `ext` is non-null (checked above) and live per caller contract.
                if let Some(cancel) = unsafe { (*ext).cancel_change } {
                    // SAFETY: `raw` is the live host pointer on the host main thread.
                    unsafe { cancel(raw) };
                }
            }
        }
    }
}

/// `[main-thread]` Map an editor edit group onto `clap.undo/4` `begin_change`
/// / `change_made`.
///
/// # Safety
/// `host` and `ext` (if non-null) must still be alive.
pub(crate) unsafe fn notify_edit_group(
    host: HostHandle<MainThread>,
    ext: *const clap_host_undo,
    edge: EditGroup,
    name: Option<&CStr>,
) {
    let raw = host.as_raw();
    if raw.is_null() || ext.is_null() {
        return;
    }
    match edge {
        EditGroup::Begin => {
            // SAFETY: `ext` is non-null (checked above) and live per caller contract.
            if let Some(begin) = unsafe { (*ext).begin_change } {
                // SAFETY: `raw` is the live host pointer on the host main thread.
                unsafe { begin(raw) };
            }
        }
        EditGroup::End => {
            // SAFETY: `ext` is non-null (checked above) and live per caller contract.
            if let Some(done) = unsafe { (*ext).change_made } {
                // `clap/ext/draft/undo.h` requires a non-null UTF-8 name string
                // for every `change_made` call (delta may be null when unused).
                // Unnamed groups fall back to "Edit".
                let name = name.unwrap_or(c"Edit");
                // SAFETY: `raw` is the live host pointer on the host main thread and
                // `name` is a NUL-terminated C string that outlives the call.
                unsafe { done(raw, name.as_ptr(), ptr::null(), 0, false) };
            }
        }
    }
}

/// `[main-thread]` Forward an undo request to `clap.undo/4`.
///
/// # Safety
/// `host` and `ext` (if non-null) must still be alive.
pub(crate) unsafe fn notify_request_undo(host: HostHandle<MainThread>, ext: *const clap_host_undo) {
    let raw = host.as_raw();
    if raw.is_null() || ext.is_null() {
        return;
    }
    // SAFETY: `ext` is non-null (checked above) and live per caller contract.
    if let Some(req) = unsafe { (*ext).request_undo } {
        // SAFETY: `raw` is the live host pointer on the host main thread.
        unsafe { req(raw) };
    }
}

/// `[main-thread]` Forward a redo request to `clap.undo/4`.
///
/// # Safety
/// `host` and `ext` (if non-null) must still be alive.
pub(crate) unsafe fn notify_request_redo(host: HostHandle<MainThread>, ext: *const clap_host_undo) {
    let raw = host.as_raw();
    if raw.is_null() || ext.is_null() {
        return;
    }
    // SAFETY: `ext` is non-null (checked above) and live per caller contract.
    if let Some(req) = unsafe { (*ext).request_redo } {
        // SAFETY: `raw` is the live host pointer on the host main thread.
        unsafe { req(raw) };
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex};

    use clap_sys::host::clap_host;
    use clap_sys::version::CLAP_VERSION;
    use moose_core::buffer::AudioBuffer;
    use moose_core::config::AudioConfig;
    use moose_core::events::EventList;
    use moose_core::info::PluginInfo;
    use moose_core::meters::MeterStore;
    use moose_core::plugin::PluginRuntime;
    use moose_core::process::{ProcessContext, ProcessStatus};
    use moose_core::snapshot::SnapshotSlot;
    use moose_params::ParamInfo;
    use moose_test_fixtures::host_value_fixture::{TestParams, TestPlugin};

    use super::*;
    use crate::draft::{
        CLAP_EXT_PARAM_HOVERED, CLAP_EXT_PARAMS_ORIGIN, CLAP_EXT_UNDO, CLAP_EXT_UNDO_CONTEXT,
    };
    use crate::gui::clap_plugin_get_extension;
    use crate::host_context::editor_context;
    use crate::plugin::{clap_plugin_destroy, clap_plugin_init, clap_plugin_on_main_thread};
    use crate::{DescriptorHolder, create_plugin_instance};

    #[test]
    fn origin_matches_exposed_range_and_resolution() {
        let stepped = moose_params::ParamRange::Stepped {
            min: -2.0,
            max: 2.0,
            step: 1.0,
        };
        assert!(valid_origin(&stepped, -2.0));
        assert!(valid_origin(&stepped, 2.0));
        assert!(!valid_origin(&stepped, 0.5));
        assert!(!valid_origin(&stepped, 3.0));
        assert!(!valid_origin(&stepped, f64::NAN));
        let fractional = moose_params::ParamRange::Stepped {
            min: -2.0,
            max: 2.0,
            step: 0.5,
        };
        assert!(valid_origin(&fractional, 0.5));
    }

    struct OriginParams(TestParams);
    impl moose_params::__private::Sealed for OriginParams {}
    impl Params for OriginParams {
        fn param_infos(&self) -> Vec<ParamInfo> {
            self.0.param_infos()
        }
        fn count(&self) -> usize {
            self.0.count()
        }
        fn get_normalized(&self, id: u32) -> Option<f64> {
            self.0.get_normalized(id)
        }
        fn set_normalized(&self, id: u32, value: f64) {
            self.0.set_normalized(id, value);
        }
        fn get_plain(&self, id: u32) -> Option<f64> {
            self.0.get_plain(id)
        }
        fn set_plain(&self, id: u32, value: f64) {
            self.0.set_plain(id, value);
        }
        fn param_origin(&self, id: u32) -> Option<f64> {
            (id == self.0.param_infos()[0].id).then_some(0.25)
        }
        fn format_value(&self, id: u32, value: f64) -> Option<String> {
            self.0.format_value(id, value)
        }
        fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
            self.0.parse_value(id, text)
        }
        fn snap_smoothers(&self) {
            self.0.snap_smoothers();
        }
        fn set_sample_rate(&self, sample_rate: f64) {
            self.0.set_sample_rate(sample_rate);
        }
        fn serialize_persist(&self) -> Vec<u8> {
            self.0.serialize_persist()
        }
        fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
            self.0.collect_values()
        }
        fn restore_values(&self, entries: &[(u32, f64)]) {
            self.0.restore_values(entries);
        }
    }

    struct DraftPlugin {
        inner: TestPlugin,
        params: Arc<OriginParams>,
    }
    impl PluginExport for DraftPlugin {
        type Params = OriginParams;
        fn create() -> Self {
            let inner = TestPlugin::create();
            let params = Arc::new(OriginParams(TestParams::default()));
            Self { inner, params }
        }
        fn params(&self) -> &OriginParams {
            &self.params
        }
        fn params_arc(&self) -> Arc<OriginParams> {
            Arc::clone(&self.params)
        }
        fn meter_store(&self) -> Arc<MeterStore> {
            self.inner.meter_store()
        }
        fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
            self.inner.snapshot_slot()
        }
    }
    impl PluginRuntime for DraftPlugin {
        type Sample = f32;
        fn reset(&mut self, _: &AudioConfig) {}
        fn info() -> PluginInfo {
            TestPlugin::info()
        }
        fn process(
            &mut self,
            _: &mut AudioBuffer,
            _: &EventList,
            _: &mut ProcessContext,
        ) -> ProcessStatus {
            ProcessStatus::Normal
        }
    }

    #[test]
    fn params_origin_param_hovered_and_undo_drafts_round_trip() {
        static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

        unsafe extern "C" fn on_hover(_: *const clap_host, id: clap_id) {
            let label = if id == CLAP_INVALID_ID {
                "hover:none".to_owned()
            } else {
                format!("hover:{id}")
            };
            EVENTS.lock().unwrap().push(label);
        }
        unsafe extern "C" fn on_begin(_: *const clap_host) {
            EVENTS.lock().unwrap().push("undo:begin".to_owned());
        }
        unsafe extern "C" fn on_made(
            _: *const clap_host,
            name: *const c_char,
            _: *const c_void,
            _: usize,
            _: bool,
        ) {
            assert!(!name.is_null(), "CLAP change_made requires a non-null name");
            // SAFETY: `name` is asserted non-null and NUL-terminated per `clap.undo/4`.
            let label = unsafe { CStr::from_ptr(name) }.to_string_lossy();
            EVENTS.lock().unwrap().push(format!("undo:made:{label}"));
        }
        unsafe extern "C" fn on_undo(_: *const clap_host) {
            EVENTS.lock().unwrap().push("undo:request_undo".to_owned());
        }
        unsafe extern "C" fn on_redo(_: *const clap_host) {
            EVENTS.lock().unwrap().push("undo:request_redo".to_owned());
        }

        unsafe extern "C" fn subscribe(_: *const clap_host, enabled: bool) {
            EVENTS.lock().unwrap().push(format!("subscribe:{enabled}"));
        }
        static HOVER_EXT: clap_host_param_hovered = clap_host_param_hovered {
            update: Some(on_hover),
        };
        static UNDO_EXT: clap_host_undo = clap_host_undo {
            begin_change: Some(on_begin),
            cancel_change: None,
            change_made: Some(on_made),
            request_undo: Some(on_undo),
            request_redo: Some(on_redo),
            set_wants_context_updates: Some(subscribe),
        };

        unsafe extern "C" fn get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
            // SAFETY: CLAP passes a valid NUL-terminated extension identifier.
            let ext_id = unsafe { CStr::from_ptr(id) };
            if ext_id == CLAP_EXT_PARAM_HOVERED {
                (&raw const HOVER_EXT).cast()
            } else if ext_id == CLAP_EXT_UNDO {
                (&raw const UNDO_EXT).cast()
            } else {
                ptr::null()
            }
        }

        EVENTS.lock().unwrap().clear();
        // SAFETY: test-owned `host`, `desc`, and `plugin` stay alive for every FFI call below.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.get_extension = Some(get_ext);
            let desc = DescriptorHolder::new(&DraftPlugin::info());
            let plugin =
                create_plugin_instance::<DraftPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<DraftPlugin>(plugin));

            // 1. clap.params-origin/1
            let origin_ext =
                clap_plugin_get_extension::<DraftPlugin>(plugin, CLAP_EXT_PARAMS_ORIGIN.as_ptr())
                    .cast::<clap_plugin_params_origin>();
            assert!(!origin_ext.is_null());
            let get_origin = (*origin_ext).get.unwrap();
            let first_id = data_from_plugin::<DraftPlugin>(plugin)
                .params_arc
                .param_infos()[0]
                .id;
            let mut val = 0.0;
            assert!(get_origin(plugin, first_id, &raw mut val));
            assert!((val - 0.25).abs() < 1e-12);
            assert!(!get_origin(plugin, 999_999, &raw mut val));
            assert!(!get_origin(plugin, first_id, ptr::null_mut()));

            // 2. clap.undo_context/4
            let undo_ctx_ext =
                clap_plugin_get_extension::<DraftPlugin>(plugin, CLAP_EXT_UNDO_CONTEXT.as_ptr())
                    .cast::<clap_plugin_undo_context>();
            assert!(!undo_ctx_ext.is_null());
            ((*undo_ctx_ext).set_can_undo.unwrap())(plugin, true);
            ((*undo_ctx_ext).set_can_redo.unwrap())(plugin, false);
            ((*undo_ctx_ext).set_undo_name.unwrap())(plugin, c"Edit Gain".as_ptr());
            ((*undo_ctx_ext).set_redo_name.unwrap())(plugin, c"Redo Gain".as_ptr());
            {
                let st = data_from_plugin::<DraftPlugin>(plugin)
                    .undo_context
                    .lock()
                    .unwrap();
                assert!(st.can_undo);
                assert!(!st.can_redo);
                assert_eq!(st.undo_name, "Edit Gain");
                assert_eq!(st.redo_name, "Redo Gain");
            }

            // 3. clap.param-hovered/1 & clap.undo/4 via PluginContext -> on_main_thread
            let ctx = editor_context::<DraftPlugin>(plugin);
            ctx.param_hovered(Some(first_id));
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            // Rapid hover flood ending in `None` must coalesce and never drop `None`.
            for i in 0..64u32 {
                ctx.param_hovered(Some(i));
            }
            ctx.param_hovered(None);
            ctx.begin_group();
            ctx.end_group();
            // Named groups carry their label; a begin label covers an unnamed end.
            ctx.begin_group();
            ctx.end_group_named("Load preset");
            ctx.begin_group_named("Randomize");
            ctx.end_group();
            ctx.request_undo();
            ctx.request_redo();
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);

            assert_eq!(
                *EVENTS.lock().unwrap(),
                vec![
                    format!("hover:{first_id}"),
                    "hover:none".to_owned(),
                    "subscribe:true".to_owned(),
                    "undo:begin".to_owned(),
                    "undo:made:Edit".to_owned(),
                    "undo:begin".to_owned(),
                    "undo:made:Load preset".to_owned(),
                    "undo:begin".to_owned(),
                    "undo:made:Randomize".to_owned(),
                    "undo:request_undo".to_owned(),
                    "undo:request_redo".to_owned(),
                ]
            );

            clap_plugin_destroy::<DraftPlugin>(plugin);
            assert_eq!(EVENTS.lock().unwrap().last().unwrap(), "subscribe:false");
        }
    }

    mod ordered_undo {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use clap_sys::events::{
            CLAP_EVENT_PARAM_GESTURE_BEGIN, CLAP_EVENT_PARAM_GESTURE_END, CLAP_EVENT_PARAM_VALUE,
            clap_event_header, clap_output_events,
        };
        use clap_sys::ext::params::CLAP_EXT_PARAMS;
        use clap_sys::ext::params::clap_host_params;
        use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state};

        use crate::params_ext::params_flush;

        static TRACE: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static UNDO_QUERIES: AtomicUsize = AtomicUsize::new(0);

        static INSTANCE: AtomicUsize = AtomicUsize::new(0);
        static REFUSE_END: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
        unsafe extern "C" fn on_mark_dirty(_: *const clap_host) {
            TRACE.lock().unwrap().push("state:dirty".to_owned());
        }
        unsafe extern "C" fn on_request_flush(_: *const clap_host) {}
        unsafe extern "C" fn on_begin(_: *const clap_host) {
            let out = clap_output_events {
                ctx: ptr::null_mut(),
                try_push: Some(push_event),
            };
            // SAFETY: `INSTANCE` holds the live test plugin for the duration of this test.
            unsafe {
                params_flush::<DraftPlugin>(
                    INSTANCE.load(Ordering::Relaxed) as *const _,
                    ptr::null(),
                    &raw const out,
                );
            }
            TRACE.lock().unwrap().push("undo:begin".to_owned());
        }
        unsafe extern "C" fn on_cancel(_: *const clap_host) {
            TRACE.lock().unwrap().push("undo:cancel".to_owned());
        }
        unsafe extern "C" fn on_made(
            _: *const clap_host,
            name: *const c_char,
            _: *const c_void,
            _: usize,
            _: bool,
        ) {
            assert!(!name.is_null());
            // SAFETY: `name` is asserted non-null and NUL-terminated per `clap.undo/4`.
            let label = unsafe { CStr::from_ptr(name) }.to_string_lossy();
            TRACE.lock().unwrap().push(format!("undo:made:{label}"));
        }
        unsafe extern "C" fn push_event(
            _: *const clap_output_events,
            ev: *const clap_event_header,
        ) -> bool {
            // SAFETY: `flush_gui_changes` passes a stack-allocated `clap_event_header`.
            let tag = match unsafe { (*ev).type_ } {
                CLAP_EVENT_PARAM_GESTURE_BEGIN => "param:begin",
                CLAP_EVENT_PARAM_VALUE => "param:value",
                CLAP_EVENT_PARAM_GESTURE_END => "param:end",
                _ => "param:other",
            };
            if tag == "param:end" {
                if REFUSE_END.swap(false, Ordering::Relaxed) {
                    return false;
                }
                // SAFETY: `INSTANCE` holds the live test plugin for the duration of this test.
                unsafe {
                    clap_plugin_on_main_thread::<DraftPlugin>(
                        INSTANCE.load(Ordering::Relaxed) as *const _
                    );
                }
            }
            TRACE.lock().unwrap().push(tag.to_owned());
            true
        }

        static STATE_EXT: clap_host_state = clap_host_state {
            mark_dirty: Some(on_mark_dirty),
        };
        static PARAMS_EXT: clap_host_params = clap_host_params {
            rescan: None,
            clear: None,
            request_flush: Some(on_request_flush),
        };
        static UNDO_EXT: clap_host_undo = clap_host_undo {
            begin_change: Some(on_begin),
            cancel_change: Some(on_cancel),
            change_made: Some(on_made),
            request_undo: None,
            request_redo: None,
            set_wants_context_updates: None,
        };

        unsafe extern "C" fn get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
            // SAFETY: CLAP passes a valid NUL-terminated extension identifier.
            let ext_id = unsafe { CStr::from_ptr(id) };
            if ext_id == CLAP_EXT_STATE {
                (&raw const STATE_EXT).cast()
            } else if ext_id == CLAP_EXT_PARAMS {
                (&raw const PARAMS_EXT).cast()
            } else if ext_id == CLAP_EXT_UNDO {
                UNDO_QUERIES.fetch_add(1, Ordering::Relaxed);
                (&raw const UNDO_EXT).cast()
            } else {
                ptr::null()
            }
        }

        #[test]
        fn undo_ext_is_lazy_for_dirty_only_and_keeps_group_ordered_around_gestures() {
            TRACE.lock().unwrap().clear();
            UNDO_QUERIES.store(0, Ordering::Relaxed);
            // SAFETY: test-owned `host`, `desc`, and `plugin` stay alive for every FFI call below.
            unsafe {
                let mut host: clap_host = std::mem::zeroed();
                host.clap_version = CLAP_VERSION;
                host.get_extension = Some(get_ext);
                let desc = DescriptorHolder::new(&DraftPlugin::info());
                let plugin = create_plugin_instance::<DraftPlugin>(
                    &raw const desc.descriptor,
                    &raw const host,
                );
                assert!(clap_plugin_init::<DraftPlugin>(plugin));

                INSTANCE.store(plugin as usize, Ordering::Relaxed);
                // Dirty-only usage must NOT query `clap.undo/4`.
                let ctx = editor_context::<DraftPlugin>(plugin);
                ctx.request_undo();
                ctx.request_redo();
                ctx.mark_dirty();
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
                assert_eq!(UNDO_QUERIES.load(Ordering::Relaxed), 0);
                assert_eq!(*TRACE.lock().unwrap(), vec!["state:dirty".to_owned()]);
                TRACE.lock().unwrap().clear();

                // Grouped edit: even if `params_flush` runs BEFORE `on_main_thread`,
                // the host must observe `undo:begin` -> param events -> `undo:made:Edit`.
                let first_id = data_from_plugin::<DraftPlugin>(plugin)
                    .params_arc
                    .param_infos()[0]
                    .id;
                let out_events = clap_output_events {
                    ctx: ptr::null_mut(),
                    try_push: Some(push_event),
                };
                ctx.begin_group();
                ctx.begin_edit(first_id);
                ctx.set_param(first_id, 0.75);
                ctx.end_edit(first_id);
                ctx.end_group();

                // Flush before on_main_thread: gated until `undo:begin` is delivered.
                params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out_events);
                assert!(TRACE.lock().unwrap().is_empty());

                // First main-thread tick delivers `undo:begin` and holds `undo:made`
                // until enclosed gestures flush.
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
                assert_eq!(UNDO_QUERIES.load(Ordering::Relaxed), 1);
                assert_eq!(*TRACE.lock().unwrap(), vec!["undo:begin".to_owned()]);

                // A refused final gesture holds the End boundary until its retry succeeds.
                params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out_events);
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
                assert_eq!(
                    *TRACE.lock().unwrap(),
                    ["undo:begin", "param:begin", "param:value"]
                );

                params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out_events);
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
                assert_eq!(
                    *TRACE.lock().unwrap(),
                    vec![
                        "undo:begin".to_owned(),
                        "param:begin".to_owned(),
                        "param:value".to_owned(),
                        "param:end".to_owned(),
                        "undo:made:Edit".to_owned(),
                    ]
                );

                // Destroy with an unclosed group must emit `cancel_change`.
                TRACE.lock().unwrap().clear();
                ctx.begin_group();
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
                clap_plugin_destroy::<DraftPlugin>(plugin);
                assert_eq!(
                    *TRACE.lock().unwrap(),
                    vec!["undo:begin".to_owned(), "undo:cancel".to_owned()]
                );
            }
        }
    }

    #[test]
    fn deferred_undo_completions_preserve_each_groups_custom_state() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use clap_sys::ext::state::CLAP_EXT_STATE;
        use clap_sys::plugin::clap_plugin_descriptor;
        use clap_sys::stream::clap_ostream;

        static PLUGIN_PTR: AtomicUsize = AtomicUsize::new(0);
        static SAVED_BLOBS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

        unsafe extern "C" fn accept(
            _: *const clap_sys::events::clap_output_events,
            _: *const clap_sys::events::clap_event_header,
        ) -> bool {
            true
        }
        unsafe extern "C" fn write_vec(
            stream: *const clap_ostream,
            buf: *const c_void,
            size: u64,
        ) -> i64 {
            // SAFETY: `stream.ctx` points to the local `Vec<u8>` in `on_made`.
            let out = unsafe { &mut *(*stream).ctx.cast::<Vec<u8>>() };
            let len = usize::try_from(size).unwrap();
            // SAFETY: `state_save` passes a valid buffer of `size` readable bytes.
            let slice = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
            out.extend_from_slice(slice);
            i64::try_from(size).unwrap()
        }
        unsafe extern "C" fn on_begin(_: *const clap_host) {}
        unsafe extern "C" fn on_made(
            _: *const clap_host,
            _: *const c_char,
            _: *const c_void,
            _: usize,
            _: bool,
        ) {
            let plugin = PLUGIN_PTR.load(Ordering::Acquire) as *const clap_plugin;
            // SAFETY: `PLUGIN_PTR` holds the live test plugin while `on_made` runs.
            let state_ext = unsafe {
                clap_plugin_get_extension::<DraftPlugin>(plugin, CLAP_EXT_STATE.as_ptr())
                    .cast::<clap_sys::ext::state::clap_plugin_state>()
            };
            let mut bytes = Vec::<u8>::new();
            let stream = clap_ostream {
                ctx: (&raw mut bytes).cast(),
                write: Some(write_vec),
            };
            // SAFETY: `state_ext`, `plugin`, and `stream` are live for this synchronous call.
            assert!(unsafe { ((*state_ext).save.unwrap())(plugin, &raw const stream) });
            SAVED_BLOBS.lock().unwrap().push(bytes);
        }
        static UNDO_EXT: clap_host_undo = clap_host_undo {
            begin_change: Some(on_begin),
            cancel_change: None,
            change_made: Some(on_made),
            request_undo: None,
            request_redo: None,
            set_wants_context_updates: None,
        };
        unsafe extern "C" fn host_get_ext(
            _: *const clap_host,
            ext_id: *const c_char,
        ) -> *const c_void {
            // SAFETY: CLAP passes a valid NUL-terminated extension identifier.
            if unsafe { CStr::from_ptr(ext_id) } == CLAP_EXT_UNDO {
                (&raw const UNDO_EXT).cast()
            } else {
                ptr::null()
            }
        }
        unsafe extern "C" fn nop_host(_: *const clap_host) {}

        SAVED_BLOBS.lock().unwrap().clear();
        let desc = clap_plugin_descriptor {
            clap_version: CLAP_VERSION,
            id: c"com.matari.draftstate".as_ptr(),
            name: c"DraftState".as_ptr(),
            vendor: c"Matari".as_ptr(),
            url: c"".as_ptr(),
            manual_url: c"".as_ptr(),
            support_url: c"".as_ptr(),
            version: c"1.0.0".as_ptr(),
            description: c"".as_ptr(),
            features: [ptr::null()].as_ptr(),
        };
        let host = clap_host {
            clap_version: CLAP_VERSION,
            host_data: ptr::null_mut(),
            name: c"TestHost".as_ptr(),
            vendor: c"".as_ptr(),
            url: c"".as_ptr(),
            version: c"".as_ptr(),
            get_extension: Some(host_get_ext),
            request_restart: Some(nop_host),
            request_process: Some(nop_host),
            request_callback: Some(nop_host),
        };

        // SAFETY: test-owned `desc`, `host`, and `plugin` stay alive for every FFI call below.
        unsafe {
            let plugin = create_plugin_instance::<DraftPlugin>(&raw const desc, &raw const host);
            assert!(clap_plugin_init::<DraftPlugin>(plugin));
            PLUGIN_PTR.store(plugin as usize, Ordering::Release);

            let ctx = editor_context::<DraftPlugin>(plugin);
            let data = data_from_plugin::<DraftPlugin>(plugin);
            let id = data.params_arc.param_infos()[0].id;
            ctx.begin_group();
            ctx.set_param(id, 0.25);
            data.params_arc.0.completion.complete(1);
            let persist_a = data.params_arc.serialize_persist();
            let a = data.params_arc.get_plain(id).unwrap();
            ctx.set_state(b"CUSTOM_GROUP_A".to_vec());
            ctx.end_group();
            ctx.begin_group();
            ctx.set_state(b"CUSTOM_GROUP_B".to_vec());
            ctx.set_param(id, 0.75);
            data.params_arc.0.completion.complete(2);
            let persist_b = data.params_arc.serialize_persist();
            let b = data.params_arc.get_plain(id).unwrap();
            ctx.end_group();
            ctx.begin_group();
            ctx.end_group();
            ctx.set_state(b"LATER".to_vec());

            let out = clap_sys::events::clap_output_events {
                ctx: ptr::null_mut(),
                try_push: Some(accept),
            };
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            assert!(SAVED_BLOBS.lock().unwrap().is_empty());
            for _ in 0..2 {
                crate::params_ext::params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);
                clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            }
            let blobs = SAVED_BLOBS.lock().unwrap().clone();
            assert_eq!(blobs.len(), 3);
            assert_ne!(a, b);
            assert_ne!(persist_a, persist_b);
            for (blob, (value, extra, persist)) in blobs.iter().zip([
                (a, b"CUSTOM_GROUP_A", &persist_a),
                (b, b"CUSTOM_GROUP_B", &persist_b),
                (b, b"CUSTOM_GROUP_B", &persist_b),
            ]) {
                let state =
                    moose_core::state::deserialize_state(blob, data.plugin_id_hash).unwrap();
                assert_eq!(state.extra.as_deref(), Some(extra.as_slice()));
                assert!(state.params.contains(&(id, value)));
                assert_eq!(&state.persist, persist);
            }

            PLUGIN_PTR.store(0, Ordering::Release);
            clap_plugin_destroy::<DraftPlugin>(plugin);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gain_adjustment_metering_reports_live_db_and_omits_when_absent() {
        use crate::draft::{
            CLAP_EXT_GAIN_ADJUSTMENT_METERING, clap_plugin_gain_adjustment_metering,
        };
        use moose_params::{DynamicParams, ParamFunction, SlotDef, SlotRange};

        struct GrPlugin {
            params: Arc<DynamicParams<4>>,
            meters: Arc<MeterStore>,
            snapshot: Arc<SnapshotSlot>,
        }

        impl PluginRuntime for GrPlugin {
            type Sample = f32;
            fn info() -> PluginInfo {
                TestPlugin::info()
            }
            fn reset(&mut self, _: &AudioConfig) {}
            fn process(
                &mut self,
                _: &mut AudioBuffer,
                _: &EventList,
                _: &mut ProcessContext,
            ) -> ProcessStatus {
                ProcessStatus::Normal
            }
        }

        impl PluginExport for GrPlugin {
            type Params = DynamicParams<4>;
            fn create() -> Self {
                let params = Arc::new(DynamicParams::new());
                let slot = params.slot(0).expect("slot 0");
                params.edit(|tx| {
                    tx.bind(
                        slot,
                        SlotDef::new(
                            "Gain Reduction",
                            SlotRange::Linear {
                                min: -24.0,
                                max: 0.0,
                            },
                        )
                        .with_default(0.0)
                        .with_function(ParamFunction::GainReduction),
                    );
                });
                Self {
                    params,
                    meters: MeterStore::new(),
                    snapshot: SnapshotSlot::new(),
                }
            }
            fn params(&self) -> &DynamicParams<4> {
                &self.params
            }
            fn params_arc(&self) -> Arc<DynamicParams<4>> {
                Arc::clone(&self.params)
            }
            fn meter_store(&self) -> Arc<MeterStore> {
                Arc::clone(&self.meters)
            }
            fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
                Arc::clone(&self.snapshot)
            }
        }

        struct PosGrPlugin {
            params: Arc<DynamicParams<4>>,
            meters: Arc<MeterStore>,
            snapshot: Arc<SnapshotSlot>,
        }

        impl PluginRuntime for PosGrPlugin {
            type Sample = f32;
            fn info() -> PluginInfo {
                TestPlugin::info()
            }
            fn reset(&mut self, _: &AudioConfig) {}
            fn process(
                &mut self,
                _: &mut AudioBuffer,
                _: &EventList,
                _: &mut ProcessContext,
            ) -> ProcessStatus {
                ProcessStatus::Normal
            }
        }

        impl PluginExport for PosGrPlugin {
            type Params = DynamicParams<4>;
            fn create() -> Self {
                let params = Arc::new(DynamicParams::new());
                let slot = params.slot(0).expect("slot 0");
                params.edit(|tx| {
                    tx.bind(
                        slot,
                        SlotDef::new(
                            "GR Mag",
                            SlotRange::Linear {
                                min: 0.0,
                                max: 24.0,
                            },
                        )
                        .with_default(0.0)
                        .with_function(ParamFunction::GainReduction),
                    );
                });
                Self {
                    params,
                    meters: MeterStore::new(),
                    snapshot: SnapshotSlot::new(),
                }
            }
            fn params(&self) -> &DynamicParams<4> {
                &self.params
            }
            fn params_arc(&self) -> Arc<DynamicParams<4>> {
                Arc::clone(&self.params)
            }
            fn meter_store(&self) -> Arc<MeterStore> {
                Arc::clone(&self.meters)
            }
            fn snapshot_slot(&self) -> Arc<SnapshotSlot> {
                Arc::clone(&self.snapshot)
            }
        }

        // SAFETY: Test-owned `host`, `desc`, and `plugin` stay alive for every FFI call.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            let desc = DescriptorHolder::new(&DraftPlugin::info());

            // 1. Plugin without `ParamFunction::GainReduction` does NOT expose the extension.
            let plain_plugin =
                create_plugin_instance::<DraftPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<DraftPlugin>(plain_plugin));
            assert!(
                clap_plugin_get_extension::<DraftPlugin>(
                    plain_plugin,
                    CLAP_EXT_GAIN_ADJUSTMENT_METERING.as_ptr(),
                )
                .is_null(),
                "plugin without ParamFunction::GainReduction must not advertise gain-adjustment-metering"
            );
            clap_plugin_destroy::<DraftPlugin>(plain_plugin);

            // 2. Signed dB range [-24, 0]: live plain dB value returned directly.
            let gr_plugin =
                create_plugin_instance::<GrPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<GrPlugin>(gr_plugin));
            let ext = clap_plugin_get_extension::<GrPlugin>(
                gr_plugin,
                CLAP_EXT_GAIN_ADJUSTMENT_METERING.as_ptr(),
            )
            .cast::<clap_plugin_gain_adjustment_metering>();
            assert!(!ext.is_null());
            let get = (*ext).get.unwrap();
            assert_eq!(get(ptr::null()).to_bits(), 0.0f64.to_bits());
            assert_eq!(get(gr_plugin).to_bits(), 0.0f64.to_bits());
            let gr_id = data_from_plugin::<GrPlugin>(gr_plugin)
                .params_arc
                .param_infos()[0]
                .id;
            data_from_plugin::<GrPlugin>(gr_plugin)
                .params_arc
                .set_plain(gr_id, -7.5);
            assert!((get(gr_plugin) - (-7.5)).abs() < 1e-6);
            clap_plugin_destroy::<GrPlugin>(gr_plugin);

            // 3. Non-negative reduction magnitude range [0, 24]: negated to CLAP negative dB.
            let pos_plugin =
                create_plugin_instance::<PosGrPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<PosGrPlugin>(pos_plugin));
            let ext = clap_plugin_get_extension::<PosGrPlugin>(
                pos_plugin,
                CLAP_EXT_GAIN_ADJUSTMENT_METERING.as_ptr(),
            )
            .cast::<clap_plugin_gain_adjustment_metering>();
            assert!(!ext.is_null());
            let get = (*ext).get.unwrap();
            assert_eq!(get(pos_plugin).to_bits(), 0.0f64.to_bits());
            let pos_id = data_from_plugin::<PosGrPlugin>(pos_plugin)
                .params_arc
                .param_infos()[0]
                .id;
            data_from_plugin::<PosGrPlugin>(pos_plugin)
                .params_arc
                .set_plain(pos_id, 6.0);
            assert!((get(pos_plugin) - (-6.0)).abs() < 1e-6);
            clap_plugin_destroy::<PosGrPlugin>(pos_plugin);
        }
    }

    #[test]
    fn suppressed_undo_groups_do_not_leak_ungrouped_edits_and_overflow_stays_bracketed() {
        use clap_sys::events::{clap_event_header, clap_output_events};
        use clap_sys::ext::params::{CLAP_EXT_PARAMS, CLAP_PARAM_RESCAN_VALUES, clap_host_params};

        use crate::data::{GUI_QUEUE_CAPACITY, GuiParamChange};
        use crate::params_ext::params_flush;
        use moose_core::editor::PluginContextReadF64 as _;

        static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());

        unsafe extern "C" fn on_begin(_: *const clap_host) {
            EVENTS.lock().unwrap().push("undo:begin".to_owned());
        }
        unsafe extern "C" fn on_made(
            _: *const clap_host,
            _: *const c_char,
            _: *const c_void,
            _: usize,
            _: bool,
        ) {
            EVENTS.lock().unwrap().push("undo:made".to_owned());
        }
        unsafe extern "C" fn on_rescan(_: *const clap_host, flags: u32) {
            if flags & CLAP_PARAM_RESCAN_VALUES != 0 {
                EVENTS
                    .lock()
                    .unwrap()
                    .push("params:rescan_values".to_owned());
            }
        }
        unsafe extern "C" fn on_push(
            _: *const clap_output_events,
            _: *const clap_event_header,
        ) -> bool {
            EVENTS.lock().unwrap().push("param:event".to_owned());
            true
        }
        static PARAMS_EXT: clap_host_params = clap_host_params {
            rescan: Some(on_rescan),
            clear: None,
            request_flush: None,
        };
        static UNDO_EXT: clap_host_undo = clap_host_undo {
            begin_change: Some(on_begin),
            cancel_change: None,
            change_made: Some(on_made),
            request_undo: None,
            request_redo: None,
            set_wants_context_updates: None,
        };
        unsafe extern "C" fn get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
            // SAFETY: CLAP extension id string.
            let ext_id = unsafe { CStr::from_ptr(id) };
            if ext_id == CLAP_EXT_PARAMS {
                (&raw const PARAMS_EXT).cast()
            } else if ext_id == CLAP_EXT_UNDO {
                (&raw const UNDO_EXT).cast()
            } else {
                ptr::null()
            }
        }

        EVENTS.lock().unwrap().clear();
        // SAFETY: Test-owned `host`, `desc`, and `plugin` live across all calls below.
        unsafe {
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.get_extension = Some(get_ext);
            let desc = DescriptorHolder::new(&DraftPlugin::info());
            let plugin =
                create_plugin_instance::<DraftPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<DraftPlugin>(plugin));
            let data = data_from_plugin::<DraftPlugin>(plugin);
            let id = data.params_arc.param_infos()[0].id;
            let ctx = editor_context::<DraftPlugin>(plugin);

            // 1. Fill UndoGroupQueue to MAX_PENDING_GROUPS (64 admitted groups).
            for _ in 0..MAX_PENDING_GROUPS {
                ctx.begin_group();
                ctx.end_group();
            }
            let value_before = ctx.get_param(id);
            ctx.set_state(b"BEFORE_SUPPRESSED".to_vec());

            // 65th group is suppressed at capacity: its edits and state writes MUST NOT
            // mutate params, push gui_changes, or trigger out-of-band rescans!
            ctx.begin_group();
            ctx.begin_edit(id);
            ctx.set_param(id, if value_before > 0.5 { 0.1 } else { 0.9 });
            ctx.set_state(b"SUPPRESSED_STATE".to_vec());
            ctx.end_edit(id);
            ctx.end_group();

            assert!(
                (ctx.get_param(id) - value_before).abs() < 1e-12,
                "suppressed group must not mutate parameter value"
            );
            assert!(
                data.gui_changes.is_empty(),
                "suppressed group must not push ungrouped gui_changes"
            );
            assert!(
                !data.gui_overflow.load(Ordering::Acquire),
                "suppressed group must not trigger gui_overflow"
            );
            assert_eq!(ctx.get_state(), b"BEFORE_SUPPRESSED");

            // Drain all 64 admitted groups and verify ZERO ungrouped param events or rescans!
            let out = clap_output_events {
                ctx: ptr::null_mut(),
                try_push: Some(on_push),
            };
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            {
                let evs = EVENTS.lock().unwrap();
                assert_eq!(
                    evs.iter().filter(|e| *e == "undo:begin").count(),
                    MAX_PENDING_GROUPS
                );
                assert_eq!(
                    evs.iter().filter(|e| *e == "undo:made").count(),
                    MAX_PENDING_GROUPS
                );
                assert!(
                    !evs.iter()
                        .any(|e| e == "param:event" || e == "params:rescan_values"),
                    "suppressed group leaked ungrouped events: {evs:?}"
                );
            }

            // 2. Overflowing `gui_changes` INSIDE an admitted undo group must NOT emit
            // `RESCAN_VALUES` before `begin_change`; it must fire strictly inside the
            // `begin_change`..`change_made` bracket once the FIFO drains!
            EVENTS.lock().unwrap().clear();
            ctx.begin_group();
            for _ in 0..GUI_QUEUE_CAPACITY {
                let status = data.undo_groups.push_gui(|| {
                    data.gui_changes
                        .push(GuiParamChange::Value(id, 0.25))
                        .is_ok()
                });
                assert_eq!(status, GuiPushStatus::Queued);
            }
            // This set_param overflows `gui_changes` inside the open group.
            ctx.set_param(id, 0.8);
            ctx.end_group();

            // First main-thread tick delivers `undo:begin`, NEVER `params:rescan_values` before it!
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            assert_eq!(*EVENTS.lock().unwrap(), vec!["undo:begin".to_owned()]);

            // Flush all queued FIFO values, then second main-thread tick closes the group
            // with `params:rescan_values` emitted strictly before `undo:made`!
            params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            {
                let evs = EVENTS.lock().unwrap();
                assert_eq!(evs.first().map(String::as_str), Some("undo:begin"));
                let rescan_idx = evs
                    .iter()
                    .position(|e| e == "params:rescan_values")
                    .expect("overflow rescan must fire inside group");
                let made_idx = evs
                    .iter()
                    .position(|e| e == "undo:made")
                    .expect("group must close with undo:made");
                assert!(
                    rescan_idx < made_idx,
                    "overflow rescan must fire strictly inside begin_change..change_made"
                );
            }

            clap_plugin_destroy::<DraftPlugin>(plugin);
        }
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end CLAP undo-group FFI harness with local host vtables"
    )]
    fn overflowing_undo_group_waits_through_backpressure_and_separates_back_to_back_groups() {
        use clap_sys::events::{
            CLAP_EVENT_PARAM_GESTURE_BEGIN, CLAP_EVENT_PARAM_GESTURE_END, CLAP_EVENT_PARAM_VALUE,
            clap_event_header, clap_event_param_value, clap_output_events,
        };
        use clap_sys::ext::params::{CLAP_EXT_PARAMS, CLAP_PARAM_RESCAN_VALUES, clap_host_params};

        use crate::data::GUI_QUEUE_CAPACITY;
        use crate::params_ext::params_flush;

        #[derive(Default)]
        struct Trace {
            events: Mutex<Vec<String>>,
            flushes_requested: std::sync::atomic::AtomicU32,
        }

        unsafe extern "C" fn on_begin(host: *const clap_host) {
            // SAFETY: host_data points to the live test-owned `Trace`.
            let trace = unsafe { &*((*host).host_data.cast::<Trace>()) };
            trace.events.lock().unwrap().push("undo:begin".to_owned());
        }
        unsafe extern "C" fn on_made(
            host: *const clap_host,
            name: *const c_char,
            _: *const c_void,
            _: usize,
            _: bool,
        ) {
            // SAFETY: host_data points to the live test-owned `Trace`.
            let trace = unsafe { &*((*host).host_data.cast::<Trace>()) };
            // SAFETY: CLAP `change_made` supplies a NUL-terminated UTF-8 name.
            let label = unsafe { CStr::from_ptr(name) }.to_string_lossy();
            trace
                .events
                .lock()
                .unwrap()
                .push(format!("undo:made:{label}"));
        }
        unsafe extern "C" fn on_rescan(host: *const clap_host, flags: u32) {
            if flags & CLAP_PARAM_RESCAN_VALUES != 0 {
                // SAFETY: host_data points to `Trace`.
                let trace = unsafe { &*((*host).host_data.cast::<Trace>()) };
                trace.events.lock().unwrap().push("rescan".to_owned());
            }
        }
        unsafe extern "C" fn on_request_flush(host: *const clap_host) {
            // SAFETY: host_data points to `Trace`.
            let trace = unsafe { &*((*host).host_data.cast::<Trace>()) };
            trace.flushes_requested.fetch_add(1, Ordering::Relaxed);
        }
        static PARAMS_EXT: clap_host_params = clap_host_params {
            rescan: Some(on_rescan),
            clear: None,
            request_flush: Some(on_request_flush),
        };
        static UNDO_EXT: clap_host_undo = clap_host_undo {
            begin_change: Some(on_begin),
            cancel_change: None,
            change_made: Some(on_made),
            request_undo: None,
            request_redo: None,
            set_wants_context_updates: None,
        };
        unsafe extern "C" fn get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
            // SAFETY: CLAP extension id string.
            let ext_id = unsafe { CStr::from_ptr(id) };
            if ext_id == CLAP_EXT_PARAMS {
                (&raw const PARAMS_EXT).cast()
            } else if ext_id == CLAP_EXT_UNDO {
                (&raw const UNDO_EXT).cast()
            } else {
                ptr::null()
            }
        }

        struct Sink<'a> {
            trace: &'a Trace,
            accept_budget: std::sync::atomic::AtomicUsize,
        }
        unsafe extern "C" fn on_push(
            out: *const clap_output_events,
            header: *const clap_event_header,
        ) -> bool {
            // SAFETY: `ctx` points to live `Sink`.
            let sink = unsafe { &*((*out).ctx.cast::<Sink<'_>>()) };
            let rem = sink.accept_budget.load(Ordering::Relaxed);
            if rem == 0 {
                return false;
            }
            sink.accept_budget.store(rem - 1, Ordering::Relaxed);
            // SAFETY: `header` is a live CLAP event emitted by `flush_gui_changes`.
            let hdr = unsafe { &*header };
            let tag = match hdr.type_ {
                CLAP_EVENT_PARAM_GESTURE_BEGIN => "param:begin".to_owned(),
                CLAP_EVENT_PARAM_GESTURE_END => "param:end".to_owned(),
                CLAP_EVENT_PARAM_VALUE => {
                    // SAFETY: `type_` matches `clap_event_param_value`.
                    let ev = unsafe { &*header.cast::<clap_event_param_value>() };
                    format!("param:val:{:.4}", ev.value)
                }
                other => format!("param:other:{other}"),
            };
            sink.trace.events.lock().unwrap().push(tag);
            true
        }

        // SAFETY: Test-owned `trace`, `host`, `desc`, and `plugin` outlive all calls.
        unsafe {
            let trace = Trace::default();
            let mut host: clap_host = std::mem::zeroed();
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const trace).cast_mut().cast();
            host.get_extension = Some(get_ext);
            let desc = DescriptorHolder::new(&DraftPlugin::info());
            let plugin =
                create_plugin_instance::<DraftPlugin>(&raw const desc.descriptor, &raw const host);
            assert!(clap_plugin_init::<DraftPlugin>(plugin));
            let data = data_from_plugin::<DraftPlugin>(plugin);
            let id = data.params_arc.param_infos()[0].id;
            let ctx = editor_context::<DraftPlugin>(plugin);

            // Group 1 overflows FIFO with 1024 values + overflowed 0.25.
            ctx.begin_group_named("GroupOne");
            for _ in 0..GUI_QUEUE_CAPACITY {
                ctx.set_param(id, 0.10);
            }
            ctx.set_param(id, 0.25);
            let g1_plain_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_group();

            // Back-to-back Group 2 ALSO edits the same param to 0.75 BEFORE
            // Group 1 has flushed: Group 2 MUST NOT overwrite Group 1's 0.25 or
            // merge into Group 1!
            ctx.begin_group_named("GroupTwo");
            ctx.begin_edit(id);
            ctx.set_param(id, 0.75);
            let g2_plain_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_edit(id);
            ctx.end_group();
            assert_ne!(g1_plain_tag, g2_plain_tag);

            // Tick 1: opens Group 1 only (`undo:begin`).
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            assert_eq!(*trace.events.lock().unwrap(), vec!["undo:begin".to_owned()]);

            // Flush 1: accept all 1024 FIFO events, then REFUSE Phase 2 overflow!
            let sink = Sink {
                trace: &trace,
                accept_budget: std::sync::atomic::AtomicUsize::new(GUI_QUEUE_CAPACITY),
            };
            let out = clap_output_events {
                ctx: (&raw const sink).cast_mut().cast(),
                try_push: Some(on_push),
            };
            params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);

            // Tick 2 while Group 1's overflow is STILL pending:
            // `undo:made:GroupOne` MUST NOT fire prematurely!
            let flushes_before = trace.flushes_requested.load(Ordering::Relaxed);
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);
            assert!(
                !trace
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| e.starts_with("undo:made")),
                "change_made fired prematurely before Group 1 overflow drained: {:?}",
                *trace.events.lock().unwrap()
            );
            assert!(
                trace.flushes_requested.load(Ordering::Relaxed) > flushes_before,
                "main thread must request a retry flush while overflow is pending"
            );

            // Flush 2: host now accepts Group 1's overflow value!
            sink.accept_budget.store(64, Ordering::Relaxed);
            params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);

            // Tick 3: closes Group 1 (`undo:made:GroupOne`) and opens Group 2 (`undo:begin`),
            // replaying Group 2's staged ops into `gui_changes`.
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);

            // Flush 3: drains Group 2's Begin, Value, End.
            sink.accept_budget.store(64, Ordering::Relaxed);
            params_flush::<DraftPlugin>(plugin, ptr::null(), &raw const out);

            // Tick 4: closes Group 2 (`undo:made:GroupTwo`).
            clap_plugin_on_main_thread::<DraftPlugin>(plugin);

            let evs = trace.events.lock().unwrap();
            let g1_begin = evs.iter().position(|e| e == "undo:begin").unwrap();
            let g1_val = evs
                .iter()
                .position(|e| *e == g1_plain_tag)
                .expect("Group 1 overflow value must be emitted");
            let g1_made = evs.iter().position(|e| e == "undo:made:GroupOne").unwrap();
            let g2_begin = evs
                .iter()
                .enumerate()
                .skip(g1_made + 1)
                .find_map(|(i, e)| (e == "undo:begin").then_some(i))
                .expect("Group 2 must open after Group 1 closes");
            let g2_val = evs
                .iter()
                .position(|e| *e == g2_plain_tag)
                .expect("Group 2 value must be emitted");
            let g2_made = evs
                .iter()
                .position(|e| e == "undo:made:GroupTwo")
                .expect("Group 2 must close");

            assert!(
                g1_begin < g1_val && g1_val < g1_made,
                "Group 1 overflow value must stay strictly inside Group 1: ({g1_begin}, {g1_val}, {g1_made})"
            );
            assert!(
                g1_made < g2_begin && g2_begin < g2_val && g2_val < g2_made,
                "Group 2 value must stay strictly inside Group 2 after Group 1 closes: ({g1_made}, {g2_begin}, {g2_val}, {g2_made})"
            );

            drop(evs);
            drop(ctx);
            clap_plugin_destroy::<DraftPlugin>(plugin);
        }
    }

    #[derive(Default)]
    struct UndoTrace {
        events: Mutex<Vec<String>>,
    }

    struct UndoTestHost {
        trace: Box<UndoTrace>,
        host: clap_host,
        desc: DescriptorHolder,
        plugin: *const clap_sys::plugin::clap_plugin,
    }

    impl UndoTestHost {
        fn new() -> Self {
            use clap_sys::ext::params::{
                CLAP_EXT_PARAMS, CLAP_PARAM_RESCAN_VALUES, clap_host_params,
            };

            unsafe extern "C" fn on_begin(host: *const clap_host) {
                // SAFETY: `host_data` points to the live boxed `UndoTrace`.
                let trace = unsafe { &*((*host).host_data.cast::<UndoTrace>()) };
                trace.events.lock().unwrap().push("undo:begin".to_owned());
            }
            unsafe extern "C" fn on_made(
                host: *const clap_host,
                name: *const c_char,
                _: *const c_void,
                _: usize,
                _: bool,
            ) {
                // SAFETY: `host_data` points to the live boxed `UndoTrace`.
                let trace = unsafe { &*((*host).host_data.cast::<UndoTrace>()) };
                // SAFETY: CLAP `change_made` passes a NUL-terminated UTF-8 name.
                let label = unsafe { CStr::from_ptr(name) }.to_string_lossy();
                trace
                    .events
                    .lock()
                    .unwrap()
                    .push(format!("undo:made:{label}"));
            }
            unsafe extern "C" fn on_rescan(host: *const clap_host, flags: u32) {
                if flags & CLAP_PARAM_RESCAN_VALUES != 0 {
                    // SAFETY: `host_data` points to the live boxed `UndoTrace`.
                    let trace = unsafe { &*((*host).host_data.cast::<UndoTrace>()) };
                    trace.events.lock().unwrap().push("rescan".to_owned());
                }
            }
            unsafe extern "C" fn on_nop(_: *const clap_host) {}
            static PARAMS_EXT: clap_host_params = clap_host_params {
                rescan: Some(on_rescan),
                clear: None,
                request_flush: Some(on_nop),
            };
            static UNDO_EXT: clap_host_undo = clap_host_undo {
                begin_change: Some(on_begin),
                cancel_change: None,
                change_made: Some(on_made),
                request_undo: None,
                request_redo: None,
                set_wants_context_updates: None,
            };
            unsafe extern "C" fn get_ext(_: *const clap_host, id: *const c_char) -> *const c_void {
                // SAFETY: CLAP extension id string.
                let ext_id = unsafe { CStr::from_ptr(id) };
                if ext_id == CLAP_EXT_PARAMS {
                    (&raw const PARAMS_EXT).cast()
                } else if ext_id == CLAP_EXT_UNDO {
                    (&raw const UNDO_EXT).cast()
                } else {
                    ptr::null()
                }
            }

            let trace = Box::<UndoTrace>::default();
            let desc = DescriptorHolder::new(&DraftPlugin::info());
            // SAFETY: Zero-initializing C struct `clap_host` and populating valid callbacks.
            let mut host: clap_host = unsafe { std::mem::zeroed() };
            host.clap_version = CLAP_VERSION;
            host.host_data = (&raw const *trace).cast_mut().cast();
            host.get_extension = Some(get_ext);
            host.request_callback = Some(on_nop);
            host.request_process = Some(on_nop);
            Self {
                trace,
                host,
                desc,
                plugin: ptr::null(),
            }
        }

        /// Initialize the plugin instance in place (must be called after `self`
        /// is at its final stack address).
        unsafe fn init(&mut self) {
            // SAFETY: `self.desc` and `self.host` remain pinned at this stack address
            // until `Drop`.
            self.plugin = unsafe {
                create_plugin_instance::<DraftPlugin>(
                    &raw const self.desc.descriptor,
                    &raw const self.host,
                )
            };
            // SAFETY: `self.plugin` was just created above.
            assert!(unsafe { clap_plugin_init::<DraftPlugin>(self.plugin) });
        }

        fn tick_main(&self) {
            // SAFETY: `self.plugin` is live and initialized.
            unsafe { clap_plugin_on_main_thread::<DraftPlugin>(self.plugin) };
        }

        fn flush_all(&self) {
            use crate::params_ext::params_flush;
            use clap_sys::events::{
                CLAP_EVENT_PARAM_GESTURE_BEGIN, CLAP_EVENT_PARAM_GESTURE_END,
                CLAP_EVENT_PARAM_VALUE, clap_event_header, clap_event_param_value,
                clap_output_events,
            };

            unsafe extern "C" fn on_push(
                out: *const clap_output_events,
                header: *const clap_event_header,
            ) -> bool {
                // SAFETY: `ctx` points to live `UndoTrace`.
                let trace = unsafe { &*((*out).ctx.cast::<UndoTrace>()) };
                // SAFETY: `header` is a live CLAP event from `flush_gui_changes`.
                let hdr = unsafe { &*header };
                let tag = match hdr.type_ {
                    CLAP_EVENT_PARAM_GESTURE_BEGIN => "param:begin".to_owned(),
                    CLAP_EVENT_PARAM_GESTURE_END => "param:end".to_owned(),
                    CLAP_EVENT_PARAM_VALUE => {
                        // SAFETY: `type_` matches `clap_event_param_value`.
                        let ev = unsafe { &*header.cast::<clap_event_param_value>() };
                        format!("param:val:{:.4}", ev.value)
                    }
                    other => format!("param:other:{other}"),
                };
                trace.events.lock().unwrap().push(tag);
                true
            }

            let out = clap_output_events {
                ctx: (&raw const *self.trace).cast_mut().cast(),
                try_push: Some(on_push),
            };
            // SAFETY: `self.plugin` and `out` are live for this call.
            unsafe { params_flush::<DraftPlugin>(self.plugin, ptr::null(), &raw const out) };
        }

        fn drain_until_idle(&self, max_rounds: usize) {
            // SAFETY: `self.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(self.plugin) };
            for _ in 0..max_rounds {
                self.tick_main();
                self.flush_all();
                self.tick_main();
                if data.gui_changes.is_empty() && !data.undo_groups.has_group_activity() {
                    return;
                }
            }
            panic!(
                "undo/gui drain deadlocked after {max_rounds} rounds: gui_empty={}, group_active={}, events={:?}",
                data.gui_changes.is_empty(),
                data.undo_groups.has_group_activity(),
                *self.trace.events.lock().unwrap(),
            );
        }
    }

    impl Drop for UndoTestHost {
        fn drop(&mut self) {
            if !self.plugin.is_null() {
                // SAFETY: `self.plugin` was created by `create_plugin_instance`.
                unsafe { clap_plugin_destroy::<DraftPlugin>(self.plugin) };
            }
        }
    }

    #[test]
    fn staged_group_still_open_when_begin_delivers_clears_staging_and_unblocks_future_groups() {
        let mut h = UndoTestHost::new();
        // SAFETY: `h` stays pinned in this stack frame until drop.
        unsafe { h.init() };
        // SAFETY: `h.plugin` is live and initialized.
        let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
        let id = data.params_arc.param_infos()[0].id;
        // SAFETY: `h.plugin` is live and initialized.
        let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

        // Group 1 has an edit and closes.
        ctx.begin_group_named("GroupOne");
        ctx.set_param(id, 0.20);
        let g1_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
        ctx.end_group();

        // Group 2 opens while Group 1 is still pending (so Group 2 is staged),
        // begins a gesture, and stays OPEN while Group 1 finishes and Begin(2) delivers!
        ctx.begin_group_named("GroupTwo");
        ctx.begin_edit(id);

        // Drain Group 1 and deliver Begin(2) while Group 2 is STILL OPEN.
        h.tick_main(); // delivers Begin(1)
        h.flush_all(); // drains Group 1's value
        h.tick_main(); // delivers End(1) + Begin(2), replays Group 2's `begin_edit`, clears staging!

        // Now Group 2 (still open) sends its value, ends its gesture, and closes.
        ctx.set_param(id, 0.70);
        let g2_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
        ctx.end_edit(id);
        ctx.end_group();
        h.drain_until_idle(8);

        // Group 3 must NOT be wedged behind any stale Group 2 entry.
        ctx.begin_group_named("GroupThree");
        ctx.begin_edit(id);
        ctx.set_param(id, 0.90);
        let g3_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
        ctx.end_edit(id);
        ctx.end_group();
        h.drain_until_idle(8);

        assert_ne!(g1_tag, g2_tag);
        assert_ne!(g2_tag, g3_tag);

        let evs = h.trace.events.lock().unwrap();
        let g1_made = evs.iter().position(|e| e == "undo:made:GroupOne").unwrap();
        let g2_made = evs.iter().position(|e| e == "undo:made:GroupTwo").unwrap();
        let g3_made = evs
            .iter()
            .position(|e| e == "undo:made:GroupThree")
            .unwrap();

        let g2_slice = &evs[g1_made + 1..g2_made];
        assert_eq!(g2_slice.first().map(String::as_str), Some("undo:begin"));
        assert_eq!(
            g2_slice.iter().filter(|e| *e == "param:begin").count(),
            1,
            "Group 2 must emit its GestureBegin once: {g2_slice:?}"
        );
        assert_eq!(
            g2_slice.iter().filter(|e| *e == "param:end").count(),
            1,
            "Group 2 must emit its matching GestureEnd once: {g2_slice:?}"
        );
        assert!(
            g2_slice.contains(&g2_tag),
            "Group 2 must emit its post-Begin value: {g2_slice:?}"
        );

        let g3_slice = &evs[g2_made + 1..g3_made];
        assert_eq!(g3_slice.first().map(String::as_str), Some("undo:begin"));
        assert_eq!(
            g3_slice.iter().filter(|e| *e == "param:begin").count(),
            1,
            "Group 3 must not be blackholed: {g3_slice:?}"
        );
        assert_eq!(
            g3_slice.iter().filter(|e| *e == "param:end").count(),
            1,
            "Group 3 must close its gesture cleanly: {g3_slice:?}"
        );
        assert!(
            g3_slice.contains(&g3_tag),
            "Group 3 must emit its value: {g3_slice:?}"
        );
    }

    #[test]
    fn overflowing_post_group_edits_do_not_deadlock_earlier_group_end() {
        use crate::data::{GUI_QUEUE_CAPACITY, GuiParamChange};

        // Case A: Group 1 (500 FIFO ops) + Group 2 (600 ops) before any flush.
        {
            let mut h = UndoTestHost::new();
            // SAFETY: `h` stays pinned in this stack frame until drop.
            unsafe { h.init() };
            // SAFETY: `h.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
            let id = data.params_arc.param_infos()[0].id;
            // SAFETY: `h.plugin` is live and initialized.
            let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

            ctx.begin_group_named("G1_500");
            for _ in 0..500 {
                ctx.set_param(id, 0.25);
            }
            let g1_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_group();

            ctx.begin_group_named("G2_600");
            for _ in 0..600 {
                ctx.set_param(id, 0.75);
            }
            let g2_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_group();

            h.drain_until_idle(16);
            let evs = h.trace.events.lock().unwrap();
            let g1_made = evs.iter().position(|e| e == "undo:made:G1_500").unwrap();
            let g2_made = evs.iter().position(|e| e == "undo:made:G2_600").unwrap();
            assert!(evs[..g1_made].contains(&g1_tag));
            assert!(!evs[..g1_made].contains(&g2_tag));
            assert!(evs[g1_made + 1..g2_made].contains(&g2_tag));
        }

        // Case B: Group 1 (500 FIFO ops) + ungrouped burst (600 ops) before any flush.
        {
            let mut h = UndoTestHost::new();
            // SAFETY: `h` stays pinned in this stack frame until drop.
            unsafe { h.init() };
            // SAFETY: `h.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
            let id = data.params_arc.param_infos()[0].id;
            // SAFETY: `h.plugin` is live and initialized.
            let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

            ctx.begin_group_named("G1_BeforeUngrouped");
            for _ in 0..500 {
                ctx.set_param(id, 0.25);
            }
            let g1_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_group();

            for _ in 0..600 {
                ctx.set_param(id, 0.85);
            }
            let ungrouped_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());

            h.drain_until_idle(16);
            let evs = h.trace.events.lock().unwrap();
            let g1_made = evs
                .iter()
                .position(|e| e == "undo:made:G1_BeforeUngrouped")
                .unwrap();
            assert!(evs[..g1_made].contains(&g1_tag));
            assert!(
                !evs[..g1_made].contains(&ungrouped_tag),
                "ungrouped burst must not leak inside Group 1"
            );
            assert!(
                evs[g1_made + 1..].contains(&ungrouped_tag),
                "ungrouped burst must emit strictly after End(1)"
            );
        }

        // Case C: Defense-in-depth check on `gui_pushed <= wait_seq` guard:
        // even if later FIFO + overflow events are pushed directly past `End(1)`'s
        // `wait_seq = 500`, `drain_main_thread` must still close `End(1)` without deadlocking.
        {
            let mut h = UndoTestHost::new();
            // SAFETY: `h` stays pinned in this stack frame until drop.
            unsafe { h.init() };
            // SAFETY: `h.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
            let id = data.params_arc.param_infos()[0].id;
            // SAFETY: `h.plugin` is live and initialized.
            let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

            ctx.begin_group_named("G1_DirectBypass");
            for _ in 0..500 {
                ctx.set_param(id, 0.25);
            }
            ctx.end_group();

            // Fill remaining FIFO slots (524) + 1 overflow directly past `wait_seq = 500`.
            for _ in 0..(GUI_QUEUE_CAPACITY - 500) {
                let status = data.undo_groups.push_gui(|| {
                    data.gui_changes
                        .push(GuiParamChange::Value(id, 0.9))
                        .is_ok()
                });
                assert_eq!(status, GuiPushStatus::Queued);
            }
            let overflow = data.gui_changes.set_value(id, 0.95);
            assert!(overflow.is_overflow());
            assert!(data.gui_changes.has_pending_overflow());

            h.drain_until_idle(16);
            let evs = h.trace.events.lock().unwrap();
            assert!(
                evs.iter().any(|e| e == "undo:made:G1_DirectBypass"),
                "End(1) must not deadlock when later FIFO ops precede overflow"
            );
        }
    }

    #[test]
    fn exact_capacity_group_keeps_following_group_and_ungrouped_edits_strictly_after_end() {
        use crate::data::GUI_QUEUE_CAPACITY;

        // Case A: Group 1 fills FIFO to exact GUI_QUEUE_CAPACITY (0 overflow),
        // followed immediately by Group 2 before any flush.
        {
            let mut h = UndoTestHost::new();
            // SAFETY: `h` stays pinned in this stack frame until drop.
            unsafe { h.init() };
            // SAFETY: `h.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
            let id = data.params_arc.param_infos()[0].id;
            // SAFETY: `h.plugin` is live and initialized.
            let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

            ctx.begin_group_named("ExactCapA");
            for _ in 0..GUI_QUEUE_CAPACITY {
                ctx.set_param(id, 0.15);
            }
            ctx.end_group();
            assert!(!data.gui_changes.has_pending_overflow());

            ctx.begin_group_named("AfterExact");
            ctx.set_param(id, 0.85);
            let g2_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            ctx.end_group();
            assert!(
                !data.gui_changes.has_pending_overflow(),
                "Group 2 must stage rather than spilling into Group 1's overflow bank"
            );

            h.drain_until_idle(16);
            let evs = h.trace.events.lock().unwrap();
            let g1_made = evs.iter().position(|e| e == "undo:made:ExactCapA").unwrap();
            let g2_made = evs
                .iter()
                .position(|e| e == "undo:made:AfterExact")
                .unwrap();
            assert!(
                !evs[..g1_made].contains(&g2_tag),
                "Group 2 edit leaked inside exact-capacity Group 1"
            );
            assert!(
                evs[g1_made + 1..g2_made].contains(&g2_tag),
                "Group 2 edit must stay strictly inside Group 2"
            );
        }

        // Case B: Group 1 fills FIFO to exact GUI_QUEUE_CAPACITY (0 overflow),
        // followed immediately by an ungrouped edit before any flush.
        {
            let mut h = UndoTestHost::new();
            // SAFETY: `h` stays pinned in this stack frame until drop.
            unsafe { h.init() };
            // SAFETY: `h.plugin` is live and initialized.
            let data = unsafe { data_from_plugin::<DraftPlugin>(h.plugin) };
            let id = data.params_arc.param_infos()[0].id;
            // SAFETY: `h.plugin` is live and initialized.
            let ctx = unsafe { editor_context::<DraftPlugin>(h.plugin) };

            ctx.begin_group_named("ExactCapB");
            for _ in 0..GUI_QUEUE_CAPACITY {
                ctx.set_param(id, 0.15);
            }
            ctx.end_group();
            assert!(!data.gui_changes.has_pending_overflow());

            ctx.set_param(id, 0.95);
            let ungrouped_tag = format!("param:val:{:.4}", data.params_arc.get_plain(id).unwrap());
            assert!(
                !data.gui_changes.has_pending_overflow(),
                "ungrouped edit after pending End must stage rather than spilling into Group 1"
            );

            h.drain_until_idle(16);
            let evs = h.trace.events.lock().unwrap();
            let g1_made = evs.iter().position(|e| e == "undo:made:ExactCapB").unwrap();
            assert!(
                !evs[..g1_made].contains(&ungrouped_tag),
                "ungrouped edit leaked inside exact-capacity Group 1"
            );
            assert!(
                evs[g1_made + 1..].contains(&ungrouped_tag),
                "ungrouped edit must emit strictly after End(1)"
            );
        }
    }
}
