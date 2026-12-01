//! Widget ids bound to moose parameters: a `Ui` gesture becomes the host's
//! begin/perform/end, and whatever the host did to a parameter is the value
//! the next tree reads.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use moose_core::editor::{ParamModulation, PluginContext};
use moose_core::main_thread::{MenuTarget, ParamIndicationState};
use moose_params::{ParamFlags, ParamInfo, ParamRange, Params};
use morf::input::{Button, Input, PointerInput};
use morf::layout::Id;
use morf::prelude::Point;
use morf::scene::{El, IntoEl};
use morf::{Edit, Ui};

/// Sentinel index for empty slots in [`ParamIndex::Dense`].
const DENSE_INDEX_ABSENT: u32 = u32::MAX;
/// Upper bound on dense direct-index span (256 KiB worst-case only at 16K+ params).
const MAX_DENSE_SPAN: u64 = 65_536;
/// Sentinel bit pattern when `Params::get_normalized` returns `None`.
const MISSING_VALUE_BITS: u64 = u64::MAX - 1;
/// Sentinel bit pattern when a parameter has no active polyphonic modulation.
const NO_POLY_BITS: u64 = u64::MAX - 2;

/// Compact lookup table mapping a parameter's `u32` ID to its dense index in
/// `Bridge::infos`. Uses an O(1) direct array for contiguous/small-span IDs
/// and falls back to a sorted binary-search table for sparse/hashed IDs.
enum ParamIndex {
    Empty,
    Dense { base: u32, slots: Box<[u32]> },
    Sparse(Box<[(u32, u32)]>),
}

impl ParamIndex {
    fn build(infos: &[ParamInfo]) -> Self {
        if infos.is_empty() {
            return Self::Empty;
        }
        let mut min_id = u32::MAX;
        let mut max_id = 0u32;
        for info in infos {
            min_id = min_id.min(info.id);
            max_id = max_id.max(info.id);
        }
        let span = u64::from(max_id) - u64::from(min_id) + 1;
        let max_allowed_span = (infos.len() as u64)
            .saturating_mul(4)
            .clamp(64, MAX_DENSE_SPAN);
        if infos.len() < DENSE_INDEX_ABSENT as usize
            && span <= max_allowed_span
            && let Ok(slot_count) = usize::try_from(span)
        {
            let mut slots = vec![DENSE_INDEX_ABSENT; slot_count].into_boxed_slice();
            for (idx, info) in infos.iter().enumerate() {
                let offset = (info.id - min_id) as usize;
                // Preserve first-match semantics matching `infos.iter().find(...)`.
                if slots[offset] == DENSE_INDEX_ABSENT {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "guarded by infos.len() < u32::MAX above"
                    )]
                    {
                        slots[offset] = idx as u32;
                    }
                }
            }
            Self::Dense {
                base: min_id,
                slots,
            }
        } else {
            let mut pairs: Vec<(u32, u32)> = infos
                .iter()
                .enumerate()
                .map(|(idx, info)| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "parameter count never exceeds u32::MAX"
                    )]
                    (info.id, idx as u32)
                })
                .collect();
            // Stable sort so duplicate IDs keep their lowest info index.
            pairs.sort_by_key(|&(id, _)| id);
            pairs.dedup_by_key(|&mut (id, _)| id);
            Self::Sparse(pairs.into_boxed_slice())
        }
    }

    #[inline]
    fn get(&self, id: u32) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::Dense { base, slots } => {
                let offset = id.checked_sub(*base)? as usize;
                let idx = *slots.get(offset)?;
                (idx != DENSE_INDEX_ABSENT).then_some(idx as usize)
            }
            Self::Sparse(pairs) => pairs
                .binary_search_by_key(&id, |&(k, _)| k)
                .ok()
                .map(|pos| pairs[pos].1 as usize),
        }
    }
}

/// Reusable cached display string for one parameter slot, keyed by
/// `(normalized_value.to_bits(), presentation_revision)`.
#[derive(Clone, Debug, Default)]
struct TextCacheSlot {
    key: Option<(u64, u64)>,
    text: String,
}

fn format_cached_slot<'a, P: Params + ?Sized>(
    params: &P,
    infos: &[ParamInfo],
    idx: usize,
    id: u32,
    val: f64,
    cache: &'a mut Vec<TextCacheSlot>,
) -> &'a str {
    if cache.len() != infos.len() {
        cache.resize_with(infos.len(), TextCacheSlot::default);
    }
    let val_bits = val.to_bits();
    let pres_rev = params.parameter_presentation_revision();
    let slot = &mut cache[idx];
    if slot.key != Some((val_bits, pres_rev)) {
        let range = params.live_param_range(id).unwrap_or(infos[idx].range);
        let plain = range.denormalize(val);
        match params.format_value_by_index(idx, id, plain) {
            Some(formatted) => slot.text = formatted,
            None => slot.text.clear(),
        }
        slot.key = Some((val_bits, pres_rev));
    }
    slot.text.as_str()
}

/// The widget id [`Bridge::bind`] gives parameter `param`: `param/<id>`.
/// Derived, never typed, so the gesture a widget reports is always the one
/// its parameter listens for.
pub fn widget_id(param: impl Into<u32>) -> Id {
    Id::of("param").entity(u64::from(param.into()))
}

/// The editor's side of the plugin: its parameter store, the host's gesture
/// channel while the window is open, and the gestures that channel owes an
/// end to.
pub struct Bridge<P: ?Sized = dyn Params> {
    params: Arc<P>,
    context: Option<PluginContext<P>>,
    infos: Box<[ParamInfo]>,
    param_index: ParamIndex,
    meters: Box<[u32]>,
    /// Open gestures: the id, the value the control holds, and the value
    /// last sent. The control reads its own value back, not the store, so a
    /// host echo cannot jitter a drag, and an incremental drag across a
    /// discrete parameter accumulates between the steps it sends.
    open: Vec<(u32, f64, f64)>,
    held: Vec<u32>,
    /// The ids `bind` saw this build: an open gesture not among them lost
    /// its widget, and nothing else would ever end it.
    bound: Vec<u32>,
    /// Widget-id to parameter-id pairs collected during the current build.
    building_widgets: Vec<(Id, u32)>,
    /// Widget-id to parameter-id pairs from the last finished build, used by
    /// `MorfEditor::param_at` (`IParameterFinder`) to map hit surfaces to params.
    bound_widgets: Vec<(Id, u32)>,
    /// Explicit widget-id to context-menu-target overrides registered during
    /// the current build via [`Self::context_menu_target`].
    building_context_targets: Vec<(Id, MenuTarget)>,
    /// Reusable per-parameter formatted value strings, lazily allocated on
    /// first text query and released on [`Self::close`] / [`Self::detach`].
    text_cache: Mutex<Vec<TextCacheSlot>>,
    /// Per-parameter last observed normalized value bits.
    value_bits: Box<[u64]>,
    /// Per-parameter last observed modulation bits: `[mono, poly_min, poly_max]`.
    mod_bits: Box<[[u64; 3]]>,
    /// Per-parameter monotonic revision counter incremented whenever that
    /// parameter's value, modulation, or presentation changes.
    param_rev: Box<[u64]>,
    /// Bitset marking parameters that changed during the most recent
    /// [`Self::changed`] call (`1` bit per index in `self.infos`).
    dirty_bitset: Box<[u64]>,
    /// Parameter IDs that changed during the most recent [`Self::changed`] call.
    dirty_ids: Vec<u32>,
    /// Last observed meter values as `f32::to_bits()`.
    meter_bits: Box<[u32]>,
    /// Whether the initial snapshot has been seeded by at least one
    /// [`Self::changed`] call since construction or [`Self::attach`].
    snapshot_seeded: bool,
    /// Whether any parameter had non-zero mono or active poly modulation on
    /// the previous scan (keeps modulation tracking active until it clears).
    any_mod_active: bool,
    /// Last observed [`Params::parameter_edit_epoch`].
    seen_edit_epoch: u64,
    /// Last observed [`Params::parameter_presentation_revision`].
    seen_presentation_rev: u64,
    /// Last observed [`PluginContext::param_indication_revision`].
    seen_indication_rev: u64,
    /// Optional host wakeup epoch bumped by `MorfEditor`'s installed host
    /// editor waker so idle ticks with no host wakes short-circuit in O(1).
    host_wake_epoch: Option<Arc<AtomicU64>>,
    /// Last observed value of `host_wake_epoch`.
    seen_host_wake_epoch: Option<u64>,
    #[cfg(test)]
    changed_scan_count: u64,
    /// Parameter hovered during the build currently in progress.
    building_hovered: Option<u32>,
    /// Last hovered parameter reported to [`PluginContext::param_hovered`].
    last_hovered: Option<u32>,
    /// Context menu target triggered by a secondary click during this frame.
    building_context_menu: Option<(MenuTarget, i32, i32)>,
    /// Whether the secondary pointer button was held on the previous frame.
    prev_secondary_down: bool,
    /// The pointer of the input the build in progress answers.
    pub(crate) pointer: PointerInput,
    /// Scene position where the current secondary button press started.
    secondary_press_pos: Option<Point>,
    /// Resolved menu target under the pointer when the secondary press started.
    secondary_press_target: Option<MenuTarget>,
    /// Current scene-to-logical-point zoom factor used to map scene positions
    /// into host logical editor coordinates for context menus.
    zoom: f64,
    #[cfg(target_os = "linux")]
    native_requests: std::sync::Weak<crate::window::Requests>,
}

/// Maximum scene-unit travel for a background secondary click to still open
/// the host's global context menu (avoids triggering on secondary drags).
const CONTEXT_MENU_CLICK_SLOP: f64 = 6.0;

impl<P: Params + ?Sized> Bridge<P> {
    /// Reads the parameter table once; no host until [`Bridge::attach`].
    pub fn new(params: Arc<P>) -> Self {
        let infos = params.param_infos().into_boxed_slice();
        let param_index = ParamIndex::build(&infos);
        let meters = params.meter_ids().into_boxed_slice();
        let n = infos.len();
        let value_bits = vec![u64::MAX; n].into_boxed_slice();
        let mod_bits = vec![[u64::MAX, NO_POLY_BITS, NO_POLY_BITS]; n].into_boxed_slice();
        let param_rev = vec![0u64; n].into_boxed_slice();
        let dirty_bitset = vec![0u64; n.div_ceil(64)].into_boxed_slice();
        let meter_bits = vec![u32::MAX; meters.len()].into_boxed_slice();
        Self {
            params,
            context: None,
            infos,
            param_index,
            meters,
            open: Vec::new(),
            held: Vec::new(),
            bound: Vec::new(),
            building_widgets: Vec::new(),
            bound_widgets: Vec::new(),
            building_context_targets: Vec::new(),
            text_cache: Mutex::new(Vec::new()),
            value_bits,
            mod_bits,
            param_rev,
            dirty_bitset,
            dirty_ids: Vec::new(),
            meter_bits,
            snapshot_seeded: false,
            any_mod_active: false,
            seen_edit_epoch: u64::MAX,
            seen_presentation_rev: u64::MAX,
            seen_indication_rev: u64::MAX,
            host_wake_epoch: None,
            seen_host_wake_epoch: None,
            #[cfg(test)]
            changed_scan_count: 0,
            building_hovered: None,
            last_hovered: None,
            building_context_menu: None,
            prev_secondary_down: false,
            pointer: PointerInput::default(),
            secondary_press_pos: None,
            secondary_press_target: None,
            zoom: 1.0,
            #[cfg(target_os = "linux")]
            native_requests: std::sync::Weak::new(),
        }
    }

    /// The typed store, for everything the bridge does not wrap.
    #[must_use]
    pub fn params(&self) -> &Arc<P> {
        &self.params
    }

    /// The host channel, while the editor is open.
    #[must_use]
    pub fn context(&self) -> Option<&PluginContext<P>> {
        self.context.as_ref()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_native_requests(
        &mut self,
        requests: std::sync::Weak<crate::window::Requests>,
    ) {
        self.native_requests = requests;
    }

    /// Attach a host wakeup epoch bumped whenever the installed host editor
    /// waker fires, allowing [`Self::changed`] to short-circuit in O(1) while
    /// idle without missing host-delivered modulation updates.
    pub(crate) fn set_host_wake_epoch(&mut self, epoch: Option<Arc<AtomicU64>>) {
        self.host_wake_epoch = epoch;
        self.seen_host_wake_epoch = None;
    }

    /// Ask the host (or native Wayland window on Linux) to resize the editor
    /// to `(width, height)` logical points.
    #[must_use]
    pub fn request_resize(&self, width: u32, height: u32) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(requests) = self.native_requests.upgrade()
            && requests.wayland_open()
        {
            requests.resize(width, height);
            return true;
        }
        self.context
            .as_ref()
            .is_some_and(|c| c.request_resize(width, height))
    }

    fn reset_snapshot(&mut self) {
        self.snapshot_seeded = false;
        self.any_mod_active = false;
        self.seen_edit_epoch = u64::MAX;
        self.seen_presentation_rev = u64::MAX;
        self.seen_indication_rev = u64::MAX;
        self.seen_host_wake_epoch = None;
        self.value_bits.fill(u64::MAX);
        self.mod_bits.fill([u64::MAX, NO_POLY_BITS, NO_POLY_BITS]);
        self.meter_bits.fill(u32::MAX);
        self.dirty_bitset.fill(0);
        self.dirty_ids.clear();
    }

    fn clear_transient_state(&mut self) {
        self.open.clear();
        self.open.shrink_to_fit();
        self.held.clear();
        self.held.shrink_to_fit();
        self.bound.clear();
        self.bound.shrink_to_fit();
        self.building_widgets.clear();
        self.building_widgets.shrink_to_fit();
        self.bound_widgets.clear();
        self.bound_widgets.shrink_to_fit();
        self.building_context_targets.clear();
        self.building_context_targets.shrink_to_fit();
        self.dirty_ids.clear();
        self.dirty_ids.shrink_to_fit();
        self.dirty_bitset.fill(0);
        {
            let cache = self
                .text_cache
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.clear();
            cache.shrink_to_fit();
        }
        self.host_wake_epoch = None;
        self.seen_host_wake_epoch = None;
        self.snapshot_seeded = false;
        self.any_mod_active = false;
        self.building_hovered = None;
        self.last_hovered = None;
        self.building_context_menu = None;
        self.prev_secondary_down = false;
        self.secondary_press_pos = None;
        self.secondary_press_target = None;
        self.pointer = PointerInput::default();
        #[cfg(target_os = "linux")]
        {
            self.native_requests = std::sync::Weak::new();
        }
    }

    /// Start talking to a host. Replacing a context ends the gestures the
    /// old one was owed.
    pub fn attach(&mut self, context: PluginContext<P>) {
        self.close();
        self.context = Some(context);
        self.reset_snapshot();
    }

    /// End every open gesture, release transient caches, and let the host go.
    /// Safe to call twice.
    pub fn close(&mut self) {
        if let Some(context) = self.context.take() {
            for (id, ..) in self.open.drain(..) {
                context.end_edit(id);
            }
            if self.last_hovered.take().is_some() {
                context.param_hovered(None);
            }
            context.set_editor_waker(None);
        }
        self.clear_transient_state();
    }

    /// Drop the host without calling host C APIs: for `Drop`, when the host
    /// may have torn its side down already. Still clears the wrapper-internal
    /// Rust editor waker and releases transient caches so dropped editor state
    /// is never retained or signalled.
    pub fn detach(&mut self) {
        if let Some(context) = self.context.take() {
            context.set_editor_waker(None);
        }
        self.clear_transient_state();
    }

    /// End every open gesture but stay attached: a state load replaced the
    /// values they were editing.
    pub fn end_all(&mut self) {
        if let Some(context) = &self.context {
            for (id, ..) in self.open.drain(..) {
                context.end_edit(id);
            }
        }
        self.held.clear();
    }

    /// Look up the parameter id bound to widget surface key `widget` in the
    /// most recently completed build.
    #[must_use]
    pub fn param_for_widget(&self, widget: &str) -> Option<u32> {
        self.bound_widgets
            .iter()
            .rev()
            .find(|(w, _)| w.as_str() == widget)
            .map(|&(_, id)| id)
    }

    #[inline]
    fn index_of(&self, id: u32) -> Option<usize> {
        self.param_index.get(id)
    }

    #[inline]
    fn info(&self, id: u32) -> Option<&ParamInfo> {
        self.index_of(id).map(|idx| &self.infos[idx])
    }

    /// The normalized value the tree should show: the gesture's own while
    /// one is open, the store's otherwise. `0` for an unknown id.
    pub fn value(&self, id: impl Into<u32>) -> f64 {
        let id = id.into();
        self.open
            .iter()
            .find(|(open, ..)| *open == id)
            .map(|&(_, shown, _)| shown)
            .or_else(|| self.params.get_normalized(id))
            .unwrap_or(0.0)
    }

    /// The value as the plugin formats it, unit included. Cached per parameter
    /// keyed by `(value.to_bits(), presentation_revision)` so repeated calls
    /// for unchanged values skip formatting.
    ///
    /// For zero-allocation steady-frame readouts, prefer [`Self::text_str`] or
    /// [`Self::text_into`].
    pub fn text(&self, id: impl Into<u32>) -> String {
        let id = id.into();
        let Some(idx) = self.index_of(id) else {
            return String::new();
        };
        let val = self.value(id);
        let mut cache = self
            .text_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        format_cached_slot(&*self.params, &self.infos, idx, id, val, &mut cache).to_owned()
    }

    /// Zero-allocation cached readout of the formatted parameter value, unit
    /// included. Steady frames whose value and presentation revision have not
    /// moved borrow the cached slot directly with zero heap allocations.
    /// Returns `""` for unknown parameter IDs.
    #[must_use]
    pub fn text_str(&mut self, id: impl Into<u32>) -> &str {
        let id = id.into();
        let Some(idx) = self.index_of(id) else {
            return "";
        };
        let val = self.value(id);
        let cache = self
            .text_cache
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        format_cached_slot(&*self.params, &self.infos, idx, id, val, cache)
    }

    /// Copy the cached formatted value for `id` into caller-owned `out`
    /// (clearing `out` first). Reuses `out`'s allocation so steady frames
    /// allocate zero bytes. Clears `out` for unknown parameter IDs.
    pub fn text_into(&self, id: impl Into<u32>, out: &mut String) {
        out.clear();
        let id = id.into();
        let Some(idx) = self.index_of(id) else {
            return;
        };
        let val = self.value(id);
        let mut cache = self
            .text_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let text = format_cached_slot(&*self.params, &self.infos, idx, id, val, &mut cache);
        out.push_str(text);
    }

    /// Monotonic per-parameter revision counter incremented by [`Self::changed`]
    /// whenever `id`'s value, modulation, or presentation changes. Returns `0`
    /// for unknown parameter IDs or before the first [`Self::changed`] seed.
    ///
    /// Plugin UIs can pass `bridge.param_rev(id)` as a `Ui::memo` key to
    /// rebuild only the controls whose parameter actually moved.
    #[must_use]
    pub fn param_rev(&self, id: impl Into<u32>) -> u64 {
        self.index_of(id.into())
            .map_or(0, |idx| self.param_rev[idx])
    }

    /// Parameter IDs that changed during the most recent [`Self::changed`] call.
    /// Empty when nothing changed on the latest tick.
    #[must_use]
    pub fn changed_params(&self) -> &[u32] {
        &self.dirty_ids
    }

    /// O(1) bitset check for whether `id` changed during the most recent
    /// [`Self::changed`] call.
    #[must_use]
    pub fn is_param_dirty(&self, id: impl Into<u32>) -> bool {
        self.index_of(id.into())
            .is_some_and(|idx| (self.dirty_bitset[idx / 64] & (1u64 << (idx % 64))) != 0)
    }

    #[cfg(test)]
    pub(crate) fn transient_cache_capacities(&self) -> (usize, usize) {
        let text_cap = self
            .text_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .capacity();
        (self.bound_widgets.capacity(), text_cap)
    }

    /// A meter the audio thread published, `0` while closed.
    pub fn meter(&self, id: impl Into<u32>) -> f32 {
        self.context.as_ref().map_or(0.0, |c| c.get_meter(id))
    }

    /// Current host indication state (automation state/colour and mapped
    /// controller metadata) for parameter `id` (`clap.param-indication/4`).
    #[must_use]
    pub fn indication(&self, id: impl Into<u32>) -> ParamIndicationState {
        let id = id.into();
        self.context
            .as_ref()
            .map_or_else(ParamIndicationState::default, |c| c.param_indication(id))
    }

    /// Live monophonic modulation offset of `id` in plain units (`0.0` when
    /// unmodulated or unknown). Reads the parameter store directly, falling
    /// back to the attached host context if reported there.
    #[must_use]
    pub fn modulation(&self, id: impl Into<u32>) -> f64 {
        let id = id.into();
        let store_mod = self.params.get_modulation(id);
        if store_mod != 0.0 {
            return store_mod;
        }
        self.context
            .as_ref()
            .map_or(0.0, |c| c.param_modulation(id).mono)
    }

    /// Combined live modulation state (mono offset plus optional polyphonic
    /// min/max envelope, in plain units) for parameter `id`.
    #[must_use]
    pub fn modulation_state(&self, id: impl Into<u32>) -> ParamModulation {
        let id = id.into();
        let store_mod = self.params.get_modulation(id);
        let host_mod = self.context.as_ref().map(|c| c.param_modulation(id));
        ParamModulation {
            mono: if store_mod == 0.0 {
                host_mod.map_or(0.0, |m| m.mono)
            } else {
                store_mod
            },
            poly_range: host_mod.and_then(|m| m.poly_range),
        }
    }

    /// Effective normalized value (`0.0..=1.0`) of `id` with its live mono
    /// modulation offset applied. Equal to [`Self::value`] when unmodulated.
    #[must_use]
    pub fn modulated_value(&self, id: impl Into<u32>) -> f64 {
        let id = id.into();
        let base = self.value(id);
        let offset = self.modulation(id);
        if offset == 0.0 || !offset.is_finite() {
            return base;
        }
        let Some(info) = self.info(id) else {
            return base;
        };
        let plain = info.range.denormalize(base) + offset;
        let norm = info.range.normalize(plain);
        if norm.is_finite() {
            norm.clamp(0.0, 1.0)
        } else {
            base
        }
    }

    /// Signed normalized modulation delta (`modulated_value - value`) for
    /// rendering modulation rings or arcs around a control.
    #[must_use]
    pub fn modulation_normalized(&self, id: impl Into<u32>) -> f64 {
        let id = id.into();
        self.modulated_value(id) - self.value(id)
    }

    /// The pointer of the input the build in progress answers: newer than
    /// [`Ui::pointer`], the one the last frame laid out, so a drag can
    /// follow it in this frame rather than the next.
    #[must_use]
    pub fn pointer(&self) -> PointerInput {
        self.pointer
    }

    /// Set the scene-to-logical zoom factor used to translate pointer
    /// coordinates into host logical editor points for context menus.
    pub fn set_zoom(&mut self, zoom: f64) {
        if zoom.is_finite() && zoom > 0.0 {
            self.zoom = zoom;
        }
    }

    /// Register an explicit host context-menu `target` for `widget` during this
    /// build. Secondary-click resolution runs synchronously in
    /// [`Self::finish_frame`] on the mouse-up frame so custom background or
    /// non-parameter surfaces fire deterministically in 0 Hz idle mode with no
    /// double-dispatch.
    pub fn context_menu_target(&mut self, widget: &Id, target: MenuTarget) {
        self.building_context_targets.push((widget.clone(), target));
    }

    /// Whether any parameter, modulation offset, host indication, or meter
    /// moved since the last call. The window polls this on wake to decide
    /// whether a frame has anything to draw.
    ///
    /// Short-circuits in O(1) when parameter edit epoch, presentation revision,
    /// host indication revision, active modulation, and meters have not moved.
    /// When a parameter does move, only the changed parameters advance their
    /// [`Self::param_rev`] and appear in [`Self::changed_params`].
    pub fn changed(&mut self) -> bool {
        if !self.dirty_ids.is_empty() {
            self.dirty_ids.clear();
            self.dirty_bitset.fill(0);
        }

        let indication_rev = self
            .context
            .as_ref()
            .map_or(0, PluginContext::param_indication_revision);
        let presentation_rev = self.params.parameter_presentation_revision();
        let edit_epoch = self.params.parameter_edit_epoch();
        let host_wake_epoch = self
            .host_wake_epoch
            .as_ref()
            .map(|epoch| epoch.load(Ordering::Acquire));

        let seeding = !self.snapshot_seeded;
        let mut changed = false;

        if !self.meters.is_empty() {
            for (i, &id) in self.meters.iter().enumerate() {
                let now = self
                    .context
                    .as_ref()
                    .map_or(0u32, |c| c.get_meter(id).to_bits());
                if seeding || self.meter_bits[i] != now {
                    self.meter_bits[i] = now;
                    changed = true;
                }
            }
        }

        let indication_changed = seeding || self.seen_indication_rev != indication_rev;
        if indication_changed {
            self.seen_indication_rev = indication_rev;
            changed = true;
        }

        let presentation_changed = seeding || self.seen_presentation_rev != presentation_rev;
        if presentation_changed {
            self.seen_presentation_rev = presentation_rev;
            changed = true;
        }

        let values_may_have_changed =
            seeding || self.seen_edit_epoch != edit_epoch || presentation_changed;
        let host_woke = match (host_wake_epoch, self.seen_host_wake_epoch) {
            (Some(now), Some(prev)) => now != prev,
            (Some(_), None) => true,
            (None, _) => false,
        };
        let mods_may_have_changed = seeding
            || self.any_mod_active
            || host_woke
            || (self.context.is_some() && self.host_wake_epoch.is_none());

        if !values_may_have_changed && !mods_may_have_changed {
            return changed;
        }

        #[cfg(test)]
        {
            self.changed_scan_count += 1;
        }
        self.seen_edit_epoch = edit_epoch;
        self.seen_host_wake_epoch = host_wake_epoch;
        self.snapshot_seeded = true;

        let mut any_mod_now = if mods_may_have_changed {
            false
        } else {
            self.any_mod_active
        };

        for (idx, info) in self.infos.iter().enumerate() {
            let mut dirty = presentation_changed;

            if values_may_have_changed {
                let val_bits = self
                    .params
                    .get_normalized(info.id)
                    .map_or(MISSING_VALUE_BITS, f64::to_bits);
                if seeding || self.value_bits[idx] != val_bits {
                    self.value_bits[idx] = val_bits;
                    dirty = true;
                }
            }

            if mods_may_have_changed {
                let mod_state = self.modulation_state(info.id);
                let mono_bits = mod_state.mono.to_bits();
                let (poly_min_bits, poly_max_bits) = match mod_state.poly_range {
                    Some((lo, hi)) => (lo.to_bits(), hi.to_bits()),
                    None => (NO_POLY_BITS, NO_POLY_BITS),
                };
                if mod_state.mono != 0.0 || mod_state.poly_range.is_some() {
                    any_mod_now = true;
                }
                let next_mod = [mono_bits, poly_min_bits, poly_max_bits];
                if seeding || self.mod_bits[idx] != next_mod {
                    self.mod_bits[idx] = next_mod;
                    dirty = true;
                }
            }

            if dirty {
                let word = idx / 64;
                let bit = 1u64 << (idx % 64);
                self.dirty_bitset[word] |= bit;
                self.param_rev[idx] = self.param_rev[idx].wrapping_add(1);
                self.dirty_ids.push(info.id);
                changed = true;
            }
        }

        self.any_mod_active = any_mod_now;
        changed
    }

    /// Build the widget bound to parameter `param`: `control` gets the
    /// widget id ([`widget_id`]) and the normalized value to draw and edit,
    /// and whatever it leaves there goes to the host inside the gesture
    /// `Ui` reported for that id. It returns anything that becomes an `El`:
    /// a widget's whole `Response`, or a tree of its own.
    ///
    /// ```ignore
    /// let gain = bridge.bind(ui, P::Gain, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
    /// ```
    ///
    /// A drag is `Begin` .. values .. `End`. A change with no gesture open --
    /// a key step, an accessibility action -- is wrapped in its own
    /// begin/set/end, and the atomic `Begin`/`End` pair `Ui` reports for it
    /// a frame later is dropped. Read-only and unknown parameters draw but
    /// never reach the host. A gesture whose parameter no `bind` of a build
    /// names -- its control dropped out of the tree -- ends with that build.
    ///
    /// One parameter bound twice (a knob and a value field) needs two widget
    /// ids: give the second one its own with [`Bridge::bind_as`].
    pub fn bind<R: IntoEl>(
        &mut self,
        ui: &mut Ui,
        param: impl Into<u32>,
        control: impl FnOnce(&mut Ui, Id, &mut f64) -> R,
    ) -> El {
        let id = param.into();
        self.bind_as(ui, id, widget_id(id), control)
    }

    /// [`Bridge::bind`] under the widget id `widget` instead of
    /// [`widget_id`]`(param)`, for a second control on the same parameter:
    /// two widgets under one id are a duplicate key, and the tree stops
    /// resolving. Gestures still bracket by parameter, whichever control
    /// made them.
    ///
    /// ```ignore
    /// let knob = bridge.bind(ui, P::Gain, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
    /// let field = widget_id(P::Gain).field("value");
    /// let entry = bridge.bind_as(ui, P::Gain, field, |ui, id, v| number(ui, id, v));
    /// ```
    pub fn bind_as<R: IntoEl>(
        &mut self,
        ui: &mut Ui,
        param: impl Into<u32>,
        widget: Id,
        control: impl FnOnce(&mut Ui, Id, &mut f64) -> R,
    ) -> El {
        let id = param.into();
        self.bound.push(id);
        let (known, range) = match self.info(id) {
            Some(info) => (
                true,
                (!info.flags.contains(ParamFlags::READONLY)).then_some(info.range),
            ),
            None => (false, None),
        };
        if known {
            self.building_widgets.push((widget.clone(), id));
            if ui.get(&widget).hovered {
                self.building_hovered = Some(id);
            }
        }
        let before = self.value(id);
        let mut value = before;
        let Some(range) = range else {
            return control(ui, widget, &mut value).into_el();
        };
        // At most a cancel's End, an End and a Begin reach one id per frame.
        let mut edges = [None; 4];
        for (slot, edit) in edges.iter_mut().zip(ui.edits_for(&widget)) {
            *slot = Some(edit);
        }
        let atomic = edges == [Some(Edit::Begin), Some(Edit::End), None, None] && !self.is_open(id);
        let last = |e| edges.iter().rposition(|x| *x == Some(e));
        // An End after the last Begin closes the gesture after this frame's
        // value, so the value lands inside it.
        let trailing = match (last(Edit::End), last(Edit::Begin)) {
            (Some(end), Some(begin)) if end > begin => Some(end),
            (Some(end), None) => Some(end),
            _ => None,
        };
        if !atomic {
            for (i, edge) in edges.iter().enumerate() {
                match edge {
                    Some(Edit::Begin) => self.begin(id),
                    Some(Edit::End) if Some(i) != trailing => self.end(id),
                    _ => {}
                }
            }
        }
        let el = control(ui, widget, &mut value).into_el();
        if value.to_bits() != before.to_bits() && value.is_finite() {
            if self.is_open(id) {
                self.set(id, range, value);
            } else if quantize(range, value).to_bits() != quantize(range, before).to_bits() {
                // ponytail: a key step smaller than a discrete parameter's
                // step is dropped here; widgets step by a hundredth of the
                // range, so stepping a 1..8 switch needs its own step size.
                self.begin(id);
                self.set(id, range, value);
                self.end(id);
            }
        }
        if !atomic && trailing.is_some() {
            self.end(id);
        }
        el
    }

    /// [`Bridge::bind`] for a switch: `control` edits a `bool`, sent as
    /// normalized 0 or 1.
    ///
    /// ```ignore
    /// let bypass = bridge.bind_bool(ui, P::Bypass, |ui, id, on| toggle(ui, id, "Bypass", on));
    /// ```
    pub fn bind_bool<R: IntoEl>(
        &mut self,
        ui: &mut Ui,
        param: impl Into<u32>,
        control: impl FnOnce(&mut Ui, Id, &mut bool) -> R,
    ) -> El {
        self.bind(ui, param, |ui, id, v| {
            let mut on = *v >= 0.5;
            let el = control(ui, id, &mut on).into_el();
            *v = f64::from(u8::from(on));
            el
        })
    }

    /// Keep a wheel or other pointer-free gesture open while it is rolling.
    /// Releasing a hold does not end a gesture opened by a pointer control.
    pub fn hold(&mut self, param: impl Into<u32>, rolling: bool) {
        let id = param.into();
        if rolling {
            if !self.is_open(id)
                && self
                    .info(id)
                    .is_some_and(|info| !info.flags.contains(ParamFlags::READONLY))
            {
                self.begin(id);
                if self.is_open(id) {
                    self.held.push(id);
                }
            }
        } else if self.held.contains(&id) {
            self.end(id);
        }
    }

    /// Send a canvas or plot drag in the parameter's plain units.
    /// Call on each build during the drag; an unbound build ends it.
    pub fn drag_gesture(&mut self, param: impl Into<u32>, plain: f64) {
        let id = param.into();
        self.bound.push(id);
        let Some(range) = self
            .info(id)
            .filter(|info| !info.flags.contains(ParamFlags::READONLY))
            .map(|info| info.range)
        else {
            return;
        };
        if plain.is_finite() {
            self.begin(id);
            self.set(id, range, range.normalize(plain));
        }
    }

    /// Resolve which [`MenuTarget`] is topmost at scene position `pos`,
    /// preferring explicit [`Self::context_menu_target`] registrations and
    /// bound parameter controls over [`MenuTarget::Global`].
    fn resolve_context_target(&self, ui: &Ui, pos: Point) -> MenuTarget {
        let Some(scene) = ui.scene() else {
            return MenuTarget::Global;
        };
        for surface in scene.surfaces().rev() {
            if surface.disabled {
                continue;
            }
            if let Some(clip) = surface.clip
                && (pos.x < clip.x0 || pos.x > clip.x1 || pos.y < clip.y0 || pos.y > clip.y1)
            {
                continue;
            }
            let local = surface.local(pos);
            if local.x < 0.0
                || local.y < 0.0
                || local.x > surface.frame.size.width
                || local.y > surface.frame.size.height
            {
                continue;
            }
            let mut key = Some(surface.key.as_str());
            while let Some(k) = key {
                if let Some(&(_, target)) = self
                    .building_context_targets
                    .iter()
                    .rev()
                    .find(|(w, _)| w.as_str() == k)
                {
                    return target;
                }
                if let Some(&(_, id)) = self
                    .building_widgets
                    .iter()
                    .rev()
                    .find(|(w, _)| w.as_str() == k)
                {
                    return MenuTarget::Param(id);
                }
                key = scene.surface(k).and_then(|n| n.parent.as_deref());
            }
        }
        MenuTarget::Global
    }

    /// After a build with full frame input: detects secondary-button clicks
    /// synchronously on the release frame across bound parameter controls,
    /// explicit [`Self::context_menu_target`] surfaces, and background space
    /// (`MenuTarget::Global`), then runs [`Self::end_unbound`] to close
    /// orphaned gestures and flush hover / context-menu notifications.
    pub fn finish_frame(&mut self, ui: &Ui, input: &Input) {
        let secondary_down = input.pointer.buttons.contains(Button::Secondary);
        let pos = input.pointer.pos.or_else(|| ui.pointer().pos);
        if secondary_down && !self.prev_secondary_down {
            self.secondary_press_pos = pos;
            self.secondary_press_target = pos.map(|p| self.resolve_context_target(ui, p));
        } else if !secondary_down && self.prev_secondary_down {
            let press_pos = self.secondary_press_pos.take();
            let press_target = self.secondary_press_target.take();
            if self.building_context_menu.is_none()
                && let Some(pos) = pos
            {
                let within_slop = press_pos.is_none_or(|start| {
                    let dx = pos.x - start.x;
                    let dy = pos.y - start.y;
                    (dx * dx + dy * dy) <= CONTEXT_MENU_CLICK_SLOP * CONTEXT_MENU_CLICK_SLOP
                });
                let release_target = self.resolve_context_target(ui, pos);
                if within_slop && press_target.is_none_or(|t| t == release_target) {
                    let (x, y) = logical_pointer(Some(pos), self.zoom);
                    self.building_context_menu = Some((release_target, x, y));
                }
            }
        }
        self.prev_secondary_down = secondary_down;
        self.end_unbound();
    }

    /// After a build: end the gestures no `bind` in it named, and flush any
    /// parameter hover transitions or right-click context menu requests.
    /// `MorfEditor` calls [`Self::finish_frame`]; a host that drives the bridge
    /// itself calls this (or `finish_frame`) after every build.
    pub fn end_unbound(&mut self) {
        while let Some(&(id, ..)) = self.open.iter().find(|(id, ..)| !self.bound.contains(id)) {
            self.end(id);
        }
        self.bound.clear();
        std::mem::swap(&mut self.bound_widgets, &mut self.building_widgets);
        self.building_widgets.clear();
        self.building_context_targets.clear();

        let next_hovered = self.building_hovered.take();
        if next_hovered != self.last_hovered {
            self.last_hovered = next_hovered;
            if let Some(context) = &self.context {
                context.param_hovered(next_hovered);
            }
        }
        if let Some((target, x, y)) = self.building_context_menu.take()
            && let Some(context) = &self.context
        {
            let _ = context.context_menu(target, x, y);
        }
    }

    fn is_open(&self, id: u32) -> bool {
        self.open.iter().any(|(open, ..)| *open == id)
    }

    fn begin(&mut self, id: u32) {
        let Some(context) = &self.context else {
            return;
        };
        if !self.is_open(id) {
            let value = self.params.get_normalized(id).unwrap_or(0.0);
            context.begin_edit(id);
            self.open.push((id, value, value));
        }
    }

    fn set(&mut self, id: u32, range: ParamRange, value: f64) {
        let (Some(context), Some((_, shown, sent))) = (
            &self.context,
            self.open.iter_mut().find(|(open, ..)| *open == id),
        ) else {
            return;
        };
        *shown = value.clamp(0.0, 1.0);
        let value = quantize(range, *shown);
        if sent.to_bits() != value.to_bits() {
            *sent = value;
            context.set_param(id, value);
        }
    }

    fn end(&mut self, id: u32) {
        self.held.retain(|held| *held != id);
        if let (Some(context), Some(i)) = (
            &self.context,
            self.open.iter().position(|(open, ..)| *open == id),
        ) {
            self.open.swap_remove(i);
            context.end_edit(id);
        }
    }
}

/// Moose's declared range quantizes: a discrete parameter snaps.
fn quantize(range: ParamRange, normalized: f64) -> f64 {
    range.normalize(range.denormalize(normalized.clamp(0.0, 1.0)))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "editor coordinates are bounded logical window points"
)]
fn logical_pointer(pos: Option<Point>, zoom: f64) -> (i32, i32) {
    let Some(pos) = pos else {
        return (0, 0);
    };
    let z = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    ((pos.x * z).round() as i32, (pos.y * z).round() as i32)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use moose_core::editor::{EditorBridge, EditorFeedback, HostContext, PluginContext};
    use moose_core::events::TransportInfo;
    use moose_core::main_thread::{
        AutomationState, HostColor, HostMapping, MenuTarget, ParamIndication,
    };
    use moose_params::{DynamicParams, Params, SlotDef, SlotRange};
    use morf::input::{Button, Buttons, Input, PointerInput};
    use morf::prelude::*;

    use super::*;

    struct MockHost {
        params: Arc<DynamicParams<2>>,
        feedback: Arc<EditorFeedback>,
        hovered: Mutex<Vec<Option<u32>>>,
        menus: Mutex<Vec<(MenuTarget, i32, i32)>>,
    }

    impl MockHost {
        fn new(params: Arc<DynamicParams<2>>) -> Arc<Self> {
            let ids = params.param_infos().into_iter().map(|i| i.id);
            Arc::new(Self {
                params,
                feedback: Arc::new(EditorFeedback::new(ids)),
                hovered: Mutex::new(Vec::new()),
                menus: Mutex::new(Vec::new()),
            })
        }
    }

    impl EditorBridge for MockHost {
        fn begin_edit(&self, _id: u32) {}
        fn set_param(&self, id: u32, normalized: f64) {
            self.params.set_normalized(id, normalized);
        }
        fn end_edit(&self, _id: u32) {}
        fn request_resize(&self, _w: u32, _h: u32) -> bool {
            true
        }
        fn get_param(&self, id: u32) -> f64 {
            self.params.get_normalized(id).unwrap_or(0.0)
        }
        fn get_param_plain(&self, id: u32) -> f64 {
            self.params.get_plain(id).unwrap_or(0.0)
        }
        fn format_param(&self, _id: u32) -> String {
            String::new()
        }
        fn get_meter(&self, _id: u32) -> f32 {
            0.0
        }
        fn get_state(&self) -> Vec<u8> {
            Vec::new()
        }
        fn set_state(&self, _data: Vec<u8>) {}
        fn transport(&self) -> Option<TransportInfo> {
            None
        }
    }

    impl HostContext for MockHost {
        fn param_hovered(&self, id: Option<u32>) {
            self.hovered.lock().unwrap().push(id);
        }

        fn context_menu(&self, target: MenuTarget, x: i32, y: i32) -> bool {
            self.menus.lock().unwrap().push((target, x, y));
            true
        }

        fn param_indication(&self, id: u32) -> ParamIndicationState {
            self.feedback.indication(id)
        }

        fn param_indication_revision(&self) -> u64 {
            self.feedback.indication_revision()
        }

        fn param_modulation(&self, id: u32) -> ParamModulation {
            self.feedback.modulation(id, self.params.get_modulation(id))
        }

        fn set_editor_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
            self.feedback.set_waker(waker);
        }
    }

    fn make_params() -> Arc<DynamicParams<2>> {
        let params = Arc::new(DynamicParams::<2>::new());
        let s0 = params.slot(0).unwrap();
        let s1 = params.slot(1).unwrap();
        params.edit(|e| {
            e.bind(
                s0,
                SlotDef::new(
                    "Gain",
                    SlotRange::Linear {
                        min: 0.0,
                        max: 10.0,
                    },
                )
                .with_default(5.0),
            );
            e.bind(
                s1,
                SlotDef::new("Mix", SlotRange::Linear { min: 0.0, max: 1.0 }).with_default(0.25),
            );
        });
        params
    }

    fn pointer_at(x: f64, y: f64, secondary: bool) -> Input {
        let mut buttons = Buttons::default();
        if secondary {
            buttons = buttons.set(Button::Secondary, true);
        }
        Input::from(PointerInput {
            pos: Some(Point::new(x, y)),
            buttons,
            ..PointerInput::default()
        })
    }

    #[test]
    fn indication_and_modulation_propagate_and_trigger_changed() {
        let params = make_params();
        let host = MockHost::new(Arc::clone(&params));
        let mut bridge = Bridge::new(Arc::clone(&params));
        let ctx = PluginContext::from_host(
            Arc::clone(&host) as Arc<dyn HostContext>,
            Arc::clone(&params),
        );
        bridge.attach(ctx);

        // First `changed()` seeds the snapshot.
        assert!(bridge.changed());
        assert!(!bridge.changed(), "settled snapshot reports unchanged");

        // Host automation indication + mapping propagation.
        let red = HostColor {
            r: 255,
            g: 32,
            b: 32,
            a: 255,
        };
        assert!(host.feedback.set_indication(
            0,
            &ParamIndication::Automation {
                state: AutomationState::Recording,
                color: Some(red),
            }
        ));
        assert!(bridge.changed(), "indication change marks bridge dirty");
        assert!(!bridge.changed());

        assert!(host.feedback.set_indication(
            0,
            &ParamIndication::Mapping(Some(HostMapping {
                color: Some(red),
                label: "Macro 1".into(),
                description: "Host Macro".into(),
            }))
        ));
        let ind = bridge.indication(0u32);
        assert_eq!(ind.automation, AutomationState::Recording);
        assert_eq!(ind.automation_color, Some(red));
        assert_eq!(
            ind.mapping.as_ref().map(|m| m.label.as_str()),
            Some("Macro 1")
        );
        assert!(bridge.changed());
        assert!(!bridge.changed());

        // Mono modulation offset (+2.5 on 0..10 range => +0.25 normalized).
        params.set_modulation(0, 2.5);
        assert!((bridge.modulation(0u32) - 2.5).abs() < 1e-9);
        assert!((bridge.value(0u32) - 0.5).abs() < 1e-9);
        assert!((bridge.modulated_value(0u32) - 0.75).abs() < 1e-9);
        assert!((bridge.modulation_normalized(0u32) - 0.25).abs() < 1e-9);
        assert!(bridge.changed(), "mono modulation marks bridge dirty");
        assert!(!bridge.changed());

        // Polyphonic modulation range summary.
        host.feedback.record_poly_mod(0, -1.0);
        host.feedback.record_poly_mod(0, 3.0);
        let mod_state = bridge.modulation_state(0u32);
        assert_eq!(mod_state.poly_range, Some((-1.0, 3.0)));
        assert!(bridge.changed(), "poly modulation marks bridge dirty");
        assert!(!bridge.changed());
    }

    #[test]
    fn coalesced_host_waker_fires_once_until_rearmed() {
        let params = make_params();
        let host = MockHost::new(Arc::clone(&params));
        let wakes = Arc::new(AtomicUsize::new(0));
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        host.feedback.set_waker(Some(Arc::new({
            let wakes = Arc::clone(&wakes);
            let armed = Arc::clone(&armed);
            move || {
                if !armed.swap(true, Ordering::AcqRel) {
                    wakes.fetch_add(1, Ordering::Relaxed);
                }
            }
        })));

        host.feedback.set_indication(
            0,
            &ParamIndication::Automation {
                state: AutomationState::Playing,
                color: None,
            },
        );
        host.feedback.set_indication(
            1,
            &ParamIndication::Automation {
                state: AutomationState::Recording,
                color: None,
            },
        );
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            1,
            "burst coalesces to one wake"
        );

        // Simulating a frame tick re-arms the coalescer.
        armed.store(false, Ordering::Release);
        host.feedback.wake_editor();
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn hover_transitions_and_right_click_context_menus_dispatch_cleanly() {
        let params = make_params();
        let host = MockHost::new(Arc::clone(&params));
        let mut bridge = Bridge::new(Arc::clone(&params));
        let ctx = PluginContext::from_host(
            Arc::clone(&host) as Arc<dyn HostContext>,
            Arc::clone(&params),
        );
        bridge.attach(ctx);

        let mut ui = Ui::default();
        let run_frame = |ui: &mut Ui, bridge: &mut Bridge<DynamicParams<2>>, input: Input| {
            let root = col![
                bridge.bind(ui, 0u32, |_ui, id, _v| block(40.0, 40.0)
                    .fill(Role::Raised)
                    .id(id)),
                block(40.0, 40.0).fill(Role::Surface).id("bg"),
            ]
            .w(100.0)
            .h(100.0);
            bridge.finish_frame(ui, &input);
            ui.frame(root, Some(Size::new(100.0, 100.0)), input, 0.016)
                .unwrap();
        };

        // Frame 1: seed geometry with pointer outside.
        run_frame(&mut ui, &mut bridge, pointer_at(90.0, 90.0, false));
        assert!(host.hovered.lock().unwrap().is_empty());

        // Frame 2 + 3: hover param 0 (centered at x=30..70, y=0..40 inside 100x100 col).
        run_frame(&mut ui, &mut bridge, pointer_at(50.0, 15.0, false));
        run_frame(&mut ui, &mut bridge, pointer_at(50.0, 15.0, false));
        assert_eq!(*host.hovered.lock().unwrap(), vec![Some(0)]);

        // Frame 4: staying on param 0 does NOT emit duplicate hover events.
        run_frame(&mut ui, &mut bridge, pointer_at(52.0, 18.0, false));
        assert_eq!(*host.hovered.lock().unwrap(), vec![Some(0)]);

        // Right-click on param 0: fires synchronously on the release frame
        // (critical for 0 Hz idle mode where no follow-up frame is pumped).
        run_frame(&mut ui, &mut bridge, pointer_at(52.0, 18.0, true));
        run_frame(&mut ui, &mut bridge, pointer_at(52.0, 18.0, false));
        assert_eq!(
            *host.menus.lock().unwrap(),
            vec![(MenuTarget::Param(0), 52, 18)]
        );

        // Move off param 0 to background => hover transitions to None.
        run_frame(&mut ui, &mut bridge, pointer_at(80.0, 80.0, false));
        run_frame(&mut ui, &mut bridge, pointer_at(80.0, 80.0, false));
        assert_eq!(*host.hovered.lock().unwrap(), vec![Some(0), None]);

        // Right-click on background => MenuTarget::Global.
        run_frame(&mut ui, &mut bridge, pointer_at(80.0, 80.0, true));
        run_frame(&mut ui, &mut bridge, pointer_at(80.0, 80.0, false));
        assert_eq!(
            *host.menus.lock().unwrap(),
            vec![(MenuTarget::Param(0), 52, 18), (MenuTarget::Global, 80, 80)]
        );
    }

    #[test]
    fn context_menu_target_fires_once_on_release_frame_and_detach_clears_waker() {
        let params = make_params();
        let host = MockHost::new(Arc::clone(&params));
        let mut bridge = Bridge::new(Arc::clone(&params));
        let ctx = PluginContext::from_host(
            Arc::clone(&host) as Arc<dyn HostContext>,
            Arc::clone(&params),
        );
        ctx.set_editor_waker(Some(Arc::new(|| {})));
        assert!(host.feedback.has_waker());
        bridge.attach(ctx);

        let mut ui = Ui::default();
        let bg_id = Id::of("custom_bg");
        let run_frame = |ui: &mut Ui, bridge: &mut Bridge<DynamicParams<2>>, input: Input| {
            bridge.context_menu_target(&bg_id, MenuTarget::Param(1));
            let root = col![
                bridge.bind(ui, 0u32, |_ui, id, _v| block(40.0, 40.0)
                    .fill(Role::Raised)
                    .id(id)),
                block(40.0, 40.0).fill(Role::Surface).id(bg_id.clone()),
            ]
            .w(100.0)
            .h(100.0);
            bridge.finish_frame(ui, &input);
            ui.frame(root, Some(Size::new(100.0, 100.0)), input, 0.016)
                .unwrap();
        };

        // Frame 1: seed geometry.
        run_frame(&mut ui, &mut bridge, pointer_at(90.0, 90.0, false));

        // Right-click on custom_bg (centered at x=30..70, y=40..80):
        // must fire ONCE on the release frame with MenuTarget::Param(1),
        // never double-firing with MenuTarget::Global.
        run_frame(&mut ui, &mut bridge, pointer_at(50.0, 55.0, true));
        run_frame(&mut ui, &mut bridge, pointer_at(50.0, 55.0, false));
        assert_eq!(
            *host.menus.lock().unwrap(),
            vec![(MenuTarget::Param(1), 50, 55)]
        );

        // Detach must still clear the wrapper-internal Rust waker.
        bridge.detach();
        assert!(!host.feedback.has_waker());
    }

    #[test]
    fn modulated_value_handles_overflowing_modulation_offset_without_nan() {
        let params = Arc::new(DynamicParams::<1>::new());
        let s0 = params.slot(0).unwrap();
        params.edit(|e| {
            e.bind(
                s0,
                SlotDef::new(
                    "Freq",
                    SlotRange::Log {
                        min: 20.0,
                        max: 20_000.0,
                    },
                )
                .with_default(1_000.0),
            );
        });
        let bridge = Bridge::new(Arc::clone(&params));
        let base = bridge.value(0u32);
        // Huge negative offset drives `plain` below zero; log-normalization
        // yields NaN which previously survived `.clamp(0.0, 1.0)`.
        params.set_modulation(0, -f64::MAX);
        let modulated = bridge.modulated_value(0u32);
        assert!(modulated.is_finite(), "modulated_value must never be NaN");
        assert!((0.0..=1.0).contains(&modulated));
        assert!((modulated - base).abs() <= f64::EPSILON || modulated == 0.0);
    }

    #[test]
    fn param_index_and_bridge_info_match_linear_scan_for_arbitrary_ids() {
        use moose::prelude::{BoolParam, FloatParam, IntParam, Params as DeriveParams};

        #[derive(DeriveParams)]
        struct SparseParams {
            #[param(id = 0, name = "Zero", range = "linear(0, 1)", default = 0.25)]
            zero: FloatParam,
            #[param(id = 7, name = "Seven", range = "discrete(1, 8)", default = 3)]
            seven: IntParam,
            #[param(id = 1_000_000, name = "Million", default = false)]
            million: BoolParam,
            #[param(
                id = 0x711c_9dc5,
                name = "Hashed",
                range = "linear(-12, 12)",
                default = 0.0
            )]
            hashed: FloatParam,
            #[param(
                id = 2_147_483_646,
                name = "NearMax",
                range = "linear(0, 100)",
                default = 50.0
            )]
            near_max: FloatParam,
        }

        #[derive(DeriveParams)]
        struct OffsetDenseParams {
            #[param(id = 5000, name = "A", range = "linear(0, 1)", default = 0.1)]
            a: FloatParam,
            #[param(id = 5001, name = "B", range = "linear(0, 1)", default = 0.2)]
            b: FloatParam,
            #[param(id = 5010, name = "C", range = "linear(0, 1)", default = 0.3)]
            c: FloatParam,
        }

        let sparse = Arc::new(SparseParams::default());
        let bridge = Bridge::new(Arc::clone(&sparse));
        assert!(matches!(bridge.param_index, ParamIndex::Sparse(_)));

        let infos = sparse.param_infos();
        let probe_ids = [
            0u32,
            1,
            7,
            8,
            999_999,
            1_000_000,
            1_000_001,
            0x711c_9dc5,
            2_147_483_646,
            u32::MAX,
        ];
        for id in probe_ids {
            let expected = infos.iter().find(|i| i.id == id).map(|i| i.name);
            let actual = bridge.info(id).map(|i| i.name);
            assert_eq!(actual, expected, "sparse lookup parity failed for id={id}");
        }

        // Offset-contiguous IDs use O(1) dense lookup with identical parity.
        let dense = Arc::new(OffsetDenseParams::default());
        let dense_bridge = Bridge::new(Arc::clone(&dense));
        assert!(matches!(
            dense_bridge.param_index,
            ParamIndex::Dense { base: 5000, .. }
        ));
        for id in [0u32, 4999, 5000, 5001, 5002, 5010, 5011, u32::MAX] {
            let expected = dense
                .param_infos()
                .into_iter()
                .find(|i| i.id == id)
                .map(|i| i.name);
            let actual = dense_bridge.info(id).map(|i| i.name);
            assert_eq!(actual, expected, "dense lookup parity failed for id={id}");
        }
    }

    struct MockHost256 {
        params: Arc<DynamicParams<256>>,
        feedback: Arc<EditorFeedback>,
    }

    impl EditorBridge for MockHost256 {
        fn begin_edit(&self, _id: u32) {}
        fn set_param(&self, id: u32, normalized: f64) {
            self.params.set_normalized(id, normalized);
        }
        fn end_edit(&self, _id: u32) {}
        fn request_resize(&self, _w: u32, _h: u32) -> bool {
            false
        }
        fn get_param(&self, id: u32) -> f64 {
            self.params.get_normalized(id).unwrap_or(0.0)
        }
        fn get_param_plain(&self, id: u32) -> f64 {
            self.params.get_plain(id).unwrap_or(0.0)
        }
        fn format_param(&self, _id: u32) -> String {
            String::new()
        }
        fn get_meter(&self, _id: u32) -> f32 {
            0.0
        }
        fn get_state(&self) -> Vec<u8> {
            Vec::new()
        }
        fn set_state(&self, _data: Vec<u8>) {}
        fn transport(&self) -> Option<TransportInfo> {
            None
        }
    }

    impl HostContext for MockHost256 {
        fn param_indication(&self, id: u32) -> ParamIndicationState {
            self.feedback.indication(id)
        }
        fn param_indication_revision(&self) -> u64 {
            self.feedback.indication_revision()
        }
        fn param_modulation(&self, id: u32) -> ParamModulation {
            self.feedback.modulation(id, self.params.get_modulation(id))
        }
        fn set_editor_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
            self.feedback.set_waker(waker);
        }
    }

    #[test]
    fn changed_short_circuits_idle_and_tracks_single_dirty_param_in_256_param_plugin() {
        let params = Arc::new(DynamicParams::<256>::new());
        params.edit(|e| {
            for i in 0..256 {
                let slot = params.slot(i).unwrap();
                e.bind(
                    slot,
                    SlotDef::new(
                        format!("P{i}"),
                        SlotRange::Linear {
                            min: 0.0,
                            max: 100.0,
                        },
                    )
                    .with_default(50.0),
                );
            }
        });

        let mut bridge = Bridge::new(Arc::clone(&params));
        assert!(matches!(
            bridge.param_index,
            ParamIndex::Dense { base: 0, .. }
        ));

        // Before first seed, all param revisions start at 0.
        for id in 0u32..256 {
            assert_eq!(bridge.param_rev(id), 0);
            assert!(!bridge.is_param_dirty(id));
        }

        // First call seeds all 256 parameters.
        assert!(bridge.changed());
        assert_eq!(bridge.changed_scan_count, 1);
        assert_eq!(bridge.changed_params().len(), 256);
        for id in 0u32..256 {
            assert_eq!(bridge.param_rev(id), 1);
            assert!(bridge.is_param_dirty(id));
        }

        // Second idle call MUST short-circuit in O(1) without scanning params.
        assert!(!bridge.changed());
        assert_eq!(
            bridge.changed_scan_count, 1,
            "idle Bridge::changed() must short-circuit in O(1)"
        );
        assert_eq!(bridge.changed_params(), &[] as &[u32]);
        for id in 0u32..256 {
            assert!(!bridge.is_param_dirty(id));
            assert_eq!(bridge.param_rev(id), 1);
        }

        // Move exactly 1 parameter out of 256.
        let moved_id = 137u32;
        params.set_normalized(moved_id, 0.875);
        assert!(bridge.changed());
        assert_eq!(bridge.changed_scan_count, 2);
        assert_eq!(bridge.changed_params(), &[moved_id]);
        assert!(bridge.is_param_dirty(moved_id));
        assert_eq!(bridge.param_rev(moved_id), 2);
        for id in 0u32..256 {
            if id != moved_id {
                assert!(
                    !bridge.is_param_dirty(id),
                    "untouched param {id} must not be marked dirty"
                );
                assert_eq!(
                    bridge.param_rev(id),
                    1,
                    "untouched param {id} must keep identical param_rev"
                );
            }
        }

        // Next idle call returns to O(1) short-circuit and preserves monotonic param_rev.
        assert!(!bridge.changed());
        assert_eq!(bridge.changed_scan_count, 2);
        assert_eq!(bridge.changed_params(), &[] as &[u32]);
        assert_eq!(bridge.param_rev(moved_id), 2);
        assert_eq!(bridge.param_rev(0u32), 1);
        assert_eq!(bridge.param_rev(255u32), 1);
        assert_eq!(bridge.param_rev(9999u32), 0);

        // With an attached host context + host waker epoch, idle ticks also short-circuit
        // in O(1), while a host modulation wake updates only the modulated parameter and
        // returns to O(1) once modulation clears.
        let host = Arc::new(MockHost256 {
            params: Arc::clone(&params),
            feedback: Arc::new(EditorFeedback::new(0u32..256)),
        });
        let ctx = PluginContext::from_host(
            Arc::clone(&host) as Arc<dyn HostContext>,
            Arc::clone(&params),
        );
        let wake_epoch = Arc::new(AtomicU64::new(0));
        let wake_clone = Arc::clone(&wake_epoch);
        ctx.set_editor_waker(Some(Arc::new(move || {
            wake_clone.fetch_add(1, Ordering::Release);
        })));
        bridge.attach(ctx);
        bridge.set_host_wake_epoch(Some(Arc::clone(&wake_epoch)));

        // Re-seed after attach; param_rev stays monotonic across re-attach.
        assert!(bridge.changed());
        let scans_after_seed = bridge.changed_scan_count;
        let rev_42_before = bridge.param_rev(42u32);
        let rev_43_before = bridge.param_rev(43u32);
        assert!(rev_42_before >= 2);

        // Idle with host attached + waker wired => O(1) short-circuit!
        assert!(!bridge.changed());
        assert_eq!(bridge.changed_scan_count, scans_after_seed);

        // Host delivers mono modulation + wakes editor.
        params.set_modulation(42, 5.0);
        host.feedback.wake_editor();
        assert!(bridge.changed());
        assert_eq!(bridge.changed_params(), &[42]);
        assert_eq!(bridge.param_rev(42u32), rev_42_before + 1);
        assert_eq!(bridge.param_rev(43u32), rev_43_before);

        // Clear modulation => detected while active, then returns to O(1) idle.
        params.clear_modulations();
        assert!(bridge.changed());
        assert_eq!(bridge.changed_params(), &[42]);
        let scans_after_clear = bridge.changed_scan_count;
        assert!(!bridge.changed());
        assert_eq!(bridge.changed_scan_count, scans_after_clear);
    }

    #[test]
    fn text_cache_reuses_slots_and_invalidates_on_value_and_presentation_changes() {
        let params = make_params();
        let mut bridge = Bridge::new(Arc::clone(&params));

        // First query populates cache slot 0.
        let first = bridge.text_str(0u32).to_owned();
        assert_ne!(first, "");
        let cached_ptr = bridge.text_str(0u32).as_ptr();
        let cached_len = bridge.text_str(0u32).len();

        // Repeated steady-frame calls return the exact same cached buffer pointer (0 alloc).
        let second_slice = bridge.text_str(0u32);
        assert_eq!(second_slice, first);
        assert_eq!(second_slice.as_ptr(), cached_ptr);
        assert_eq!(second_slice.len(), cached_len);

        // Backward-compatible `text()` and zero-alloc `text_into()` agree with cache.
        assert_eq!(bridge.text(0u32), first);
        let mut scratch = String::with_capacity(64);
        let scratch_ptr = scratch.as_ptr();
        bridge.text_into(0u32, &mut scratch);
        assert_eq!(scratch, first);
        assert_eq!(scratch.as_ptr(), scratch_ptr);

        // Unknown ID yields empty string and clears `text_into` output.
        assert_eq!(bridge.text_str(999u32), "");
        assert_eq!(bridge.text(999u32), "");
        bridge.text_into(999u32, &mut scratch);
        assert_eq!(scratch, "");

        // Value change invalidates the cached slot.
        params.set_normalized(0, 0.8);
        let after_value = bridge.text_str(0u32).to_owned();
        assert_ne!(after_value, first);
        assert_eq!(bridge.text(0u32), after_value);

        // Presentation change invalidates the cached slot even when normalized value is unchanged.
        let s0 = params.slot(0).unwrap();
        let norm_before = params.get_normalized(0).unwrap();
        params.edit(|e| {
            e.bind(
                s0,
                SlotDef::new(
                    "Drive",
                    SlotRange::Linear {
                        min: 0.0,
                        max: 100.0,
                    },
                )
                .with_default(norm_before * 100.0),
            );
        });
        assert_eq!(
            params.get_normalized(0).unwrap().to_bits(),
            norm_before.to_bits(),
            "normalized bits stayed identical across presentation rebind"
        );
        let after_pres = bridge.text_str(0u32).to_owned();
        assert_ne!(after_pres, after_value);
        assert!(
            after_pres.contains("80"),
            "expected updated range readout after presentation change, got {after_pres:?}"
        );
        assert_eq!(bridge.text(0u32), after_pres);

        // `close()` drops and shrinks the cached text buffers; subsequent queries repopulate.
        bridge.close();
        assert_eq!(bridge.text_cache.get_mut().unwrap().capacity(), 0);
        assert_eq!(bridge.text_str(0u32), after_pres);
    }
}
