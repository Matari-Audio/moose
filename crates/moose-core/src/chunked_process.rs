//! Sample-accurate parameter-dependent chunking.
//!
//! Splits a host audio block into sub-blocks at the
//! `sample_offset` of every `ParamChange` (for chunkable parameters)
//! and every `Transport` event, calling `plugin.process()` once per
//! sub-block. `set_plain` for parameter events is deferred to the
//! sub-block boundary where the event actually sits, so smoothers
//! see `set_target` at the right sample instead of at sample 0 of
//! the whole audio block.
//!
//! Mono CLAP modulation (`ParamMod` with `note_id == -1`) is applied the
//! same way through [`Params::set_modulation`]: a non-destructive offset
//! that moves `FloatParam::modulated_value` at the event's boundary and
//! never the stored base. Polyphonic modulation is left to the plugin.
//! Every event, applied or not, still reaches the plugin in the rebased
//! sub-block list, so `PerSample` plugins and plugins that read
//! `ParamMod` themselves see exactly what the host sent.
//!
//! Every format wrapper routes its `process()` call through
//! [`process_chunked_with_bus_routing`]. On formats whose host events all carry
//! `sample_offset = 0` (VST2, AAX, LV2 in v1, AU until ramp decoding
//! lands) the loop runs once per block and the splitting machinery
//! is inert.

use moose_params::{ParamFlags, ParamInfo, Params};

use crate::buffer::AudioBuffer;
use crate::bus_routing::BusRouting;
use crate::config::ProcessMode;
use crate::events::{
    Event, EventBody, EventList, ExactEvent, ExactEventBody, LosslessEventCursor, LosslessEventRef,
    TransportInfo, TransportValidity,
};
use crate::info::Automation;
use crate::plugin::PluginRuntime;
use crate::process::{ProcessContext, ProcessStatus};
use crate::sample::Sample;

/// Inputs to [`process_chunked`].
///
/// Bundled into a struct because the call has eight load-bearing
/// references plus a couple of value fields and a positional argument
/// list at that width is unreadable at the call site (every wrapper
/// would invent its own helper). Construct one per `process()` call.
pub struct ChunkedProcess<'a> {
    /// Sorted, block-rate event stream from the host (param changes,
    /// transport changes, MIDI). The chunker walks this once forward;
    /// it does not mutate the list.
    pub events: &'a EventList,
    /// Per-instance scratch list pre-allocated to the same capacity
    /// as `events`. Used to hold the per-sub-block rebased view of
    /// `events`; `clear()`-ed at the start of every sub-block so the
    /// backing `Vec` capacity is preserved across blocks. Wrappers
    /// hold this alongside their input / output event lists.
    pub sub_event_scratch: &'a mut EventList,
    /// Initial transport snapshot for the block. Mutated in place
    /// as the chunker walks past `EventBody::Transport` events; the
    /// per-sub-block `ProcessContext` reads from this so the plugin
    /// sees the right tempo / position for the sub-block it's in.
    pub transport: &'a mut TransportInfo,
    /// Host sample rate, plumbed through to each per-sub-block
    /// `ProcessContext`.
    pub sample_rate: f64,
    /// Live processing mode for this block, stamped onto every
    /// per-sub-block `ProcessContext`. Wrappers read it from the host
    /// each block (VST3 `processMode`, LV2 freewheel port) or cache it
    /// from a set-once callback (CLAP / AU).
    pub process_mode: ProcessMode,
    /// Plugin's outbound event queue. The chunker re-bases outbound
    /// events back to block-relative coordinates before the wrapper
    /// hands them to the host: the plugin pushes events with
    /// sub-block-relative offsets, the chunker shifts them by the
    /// sub-block's start sample.
    pub output_events: &'a mut EventList,
    /// Optional read-side params closure plumbed through to each
    /// per-sub-block `ProcessContext`. Same shape as
    /// `ProcessContext::with_params`.
    pub params_fn: Option<&'a dyn Fn(u32) -> f64>,
    /// Optional meter-write closure plumbed through likewise.
    pub meters_fn: Option<&'a dyn Fn(u32, f32)>,
    /// Host reactivation request for formats that defer latency changes.
    pub latency_change_request: Option<&'a dyn Fn()>,
    /// Static param metadata - the chunker keys `is_chunked(id)`
    /// off `ParamFlags::CHUNKED` here. Wrappers cache this once
    /// when the plugin instantiates (via
    /// [`Params::param_infos_static`]) and pass the same slice on
    /// every block.
    pub param_infos: &'a [ParamInfo],
    /// The plugin's automation mode, from [`crate::info::PluginInfo`].
    /// `BlockSplit { min }` coalesces points within `min` samples of the
    /// sub-block start; `PerSample` never splits.
    pub automation: Automation,
}

/// Walk the audio block in sub-block chunks, calling
/// `plugin.process()` once per chunk with the events that land in
/// `[block_start, block_end)` rebased to sub-block-relative offsets.
///
/// Returns the `ProcessStatus` returned by the *last* sub-block; for
/// `Tail(N)` the plugin's own clock is the authority, so propagating
/// the last call's value is the cheapest correct rule.
///
/// Allocation-free: the rebased event list lives in
/// `sub_event_scratch` (capacity preserved across calls) and the
/// audio buffer sub-views are zero-copy via
/// [`AudioBuffer::slice`].
pub fn process_chunked<S, P>(
    plugin: &mut P,
    params: &dyn Params,
    buffer: &mut AudioBuffer<S>,
    args: ChunkedProcess<'_>,
) -> ProcessStatus
where
    S: Sample,
    P: PluginRuntime<Sample = S>,
{
    process_chunked_with_bus_routing(plugin, params, buffer, args, BusRouting::new())
}

/// Routed twin of [`process_chunked`], used by format adapters that have a
/// truthful allocation-free bus snapshot for the current block.
pub fn process_chunked_with_bus_routing<S, P>(
    plugin: &mut P,
    params: &dyn Params,
    buffer: &mut AudioBuffer<S>,
    args: ChunkedProcess<'_>,
    bus_routing: BusRouting,
) -> ProcessStatus
where
    S: Sample,
    P: PluginRuntime<Sample = S>,
{
    let infos = args.param_infos;
    process_chunked_with_lookup(plugin, params, buffer, args, bus_routing, None, |id| {
        is_chunked(id, infos)
    })
}

/// Indexed twin of the routed chunker. Format wrappers retain this catalog
/// from construction; each changed parameter needs one ID lookup, not a scan.
pub fn process_chunked_with_bus_routing_and_catalog<S, P>(
    plugin: &mut P,
    params: &dyn Params,
    buffer: &mut AudioBuffer<S>,
    args: ChunkedProcess<'_>,
    bus_routing: BusRouting,
    catalog: &moose_params::ParamCatalog,
) -> ProcessStatus
where
    S: Sample,
    P: PluginRuntime<Sample = S>,
{
    process_chunked_with_bus_routing_catalog_and_pool(
        plugin,
        params,
        buffer,
        args,
        bus_routing,
        catalog,
        None,
    )
}

/// Indexed routed chunker with an optional host RT thread pool
/// (`ProcessContext::with_thread_pool`).
pub fn process_chunked_with_bus_routing_catalog_and_pool<S, P>(
    plugin: &mut P,
    params: &dyn Params,
    buffer: &mut AudioBuffer<S>,
    args: ChunkedProcess<'_>,
    bus_routing: BusRouting,
    catalog: &moose_params::ParamCatalog,
    thread_pool: Option<crate::process::ThreadPoolExec<'_>>,
) -> ProcessStatus
where
    S: Sample,
    P: PluginRuntime<Sample = S>,
{
    process_chunked_with_lookup(
        plugin,
        params,
        buffer,
        args,
        bus_routing,
        thread_pool,
        |id| {
            catalog
                .by_id(id)
                .is_some_and(|info| info.flags.contains(ParamFlags::CHUNKED))
        },
    )
}

fn process_chunked_with_lookup<S, P>(
    plugin: &mut P,
    params: &dyn Params,
    buffer: &mut AudioBuffer<S>,
    args: ChunkedProcess<'_>,
    bus_routing: BusRouting,
    thread_pool: Option<crate::process::ThreadPoolExec<'_>>,
    chunked: impl Fn(u32) -> bool,
) -> ProcessStatus
where
    S: Sample,
    P: PluginRuntime<Sample = S>,
{
    let ChunkedProcess {
        events,
        sub_event_scratch,
        transport,
        sample_rate,
        process_mode,
        output_events,
        params_fn,
        meters_fn,
        latency_change_request,
        param_infos: _,
        automation,
    } = args;

    let total = buffer.num_samples();
    let mut block_start = 0usize;
    let mut event_idx = 0usize;
    // Where the previous sub-block's rebase stopped, so each event is
    // visited once per host block rather than once per sub-block.
    let mut lossless_cursor = LosslessEventCursor::default();
    let mut last_status = ProcessStatus::Normal;
    // Sample offset the current `transport` snapshot's position is anchored
    // to. Starts at the block top; a `Transport` event re-anchors it to
    // that split (the host-provided snapshot already carries the position
    // at that offset), so a sub-block advances only from the last anchor.
    let mut transport_anchor = 0usize;
    // Floor at 1: a sub-block can't be shorter than one sample, so 0
    // and 1 both mean "split at every event". Without the floor, an
    // event sitting exactly on `block_start` (e.g. a Transport at
    // offset 0, which every wrapper pushes) yields `block_end ==
    // block_start`, a zero-length sub-block, and a `while block_start
    // < total` loop that never advances - hanging the audio thread.
    // `None` for PerSample: the whole block is one sub-block.
    let min_sub = match automation {
        Automation::BlockSplit { min } => Some((min as usize).max(1)),
        Automation::PerSample => None,
    };

    // Paranoid allocation check (the `rt-paranoid` feature): one section
    // spanning the whole per-host-block run, so it covers not just the
    // plugin's `process` but the framework glue around it - event
    // dispatch / rebasing, sub-block slicing, output re-basing - which
    // all run on the audio thread and must be allocation-free too. Skipped
    // in `ProcessMode::Offline`, where freewheeling plugins are explicitly
    // permitted to allocate. No-op and zero-sized when the feature is off.
    // This is the single site every format wrapper and the test driver route through.
    let _rt = (!process_mode.is_offline()).then(crate::rt::RtSection::enter);

    while block_start < total {
        // Find the next split-eligible event at or past
        // `block_start + min_sub`. Anything before that coalesces
        // into this sub-block's leading apply batch.
        let next_split = min_sub.and_then(|min_sub| {
            let coalesce_until = block_start.saturating_add(min_sub).min(total);
            find_next_split(events, &chunked, event_idx, coalesce_until)
        });
        let block_end = next_split.map_or(total, |(s, _)| s.min(total));

        // Apply every event with sample_offset < block_end that's
        // still pending. This is the deferred `set_plain` call that
        // wrappers used to make eagerly at block start, plus
        // transport-snapshot updates for `EventBody::Transport`.
        // Advances `event_idx` past everything consumed.
        // Unsplit (PerSample), the context keeps the transport at the
        // block start and only offset-0 modulation is applied before
        // `plugin.process`; later mono modulation events in the block are
        // delivered in `sub_event_scratch` and reconciled into `params`
        // after `plugin.process` returns.
        let mut deferred_mod_range = None;
        let start_transport = min_sub.is_none().then(|| {
            if apply_pending_events(
                events,
                params,
                transport,
                &mut event_idx,
                block_start + 1,
                true,
            ) {
                transport_anchor = block_start;
            }
            advance_transport(transport, block_start - transport_anchor, sample_rate)
        });
        let deferred_mod_start = event_idx;
        if apply_pending_events(
            events,
            params,
            transport,
            &mut event_idx,
            block_end,
            min_sub.is_some(),
        ) {
            // A transport event refreshed the snapshot at this boundary,
            // so its position already reflects `block_start`.
            transport_anchor = block_start;
        }
        if min_sub.is_none() && deferred_mod_start < event_idx {
            deferred_mod_range = Some(deferred_mod_start..event_idx);
        }

        // Rebase the in-window events into the scratch list with
        // sub-block-relative `sample_offset`s. ParamChange entries
        // get included so plugins that key off them (synths reading
        // ParamMod, plugins logging) see them at the right time
        // even though the wrapper has already applied them. Note
        // events / SysEx get included with rebased offsets.
        rebase_events_into(
            events,
            &mut lossless_cursor,
            sub_event_scratch,
            block_start,
            block_end,
        );

        let mut sub_buffer = buffer.slice(block_start, block_end - block_start);
        let sub_output_start = output_events.len();
        let sub_exact_output_start = output_events.exact_len();

        // Advance the playhead to this sub-block's start so a plugin that
        // re-derives phase from the transport sees the right position.
        let sub_transport = start_transport.unwrap_or_else(|| {
            advance_transport(transport, block_start - transport_anchor, sample_rate)
        });
        let mut ctx = ProcessContext::new(
            &sub_transport,
            sample_rate,
            block_end - block_start,
            output_events,
        )
        .with_process_mode(process_mode)
        .with_bus_routing(bus_routing);
        if let Some(f) = params_fn {
            ctx = ctx.with_params(f);
        }
        if let Some(f) = meters_fn {
            ctx = ctx.with_meters(f);
        }

        if let Some(request) = latency_change_request {
            ctx = ctx.with_deferred_latency_changes(request);
        }
        if let Some(pool) = thread_pool {
            ctx = ctx.with_thread_pool(pool);
        }

        last_status = plugin.process(&mut sub_buffer, sub_event_scratch, &mut ctx);

        // Under `Automation::PerSample`, reconcile mono modulation events that
        // sat past offset 0 now that the plugin has rendered the block.
        if let Some(range) = deferred_mod_range {
            for ev in events.iter_from(range.start).take(range.len()) {
                if let EventBody::ParamMod {
                    id,
                    note_id: -1,
                    value,
                } = ev.body
                {
                    params.set_modulation(id, value);
                }
            }
        }

        // Re-base any events the plugin pushed during this sub-block
        // back into block-relative coordinates so the wrapper's
        // per-event encode loop sees host-block-rate timings.
        rebase_output_events(
            output_events,
            sub_output_start,
            sub_exact_output_start,
            block_start,
        );

        block_start = block_end;
    }

    output_events.ensure_sorted_by_offset();
    last_status
}

/// Return the index of the next split-eligible event at sample
/// `offset >= min_offset`, along with that sample offset.
///
/// "Split-eligible" = a `ParamChange` or mono `ParamMod` targeting a
/// `ParamFlags::CHUNKED` parameter, or any `Transport` event. Note
/// events (`NoteOn` / `NoteOff` / CC / etc.) don't split; they ride
/// inside whichever sub-block they fall into via `rebase_events_into`.
/// Polyphonic mod (`note_id != -1`) doesn't split either - it's a
/// per-voice offset and subdividing the audio block doesn't help.
fn find_next_split(
    events: &EventList,
    chunked: &impl Fn(u32) -> bool,
    from: usize,
    min_offset: usize,
) -> Option<(usize, usize)> {
    for (i, ev) in (from..).zip(events.iter_from(from)) {
        let offset = ev.sample_offset as usize;
        if offset < min_offset {
            continue;
        }
        if is_split_event(&ev.body, chunked) {
            return Some((offset, i));
        }
    }
    None
}

fn is_split_event(body: &EventBody, chunked: &impl Fn(u32) -> bool) -> bool {
    match body {
        EventBody::ParamChange { id, .. }
        | EventBody::ParamMod {
            id, note_id: -1, ..
        } => chunked(*id),
        EventBody::Transport(_) => true,
        _ => false,
    }
}

fn is_chunked(id: u32, param_infos: &[ParamInfo]) -> bool {
    param_infos
        .iter()
        .find(|info| info.id == id)
        .is_some_and(|info| info.flags.contains(ParamFlags::CHUNKED))
}

/// Advance a transport snapshot forward by `delta_samples` for a
/// sub-block that starts that far into the host block. Only the playhead
/// fields move (`position_samples` / `position_seconds` /
/// `position_beats`); tempo, time signature, and loop bounds are
/// block-rate. `bar_start_beats` is left as-is - it's the *last* bar
/// start, which a sub-block advance rarely crosses, and computing a bar
/// crossing would need the full meter grid the host owns.
///
/// A stopped playhead doesn't move, so nothing advances unless
/// `playing`. Without this, sub-blocks split by a `CHUNKED` param all see
/// the block-start position, giving tempo-synced plugins that re-derive
/// phase from the transport up to a block of timing jitter right where
/// automation lands.
///
/// `delta_samples` is a sub-block offset - a few thousand samples at most,
/// exact in both `i64` and `f64`.
#[allow(clippy::cast_possible_wrap, clippy::cast_precision_loss)]
fn advance_transport(t: &TransportInfo, delta_samples: usize, sample_rate: f64) -> TransportInfo {
    let mut t = *t;
    if delta_samples == 0 {
        return t;
    }
    // `transport_changed` is a block-boundary edge flag; any non-zero
    // sub-block offset clears it even when playback is stopped.
    t.transport_changed = false;
    if !t.playing || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return t;
    }
    let n = delta_samples as f64;
    let delta_secs = n / sample_rate;
    // Empty validity represents a legacy synthetic snapshot (e.g. unit tests
    // that omit `validity`); advance all playhead fields as before. When
    // validity bits are populated, advance only fields the host actually gave.
    let legacy = t.validity.is_empty();
    if legacy || t.validity.contains(TransportValidity::POSITION_SAMPLES) {
        t.position_samples += delta_samples as i64;
    }
    if legacy || t.validity.contains(TransportValidity::POSITION_SECONDS) {
        t.position_seconds += delta_secs;
    }
    let has_tempo = legacy || t.validity.contains(TransportValidity::TEMPO);
    let has_beats = legacy || t.validity.contains(TransportValidity::BEAT_POSITION);
    if has_tempo && t.tempo.is_finite() {
        let has_inc = t.validity.contains(TransportValidity::TEMPO_INCREMENT)
            && t.tempo_inc_per_sample.is_finite()
            && t.tempo_inc_per_sample != 0.0;
        if has_inc && (t.tempo > 0.0 || t.tempo_inc_per_sample > 0.0) {
            let b = t.tempo.max(0.0);
            let inc = t.tempo_inc_per_sample;
            // Exact discrete per-sample prefix sum:
            //   tempo(k) = max(0, b + k * inc) for k = 0..n
            //   sum_{k=0}^{m-1} (b + k * inc) = m * b + inc * m * (m - 1) / 2
            let last_tempo = b + inc * (n - 1.0);
            let active_samples = if last_tempo >= 0.0 {
                n
            } else if b > 0.0 {
                (-b / inc).ceil().clamp(0.0, n)
            } else {
                0.0
            };
            if has_beats && active_samples > 0.0 {
                let sum_bpm =
                    active_samples * b + inc * active_samples * (active_samples - 1.0) * 0.5;
                t.position_beats += sum_bpm / (60.0 * sample_rate);
            }
            t.tempo = (b + inc * n).max(0.0);
        } else if has_beats && t.tempo > 0.0 {
            t.position_beats += delta_secs * t.tempo / 60.0;
        }
    }
    t
}

/// Walk `events` from `*event_idx` forward, applying every event with
/// `sample_offset < block_end` to the param store / transport
/// snapshot and advancing `*event_idx` past the consumed range.
///
/// `ParamChange` writes through to `params.set_plain`; mono `ParamMod`
/// (`note_id == -1`) sets the non-destructive offset through
/// `params.set_modulation`; `Transport` overwrites the per-block snapshot.
/// Note events / polyphonic `ParamMod` / `SysEx` are not "applied" - they
/// ride in the rebased sub-event list for the plugin to process itself
/// (mono `ParamMod` rides there too); this function just advances past
/// them so the next split scan starts in the right place.
///
/// Returns `true` when a `Transport` event was applied, so the caller can
/// re-anchor its sub-block position advance to this boundary (the fresh
/// snapshot's position already reflects the split offset).
fn apply_pending_events(
    events: &EventList,
    params: &dyn Params,
    transport: &mut TransportInfo,
    event_idx: &mut usize,
    block_end: usize,
    apply_mod: bool,
) -> bool {
    let mut i = *event_idx;
    let mut transport_applied = false;
    for ev in events.iter_from(i) {
        if (ev.sample_offset as usize) >= block_end {
            break;
        }
        match ev.body {
            EventBody::ParamChange { id, value } | EventBody::ParamRamp { id, end: value, .. } => {
                params.set_plain(id, value);
            }
            // Mono modulation: an offset beside the base, never the base
            // itself, so `value()` and saved state don't move. A per-voice
            // offset (`note_id >= 0`) must not clobber the mono slot.
            EventBody::ParamMod {
                id,
                note_id: -1,
                value,
            } if apply_mod => params.set_modulation(id, value),
            EventBody::Transport(t) => {
                *transport = t;
                transport_applied = true;
            }
            // Note events, polyphonic ParamMod, SysEx: the plugin handles these
            // via the rebased sub-event list. The apply pass only
            // advances past them.
            _ => {}
        }
        i += 1;
    }
    *event_idx = i;
    transport_applied
}

/// Copy events in `[block_start, block_end)` into `scratch` with
/// `sample_offset` rebased to sub-block-relative coordinates.
///
/// `clear()`s `scratch` first; the backing `Vec` capacity is
/// preserved across calls so steady-state operation is
/// allocation-free as long as the wrapper sized the scratch list to
/// match its input list's capacity.
///
/// `SysEx` payloads are copied into the scratch's own byte pool (via
/// `push_sysex`), so the scratch is self-contained. The plugin only
/// ever receives the scratch, so `EventList::sysex_bytes` must resolve
/// against it - copying the body verbatim would leave the rebased entry
/// pointing at the empty scratch pool and panic on access. The scratch
/// pool is pre-sized to `SYSEX_POOL_PREALLOC` (it's built with
/// `EventList::with_capacity`), so the copy stays allocation-free.
fn rebase_events_into(
    events: &EventList,
    cursor: &mut LosslessEventCursor,
    scratch: &mut EventList,
    block_start: usize,
    block_end: usize,
) {
    scratch.clear();
    scratch.clear_overflow();
    if let Some(error) = events.overflow() {
        scratch.record_overflow(error);
    }
    loop {
        // Probe a copy so the event that ends this window stays unread.
        let mut probe = *cursor;
        let Some(event) = events.lossless_next(&mut probe) else {
            break;
        };
        let off = match event {
            LosslessEventRef::Typed(event) => event.sample_offset,
            LosslessEventRef::Exact(event) => event.sample_offset(),
        } as usize;
        if off >= block_end {
            break;
        }
        *cursor = probe;
        if off < block_start {
            continue;
        }
        // Rebase the sample offset. The cast is bounded: `off -
        // block_start < block_end - block_start <= u32::MAX in
        // practice` (audio blocks cap at a few thousand samples).
        #[allow(clippy::cast_possible_truncation)]
        let rebased_offset = (off - block_start) as u32;
        match event {
            LosslessEventRef::Typed(event) => match event.body {
                // Re-copy the payload so the scratch carries its own pool
                // entry; a pool-full drop matches the documented `SysEx`
                // overflow behaviour and can't occur in practice (the
                // scratch pool matches the source pool's size).
                EventBody::SysEx { .. } => {
                    let _ = scratch.push_sysex_on_port(
                        rebased_offset,
                        event.port,
                        events.sysex_bytes(&event.body),
                    );
                }
                body => scratch.push(Event::on_port(rebased_offset, event.port, body)),
            },
            LosslessEventRef::Exact(exact) => {
                let rebased_exact = ExactEvent::new(rebased_offset, *exact.body())
                    .with_qualifiers(exact.qualifiers())
                    .with_metadata(exact.metadata());
                let exact_is_sysex = matches!(exact.body(), ExactEventBody::SysEx { .. });
                let exact_owns_sysex = exact_is_sysex && exact.fallback().is_none();
                let token = if exact_owns_sysex {
                    let Some(bytes) = exact.sysex_bytes_checked() else {
                        continue;
                    };
                    scratch.try_push_exact_sysex_token(rebased_offset, bytes, rebased_exact)
                } else if let Some(fallback) = exact.fallback() {
                    match fallback.body {
                        EventBody::SysEx { .. } => scratch.try_push_sysex_with_exact_on_port_token(
                            rebased_offset,
                            fallback.port,
                            events.sysex_bytes(&fallback.body),
                            rebased_exact,
                        ),
                        body => scratch.try_push_with_exact_token(
                            Event::on_port(rebased_offset, fallback.port, body),
                            rebased_exact,
                        ),
                    }
                } else {
                    scratch.try_push_exact_token(rebased_exact)
                };
                let Ok(token) = token else {
                    continue;
                };
                for companion in exact.companions() {
                    match companion.body {
                        EventBody::SysEx { .. } => {
                            if exact_owns_sysex {
                                let _ = scratch.try_push_exact_sysex_view_companion(
                                    token,
                                    rebased_offset,
                                    companion.port,
                                );
                            } else {
                                let _ = scratch.try_push_sysex_exact_companion(
                                    token,
                                    rebased_offset,
                                    companion.port,
                                    events.sysex_bytes(&companion.body),
                                );
                            }
                        }
                        body => {
                            let _ = scratch.try_push_exact_companion(
                                token,
                                Event::on_port(rebased_offset, companion.port, body),
                            );
                        }
                    }
                }
            }
        }
    }
}

/// Shift the `sample_offset` of every output event the plugin
/// pushed during the just-completed sub-block back into block-relative
/// coordinates by adding `sub_block_start`.
///
/// Output events live in `output_events`; the plugin pushes them
/// with sub-block-relative offsets (e.g. "MIDI out on sample 10 of
/// the sub-block"). The wrapper's per-event host-encode loop expects
/// host-block-rate timings, so shift here once per sub-block.
fn rebase_output_events(
    output_events: &mut EventList,
    event_from: usize,
    exact_from: usize,
    sub_block_start: usize,
) {
    #[allow(clippy::cast_possible_truncation)]
    let shift = sub_block_start as u32;
    if shift == 0 {
        return;
    }
    output_events.shift_offsets_from(event_from, exact_from, shift);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EVENT_LIST_PREALLOC;
    use moose_params::{ParamFlags, ParamInfo, ParamRange, ParamUnit, ParamValueKind};

    fn info(id: u32, chunked: bool) -> ParamInfo {
        let flags = if chunked {
            ParamFlags::AUTOMATABLE | ParamFlags::CHUNKED
        } else {
            ParamFlags::AUTOMATABLE
        };
        ParamInfo {
            id,
            name: "p",
            short_name: "p",
            group: "",
            range: ParamRange::Linear { min: 0.0, max: 1.0 },
            default_plain: 0.0,
            flags,
            unit: ParamUnit::None,
            kind: ParamValueKind::Float,
            midi_map: None,
            midi_channel: None,
        }
    }

    #[test]
    fn indexed_split_lookup_keeps_wide_ids_and_exact_offsets_without_catalog_scans() {
        let catalog =
            moose_params::ParamCatalog::new(vec![info(0x0100_0000, true), info(97, false)]);
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(9, EventBody::ParamChange { id: 97, value: 0.5 }));
        events.push(Event::new(
            23,
            EventBody::ParamChange {
                id: 0x0100_0000,
                value: 0.5,
            },
        ));
        let chunked = |id| {
            catalog
                .by_id(id)
                .is_some_and(|info| info.flags.contains(ParamFlags::CHUNKED))
        };
        assert_eq!(find_next_split(&events, &chunked, 0, 0), Some((23, 1)));
        assert_eq!(find_next_split(&events, &chunked, 0, 24), None);
    }

    #[test]
    fn split_only_on_chunked_params() {
        let infos = [info(0, true), info(1, false)];
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(
            100,
            EventBody::ParamChange { id: 1, value: 0.5 },
        ));
        events.push(Event::new(
            200,
            EventBody::ParamChange { id: 0, value: 0.5 },
        ));
        // Non-chunked param at 100 doesn't split; chunked at 200 does.
        let next = find_next_split(&events, &|id| is_chunked(id, &infos), 0, 0);
        assert_eq!(next, Some((200, 1)));
    }

    #[test]
    fn min_offset_skips_close_events() {
        let infos = [info(0, true)];
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(5, EventBody::ParamChange { id: 0, value: 0.5 }));
        events.push(Event::new(50, EventBody::ParamChange { id: 0, value: 0.6 }));
        // min_offset = 32: first event (offset 5) coalesces, second (50) splits.
        let next = find_next_split(&events, &|id| is_chunked(id, &infos), 0, 32);
        assert_eq!(next, Some((50, 1)));
    }

    #[test]
    fn poly_mod_never_splits() {
        let infos = [info(0, true)];
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(
            100,
            EventBody::ParamMod {
                id: 0,
                note_id: 7,
                value: 0.1,
            },
        ));
        let next = find_next_split(&events, &|id| is_chunked(id, &infos), 0, 0);
        assert_eq!(next, None);
    }

    #[test]
    fn rebase_drops_out_of_window() {
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(10, EventBody::ParamChange { id: 0, value: 0.1 }));
        events.push(Event::new(50, EventBody::ParamChange { id: 0, value: 0.2 }));
        events.push(Event::new(90, EventBody::ParamChange { id: 0, value: 0.3 }));
        let mut scratch = EventList::with_capacity(EVENT_LIST_PREALLOC);
        rebase_events_into(
            &events,
            &mut LosslessEventCursor::default(),
            &mut scratch,
            40,
            80,
        );
        let collected: Vec<u32> = scratch.iter().map(|e| e.sample_offset).collect();
        // Only the offset-50 event is in [40, 80); rebased to 10.
        assert_eq!(collected, vec![10]);
    }

    #[test]
    fn rebase_cursor_resumes_across_sub_blocks() {
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        for offset in [0, 10, 50, 79, 80, 90] {
            events.push(Event::new(
                offset,
                EventBody::ParamChange { id: 0, value: 0.0 },
            ));
        }
        let mut scratch = EventList::with_capacity(EVENT_LIST_PREALLOC);
        let mut cursor = LosslessEventCursor::default();
        let mut seen = Vec::new();
        for (start, end) in [(0, 40), (40, 80), (80, 128)] {
            rebase_events_into(&events, &mut cursor, &mut scratch, start, end);
            seen.extend(scratch.iter().map(|e| (start, e.sample_offset)));
        }
        // Every event lands in exactly one window, rebased to its start.
        assert_eq!(
            seen,
            vec![(0, 0), (0, 10), (40, 10), (40, 39), (80, 0), (80, 10)]
        );
    }

    #[test]
    fn rebase_preserves_midi_port() {
        // The chunker splits the input list into sub-blocks; a
        // multi-port plugin's per-event port must survive that copy.
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::on_port(
            20,
            3,
            EventBody::NoteOn {
                group: 0,
                channel: 0,
                note: 60,
                velocity: 100,
            },
        ));
        let mut scratch = EventList::with_capacity(EVENT_LIST_PREALLOC);
        rebase_events_into(
            &events,
            &mut LosslessEventCursor::default(),
            &mut scratch,
            0,
            64,
        );
        assert_eq!(scratch.iter().map(|e| e.port).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn transport_always_splits() {
        let infos: [ParamInfo; 0] = [];
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(
            100,
            EventBody::Transport(TransportInfo::default()),
        ));
        let next = find_next_split(&events, &|id| is_chunked(id, &infos), 0, 0);
        assert_eq!(next, Some((100, 0)));
    }

    #[test]
    fn offset_zero_split_needs_min_offset_at_least_one() {
        // The `BlockSplit { min }.max(1)` clamp in `process_chunked`
        // rests on this: with `min_offset == 0`, an event sitting
        // exactly on `block_start` (offset 0 - a Transport every
        // wrapper pushes) is returned as a split point, so `block_end
        // == block_start` yields a zero-length sub-block and the loop
        // never advances (hang). With `min_offset >= 1` that event
        // coalesces, so `block_end` moves forward and the loop
        // terminates.
        let infos: [ParamInfo; 0] = [];
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push(Event::new(
            0,
            EventBody::Transport(TransportInfo::default()),
        ));
        // Unclamped (0): the offset-0 event splits at 0 - the hang.
        assert_eq!(
            find_next_split(&events, &|id| is_chunked(id, &infos), 0, 0),
            Some((0, 0))
        );
        // Clamped (>= 1): coalesced, no split at the block start.
        assert_eq!(
            find_next_split(&events, &|id| is_chunked(id, &infos), 0, 1),
            None
        );
    }

    /// A sub-block that starts `delta` samples into the host block sees a
    /// playhead advanced by `delta` - samples, seconds, and beats (from
    /// tempo). Without this a `CHUNKED` param split leaves every sub-block
    /// at the block-start position, jittering tempo-synced phase.
    #[test]
    #[allow(clippy::float_cmp)]
    fn advance_transport_moves_playhead_when_playing() {
        let base = TransportInfo {
            playing: true,
            tempo: 120.0,
            position_samples: 1_000,
            position_seconds: 1.0,
            position_beats: 2.0,
            ..TransportInfo::default()
        };
        // 480 samples at 48 kHz = 0.01 s = 0.02 beats at 120 BPM.
        let adv = advance_transport(&base, 480, 48_000.0);
        assert_eq!(adv.position_samples, 1_480);
        assert!((adv.position_seconds - 1.01).abs() < 1e-12);
        assert!((adv.position_beats - 2.02).abs() < 1e-12);
        // Block-rate fields are untouched.
        assert_eq!(adv.tempo, base.tempo);
        assert_eq!(adv.bar_start_beats, base.bar_start_beats);
    }

    #[test]
    fn advance_transport_integrates_tempo_ramp_and_respects_validity() {
        // Exact discrete per-sample prefix sum:
        //   sum_{k=0}^{n-1} (b + k * inc) / (60 * sr)
        let sr = 48_000.0;
        let inc = 24.0 / 4_800.0; // 0.005 BPM/sample
        let base = TransportInfo {
            playing: true,
            tempo: 120.0,
            tempo_inc_per_sample: inc,
            position_samples: 100,
            position_seconds: 0.0,
            position_beats: 1.0,
            transport_changed: true,
            validity: TransportValidity::PLAYING_STATE
                | TransportValidity::TEMPO
                | TransportValidity::TEMPO_INCREMENT
                | TransportValidity::BEAT_POSITION
                | TransportValidity::POSITION_SAMPLES
                | TransportValidity::POSITION_SECONDS,
            ..TransportInfo::default()
        };

        // n = 1: sample 0 runs at b = 120.0 (NOT b + 0.5 * inc); next tempo = b + inc.
        let adv1 = advance_transport(&base, 1, sr);
        assert_eq!(adv1.position_samples, 101);
        assert!((adv1.tempo - (120.0 + inc)).abs() < 1e-12);
        assert!(
            (adv1.position_beats - (1.0 + 120.0 / (60.0 * sr))).abs() < 1e-15,
            "n=1 must use exact sample-0 tempo without +0.5*inc bias"
        );
        assert!(!adv1.transport_changed);

        // n = 2: samples 0 and 1 run at b and (b + inc); next tempo = b + 2*inc.
        let adv2 = advance_transport(&base, 2, sr);
        assert_eq!(adv2.position_samples, 102);
        assert!((adv2.tempo - (120.0 + 2.0 * inc)).abs() < 1e-12);
        let expected_2 = 1.0 + (120.0 + (120.0 + inc)) / (60.0 * sr);
        assert!((adv2.position_beats - expected_2).abs() < 1e-15);

        // Multi-sample block (n = 4800): exact discrete sum = n*b + inc*n*(n-1)/2.
        let adv = advance_transport(&base, 4_800, sr);
        assert_eq!(adv.position_samples, 4_900);
        assert!((adv.position_seconds - 0.1).abs() < 1e-12);
        assert!((adv.tempo - 144.0).abs() < 1e-12);
        let expected_4800 = 1.0 + (4_800.0 * 120.0 + inc * 4_800.0 * 4_799.0 * 0.5) / (60.0 * sr);
        assert!((adv.position_beats - expected_4800).abs() < 1e-12);
        assert!(
            !adv.transport_changed,
            "sub-block advance must clear the block-start transport_changed edge"
        );
        // Zero-delta advance preserves transport_changed on the first sub-block.
        assert!(advance_transport(&base, 0, sr).transport_changed);

        // Deceleration hitting 0 BPM mid-sub-block:
        // b = 150, inc = -60 -> k=0:150, k=1:90, k=2:30, k>=3:0 -> exact sum = 270.
        let decel = TransportInfo {
            tempo: 150.0,
            tempo_inc_per_sample: -60.0,
            position_beats: 2.0,
            ..base
        };
        let adv_decel = advance_transport(&decel, 10, sr);
        assert!((adv_decel.tempo - 0.0).abs() < 1e-12);
        let expected_decel = 2.0 + (150.0 + 90.0 + 30.0) / (60.0 * sr);
        assert!((adv_decel.position_beats - expected_decel).abs() < 1e-15);

        // When BEAT_POSITION is omitted from validity, advancing never
        // fabricates beat progress even if tempo is valid.
        let no_beats = TransportInfo {
            playing: true,
            tempo: 120.0,
            position_samples: 500,
            position_seconds: 0.5,
            position_beats: 0.0,
            validity: TransportValidity::PLAYING_STATE
                | TransportValidity::TEMPO
                | TransportValidity::POSITION_SAMPLES,
            ..TransportInfo::default()
        };
        let adv_no_beats = advance_transport(&no_beats, 480, sr);
        assert_eq!(adv_no_beats.position_samples, 980);
        assert!((adv_no_beats.position_seconds - 0.5).abs() < 1e-12);
        assert!((adv_no_beats.position_beats - 0.0).abs() < 1e-12);
    }

    #[test]
    fn advance_transport_clears_edge_when_stopped_and_guards_non_finite_inputs() {
        // Stopped transport with positive offset must still clear `transport_changed`
        // so the edge flag never repeats on subsequent chunks.
        let stopped_edge = TransportInfo {
            playing: false,
            tempo: 120.0,
            position_samples: 1_000,
            position_beats: 4.0,
            transport_changed: true,
            validity: TransportValidity::PLAYING_STATE
                | TransportValidity::TEMPO
                | TransportValidity::BEAT_POSITION
                | TransportValidity::POSITION_SAMPLES,
            ..TransportInfo::default()
        };
        assert!(advance_transport(&stopped_edge, 0, 48_000.0).transport_changed);
        let stopped_next = advance_transport(&stopped_edge, 64, 48_000.0);
        assert!(!stopped_next.transport_changed);
        assert_eq!(stopped_next.position_samples, 1_000);
        assert!((stopped_next.position_beats - 4.0).abs() < 1e-12);

        // Non-finite or non-positive sample rate must not advance or produce NaN.
        let playing = TransportInfo {
            playing: true,
            tempo: 120.0,
            position_samples: 100,
            position_seconds: 1.0,
            position_beats: 2.0,
            transport_changed: true,
            validity: TransportValidity::PLAYING_STATE
                | TransportValidity::TEMPO
                | TransportValidity::BEAT_POSITION
                | TransportValidity::POSITION_SAMPLES
                | TransportValidity::POSITION_SECONDS,
            ..TransportInfo::default()
        };
        for bad_sr in [0.0, -48_000.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let out = advance_transport(&playing, 64, bad_sr);
            assert!(!out.transport_changed);
            assert_eq!(out.position_samples, 100);
            assert!((out.position_seconds - 1.0).abs() < 1e-12);
            assert!((out.position_beats - 2.0).abs() < 1e-12);
        }

        // Non-finite or non-positive constant tempo must not advance beats or poison with NaN.
        for bad_tempo in [0.0, -120.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let bad = TransportInfo {
                tempo: bad_tempo,
                ..playing
            };
            let out = advance_transport(&bad, 64, 48_000.0);
            assert_eq!(out.position_samples, 164);
            assert!(out.position_beats.is_finite());
            assert!((out.position_beats - 2.0).abs() < 1e-12);
        }
    }

    /// A stopped playhead doesn't move, and a zero-offset sub-block (the
    /// first, or an un-split block) is left exactly as-is.
    #[test]
    #[allow(clippy::float_cmp)]
    fn advance_transport_noop_when_stopped_or_zero_delta() {
        let stopped = TransportInfo {
            playing: false,
            tempo: 120.0,
            position_samples: 1_000,
            ..TransportInfo::default()
        };
        assert_eq!(advance_transport(&stopped, 480, 48_000.0), stopped);

        let playing = TransportInfo {
            playing: true,
            position_samples: 1_000,
            ..TransportInfo::default()
        };
        assert_eq!(advance_transport(&playing, 0, 48_000.0), playing);
    }

    #[test]
    fn rebase_copies_sysex_payload_into_scratch() {
        let mut events = EventList::with_capacity(EVENT_LIST_PREALLOC);
        events.push_sysex(50, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        let mut scratch = EventList::with_capacity(EVENT_LIST_PREALLOC);
        rebase_events_into(
            &events,
            &mut LosslessEventCursor::default(),
            &mut scratch,
            40,
            80,
        );

        let ev = scratch.iter().next().expect("sysex rebased into scratch");
        assert_eq!(ev.sample_offset, 10); // 50 - 40
        // Regression: the scratch used to carry the parent's pool
        // indices against an empty pool, so this access panicked
        // out-of-bounds. It now resolves against the scratch's own pool.
        assert_eq!(scratch.sysex_bytes(&ev.body), &[0x11, 0x22, 0x33, 0x44]);
    }

    #[test]
    fn offline_chunked_process_skips_rt_section_while_realtime_enters_it() {
        use crate::buffer::AudioBuffer;
        use crate::config::{AudioConfig, ProcessMode};
        use crate::events::EventList;
        use crate::info::{Automation, MidiDialect, PluginCategory, PluginInfo};
        use crate::plugin::PluginRuntime;
        use crate::process::{ProcessContext, ProcessStatus};
        use crate::rt::{Mutex as RtMutex, audit};

        struct ProbePlugin {
            lock: RtMutex<u32>,
        }

        impl PluginRuntime for ProbePlugin {
            type Sample = f32;
            fn info() -> PluginInfo {
                PluginInfo {
                    name: "OfflineRtProbe",
                    vendor: "moose",
                    url: "https://example.com",
                    version: "0.0.0",
                    category: PluginCategory::Effect,
                    description: None,
                    clap_manual_url: None,
                    clap_support_url: None,
                    clap_features: &[],
                    accepts_midi_in: false,
                    emits_midi: false,
                    midi_input_dialect: MidiDialect::Midi1,
                    midi_output_dialect: MidiDialect::Midi1,
                    midi_input_ports: 0,
                    midi_output_ports: 0,
                    bundle_id: "offline-rt-probe",
                    vst3_id: "com.example.offline_rt_probe",
                    clap_id: "com.example.offline_rt_probe",
                    fourcc: *b"OrPr",
                    au_type: *b"aufx",
                    au_manufacturer: *b"Moos",
                    vst3_subcategory: None,
                    preset_user_dir: None,
                    preset_extension: "preset",
                    vst3_name: None,
                    clap_name: None,
                    au_name: None,
                    au3_name: None,
                    mute_preview_output: false,
                    automation: Automation::DEFAULT,
                    legacy_au_keys: &[],
                    legacy_aax_chunks: &[],
                }
            }
            fn reset(&mut self, _config: &AudioConfig) {}
            fn process(
                &mut self,
                _buffer: &mut AudioBuffer<f32>,
                _events: &EventList,
                _context: &mut ProcessContext,
            ) -> ProcessStatus {
                // Acquiring an instrumented `RtMutex` records a violation if and only
                // if `process_chunked` entered an active `RtSection`.
                *self.lock.lock().expect("probe lock") += 1;
                ProcessStatus::Normal
            }
        }

        let params = moose_params::DynamicParams::<0>::new();
        let events = EventList::with_capacity(4);
        let mut sub_events = EventList::with_capacity(4);
        let mut out_events = EventList::with_capacity(4);
        let mut transport = TransportInfo::default();
        let mut plugin = ProbePlugin {
            lock: RtMutex::new(0),
        };
        let (_, offline_violations) = audit(|| {
            let mut out = [0.0f32; 8];
            let mut out_slices: [&mut [f32]; 1] = [&mut out];
            // SAFETY: `out_slices` has 1 channel of 8 samples and is exclusive for this block.
            let mut buf = unsafe { AudioBuffer::from_slices(&[], &mut out_slices, 8) };
            process_chunked(
                &mut plugin,
                &params,
                &mut buf,
                ChunkedProcess {
                    events: &events,
                    sub_event_scratch: &mut sub_events,
                    transport: &mut transport,
                    sample_rate: 48_000.0,
                    process_mode: ProcessMode::Offline,
                    output_events: &mut out_events,
                    params_fn: None,
                    meters_fn: None,
                    latency_change_request: None,
                    param_infos: &[],
                    automation: Automation::DEFAULT,
                },
            )
        });
        assert_eq!(
            offline_violations, 0,
            "ProcessMode::Offline must not enter RtSection"
        );

        let (_, rt_violations) = audit(|| {
            let mut out = [0.0f32; 8];
            let mut out_slices: [&mut [f32]; 1] = [&mut out];
            // SAFETY: `out_slices` has 1 channel of 8 samples and is exclusive for this block.
            let mut buf = unsafe { AudioBuffer::from_slices(&[], &mut out_slices, 8) };
            process_chunked(
                &mut plugin,
                &params,
                &mut buf,
                ChunkedProcess {
                    events: &events,
                    sub_event_scratch: &mut sub_events,
                    transport: &mut transport,
                    sample_rate: 48_000.0,
                    process_mode: ProcessMode::Realtime,
                    output_events: &mut out_events,
                    params_fn: None,
                    meters_fn: None,
                    latency_change_request: None,
                    param_infos: &[],
                    automation: Automation::DEFAULT,
                },
            )
        });
        assert_eq!(
            rt_violations > 0,
            cfg!(feature = "rt-paranoid"),
            "ProcessMode::Realtime must enter RtSection when rt-paranoid is enabled"
        );
    }
}
