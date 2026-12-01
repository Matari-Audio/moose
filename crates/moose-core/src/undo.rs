//! Plugin-side parameter undo history for hosts without their own (or for a
//! plugin's own undo button).
//!
//! Each change is a 24-byte [`Delta`] (`param index`, `before`, `after`).
//! Nothing is allocated until the first edit; the log then holds up to a
//! fixed byte budget (64 KiB by default, ~2700 deltas) and forgets the oldest
//! steps beyond it. Edits between [`UndoLog::begin_group`] and
//! [`UndoLog::end_group`] (nestable) form one step. [`UndoLog::undo`] and
//! [`UndoLog::redo`] return the step as a [`ParamBatch`] to submit through a
//! [`ParamBatchQueue`](crate::param_batch::ParamBatchQueue), so a multi-param
//! step lands atomically.
//!
//! Host/GUI thread only.

use std::borrow::Cow;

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

#[cfg(test)]
mod tests {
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
}
