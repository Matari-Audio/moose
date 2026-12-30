//! Editor callbacks, `HostContext`, and main-thread `HostQueue` drain.

use crate::callbacks::{adopt_render_catalog, latched};
use crate::host_drain::HostSink as AuHostSink;
use crate::instance::{AuCtx, AuGui, AuInstance, EditorGesture};

use moose_core::Float;
use moose_core::editor::{
    Editor, HostContext, PluginContext, RawWindowHandle, ResizeConstraint::FitAspect,
    fit_logical_size,
};
use moose_core::editor_host::{FormatHost, InstanceView};
use moose_core::export::PluginExport;
use moose_core::host_queue::{HostQueue, HostSignal, HostSink, dispatch};
use moose_core::main_thread::HostNotice;
use moose_core::thread::MainThread;
use moose_core::wrapper::run_extern_callback_with;
use moose_params::Params;
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

thread_local! {
    /// Target `(ctx, param_id, value bits)` strictly while `drain_host_queue` invokes
    /// `HostSink::set_param` so only the synchronous re-entrant echo for that
    /// exact instance + parameter skips bumping `param_edit_seqs`.
    static IN_AU_FEEDBACK_DRAIN: Cell<Option<(*mut c_void, u32, u64)>> = const { Cell::new(None) };
    /// Active host registrations and their deferred destruction flags, so
    /// a synchronous re-entrant `cb_destroy` defers `HostQueue::close` + free
    /// until `with_open` returns instead of deadlocking on its own registration.
    static ACTIVE_DRAIN_CTX: RefCell<Vec<(*mut c_void, bool)>> = const { RefCell::new(Vec::new()) };
}

#[inline]
pub(crate) fn take_feedback_echo(ctx: *mut c_void, param_id: u32, value: f64) -> bool {
    IN_AU_FEEDBACK_DRAIN.with(|cell| {
        if cell.get() == Some((ctx, param_id, value.to_bits())) {
            cell.set(None);
            true
        } else {
            false
        }
    })
}

#[inline]
pub(crate) fn defer_host_destroy(ctx: *mut c_void) -> bool {
    ACTIVE_DRAIN_CTX.with_borrow_mut(|stack| {
        if let Some((_, deferred)) = stack.iter_mut().find(|(active, _)| *active == ctx) {
            *deferred = true;
            true
        } else {
            false
        }
    })
}

struct DrainCtxGuard;

impl Drop for DrainCtxGuard {
    fn drop(&mut self) {
        ACTIVE_DRAIN_CTX.with_borrow_mut(Vec::pop);
    }
}

/// Run a host callback under the queue lifetime gate. Only the outermost
/// registration for this instance can take ownership of deferred teardown.
///
/// # Safety
/// `ctx` is the `AuInstance<P>` that owns `queue`, live until `queue` closes.
pub(crate) unsafe fn with_host_open<P: PluginExport, R>(
    queue: &HostQueue,
    ctx: *mut c_void,
    f: impl FnOnce() -> R,
) -> Option<R> {
    let mut finalize = false;
    let result = queue.with_open(|| {
        ACTIVE_DRAIN_CTX.with_borrow_mut(|stack| stack.push((ctx, false)));
        let _guard = DrainCtxGuard;
        let result = f();
        finalize = ACTIVE_DRAIN_CTX.with_borrow(|stack| stack.last().unwrap().1);
        result
    });
    if finalize {
        // SAFETY: `finalize` is set only when a re-entrant `cb_destroy` marked this registration
        // for deferral, so this is that destroy's single deferred teardown. `with_open` has
        // returned, so `close()` inside `finalize_destroy` cannot wait on this thread's own
        // registration.
        unsafe { crate::callbacks::finalize_destroy::<P>(ctx.cast()) };
    }
    result
}

struct FeedbackDrainGuard(Option<(*mut c_void, u32, u64)>);

impl FeedbackDrainGuard {
    fn enter(ctx: *mut c_void, param_id: u32, value: f32) -> Self {
        let prev = IN_AU_FEEDBACK_DRAIN
            .with(|c| c.replace(Some((ctx, param_id, f64::from(value).to_bits()))));
        Self(prev)
    }
}

impl Drop for FeedbackDrainGuard {
    fn drop(&mut self) {
        IN_AU_FEEDBACK_DRAIN.with(|c| c.set(self.0));
    }
}

// ---------------------------------------------------------------------------
// HostContext
// ---------------------------------------------------------------------------

/// One AU instance seen from its editor.
pub(crate) struct AuHost<P: PluginExport> {
    ctx: AuCtx,
    view: InstanceView<P::Params>,
    queue: Arc<HostQueue>,
}

impl<P: PluginExport> AuHost<P> {
    fn send_gesture(&self, gesture: EditorGesture) {
        self.with_open(|inst| Self::queue_gesture(inst, gesture));
    }

    fn queue_gesture(inst: &AuInstance<P>, gesture: EditorGesture) {
        let waits = inst.editor_gestures.post(
            gesture,
            &*inst.params_arc,
            &inst.host_queue,
            inst.is_ui_thread(),
            |gesture| deliver_gesture(inst, gesture),
        );
        if waits && let Some(dispatch) = &inst.host_dispatch {
            dispatch.trigger_now();
        }
    }

    fn with_open<R>(&self, f: impl FnOnce(&AuInstance<P>) -> R) -> Option<R> {
        // SAFETY: `self.ctx` is the instance that owns `self.queue` (both captured in `new`), which
        // is `with_host_open`'s contract. Inside `with_open`, the queue is open so
        // `finalize_destroy` has not freed the instance, and only a shared reference is formed.
        unsafe {
            with_host_open::<P, R>(&self.queue, self.ctx.as_ptr(), || {
                f(&*self.ctx.as_ptr().cast::<AuInstance<P>>())
            })
        }
    }

    /// # Safety
    /// `ctx` is a live `AuInstance<P>` pointer.
    unsafe fn new(ctx: *mut c_void) -> Self {
        // SAFETY: The caller guarantees `ctx` is a live `AuInstance<P>`; the fields are cloned out
        // and the reference is not kept.
        let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
        Self {
            ctx: AuCtx(ctx),
            view: InstanceView::new(
                &inst.params_arc,
                &inst.meter_store,
                &inst.snapshot,
                &inst.pending_state,
                &inst.transport_slot,
            ),
            queue: Arc::clone(&inst.host_queue),
        }
    }
}

/// Main thread, `host_queue` open.
fn deliver_gesture<P: PluginExport>(inst: &AuInstance<P>, gesture: EditorGesture) {
    // SAFETY: Called on the host main thread (UI-thread check or the main-queue drain) while the
    // queue is open, so the sink's `user_data` has not been released.
    unsafe {
        match gesture {
            EditorGesture::BeginEdit(id) => inst.host_sink.begin_edit(id),
            EditorGesture::SetParam(id, plain) => inst.host_sink.set_param(id, plain),
            EditorGesture::EndEdit(id) => inst.host_sink.end_edit(id),
        }
    }
}

pub(crate) fn close_editor_in_session<P: PluginExport>(
    inst: &AuInstance<P>,
    editor: &mut dyn Editor,
) {
    let diag = inst.diagnostics.handle();
    moose_core::diagnostics::with_active_session(&diag, || editor.close());
    inst.diagnostics.record_editor_close_ok();
}

/// Resize the editor to a logical size and tell the host. Main thread,
/// `host_queue` open. `None` while a GUI callback holds the editor; `false`
/// when the editor is missing or refuses the size.
fn try_resize<P: PluginExport>(inst: &AuInstance<P>, w: u32, h: u32) -> Option<bool> {
    let mut gui = inst.gui.try_enter()?;
    let diag = inst.diagnostics.handle();
    let resized_to = moose_core::diagnostics::with_active_session(&diag, || {
        gui.editor.as_mut().and_then(|e| {
            let (cw, ch) = FitAspect.target(e.as_ref(), (w, h));
            e.set_size(cw, ch).then(|| e.size())
        })
    });
    // Released first so a synchronous host re-entry into `cb_gui_get_size` / `cb_gui_set_size`
    // succeeds without contention.
    drop(gui);
    let Some((aw, ah)) = resized_to else {
        return Some(false);
    };
    // SAFETY: Main thread with the queue open (caller), so the sink's `user_data` has not been
    // released.
    let handled = unsafe { inst.host_sink.request_resize(aw, ah) };
    if !handled && let Some(gui) = inst.gui.try_enter() {
        // SAFETY: Main thread, as `fit_view` requires.
        unsafe { gui.fit_view(aw, ah) };
    }
    Some(true)
}

#[cfg_attr(
    not(any(target_vendor = "apple", test)),
    allow(
        dead_code,
        reason = "used by drain_host_queue on Apple targets and in tests"
    )
)]
fn apply_pending_resize<P: PluginExport>(inst: &AuInstance<P>) {
    if let Some((w, h)) = inst.pending_resize.take()
        && !inst.host_queue.is_closed()
        && try_resize(inst, w, h).is_none()
    {
        // Still re-entrantly inside a GUI callback; keep it for the next drain.
        inst.pending_resize.restore((w, h));
    }
}

impl<P: PluginExport> FormatHost for AuHost<P> {
    type Params = P::Params;

    fn view(&self) -> &InstanceView<P::Params> {
        &self.view
    }

    fn begin_edit(&self, id: u32) {
        self.send_gesture(EditorGesture::BeginEdit(id));
    }

    fn set_param(&self, id: u32, normalized: f64) {
        self.with_open(|inst| {
            let plain = inst.edit_param(id, || {
                self.view
                    .params
                    .set_normalized_returning_plain(id, normalized)
            });
            Self::queue_gesture(inst, EditorGesture::SetParam(id, f32::from_f64(plain)));
        });
    }

    fn end_edit(&self, id: u32) {
        self.send_gesture(EditorGesture::EndEdit(id));
    }

    fn request_resize(&self, w: u32, h: u32) -> bool {
        self.with_open(|inst| {
            if inst.is_ui_thread() {
                inst.pending_resize.clear();
                if let Some(resized) = try_resize(inst, w, h) {
                    return resized;
                }
            }
            inst.pending_resize.stash(w, h);
            if let Some(dispatch) = &inst.host_dispatch {
                dispatch.trigger_now();
            }
            true
        })
        .unwrap_or(false)
    }
}

impl<P: PluginExport> HostContext for AuHost<P> {
    fn mark_dirty(&self) {
        self.queue.signal(HostSignal::MARK_DIRTY);
    }

    fn request_restart(&self) {
        self.queue.signal(HostSignal::RESTART);
    }

    fn notify(&self, notice: HostNotice) {
        self.queue.signal(notice);
    }
}

/// Build the [`PluginContext`] handed to the instance's editor.
///
/// # Safety
/// `ctx` is a live `AuInstance<P>` pointer.
pub(crate) unsafe fn editor_context<P: PluginExport>(ctx: *mut c_void) -> PluginContext {
    // SAFETY: The caller guarantees `ctx` is a live `AuInstance<P>`.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
    // SAFETY: Same live `ctx`. `AuHost` only dereferences it later inside `with_open`, which fails
    // once the instance is closed.
    let host: Arc<dyn HostContext> = Arc::new(unsafe { AuHost::<P>::new(ctx) });
    PluginContext::from_host(host, Arc::clone(&inst.params_arc) as Arc<dyn Params>)
        .with_tasks(inst.task_spawner.clone())
}

#[cfg_attr(
    not(any(target_vendor = "apple", test)),
    allow(
        dead_code,
        reason = "used by drain_host_queue on Apple targets and in unit tests"
    )
)]
struct AuSink<'a, P: PluginExport> {
    ctx: *mut c_void,
    inst: &'a AuInstance<P>,
    sync_catalog: bool,
    param_rescan: bool,
}

impl<P: PluginExport> AuSink<'_, P> {
    fn notify_if_open(&self, f: unsafe fn(&AuHostSink)) {
        if !self.inst.host_queue.is_closed() {
            // SAFETY: Main-thread drain with the queue open (checked above), so the sink's
            // `user_data` has not been released.
            unsafe { f(&self.inst.host_sink) };
        }
    }
}

impl<P: PluginExport> HostSink for AuSink<'_, P> {
    fn persist_changed(&mut self) {
        if self.inst.host_queue.is_closed() {
            return;
        }
        if let Some((id, value)) = self.inst.params_arc.take_persist_change()
            && value.is_finite()
            && (0.0..=1.0).contains(&value)
            && self.inst.params_arc.get_normalized(id).is_some()
        {
            // SAFETY: `self.ctx` is a live `AuInstance<P>`.
            let context = unsafe { editor_context::<P>(self.ctx) };
            context.automate(id, value);
        }
    }

    fn latency_changed(&mut self) {
        if !self.inst.host_queue.is_closed() {
            // Promote observed latency BEFORE firing AU property / KVO
            // notifications so synchronous host re-reads immediately see the new
            // value. Commit only the latency lane so a latency-only drain can
            // never silently publish a racing tail observation.
            // Preparation can publish both slots before this queued obligation runs.
            let _ = self.inst.delay.commit_latency();
            self.notify_if_open(AuHostSink::latency_changed);
        }
    }

    fn mark_dirty(&mut self) {
        self.notify_if_open(AuHostSink::state_changed);
    }

    fn audio_ports_changed(&mut self) {
        self.notify_if_open(AuHostSink::audio_ports_changed);
    }

    fn request_restart(&mut self) {
        // AU hosts re-read latency, tail, and stream formats live; there is no
        // host-restart API to ask the host to deactivate/reactivate the unit.
    }

    fn tail_changed(&mut self) {
        if !self.inst.host_queue.is_closed() {
            let _ = self.inst.delay.commit_tail();
            self.notify_if_open(AuHostSink::tail_changed);
        }
    }

    fn param_values_changed(&mut self) {
        self.sync_catalog = true;
        self.param_rescan = true;
    }

    fn presentation_changed(&mut self) {
        self.sync_catalog = true;
    }

    fn flush_signals(&mut self) {
        if self.inst.host_queue.is_closed() || !self.sync_catalog {
            return;
        }
        let exposed = crate::catalog::current_snapshot(&self.inst.exposed);
        let (catalog_values, fresh, retry) = exposed.sync(self.inst.params_arc.as_ref());
        let presentation_changed = fresh.is_some();
        if retry && !self.inst.host_queue.is_closed() {
            // Keep the last verified snapshot and retry once presentation
            // updates settle instead of publishing an incoherent snapshot.
            self.inst.host_queue.signal(HostSignal::PRESENTATION);
        }
        if let Some(fresh) = fresh {
            let catalog = fresh.render_catalog();
            self.inst.param_edit_seqs.extend_catalog(&catalog);
            let _guard = self
                .inst
                .lifecycle_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *self
                .inst
                .exposed
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = fresh;
            self.inst.render_catalog.publish(catalog);
            if self.inst.is_known_inactive() {
                let mut audio = self.inst.audio.enter();
                adopt_render_catalog(self.inst, &mut audio);
            }
        }
        if presentation_changed {
            self.notify_if_open(AuHostSink::param_presentation_changed);
        }
        if self.param_rescan || catalog_values {
            self.notify_if_open(AuHostSink::param_values_changed);
        }
    }
}

/// Drain the instance's [`HostQueue`] and process-emitted parameter feedback
/// queue on the host main thread.
///
/// # Safety
/// `ctx` is a live `AuInstance<P>` pointer.
pub(crate) unsafe fn drain_host_queue<P: PluginExport>(ctx: *mut c_void, main: &MainThread) {
    // SAFETY: The caller guarantees `ctx` is a live `AuInstance<P>`; only a shared reference is
    // formed.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };

    // A queued load the render thread rejected is rolled back here.
    inst.pending_state.rollback_failed(&*inst.params_arc);
    let _ = inst.render_catalog.reclaim_retired();
    if let Some(mut hooks) = inst.main_thread.try_borrow_mut(main) {
        let info = inst
            .pending_context_name
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(info) = info {
            // Keep draining the armed host queue even if the plugin hook panics.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hooks.track_info_changed(main, &info);
            }));
        }
    } else if inst
        .pending_context_name
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some()
        && let Some(dispatch) = &inst.host_dispatch
    {
        dispatch.trigger_now();
    }
    if inst.host_queue.is_closed() {
        return;
    }

    // 1. Deliver any off-UI-thread editor gestures and deferred resizes on
    //    the main/UI thread before host feedback.
    inst.editor_gestures
        .drain(&inst.host_queue, |gesture| deliver_gesture(inst, gesture));
    apply_pending_resize(inst);

    // 2. Drain process-emitted ParamChange feedback through the host sink,
    //    skipping any stale entry superseded by a newer host/editor edit.
    while let Some((id, value, epoch)) = inst.param_out_queue.pop() {
        if inst.host_queue.is_closed() {
            return;
        }
        if !inst.feedback_is_current(id, epoch) {
            continue;
        }
        let _guard = FeedbackDrainGuard::enter(ctx, id, value);
        // SAFETY: Main-thread drain with the queue open (checked at the top of this iteration), so
        // the sink's `user_data` has not been released. A re-entrant destroy from the callback is
        // deferred by `with_host_open`.
        unsafe { inst.host_sink.set_param(id, value) };
    }

    if inst.host_queue.is_closed() {
        return;
    }

    // 3. Drain coalesced HostQueue signals via the shared `HostSink` dispatch.
    let drain = inst.host_queue.drain(main);
    let mut sink = AuSink {
        ctx,
        inst,
        sync_catalog: false,
        param_rescan: false,
    };
    dispatch(drain, &mut sink);
}

// ---------------------------------------------------------------------------
// GUI callbacks
// ---------------------------------------------------------------------------

/// Run an unlatched AU GUI callback under the instance's active diagnostics
/// session, returning `fallback` on a null `ctx` or panic.
///
/// # Safety
/// `ctx` is null or a live `AuInstance<P>` returned by `cb_create_with_sink`.
unsafe fn gui_unlatched<P: PluginExport, R>(
    ctx: *mut c_void,
    action: &str,
    fallback: R,
    body: impl FnOnce(&AuInstance<P>) -> R,
) -> R {
    if ctx.is_null() {
        return fallback;
    }
    // SAFETY: `ctx` is non-null, so by the caller's contract it is the shim's live instance.
    let inst = unsafe { &*ctx.cast::<AuInstance<P>>() };
    let diag = inst.diagnostics.handle();
    moose_core::diagnostics::with_active_session(&diag, || {
        run_extern_callback_with::<P, R>("au", action, fallback, || body(inst))
    })
}

fn diag_session_registry() -> &'static std::sync::Mutex<
    std::collections::HashMap<usize, moose_core::diagnostics::SessionHandle>,
> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<usize, moose_core::diagnostics::SessionHandle>>,
    > = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn register_diag_session(
    ctx: *mut c_void,
    session: moose_core::diagnostics::SessionHandle,
) {
    if !ctx.is_null() {
        let mut map = diag_session_registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert(ctx as usize, session);
    }
}

pub(crate) fn unregister_diag_session(ctx: *mut c_void) {
    if !ctx.is_null() {
        let mut map = diag_session_registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&(ctx as usize));
    }
}

fn lookup_diag_session(ctx: *mut c_void) -> Option<moose_core::diagnostics::SessionHandle> {
    if ctx.is_null() {
        return moose_core::diagnostics::current_session();
    }
    let map = diag_session_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.get(&(ctx as usize)).cloned()
}

/// Records a privacy-safe AU view factory or container attach event from the Objective-C shim.
///
/// When `ctx` is non-null, routes strictly to that live AU instance's diagnostics session
/// (never falling back to an unrelated instance if `ctx` is unknown or already destroyed).
/// When `ctx` is null (pre-context factory failure), falls back to the active session.
/// Cold main-thread path only; never called from audio threads.
///
/// # Safety
/// `stage` and `detail` must each be null or a valid NUL-terminated C string for the duration
/// of this call. `ctx` is treated strictly as an opaque lookup key and is never dereferenced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn moose_au_diag_view_event(
    ctx: *mut c_void,
    is_error: i32,
    stage: *const std::ffi::c_char,
    detail: *const std::ffi::c_char,
) {
    if stage.is_null() {
        return;
    }
    let Some(session) = lookup_diag_session(ctx) else {
        return;
    };
    // SAFETY: Caller guarantees `stage` is non-null and NUL-terminated, and `detail` (when
    // non-null) is NUL-terminated for the duration of this call.
    let stage = unsafe { std::ffi::CStr::from_ptr(stage) }.to_string_lossy();
    let detail = if detail.is_null() {
        std::borrow::Cow::Borrowed("")
    } else {
        // SAFETY: Checked non-null above; caller guarantees NUL termination.
        unsafe { std::ffi::CStr::from_ptr(detail) }.to_string_lossy()
    };
    if is_error != 0 {
        session.record_error(&stage, &detail);
    } else {
        session.record_breadcrumb(&stage, &detail);
    }
}

pub(crate) unsafe extern "C" fn cb_gui_has_editor<P: PluginExport>(ctx: *mut c_void) -> i32 {
    // SAFETY: `gui_unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_unlatched::<P, i32>(ctx, "gui_has_editor", 0, |inst| {
            let mut gui = inst.gui.enter();
            if gui.editor.is_none() {
                gui.editor = (inst.editor_builder)(inst.params_arc.clone());
            }
            if gui.editor.is_none() {
                inst.diagnostics
                    .record_breadcrumb("au.gui_has_editor.none", "editor_builder_returned_none");
            }
            let can = gui.editor.as_ref().is_some_and(|e| e.can_resize());
            inst.can_resize.store(can, Ordering::Release);
            i32::from(gui.editor.is_some())
        })
    }
}

pub(crate) unsafe extern "C" fn cb_gui_can_resize<P: PluginExport>(ctx: *mut c_void) -> i32 {
    // SAFETY: `gui_unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_unlatched::<P, i32>(ctx, "gui_can_resize", 0, |inst| {
            let can = if let Some(gui) = inst.gui.try_enter() {
                let can = gui.editor.as_ref().is_some_and(|e| e.can_resize());
                inst.can_resize.store(can, Ordering::Release);
                can
            } else {
                inst.can_resize.load(Ordering::Acquire)
            };
            i32::from(can)
        })
    }
}

pub(crate) unsafe extern "C" fn cb_gui_set_size<P: PluginExport>(ctx: *mut c_void, w: u32, h: u32) {
    if w == 0 || h == 0 {
        return;
    }
    // SAFETY: `gui_unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    unsafe {
        gui_unlatched::<P, ()>(ctx, "gui_set_size", (), |inst| {
            let Some(mut gui) = inst.gui.try_enter() else {
                return;
            };
            if let Some(editor) = gui.editor.as_mut()
                && editor.can_resize()
            {
                inst.pending_resize.clear();
                let (cw, ch) = fit_logical_size(w, h, editor.as_ref());
                editor.set_size(cw, ch);
            }
        });
    }
}

pub(crate) unsafe extern "C" fn cb_gui_get_size<P: PluginExport>(
    ctx: *mut c_void,
    w: *mut u32,
    h: *mut u32,
) {
    if w.is_null() || h.is_null() {
        return;
    }
    // SAFETY: `gui_unlatched` null-checks `ctx` and otherwise borrows the shim's live instance.
    let size = unsafe {
        gui_unlatched::<P, Option<(u32, u32)>>(ctx, "gui_get_size", None, |inst| {
            let Some(mut gui) = inst.gui.try_enter() else {
                let pending = inst.pending_resize.peek();
                inst.diagnostics.record_breadcrumb(
                    "au.gui_get_size.contended",
                    &format!("pending_resize={}", pending.is_some()),
                );
                return pending;
            };
            if gui.editor.is_none() {
                gui.editor = (inst.editor_builder)(inst.params_arc.clone());
            }
            // Peek (never swap/consume!) `pending_resize` so `drain_host_queue` /
            // `apply_pending_resize` still notifies `host_sink.request_resize` or
            // `gui.fit_view` instead of swallowing the host resize notification.
            let resolved = if let Some((rw, rh)) = inst.pending_resize.peek()
                && let Some(ref editor) = gui.editor
            {
                Some(FitAspect.target(editor.as_ref(), (rw, rh)))
            } else {
                gui.editor.as_ref().map(|editor| editor.size())
            };
            if resolved.is_none_or(|(ew, eh)| ew == 0 || eh == 0) {
                let (ew, eh) = resolved.unwrap_or((0, 0));
                inst.diagnostics.record_breadcrumb(
                    "au.gui_get_size.zero",
                    &format!("size={ew}x{eh} editor_present={}", gui.editor.is_some()),
                );
            }
            resolved
        })
    };
    if let Some((ew, eh)) = size {
        // SAFETY: `w` and `h` were null-checked on entry and are caller-owned writable out-pointers.
        unsafe {
            *w = ew;
            *h = eh;
        }
    }
}

pub(crate) unsafe extern "C" fn cb_gui_open<P: PluginExport>(
    ctx: *mut c_void,
    parent: *mut c_void,
) -> i32 {
    if ctx.is_null() {
        moose_core::diagnostics::record_error("au.gui_open.null_ctx", "ctx_is_null");
        return 0;
    }
    // SAFETY: `latched` null-checks `ctx`. The view container calls `gui_open` on the main thread
    // with its live instance and the `NSView`/`UIView` that will hold the editor;
    // `attach_view` retains that view until `finalize_destroy`.
    unsafe {
        latched::<P, i32>(ctx, "AU gui_open", 0, |inst| {
            if parent.is_null() {
                inst.diagnostics
                    .record_breadcrumb("au.gui_open.null_parent", "parent_view_is_null");
                inst.diagnostics
                    .record_error("au.gui_open.null_parent", "parent_view_is_null");
                return 0;
            }
            let mut gui = inst.gui.enter();
            // Stop any prior timer before re-opening so a failed re-open leaves no stale pump.
            gui.editor_timer = None;
            if gui.editor.is_none() {
                inst.diagnostics
                    .record_breadcrumb("au.gui_open.no_editor", "editor_missing_before_open");
                inst.diagnostics
                    .record_error("au.gui_open.no_editor", "editor_missing_before_open");
                return 0;
            }
            let diag = inst.diagnostics.handle();
            // If an editor is already open on a different host container view,
            // explicitly close it before opening on the new container so
            // third-party `Editor` impls that do not self-close inside `open()`
            // tear down cleanly.
            let replacing_view = gui
                .view
                .as_ref()
                .is_some_and(|v| v.open && v.addr() != parent as usize);
            if replacing_view {
                gui.set_view_open(false);
                if let Some(editor) = gui.editor.as_mut() {
                    close_editor_in_session(inst, editor.as_mut());
                }
            }
            let Some(editor) = gui.editor.as_mut() else {
                inst.diagnostics
                    .record_breadcrumb("au.gui_open.no_editor", "editor_missing_after_replace");
                inst.diagnostics
                    .record_error("au.gui_open.no_editor", "editor_missing_after_replace");
                return 0;
            };
            #[cfg(target_os = "macos")]
            let handle = RawWindowHandle::AppKit(parent);
            #[cfg(target_os = "ios")]
            let handle = RawWindowHandle::UiKit(parent);
            // No AU host exists elsewhere; unit tests drive this lifecycle with an opaque handle.
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let handle = RawWindowHandle::X11(parent as u64);
            let (pre_w, pre_h) = editor.size();
            let pre_resize = editor.can_resize();
            inst.diagnostics.record_breadcrumb(
                "au.gui_open.enter",
                &format!(
                    "size={pre_w}x{pre_h} can_resize={pre_resize} replacing_view={replacing_view}"
                ),
            );
            inst.diagnostics
                .milestone(moose_core::diagnostics::Milestone::EditorOpenEnter, "au");
            moose_core::diagnostics::with_active_session(&diag, || {
                editor.open(handle, editor_context::<P>(ctx));
            });
            let can_resize = editor.can_resize();
            inst.can_resize.store(can_resize, Ordering::Release);
            if editor.is_open() {
                let (open_w, open_h) = editor.size();
                // SAFETY: `parent` is the live container view (non-null, checked above), and
                // `gui_open` runs on the main thread.
                gui.attach_view(NonNull::new_unchecked(parent));
                // SAFETY: `ctx` is the live `AuInstance<P>` gated by `inst.host_queue`, and
                // `parent` is the live host container view on the main thread; the timer is
                // dropped in `cb_gui_close` and `finalize_destroy` before `host_queue.close()`.
                gui.editor_timer = EditorTimer::start::<P>(
                    Arc::clone(&inst.host_queue),
                    ctx,
                    parent,
                    diag.clone(),
                );
                let timer_started = gui.editor_timer.is_some();
                inst.diagnostics.record_breadcrumb(
                    "au.gui_open.ok",
                    &format!("size={open_w}x{open_h} can_resize={can_resize} timer_started={timer_started}"),
                );
                drop(gui);
                moose_core::diagnostics::with_active_session(&diag, || {
                    apply_pending_resize(inst);
                });
                1
            } else {
                gui.set_view_open(false);
                let detail =
                    format!("editor_is_open_false size={pre_w}x{pre_h} can_resize={can_resize}");
                inst.diagnostics
                    .record_breadcrumb("au.gui_open.not_open", &detail);
                inst.diagnostics
                    .record_error("au.gui_open.not_open", &detail);
                0
            }
        })
    }
}

/// Hide (`visible == 0`) or restore (`visible != 0`) the editor without
/// destroying editor state.
///
/// Called by the `AUv2` view container when removed from / reattached to a
/// window (`viewWillMoveToWindow:nil` -> `viewDidMoveToWindow`) or hidden via
/// `setHidden:`, so transient host window/tab switches pause the frame timer
/// and preserve editor state rather than closing the editor.
pub(crate) unsafe extern "C" fn cb_gui_set_visible<P: PluginExport>(
    ctx: *mut c_void,
    visible: i32,
) -> i32 {
    // SAFETY: `latched` null-checks `ctx`; the view container calls this on
    // the main thread with its live instance.
    unsafe {
        latched::<P, i32>(ctx, "AU gui_set_visible", 0, |inst| {
            let mut gui = inst.gui.enter();
            let show = visible != 0;
            if !show {
                gui.editor_timer = None;
            }
            let diag = inst.diagnostics.handle();
            let handled = moose_core::diagnostics::with_active_session(&diag, || {
                gui.editor
                    .as_mut()
                    .is_some_and(|editor| editor.set_visible(show))
            });
            if show
                && gui.editor.as_ref().is_some_and(|e| e.is_open())
                && let Some(view) = gui.view.as_ref().filter(|v| v.open)
            {
                let view_ptr = view.addr() as *mut c_void;
                // SAFETY: The host queue gates ctx and gui.view retains the main-thread view.
                match &mut gui.editor_timer {
                    None => {
                        gui.editor_timer = EditorTimer::start::<P>(
                            Arc::clone(&inst.host_queue),
                            ctx,
                            view_ptr,
                            diag,
                        );
                    }
                    #[cfg(all(target_os = "macos", not(test)))]
                    Some(timer) => timer.0.screen_attached(view_ptr),
                    #[cfg(not(all(target_os = "macos", not(test))))]
                    Some(_) => {}
                }
            }
            i32::from(handled)
        })
    }
}

/// The host closed the editor (dealloc / explicit close). Double-close is
/// idempotent. The container view stays retained until `finalize_destroy` so a
/// host that cached the view (Logic) cannot call back into a freed instance.
pub(crate) unsafe extern "C" fn cb_gui_close<P: PluginExport>(ctx: *mut c_void) {
    // SAFETY: `latched` null-checks `ctx`; the view container calls `gui_close` with its live
    // instance. The `gui` guard is the only access to the editor.
    unsafe {
        latched::<P, ()>(ctx, "AU gui_close", (), |inst| {
            let mut gui = inst.gui.enter();
            gui.editor_timer = None;
            let was_open = gui.view.as_ref().is_some_and(|v| v.open);
            gui.set_view_open(false);
            if was_open && let Some(editor) = gui.editor.as_mut() {
                close_editor_in_session(inst, editor.as_mut());
            }
        });
    }
}

/// A host container view (`NSView` / `UIView`) holding exactly one retain of
/// ours. Dropping it detaches the container, so it never calls back into a
/// freed instance, and drops the retain on the main thread: `AppKit` / `UIKit`
/// views must not be touched or deallocated anywhere else, and an `AUv3`
/// instance can be destroyed on a background thread.
pub(crate) struct RetainedView {
    view: NonNull<c_void>,
    /// The editor is open in this view. `gui_close` clears it and keeps the
    /// retain; resize requests do nothing while it is clear.
    pub(crate) open: bool,
}

// SAFETY: The handle is only passed to `view_ops`, whose detach / release
// either run on the main thread or hand the release to the main queue.
unsafe impl Send for RetainedView {}

impl RetainedView {
    /// Take a retain on `view`.
    ///
    /// # Safety
    /// `view` is a live `NSView`/`UIView` (any non-null value on other OSes);
    /// main thread.
    unsafe fn retain(view: NonNull<c_void>) -> Self {
        // SAFETY: `view` is live (caller contract).
        unsafe { view_ops::retain(view.as_ptr() as usize) };
        Self { view, open: true }
    }

    pub(crate) fn addr(&self) -> usize {
        self.view.as_ptr() as usize
    }

    /// Stop the container from calling back in, keeping the retain. Any thread.
    pub(crate) fn detach(&self) {
        // SAFETY: We hold a retain, so the view is live; `detach` is thread-safe.
        unsafe { view_ops::detach(self.addr()) };
    }
}

impl Drop for RetainedView {
    fn drop(&mut self) {
        // SAFETY: Balances the retain from `RetainedView::retain`; the callee
        // releases on the main thread.
        unsafe { view_ops::detach_and_release(self.addr()) };
    }
}

impl AuGui {
    /// The editor opened in `view` (main thread). Retain it: a host can take
    /// the view out of its window without freeing it and re-show it later,
    /// and the container must not reach a freed instance in between. A
    /// different view replaces the old one, which is detached and released.
    ///
    /// # Safety
    /// `view` is a live `NSView`/`UIView` (any non-null value on other OSes).
    pub(crate) unsafe fn attach_view(&mut self, view: NonNull<c_void>) {
        match &mut self.view {
            Some(held) if held.view == view => held.open = true,
            // SAFETY: `view` is live (caller contract). The old view (if any)
            // drops after the new one is retained.
            slot => *slot = Some(unsafe { RetainedView::retain(view) }),
        }
    }

    pub(crate) fn set_view_open(&mut self, open: bool) {
        if let Some(view) = &mut self.view {
            view.open = open;
        }
    }

    /// Follow an editor resize with the host view, only while the editor is
    /// open in it.
    ///
    /// # Safety
    /// Main thread.
    pub(crate) unsafe fn fit_view(&self, w: u32, h: u32) {
        if let Some(view) = self.view.as_ref().filter(|v| v.open) {
            // SAFETY: `view` is retained, so live; main thread per the contract.
            unsafe { view_ops::fit(view.addr(), w, h) };
        }
    }

    /// Instance teardown: stop any active editor timer, detach the view so it
    /// never calls back in, and hand it back to drop (release) once the
    /// instance is gone.
    pub(crate) fn take_view(&mut self) -> Option<RetainedView> {
        self.editor_timer = None;
        let view = self.view.take()?;
        view.detach();
        Some(view)
    }
}

/// Pump one frame tick into the open embedded editor on the host main thread.
///
/// # Safety
/// `ctx` must be null or a live `AuInstance<P>` pointer (typically called
/// inside [`with_host_open`]).
#[cfg_attr(not(any(target_vendor = "apple", test)), allow(dead_code))]
pub(crate) unsafe fn gui_tick_editor<P: PluginExport>(ctx: *mut c_void) {
    // SAFETY: `latched` null-checks `ctx` and isolates any panic in author code.
    unsafe {
        latched::<P, ()>(ctx, "AU gui_tick_editor", (), |inst| {
            let diag = inst.diagnostics.handle();
            moose_core::diagnostics::with_active_session(&diag, || {
                {
                    let Some(mut gui) = inst.gui.try_enter() else {
                        return;
                    };
                    if gui.editor_timer.is_none() {
                        return;
                    }
                    if let Some(editor) = gui.editor.as_mut()
                        && editor.is_open()
                    {
                        editor.on_timer();
                    }
                }
                apply_pending_resize(inst);
            });
        });
    }
}

/// Main-thread `VSync` editor pacer for AU v2 / AU v3 embedded views backed by
/// [`moose_core::macos_pacer::MacOsEditorPacer`] (`CADisplayLink` bound to the
/// host `NSView` on macOS 14+, `CVDisplayLink` on macOS 12–13, `10 ms`
/// `CFRunLoopTimer` fallback on headless / iOS).
#[cfg(all(target_vendor = "apple", not(test)))]
mod apple_timer {
    use super::{gui_tick_editor, with_host_open};
    use moose_core::export::PluginExport;
    use moose_core::host_queue::HostQueue;
    use moose_core::macos_pacer::MacOsEditorPacer;
    use std::ffi::c_void;
    use std::sync::Arc;

    pub(crate) struct EditorTimer(#[allow(dead_code)] pub(super) MacOsEditorPacer);

    impl EditorTimer {
        /// # Safety
        /// `ctx` must be the `AuInstance<P>` owning `queue`, and `parent` must
        /// be null or a live `NSView` / `UIView` on the main thread for the
        /// duration of this call.
        pub(super) unsafe fn start<P: PluginExport>(
            queue: Arc<HostQueue>,
            ctx: *mut c_void,
            parent: *mut c_void,
            session: moose_core::diagnostics::SessionHandle,
        ) -> Option<Self> {
            if ctx.is_null() {
                return None;
            }
            let ns_view = (!parent.is_null()).then_some(parent);
            let on_tick = move || {
                let run_tick = || {
                    // SAFETY: `with_host_open` keeps `ctx` live for the duration of this tick.
                    unsafe { gui_tick_editor::<P>(ctx) };
                };
                // SAFETY: `ctx` is the `AuInstance<P>` owning `queue`, gated by
                // `with_host_open` so teardown waits for this tick before freeing the instance.
                let _ = unsafe { with_host_open::<P, ()>(&queue, ctx, run_tick) };
            };
            // SAFETY: Called on the main thread with a live container view (or `None`).
            let pacer =
                unsafe { MacOsEditorPacer::start_with_session(ns_view, Some(session), on_tick) }?;
            Some(Self(pacer))
        }
    }
}

#[cfg(all(target_vendor = "apple", not(test)))]
pub(crate) use apple_timer::EditorTimer;

/// Non-Apple / test stub tracking timer active state without an `AppKit` run loop.
#[cfg(any(not(target_vendor = "apple"), test))]
pub(crate) struct EditorTimer {
    _active: bool,
}

#[cfg(any(not(target_vendor = "apple"), test))]
impl EditorTimer {
    /// # Safety
    /// Mirrors the Apple signature for cross-platform compilation and unit tests.
    #[allow(
        clippy::extra_unused_type_parameters,
        reason = "matches the Apple EditorTimer::start::<P> signature"
    )]
    unsafe fn start<P: PluginExport>(
        _queue: Arc<HostQueue>,
        ctx: *mut c_void,
        _parent: *mut c_void,
        _session: moose_core::diagnostics::SessionHandle,
    ) -> Option<Self> {
        (!ctx.is_null()).then_some(Self { _active: true })
    }
}

/// Host view handle operations: CoreFoundation retain counting and the
/// `au_v2_view.m` hooks. Unit tests record the calls instead (no `NSView`).
#[cfg(all(any(target_os = "macos", target_os = "ios"), not(test)))]
mod view_ops {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn CFRetain(cf: *const c_void) -> *const c_void;
        /// macOS releases through `moose_au_view_detach_and_release`.
        #[cfg(target_os = "ios")]
        fn CFRelease(cf: *const c_void);
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        /// `au_v2_view.m`: forget the instance so the container stops calling
        /// `gui_open` / `gui_close` on it. Any thread. Ignores non-container
        /// views.
        fn moose_au_view_detach(view: *mut c_void);
        /// `au_v2_view.m`: detach, then drop one retain on the main thread
        /// (now, or queued when called off it).
        fn moose_au_view_detach_and_release(view: *mut c_void);
        /// `au_v2_view.m`: the editor resized itself to `w`x`h` points; the
        /// view the host holds follows. Main thread.
        fn moose_au_view_fit(view: *mut c_void, w: u32, h: u32);
    }

    #[cfg(target_os = "ios")]
    unsafe extern "C" {
        fn pthread_main_np() -> i32;
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    #[cfg(target_os = "ios")]
    unsafe extern "C" fn release_on_main(view: *mut c_void) {
        // SAFETY: Queued by `detach_and_release` with the retain it hands over.
        unsafe { CFRelease(view) };
    }

    pub(super) unsafe fn retain(view: usize) {
        // SAFETY: `view` is a live CF/ObjC object (caller contract).
        unsafe { CFRetain(view as *const c_void) };
    }

    pub(super) unsafe fn detach(view: usize) {
        #[cfg(target_os = "macos")]
        // SAFETY: `view` is live (caller contract); the callee is thread-safe.
        unsafe {
            moose_au_view_detach(view as *mut c_void);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = view;
    }

    pub(super) unsafe fn detach_and_release(view: usize) {
        #[cfg(target_os = "macos")]
        // SAFETY: `view` holds one retain of ours, which the callee consumes.
        unsafe {
            moose_au_view_detach_and_release(view as *mut c_void);
        }
        #[cfg(target_os = "ios")]
        // SAFETY: `view` holds one retain of ours; the final `UIView` release
        // runs on the main thread, now or through the main queue.
        unsafe {
            if pthread_main_np() != 0 {
                CFRelease(view as *const c_void);
            } else {
                dispatch_async_f(
                    std::ptr::addr_of!(_dispatch_main_q),
                    view as *mut c_void,
                    release_on_main,
                );
            }
        }
    }

    pub(super) unsafe fn fit(view: usize, w: u32, h: u32) {
        #[cfg(target_os = "macos")]
        // SAFETY: `view` is live and this is the main thread (caller contract).
        unsafe {
            moose_au_view_fit(view as *mut c_void, w, h);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (view, w, h);
    }
}

#[cfg(not(all(any(target_os = "macos", target_os = "ios"), not(test))))]
mod view_ops {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) enum Op {
        Retain(usize),
        Detach(usize),
        DetachRelease(usize),
        Fit(usize),
    }

    #[cfg(test)]
    thread_local! {
        pub(crate) static LOG: std::cell::RefCell<Vec<Op>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record(op: Op) {
        #[cfg(test)]
        LOG.with_borrow_mut(|log| log.push(op));
        #[cfg(not(test))]
        let _ = op;
    }

    pub(super) unsafe fn retain(view: usize) {
        record(Op::Retain(view));
    }

    pub(super) unsafe fn detach(view: usize) {
        record(Op::Detach(view));
    }

    pub(super) unsafe fn detach_and_release(view: usize) {
        record(Op::DetachRelease(view));
    }

    pub(super) unsafe fn fit(view: usize, _w: u32, _h: u32) {
        record(Op::Fit(view));
    }
}

unsafe extern "C" {
    pub(crate) fn malloc(size: usize) -> *mut c_void;
    pub(crate) fn free(ptr: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::callbacks::{cb_create_with_sink, cb_destroy};
    use crate::large_state_fixture::LargePlugin;
    use moose_core::editor::{Editor, PluginContextReadF64};
    use std::sync::atomic::Ordering;

    type TestPlugin = LargePlugin<16>;

    #[test]
    fn au_host_context_routes_state_and_signals_through_host_queue() {
        // SAFETY: `ctx` is a fresh instance used only on this thread; `context` is a cloned handle
        // and `inst` is not used after `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            let context = editor_context::<TestPlugin>(ctx);

            context.automate(0_u32, 0.75);
            assert!((PluginContextReadF64::get_param(&context, 0_u32) - 0.75).abs() < 1e-6);

            context.set_state(vec![1, 2, 3]);
            assert_eq!(context.get_state(), vec![1, 2, 3]);
            assert!(inst.host_queue.pending().contains(HostSignal::MARK_DIRTY));

            context.request_restart();
            context.notify_host(HostNotice::NOTE_NAMES);
            assert!(
                inst.host_queue.pending().contains(
                    HostSignal::MARK_DIRTY | HostSignal::RESTART | HostSignal::NOTE_NAMES
                )
            );
            cb_destroy::<TestPlugin>(ctx);
        }
    }

    #[derive(Default)]
    struct TestEditor {
        open: bool,
        panic_on_close: bool,
    }

    impl Editor for TestEditor {
        fn size(&self) -> (u32, u32) {
            (100, 80)
        }
        fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
            self.open = true;
        }
        fn is_open(&self) -> bool {
            self.open
        }
        fn close(&mut self) {
            assert!(!self.panic_on_close, "editor close panicked");
            self.open = false;
        }
        fn set_size(&mut self, _width: u32, _height: u32) -> bool {
            true
        }
    }

    fn take_view_log() -> Vec<view_ops::Op> {
        view_ops::LOG.with_borrow_mut(std::mem::take)
    }

    /// Logic caches a closed plugin view and re-shows it later without
    /// freeing it. The container must stay retained (and attached) across
    /// close, resizes must skip it while closed, and only destroy may detach
    /// and release it - once. Dropping `gui.view` on close, skipping the
    /// retain, or fitting a closed view each break this sequence.
    #[test]
    fn closed_view_stays_retained_until_destroy_detaches_and_releases_once() {
        use view_ops::Op::{Detach, DetachRelease, Fit, Retain};
        const A: usize = 0x1000;
        const B: usize = 0x2000;
        let _ = take_view_log();
        // SAFETY: `ctx` is a fresh instance used only on this thread and not after `cb_destroy`;
        // the view handles are opaque test values the recording `view_ops` never dereference.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(TestEditor::default()));
            let resize = || {
                inst.pending_resize.stash(200, 150);
                apply_pending_resize::<TestPlugin>(inst);
            };

            assert_eq!(cb_gui_open::<TestPlugin>(ctx, A as *mut _), 1);
            cb_gui_close::<TestPlugin>(ctx);
            assert_eq!(
                inst.gui.enter().view.as_ref().map(RetainedView::addr),
                Some(A),
                "close must keep the retained view"
            );
            resize();
            assert_eq!(take_view_log(), [Retain(A)], "no fit while closed");

            // The host re-shows its cached container: no second retain.
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, A as *mut _), 1);
            resize();
            assert_eq!(take_view_log(), [Fit(A)]);

            // A new container replaces the old one, which can never call back in.
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, B as *mut _), 1);
            assert_eq!(take_view_log(), [Retain(B), DetachRelease(A)]);

            cb_gui_close::<TestPlugin>(ctx);
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(take_view_log(), [Detach(B), DetachRelease(B)]);
        }
    }

    /// A panic in editor code across the C boundary is contained and trips
    /// the instance's `PanicLatch`, so render stays silent until the next
    /// successful reset instead of running on half-mutated state.
    #[test]
    fn editor_panic_at_the_c_boundary_trips_the_panic_latch() {
        let _ = take_view_log();
        // SAFETY: `ctx` is a fresh instance used only on this thread and not after `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(TestEditor {
                open: false,
                panic_on_close: true,
            }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, 0x3000 as *mut _), 1);
            assert!(!inst.panic_latch.is_failed());
            cb_gui_close::<TestPlugin>(ctx);
            assert!(inst.panic_latch.is_failed());
            cb_destroy::<TestPlugin>(ctx);
        }
        let _ = take_view_log();
    }

    /// Every C entry point tolerates a null instance or null out-pointer
    /// instead of dereferencing it.
    #[test]
    fn extern_callbacks_reject_null_instance_and_out_pointers() {
        use crate::callbacks::*;
        use crate::ffi::{AU_OUTPUT_INVALID, AU_PROCESS_INVALID, AuNativeEvent};
        use crate::output_events::*;
        let null = std::ptr::null_mut::<std::ffi::c_void>();
        // SAFETY: Every call passes null for the instance or out-pointer under test, which each
        // callback must reject before dereferencing; `ctx` is a live instance used only here.
        unsafe {
            assert_eq!(cb_gui_open::<TestPlugin>(null, 0x10 as *mut _), 0);
            cb_gui_close::<TestPlugin>(null);
            cb_set_render_mode::<TestPlugin>(null, 2);
            cb_set_active::<TestPlugin>(null, 1);
            cb_reset::<TestPlugin>(null, 48_000.0, 512);
            assert_eq!(cb_param_count::<TestPlugin>(null), 0);
            assert!(cb_param_get_value::<TestPlugin>(null, 0).abs() < f64::EPSILON);
            cb_param_set_value::<TestPlugin>(null, 0, 1.0);
            assert_eq!(cb_legacy_state_key_count::<TestPlugin>(null), 0);
            assert!(cb_legacy_state_key_at::<TestPlugin>(null, 0).is_null());
            assert_eq!(cb_state_load::<TestPlugin>(null, [1_u8].as_ptr(), 1), 0);
            let (mut data, mut len) = (std::ptr::dangling_mut::<u8>(), 7_u32);
            cb_state_save::<TestPlugin>(null, &raw mut data, &raw mut len);
            assert!(data.is_null() && len == 0);
            assert_eq!(cb_output_event_count::<TestPlugin>(null), 0);
            let mut ev = AuNativeEvent::default();
            assert_eq!(
                cb_next_output_event::<TestPlugin>(null, &raw mut ev),
                AU_OUTPUT_INVALID
            );
            assert_eq!(
                cb_commit_output_params::<TestPlugin>(null),
                AU_OUTPUT_INVALID
            );
            cb_finish_output_events::<TestPlugin>(null, 0);
            let status = cb_process_native_v13::<TestPlugin>(
                null,
                std::ptr::null(),
                std::ptr::null_mut(),
                0,
                2,
                0,
                1,
                64,
                std::ptr::null(),
                0,
                0,
                std::ptr::null(),
                0,
                0,
                std::ptr::null(),
            );
            assert_eq!(status, AU_PROCESS_INVALID);

            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            cb_state_save::<TestPlugin>(ctx, std::ptr::null_mut(), std::ptr::null_mut());
            cb_output_event_at::<TestPlugin>(ctx, 0, std::ptr::null_mut());
            cb_output_sysex_at::<TestPlugin>(
                ctx,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            cb_destroy::<TestPlugin>(ctx);
        }
    }

    #[test]
    fn au_editor_timer_starts_on_open_pumps_ticks_and_stops_on_close_with_host_resize() {
        use std::sync::atomic::AtomicUsize;

        struct ResizableTimerEditor {
            open: bool,
            size: (u32, u32),
            ticks: Arc<AtomicUsize>,
        }
        impl Editor for ResizableTimerEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }
            fn min_size(&self) -> (u32, u32) {
                (300, 150)
            }
            fn max_size(&self) -> (u32, u32) {
                (1200, 600)
            }
            fn can_resize(&self) -> bool {
                true
            }
            fn aspect_ratio(&self) -> Option<(u32, u32)> {
                Some((2, 1))
            }
            fn set_size(&mut self, w: u32, h: u32) -> bool {
                self.size = (w, h);
                true
            }
            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open = true;
            }
            fn close(&mut self) {
                self.open = false;
            }
            fn is_open(&self) -> bool {
                self.open
            }
            fn on_timer(&mut self) {
                self.ticks.fetch_add(1, Ordering::SeqCst);
            }
        }

        let ticks = Arc::new(AtomicUsize::new(0));
        // SAFETY: `ctx` is a live instance used only on this thread until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(ResizableTimerEditor {
                open: false,
                size: (400, 200),
                ticks: Arc::clone(&ticks),
            }));

            // Host-initiated resize (backing AU v2 `au_v2_view.m` & AU v3) fits constraints.
            assert_eq!(cb_gui_can_resize::<TestPlugin>(ctx), 1);
            {
                // Re-entrant cb_gui_can_resize while gui cell is held must not panic.
                let _held = inst.gui.enter();
                assert_eq!(cb_gui_can_resize::<TestPlugin>(ctx), 1);
            }
            cb_gui_set_size::<TestPlugin>(ctx, 800, 600);
            let (mut w, mut h) = (0, 0);
            cb_gui_get_size::<TestPlugin>(ctx, &raw mut w, &raw mut h);
            assert_eq!(
                (w, h),
                (800, 400),
                "AU host resize must respect 2:1 aspect ratio"
            );

            // Before open, timer ticks are no-ops.
            gui_tick_editor::<TestPlugin>(ctx);
            assert_eq!(ticks.load(Ordering::SeqCst), 0);

            // Opening starts the editor timer and pumps ticks into `Editor::on_timer`.
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, 0x4000 as *mut _), 1);
            assert!(inst.gui.enter().editor_timer.is_some());
            gui_tick_editor::<TestPlugin>(ctx);
            gui_tick_editor::<TestPlugin>(ctx);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);

            // Closing clears the editor timer and stops pumping.
            cb_gui_close::<TestPlugin>(ctx);
            assert!(inst.gui.enter().editor_timer.is_none());
            gui_tick_editor::<TestPlugin>(ctx);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);

            cb_destroy::<TestPlugin>(ctx);
        }
        let _ = take_view_log();
    }

    #[test]
    fn cb_gui_get_size_peeks_pending_resize_without_swallowing_host_fit_or_sink_resize() {
        use view_ops::Op::{Detach, DetachRelease, Fit, Retain};
        const VIEW: usize = 0x5000;

        struct NonIdempotentResizeEditor {
            open: bool,
            size: (u32, u32),
        }
        impl Editor for NonIdempotentResizeEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }
            fn can_resize(&self) -> bool {
                true
            }
            fn min_size(&self) -> (u32, u32) {
                (200, 100)
            }
            fn max_size(&self) -> (u32, u32) {
                (1600, 800)
            }
            fn aspect_ratio(&self) -> Option<(u32, u32)> {
                Some((2, 1))
            }
            fn set_size(&mut self, w: u32, h: u32) -> bool {
                if self.size == (w, h) {
                    return false;
                }
                self.size = (w, h);
                true
            }
            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open = true;
            }
            fn close(&mut self) {
                self.open = false;
            }
            fn is_open(&self) -> bool {
                self.open
            }
        }

        let _ = take_view_log();

        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(NonIdempotentResizeEditor {
                open: false,
                size: (400, 200),
            }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, VIEW as *mut _), 1);
            assert_eq!(take_view_log(), [Retain(VIEW)]);

            // Request resize from a background thread -> stashes `pending_resize`.
            let context = editor_context::<TestPlugin>(ctx);
            assert!(
                std::thread::spawn(move || context.request_resize(900, 600))
                    .join()
                    .expect("worker resize")
            );
            assert!(inst.pending_resize.peek().is_some());

            // Host queries `cb_gui_get_size` BEFORE `drain_host_queue` runs:
            // must report the aspect-fitted `(900, 450)` AND keep `pending_resize`
            // armed so `drain_host_queue` still calls `fit_view` / `host_sink.request_resize`.
            let (mut w, mut h) = (0u32, 0u32);
            cb_gui_get_size::<TestPlugin>(ctx, &raw mut w, &raw mut h);
            assert_eq!((w, h), (900, 450));
            assert!(
                inst.pending_resize.peek().is_some(),
                "cb_gui_get_size must peek pending_resize, not consume it"
            );

            let main = MainThread::assume();
            drain_host_queue::<TestPlugin>(ctx, &main);
            assert_eq!(inst.pending_resize.peek(), None);
            assert_eq!(
                take_view_log(),
                [Fit(VIEW)],
                "drain_host_queue must still notify host/view after cb_gui_get_size peeked"
            );
            cb_gui_get_size::<TestPlugin>(ctx, &raw mut w, &raw mut h);
            assert_eq!((w, h), (900, 450));

            cb_gui_close::<TestPlugin>(ctx);
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(take_view_log(), [Detach(VIEW), DetachRelease(VIEW)]);
        }
    }

    #[test]
    fn au_v2_hide_preserves_state_allows_resize_and_destroys_cleanly() {
        use std::sync::atomic::AtomicUsize;
        use view_ops::Op::{Detach, DetachRelease, Retain};

        struct StatefulAuEditor {
            open: bool,
            size: (u32, u32),
            vis_log: Arc<std::sync::Mutex<Vec<bool>>>,
            close_count: Arc<AtomicUsize>,
        }

        impl Editor for StatefulAuEditor {
            fn size(&self) -> (u32, u32) {
                self.size
            }

            fn open(&mut self, _: RawWindowHandle, _: PluginContext) {
                self.open = true;
            }

            fn is_open(&self) -> bool {
                self.open
            }

            fn can_resize(&self) -> bool {
                true
            }

            fn set_size(&mut self, w: u32, h: u32) -> bool {
                self.size = (w, h);
                true
            }

            fn set_visible(&mut self, visible: bool) -> bool {
                self.vis_log.lock().unwrap().push(visible);
                true
            }

            fn close(&mut self) {
                self.open = false;
                self.close_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        const VIEW: usize = 0xDEAD_BEEF;
        let _ = take_view_log();

        let vis_log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let close_count = Arc::new(AtomicUsize::new(0));

        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(StatefulAuEditor {
                open: false,
                size: (640, 480),
                vis_log: Arc::clone(&vis_log),
                close_count: Arc::clone(&close_count),
            }));

            assert_eq!(cb_gui_open::<TestPlugin>(ctx, VIEW as *mut _), 1);
            assert_eq!(take_view_log(), [Retain(VIEW)]);

            // Hide via `gui_set_visible(0)` -> preserves editor state, no `close()`.
            assert_eq!(cb_gui_set_visible::<TestPlugin>(ctx, 0), 1);
            assert_eq!(*vis_log.lock().unwrap(), vec![false]);
            assert_eq!(close_count.load(Ordering::SeqCst), 0);

            // Resize while hidden updates size cleanly.
            cb_gui_set_size::<TestPlugin>(ctx, 1024, 768);
            let (mut w, mut h) = (0u32, 0u32);
            cb_gui_get_size::<TestPlugin>(ctx, &raw mut w, &raw mut h);
            assert_eq!((w, h), (1024, 768));

            // Reattach / show via `gui_set_visible(1)` restores visibility without re-open.
            assert_eq!(cb_gui_set_visible::<TestPlugin>(ctx, 1), 1);
            assert_eq!(*vis_log.lock().unwrap(), vec![false, true]);
            assert_eq!(close_count.load(Ordering::SeqCst), 0);

            // Hide again, then destroy instance directly: `finalize_destroy` closes once.
            assert_eq!(cb_gui_set_visible::<TestPlugin>(ctx, 0), 1);
            assert_eq!(close_count.load(Ordering::SeqCst), 0);
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(close_count.load(Ordering::SeqCst), 1);
            assert_eq!(take_view_log(), [Detach(VIEW), DetachRelease(VIEW)]);
        }
    }

    #[test]
    fn au_v2_objc_class_names_are_version_and_hash_suffixed_and_shim_pins_dylib() {
        let (f1, c1) = crate::objc_names::objc_class_names("com.acme.foo-bar", "7.1.0", b"v1");
        let (f2, c2) = crate::objc_names::objc_class_names("com.acme.foo_bar", "7.1.0", b"v1");
        let (f3, c3) = crate::objc_names::objc_class_names("com.acme.foo-bar", "7.2.0", b"v1");
        let (f4, c4) = crate::objc_names::objc_class_names("com.acme.foo-bar", "7.1.0", b"v2");
        let (fd, cd) = crate::objc_names::objc_class_names("", "7.1.0", b"v1");

        // All distinct despite identical sanitized prefix (`com_acme_foo_bar`).
        assert_ne!(f1, f2);
        assert_ne!(c1, c2);
        assert_ne!(f1, f3);
        assert_ne!(c1, c3);
        assert_ne!(f1, f4);
        assert_ne!(c1, c4);
        assert!(f1.contains("_v7_1_0_"));
        assert!(f3.contains("_v7_2_0_"));
        assert!(fd.starts_with("MooseAUCocoaViewProxy_default_v7_1_0_"));
        assert!(cd.starts_with("MooseAuFixedContainer_default_v7_1_0_"));

        for name in [&f1, &c1, &f2, &c2, &f3, &c3, &f4, &c4, &fd, &cd] {
            assert!(
                name.chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_'),
                "invalid ObjC identifier: {name}"
            );
        }

        // Verify `au_v2_view.m` enforces dylib self-pin, hide-vs-close separation, and
        // structured view factory / attach diagnostics for every nil-return gate.
        let view_m = include_str!("../shim/au_v2_view.m");
        assert!(view_m.contains("RTLD_NOLOAD | RTLD_NODELETE"));
        assert!(view_m.contains("viewWillMoveToWindow:"));
        assert!(view_m.contains("gui_set_visible"));
        assert!(view_m.contains("![self isHidden]"));
        for required in [
            "moose_au_diag_view_event",
            "au.view_factory.enter",
            "au.view_factory.context",
            "au.view_factory.callbacks",
            "au.view_factory.no_editor",
            "au.view_factory.size",
            "au.view_factory.container",
            "au.view_factory.gui_open",
            "au.view_factory.ok",
            "au.view.window_attach",
            "au.view.reopen_failed",
        ] {
            assert!(
                view_m.contains(required),
                "au_v2_view.m missing view diagnostic instrumentation: {required}"
            );
        }
    }

    #[test]
    fn default_is_open_editor_never_closes_without_open_and_closes_once_across_double_close_and_destroy()
     {
        use std::sync::atomic::AtomicUsize;

        /// Editor relying on the default `Editor::is_open() -> true`.
        struct DefaultIsOpenEditor {
            open_count: Arc<AtomicUsize>,
            close_count: Arc<AtomicUsize>,
        }

        impl Editor for DefaultIsOpenEditor {
            fn size(&self) -> (u32, u32) {
                (400, 300)
            }

            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open_count.fetch_add(1, Ordering::SeqCst);
            }

            fn close(&mut self) {
                self.close_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        const VIEW_A: usize = 0xAA01;
        const VIEW_B: usize = 0xAA02;

        // 1. Editor created (e.g. `gui_has_editor`) but never opened -> `cb_destroy` calls `close()` 0 times.
        let _ = take_view_log();
        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(DefaultIsOpenEditor {
                open_count: Arc::clone(&opens),
                close_count: Arc::clone(&closes),
            }));
            assert_eq!(cb_gui_has_editor::<TestPlugin>(ctx), 1);
            cb_gui_close::<TestPlugin>(ctx);
            assert_eq!(closes.load(Ordering::SeqCst), 0);
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(closes.load(Ordering::SeqCst), 0);
        }

        // 2. `open -> close -> close -> destroy` calls `close()` exactly once.
        let _ = take_view_log();
        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(DefaultIsOpenEditor {
                open_count: Arc::clone(&opens),
                close_count: Arc::clone(&closes),
            }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, VIEW_A as *mut _), 1);
            assert_eq!(opens.load(Ordering::SeqCst), 1);
            cb_gui_close::<TestPlugin>(ctx);
            cb_gui_close::<TestPlugin>(ctx);
            assert_eq!(closes.load(Ordering::SeqCst), 1);
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(closes.load(Ordering::SeqCst), 1);
        }

        // 3. `open(VIEW_A) -> open(VIEW_B) -> destroy` closes `VIEW_A` before opening `VIEW_B`,
        //    then closes `VIEW_B` once on `destroy`.
        let _ = take_view_log();
        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();
            inst.gui.enter().editor = Some(Box::new(DefaultIsOpenEditor {
                open_count: Arc::clone(&opens),
                close_count: Arc::clone(&closes),
            }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, VIEW_A as *mut _), 1);
            assert_eq!(closes.load(Ordering::SeqCst), 0);
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, VIEW_B as *mut _), 1);
            assert_eq!(opens.load(Ordering::SeqCst), 2);
            assert_eq!(
                closes.load(Ordering::SeqCst),
                1,
                "re-opening on a different container must close the prior editor first"
            );
            cb_destroy::<TestPlugin>(ctx);
            assert_eq!(closes.load(Ordering::SeqCst), 2);
        }
        let _ = take_view_log();
    }

    #[test]
    fn multi_instance_gui_callbacks_attribute_diagnostics_to_originating_session() {
        use moose_core::diagnostics::Milestone;

        struct DiagnosticsTestEditor {
            open: bool,
            panic_on_set_size: bool,
            observed_set_size_instance: Arc<std::sync::atomic::AtomicU64>,
        }
        impl moose_core::editor::Editor for DiagnosticsTestEditor {
            fn size(&self) -> (u32, u32) {
                (400, 300)
            }
            fn open(
                &mut self,
                _parent: moose_core::editor::RawWindowHandle,
                _context: moose_core::editor::PluginContext,
            ) {
                self.open = true;
            }
            fn close(&mut self) {
                self.open = false;
            }
            fn is_open(&self) -> bool {
                self.open
            }
            fn can_resize(&self) -> bool {
                true
            }
            fn set_size(&mut self, _width: u32, _height: u32) -> bool {
                let active_id = moose_core::diagnostics::current_session()
                    .map_or(0, |s| s.snapshot().instance_id);
                self.observed_set_size_instance
                    .store(active_id, Ordering::SeqCst);
                moose_core::diagnostics::record_pacer_mode("au-set-size-a");
                assert!(!self.panic_on_set_size, "instance-a set_size boom");
                true
            }
            fn on_timer(&mut self) {
                moose_core::diagnostics::record_milestone(
                    Milestone::FirstFramePresentOk,
                    "au-tick-a",
                );
            }
        }

        let _ = take_view_log();
        let observed_set_size_instance = Arc::new(std::sync::atomic::AtomicU64::new(0));
        // SAFETY: Both instances are created and destroyed within this single-threaded test.
        unsafe {
            let ctx_a = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            let ctx_b = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx_a.is_null() && !ctx_b.is_null());
            let inst_a = &*ctx_a.cast::<AuInstance<TestPlugin>>();
            let inst_b = &*ctx_b.cast::<AuInstance<TestPlugin>>();

            inst_a.gui.enter().editor = Some(Box::new(DiagnosticsTestEditor {
                open: false,
                panic_on_set_size: true,
                observed_set_size_instance: Arc::clone(&observed_set_size_instance),
            }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx_a, 0x9100 as *mut _), 1);

            // Instance B was created after A, so `PROCESS_ACTIVE_SESSION` points to B.
            // Firing A's timer tick and `cb_gui_set_size` (which panics across the C
            // boundary) must still bind and attribute to A's diagnostics session, never B's.
            gui_tick_editor::<TestPlugin>(ctx_a);
            cb_gui_set_size::<TestPlugin>(ctx_a, 500, 350);

            let snap_a = inst_a.diagnostics.handle().snapshot();
            let snap_b = inst_b.diagnostics.handle().snapshot();
            assert_ne!(snap_a.instance_id, snap_b.instance_id);
            assert_eq!(
                observed_set_size_instance.load(Ordering::SeqCst),
                snap_a.instance_id,
                "cb_gui_set_size must bind instance A's session before invoking editor/catch_unwind"
            );
            assert_eq!(snap_a.pacer_mode, "au-set-size-a");
            assert!(
                snap_b.pacer_mode.is_empty(),
                "instance B must not receive instance A's GUI diagnostics"
            );
            assert_eq!(
                snap_a.last_milestone,
                Milestone::FirstFramePresentOk.as_str()
            );
            assert_ne!(
                snap_b.last_milestone,
                Milestone::FirstFramePresentOk.as_str(),
                "instance B must not receive instance A's timer milestone"
            );

            cb_gui_close::<TestPlugin>(ctx_a);
            cb_destroy::<TestPlugin>(ctx_b);
            cb_destroy::<TestPlugin>(ctx_a);
        }
        let _ = take_view_log();
    }

    #[test]
    fn cb_gui_open_records_structured_breadcrumbs_for_every_stopping_gate_and_success() {
        struct RefusingEditor;
        impl Editor for RefusingEditor {
            fn size(&self) -> (u32, u32) {
                (640, 420)
            }
            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {}
            fn is_open(&self) -> bool {
                false
            }
            fn close(&mut self) {}
        }

        struct OpeningEditor {
            open: bool,
        }
        impl Editor for OpeningEditor {
            fn size(&self) -> (u32, u32) {
                (920, 480)
            }
            fn can_resize(&self) -> bool {
                true
            }
            fn open(&mut self, _parent: RawWindowHandle, _context: PluginContext) {
                self.open = true;
            }
            fn is_open(&self) -> bool {
                self.open
            }
            fn close(&mut self) {
                self.open = false;
            }
        }

        let _ = take_view_log();
        // SAFETY: `ctx` is owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx.is_null());
            let inst = &*ctx.cast::<AuInstance<TestPlugin>>();

            // Gate 1: null parent view.
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, std::ptr::null_mut()), 0);
            assert!(
                inst.diagnostics
                    .handle()
                    .snapshot()
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.gui_open.null_parent"),
                "null parent must record au.gui_open.null_parent breadcrumb"
            );

            // Gate 2: missing editor before open.
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, 0xA001 as *mut _), 0);
            assert!(
                inst.diagnostics
                    .handle()
                    .snapshot()
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.gui_open.no_editor"),
                "missing editor must record au.gui_open.no_editor breadcrumb"
            );

            // Gate 3: editor.open() leaves is_open() == false.
            inst.gui.enter().editor = Some(Box::new(RefusingEditor));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, 0xA002 as *mut _), 0);
            let snap_refused = inst.diagnostics.handle().snapshot();
            assert!(
                snap_refused
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.gui_open.not_open"
                        && b.detail.contains("size=640x420")),
                "failed open must record au.gui_open.not_open with dimensions: {:?}",
                snap_refused.breadcrumbs
            );

            // Gate 4: successful open records enter + ok with dimensions.
            inst.gui.enter().editor = Some(Box::new(OpeningEditor { open: false }));
            assert_eq!(cb_gui_open::<TestPlugin>(ctx, 0xA003 as *mut _), 1);
            let snap_ok = inst.diagnostics.handle().snapshot();
            assert!(
                snap_ok
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.gui_open.enter"
                        && b.detail.contains("size=920x480")
                        && b.detail.contains("can_resize=true")),
                "successful open must record au.gui_open.enter: {:?}",
                snap_ok.breadcrumbs
            );
            assert!(
                snap_ok
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.gui_open.ok"
                        && b.detail.contains("size=920x480")
                        && b.detail.contains("timer_started=")),
                "successful open must record au.gui_open.ok: {:?}",
                snap_ok.breadcrumbs
            );

            cb_gui_close::<TestPlugin>(ctx);
            cb_destroy::<TestPlugin>(ctx);
        }
        let _ = take_view_log();
    }

    #[test]
    fn moose_au_diag_view_event_routes_breadcrumbs_and_nil_errors_privacy_safely() {
        use moose_core::diagnostics::{
            ReportKind, SessionGuard, SessionInfo, flush_diagnostics,
            take_pending_crash_reports_in, with_active_session,
        };
        use std::ffi::CString;

        let tmp = std::env::temp_dir().join(format!("moose-au-view-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create temp dir");

        let plugin_id = "com.example.au.viewdiag";
        let guard = SessionGuard::begin_in(
            &tmp,
            SessionInfo {
                plugin_id: plugin_id.to_owned(),
                plugin_name: "ViewDiag".to_owned(),
                plugin_version: "1.0.0".to_owned(),
                git_sha: "test-sha".to_owned(),
                format: moose_core::HostFormat::Au,
                host_name: "Logic Pro".to_owned(),
            },
        );
        let handle = guard.handle();

        let enter_stage = CString::new("au.view_factory.enter").unwrap();
        let enter_detail = CString::new("preferred=920.0x480.0 main=1").unwrap();
        let fail_stage = CString::new("au.view_factory.size").unwrap();
        let fail_detail =
            CString::new("status=0 preferred=920.0x480.0 fitted=0x0 path=/Users/alice/test")
                .unwrap();

        with_active_session(&handle, || {
            // SAFETY: null stage is ignored; CStrings live through the call.
            unsafe {
                moose_au_diag_view_event(
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                );
                moose_au_diag_view_event(
                    std::ptr::null_mut(),
                    0,
                    enter_stage.as_ptr(),
                    enter_detail.as_ptr(),
                );
                moose_au_diag_view_event(
                    std::ptr::null_mut(),
                    1,
                    fail_stage.as_ptr(),
                    fail_detail.as_ptr(),
                );
            }
        });
        assert!(flush_diagnostics());

        let snap = handle.snapshot();
        assert!(
            snap.breadcrumbs
                .iter()
                .any(|b| b.milestone == "au.view_factory.enter"
                    && b.detail.contains("preferred=920.0x480.0")),
            "factory enter breadcrumb missing: {:?}",
            snap.breadcrumbs
        );

        let reports = take_pending_crash_reports_in(&tmp, plugin_id);
        let err_report = reports
            .iter()
            .find(|p| p.report.kind == ReportKind::Error)
            .expect("nil-return factory failure must emit an error report");
        assert_eq!(
            err_report.report.last_milestone,
            "error:au.view_factory.size"
        );
        let err_crumb = err_report
            .report
            .breadcrumbs
            .iter()
            .find(|b| b.milestone == "error:au.view_factory.size")
            .expect("error breadcrumb");
        assert!(err_crumb.detail.contains("fitted=0x0"));
        assert!(
            !err_crumb.detail.contains("alice"),
            "diagnostic detail must redact user paths: {}",
            err_crumb.detail
        );

        drop(guard);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn moose_au_diag_view_event_routes_strictly_to_ctx_instance_without_tls() {
        use std::ffi::CString;

        let _ = take_view_log();
        let stage_ok = CString::new("au.view_factory.ok").unwrap();
        let detail_a = CString::new("fitted=920x480 window=1").unwrap();
        let stage_stale = CString::new("au.view.window_attach").unwrap();

        // SAFETY: `ctx_a` and `ctx_b` are owned exclusively by this test until `cb_destroy`.
        unsafe {
            let ctx_a = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            let ctx_b = cb_create_with_sink::<TestPlugin>(std::ptr::null());
            assert!(!ctx_a.is_null() && !ctx_b.is_null());
            let inst_a = &*ctx_a.cast::<AuInstance<TestPlugin>>();
            let inst_b = &*ctx_b.cast::<AuInstance<TestPlugin>>();

            // Instance B was created last so PROCESS_ACTIVE_SESSION points to B, and no TLS
            // session is bound. Passing `ctx_a` must attribute strictly to instance A.
            moose_au_diag_view_event(ctx_a, 0, stage_ok.as_ptr(), detail_a.as_ptr());

            assert!(
                inst_a
                    .diagnostics
                    .handle()
                    .snapshot()
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.view_factory.ok"
                        && b.detail.contains("fitted=920x480")),
                "instance A must receive view event attributed to ctx_a"
            );
            assert!(
                !inst_b
                    .diagnostics
                    .handle()
                    .snapshot()
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.view_factory.ok"),
                "instance B must NOT receive view event attributed to ctx_a"
            );

            // After destroying A, a stale `ctx_a` pointer must never fall back to live instance B.
            cb_destroy::<TestPlugin>(ctx_a);
            moose_au_diag_view_event(ctx_a, 0, stage_stale.as_ptr(), detail_a.as_ptr());
            assert!(
                !inst_b
                    .diagnostics
                    .handle()
                    .snapshot()
                    .breadcrumbs
                    .iter()
                    .any(|b| b.milestone == "au.view.window_attach"),
                "stale ctx_a must not leak into unrelated live instance B"
            );

            cb_destroy::<TestPlugin>(ctx_b);
        }
        let _ = take_view_log();
    }
}
