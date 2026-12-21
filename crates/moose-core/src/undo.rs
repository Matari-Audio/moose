//! Plugin-side undo/redo history for hosts without their own (or for a
//! plugin's own undo/redo controls).
//!
//! Two APIs share this module:
//!
//! - [`UndoLog`]: compact parameter-only log of 24-byte [`Delta`]s with lazy
//!   allocation and a fixed byte budget (64 KiB by default, ~2700 deltas).
//! - [`History`]: unified transactional undo/redo engine that combines
//!   parameter changes and opaque non-parameter domain edits ([`HistoryPart`] /
//!   [`PartEdit`]) in a single atomic step, with gesture commit/cancel,
//!   deferred parameter capture, revision-tracked dirty state, host-automation
//!   exclusion, single-knob coalescing, byte/step eviction, and structural
//!   single-owner gating ([`UndoOwner`]).
//!
//! Both [`UndoLog::undo`]/[`UndoLog::redo`] and
//! [`History::undo`]/[`History::redo`] return parameter changes as a
//! [`ParamBatch`] to submit through a
//! [`ParamBatchQueue`](crate::param_batch::ParamBatchQueue), so multi-param
//! steps land atomically on the audio thread.
//!
//! Host/GUI thread only.

use std::borrow::Cow;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::time::{Duration, Instant};

use crate::param_batch::ParamBatch;

/// One parameter change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delta {
    pub idx: u32,
    pub before: f64,
    pub after: f64,
}

const _: () = assert!(size_of::<Delta>() == 24);

/// Default history budget in bytes.
pub const UNDO_BUDGET_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct Step {
    /// Index of the step's first delta in `deltas`.
    start: usize,
    label: Cow<'static, str>,
}

/// See the [module docs](self).
#[derive(Debug)]
pub struct UndoLog {
    deltas: Vec<Delta>,
    steps: Vec<Step>,
    /// Steps `< cursor` are done (undoable); `>= cursor` are undone (redoable).
    cursor: usize,
    depth: u32,
    max_deltas: usize,
    /// The open group has already started a step.
    group_started: bool,
    group_label: Cow<'static, str>,
}

impl Default for UndoLog {
    fn default() -> Self {
        Self::new()
    }
}

impl UndoLog {
    /// An empty log with the default 64 KiB budget. Allocates nothing.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_budget(UNDO_BUDGET_BYTES)
    }

    /// An empty log holding up to `bytes` of deltas. Allocates nothing.
    #[must_use]
    pub const fn with_budget(bytes: usize) -> Self {
        let max = bytes / size_of::<Delta>();
        Self {
            deltas: Vec::new(),
            steps: Vec::new(),
            cursor: 0,
            depth: 0,
            max_deltas: if max == 0 { 1 } else { max },
            group_started: false,
            group_label: Cow::Borrowed(""),
        }
    }

    /// Heap bytes currently reserved for deltas (0 until the first edit).
    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.deltas.capacity() * size_of::<Delta>()
    }

    /// Open a group (nestable); everything until the matching
    /// [`Self::end_group`] is one step labelled by the outermost `label`.
    pub fn begin_group(&mut self, label: impl Into<Cow<'static, str>>) {
        if self.depth == 0 {
            self.group_started = false;
            self.group_label = label.into();
        }
        self.depth += 1;
    }

    /// Close a group. Unbalanced calls are ignored.
    pub fn end_group(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    /// Record a change. Identical `before`/`after` is ignored. Discards the
    /// redo tail.
    pub fn record(&mut self, idx: u32, before: f64, after: f64) {
        if before.to_bits() == after.to_bits() {
            return;
        }
        if self.deltas.capacity() == 0 {
            // +1: a delta is pushed before the oldest step is evicted.
            self.deltas.reserve_exact(self.max_deltas + 1);
        }
        self.truncate_redo();
        let new_step = self.depth == 0 || !self.group_started;
        if new_step {
            let label = if self.depth == 0 {
                Cow::Borrowed("")
            } else {
                self.group_label.clone()
            };
            self.steps.push(Step {
                start: self.deltas.len(),
                label,
            });
            self.cursor = self.steps.len();
            self.group_started = self.depth > 0;
        }
        self.deltas.push(Delta { idx, before, after });
        self.enforce_budget();
    }

    fn truncate_redo(&mut self) {
        if self.cursor < self.steps.len() {
            let end = self.steps[self.cursor].start;
            self.deltas.truncate(end);
            self.steps.truncate(self.cursor);
            // A group whose step was just discarded starts a fresh one.
            if self.depth > 0 {
                self.group_started = false;
            }
        }
    }

    fn enforce_budget(&mut self) {
        while self.deltas.len() > self.max_deltas && self.steps.len() > 1 {
            let drop_to = self.steps[1].start;
            self.deltas.drain(..drop_to);
            self.steps.remove(0);
            for step in &mut self.steps {
                step.start -= drop_to;
            }
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn step_range(&self, step: usize) -> std::ops::Range<usize> {
        let end = self
            .steps
            .get(step + 1)
            .map_or(self.deltas.len(), |s| s.start);
        self.steps[step].start..end
    }

    /// Something to undo.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    /// Something to redo.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.cursor < self.steps.len()
    }

    /// Label of the step [`Self::undo`] would revert.
    #[must_use]
    pub fn undo_label(&self) -> Option<&str> {
        self.cursor
            .checked_sub(1)
            .map(|i| self.steps[i].label.as_ref())
    }

    /// Revert the last step: a batch of `(idx, before)` in reverse order of
    /// recording (later edits to one index are undone first, so the earliest
    /// `before` wins).
    pub fn undo(&mut self) -> Option<ParamBatch> {
        let step = self.cursor.checked_sub(1)?;
        self.cursor = step;
        let mut batch = ParamBatch::with_capacity(self.step_range(step).len());
        for d in self.deltas[self.step_range(step)].iter().rev() {
            batch.set(d.idx, d.before);
        }
        Some(batch)
    }

    /// Re-apply the last undone step: `(idx, after)` in recording order.
    pub fn redo(&mut self) -> Option<ParamBatch> {
        if !self.can_redo() {
            return None;
        }
        let step = self.cursor;
        self.cursor += 1;
        let mut batch = ParamBatch::with_capacity(self.step_range(step).len());
        for d in &self.deltas[self.step_range(step)] {
            batch.set(d.idx, d.after);
        }
        Some(batch)
    }
}

/// Default byte budget for [`History`] (4 MiB).
pub const DEFAULT_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Default maximum number of undo/redo steps retained by [`History`].
pub const DEFAULT_HISTORY_MAX_STEPS: usize = 256;
/// Default merge window for single-knob / keyed coalescing in [`History`].
pub const DEFAULT_HISTORY_COALESCE_WINDOW: Duration = Duration::from_millis(500);

/// Structural owner of `Ctrl+Z` / `Ctrl+Y` handling.
///
/// When set to [`Self::Host`], [`History::undo`] and [`History::redo`] are
/// gated off so host and plugin can never double-undo on a single shortcut.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum UndoOwner {
    /// Plugin owns undo/redo; [`History::undo`] and [`History::redo`] mutate the stack.
    #[default]
    Plugin,
    /// Host owns undo/redo; [`History::undo`], [`History::redo`],
    /// [`History::can_undo`], and [`History::can_redo`] are structurally disabled.
    Host,
}

/// Origin of a state mutation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EditSource {
    /// Interactive user action recorded on the plugin undo stack.
    #[default]
    User,
    /// Host automation write; excluded from the undo stack and never clears redo.
    Host,
}

/// Key identifying edits eligible to merge within [`HistoryConfig::coalesce_window`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoalesceKey {
    /// Single parameter index (used automatically for single-param steps).
    Param(u32),
    /// Caller-defined key for coalescing non-parameter or multi-target edits.
    Custom(u64),
}

/// Retention and coalescing limits for [`History`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryConfig {
    /// Maximum total estimated bytes across retained steps.
    pub max_bytes: usize,
    /// Maximum number of retained steps.
    pub max_steps: usize,
    /// Maximum elapsed time between consecutive edits eligible to coalesce.
    pub coalesce_window: Duration,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_HISTORY_MAX_BYTES,
            max_steps: DEFAULT_HISTORY_MAX_STEPS,
            coalesce_window: DEFAULT_HISTORY_COALESCE_WINDOW,
        }
    }
}

/// Opaque non-parameter domain edit stored inside a [`History`] entry.
///
/// Implementations mutate plugin-owned domain state (for example curves,
/// modulation routes, or sample metadata) off the audio thread.
pub trait HistoryPart: fmt::Debug {
    /// Applies the edit (called on redo).
    fn apply(&mut self);
    /// Reverts the edit (called on undo and transaction cancel).
    fn revert(&mut self);
    /// Estimated memory footprint in bytes used for [`HistoryConfig::max_bytes`] eviction.
    fn byte_cost(&self) -> usize;
    /// Optional coalescing key for merging rapid consecutive edits.
    fn coalesce_key(&self) -> Option<CoalesceKey> {
        None
    }
}

/// Closure-backed [`HistoryPart`] for ad-hoc domain edits.
pub struct PartEdit {
    byte_cost: usize,
    coalesce_key: Option<CoalesceKey>,
    apply: Box<dyn FnMut()>,
    revert: Box<dyn FnMut()>,
}

impl fmt::Debug for PartEdit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartEdit")
            .field("byte_cost", &self.byte_cost)
            .field("coalesce_key", &self.coalesce_key)
            .finish_non_exhaustive()
    }
}

impl PartEdit {
    /// Creates a closure-backed domain edit with an estimated `byte_cost`.
    pub fn new(
        byte_cost: usize,
        apply: impl FnMut() + 'static,
        revert: impl FnMut() + 'static,
    ) -> Self {
        Self {
            byte_cost,
            coalesce_key: None,
            apply: Box::new(apply),
            revert: Box::new(revert),
        }
    }

    /// Attaches a [`CoalesceKey`] to this edit.
    #[must_use]
    pub fn with_coalesce_key(mut self, key: CoalesceKey) -> Self {
        self.coalesce_key = Some(key);
        self
    }
}

impl HistoryPart for PartEdit {
    fn apply(&mut self) {
        (self.apply)();
    }

    fn revert(&mut self) {
        (self.revert)();
    }

    fn byte_cost(&self) -> usize {
        self.byte_cost
    }

    fn coalesce_key(&self) -> Option<CoalesceKey> {
        self.coalesce_key
    }
}

/// Token returned by [`History::begin`] and passed to [`History::commit`],
/// [`History::commit_deferred`], or [`History::cancel`].
#[must_use = "commit or cancel every begun History transaction"]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HistoryToken {
    id: u64,
    source: EditSource,
}

#[derive(Debug)]
struct DeferredParam {
    idx: u32,
    before: f64,
}

#[derive(Debug)]
enum ActiveParamOp {
    Delta(Delta),
    Deferred(DeferredParam),
}

#[derive(Debug)]
struct TxCheckpoint {
    id: u64,
    label: Cow<'static, str>,
    coalesce_key: Option<CoalesceKey>,
    param_start: usize,
    part_start: usize,
    has_mutation: bool,
}

#[derive(Debug)]
struct HistoryEntry {
    label: Cow<'static, str>,
    /// Deduplicated per `idx` in first-seen order (`before` = earliest, `after` = latest).
    params: Vec<Delta>,
    parts: Vec<Box<dyn HistoryPart>>,
    byte_cost: usize,
    before_rev: u64,
    after_rev: u64,
    coalesce_key: Option<CoalesceKey>,
    committed_at: Instant,
}

impl HistoryEntry {
    fn compute_byte_cost(params: &[Delta], parts: &[Box<dyn HistoryPart>]) -> usize {
        let param_bytes = params.len().saturating_mul(size_of::<Delta>());
        let part_bytes = parts
            .iter()
            .fold(0usize, |acc, part| acc.saturating_add(part.byte_cost()));
        param_bytes.saturating_add(part_bytes)
    }
}

/// Transaction handle passed to the closure in [`History::edit`].
#[derive(Debug)]
pub struct HistoryTx<'a> {
    history: &'a mut History,
    token: HistoryToken,
}

impl HistoryTx<'_> {
    /// Records a parameter change within this transaction.
    ///
    /// Identical `before`/`after` (numerically equal, `-0.0 == +0.0`) and `NaN` values are ignored.
    /// Returns `true` if a user mutation was recorded.
    pub fn param(&mut self, idx: u32, before: f64, after: f64) -> bool {
        self.history
            .record_param_for(self.token, idx, before, after)
    }

    /// Records an opaque domain edit within this transaction.
    ///
    /// Returns `true` if a user mutation was recorded.
    pub fn part(&mut self, part: impl HistoryPart + 'static) -> bool {
        self.history.record_part_for(self.token, part)
    }

    /// Records a boxed opaque domain edit within this transaction.
    ///
    /// Returns `true` if a user mutation was recorded.
    pub fn boxed_part(&mut self, part: Box<dyn HistoryPart>) -> bool {
        self.history.record_boxed_part_for(self.token, part)
    }

    /// Sets or overrides the explicit [`CoalesceKey`] for this transaction.
    pub fn set_coalesce_key(&mut self, key: Option<CoalesceKey>) {
        self.history.set_tx_coalesce_key(self.token, key);
    }

    /// Origin of this transaction ([`EditSource::User`] or [`EditSource::Host`]).
    #[must_use]
    pub fn source(&self) -> EditSource {
        self.token.source
    }
}

/// Unified transactional undo/redo history combining parameter deltas and
/// arbitrary domain edits.
///
/// Structural invariants:
/// 1. **Single undo owner:** when [`Self::owner`] is [`UndoOwner::Host`],
///    [`Self::undo`], [`Self::redo`], [`Self::can_undo`], and [`Self::can_redo`]
///    are gated off so host and plugin cannot double-undo on `Ctrl+Z`.
/// 2. **Immediate redo clear on new user edit:** the first user mutation
///    inside [`Self::edit`] or an active [`Self::begin`] transaction
///    immediately discards the redo tail (even if the drag is later canceled).
///
/// Host/GUI thread only.
#[derive(Debug)]
pub struct History {
    config: HistoryConfig,
    owner: UndoOwner,
    entries: Vec<HistoryEntry>,
    /// Entries `< cursor` are undoable; entries `>= cursor` are redoable.
    cursor: usize,
    total_bytes: usize,
    /// Revision at the bottom of the undo stack (`cursor == 0`).
    base_revision: u64,
    /// Revision representing the current live state.
    current_revision: u64,
    /// Monotonic counter issuing unique revision IDs (never reused).
    next_revision: u64,
    /// Exact revision last marked saved, or `None` if evicted or forked past.
    saved_revision: Option<u64>,
    /// Whether the next commit may coalesce into the top undo entry.
    /// Cleared on `undo`, `redo`, `truncate_redo`, `mark_saved`, `cancel`, and `clear`.
    coalesce_open: bool,
    /// Nesting depth of [`Self::with_host_automation`] scopes.
    host_depth: u32,
    next_tx_id: u64,
    checkpoints: Vec<TxCheckpoint>,
    /// Chronologically ordered immediate deltas and deferred parameter captures.
    active_param_ops: Vec<ActiveParamOp>,
    active_parts: Vec<Box<dyn HistoryPart>>,
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

impl History {
    /// Creates an empty history with [`HistoryConfig::default`] and
    /// [`UndoOwner::Plugin`]. Allocates nothing until the first edit.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_config(HistoryConfig {
            max_bytes: DEFAULT_HISTORY_MAX_BYTES,
            max_steps: DEFAULT_HISTORY_MAX_STEPS,
            coalesce_window: DEFAULT_HISTORY_COALESCE_WINDOW,
        })
    }

    /// Creates an empty history with the given retention and coalescing config.
    #[must_use]
    pub const fn with_config(config: HistoryConfig) -> Self {
        Self {
            config,
            owner: UndoOwner::Plugin,
            entries: Vec::new(),
            cursor: 0,
            total_bytes: 0,
            base_revision: 0,
            current_revision: 0,
            next_revision: 1,
            saved_revision: Some(0),
            coalesce_open: false,
            host_depth: 0,
            next_tx_id: 1,
            checkpoints: Vec::new(),
            active_param_ops: Vec::new(),
            active_parts: Vec::new(),
        }
    }

    /// Active retention and coalescing configuration.
    #[must_use]
    pub const fn config(&self) -> HistoryConfig {
        self.config
    }

    /// Current undo owner ([`UndoOwner::Plugin`] or [`UndoOwner::Host`]).
    #[must_use]
    pub const fn owner(&self) -> UndoOwner {
        self.owner
    }

    /// Switches undo ownership without discarding recorded history or dirty tracking.
    pub fn set_owner(&mut self, owner: UndoOwner) {
        self.owner = owner;
    }

    /// Current effective [`EditSource`] (returns [`EditSource::Host`] inside
    /// [`Self::with_host_automation`]).
    #[must_use]
    pub const fn edit_source(&self) -> EditSource {
        if self.host_depth > 0 {
            EditSource::Host
        } else {
            EditSource::User
        }
    }

    /// Returns `true` when inside a [`Self::with_host_automation`] scope.
    #[must_use]
    pub const fn is_in_host_automation(&self) -> bool {
        self.host_depth > 0
    }

    /// Returns `true` if a user transaction started via [`Self::begin`] is open.
    #[must_use]
    pub fn has_active_transaction(&self) -> bool {
        !self.checkpoints.is_empty()
    }

    /// Estimated total bytes currently held by committed entries.
    #[must_use]
    pub const fn byte_len(&self) -> usize {
        self.total_bytes
    }

    /// Number of committed entries (undoable + redoable).
    #[must_use]
    pub fn step_count(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when live state differs from the last saved revision,
    /// or when the saved revision was evicted or forked past.
    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        match self.saved_revision {
            Some(saved) => saved != self.current_revision,
            None => true,
        }
    }

    /// Marks the current committed revision as saved (clean).
    ///
    /// Undo/redo back to this exact revision clears [`Self::is_dirty`].
    /// Evicting or forking past this revision makes the history permanently
    /// dirty until [`Self::mark_saved`] is called again.
    pub fn mark_saved(&mut self) {
        self.saved_revision = Some(self.current_revision);
        self.coalesce_open = false;
    }

    /// Discards all committed entries and pending transaction buffers.
    ///
    /// If the current state was clean, it remains clean; otherwise the history
    /// becomes permanently dirty until [`Self::mark_saved`] is called.
    pub fn clear(&mut self) {
        let was_clean = !self.is_dirty();
        self.entries.clear();
        self.cursor = 0;
        self.total_bytes = 0;
        self.coalesce_open = false;
        self.checkpoints.clear();
        self.active_param_ops.clear();
        self.active_parts.clear();
        self.base_revision = self.current_revision;
        self.saved_revision = if was_clean {
            Some(self.current_revision)
        } else {
            None
        };
    }

    /// Records a host automation write. Excluded from the undo stack, never
    /// clears redo, and never changes [`Self::is_dirty`].
    pub fn record_host_automation(&mut self, _idx: u32, _value: f64) {
        // Intentionally a no-op on plugin undo history.
    }

    /// Runs `f` with [`EditSource::Host`] active (nestable and unwind-safe).
    ///
    /// Any `edit`, `begin`, `record_param`, or `record_part` calls inside `f`
    /// are excluded from the undo stack and never clear redo.
    pub fn with_host_automation<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.host_depth = self.host_depth.saturating_add(1);
        let result = catch_unwind(AssertUnwindSafe(|| f(self)));
        self.host_depth = self.host_depth.saturating_sub(1);
        match result {
            Ok(value) => value,
            Err(payload) => resume_unwind(payload),
        }
    }

    /// Executes an atomic multi-target edit as a single undo step.
    ///
    /// No-op edits with zero recorded changes push nothing and do not clear redo.
    /// Returns the closure's return value.
    pub fn edit<R>(
        &mut self,
        label: impl Into<Cow<'static, str>>,
        f: impl FnOnce(&mut HistoryTx<'_>) -> R,
    ) -> R {
        self.edit_inner(self.edit_source(), label, None, Instant::now(), f)
    }

    /// Executes an atomic edit with an explicit [`CoalesceKey`].
    pub fn edit_coalesced<R>(
        &mut self,
        label: impl Into<Cow<'static, str>>,
        key: CoalesceKey,
        f: impl FnOnce(&mut HistoryTx<'_>) -> R,
    ) -> R {
        self.edit_inner(self.edit_source(), label, Some(key), Instant::now(), f)
    }

    /// Executes an atomic edit with an explicit [`CoalesceKey`] and caller-supplied
    /// timestamp (useful for deterministic coalescing tests).
    pub fn edit_coalesced_at<R>(
        &mut self,
        label: impl Into<Cow<'static, str>>,
        key: CoalesceKey,
        now: Instant,
        f: impl FnOnce(&mut HistoryTx<'_>) -> R,
    ) -> R {
        self.edit_inner(self.edit_source(), label, Some(key), now, f)
    }

    /// Executes an atomic edit with an explicit [`EditSource`].
    pub fn edit_with_source<R>(
        &mut self,
        source: EditSource,
        label: impl Into<Cow<'static, str>>,
        f: impl FnOnce(&mut HistoryTx<'_>) -> R,
    ) -> R {
        self.edit_inner(source, label, None, Instant::now(), f)
    }

    fn edit_inner<R>(
        &mut self,
        source: EditSource,
        label: impl Into<Cow<'static, str>>,
        coalesce_key: Option<CoalesceKey>,
        now: Instant,
        f: impl FnOnce(&mut HistoryTx<'_>) -> R,
    ) -> R {
        let token = self.begin_inner(source, label, coalesce_key);
        let result = {
            let mut tx = HistoryTx {
                history: self,
                token,
            };
            catch_unwind(AssertUnwindSafe(|| f(&mut tx)))
        };
        match result {
            Ok(value) => {
                self.commit_at(token, now);
                value
            }
            Err(payload) => {
                let _ = self.cancel(token);
                resume_unwind(payload)
            }
        }
    }

    /// Begins a multi-mutation gesture or drag transaction (nestable).
    ///
    /// Redo is NOT cleared until the first actual mutation is recorded.
    pub fn begin(&mut self, label: impl Into<Cow<'static, str>>) -> HistoryToken {
        self.begin_inner(self.edit_source(), label, None)
    }

    /// Begins a gesture or drag transaction with an explicit [`CoalesceKey`].
    pub fn begin_coalesced(
        &mut self,
        label: impl Into<Cow<'static, str>>,
        key: CoalesceKey,
    ) -> HistoryToken {
        self.begin_inner(self.edit_source(), label, Some(key))
    }

    /// Begins a transaction with an explicit [`EditSource`].
    pub fn begin_with_source(
        &mut self,
        source: EditSource,
        label: impl Into<Cow<'static, str>>,
    ) -> HistoryToken {
        self.begin_inner(source, label, None)
    }

    fn begin_inner(
        &mut self,
        source: EditSource,
        label: impl Into<Cow<'static, str>>,
        coalesce_key: Option<CoalesceKey>,
    ) -> HistoryToken {
        let effective = match (self.edit_source(), source) {
            (EditSource::Host, _) | (_, EditSource::Host) => EditSource::Host,
            (EditSource::User, EditSource::User) => EditSource::User,
        };
        let id = self.next_tx_id;
        self.next_tx_id = self.next_tx_id.wrapping_add(1).max(1);
        let token = HistoryToken {
            id,
            source: effective,
        };
        if effective == EditSource::User {
            self.checkpoints.push(TxCheckpoint {
                id,
                label: label.into(),
                coalesce_key,
                param_start: self.active_param_ops.len(),
                part_start: self.active_parts.len(),
                has_mutation: false,
            });
        }
        token
    }

    /// Records a parameter delta inside the active user transaction.
    ///
    /// Ignored when inside host automation, when no transaction is open, or
    /// when `before`/`after` are numerically equal (`-0.0 == +0.0`) or `NaN`.
    /// Immediately clears the redo stack on the first mutation.
    pub fn record_param(&mut self, idx: u32, before: f64, after: f64) -> bool {
        if self.edit_source() == EditSource::Host {
            return false;
        }
        self.record_param_raw(idx, before, after)
    }

    /// Records a parameter delta against the innermost active transaction token.
    pub fn record_param_for(
        &mut self,
        token: HistoryToken,
        idx: u32,
        before: f64,
        after: f64,
    ) -> bool {
        if token.source == EditSource::Host || self.edit_source() == EditSource::Host {
            return false;
        }
        if !self.is_innermost_checkpoint(token.id) {
            return false;
        }
        self.record_param_raw(idx, before, after)
    }

    fn is_innermost_checkpoint(&self, id: u64) -> bool {
        self.checkpoints.last().is_some_and(|cp| cp.id == id)
    }

    fn record_param_raw(&mut self, idx: u32, before: f64, after: f64) -> bool {
        if before.is_nan() || after.is_nan() || params_equal(before, after) {
            return false;
        }
        if self.checkpoints.is_empty() {
            return false;
        }
        self.mark_tx_mutated();
        self.active_param_ops
            .push(ActiveParamOp::Delta(Delta { idx, before, after }));
        true
    }

    /// Captures a parameter's initial `before` value for deferred resolution at
    /// [`Self::commit_deferred`]. If the gesture is canceled via [`Self::cancel`],
    /// the earliest captured or recorded `before` value is emitted in the revert
    /// [`ParamBatch`].
    ///
    /// Does not clear redo until [`Self::commit_deferred`] observes a change.
    pub fn capture_param_deferred(&mut self, idx: u32, before: f64) -> bool {
        if self.edit_source() == EditSource::Host || before.is_nan() {
            return false;
        }
        let Some(cp) = self.checkpoints.last() else {
            return false;
        };
        let already_captured = self.active_param_ops[cp.param_start..]
            .iter()
            .any(|op| matches!(op, ActiveParamOp::Deferred(d) if d.idx == idx));
        if !already_captured {
            self.active_param_ops
                .push(ActiveParamOp::Deferred(DeferredParam { idx, before }));
        }
        true
    }

    /// Captures a parameter's initial `before` value against the innermost active
    /// transaction token.
    pub fn capture_param_deferred_for(
        &mut self,
        token: HistoryToken,
        idx: u32,
        before: f64,
    ) -> bool {
        if token.source == EditSource::Host || self.edit_source() == EditSource::Host {
            return false;
        }
        if !self.is_innermost_checkpoint(token.id) {
            return false;
        }
        self.capture_param_deferred(idx, before)
    }

    /// Records an opaque domain edit inside the active user transaction.
    ///
    /// Immediately clears the redo stack on the first mutation.
    pub fn record_part(&mut self, part: impl HistoryPart + 'static) -> bool {
        if self.edit_source() == EditSource::Host || self.checkpoints.is_empty() {
            return false;
        }
        self.mark_tx_mutated();
        self.active_parts.push(Box::new(part));
        true
    }

    /// Records an opaque domain edit against the innermost active transaction token.
    pub fn record_part_for(
        &mut self,
        token: HistoryToken,
        part: impl HistoryPart + 'static,
    ) -> bool {
        self.record_boxed_part_for(token, Box::new(part))
    }

    /// Records a boxed opaque domain edit against the innermost active transaction token.
    pub fn record_boxed_part_for(
        &mut self,
        token: HistoryToken,
        part: Box<dyn HistoryPart>,
    ) -> bool {
        if token.source == EditSource::Host || self.edit_source() == EditSource::Host {
            return false;
        }
        if !self.is_innermost_checkpoint(token.id) {
            return false;
        }
        self.mark_tx_mutated();
        self.active_parts.push(part);
        true
    }

    fn set_tx_coalesce_key(&mut self, token: HistoryToken, key: Option<CoalesceKey>) {
        if token.source == EditSource::Host || !self.is_innermost_checkpoint(token.id) {
            return;
        }
        if let Some(cp) = self.checkpoints.last_mut() {
            cp.coalesce_key = key;
        }
    }

    fn mark_tx_mutated(&mut self) {
        self.truncate_redo();
        for cp in &mut self.checkpoints {
            cp.has_mutation = true;
        }
    }

    /// Commits the transaction identified by `token`.
    ///
    /// Returns `true` if a non-empty step was committed or coalesced.
    /// Nested transactions fold into their enclosing transaction and return `false`.
    pub fn commit(&mut self, token: HistoryToken) -> bool {
        self.commit_at(token, Instant::now())
    }

    /// Commits the transaction identified by `token` using caller-supplied `now`
    /// for coalescing window evaluation.
    pub fn commit_at(&mut self, token: HistoryToken, now: Instant) -> bool {
        self.commit_internal(token, now, None::<fn(u32) -> f64>)
    }

    /// Resolves any deferred parameter captures using `read_current(idx)` and
    /// commits the transaction identified by `token`.
    pub fn commit_deferred(
        &mut self,
        token: HistoryToken,
        read_current: impl FnMut(u32) -> f64,
    ) -> bool {
        self.commit_internal(token, Instant::now(), Some(read_current))
    }

    /// Resolves deferred parameter captures and commits with caller-supplied `now`.
    pub fn commit_deferred_at(
        &mut self,
        token: HistoryToken,
        now: Instant,
        read_current: impl FnMut(u32) -> f64,
    ) -> bool {
        self.commit_internal(token, now, Some(read_current))
    }

    fn commit_internal(
        &mut self,
        token: HistoryToken,
        now: Instant,
        mut read_current: Option<impl FnMut(u32) -> f64>,
    ) -> bool {
        if token.source == EditSource::Host {
            return false;
        }
        let Some(pos) = self.checkpoints.iter().position(|cp| cp.id == token.id) else {
            return false;
        };
        let cp_param_start = self.checkpoints[pos].param_start;
        let ops_slice: Vec<ActiveParamOp> = self.active_param_ops.drain(cp_param_start..).collect();

        // If committing an outer checkpoint while inner checkpoints remain open, drop the inner ones.
        let cp = self.checkpoints.drain(pos..).next();
        let Some(cp) = cp else {
            return false;
        };

        if !self.checkpoints.is_empty() {
            // Nested commit preserves unresolved deferred captures for the outer transaction
            // when `read_current` is not supplied; otherwise resolves them into deltas now.
            if let Some(read_fn) = read_current.as_mut() {
                let resolved_deltas = resolve_param_ops(ops_slice, Some(read_fn));
                if !resolved_deltas.is_empty() {
                    self.mark_tx_mutated();
                    for d in resolved_deltas {
                        self.active_param_ops.push(ActiveParamOp::Delta(d));
                    }
                }
            } else {
                self.active_param_ops.extend(ops_slice);
            }
            if cp.has_mutation
                && let Some(parent) = self.checkpoints.last_mut()
            {
                parent.has_mutation = true;
            }
            return false;
        }

        let resolved_deltas = resolve_param_ops(ops_slice, read_current.as_mut());

        let parts = std::mem::take(&mut self.active_parts);
        let params = coalesce_deltas(resolved_deltas);

        if params.is_empty() && parts.is_empty() {
            return false;
        }

        self.push_committed_entry(cp.label, params, parts, cp.coalesce_key, now)
    }

    /// Cancels the transaction identified by `token` (for example on Escape).
    ///
    /// Reverts all recorded domain parts in reverse order, returns a
    /// [`ParamBatch`] restoring every recorded or deferred-captured parameter
    /// to its chronologically earliest `before` value in reverse order, and
    /// pushes 0 steps.
    pub fn cancel(&mut self, token: HistoryToken) -> ParamBatch {
        if token.source == EditSource::Host {
            return ParamBatch::new();
        }
        let Some(pos) = self.checkpoints.iter().position(|cp| cp.id == token.id) else {
            return ParamBatch::new();
        };
        let cp = self.checkpoints.drain(pos..).next();
        let Some(cp) = cp else {
            return ParamBatch::new();
        };

        self.coalesce_open = false;

        // Revert domain parts in exact reverse order.
        for mut part in self.active_parts.drain(cp.part_start..).rev() {
            part.revert();
        }

        // Walk unified chronological buffer in reverse so the earliest `before`
        // wins regardless of `capture_param_deferred` vs `record_param` ordering.
        let reverted_ops: Vec<ActiveParamOp> =
            self.active_param_ops.drain(cp.param_start..).collect();
        let mut batch = ParamBatch::with_capacity(reverted_ops.len());
        for op in reverted_ops.iter().rev() {
            match op {
                ActiveParamOp::Delta(d) => batch.set(d.idx, d.before),
                ActiveParamOp::Deferred(d) => batch.set(d.idx, d.before),
            }
        }
        batch
    }

    fn push_committed_entry(
        &mut self,
        label: Cow<'static, str>,
        params: Vec<Delta>,
        parts: Vec<Box<dyn HistoryPart>>,
        explicit_key: Option<CoalesceKey>,
        now: Instant,
    ) -> bool {
        // Ensure redo tail is cleared (already true after mark_tx_mutated).
        self.truncate_redo();

        let effective_key = explicit_key.or_else(|| {
            if parts.is_empty() && params.len() == 1 {
                Some(CoalesceKey::Param(params[0].idx))
            } else if params.is_empty() && parts.len() == 1 {
                parts[0].coalesce_key()
            } else {
                None
            }
        });

        let after_rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1).max(1);

        let can_coalesce = self.coalesce_open
            && effective_key.is_some()
            && self.cursor > 0
            && self.cursor == self.entries.len()
            && self.entries.last().is_some_and(|prev| {
                let extra_part_bytes = parts
                    .iter()
                    .fold(0usize, |acc, p| acc.saturating_add(p.byte_cost()));
                let extra_param_bytes = params
                    .iter()
                    .filter(|d| !prev.params.iter().any(|e| e.idx == d.idx))
                    .count()
                    .saturating_mul(size_of::<Delta>());
                let projected_bytes = prev
                    .byte_cost
                    .saturating_add(extra_part_bytes)
                    .saturating_add(extra_param_bytes);

                prev.coalesce_key == effective_key
                    && self.saved_revision != Some(prev.after_rev)
                    && now.saturating_duration_since(prev.committed_at)
                        <= self.config.coalesce_window
                    && projected_bytes <= self.config.max_bytes
            });

        if can_coalesce && let Some(prev) = self.entries.last_mut() {
            let old_cost = prev.byte_cost;
            for d in params {
                match prev
                    .params
                    .iter_mut()
                    .find(|existing| existing.idx == d.idx)
                {
                    Some(existing) => existing.after = d.after,
                    None => prev.params.push(d),
                }
            }
            prev.params.retain(|d| !params_equal(d.before, d.after));
            prev.parts.extend(parts);
            if prev.params.is_empty() && prev.parts.is_empty() {
                let popped = self.entries.pop().expect("checked non-empty");
                self.total_bytes = self.total_bytes.saturating_sub(old_cost);
                self.cursor = self.entries.len();
                self.current_revision = popped.before_rev;
                if self.entries.is_empty() {
                    self.base_revision = self.current_revision;
                }
                self.coalesce_open = false;
                return false;
            }
            prev.byte_cost = HistoryEntry::compute_byte_cost(&prev.params, &prev.parts);
            prev.after_rev = after_rev;
            prev.committed_at = now;
            self.total_bytes = self
                .total_bytes
                .saturating_sub(old_cost)
                .saturating_add(prev.byte_cost);
            self.current_revision = after_rev;
            self.coalesce_open = true;
            self.enforce_budget();
            return true;
        }

        let before_rev = self.current_revision;
        let byte_cost = HistoryEntry::compute_byte_cost(&params, &parts);
        self.entries.push(HistoryEntry {
            label,
            params,
            parts,
            byte_cost,
            before_rev,
            after_rev,
            coalesce_key: effective_key,
            committed_at: now,
        });
        self.total_bytes = self.total_bytes.saturating_add(byte_cost);
        self.cursor = self.entries.len();
        self.current_revision = after_rev;
        self.coalesce_open = true;
        self.enforce_budget();
        true
    }

    fn truncate_redo(&mut self) {
        if self.cursor < self.entries.len() {
            let mut dropped_saved = false;
            for entry in self.entries.drain(self.cursor..) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.byte_cost);
                if self.saved_revision == Some(entry.after_rev) {
                    dropped_saved = true;
                }
            }
            if dropped_saved {
                self.saved_revision = None;
            }
            self.coalesce_open = false;
        }
    }

    fn enforce_budget(&mut self) {
        while !self.entries.is_empty()
            && (self.entries.len() > self.config.max_steps
                || (self.total_bytes > self.config.max_bytes && self.entries.len() > 1))
        {
            let popped = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(popped.byte_cost);
            if self.saved_revision == Some(popped.before_rev) {
                self.saved_revision = None;
            }
            self.cursor = self.cursor.saturating_sub(1);
            self.base_revision = self
                .entries
                .first()
                .map_or(self.current_revision, |first| first.before_rev);
        }
    }

    /// Returns `true` when the plugin owns undo, no transaction is open, and
    /// there is a committed step to undo.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.owner == UndoOwner::Plugin && self.checkpoints.is_empty() && self.cursor > 0
    }

    /// Returns `true` when the plugin owns undo, no transaction is open, and
    /// there is a committed step to redo.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.owner == UndoOwner::Plugin
            && self.checkpoints.is_empty()
            && self.cursor < self.entries.len()
    }

    /// Label of the step [`Self::undo`] would revert, or `None` if unavailable,
    /// a transaction is open, or owned by [`UndoOwner::Host`].
    #[must_use]
    pub fn undo_label(&self) -> Option<&str> {
        if self.owner != UndoOwner::Plugin || !self.checkpoints.is_empty() {
            return None;
        }
        self.cursor
            .checked_sub(1)
            .map(|i| self.entries[i].label.as_ref())
    }

    /// Label of the step [`Self::redo`] would re-apply, or `None` if unavailable,
    /// a transaction is open, or owned by [`UndoOwner::Host`].
    #[must_use]
    pub fn redo_label(&self) -> Option<&str> {
        if self.owner != UndoOwner::Plugin || !self.checkpoints.is_empty() {
            return None;
        }
        self.entries
            .get(self.cursor)
            .map(|entry| entry.label.as_ref())
    }

    /// Reverts the last committed step: calls domain part `revert()` in reverse
    /// order and returns the parameter revert [`ParamBatch`].
    ///
    /// Always returns `None` without mutating state when [`Self::owner`] is
    /// [`UndoOwner::Host`] or while a transaction is open.
    pub fn undo(&mut self) -> Option<ParamBatch> {
        if self.owner != UndoOwner::Plugin || !self.checkpoints.is_empty() {
            return None;
        }
        let idx = self.cursor.checked_sub(1)?;
        self.cursor = idx;
        self.coalesce_open = false;
        self.current_revision = if idx == 0 {
            self.base_revision
        } else {
            self.entries[idx - 1].after_rev
        };
        let entry = &mut self.entries[idx];
        for part in entry.parts.iter_mut().rev() {
            part.revert();
        }
        let mut batch = ParamBatch::with_capacity(entry.params.len());
        for d in entry.params.iter().rev() {
            batch.set(d.idx, d.before);
        }
        Some(batch)
    }

    /// Re-applies the last undone step: calls domain part `apply()` in forward
    /// order and returns the parameter apply [`ParamBatch`].
    ///
    /// Always returns `None` without mutating state when [`Self::owner`] is
    /// [`UndoOwner::Host`] or while a transaction is open.
    pub fn redo(&mut self) -> Option<ParamBatch> {
        if self.owner != UndoOwner::Plugin || !self.checkpoints.is_empty() {
            return None;
        }
        if self.cursor >= self.entries.len() {
            return None;
        }
        let idx = self.cursor;
        self.cursor += 1;
        self.coalesce_open = false;
        let entry = &mut self.entries[idx];
        self.current_revision = entry.after_rev;
        for part in &mut entry.parts {
            part.apply();
        }
        let mut batch = ParamBatch::with_capacity(entry.params.len());
        for d in &entry.params {
            batch.set(d.idx, d.after);
        }
        Some(batch)
    }

    #[cfg(test)]
    fn debug_assert_invariants(&self) {
        assert!(self.cursor <= self.entries.len());
        let expected_bytes = self
            .entries
            .iter()
            .fold(0usize, |acc, e| acc.saturating_add(e.byte_cost));
        assert_eq!(self.total_bytes, expected_bytes, "total_bytes drift");
        if self.config.max_steps == 0 {
            assert!(self.entries.is_empty());
        } else {
            assert!(self.entries.len() <= self.config.max_steps);
            if self.entries.len() > 1 {
                assert!(
                    self.total_bytes <= self.config.max_bytes,
                    "bytes {} > max {} with {} entries",
                    self.total_bytes,
                    self.config.max_bytes,
                    self.entries.len()
                );
            }
        }
        if let Some(first) = self.entries.first() {
            assert_eq!(self.base_revision, first.before_rev);
        }
        for pair in self.entries.windows(2) {
            assert_eq!(pair[0].after_rev, pair[1].before_rev);
        }
        if self.cursor == 0 {
            assert_eq!(self.current_revision, self.base_revision);
        } else {
            assert_eq!(
                self.current_revision,
                self.entries[self.cursor - 1].after_rev
            );
        }
        if let Some(saved) = self.saved_revision {
            let mut reachable = std::collections::HashSet::new();
            reachable.insert(self.base_revision);
            for e in &self.entries {
                reachable.insert(e.after_rev);
            }
            assert!(
                reachable.contains(&saved),
                "saved_revision {saved} is unreachable"
            );
        }
    }
}

fn param_key_bits(v: f64) -> u64 {
    if v.to_bits() == (-0.0f64).to_bits() {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

fn params_equal(a: f64, b: f64) -> bool {
    !a.is_nan() && !b.is_nan() && param_key_bits(a) == param_key_bits(b)
}

fn resolve_param_ops(
    ops: Vec<ActiveParamOp>,
    mut read_current: Option<&mut impl FnMut(u32) -> f64>,
) -> Vec<Delta> {
    struct Accum {
        idx: u32,
        before: f64,
        after: f64,
        has_deferred: bool,
    }
    let mut accums: Vec<Accum> = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            ActiveParamOp::Delta(d) => match accums.iter_mut().find(|a| a.idx == d.idx) {
                Some(existing) => existing.after = d.after,
                None => accums.push(Accum {
                    idx: d.idx,
                    before: d.before,
                    after: d.after,
                    has_deferred: false,
                }),
            },
            ActiveParamOp::Deferred(d) => match accums.iter_mut().find(|a| a.idx == d.idx) {
                Some(existing) => existing.has_deferred = true,
                None => accums.push(Accum {
                    idx: d.idx,
                    before: d.before,
                    after: d.before,
                    has_deferred: true,
                }),
            },
        }
    }

    let mut out = Vec::with_capacity(accums.len());
    for a in accums {
        let after = if a.has_deferred
            && let Some(read_fn) = read_current.as_deref_mut()
        {
            let cur = read_fn(a.idx);
            if cur.is_nan() { a.after } else { cur }
        } else {
            a.after
        };
        if !params_equal(a.before, after) {
            out.push(Delta {
                idx: a.idx,
                before: a.before,
                after,
            });
        }
    }
    out
}

fn coalesce_deltas(raw: Vec<Delta>) -> Vec<Delta> {
    let mut out: Vec<Delta> = Vec::with_capacity(raw.len());
    for d in raw {
        match out.iter_mut().find(|existing| existing.idx == d.idx) {
            Some(existing) => existing.after = d.after,
            None => out.push(d),
        }
    }
    out.retain(|d| !params_equal(d.before, d.after));
    out
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn allocates_lazily() {
        let mut log = UndoLog::new();
        assert_eq!(log.reserved_bytes(), 0);
        assert!(log.undo().is_none());
        log.record(0, 0.0, 1.0);
        assert!(log.reserved_bytes() > 0);
        assert!(log.reserved_bytes() <= UNDO_BUDGET_BYTES + size_of::<Delta>());
    }

    #[test]
    fn nested_group_is_one_step_and_undo_redo_round_trip() {
        let mut log = UndoLog::new();
        log.record(9, 0.0, 0.5); // step 1
        log.begin_group("Load preset");
        log.record(1, 0.1, 0.2);
        log.begin_group("inner");
        log.record(2, 0.3, 0.4);
        log.record(1, 0.2, 0.9);
        log.end_group();
        log.end_group(); // step 2
        assert_eq!(log.undo_label(), Some("Load preset"));
        let undo = log.undo().unwrap();
        let mut edits = undo.edits().to_vec();
        edits.sort_by_key(|e| e.0);
        assert_eq!(edits, vec![(1, 0.1), (2, 0.3)], "earliest before wins");
        let redo = log.redo().unwrap();
        let mut edits = redo.edits().to_vec();
        edits.sort_by_key(|e| e.0);
        assert_eq!(edits, vec![(1, 0.9), (2, 0.4)], "latest after wins");
        assert_eq!(log.undo().unwrap().edits(), &[(1, 0.1), (2, 0.3)]);
        assert_eq!(log.undo().unwrap().edits(), &[(9, 0.0)]);
        assert!(log.undo().is_none());
    }

    #[test]
    fn new_edit_discards_redo_and_budget_drops_oldest_steps() {
        let mut log = UndoLog::new();
        log.record(0, 0.0, 1.0);
        log.record(0, 1.0, 2.0);
        let _ = log.undo();
        log.record(0, 1.0, 5.0);
        assert!(!log.can_redo());
        assert_eq!(log.undo().unwrap().edits(), &[(0, 1.0)]);

        let mut small = UndoLog::with_budget(3 * size_of::<Delta>());
        for i in 0..10u32 {
            small.record(i, 0.0, 1.0);
        }
        let mut undone = 0;
        while small.undo().is_some() {
            undone += 1;
        }
        assert_eq!(undone, 3, "only the newest steps fit the budget");
        assert!(small.reserved_bytes() <= 3 * size_of::<Delta>() + size_of::<Delta>());
    }

    // --------------------------------------------------------- History tests

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct DomainState {
        params: [f64; 4],
        parts: [i64; 3],
    }

    impl Default for DomainState {
        fn default() -> Self {
            Self {
                params: [0.0; 4],
                parts: [0; 3],
            }
        }
    }

    fn apply_batch(params: &mut [f64; 4], batch: &ParamBatch) {
        for &(idx, val) in batch.edits() {
            params[idx as usize] = val;
        }
    }

    fn make_part_edit(
        state: &Rc<RefCell<DomainState>>,
        slot: usize,
        before: i64,
        after: i64,
        byte_cost: usize,
        key: Option<CoalesceKey>,
    ) -> PartEdit {
        let apply_state = Rc::clone(state);
        let revert_state = Rc::clone(state);
        let edit = PartEdit::new(
            byte_cost,
            move || apply_state.borrow_mut().parts[slot] = after,
            move || revert_state.borrow_mut().parts[slot] = before,
        );
        if let Some(k) = key {
            edit.with_coalesce_key(k)
        } else {
            edit
        }
    }

    #[test]
    fn history_atomic_edit_drag_commit_cancel_and_noop() {
        let state = Rc::new(RefCell::new(DomainState::default()));
        let mut history = History::new();
        assert!(!history.is_dirty());
        assert!(!history.can_undo());
        assert!(!history.can_redo());

        // Empty and identical-value edits push nothing.
        history.edit("noop-empty", |_| {});
        history.edit("noop-same", |tx| {
            assert!(!tx.param(0, 0.0, 0.0));
        });
        assert_eq!(history.step_count(), 0);
        assert!(!history.is_dirty());

        // Atomic multi-target edit: param + domain part in 1 step.
        history.edit("Add knot", |tx| {
            let p_before = state.borrow().params[0];
            state.borrow_mut().params[0] = 0.75;
            assert!(tx.param(0, p_before, 0.75));
            let k_before = state.borrow().parts[0];
            state.borrow_mut().parts[0] = 42;
            assert!(tx.part(make_part_edit(&state, 0, k_before, 42, 64, None)));
        });
        assert_eq!(history.step_count(), 1);
        assert_eq!(history.undo_label(), Some("Add knot"));
        assert!(history.is_dirty());

        // Drag commit collapses multiple live preview mutations into 1 step.
        let tok = history.begin("Drag knob");
        for step in 1..=10 {
            let after = f64::from(step) / 10.0;
            let before = state.borrow().params[1];
            state.borrow_mut().params[1] = after;
            history.record_param(1, before, after);
        }
        assert!(history.commit(tok));
        assert_eq!(history.step_count(), 2);
        assert_eq!(state.borrow().params[1], 1.0);

        // Undo drag returns directly to pre-drag state (0.0).
        let b = history.undo().unwrap();
        apply_batch(&mut state.borrow_mut().params, &b);
        assert_eq!(state.borrow().params[1], 0.0);
        assert!(history.can_redo());

        // Drag cancel (Escape) immediately clears redo, restores exact pre-drag state, pushes 0 steps.
        let tok = history.begin("Canceled drag");
        let p2_before = state.borrow().params[2];
        state.borrow_mut().params[2] = 0.5;
        history.record_param(2, p2_before, 0.5);
        assert!(
            !history.can_redo(),
            "redo must clear immediately on mutation"
        );
        let k1_before = state.borrow().parts[1];
        state.borrow_mut().parts[1] = 7;
        history.record_part(make_part_edit(&state, 1, k1_before, 7, 32, None));
        let k1_mid = state.borrow().parts[1];
        state.borrow_mut().parts[1] = 9;
        history.record_part(make_part_edit(&state, 1, k1_mid, 9, 32, None));

        let revert = history.cancel(tok);
        apply_batch(&mut state.borrow_mut().params, &revert);
        assert_eq!(state.borrow().params[2], 0.0);
        assert_eq!(
            state.borrow().parts[1],
            0,
            "parts must revert in reverse order"
        );
        assert_eq!(history.step_count(), 1, "cancel must push 0 steps");

        // Undo remaining step returns cleanly to saved initial state.
        let b = history.undo().unwrap();
        apply_batch(&mut state.borrow_mut().params, &b);
        assert_eq!(*state.borrow(), DomainState::default());
        assert!(!history.is_dirty());
        history.debug_assert_invariants();
    }

    #[test]
    fn history_owner_gating_host_automation_and_coalescing() {
        let state = Rc::new(RefCell::new(DomainState::default()));
        let t0 = Instant::now();
        let mut history = History::with_config(HistoryConfig {
            max_bytes: 4096,
            max_steps: 16,
            coalesce_window: Duration::from_millis(500),
        });

        // Two rapid edits on the same param coalesce into 1 step.
        history.edit_coalesced_at("Knob 0", CoalesceKey::Param(0), t0, |tx| {
            state.borrow_mut().params[0] = 0.25;
            tx.param(0, 0.0, 0.25);
        });
        history.edit_coalesced_at(
            "Knob 0",
            CoalesceKey::Param(0),
            t0 + Duration::from_millis(100),
            |tx| {
                state.borrow_mut().params[0] = 0.75;
                tx.param(0, 0.25, 0.75);
            },
        );
        assert_eq!(history.step_count(), 1);

        // Save here: next rapid edit on the same knob MUST NOT coalesce past saved revision.
        history.mark_saved();
        assert!(!history.is_dirty());
        history.edit_coalesced_at(
            "Knob 0",
            CoalesceKey::Param(0),
            t0 + Duration::from_millis(150),
            |tx| {
                state.borrow_mut().params[0] = 0.9;
                tx.param(0, 0.75, 0.9);
            },
        );
        assert_eq!(
            history.step_count(),
            2,
            "must not coalesce across saved revision"
        );
        assert!(history.is_dirty());

        // Past coalesce window starts a new step.
        history.edit_coalesced_at(
            "Knob 0",
            CoalesceKey::Param(0),
            t0 + Duration::from_millis(900),
            |tx| {
                state.borrow_mut().params[0] = 1.0;
                tx.param(0, 0.9, 1.0);
            },
        );
        assert_eq!(history.step_count(), 3);

        // Host automation never pollutes stack or clears redo.
        let b = history.undo().unwrap();
        apply_batch(&mut state.borrow_mut().params, &b);
        assert!(history.can_redo());
        history.record_host_automation(3, 0.99);
        history.with_host_automation(|h| {
            h.edit("Host auto", |tx| {
                assert_eq!(tx.source(), EditSource::Host);
                assert!(!tx.param(3, 0.0, 0.5));
                assert!(!tx.part(make_part_edit(&state, 2, 0, 5, 16, None)));
            });
            let tok = h.begin("Host drag");
            assert!(!h.record_param(3, 0.0, 0.8));
            assert!(!h.commit(tok));
        });
        assert!(history.can_redo());
        assert_eq!(history.step_count(), 3);

        // Single UndoOwner::Host structurally gates undo/redo.
        history.set_owner(UndoOwner::Host);
        assert!(!history.can_undo());
        assert!(!history.can_redo());
        assert_eq!(history.undo_label(), None);
        assert_eq!(history.redo_label(), None);
        assert!(history.undo().is_none());
        assert!(history.redo().is_none());

        history.set_owner(UndoOwner::Plugin);
        assert!(history.can_undo());
        assert!(history.can_redo());
        let b = history.undo().unwrap();
        apply_batch(&mut state.borrow_mut().params, &b);
        assert_eq!(state.borrow().params[0], 0.75);
        assert!(
            !history.is_dirty(),
            "undo back to saved revision clears dirty"
        );
        history.debug_assert_invariants();
    }

    #[test]
    fn history_deferred_capture_and_eviction_dirty_tracking() {
        let state = Rc::new(RefCell::new(DomainState::default()));
        let mut history = History::with_config(HistoryConfig {
            max_bytes: 2 * size_of::<Delta>(),
            max_steps: 2,
            coalesce_window: Duration::ZERO,
        });

        // Deferred capture records nothing if value returns to pre-drag value.
        let tok = history.begin("No-op deferred");
        assert!(history.capture_param_deferred(0, 0.0));
        state.borrow_mut().params[0] = 0.5;
        state.borrow_mut().params[0] = 0.0;
        assert!(!history.commit_deferred(tok, |idx| state.borrow().params[idx as usize]));
        assert_eq!(history.step_count(), 0);

        // Deferred capture commits final delta.
        let tok = history.begin("Deferred drag");
        assert!(history.capture_param_deferred(0, 0.0));
        state.borrow_mut().params[0] = 0.6;
        assert!(history.commit_deferred(tok, |idx| state.borrow().params[idx as usize]));
        assert_eq!(history.step_count(), 1);
        history.mark_saved();
        assert!(!history.is_dirty());

        // Cancel deferred restores pre-drag value even without record_param.
        let tok = history.begin("Deferred cancel");
        assert!(history.capture_param_deferred(1, 0.0));
        state.borrow_mut().params[1] = 0.9;
        let revert = history.cancel(tok);
        apply_batch(&mut state.borrow_mut().params, &revert);
        assert_eq!(state.borrow().params[1], 0.0);
        assert!(!history.is_dirty());

        // Push enough edits to evict the saved revision -> permanently dirty.
        for i in 1..=4 {
            let v = f64::from(i) / 10.0;
            history.edit("step", |tx| {
                let before = state.borrow().params[2];
                state.borrow_mut().params[2] = v;
                tx.param(2, before, v);
            });
        }
        while let Some(b) = history.undo() {
            apply_batch(&mut state.borrow_mut().params, &b);
        }
        assert!(
            history.is_dirty(),
            "evicting the saved revision must leave history permanently dirty"
        );
        history.debug_assert_invariants();
    }

    // Simple deterministic xorshift64* PRNG for seeded oracle tests.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            usize::try_from(self.next_u64() % (upper as u64)).expect("fits in usize")
        }
    }

    /// Independent snapshot reference model mirroring [`History`]'s exact contract.
    struct SnapshotModel {
        snaps: Vec<(u64, DomainState)>,
        cursor: usize,
        next_id: u64,
        saved_id: Option<u64>,
        owner: UndoOwner,
        max_steps: usize,
        max_bytes: usize,
        costs: Vec<usize>,
        last_key: Option<CoalesceKey>,
        last_time: Option<Instant>,
        coalesce_open: bool,
        coalesce_window: Duration,
    }

    impl SnapshotModel {
        fn new(
            initial: DomainState,
            max_steps: usize,
            max_bytes: usize,
            coalesce_window: Duration,
        ) -> Self {
            Self {
                snaps: vec![(0, initial)],
                cursor: 0,
                next_id: 1,
                saved_id: Some(0),
                owner: UndoOwner::Plugin,
                max_steps,
                max_bytes,
                costs: Vec::new(),
                last_key: None,
                last_time: None,
                coalesce_open: false,
                coalesce_window,
            }
        }

        fn clear_redo(&mut self) {
            if self.cursor + 1 < self.snaps.len() {
                let dropped: Vec<u64> = self.snaps[self.cursor + 1..].iter().map(|s| s.0).collect();
                self.snaps.truncate(self.cursor + 1);
                self.costs.truncate(self.cursor);
                if let Some(saved) = self.saved_id
                    && dropped.contains(&saved)
                {
                    self.saved_id = None;
                }
                self.last_key = None;
                self.last_time = None;
                self.coalesce_open = false;
            }
        }

        fn can_coalesce_with(
            &self,
            key: Option<CoalesceKey>,
            extra_bytes: usize,
            now: Instant,
        ) -> bool {
            self.coalesce_open
                && key.is_some()
                && self.cursor > 0
                && self.cursor + 1 == self.snaps.len()
                && self.last_key == key
                && self.saved_id != Some(self.snaps[self.cursor].0)
                && self
                    .last_time
                    .is_some_and(|t| now.saturating_duration_since(t) <= self.coalesce_window)
                && self.costs[self.cursor - 1].saturating_add(extra_bytes) <= self.max_bytes
        }

        fn commit(
            &mut self,
            new_state: DomainState,
            cost: usize,
            extra_bytes: usize,
            has_parts: bool,
            key: Option<CoalesceKey>,
            now: Instant,
        ) {
            self.clear_redo();
            let id = self.next_id;
            self.next_id += 1;

            if self.can_coalesce_with(key, extra_bytes, now) {
                if !has_parts
                    && self.snaps[self.cursor - 1]
                        .1
                        .params
                        .iter()
                        .zip(&new_state.params)
                        .all(|(&a, &b)| params_equal(a, b))
                {
                    self.snaps.pop();
                    self.costs.pop();
                    self.cursor -= 1;
                    self.last_key = None;
                    self.last_time = None;
                    self.coalesce_open = false;
                    return;
                }
                self.snaps[self.cursor] = (id, new_state);
                self.costs[self.cursor - 1] = cost;
                self.last_time = Some(now);
                self.coalesce_open = true;
            } else {
                self.snaps.push((id, new_state));
                self.costs.push(cost);
                self.cursor += 1;
                self.last_key = key;
                self.last_time = Some(now);
                self.coalesce_open = true;
            }

            while !self.costs.is_empty()
                && (self.costs.len() > self.max_steps
                    || (self.costs.iter().sum::<usize>() > self.max_bytes && self.costs.len() > 1))
            {
                let dropped_before = self.snaps[0].0;
                self.snaps.remove(0);
                self.costs.remove(0);
                if self.saved_id == Some(dropped_before) {
                    self.saved_id = None;
                }
                self.cursor = self.cursor.saturating_sub(1);
            }
        }

        fn can_undo(&self) -> bool {
            self.owner == UndoOwner::Plugin && self.cursor > 0
        }

        fn can_redo(&self) -> bool {
            self.owner == UndoOwner::Plugin && self.cursor + 1 < self.snaps.len()
        }

        fn is_dirty(&self) -> bool {
            self.saved_id != Some(self.snaps[self.cursor].0)
        }

        fn mark_saved(&mut self) {
            self.saved_id = Some(self.snaps[self.cursor].0);
            self.coalesce_open = false;
        }

        fn current(&self) -> DomainState {
            self.snaps[self.cursor].1
        }
    }

    fn oracle_atomic_edit(
        rng: &mut Rng,
        state: &Rc<RefCell<DomainState>>,
        history: &mut History,
        model: &mut SnapshotModel,
        now: Instant,
        ctx: (u64, usize),
    ) {
        let (seed, step) = ctx;
        let sub = rng.gen_range(4);
        let before_snap = *state.borrow();
        let mut changed_param_key = None;
        let mut param_count = 0usize;
        let mut part_cost = 0usize;
        let mut part_count = 0usize;
        let mut did_mutate = false;
        let mut expected_cost = 0usize;
        let mut p_idx_opt = None;

        if sub == 0 {
            let p_idx = rng.gen_range(4);
            let p_id = u32::try_from(p_idx).expect("param index fits u32");
            let new_val = f64::from(u32::try_from(rng.gen_range(5)).expect("value fits u32"));
            let old_val = state.borrow().params[p_idx];
            history.edit_coalesced_at("single", CoalesceKey::Param(p_id), now, |tx| {
                state.borrow_mut().params[p_idx] = new_val;
                did_mutate = tx.param(p_id, old_val, new_val);
            });
            if did_mutate {
                param_count = 1;
                p_idx_opt = Some(p_id);
                changed_param_key = Some(CoalesceKey::Param(p_id));
                expected_cost = if model.can_coalesce_with(changed_param_key, 0, now) {
                    model.costs[model.cursor - 1]
                } else {
                    size_of::<Delta>()
                };
            }
        } else if sub == 1 || sub == 2 {
            let p_idx = rng.gen_range(4);
            let p_id = u32::try_from(p_idx).expect("param index fits u32");
            let new_val = f64::from(u32::try_from(rng.gen_range(5)).expect("value fits u32"));
            let old_val = state.borrow().params[p_idx];
            let k_idx = rng.gen_range(3);
            let new_k = i64::try_from(rng.gen_range(6)).expect("part value fits i64");
            let old_k = state.borrow().parts[k_idx];
            let byte_cost = 16 + rng.gen_range(64);
            history.edit("multi", |tx| {
                state.borrow_mut().params[p_idx] = new_val;
                if tx.param(p_id, old_val, new_val) {
                    did_mutate = true;
                    param_count += 1;
                    p_idx_opt = Some(p_id);
                }
                if sub == 2 || old_k != new_k {
                    state.borrow_mut().parts[k_idx] = new_k;
                    if tx.part(make_part_edit(state, k_idx, old_k, new_k, byte_cost, None)) {
                        did_mutate = true;
                        part_count += 1;
                        part_cost += byte_cost;
                    }
                }
            });
            expected_cost = param_count * size_of::<Delta>() + part_cost;
        } else {
            history.edit("empty", |_| {});
        }

        if did_mutate {
            if sub != 0 && part_count == 0 && param_count == 1 {
                changed_param_key = p_idx_opt.map(CoalesceKey::Param);
                expected_cost = if model.can_coalesce_with(changed_param_key, 0, now) {
                    model.costs[model.cursor - 1]
                } else {
                    size_of::<Delta>()
                };
            }
            model.commit(
                *state.borrow(),
                expected_cost,
                0,
                part_count > 0,
                changed_param_key,
                now,
            );
        } else {
            assert_eq!(*state.borrow(), before_snap, "seed={seed} step={step}");
        }
    }

    fn oracle_drag_commit(
        rng: &mut Rng,
        state: &Rc<RefCell<DomainState>>,
        history: &mut History,
        model: &mut SnapshotModel,
        now: Instant,
        ctx: (u64, usize),
    ) {
        let (seed, step) = ctx;
        let before_params = state.borrow().params;
        let tok = history.begin("drag");
        let count = 1 + rng.gen_range(3);
        let mut mutated = false;
        let mut part_count = 0usize;
        let mut part_cost = 0usize;
        for _ in 0..count {
            if rng.gen_range(2) == 0 {
                let p_idx = rng.gen_range(4);
                let p_id = u32::try_from(p_idx).expect("param index fits u32");
                let old_val = state.borrow().params[p_idx];
                let new_val = f64::from(u32::try_from(rng.gen_range(5)).expect("value fits u32"));
                state.borrow_mut().params[p_idx] = new_val;
                if history.record_param(p_id, old_val, new_val) {
                    mutated = true;
                }
            } else {
                let k_idx = rng.gen_range(3);
                let old_k = state.borrow().parts[k_idx];
                let new_k = i64::try_from(rng.gen_range(6)).expect("part value fits i64");
                let byte_cost = 12 + rng.gen_range(48);
                state.borrow_mut().parts[k_idx] = new_k;
                if history.record_part(make_part_edit(state, k_idx, old_k, new_k, byte_cost, None))
                {
                    mutated = true;
                    part_count += 1;
                    part_cost += byte_cost;
                }
            }
        }
        let after_params = state.borrow().params;
        let net_changed_params: Vec<u32> = (0..4usize)
            .filter(|&i| !params_equal(before_params[i], after_params[i]))
            .map(|i| u32::try_from(i).expect("index fits u32"))
            .collect();
        let committed = history.commit_at(tok, now);
        if net_changed_params.is_empty() && part_count == 0 {
            assert!(
                !committed,
                "net-zero drag must push nothing (seed={seed} step={step})"
            );
            if mutated {
                model.clear_redo();
            }
            return;
        }
        let auto_key = if part_count == 0 && net_changed_params.len() == 1 {
            Some(CoalesceKey::Param(net_changed_params[0]))
        } else {
            None
        };
        let cost = if model.can_coalesce_with(auto_key, 0, now) {
            model.costs[model.cursor - 1]
        } else {
            net_changed_params.len() * size_of::<Delta>() + part_cost
        };
        model.commit(*state.borrow(), cost, 0, part_count > 0, auto_key, now);
        let expected_committed = model.coalesce_open;
        assert_eq!(committed, expected_committed, "seed={seed} step={step}");
    }

    fn oracle_drag_cancel(
        rng: &mut Rng,
        state: &Rc<RefCell<DomainState>>,
        history: &mut History,
        model: &mut SnapshotModel,
        ctx: (u64, usize),
    ) {
        let (seed, step) = ctx;
        let pre_drag = *state.borrow();
        let tok = history.begin("cancel-drag");
        let mut mutated = false;
        if rng.gen_range(2) == 0 {
            let p_idx = rng.gen_range(4);
            let p_id = u32::try_from(p_idx).expect("param index fits u32");
            let before = state.borrow().params[p_idx];
            history.capture_param_deferred(p_id, before);
            state.borrow_mut().params[p_idx] =
                f64::from(u32::try_from(rng.gen_range(5)).expect("value fits u32"));
        }
        for _ in 0..=rng.gen_range(3) {
            if rng.gen_range(2) == 0 {
                let p_idx = rng.gen_range(4);
                let p_id = u32::try_from(p_idx).expect("param index fits u32");
                let old_val = state.borrow().params[p_idx];
                let new_val = f64::from(u32::try_from(rng.gen_range(5)).expect("value fits u32"));
                state.borrow_mut().params[p_idx] = new_val;
                if history.record_param(p_id, old_val, new_val) {
                    mutated = true;
                }
            } else {
                let k_idx = rng.gen_range(3);
                let old_k = state.borrow().parts[k_idx];
                let new_k = i64::try_from(rng.gen_range(6)).expect("part value fits i64");
                state.borrow_mut().parts[k_idx] = new_k;
                if history.record_part(make_part_edit(state, k_idx, old_k, new_k, 16, None)) {
                    mutated = true;
                }
            }
        }
        let revert = history.cancel(tok);
        apply_batch(&mut state.borrow_mut().params, &revert);
        assert_eq!(
            *state.borrow(),
            pre_drag,
            "cancel must restore exact pre-drag state (seed={seed} step={step})"
        );
        if mutated {
            model.clear_redo();
        }
        model.coalesce_open = false;
    }

    #[test]
    fn history_randomized_oracle_matches_snapshot_model() {
        let seeds = [
            0x0123_4567_89AB_CDEF,
            0xDEAD_BEEF_CAFE_BABE,
            0x9E37_79B9_7F4A_7C15,
            0xFEDC_BA98_7654_3210,
            0xA5A5_5A5A_1234_5678,
        ];
        let ops_per_seed = 600usize;
        let mut total_ops = 0usize;

        for seed in seeds {
            let mut rng = Rng(seed);
            let max_steps = 3 + rng.gen_range(5);
            let max_bytes = 96 + rng.gen_range(160);
            let window = Duration::from_millis(500);
            let mut now = Instant::now();

            let state = Rc::new(RefCell::new(DomainState::default()));
            let mut history = History::with_config(HistoryConfig {
                max_bytes,
                max_steps,
                coalesce_window: window,
            });
            let mut model =
                SnapshotModel::new(DomainState::default(), max_steps, max_bytes, window);

            for step in 0..ops_per_seed {
                total_ops += 1;
                let dt_ms = if rng.gen_range(2) == 0 {
                    rng.gen_range(250) as u64
                } else {
                    600 + rng.gen_range(500) as u64
                };
                now += Duration::from_millis(dt_ms);

                let op = rng.gen_range(100);
                match op {
                    0..=34 => oracle_atomic_edit(
                        &mut rng,
                        &state,
                        &mut history,
                        &mut model,
                        now,
                        (seed, step),
                    ),
                    35..=52 => oracle_drag_commit(
                        &mut rng,
                        &state,
                        &mut history,
                        &mut model,
                        now,
                        (seed, step),
                    ),
                    53..=66 => {
                        oracle_drag_cancel(
                            &mut rng,
                            &state,
                            &mut history,
                            &mut model,
                            (seed, step),
                        );
                    }
                    67..=78 => {
                        let got = history.undo();
                        assert_eq!(got.is_some(), model.can_undo(), "seed={seed} step={step}");
                        if let Some(batch) = got {
                            apply_batch(&mut state.borrow_mut().params, &batch);
                            model.cursor -= 1;
                            model.coalesce_open = false;
                        }
                    }
                    79..=86 => {
                        let got = history.redo();
                        assert_eq!(got.is_some(), model.can_redo(), "seed={seed} step={step}");
                        if let Some(batch) = got {
                            apply_batch(&mut state.borrow_mut().params, &batch);
                            model.cursor += 1;
                            model.coalesce_open = false;
                        }
                    }
                    87..=90 => {
                        history.mark_saved();
                        model.mark_saved();
                    }
                    91..=95 => {
                        history.record_host_automation(0, 0.5);
                        history.with_host_automation(|h| {
                            h.edit("host", |tx| {
                                tx.param(0, 0.0, 1.0);
                            });
                            let tok = h.begin("host-drag");
                            let _ = h.record_param(1, 0.0, 1.0);
                            let _ = h.commit(tok);
                        });
                    }
                    _ => {
                        let next_owner = if model.owner == UndoOwner::Plugin {
                            UndoOwner::Host
                        } else {
                            UndoOwner::Plugin
                        };
                        history.set_owner(next_owner);
                        model.owner = next_owner;
                    }
                }

                history.debug_assert_invariants();
                assert_eq!(
                    *state.borrow(),
                    model.current(),
                    "state mismatch (seed={seed} step={step} op={op})"
                );
                assert_eq!(
                    history.can_undo(),
                    model.can_undo(),
                    "can_undo mismatch (seed={seed} step={step} op={op})"
                );
                assert_eq!(
                    history.can_redo(),
                    model.can_redo(),
                    "can_redo mismatch (seed={seed} step={step} op={op})"
                );
                assert_eq!(
                    history.is_dirty(),
                    model.is_dirty(),
                    "is_dirty mismatch (seed={seed} step={step} op={op})"
                );
            }
        }
        assert!(total_ops >= 3000, "oracle must execute >= 3000 ops");
    }

    #[test]
    fn history_regression_blockers_and_mediums() {
        let state = Rc::new(RefCell::new(DomainState::default()));
        let t0 = Instant::now();

        // Blocker 3: Coalescing must NOT merge across undo() + redo truncation.
        let mut h = History::with_config(HistoryConfig {
            max_bytes: 4096,
            max_steps: 16,
            coalesce_window: Duration::from_millis(500),
        });
        h.edit_coalesced_at("E1", CoalesceKey::Param(0), t0, |tx| {
            tx.param(0, 0.0, 0.2);
        });
        h.edit_coalesced_at(
            "E2",
            CoalesceKey::Param(1),
            t0 + Duration::from_millis(50),
            |tx| {
                tx.param(1, 0.0, 0.4);
            },
        );
        assert!(h.undo().is_some());
        h.edit_coalesced_at(
            "E3",
            CoalesceKey::Param(0),
            t0 + Duration::from_millis(100),
            |tx| {
                tx.param(0, 0.2, 0.8);
            },
        );
        assert_eq!(h.step_count(), 2, "E3 after undo must NOT coalesce into E1");
        assert_eq!(h.undo().unwrap().edits(), &[(0, 0.2)]);
        assert_eq!(h.undo().unwrap().edits(), &[(0, 0.0)]);

        // Blocker 4: Mixed capture_param_deferred + record_param preserves earliest before.
        let mut live = [0.0f64; 4];
        let mut h = History::new();
        // Order A: deferred then record_param + commit_deferred
        let tok = h.begin("deferred-then-record");
        assert!(h.capture_param_deferred(0, 0.0));
        live[0] = 0.5;
        assert!(h.record_param(0, 0.5, 1.0));
        live[0] = 1.0;
        assert!(h.commit_deferred(tok, |i| live[i as usize]));
        assert_eq!(
            h.undo().unwrap().edits(),
            &[(0, 0.0)],
            "earliest deferred before (0.0) must win on commit"
        );

        // Order B: record_param then deferred + cancel
        let mut h = History::new();
        let tok = h.begin("record-then-deferred");
        assert!(h.record_param(0, 0.0, 0.5));
        assert!(h.capture_param_deferred(0, 0.5));
        let revert = h.cancel(tok);
        assert_eq!(
            revert.edits(),
            &[(0, 0.0)],
            "earliest recorded before (0.0) must win on cancel"
        );

        // Blocker 5 + Minor 11: Net-zero drag and coalesced round-trip (and -0.0 == +0.0).
        let mut h = History::with_config(HistoryConfig {
            max_bytes: 4096,
            max_steps: 16,
            coalesce_window: Duration::from_millis(500),
        });
        assert!(!h.is_dirty());
        let tok = h.begin("noop-neg-zero");
        assert!(!h.record_param(0, -0.0, 0.0));
        assert!(!h.commit(tok));
        assert_eq!(h.step_count(), 0);
        assert!(!h.is_dirty());

        let tok = h.begin("round-trip-drag");
        assert!(h.record_param(0, 0.0, 0.5));
        assert!(h.record_param(0, 0.5, 0.0));
        assert!(!h.commit_at(tok, t0));
        assert_eq!(h.step_count(), 0, "net-zero drag must push 0 steps");
        assert!(!h.is_dirty());

        h.edit_coalesced_at("c1", CoalesceKey::Param(0), t0, |tx| {
            tx.param(0, 0.0, 0.5);
        });
        assert!(h.is_dirty());
        assert_eq!(h.step_count(), 1);
        let tok = h.begin_coalesced("c2", CoalesceKey::Param(0));
        assert!(h.record_param(0, 0.5, 0.0));
        assert!(!h.commit_at(tok, t0 + Duration::from_millis(50)));
        assert_eq!(h.step_count(), 0, "net-zero coalesce must pop empty step");
        assert!(!h.is_dirty(), "popping back to saved revision clears dirty");

        // Blocker 6: Open transaction gates undo/redo instead of silently flushing.
        h.edit("committed", |tx| {
            tx.param(0, 0.0, 0.7);
        });
        assert!(h.can_undo());
        let tok = h.begin("open-drag");
        assert!(!h.can_undo());
        assert!(!h.can_redo());
        assert_eq!(h.undo_label(), None);
        assert!(h.undo().is_none());
        assert!(h.redo().is_none());
        assert!(h.capture_param_deferred(1, 0.0));
        let _ = h.cancel(tok);
        assert!(h.can_undo());

        // Medium 9: Nested outer token writes are rejected while inner checkpoint is active.
        let outer = h.begin("outer");
        let inner = h.begin("inner");
        assert!(!h.record_param_for(outer, 0, 0.0, 0.9));
        assert!(!h.capture_param_deferred_for(outer, 0, 0.0));
        assert!(!h.record_part_for(outer, make_part_edit(&state, 0, 0, 1, 16, None)));
        assert!(h.record_param_for(inner, 1, 0.0, 0.3));
        assert_eq!(h.cancel(inner).edits(), &[(1, 0.0)]);
        assert!(!h.commit(outer));

        // Medium 10: Coalesced PartEdit respects max_bytes budget and does not grow unboundedly.
        let mut small = History::with_config(HistoryConfig {
            max_bytes: 100,
            max_steps: 4,
            coalesce_window: Duration::from_millis(500),
        });
        let custom = CoalesceKey::Custom(7);
        small.edit_coalesced_at("p1", custom, t0, |tx| {
            tx.part(make_part_edit(&state, 0, 0, 1, 60, Some(custom)));
        });
        small.edit_coalesced_at("p2", custom, t0 + Duration::from_millis(50), |tx| {
            tx.part(make_part_edit(&state, 0, 1, 2, 60, Some(custom)));
        });
        assert_eq!(
            small.step_count(),
            1,
            "second 60B part exceeds 100B max_bytes so it must not coalesce into first"
        );
        assert!(small.byte_len() <= 100);
        small.debug_assert_invariants();
    }
}
