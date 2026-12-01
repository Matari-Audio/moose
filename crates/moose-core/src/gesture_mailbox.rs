//! Lock-free editor gesture mailbox: GUI -> host/audio parameter traffic.
//!
//! A knob drag produces thousands of values per second, but the host only
//! needs the newest value per parameter plus the gesture edges (begin, end,
//! group). [`GestureMailbox`] keeps:
//!
//! - `latest`: one atomic per parameter, overwritten by every move (values
//!   coalesce, so the producer never blocks or fails);
//! - `dirty`: a bitset of parameters with an undelivered value;
//! - a bounded edge ring for `Begin` / `End(final value)` / group edges, in
//!   the order they were posted;
//! - `end_pending`: a bitset that catches an `End` the full ring could not
//!   take, so the end of a drag and its final value are never lost;
//! - group balance counters: a group `Begin` dropped on a full ring also
//!   drops its matching `End`, and a group `End` the ring cannot take is
//!   delivered later, so the host never sees an unbalanced group.
//!
//! Producers (any thread) never lock or allocate. One consumer drains with
//! [`GestureMailbox::drain`].

use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_queue::ArrayQueue;

use crate::editor::EditGroup;

/// One delivered gesture event. `u32` fields are parameter *indices*.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GestureEvent {
    /// The user grabbed the control.
    Begin(u32),
    /// Newest value (coalesced) for the parameter.
    Value(u32, f64),
    /// The user released the control; carries the final value.
    End(u32, f64),
    /// A group of edits (one undo step) opened or closed.
    Group(EditGroup),
}

#[derive(Clone, Copy, Debug)]
enum Edge {
    Begin(u32),
    End(u32),
    Group(EditGroup),
}

/// Default edge ring size: plenty for human-speed gestures between drains.
pub const GESTURE_EDGE_CAPACITY: usize = 256;

/// See the [module docs](self).
pub struct GestureMailbox {
    latest: Box<[AtomicU64]>,
    dirty: Box<[AtomicU64]>,
    end_pending: Box<[AtomicU64]>,
    edges: ArrayQueue<Edge>,
    /// Edges dropped on a full ring (begins and groups; ends never drop).
    dropped: AtomicU64,
    /// Group `End`s to swallow because their `Begin` was dropped.
    group_skip: AtomicU64,
    /// Group `End`s the full ring could not take; delivered once it drains.
    group_end_pending: AtomicU64,
}

impl GestureMailbox {
    /// A mailbox for parameters `0..num_params` with the default edge ring.
    #[must_use]
    pub fn new(num_params: usize) -> Self {
        Self::with_edge_capacity(num_params, GESTURE_EDGE_CAPACITY)
    }

    /// A mailbox with an explicit edge ring size (at least one).
    #[must_use]
    pub fn with_edge_capacity(num_params: usize, edges: usize) -> Self {
        let words = num_params.div_ceil(64);
        Self {
            latest: (0..num_params).map(|_| AtomicU64::new(0)).collect(),
            dirty: (0..words).map(|_| AtomicU64::new(0)).collect(),
            end_pending: (0..words).map(|_| AtomicU64::new(0)).collect(),
            edges: ArrayQueue::new(edges.max(1)),
            dropped: AtomicU64::new(0),
            group_skip: AtomicU64::new(0),
            group_end_pending: AtomicU64::new(0),
        }
    }

    /// Number of parameters covered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.latest.len()
    }

    /// No parameters covered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.latest.is_empty()
    }

    fn bit(index: u32) -> (usize, u64) {
        ((index / 64) as usize, 1u64 << (index % 64))
    }

    /// Post a new value. Wait-free; overwrites any undelivered value.
    /// Out-of-range indices are ignored.
    pub fn set(&self, index: u32, value: f64) {
        let Some(slot) = self.latest.get(index as usize) else {
            return;
        };
        slot.store(value.to_bits(), Ordering::Release);
        let (word, bit) = Self::bit(index);
        self.dirty[word].fetch_or(bit, Ordering::Release);
    }

    /// Post a gesture start.
    pub fn begin(&self, index: u32) {
        if (index as usize) < self.latest.len() && self.edges.push(Edge::Begin(index)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Post a gesture end with its final `value`. Never lost: on a full
    /// ring the end is recorded in a bitset and delivered on the next drain.
    pub fn end(&self, index: u32, value: f64) {
        self.set(index, value);
        if (index as usize) < self.latest.len() && self.edges.push(Edge::End(index)).is_err() {
            let (word, bit) = Self::bit(index);
            self.end_pending[word].fetch_or(bit, Ordering::Release);
        }
    }

    /// Post a group edge. Groups stay balanced on a full ring: a dropped
    /// `Begin` drops its `End` too (the edits arrive ungrouped), and an `End`
    /// whose `Begin` went out is never dropped.
    pub fn group(&self, edge: EditGroup) {
        if edge == EditGroup::End && self.take_group_skip() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.edges.push(Edge::Group(edge)).is_err() {
            match edge {
                EditGroup::Begin => {
                    self.group_skip.fetch_add(1, Ordering::AcqRel);
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                EditGroup::End => {
                    self.group_end_pending.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
    }

    /// Consume one pending group-`End` skip, if any.
    fn take_group_skip(&self) -> bool {
        let mut n = self.group_skip.load(Ordering::Acquire);
        while n > 0 {
            match self.group_skip.compare_exchange_weak(
                n,
                n - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
        false
    }

    /// Edges dropped because the ring was full (never `End`s).
    #[must_use]
    pub fn dropped_edges(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn take_value(&self, index: u32) -> Option<f64> {
        let (word, bit) = Self::bit(index);
        (self.dirty[word].fetch_and(!bit, Ordering::AcqRel) & bit != 0)
            .then(|| f64::from_bits(self.latest[index as usize].load(Ordering::Acquire)))
    }

    /// Consumer: deliver everything posted so far, edges in posting order.
    /// A value posted before an `End` is delivered before it, and an `End`
    /// always carries the newest value of its parameter.
    pub fn drain(&self, mut f: impl FnMut(GestureEvent)) {
        // Bound the pass so a producer posting nonstop can't starve the
        // consumer; anything left goes in the next drain.
        let mut ring_empty = false;
        for _ in 0..self.edges.capacity() {
            let Some(edge) = self.edges.pop() else {
                ring_empty = true;
                break;
            };
            match edge {
                Edge::Begin(i) => f(GestureEvent::Begin(i)),
                Edge::Group(g) => f(GestureEvent::Group(g)),
                Edge::End(i) => {
                    if let Some(v) = self.take_value(i) {
                        f(GestureEvent::Value(i, v));
                    }
                    let v = f64::from_bits(self.latest[i as usize].load(Ordering::Acquire));
                    f(GestureEvent::End(i, v));
                }
            }
        }
        for (word, dirty) in self.dirty.iter().enumerate() {
            let mut bits = dirty.load(Ordering::Acquire);
            while bits != 0 {
                #[allow(clippy::cast_possible_truncation)]
                let index = (word * 64) as u32 + bits.trailing_zeros();
                bits &= bits - 1;
                if let Some(v) = self.take_value(index) {
                    f(GestureEvent::Value(index, v));
                }
            }
        }
        for (word, pending) in self.end_pending.iter().enumerate() {
            let mut bits = pending.swap(0, Ordering::AcqRel);
            while bits != 0 {
                #[allow(clippy::cast_possible_truncation)]
                let index = (word * 64) as u32 + bits.trailing_zeros();
                bits &= bits - 1;
                let v = f64::from_bits(self.latest[index as usize].load(Ordering::Acquire));
                f(GestureEvent::End(index, v));
            }
        }
        // Overflowed group ends close groups whose `Begin` is still queued
        // until the ring is empty, so they only go out after it.
        if ring_empty || self.edges.is_empty() {
            for _ in 0..self.group_end_pending.swap(0, Ordering::AcqRel) {
                f(GestureEvent::Group(EditGroup::End));
            }
        }
    }
}

/// Host-side parameter operations a format wrapper provides to drain an
/// editor's gestures into (VST3 `IComponentHandler`, CLAP param events, AU
/// parameter listeners).
pub trait EditorHostOps {
    fn begin_edit(&self, id: u32);
    fn set_param(&self, id: u32, plain: f64);
    fn end_edit(&self, id: u32);
    fn group_edits(&self, edge: EditGroup);
}

/// The state an editor shares with its wrapper, in one place: the parameter
/// store, the audio->editor feedback, and the editor->host gesture mailbox.
/// Wrappers call [`Self::flush`] from their host-thread tick.
pub struct SharedEditorView<Pm> {
    pub params: std::sync::Arc<Pm>,
    pub feedback: std::sync::Arc<crate::editor::EditorFeedback>,
    gestures: GestureMailbox,
    /// Parameter IDs by mailbox index.
    ids: Box<[u32]>,
}

impl<Pm: moose_params::Params> SharedEditorView<Pm> {
    /// A view over `params` with a mailbox slot per parameter.
    #[must_use]
    pub fn new(
        params: std::sync::Arc<Pm>,
        feedback: std::sync::Arc<crate::editor::EditorFeedback>,
    ) -> Self {
        let ids: Box<[u32]> = params.param_infos().iter().map(|i| i.id).collect();
        Self {
            gestures: GestureMailbox::new(ids.len()),
            params,
            feedback,
            ids,
        }
    }

    fn index(&self, id: u32) -> Option<u32> {
        #[allow(clippy::cast_possible_truncation)]
        self.ids.iter().position(|&x| x == id).map(|i| i as u32)
    }

    /// Editor: grab a control.
    pub fn begin_edit(&self, id: u32) {
        if let Some(i) = self.index(id) {
            self.gestures.begin(i);
        }
    }

    /// Editor: move a control. Writes the store now; the host hears the
    /// newest value on the next flush.
    pub fn set_param(&self, id: u32, plain: f64) {
        self.params.set_plain(id, plain);
        if let Some(i) = self.index(id) {
            self.gestures.set(i, plain);
        }
    }

    /// Editor: release a control at `plain`.
    pub fn end_edit(&self, id: u32, plain: f64) {
        self.params.set_plain(id, plain);
        if let Some(i) = self.index(id) {
            self.gestures.end(i, plain);
        }
    }

    /// Editor: open or close a group of edits.
    pub fn group(&self, edge: EditGroup) {
        self.gestures.group(edge);
    }

    /// Wrapper (host thread): forward pending gestures to the host.
    pub fn flush(&self, ops: &dyn EditorHostOps) {
        self.gestures.drain(|event| match event {
            GestureEvent::Begin(i) => ops.begin_edit(self.ids[i as usize]),
            GestureEvent::Value(i, v) => ops.set_param(self.ids[i as usize], v),
            GestureEvent::End(i, v) => {
                ops.set_param(self.ids[i as usize], v);
                ops.end_edit(self.ids[i as usize]);
            }
            GestureEvent::Group(g) => ops.group_edits(g),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn values_coalesce_and_edges_keep_order() {
        let m = GestureMailbox::new(4);
        m.group(EditGroup::Begin);
        m.begin(2);
        for v in 0..100 {
            m.set(2, f64::from(v));
        }
        m.end(2, 7.5);
        m.group(EditGroup::End);
        m.set(3, 1.0);
        let mut got = Vec::new();
        m.drain(|e| got.push(e));
        assert_eq!(
            got,
            vec![
                GestureEvent::Group(EditGroup::Begin),
                GestureEvent::Begin(2),
                GestureEvent::Value(2, 7.5),
                GestureEvent::End(2, 7.5),
                GestureEvent::Group(EditGroup::End),
                GestureEvent::Value(3, 1.0),
            ]
        );
        got.clear();
        m.drain(|e| got.push(e));
        assert_eq!(got, []);
    }

    /// Tiny edge ring, a producer hammering drags across many parameters and
    /// a consumer draining slowly: every drag's final value must arrive as
    /// an `End`, and each parameter's last delivered value must be the last
    /// value posted.
    #[cfg_attr(miri, ignore = "concurrency soak")]
    #[test]
    fn final_drag_value_survives_saturation() {
        const PARAMS: u32 = 70; // spans two bitset words
        const DRAGS: u32 = 300;
        let m = Arc::new(GestureMailbox::with_edge_capacity(PARAMS as usize, 2));
        let producer = {
            let m = Arc::clone(&m);
            std::thread::spawn(move || {
                for d in 0..DRAGS {
                    let p = d % PARAMS;
                    m.begin(p);
                    for k in 0..200 {
                        m.set(p, f64::from(d * 1000 + k));
                    }
                    m.end(p, f64::from(d * 1000 + 999));
                }
            })
        };
        let mut last_end = vec![None; PARAMS as usize];
        let mut last_value = vec![None; PARAMS as usize];
        let mut record = |e| match e {
            GestureEvent::End(p, v) => {
                last_end[p as usize] = Some(v);
                last_value[p as usize] = Some(v);
            }
            GestureEvent::Value(p, v) => last_value[p as usize] = Some(v),
            _ => {}
        };
        while !producer.is_finished() {
            m.drain(&mut record);
            std::thread::yield_now();
        }
        producer.join().unwrap();
        m.drain(&mut record);
        for p in 0..PARAMS {
            let final_drag = (0..DRAGS).rev().find(|d| d % PARAMS == p).unwrap();
            let expect = f64::from(final_drag * 1000 + 999);
            assert_eq!(
                last_end[p as usize],
                Some(expect),
                "param {p} lost its final End"
            );
            assert_eq!(
                last_value[p as usize],
                Some(expect),
                "param {p} final value"
            );
        }
    }
}
