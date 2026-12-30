/**
 * Moose AU v2 shim.
 *
 * Implements AudioComponentPlugInInterface for AU v2 hosts (Reaper, auval).
 * The factory function returns this interface. All plugin logic is delegated
 * to Rust via the shared AuCallbacks table.
 */

#ifdef MOOSE_AU_FAKE_AUDIOTOOLBOX
#define _GNU_SOURCE
#include "fake_audiotoolbox.h"
#else
#include <AudioToolbox/AudioToolbox.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreMIDI/CoreMIDI.h>
#include <os/lock.h>
#include <os/workgroup.h>
#include <Block.h>
#endif
#include <string.h>
#include <stdlib.h>
#include <dlfcn.h>
#include <pthread.h>
#include <sched.h>
#include <math.h>

#include "au_shim_types.h"

// kAudioUnitProperty_RenderContextObserver hands the host a block, so it
// exists only where blocks do (Apple clang). The Linux fake keeps the
// workgroup bookkeeping and tests it directly.
#if defined(__BLOCKS__) && !defined(MOOSE_AU_FAKE_AUDIOTOOLBOX)
#define AU_HAS_RENDER_CONTEXT_OBSERVER 1
#define AU_WORKGROUP_RETAIN(wg) ((wg) ? (void)os_retain((os_workgroup_t)(wg)) : (void)0)
#define AU_WORKGROUP_RELEASE(wg) ((wg) ? (void)os_release((os_workgroup_t)(wg)) : (void)0)
#else
#define AU_HAS_RENDER_CONTEXT_OBSERVER 0
#define AU_WORKGROUP_RETAIN(wg) ((void)(wg))
#define AU_WORKGROUP_RELEASE(wg) ((void)(wg))
#endif

// Capacity of the per-instance host-automation event queue drained
// each render block. One block's worth of automation - generous even
// under dense per-block automation.
#define AU_PARAM_EVENT_CAP 512

// The low bits gate one render dispatch and identify an enabled slot.
#define AU_RN_ACTIVE UINT64_C(1)
#define AU_RN_CALLING UINT64_C(2)
#define AU_RN_FLAGS (AU_RN_ACTIVE | AU_RN_CALLING)

typedef struct {
    uint64_t state;
    AURenderCallback proc;
    void *userData;
} AuRenderNotify;

static uint64_t au_current_tid(void);
static uint32_t au_ump_word_count(uint32_t word0);
static int au_ump_protocol_accepts(MIDIProtocolID protocol,
                                   uint32_t messageType);

// ---------------------------------------------------------------------------
// Per-instance state
// ---------------------------------------------------------------------------

typedef struct {
    AudioComponentPlugInInterface interface; // MUST be first
    AudioComponentInstance componentInstance;
    void *rustCtx;

    AudioStreamBasicDescription inputFormat;
    AudioStreamBasicDescription outputFormat;
    bool inputFormatSet;
    bool outputFormatSet;
    bool sidechainFormatSet;
    double sampleRate;
    UInt32 maxFramesPerSlice;
    Boolean initialized;

    // kAudioUnitProperty_OfflineRender (= 37): 1 while the host renders
    // offline (bounce / freeze), 0 for realtime. The host sets it; we
    // forward the change to Rust via g_callbacks->set_render_mode so the
    // plugin's process_mode tracks it, and hand it back on GetProperty.
    UInt32 offlineRender;

    // kAudioUnitProperty_PresentPreset (= 36) state. The host writes
    // an AUPreset (presetNumber + retained CFStringRef name) here and
    // reads it back; we also round-trip the name through
    // kAudioUnitProperty_ClassInfo's `kAUPresetNameKey` (= "name") so
    // auval's "Preset name is not retained in retrieved class data"
    // check passes. Negative presetNumber means "user preset, not from
    // the factory list" per Apple convention.
    AUPreset currentPreset;

    // kAudioUnitProperty_ContextName: host track/channel name, retained
    // until replaced or closed. Forwarded to Rust via `set_context_name`.
    CFStringRef contextName;
    os_unfair_lock contextNameLock;

    // kAudioUnitProperty_FactoryPresets table, built lazily from the
    // Rust factory_preset_* callbacks. Entry names stay retained until
    // Close; GetProperty hands out a CFArray of borrowed AUPreset
    // pointers into this table (AUBase convention: the host releases
    // the array, the AU owns the entries).
    AUPreset *factoryPresets;
    uint32_t factoryPresetCount;

    // Internal output buffers. Render bounds every access by what
    // Initialize actually allocated (frames x channels), never by the
    // live maxFramesPerSlice / stream formats.
    float *outputBuffers[32];
    UInt32 outputBufferSize;     // allocated frames per buffer
    UInt32 outputBufferChannels; // allocated buffers in [0, n)

    // kAudioUnitProperty_LastRenderError: last failing render status,
    // cleared on read (AUBase parity). Written on the render thread.
    OSStatus lastRenderError;
    // kAudioUnitProperty_BypassEffect when the plugin has no IS_BYPASS
    // param: the shim passes input through itself.
    UInt32 shimBypass;
    // kAudioUnitProperty_AudioChannelLayout tag per scope (0 = default
    // for the current channel count).
    UInt32 inputLayoutTag;
    UInt32 outputLayoutTag;

    // Input callback (for effects)
    AURenderCallback inputCallback;
    void *inputCallbackRefCon;

    // Connection-based input
    AudioUnit sourceUnit;
    UInt32 sourceOutputBus;

    // Sidechain input element (kAudioUnitScope_Input element 1), present
    // only when g_descriptor->sidechain_in_channels > 0. Its own stream
    // format and callback / connection, pulled after the main input and
    // concatenated onto the flat channel array handed to cb_process.
    AudioStreamBasicDescription sidechainFormat;
    AURenderCallback sidechainInputCallback;
    void *sidechainInputCallbackRefCon;
    AudioUnit sidechainSourceUnit;
    UInt32 sidechainSourceOutputBus;

    // Audio-thread MIDI staging buffer (for synchronous render-thread
    // MusicDeviceMIDIEvent / MusicDeviceMIDIEventList calls).
    AuNativeEvent midiBuffer[256];
    uint32_t midiCount;
    uint32_t midiOverflow;

    // Lock-free bounded MPSC ring for MIDI that does not arrive on the
    // known render thread: CoreMIDI / UI threads, and the audio thread
    // itself before the first render (audioThreadId == 0). No producer
    // ever takes a lock, so audio-thread MIDI can never block. Producers
    // reserve a contiguous range with a CAS on `midiAsyncWrite` (bounded
    // by the consumer's `midiAsyncRead`), fill it, then publish each slot
    // by storing `pos + 1` into `midiAsyncSeq`. The render thread is the
    // only consumer: it pops published slots in order, wait-free.
#define AU_MIDI_ASYNC_CAP 256u
#define AU_MIDI_ASYNC_MASK (AU_MIDI_ASYNC_CAP - 1u)
    AuNativeEvent midiAsyncRing[AU_MIDI_ASYNC_CAP];
    uint32_t midiAsyncSeq[AU_MIDI_ASYNC_CAP];
    // The consumer index, the producer index and the reset flag each own a
    // cache line: the render thread polls the first, CoreMIDI / UI threads
    // CAS the second, and the third is hit from a control thread.
    _Alignas(64) uint32_t midiAsyncRead;
    _Alignas(64) uint32_t midiAsyncWrite;
    // Set by an off-render-thread AudioUnitReset. The audio thread is the
    // only one that clears the staging buffers / counters / ring, at its
    // next entry (render, ScheduleParameters, MIDI), so reset never races
    // the single consumer. `resetWatermark` is `midiAsyncWrite` at reset
    // time: ring entries reserved after it arrived after the reset and
    // survive the drain.
    _Alignas(64) uint32_t resetPending;
    uint32_t resetWatermark;
    char resetPad[64 - 2 * sizeof(uint32_t)];

    // Host parameter-automation events (immediate and ramped), drained each
    // render block into `process_native_v13`. Touched only on the audio
    // thread: au_v2_schedule_parameters and au_v2_render run there, and
    // au_v2_set_parameter enqueues only when it does too (see audioThreadId),
    // so the queue needs no lock.
    AuParamEventV2 paramEvents[AU_PARAM_EVENT_CAP];
    uint32_t paramEventCount;
    uint32_t paramOverflow;
    // Kernel id of the audio (render) thread, captured at the top of
    // every render / schedule call. Lets au_v2_set_parameter - which
    // the host may call from any thread - tell whether it is on the
    // audio thread and so may touch paramEvents. Read/written relaxed:
    // a stale read only ever skips one enqueue, never corrupts state.
    uint64_t audioThreadId;
    uint64_t controlThreadId;
    uint64_t renderScopeThreadId;

    // Plugin → host MIDI output callback (set via
    // kAudioUnitProperty_MIDIOutputCallback). Hosts that want to
    // receive MIDI from instruments register the callback once after
    // initialization; we drain `output_events` from Rust at the end
    // of each render block and forward via this callback.
    AUMIDIOutputCallback midiOutputCallback;
    void *midiOutputUserData;
    AUMIDIEventListBlock midiOutputEventListBlock;
    SInt32 hostMIDIProtocol;

    // Heap-allocated scratch for SysEx output packet lists, allocated only
    // once the host installs a MIDI output receiver (an effect without one
    // never pays the 260 KiB). Published with release ordering: render
    // reads `sysexPacketBuf` with acquire, and `sysexFrameScratch` is stored
    // first. Sized
    // to hold one MIDIPacketList of up to 256 SysEx events whose
    // total framed payload tops out at moose_core::SYSEX_POOL_PREALLOC
    // (128 KiB) + 2 framing bytes per event. Per-packet overhead is
    // ~14 B (timestamp + length + headers) - we allocate enough
    // headroom that the entire pool of SysEx events fits in one
    // call to midiOutputCallback.
    Byte *sysexPacketBuf;
    uint32_t sysexPacketBufSize;
    // One-event framing scratch: `0xF0` + inner bytes + `0xF7`.
    // `MIDIPacketListAdd` copies the byte buffer synchronously, so
    // we only need enough space for the single largest event we'll
    // ever pass in. Sized to moose_core::SYSEX_POOL_PREALLOC + 2.
    Byte *sysexFrameScratch;
    uint32_t sysexFrameScratchSize;

    // Host callbacks (set via kAudioUnitProperty_HostCallbacks). Used to
    // query tempo / play state / bar position from the host each render.
    HostCallbackInfo hostCallbacks;
    Boolean hasHostCallbacks;

    // Property listeners, guarded by `listenerLock` so host threads can
    // add/remove listeners concurrently with main-queue notifications and
    // listener callbacks can re-entrantly mutate the table without deadlocking.
    // Each registration gets a unique `id` so `notify_listeners` can skip
    // entries removed while an earlier callback ran without suppressing
    // duplicate `(prop, proc, userData)` registrations.
    // Serialize dispatch with removal; callbacks may remove or notify recursively.
    // The component, Rust host sink, and direct property notifications each
    // hold a reference. Close can run inside any of those notifications.
    uint32_t owners;
    bool closing;
    pthread_mutex_t listenerDispatch;
    os_unfair_lock listenerLock;
    uint64_t nextListenerId;
    struct {
        uint64_t id;
        AudioUnitPropertyID prop;
        AudioUnitPropertyListenerProc proc;
        void *userData;
    } listeners[32];
    uint32_t listenerCount;
    // Recursion depth of notify_listeners under `listenerDispatch`. A host
    // listener that re-notifies (directly or through a cycle) is cut at
    // AU_NOTIFY_MAX_DEPTH; deeper notifications are coalesced here and
    // replayed once when the outermost dispatch returns.
    uint32_t notifyDepth;
    uint32_t notifyPendingCount;
    struct {
        AudioUnitPropertyID prop;
        AudioUnitScope scope;
        AudioUnitElement elem;
    } notifyPending[8];

    // Shape of the last parameter list announced to the host (count and
    // FNV-1a over the IDs in order). A presentation change that keeps it
    // is a metadata edit and skips the ParameterList notification.
    uint32_t paramListCount;
    uint32_t paramListHash;

    // kAudioUnitProperty_RenderContextObserver: the host's render
    // workgroup (os_workgroup_t, retained) and a counter bumped on every
    // change so RT worker pools can rejoin CoreAudio's workgroup.
    void *renderWorkgroup;
    uint32_t renderWorkgroupEpoch;
#if AU_HAS_RENDER_CONTEXT_OBSERVER
    AURenderContextObserver renderContextObserver;
#endif

    // Render-notify callbacks (kAudioUnitAddRenderNotify). Invoked with
    // kAudioUnitRenderAction_PreRender before processing and _PostRender
    // after, which AUGraph metering / offline harnesses depend on.
    // Each slot pins its refcon for the duration of a call. Writers
    // serialize with each other. Render reserves a slot using a single CAS.
    os_unfair_lock renderNotifyLock;
    AuRenderNotify renderNotifies[32];
    uint64_t nextRenderNotifyId;
    uint64_t renderNotifyThreadId;
} MooseAUv2;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

static void build_asbd(AudioStreamBasicDescription *asbd, double sampleRate, uint32_t channels) {
    memset(asbd, 0, sizeof(*asbd));
    asbd->mSampleRate = sampleRate;
    asbd->mFormatID = kAudioFormatLinearPCM;
    asbd->mFormatFlags = kAudioFormatFlagsNativeFloatPacked | kAudioFormatFlagIsNonInterleaved;
    asbd->mBitsPerChannel = 32;
    asbd->mChannelsPerFrame = channels;
    asbd->mFramesPerPacket = 1;
    asbd->mBytesPerFrame = 4;
    asbd->mBytesPerPacket = 4;
}

/* Validate that `asbd` matches the shim's native non-interleaved Float32 PCM
 * buffer layout (4-byte tightly-packed native-endian floats, 1 frame/packet)
 * and carries a positive finite sample rate. */
static bool asbd_is_native_f32_noninterleaved(const AudioStreamBasicDescription *asbd) {
    if (!(asbd->mSampleRate > 0.0) || !isfinite(asbd->mSampleRate)) return false;
    if (asbd->mFormatID != kAudioFormatLinearPCM) return false;
    const UInt32 required = kAudioFormatFlagIsFloat | kAudioFormatFlagIsNonInterleaved;
    if ((asbd->mFormatFlags & required) != required) return false;
    if ((asbd->mFormatFlags & kAudioFormatFlagIsBigEndian) != kAudioFormatFlagsNativeEndian)
        return false;
    if (asbd->mFormatFlags & ~(required | kAudioFormatFlagIsPacked | kAudioFormatFlagsNativeEndian))
        return false;
    if (asbd->mBitsPerChannel != 32 ||
        asbd->mFramesPerPacket != 1 ||
        asbd->mBytesPerFrame != sizeof(float) ||
        asbd->mBytesPerPacket != sizeof(float))
        return false;
    return true;
}

/* Clear audio-thread per-render staged MIDI and parameter queues while
 * preserving independently queued off-thread events in `midiAsyncRing`. */
static void au_v2_clear_render_staging(MooseAUv2 *inst) {
    inst->midiCount = 0;
    inst->midiOverflow = 0;
    inst->paramEventCount = 0;
    inst->paramOverflow = 0;
}

// Is `channels` an acceptable count for `scope`'s stream format? A
// multi-layout plugin (num_layouts > 0) accepts any declared layout's
// main-bus count, so the host can select mono / stereo / surround from
// the configs advertised by SupportedNumChannels. A single-layout
// plugin keeps the one num_inputs / num_outputs count.
static bool channel_count_supported(uint32_t channels, AudioUnitScope scope) {
    if (g_descriptor->num_layouts > 0) {
        const int16_t *arr = scope == kAudioUnitScope_Input
            ? g_descriptor->layout_in_channels
            : g_descriptor->layout_out_channels;
        for (uint32_t i = 0; i < g_descriptor->num_layouts; i++) {
            if (arr[i] == (int16_t)channels) return true;
        }
        return false;
    }
    uint32_t only = scope == kAudioUnitScope_Input
        ? g_descriptor->num_inputs : g_descriptor->num_outputs;
    return channels == only;
}

// Is the (in, out) channel pair one of the plugin's declared layouts?
// SetStreamFormat validates each scope independently, so a host can pair
// a valid input count with a valid output count that don't belong to the
// same layout (e.g. 1-in / 2-out). Initialize checks the whole pair here
// and rejects those combinations.
static bool layout_pair_supported(uint32_t in, uint32_t out) {
    if (g_descriptor->num_layouts == 0)
        return in == g_descriptor->num_inputs && out == g_descriptor->num_outputs;
    for (uint32_t i = 0; i < g_descriptor->num_layouts; i++) {
        if ((uint32_t)g_descriptor->layout_in_channels[i] == in
            && (uint32_t)g_descriptor->layout_out_channels[i] == out)
            return true;
    }
    return false;
}

static bool au_v2_is_closing(const MooseAUv2 *inst) {
    return __atomic_load_n(&inst->closing, __ATOMIC_ACQUIRE);
}

static void retain_instance(MooseAUv2 *inst) {
    __atomic_fetch_add(&inst->owners, 1u, __ATOMIC_RELAXED);
}

static void release_instance(MooseAUv2 *inst) {
    if (__atomic_sub_fetch(&inst->owners, 1u, __ATOMIC_ACQ_REL) != 0) return;

    if (inst->contextName) {
        CFRelease(inst->contextName);
        inst->contextName = NULL;
    }
    for (int c = 0; c < 32; c++) {
        free(inst->outputBuffers[c]);
        inst->outputBuffers[c] = NULL;
    }
    free(inst->sysexPacketBuf);
    inst->sysexPacketBuf = NULL;
    free(inst->sysexFrameScratch);
    inst->sysexFrameScratch = NULL;
    if (inst->midiOutputEventListBlock) {
        Block_release(inst->midiOutputEventListBlock);
        inst->midiOutputEventListBlock = NULL;
    }
    if (inst->currentPreset.presetName) {
        CFRelease(inst->currentPreset.presetName);
        inst->currentPreset.presetName = NULL;
    }
    if (inst->factoryPresets) {
        for (uint32_t i = 0; i < inst->factoryPresetCount; i++) {
            if (inst->factoryPresets[i].presetName) {
                CFRelease(inst->factoryPresets[i].presetName);
            }
        }
        free(inst->factoryPresets);
        inst->factoryPresets = NULL;
    }
#if AU_HAS_RENDER_CONTEXT_OBSERVER
    if (inst->renderContextObserver) {
        Block_release(inst->renderContextObserver);
        inst->renderContextObserver = NULL;
    }
#endif
    AU_WORKGROUP_RELEASE(inst->renderWorkgroup);
    inst->renderWorkgroup = NULL;
    pthread_mutex_destroy(&inst->listenerDispatch);
    free(inst);
}

/* The host's render context changed (render thread or the host's control
 * thread). Keep a retain on the new workgroup and bump the epoch so RT
 * worker threads notice and rejoin CoreAudio's workgroup. */
static void au_v2_render_context_changed(MooseAUv2 *inst, void *workgroup) {
    AU_WORKGROUP_RETAIN(workgroup);
    void *old = __atomic_exchange_n(&inst->renderWorkgroup, workgroup, __ATOMIC_ACQ_REL);
    __atomic_add_fetch(&inst->renderWorkgroupEpoch, 1u, __ATOMIC_RELEASE);
    AU_WORKGROUP_RELEASE(old);
}

static void au_v2_sink_release(void *ud) {
    release_instance((MooseAUv2 *)ud);
}

// Deepest notify_listeners recursion dispatched directly; see `notifyDepth`.
#define AU_NOTIFY_MAX_DEPTH 8u

static void dispatch_listeners(MooseAUv2 *inst, AudioUnitPropertyID prop,
                               AudioUnitScope scope, AudioUnitElement elem) {
    struct {
        uint64_t id;
        AudioUnitPropertyListenerProc proc;
        void *userData;
    } local[32];
    uint32_t count = 0;

    os_unfair_lock_lock(&inst->listenerLock);
    for (uint32_t i = 0; i < inst->listenerCount && count < 32; i++) {
        if (inst->listeners[i].prop == prop) {
            local[count].id = inst->listeners[i].id;
            local[count].proc = inst->listeners[i].proc;
            local[count].userData = inst->listeners[i].userData;
            count++;
        }
    }
    os_unfair_lock_unlock(&inst->listenerLock);

    for (uint32_t i = 0; i < count; i++) {
        // Re-check under `listenerLock` before invoking so a listener removed
        // by an earlier callback (or concurrently) is never called after its
        // removal returned. The caller holds `listenerDispatch`.
        bool still_registered = false;
        os_unfair_lock_lock(&inst->listenerLock);
        for (uint32_t j = 0; j < inst->listenerCount; j++) {
            if (inst->listeners[j].id == local[i].id) {
                still_registered = true;
                break;
            }
        }
        os_unfair_lock_unlock(&inst->listenerLock);
        if (still_registered && !au_v2_is_closing(inst)) {
            local[i].proc(local[i].userData, inst->componentInstance, prop, scope, elem);
        }
    }
}

/* Queue a notification too deep to dispatch now (caller holds
 * `listenerDispatch`). Duplicates coalesce. */
static void defer_listeners(MooseAUv2 *inst, AudioUnitPropertyID prop,
                            AudioUnitScope scope, AudioUnitElement elem) {
    for (uint32_t i = 0; i < inst->notifyPendingCount; i++) {
        if (inst->notifyPending[i].prop == prop && inst->notifyPending[i].scope == scope &&
            inst->notifyPending[i].elem == elem)
            return;
    }
    // ponytail: 8 distinct deferred properties, more are dropped; a host
    // that cycles through more than 8 properties is already broken.
    if (inst->notifyPendingCount == 8) return;
    inst->notifyPending[inst->notifyPendingCount].prop = prop;
    inst->notifyPending[inst->notifyPendingCount].scope = scope;
    inst->notifyPending[inst->notifyPendingCount].elem = elem;
    inst->notifyPendingCount++;
}

static bool notify_listeners(MooseAUv2 *inst, AudioUnitPropertyID prop,
                             AudioUnitScope scope, AudioUnitElement elem) {
    retain_instance(inst);
    // Serialize dispatch with removal; the mutex is recursive, so a listener
    // may notify or remove re-entrantly.
    pthread_mutex_lock(&inst->listenerDispatch);
    if (inst->notifyDepth >= AU_NOTIFY_MAX_DEPTH) {
        defer_listeners(inst, prop, scope, elem);
    } else {
        inst->notifyDepth++;
        dispatch_listeners(inst, prop, scope, elem);
        inst->notifyDepth--;
        // Outermost dispatch: replay what was deferred, one round only, so a
        // listener cycle ends instead of recursing until the stack is gone.
        if (inst->notifyDepth == 0 && inst->notifyPendingCount > 0) {
            uint32_t n = inst->notifyPendingCount;
            __typeof__(inst->notifyPending) replay;
            memcpy(replay, inst->notifyPending, sizeof(replay));
            inst->notifyPendingCount = 0;
            for (uint32_t i = 0; i < n; i++) {
                inst->notifyDepth++;
                dispatch_listeners(inst, replay[i].prop, replay[i].scope, replay[i].elem);
                inst->notifyDepth--;
            }
            inst->notifyPendingCount = 0;
        }
    }
    pthread_mutex_unlock(&inst->listenerDispatch);
    bool open = !au_v2_is_closing(inst);
    release_instance(inst);
    return open;
}

/* Build the AudioUnitEvent the gesture / value-change helpers all share. */
static void fill_param_event(AudioUnitEvent *event, AudioUnit unit,
                             uint32_t param_id, AudioUnitEventType type) {
    memset(event, 0, sizeof(*event));
    event->mEventType = type;
    event->mArgument.mParameter.mAudioUnit = unit;
    event->mArgument.mParameter.mParameterID = param_id;
    event->mArgument.mParameter.mScope = kAudioUnitScope_Global;
    event->mArgument.mParameter.mElement = 0;
}

static void notify_property_change_scoped(MooseAUv2 *inst, AudioUnitPropertyID prop,
                                          AudioUnitScope scope) {
    if (!inst || au_v2_is_closing(inst) || !inst->componentInstance) return;
    if (!notify_listeners(inst, prop, scope, 0)) return;
    AudioUnitEvent event;
    memset(&event, 0, sizeof(event));
    event.mEventType = kAudioUnitEvent_PropertyChange;
    event.mArgument.mProperty.mAudioUnit = inst->componentInstance;
    event.mArgument.mProperty.mPropertyID = prop;
    event.mArgument.mProperty.mScope = scope;
    event.mArgument.mProperty.mElement = 0;
    AUEventListenerNotify(NULL, NULL, &event);
}

static void notify_property_change_both(MooseAUv2 *inst, AudioUnitPropertyID prop) {
    notify_property_change_scoped(inst, prop, kAudioUnitScope_Global);
}

static void au_v2_sink_begin_edit(void *ud, uint32_t param_id) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    if (!inst || au_v2_is_closing(inst) || !inst->componentInstance) return;
    AudioUnitEvent event;
    fill_param_event(&event, inst->componentInstance, param_id,
                     kAudioUnitEvent_BeginParameterChangeGesture);
    AUEventListenerNotify(NULL, NULL, &event);
}

static void au_v2_sink_set_param(void *ud, uint32_t param_id, float value) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    if (!inst || au_v2_is_closing(inst) || !inst->componentInstance) return;
    AudioUnitSetParameter(inst->componentInstance, param_id,
                          kAudioUnitScope_Global, 0, value, 0);
    if (au_v2_is_closing(inst)) return;
    AudioUnitEvent event;
    fill_param_event(&event, inst->componentInstance, param_id,
                     kAudioUnitEvent_ParameterValueChange);
    AUEventListenerNotify(NULL, NULL, &event);
}

static void au_v2_sink_end_edit(void *ud, uint32_t param_id) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    if (!inst || au_v2_is_closing(inst) || !inst->componentInstance) return;
    AudioUnitEvent event;
    fill_param_event(&event, inst->componentInstance, param_id,
                     kAudioUnitEvent_EndParameterChangeGesture);
    AUEventListenerNotify(NULL, NULL, &event);
}

static void au_v2_sink_latency_changed(void *ud) {
    notify_property_change_both((MooseAUv2 *)ud, kAudioUnitProperty_Latency);
}

static void au_v2_sink_tail_changed(void *ud) {
    notify_property_change_both((MooseAUv2 *)ud, kAudioUnitProperty_TailTime);
}

static void au_v2_sink_param_values_changed(void *ud) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    if (!inst || au_v2_is_closing(inst) || !inst->componentInstance) return;
    AudioUnitEvent event;
    fill_param_event(&event, inst->componentInstance,
                     kAUParameterListener_AnyParameter,
                     kAudioUnitEvent_ParameterValueChange);
    AUEventListenerNotify(NULL, NULL, &event);
}

static void au_v2_sink_state_changed(void *ud) {
    // Hosts (Logic, Live) mark the project dirty on a ClassInfo change.
    notify_property_change_both((MooseAUv2 *)ud, kAudioUnitProperty_ClassInfo);
}

static void au_v2_sink_audio_ports_changed(void *ud) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    notify_property_change_both(inst, kAudioUnitProperty_SupportedNumChannels);
    notify_property_change_scoped(inst, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input);
    notify_property_change_scoped(inst, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output);
}

/* Count and FNV-1a-32 hash of the live parameter ID list, in order. */
static void param_list_shape(MooseAUv2 *inst, uint32_t *outCount, uint32_t *outHash) {
    *outCount = 0;
    *outHash = 2166136261u;
    if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_ids) return;
    uint32_t count = g_callbacks->param_ids(inst->rustCtx, NULL, 0);
    uint32_t *ids = count ? (uint32_t *)malloc(count * sizeof(uint32_t)) : NULL;
    if (count && !ids) {
        *outCount = UINT32_MAX; // unknown shape: callers treat it as changed
        return;
    }
    uint32_t actual = ids ? g_callbacks->param_ids(inst->rustCtx, ids, count) : 0;
    if (actual > count) actual = count;
    uint32_t h = 2166136261u;
    for (uint32_t i = 0; i < actual; i++) {
        for (int b = 0; b < 4; b++) {
            h ^= (ids[i] >> (8 * b)) & 0xFFu;
            h *= 16777619u;
        }
    }
    free(ids);
    *outCount = actual;
    *outHash = h;
}

/* A presentation change that keeps the parameter list (same IDs, same
 * order) is a metadata edit: names, units, groups, value strings. Hosts
 * rebuild their whole parameter UI on ParameterList, so fire it only when
 * the list itself changed, and the per-parameter properties otherwise. */
static void au_v2_sink_param_presentation_changed(void *ud) {
    MooseAUv2 *inst = (MooseAUv2 *)ud;
    if (!inst || au_v2_is_closing(inst)) return;
    uint32_t count, hash;
    param_list_shape(inst, &count, &hash);
    if (count == UINT32_MAX || count != inst->paramListCount || hash != inst->paramListHash) {
        inst->paramListCount = count;
        inst->paramListHash = hash;
        notify_property_change_both(inst, kAudioUnitProperty_ParameterList);
        notify_property_change_both(inst, kAudioUnitProperty_ParameterInfo);
        return;
    }
    notify_property_change_both(inst, kAudioUnitProperty_ParameterInfo);
    notify_property_change_both(inst, kAudioUnitProperty_ParameterClumpName);
    notify_property_change_both(inst, kAudioUnitProperty_ParameterValueStrings);
}

/* Whether the host should hand this plugin MIDI input. Gated on the
 * `accepts_midi_in` capability (category default, overridable via
 * `midi_input` in moose.toml), not the component type - so an `aumu`
 * instrument and an `aumf` MusicEffect both get the
 * `MusicDeviceMIDIEvent` handler, while a plain `aufx` effect doesn't. */
static int accepts_midi_input(void) {
    return g_descriptor && g_descriptor->accepts_midi_in;
}

/* kAudioUnitProperty_SupportsMPE: the plugin takes MIDI 2.0 input. */
static bool au_supports_mpe(void) {
    return accepts_midi_input() && g_descriptor->midi2_input;
}

// ---------------------------------------------------------------------------
// Factory presets
// ---------------------------------------------------------------------------

// Build (once) the AUPreset table the factory-presets property serves.
// Returns the entry count; 0 means the plugin ships no factory presets
// and callers report kAudioUnitProperty_FactoryPresets as invalid.
static uint32_t ensure_factory_presets(MooseAUv2 *inst) {
    if (inst->factoryPresets) return inst->factoryPresetCount;
    if (!g_callbacks || !inst->rustCtx || !g_callbacks->factory_preset_count)
        return 0;
    uint32_t n = g_callbacks->factory_preset_count(inst->rustCtx);
    if (n == 0) return 0;
    AUPreset *table = (AUPreset *)calloc(n, sizeof(AUPreset));
    if (!table) return 0;
    for (uint32_t i = 0; i < n; i++) {
        const char *name = g_callbacks->factory_preset_name(inst->rustCtx, i);
        table[i].presetNumber = (SInt32)i;
        table[i].presetName = CFStringCreateWithCString(
            NULL, name ? name : "Preset", kCFStringEncodingUTF8);
    }
    inst->factoryPresets = table;
    inst->factoryPresetCount = n;
    return n;
}

// ---------------------------------------------------------------------------
// Open / Close
// ---------------------------------------------------------------------------

static OSStatus au_v2_open(void *self_, AudioComponentInstance instance) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    inst->componentInstance = instance;
    inst->listenerLock = OS_UNFAIR_LOCK_INIT;
    inst->contextNameLock = OS_UNFAIR_LOCK_INIT;
    inst->controlThreadId = au_current_tid();
    inst->renderNotifyLock = OS_UNFAIR_LOCK_INIT;

    if (!g_callbacks || g_callbacks->abi_version != MOOSE_AU_ABI_VERSION)
        return kAudioUnitErr_FailedInitialization;
    MooseAuHostSink sink;
    memset(&sink, 0, sizeof(sink));
    sink.size = (uint32_t)sizeof(MooseAuHostSink);
    sink.user_data = inst;
    sink.release_user_data = au_v2_sink_release;
    sink.begin_edit = au_v2_sink_begin_edit;
    sink.set_param = au_v2_sink_set_param;
    sink.end_edit = au_v2_sink_end_edit;
    sink.latency_changed = au_v2_sink_latency_changed;
    sink.tail_changed = au_v2_sink_tail_changed;
    sink.param_values_changed = au_v2_sink_param_values_changed;
    sink.param_presentation_changed = au_v2_sink_param_presentation_changed;
    sink.state_changed = au_v2_sink_state_changed;
    sink.audio_ports_changed = au_v2_sink_audio_ports_changed;

    if (!g_callbacks->create_with_sink) {
        return kAudioUnitErr_FailedInitialization;
    }
    // Ownership transfers at the call, even if creation fails. Rust
    // releases this reference after its last in-flight callback returns.
    retain_instance(inst);
    inst->rustCtx = g_callbacks->create_with_sink(&sink);
    if (!inst->rustCtx) return kAudioUnitErr_FailedInitialization;
    param_list_shape(inst, &inst->paramListCount, &inst->paramListHash);

    inst->sampleRate = 44100.0;
    inst->maxFramesPerSlice = 1024;

    if (g_descriptor->num_outputs > 0)
        build_asbd(&inst->outputFormat, inst->sampleRate, g_descriptor->num_outputs);
    if (g_descriptor->num_inputs > 0)
        build_asbd(&inst->inputFormat, inst->sampleRate, g_descriptor->num_inputs);
    if (g_descriptor->num_inputs > 0 && g_descriptor->sidechain_in_channels > 0)
        build_asbd(&inst->sidechainFormat, inst->sampleRate,
                   g_descriptor->sidechain_in_channels);

    // Default preset. presetNumber = -1 is Apple's "no factory preset
    // selected, this is a user / default state" sentinel. The name is
    // CFRetained here and released in au_v2_close.
    inst->currentPreset.presetNumber = -1;
    inst->currentPreset.presetName = CFSTR("Untitled");
    CFRetain(inst->currentPreset.presetName);

    return noErr;
}

static OSStatus au_v2_close(void *self_) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (__atomic_exchange_n(&inst->closing, true, __ATOMIC_ACQ_REL)) return noErr;

    os_unfair_lock_lock(&inst->listenerLock);
    inst->listenerCount = 0;
    os_unfair_lock_unlock(&inst->listenerLock);

    if (inst->rustCtx && g_callbacks) {
        if (inst->initialized && g_callbacks->set_active) {
            g_callbacks->set_active(inst->rustCtx, 0);
            inst->initialized = false;
        }
        // Reentrant destroy closes the queue immediately but can defer Rust
        // teardown, including release_user_data, until the drain unwinds.
        g_callbacks->destroy(inst->rustCtx);
        inst->rustCtx = NULL;
    }
    release_instance(inst);
    return noErr;
}

// ---------------------------------------------------------------------------
// Initialize / Uninitialize / Reset
// ---------------------------------------------------------------------------

static OSStatus au_v2_initialize(void *self_) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    // AUBase parity: a second Initialize is a no-op. Reallocating here
    // would free buffers a concurrent render is still using.
    if (inst->initialized) return noErr;

    if (inst->midiOutputEventListBlock &&
        inst->hostMIDIProtocol != kMIDIProtocol_1_0 &&
        inst->hostMIDIProtocol != kMIDIProtocol_2_0)
        return kAudioUnitErr_FormatNotSupported;

    // Reject a channel pairing the host assembled from independently-set
    // scopes that isn't one of the declared layouts (audio-less plugins
    // keep num_inputs == 0, matching the single (0, num_outputs) layout).
    uint32_t numOut = inst->outputFormat.mChannelsPerFrame;
    uint32_t numIn = g_descriptor->num_inputs > 0 ? inst->inputFormat.mChannelsPerFrame : 0;
    if (!layout_pair_supported(numIn, numOut))
        return kAudioUnitErr_FormatNotSupported;

    // Reject mismatched bus sample rates (effects do not resample) and verify
    // every active bus carries a supported native Float32 layout.
    double rate = g_descriptor->num_outputs > 0
        ? inst->outputFormat.mSampleRate
        : (g_descriptor->num_inputs > 0 ? inst->inputFormat.mSampleRate : inst->sampleRate);
    if (!(rate > 0.0) || !isfinite(rate))
        return kAudioUnitErr_FormatNotSupported;
    if (g_descriptor->num_outputs > 0 &&
        !asbd_is_native_f32_noninterleaved(&inst->outputFormat))
        return kAudioUnitErr_FormatNotSupported;
    if (g_descriptor->num_inputs > 0 &&
        (!asbd_is_native_f32_noninterleaved(&inst->inputFormat) ||
         inst->inputFormat.mSampleRate != rate))
        return kAudioUnitErr_FormatNotSupported;
    if (g_descriptor->num_inputs > 0 && g_descriptor->sidechain_in_channels > 0) {
        if (!asbd_is_native_f32_noninterleaved(&inst->sidechainFormat))
            return kAudioUnitErr_FormatNotSupported;
        const bool sidechainConnected =
            inst->sidechainInputCallback != NULL || inst->sidechainSourceUnit != NULL;
        if (sidechainConnected) {
            if (inst->sidechainFormat.mSampleRate != rate)
                return kAudioUnitErr_FormatNotSupported;
        } else {
            inst->sidechainFormat.mSampleRate = rate;
        }
    }
    inst->sampleRate = rate;

    if (g_callbacks && inst->rustCtx) {
        if (!moose_au_reset_checked(inst->rustCtx, inst->sampleRate, inst->maxFramesPerSlice))
            return kAudioUnitErr_FailedInitialization;
    }

    // Allocate internal buffers for the negotiated channel count (a
    // multi-layout plugin may run at any declared width, not just the
    // first layout's num_outputs). Main input and output share buffers
    // [0, base): that overlap is intended in-place aliasing the Rust
    // bridge snapshots. The sidechain, though, must NOT overlap the
    // output region - with numOut > numIn (a mono-in/stereo-out plugin) a
    // sidechain staged right after the main input would land on an output
    // buffer and get clobbered mid-block. Stage it past BOTH directions,
    // at [base, base + scCh), and size the allocation to match.
    uint32_t base = numIn > numOut ? numIn : numOut;
    uint32_t scCh = g_descriptor->num_inputs > 0 ? g_descriptor->sidechain_in_channels : 0;
    uint32_t numBuf = base + scCh;
    if (numBuf > 32) numBuf = 32;
    // Render reads these two to bound every buffer access.
    inst->outputBufferSize = 0;
    inst->outputBufferChannels = 0;
    // calloc(0) may return NULL; keep a 1-frame minimum so a buffer is
    // always present for the channels we report as allocated.
    size_t frames = inst->maxFramesPerSlice > 0 ? inst->maxFramesPerSlice : 1;
    for (uint32_t c = 0; c < numBuf; c++) {
        free(inst->outputBuffers[c]);
        inst->outputBuffers[c] = (float *)calloc(frames, sizeof(float));
        if (!inst->outputBuffers[c]) {
            for (uint32_t j = 0; j < 32; j++) {
                free(inst->outputBuffers[j]);
                inst->outputBuffers[j] = NULL;
            }
            return kAudio_MemFullError;
        }
    }
    inst->outputBufferSize = inst->maxFramesPerSlice;
    inst->outputBufferChannels = numBuf;
    au_v2_clear_render_staging(inst);
    __atomic_store_n(&inst->lastRenderError, noErr, __ATOMIC_RELAXED);

    if (g_callbacks && g_callbacks->set_active && inst->rustCtx)
        g_callbacks->set_active(inst->rustCtx, 1);
    inst->initialized = true;
    return noErr;
}

static OSStatus au_v2_uninitialize(void *self_) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    const bool wasInitialized = inst->initialized;
    inst->initialized = false;
    inst->inputFormatSet = false;
    inst->outputFormatSet = false;
    inst->sidechainFormatSet = false;
    __atomic_store_n(&inst->audioThreadId, 0, __ATOMIC_RELAXED);
    if (wasInitialized && g_callbacks && g_callbacks->set_active && inst->rustCtx)
        g_callbacks->set_active(inst->rustCtx, 0);
    return noErr;
}

/* Audio thread only: drop staged MIDI / automation and the ring entries
 * reserved before `watermark` (the write index when the reset happened).
 * Entries reserved later arrived after the reset and stay queued. Stops at
 * the first reserved-but-unpublished slot: the read index must never pass a
 * slot a producer is still writing. */
static void au_v2_drain_for_reset(MooseAUv2 *inst, uint32_t watermark) {
    au_v2_clear_render_staging(inst);
    uint32_t r = __atomic_load_n(&inst->midiAsyncRead, __ATOMIC_RELAXED);
    // A watermark the reader already passed (a drain already ran past it)
    // leaves nothing to drop.
    if (watermark - r > AU_MIDI_ASYNC_CAP) return;
    while (r != watermark &&
           __atomic_load_n(&inst->midiAsyncSeq[r & AU_MIDI_ASYNC_MASK], __ATOMIC_ACQUIRE) == r + 1u)
        r++;
    __atomic_store_n(&inst->midiAsyncRead, r, __ATOMIC_RELEASE);
}

/* Audio thread only. Apply an off-thread AudioUnitReset before this entry
 * point stages anything, so `Reset -> ScheduleParameters / MIDIEvent ->
 * Render` keeps the downbeat events the host queued after the reset. */
static void au_v2_take_pending_reset(MooseAUv2 *inst) {
    if (__atomic_exchange_n(&inst->resetPending, 0u, __ATOMIC_ACQ_REL))
        au_v2_drain_for_reset(inst, __atomic_load_n(&inst->resetWatermark, __ATOMIC_RELAXED));
}

static int au_on_audio_thread(const MooseAUv2 *inst);

static OSStatus au_v2_reset(void *self_, AudioUnitScope scope, AudioUnitElement elem) {
    (void)scope; (void)elem;
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (g_callbacks && inst->rustCtx) {
        if (!moose_au_reset_checked(inst->rustCtx, inst->sampleRate, inst->maxFramesPerSlice))
            return kAudioUnitErr_FailedInitialization;
    }
    // The staging buffers and the ring's read side belong to the render
    // thread. On that thread, drain now; anywhere else, hand the drain to
    // the next render block instead of racing the consumer.
    uint32_t watermark = __atomic_load_n(&inst->midiAsyncWrite, __ATOMIC_ACQUIRE);
    if (au_on_audio_thread(inst)) {
        __atomic_store_n(&inst->resetPending, 0u, __ATOMIC_RELAXED);
        au_v2_drain_for_reset(inst, watermark);
    } else {
        // The flag's release publishes the watermark to the acquiring drain.
        __atomic_store_n(&inst->resetWatermark, watermark, __ATOMIC_RELAXED);
        __atomic_store_n(&inst->resetPending, 1u, __ATOMIC_RELEASE);
    }
    return noErr;
}

// ---------------------------------------------------------------------------
// GetPropertyInfo / GetProperty / SetProperty
// ---------------------------------------------------------------------------

// Count parameters that declare a default MIDI-learn binding; sizes the
// kAudioUnitProperty_AllParameterMIDIMappings array using this instance's
// live parameter catalog.
static uint32_t count_midi_mapped_params(MooseAUv2 *inst) {
    if (!g_callbacks || !inst || !inst->rustCtx || !g_callbacks->param_ids ||
        !g_callbacks->param_info_by_id)
        return 0;
    uint32_t count = g_callbacks->param_ids(inst->rustCtx, NULL, 0);
    if (count == 0) return 0;
    uint32_t *ids = (uint32_t *)malloc(count * sizeof(uint32_t));
    if (!ids) return 0;
    uint32_t actual = g_callbacks->param_ids(inst->rustCtx, ids, count);
    if (actual > count) actual = count;
    uint32_t n = 0;
    AuParamInfoOut pi;
    for (uint32_t i = 0; i < actual; i++) {
        if (g_callbacks->param_info_by_id(inst->rustCtx, ids[i], &pi) &&
            pi.midi_status != 0)
            n++;
    }
    free(ids);
    return n;
}

/* BypassEffect exists when the plugin declares an IS_BYPASS param, or when
 * the shim can pass input through itself (any plugin with a main input).
 * An instrument without a bypass param has nothing to bypass to. */
static bool bypass_supported(void) {
    return g_descriptor->bypass_param_id != UINT32_MAX || g_descriptor->num_inputs > 0;
}

/* Default AudioChannelLayout tag for `ch` channels. */
static UInt32 au_default_layout_tag(UInt32 ch) {
    if (ch == 1) return kAudioChannelLayoutTag_Mono;
    if (ch == 2) return kAudioChannelLayoutTag_Stereo;
    return kAudioChannelLayoutTag_DiscreteInOrder | ch;
}

/* The main bus (element 0) of `scope` for the channel-layout properties:
 * its live channel count and stored layout tag slot. */
static OSStatus au_layout_bus(MooseAUv2 *inst, AudioUnitScope scope, AudioUnitElement elem,
                              UInt32 *outChannels, UInt32 **outTag) {
    if (scope == kAudioUnitScope_Input) {
        if (g_descriptor->num_inputs == 0 || elem != 0) return kAudioUnitErr_InvalidElement;
        *outChannels = inst->inputFormat.mChannelsPerFrame;
        *outTag = &inst->inputLayoutTag;
    } else if (scope == kAudioUnitScope_Output) {
        if (g_descriptor->num_outputs == 0 || elem != 0) return kAudioUnitErr_InvalidElement;
        *outChannels = inst->outputFormat.mChannelsPerFrame;
        *outTag = &inst->outputLayoutTag;
    } else {
        return kAudioUnitErr_InvalidScope;
    }
    return noErr;
}

/* Tags offered for `ch` channels: the named default, plus DiscreteInOrder
 * when that differs. Returns the count written to `out` (capacity 2). */
static UInt32 au_layout_tags(UInt32 ch, UInt32 out[2]) {
    UInt32 n = 0;
    out[n++] = au_default_layout_tag(ch);
    if (out[0] != (kAudioChannelLayoutTag_DiscreteInOrder | ch))
        out[n++] = kAudioChannelLayoutTag_DiscreteInOrder | ch;
    return n;
}

static OSStatus au_v2_get_property_info_impl(void *self_, AudioUnitPropertyID prop,
                                         AudioUnitScope scope, AudioUnitElement elem,
                                         UInt32 *outSize, Boolean *outWritable) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    UInt32 size = 0;
    Boolean writable = false;

    switch (prop) {
        case kAudioUnitProperty_StreamFormat:
            // AUBase: stream formats are writable only while uninitialized.
            size = sizeof(AudioStreamBasicDescription); writable = !inst->initialized; break;
        case kAudioUnitProperty_SupportedChannelLayoutTags: {
            UInt32 ch = 0, *tag = NULL, tags[2];
            OSStatus st = au_layout_bus(inst, scope, elem, &ch, &tag);
            if (st != noErr) return st;
            size = au_layout_tags(ch, tags) * sizeof(UInt32);
            break;
        }
        case kAudioUnitProperty_AudioChannelLayout: {
            UInt32 ch = 0, *tag = NULL;
            OSStatus st = au_layout_bus(inst, scope, elem, &ch, &tag);
            if (st != noErr) return st;
            size = (UInt32)offsetof(AudioChannelLayout, mChannelDescriptions); writable = true;
            break;
        }
        case kAudioUnitProperty_SupportsMPE:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(UInt32); break;
#if AU_HAS_RENDER_CONTEXT_OBSERVER
        case kAudioUnitProperty_RenderContextObserver:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(AURenderContextObserver); break;
#endif
        case kAudioUnitProperty_ClassInfoFromDocument:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(CFPropertyListRef); writable = true; break;
        case kAudioUnitProperty_ElementCount:
            size = sizeof(UInt32); break;
        case kAudioUnitProperty_SampleRate:
            size = sizeof(Float64); writable = true; break;
        case kAudioUnitProperty_MaximumFramesPerSlice:
            size = sizeof(UInt32); writable = true; break;
        case kAudioUnitProperty_OfflineRender:
            size = sizeof(UInt32); writable = true; break;
        case kAudioUnitProperty_ContextName:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(CFStringRef); writable = true; break;
        case kAudioUnitProperty_ParameterList:
            if (scope == kAudioUnitScope_Global) {
                uint32_t count = (g_callbacks && inst->rustCtx && g_callbacks->param_ids)
                    ? g_callbacks->param_ids(inst->rustCtx, NULL, 0)
                    : 0;
                size = count * sizeof(AudioUnitParameterID);
            } else {
                size = 0; // params only on Global scope
            }
            break;
        case kAudioUnitProperty_ParameterInfo:
            size = sizeof(AudioUnitParameterInfo); break;
        // In/out queries through GetProperty, not settable properties.
        case kAudioUnitProperty_ParameterStringFromValue:
            size = sizeof(AudioUnitParameterStringFromValue); writable = false; break;
        case kAudioUnitProperty_ParameterValueFromString:
            size = sizeof(AudioUnitParameterValueFromString); writable = false; break;
        case kAudioUnitProperty_ParameterValueStrings:
            size = sizeof(CFArrayRef); writable = false; break;
        case kAudioUnitProperty_ParameterClumpName:
            size = sizeof(AudioUnitParameterNameInfo); writable = false; break;
        case kAudioUnitProperty_SetRenderCallback:
            if (scope == kAudioUnitScope_Input) { size = sizeof(AURenderCallbackStruct); writable = true; }
            else return kAudioUnitErr_InvalidScope;
            break;
        case kAudioUnitProperty_MakeConnection:
            if (scope == kAudioUnitScope_Input) { size = sizeof(AudioUnitConnection); writable = true; }
            else return kAudioUnitErr_InvalidScope;
            break;
        case kAudioUnitProperty_ShouldAllocateBuffer:
            size = sizeof(UInt32); writable = true; break;
        case kAudioUnitProperty_HostCallbacks:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(HostCallbackInfo); writable = true; break;
        case kAudioUnitProperty_MIDIOutputCallbackInfo:
            // Advertise a MIDI output port only when the plugin emits
            // MIDI (`emits_midi`; note-effect default, overridable via
            // `midi_output`), so a plain effect shows no phantom port.
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(CFArrayRef); writable = false; break;
        case kAudioUnitProperty_MIDIOutputCallback:
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(AUMIDIOutputCallbackStruct); writable = true; break;
        case kAudioUnitProperty_MIDIOutputEventListCallback:
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            size = sizeof(AUMIDIEventListBlock); writable = true; break;
        case kAudioUnitProperty_AudioUnitMIDIProtocol:
            if (!g_descriptor || !g_descriptor->accepts_midi_in)
                return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            size = sizeof(SInt32); break;
        case kAudioUnitProperty_HostMIDIProtocol:
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            size = sizeof(SInt32); writable = true; break;
        case kAudioUnitProperty_ClassInfo:
            size = sizeof(CFPropertyListRef); writable = true; break;
        case kAudioUnitProperty_PresentPreset:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(AUPreset); writable = true; break;
        case kAudioUnitProperty_FactoryPresets: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            // AUs with no factory presets don't expose the property at
            // all - that's what hosts (and auval) expect.
            if (ensure_factory_presets((MooseAUv2 *)self_) == 0)
                return kAudioUnitErr_InvalidProperty;
            size = sizeof(CFArrayRef); break;
        }
        case kAudioUnitProperty_AllParameterMIDIMappings: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            // Defaults-only: report the declared bindings, nothing to
            // report (and so no property) when none are declared.
            uint32_t n = count_midi_mapped_params(inst);
            if (n == 0) return kAudioUnitErr_InvalidProperty;
            size = n * sizeof(AUParameterMIDIMapping);
            break;
        }
        case kAudioUnitProperty_Latency:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(Float64); break;
        case kAudioUnitProperty_TailTime:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(Float64); break;
        case kAudioUnitProperty_BypassEffect:
            if (!bypass_supported()) return kAudioUnitErr_InvalidProperty;
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(UInt32); writable = true; break;
        case kAudioUnitProperty_LastRenderError:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            size = sizeof(OSStatus); break;
        case kAudioUnitProperty_InPlaceProcessing:
            size = sizeof(UInt32); break;
        case kAudioUnitProperty_SupportedNumChannels: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            UInt32 nCfg = g_descriptor->num_layouts > 0 ? g_descriptor->num_layouts : 1;
            size = nCfg * sizeof(AUChannelInfo); break;
        }
        case kAudioUnitProperty_CocoaUI: {
            if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_InvalidProperty;
            if (!g_callbacks->gui_has_editor(inst->rustCtx)) return kAudioUnitErr_InvalidProperty;
            size = sizeof(AudioUnitCocoaViewInfo); break;
        }
        case 64000: /* kMoosePrivateProperty_RustContext */
        case 64001: /* kMoosePrivateProperty_AuCallbacks */
            size = sizeof(void*); break;
        default:
            return kAudioUnitErr_InvalidProperty;
    }

    if (outSize) *outSize = size;
    if (outWritable) *outWritable = writable;
    return noErr;
}

/* Keep the descriptor's declared musical units for continuous parameters.
 * Indexed/boolean navigation takes precedence for stepped controls. */
static UInt32 au_v2_parameter_unit(const AuParamInfoOut *pi) {
    if (pi->step_count == 1) return kAudioUnitParameterUnit_Boolean;
    if (pi->step_count > 1) return kAudioUnitParameterUnit_Indexed;
    const char *unit = pi->unit;
    if (!strcmp(unit, "Hz")) return kAudioUnitParameterUnit_Hertz;
    if (!strcmp(unit, "dB")) return kAudioUnitParameterUnit_Decibels;
    if (!strcmp(unit, "s")) return kAudioUnitParameterUnit_Seconds;
    if (!strcmp(unit, "ms")) return kAudioUnitParameterUnit_Milliseconds;
    if (!strcmp(unit, "%")) return kAudioUnitParameterUnit_Percent;
    if (!strcmp(unit, "st")) return kAudioUnitParameterUnit_RelativeSemiTones;
    if (!strcmp(unit, "ct")) return kAudioUnitParameterUnit_Cents;
    if (!strcmp(unit, "oct")) return kAudioUnitParameterUnit_Octaves;
    if (!strcmp(unit, "°")) return kAudioUnitParameterUnit_Degrees;
    if (!strcmp(unit, "x")) return kAudioUnitParameterUnit_Rate;
    if (!strcmp(unit, ":1")) return kAudioUnitParameterUnit_Ratio;
    return kAudioUnitParameterUnit_Generic;
}

static OSStatus au_v2_get_property_impl(void *self_, AudioUnitPropertyID prop,
                                    AudioUnitScope scope, AudioUnitElement elem,
                                    void *outData, UInt32 *ioSize) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;

    // AUPlugInDispatch parity: validate against the property's size before
    // touching `outData`, and answer a NULL `outData` with the size only.
    // Every case below may then write its fixed-size value unchecked.
    if (!ioSize) return kAudio_ParamError;
    UInt32 needed = 0;
    Boolean writable = false;
    OSStatus infoStatus = au_v2_get_property_info_impl(self_, prop, scope, elem,
                                                       &needed, &writable);
    if (infoStatus != noErr) return infoStatus;
    if (!outData) {
        *ioSize = needed;
        return noErr;
    }
    if (*ioSize < needed) return kAudioUnitErr_InvalidPropertyValue;

    switch (prop) {
        case kAudioUnitProperty_SupportedChannelLayoutTags: {
            UInt32 ch = 0, *tag = NULL, tags[2];
            OSStatus st = au_layout_bus(inst, scope, elem, &ch, &tag);
            if (st != noErr) return st;
            UInt32 n = au_layout_tags(ch, tags);
            memcpy(outData, tags, n * sizeof(UInt32));
            *ioSize = n * sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_AudioChannelLayout: {
            UInt32 ch = 0, *tag = NULL;
            OSStatus st = au_layout_bus(inst, scope, elem, &ch, &tag);
            if (st != noErr) return st;
            AudioChannelLayout *layout = (AudioChannelLayout *)outData;
            layout->mChannelLayoutTag = *tag ? *tag : au_default_layout_tag(ch);
            layout->mChannelBitmap = 0;
            layout->mNumberChannelDescriptions = 0;
            *ioSize = (UInt32)offsetof(AudioChannelLayout, mChannelDescriptions);
            return noErr;
        }

        case kAudioUnitProperty_SupportsMPE: {
            // MIDI 2.0 input carries per-note pitch bend / controllers, the
            // per-note expression MPE hosts would otherwise spread across
            // channels. A MIDI 1.0 plugin declares no per-note handling.
            *(UInt32 *)outData = au_supports_mpe() ? 1u : 0u;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

#if AU_HAS_RENDER_CONTEXT_OBSERVER
        case kAudioUnitProperty_RenderContextObserver: {
            // Main thread. The block stays owned by the instance until Close;
            // the host copies it if it keeps it.
            if (!inst->renderContextObserver) {
                inst->renderContextObserver = Block_copy(^(const AudioUnitRenderContext *context) {
                    au_v2_render_context_changed(inst, context ? (void *)context->workgroup : NULL);
                });
            }
            *(AURenderContextObserver *)outData = inst->renderContextObserver;
            *ioSize = sizeof(AURenderContextObserver);
            return noErr;
        }
#endif

        case kAudioUnitProperty_ClassInfoFromDocument:
            // Same dictionary as ClassInfo; the document variant only differs on set.
            return au_v2_get_property_impl(self_, kAudioUnitProperty_ClassInfo, scope, elem,
                                           outData, ioSize);

        case kAudioUnitProperty_StreamFormat: {
            if (*ioSize < sizeof(AudioStreamBasicDescription))
                return kAudioUnitErr_InvalidPropertyValue;
            AudioStreamBasicDescription *asbd = (AudioStreamBasicDescription *)outData;
            if (scope == kAudioUnitScope_Output) {
                if (g_descriptor->num_outputs == 0)
                    return kAudioUnitErr_InvalidElement;
                *asbd = inst->outputFormat;
            } else if (scope == kAudioUnitScope_Input) {
                if (g_descriptor->num_inputs == 0)
                    return kAudioUnitErr_InvalidElement;
                if (elem == 1) {
                    if (g_descriptor->sidechain_in_channels == 0)
                        return kAudioUnitErr_InvalidElement;
                    *asbd = inst->sidechainFormat;
                } else if (elem == 0) {
                    *asbd = inst->inputFormat;
                } else {
                    return kAudioUnitErr_InvalidElement;
                }
            } else {
                return kAudioUnitErr_InvalidScope;
            }
            *ioSize = sizeof(AudioStreamBasicDescription);
            return noErr;
        }

        case kAudioUnitProperty_ElementCount: {
            UInt32 *count = (UInt32 *)outData;
            if (scope == kAudioUnitScope_Input)
                // One element for the main input, a second for the
                // sidechain when the plugin declares one.
                *count = (g_descriptor->num_inputs > 0)
                    ? (g_descriptor->sidechain_in_channels > 0 ? 2 : 1) : 0;
            else if (scope == kAudioUnitScope_Output)
                *count = (g_descriptor->num_outputs > 0) ? 1 : 0;
            else if (scope == kAudioUnitScope_Global)
                *count = 1;
            else return kAudioUnitErr_InvalidScope;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_SampleRate: {
            *(Float64 *)outData = inst->sampleRate;
            *ioSize = sizeof(Float64);
            return noErr;
        }

        case kAudioUnitProperty_MaximumFramesPerSlice: {
            *(UInt32 *)outData = inst->maxFramesPerSlice;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_OfflineRender: {
            *(UInt32 *)outData = inst->offlineRender;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_ContextName: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(CFStringRef))
                return kAudioUnitErr_InvalidPropertyValue;
            os_unfair_lock_lock(&inst->contextNameLock);
            *(CFStringRef *)outData = inst->contextName
                ? (CFStringRef)CFRetain(inst->contextName)
                : NULL;
            os_unfair_lock_unlock(&inst->contextNameLock);
            *ioSize = sizeof(CFStringRef);
            return noErr;
        }

        case kAudioUnitProperty_ParameterList: {
            if (scope != kAudioUnitScope_Global) {
                // Return empty list for non-global scopes
                *ioSize = 0;
                return noErr;
            }
            if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_ids)
                return kAudioUnitErr_Uninitialized;
            uint32_t count = g_callbacks->param_ids(inst->rustCtx, NULL, 0);
            UInt32 needed = count * sizeof(AudioUnitParameterID);
            if (*ioSize < needed) return kAudioUnitErr_InvalidPropertyValue;
            AudioUnitParameterID *ids = (AudioUnitParameterID *)outData;
            uint32_t cap = *ioSize / sizeof(AudioUnitParameterID);
            uint32_t actual = g_callbacks->param_ids(inst->rustCtx, ids, cap);
            if (actual > cap) actual = cap;
            *ioSize = actual * sizeof(AudioUnitParameterID);
            return noErr;
        }

        case kAudioUnitProperty_ParameterInfo: {
            if (*ioSize < sizeof(AudioUnitParameterInfo))
                return kAudioUnitErr_InvalidPropertyValue;
            if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_info_by_id)
                return kAudioUnitErr_Uninitialized;
            AudioUnitParameterInfo *info = (AudioUnitParameterInfo *)outData;
            memset(info, 0, sizeof(*info));
            AuParamInfoOut pi;
            if (g_callbacks->param_info_by_id(inst->rustCtx, elem, &pi)) {
                strlcpy(info->name, pi.name, sizeof(info->name));
                info->cfNameString = CFStringCreateWithCString(NULL, pi.name,
                                        kCFStringEncodingUTF8);
                info->unit = au_v2_parameter_unit(&pi);
                info->minValue = (AudioUnitParameterValue)pi.min;
                info->maxValue = (AudioUnitParameterValue)pi.max;
                info->defaultValue = (AudioUnitParameterValue)pi.default_value;
                info->flags = kAudioUnitParameterFlag_IsReadable |
                              kAudioUnitParameterFlag_HasCFNameString |
                              kAudioUnitParameterFlag_CFNameRelease |
                              kAudioUnitParameterFlag_ValuesHaveStrings;
                if (!(pi.flags & AU_PARAM_FLAG_READ_ONLY))
                    info->flags |= kAudioUnitParameterFlag_IsWritable;
                if (pi.flags & AU_PARAM_FLAG_HIDDEN)
                    info->flags |= kAudioUnitParameterFlag_ExpertMode;
                if (pi.flags & AU_PARAM_FLAG_CAN_RAMP)
                    info->flags |= kAudioUnitParameterFlag_CanRamp |
                                   kAudioUnitParameterFlag_IsHighResolution;
                if (pi.clump_id != 0) {
                    info->clumpID = pi.clump_id;
                    info->flags |= kAudioUnitParameterFlag_HasClump;
                }
                *ioSize = sizeof(AudioUnitParameterInfo);
                return noErr;
            }
            return kAudioUnitErr_InvalidParameter;
        }

        case kAudioUnitProperty_ParameterStringFromValue: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(AudioUnitParameterStringFromValue))
                return kAudioUnitErr_InvalidPropertyValue;
            if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
            AudioUnitParameterStringFromValue *sfv =
                (AudioUnitParameterStringFromValue *)outData;
            /* A NULL inValue means "format the parameter's current
             * value" per AudioUnitProperties.h. */
            double value = sfv->inValue
                ? (double)*sfv->inValue
                : g_callbacks->param_get_value(inst->rustCtx, sfv->inParamID);
            char buf[128];
            uint32_t len = g_callbacks->param_format_value(
                inst->rustCtx, sfv->inParamID, value, buf, sizeof(buf));
            if (len == 0) return kAudioUnitErr_InvalidParameter;
            /* Ownership transfers to the caller per the property's
             * Copy rule. Creation can fail (invalid UTF-8); noErr with
             * a NULL outString would hand the host a string it can't
             * use but believes exists. */
            CFStringRef str = CFStringCreateWithCString(NULL, buf,
                                                        kCFStringEncodingUTF8);
            if (!str) return kAudioUnitErr_InvalidParameter;
            sfv->outString = str;
            *ioSize = sizeof(AudioUnitParameterStringFromValue);
            return noErr;
        }

        case kAudioUnitProperty_ParameterValueFromString: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(AudioUnitParameterValueFromString))
                return kAudioUnitErr_InvalidPropertyValue;
            if (!g_callbacks || !g_callbacks->param_parse_value || !inst->rustCtx)
                return kAudioUnitErr_Uninitialized;
            AudioUnitParameterValueFromString *vfs =
                (AudioUnitParameterValueFromString *)outData;
            if (!vfs->inString) return kAudioUnitErr_InvalidParameter;
            /* AU hands us a CFString; the Rust parser wants UTF-8. A
             * plain-numeric or enum-name entry fits well under 256. */
            char buf[256];
            if (!CFStringGetCString(vfs->inString, buf, sizeof(buf),
                                    kCFStringEncodingUTF8))
                return kAudioUnitErr_InvalidParameter;
            double plain = 0.0;
            if (!g_callbacks->param_parse_value(inst->rustCtx, vfs->inParamID,
                                                buf, &plain))
                return kAudioUnitErr_InvalidParameter;
            /* AU parameter values are plain (Float32) in the param's
             * own range - no normalize step. */
            vfs->outValue = (AudioUnitParameterValue)plain;
            *ioSize = sizeof(AudioUnitParameterValueFromString);
            return noErr;
        }

        case kAudioUnitProperty_ParameterValueStrings: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_info_by_id)
                return kAudioUnitErr_Uninitialized;
            /* `elem` is the AudioUnitParameterID. Only indexed params
             * (step_count > 0) have a value-name list; a host reads this
             * to build the enum's menu. Names come from the plugin's own
             * format_value, so an enum shows "Sine"/"Square". */
            AuParamInfoOut pi;
            if (!g_callbacks->param_info_by_id(inst->rustCtx, elem, &pi))
                return kAudioUnitErr_InvalidProperty;
            /* This optional list must not allocate billions of strings for
             * a wide integer range. Hosts can still format individual values. */
            if (pi.step_count == 0 || pi.step_count > 1024)
                return kAudioUnitErr_InvalidProperty;
            if (*ioSize < sizeof(CFArrayRef)) return kAudioUnitErr_InvalidPropertyValue;
            /* step_count is values-1, so there are step_count + 1 values. */
            CFMutableArrayRef arr = CFArrayCreateMutable(NULL, pi.step_count + 1,
                                                         &kCFTypeArrayCallBacks);
            if (!arr) return kAudioUnitErr_InvalidParameter;
            for (uint32_t i = 0; i <= pi.step_count; i++) {
                char buf[128];
                uint32_t len = g_callbacks->param_format_value(
                    inst->rustCtx, elem, pi.min + (pi.max - pi.min) *
                    ((double)i / (double)pi.step_count), buf, sizeof(buf));
                CFStringRef s = CFStringCreateWithCString(
                    NULL, len > 0 ? buf : "", kCFStringEncodingUTF8);
                if (s) { CFArrayAppendValue(arr, s); CFRelease(s); }
            }
            /* Ownership transfers to the caller per the property's Copy rule. */
            *(CFArrayRef *)outData = arr;
            *ioSize = sizeof(CFArrayRef);
            return noErr;
        }

        case kAudioUnitProperty_ParameterClumpName: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(AudioUnitParameterNameInfo))
                return kAudioUnitErr_InvalidPropertyValue;
            if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_clump_name)
                return kAudioUnitErr_Uninitialized;
            AudioUnitParameterNameInfo *cn = (AudioUnitParameterNameInfo *)outData;
            char buf[128];
            uint32_t len = g_callbacks->param_clump_name(
                inst->rustCtx, (uint32_t)cn->inID, buf, sizeof(buf));
            if (len == 0) return kAudioUnitErr_InvalidPropertyValue;
            cn->outName = CFStringCreateWithCString(NULL, buf, kCFStringEncodingUTF8);
            if (!cn->outName) return kAudioUnitErr_InvalidParameter;
            *ioSize = sizeof(AudioUnitParameterNameInfo);
            return noErr;
        }

        case kAudioUnitProperty_ShouldAllocateBuffer: {
            *(UInt32 *)outData = 1; // AU allocates its own buffers
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_Latency: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            // Report the plugin's latency in seconds (samples / rate)
            // so the host's delay compensation aligns the track. The
            // Rust callback reads a cache refreshed each block, so this
            // main-thread query never takes the plugin lock. Staticlib
            // and shim are one binary, so `latency_samples` is always
            // present (no cross-binary version gate needed here).
            double secs = 0.0;
            if (g_callbacks && g_callbacks->latency_samples && inst->rustCtx &&
                inst->sampleRate > 0.0)
                secs = g_callbacks->latency_samples(inst->rustCtx) / inst->sampleRate;
            *(Float64 *)outData = secs;
            *ioSize = sizeof(Float64);
            return noErr;
        }

        case kAudioUnitProperty_TailTime: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            double secs = 0.0;
            if (g_callbacks && g_callbacks->tail_samples && inst->rustCtx &&
                inst->sampleRate > 0.0) {
                UInt32 tail = g_callbacks->tail_samples(inst->rustCtx);
                // AU has no infinite-tail marker: UINT32_MAX samples would make
                // hosts (Logic) render ~25 h of tail on bounce. Report a bound.
                // ponytail: fixed 10 s, make it a descriptor field if a plugin needs longer.
                secs = tail == UINT32_MAX ? 10.0 : (double)tail / inst->sampleRate;
            }
            *(Float64 *)outData = secs;
            *ioSize = sizeof(Float64);
            return noErr;
        }

        case kAudioUnitProperty_BypassEffect: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            UInt32 bypassed = __atomic_load_n(&inst->shimBypass, __ATOMIC_RELAXED);
            if (g_descriptor->bypass_param_id != UINT32_MAX) {
                if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
                /* IS_BYPASS-flagged param: 0 = inactive, 1 = bypassed.
                 * Plain value is 0/1 for BoolParam (the common case). */
                double v = g_callbacks->param_get_value(
                    inst->rustCtx, g_descriptor->bypass_param_id);
                bypassed = (v >= 0.5) ? 1 : 0;
            }
            *(UInt32 *)outData = bypassed;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_LastRenderError: {
            // AUBase parity: report the last failing render, then clear it.
            *(OSStatus *)outData = __atomic_exchange_n(&inst->lastRenderError, noErr,
                                                       __ATOMIC_RELAXED);
            *ioSize = sizeof(OSStatus);
            return noErr;
        }

        case kAudioUnitProperty_MIDIOutputCallbackInfo: {
            /* Hosts that read this expect one name per logical MIDI output;
             * `midiOutNum` on the callback carries the matching index. */
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(CFArrayRef))
                return kAudioUnitErr_InvalidPropertyValue;
            uint32_t count = g_descriptor && g_descriptor->midi_output_ports
                                 ? g_descriptor->midi_output_ports : 1;
            CFMutableArrayRef arr = CFArrayCreateMutable(
                kCFAllocatorDefault, count, &kCFTypeArrayCallBacks);
            if (!arr) return kAudioUnitErr_FailedInitialization;
            for (uint32_t i = 0; i < count; i++) {
                CFStringRef name = CFStringCreateWithFormat(
                    kCFAllocatorDefault, NULL, CFSTR("Moose MIDI Out %u"), i + 1);
                if (!name) {
                    CFRelease(arr);
                    return kAudioUnitErr_FailedInitialization;
                }
                CFArrayAppendValue(arr, name);
                CFRelease(name);
            }
            *(CFArrayRef *)outData = arr;
            *ioSize = sizeof(CFArrayRef);
            return noErr;
        }

        case kAudioUnitProperty_MIDIOutputCallback: {
            /* Hosts typically only set this property; AU validators
             * sometimes read it back. Return what we have stored. */
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(AUMIDIOutputCallbackStruct))
                return kAudioUnitErr_InvalidPropertyValue;
            AUMIDIOutputCallbackStruct *cb = (AUMIDIOutputCallbackStruct *)outData;
            cb->midiOutputCallback = inst->midiOutputCallback;
            cb->userData = inst->midiOutputUserData;
            *ioSize = sizeof(AUMIDIOutputCallbackStruct);
            return noErr;
        }

        case kAudioUnitProperty_AudioUnitMIDIProtocol: {
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(SInt32))
                return kAudioUnitErr_InvalidPropertyValue;
            *(SInt32 *)outData = g_descriptor->midi2_input
                ? kMIDIProtocol_2_0 : kMIDIProtocol_1_0;
            *ioSize = sizeof(SInt32);
            return noErr;
        }

        case kAudioUnitProperty_HostMIDIProtocol: {
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(SInt32))
                return kAudioUnitErr_InvalidPropertyValue;
            *(SInt32 *)outData = inst->hostMIDIProtocol;
            *ioSize = sizeof(SInt32);
            return noErr;
        }

        case kAudioUnitProperty_InPlaceProcessing: {
            // Only effects (with inputs) support in-place processing
            *(UInt32 *)outData = (g_descriptor->num_inputs > 0) ? 1 : 0;
            *ioSize = sizeof(UInt32);
            return noErr;
        }

        case kAudioUnitProperty_SupportedNumChannels: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            UInt32 nCfg = g_descriptor->num_layouts > 0 ? g_descriptor->num_layouts : 1;
            if (*ioSize < nCfg * sizeof(AUChannelInfo))
                return kAudioUnitErr_InvalidPropertyValue;
            AUChannelInfo *info = (AUChannelInfo *)outData;
            if (g_descriptor->num_layouts > 0) {
                // One AUChannelInfo per bus_layouts() entry, so the host
                // can pick any declared (in, out) config.
                for (UInt32 i = 0; i < nCfg; i++) {
                    info[i].inChannels = g_descriptor->layout_in_channels[i];
                    info[i].outChannels = g_descriptor->layout_out_channels[i];
                }
            } else {
                info[0].inChannels = (SInt16)g_descriptor->num_inputs;
                info[0].outChannels = (SInt16)g_descriptor->num_outputs;
            }
            *ioSize = nCfg * sizeof(AUChannelInfo);
            return noErr;
        }

        case kAudioUnitProperty_CocoaUI: {
            if (*ioSize < sizeof(AudioUnitCocoaViewInfo))
                return kAudioUnitErr_InvalidPropertyValue;

            AudioUnitCocoaViewInfo *viewInfo = (AudioUnitCocoaViewInfo *)outData;

            // Get our .component bundle URL via the AudioUnit's component
            AudioComponent comp = AudioComponentInstanceGetComponent(inst->componentInstance);
            CFStringRef bundleID = NULL;
            AudioComponentCopyName(comp, &bundleID);

            // Use dladdr to find our bundle path
            Dl_info dlInfo;
            if (dladdr((void*)au_v2_get_property_impl, &dlInfo)) {
                // Walk up from the binary path to the .component bundle
                char path[2048];
                snprintf(path, sizeof(path), "%s", dlInfo.dli_fname ? dlInfo.dli_fname : "");
                // Go up 3 levels: MacOS → Contents → *.component
                for (int i = 0; i < 3; i++) {
                    char *last = strrchr(path, '/');
                    if (last) *last = 0;
                }
                CFStringRef pathStr = CFStringCreateWithCString(NULL, path, kCFStringEncodingUTF8);
                viewInfo->mCocoaAUViewBundleLocation = CFURLCreateWithFileSystemPath(
                    NULL, pathStr, kCFURLPOSIXPathStyle, true);
                CFRelease(pathStr);
            }
            if (bundleID) CFRelease(bundleID);

            // The Cocoa view factory class is defined in
            // `au_v2_view.m` and registered with the ObjC runtime
            // automatically when the dylib loads (via the compiler's
            // `__objc_classlist`). `moose_au_view_factory_class_name`
            // returns this dylib's unique class name - see au_v2_view.m
            // for why each plugin needs its own.
            extern const char *moose_au_view_factory_class_name(void);
            viewInfo->mCocoaAUViewClass[0] = CFStringCreateWithCString(
                NULL, moose_au_view_factory_class_name(), kCFStringEncodingUTF8);

            *ioSize = sizeof(AudioUnitCocoaViewInfo);
            return noErr;
        }

        case 64000: { /* kMoosePrivateProperty_RustContext */
            *(void **)outData = inst->rustCtx;
            *ioSize = sizeof(void*);
            return noErr;
        }

        case 64001: { /* kMoosePrivateProperty_AuCallbacks */
            /* The Cocoa view methods (see au_v2_view.m) read `rustCtx`
             * and the callbacks table through the AU dispatch table
             * rather than touching dylib globals directly. That keeps
             * the view shim source identical across plugins, even
             * though each plugin compiles its own uniquely-named
             * class - every property fetch lands in the dylib that
             * owns the AU instance, which is always the correct one. */
            *(const AuCallbacks **)outData = g_callbacks;
            *ioSize = sizeof(void*);
            return noErr;
        }

        case kAudioUnitProperty_PresentPreset: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (*ioSize < sizeof(AUPreset)) return kAudioUnitErr_InvalidPropertyValue;
            // Hand the caller a struct copy. The host receives ownership
            // of the name reference and is expected to CFRelease it,
            // so we balance with an extra CFRetain here.
            *(AUPreset *)outData = inst->currentPreset;
            if (inst->currentPreset.presetName) {
                CFRetain(inst->currentPreset.presetName);
            }
            *ioSize = sizeof(AUPreset);
            return noErr;
        }

        case kAudioUnitProperty_FactoryPresets: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
            uint32_t n = ensure_factory_presets(inst);
            if (n == 0) return kAudioUnitErr_InvalidProperty;
            if (*ioSize < sizeof(CFArrayRef)) return kAudioUnitErr_InvalidPropertyValue;
            // Borrowed-pointer array (no CF callbacks): the host
            // releases the array, the entries stay ours until Close.
            CFMutableArrayRef arr = CFArrayCreateMutable(NULL, n, NULL);
            if (!arr) return kAudioUnitErr_InvalidProperty;
            for (uint32_t i = 0; i < n; i++) {
                CFArrayAppendValue(arr, &inst->factoryPresets[i]);
            }
            *(CFArrayRef *)outData = arr;
            *ioSize = sizeof(CFArrayRef);
            return noErr;
        }

        case kAudioUnitProperty_AllParameterMIDIMappings: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!g_callbacks || !inst->rustCtx || !g_callbacks->param_ids ||
                !g_callbacks->param_info_by_id)
                return kAudioUnitErr_InvalidProperty;
            uint32_t n = count_midi_mapped_params(inst);
            if (n == 0) return kAudioUnitErr_InvalidProperty;
            UInt32 needed = n * sizeof(AUParameterMIDIMapping);
            if (*ioSize < needed) return kAudioUnitErr_InvalidPropertyValue;
            uint32_t count = g_callbacks->param_ids(inst->rustCtx, NULL, 0);
            uint32_t *ids = count > 0 ? (uint32_t *)malloc(count * sizeof(uint32_t)) : NULL;
            if (count > 0 && !ids) return kAudio_MemFullError;
            uint32_t actual = ids ? g_callbacks->param_ids(inst->rustCtx, ids, count) : 0;
            if (actual > count) actual = count;
            AUParameterMIDIMapping *maps = (AUParameterMIDIMapping *)outData;
            uint32_t cap = *ioSize / sizeof(AUParameterMIDIMapping);
            uint32_t w = 0;
            AuParamInfoOut pi;
            for (uint32_t i = 0; i < actual && w < cap; i++) {
                if (!g_callbacks->param_info_by_id(inst->rustCtx, ids[i], &pi) ||
                    pi.midi_status == 0)
                    continue;
                AUParameterMIDIMapping *m = &maps[w++];
                memset(m, 0, sizeof(*m));
                m->mScope = kAudioUnitScope_Global;
                m->mParameterID = pi.id;
                if (pi.midi_channel < 0) {
                    m->mFlags = kAUParameterMIDIMapping_AnyChannelFlag;
                    m->mStatus = pi.midi_status;
                } else {
                    m->mStatus = (UInt8)(pi.midi_status | (pi.midi_channel & 0x0F));
                }
                m->mData1 = pi.midi_data1;
            }
            free(ids);
            *ioSize = w * sizeof(AUParameterMIDIMapping);
            return noErr;
        }

        case kAudioUnitProperty_ClassInfo: {
            // State save: build a CFDictionary using Apple's standard
            // preset keys. The "name" slot carries the current preset
            // name (set by the host via kAudioUnitProperty_PresentPreset
            // or by a prior ClassInfo round-trip), not the component
            // name. auval's "preset name is not retained" check reads
            // this slot.
            if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;

            CFMutableDictionaryRef dict = CFDictionaryCreateMutable(NULL, 0,
                &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);

            // Standard AU keys
            SInt32 compType = (SInt32)FOURCC(g_descriptor->component_type);
            SInt32 compSubType = (SInt32)FOURCC(g_descriptor->component_subtype);
            SInt32 compMfr = (SInt32)FOURCC(g_descriptor->component_manufacturer);
            SInt32 compVer = (SInt32)g_descriptor->version;

            CFNumberRef nType = CFNumberCreate(NULL, kCFNumberSInt32Type, &compType);
            CFNumberRef nSub = CFNumberCreate(NULL, kCFNumberSInt32Type, &compSubType);
            CFNumberRef nMfr = CFNumberCreate(NULL, kCFNumberSInt32Type, &compMfr);
            CFNumberRef nVer = CFNumberCreate(NULL, kCFNumberSInt32Type, &compVer);
            CFStringRef sName = inst->currentPreset.presetName
                ? (CFStringRef)CFRetain(inst->currentPreset.presetName)
                : CFSTR("Untitled");

            CFDictionarySetValue(dict, CFSTR("type"), nType);
            CFDictionarySetValue(dict, CFSTR("subtype"), nSub);
            CFDictionarySetValue(dict, CFSTR("manufacturer"), nMfr);
            CFDictionarySetValue(dict, CFSTR("version"), nVer);
            CFDictionarySetValue(dict, CFSTR("name"), sName);

            CFRelease(nType); CFRelease(nSub); CFRelease(nMfr); CFRelease(nVer);
            if (inst->currentPreset.presetName) CFRelease(sName);

            // Plugin state blob
            uint8_t *data = NULL; uint32_t len = 0;
            g_callbacks->state_save(inst->rustCtx, &data, &len);
            if (data && len > 0) {
                CFDataRef cfData = CFDataCreate(NULL, data, len);
                CFDictionarySetValue(dict, CFSTR("truce_state"), cfData);
                CFRelease(cfData);
                g_callbacks->state_free(data, len);
            }

            *(CFPropertyListRef *)outData = dict;
            *ioSize = sizeof(CFPropertyListRef);
            return noErr;
        }

        default:
            return kAudioUnitErr_InvalidProperty;
    }
}

static OSStatus au_v2_get_property_info(void *self_, AudioUnitPropertyID prop,
                                         AudioUnitScope scope, AudioUnitElement elem,
                                         UInt32 *outSize, Boolean *outWritable) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (prop != kAudioUnitProperty_AllParameterMIDIMappings)
        return au_v2_get_property_info_impl(self_, prop, scope, elem, outSize, outWritable);
    moose_au_param_snapshot_begin(inst->rustCtx);
    OSStatus status = au_v2_get_property_info_impl(self_, prop, scope, elem, outSize, outWritable);
    moose_au_param_snapshot_end();
    return status;
}

static OSStatus au_v2_get_property(void *self_, AudioUnitPropertyID prop,
                                    AudioUnitScope scope, AudioUnitElement elem,
                                    void *outData, UInt32 *ioSize) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (prop != kAudioUnitProperty_ParameterList &&
        prop != kAudioUnitProperty_ParameterValueStrings &&
        prop != kAudioUnitProperty_AllParameterMIDIMappings)
        return au_v2_get_property_impl(self_, prop, scope, elem, outData, ioSize);
    moose_au_param_snapshot_begin(inst->rustCtx);
    OSStatus status = au_v2_get_property_impl(self_, prop, scope, elem, outData, ioSize);
    moose_au_param_snapshot_end();
    return status;
}

/* Allocate the MIDI output packet buffers the first time the host installs
 * a receiver; they live until Close. Only effects that emit MIDI to a host
 * that listens pay for them. Returns false when allocation fails. */
static bool ensure_midi_output_buffers(MooseAUv2 *inst) {
    if (__atomic_load_n(&inst->sysexPacketBuf, __ATOMIC_ACQUIRE)) return true;
    /* 132 KiB: matches moose_core::SYSEX_POOL_PREALLOC (128 KiB) plus
     * headroom for per-packet headers (~14 B x <=256 events). */
    const uint32_t packetSize = 132 * 1024;
    const uint32_t scratchSize = 128 * 1024 + 2; /* SYSEX_POOL_PREALLOC + framing */
    Byte *packet = (Byte *)malloc(packetSize);
    Byte *scratch = (Byte *)malloc(scratchSize);
    if (!packet || !scratch) {
        free(packet);
        free(scratch);
        return false;
    }
    inst->sysexFrameScratchSize = scratchSize;
    inst->sysexFrameScratch = scratch;
    inst->sysexPacketBufSize = packetSize;
    __atomic_store_n(&inst->sysexPacketBuf, packet, __ATOMIC_RELEASE);
    return true;
}

static OSStatus au_v2_set_property(void *self_, AudioUnitPropertyID prop,
                                    AudioUnitScope scope, AudioUnitElement elem,
                                    const void *inData, UInt32 inSize) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;

    // AUPlugInDispatch parity: (NULL, 0) asks to remove a value, which no
    // property here supports; any other NULL / empty payload is a bad call.
    if (!inData || inSize == 0)
        return (!inData && inSize == 0) ? kAudioUnitErr_InvalidProperty : kAudio_ParamError;

    switch (prop) {
        case kAudioUnitProperty_StreamFormat: {
            if (inSize < sizeof(AudioStreamBasicDescription))
                return kAudioUnitErr_InvalidPropertyValue;
            const AudioStreamBasicDescription *asbd = (const AudioStreamBasicDescription *)inData;
            // A zero, negative or non-finite rate would reach `sampleRate`
            // and every latency / tail division and Rust `reset`.
            if (!(asbd->mSampleRate > 0.0) || !isfinite(asbd->mSampleRate))
                return kAudioUnitErr_FormatNotSupported;
            // Render buffers were sized for the formats at Initialize; a
            // live change would let render index past them. Re-setting the
            // current format is a harmless no-op (AUBase parity). Only real
            // elements compare: element 5 must not alias element 0.
            if (inst->initialized) {
                const AudioStreamBasicDescription *cur = NULL;
                if (scope == kAudioUnitScope_Output && elem == 0 &&
                    g_descriptor->num_outputs > 0)
                    cur = &inst->outputFormat;
                else if (scope == kAudioUnitScope_Input && elem == 0 &&
                         g_descriptor->num_inputs > 0)
                    cur = &inst->inputFormat;
                else if (scope == kAudioUnitScope_Input && elem == 1 &&
                         g_descriptor->num_inputs > 0 &&
                         g_descriptor->sidechain_in_channels > 0)
                    cur = &inst->sidechainFormat;
                else if (scope != kAudioUnitScope_Input && scope != kAudioUnitScope_Output)
                    return kAudioUnitErr_InvalidScope;
                else
                    return kAudioUnitErr_InvalidElement;
                if (memcmp(cur, asbd, sizeof(*asbd)) == 0) return noErr;
                return kAudioUnitErr_Initialized;
            }
            // Validate: must be native-endian non-interleaved 32-bit float PCM
            // with 4-byte frame/packet stride and 1 frame per packet.
            if (!asbd_is_native_f32_noninterleaved(asbd))
                return kAudioUnitErr_FormatNotSupported;

            // Validate channel count matches our bus configuration
            if (scope == kAudioUnitScope_Output) {
                if (g_descriptor->num_outputs == 0 || elem != 0)
                    return kAudioUnitErr_InvalidElement;
                if (!channel_count_supported(asbd->mChannelsPerFrame, scope))
                    return kAudioUnitErr_FormatNotSupported;
                if (asbd->mChannelsPerFrame != inst->outputFormat.mChannelsPerFrame)
                    inst->outputLayoutTag = 0;
                inst->outputFormat = *asbd;
                inst->outputFormatSet = true;
                inst->sampleRate = asbd->mSampleRate;
                if (g_descriptor->num_inputs > 0 && !inst->inputFormatSet)
                    inst->inputFormat.mSampleRate = asbd->mSampleRate;
                if (g_descriptor->num_inputs > 0 &&
                    g_descriptor->sidechain_in_channels > 0 && !inst->sidechainFormatSet)
                    inst->sidechainFormat.mSampleRate = asbd->mSampleRate;
            } else if (scope == kAudioUnitScope_Input) {
                if (g_descriptor->num_inputs == 0)
                    return kAudioUnitErr_InvalidElement;
                if (elem == 1) {
                    if (g_descriptor->sidechain_in_channels == 0)
                        return kAudioUnitErr_InvalidElement;
                    // The sidechain element is fixed at its declared width.
                    if (asbd->mChannelsPerFrame != g_descriptor->sidechain_in_channels)
                        return kAudioUnitErr_FormatNotSupported;
                    inst->sidechainFormat = *asbd;
                    inst->sidechainFormatSet = true;
                } else if (elem == 0) {
                    if (!channel_count_supported(asbd->mChannelsPerFrame, scope))
                        return kAudioUnitErr_FormatNotSupported;
                    if (asbd->mChannelsPerFrame != inst->inputFormat.mChannelsPerFrame)
                        inst->inputLayoutTag = 0;
                    inst->inputFormat = *asbd;
                    inst->inputFormatSet = true;
                    if (!inst->outputFormatSet) {
                        inst->sampleRate = asbd->mSampleRate;
                        if (g_descriptor->num_outputs > 0)
                            inst->outputFormat.mSampleRate = asbd->mSampleRate;
                    }
                    if (g_descriptor->num_inputs > 0 &&
                        g_descriptor->sidechain_in_channels > 0 && !inst->sidechainFormatSet)
                        inst->sidechainFormat.mSampleRate = asbd->mSampleRate;
                } else {
                    return kAudioUnitErr_InvalidElement;
                }
            } else {
                return kAudioUnitErr_InvalidScope;
            }
            return noErr;
        }

        case kAudioUnitProperty_SampleRate: {
            if (inSize < sizeof(Float64)) return kAudioUnitErr_InvalidPropertyValue;
            Float64 rate = *(const Float64 *)inData;
            if (!(rate > 0.0) || !isfinite(rate)) return kAudioUnitErr_InvalidPropertyValue;
            // The plugin was prepared at Initialize's rate.
            if (inst->initialized)
                return rate == inst->sampleRate ? noErr : kAudioUnitErr_Initialized;
            inst->sampleRate = rate;
            inst->outputFormat.mSampleRate = inst->sampleRate;
            inst->inputFormat.mSampleRate = inst->sampleRate;
            inst->sidechainFormat.mSampleRate = inst->sampleRate;
            inst->inputFormatSet = false;
            inst->outputFormatSet = false;
            inst->sidechainFormatSet = false;
            return noErr;
        }

        case kAudioUnitProperty_MaximumFramesPerSlice: {
            if (inSize < sizeof(UInt32)) return kAudioUnitErr_InvalidPropertyValue;
            UInt32 frames = *(const UInt32 *)inData;
            // Render buffers hold Initialize's slice size; growing it live
            // was a heap overflow.
            if (inst->initialized)
                return frames == inst->maxFramesPerSlice ? noErr : kAudioUnitErr_Initialized;
            inst->maxFramesPerSlice = frames;
            notify_listeners(inst, kAudioUnitProperty_MaximumFramesPerSlice,
                           kAudioUnitScope_Global, 0);
            return noErr;
        }

        case kAudioUnitProperty_OfflineRender: {
            if (inSize < sizeof(UInt32)) return kAudioUnitErr_InvalidPropertyValue;
            inst->offlineRender = *(const UInt32 *)inData;
            // Forward to the plugin as a ProcessMode discriminant (0
            // realtime, 2 offline). The Rust side reads it in reset (the
            // host re-initializes after setting this) and per process
            // block. Gate on the callback pointer so a plugin binary
            // built before this ABI field is never called through it.
            if (g_callbacks && g_callbacks->set_render_mode && inst->rustCtx)
                g_callbacks->set_render_mode(inst->rustCtx, inst->offlineRender ? 2u : 0u);
            return noErr;
        }

        case kAudioUnitProperty_ContextName: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!inData || inSize < sizeof(CFStringRef))
                return kAudioUnitErr_InvalidPropertyValue;
            CFStringRef incoming = *(const CFStringRef *)inData;
            const char *utf8 = NULL;
            char stackBuf[512];
            char *heapBuf = NULL;
            if (incoming) {
                CFIndex maxSize = CFStringGetMaximumSizeForEncoding(
                    CFStringGetLength(incoming), kCFStringEncodingUTF8);
                if (maxSize < 0) return kAudioUnitErr_InvalidPropertyValue;
                size_t needed = (size_t)maxSize + 1;
                char *dst = stackBuf;
                if (needed > sizeof(stackBuf)) {
                    heapBuf = (char *)malloc(needed);
                    if (!heapBuf) return kAudio_MemFullError;
                    dst = heapBuf;
                }
                if (!CFStringGetCString(incoming, dst, (CFIndex)needed, kCFStringEncodingUTF8)) {
                    free(heapBuf);
                    return kAudioUnitErr_InvalidPropertyValue;
                }
                utf8 = dst;
            }
            CFStringRef retained = incoming ? (CFStringRef)CFRetain(incoming) : NULL;
            os_unfair_lock_lock(&inst->contextNameLock);
            CFStringRef previous = inst->contextName;
            inst->contextName = retained;
            if (g_callbacks && g_callbacks->set_context_name && inst->rustCtx)
                g_callbacks->set_context_name(inst->rustCtx, utf8);
            os_unfair_lock_unlock(&inst->contextNameLock);
            if (previous) CFRelease(previous);
            free(heapBuf);
            notify_listeners(inst, kAudioUnitProperty_ContextName,
                             kAudioUnitScope_Global, 0);
            return noErr;
        }

        case kAudioUnitProperty_SetRenderCallback: {
            if (scope != kAudioUnitScope_Input) return kAudioUnitErr_InvalidScope;
            if (inSize < sizeof(AURenderCallbackStruct)) return kAudioUnitErr_InvalidPropertyValue;
            const AURenderCallbackStruct *cb = (const AURenderCallbackStruct *)inData;
            if (elem == 1) {
                if (g_descriptor->sidechain_in_channels == 0)
                    return kAudioUnitErr_InvalidElement;
                inst->sidechainInputCallback = cb->inputProc;
                inst->sidechainInputCallbackRefCon = cb->inputProcRefCon;
                inst->sidechainSourceUnit = NULL;
            } else {
                inst->inputCallback = cb->inputProc;
                inst->inputCallbackRefCon = cb->inputProcRefCon;
                inst->sourceUnit = NULL;
            }
            return noErr;
        }

        case kAudioUnitProperty_MakeConnection: {
            if (scope != kAudioUnitScope_Input) return kAudioUnitErr_InvalidScope;
            if (inSize < sizeof(AudioUnitConnection)) return kAudioUnitErr_InvalidPropertyValue;
            const AudioUnitConnection *conn = (const AudioUnitConnection *)inData;
            if (elem == 1) {
                if (g_descriptor->sidechain_in_channels == 0)
                    return kAudioUnitErr_InvalidElement;
                inst->sidechainSourceUnit = conn->sourceAudioUnit;
                inst->sidechainSourceOutputBus = conn->sourceOutputNumber;
                inst->sidechainInputCallback = NULL;
                inst->sidechainInputCallbackRefCon = NULL;
            } else {
                inst->sourceUnit = conn->sourceAudioUnit;
                inst->sourceOutputBus = conn->sourceOutputNumber;
                inst->inputCallback = NULL;
                inst->inputCallbackRefCon = NULL;
            }
            return noErr;
        }

        case kAudioUnitProperty_ShouldAllocateBuffer:
            return noErr; // accept but ignore

        case kAudioUnitProperty_HostCallbacks: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            // Host may pass a shorter struct than sizeof(HostCallbackInfo);
            // copy only what was supplied. The unused function pointers
            // stay NULL, which is what the SDK sentinel value means.
            memset(&inst->hostCallbacks, 0, sizeof(inst->hostCallbacks));
            UInt32 copy = inSize < sizeof(inst->hostCallbacks) ? inSize : sizeof(inst->hostCallbacks);
            memcpy(&inst->hostCallbacks, inData, copy);
            inst->hasHostCallbacks = (inst->hostCallbacks.beatAndTempoProc ||
                                      inst->hostCallbacks.musicalTimeLocationProc ||
                                      inst->hostCallbacks.transportStateProc ||
                                      inst->hostCallbacks.transportStateProc2);
            return noErr;
        }

        case kAudioUnitProperty_MIDIOutputCallback: {
            /* Host registers its MIDI output callback. We stash it
             * and call it after each render block with whatever
             * events the plugin pushed into `output_events`. */
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!inData || inSize < sizeof(AUMIDIOutputCallbackStruct))
                return kAudioUnitErr_InvalidPropertyValue;
            const AUMIDIOutputCallbackStruct *cb =
                (const AUMIDIOutputCallbackStruct *)inData;
            if (cb->midiOutputCallback && !ensure_midi_output_buffers(inst))
                return kAudio_MemFullError;
            inst->midiOutputCallback = cb->midiOutputCallback;
            inst->midiOutputUserData = cb->userData;
            return noErr;
        }

        case kAudioUnitProperty_MIDIOutputEventListCallback: {
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (!inData || inSize != sizeof(AUMIDIEventListBlock))
                return kAudioUnitErr_InvalidPropertyValue;
            AUMIDIEventListBlock next = *(const AUMIDIEventListBlock *)inData;
            if (next && !ensure_midi_output_buffers(inst)) return kAudio_MemFullError;
            if (next) next = Block_copy(next);
            if (inst->midiOutputEventListBlock)
                Block_release(inst->midiOutputEventListBlock);
            inst->midiOutputEventListBlock = next;
            return noErr;
        }

        case kAudioUnitProperty_HostMIDIProtocol: {
            if (scope != kAudioUnitScope_Global || elem != 0)
                return kAudioUnitErr_InvalidScope;
            if (!g_descriptor || !g_descriptor->has_midi_output)
                return kAudioUnitErr_InvalidProperty;
            if (inst->initialized) return kAudioUnitErr_Initialized;
            if (!inData || inSize != sizeof(SInt32))
                return kAudioUnitErr_InvalidPropertyValue;
            SInt32 protocol = *(const SInt32 *)inData;
            if (protocol != kMIDIProtocol_1_0 && protocol != kMIDIProtocol_2_0)
                return kAudioUnitErr_InvalidPropertyValue;
            inst->hostMIDIProtocol = protocol;
            return noErr;
        }

        case kAudioUnitProperty_BypassEffect: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!inData || inSize < sizeof(UInt32))
                return kAudioUnitErr_InvalidPropertyValue;
            if (!bypass_supported()) return kAudioUnitErr_InvalidProperty;
            UInt32 bypassed = *(const UInt32 *)inData ? 1u : 0u;
            if (g_descriptor->bypass_param_id != UINT32_MAX) {
                if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
                g_callbacks->param_set_value(
                    inst->rustCtx,
                    g_descriptor->bypass_param_id,
                    bypassed ? 1.0 : 0.0);
            } else {
                // No IS_BYPASS param: render passes the input through.
                __atomic_store_n(&inst->shimBypass, bypassed, __ATOMIC_RELAXED);
            }
            notify_listeners(inst, kAudioUnitProperty_BypassEffect, kAudioUnitScope_Global, 0);
            return noErr;
        }
        case kAudioUnitProperty_PresentPreset: {
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            if (!inData || inSize < sizeof(AUPreset))
                return kAudioUnitErr_InvalidPropertyValue;
            const AUPreset *src = (const AUPreset *)inData;
            // Factory recall: a non-negative number selects from the
            // factory table and applies through the same state path
            // session restore uses. Validate + load before mutating
            // currentPreset so a bad index leaves state untouched.
            if (src->presetNumber >= 0) {
                uint32_t n = ensure_factory_presets(inst);
                if (!g_callbacks || !inst->rustCtx ||
                    (uint32_t)src->presetNumber >= n ||
                    !g_callbacks->factory_preset_load(
                        inst->rustCtx, (uint32_t)src->presetNumber))
                    return kAudioUnitErr_InvalidPropertyValue;
            }
            // Release the old name and retain the incoming one. The
            // host owns its copy independently of ours.
            if (inst->currentPreset.presetName) {
                CFRelease(inst->currentPreset.presetName);
                inst->currentPreset.presetName = NULL;
            }
            inst->currentPreset.presetNumber = src->presetNumber;
            if (src->presetName) {
                inst->currentPreset.presetName = (CFStringRef)CFRetain(src->presetName);
            } else if (src->presetNumber >= 0) {
                // Hosts may pass just the number; fall back to the
                // table's canonical name so ClassInfo keeps a name.
                inst->currentPreset.presetName = (CFStringRef)CFRetain(
                    inst->factoryPresets[src->presetNumber].presetName);
            }
            notify_listeners(inst, kAudioUnitProperty_PresentPreset,
                             kAudioUnitScope_Global, 0);
            return noErr;
        }

        case kAudioUnitProperty_AudioChannelLayout: {
            UInt32 ch = 0, *tag = NULL, tags[2];
            OSStatus st = au_layout_bus(inst, scope, elem, &ch, &tag);
            if (st != noErr) return st;
            if (inSize < offsetof(AudioChannelLayout, mChannelDescriptions))
                return kAudioUnitErr_InvalidPropertyValue;
            UInt32 want = ((const AudioChannelLayout *)inData)->mChannelLayoutTag;
            UInt32 n = au_layout_tags(ch, tags);
            for (UInt32 i = 0; i < n; i++) {
                if (tags[i] == want) {
                    *tag = want;
                    return noErr;
                }
            }
            // Only the tags SupportedChannelLayoutTags lists for the
            // bus's current width are accepted.
            return kAudioUnitErr_InvalidPropertyValue;
        }

        case kAudioUnitProperty_ClassInfoFromDocument:
            if (scope != kAudioUnitScope_Global) return kAudioUnitErr_InvalidScope;
            return au_v2_set_property(self_, kAudioUnitProperty_ClassInfo, scope, elem,
                                      inData, inSize);

        case kAudioUnitProperty_ClassInfo: {
            // State load
            if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
            if (!inData || inSize < sizeof(CFPropertyListRef))
                return kAudioUnitErr_InvalidPropertyValue;

            CFPropertyListRef plist = *(const CFPropertyListRef *)inData;
            if (!plist) return kAudioUnitErr_InvalidPropertyValue;

            // Verify it's actually a dictionary
            if (CFGetTypeID(plist) != CFDictionaryGetTypeID())
                return kAudioUnitErr_InvalidPropertyValue;

            CFDictionaryRef dict = (CFDictionaryRef)plist;

            CFDataRef cfData = CFDictionaryGetValue(dict, CFSTR("truce_state"));
            if (cfData && CFGetTypeID(cfData) == CFDataGetTypeID()) {
                const uint8_t *bytes = CFDataGetBytePtr(cfData);
                CFIndex length = CFDataGetLength(cfData);
                if (length <= 0 || (uint64_t)length > UINT32_MAX ||
                    !g_callbacks->state_load(inst->rustCtx, bytes, (uint32_t)length))
                    return kAudioUnitErr_InvalidPropertyValue;
            } else if (g_callbacks->legacy_state_key_count
                       && g_callbacks->state_load_foreign) {
                /* No moose entry: a pre-moose build stored its state
                 * under its own dictionary key. Probe the keys the
                 * plugin declared in moose.toml's [plugin.legacy_state]
                 * (first present + accepted wins) so its migrate_state
                 * hook can translate the old session. */
                uint32_t n = g_callbacks->legacy_state_key_count(inst->rustCtx);
                for (uint32_t i = 0; i < n; i++) {
                    const char *keyName =
                        g_callbacks->legacy_state_key_at(inst->rustCtx, i);
                    if (!keyName) continue;
                    CFStringRef k = CFStringCreateWithCString(
                        NULL, keyName, kCFStringEncodingUTF8);
                    if (!k) continue;
                    CFTypeRef v = CFDictionaryGetValue(dict, k);
                    CFRelease(k);
                    if (!v || CFGetTypeID(v) != CFDataGetTypeID()) continue;
                    const uint8_t *bytes = CFDataGetBytePtr((CFDataRef)v);
                    uint32_t len = (uint32_t)CFDataGetLength((CFDataRef)v);
                    if (g_callbacks->state_load_foreign(inst->rustCtx,
                                                        keyName, bytes, len))
                        break;
                }
            }
            // Publish the name after the path that can reject the load. Name-only
            // dictionaries still round-trip through the standard "name" key.
            CFStringRef savedName = CFDictionaryGetValue(dict, CFSTR("name"));
            if (savedName && CFGetTypeID(savedName) == CFStringGetTypeID()) {
                CFRetain(savedName);
                if (inst->currentPreset.presetName) {
                    CFRelease(inst->currentPreset.presetName);
                }
                inst->currentPreset.presetName = savedName;
                // A restored document is not tied to a factory preset.
                inst->currentPreset.presetNumber = -1;
                if (!notify_listeners(inst, kAudioUnitProperty_PresentPreset,
                                      kAudioUnitScope_Global, 0))
                    return kAudioUnitErr_Uninitialized;
            }
            return noErr;
        }

        default:
            return kAudioUnitErr_InvalidProperty;
    }
}

// ---------------------------------------------------------------------------
// Get/Set Parameter
// ---------------------------------------------------------------------------

static OSStatus au_v2_get_parameter(void *self_, AudioUnitParameterID id,
                                     AudioUnitScope scope, AudioUnitElement elem,
                                     AudioUnitParameterValue *outValue) {
    (void)scope; (void)elem;
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!outValue) return kAudio_ParamError;
    if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
    *outValue = (AudioUnitParameterValue)g_callbacks->param_get_value(inst->rustCtx, id);
    return noErr;
}

/* A kernel thread ID avoids confusing a recycled pthread handle with the
 * most recent render thread after a host replaces its worker. */
static uint64_t au_current_tid(void) {
    uint64_t tid = 0;
    pthread_threadid_np(pthread_self(), &tid);
    return tid;
}

/* True when the caller runs on the instance's audio (render) thread and
 * so may touch the lock-free paramEvents queue. */
static int au_on_audio_thread(const MooseAUv2 *inst) {
    return au_current_tid() ==
           __atomic_load_n(&inst->audioThreadId, __ATOMIC_RELAXED);
}

/* Append a host parameter-automation event (immediate or ramped) to the
 * render-block queue. MUST be called on the audio thread. When full, coalesce
 * onto the most recent event for the same parameter so dense automation stays
 * responsive rather than dropping the newest value. Returns 1 if stored or
 * coalesced, or 0 if full with no matching parameter slot (caller falls back
 * to `param_set_value` so no write is lost and render still processes all
 * accepted parameter and MIDI events). */
static int enqueue_param_event_v2(MooseAUv2 *inst, AudioUnitParameterID id,
                                  int32_t startOffset, uint32_t durationFrames,
                                  uint32_t flags, float startValue, float endValue) {
    if (inst->paramEventCount >= AU_PARAM_EVENT_CAP) {
        for (uint32_t i = inst->paramEventCount; i > 0; i--) {
            if (inst->paramEvents[i - 1].param_id == id) {
                inst->paramEvents[i - 1].start_offset = startOffset;
                inst->paramEvents[i - 1].duration_frames = durationFrames;
                inst->paramEvents[i - 1].flags = flags;
                inst->paramEvents[i - 1].start_value = startValue;
                inst->paramEvents[i - 1].end_value = endValue;
                return 1;
            }
        }
        return 0;
    }
    AuParamEventV2 *ev = &inst->paramEvents[inst->paramEventCount++];
    ev->start_offset = startOffset;
    ev->duration_frames = durationFrames;
    ev->param_id = id;
    ev->flags = flags;
    ev->start_value = startValue;
    ev->end_value = endValue;
    return 1;
}

static OSStatus au_v2_set_parameter(void *self_, AudioUnitParameterID id,
                                     AudioUnitScope scope, AudioUnitElement elem,
                                     AudioUnitParameterValue value, UInt32 bufferOffset) {
    (void)scope; (void)elem;
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
    // A host may also render offline on its control thread. Only writes
    // inside that render invocation belong to its offset queue.
    uint64_t tid = au_current_tid();
    if (tid == __atomic_load_n(&inst->renderScopeThreadId, __ATOMIC_RELAXED) ||
        (bufferOffset != 0 && tid != inst->controlThreadId &&
         tid == __atomic_load_n(&inst->audioThreadId, __ATOMIC_RELAXED))) {
        au_v2_take_pending_reset(inst);
        if (!enqueue_param_event_v2(inst, id, (int32_t)bufferOffset, 0, AU_PARAM_EVENT_EXACT_OFFSET,
                                    (float)value, (float)value)) {
            g_callbacks->param_set_value(inst->rustCtx, id, (double)value);
        }
    } else {
        g_callbacks->param_set_value(inst->rustCtx, id, (double)value);
    }
    return noErr;
}

static OSStatus au_v2_schedule_parameters(void *self_,
                                           const AudioUnitParameterEvent *events,
                                           UInt32 numEvents) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!events && numEvents > 0) return kAudio_ParamError;
    if (!g_callbacks || !inst->rustCtx) return kAudioUnitErr_Uninitialized;
    /* The host calls this on the audio thread as part of the render pull,
     * immediately before au_v2_render. Preserve exact immediate offsets and
     * ramp start/end/duration metadata for `process_native_v13` instead of
     * eagerly overwriting the param via `param_set_value`. */
    __atomic_store_n(&inst->audioThreadId, au_current_tid(), __ATOMIC_RELAXED);
    au_v2_take_pending_reset(inst);
    for (UInt32 i = 0; i < numEvents; i++) {
        if (events[i].eventType == kParameterEvent_Immediate) {
            float v = (float)events[i].eventValues.immediate.value;
            if (!enqueue_param_event_v2(inst, events[i].parameter,
                                        (int32_t)events[i].eventValues.immediate.bufferOffset,
                                        0, AU_PARAM_EVENT_EXACT_OFFSET, v, v)) {
                g_callbacks->param_set_value(inst->rustCtx, events[i].parameter, (double)v);
            }
        } else if (events[i].eventType == kParameterEvent_Ramped) {
            if (!enqueue_param_event_v2(inst, events[i].parameter,
                                        events[i].eventValues.ramp.startBufferOffset,
                                        events[i].eventValues.ramp.durationInFrames,
                                        AU_PARAM_EVENT_HAS_START_VALUE,
                                        (float)events[i].eventValues.ramp.startValue,
                                        (float)events[i].eventValues.ramp.endValue)) {
                g_callbacks->param_set_value(
                    inst->rustCtx, events[i].parameter,
                    (double)events[i].eventValues.ramp.endValue);
            }
        }
    }
    return noErr;
}

// ---------------------------------------------------------------------------
// Render
// ---------------------------------------------------------------------------

/* Fill `out` from HostCallbackInfo. Each proc is optional - missing
 * callbacks leave their corresponding fields at zero. `valid` records a
 * bitmask (`MOOSE_AU_TRANSPORT_*`) of which independent procs succeeded
 * (with `MOOSE_AU_TRANSPORT_VALID_ANY` set whenever any source succeeded). */
static void fill_transport_snapshot(MooseAUv2 *inst,
                                     const AudioTimeStamp *ts,
                                     AuTransportSnapshot *out) {
    memset(out, 0, sizeof(*out));
    int32_t flags = 0;

    if (inst->hasHostCallbacks) {
        void *ud = inst->hostCallbacks.hostUserData;

        if (inst->hostCallbacks.beatAndTempoProc) {
            Float64 beat = 0.0, tempo = 0.0;
            if (inst->hostCallbacks.beatAndTempoProc(ud, &beat, &tempo) == noErr) {
                out->position_beats = beat;
                out->tempo = tempo;
                flags |= MOOSE_AU_TRANSPORT_VALID_BEAT_AND_TEMPO;
            }
        }
        if (inst->hostCallbacks.musicalTimeLocationProc) {
            UInt32 delta = 0;
            Float32 tsig_num = 0.0f;
            UInt32 tsig_den = 0;
            Float64 downbeat = 0.0;
            if (inst->hostCallbacks.musicalTimeLocationProc(ud, &delta, &tsig_num,
                                                             &tsig_den, &downbeat) == noErr) {
                out->time_sig_num = (int32_t)tsig_num;
                out->time_sig_den = (int32_t)tsig_den;
                out->bar_start_beats = downbeat;
                flags |= MOOSE_AU_TRANSPORT_VALID_MUSICAL_TIME;
            }
        }
        if (inst->hostCallbacks.transportStateProc2) {
            Boolean playing = false, recording = false, cycling = false, changed = false;
            Float64 samplePos = 0.0, cycleStart = 0.0, cycleEnd = 0.0;
            if (inst->hostCallbacks.transportStateProc2(ud, &playing, &recording,
                                                         &changed, &samplePos,
                                                         &cycling, &cycleStart, &cycleEnd) == noErr) {
                out->playing = playing ? 1 : 0;
                out->recording = recording ? 1 : 0;
                out->loop_active = cycling ? 1 : 0;
                out->position_samples = samplePos;
                out->loop_start_beats = cycleStart;
                out->loop_end_beats = cycleEnd;
                flags |= MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE
                       | MOOSE_AU_TRANSPORT_HAS_RECORDING;
                if (changed) {
                    flags |= MOOSE_AU_TRANSPORT_STATE_CHANGED;
                }
            }
        } else if (inst->hostCallbacks.transportStateProc) {
            Boolean playing = false, changed = false, cycling = false;
            Float64 samplePos = 0.0, cycleStart = 0.0, cycleEnd = 0.0;
            if (inst->hostCallbacks.transportStateProc(ud, &playing, &changed,
                                                        &samplePos, &cycling,
                                                        &cycleStart, &cycleEnd) == noErr) {
                out->playing = playing ? 1 : 0;
                out->loop_active = cycling ? 1 : 0;
                out->position_samples = samplePos;
                out->loop_start_beats = cycleStart;
                out->loop_end_beats = cycleEnd;
                flags |= MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE;
                if (changed) {
                    flags |= MOOSE_AU_TRANSPORT_STATE_CHANGED;
                }
            }
        }
    }
    if (!(flags & MOOSE_AU_TRANSPORT_VALID_TRANSPORT_STATE) &&
        ts && (ts->mFlags & kAudioTimeStampSampleTimeValid)) {
        // Fall back to the render timestamp when no transport-state proc
        // supplied a sample position.
        out->position_samples = ts->mSampleTime;
        flags |= MOOSE_AU_TRANSPORT_VALID_SAMPLE_TIME;
    }
    if (flags != 0) {
        flags |= MOOSE_AU_TRANSPORT_VALID_ANY;
    }
    out->valid = flags;
}

static void au_v2_fire_render_notifies(MooseAUv2 *inst,
                                       AudioUnitRenderActionFlags action,
                                       AudioUnitRenderActionFlags *ioFlags,
                                       const AudioTimeStamp *ts, UInt32 bus,
                                       UInt32 frames, AudioBufferList *ioData);

/* Take a pulled input buffer into our staging buffer when the source
 * redirected `mData`, never reading past the bytes the source reports. */
static void au_take_pulled(float *dst, const AudioBuffer *src, UInt32 frames) {
    if (src->mData == dst) return;
    size_t want = (size_t)frames * sizeof(float);
    size_t have = src->mData ? src->mDataByteSize : 0;
    if (have > want) have = want;
    if (have) memcpy(dst, src->mData, have);
    if (have < want) memset((char *)dst + have, 0, want - have);
}

/* Hand the processed block to the host: copy into its buffers, or point
 * null host buffers at ours (the AU "provide buffers" convention). */
static void au_copy_out(MooseAUv2 *inst, AudioBufferList *ioData, uint32_t numOut,
                        UInt32 frames) {
    for (uint32_t c = 0; c < numOut && c < ioData->mNumberBuffers; c++) {
        void *host = ioData->mBuffers[c].mData;
        if (host && host != inst->outputBuffers[c]) {
            memcpy(host, inst->outputBuffers[c], frames * sizeof(float));
        } else {
            ioData->mBuffers[c].mData = inst->outputBuffers[c];
        }
        ioData->mBuffers[c].mDataByteSize = frames * sizeof(float);
    }
}

static OSStatus au_v2_render_body(MooseAUv2 *inst,
                                  const AudioTimeStamp *inTimeStamp,
                                  UInt32 inFrameCount,
                                  AudioBufferList *ioData);

/* Record a render failure for kAudioUnitProperty_LastRenderError. */
static OSStatus au_v2_render_failed(MooseAUv2 *inst, OSStatus status) {
    __atomic_store_n(&inst->lastRenderError, status, __ATOMIC_RELAXED);
    return status;
}

static OSStatus au_v2_render_impl(void *self_,
                              AudioUnitRenderActionFlags *ioFlags,
                              const AudioTimeStamp *inTimeStamp,
                              UInt32 inBusNumber,
                              UInt32 inFrameCount,
                              AudioBufferList *ioData) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!inst->initialized || !g_callbacks || !inst->rustCtx)
        return au_v2_render_failed(inst, kAudioUnitErr_Uninitialized);

    // Record the audio thread so au_v2_set_parameter can tell whether a
    // host param call is audio-thread automation (safe to queue) or a
    // main-thread set (must not touch paramEvents).
    __atomic_store_n(&inst->audioThreadId, au_current_tid(), __ATOMIC_RELAXED);

    if (!ioData || !inTimeStamp) {
        au_v2_clear_render_staging(inst);
        return au_v2_render_failed(inst, kAudio_ParamError);
    }

    // Bound by what Initialize allocated, not the live properties: the
    // buffers hold `outputBufferSize` frames x `outputBufferChannels`.
    if (inFrameCount > inst->outputBufferSize) {
        au_v2_clear_render_staging(inst);
        return au_v2_render_failed(inst, kAudioUnitErr_TooManyFramesToProcess);
    }
    uint32_t numIn = g_descriptor->num_inputs > 0 ? inst->inputFormat.mChannelsPerFrame : 0;
    uint32_t numOut = inst->outputFormat.mChannelsPerFrame;
    if (numIn > inst->outputBufferChannels || numOut > inst->outputBufferChannels) {
        au_v2_clear_render_staging(inst);
        return au_v2_render_failed(inst, kAudioUnitErr_FormatNotSupported);
    }
    for (uint32_t c = 0; c < numOut && c < ioData->mNumberBuffers; c++) {
        if (ioData->mBuffers[c].mData &&
            ioData->mBuffers[c].mDataByteSize < inFrameCount * sizeof(float)) {
            au_v2_clear_render_staging(inst);
            return au_v2_render_failed(inst, kAudio_ParamError);
        }
    }

    // An off-thread AudioUnitReset asked for a drain; this thread is the
    // only one allowed to touch the staging buffers and the ring's read side.
    au_v2_take_pending_reset(inst);

    // Clear the output-is-silence flag - we produce audio
    if (ioFlags) *ioFlags &= ~kAudioUnitRenderAction_OutputIsSilence;

    // Pre-render notify (before the input pull), so a metering / offline
    // harness observing the graph sees the block start.
    au_v2_fire_render_notifies(inst, kAudioUnitRenderAction_PreRender,
                               ioFlags, inTimeStamp, inBusNumber, inFrameCount, ioData);

    OSStatus status = au_v2_render_body(inst, inTimeStamp, inFrameCount, ioData);

    // Every PreRender pairs with a PostRender, failed renders included
    // (flagged PostRenderError, AUBase parity). `ioData` holds the output
    // the host will consume, which is what a metering tap reads.
    AudioUnitRenderActionFlags post = kAudioUnitRenderAction_PostRender;
    if (status != noErr) post |= kAudioUnitRenderAction_PostRenderError;
    au_v2_fire_render_notifies(inst, post, ioFlags, inTimeStamp, inBusNumber,
                               inFrameCount, ioData);
    if (status != noErr)
        __atomic_store_n(&inst->lastRenderError, status, __ATOMIC_RELAXED);
    return status;
}

/* Stack AudioBufferList with room for 32 buffers. The union gives it
 * AudioBufferList's alignment; a plain char array would not. */
typedef union {
    AudioBufferList abl;
    unsigned char raw[sizeof(AudioBufferList) + sizeof(AudioBuffer) * 31];
} AuStackABL;

static OSStatus au_v2_render_body(MooseAUv2 *inst,
                                  const AudioTimeStamp *inTimeStamp,
                                  UInt32 inFrameCount,
                                  AudioBufferList *ioData) {
    // Pull input for effects. Channel counts come from the negotiated
    // per-instance stream format so a multi-layout plugin runs at the
    // width the host selected. Unlike AUv3, AUv2 does not need a dummy
    // output bus: an input-only or MIDI-only unit keeps numOut == 0.
    uint32_t numIn = g_descriptor->num_inputs > 0 ? inst->inputFormat.mChannelsPerFrame : 0;
    uint32_t numOut = inst->outputFormat.mChannelsPerFrame;
    // The plugin sees a flat input array [main..., sidechain...], but the
    // sidechain stages into buffers past BOTH the main-input and output
    // regions (which share [0, base)), so a wider output never clobbers
    // sidechain data mid-block. Clamp so base + scCh fits the buffer array.
    uint32_t base = numIn > numOut ? numIn : numOut;
    uint32_t scCh = g_descriptor->num_inputs > 0 ? g_descriptor->sidechain_in_channels : 0;
    // Only stage the sidechain into buffers Initialize allocated.
    if (base + scCh > inst->outputBufferChannels)
        scCh = base < inst->outputBufferChannels ? inst->outputBufferChannels - base : 0;
    const bool mainInputActive = numIn > 0 &&
        (inst->inputCallback != NULL || inst->sourceUnit != NULL);
    const bool sidechainActive = scCh > 0 &&
        (inst->sidechainInputCallback != NULL || inst->sidechainSourceUnit != NULL);

    if (numIn > 0) {
        // Build a temporary ABL pointing to our buffers for the input pull.
        // Pull all `numIn` main-input channels - do NOT clamp to
        // ioData->mNumberBuffers (the OUTPUT width). An N-in/M-out layout
        // with N>M (a 2->1 sum, a 4->2 downmix) would otherwise pull only M
        // channels and leave the rest stale/aliased. `outputBuffers` is
        // staged to base + scCh (base = max(numIn, numOut)), so there's
        // room for all numIn.
        UInt32 pullBufCount = numIn; // <= outputBufferChannels (checked by the caller)
        AuStackABL ablStorage;
        AudioBufferList *pullABL = &ablStorage.abl;
        pullABL->mNumberBuffers = pullBufCount;
        for (UInt32 c = 0; c < pullBufCount; c++) {
            pullABL->mBuffers[c].mNumberChannels = 1;
            pullABL->mBuffers[c].mDataByteSize = inFrameCount * sizeof(float);
            pullABL->mBuffers[c].mData = inst->outputBuffers[c]; // pull into our buffers
        }

        if (inst->inputCallback) {
            AudioUnitRenderActionFlags pullFlags = 0;
            OSStatus err = inst->inputCallback(inst->inputCallbackRefCon,
                &pullFlags, inTimeStamp, 0, inFrameCount, pullABL);
            if (err != noErr) {
                au_v2_clear_render_staging(inst);
                return err;
            }
            // Copy back any pointer changes the callback may have made
            for (UInt32 c = 0; c < pullBufCount; c++)
                au_take_pulled(inst->outputBuffers[c], &pullABL->mBuffers[c], inFrameCount);
        } else if (inst->sourceUnit) {
            AudioUnitRenderActionFlags pullFlags = 0;
            OSStatus err = AudioUnitRender(inst->sourceUnit, &pullFlags,
                inTimeStamp, inst->sourceOutputBus, inFrameCount, pullABL);
            if (err != noErr) {
                au_v2_clear_render_staging(inst);
                return err;
            }
            for (UInt32 c = 0; c < pullBufCount; c++)
                au_take_pulled(inst->outputBuffers[c], &pullABL->mBuffers[c], inFrameCount);
        } else {
            for (uint32_t c = 0; c < pullBufCount; c++)
                memset(inst->outputBuffers[c], 0, inFrameCount * sizeof(float));
        }
    }

    // Pull the sidechain input element (element 1) into the buffers past
    // both the main-input and output regions (index `base + c`), so a
    // wider output never overwrites it mid-block. An unconnected sidechain
    // reads as silence.
    if (scCh > 0) {
        AuStackABL scAblStorage;
        AudioBufferList *scABL = &scAblStorage.abl;
        scABL->mNumberBuffers = scCh;
        for (UInt32 c = 0; c < scCh; c++) {
            scABL->mBuffers[c].mNumberChannels = 1;
            scABL->mBuffers[c].mDataByteSize = inFrameCount * sizeof(float);
            scABL->mBuffers[c].mData = inst->outputBuffers[base + c];
        }
        AudioUnitRenderActionFlags scFlags = 0;
        OSStatus scErr = -1;
        if (inst->sidechainInputCallback)
            scErr = inst->sidechainInputCallback(inst->sidechainInputCallbackRefCon,
                &scFlags, inTimeStamp, 1, inFrameCount, scABL);
        else if (inst->sidechainSourceUnit)
            scErr = AudioUnitRender(inst->sidechainSourceUnit, &scFlags,
                inTimeStamp, inst->sidechainSourceOutputBus, inFrameCount, scABL);
        if (scErr == noErr) {
            for (UInt32 c = 0; c < scCh; c++)
                au_take_pulled(inst->outputBuffers[base + c], &scABL->mBuffers[c], inFrameCount);
        } else {
            // No source connected (or the pull failed): feed silence.
            for (uint32_t c = 0; c < scCh; c++)
                memset(inst->outputBuffers[base + c], 0, inFrameCount * sizeof(float));
        }
    }

    // Shim-level bypass (no IS_BYPASS param): main input c already sits in
    // outputBuffers[c] (in-place aliasing), so outputs past the input width
    // go silent and the plugin is not called. Automation still lands so the
    // plugin resumes from the host's values; queued MIDI is dropped.
    if (g_descriptor->bypass_param_id == UINT32_MAX &&
        __atomic_load_n(&inst->shimBypass, __ATOMIC_RELAXED)) {
        for (uint32_t i = 0; i < inst->paramEventCount; i++)
            g_callbacks->param_set_value(inst->rustCtx, inst->paramEvents[i].param_id,
                                         (double)inst->paramEvents[i].end_value);
        au_v2_drain_for_reset(inst, __atomic_load_n(&inst->midiAsyncWrite, __ATOMIC_ACQUIRE));
        for (uint32_t c = numIn; c < numOut; c++)
            memset(inst->outputBuffers[c], 0, inFrameCount * sizeof(float));
        au_copy_out(inst, ioData, numOut, inFrameCount);
        return noErr;
    }

    // Build channel pointers - process into our internal buffers
    const float *inPtrs[32];
    float *outPtrs[32];

    for (uint32_t c = 0; c < numIn && c < 32; c++)
        inPtrs[c] = (const float *)inst->outputBuffers[c];
    // Sidechain channels follow the main ones in the flat array the plugin
    // sees (index numIn + c), but read from the non-aliasing staging
    // buffers at base + c.
    for (uint32_t c = 0; c < scCh && numIn + c < 32; c++)
        inPtrs[numIn + c] = (const float *)inst->outputBuffers[base + c];
    for (uint32_t c = 0; c < numOut && c < 32; c++)
        outPtrs[c] = inst->outputBuffers[c];


    AuTransportSnapshot transport;
    fill_transport_snapshot(inst, inTimeStamp, &transport);

    /* Reject out-of-block timestamps instead of changing their meaning. */
    int invalidEventTime = 0;
    for (uint32_t i = 0; i < inst->midiCount; i++) {
        if (inst->midiBuffer[i].sample_offset >= inFrameCount)
            invalidEventTime = 1;
    }
    for (uint32_t i = 0; i < inst->paramEventCount; i++) {
        if (inst->paramEvents[i].duration_frames == 0 &&
            (inst->paramEvents[i].start_offset < 0 ||
             (uint32_t)inst->paramEvents[i].start_offset >= inFrameCount))
            invalidEventTime = 1;
    }
    if (invalidEventTime) {
        au_v2_clear_render_staging(inst);
        return kAudioUnitErr_InvalidParameter;
    }

    if (inst->midiOverflow || inst->paramOverflow) {
        au_v2_clear_render_staging(inst);
        return kAudioUnitErr_MIDIOutputBufferFull;
    }

    /* Wait-free drain of off-render-thread MIDI 1 / UMP events into the
     * audio-thread staging buffer. Only pop as many events as fit in the
     * remaining `midiBuffer` capacity so accepted off-thread events are
     * retained in `midiAsyncRing` for the next render slice. Off-thread
     * asynchronous events have no render-slice timing guarantee, so clamp
     * any offset >= inFrameCount into the current slice so a shorter slice
     * never rejects or drops accepted off-thread MIDI (e.g. note-offs). */
    if (inFrameCount != 0u) {
        uint32_t r = __atomic_load_n(&inst->midiAsyncRead, __ATOMIC_RELAXED);
        uint32_t w = __atomic_load_n(&inst->midiAsyncWrite, __ATOMIC_ACQUIRE);
        while (r != w && inst->midiCount < 256u &&
               __atomic_load_n(&inst->midiAsyncSeq[r & AU_MIDI_ASYNC_MASK], __ATOMIC_ACQUIRE) == r + 1u) {
            AuNativeEvent ev = inst->midiAsyncRing[r & AU_MIDI_ASYNC_MASK];
            if (ev.sample_offset >= inFrameCount) {
                ev.sample_offset = inFrameCount - 1u;
            }
            inst->midiBuffer[inst->midiCount++] = ev;
            r++;
        }
        __atomic_store_n(&inst->midiAsyncRead, r, __ATOMIC_RELEASE);
    }

    /* MIDI 1 byte events, native UMP event-list input, and immediate/ramped
     * parameter automation share the bounded v13 lane. */
    uint32_t processStatus = g_callbacks->process_native_v13(
        inst->rustCtx, inPtrs, outPtrs, numIn + scCh, numOut,
        (mainInputActive ? 1u : 0u) | (sidechainActive ? 2u : 0u),
        numOut > 0 ? 1u : 0u,
        inFrameCount,
        inst->midiBuffer, inst->midiCount, inst->midiOverflow,
        inst->paramEvents, inst->paramEventCount, inst->paramOverflow,
        &transport);
    au_v2_clear_render_staging(inst);
    if (processStatus != AU_PROCESS_OK && g_callbacks->finish_output_events)
        g_callbacks->finish_output_events(inst->rustCtx, AU_OUTPUT_INVALID);
    if (processStatus == AU_PROCESS_QUEUE_FULL)
        return kAudioUnitErr_MIDIOutputBufferFull;
    if (processStatus != AU_PROCESS_OK)
        return kAudioUnitErr_InvalidParameter;

    /* Drain the single sorted native lane. The legacy callback carries byte
     * MIDI/SysEx; the event-list block carries source UMP unchanged and the
     * Apple AU boundary owns any host-protocol conversion. */
    OSStatus midiOutputStatus = noErr;
    bool hostRefusedOutput = false;
    /* Events emitted with no host receiver (auval, or a host with no MIDI
     * out connected) are dropped: the plugin sees Unsupported, but the
     * audio render still succeeds. */
    bool noReceiver = false;
    const bool umpTimeValid =
        (inTimeStamp->mFlags & kAudioTimeStampSampleTimeValid) &&
        isfinite(inTimeStamp->mSampleTime) &&
        inTimeStamp->mSampleTime >= (double)INT64_MIN &&
        inTimeStamp->mSampleTime < (double)INT64_MAX &&
        trunc(inTimeStamp->mSampleTime) == inTimeStamp->mSampleTime;
    if ((inst->midiOutputCallback || inst->midiOutputEventListBlock) &&
        __atomic_load_n(&inst->sysexPacketBuf, __ATOMIC_ACQUIRE)) {
        uint32_t carriers = 0;
        if (inst->midiOutputCallback) carriers |= AU_NATIVE_CARRIER_BYTES;
        if (inst->midiOutputEventListBlock) carriers |= AU_NATIVE_CARRIER_UMP;
        g_callbacks->begin_output_events_v14(
            inst->rustCtx, carriers, inFrameCount,
            (uint32_t)inst->hostMIDIProtocol, UINT32_MAX,
            umpTimeValid ? 1u : 0u);
        for (;;) {
            AuNativeEvent ev = {0};
            uint32_t status = g_callbacks->next_output_event(inst->rustCtx, &ev);
            if (status == AU_OUTPUT_END) break;
            if (status == AU_OUTPUT_QUEUE_FULL) {
                midiOutputStatus = kAudioUnitErr_MIDIOutputBufferFull;
                break;
            }
            if (status == AU_OUTPUT_UNSUPPORTED) {
                midiOutputStatus = kAudioUnitErr_FormatNotSupported;
                break;
            }
            if (status != AU_OUTPUT_EMITTED) {
                midiOutputStatus = kAudioUnitErr_InvalidParameter;
                break;
            }

            if (ev.kind == AU_NATIVE_EVENT_UMP) {
                uint32_t messageType = (ev.words[0] >> 28) & 0x0Fu;
                if (!inst->midiOutputEventListBlock ||
                    (ev.protocol != kMIDIProtocol_1_0 &&
                     ev.protocol != kMIDIProtocol_2_0) ||
                    (inst->hostMIDIProtocol != kMIDIProtocol_1_0 &&
                     inst->hostMIDIProtocol != kMIDIProtocol_2_0) ||
                    ev.data_len != au_ump_word_count(ev.words[0]) ||
                    !au_ump_protocol_accepts((MIDIProtocolID)ev.protocol, messageType) ||
                    !umpTimeValid) {
                    midiOutputStatus = kAudioUnitErr_InvalidParameter;
                    break;
                }
                MIDIEventList *list = (MIDIEventList *)inst->sysexPacketBuf;
                MIDIEventPacket *packet = MIDIEventListInit(
                    list, (MIDIProtocolID)ev.protocol);
                if (!MIDIEventListAdd(list, inst->sysexPacketBufSize, packet,
                                      ev.sample_offset, ev.data_len, ev.words)) {
                    midiOutputStatus = kAudioUnitErr_MIDIOutputBufferFull;
                    break;
                }
                OSStatus sent = inst->midiOutputEventListBlock(
                    (AUEventSampleTime)inTimeStamp->mSampleTime,
                    (uint8_t)ev.port, list);
                if (sent != noErr) {
                    midiOutputStatus = sent;
                    hostRefusedOutput = true;
                    break;
                }
                continue;
            }

            const Byte *data = NULL;
            ByteCount len = 0;
            if (!inst->midiOutputCallback) {
                midiOutputStatus = kAudioUnitErr_FormatNotSupported;
                break;
            } else if (ev.kind == AU_NATIVE_EVENT_MIDI1 &&
                ev.data_len >= 1 && ev.data_len <= 3) {
                data = ev.midi;
                len = ev.data_len;
            } else if (ev.kind == AU_NATIVE_EVENT_SYSEX &&
                       ev.data_len <= inst->sysexFrameScratchSize - 2 &&
                       (ev.sysex || ev.data_len == 0)) {
                inst->sysexFrameScratch[0] = 0xF0;
                if (ev.data_len > 0) {
                    memcpy(inst->sysexFrameScratch + 1, ev.sysex, ev.data_len);
                }
                inst->sysexFrameScratch[ev.data_len + 1] = 0xF7;
                data = inst->sysexFrameScratch;
                len = ev.data_len + 2;
            } else {
                midiOutputStatus = kAudioUnitErr_InvalidParameter;
                break;
            }

            MIDIPacketList *pktList = (MIDIPacketList *)inst->sysexPacketBuf;
            MIDIPacket *pkt = MIDIPacketListInit(pktList);
            if (!MIDIPacketListAdd(pktList, inst->sysexPacketBufSize, pkt,
                                   ev.sample_offset, len, data)) {
                midiOutputStatus = kAudioUnitErr_MIDIOutputBufferFull;
                break;
            }
            OSStatus sent = inst->midiOutputCallback(inst->midiOutputUserData,
                                                     inTimeStamp, ev.port,
                                                     pktList);
            if (sent != noErr) {
                midiOutputStatus = sent;
                hostRefusedOutput = true;
                break;
            }
        }
    } else {
        /* Probe the Rust lane so a plugin that emitted events without a host
         * receiver observes queue unavailability on its next block. */
        g_callbacks->begin_output_events_v14(
            inst->rustCtx, 0, inFrameCount,
            (uint32_t)inst->hostMIDIProtocol, UINT32_MAX,
            umpTimeValid ? 1u : 0u);
        AuNativeEvent ev = {0};
        uint32_t status = g_callbacks->next_output_event(inst->rustCtx, &ev);
        if (status == AU_OUTPUT_INVALID)
            midiOutputStatus = kAudioUnitErr_InvalidParameter;
        else if (status != AU_OUTPUT_END)
            noReceiver = true;
    }

    if (midiOutputStatus == noErr) {
        uint32_t paramStatus = g_callbacks->commit_output_params(inst->rustCtx);
        if (paramStatus == AU_OUTPUT_QUEUE_FULL)
            midiOutputStatus = kAudioUnitErr_MIDIOutputBufferFull;
        else if (paramStatus == AU_OUTPUT_UNSUPPORTED)
            midiOutputStatus = kAudioUnitErr_FormatNotSupported;
        else if (paramStatus != AU_OUTPUT_END && paramStatus != AU_OUTPUT_EMITTED)
            midiOutputStatus = kAudioUnitErr_InvalidParameter;
    }

    if (g_callbacks->finish_output_events) {
        uint32_t status = AU_OUTPUT_EMITTED;
        if (hostRefusedOutput || midiOutputStatus == kAudioUnitErr_MIDIOutputBufferFull)
            status = AU_OUTPUT_QUEUE_FULL;
        else if (noReceiver || midiOutputStatus == kAudioUnitErr_FormatNotSupported)
            status = AU_OUTPUT_UNSUPPORTED;
        else if (midiOutputStatus != noErr)
            status = AU_OUTPUT_INVALID;
        g_callbacks->finish_output_events(inst->rustCtx, status);
    }

    au_copy_out(inst, ioData, numOut, inFrameCount);
    return midiOutputStatus;
}

// ---------------------------------------------------------------------------
// MIDI (instruments only)
// ---------------------------------------------------------------------------

/* Reserve `n` contiguous slots of the MIDI ring without any lock. Returns 0
 * when they don't fit. Slots below `midiAsyncRead` are free: the consumer
 * only advances it after copying them out. */
static int au_midi_ring_reserve(MooseAUv2 *inst, uint32_t n, uint32_t *outPos) {
    uint32_t w = __atomic_load_n(&inst->midiAsyncWrite, __ATOMIC_RELAXED);
    for (;;) {
        uint32_t r = __atomic_load_n(&inst->midiAsyncRead, __ATOMIC_ACQUIRE);
        uint32_t used = w - r;
        if (used > AU_MIDI_ASYNC_CAP) {
            // `w` is stale (read already moved past it); reload.
            w = __atomic_load_n(&inst->midiAsyncWrite, __ATOMIC_RELAXED);
            continue;
        }
        if (n > AU_MIDI_ASYNC_CAP - used) return 0;
        if (__atomic_compare_exchange_n(&inst->midiAsyncWrite, &w, w + n, true,
                                        __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
            *outPos = w;
            return 1;
        }
    }
}

/* Fill a reserved slot and publish it to the render thread. */
static void au_midi_ring_publish(MooseAUv2 *inst, uint32_t pos, const AuNativeEvent *ev) {
    inst->midiAsyncRing[pos & AU_MIDI_ASYNC_MASK] = *ev;
    __atomic_store_n(&inst->midiAsyncSeq[pos & AU_MIDI_ASYNC_MASK], pos + 1u, __ATOMIC_RELEASE);
}

static OSStatus au_v2_midi_event(void *self_, UInt32 status,
                                  UInt32 data1, UInt32 data2,
                                  UInt32 sampleOffset) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;

    if (status > UINT8_MAX || data1 > UINT8_MAX || data2 > UINT8_MAX) {
        return kAudioUnitErr_InvalidParameter;
    }

    AuNativeEvent ev;
    memset(&ev, 0, sizeof(ev));
    ev.sample_offset = sampleOffset;
    ev.kind = AU_NATIVE_EVENT_MIDI1;
    ev.data_len = 3;
    if ((status & 0xF0) == 0xC0 || (status & 0xF0) == 0xD0 ||
        status == 0xF1 || status == 0xF3) {
        ev.data_len = 2;
    } else if (status >= 0xF0 && status != 0xF2) {
        ev.data_len = 1;
    }
    ev.midi[0] = (uint8_t)status;
    ev.midi[1] = (uint8_t)data1;
    ev.midi[2] = (uint8_t)data2;
    ev.port = 0; /* AU v2 is single-stream MIDI input */

    if (au_on_audio_thread(inst)) {
        au_v2_take_pending_reset(inst);
        if (inst->midiCount >= 256u) {
            inst->midiOverflow = 1;
            return kAudioUnitErr_MIDIOutputBufferFull;
        }
        inst->midiBuffer[inst->midiCount++] = ev;
        return noErr;
    }

    uint32_t pos;
    if (!au_midi_ring_reserve(inst, 1, &pos)) return kAudioUnitErr_MIDIOutputBufferFull;
    au_midi_ring_publish(inst, pos, &ev);
    return noErr;
}

static uint32_t au_ump_word_count(uint32_t word0) {
    switch ((word0 >> 28) & 0x0Fu) {
        case 0x0: case 0x1: case 0x2: case 0x6: case 0x7:
            return 1;
        case 0x3: case 0x4: case 0x8: case 0x9: case 0xA:
            return 2;
        case 0xB: case 0xC:
            return 3;
        default:
            return 4;
    }
}

static int au_ump_protocol_accepts(MIDIProtocolID protocol, uint32_t messageType) {
    if (messageType == 0x2) return protocol == kMIDIProtocol_1_0;
    if (messageType == 0x4)
        return protocol == kMIDIProtocol_2_0;
    return protocol == kMIDIProtocol_1_0 || protocol == kMIDIProtocol_2_0;
}

/* kMusicDeviceMIDIEventListSelect (263). Preflight the complete variable-size
 * list before appending anything so malformed widths or queue exhaustion
 * cannot leave a partial native block staged for the next render. */
static OSStatus au_v2_midi_event_list(void *self_, UInt32 inOffsetSampleFrame,
                                      const MIDIEventList *eventList) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!eventList) return kAudio_ParamError;

    MIDIProtocolID protocol = eventList->protocol;
    MIDIProtocolID expected = g_descriptor->midi2_input
        ? kMIDIProtocol_2_0 : kMIDIProtocol_1_0;
    if (protocol != expected) return kAudioUnitErr_FormatNotSupported;

    uint32_t eventCount = 0;
    const MIDIEventPacket *packet = &eventList->packet[0];
    for (uint32_t packetIndex = 0; packetIndex < eventList->numPackets; packetIndex++) {
        if (packet->wordCount == 0 ||
            packet->timeStamp > (MIDITimeStamp)(UINT32_MAX - inOffsetSampleFrame))
            return kAudioUnitErr_InvalidParameter;
        uint32_t wordIndex = 0;
        while (wordIndex < packet->wordCount) {
            uint32_t messageType = (packet->words[wordIndex] >> 28) & 0x0Fu;
            uint32_t width = au_ump_word_count(packet->words[wordIndex]);
            if (width > packet->wordCount - wordIndex ||
                !au_ump_protocol_accepts(protocol, messageType))
                return kAudioUnitErr_InvalidParameter;
            if (eventCount == UINT32_MAX) return kAudioUnitErr_InvalidParameter;
            eventCount++;
            wordIndex += width;
        }
        packet = MIDIEventPacketNext(packet);
    }

    if (au_on_audio_thread(inst)) {
        au_v2_take_pending_reset(inst);
        if (eventCount > 256u - inst->midiCount) {
            inst->midiOverflow = 1;
            return kAudioUnitErr_MIDIOutputBufferFull;
        }
        packet = &eventList->packet[0];
        for (uint32_t packetIndex = 0; packetIndex < eventList->numPackets; packetIndex++) {
            uint32_t sampleOffset = inOffsetSampleFrame + (uint32_t)packet->timeStamp;
            uint32_t wordIndex = 0;
            while (wordIndex < packet->wordCount) {
                uint32_t width = au_ump_word_count(packet->words[wordIndex]);
                AuNativeEvent *ev = &inst->midiBuffer[inst->midiCount++];
                memset(ev, 0, sizeof(*ev));
                ev->sample_offset = sampleOffset;
                ev->port = 0;
                ev->kind = AU_NATIVE_EVENT_UMP;
                ev->protocol = (uint8_t)protocol;
                ev->data_len = width;
                for (uint32_t i = 0; i < width; i++)
                    ev->words[i] = packet->words[wordIndex + i];
                wordIndex += width;
            }
            packet = MIDIEventPacketNext(packet);
        }
        return noErr;
    }

    uint32_t cursor;
    if (!au_midi_ring_reserve(inst, eventCount, &cursor))
        return kAudioUnitErr_MIDIOutputBufferFull;
    packet = &eventList->packet[0];
    for (uint32_t packetIndex = 0; packetIndex < eventList->numPackets; packetIndex++) {
        uint32_t sampleOffset = inOffsetSampleFrame + (uint32_t)packet->timeStamp;
        uint32_t wordIndex = 0;
        while (wordIndex < packet->wordCount) {
            uint32_t width = au_ump_word_count(packet->words[wordIndex]);
            AuNativeEvent ev;
            memset(&ev, 0, sizeof(ev));
            ev.sample_offset = sampleOffset;
            ev.port = 0;
            ev.kind = AU_NATIVE_EVENT_UMP;
            ev.protocol = (uint8_t)protocol;
            ev.data_len = width;
            for (uint32_t i = 0; i < width; i++)
                ev.words[i] = packet->words[wordIndex + i];
            au_midi_ring_publish(inst, cursor++, &ev);
            wordIndex += width;
        }
        packet = MIDIEventPacketNext(packet);
    }
    return noErr;
}

/* kMusicDeviceSysExSelect handler. The host hands us one complete
 * SysEx message (0xF0-framed) per call, before the render pulls
 * audio. moose's EventBody::SysEx stores inner bytes only, so strip
 * the 0xF0 start / 0xF7 end framing. MusicDeviceSysEx carries no
 * timestamp, so the message lands at block start (sample_offset 0). */
static OSStatus au_v2_sysex(void *self_, const UInt8 *inData, UInt32 inLength) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!g_callbacks || !g_callbacks->push_sysex_input_native || !inst->rustCtx)
        return kAudioUnitErr_Uninitialized;
    if (!inData || inLength < 2 || inData[0] != 0xF0 ||
        inData[inLength - 1] != 0xF7)
        return kAudioUnitErr_InvalidParameter;
    const uint8_t *p = (const uint8_t *)inData;
    uint32_t n = inLength;
    p++;
    n -= 2;
    if (!g_callbacks->push_sysex_input_native(inst->rustCtx, 0, p, n)) {
        return kAudioUnitErr_TooManyFramesToProcess;
    }
    return noErr;
}

// ---------------------------------------------------------------------------
// Property listeners / render notify (stubs)
// ---------------------------------------------------------------------------

static OSStatus au_v2_add_property_listener(void *self_, AudioUnitPropertyID prop,
                                             AudioUnitPropertyListenerProc proc,
                                             void *userData) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!proc) return kAudioUnitErr_InvalidParameter;
    os_unfair_lock_lock(&inst->listenerLock);
    OSStatus result = noErr;
    if (au_v2_is_closing(inst)) {
        result = kAudioUnitErr_Uninitialized;
    } else if (inst->listenerCount == 32) {
        result = kAudio_MemFullError;
    } else {
        inst->listeners[inst->listenerCount].id = ++inst->nextListenerId;
        inst->listeners[inst->listenerCount].prop = prop;
        inst->listeners[inst->listenerCount].proc = proc;
        inst->listeners[inst->listenerCount].userData = userData;
        inst->listenerCount++;
    }
    os_unfair_lock_unlock(&inst->listenerLock);
    return result;
}

static OSStatus remove_property_listener(MooseAUv2 *inst, AudioUnitPropertyID prop,
                                         AudioUnitPropertyListenerProc proc,
                                         void *userData, bool matchUserData) {
    pthread_mutex_lock(&inst->listenerDispatch);
    os_unfair_lock_lock(&inst->listenerLock);
    for (uint32_t i = 0; i < inst->listenerCount;) {
        if (inst->listeners[i].prop == prop && inst->listeners[i].proc == proc &&
            (!matchUserData || inst->listeners[i].userData == userData)) {
            inst->listeners[i] = inst->listeners[--inst->listenerCount];
        } else {
            i++;
        }
    }
    os_unfair_lock_unlock(&inst->listenerLock);
    pthread_mutex_unlock(&inst->listenerDispatch);
    return noErr;
}

static OSStatus au_v2_remove_property_listener(void *self_, AudioUnitPropertyID prop,
                                                AudioUnitPropertyListenerProc proc) {
    return remove_property_listener(self_, prop, proc, NULL, false);
}

static OSStatus au_v2_remove_property_listener_with_data(void *self_, AudioUnitPropertyID prop,
                                                          AudioUnitPropertyListenerProc proc,
                                                          void *userData) {
    return remove_property_listener(self_, prop, proc, userData, true);
}

static OSStatus au_v2_add_render_notify(void *self_, AURenderCallback proc, void *userData) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    if (!proc) return kAudioUnitErr_InvalidParameter;
    os_unfair_lock_lock(&inst->renderNotifyLock);
    AuRenderNotify *freeSlot = NULL;
    for (uint32_t i = 0; i < 32; i++) {
        AuRenderNotify *slot = &inst->renderNotifies[i];
        uint64_t state = __atomic_load_n(&slot->state, __ATOMIC_ACQUIRE);
        if ((state & AU_RN_ACTIVE) && slot->proc == proc && slot->userData == userData) {
            os_unfair_lock_unlock(&inst->renderNotifyLock);
            return noErr;
        }
        if (!(state & AU_RN_FLAGS) && !freeSlot) freeSlot = slot;
    }
    if (!freeSlot) {
        os_unfair_lock_unlock(&inst->renderNotifyLock);
        return kAudio_MemFullError;
    }
    freeSlot->proc = proc;
    freeSlot->userData = userData;
    inst->nextRenderNotifyId += AU_RN_FLAGS + 1u;
    __atomic_store_n(&freeSlot->state, inst->nextRenderNotifyId | AU_RN_ACTIVE,
                     __ATOMIC_RELEASE);
    os_unfair_lock_unlock(&inst->renderNotifyLock);
    return noErr;
}

static OSStatus au_v2_remove_render_notify(void *self_, AURenderCallback proc, void *userData) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    AuRenderNotify *inFlight = NULL;
    uint64_t inFlightId = 0;
    os_unfair_lock_lock(&inst->renderNotifyLock);
    for (uint32_t i = 0; i < 32; i++) {
        AuRenderNotify *slot = &inst->renderNotifies[i];
        uint64_t state = __atomic_load_n(&slot->state, __ATOMIC_ACQUIRE);
        if (!(state & AU_RN_FLAGS) || slot->proc != proc || slot->userData != userData)
            continue;
        state = __atomic_fetch_and(&slot->state, ~AU_RN_ACTIVE, __ATOMIC_ACQ_REL);
        if ((state & AU_RN_CALLING) &&
            au_current_tid() != __atomic_load_n(&inst->renderNotifyThreadId, __ATOMIC_ACQUIRE)) {
            inFlight = slot;
            inFlightId = state & ~AU_RN_FLAGS;
        }
    }
    os_unfair_lock_unlock(&inst->renderNotifyLock);
    // Even a second concurrent remove must wait until the old call releases
    // its refcon. Leave the writer lock free for callbacks that edit the list.
    while (inFlight &&
           (__atomic_load_n(&inFlight->state, __ATOMIC_ACQUIRE) & ~AU_RN_ACTIVE) ==
               (inFlightId | AU_RN_CALLING)) {
        sched_yield();
    }
    return noErr;
}

// Capture registration order, then pin and recheck each slot before calling.
// Only one render dispatch at a time can hold a refcon on this instance.
static void au_v2_fire_render_notifies(MooseAUv2 *inst,
                                       AudioUnitRenderActionFlags action,
                                       AudioUnitRenderActionFlags *ioFlags,
                                       const AudioTimeStamp *ts, UInt32 bus,
                                       UInt32 frames, AudioBufferList *ioData) {
    uint64_t idle = 0;
    if (!__atomic_compare_exchange_n(&inst->renderNotifyThreadId, &idle, au_current_tid(),
                                     false, __ATOMIC_ACQ_REL, __ATOMIC_RELAXED))
        return;
    struct { AuRenderNotify *slot; uint64_t state; } local[32];
    uint32_t count = 0;
    for (uint32_t i = 0; i < 32; i++) {
        AuRenderNotify *slot = &inst->renderNotifies[i];
        uint64_t state = __atomic_load_n(&slot->state, __ATOMIC_RELAXED);
        if (!(state & AU_RN_ACTIVE)) continue;
        uint32_t pos = count++;
        while (pos > 0 && local[pos - 1].state > state) {
            local[pos] = local[pos - 1];
            pos--;
        }
        local[pos].slot = slot;
        local[pos].state = state;
    }
    for (uint32_t i = 0; i < count; i++) {
        AuRenderNotify *slot = local[i].slot;
        uint64_t state = local[i].state;
        if (!__atomic_compare_exchange_n(&slot->state, &state, state | AU_RN_CALLING,
                                         false, __ATOMIC_ACQUIRE, __ATOMIC_RELAXED))
            continue;
        AudioUnitRenderActionFlags f = (ioFlags ? *ioFlags : 0) | action;
        slot->proc(slot->userData, &f, ts, bus, frames, ioData);
        __atomic_fetch_and(&slot->state, ~AU_RN_CALLING, __ATOMIC_RELEASE);
    }
    __atomic_store_n(&inst->renderNotifyThreadId, 0u, __ATOMIC_RELEASE);
}

static OSStatus au_v2_render(void *self_, AudioUnitRenderActionFlags *ioFlags,
                             const AudioTimeStamp *inTimeStamp, UInt32 inBusNumber,
                             UInt32 inFrameCount, AudioBufferList *ioData) {
    MooseAUv2 *inst = (MooseAUv2 *)self_;
    uint64_t previous = __atomic_exchange_n(&inst->renderScopeThreadId, au_current_tid(),
                                             __ATOMIC_RELAXED);
    OSStatus status = au_v2_render_impl(self_, ioFlags, inTimeStamp, inBusNumber,
                                        inFrameCount, ioData);
    __atomic_store_n(&inst->renderScopeThreadId, previous, __ATOMIC_RELAXED);
    return status;
}

// ---------------------------------------------------------------------------
// Lookup - maps selectors to method function pointers
// ---------------------------------------------------------------------------

static AudioComponentMethod au_v2_lookup(SInt16 selector) {
    switch (selector) {
        case kAudioUnitInitializeSelect:
            return (AudioComponentMethod)au_v2_initialize;
        case kAudioUnitUninitializeSelect:
            return (AudioComponentMethod)au_v2_uninitialize;
        case kAudioUnitGetPropertyInfoSelect:
            return (AudioComponentMethod)au_v2_get_property_info;
        case kAudioUnitGetPropertySelect:
            return (AudioComponentMethod)au_v2_get_property;
        case kAudioUnitSetPropertySelect:
            return (AudioComponentMethod)au_v2_set_property;
        case kAudioUnitGetParameterSelect:
            return (AudioComponentMethod)au_v2_get_parameter;
        case kAudioUnitSetParameterSelect:
            return (AudioComponentMethod)au_v2_set_parameter;
        case kAudioUnitRenderSelect:
            return (AudioComponentMethod)au_v2_render;
        case kAudioUnitResetSelect:
            return (AudioComponentMethod)au_v2_reset;
        case kAudioUnitAddPropertyListenerSelect:
            return (AudioComponentMethod)au_v2_add_property_listener;
        case kAudioUnitRemovePropertyListenerSelect:
            return (AudioComponentMethod)au_v2_remove_property_listener;
        case kAudioUnitRemovePropertyListenerWithUserDataSelect:
            return (AudioComponentMethod)au_v2_remove_property_listener_with_data;
        case kAudioUnitScheduleParametersSelect:
            return (AudioComponentMethod)au_v2_schedule_parameters;
        case kAudioUnitAddRenderNotifySelect:
            return (AudioComponentMethod)au_v2_add_render_notify;
        case kAudioUnitRemoveRenderNotifySelect:
            return (AudioComponentMethod)au_v2_remove_render_notify;
        case kMusicDeviceMIDIEventSelect:
            return accepts_midi_input() ? (AudioComponentMethod)au_v2_midi_event : NULL;
        case 258: // kMusicDeviceSysExSelect
            return accepts_midi_input() ? (AudioComponentMethod)au_v2_sysex : NULL;
        case kMusicDeviceMIDIEventListSelect:
            return accepts_midi_input() ? (AudioComponentMethod)au_v2_midi_event_list : NULL;
        // Return NULL for optional selectors (system probes for capabilities)
        case 19: case 20: case 21: // misc component selectors
        case 513: case 514: // kAudioOutputUnitStart/Stop
        case 259: // kMusicDevicePrepareInstrumentSelect
        case 260: // kMusicDeviceReleaseInstrumentSelect
        case 261: // kMusicDeviceStartNoteSelect
        case 262: // kMusicDeviceStopNoteSelect
            return NULL;
        default:
            return NULL;
    }
}

// ---------------------------------------------------------------------------
// Factory function - exported symbol, referenced by Info.plist factoryFunction.
// Returns an AudioComponentPlugInInterface* (AU v2 interface). The
// real definition is in the consumer cdylib via the Rust `export_au!`
// macro - it forwards to `moose_au_v2_factory_bridge` defined below.
// ---------------------------------------------------------------------------

static void *moose_au_v2_factory(const AudioComponentDescription *desc) {
    (void)desc;
    // MooseAUv2 holds 64-byte aligned members; calloc only guarantees 16.
    size_t size = (sizeof(MooseAUv2) + 63u) & ~(size_t)63u;
    MooseAUv2 *inst = (MooseAUv2 *)aligned_alloc(64, size);
    if (!inst) return NULL;
    memset(inst, 0, size);

    inst->owners = 1;
    inst->interface.Open = au_v2_open;
    inst->interface.Close = au_v2_close;
    inst->interface.Lookup = au_v2_lookup;
    inst->interface.reserved = NULL;

    // The MIDI output buffers are allocated by ensure_midi_output_buffers.
    pthread_mutexattr_t attr;
    bool initialized = false;
    if (pthread_mutexattr_init(&attr) == 0) {
        initialized = pthread_mutexattr_settype(&attr, PTHREAD_MUTEX_RECURSIVE) == 0 &&
                      pthread_mutex_init(&inst->listenerDispatch, &attr) == 0;
        pthread_mutexattr_destroy(&attr);
    }
    if (!initialized) {
        free(inst);
        return NULL;
    }

    return &inst->interface;
}

// Called from the Rust-exported MooseAUFactory symbol.
void *moose_au_v2_factory_bridge(const void *desc) {
    return moose_au_v2_factory((const AudioComponentDescription *)desc);
}
