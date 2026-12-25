//! A plugin's undo and redo history.
//!
//! A [`Step`] is one user action: the parameters it moved and the other state
//! it changed ([`StatePart`]). [`History`] keeps the steps within a step and a
//! byte limit. Record user actions only: a value that host automation wrote is
//! never a step.
//!
//! Host or GUI thread only.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

/// State outside the parameters that a step changes: a curve, a loaded file,
/// a preset name. It holds the side that is not live.
pub trait StatePart: Send {
    /// Exchanges the kept side with the live one. `false`: the state cannot
    /// take it now, and nothing changed.
    fn swap(&mut self) -> bool;
    /// The memory that the kept side holds.
    fn bytes(&self) -> usize;
}

/// One parameter's move in a step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Delta {
    pub id: u32,
    pub before: f64,
    pub after: f64,
}

/// One user action.
pub struct Step {
    label: Cow<'static, str>,
    params: Vec<Delta>,
    parts: Vec<Box<dyn StatePart>>,
}

impl fmt::Debug for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Step")
            .field("label", &self.label)
            .field("params", &self.params)
            .field("parts", &self.parts.len())
            .finish()
    }
}

impl Step {
    pub fn new(label: impl Into<Cow<'static, str>>) -> Self {
        Self {
            label: label.into(),
            params: Vec::new(),
            parts: Vec::new(),
        }
    }

    /// Adds a move of `id`. A second move of the same parameter joins the
    /// first; one that ends where it began is nothing.
    pub fn param(&mut self, id: u32, before: f64, after: f64) {
        match self.params.iter_mut().find(|delta| delta.id == id) {
            Some(delta) => delta.after = after,
            None => self.params.push(Delta { id, before, after }),
        }
        self.params
            .retain(|delta| delta.before.to_bits() != delta.after.to_bits());
    }

    /// Adds a change that is already live: `part` holds the state before it.
    pub fn part(&mut self, part: Box<dyn StatePart>) {
        self.parts.push(part);
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn params(&self) -> &[Delta] {
        &self.params
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.params.is_empty() && self.parts.is_empty()
    }

    /// Swaps every part, the last first when `back`. `false`: a part refused,
    /// and the parts before it are as they were.
    #[must_use]
    pub fn swap_parts(&mut self, back: bool) -> bool {
        let count = self.parts.len();
        let at = |i: usize| if back { count - 1 - i } else { i };
        for i in 0..count {
            if !self.parts[at(i)].swap() {
                for done in (0..i).rev() {
                    self.parts[at(done)].swap();
                }
                return false;
            }
        }
        true
    }

    fn bytes(&self) -> usize {
        size_of::<Self>()
            + size_of_val(self.params.as_slice())
            + self.parts.iter().map(|part| part.bytes()).sum::<usize>()
    }
}

/// Undo and redo steps, the oldest dropped first.
#[derive(Debug)]
pub struct History {
    /// `[..at]` can be undone, `[at..]` redone.
    steps: VecDeque<Step>,
    at: usize,
    max_steps: usize,
    max_bytes: usize,
}

impl Default for History {
    fn default() -> Self {
        Self::new(256, 4 * 1024 * 1024)
    }
}

impl History {
    #[must_use]
    pub const fn new(max_steps: usize, max_bytes: usize) -> Self {
        Self {
            steps: VecDeque::new(),
            at: 0,
            max_steps,
            max_bytes,
        }
    }

    /// Records a finished action and drops the steps that could be redone. A
    /// step that changed nothing is not recorded.
    pub fn push(&mut self, step: Step) {
        if step.is_empty() {
            return;
        }
        self.steps.truncate(self.at);
        self.steps.push_back(step);
        self.at = self.steps.len();
        self.trim();
    }

    fn trim(&mut self) {
        while self.steps.len() > self.max_steps
            || self.steps.iter().map(Step::bytes).sum::<usize>() > self.max_bytes
        {
            if self.at > 0 {
                self.steps.pop_front();
                self.at -= 1;
            } else if self.steps.pop_back().is_none() {
                break;
            }
        }
    }

    /// The step that [`Self::undo`] takes back.
    #[must_use]
    pub fn next_undo(&self) -> Option<&Step> {
        self.at.checked_sub(1).and_then(|at| self.steps.get(at))
    }

    /// The step that [`Self::redo`] does again.
    #[must_use]
    pub fn next_redo(&self) -> Option<&Step> {
        self.steps.get(self.at)
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.at > 0
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.at < self.steps.len()
    }

    /// How many steps can be undone.
    #[must_use]
    pub const fn undo_len(&self) -> usize {
        self.at
    }

    /// Takes the last step back. Its state parts are swapped here; the caller
    /// writes the returned `(id, value)` parameters. `None`: nothing to undo,
    /// or the state refused, and then nothing changed.
    pub fn undo(&mut self) -> Option<Vec<(u32, f64)>> {
        let step = self.steps.get_mut(self.at.checked_sub(1)?)?;
        if !step.swap_parts(true) {
            return None;
        }
        let values = step.params.iter().map(|d| (d.id, d.before)).collect();
        self.at -= 1;
        self.trim();
        Some(values)
    }

    /// Does the step that was undone last again, as [`Self::undo`].
    pub fn redo(&mut self) -> Option<Vec<(u32, f64)>> {
        let step = self.steps.get_mut(self.at)?;
        if !step.swap_parts(false) {
            return None;
        }
        let values = step.params.iter().map(|d| (d.id, d.after)).collect();
        self.at += 1;
        self.trim();
        Some(values)
    }

    /// Forgets every step, for a newly loaded session.
    pub fn clear(&mut self) {
        self.steps.clear();
        self.at = 0;
    }
}

/// A shared value as a state part: the loaded preset's name, the A/B sets.
#[derive(Debug)]
pub struct Swap<T> {
    live: Arc<Mutex<T>>,
    kept: T,
}

impl<T> Swap<T> {
    /// A part that puts `next` into `live`.
    #[must_use]
    pub fn new(live: &Arc<Mutex<T>>, next: T) -> Self {
        Self {
            live: Arc::clone(live),
            kept: next,
        }
    }
}

impl<T: Send> StatePart for Swap<T> {
    fn swap(&mut self) -> bool {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::swap(&mut *live, &mut self.kept);
        true
    }

    fn bytes(&self) -> usize {
        size_of::<T>()
    }
}
