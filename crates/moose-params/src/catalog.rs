//! Immutable metadata and ID lookup shared by format adapters, and the
//! change notices a runtime parameter set sends them.
use crate::ParamInfo;
use std::collections::HashMap;
use std::ops::Deref;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, OnceLock};

/// Wakes a wrapper after a parameter-set change. Its wake must only
/// schedule a host main-thread callback (CLAP `request_callback`, the VST3
/// UI-thread wake); the callback then calls
/// [`crate::Params::take_catalog_changes`].
pub type CatalogSignal = crate::PersistChangeSignal;

bitflags::bitflags! {
    /// What changed in a parameter set since the wrapper last asked.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CatalogChange: u8 {
        /// Values changed outside host automation (CLAP `RESCAN_VALUES`,
        /// VST3 `kParamValuesChanged`).
        const VALUES = 0b0000_0001;
        /// Names, visibility or display text changed (CLAP `RESCAN_INFO |
        /// RESCAN_TEXT`, VST3 `kParamTitlesChanged`).
        const INFO = 0b0000_0010;
        /// Parameters appeared, disappeared or were destructively retyped
        /// (CLAP restart + `RESCAN_ALL`, VST3 `kReloadComponent`).
        const STRUCTURE = 0b0000_0100;
        /// Group or module path changed for existing parameter IDs without
        /// removing or retyping them (non-destructive).
        const GROUPS = 0b0000_1000;
        /// Display/enumeration order changed for existing parameter IDs
        /// without removing or retyping them (non-destructive).
        const ORDER = 0b0001_0000;
        /// Bounds or `Choice` labels were resized in-place for existing
        /// parameter IDs without removing or retyping them (non-destructive;
        /// never populates [`CatalogChanges::removed`]).
        const RANGE_IN_PLACE = 0b0010_0000;
    }
}

/// The changes taken from a parameter set in one main-thread callback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct CatalogChanges {
    pub flags: CatalogChange,
    /// Host ids that were removed or retyped. CLAP clears their automation
    /// and modulation (`params.clear(id, CLAP_PARAM_CLEAR_ALL)`).
    pub removed: Vec<u32>,
}

impl CatalogChanges {
    /// Fold `other` into `self`.
    pub fn merge(&mut self, other: Self) {
        self.flags |= other.flags;
        self.removed.extend(other.removed);
    }
}

/// Why a parameter catalog could not be built.
///
/// Runtime catalogs (dynamic slot pools, projected views, string IDs read
/// back from a host or a file) go through [`ParamCatalog::try_new`] /
/// [`ParamCatalog::try_with_string_ids`] so a bad table is an error the
/// wrapper can report, never a panic inside a host callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    /// Two descriptors share one numeric host ID.
    DuplicateId {
        id: u32,
        first: &'static str,
        second: &'static str,
    },
    /// Two numeric IDs claim the same stable string ID.
    DuplicateStringId {
        string_id: String,
        first: u32,
        second: u32,
    },
    /// One numeric ID was given two different stable string IDs.
    ConflictingStringIds {
        id: u32,
        first: String,
        second: String,
    },
    /// A string ID names a numeric ID that has no descriptor (the string-ID
    /// list and the descriptor list disagree).
    UnknownId { id: u32, string_id: String },
    /// A string ID exceeds the OAST v2 wire limit (`u16::MAX` UTF-8 bytes).
    StringIdTooLong { id: u32, len: usize },
}

impl std::fmt::Display for CatalogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateId { id, first, second } => {
                write!(f, "duplicate parameter ID {id}: '{first}' and '{second}'")
            }
            Self::DuplicateStringId {
                string_id,
                first,
                second,
            } => write!(
                f,
                "duplicate parameter string ID '{string_id}': IDs {first} and {second}"
            ),
            Self::ConflictingStringIds { id, first, second } => write!(
                f,
                "parameter ID {id} has two string IDs: '{first}' and '{second}'"
            ),
            Self::UnknownId { id, string_id } => write!(
                f,
                "string ID '{string_id}' names parameter ID {id}, which has no descriptor"
            ),
            Self::StringIdTooLong { id, len } => write!(
                f,
                "parameter ID {id} string ID is {len} bytes, exceeding the {} byte limit",
                u16::MAX
            ),
        }
    }
}

impl std::error::Error for CatalogError {}

/// Declaration-order metadata plus indexed numeric-ID and stable-string-ID
/// lookup. Construct off audio; lookups neither allocate nor walk unrelated
/// descriptors.
///
/// String IDs are a side map: they never change or derive the numeric host
/// IDs, which stay exactly as declared so saved host automation keeps
/// resolving.
pub struct ParamCatalog {
    infos: Box<[ParamInfo]>,
    indices: HashMap<u32, usize>,
    string_ids: Box<[Option<String>]>,
    by_string: HashMap<String, usize>,
}

impl ParamCatalog {
    /// Build an immutable parameter catalog from a table known to be valid
    /// (the derive checks declared IDs at compile time).
    ///
    /// # Panics
    /// Panics if two descriptors have the same parameter ID. Use
    /// [`Self::try_new`] for tables assembled at runtime.
    #[must_use]
    pub fn new(infos: Vec<ParamInfo>) -> Self {
        Self::try_new(infos).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Fallible [`Self::new`].
    ///
    /// # Errors
    /// [`CatalogError::DuplicateId`] if two descriptors share an ID.
    pub fn try_new(infos: Vec<ParamInfo>) -> Result<Self, CatalogError> {
        Self::try_with_string_ids(infos, Vec::new())
    }

    /// Build an immutable parameter catalog with stable string IDs attached
    /// to numeric host IDs, from a table known to be valid.
    ///
    /// # Panics
    /// Panics on any [`CatalogError`]. Use [`Self::try_with_string_ids`]
    /// for runtime or dynamic catalogs.
    #[must_use]
    pub fn with_string_ids(infos: Vec<ParamInfo>, string_ids: Vec<(u32, String)>) -> Self {
        Self::try_with_string_ids(infos, string_ids).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Build a catalog with stable string IDs, rejecting a bad table instead
    /// of panicking. Empty string IDs are ignored; repeating an identical
    /// `(id, string_id)` pair is allowed.
    ///
    /// # Errors
    /// Returns the first [`CatalogError`] found: a duplicate numeric ID, a
    /// string ID claimed by two numeric IDs, a numeric ID given two string
    /// IDs, or a string ID naming an ID with no descriptor.
    pub fn try_with_string_ids(
        infos: Vec<ParamInfo>,
        string_ids_in: Vec<(u32, String)>,
    ) -> Result<Self, CatalogError> {
        Self::build(infos, string_ids_in, true)
    }

    /// Build a catalog that never fails: on a duplicate numeric ID the first
    /// descriptor keeps the ID lookup, and a conflicting or orphan string ID
    /// is dropped (the first claim wins). [`crate::Params::param_catalog`]
    /// falls back to this so a malformed runtime table degrades string-ID
    /// lookup instead of panicking a host.
    #[must_use]
    pub fn with_string_ids_lossy(infos: Vec<ParamInfo>, string_ids: Vec<(u32, String)>) -> Self {
        match Self::build(infos, string_ids, false) {
            Ok(catalog) => catalog,
            Err(_) => unreachable!("lossy catalog construction never fails"),
        }
    }

    fn build(
        infos: Vec<ParamInfo>,
        string_ids_in: Vec<(u32, String)>,
        strict: bool,
    ) -> Result<Self, CatalogError> {
        let mut indices: HashMap<u32, usize> = HashMap::with_capacity(infos.len());
        for (index, info) in infos.iter().enumerate() {
            if let Some(&previous) = indices.get(&info.id) {
                if strict {
                    return Err(CatalogError::DuplicateId {
                        id: info.id,
                        first: infos[previous].name,
                        second: info.name,
                    });
                }
                continue;
            }
            indices.insert(info.id, index);
        }
        let mut string_ids: Vec<Option<String>> = vec![None; infos.len()];
        let mut by_string: HashMap<String, usize> = HashMap::with_capacity(string_ids_in.len());
        for (id, key) in string_ids_in {
            if key.is_empty() {
                continue;
            }
            if key.len() > usize::from(u16::MAX) {
                if strict {
                    return Err(CatalogError::StringIdTooLong { id, len: key.len() });
                }
                continue;
            }
            let Some(&index) = indices.get(&id) else {
                if strict {
                    return Err(CatalogError::UnknownId { id, string_id: key });
                }
                continue;
            };
            if let Some(&previous) = by_string.get(&key) {
                if previous == index {
                    continue;
                }
                if strict {
                    return Err(CatalogError::DuplicateStringId {
                        string_id: key,
                        first: infos[previous].id,
                        second: id,
                    });
                }
                continue;
            }
            if let Some(existing) = &string_ids[index] {
                if strict {
                    return Err(CatalogError::ConflictingStringIds {
                        id,
                        first: existing.clone(),
                        second: key,
                    });
                }
                continue;
            }
            by_string.insert(key.clone(), index);
            string_ids[index] = Some(key);
        }
        Ok(Self {
            infos: infos.into_boxed_slice(),
            indices,
            string_ids: string_ids.into_boxed_slice(),
            by_string,
        })
    }

    #[must_use]
    pub fn by_id(&self, id: u32) -> Option<&ParamInfo> {
        self.indices.get(&id).map(|&index| &self.infos[index])
    }

    /// Stable string ID registered for `id`, if any (e.g. `"osc1.cutoff"`).
    #[must_use]
    pub fn string_id(&self, id: u32) -> Option<&str> {
        let &index = self.indices.get(&id)?;
        self.string_ids.get(index)?.as_deref()
    }

    /// Resolve a stable string ID to its numeric host parameter ID.
    #[must_use]
    pub fn id_by_string(&self, string_id: &str) -> Option<u32> {
        let &index = self.by_string.get(string_id)?;
        Some(self.infos[index].id)
    }

    /// Resolve a stable string ID directly to its parameter metadata.
    #[must_use]
    pub fn by_string_id(&self, string_id: &str) -> Option<&ParamInfo> {
        let &index = self.by_string.get(string_id)?;
        Some(&self.infos[index])
    }

    /// Dense declaration-order index of `id`.
    #[must_use]
    pub fn index_of(&self, id: u32) -> Option<usize> {
        self.indices.get(&id).copied()
    }

    /// Descriptor at dense declaration-order `index`.
    #[must_use]
    pub fn by_index(&self, index: usize) -> Option<&ParamInfo> {
        self.infos.get(index)
    }

    /// Encode a dense catalog `index` as a non-zero host cookie (`index + 1`).
    ///
    /// Zero is reserved for "no cookie" (`NULL` in C APIs such as CLAP).
    #[must_use]
    pub const fn cookie_for_index(index: usize) -> usize {
        index.saturating_add(1)
    }

    /// Validate a host cookie against `id` in `O(1)` without hashing or scanning.
    ///
    /// Returns `None` if `cookie == 0`, out of bounds for the current catalog,
    /// or its slot's `ParamInfo::id` does not match `id` (e.g. a stale cookie
    /// surviving across a dynamic catalog rescan).
    #[must_use]
    pub fn validate_cookie(&self, cookie: usize, id: u32) -> Option<(usize, &ParamInfo)> {
        let index = cookie.checked_sub(1)?;
        let info = self.infos.get(index)?;
        (info.id == id).then_some((index, info))
    }

    /// Resolve `(dense_index, &ParamInfo)` using `cookie` on the `O(1)` fast
    /// path, falling back to [`Self::index_of`] when `cookie` is zero, out of
    /// bounds, or mismatched.
    #[must_use]
    pub fn resolve_cookie(&self, cookie: usize, id: u32) -> Option<(usize, &ParamInfo)> {
        self.validate_cookie(cookie, id).or_else(|| {
            let index = self.index_of(id)?;
            Some((index, &self.infos[index]))
        })
    }

    /// Sorted `(param_id, dense_index)` table for `O(log n)` `binary_search_by_key`
    /// lookups in adapters that maintain a flat sorted index (e.g. VST3).
    #[must_use]
    pub fn sorted_id_indices(&self) -> Vec<(u32, usize)> {
        let mut pairs: Vec<(u32, usize)> = self
            .infos
            .iter()
            .enumerate()
            .map(|(index, info)| (info.id, index))
            .collect();
        pairs.sort_unstable_by_key(|&(id, _)| id);
        pairs
    }
}

impl Deref for ParamCatalog {
    type Target = [ParamInfo];
    fn deref(&self) -> &Self::Target {
        &self.infos
    }
}

/// Wait-free, zero-allocation catalog mailbox from a control/main thread to
/// the audio thread.
///
/// The control thread publishes immutable [`Arc<ParamCatalog>`] snapshots via
/// [`Self::publish`]. At block start the exclusive audio thread calls
/// [`Self::adopt_if_updated`] to swap in the latest snapshot and park the
/// previous one in `retired` without allocating or deallocating. The control
/// thread frees any retired catalog off-audio via [`Self::reclaim_retired`].
///
/// Shared by AU, AAX, and VST3 adapters so every format uses one proven
/// ownership-transfer protocol.
#[derive(Debug, Default)]
pub struct RenderCatalog {
    pending: AtomicPtr<ParamCatalog>,
    retired: AtomicPtr<ParamCatalog>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ParamCatalog>();
    assert_send_sync::<RenderCatalog>();
};

impl RenderCatalog {
    /// Construct an empty mailbox with no pending or retired catalog.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: AtomicPtr::new(std::ptr::null_mut()),
            retired: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// Publish a fresh catalog snapshot from the control/main thread.
    ///
    /// If an earlier published snapshot was never adopted by the audio thread,
    /// it is replaced and dropped immediately on this (control) thread.
    #[expect(
        unsafe_code,
        reason = "wait-free AtomicPtr<ParamCatalog> ownership handoff via Arc::into_raw/from_raw"
    )]
    pub fn publish(&self, catalog: Arc<ParamCatalog>) {
        let previous = self
            .pending
            .swap(Arc::into_raw(catalog).cast_mut(), Ordering::AcqRel);
        if !previous.is_null() {
            // SAFETY: `previous` was created by `Arc::into_raw` in an earlier `publish`,
            // and this atomic `swap` transferred exclusive ownership of that strong ref.
            drop(unsafe { Arc::from_raw(previous.cast_const()) });
        }
    }

    /// Adopt a newly published catalog on the audio thread without allocating
    /// or dropping.
    ///
    /// Returns `true` when `*current` was replaced with a fresh snapshot and
    /// the previous snapshot was parked in `retired` for control-thread
    /// reclamation. Returns `false` if nothing is pending or a previously
    /// retired snapshot has not yet been reclaimed by [`Self::reclaim_retired`].
    #[expect(
        unsafe_code,
        reason = "wait-free AtomicPtr<ParamCatalog> ownership handoff via Arc::into_raw/from_raw"
    )]
    pub fn adopt_if_updated(&self, current: &mut Arc<ParamCatalog>) -> bool {
        if self.pending.load(Ordering::Relaxed).is_null()
            || !self.retired.load(Ordering::Acquire).is_null()
        {
            return false;
        }
        let pending = self.pending.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if pending.is_null() {
            return false;
        }
        // SAFETY: `pending` was stored by `Arc::into_raw` in `publish`, and this atomic
        // `swap` transferred exclusive ownership of that strong ref to this thread.
        let next = unsafe { Arc::from_raw(pending.cast_const()) };
        let old = std::mem::replace(current, next);
        let displaced = self
            .retired
            .swap(Arc::into_raw(old).cast_mut(), Ordering::AcqRel);
        if !displaced.is_null() {
            // Only reachable if two consumers call `adopt_if_updated` concurrently in
            // violation of the single-audio-consumer contract; drop cleanly rather than
            // leaking. Single audio-thread callers always observe `displaced.is_null()`.
            // SAFETY: `displaced` came from `Arc::into_raw` and `swap` took exclusive ownership.
            drop(unsafe { Arc::from_raw(displaced.cast_const()) });
        }
        true
    }

    /// Reclaim and drop any retired catalog on the control/main thread.
    ///
    /// Returns `true` if a retired catalog was reclaimed.
    #[expect(
        unsafe_code,
        reason = "wait-free AtomicPtr<ParamCatalog> ownership handoff via Arc::from_raw"
    )]
    pub fn reclaim_retired(&self) -> bool {
        let retired = self.retired.swap(std::ptr::null_mut(), Ordering::AcqRel);
        if retired.is_null() {
            return false;
        }
        // SAFETY: `retired` came from `Arc::into_raw` in `adopt_if_updated`, and this
        // atomic `swap` transferred exclusive ownership of that strong ref.
        drop(unsafe { Arc::from_raw(retired.cast_const()) });
        true
    }

    /// Whether a published catalog is waiting to be adopted.
    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self.pending.load(Ordering::Acquire).is_null()
    }

    /// Whether a retired catalog is waiting to be reclaimed off-audio.
    #[must_use]
    pub fn has_retired(&self) -> bool {
        !self.retired.load(Ordering::Acquire).is_null()
    }
}

impl Drop for RenderCatalog {
    #[expect(
        unsafe_code,
        reason = "release owned Arc<ParamCatalog> references stored in raw mailbox slots"
    )]
    fn drop(&mut self) {
        let _ = self.reclaim_retired();
        let pending = *self.pending.get_mut();
        if !pending.is_null() {
            // SAFETY: `&mut self` guarantees exclusive access to the mailbox, owning the
            // strong ref stored by `Arc::into_raw` in `publish`.
            drop(unsafe { Arc::from_raw(pending.cast_const()) });
        }
    }
}

/// One-time lazy cache for an immutable [`ParamCatalog`] built from a static
/// parameter tree.
///
/// Store in a `static` so repeated [`crate::Params::param_catalog`] calls on a
/// static parameter tree return a cheap [`Arc::clone`] of one process-shared
/// catalog instead of rebuilding metadata and hash tables on every call.
#[derive(Default)]
pub struct StaticCatalogCache {
    cell: OnceLock<Arc<ParamCatalog>>,
}

impl std::fmt::Debug for StaticCatalogCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticCatalogCache")
            .field("initialized", &self.cell.get().is_some())
            .finish()
    }
}

impl StaticCatalogCache {
    /// Construct an uninitialized cache. Const-constructible for `static` items.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            cell: OnceLock::new(),
        }
    }

    /// Return the cached catalog, initializing it once via `build` on first access.
    #[must_use]
    pub fn get_or_init(&self, build: impl FnOnce() -> ParamCatalog) -> Arc<ParamCatalog> {
        Arc::clone(self.cell.get_or_init(|| Arc::new(build())))
    }

    /// Return the cached catalog, initializing it once from `params` via
    /// [`ParamCatalog::with_string_ids_lossy`] on first access.
    #[must_use]
    pub fn get_or_init_for<P: crate::Params + ?Sized>(&self, params: &P) -> Arc<ParamCatalog> {
        self.get_or_init(|| {
            ParamCatalog::with_string_ids_lossy(params.param_infos(), params.param_string_ids())
        })
    }

    /// Return the cached catalog if already initialized, without building it.
    #[must_use]
    pub fn get(&self) -> Option<Arc<ParamCatalog>> {
        self.cell.get().map(Arc::clone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ParamFlags, ParamRange, ParamUnit, ParamValueKind};
    fn info(id: u32) -> ParamInfo {
        ParamInfo {
            id,
            name: "Value",
            short_name: "Value",
            group: "Module",
            range: ParamRange::Linear { min: 0.0, max: 1.0 },
            default_plain: 0.0,
            flags: ParamFlags::AUTOMATABLE,
            unit: ParamUnit::None,
            kind: ParamValueKind::Float,
            midi_map: None,
            midi_channel: None,
        }
    }
    #[test]
    fn lookup_preserves_unsorted_declaration_order_and_wide_ids() {
        let catalog = ParamCatalog::new(vec![info(97), info(0x0100_0000), info(3)]);
        assert_eq!(
            catalog.iter().map(|info| info.id).collect::<Vec<_>>(),
            [97, 0x0100_0000, 3]
        );
        for id in [3, 97, 0x0100_0000] {
            assert_eq!(catalog.by_id(id).unwrap().id, id);
        }
        assert!(catalog.by_id(u32::MAX).is_none());
    }
    #[test]
    #[should_panic(expected = "duplicate parameter ID 97")]
    fn duplicate_metadata_cannot_enter_the_index() {
        let _ = ParamCatalog::new(vec![info(97), info(97)]);
    }

    #[test]
    fn string_ids_round_trip_and_reject_collisions() {
        let catalog = ParamCatalog::with_string_ids(
            vec![info(10), info(20)],
            vec![(10, "osc1.cutoff".into()), (20, "osc1.res".into())],
        );
        assert_eq!(catalog.string_id(10), Some("osc1.cutoff"));
        assert_eq!(catalog.id_by_string("osc1.res"), Some(20));
        assert_eq!(catalog.by_string_id("osc1.cutoff").unwrap().id, 10);
        assert!(catalog.id_by_string("missing").is_none());
    }

    #[test]
    #[should_panic(expected = "duplicate parameter string ID 'osc1.cutoff'")]
    fn duplicate_string_id_panics_on_the_infallible_constructor() {
        let _ = ParamCatalog::with_string_ids(
            vec![info(10), info(20)],
            vec![(10, "osc1.cutoff".into()), (20, "osc1.cutoff".into())],
        );
    }

    #[test]
    fn runtime_catalogs_report_bad_tables_instead_of_panicking() {
        let err = |infos: Vec<ParamInfo>, ids: Vec<(u32, &str)>| {
            let ids = ids.into_iter().map(|(id, s)| (id, s.to_owned())).collect();
            ParamCatalog::try_with_string_ids(infos, ids)
                .err()
                .expect("rejected")
        };
        assert_eq!(
            err(vec![info(10), info(20)], vec![(10, "a"), (20, "a")]),
            CatalogError::DuplicateStringId {
                string_id: "a".into(),
                first: 10,
                second: 20
            }
        );
        assert_eq!(
            err(vec![info(10)], vec![(10, "a"), (10, "b")]),
            CatalogError::ConflictingStringIds {
                id: 10,
                first: "a".into(),
                second: "b".into()
            }
        );
        // More string IDs than descriptors: the extra one names no descriptor.
        assert_eq!(
            err(vec![info(10)], vec![(10, "a"), (11, "b")]),
            CatalogError::UnknownId {
                id: 11,
                string_id: "b".into()
            }
        );
        let dup = err(vec![info(10), info(10)], vec![]);
        assert!(matches!(dup, CatalogError::DuplicateId { id: 10, .. }));
        assert_eq!(
            dup.to_string(),
            "duplicate parameter ID 10: 'Value' and 'Value'"
        );
        assert!(ParamCatalog::try_new(vec![info(1), info(1)]).is_err());

        // Repeating an identical pair and empty keys are fine.
        let ok = ParamCatalog::try_with_string_ids(
            vec![info(10), info(20)],
            vec![(10, "a".into()), (10, "a".into()), (20, String::new())],
        )
        .expect("valid");
        assert_eq!(ok.string_id(10), Some("a"));
        assert_eq!(ok.string_id(20), None);
    }

    #[test]
    fn lossy_catalog_keeps_the_first_claim() {
        let catalog = ParamCatalog::with_string_ids_lossy(
            vec![info(10), info(20), info(10)],
            vec![(10, "a".into()), (20, "a".into()), (99, "b".into())],
        );
        assert_eq!(catalog.len(), 3, "descriptors are kept as given");
        assert_eq!(catalog.index_of(10), Some(0));
        assert_eq!(catalog.id_by_string("a"), Some(10));
        assert_eq!(catalog.string_id(20), None);
        assert_eq!(catalog.id_by_string("b"), None);
    }

    #[test]
    fn cookie_fast_path_null_fallback_and_stale_cookie_validation() {
        let catalog = ParamCatalog::new(vec![info(97), info(0x0100_0000), info(3)]);
        assert_eq!(catalog.index_of(97), Some(0));
        assert_eq!(catalog.index_of(0x0100_0000), Some(1));
        assert_eq!(catalog.index_of(3), Some(2));
        assert_eq!(catalog.index_of(42), None);

        // Fast-path: valid cookie for each slot resolves directly to (index, info).
        for (idx, id) in [(0, 97), (1, 0x0100_0000), (2, 3)] {
            let cookie = ParamCatalog::cookie_for_index(idx);
            assert!(cookie != 0);
            let (resolved_idx, resolved_info) = catalog
                .validate_cookie(cookie, id)
                .expect("valid cookie must validate");
            assert_eq!(resolved_idx, idx);
            assert_eq!(resolved_info.id, id);
            assert_eq!(
                catalog.resolve_cookie(cookie, id).map(|(i, p)| (i, p.id)),
                Some((idx, id))
            );
        }

        // Null cookie (0) is rejected by validate_cookie and falls back to ID lookup in resolve_cookie.
        assert!(catalog.validate_cookie(0, 97).is_none());
        assert_eq!(
            catalog.resolve_cookie(0, 97).map(|(i, p)| (i, p.id)),
            Some((0, 97))
        );

        // Stale / mismatched cookie (points at slot 0 = id 97, event asks for id 3)
        // is rejected by validate_cookie and resolved via ID fallback to slot 2.
        let slot0_cookie = ParamCatalog::cookie_for_index(0);
        assert!(catalog.validate_cookie(slot0_cookie, 3).is_none());
        assert_eq!(
            catalog
                .resolve_cookie(slot0_cookie, 3)
                .map(|(i, p)| (i, p.id)),
            Some((2, 3))
        );

        // Out-of-bounds cookie (from a larger prior catalog) falls back to ID lookup.
        let oob_cookie = ParamCatalog::cookie_for_index(99);
        assert!(catalog.validate_cookie(oob_cookie, 0x0100_0000).is_none());
        assert_eq!(
            catalog
                .resolve_cookie(oob_cookie, 0x0100_0000)
                .map(|(i, p)| (i, p.id)),
            Some((1, 0x0100_0000))
        );

        // Unknown param ID returns None even with a valid slot cookie.
        assert!(catalog.resolve_cookie(slot0_cookie, 999).is_none());
        assert_eq!(
            catalog.sorted_id_indices(),
            vec![(3, 2), (97, 0), (0x0100_0000, 1)]
        );
    }

    #[test]
    fn render_catalog_lifecycle_parks_old_off_audio_and_drop_frees_both() {
        let mailbox = RenderCatalog::new();
        let mut audio_cat = Arc::new(ParamCatalog::new(vec![info(1)]));
        let weak_v1 = Arc::downgrade(&audio_cat);

        // Idle mailbox does nothing.
        assert!(!mailbox.adopt_if_updated(&mut audio_cat));
        assert!(!mailbox.has_pending());
        assert!(!mailbox.has_retired());
        assert!(!mailbox.reclaim_retired());

        // Publish v2; audio adopts v2 without dropping v1.
        let v2 = Arc::new(ParamCatalog::new(vec![info(1), info(2)]));
        let weak_v2 = Arc::downgrade(&v2);
        mailbox.publish(v2);
        assert!(mailbox.has_pending());
        assert!(mailbox.adopt_if_updated(&mut audio_cat));
        assert_eq!(audio_cat.len(), 2);
        assert!(!mailbox.has_pending());
        assert!(mailbox.has_retired());
        assert_eq!(
            weak_v1.strong_count(),
            1,
            "v1 must remain parked in retired, never dropped on audio thread"
        );

        // Publishing v3 while v1 is still retired blocks audio adoption until reclaimed.
        let v3 = Arc::new(ParamCatalog::new(vec![info(1), info(2), info(3)]));
        let weak_v3 = Arc::downgrade(&v3);
        mailbox.publish(v3);
        assert!(!mailbox.adopt_if_updated(&mut audio_cat));
        assert_eq!(audio_cat.len(), 2);

        // Control reclaims v1 -> v1 is freed now; audio can then adopt v3.
        assert!(mailbox.reclaim_retired());
        assert_eq!(weak_v1.strong_count(), 0, "v1 freed on control thread");
        assert!(mailbox.adopt_if_updated(&mut audio_cat));
        assert_eq!(audio_cat.len(), 3);
        assert_eq!(weak_v2.strong_count(), 1, "v2 now parked in retired");

        // Publish v4 and drop the mailbox with BOTH pending (v4) and retired (v2) occupied.
        let v4 = Arc::new(ParamCatalog::new(vec![info(1), info(2), info(3), info(4)]));
        let weak_v4 = Arc::downgrade(&v4);
        mailbox.publish(v4);
        assert!(mailbox.has_pending());
        assert!(mailbox.has_retired());
        drop(mailbox);
        assert_eq!(weak_v2.strong_count(), 0, "Drop freed retired catalog");
        assert_eq!(weak_v4.strong_count(), 0, "Drop freed pending catalog");
        assert_eq!(weak_v3.strong_count(), 1, "audio still owns v3");
        drop(audio_cat);
        assert_eq!(weak_v3.strong_count(), 0);
    }

    #[test]
    fn render_catalog_concurrent_publish_adopt_reclaim_stress() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let iters: u32 = if cfg!(miri) { 64 } else { 4_000 };
        let mailbox = Arc::new(RenderCatalog::new());
        let done = Arc::new(AtomicBool::new(false));
        let adopted = Arc::new(AtomicUsize::new(0));
        let mut weaks = Vec::new();

        let audio = {
            let mailbox = Arc::clone(&mailbox);
            let done = Arc::clone(&done);
            let adopted = Arc::clone(&adopted);
            std::thread::spawn(move || {
                let mut current = Arc::new(ParamCatalog::new(vec![info(0)]));
                let mut last_id = 0u32;
                while !done.load(Ordering::Acquire) || mailbox.has_pending() {
                    if mailbox.adopt_if_updated(&mut current) {
                        let id = current[0].id;
                        assert!(id >= last_id, "adopted stale catalog {id} < {last_id}");
                        last_id = id;
                        adopted.fetch_add(1, Ordering::Relaxed);
                    } else {
                        std::thread::yield_now();
                    }
                }
                last_id
            })
        };

        for step in 1..=iters {
            let cat = Arc::new(ParamCatalog::new(vec![info(step)]));
            if step % 64 == 0 || step == iters {
                weaks.push(Arc::downgrade(&cat));
            }
            mailbox.publish(cat);
            mailbox.reclaim_retired();
        }
        // Keep reclaiming until audio drains the final pending catalog.
        while mailbox.has_pending() || mailbox.has_retired() {
            mailbox.reclaim_retired();
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);
        let final_id = audio.join().expect("audio thread");
        mailbox.reclaim_retired();
        assert_eq!(
            final_id, iters,
            "audio observed the final published catalog"
        );
        assert!(adopted.load(Ordering::Relaxed) >= 1);
        drop(mailbox);
        for weak in weaks {
            assert_eq!(weak.strong_count(), 0, "no leaked ParamCatalog Arc");
        }
    }

    #[test]
    fn static_catalog_cache_initializes_once_and_reuses_arc() {
        use std::sync::atomic::AtomicUsize;

        static CACHE: StaticCatalogCache = StaticCatalogCache::new();
        assert!(CACHE.get().is_none());
        let builds = AtomicUsize::new(0);
        let first = CACHE.get_or_init(|| {
            builds.fetch_add(1, Ordering::Relaxed);
            ParamCatalog::new(vec![info(7), info(9)])
        });
        let second = CACHE.get_or_init(|| {
            builds.fetch_add(1, Ordering::Relaxed);
            ParamCatalog::new(vec![info(99)])
        });
        assert_eq!(builds.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &CACHE.get().expect("initialized")));
        assert_eq!(first.len(), 2);
    }
}
