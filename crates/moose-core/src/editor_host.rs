//! The part of the editor's host bridge every plugin format shares.
//!
//! A format wrapper has its own way to send gestures, values and resizes to
//! the host. Everything an editor *reads* comes from the instance's shared
//! slots, the same way in every format. [`InstanceView`] holds those slots;
//! a wrapper implements [`FormatHost`] and gets [`EditorBridge`] from it.

use std::sync::Arc;

use moose_params::Params;

use crate::editor::EditorBridge;
use crate::events::TransportInfo;
use crate::meters::MeterStore;
use crate::snapshot::SnapshotSlot;
use crate::state::{DeserializedState, StateLoadQueue};
use crate::transport::TransportSlot;
use crate::wrapper::custom_state_view;

/// Shared handles to the instance state an editor reads. Never touches the
/// plugin itself, so every method is safe from any thread.
pub struct InstanceView<Pm> {
    pub params: Arc<Pm>,
    meters: Arc<MeterStore>,
    snapshot: Arc<SnapshotSlot>,
    pending_state: Arc<StateLoadQueue>,
    transport: Arc<TransportSlot>,
}

impl<Pm: Params> InstanceView<Pm> {
    #[must_use]
    pub fn new(
        params: &Arc<Pm>,
        meters: &Arc<MeterStore>,
        snapshot: &Arc<SnapshotSlot>,
        pending_state: &Arc<StateLoadQueue>,
        transport: &Arc<TransportSlot>,
    ) -> Self {
        Self {
            params: Arc::clone(params),
            meters: Arc::clone(meters),
            snapshot: Arc::clone(snapshot),
            pending_state: Arc::clone(pending_state),
            transport: Arc::clone(transport),
        }
    }

    /// Bind an undo capture to this view's state handoff, including any
    /// rollback still owed before reading the parameter store.
    #[must_use]
    pub fn staged_save<'a, P: crate::export::PluginExport<Params = Pm>>(
        &'a self,
        extra: &'a [u8],
    ) -> crate::state::SaveSource<'a, P> {
        crate::state::SaveSource::Staged {
            extra,
            pending: &self.pending_state,
        }
    }

    /// Queue raw custom-state bytes (what `save_state()` emits) for the
    /// thread that owns the plugin. Never applied here: this can run on the
    /// editor's own thread.
    pub fn queue_state(&self, data: Vec<u8>) {
        self.pending_state.force_push(DeserializedState {
            extra: Some(data),
            ..Default::default()
        });
    }
}

/// A format wrapper's editor host: the calls that differ per format. See
/// [`EditorBridge`] for what each one must do.
pub trait FormatHost: Send + Sync {
    type Params: Params;

    fn view(&self) -> &InstanceView<Self::Params>;
    fn begin_edit(&self, id: u32);
    fn set_param(&self, id: u32, normalized: f64);
    fn end_edit(&self, id: u32);
    /// `w` and `h` are never zero.
    fn request_resize(&self, w: u32, h: u32) -> bool;
    fn set_state(&self, data: Vec<u8>) {
        self.view().queue_state(data);
    }
}

impl<H: FormatHost> EditorBridge for H {
    fn begin_edit(&self, id: u32) {
        FormatHost::begin_edit(self, id);
    }

    fn set_param(&self, id: u32, normalized: f64) {
        FormatHost::set_param(self, id, normalized);
    }

    fn end_edit(&self, id: u32) {
        FormatHost::end_edit(self, id);
    }

    fn request_resize(&self, w: u32, h: u32) -> bool {
        w != 0 && h != 0 && FormatHost::request_resize(self, w, h)
    }

    fn get_param(&self, id: u32) -> f64 {
        self.view().params.get_normalized(id).unwrap_or(0.0)
    }

    fn get_param_plain(&self, id: u32) -> f64 {
        self.view().params.get_plain(id).unwrap_or(0.0)
    }

    fn format_param(&self, id: u32) -> String {
        let plain = self.get_param_plain(id);
        self.view()
            .params
            .format_value(id, plain)
            .unwrap_or_else(|| format!("{plain:.1}"))
    }

    fn get_meter(&self, id: u32) -> f32 {
        self.view().meters.read(id)
    }

    fn get_state(&self) -> Vec<u8> {
        // A load still queued for the audio thread wins over the snapshot.
        custom_state_view(&self.view().snapshot, &self.view().pending_state)
    }

    fn set_state(&self, data: Vec<u8>) {
        FormatHost::set_state(self, data);
    }

    fn transport(&self) -> Option<TransportInfo> {
        self.view().transport.read()
    }
}
