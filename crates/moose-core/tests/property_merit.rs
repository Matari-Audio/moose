//! Model-based property tests for the lock-free host/audio handoffs. Each
//! test drives the real type and an obviously-correct sequential model with
//! the same random operation sequence and compares them after every step.

#![allow(clippy::float_cmp, reason = "model states must match bit for bit")]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use moose_core::c_abi_driver::{EditorGesture, GestureQueue};
use moose_core::editor::PendingSize;
use moose_core::{AudioTap, ParamBatch, ParamBatchQueue, TelemetrySlot, UndoLog};
use proptest::prelude::*;

// ------------------------------------------------------------ ParamBatchQueue

#[derive(Clone, Debug)]
enum QueueOp {
    Submit(Vec<(u32, f64)>),
    Apply,
}

fn queue_op() -> impl Strategy<Value = QueueOp> {
    prop_oneof![
        proptest::collection::vec((0u32..10, -4.0..4.0f64), 0..6).prop_map(QueueOp::Submit),
        Just(QueueOp::Apply),
    ]
}

proptest! {
    /// Host submits and audio applies in any order: every apply delivers the
    /// whole merged backlog at once (never half a batch), live params follow
    /// the sequential model, and `value_or` always shows the newest value.
    #[test]
    fn param_batch_queue_matches_sequential_model(ops in proptest::collection::vec(queue_op(), 1..60)) {
        // Ids 0..8 have an overlay; 8 and 9 apply without one.
        let queue = ParamBatchQueue::new(0..8);
        let mut live = [0.0f64; 10];
        // Model: edits submitted since the last apply, newest wins.
        let mut backlog: BTreeMap<u32, f64> = BTreeMap::new();

        for op in ops {
            match op {
                QueueOp::Submit(edits) => {
                    let batch: ParamBatch = edits.iter().copied().collect();
                    for &(id, v) in &edits {
                        backlog.insert(id, v);
                    }
                    queue.submit(batch);
                }
                QueueOp::Apply => {
                    let mut applied = BTreeMap::new();
                    let landed = queue.apply_with(|id, v| {
                        // Each id lands once per apply.
                        assert!(applied.insert(id, v).is_none(), "id {id} applied twice");
                        live[id as usize] = v;
                    });
                    prop_assert_eq!(landed, !backlog.is_empty());
                    // All or nothing: exactly the merged backlog, no more, no less.
                    prop_assert_eq!(&applied, &backlog);
                    backlog.clear();
                }
            }
            prop_assert_eq!(queue.is_pending(), !backlog.is_empty());
            for id in 0..10u32 {
                let want = backlog.get(&id).copied().filter(|_| id < 8).unwrap_or(live[id as usize]);
                prop_assert_eq!(queue.value_or(id, live[id as usize]).to_bits(), want.to_bits(), "id {}", id);
            }
        }
    }
}

// ------------------------------------------------------------------ AudioTap

#[derive(Clone, Debug)]
enum TapOp {
    Push(usize),
    Drain,
    Active(bool),
}

proptest! {
    /// The consumer receives exactly the model FIFO: whole frames in order,
    /// drop-on-full of whole trailing frames, nothing while inactive.
    #[test]
    fn audio_tap_is_an_exact_fifo(
        frames in 1usize..40,
        channels in 1usize..4,
        ops in proptest::collection::vec(prop_oneof![
            4 => (0usize..90).prop_map(TapOp::Push),
            2 => Just(TapOp::Drain),
            1 => any::<bool>().prop_map(TapOp::Active),
        ], 1..80),
    ) {
        let tap = AudioTap::<u32>::new(frames, channels);
        let cap = frames * channels;
        let mut model: VecDeque<u32> = VecDeque::new();
        let mut active = true;
        let mut next = 0u32;
        for op in ops {
            match op {
                TapOp::Push(n) => {
                    let block: Vec<u32> = (next..).take(n).collect();
                    next += u32::try_from(n).unwrap();
                    tap.push_frames(&block);
                    if active {
                        let room = cap - model.len();
                        let take = n.min(room) / channels * channels;
                        model.extend(&block[..take]);
                    }
                }
                TapOp::Drain => {
                    let mut got = Vec::new();
                    tap.drain_with(|chunk| {
                        assert_eq!(chunk.len() % channels, 0, "partial frame");
                        got.extend_from_slice(chunk);
                    });
                    let want: Vec<u32> = model.drain(..).collect();
                    prop_assert_eq!(got, want);
                }
                TapOp::Active(a) => {
                    tap.set_active(a);
                    active = a;
                }
            }
        }
    }
}

// ------------------------------------------------------------- TelemetrySlot

const FRAME: usize = 64;

proptest! {
    /// Sequential interleavings: a read returns the newest published frame
    /// exactly once, whole (every word carries the same sequence number).
    #[test]
    fn telemetry_slot_reads_newest_whole_frame(ops in proptest::collection::vec(any::<bool>(), 1..200)) {
        let slot = TelemetrySlot::new(|| [0u64; FRAME]);
        let mut published = 0u64;
        let mut last_read = 0u64;
        for publish in ops {
            if publish {
                published += 1;
                prop_assert!(slot.publish_with(|f| f.fill(published)));
                prop_assert_eq!(slot.seq(), published);
            } else {
                let got = slot.read_with(|f| *f);
                if published > last_read {
                    let f = got.expect("a fresh frame was published");
                    prop_assert!(f.iter().all(|&w| w == published), "torn or stale frame {:?}", &f[..4]);
                    last_read = published;
                } else {
                    prop_assert!(got.is_none(), "re-delivered an already-read frame");
                }
            }
        }
    }
}

/// Real threads: the reader never sees a torn frame or a sequence that goes
/// backwards, and ends on the final frame.
#[test]
fn telemetry_slot_concurrent_reader_sees_monotone_whole_frames() {
    const FRAMES: u64 = 50_000;
    let slot = Arc::new(TelemetrySlot::new(|| [0u64; FRAME]));
    let writer = {
        let slot = Arc::clone(&slot);
        std::thread::spawn(move || {
            for k in 1..=FRAMES {
                assert!(slot.publish_with(|f| f.fill(k)));
            }
        })
    };
    let mut last = 0;
    while last < FRAMES {
        if let Some(f) = slot.read_with(|f| *f) {
            let k = f[0];
            assert!(f.iter().all(|&w| w == k), "torn frame at {k}");
            assert!(k > last, "sequence regressed {last} -> {k}");
            last = k;
        } else {
            std::hint::spin_loop();
        }
    }
    writer.join().unwrap();
}

// ------------------------------------------------------------------- UndoLog

#[derive(Clone, Debug)]
enum UndoOp {
    Edit(u32, u8),
    Begin,
    End,
    Undo,
    Redo,
}

proptest! {
    /// Against a snapshot model of linear history: undo/redo reproduce the
    /// exact state at each step, undoing everything returns to the initial
    /// state, and redoing everything returns to the tip.
    #[test]
    fn undo_log_matches_snapshot_history(ops in proptest::collection::vec(prop_oneof![
        4 => (0u32..4, 0u8..4).prop_map(|(i, v)| UndoOp::Edit(i, v)),
        1 => Just(UndoOp::Begin),
        1 => Just(UndoOp::End),
        2 => Just(UndoOp::Undo),
        1 => Just(UndoOp::Redo),
    ], 1..120)) {
        let mut log = UndoLog::new();
        let mut state = [0.0f64; 4];
        // Model: snapshots[k] = state after step k; cursor indexes the current one.
        let mut snaps = vec![state];
        let mut cursor = 0usize;
        let mut depth = 0u32;
        let mut group_has_step = false;

        let apply = |state: &mut [f64; 4], batch: &ParamBatch| {
            for &(i, v) in batch.edits() {
                state[i as usize] = v;
            }
        };

        for op in ops {
            match op {
                UndoOp::Edit(i, v) => {
                    let v = f64::from(v);
                    if state[i as usize].to_bits() == v.to_bits() {
                        continue;
                    }
                    log.record(i, state[i as usize], v);
                    state[i as usize] = v;
                    let had_redo = cursor + 1 < snaps.len();
                    snaps.truncate(cursor + 1);
                    if depth == 0 || !group_has_step || had_redo {
                        snaps.push(state);
                        cursor += 1;
                        group_has_step = depth > 0;
                    } else {
                        snaps[cursor] = state;
                    }
                }
                UndoOp::Begin => {
                    if depth == 0 {
                        group_has_step = false;
                    }
                    depth += 1;
                    log.begin_group("g");
                }
                UndoOp::End => {
                    depth = depth.saturating_sub(1);
                    log.end_group();
                }
                UndoOp::Undo => {
                    let batch = log.undo();
                    prop_assert_eq!(batch.is_some(), cursor > 0);
                    if let Some(b) = batch {
                        apply(&mut state, &b);
                        cursor -= 1;
                    }
                }
                UndoOp::Redo => {
                    let batch = log.redo();
                    prop_assert_eq!(batch.is_some(), cursor + 1 < snaps.len());
                    if let Some(b) = batch {
                        apply(&mut state, &b);
                        cursor += 1;
                    }
                }
            }
            prop_assert_eq!(state, snaps[cursor], "state diverged from step {}", cursor);
        }
        while let Some(b) = log.undo() {
            apply(&mut state, &b);
        }
        prop_assert_eq!(state, snaps[0], "undo-all did not restore the initial state");
        while let Some(b) = log.redo() {
            apply(&mut state, &b);
        }
        prop_assert_eq!(state, *snaps.last().unwrap(), "redo-all did not reach the tip");
    }
}

// ------------------------------------------------------------ GestureQueue

#[derive(Clone, Debug)]
enum CAbiGestureOp {
    Begin(u32),
    Set(u32, f32),
    End(u32),
    Pop,
    DrainAll,
}

fn c_abi_gesture_op() -> impl Strategy<Value = CAbiGestureOp> {
    prop_oneof![
        3 => (0u32..6).prop_map(CAbiGestureOp::Begin),
        8 => (0u32..6, -1.0f32..2.0f32).prop_map(|(id, v)| CAbiGestureOp::Set(id, v)),
        3 => (0u32..6).prop_map(CAbiGestureOp::End),
        2 => Just(CAbiGestureOp::Pop),
        1 => Just(CAbiGestureOp::DrainAll),
    ]
}

fn gesture_bits_eq(a: EditorGesture, b: EditorGesture) -> bool {
    match (a, b) {
        (EditorGesture::BeginEdit(x), EditorGesture::BeginEdit(y))
        | (EditorGesture::EndEdit(x), EditorGesture::EndEdit(y)) => x == y,
        (EditorGesture::SetParam(x, vx), EditorGesture::SetParam(y, vy)) => {
            x == y && vx.to_bits() == vy.to_bits()
        }
        _ => false,
    }
}

proptest! {
    /// Drives `GestureQueue` against an exact sequential model covering
    /// FIFO ordering, 2-slot headroom reservation for `BeginEdit`/`EndEdit`,
    /// saturation coalescing, and capacity recovery after drain.
    #[test]
    fn gesture_queue_matches_reference_model(
        ops in proptest::collection::vec(c_abi_gesture_op(), 0..600)
    ) {
        let mut queue = GestureQueue::default();
        let mut model_pending: VecDeque<EditorGesture> = VecDeque::new();
        let mut model_reserved: Vec<u32> = Vec::new();

        for op in ops {
            match op {
                CAbiGestureOp::Begin(id) => {
                    let used = model_pending.len() + model_reserved.len();
                    if used + 2 <= 256 {
                        model_reserved.push(id);
                        model_pending.push_back(EditorGesture::BeginEdit(id));
                    }
                    queue.push(EditorGesture::BeginEdit(id));
                }
                CAbiGestureOp::Set(id, value) => {
                    let used = model_pending.len() + model_reserved.len();
                    if used < 256 {
                        model_pending.push_back(EditorGesture::SetParam(id, value));
                    } else if let Some(EditorGesture::SetParam(last_id, last_value)) =
                        model_pending.back_mut()
                        && *last_id == id
                    {
                        *last_value = value;
                    }
                    queue.push(EditorGesture::SetParam(id, value));
                }
                CAbiGestureOp::End(id) => {
                    let was_open = model_reserved.iter().position(|&open| open == id);
                    if let Some(i) = was_open {
                        model_reserved.swap_remove(i);
                        model_pending.push_back(EditorGesture::EndEdit(id));
                    }
                    queue.push(EditorGesture::EndEdit(id));
                    if was_open.is_some() {
                        // A reserved EndEdit must never be dropped even under saturation.
                        prop_assert!(
                            matches!(queue.pending.back(), Some(EditorGesture::EndEdit(back)) if *back == id),
                            "reserved EndEdit({id}) was dropped"
                        );
                    }
                }
                CAbiGestureOp::Pop => {
                    let got = queue.pending.pop_front();
                    let exp = model_pending.pop_front();
                    prop_assert!(
                        match (got, exp) {
                            (Some(a), Some(b)) => gesture_bits_eq(a, b),
                            (None, None) => true,
                            _ => false,
                        },
                        "pop mismatch: got {got:?}, expected {exp:?}"
                    );
                }
                CAbiGestureOp::DrainAll => {
                    queue.pending.clear();
                    model_pending.clear();
                }
            }

            prop_assert!(queue.pending.len() + model_reserved.len() <= 256);
            prop_assert_eq!(queue.pending.len(), model_pending.len());
            for (got, exp) in queue.pending.iter().zip(model_pending.iter()) {
                prop_assert!(gesture_bits_eq(*got, *exp), "queue diverged: got {got:?}, expected {exp:?}");
            }
        }

        // Closing every accepted open gesture must always succeed, and draining
        // must restore full 256-slot capacity.
        for id in model_reserved.drain(..) {
            queue.push(EditorGesture::EndEdit(id));
            prop_assert_eq!(queue.pending.back(), Some(&EditorGesture::EndEdit(id)));
        }
        queue.pending.clear();
        queue.push(EditorGesture::BeginEdit(0));
        for i in 0_u16..254 {
            queue.push(EditorGesture::SetParam(0, f32::from(i)));
        }
        queue.push(EditorGesture::EndEdit(0));
        prop_assert_eq!(queue.pending.len(), 256);
        prop_assert_eq!(queue.pending.front(), Some(&EditorGesture::BeginEdit(0)));
        prop_assert_eq!(queue.pending.back(), Some(&EditorGesture::EndEdit(0)));
    }
}

// ------------------------------------------------------------ PendingSize

#[derive(Clone, Debug)]
enum PendingSizeOp {
    Stash(u32, u32),
    Restore(u32, u32),
    Peek,
    Take,
    Clear,
}

fn dim_strategy() -> impl Strategy<Value = u32> {
    prop_oneof![
        1 => Just(0u32),
        1 => Just(1u32),
        1 => Just(u32::MAX),
        4 => any::<u32>(),
    ]
}

fn pending_size_op() -> impl Strategy<Value = PendingSizeOp> {
    prop_oneof![
        5 => (dim_strategy(), dim_strategy()).prop_map(|(w, h)| PendingSizeOp::Stash(w, h)),
        3 => (dim_strategy(), dim_strategy()).prop_map(|(w, h)| PendingSizeOp::Restore(w, h)),
        2 => Just(PendingSizeOp::Peek),
        2 => Just(PendingSizeOp::Take),
        1 => Just(PendingSizeOp::Clear),
    ]
}

proptest! {
    /// Drives `PendingSize` against an `Option<(u32, u32)>` model verifying
    /// pack/unpack round-tripping, latest-write-wins overwrites, zero-dimension
    /// guards on `stash` and `restore`, `restore` yielding to newer values,
    /// and take-clears semantics.
    #[test]
    fn pending_size_matches_reference_model(
        ops in proptest::collection::vec(pending_size_op(), 0..200)
    ) {
        let pending = PendingSize::default();
        let mut model: Option<(u32, u32)> = None;

        for op in ops {
            match op {
                PendingSizeOp::Stash(w, h) => {
                    pending.stash(w, h);
                    if w > 0 && h > 0 {
                        model = Some((w, h));
                    }
                }
                PendingSizeOp::Restore(w, h) => {
                    pending.restore((w, h));
                    if model.is_none() && w > 0 && h > 0 {
                        model = Some((w, h));
                    }
                }
                PendingSizeOp::Peek => {
                    prop_assert_eq!(pending.peek(), model);
                }
                PendingSizeOp::Take => {
                    prop_assert_eq!(pending.take(), model);
                    model = None;
                }
                PendingSizeOp::Clear => {
                    pending.clear();
                    model = None;
                }
            }
            prop_assert_eq!(pending.peek(), model);
        }
    }
}
