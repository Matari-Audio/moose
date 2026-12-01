//! Atomic multi-parameter edits: a preset recall, a macro, an undo step or a
//! module reorder that must reach the audio thread as one unit.
//!
//! Setting parameters one by one from the host or GUI thread lets a block
//! run between two of the writes and render a half-applied preset. A
//! [`ParamBatch`] is built off the audio thread, handed over through a
//! [`ParamBatchQueue`], and applied by the audio thread at a single block
//! boundary ([`ParamBatchQueue::apply`]). The spent batch goes back to the
//! host thread to be freed ([`ParamBatchQueue::reclaim`]), so the audio
//! thread never allocates or frees.
//!
//! Between submit and apply the host still has to answer `getParameter`
//! with the new values (validators read right after a load). The queue keeps
//! a per-parameter *pending overlay*: [`ParamBatchQueue::pending_value`]
//! returns the staged value until the audio thread lands it. `NaN` marks
//! "nothing staged".

use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_queue::ArrayQueue;

/// Bits of the "nothing staged" overlay sentinel (a quiet `NaN`).
const NO_OVERLAY: u64 = 0x7FF8_0000_0000_0000;

/// A set of `(param id, plain value)` edits applied together. Later edits to
/// the same parameter replace earlier ones.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParamBatch {
    edits: Vec<(u32, f64)>,
}

impl ParamBatch {
    /// An empty batch.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty batch with room for `n` edits.
    #[must_use]
    pub fn with_capacity(n: usize) -> Self {
        Self {
            edits: Vec::with_capacity(n),
        }
    }

    /// Stage `value` (plain) for `id`, replacing an earlier edit to `id`.
    /// `NaN` values are ignored.
    pub fn set(&mut self, id: u32, value: f64) {
        if value.is_nan() {
            return;
        }
        match self.edits.iter_mut().find(|(eid, _)| *eid == id) {
            Some(edit) => edit.1 = value,
            None => self.edits.push((id, value)),
        }
    }

    /// The staged edits, in first-set order.
    #[must_use]
    pub fn edits(&self) -> &[(u32, f64)] {
        &self.edits
    }

    /// Number of distinct parameters edited.
    #[must_use]
    pub fn len(&self) -> usize {
        self.edits.len()
    }

    /// No edits staged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// Fold `later` into this batch; its edits win.
    pub fn merge(&mut self, later: &Self) {
        for &(id, value) in &later.edits {
            self.set(id, value);
        }
    }
}

impl FromIterator<(u32, f64)> for ParamBatch {
    fn from_iter<I: IntoIterator<Item = (u32, f64)>>(iter: I) -> Self {
        let mut batch = Self::new();
        for (id, value) in iter {
            batch.set(id, value);
        }
        batch
    }
}

/// Host -> audio handoff for [`ParamBatch`]es with a pending overlay.
///
/// One slot: a batch submitted while another is still waiting is merged
/// into it on the host thread, so no edit is ever dropped and the audio
/// thread still applies everything at one boundary.
pub struct ParamBatchQueue {
    ready: ArrayQueue<Box<ParamBatch>>,
    retired: ArrayQueue<Box<ParamBatch>>,
    /// Sorted parameter IDs; `overlay[i]` is the staged value of `ids[i]`.
    ids: Box<[u32]>,
    overlay: Box<[AtomicU64]>,
}

impl ParamBatchQueue {
    /// A queue covering the parameters `ids` (any order). Edits to other IDs
    /// still apply but have no overlay.
    #[must_use]
    pub fn new(ids: impl IntoIterator<Item = u32>) -> Self {
        let mut ids: Vec<u32> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        let overlay = ids.iter().map(|_| AtomicU64::new(NO_OVERLAY)).collect();
        Self {
            ready: ArrayQueue::new(1),
            // Retired slots: one per apply between two host reclaims, with
            // slack. A full ring makes `submit` reclaim before pushing.
            retired: ArrayQueue::new(4),
            ids: ids.into_boxed_slice(),
            overlay,
        }
    }

    /// A queue covering every parameter of `params`.
    #[must_use]
    pub fn for_params<P: moose_params::Params>(params: &P) -> Self {
        Self::new(params.param_infos().iter().map(|info| info.id))
    }

    fn slot(&self, id: u32) -> Option<&AtomicU64> {
        self.ids
            .binary_search(&id)
            .ok()
            .map(|index| &self.overlay[index])
    }

    /// Host thread: hand `batch` to the audio thread. Its values show up in
    /// [`Self::pending_value`] immediately.
    pub fn submit(&self, batch: ParamBatch) {
        self.reclaim();
        if batch.is_empty() {
            return;
        }
        for &(id, value) in batch.edits() {
            if let Some(slot) = self.slot(id) {
                slot.store(value.to_bits(), Ordering::Release);
            }
        }
        // Single producer: if audio has not taken the waiting batch yet, take
        // it back and merge, so the slot is free for the merged batch.
        let merged = match self.ready.pop() {
            Some(mut waiting) => {
                waiting.merge(&batch);
                waiting
            }
            None => Box::new(batch),
        };
        if let Err(merged) = self.ready.push(merged) {
            // Unreachable with one producer; never lose edits regardless.
            drop(self.ready.force_push(merged));
        }
    }

    /// Any thread: the staged value of `id` if a submitted batch has not
    /// landed yet. Host getters return this before the live value.
    #[must_use]
    pub fn pending_value(&self, id: u32) -> Option<f64> {
        let bits = self.slot(id)?.load(Ordering::Acquire);
        let value = f64::from_bits(bits);
        (!value.is_nan()).then_some(value)
    }

    /// `pending_value(id)` or else `live`.
    #[must_use]
    pub fn value_or(&self, id: u32, live: f64) -> f64 {
        self.pending_value(id).unwrap_or(live)
    }

    /// Audio thread, at a block boundary before `process`: apply the waiting
    /// batch, if any, through `set_plain`. Allocation-free and lock-free; the
    /// spent batch is parked for [`Self::reclaim`]. Returns whether a batch
    /// landed.
    pub fn apply<P: moose_params::Params>(&self, params: &P) -> bool {
        self.apply_with(|id, value| params.set_plain(id, value))
    }

    /// [`Self::apply`] through a custom setter (e.g. a wrapper that also
    /// emits host notifications).
    pub fn apply_with(&self, mut set: impl FnMut(u32, f64)) -> bool {
        let Some(batch) = self.ready.pop() else {
            return false;
        };
        for &(id, value) in batch.edits() {
            set(id, value);
            // Clear the overlay only if it still shows this batch's value;
            // a newer submit's staged value stays visible.
            if let Some(slot) = self.slot(id) {
                let _ = slot.compare_exchange(
                    value.to_bits(),
                    NO_OVERLAY,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
        }
        // Full only if the host never reclaims; then the batch frees here,
        // which is still correct, just not RT-ideal.
        let _ = self.retired.push(batch);
        true
    }

    /// Host thread: free batches the audio thread finished with.
    pub fn reclaim(&self) {
        while self.retired.pop().is_some() {}
    }

    /// A batch is waiting for the audio thread.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        !self.ready.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn batch_set_replaces_and_ignores_nan() {
        let mut b = ParamBatch::new();
        b.set(1, 0.5);
        b.set(2, 0.25);
        b.set(1, 0.75);
        b.set(3, f64::NAN);
        assert_eq!(b.edits(), &[(1, 0.75), (2, 0.25)]);
    }

    #[test]
    fn overlay_shows_staged_values_until_applied() {
        let q = ParamBatchQueue::new([10, 20, 30]);
        let live: [AtomicU64; 3] = Default::default();
        q.submit([(10, 0.5), (20, 0.25)].into_iter().collect());
        assert_eq!(q.pending_value(10), Some(0.5));
        assert_eq!(q.pending_value(30), None);
        assert!(q.apply_with(|id, v| {
            live[(id / 10 - 1) as usize].store(v.to_bits(), Ordering::Relaxed);
        }));
        assert_eq!(q.pending_value(10), None, "landed: overlay cleared");
        assert_eq!(f64::from_bits(live[0].load(Ordering::Relaxed)), 0.5);
        assert!(!q.apply_with(|_, _| unreachable!()), "nothing waiting");
    }

    #[test]
    fn waiting_batches_merge_instead_of_dropping() {
        let q = ParamBatchQueue::new([1, 2, 3]);
        q.submit([(1, 0.1), (2, 0.2)].into_iter().collect());
        q.submit([(2, 0.9), (3, 0.3)].into_iter().collect());
        let mut got = Vec::new();
        q.apply_with(|id, v| got.push((id, v)));
        got.sort_by_key(|e| e.0);
        assert_eq!(got, vec![(1, 0.1), (2, 0.9), (3, 0.3)]);
    }

    /// The audio thread sees a batch whole or not at all: every block reads
    /// all parameters after applying, and each batch writes the same value
    /// to all of them, so a torn batch shows two different values.
    #[cfg_attr(miri, ignore = "concurrency soak")]
    #[test]
    fn audio_never_sees_a_torn_batch() {
        const N: u32 = 16;
        let q = Arc::new(ParamBatchQueue::new(0..N));
        let live: Arc<Vec<AtomicU64>> = Arc::new((0..N).map(|_| AtomicU64::new(0)).collect());
        let audio = {
            let (q, live) = (Arc::clone(&q), Arc::clone(&live));
            std::thread::spawn(move || {
                let mut blocks = 0u32;
                let mut last = 0.0;
                while last < 2000.0 {
                    q.apply_with(|id, v| live[id as usize].store(v.to_bits(), Ordering::Relaxed));
                    let first = f64::from_bits(live[0].load(Ordering::Relaxed));
                    for p in live.iter() {
                        assert_eq!(f64::from_bits(p.load(Ordering::Relaxed)), first, "torn");
                    }
                    assert!(first >= last, "batches applied out of order");
                    last = first;
                    blocks += 1;
                }
                blocks
            })
        };
        for k in 1..=2000u32 {
            q.submit((0..N).map(|id| (id, f64::from(k))).collect());
        }
        assert!(audio.join().unwrap() > 0);
        q.reclaim();
        assert!(!q.is_pending());
    }
}
