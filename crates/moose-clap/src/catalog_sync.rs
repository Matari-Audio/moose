//! Publishing parameter-set changes to the host under the CLAP `params.h`
//! rules.
//!
//! The parameter set wakes the wrapper through a [`CatalogSignal`]; the wake
//! only schedules `request_callback`, and `on_main_thread` runs
//! [`sync_parameters`]. Value and info changes rescan at once. A structure
//! change (a slot bound, freed or retyped) needs the instance inactive:
//! while active it requests a restart and keeps the published list, and
//! `deactivate` then swaps the catalog, clears the removed ids and rescans
//! everything.
//!
//! The catalog has two owners. Main-thread callbacks (`params.count`,
//! `params.get_info`, remote controls) read [`ExposedParams`]; the audio
//! thread reads its own `Arc` in the audio cell. Both are replaced together,
//! only while the instance is inactive, so `process` never sees a catalog
//! change under it and never takes a lock.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use clap_sys::ext::params::{
    CLAP_PARAM_CLEAR_ALL, CLAP_PARAM_RESCAN_ALL, CLAP_PARAM_RESCAN_INFO, CLAP_PARAM_RESCAN_TEXT,
    CLAP_PARAM_RESCAN_VALUES,
};
use moose_core::export::PluginExport;
use moose_core::thread::MainThread;
use moose_params::{CatalogChange, CatalogSignal, ParamCatalog, ParamInfo, Params};

use crate::ClapPluginData;
use crate::remote_controls::refresh_remote_control_pages;
use moose_core::host_queue::HostSignal;

/// The parameter list the host sees: the catalog and the indices of its
/// available entries. One value, so the two can't disagree.
pub(crate) struct ExposedParams {
    catalog: Arc<ParamCatalog>,
    indices: Vec<usize>,
}

impl ExposedParams {
    pub(crate) fn new(catalog: Arc<ParamCatalog>, params: &dyn Params) -> Self {
        let indices = parameter_indices(&catalog, |id| params.parameter_presentation(id));
        Self { catalog, indices }
    }

    pub(crate) fn len(&self) -> usize {
        self.indices.len()
    }

    /// The `(catalog_index, &ParamInfo)` pair at host index `index`.
    ///
    /// `catalog_index` is the parameter's dense slot inside `self.catalog`
    /// (encoded into `clap_param_info::cookie` via `ParamCatalog::cookie_for_index`).
    pub(crate) fn info_with_index(&self, index: u32) -> Option<(usize, &ParamInfo)> {
        let catalog_index = *self.indices.get(usize::try_from(index).ok()?)?;
        Some((catalog_index, &self.catalog[catalog_index]))
    }

    /// Dense catalog index of `id`, if present in the exposed catalog.
    pub(crate) fn index_of(&self, id: u32) -> Option<usize> {
        self.catalog.index_of(id)
    }

    /// The exposed infos in host order.
    pub(crate) fn infos(&self) -> impl Iterator<Item = &ParamInfo> {
        self.indices.iter().map(|&i| &self.catalog[i])
    }
}

pub(crate) fn lock_exposed(exposed: &Mutex<ExposedParams>) -> MutexGuard<'_, ExposedParams> {
    exposed.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Indices of the infos whose presentation is available.
pub(crate) fn parameter_indices(
    infos: &[ParamInfo],
    mut presentation: impl FnMut(u32) -> Option<moose_params::ParameterPresentation>,
) -> Vec<usize> {
    infos
        .iter()
        .enumerate()
        .filter_map(|(index, info)| {
            presentation(info.id)
                .is_none_or(|p| p.available)
                .then_some(index)
        })
        .collect()
}

/// [main-thread, init] Bind the parameter set's change signal. Its wake
/// coalesces into one `request_callback` per `on_main_thread`, on the same
/// flag as presentation refreshes.
pub(crate) fn install_catalog_signal<P: PluginExport>(
    data: &ClapPluginData<P>,
) -> Arc<CatalogSignal> {
    let queue = Arc::clone(&data.host_queue);
    let signal = Arc::new(CatalogSignal::new(move || {
        queue.signal(HostSignal::PRESENTATION);
    }));
    data.params_arc.set_catalog_signal(Arc::downgrade(&signal));
    signal
}

/// [main-thread] Publish what changed in the parameter set since the last
/// call: rescan values and info, and handle a structure change by restart
/// (active) or by swapping the catalog (inactive).
///
/// # Safety
/// `data` belongs to a live instance whose host pointer is valid.
pub(crate) unsafe fn sync_parameters<P: PluginExport>(
    data: &ClapPluginData<P>,
    main: &MainThread,
    rescan_values: bool,
) {
    let changes = data.params_arc.take_catalog_changes();
    // Order and in-place range changes need a fresh catalog and RESCAN_ALL
    // (inactive only), like a structure change, but remove nothing: the
    // `removed` list stays empty, so no `params_clear` follows.
    if changes
        .flags
        .intersects(CatalogChange::STRUCTURE | CatalogChange::ORDER | CatalogChange::RANGE_IN_PLACE)
    {
        data.pending_structure
            .borrow_mut(main)
            .get_or_insert_with(Vec::new)
            .extend(changes.removed);
    }
    let revision = data.params_arc.parameter_presentation_revision();
    let revised = data.presentation_revision.swap(revision, Ordering::Relaxed) != revision;
    let list_dirty = revised
        || data.pending_structure.borrow(main).is_some()
        || data.parameter_restart_pending.load(Ordering::Relaxed);
    // SAFETY: forwarded caller contract.
    let republished = list_dirty && unsafe { publish_list(data, main) };
    if revised && !republished {
        // SAFETY: forwarded caller contract.
        unsafe { refresh_remote_control_pages(data, main) };
    }

    // Group (module) moves are info-only: swap the exposed catalog in place
    // when the list is unchanged and rescan info, active or not.
    let regrouped =
        changes.flags.contains(CatalogChange::GROUPS) && !republished && refresh_groups(data);

    let mut flags = 0;
    if republished {
        flags |= CLAP_PARAM_RESCAN_ALL;
    }
    if rescan_values || changes.flags.contains(CatalogChange::VALUES) {
        flags |= CLAP_PARAM_RESCAN_VALUES;
    }
    if revised || regrouped || changes.flags.contains(CatalogChange::INFO) {
        flags |= CLAP_PARAM_RESCAN_INFO | CLAP_PARAM_RESCAN_TEXT;
    }
    if flags != 0 {
        // SAFETY: `params_rescan` is [main-thread]; RESCAN_ALL is set only
        // after `publish_list` ran inactive.
        unsafe {
            data.host
                .on_main_thread(main)
                .params_rescan(data.host_params, flags);
        }
    }
}

/// Swap in a fresh catalog for a group-only change. Returns whether the
/// swap ran; a changed list is left to the restart path.
fn refresh_groups<P: PluginExport>(data: &ClapPluginData<P>) -> bool {
    let params = data.params_arc.as_ref() as &dyn Params;
    let next = ExposedParams::new(params.param_catalog(), params);
    let mut exposed = lock_exposed(&data.exposed);
    if next.indices != exposed.indices {
        return false;
    }
    *exposed = next;
    true
}

/// Bring the exposed list up to date. Active: request one restart when the
/// list or the structure changed, and keep the published list. Inactive:
/// rebuild (with a fresh catalog after a structure change), clear removed
/// ids, and return `true` when the host must rescan everything.
unsafe fn publish_list<P: PluginExport>(data: &ClapPluginData<P>, main: &MainThread) -> bool {
    let params = data.params_arc.as_ref() as &dyn Params;
    if data.active.load(Ordering::Relaxed) {
        let structure = data.pending_structure.borrow(main).is_some();
        let list_changed = {
            let exposed = lock_exposed(&data.exposed);
            ExposedParams::new(Arc::clone(&exposed.catalog), params).indices != exposed.indices
        };
        if (structure || list_changed)
            && !data.parameter_restart_pending.swap(true, Ordering::Relaxed)
        {
            // SAFETY: `request_restart` is [thread-safe].
            unsafe { data.host.request_restart() };
        }
        return false;
    }

    data.parameter_restart_pending
        .store(false, Ordering::Relaxed);
    let removed = data.pending_structure.borrow_mut(main).take();
    {
        let mut exposed = lock_exposed(&data.exposed);
        let catalog = if removed.is_some() {
            params.param_catalog()
        } else {
            Arc::clone(&exposed.catalog)
        };
        let next = ExposedParams::new(catalog, params);
        if removed.is_none() && next.indices == exposed.indices {
            return false;
        }
        if removed.is_some() {
            // Inactive, on the main thread: no `process` or audio-thread
            // `flush` can hold the audio cell (CLAP: both need an active
            // instance), the same ownership `activate` relies on.
            data.audio.enter().catalog = Arc::clone(&next.catalog);
        }
        #[cfg(feature = "clap-draft")]
        data.gain_reduction_param.store(
            crate::draft_ext::find_gain_reduction_param(&next.catalog, params),
            Ordering::Release,
        );
        *exposed = next;
    }
    // SAFETY: main thread, live instance.
    unsafe { refresh_remote_control_pages(data, main) };
    if let Some(removed) = removed {
        let host = data.host.on_main_thread(main);
        for id in removed {
            // SAFETY: `clear` is [main-thread].
            unsafe { host.params_clear(data.host_params, id, CLAP_PARAM_CLEAR_ALL) };
        }
    }
    true
}
