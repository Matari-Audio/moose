//! Model-based property tests for the lock-free host/audio handoffs. Each
//! test drives the real type and an obviously-correct sequential model with
//! the same random operation sequence and compares them after every step.

#![allow(clippy::float_cmp, reason = "model states must match bit for bit")]

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use moose_core::editor::EditGroup;
use moose_core::{
    AudioTap, GestureEvent, GestureMailbox, ParamBatch, ParamBatchQueue, TelemetrySlot, UndoLog,
};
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

// ------------------------------------------------------------- GestureMailbox

#[derive(Clone, Debug)]
enum GestureOp {
    Begin(u32),
    Set(u32, f64),
    End(u32, f64),
    Group(bool),
    Drain,
}

fn gesture_op() -> impl Strategy<Value = GestureOp> {
    let p = 0u32..6;
    prop_oneof![
        3 => p.clone().prop_map(GestureOp::Begin),
        3 => (p.clone(), -1.0..1.0f64).prop_map(|(i, v)| GestureOp::Set(i, v)),
        3 => (p, -1.0..1.0f64).prop_map(|(i, v)| GestureOp::End(i, v)),
        3 => any::<bool>().prop_map(GestureOp::Group),
        1 => Just(GestureOp::Drain),
    ]
}

proptest! {
    /// Under any flood (rings as small as 1 edge), every `end` reaches the
    /// consumer with the parameter's newest value, the consumer's view of
    /// every parameter converges to the last posted value, and group edges
    /// arrive balanced and properly nested.
    #[test]
    fn gesture_mailbox_never_loses_final_values_and_keeps_groups_balanced(
        cap in 1usize..8,
        ops in proptest::collection::vec(gesture_op(), 1..200),
    ) {
        let mb = GestureMailbox::with_edge_capacity(6, cap);
        let mut posted = [None::<f64>; 6];
        let mut ends_since_drain = [false; 6];
        let mut seen = [None::<f64>; 6];
        // Open groups as the producer sees them (unbalanced `End`s are the
        // caller's bug, so the model only posts balanced sequences).
        let mut producer_depth = 0u32;
        let mut consumer_depth = 0i64;

        // Drain until a pass delivers nothing (each pass is bounded), then
        // check the contract: "everything posted so far" has arrived.
        let drain = |mb: &GestureMailbox, posted: &[Option<f64>; 6], ends: &mut [bool; 6], seen: &mut [Option<f64>; 6], depth: &mut i64| {
            let mut ended = [false; 6];
            loop {
                let mut any = false;
                mb.drain(|ev| {
                    any = true;
                    match ev {
                        GestureEvent::Begin(_) => {}
                        GestureEvent::Value(i, v) => seen[i as usize] = Some(v),
                        GestureEvent::End(i, v) => {
                            seen[i as usize] = Some(v);
                            ended[i as usize] = true;
                        }
                        GestureEvent::Group(EditGroup::Begin) => *depth += 1,
                        GestureEvent::Group(EditGroup::End) => {
                            *depth -= 1;
                            assert!(*depth >= 0, "group End delivered without an open group");
                        }
                    }
                });
                if !any {
                    break;
                }
            }
            for i in 0..6 {
                assert_eq!(seen[i].map(f64::to_bits), posted[i].map(f64::to_bits), "final value of param {i}");
                assert!(!ends[i] || ended[i], "End for param {i} lost");
            }
            *ends = [false; 6];
        };

        for op in ops {
            match op {
                GestureOp::Begin(i) => mb.begin(i),
                GestureOp::Set(i, v) => {
                    mb.set(i, v);
                    posted[i as usize] = Some(v);
                }
                GestureOp::End(i, v) => {
                    mb.end(i, v);
                    posted[i as usize] = Some(v);
                    ends_since_drain[i as usize] = true;
                }
                GestureOp::Group(open) => {
                    if open {
                        producer_depth += 1;
                        mb.group(EditGroup::Begin);
                    } else if producer_depth > 0 {
                        producer_depth -= 1;
                        mb.group(EditGroup::End);
                    }
                }
                GestureOp::Drain => {
                    drain(&mb, &posted, &mut ends_since_drain, &mut seen, &mut consumer_depth);
                }
            }
        }
        while producer_depth > 0 {
            producer_depth -= 1;
            mb.group(EditGroup::End);
        }
        drain(&mb, &posted, &mut ends_since_drain, &mut seen, &mut consumer_depth);
        prop_assert_eq!(consumer_depth, 0, "groups unbalanced after the producer closed all");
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
