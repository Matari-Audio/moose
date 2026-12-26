//! The newest history of a few audio lanes, for an oscilloscope: the audio thread overwrites
//! the oldest frames, the editor copies what it wants and learns what it lost.
//!
//! Next to it, [`AudioTap`](crate::AudioTap) keeps every sample for an analyzer, and
//! [`TelemetrySlot`](crate::TelemetrySlot) keeps only the last value.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};

use crossbeam_utils::CachePadded;

const NO_NOTE: u64 = u64::MAX;

/// Which frames a read of a [`ScopeTap`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScopeSpan {
    /// The position of the first frame that was copied.
    pub start_sample: u64,
    /// The position after the last one. Pass it to the next [`ScopeTap::read_since`].
    pub end_sample: u64,
    /// Wanted frames that the audio thread had already overwritten.
    pub lost: u64,
}

impl ScopeSpan {
    #[must_use]
    pub const fn len(self) -> usize {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "at most the ring's capacity"
        )]
        let len = self.end_sample.saturating_sub(self.start_sample) as usize;
        len
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.len() == 0
    }
}

/// A ring of frames with `LANES` samples each. One thread pushes, any thread reads.
///
/// A push never waits, locks or allocates, and while the tap is hidden it is one relaxed load.
/// A read never returns a frame that was overwritten while it was copied.
#[derive(Debug)]
pub struct ScopeTap<const LANES: usize = 2> {
    ring: Box<[[AtomicU32; LANES]]>,
    /// Where the audio thread will be after the push that it is in.
    head: CachePadded<AtomicU64>,
    /// Up to where the frames are written.
    written: CachePadded<AtomicU64>,
    /// Frames before this are not returned.
    floor: AtomicU64,
    visible: AtomicBool,
    note: AtomicU64,
}

impl<const LANES: usize> ScopeTap<LANES> {
    /// A visible tap that holds at least `frames` frames, rounded up to a power of two.
    #[must_use]
    pub fn new(frames: usize) -> Self {
        Self::with_visibility(frames, true)
    }

    /// The same, but it takes nothing in until [`Self::set_visible`].
    #[must_use]
    pub fn new_hidden(frames: usize) -> Self {
        Self::with_visibility(frames, false)
    }

    fn with_visibility(frames: usize, visible: bool) -> Self {
        Self {
            ring: (0..frames.max(1).next_power_of_two())
                .map(|_| std::array::from_fn(|_| AtomicU32::new(0)))
                .collect(),
            head: CachePadded::new(AtomicU64::new(0)),
            written: CachePadded::new(AtomicU64::new(0)),
            floor: AtomicU64::new(0),
            visible: AtomicBool::new(visible),
            note: AtomicU64::new(NO_NOTE),
        }
    }

    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.ring.len()
    }

    #[inline]
    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    /// Turns the tap on or off. What it held before is not returned any more.
    pub fn set_visible(&self, visible: bool) {
        if self.is_visible() == visible {
            return;
        }
        if !visible {
            self.visible.store(false, Ordering::Release);
        }
        self.clear();
        if visible {
            self.visible.store(true, Ordering::Release);
        }
    }

    /// Forgets all frames. Positions go on counting.
    pub fn clear(&self) {
        self.floor
            .store(self.head.load(Ordering::Acquire), Ordering::Release);
        self.note.store(NO_NOTE, Ordering::Release);
    }

    /// Frames pushed so far while visible.
    #[inline]
    #[must_use]
    pub fn written_samples(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// Audio thread: a note starts `offset` frames into the next push.
    #[inline]
    pub fn mark_note(&self, offset: u64) {
        if self.is_visible() {
            let at = self.written.load(Ordering::Relaxed).wrapping_add(offset);
            self.note.store(at, Ordering::Release);
        }
    }

    /// The position at which the last note started.
    #[inline]
    #[must_use]
    pub fn note_sample(&self) -> Option<u64> {
        let at = self.note.load(Ordering::Acquire);
        (at != NO_NOTE).then_some(at)
    }

    /// Audio thread: takes in a block, as long as its shortest lane.
    #[inline]
    pub fn push(&self, lanes: [&[f32]; LANES]) {
        let frames = lanes.iter().map(|lane| lane.len()).min().unwrap_or(0);
        if frames == 0 || !self.is_visible() {
            return;
        }
        let start = self.written.load(Ordering::Relaxed);
        let end = start.wrapping_add(frames as u64);
        self.head.store(end, Ordering::Relaxed);
        fence(Ordering::Release);
        // Of a block longer than the ring only the end stays.
        for i in frames.saturating_sub(self.ring.len())..frames {
            let slot = self.slot(start.wrapping_add(i as u64));
            for (cell, lane) in slot.iter().zip(lanes) {
                cell.store(lane[i].to_bits(), Ordering::Relaxed);
            }
        }
        self.written.store(end, Ordering::Release);
    }

    /// Copies all frames since position `from` that are still there, one lane into each `out`.
    pub fn read_since(&self, from: u64, out: [&mut Vec<f32>; LANES]) -> ScopeSpan {
        self.read(from, self.written.load(Ordering::Acquire), out)
    }

    /// Copies the newest `frames` frames, or all if there are fewer.
    pub fn read_last(&self, frames: usize, out: [&mut Vec<f32>; LANES]) -> ScopeSpan {
        let end = self.written.load(Ordering::Acquire);
        let from = end.saturating_sub(frames.min(self.ring.len()) as u64);
        self.read(from, end, out)
    }

    /// Copies the frames `from..end` that are there, for a view that does not end at the newest one.
    pub fn read_range(&self, from: u64, end: u64, out: [&mut Vec<f32>; LANES]) -> ScopeSpan {
        self.read(from, end.min(self.written.load(Ordering::Acquire)), out)
    }

    fn read(&self, from: u64, end: u64, mut out: [&mut Vec<f32>; LANES]) -> ScopeSpan {
        let size = self.ring.len() as u64;
        let from = from.max(self.floor.load(Ordering::Acquire)).min(end);
        let start = from.max(end.saturating_sub(size));
        for lane in &mut out {
            lane.clear();
            lane.reserve(usize::try_from(end - start).unwrap_or(0));
        }
        for at in start..end {
            for (lane, cell) in out.iter_mut().zip(self.slot(at)) {
                lane.push(f32::from_bits(cell.load(Ordering::Relaxed)));
            }
        }
        // The audio thread may have come round while this copied: what it wrote over goes.
        fence(Ordering::Acquire);
        let head = self.head.load(Ordering::Relaxed);
        let whole = head.saturating_sub(size).clamp(start, end);
        if whole > start {
            let torn = usize::try_from(whole - start).unwrap_or(usize::MAX);
            for lane in &mut out {
                lane.drain(..torn.min(lane.len()));
            }
        }
        ScopeSpan {
            start_sample: whole,
            end_sample: end,
            lost: whole - from,
        }
    }

    #[inline]
    fn slot(&self, at: u64) -> &[AtomicU32; LANES] {
        #[allow(clippy::cast_possible_truncation, reason = "masked to the ring")]
        let index = at as usize & (self.ring.len() - 1);
        &self.ring[index]
    }
}

impl ScopeTap<2> {
    /// Audio thread: [`Self::push`] for a left and a right channel.
    #[inline]
    pub fn push_stereo(&self, left: &[f32], right: &[f32]) {
        self.push([left, right]);
    }

    /// [`Self::read_last`] for a left and a right channel.
    pub fn snapshot_stereo_into(
        &self,
        frames: usize,
        left: &mut Vec<f32>,
        right: &mut Vec<f32>,
    ) -> ScopeSpan {
        self.read_last(frames, [left, right])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_is_read_from_what_is_still_there() {
        let tap = ScopeTap::<1>::new(64);
        let size = tap.capacity();
        let frames: Vec<f32> = (0..3 * size)
            .map(|i| f32::from(u16::try_from(i).unwrap()))
            .collect();
        for block in frames.chunks(10) {
            tap.push([block]);
        }
        let (end, mut out) = (tap.written_samples(), Vec::new());
        let last = frames.len();
        assert_eq!(end, last as u64);
        // In the middle of the history: exactly these frames, and not those after them.
        let span = tap.read_range(end - 40, end - 20, [&mut out]);
        assert_eq!((span.start_sample, span.end_sample), (end - 40, end - 20));
        assert_eq!(out, frames[last - 40..last - 20]);
        // Past both ends of it: what is there.
        let span = tap.read_range(0, end + 100, [&mut out]);
        assert_eq!((span.end_sample, span.len()), (end, out.len()));
        assert_eq!(out, frames[last - out.len()..]);
        assert_eq!(span.lost, span.start_sample);
    }
}
