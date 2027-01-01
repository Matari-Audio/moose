//! Streaming state save and load (zero `libc::malloc`/`free` staging copies).

use crate::com;
use crate::instance::Vst3Instance;

use moose_core::export::PluginExport;
use moose_core::host_queue::HostSignal;
use moose_core::state::{self, StateContext};
use moose_core::wrapper::{apply_or_queue_state_with_context, run_extern_callback_with};
use std::sync::atomic::Ordering;

pub(crate) fn apply_host_state_with_context<P: PluginExport>(
    inst: &Vst3Instance<P>,
    deserialized: state::DeserializedState,
    backup: &state::ParamsBackup,
    params_applied: bool,
    context: StateContext,
) -> bool {
    let rollback = state::ParamsRollbackGuard::new(backup, &*inst.params_arc);
    if !params_applied {
        state::apply_params(&*inst.params_arc, &deserialized);
    }
    if let Err(e) = apply_or_queue_state_with_context(
        &inst.plugin,
        &*inst.params_arc,
        &inst.snapshot,
        &inst.pending_state,
        deserialized,
        backup,
        !inst.processing.load(Ordering::Acquire),
        context,
    ) {
        moose_core::log_line!("[moose VST3] state load rejected by load_state: {e}");
        moose_core::diagnostics::record_error("state.load_rejected", &e.to_string());
        return false;
    }
    rollback.commit();
    // Isolate the editor notification: a panic in `state_changed` must not turn
    // an already-accepted load into `false` or skip `PARAM_RESCAN`.
    // `try_enter`, not `enter`: a host can deliver `setState` synchronously
    // from a component-handler callback while an outer GUI callback holds the cell.
    run_extern_callback_with::<P, ()>("vst3", "editor_state_changed", (), || {
        if let Some(mut gui) = inst.gui.try_enter()
            && let Some(ref mut editor) = gui.editor
        {
            editor.state_changed();
        }
    });
    inst.host_queue.signal(HostSignal::PARAM_RESCAN);
    com::flush_host_queue(inst.com_host());
    true
}

impl<P: PluginExport> Vst3Instance<P> {
    pub(crate) fn state_save_stream_impl(&self, write: &mut dyn FnMut(&[u8]) -> i64) -> bool {
        self.state_save_stream_with_context_impl(StateContext::Unknown, write)
    }

    pub(crate) fn state_save_stream_with_context_impl(
        &self,
        context: StateContext,
        write: &mut dyn FnMut(&[u8]) -> i64,
    ) -> bool {
        run_extern_callback_with::<P, bool>("vst3", "save_state_stream", false, || {
            let source = state::SaveSource::Live {
                plugin: &self.plugin,
                snapshot: &self.snapshot,
                pending: &self.pending_state,
                can_own: !self.processing.load(Ordering::Acquire),
                context,
            };
            state::write_host_snapshot::<P>(self.plugin_id_hash, &self.params_arc, &source, write)
        })
    }

    pub(crate) fn state_load_stream_impl(&self, read: &mut dyn FnMut(&mut [u8]) -> i64) -> bool {
        self.state_load_stream_with_context_impl(StateContext::Unknown, read)
    }

    pub(crate) fn state_load_stream_with_context_impl(
        &self,
        context: StateContext,
        read: &mut dyn FnMut(&mut [u8]) -> i64,
    ) -> bool {
        run_extern_callback_with::<P, bool>("vst3", "load_state_stream", false, || {
            let backup = state::ParamsBackup::capture(&*self.params_arc);
            let rollback = state::ParamsRollbackGuard::new(&backup, &*self.params_arc);
            let Some((deserialized, context)) = state::read_and_apply_params_with_context::<P>(
                read,
                self.plugin_id_hash,
                state::PluginFormat::Vst3,
                None,
                &*self.params_arc,
                P::max_host_state_bytes(),
                context,
            ) else {
                return false;
            };
            let ok = apply_host_state_with_context(self, deserialized, &backup, true, context);
            if ok {
                rollback.commit();
            }
            ok
        })
    }

    #[cfg(test)]
    pub(crate) fn save_state_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        assert!(self.state_save_stream_impl(&mut |chunk| {
            out.extend_from_slice(chunk);
            i64::try_from(chunk.len()).unwrap_or(-1)
        }));
        out
    }

    #[cfg(test)]
    pub(crate) fn load_state_bytes(&self, blob: &[u8]) -> bool {
        let mut slice = blob;
        self.state_load_stream_impl(&mut |dst| {
            let take = slice.len().min(dst.len());
            dst[..take].copy_from_slice(&slice[..take]);
            slice = &slice[take..];
            i64::try_from(take).unwrap_or(-1)
        })
    }
}
