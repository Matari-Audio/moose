//! Pure-Rust gesture-queue and host-flush transition kernel for CLAP.
//!
//! Guarantees two invariants across both default and `clap-draft` builds:
//! 1. **Unconditional host-backpressure retention**: an event refused by
//!    `clap_output_events::try_push` is never popped and discarded; it stays
//!    staged at the head until a subsequent `flush_gui_changes` call succeeds.
//! 2. **Gesture durability under queue saturation**: saturating the bounded
//!    FIFO during heavy GUI scrubbing never drops a `GestureBegin` or
//!    `GestureEnd` bracket or leaves an unmatched open gesture on the host.
//!    Open FIFO gestures reserve their closing slot up front; saturated events
//!    spill into per-parameter overflow slots that preserve exact bracket
//!    balance and the latest parameter value in strict `Begin -> Value -> End`
//!    order.
//!
//! The transition kernel ([`GestureQueueCore`]) is parameterized over a
//! zero-cost [`GestureQueueBackend`] trait:
//! - Production `moose-clap` uses [`GuiChangeQueue`] backed by [`AtomicBackend`]
//!   (lock-free, zero-allocation on the audio consumer path).
//! - Kani 0.68.0 formal proofs (`#[cfg(kani)]`) and unit tests run directly
//!   over the exact same [`GestureQueueCore`] transition logic using
//!   `LocalBackend` (plain value arrays, zero `Cell`/`RefCell`, zero atomics,
//!   zero raw C pointers, zero mocks).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

/// Default bounded FIFO capacity for GUI-initiated parameter changes.
pub(crate) const GUI_QUEUE_CAPACITY: usize = 1024;

/// Maximum events drained per `flush_gui_changes` call across Phase 1 (FIFO +
/// retry) and Phase 2 (overflow), bounding audio-thread latency while letting a
/// saturated FIFO + overflow burst drain cleanly in one flush.
pub(crate) const MAX_EVENTS_PER_FLUSH: usize = GUI_QUEUE_CAPACITY + 1 + PROD_OVERFLOW_SLOTS * 4;

/// Maximum simultaneously overflowing distinct parameters tracked lock-free
/// without heap allocation on the audio thread.
const PROD_OVERFLOW_SLOTS: usize = 256;

/// Maximum simultaneously open producer gestures tracked per instance.
const PROD_TRACK_SLOTS: usize = 256;

/// One GUI-initiated parameter change destined for CLAP output events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum GuiParamChange {
    GestureBegin(u32),
    Value(u32, f64),
    GestureEnd(u32),
}

/// Result of enqueueing a GUI gesture edge or parameter value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueOutcome {
    /// Pushed directly into the bounded chronological FIFO.
    QueuedInFifo,
    /// Preserved durably in a per-parameter overflow slot because the FIFO
    /// was saturated or already draining an overflow epoch.
    DeferredToOverflow,
    /// Nested `begin_edit` while already open, or inner `end_edit` while an
    /// outer gesture remains open (no host event emitted).
    NestedIgnored,
    /// Stray `end_edit` with no open gesture (never emits an unmatched `End`).
    UnmatchedEndIgnored,
    /// Both the FIFO and every overflow slot were occupied by other parameters:
    /// a new gesture was suppressed cleanly (and its future `end_edit` will be
    /// suppressed too), or a value fell back to host `PARAM_RESCAN_VALUES`.
    OverflowFallback,
}

impl EnqueueOutcome {
    /// Whether this operation appended one event to the chronological FIFO.
    #[cfg(feature = "clap-draft")]
    #[inline]
    pub(crate) const fn is_fifo(self) -> bool {
        matches!(self, Self::QueuedInFifo)
    }

    /// Whether the FIFO was saturated (either preserved in overflow or fell
    /// back to rescan).
    #[inline]
    pub(crate) const fn is_overflow(self) -> bool {
        matches!(self, Self::DeferredToOverflow | Self::OverflowFallback)
    }
}

/// Why [`GestureQueueCore::flush_with_limit`] stopped emitting events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FlushStop {
    /// All eligible events (up to `fifo_limit` when provided) were accepted.
    Drained,
    /// Host `try_push` returned `false`; the refused event remains staged at
    /// the head for the next flush.
    HostBackpressure { refused: GuiParamChange },
    /// Bounded audio-thread event budget was reached or Phase 2 yielded to a
    /// concurrent FIFO push; pending events remain and a follow-up flush is
    /// latched.
    BudgetExhausted,
}

/// Single-event transition outcome of [`GestureQueueCore::flush_step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FlushStep {
    Empty,
    EmittedFifo,
    EmittedOverflow,
    HostBackpressure { refused: GuiParamChange },
}

/// Summary returned by [`GestureQueueCore::flush_with_limit`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FlushOutcome {
    pub(crate) stop: FlushStop,
    /// Number of FIFO (including FIFO-originated retry) events accepted.
    pub(crate) fifo_drained: usize,
    /// Number of overflow-slot events accepted.
    pub(crate) overflow_drained: usize,
}

/// Commit action paired with an event peeked from an [`OverflowSlotState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverflowCommit {
    ClosePrior,
    Begin,
    Value { seq: u32 },
}

/// Pure-Rust bit-packed per-parameter overflow durability state.
///
/// Layout inside `u64`:
/// - bit 0: `claimed` (slot owns a `param_id`; immutable while set)
/// - bit 1: `pinned_open` (an `OverflowOpen` gesture holds this slot until `end_edit`)
/// - bit 2: `close_prior` (host currently has an open gesture that must emit `GestureEnd`)
/// - bit 3: `open_new` (an unemitted `GestureBegin` is pending after `completed_gestures`)
/// - bit 4: `has_val` (`latest_value` has an unemitted value update)
/// - bits 8..24: `completed_gestures: u16` (complete `Begin -> End` pairs queued after `close_prior`)
/// - bits 24..56: `val_seq: u32` (version counter preventing stale `has_val` clears)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OverflowSlotState(u64);

impl OverflowSlotState {
    pub(crate) const EMPTY: Self = Self(0);

    const CLAIMED_BIT: u64 = 1 << 0;
    const PINNED_OPEN_BIT: u64 = 1 << 1;
    const CLOSE_PRIOR_BIT: u64 = 1 << 2;
    const OPEN_NEW_BIT: u64 = 1 << 3;
    const HAS_VAL_BIT: u64 = 1 << 4;
    const COMPLETED_SHIFT: u32 = 8;
    const COMPLETED_MASK: u64 = 0xFFFF << Self::COMPLETED_SHIFT;
    const VAL_SEQ_SHIFT: u32 = 24;
    const VAL_SEQ_MASK: u64 = 0xFFFF_FFFF << Self::VAL_SEQ_SHIFT;

    #[inline]
    pub(crate) const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    #[inline]
    pub(crate) const fn to_bits(self) -> u64 {
        self.0
    }

    #[inline]
    pub(crate) const fn is_claimed(self) -> bool {
        (self.0 & Self::CLAIMED_BIT) != 0
    }

    #[inline]
    pub(crate) const fn is_pinned_open(self) -> bool {
        (self.0 & Self::PINNED_OPEN_BIT) != 0
    }

    #[inline]
    pub(crate) const fn close_prior(self) -> bool {
        (self.0 & Self::CLOSE_PRIOR_BIT) != 0
    }

    #[inline]
    pub(crate) const fn open_new(self) -> bool {
        (self.0 & Self::OPEN_NEW_BIT) != 0
    }

    #[inline]
    pub(crate) const fn has_val(self) -> bool {
        (self.0 & Self::HAS_VAL_BIT) != 0
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation, reason = "masked to 16 bits")]
    pub(crate) const fn completed_gestures(self) -> u16 {
        ((self.0 >> Self::COMPLETED_SHIFT) & 0xFFFF) as u16
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation, reason = "masked to 32 bits")]
    pub(crate) const fn val_seq(self) -> u32 {
        ((self.0 >> Self::VAL_SEQ_SHIFT) & 0xFFFF_FFFF) as u32
    }

    #[inline]
    pub(crate) const fn has_pending_work(self) -> bool {
        self.close_prior() || self.completed_gestures() > 0 || self.open_new() || self.has_val()
    }

    #[inline]
    pub(crate) const fn should_release(self) -> bool {
        self.is_claimed() && !self.is_pinned_open() && !self.has_pending_work()
    }

    #[inline]
    const fn with_flag(self, bit: u64, on: bool) -> Self {
        if on {
            Self(self.0 | bit)
        } else {
            Self(self.0 & !bit)
        }
    }

    #[inline]
    const fn with_completed_gestures(self, count: u16) -> Self {
        Self((self.0 & !Self::COMPLETED_MASK) | ((count as u64) << Self::COMPLETED_SHIFT))
    }

    #[inline]
    const fn with_val_seq(self, seq: u32) -> Self {
        Self((self.0 & !Self::VAL_SEQ_MASK) | ((seq as u64) << Self::VAL_SEQ_SHIFT))
    }

    /// Record a new producer `begin_edit` routed into this overflow slot.
    #[inline]
    pub(crate) const fn record_begin(self) -> Self {
        self.with_flag(
            Self::CLAIMED_BIT | Self::PINNED_OPEN_BIT | Self::OPEN_NEW_BIT,
            true,
        )
    }

    /// Record a new producer `set_value` routed into this overflow slot.
    #[inline]
    pub(crate) const fn record_value(self) -> Self {
        let next_seq = self.val_seq().wrapping_add(1);
        self.with_flag(Self::CLAIMED_BIT | Self::HAS_VAL_BIT, true)
            .with_val_seq(next_seq)
    }

    /// Record a producer `end_edit` routed into this overflow slot.
    #[inline]
    pub(crate) const fn record_end(self, clear_pinned: bool) -> Self {
        let mut next = self.with_flag(Self::CLAIMED_BIT, true);
        if clear_pinned {
            next = next.with_flag(Self::PINNED_OPEN_BIT, false);
        }
        if next.open_new() {
            let completed = next.completed_gestures().saturating_add(1);
            next.with_flag(Self::OPEN_NEW_BIT, false)
                .with_completed_gestures(completed)
        } else {
            next.with_flag(Self::CLOSE_PRIOR_BIT, true)
        }
    }

    /// Peek the next chronologically valid CLAP event from this overflow slot
    /// without mutating state (peek-before-commit).
    #[inline]
    pub(crate) const fn peek_next(
        self,
        param_id: u32,
        latest_value: f64,
    ) -> Option<(GuiParamChange, OverflowCommit)> {
        if !self.is_claimed() {
            return None;
        }
        if self.close_prior() {
            // Keep the latest value strictly inside the closing gesture when
            // no newer gesture follows behind it.
            if self.has_val() && self.completed_gestures() == 0 && !self.open_new() {
                return Some((
                    GuiParamChange::Value(param_id, latest_value),
                    OverflowCommit::Value {
                        seq: self.val_seq(),
                    },
                ));
            }
            return Some((
                GuiParamChange::GestureEnd(param_id),
                OverflowCommit::ClosePrior,
            ));
        }
        if self.completed_gestures() > 0 || self.open_new() {
            return Some((
                GuiParamChange::GestureBegin(param_id),
                OverflowCommit::Begin,
            ));
        }
        if self.has_val() {
            return Some((
                GuiParamChange::Value(param_id, latest_value),
                OverflowCommit::Value {
                    seq: self.val_seq(),
                },
            ));
        }
        None
    }

    /// Commit an accepted host event against the live slot state.
    ///
    /// Self-heals under concurrent producer transitions (for example, if the
    /// producer closed an `open_new` gesture while `GestureBegin` was in
    /// flight, `completed_gestures > 0` transitions cleanly into `close_prior`).
    #[inline]
    pub(crate) const fn commit(self, kind: OverflowCommit) -> Self {
        let next = match kind {
            OverflowCommit::ClosePrior => self.with_flag(Self::CLOSE_PRIOR_BIT, false),
            OverflowCommit::Begin => {
                let completed = self.completed_gestures();
                if completed > 0 {
                    self.with_completed_gestures(completed - 1)
                        .with_flag(Self::CLOSE_PRIOR_BIT, true)
                } else {
                    self.with_flag(Self::OPEN_NEW_BIT, false)
                }
            }
            OverflowCommit::Value { seq } => {
                if self.val_seq() == seq {
                    self.with_flag(Self::HAS_VAL_BIT, false)
                } else {
                    self
                }
            }
        };
        if next.should_release() {
            Self::EMPTY
        } else {
            next
        }
    }
}

/// Producer-side location of an open gesture for a single parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GestureLoc {
    /// `GestureBegin` was pushed to FIFO, reserving 1 slot in `open_in_fifo`.
    FifoOpen,
    /// `GestureBegin` was routed to the pinned overflow slot at `slot_idx`.
    OverflowOpen { slot_idx: usize },
    /// Both FIFO and every overflow slot were occupied on `begin_edit`; the
    /// matching `end_edit` is also suppressed so no unmatched `End` is emitted.
    Suppressed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TrackEntry {
    active: bool,
    param_id: u32,
    depth: u16,
    loc: Option<GestureLoc>,
}

/// Producer-only gesture-depth and FIFO-reservation tracker.
///
/// Never touched by the audio consumer thread.
#[derive(Clone, Copy)]
pub(crate) struct ProducerTracks<S> {
    entries: S,
    open_in_fifo: usize,
}

impl<S: AsRef<[TrackEntry]> + AsMut<[TrackEntry]>> ProducerTracks<S> {
    pub(crate) fn new(entries: S) -> Self {
        Self {
            entries,
            open_in_fifo: 0,
        }
    }

    fn find(&self, param_id: u32) -> Option<usize> {
        let slice = self.entries.as_ref();
        let mut idx = 0;
        while idx < slice.len() {
            if slice[idx].active && slice[idx].param_id == param_id {
                return Some(idx);
            }
            idx += 1;
        }
        None
    }

    fn has_free_slot(&self) -> bool {
        let slice = self.entries.as_ref();
        let mut idx = 0;
        while idx < slice.len() {
            if !slice[idx].active {
                return true;
            }
            idx += 1;
        }
        false
    }

    fn alloc(&mut self, param_id: u32, loc: GestureLoc) -> bool {
        let slice = self.entries.as_mut();
        let mut idx = 0;
        while idx < slice.len() {
            if !slice[idx].active {
                slice[idx] = TrackEntry {
                    active: true,
                    param_id,
                    depth: 1,
                    loc: Some(loc),
                };
                return true;
            }
            idx += 1;
        }
        false
    }

    fn entry_mut(&mut self, idx: usize) -> &mut TrackEntry {
        &mut self.entries.as_mut()[idx]
    }
}

/// Producer mutation to apply atomically to an overflow slot.
#[derive(Clone, Copy, Debug)]
pub(crate) enum OverflowMutation {
    Begin,
    Value(f64),
    End { clear_pinned: bool },
}

/// Shared FIFO + retry + overflow storage operations used by [`GestureQueueCore`].
pub(crate) trait GestureQueueStore {
    fn fifo_capacity(&self) -> usize;
    fn fifo_len(&self) -> usize;
    fn fifo_is_empty(&self) -> bool {
        self.fifo_len() == 0
    }
    fn push_fifo(&mut self, change: GuiParamChange) -> Result<(), GuiParamChange>;
    fn pop_fifo(&mut self) -> Option<GuiParamChange>;

    fn has_retry(&self) -> bool;
    fn take_retry(&mut self) -> Option<GuiParamChange>;
    fn put_retry(&mut self, change: GuiParamChange);

    fn set_retry_pending(&mut self, pending: bool);
    #[cfg(any(test, kani, feature = "clap-draft"))]
    fn is_retry_pending(&self) -> bool;
    fn take_retry_pending(&mut self) -> bool;

    fn overflow_slot_count(&self) -> usize;
    fn has_claimed_overflow(&self) -> bool;
    fn has_pending_overflow(&self) -> bool;
    fn overflow_record_for_param(
        &mut self,
        param_id: u32,
        mutation: OverflowMutation,
    ) -> Option<usize>;
    fn overflow_record_at_slot(
        &mut self,
        slot_idx: usize,
        param_id: u32,
        mutation: OverflowMutation,
    );
    fn peek_overflow(&self, slot_idx: usize) -> Option<(GuiParamChange, OverflowCommit)>;
    fn commit_overflow(&mut self, slot_idx: usize, commit: OverflowCommit);
}

/// Backend pairing a [`GestureQueueStore`] with producer-side track access.
pub(crate) trait GestureQueueBackend {
    type Store: GestureQueueStore;
    type TrackStorage: AsRef<[TrackEntry]> + AsMut<[TrackEntry]>;

    fn store(&self) -> &Self::Store;
    fn store_mut(&mut self) -> &mut Self::Store;
    fn with_producer<R>(
        &mut self,
        f: impl FnOnce(&mut ProducerTracks<Self::TrackStorage>, &mut Self::Store) -> R,
    ) -> R;
}

/// Pure-Rust gesture-queue & host-flush transition kernel.
pub(crate) struct GestureQueueCore<B: GestureQueueBackend> {
    backend: B,
}

impl<B: GestureQueueBackend> GestureQueueCore<B> {
    pub(crate) const fn from_backend(backend: B) -> Self {
        Self { backend }
    }

    /// Producer: start a parameter gesture for `param_id`.
    ///
    /// Guarantees:
    /// - Never emits a duplicate `GestureBegin` while `param_id` is already open.
    /// - Only admits a FIFO `GestureBegin` when at least 2 slots remain beyond
    ///   existing reservations (`fifo_len + open_in_fifo + 2 <= cap`), so its
    ///   matching `GestureEnd` is always guaranteed a slot.
    /// - Under FIFO saturation, durably opens the gesture in a pinned overflow
    ///   slot so neither `Begin` nor `End` is silently lost.
    pub(crate) fn begin_edit(&mut self, param_id: u32) -> EnqueueOutcome {
        self.backend.with_producer(|tracks, store| {
            if let Some(idx) = tracks.find(param_id) {
                let entry = tracks.entry_mut(idx);
                entry.depth = entry.depth.saturating_add(1);
                return EnqueueOutcome::NestedIgnored;
            }

            let cap = store.fifo_capacity();
            let fifo_has_pair_room = !store.has_pending_overflow()
                && store
                    .fifo_len()
                    .saturating_add(tracks.open_in_fifo)
                    .saturating_add(2)
                    <= cap;

            if fifo_has_pair_room && tracks.alloc(param_id, GestureLoc::FifoOpen) {
                if store
                    .push_fifo(GuiParamChange::GestureBegin(param_id))
                    .is_ok()
                {
                    tracks.open_in_fifo += 1;
                    return EnqueueOutcome::QueuedInFifo;
                }
                if let Some(idx) = tracks.find(param_id) {
                    *tracks.entry_mut(idx) = TrackEntry::default();
                }
            }

            if tracks.has_free_slot()
                && let Some(slot_idx) =
                    store.overflow_record_for_param(param_id, OverflowMutation::Begin)
            {
                let _ = tracks.alloc(param_id, GestureLoc::OverflowOpen { slot_idx });
                return EnqueueOutcome::DeferredToOverflow;
            }

            let _ = tracks.alloc(param_id, GestureLoc::Suppressed);
            EnqueueOutcome::OverflowFallback
        })
    }

    /// Producer: record a plain parameter value for `param_id`.
    ///
    /// Never consumes FIFO slots reserved for currently open gestures'
    /// `GestureEnd` brackets. Under saturation, coalesces to the latest plain
    /// value in `param_id`'s overflow slot.
    pub(crate) fn set_value(&mut self, param_id: u32, plain: f64) -> EnqueueOutcome {
        self.backend.with_producer(|tracks, store| {
            if let Some(idx) = tracks.find(param_id) {
                match tracks.entries.as_ref()[idx].loc {
                    Some(GestureLoc::OverflowOpen { slot_idx }) => {
                        store.overflow_record_at_slot(
                            slot_idx,
                            param_id,
                            OverflowMutation::Value(plain),
                        );
                        return EnqueueOutcome::DeferredToOverflow;
                    }
                    Some(GestureLoc::Suppressed) => {
                        return EnqueueOutcome::OverflowFallback;
                    }
                    Some(GestureLoc::FifoOpen) | None => {}
                }
            }

            let cap = store.fifo_capacity();
            let fifo_has_room = !store.has_pending_overflow()
                && store
                    .fifo_len()
                    .saturating_add(tracks.open_in_fifo)
                    .saturating_add(1)
                    <= cap;

            if fifo_has_room
                && store
                    .push_fifo(GuiParamChange::Value(param_id, plain))
                    .is_ok()
            {
                return EnqueueOutcome::QueuedInFifo;
            }

            if store
                .overflow_record_for_param(param_id, OverflowMutation::Value(plain))
                .is_some()
            {
                EnqueueOutcome::DeferredToOverflow
            } else {
                EnqueueOutcome::OverflowFallback
            }
        })
    }

    /// Producer: end a parameter gesture for `param_id`.
    ///
    /// Guarantees:
    /// - Ignores stray `end_edit` calls when `param_id` is not open (nesting
    ///   depth never goes negative).
    /// - Every admitted `GestureBegin` (whether FIFO or overflow) is
    ///   mathematically guaranteed to deliver its matching `GestureEnd`.
    pub(crate) fn end_edit(&mut self, param_id: u32) -> EnqueueOutcome {
        self.backend.with_producer(|tracks, store| {
            let Some(idx) = tracks.find(param_id) else {
                return EnqueueOutcome::UnmatchedEndIgnored;
            };
            let entry = tracks.entry_mut(idx);
            if entry.depth > 1 {
                entry.depth -= 1;
                return EnqueueOutcome::NestedIgnored;
            }
            let loc = entry.loc;
            *entry = TrackEntry::default();

            match loc {
                Some(GestureLoc::Suppressed) | None => EnqueueOutcome::OverflowFallback,
                Some(GestureLoc::OverflowOpen { slot_idx }) => {
                    store.overflow_record_at_slot(
                        slot_idx,
                        param_id,
                        OverflowMutation::End { clear_pinned: true },
                    );
                    EnqueueOutcome::DeferredToOverflow
                }
                Some(GestureLoc::FifoOpen) => {
                    tracks.open_in_fifo = tracks.open_in_fifo.saturating_sub(1);
                    if store.has_pending_overflow()
                        && store
                            .overflow_record_for_param(
                                param_id,
                                OverflowMutation::End {
                                    clear_pinned: false,
                                },
                            )
                            .is_some()
                    {
                        return EnqueueOutcome::DeferredToOverflow;
                    }
                    if store
                        .push_fifo(GuiParamChange::GestureEnd(param_id))
                        .is_ok()
                    {
                        EnqueueOutcome::QueuedInFifo
                    } else {
                        let _ = store.overflow_record_for_param(
                            param_id,
                            OverflowMutation::End {
                                clear_pinned: false,
                            },
                        );
                        EnqueueOutcome::DeferredToOverflow
                    }
                }
            }
        })
    }

    /// Attempt to emit a single pending event (retry slot -> FIFO -> overflow
    /// slot) using peek-before-commit semantics.
    ///
    /// Never discards an event when `try_push` returns `false`.
    pub(crate) fn flush_step(
        &mut self,
        allow_fifo: bool,
        allow_overflow: bool,
        mut try_push: impl FnMut(GuiParamChange) -> bool,
    ) -> FlushStep {
        let store = self.backend.store_mut();
        if allow_fifo && let Some(change) = store.take_retry().or_else(|| store.pop_fifo()) {
            if !try_push(change) {
                store.put_retry(change);
                store.set_retry_pending(true);
                return FlushStep::HostBackpressure { refused: change };
            }
            return FlushStep::EmittedFifo;
        }

        if !allow_overflow
            || store.has_retry()
            || !store.fifo_is_empty()
            || !store.has_claimed_overflow()
        {
            return FlushStep::Empty;
        }

        let slot_count = store.overflow_slot_count();
        let mut slot_idx = 0;
        while slot_idx < slot_count {
            if let Some((change, commit)) = store.peek_overflow(slot_idx) {
                // Re-check retry/FIFO *after* `peek_overflow`'s Acquire load so
                // a concurrent producer pushing `Begin(p)` to FIFO and `End(p)`
                // to overflow can never emit `End(p)` before `Begin(p)`.
                if store.has_retry() || !store.fifo_is_empty() {
                    store.set_retry_pending(true);
                    return FlushStep::Empty;
                }
                if !try_push(change) {
                    store.set_retry_pending(true);
                    return FlushStep::HostBackpressure { refused: change };
                }
                store.commit_overflow(slot_idx, commit);
                return FlushStep::EmittedOverflow;
            }
            slot_idx += 1;
        }

        FlushStep::Empty
    }

    /// Lock-free audio/flush consumer: drain staged retry events, then FIFO
    /// events (up to `fifo_limit`), then overflow slots (while `allow_overflow`
    /// permits and retry + FIFO remain empty), bounded to `total_budget` total
    /// emitted events when specified.
    ///
    /// Never discards an event when `try_push` returns `false`, and latches
    /// `retry_pending` whenever backpressure, budget exhaustion, or concurrent
    /// FIFO preemption leaves work pending.
    pub(crate) fn flush_with_limit(
        &mut self,
        fifo_limit: Option<usize>,
        mut allow_overflow: impl FnMut(usize) -> bool,
        total_budget: Option<usize>,
        mut try_push: impl FnMut(GuiParamChange) -> bool,
    ) -> FlushOutcome {
        let mut fifo_drained = 0usize;
        let mut overflow_drained = 0usize;

        // Phase 1: Drain unconditional retry slot first, then FIFO in order.
        // Bounded to `fifo_capacity() + 1` (and `total_budget` if smaller) so a
        // runaway producer can never starve the audio callback.
        let phase1_cap = self.backend.store().fifo_capacity().saturating_add(1);
        let mut max_fifo_steps = fifo_limit.map_or(phase1_cap, |limit| limit.min(phase1_cap));
        if let Some(budget) = total_budget {
            max_fifo_steps = max_fifo_steps.min(budget);
        }
        while fifo_drained < max_fifo_steps {
            match self.flush_step(true, false, &mut try_push) {
                FlushStep::Empty => break,
                FlushStep::EmittedFifo => fifo_drained += 1,
                FlushStep::EmittedOverflow => {}
                FlushStep::HostBackpressure { refused } => {
                    return FlushOutcome {
                        stop: FlushStop::HostBackpressure { refused },
                        fifo_drained,
                        overflow_drained,
                    };
                }
            }
        }

        // Phase 2: Drain overflow slots ONLY while retry and FIFO remain empty
        // and no undo-group Begin gate blocks overflow emission.
        let store = self.backend.store_mut();
        if !allow_overflow(fifo_drained) {
            return FlushOutcome {
                stop: FlushStop::Drained,
                fifo_drained,
                overflow_drained,
            };
        }
        if store.has_retry() || !store.fifo_is_empty() {
            if total_budget.is_some_and(|budget| fifo_drained >= budget) {
                store.set_retry_pending(true);
                return FlushOutcome {
                    stop: FlushStop::BudgetExhausted,
                    fifo_drained,
                    overflow_drained,
                };
            }
            return FlushOutcome {
                stop: FlushStop::Drained,
                fifo_drained,
                overflow_drained,
            };
        }
        if !store.has_claimed_overflow() {
            store.set_retry_pending(false);
            return FlushOutcome {
                stop: FlushStop::Drained,
                fifo_drained,
                overflow_drained,
            };
        }

        let slot_count = store.overflow_slot_count();
        let mut slot_idx = 0;
        while slot_idx < slot_count {
            while let Some((change, commit)) = store.peek_overflow(slot_idx) {
                // Re-check FIFO/retry and live Begin gate *after* the Acquire
                // load inside `peek_overflow` so concurrent producers can never
                // have an overflow event overtake a FIFO event or an undelivered
                // `UndoOp::Begin`.
                if !allow_overflow(fifo_drained) {
                    return FlushOutcome {
                        stop: FlushStop::Drained,
                        fifo_drained,
                        overflow_drained,
                    };
                }
                if store.has_retry() || !store.fifo_is_empty() {
                    store.set_retry_pending(true);
                    return FlushOutcome {
                        stop: FlushStop::BudgetExhausted,
                        fifo_drained,
                        overflow_drained,
                    };
                }
                if total_budget
                    .is_some_and(|budget| fifo_drained.saturating_add(overflow_drained) >= budget)
                {
                    store.set_retry_pending(true);
                    return FlushOutcome {
                        stop: FlushStop::BudgetExhausted,
                        fifo_drained,
                        overflow_drained,
                    };
                }
                if !try_push(change) {
                    store.set_retry_pending(true);
                    return FlushOutcome {
                        stop: FlushStop::HostBackpressure { refused: change },
                        fifo_drained,
                        overflow_drained,
                    };
                }
                store.commit_overflow(slot_idx, commit);
                overflow_drained += 1;
            }
            slot_idx += 1;
        }

        if !store.has_retry() && store.fifo_is_empty() && !store.has_pending_overflow() {
            store.set_retry_pending(false);
        }

        FlushOutcome {
            stop: FlushStop::Drained,
            fifo_drained,
            overflow_drained,
        }
    }

    /// Number of queued FIFO events plus any held retry event.
    #[cfg(feature = "clap-draft")]
    #[inline]
    pub(crate) fn fifo_and_retry_len(&self) -> usize {
        let store = self.backend.store();
        store
            .fifo_len()
            .saturating_add(usize::from(store.has_retry()))
    }

    /// Whether a refused FIFO or overflow event (or budget pause) awaits retry.
    #[cfg(any(test, kani, feature = "clap-draft"))]
    #[inline]
    pub(crate) fn has_pending_retry(&self) -> bool {
        let store = self.backend.store();
        store.has_retry() || store.is_retry_pending()
    }

    /// Consume the latched retry-wakeup flag (called on the main thread when
    /// scheduling a follow-up `request_flush` / `request_process`).
    #[inline]
    pub(crate) fn take_retry_pending(&mut self) -> bool {
        let store = self.backend.store_mut();
        let latched = store.take_retry_pending();
        latched || store.has_retry()
    }

    /// Whether any overflow slot currently has undrained work.
    #[cfg(feature = "clap-draft")]
    #[inline]
    pub(crate) fn has_pending_overflow(&self) -> bool {
        self.backend.store().has_pending_overflow()
    }

    /// Whether retry, FIFO, and all overflow slots have no pending events to emit.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        let store = self.backend.store();
        !store.has_retry() && store.fifo_is_empty() && !store.has_pending_overflow()
    }
}

// ---------------------------------------------------------------------------
// Production lock-free concurrent backend (`AtomicBackend` / `GuiChangeQueue`)
// ---------------------------------------------------------------------------

struct AtomicOverflowSlot {
    param_id: AtomicU32,
    value_bits: AtomicU64,
    state: AtomicU64,
}

impl AtomicOverflowSlot {
    const fn new() -> Self {
        Self {
            param_id: AtomicU32::new(0),
            value_bits: AtomicU64::new(0),
            state: AtomicU64::new(OverflowSlotState::EMPTY.to_bits()),
        }
    }
}

/// Lock-free audio consumer + serialized GUI producer storage.
///
/// All large tables (`fifo`, `overflow`, `tracks`) are heap-allocated once at
/// instance creation so stack frames stay tiny (`<= 64 KiB` stack budget) and
/// the audio `flush_gui_changes` path performs zero allocations and zero locks.
struct AtomicBackend {
    fifo: crossbeam_queue::ArrayQueue<GuiParamChange>,
    retry: crossbeam_queue::ArrayQueue<GuiParamChange>,
    retry_pending: AtomicBool,
    overflow: Box<[AtomicOverflowSlot]>,
    claimed_overflow_count: AtomicUsize,
    tracks: Mutex<ProducerTracks<Box<[TrackEntry]>>>,
}

impl AtomicBackend {
    fn new(fifo_capacity: usize) -> Self {
        let overflow: Vec<AtomicOverflowSlot> = (0..PROD_OVERFLOW_SLOTS)
            .map(|_| AtomicOverflowSlot::new())
            .collect();
        let tracks = vec![TrackEntry::default(); PROD_TRACK_SLOTS].into_boxed_slice();
        Self {
            fifo: crossbeam_queue::ArrayQueue::new(fifo_capacity),
            retry: crossbeam_queue::ArrayQueue::new(1),
            retry_pending: AtomicBool::new(false),
            overflow: overflow.into_boxed_slice(),
            claimed_overflow_count: AtomicUsize::new(0),
            tracks: Mutex::new(ProducerTracks::new(tracks)),
        }
    }

    fn apply_overflow_mutation_on_slot(
        &self,
        slot_idx: usize,
        param_id: u32,
        mutation: OverflowMutation,
    ) {
        let slot = &self.overflow[slot_idx];
        loop {
            let cur_bits = slot.state.load(Ordering::Acquire);
            let cur = OverflowSlotState::from_bits(cur_bits);
            if !cur.is_claimed() {
                // Only the producer (serialized under `tracks` mutex) can ever
                // transition `EMPTY -> claimed`, so claiming here is race-free.
                slot.param_id.store(param_id, Ordering::Relaxed);
                let fresh = match mutation {
                    OverflowMutation::Begin => OverflowSlotState::EMPTY.record_begin(),
                    OverflowMutation::Value(plain) => {
                        slot.value_bits.store(plain.to_bits(), Ordering::Release);
                        OverflowSlotState::EMPTY.record_value()
                    }
                    OverflowMutation::End { clear_pinned } => {
                        OverflowSlotState::EMPTY.record_end(clear_pinned)
                    }
                };
                self.claimed_overflow_count.fetch_add(1, Ordering::AcqRel);
                slot.state.store(fresh.to_bits(), Ordering::Release);
                return;
            }
            if let OverflowMutation::Value(plain) = mutation {
                slot.value_bits.store(plain.to_bits(), Ordering::Release);
            }
            let next = match mutation {
                OverflowMutation::Begin => cur.record_begin(),
                OverflowMutation::Value(_) => cur.record_value(),
                OverflowMutation::End { clear_pinned } => cur.record_end(clear_pinned),
            };
            if slot
                .state
                .compare_exchange_weak(
                    cur_bits,
                    next.to_bits(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return;
            }
        }
    }
}

impl GestureQueueStore for &AtomicBackend {
    #[inline]
    fn fifo_capacity(&self) -> usize {
        self.fifo.capacity()
    }

    #[inline]
    fn fifo_len(&self) -> usize {
        self.fifo.len()
    }

    #[inline]
    fn fifo_is_empty(&self) -> bool {
        self.fifo.is_empty()
    }

    #[inline]
    fn push_fifo(&mut self, change: GuiParamChange) -> Result<(), GuiParamChange> {
        self.fifo.push(change)
    }

    #[inline]
    fn pop_fifo(&mut self) -> Option<GuiParamChange> {
        self.fifo.pop()
    }

    #[inline]
    fn has_retry(&self) -> bool {
        !self.retry.is_empty()
    }

    #[inline]
    fn take_retry(&mut self) -> Option<GuiParamChange> {
        self.retry.pop()
    }

    #[inline]
    fn put_retry(&mut self, change: GuiParamChange) {
        let _ = self.retry.push(change);
    }

    #[inline]
    fn set_retry_pending(&mut self, pending: bool) {
        self.retry_pending.store(pending, Ordering::Release);
    }

    #[cfg(any(test, kani, feature = "clap-draft"))]
    #[inline]
    fn is_retry_pending(&self) -> bool {
        self.retry_pending.load(Ordering::Acquire)
    }

    #[inline]
    fn take_retry_pending(&mut self) -> bool {
        self.retry_pending.swap(false, Ordering::AcqRel)
    }

    #[inline]
    fn overflow_slot_count(&self) -> usize {
        self.overflow.len()
    }

    #[inline]
    fn has_claimed_overflow(&self) -> bool {
        self.claimed_overflow_count.load(Ordering::Acquire) > 0
    }

    #[inline]
    fn has_pending_overflow(&self) -> bool {
        if self.claimed_overflow_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.overflow.iter().any(|slot| {
            OverflowSlotState::from_bits(slot.state.load(Ordering::Acquire)).has_pending_work()
        })
    }

    fn overflow_record_for_param(
        &mut self,
        param_id: u32,
        mutation: OverflowMutation,
    ) -> Option<usize> {
        let mut first_free = None;
        for (idx, slot) in self.overflow.iter().enumerate() {
            let state = OverflowSlotState::from_bits(slot.state.load(Ordering::Acquire));
            if state.is_claimed() {
                if slot.param_id.load(Ordering::Relaxed) == param_id {
                    self.apply_overflow_mutation_on_slot(idx, param_id, mutation);
                    return Some(idx);
                }
            } else if first_free.is_none() {
                first_free = Some(idx);
            }
        }
        let idx = first_free?;
        self.apply_overflow_mutation_on_slot(idx, param_id, mutation);
        Some(idx)
    }

    fn overflow_record_at_slot(
        &mut self,
        slot_idx: usize,
        param_id: u32,
        mutation: OverflowMutation,
    ) {
        self.apply_overflow_mutation_on_slot(slot_idx, param_id, mutation);
    }

    fn peek_overflow(&self, slot_idx: usize) -> Option<(GuiParamChange, OverflowCommit)> {
        let slot = &self.overflow[slot_idx];
        let state = OverflowSlotState::from_bits(slot.state.load(Ordering::Acquire));
        if !state.has_pending_work() {
            return None;
        }
        // `param_id` is immutable while `state.is_claimed()` (only this single
        // consumer can transition `claimed -> EMPTY`).
        let param_id = slot.param_id.load(Ordering::Relaxed);
        let value = f64::from_bits(slot.value_bits.load(Ordering::Acquire));
        state.peek_next(param_id, value)
    }

    fn commit_overflow(&mut self, slot_idx: usize, commit: OverflowCommit) {
        let slot = &self.overflow[slot_idx];
        loop {
            let cur_bits = slot.state.load(Ordering::Acquire);
            let cur = OverflowSlotState::from_bits(cur_bits);
            let next = cur.commit(commit);
            if slot
                .state
                .compare_exchange_weak(
                    cur_bits,
                    next.to_bits(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                if cur.is_claimed() && !next.is_claimed() {
                    self.claimed_overflow_count.fetch_sub(1, Ordering::AcqRel);
                }
                return;
            }
        }
    }
}

impl<'a> GestureQueueBackend for &'a AtomicBackend {
    type Store = &'a AtomicBackend;
    type TrackStorage = Box<[TrackEntry]>;

    #[inline]
    fn store(&self) -> &Self::Store {
        self
    }

    #[inline]
    fn store_mut(&mut self) -> &mut Self::Store {
        self
    }

    fn with_producer<R>(
        &mut self,
        f: impl FnOnce(&mut ProducerTracks<Self::TrackStorage>, &mut Self::Store) -> R,
    ) -> R {
        let mut guard = self.tracks.lock().unwrap_or_else(PoisonError::into_inner);
        let mut store_ref: &'a AtomicBackend = self;
        f(&mut guard, &mut store_ref)
    }
}

/// Production GUI → host gesture & parameter change queue.
///
/// Thin `&self` facade delegating every transition to [`GestureQueueCore`].
pub(crate) struct GuiChangeQueue {
    backend: AtomicBackend,
}

impl GuiChangeQueue {
    /// Allocate a new production queue with bounded FIFO capacity `fifo_capacity`.
    pub(crate) fn new(fifo_capacity: usize) -> Self {
        Self {
            backend: AtomicBackend::new(fifo_capacity),
        }
    }

    #[inline]
    pub(crate) fn begin_edit(&self, param_id: u32) -> EnqueueOutcome {
        GestureQueueCore::from_backend(&self.backend).begin_edit(param_id)
    }

    #[inline]
    pub(crate) fn set_value(&self, param_id: u32, plain: f64) -> EnqueueOutcome {
        GestureQueueCore::from_backend(&self.backend).set_value(param_id, plain)
    }

    #[inline]
    pub(crate) fn end_edit(&self, param_id: u32) -> EnqueueOutcome {
        GestureQueueCore::from_backend(&self.backend).end_edit(param_id)
    }

    #[inline]
    pub(crate) fn flush_with_limit(
        &self,
        fifo_limit: Option<usize>,
        allow_overflow: impl FnMut(usize) -> bool,
        total_budget: Option<usize>,
        try_push: impl FnMut(GuiParamChange) -> bool,
    ) -> FlushOutcome {
        GestureQueueCore::from_backend(&self.backend).flush_with_limit(
            fifo_limit,
            allow_overflow,
            total_budget,
            try_push,
        )
    }

    #[cfg(feature = "clap-draft")]
    #[inline]
    pub(crate) fn fifo_and_retry_len(&self) -> usize {
        GestureQueueCore::from_backend(&self.backend).fifo_and_retry_len()
    }

    #[cfg(any(test, kani, feature = "clap-draft"))]
    #[inline]
    pub(crate) fn has_pending_retry(&self) -> bool {
        GestureQueueCore::from_backend(&self.backend).has_pending_retry()
    }

    #[inline]
    pub(crate) fn take_retry_pending(&self) -> bool {
        GestureQueueCore::from_backend(&self.backend).take_retry_pending()
    }

    #[cfg(feature = "clap-draft")]
    #[inline]
    pub(crate) fn has_pending_overflow(&self) -> bool {
        GestureQueueCore::from_backend(&self.backend).has_pending_overflow()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        GestureQueueCore::from_backend(&self.backend).is_empty()
    }

    /// Test-only helper: push a raw `GuiParamChange` directly into the FIFO.
    #[cfg(test)]
    pub(crate) fn push(&self, change: GuiParamChange) -> Result<(), GuiParamChange> {
        self.backend.fifo.push(change)
    }

    /// Test-only helper: pop the next single event from retry -> FIFO -> overflow.
    #[cfg(test)]
    pub(crate) fn pop(&self) -> Option<GuiParamChange> {
        let mut out = None;
        let _ = GestureQueueCore::from_backend(&self.backend).flush_step(true, true, |ev| {
            out = Some(ev);
            true
        });
        out
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust plain-value local backend (`LocalBackend`) for Kani & unit tests
// ---------------------------------------------------------------------------

#[cfg(any(test, kani))]
mod local_backend {
    use super::*;

    #[derive(Clone, Copy)]
    struct LocalOverflowSlot {
        param_id: u32,
        value: f64,
        state: OverflowSlotState,
    }

    impl LocalOverflowSlot {
        const EMPTY: Self = Self {
            param_id: 0,
            value: 0.0,
            state: OverflowSlotState::EMPTY,
        };
    }

    /// Pure-Rust plain-value storage (zero `Cell`, zero `RefCell`, zero
    /// atomics, zero `unsafe`) for CBMC / Kani 0.68.0 symbolic verification.
    pub(crate) struct LocalStore<const CAP: usize, const OVERFLOW_SLOTS: usize> {
        fifo_buf: [Option<GuiParamChange>; CAP],
        fifo_head: usize,
        fifo_len: usize,
        retry: Option<GuiParamChange>,
        retry_pending: bool,
        overflow: [LocalOverflowSlot; OVERFLOW_SLOTS],
        claimed_overflow_count: usize,
    }

    impl<const CAP: usize, const OVERFLOW_SLOTS: usize> LocalStore<CAP, OVERFLOW_SLOTS> {
        const fn new() -> Self {
            Self {
                fifo_buf: [None; CAP],
                fifo_head: 0,
                fifo_len: 0,
                retry: None,
                retry_pending: false,
                overflow: [LocalOverflowSlot::EMPTY; OVERFLOW_SLOTS],
                claimed_overflow_count: 0,
            }
        }

        #[cfg(test)]
        pub(super) const fn fifo_head(&self) -> usize {
            self.fifo_head
        }

        #[cfg(test)]
        pub(super) const fn has_multi_gesture_overflow(&self) -> bool {
            let mut i = 0;
            while i < OVERFLOW_SLOTS {
                let s = self.overflow[i].state;
                if s.is_claimed() && s.close_prior() && s.completed_gestures() >= 1 {
                    return true;
                }
                i += 1;
            }
            false
        }

        fn apply_mutation(&mut self, slot_idx: usize, param_id: u32, mutation: OverflowMutation) {
            let slot = &mut self.overflow[slot_idx];
            if !slot.state.is_claimed() {
                slot.param_id = param_id;
                slot.state = match mutation {
                    OverflowMutation::Begin => OverflowSlotState::EMPTY.record_begin(),
                    OverflowMutation::Value(plain) => {
                        slot.value = plain;
                        OverflowSlotState::EMPTY.record_value()
                    }
                    OverflowMutation::End { clear_pinned } => {
                        OverflowSlotState::EMPTY.record_end(clear_pinned)
                    }
                };
                self.claimed_overflow_count += 1;
                return;
            }
            if let OverflowMutation::Value(plain) = mutation {
                slot.value = plain;
            }
            slot.state = match mutation {
                OverflowMutation::Begin => slot.state.record_begin(),
                OverflowMutation::Value(_) => slot.state.record_value(),
                OverflowMutation::End { clear_pinned } => slot.state.record_end(clear_pinned),
            };
        }
    }

    impl<const CAP: usize, const OVERFLOW_SLOTS: usize> GestureQueueStore
        for LocalStore<CAP, OVERFLOW_SLOTS>
    {
        fn fifo_capacity(&self) -> usize {
            CAP
        }

        fn fifo_len(&self) -> usize {
            self.fifo_len
        }

        fn push_fifo(&mut self, change: GuiParamChange) -> Result<(), GuiParamChange> {
            if self.fifo_len >= CAP {
                return Err(change);
            }
            let sum = self.fifo_head + self.fifo_len;
            let tail = if sum >= CAP { sum - CAP } else { sum };
            self.fifo_buf[tail] = Some(change);
            self.fifo_len += 1;
            Ok(())
        }

        fn pop_fifo(&mut self) -> Option<GuiParamChange> {
            if self.fifo_len == 0 {
                return None;
            }
            let head = self.fifo_head;
            let item = self.fifo_buf[head].take();
            self.fifo_head = if head + 1 == CAP { 0 } else { head + 1 };
            self.fifo_len -= 1;
            item
        }

        fn has_retry(&self) -> bool {
            self.retry.is_some()
        }

        fn take_retry(&mut self) -> Option<GuiParamChange> {
            self.retry.take()
        }

        fn put_retry(&mut self, change: GuiParamChange) {
            self.retry = Some(change);
        }

        fn set_retry_pending(&mut self, pending: bool) {
            self.retry_pending = pending;
        }

        #[cfg(any(test, kani, feature = "clap-draft"))]
        fn is_retry_pending(&self) -> bool {
            self.retry_pending
        }

        fn take_retry_pending(&mut self) -> bool {
            let was = self.retry_pending;
            self.retry_pending = false;
            was
        }

        fn overflow_slot_count(&self) -> usize {
            OVERFLOW_SLOTS
        }

        fn has_claimed_overflow(&self) -> bool {
            self.claimed_overflow_count > 0
        }

        fn has_pending_overflow(&self) -> bool {
            if self.claimed_overflow_count == 0 {
                return false;
            }
            let mut idx = 0;
            while idx < OVERFLOW_SLOTS {
                if self.overflow[idx].state.has_pending_work() {
                    return true;
                }
                idx += 1;
            }
            false
        }

        fn overflow_record_for_param(
            &mut self,
            param_id: u32,
            mutation: OverflowMutation,
        ) -> Option<usize> {
            let mut first_free = None;
            let mut found = None;
            let mut idx = 0;
            while idx < OVERFLOW_SLOTS {
                let slot = &self.overflow[idx];
                if slot.state.is_claimed() {
                    if slot.param_id == param_id {
                        found = Some(idx);
                        break;
                    }
                } else if first_free.is_none() {
                    first_free = Some(idx);
                }
                idx += 1;
            }
            let target = found.or(first_free)?;
            self.apply_mutation(target, param_id, mutation);
            Some(target)
        }

        fn overflow_record_at_slot(
            &mut self,
            slot_idx: usize,
            param_id: u32,
            mutation: OverflowMutation,
        ) {
            self.apply_mutation(slot_idx, param_id, mutation);
        }

        fn peek_overflow(&self, slot_idx: usize) -> Option<(GuiParamChange, OverflowCommit)> {
            let slot = &self.overflow[slot_idx];
            if !slot.state.has_pending_work() {
                return None;
            }
            slot.state.peek_next(slot.param_id, slot.value)
        }

        fn commit_overflow(&mut self, slot_idx: usize, commit: OverflowCommit) {
            let slot = &mut self.overflow[slot_idx];
            let was_claimed = slot.state.is_claimed();
            slot.state = slot.state.commit(commit);
            if was_claimed && !slot.state.is_claimed() {
                self.claimed_overflow_count -= 1;
            }
        }
    }

    pub(crate) struct LocalBackend<
        const CAP: usize,
        const OVERFLOW_SLOTS: usize,
        const TRACK_SLOTS: usize,
    > {
        store: LocalStore<CAP, OVERFLOW_SLOTS>,
        tracks: ProducerTracks<[TrackEntry; TRACK_SLOTS]>,
    }

    impl<const CAP: usize, const OVERFLOW_SLOTS: usize, const TRACK_SLOTS: usize>
        LocalBackend<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>
    {
        pub(crate) fn new() -> Self {
            Self {
                store: LocalStore::new(),
                tracks: ProducerTracks::new([TrackEntry::default(); TRACK_SLOTS]),
            }
        }
    }

    impl<const CAP: usize, const OVERFLOW_SLOTS: usize, const TRACK_SLOTS: usize>
        GestureQueueBackend for LocalBackend<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>
    {
        type Store = LocalStore<CAP, OVERFLOW_SLOTS>;
        type TrackStorage = [TrackEntry; TRACK_SLOTS];

        #[inline]
        fn store(&self) -> &Self::Store {
            &self.store
        }

        #[inline]
        fn store_mut(&mut self) -> &mut Self::Store {
            &mut self.store
        }

        #[inline]
        fn with_producer<R>(
            &mut self,
            f: impl FnOnce(&mut ProducerTracks<Self::TrackStorage>, &mut Self::Store) -> R,
        ) -> R {
            f(&mut self.tracks, &mut self.store)
        }
    }

    pub(crate) type LocalGestureQueue<
        const CAP: usize,
        const OVERFLOW_SLOTS: usize,
        const TRACK_SLOTS: usize,
    > = GestureQueueCore<LocalBackend<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>>;
}

// ---------------------------------------------------------------------------
// Formal symbolic proofs (Kani 0.68.0 / CBMC — zero mocks, zero assumes!)
// ---------------------------------------------------------------------------

#[cfg(kani)]
mod kani_proofs {
    use super::local_backend::{LocalBackend, LocalGestureQueue};
    use super::{
        EnqueueOutcome, FlushStep, FlushStop, GestureQueueBackend, GestureQueueStore,
        GuiParamChange,
    };

    /// Two distinct finite `f64` payloads suffice for bit-exact value-durability
    /// proofs: the queue never inspects or computes on the float payload, so
    /// any stale/misrouted value bug has a counterexample over `{0.0, 1.0}`.
    #[inline]
    fn any_finite_value() -> f64 {
        if kani::any::<bool>() { 1.0 } else { 0.0 }
    }

    #[inline]
    fn same_opt_f64(a: Option<f64>, b: Option<f64>) -> bool {
        match (a, b) {
            (None, None) => true,
            (Some(x), Some(y)) => x.to_bits() == y.to_bits(),
            _ => false,
        }
    }

    #[inline]
    fn same_change(a: GuiParamChange, b: GuiParamChange) -> bool {
        match (a, b) {
            (GuiParamChange::GestureBegin(x), GuiParamChange::GestureBegin(y))
            | (GuiParamChange::GestureEnd(x), GuiParamChange::GestureEnd(y)) => x == y,
            (GuiParamChange::Value(x, vx), GuiParamChange::Value(y, vy)) => {
                x == y && vx.to_bits() == vy.to_bits()
            }
            _ => false,
        }
    }

    /// Proves single-parameter gesture durability, strict Begin/End pairing,
    /// zero lost gestures, retry-head preservation, and exact final-value
    /// preservation for `CAP = 2, SLOTS = 1` over a 3-step producer/flush
    /// schedule (up to nesting depth 2, followed by an optional consecutive
    /// `flush_step`, producer close, and full drain) under symbolic host
    /// backpressure (`try_push` returning symbolic `bool`).
    ///
    /// Contains ZERO `kani::assume` calls (non-vacuous by construction).
    /// Interleaved `Flush -> Producer -> Flush`, FIFO wraparound, and
    /// multi-gesture overflow (`close_prior && completed_gestures >= 2`) are
    /// proved by the dedicated sibling harnesses below.
    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_gesture_durability_under_overflow_and_host_backpressure() {
        const CAP: usize = 2;
        const SLOTS: usize = 1;

        let mut queue = LocalGestureQueue::<CAP, SLOTS, SLOTS>::from_backend(LocalBackend::new());

        let mut producer_depth: u8 = 0;
        let mut logical_begins: u8 = 0;
        let mut logical_ends: u8 = 0;
        let mut last_written_val: Option<f64> = None;

        let mut emitted_open = false;
        let mut emitted_begins: u8 = 0;
        let mut emitted_ends: u8 = 0;
        let mut last_emitted_val: Option<f64> = None;
        let mut expected_retry_head: Option<GuiParamChange> = None;

        // Directly verify empty-queue edge cases (no-op unmatched End and empty flush)
        // before Step 0 so Step 0 only branches on state-changing operations.
        assert!(queue.end_edit(0) == EnqueueOutcome::UnmatchedEndIgnored);
        assert!(matches!(
            queue.flush_step(true, true, |_| true),
            FlushStep::Empty
        ));

        // Step 0: queue is empty, so only `begin_edit` or `set_value` changes state.
        if kani::any::<bool>() {
            let outcome = queue.begin_edit(0);
            assert!(
                matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ),
                "begin_edit must never drop a gesture when slot is available"
            );
            logical_begins += 1;
            producer_depth = 1;
        } else {
            let plain = any_finite_value();
            let outcome = queue.set_value(0, plain);
            assert!(matches!(
                outcome,
                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
            ));
            last_written_val = Some(plain);
        }

        // Step 1 (producer saturation / nesting): drives FIFO saturation, overflow
        // spill, nested `begin_edit` (`depth = 2`), and early `end_edit`.
        let op1: u8 = kani::any::<u8>() & 3;
        match op1 {
            0 if producer_depth < 2 => {
                let outcome = queue.begin_edit(0);
                if producer_depth == 0 {
                    assert!(
                        matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ),
                        "begin_edit must never drop a gesture when slot is available"
                    );
                    logical_begins += 1;
                } else {
                    assert!(outcome == EnqueueOutcome::NestedIgnored);
                }
                producer_depth += 1;
            }
            0 | 1 => {
                let plain = any_finite_value();
                let outcome = queue.set_value(0, plain);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                last_written_val = Some(plain);
            }
            _ => {
                let outcome = queue.end_edit(0);
                if producer_depth == 0 {
                    assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                } else {
                    producer_depth -= 1;
                    if producer_depth == 0 {
                        assert!(
                            matches!(
                                outcome,
                                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                            ),
                            "end_edit must never drop a closing bracket"
                        );
                        logical_ends += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::NestedIgnored);
                    }
                }
            }
        }

        // Step 2 (full producer + adversarial flush interleaving): exercises
        // overflow coalescing, nested end, FIFO flush, and FIFO backpressure.
        let op2: u8 = kani::any::<u8>() & 3;
        match op2 {
            0 if producer_depth < 2 => {
                let outcome = queue.begin_edit(0);
                if producer_depth == 0 {
                    assert!(
                        matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ),
                        "begin_edit must never drop a gesture when slot is available"
                    );
                    logical_begins += 1;
                } else {
                    assert!(outcome == EnqueueOutcome::NestedIgnored);
                }
                producer_depth += 1;
            }
            0 | 1 => {
                let plain = any_finite_value();
                let outcome = queue.set_value(0, plain);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                last_written_val = Some(plain);
            }
            2 => {
                let outcome = queue.end_edit(0);
                if producer_depth == 0 {
                    assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                } else {
                    producer_depth -= 1;
                    if producer_depth == 0 {
                        assert!(
                            matches!(
                                outcome,
                                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                            ),
                            "end_edit must never drop a closing bracket"
                        );
                        logical_ends += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::NestedIgnored);
                    }
                }
            }
            _ => {
                let step_res = queue.flush_step(true, true, |ev| {
                    let accept: bool = kani::any();
                    if accept {
                        match ev {
                            GuiParamChange::GestureBegin(id) => {
                                assert!(id == 0);
                                assert!(!emitted_open, "duplicate GestureBegin while open");
                                emitted_open = true;
                                emitted_begins += 1;
                            }
                            GuiParamChange::Value(id, v) => {
                                assert!(id == 0);
                                last_emitted_val = Some(v);
                            }
                            GuiParamChange::GestureEnd(id) => {
                                assert!(id == 0);
                                assert!(emitted_open, "unmatched GestureEnd / negative depth");
                                emitted_open = false;
                                emitted_ends += 1;
                            }
                        }
                    }
                    accept
                });
                if let FlushStep::HostBackpressure { refused } = step_res {
                    assert!(
                        !queue.is_empty(),
                        "refused event must remain staged in queue"
                    );
                    assert!(
                        queue.has_pending_retry(),
                        "host backpressure must latch retry_pending for both FIFO and overflow"
                    );
                    if queue.backend.store().has_retry() {
                        expected_retry_head = Some(refused);
                    }
                }

                // Optional follow-up flush right after the first flush: exercises
                // both FIFO retry re-presentation (after refusal) and second
                // FIFO/overflow backpressure.
                if kani::any::<bool>() {
                    let step_res2 = queue.flush_step(true, true, |ev| {
                        if let Some(expected) = expected_retry_head {
                            assert!(
                                same_change(ev, expected),
                                "retry head must be re-presented identically before newer events"
                            );
                        }
                        let accept: bool = kani::any();
                        if accept {
                            expected_retry_head = None;
                            match ev {
                                GuiParamChange::GestureBegin(id) => {
                                    assert!(id == 0);
                                    assert!(!emitted_open, "duplicate GestureBegin while open");
                                    emitted_open = true;
                                    emitted_begins += 1;
                                }
                                GuiParamChange::Value(id, v) => {
                                    assert!(id == 0);
                                    last_emitted_val = Some(v);
                                }
                                GuiParamChange::GestureEnd(id) => {
                                    assert!(id == 0);
                                    assert!(emitted_open, "unmatched GestureEnd / negative depth");
                                    emitted_open = false;
                                    emitted_ends += 1;
                                }
                            }
                        }
                        accept
                    });
                    if let FlushStep::HostBackpressure { refused } = step_res2 {
                        assert!(
                            !queue.is_empty(),
                            "refused event must remain staged in queue"
                        );
                        assert!(
                            queue.has_pending_retry(),
                            "host backpressure must latch retry_pending for both FIFO and overflow"
                        );
                        if queue.backend.store().has_retry() {
                            expected_retry_head = Some(refused);
                        }
                    }
                }
            }
        }

        // Close any still-open gesture on the producer side (depth <= 2), then drain.
        if producer_depth == 2 {
            assert!(queue.end_edit(0) == EnqueueOutcome::NestedIgnored);
            producer_depth = 1;
        }
        if producer_depth == 1 {
            let outcome = queue.end_edit(0);
            assert!(matches!(
                outcome,
                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
            ));
            logical_ends += 1;
        }

        let mut saw_first = false;
        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                if !saw_first {
                    saw_first = true;
                    if let Some(expected) = expected_retry_head {
                        assert!(
                            same_change(ev, expected),
                            "retry head must be emitted first on drain"
                        );
                    }
                }
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id == 0);
                        assert!(!emitted_open, "duplicate GestureBegin while open");
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id == 0);
                        last_emitted_val = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id == 0);
                        assert!(emitted_open, "unmatched GestureEnd / negative depth");
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(
            queue.is_empty(),
            "queue must be completely empty after drain"
        );
        assert!(!emitted_open, "nesting depth must end at 0 after drain");
        assert!(
            emitted_begins == emitted_ends,
            "Begin and End counts must match"
        );
        assert!(
            emitted_begins == logical_begins,
            "zero GestureBegin events may be silently lost"
        );
        assert!(
            emitted_ends == logical_ends,
            "zero GestureEnd events may be silently lost"
        );
        assert!(
            same_opt_f64(last_emitted_val, last_written_val),
            "final emitted value must match last value written before drain"
        );
    }

    /// Proves two-parameter (`param_id` in `{0, 1}`) interleaving, FIFO
    /// ring-buffer wraparound (`fifo_head + fifo_len >= CAP`), nested
    /// `begin_edit` up to `producer_depth == 2` on both parameters, and
    /// exact retry-head preservation across the
    /// `Producer(2) -> Flush -> Producer -> Flush -> Drain` schedule over
    /// `CAP = 2, SLOTS = 2`.
    ///
    /// Directly verifies four protocol transitions with ZERO `kani::assume`:
    /// 1. FIFO ring-buffer wraparound (`fifo_head + fifo_len >= CAP`) when
    ///    Step 2 accepts and Step 3 enqueues a new FIFO item;
    /// 2. Interleaved producer mutations (`begin_edit`/`set_value`/`end_edit`)
    ///    while `retry` is latched after Step 2 refuses;
    /// 3. Repeated host refusal while `retry` is latched, asserting exact
    ///    `same_change(ev, expected)` retry-head re-presentation inside Step 4's
    ///    `flush_step` and again on final drain;
    /// 4. Nested `begin_edit` (`producer_depth == 2`) across two active
    ///    parameters (`NestedIgnored` never emits duplicate `Begin`/`End`).
    ///
    /// Two-slot FIFO-drained overflow-slot backpressure is proved by
    /// `prove_multi_param_overflow_slot_backpressure`.
    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_multi_param_interleaving_and_retry_preservation() {
        const CAP: usize = 2;
        const SLOTS: usize = 2;

        let mut queue = LocalGestureQueue::<CAP, SLOTS, SLOTS>::from_backend(LocalBackend::new());

        let mut producer_depth = [0u8; 2];
        let mut logical_begins = [0u8; 2];
        let mut logical_ends = [0u8; 2];
        let mut last_written_val: [Option<f64>; 2] = [None; 2];

        let mut emitted_open = [false; 2];
        let mut emitted_begins = [0u8; 2];
        let mut emitted_ends = [0u8; 2];
        let mut last_emitted_val: [Option<f64>; 2] = [None; 2];
        let mut expected_retry_head: Option<GuiParamChange> = None;

        // Step 0 (symmetry-broken): seed FIFO[0] on param 0.
        if kani::any::<bool>() {
            let outcome = queue.begin_edit(0);
            assert!(matches!(
                outcome,
                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
            ));
            logical_begins[0] += 1;
            producer_depth[0] = 1;
        } else {
            let plain = any_finite_value();
            let outcome = queue.set_value(0, plain);
            assert!(matches!(
                outcome,
                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
            ));
            last_written_val[0] = Some(plain);
        }

        // Step 1: second producer op on either param (can fill FIFO[1], open
        // param 1, or nest param 0 to depth 2).
        let p1 = usize::from(kani::any::<bool>());
        let param1 = p1 as u32;
        match kani::any::<u8>() & 3 {
            0 if producer_depth[p1] < 2 => {
                let outcome = queue.begin_edit(param1);
                if producer_depth[p1] == 0 {
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    logical_begins[p1] += 1;
                } else {
                    assert!(outcome == EnqueueOutcome::NestedIgnored);
                }
                producer_depth[p1] += 1;
            }
            0 | 1 => {
                let plain = any_finite_value();
                let outcome = queue.set_value(param1, plain);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                last_written_val[p1] = Some(plain);
            }
            _ => {
                let outcome = queue.end_edit(param1);
                if producer_depth[p1] == 0 {
                    assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                } else {
                    producer_depth[p1] -= 1;
                    if producer_depth[p1] == 0 {
                        assert!(matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ));
                        logical_ends[p1] += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::NestedIgnored);
                    }
                }
            }
        }

        // Step 2: first flush_step (symbolic accept -> advances `fifo_head = 1`;
        // symbolic refuse -> latches `retry` + `expected_retry_head`).
        let step2 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on flush 1");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on flush 1");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        if let FlushStep::HostBackpressure { refused } = step2 {
            assert!(queue.has_pending_retry());
            if queue.backend.store().has_retry() {
                expected_retry_head = Some(refused);
            }
        }

        // Step 3: interleaved producer op AFTER flush_step (triggers FIFO
        // ring-buffer wraparound when `fifo_head == 1 && fifo_len == 1`,
        // nested `depth == 2` with 2 active params, and mutation while `retry`
        // is latched).
        let p3 = usize::from(kani::any::<bool>());
        let param3 = p3 as u32;
        match kani::any::<u8>() & 3 {
            0 if producer_depth[p3] < 2 => {
                let outcome = queue.begin_edit(param3);
                if producer_depth[p3] == 0 {
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    logical_begins[p3] += 1;
                } else {
                    assert!(outcome == EnqueueOutcome::NestedIgnored);
                }
                producer_depth[p3] += 1;
            }
            0 | 1 => {
                let plain = any_finite_value();
                let outcome = queue.set_value(param3, plain);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                last_written_val[p3] = Some(plain);
            }
            _ => {
                let outcome = queue.end_edit(param3);
                if producer_depth[p3] == 0 {
                    assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                } else {
                    producer_depth[p3] -= 1;
                    if producer_depth[p3] == 0 {
                        assert!(matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ));
                        logical_ends[p3] += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::NestedIgnored);
                    }
                }
            }
        }

        // Step 4: second flush_step with symbolic accept/refuse, asserting
        // retry-head preservation inside `flush_step` even after Step 3
        // mutated the queue and even under repeated host refusal.
        let step4 = queue.flush_step(true, true, |ev| {
            if let Some(expected) = expected_retry_head {
                assert!(
                    same_change(ev, expected),
                    "retry head must be re-presented identically after interleaved producer op"
                );
            }
            let accept: bool = kani::any();
            if accept {
                expected_retry_head = None;
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on flush 2");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on flush 2");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        if let FlushStep::HostBackpressure { refused } = step4 {
            assert!(queue.has_pending_retry());
            if queue.backend.store().has_retry() {
                expected_retry_head = Some(refused);
            }
        }

        // Step 5: close all open gestures (depth 2 -> 1 -> 0) and drain.
        let mut p = 0;
        while p < 2 {
            if producer_depth[p] == 2 {
                assert!(queue.end_edit(p as u32) == EnqueueOutcome::NestedIgnored);
                producer_depth[p] = 1;
            }
            if producer_depth[p] == 1 {
                let outcome = queue.end_edit(p as u32);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                logical_ends[p] += 1;
            }
            p += 1;
        }

        let mut saw_first = false;
        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                if !saw_first {
                    saw_first = true;
                    if let Some(expected) = expected_retry_head {
                        assert!(
                            same_change(ev, expected),
                            "retry head must be emitted first on drain after repeated refusal"
                        );
                    }
                }
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on drain");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on drain");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        let mut i = 0;
        while i < 2 {
            assert!(!emitted_open[i]);
            assert!(emitted_begins[i] == emitted_ends[i]);
            assert!(emitted_begins[i] == logical_begins[i]);
            assert!(emitted_ends[i] == logical_ends[i]);
            assert!(same_opt_f64(last_emitted_val[i], last_written_val[i]));
            i += 1;
        }
    }

    /// Proves multi-gesture overflow (`close_prior && completed_gestures >= 2
    /// && open_new && has_val`) and FIFO-drained overflow-slot `flush_step`
    /// emission/backpressure (`fifo_len == 0`) over `CAP = 2, SLOTS = 1` with
    /// an optional interleaved producer mutation between two overflow
    /// `flush_step` calls.
    ///
    /// Contains ZERO `kani::assume` calls. Multi-parameter 2-slot overflow
    /// backpressure is proved by `prove_multi_param_overflow_slot_backpressure`.
    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_multi_gesture_overflow_and_overflow_backpressure() {
        const CAP: usize = 2;
        const SLOTS: usize = 1;

        let mut queue = LocalGestureQueue::<CAP, SLOTS, SLOTS>::from_backend(LocalBackend::new());

        let mut producer_open = false;
        let mut logical_begins: u8 = 0;
        let mut logical_ends: u8 = 0;

        let mut emitted_open = false;
        let mut emitted_begins: u8 = 0;
        let mut emitted_ends: u8 = 0;
        let mut last_emitted_val: Option<f64> = None;

        // Fill FIFO[0] with Begin(0) (`fifo_len = 1, open_in_fifo = 1`).
        // Because `CAP = 2` reserves 1 FIFO slot per open FIFO gesture,
        // `set_value(0, v0)` immediately spills into overflow (`has_val = true`),
        // which in turn routes `end_edit(0)` into overflow (`close_prior = true`).
        assert!(queue.begin_edit(0) == EnqueueOutcome::QueuedInFifo);
        logical_begins += 1;
        let v0 = any_finite_value();
        assert!(queue.set_value(0, v0) == EnqueueOutcome::DeferredToOverflow);
        let mut last_written_val = Some(v0);

        // Spill `close_prior = true`, then two complete overflow gestures
        // (`completed_gestures == 2`), plus optional `open_new` and `has_val`.
        assert!(queue.end_edit(0) == EnqueueOutcome::DeferredToOverflow);
        logical_ends += 1;

        let mut g = 0u8;
        while g < 2 {
            assert!(queue.begin_edit(0) == EnqueueOutcome::DeferredToOverflow);
            logical_begins += 1;
            assert!(queue.end_edit(0) == EnqueueOutcome::DeferredToOverflow);
            logical_ends += 1;
            g += 1;
        }

        if kani::any::<bool>() {
            assert!(queue.begin_edit(0) == EnqueueOutcome::DeferredToOverflow);
            producer_open = true;
            logical_begins += 1;
        }
        if kani::any::<bool>() {
            let v1 = any_finite_value();
            assert!(queue.set_value(0, v1) == EnqueueOutcome::DeferredToOverflow);
            last_written_val = Some(v1);
        }

        // Drain the sole FIFO event (`Begin(0)`) with a single FIFO-only
        // `flush_step` so `fifo_len == 0` while overflow holds
        // `close_prior && completed_gestures == 2`.
        let fifo_step = queue.flush_step(true, false, |ev| {
            match ev {
                GuiParamChange::GestureBegin(id) => {
                    assert!(id == 0);
                    assert!(!emitted_open);
                    emitted_open = true;
                    emitted_begins += 1;
                }
                GuiParamChange::Value(_, _) | GuiParamChange::GestureEnd(_) => {
                    panic!("sole FIFO entry must be Begin(0)");
                }
            }
            true
        });
        assert!(matches!(fifo_step, FlushStep::EmittedFifo));
        assert!(queue.backend.store().fifo_is_empty());

        // Overflow-slot `flush_step` #1 (guaranteed to enter overflow path with
        // `fifo_len == 0` and symbolic host backpressure).
        let mut refused_overflow: Option<GuiParamChange> = None;
        let step1 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id == 0);
                        assert!(!emitted_open, "duplicate Begin on overflow flush 1");
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id == 0);
                        last_emitted_val = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id == 0);
                        assert!(emitted_open, "unmatched End on overflow flush 1");
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
            }
            accept
        });
        match step1 {
            FlushStep::EmittedOverflow => {}
            FlushStep::HostBackpressure { refused } => {
                assert!(!queue.is_empty());
                assert!(queue.has_pending_retry());
                assert!(!queue.backend.store().has_retry());
                refused_overflow = Some(refused);
            }
            FlushStep::EmittedFifo | FlushStep::Empty => {
                panic!("FIFO is empty and overflow is populated; flush_step must target overflow");
            }
        }

        // Optional interleaved producer op between the two overflow flushes.
        let mut interleaved = false;
        if kani::any::<bool>() {
            interleaved = true;
            match kani::any::<u8>() & 3 {
                0 if !producer_open => {
                    assert!(queue.begin_edit(0) == EnqueueOutcome::DeferredToOverflow);
                    producer_open = true;
                    logical_begins += 1;
                }
                0 | 1 => {
                    let v = any_finite_value();
                    assert!(queue.set_value(0, v) == EnqueueOutcome::DeferredToOverflow);
                    last_written_val = Some(v);
                }
                _ => {
                    let outcome = queue.end_edit(0);
                    if producer_open {
                        assert!(outcome == EnqueueOutcome::DeferredToOverflow);
                        producer_open = false;
                        logical_ends += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                    }
                }
            }
        }

        // Overflow-slot `flush_step` #2 with symbolic backpressure; without an
        // interleaved producer op, a refused overflow event must be
        // re-presented identically.
        let step2 = queue.flush_step(true, true, |ev| {
            if !interleaved && let Some(expected) = refused_overflow {
                assert!(
                    same_change(ev, expected),
                    "refused overflow event must be re-presented identically on retry"
                );
            }
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id == 0);
                        assert!(!emitted_open, "duplicate Begin on overflow flush 2");
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id == 0);
                        last_emitted_val = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id == 0);
                        assert!(emitted_open, "unmatched End on overflow flush 2");
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
            }
            accept
        });
        if matches!(step2, FlushStep::HostBackpressure { .. }) {
            assert!(!queue.is_empty());
            assert!(queue.has_pending_retry());
        }

        if producer_open {
            assert!(queue.end_edit(0) == EnqueueOutcome::DeferredToOverflow);
            logical_ends += 1;
        }

        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id == 0);
                        assert!(!emitted_open, "duplicate Begin on drain");
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id == 0);
                        last_emitted_val = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id == 0);
                        assert!(emitted_open, "unmatched End on drain");
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        assert!(!emitted_open);
        assert!(emitted_begins == emitted_ends);
        assert!(emitted_begins == logical_begins);
        assert!(emitted_ends == logical_ends);
        assert!(same_opt_f64(last_emitted_val, last_written_val));
    }

    /// Proves two-parameter (`param_id` in `{0, 1}`) FIFO-drained overflow-slot
    /// `flush_step` emission and backpressure (`fifo_len == 0`, both overflow
    /// slots populated) over `CAP = 2, SLOTS = 2`, including an optional
    /// interleaved producer op and repeated overflow backpressure.
    ///
    /// Contains ZERO `kani::assume` calls.
    #[kani::proof]
    #[kani::unwind(5)]
    fn prove_multi_param_overflow_slot_backpressure() {
        const CAP: usize = 2;
        const SLOTS: usize = 2;

        let mut queue = LocalGestureQueue::<CAP, SLOTS, SLOTS>::from_backend(LocalBackend::new());

        let mut producer_open = [false; 2];
        let mut logical_begins = [0u8; 2];
        let mut logical_ends = [0u8; 2];
        let mut last_written_val: [Option<f64>; 2] = [None; 2];

        let mut emitted_open = [false; 2];
        let mut emitted_begins = [0u8; 2];
        let mut emitted_ends = [0u8; 2];
        let mut last_emitted_val: [Option<f64>; 2] = [None; 2];

        // Seed FIFO[0] with Begin(0), reserving the second FIFO slot for End(0).
        assert!(queue.begin_edit(0) == EnqueueOutcome::QueuedInFifo);
        producer_open[0] = true;
        logical_begins[0] += 1;

        // Spill param 0 into overflow slot 0 (`has_val` or `close_prior`).
        let v0 = any_finite_value();
        assert!(queue.set_value(0, v0) == EnqueueOutcome::DeferredToOverflow);
        last_written_val[0] = Some(v0);
        if kani::any::<bool>() {
            assert!(queue.end_edit(0) == EnqueueOutcome::DeferredToOverflow);
            producer_open[0] = false;
            logical_ends[0] += 1;
        }

        // Spill param 1 into overflow slot 1 (`Begin(1)` or `Value(1, v1)`).
        if kani::any::<bool>() {
            assert!(queue.begin_edit(1) == EnqueueOutcome::DeferredToOverflow);
            producer_open[1] = true;
            logical_begins[1] += 1;
        } else {
            let v1 = any_finite_value();
            assert!(queue.set_value(1, v1) == EnqueueOutcome::DeferredToOverflow);
            last_written_val[1] = Some(v1);
        }

        // Drain the sole FIFO entry (`Begin(0)`) so `fifo_len == 0` while both
        // overflow slots are populated.
        let fifo_step = queue.flush_step(true, false, |ev| {
            match ev {
                GuiParamChange::GestureBegin(0) => {
                    emitted_open[0] = true;
                    emitted_begins[0] += 1;
                }
                _ => panic!("sole FIFO entry must be Begin(0)"),
            }
            true
        });
        assert!(matches!(fifo_step, FlushStep::EmittedFifo));
        assert!(queue.backend.store().fifo_is_empty());

        // Overflow-slot `flush_step` #1 with symbolic host backpressure.
        let step1 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on overflow flush 1");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on overflow flush 1");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        match step1 {
            FlushStep::EmittedOverflow => {}
            FlushStep::HostBackpressure { .. } => {
                assert!(!queue.is_empty());
                assert!(queue.has_pending_retry());
                assert!(!queue.backend.store().has_retry());
            }
            FlushStep::EmittedFifo | FlushStep::Empty => {
                panic!("FIFO is empty and both overflow slots are populated");
            }
        }

        // Optional interleaved producer op on either param before flush #2.
        if kani::any::<bool>() {
            let p_idx = usize::from(kani::any::<bool>());
            let param_id = p_idx as u32;
            match kani::any::<u8>() & 3 {
                0 if !producer_open[p_idx] => {
                    let outcome = queue.begin_edit(param_id);
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    producer_open[p_idx] = true;
                    logical_begins[p_idx] += 1;
                }
                0 | 1 => {
                    let v = any_finite_value();
                    let outcome = queue.set_value(param_id, v);
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    last_written_val[p_idx] = Some(v);
                }
                _ => {
                    let outcome = queue.end_edit(param_id);
                    if producer_open[p_idx] {
                        assert!(matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ));
                        producer_open[p_idx] = false;
                        logical_ends[p_idx] += 1;
                    } else {
                        assert!(outcome == EnqueueOutcome::UnmatchedEndIgnored);
                    }
                }
            }
        }

        // Overflow-slot (or FIFO-preempted) `flush_step` #2 with symbolic refusal.
        let step2 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on overflow flush 2");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on overflow flush 2");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        if matches!(step2, FlushStep::HostBackpressure { .. }) {
            assert!(!queue.is_empty());
            assert!(queue.has_pending_retry());
        }

        let mut p = 0;
        while p < 2 {
            if producer_open[p] {
                let outcome = queue.end_edit(p as u32);
                assert!(matches!(
                    outcome,
                    EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                ));
                logical_ends[p] += 1;
            }
            p += 1;
        }

        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on drain");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(id, v) => {
                        assert!(id < 2);
                        last_emitted_val[(id & 1) as usize] = Some(v);
                    }
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on drain");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        let mut i = 0;
        while i < 2 {
            assert!(!emitted_open[i]);
            assert!(emitted_begins[i] == emitted_ends[i]);
            assert!(emitted_begins[i] == logical_begins[i]);
            assert!(emitted_ends[i] == logical_ends[i]);
            assert!(same_opt_f64(last_emitted_val[i], last_written_val[i]));
            i += 1;
        }
    }

    /// Proves that over a 3-step producer/flush schedule when BOTH the FIFO
    /// (`CAP = 2`) AND the overflow slot bank (`OVERFLOW_SLOTS = 1`) are
    /// contended by two parameters (`TRACK_SLOTS = 2`), bracket balance NEVER
    /// breaks (never duplicates `Begin`, never goes negative on `End`, and ends
    /// at depth 0 after drain).
    ///
    /// Contains ZERO `kani::assume` calls. FIFO-drained overflow-slot
    /// backpressure under simultaneous exhaustion is proved by
    /// `prove_overflow_slot_exhaustion_overflow_backpressure`.
    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_overflow_slot_exhaustion_preserves_bracket_balance() {
        const CAP: usize = 2;
        const OVERFLOW_SLOTS: usize = 1;
        const TRACK_SLOTS: usize = 2;

        let mut queue = LocalGestureQueue::<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>::from_backend(
            LocalBackend::new(),
        );

        let mut producer_open = [false; 2];
        let mut emitted_open = [false; 2];
        let mut emitted_begins = [0u8; 2];
        let mut emitted_ends = [0u8; 2];

        // Step 0 (exact symmetry breaking): on an empty queue, `param_id` 0 and 1
        // are isomorphic and `end_edit` / `flush_step` are no-ops.
        if kani::any::<bool>() {
            let _ = queue.begin_edit(0);
            producer_open[0] = true;
        } else {
            let _ = queue.set_value(0, 0.5);
        }

        // Step 1 (producer fill): saturates `CAP = 2` and claims the sole overflow slot.
        let p1 = usize::from(kani::any::<bool>());
        let param1 = p1 as u32;
        match kani::any::<u8>() & 3 {
            0 if !producer_open[p1] => {
                let _ = queue.begin_edit(param1);
                producer_open[p1] = true;
            }
            0 | 1 => {
                let _ = queue.set_value(param1, 0.5);
            }
            _ => {
                let _ = queue.end_edit(param1);
                producer_open[p1] = false;
            }
        }

        // Step 2 (simultaneous FIFO + overflow exhaustion or host backpressure).
        match kani::any::<u8>() & 3 {
            0 => {
                let p_idx = usize::from(kani::any::<bool>());
                let param_id = p_idx as u32;
                if !producer_open[p_idx] {
                    let _ = queue.begin_edit(param_id);
                    producer_open[p_idx] = true;
                } else {
                    let _ = queue.set_value(param_id, 0.5);
                }
            }
            1 => {
                let p_idx = usize::from(kani::any::<bool>());
                let _ = queue.set_value(p_idx as u32, 0.5);
            }
            2 => {
                let p_idx = usize::from(kani::any::<bool>());
                let _ = queue.end_edit(p_idx as u32);
                producer_open[p_idx] = false;
            }
            _ => {
                let _ = queue.flush_step(true, true, |ev| {
                    let accept: bool = kani::any();
                    if accept {
                        match ev {
                            GuiParamChange::GestureBegin(id) => {
                                assert!(id < 2);
                                let idx = (id & 1) as usize;
                                assert!(!emitted_open[idx], "duplicate Begin under exhaustion");
                                emitted_open[idx] = true;
                                emitted_begins[idx] += 1;
                            }
                            GuiParamChange::Value(_, _) => {}
                            GuiParamChange::GestureEnd(id) => {
                                assert!(id < 2);
                                let idx = (id & 1) as usize;
                                assert!(emitted_open[idx], "unmatched End under exhaustion");
                                emitted_open[idx] = false;
                                emitted_ends[idx] += 1;
                            }
                        }
                    }
                    accept
                });
            }
        }

        let mut p = 0;
        while p < 2 {
            if producer_open[p] {
                let _ = queue.end_edit(p as u32);
            }
            p += 1;
        }

        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx]);
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(_, _) => {}
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx]);
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        assert!(!emitted_open[0] && !emitted_open[1]);
        assert!(emitted_begins[0] == emitted_ends[0]);
        assert!(emitted_begins[1] == emitted_ends[1]);
    }

    /// Proves bracket balance under simultaneous FIFO (`CAP = 2`) + overflow
    /// slot (`OVERFLOW_SLOTS = 1, TRACK_SLOTS = 2`) exhaustion followed by
    /// draining the FIFO to `fifo_len == 0` and running two overflow-slot
    /// `flush_step` calls under symbolic host backpressure with an optional
    /// interleaved producer op between them.
    ///
    /// Contains ZERO `kani::assume` calls.
    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_overflow_slot_exhaustion_overflow_backpressure() {
        const CAP: usize = 2;
        const OVERFLOW_SLOTS: usize = 1;
        const TRACK_SLOTS: usize = 2;

        let mut queue = LocalGestureQueue::<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>::from_backend(
            LocalBackend::new(),
        );

        let mut producer_open = [false; 2];
        let mut emitted_open = [false; 2];
        let mut emitted_begins = [0u8; 2];
        let mut emitted_ends = [0u8; 2];

        // Step 0: open param 0 in FIFO (`fifo_len = 1, open_in_fifo = 1`).
        // With `CAP = 2`, the second FIFO slot is reserved for `End(0)`, so
        // `set_value` / `begin_edit(1)` immediately claim the sole overflow slot.
        assert!(queue.begin_edit(0) == EnqueueOutcome::QueuedInFifo);
        producer_open[0] = true;

        // Step 1: guaranteed overflow-claiming op (either param 0 or param 1).
        let p1 = usize::from(kani::any::<bool>());
        let param1 = p1 as u32;
        if p1 == 1 && kani::any::<bool>() {
            assert!(queue.begin_edit(1) == EnqueueOutcome::DeferredToOverflow);
            producer_open[1] = true;
        } else {
            assert!(queue.set_value(param1, 0.5) == EnqueueOutcome::DeferredToOverflow);
        }

        // Step 2: competing param contends over the sole overflow slot, driving
        // `OverflowFallback` exhaustion while FIFO still holds `Begin(0)`.
        let p2 = 1 - p1;
        let param2 = p2 as u32;
        match kani::any::<u8>() & 3 {
            0 if !producer_open[p2] => {
                let _ = queue.begin_edit(param2);
                producer_open[p2] = true;
            }
            0 | 1 => {
                let _ = queue.set_value(param2, 0.5);
            }
            _ => {
                let _ = queue.end_edit(param2);
                producer_open[p2] = false;
            }
        }

        // Drain the FIFO (1 or 2 entries: `Begin(0)` and optionally `End(0)` if
        // Step 2 closed param 0 into the reserved FIFO slot) so `fifo_len == 0`
        // while overflow is populated under exhaustion.
        let mut drain_fifo = 0u8;
        while drain_fifo < 2 {
            let _ = queue.flush_step(true, false, |ev| {
                match ev {
                    GuiParamChange::GestureBegin(0) => {
                        assert!(!emitted_open[0]);
                        emitted_open[0] = true;
                        emitted_begins[0] += 1;
                    }
                    GuiParamChange::GestureEnd(0) => {
                        assert!(emitted_open[0]);
                        emitted_open[0] = false;
                        emitted_ends[0] += 1;
                    }
                    _ => panic!("FIFO under CAP=2 saturation may only hold Begin(0)/End(0)"),
                }
                true
            });
            drain_fifo += 1;
        }
        assert!(queue.backend.store().fifo_is_empty());

        // Overflow-slot `flush_step` #1 with symbolic refusal.
        let step1 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on overflow flush 1");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(_, _) => {}
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on overflow flush 1");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        if matches!(step1, FlushStep::HostBackpressure { .. }) {
            assert!(queue.has_pending_retry());
        }

        // Optional interleaved producer op between the two overflow flushes.
        if kani::any::<bool>() {
            let p_idx = usize::from(kani::any::<bool>());
            let param_id = p_idx as u32;
            match kani::any::<u8>() & 3 {
                0 if !producer_open[p_idx] => {
                    let _ = queue.begin_edit(param_id);
                    producer_open[p_idx] = true;
                }
                0 | 1 => {
                    let _ = queue.set_value(param_id, 0.5);
                }
                _ => {
                    let _ = queue.end_edit(param_id);
                    producer_open[p_idx] = false;
                }
            }
        }

        // Overflow-slot (or FIFO-preempted) `flush_step` #2 with symbolic refusal.
        let step2 = queue.flush_step(true, true, |ev| {
            let accept: bool = kani::any();
            if accept {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx], "duplicate Begin on overflow flush 2");
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(_, _) => {}
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx], "unmatched End on overflow flush 2");
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
            }
            accept
        });
        if matches!(step2, FlushStep::HostBackpressure { .. }) {
            assert!(queue.has_pending_retry());
        }

        let mut p = 0;
        while p < 2 {
            if producer_open[p] {
                let _ = queue.end_edit(p as u32);
            }
            p += 1;
        }

        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(!emitted_open[idx]);
                        emitted_open[idx] = true;
                        emitted_begins[idx] += 1;
                    }
                    GuiParamChange::Value(_, _) => {}
                    GuiParamChange::GestureEnd(id) => {
                        assert!(id < 2);
                        let idx = (id & 1) as usize;
                        assert!(emitted_open[idx]);
                        emitted_open[idx] = false;
                        emitted_ends[idx] += 1;
                    }
                }
                true
            },
        );

        assert!(matches!(drain.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        assert!(!emitted_open[0] && !emitted_open[1]);
        assert!(emitted_begins[0] == emitted_ends[0]);
        assert!(emitted_begins[1] == emitted_ends[1]);
    }

    /// Proves that `flush_with_limit(Some(limit), false, ...)` (the undo-group
    /// `Begin` gate used under `clap-draft`) NEVER leaks overflow events or
    /// FIFO events past `limit` before the gate opens, and draining after the
    /// gate opens preserves exact bracket balance and final parameter value.
    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_fifo_gate_blocks_overflow_before_undo_begin() {
        const CAP: usize = 2;
        const SLOTS: usize = 1;

        let mut queue = LocalGestureQueue::<CAP, SLOTS, SLOTS>::from_backend(LocalBackend::new());

        // Pre-group FIFO event(s) followed by an overflowing gesture inside a
        // gated undo group.
        let pre_count: usize = usize::from(kani::any::<u8>() & 1);
        let mut last_written: Option<f64> = None;
        if pre_count == 1 {
            let v = any_finite_value();
            assert!(queue.set_value(0, v) == EnqueueOutcome::QueuedInFifo);
            last_written = Some(v);
        }

        // Now an undo group begins at `gui_seq = pre_count`. Enqueue a gesture
        // that saturates `CAP = 2` into overflow.
        let _ = queue.begin_edit(0);
        let mut i = 0;
        while i < 2 {
            let v = any_finite_value();
            let _ = queue.set_value(0, v);
            last_written = Some(v);
            i += 1;
        }
        let _ = queue.end_edit(0);

        let mut emitted_open = false;
        let mut emitted_begins: usize = 0;
        let mut emitted_ends: usize = 0;
        let mut last_emitted: Option<f64> = None;

        // While gated at `pre_count` (`allow_overflow = false`), at most
        // `pre_count` FIFO events and ZERO overflow events may emit.
        let gated = queue.flush_with_limit(
            Some(pre_count),
            |_| false,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(_) => {
                        assert!(!emitted_open);
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(_, v) => last_emitted = Some(v),
                    GuiParamChange::GestureEnd(_) => {
                        assert!(emitted_open);
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
                true
            },
        );
        assert!(matches!(gated.stop, FlushStop::Drained));
        assert!(gated.fifo_drained == pre_count);
        assert!(gated.overflow_drained == 0);
        assert!(
            emitted_begins == 0,
            "group gesture must not leak past Begin gate"
        );

        // Once the undo-group Begin gate opens, drain all remaining FIFO and
        // overflow events and verify exact gesture + value durability.
        let open = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                match ev {
                    GuiParamChange::GestureBegin(_) => {
                        assert!(!emitted_open);
                        emitted_open = true;
                        emitted_begins += 1;
                    }
                    GuiParamChange::Value(_, v) => last_emitted = Some(v),
                    GuiParamChange::GestureEnd(_) => {
                        assert!(emitted_open);
                        emitted_open = false;
                        emitted_ends += 1;
                    }
                }
                true
            },
        );
        assert!(matches!(open.stop, FlushStop::Drained));
        assert!(queue.is_empty());
        assert!(!emitted_open);
        assert!(emitted_begins == 1);
        assert!(emitted_ends == 1);
        assert!(same_opt_f64(last_emitted, last_written));
    }
}

#[cfg(test)]
mod tests {
    use super::local_backend::{LocalBackend, LocalGestureQueue};
    use super::*;

    #[test]
    fn local_kernel_preserves_brackets_and_latest_value_under_saturation_and_backpressure() {
        let mut queue = LocalGestureQueue::<4, 2, 2>::from_backend(LocalBackend::new());

        assert_eq!(queue.begin_edit(7), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.set_value(7, 0.1), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.set_value(7, 0.2), EnqueueOutcome::QueuedInFifo);
        // 4th slot is reserved for GestureEnd(7), so this spills to overflow.
        assert_eq!(queue.set_value(7, 0.3), EnqueueOutcome::DeferredToOverflow);
        assert_eq!(queue.set_value(7, 0.9), EnqueueOutcome::DeferredToOverflow);
        assert_eq!(queue.end_edit(7), EnqueueOutcome::DeferredToOverflow);

        // Start & finish a 2nd gesture while still saturated.
        assert_eq!(queue.begin_edit(7), EnqueueOutcome::DeferredToOverflow);
        assert_eq!(queue.set_value(7, 0.5), EnqueueOutcome::DeferredToOverflow);
        assert_eq!(queue.end_edit(7), EnqueueOutcome::DeferredToOverflow);

        let mut emitted = Vec::new();
        let mut reject_every_other = true;
        loop {
            let outcome = queue.flush_with_limit(
                None,
                |_| true,
                None,
                |ev| {
                    let accept = !reject_every_other;
                    reject_every_other = !reject_every_other;
                    if accept {
                        emitted.push(ev);
                    }
                    accept
                },
            );
            if outcome.stop == FlushStop::Drained {
                break;
            }
        }

        assert!(queue.is_empty());
        assert_eq!(
            emitted,
            vec![
                GuiParamChange::GestureBegin(7),
                GuiParamChange::Value(7, 0.1),
                GuiParamChange::Value(7, 0.2),
                GuiParamChange::GestureEnd(7),
                GuiParamChange::GestureBegin(7),
                GuiParamChange::Value(7, 0.5),
                GuiParamChange::GestureEnd(7),
            ]
        );
    }

    #[test]
    fn atomic_backend_stays_small_on_stack_and_preserves_nested_gestures() {
        assert!(
            size_of::<GuiChangeQueue>() <= 2048,
            "GuiChangeQueue must stay small on stack: {} bytes",
            size_of::<GuiChangeQueue>()
        );
        let queue = GuiChangeQueue::new(4);
        assert_eq!(queue.begin_edit(1), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.begin_edit(1), EnqueueOutcome::NestedIgnored);
        assert_eq!(queue.end_edit(1), EnqueueOutcome::NestedIgnored);
        assert_eq!(queue.end_edit(1), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.end_edit(1), EnqueueOutcome::UnmatchedEndIgnored);

        let mut emitted = Vec::new();
        let outcome = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                emitted.push(ev);
                true
            },
        );
        assert_eq!(outcome.stop, FlushStop::Drained);
        assert_eq!(
            emitted,
            vec![
                GuiParamChange::GestureBegin(1),
                GuiParamChange::GestureEnd(1),
            ]
        );
    }

    #[test]
    fn phase2_rechecks_fifo_after_overflow_acquire_and_prevents_end_before_begin() {
        // Deterministically simulate the exact concurrent race:
        // Phase 2 emits slot 0's overflow value; inside its `try_push` callback
        // (simulating a concurrent producer thread), the producer pushes
        // `Begin(2)` into FIFO + saturates + spills `End(2)` into slot 1.
        // Phase 2 MUST abort before emitting slot 1's `End(2)` so `Begin(2)` in
        // FIFO is always emitted first!
        let queue = GuiChangeQueue::new(2);
        assert_eq!(queue.set_value(1, 0.1), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.set_value(1, 0.2), EnqueueOutcome::QueuedInFifo);
        // Spills param 1 into overflow slot 0.
        assert_eq!(queue.set_value(1, 0.3), EnqueueOutcome::DeferredToOverflow);

        let mut emitted = Vec::new();
        let mut injected = false;
        let first = queue.flush_with_limit(
            None,
            |_| true,
            Some(16),
            |ev| {
                emitted.push(ev);
                if !injected && ev == GuiParamChange::Value(1, 0.3) {
                    injected = true;
                    // Push GestureBegin(2) directly into now-empty FIFO, and spill
                    // Value(2, 0.9) + ClosePrior(End(2)) into overflow slot 1!
                    queue.push(GuiParamChange::GestureBegin(2)).unwrap();
                    let mut backend_ref = &queue.backend;
                    let slot = backend_ref
                        .overflow_record_for_param(2, OverflowMutation::Value(0.9))
                        .expect("overflow slot 1 free");
                    backend_ref.overflow_record_at_slot(
                        slot,
                        2,
                        OverflowMutation::End {
                            clear_pinned: false,
                        },
                    );
                }
                true
            },
        );
        assert_eq!(first.stop, FlushStop::BudgetExhausted);
        assert!(
            queue.has_pending_retry(),
            "FIFO preemption mid-Phase 2 must latch retry_pending"
        );
        // Drain the rest: Begin(2) MUST come before Value(2, 0.9) and End(2)!
        let second = queue.flush_with_limit(
            None,
            |_| true,
            Some(16),
            |ev| {
                emitted.push(ev);
                true
            },
        );
        assert_eq!(second.stop, FlushStop::Drained);
        assert!(queue.is_empty());

        let mut depth2 = 0_i32;
        for ev in &emitted {
            match *ev {
                GuiParamChange::GestureBegin(2) => {
                    assert_eq!(depth2, 0, "duplicate Begin(2)");
                    depth2 += 1;
                }
                GuiParamChange::GestureEnd(2) => {
                    assert_eq!(depth2, 1, "End(2) must never precede Begin(2)");
                    depth2 -= 1;
                }
                _ => {}
            }
        }
        assert_eq!(depth2, 0);
        assert!(emitted.contains(&GuiParamChange::Value(2, 0.9)));
    }

    #[test]
    fn phase2_respects_total_budget_and_latches_retry_pending() {
        let queue = GuiChangeQueue::new(2);
        // Push 2 FIFO values, then spill 3 distinct params' gestures into overflow.
        assert_eq!(queue.set_value(1, 0.1), EnqueueOutcome::QueuedInFifo);
        assert_eq!(queue.set_value(1, 0.2), EnqueueOutcome::QueuedInFifo);
        for p in 10..13 {
            assert_eq!(queue.begin_edit(p), EnqueueOutcome::DeferredToOverflow);
            assert_eq!(queue.set_value(p, 0.5), EnqueueOutcome::DeferredToOverflow);
            assert_eq!(queue.end_edit(p), EnqueueOutcome::DeferredToOverflow);
        }

        let mut emitted = Vec::new();
        let first = queue.flush_with_limit(
            None,
            |_| true,
            Some(4),
            |ev| {
                emitted.push(ev);
                true
            },
        );
        assert_eq!(first.stop, FlushStop::BudgetExhausted);
        assert_eq!(first.fifo_drained + first.overflow_drained, 4);
        assert!(queue.has_pending_retry());
        assert!(queue.take_retry_pending());

        loop {
            let outcome = queue.flush_with_limit(
                None,
                |_| true,
                Some(4),
                |ev| {
                    emitted.push(ev);
                    true
                },
            );
            if outcome.stop == FlushStop::Drained {
                break;
            }
        }
        assert!(queue.is_empty());
        assert!(!queue.has_pending_retry());
        for p in 10..13 {
            assert_eq!(
                emitted
                    .iter()
                    .filter(|e| **e == GuiParamChange::GestureBegin(p))
                    .count(),
                1
            );
            assert_eq!(
                emitted
                    .iter()
                    .filter(|e| **e == GuiParamChange::GestureEnd(p))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn concurrent_producer_consumer_atomic_backend_preserves_brackets_and_values() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let queue = Arc::new(GuiChangeQueue::new(8));
        let done = Arc::new(AtomicBool::new(false));
        let producer_q = Arc::clone(&queue);
        let producer_done = Arc::clone(&done);

        let producer = std::thread::spawn(move || {
            for round in 0..200_u32 {
                let p = round % 4;
                let _ = producer_q.begin_edit(p);
                for step in 0..16_u32 {
                    let v = f64::from(round * 16 + step);
                    let _ = producer_q.set_value(p, v);
                }
                let _ = producer_q.end_edit(p);
            }
            producer_done.store(true, Ordering::Release);
        });

        let mut open = [false; 4];
        let mut begins = [0_u32; 4];
        let mut ends = [0_u32; 4];
        let mut last_val = [None; 4];
        let mut tick = 0_u32;

        loop {
            let finished = done.load(Ordering::Acquire);
            let outcome = queue.flush_with_limit(
                None,
                |_| true,
                Some(9),
                |ev| {
                    tick = tick.wrapping_add(1);
                    if !finished && tick.is_multiple_of(13) {
                        return false;
                    }
                    match ev {
                        GuiParamChange::GestureBegin(p) => {
                            let idx = p as usize;
                            assert!(!open[idx], "duplicate GestureBegin on param {p}");
                            open[idx] = true;
                            begins[idx] += 1;
                        }
                        GuiParamChange::Value(p, v) => {
                            last_val[p as usize] = Some(v);
                        }
                        GuiParamChange::GestureEnd(p) => {
                            let idx = p as usize;
                            assert!(open[idx], "GestureEnd before GestureBegin on param {p}");
                            open[idx] = false;
                            ends[idx] += 1;
                        }
                    }
                    true
                },
            );
            if finished && outcome.stop == FlushStop::Drained && queue.is_empty() {
                break;
            }
            std::thread::yield_now();
        }

        producer.join().unwrap();
        assert!(queue.is_empty());
        for p in 0..4_u32 {
            let idx = p as usize;
            assert!(!open[idx], "unclosed gesture on param {p}");
            assert_eq!(begins[idx], 50, "lost Begin on param {p}");
            assert_eq!(ends[idx], 50, "lost End on param {p}");
            let expected_last_round = 196 + p;
            let expected_last = f64::from(expected_last_round * 16 + 15);
            assert_eq!(last_val[idx], Some(expected_last));
        }
    }

    #[derive(Default)]
    struct ProtocolCoverage {
        wraparound_hits: usize,
        repeated_retry_refusals: usize,
        overflow_backpressure_hits: usize,
        multi_gesture_overflow_hits: usize,
        nested_depth2_hits: usize,
        exhaustion_drops: usize,
    }

    struct EmittedTracker<const N: usize> {
        open: [bool; N],
        begins: [usize; N],
        ends: [usize; N],
        last_val: [Option<f64>; N],
    }

    impl<const N: usize> EmittedTracker<N> {
        const fn new() -> Self {
            Self {
                open: [false; N],
                begins: [0; N],
                ends: [0; N],
                last_val: [None; N],
            }
        }

        fn record(&mut self, ev: GuiParamChange) {
            match ev {
                GuiParamChange::GestureBegin(id) => {
                    let idx = id as usize;
                    assert!(idx < N, "unexpected param id {id}");
                    assert!(!self.open[idx], "duplicate Begin on param {id}");
                    self.open[idx] = true;
                    self.begins[idx] += 1;
                }
                GuiParamChange::Value(id, v) => {
                    let idx = id as usize;
                    assert!(idx < N, "unexpected param id {id}");
                    self.last_val[idx] = Some(v);
                }
                GuiParamChange::GestureEnd(id) => {
                    let idx = id as usize;
                    assert!(idx < N, "unexpected param id {id}");
                    assert!(self.open[idx], "unmatched End on param {id}");
                    self.open[idx] = false;
                    self.ends[idx] += 1;
                }
            }
        }
    }

    fn flush_step_checked<
        const CAP: usize,
        const OVERFLOW_SLOTS: usize,
        const TRACK_SLOTS: usize,
    >(
        queue: &mut LocalGestureQueue<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>,
        accept: bool,
        emitted: &mut EmittedTracker<TRACK_SLOTS>,
        expected_retry_head: &mut Option<GuiParamChange>,
        cov: &mut ProtocolCoverage,
    ) {
        let had_retry_before = expected_retry_head.is_some();
        let was_fifo_empty =
            queue.backend.store().fifo_is_empty() && !queue.backend.store().has_retry();
        let step_res = queue.flush_step(true, true, |ev| {
            if let Some(expected) = *expected_retry_head {
                assert_eq!(ev, expected, "retry head reordered");
            }
            if accept {
                *expected_retry_head = None;
                emitted.record(ev);
            }
            accept
        });
        if let FlushStep::HostBackpressure { refused } = step_res {
            assert!(!queue.is_empty());
            assert!(queue.has_pending_retry());
            if queue.backend.store().has_retry() {
                if had_retry_before {
                    cov.repeated_retry_refusals += 1;
                }
                *expected_retry_head = Some(refused);
            } else if was_fifo_empty {
                cov.overflow_backpressure_hits += 1;
            }
        }
    }

    fn drain_checked<const CAP: usize, const OVERFLOW_SLOTS: usize, const TRACK_SLOTS: usize>(
        queue: &mut LocalGestureQueue<CAP, OVERFLOW_SLOTS, TRACK_SLOTS>,
        emitted: &mut EmittedTracker<TRACK_SLOTS>,
        expected_retry_head: Option<GuiParamChange>,
    ) {
        let mut saw_first = false;
        let drain = queue.flush_with_limit(
            None,
            |_| true,
            None,
            |ev| {
                if !saw_first {
                    saw_first = true;
                    if let Some(expected) = expected_retry_head {
                        assert_eq!(ev, expected, "retry head not emitted first on drain");
                    }
                }
                emitted.record(ev);
                true
            },
        );
        assert_eq!(drain.stop, FlushStop::Drained);
        assert!(queue.is_empty());
    }

    fn run_single_param_sequence<const CAP: usize>(ops: &[u8], cov: &mut ProtocolCoverage) {
        let mut queue = LocalGestureQueue::<CAP, 1, 1>::from_backend(LocalBackend::new());
        let mut producer_depth: u32 = 0;
        let mut logical_begins: usize = 0;
        let mut logical_ends: usize = 0;
        let mut last_written: Option<f64> = None;

        let mut emitted = EmittedTracker::<1>::new();
        let mut expected_retry_head: Option<GuiParamChange> = None;
        let mut next_val: u32 = 1;

        for &op in ops {
            match op {
                0 => {
                    let pre_head = queue.backend.store().fifo_head();
                    let pre_len = queue.backend.store().fifo_len();
                    let outcome = queue.begin_edit(0);
                    if producer_depth == 0 {
                        assert!(matches!(
                            outcome,
                            EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                        ));
                        logical_begins += 1;
                    } else {
                        assert_eq!(outcome, EnqueueOutcome::NestedIgnored);
                        if producer_depth == 1 {
                            cov.nested_depth2_hits += 1;
                        }
                    }
                    if outcome == EnqueueOutcome::QueuedInFifo && pre_head + pre_len >= CAP {
                        cov.wraparound_hits += 1;
                    }
                    producer_depth += 1;
                }
                1 => {
                    let pre_head = queue.backend.store().fifo_head();
                    let pre_len = queue.backend.store().fifo_len();
                    let v = f64::from(next_val);
                    next_val += 1;
                    let outcome = queue.set_value(0, v);
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    if outcome == EnqueueOutcome::QueuedInFifo && pre_head + pre_len >= CAP {
                        cov.wraparound_hits += 1;
                    }
                    last_written = Some(v);
                }
                2 => {
                    let pre_head = queue.backend.store().fifo_head();
                    let pre_len = queue.backend.store().fifo_len();
                    let outcome = queue.end_edit(0);
                    if producer_depth == 0 {
                        assert_eq!(outcome, EnqueueOutcome::UnmatchedEndIgnored);
                    } else {
                        producer_depth -= 1;
                        if producer_depth == 0 {
                            assert!(matches!(
                                outcome,
                                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                            ));
                            if outcome == EnqueueOutcome::QueuedInFifo && pre_head + pre_len >= CAP
                            {
                                cov.wraparound_hits += 1;
                            }
                            if queue.backend.store().has_multi_gesture_overflow() {
                                cov.multi_gesture_overflow_hits += 1;
                            }
                            logical_ends += 1;
                        } else {
                            assert_eq!(outcome, EnqueueOutcome::NestedIgnored);
                        }
                    }
                }
                3 | 4 => flush_step_checked(
                    &mut queue,
                    op == 3,
                    &mut emitted,
                    &mut expected_retry_head,
                    cov,
                ),
                _ => unreachable!(),
            }
        }

        while producer_depth > 1 {
            assert_eq!(queue.end_edit(0), EnqueueOutcome::NestedIgnored);
            producer_depth -= 1;
        }
        if producer_depth == 1 {
            let outcome = queue.end_edit(0);
            assert!(matches!(
                outcome,
                EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
            ));
            logical_ends += 1;
        }

        drain_checked(&mut queue, &mut emitted, expected_retry_head);
        assert!(!emitted.open[0]);
        assert_eq!(emitted.begins[0], emitted.ends[0]);
        assert_eq!(emitted.begins[0], logical_begins);
        assert_eq!(emitted.ends[0], logical_ends);
        assert_eq!(
            emitted.last_val[0].map(f64::to_bits),
            last_written.map(f64::to_bits)
        );
    }

    fn run_two_param_sequence<const CAP: usize, const OVERFLOW_SLOTS: usize>(
        ops: &[u8],
        expect_lossless: bool,
        cov: &mut ProtocolCoverage,
    ) {
        let mut queue =
            LocalGestureQueue::<CAP, OVERFLOW_SLOTS, 2>::from_backend(LocalBackend::new());
        let mut producer_depth = [0u32; 2];
        let mut logical_begins = [0usize; 2];
        let mut logical_ends = [0usize; 2];
        let mut last_written: [Option<f64>; 2] = [None; 2];

        let mut emitted = EmittedTracker::<2>::new();
        let mut expected_retry_head: Option<GuiParamChange> = None;
        let mut next_val: u32 = 1;

        for &op in ops {
            match op {
                0..=5 => {
                    let is_second = op >= 3;
                    let p_idx = usize::from(is_second);
                    let param_id = u32::from(is_second);
                    match op % 3 {
                        0 => {
                            let outcome = queue.begin_edit(param_id);
                            if producer_depth[p_idx] == 0 {
                                if expect_lossless {
                                    assert!(matches!(
                                        outcome,
                                        EnqueueOutcome::QueuedInFifo
                                            | EnqueueOutcome::DeferredToOverflow
                                    ));
                                    logical_begins[p_idx] += 1;
                                } else if outcome == EnqueueOutcome::OverflowFallback {
                                    cov.exhaustion_drops += 1;
                                }
                            } else {
                                assert_eq!(outcome, EnqueueOutcome::NestedIgnored);
                                if producer_depth[p_idx] == 1 {
                                    cov.nested_depth2_hits += 1;
                                }
                            }
                            producer_depth[p_idx] += 1;
                        }
                        1 => {
                            let v = f64::from(next_val);
                            next_val += 1;
                            let outcome = queue.set_value(param_id, v);
                            if expect_lossless {
                                assert!(matches!(
                                    outcome,
                                    EnqueueOutcome::QueuedInFifo
                                        | EnqueueOutcome::DeferredToOverflow
                                ));
                                last_written[p_idx] = Some(v);
                            } else if outcome == EnqueueOutcome::OverflowFallback {
                                cov.exhaustion_drops += 1;
                            }
                        }
                        2 => {
                            let outcome = queue.end_edit(param_id);
                            if producer_depth[p_idx] == 0 {
                                assert_eq!(outcome, EnqueueOutcome::UnmatchedEndIgnored);
                            } else {
                                producer_depth[p_idx] -= 1;
                                if producer_depth[p_idx] == 0 {
                                    if expect_lossless {
                                        assert!(matches!(
                                            outcome,
                                            EnqueueOutcome::QueuedInFifo
                                                | EnqueueOutcome::DeferredToOverflow
                                        ));
                                        logical_ends[p_idx] += 1;
                                    } else if outcome == EnqueueOutcome::OverflowFallback {
                                        cov.exhaustion_drops += 1;
                                    }
                                } else {
                                    assert_eq!(outcome, EnqueueOutcome::NestedIgnored);
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
                6 | 7 => flush_step_checked(
                    &mut queue,
                    op == 6,
                    &mut emitted,
                    &mut expected_retry_head,
                    cov,
                ),
                _ => unreachable!(),
            }
        }

        for (p_idx, param_id) in [(0, 0u32), (1, 1u32)] {
            while producer_depth[p_idx] > 1 {
                assert_eq!(queue.end_edit(param_id), EnqueueOutcome::NestedIgnored);
                producer_depth[p_idx] -= 1;
            }
            if producer_depth[p_idx] == 1 {
                let outcome = queue.end_edit(param_id);
                if expect_lossless {
                    assert!(matches!(
                        outcome,
                        EnqueueOutcome::QueuedInFifo | EnqueueOutcome::DeferredToOverflow
                    ));
                    logical_ends[p_idx] += 1;
                }
            }
        }

        drain_checked(&mut queue, &mut emitted, expected_retry_head);
        for p_idx in 0..2 {
            assert!(!emitted.open[p_idx]);
            assert_eq!(emitted.begins[p_idx], emitted.ends[p_idx]);
            if expect_lossless {
                assert_eq!(emitted.begins[p_idx], logical_begins[p_idx]);
                assert_eq!(emitted.ends[p_idx], logical_ends[p_idx]);
                assert_eq!(
                    emitted.last_val[p_idx].map(f64::to_bits),
                    last_written[p_idx].map(f64::to_bits)
                );
            }
        }
    }

    #[test]
    fn exhaustive_single_param_five_and_six_step_protocol_sequences() {
        // Exhaustively enumerate all 5^6 = 15,625 six-step sequences for both
        // CAP=2 and CAP=4 (exercising FIFO saturation, ring-buffer wraparound,
        // multi-gesture overflow, overflow-slot backpressure, nested depth-2
        // edits, and repeated retry refusal).
        let mut cov2 = ProtocolCoverage::default();
        let mut ops6 = [0u8; 6];
        for mut code in 0..5usize.pow(6) {
            for slot in &mut ops6 {
                *slot = u8::try_from(code % 5).expect("rem < 5");
                code /= 5;
            }
            run_single_param_sequence::<2>(&ops6, &mut cov2);
        }
        assert!(cov2.wraparound_hits > 0);
        assert!(cov2.repeated_retry_refusals > 0);
        assert!(cov2.overflow_backpressure_hits > 0);
        assert!(cov2.multi_gesture_overflow_hits > 0);
        assert!(cov2.nested_depth2_hits > 0);

        let mut cov4 = ProtocolCoverage::default();
        for mut code in 0..5usize.pow(6) {
            for slot in &mut ops6 {
                *slot = u8::try_from(code % 5).expect("rem < 5");
                code /= 5;
            }
            run_single_param_sequence::<4>(&ops6, &mut cov4);
        }
        assert!(cov4.wraparound_hits > 0);
        assert!(cov4.repeated_retry_refusals > 0);
        assert!(cov4.nested_depth2_hits > 0);
    }

    #[test]
    fn exhaustive_two_param_and_exhaustion_five_step_protocol_sequences() {
        // Exhaustive symmetry-broken 5-step sweep (2 * 8^4 = 8,192 sequences)
        // across CAP=2 (lossless), CAP=4 (lossless), and CAP=2 with 1 overflow
        // slot (simultaneous exhaustion), plus 2,000 deterministic 12-step
        // traces for deep multi-gesture overflow and wraparound histories.
        let mut cov_cap2 = ProtocolCoverage::default();
        let mut cov_cap4 = ProtocolCoverage::default();
        let mut cov_exhaust = ProtocolCoverage::default();

        let mut ops5 = [0u8; 5];
        for first in [0u8, 1u8] {
            ops5[0] = first;
            for mut code in 0..8usize.pow(4) {
                for slot in &mut ops5[1..] {
                    *slot = u8::try_from(code & 7).expect("masked to 0..=7");
                    code >>= 3;
                }
                run_two_param_sequence::<2, 2>(&ops5, true, &mut cov_cap2);
                run_two_param_sequence::<4, 2>(&ops5, true, &mut cov_cap4);
                run_two_param_sequence::<2, 1>(&ops5, false, &mut cov_exhaust);
            }
        }
        assert!(cov_cap2.repeated_retry_refusals > 0);
        assert!(cov_cap2.nested_depth2_hits > 0);
        assert!(cov_cap4.repeated_retry_refusals > 0);
        assert!(cov_exhaust.exhaustion_drops > 0);

        let mut rng: u64 = 0x5EED_C1A9_2026_0001;
        let mut ops12 = [0u8; 12];
        for _ in 0..2_000 {
            for slot in &mut ops12 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                *slot = u8::try_from(rng & 7).expect("masked to 0..=7");
            }
            run_two_param_sequence::<2, 2>(&ops12, true, &mut cov_cap2);
            run_two_param_sequence::<4, 2>(&ops12, true, &mut cov_cap4);
            run_two_param_sequence::<2, 1>(&ops12, false, &mut cov_exhaust);
        }
        assert!(cov_cap2.overflow_backpressure_hits > 0);
        assert!(cov_cap4.overflow_backpressure_hits > 0);
        assert!(cov_exhaust.overflow_backpressure_hits > 0);
    }
}
