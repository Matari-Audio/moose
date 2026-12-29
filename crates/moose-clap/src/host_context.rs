//! The editor's [`HostContext`] for CLAP: one type for every editor-to-host
//! call. Gestures and values go out through the thread-safe GUI change
//! queue and `params.request_flush`; everything CLAP allows only on the
//! main thread goes through the instance's [`HostQueue`] and is made in
//! `on_main_thread`.

use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap_sys::plugin::clap_plugin;
use moose_core::editor::{
    EditorFeedback, EditorNotificationDelivery, HostContext, ParamModulation, PluginContext,
};
use moose_core::editor_host::{FormatHost, InstanceView};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostMessage, HostQueue, HostSignal};
use moose_core::main_thread::{HostNotice, MenuTarget, ParamIndicationState};
use moose_params::Params;

use crate::data::{ClapPluginData, GuiChangeQueue};
use crate::data_from_plugin;
use crate::gesture_queue::EnqueueOutcome;
use crate::gui::request_host_resize_for_data;
use crate::host_handle::{Any, HostHandle, HostParamsHandle};

/// The live instance. Only dereferenced in [`ClapHost::with_data`], inside
/// `HostQueue::with_open`, which `clap_plugin_destroy` joins via `close()`
/// before freeing it. Not an `InstanceRef`: the data holds `[main-thread]`
/// host pointers, so it is not `Sync`.
struct DataPtr<P: PluginExport>(NonNull<ClapPluginData<P>>);

// SAFETY: `with_data` callers use only atomic fields and `[thread-safe]` host
// calls of the pointed-to data, while the queue keeps it alive.
unsafe impl<P: PluginExport> Send for DataPtr<P> {}
// SAFETY: as above; the pointer itself is never written after creation.
unsafe impl<P: PluginExport> Sync for DataPtr<P> {}

/// One CLAP instance seen from its editor.
pub(crate) struct ClapHost<P: PluginExport> {
    data: DataPtr<P>,
    queue: Arc<HostQueue>,
    host: HostHandle<Any>,
    host_params: HostParamsHandle,
    view: InstanceView<P::Params>,
    gui_changes: Arc<GuiChangeQueue>,
    gui_overflow: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(feature = "clap-draft")]
    undo_groups: Arc<crate::draft_ext::UndoGroupQueue>,
    feedback: Arc<EditorFeedback>,
}

impl<P: PluginExport> ClapHost<P> {
    /// # Safety
    /// `plugin` is a live instance created for `P`.
    unsafe fn new(plugin: *const clap_plugin) -> Self {
        // SAFETY: caller contract.
        let data = unsafe { data_from_plugin::<P>(plugin) };
        // SAFETY: the host and its extensions outlive the instance, and
        // `HostHandle<Any>` / `HostParamsHandle` expose only `[thread-safe]`
        // operations, all gated by `queue.with_open`.
        unsafe {
            Self {
                data: DataPtr(NonNull::from(data)),
                queue: Arc::clone(&data.host_queue),
                host: data.host,
                host_params: HostParamsHandle::new(data.host_params),
                view: InstanceView::new(
                    &data.params_arc,
                    &data.meter_store,
                    &data.snapshot,
                    &data.pending_state,
                    &data.transport_slot,
                ),
                gui_changes: Arc::clone(&data.gui_changes),
                gui_overflow: Arc::clone(&data.gui_overflow),
                #[cfg(feature = "clap-draft")]
                undo_groups: Arc::clone(&data.undo_groups),
                feedback: Arc::clone(&data.feedback),
            }
        }
    }

    /// Run `f` on the instance unless `destroy` has begun. Any thread: `f`
    /// may touch only atomic fields and `[thread-safe]` host calls.
    fn with_data<R>(&self, f: impl FnOnce(&ClapPluginData<P>) -> R) -> Option<R> {
        // SAFETY: `with_open` keeps the instance alive against `destroy`.
        self.queue.with_open(|| f(unsafe { self.data.0.as_ref() }))
    }

    #[cfg(feature = "clap-draft")]
    fn enqueue_undo(&self, op: crate::draft_ext::UndoOp, label: Option<&str>) {
        if self
            .undo_groups
            .enqueue(op, label, &self.gui_changes, |staged| {
                moose_core::wrapper::run_extern_callback_with::<P, _>(
                    "CLAP",
                    "capture undo state",
                    Err(()),
                    || {
                        let extra = staged
                            .unwrap_or_else(|| moose_core::editor::EditorBridge::get_state(self));
                        let mut bytes = Vec::new();
                        let ok = moose_core::state::write_host_snapshot::<P>(
                            moose_core::state::hash_plugin_id(P::info().clap_id),
                            &self.view.params,
                            &self.view.staged_save::<P>(&extra),
                            |chunk| {
                                bytes.extend_from_slice(chunk);
                                i64::try_from(chunk.len()).unwrap_or(-1)
                            },
                        );
                        ok.then(|| Arc::new(bytes)).ok_or(())
                    },
                )
            })
        {
            self.queue.signal(HostSignal::UNDO_GROUP);
        }
    }

    /// Ask the host to flush the queued gestures (`params.request_flush`,
    /// [thread-safe]). Hosts without `clap.params` get nothing.
    fn request_flush(&self) {
        self.queue.with_open(|| {
            // SAFETY: `with_open` holds the instance open against `destroy`,
            // so the host and its extension pointer are live.
            unsafe { self.host.request_flush(self.host_params) };
        });
    }

    /// Queue a gesture edge or parameter value for the audio thread and poke
    /// the host.
    #[cfg(feature = "clap-draft")]
    fn push_gesture_op(
        &self,
        op: impl FnOnce() -> crate::data::GuiParamChange,
    ) -> (crate::draft_ext::GuiPushStatus, Option<EnqueueOutcome>) {
        let (status, outcome) = self.undo_groups.push_gui_change(&self.gui_changes, op);
        if status != crate::draft_ext::GuiPushStatus::Suppressed {
            self.request_flush();
        }
        (status, outcome)
    }

    /// Queue a gesture edge or parameter value for the audio thread and poke
    /// the host.
    #[cfg(not(feature = "clap-draft"))]
    fn push_gesture_op(&self, enqueue: impl FnOnce() -> EnqueueOutcome) -> EnqueueOutcome {
        let outcome = enqueue();
        self.request_flush();
        outcome
    }
}

impl<P: PluginExport> FormatHost for ClapHost<P> {
    type Params = P::Params;

    fn view(&self) -> &InstanceView<P::Params> {
        &self.view
    }

    fn begin_edit(&self, id: u32) {
        #[cfg(feature = "clap-draft")]
        let _ = self.push_gesture_op(|| crate::data::GuiParamChange::GestureBegin(id));
        #[cfg(not(feature = "clap-draft"))]
        let _ = self.push_gesture_op(|| self.gui_changes.begin_edit(id));
    }

    fn set_param(&self, id: u32, normalized: f64) {
        #[cfg(feature = "clap-draft")]
        {
            let (status, recorded) = self.push_gesture_op(|| {
                let plain = self
                    .view
                    .params
                    .set_normalized_returning_plain(id, normalized);
                crate::data::GuiParamChange::Value(id, plain)
            });
            match status {
                crate::draft_ext::GuiPushStatus::Suppressed => {
                    // Enclosing edit group was suppressed at queue capacity: do not
                    // mutate params, emit presentation notices, or trigger an
                    // ungrouped rescan.
                    return;
                }
                crate::draft_ext::GuiPushStatus::Queued => {}
                crate::draft_ext::GuiPushStatus::Overflow { in_undo_group } => {
                    if recorded.is_some_and(EnqueueOutcome::is_overflow) {
                        self.gui_overflow.store(true, Ordering::Release);
                        if !in_undo_group {
                            self.queue.signal(HostSignal::PARAM_RESCAN);
                        }
                        self.request_flush();
                    }
                }
            }
            if self.view.params.parameter_affects_presentation(id) {
                self.queue.signal(HostSignal::PRESENTATION);
            }
        }
        #[cfg(not(feature = "clap-draft"))]
        {
            let outcome = self.push_gesture_op(|| {
                let plain = self
                    .view
                    .params
                    .set_normalized_returning_plain(id, normalized);
                self.gui_changes.set_value(id, plain)
            });
            if self.view.params.parameter_affects_presentation(id) {
                self.queue.signal(HostSignal::PRESENTATION);
            }
            // The queued PARAM_VALUE event is how the host hears this edit. A
            // values rescan per drag frame made hosts (Bitwig) re-read every
            // parameter mid-gesture, so it is only the fallback when the FIFO
            // saturated.
            if outcome.is_overflow() {
                self.gui_overflow.store(true, Ordering::Release);
                self.queue.signal(HostSignal::PARAM_RESCAN);
                self.request_flush();
            }
        }
    }

    fn end_edit(&self, id: u32) {
        #[cfg(feature = "clap-draft")]
        let _ = self.push_gesture_op(|| crate::data::GuiParamChange::GestureEnd(id));
        #[cfg(not(feature = "clap-draft"))]
        let _ = self.push_gesture_op(|| self.gui_changes.end_edit(id));
    }

    fn request_resize(&self, w: u32, h: u32) -> bool {
        self.with_data(|data| {
            if data.floating_mode.load(Ordering::Acquire) {
                return false;
            }
            // The scale is read live, so a `set_scale` after the editor opened
            // counts. On macOS, Cocoa coordinates are always logical points (1.0).
            // SAFETY: `data` and its host outlive `with_open`; `gui.request_resize` is
            // `[thread-safe & !floating]` (gui.h).
            unsafe { request_host_resize_for_data(data, data.scale.view_rect_scale(), w, h) }
        })
        .unwrap_or(false)
    }

    #[cfg(feature = "clap-draft")]
    fn set_state(&self, data: Vec<u8>) {
        self.undo_groups
            .push_custom_state(data, |data| self.view.queue_state(data));
    }
}

impl<P: PluginExport> HostContext for ClapHost<P> {
    fn delivery(&self) -> EditorNotificationDelivery {
        EditorNotificationDelivery::QueuedEdits
    }

    fn mark_dirty(&self) {
        // `state.mark_dirty` is [main-thread].
        self.queue.signal(HostSignal::MARK_DIRTY);
    }

    #[cfg(feature = "clap-draft")]
    fn group_edits(&self, edge: moose_core::editor::EditGroup) {
        let op = match edge {
            moose_core::editor::EditGroup::Begin => crate::draft_ext::UndoOp::Begin,
            moose_core::editor::EditGroup::End => crate::draft_ext::UndoOp::End,
        };
        self.enqueue_undo(op, None);
    }

    #[cfg(feature = "clap-draft")]
    fn begin_group_named(&self, label: &str) {
        self.enqueue_undo(crate::draft_ext::UndoOp::Begin, Some(label));
    }

    #[cfg(feature = "clap-draft")]
    fn end_group_named(&self, label: &str) {
        self.enqueue_undo(crate::draft_ext::UndoOp::End, Some(label));
    }

    #[cfg(feature = "clap-draft")]
    fn param_hovered(&self, id: Option<u32>) {
        let encoded = id.map_or(1, |id| u64::from(id) + 2);
        self.with_data(|data| {
            data.hovered_param.store(encoded, Ordering::Release);
            // SAFETY: `clap_host.request_callback` is [thread-safe] and live.
            unsafe { data.host.request_callback() };
        });
    }

    #[cfg(feature = "clap-draft")]
    fn request_undo(&self) {
        self.enqueue_undo(crate::draft_ext::UndoOp::RequestUndo, None);
    }

    #[cfg(feature = "clap-draft")]
    fn request_redo(&self) {
        self.enqueue_undo(crate::draft_ext::UndoOp::RequestRedo, None);
    }

    fn request_restart(&self) {
        self.queue.signal(HostSignal::RESTART);
    }

    fn context_menu(&self, target: MenuTarget, x: i32, y: i32) -> bool {
        let supported = self
            .with_data(|data| {
                !data.floating_mode.load(Ordering::Acquire)
                    && data.menu_popup_supported.load(Ordering::Acquire)
            })
            .unwrap_or(false);
        supported
            && self
                .queue
                .post(HostMessage::ContextMenu { target, x, y })
                .is_ok()
    }

    fn notify(&self, notice: HostNotice) {
        self.queue.signal(notice);
    }

    fn window_rescaled(&self, scale: f64) {
        // The next `request_resize` converts at the window's new scale
        // while the host has sent none of its own. On macOS Cocoa works in
        // logical points (1.0), so ignore backing-scale notifications.
        if !cfg!(target_os = "macos") && scale.is_finite() && scale > 0.0 {
            self.with_data(|data| {
                data.scale.set_window(scale);
            });
        }
    }

    fn forward_xkb_key(&self, keycode: u32, keysym: u32, modifiers: u32, pressed: bool) -> bool {
        self.queue
            .post(HostMessage::ForwardXkbKey {
                keycode,
                keysym,
                modifiers,
                pressed,
            })
            .is_ok()
    }

    fn param_indication(&self, id: u32) -> ParamIndicationState {
        self.feedback.indication(id)
    }

    fn param_indication_revision(&self) -> u64 {
        self.feedback.indication_revision()
    }

    fn param_modulation(&self, id: u32) -> ParamModulation {
        self.feedback
            .modulation(id, self.view.params.get_modulation(id))
    }

    fn set_editor_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.feedback.set_waker(waker);
    }
}

/// The context handed to the instance's editor.
///
/// # Safety
/// `plugin` is a live instance created for `P` on the CLAP main thread.
pub(crate) unsafe fn editor_context<P: PluginExport>(plugin: *const clap_plugin) -> PluginContext {
    // SAFETY: caller contract.
    let data = unsafe { data_from_plugin::<P>(plugin) };
    data.scale.record_ui_thread();
    // SAFETY: caller contract.
    let host: Arc<dyn HostContext> = Arc::new(unsafe { ClapHost::<P>::new(plugin) });
    PluginContext::from_host(host, Arc::clone(&data.params_arc) as Arc<dyn Params>)
        .with_tasks(data.task_spawner.clone())
}
