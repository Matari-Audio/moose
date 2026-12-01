/*
 * Hostile-host driver for the real AU v2 C shim, built against
 * fake_audiotoolbox.h and run under ASan + UBSan by tests/au_shim_sanitized.rs.
 *
 * The shim source is included directly so a case can reach its static
 * functions and poke MooseAUv2 fields the way a misbehaving host or a
 * future regression would. Each case names the bug it guards; reintroducing
 * that bug fails a CHECK or trips a sanitizer.
 */
#include "../../shim/au_v2_shim.c"

#include <stdatomic.h>

/* Defined in au_shim_common.c. */
void moose_au_register_v3(const AuPluginDescriptor *descriptor, const AuCallbacks *callbacks);

static int g_failures;
#define CHECK(c)                                                              \
    do {                                                                      \
        if (!(c)) {                                                           \
            fprintf(stderr, "%s:%d: CHECK failed: %s\n", __FILE__, __LINE__,  \
                    #c);                                                      \
            g_failures++;                                                     \
        }                                                                     \
    } while (0)

/* ------------------------------------------------------------------------ */
/* Fake plugin behind g_callbacks                                            */
/* ------------------------------------------------------------------------ */

typedef struct {
    MooseAuHostSink sink;
} FakeCtx;

#define MAX_SEEN 1024
static atomic_uint g_process_calls;
static atomic_uint g_last_num_events;
static uint8_t g_seen_events[MAX_SEEN][2]; /* midi[1], midi[2] of delivered events */
static uint32_t g_seen_count;
static double g_params[16];
static uint32_t g_process_status = AU_PROCESS_OK;
static atomic_uint g_last_num_param_events;
static AuParamEventV2 g_last_param_events[8];

static void *fake_create_with_sink(const MooseAuHostSink *sink) {
    FakeCtx *ctx = calloc(1, sizeof(*ctx));
    ctx->sink = *sink;
    return ctx;
}

static void fake_destroy(void *ctx) {
    FakeCtx *c = ctx;
    if (c->sink.release_user_data) c->sink.release_user_data(c->sink.user_data);
    free(c);
}

static void fake_reset(void *ctx, double sr, uint32_t mf) { (void)ctx; (void)sr; (void)mf; }
static void fake_set_active(void *ctx, uint32_t a) { (void)ctx; (void)a; }
static double fake_get(void *ctx, uint32_t id) { (void)ctx; return id < 16 ? g_params[id] : 0.0; }
static void fake_set(void *ctx, uint32_t id, double v) { (void)ctx; if (id < 16) g_params[id] = v; }

static uint32_t fake_process(void *ctx, const float **in, float **out, uint32_t nin,
                             uint32_t nout, uint32_t inActive, uint32_t outActive,
                             uint32_t frames, const AuNativeEvent *ev, uint32_t nev,
                             uint32_t inOverflow, const AuParamEventV2 *pev, uint32_t npev,
                             uint32_t pOverflow, const AuTransportSnapshot *t) {
    (void)ctx; (void)in; (void)nin; (void)inActive; (void)outActive; (void)inOverflow;
    (void)pOverflow; (void)t;
    atomic_fetch_add(&g_process_calls, 1);
    atomic_store(&g_last_num_events, nev);
    atomic_store(&g_last_num_param_events, npev);
    for (uint32_t i = 0; i < npev && i < 8; i++) g_last_param_events[i] = pev[i];
    for (uint32_t i = 0; i < nev && g_seen_count < MAX_SEEN; i++) {
        g_seen_events[g_seen_count][0] = ev[i].midi[1];
        g_seen_events[g_seen_count][1] = ev[i].midi[2];
        g_seen_count++;
    }
    for (uint32_t c = 0; c < nout; c++)
        for (uint32_t i = 0; i < frames; i++) out[c][i] = 0.5f;
    return g_process_status;
}

static void fake_begin_out(void *ctx, uint32_t a, uint32_t b, uint32_t c, uint32_t d, uint32_t e) {
    (void)ctx; (void)a; (void)b; (void)c; (void)d; (void)e;
}
static uint32_t fake_next_out(void *ctx, AuNativeEvent *out) { (void)ctx; (void)out; return AU_OUTPUT_END; }
static uint32_t fake_commit(void *ctx) { (void)ctx; return AU_OUTPUT_END; }
static void fake_finish(void *ctx, uint32_t s) { (void)ctx; (void)s; }

static uint32_t g_param_ids[4] = {1, 2, 3};
static uint32_t g_param_id_count = 3;
static uint32_t fake_param_ids(void *ctx, uint32_t *out, uint32_t cap) {
    (void)ctx;
    for (uint32_t i = 0; out && i < cap && i < g_param_id_count; i++) out[i] = g_param_ids[i];
    return g_param_id_count;
}

static const AuCallbacks g_fake_callbacks = {
    .abi_version = MOOSE_AU_ABI_VERSION,
    .destroy = fake_destroy,
    .reset = fake_reset,
    .param_get_value = fake_get,
    .param_set_value = fake_set,
    .create_with_sink = fake_create_with_sink,
    .set_active = fake_set_active,
    .process_native_v13 = fake_process,
    .begin_output_events_v14 = fake_begin_out,
    .next_output_event = fake_next_out,
    .commit_output_params = fake_commit,
    .finish_output_events = fake_finish,
    .param_ids = fake_param_ids,
};

static AuPluginDescriptor g_desc = {
    .component_type = {'a', 'u', 'f', 'x'},
    .component_subtype = {'h', 's', 't', 'l'},
    .component_manufacturer = {'M', 'o', 'o', 's'},
    .name = "Hostile",
    .vendor = "moose",
    .num_inputs = 2,
    .num_outputs = 2,
    .bypass_param_id = UINT32_MAX,
    .accepts_midi_in = 1,
};

void moose_au_rust_param_snapshot_begin(const void *ctx) { (void)ctx; }
void moose_au_rust_param_snapshot_end(void) {}

/* ------------------------------------------------------------------------ */
/* Host helpers                                                              */
/* ------------------------------------------------------------------------ */

static void configure(uint32_t in, uint32_t out, uint32_t bypassParam) {
    g_desc.num_inputs = in;
    g_desc.num_outputs = out;
    g_desc.bypass_param_id = bypassParam;
}

static MooseAUv2 *open_unit(void) {
    AudioComponentPlugInInterface *iface = moose_au_v2_factory_bridge(NULL);
    CHECK(iface != NULL);
    CHECK(iface->Open(iface, iface) == noErr);
    return (MooseAUv2 *)iface;
}

static void close_unit(MooseAUv2 *u) { u->interface.Close(u); }

static OSStatus set_u32(MooseAUv2 *u, AudioUnitPropertyID p, UInt32 v) {
    return au_v2_set_property(u, p, kAudioUnitScope_Global, 0, &v, sizeof(v));
}

static OSStatus set_f64(MooseAUv2 *u, AudioUnitPropertyID p, Float64 v) {
    return au_v2_set_property(u, p, kAudioUnitScope_Global, 0, &v, sizeof(v));
}

static const AudioTimeStamp g_ts = {.mSampleTime = 0.0, .mFlags = kAudioTimeStampSampleTimeValid};

/* Heap AudioBufferList with `n` buffers of `bytes` each (NULL data when 0). */
static AudioBufferList *make_abl(UInt32 n, UInt32 bytes) {
    AudioBufferList *abl = calloc(1, sizeof(AudioBufferList) + sizeof(AudioBuffer) * n);
    abl->mNumberBuffers = n;
    for (UInt32 c = 0; c < n; c++) {
        abl->mBuffers[c].mNumberChannels = 1;
        abl->mBuffers[c].mDataByteSize = bytes;
        abl->mBuffers[c].mData = bytes ? calloc(1, bytes) : NULL;
    }
    return abl;
}

static void free_abl(AudioBufferList *abl) {
    for (UInt32 c = 0; c < abl->mNumberBuffers; c++) free(abl->mBuffers[c].mData);
    free(abl);
}

static OSStatus render(MooseAUv2 *u, UInt32 frames, AudioBufferList *abl) {
    AudioUnitRenderActionFlags flags = 0;
    return au_v2_render(u, &flags, &g_ts, 0, frames, abl);
}

static float g_input_value = 0.25f;
static OSStatus g_input_status = noErr;
static OSStatus input_fill(void *ref, AudioUnitRenderActionFlags *f, const AudioTimeStamp *ts,
                           UInt32 bus, UInt32 frames, AudioBufferList *io) {
    (void)ref; (void)f; (void)ts; (void)bus;
    for (UInt32 c = 0; c < io->mNumberBuffers; c++)
        for (UInt32 i = 0; i < frames; i++) ((float *)io->mBuffers[c].mData)[i] = g_input_value;
    return g_input_status;
}

/* Redirects mData to a 16-byte buffer and honestly reports its size. */
static float g_short_input[4] = {1, 2, 3, 4};
static OSStatus input_short(void *ref, AudioUnitRenderActionFlags *f, const AudioTimeStamp *ts,
                            UInt32 bus, UInt32 frames, AudioBufferList *io) {
    (void)ref; (void)f; (void)ts; (void)bus; (void)frames;
    for (UInt32 c = 0; c < io->mNumberBuffers; c++) {
        io->mBuffers[c].mData = g_short_input;
        io->mBuffers[c].mDataByteSize = sizeof(g_short_input);
    }
    return noErr;
}

static void set_input(MooseAUv2 *u, AURenderCallback proc) {
    AURenderCallbackStruct cb = {proc, NULL};
    CHECK(au_v2_set_property(u, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0,
                             &cb, sizeof(cb)) == noErr);
}

/* ------------------------------------------------------------------------ */
/* Cases                                                                     */
/* ------------------------------------------------------------------------ */

/* MaximumFramesPerSlice / StreamFormat / SampleRate changes while
 * initialized used to resize nothing and let render write past the buffers
 * Initialize allocated. */
static void case_live_format_changes_rejected_while_initialized(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 256) == noErr);
    CHECK(au_v2_initialize(u) == noErr);

    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 4096) == kAudioUnitErr_Initialized);
    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 256) == noErr);
    CHECK(set_f64(u, kAudioUnitProperty_SampleRate, 96000.0) == kAudioUnitErr_Initialized);
    CHECK(set_f64(u, kAudioUnitProperty_SampleRate, u->sampleRate) == noErr);
    AudioStreamBasicDescription wide;
    build_asbd(&wide, u->sampleRate, 2);
    wide.mSampleRate = 48000.0;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0,
                             &wide, sizeof(wide)) == kAudioUnitErr_Initialized);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0,
                             &u->outputFormat, sizeof(wide)) == noErr);
    UInt32 size = 0;
    Boolean writable = true;
    CHECK(au_v2_get_property_info(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0,
                                  &size, &writable) == noErr);
    CHECK(!writable);

    /* Defense in depth: even if a property slips through, render bounds by
     * what was allocated, never by the live values. */
    AudioBufferList *big = make_abl(2, 4096 * sizeof(float));
    u->maxFramesPerSlice = 4096;
    CHECK(render(u, 4096, big) == kAudioUnitErr_TooManyFramesToProcess);
    u->maxFramesPerSlice = 256;
    u->outputFormat.mChannelsPerFrame = 8;
    CHECK(render(u, 256, big) == kAudioUnitErr_FormatNotSupported);
    u->outputFormat.mChannelsPerFrame = 2;
    CHECK(render(u, 256, big) == noErr);
    CHECK(((float *)big->mBuffers[1].mData)[255] == 0.5f);

    /* Uninitialized, the new size is accepted and the buffers follow. */
    CHECK(au_v2_uninitialize(u) == noErr);
    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 4096) == noErr);
    CHECK(au_v2_initialize(u) == noErr);
    /* Render shrinks mDataByteSize to the slice it wrote; hosts reset it. */
    for (UInt32 c = 0; c < big->mNumberBuffers; c++)
        big->mBuffers[c].mDataByteSize = 4096 * sizeof(float);
    CHECK(render(u, 4096, big) == noErr);
    CHECK(((float *)big->mBuffers[0].mData)[4095] == 0.5f);
    free_abl(big);
    close_unit(u);
}

/* Fixed-size property reads/writes used to trust *ioSize / inSize and
 * the host's buffers; each short buffer here is exactly as large as the
 * host claims, so any over-read / over-write trips ASan. */
static void case_null_and_short_buffers(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    static const AudioUnitPropertyID fixed[] = {
        kAudioUnitProperty_SampleRate,     kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitProperty_ElementCount,   kAudioUnitProperty_LastRenderError,
        kAudioUnitProperty_BypassEffect,   kAudioUnitProperty_InPlaceProcessing,
        kAudioUnitProperty_OfflineRender,  kAudioUnitProperty_ShouldAllocateBuffer,
        kAudioUnitProperty_Latency,        kAudioUnitProperty_TailTime,
        kAudioUnitProperty_SupportsMPE,    kAudioUnitProperty_StreamFormat,
    };
    for (size_t i = 0; i < sizeof(fixed) / sizeof(fixed[0]); i++) {
        AudioUnitScope scope = fixed[i] == kAudioUnitProperty_StreamFormat
            ? kAudioUnitScope_Output : kAudioUnitScope_Global;
        uint8_t *one = malloc(1);
        UInt32 size = 1;
        CHECK(au_v2_get_property(u, fixed[i], scope, 0, one, &size) ==
              kAudioUnitErr_InvalidPropertyValue);
        CHECK(au_v2_get_property(u, fixed[i], scope, 0, one, NULL) == kAudio_ParamError);
        free(one);
        size = 0;
        CHECK(au_v2_get_property(u, fixed[i], scope, 0, NULL, &size) == noErr);
        CHECK(size > 1);
    }

    static const AudioUnitPropertyID writes[] = {
        kAudioUnitProperty_SampleRate, kAudioUnitProperty_MaximumFramesPerSlice,
        kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_MakeConnection,
        kAudioUnitProperty_StreamFormat, kAudioUnitProperty_OfflineRender,
    };
    for (size_t i = 0; i < sizeof(writes) / sizeof(writes[0]); i++) {
        AudioUnitScope scope = (writes[i] == kAudioUnitProperty_SetRenderCallback ||
                                writes[i] == kAudioUnitProperty_MakeConnection ||
                                writes[i] == kAudioUnitProperty_StreamFormat)
            ? kAudioUnitScope_Input : kAudioUnitScope_Global;
        uint8_t *one = calloc(1, 1);
        CHECK(au_v2_set_property(u, writes[i], scope, 0, one, 1) ==
              kAudioUnitErr_InvalidPropertyValue);
        CHECK(au_v2_set_property(u, writes[i], scope, 0, NULL, 4) == kAudio_ParamError);
        free(one);
    }

    CHECK(au_v2_get_parameter(u, 0, kAudioUnitScope_Global, 0, NULL) == kAudio_ParamError);
    CHECK(au_v2_schedule_parameters(u, NULL, 3) == kAudio_ParamError);

    CHECK(au_v2_initialize(u) == noErr);
    AudioUnitRenderActionFlags flags = 0;
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    CHECK(au_v2_render(u, &flags, &g_ts, 0, 64, NULL) == kAudio_ParamError);
    CHECK(au_v2_render(u, &flags, NULL, 0, 64, abl) == kAudio_ParamError);
    free_abl(abl);

    /* A host buffer smaller than the slice it asks for. */
    AudioBufferList *tiny = make_abl(2, 16);
    CHECK(render(u, 64, tiny) == kAudio_ParamError);
    free_abl(tiny);

    /* An input source that redirects to a shorter buffer: the shim copies
     * only the bytes the source reports and zero-fills the rest. */
    set_input(u, input_short);
    AudioBufferList *out = make_abl(2, 64 * sizeof(float));
    g_process_status = AU_PROCESS_OK;
    CHECK(render(u, 64, out) == noErr);
    close_unit(u);
    free_abl(out);
}

static void push_midi(MooseAUv2 *u, uint8_t a, uint8_t b) {
    CHECK(au_v2_midi_event(u, 0x90, a, b, 0) == noErr);
}

typedef struct {
    MooseAUv2 *u;
    int pushes;
    int resets;
    uint8_t tag;
} OffThreadArgs;

static void *off_thread(void *p) {
    OffThreadArgs *a = p;
    for (int i = 0; i < a->pushes; i++) push_midi(a->u, a->tag, (uint8_t)i);
    for (int i = 0; i < a->resets; i++) au_v2_reset(a->u, kAudioUnitScope_Global, 0);
    return NULL;
}

/* An off-thread AudioUnitReset used to zero the render thread's staging
 * counters and move the ring's read index under the consumer's feet. It
 * must only raise a flag the next render drains. */
static void case_off_thread_reset_is_flag_drained_by_render(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(au_v2_initialize(u) == noErr);
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    CHECK(render(u, 64, abl) == noErr); /* this thread is now the audio thread */

    push_midi(u, 1, 1);
    push_midi(u, 1, 2);
    CHECK(u->midiCount == 2);

    pthread_t t;
    OffThreadArgs args = {u, 2, 1, 9};
    pthread_create(&t, NULL, off_thread, &args);
    pthread_join(t, NULL);
    CHECK(u->midiCount == 2); /* the reset thread left render-owned state alone */
    CHECK(__atomic_load_n(&u->resetPending, __ATOMIC_ACQUIRE) == 1u);

    CHECK(render(u, 64, abl) == noErr);
    CHECK(atomic_load(&g_last_num_events) == 0); /* staged + ring dropped at block start */
    CHECK(u->resetPending == 0u);

    /* MIDI after the drain is delivered normally. */
    args = (OffThreadArgs){u, 3, 0, 7};
    pthread_create(&t, NULL, off_thread, &args);
    pthread_join(t, NULL);
    CHECK(render(u, 64, abl) == noErr);
    CHECK(atomic_load(&g_last_num_events) == 3);

    /* An on-thread reset drains immediately. */
    push_midi(u, 2, 2);
    au_v2_reset(u, kAudioUnitScope_Global, 0);
    CHECK(u->midiCount == 0);
    CHECK(u->resetPending == 0u);
    free_abl(abl);
    close_unit(u);
}

typedef struct {
    MooseAUv2 *u;
    atomic_int *stop;
} RenderArgs;

static void *render_thread(void *p) {
    RenderArgs *a = p;
    AudioBufferList *abl = make_abl(2, 128 * sizeof(float));
    for (int i = 0; i < 3000; i++) {
        /* May hit a full ring before the first render; that is fine here. */
        au_v2_midi_event(a->u, 0x90, 3, (uint8_t)(i & 0x7F), 0);
        render(a->u, 128, abl);
    }
    atomic_store(a->stop, 1);
    free_abl(abl);
    return NULL;
}

static void *reset_thread(void *p) {
    RenderArgs *a = p;
    int i = 0;
    while (!atomic_load(a->stop)) {
        au_v2_midi_event(a->u, 0x90, 4, (uint8_t)(i++ & 0x7F), 0);
        au_v2_reset(a->u, kAudioUnitScope_Global, 0);
    }
    return NULL;
}

/* Concurrent AudioUnitReset + render + MIDI from both sides: no sanitizer
 * report, and the render-owned counters stay in range. */
static void case_concurrent_reset_and_render(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 128) == noErr);
    CHECK(au_v2_initialize(u) == noErr);
    atomic_int stop = 0;
    RenderArgs args = {u, &stop};
    pthread_t r, s;
    pthread_create(&r, NULL, render_thread, &args);
    pthread_create(&s, NULL, reset_thread, &args);
    pthread_join(r, NULL);
    pthread_join(s, NULL);
    CHECK(u->midiCount <= 256u);
    CHECK(u->midiAsyncWrite - u->midiAsyncRead <= AU_MIDI_ASYNC_CAP);
    close_unit(u);
}

typedef struct {
    MooseAUv2 *u;
    uint8_t tag;
} ProducerArgs;

static void *producer(void *p) {
    ProducerArgs *a = p;
    for (int i = 0; i < 60; i++) push_midi(a->u, a->tag, (uint8_t)i);
    return NULL;
}

/* Before the first render (and after Uninitialize) audioThreadId is 0, so
 * audio-thread MIDI used to take the off-thread os_unfair_lock and could
 * block behind a CoreMIDI producer. The ring is now lock-free: no lock
 * acquisitions, and concurrent producers lose and duplicate nothing. */
static void case_pre_render_midi_never_locks(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(au_v2_initialize(u) == noErr);
    CHECK(u->audioThreadId == 0);

    fake_os_unfair_lock_acquisitions = 0;
    push_midi(u, 5, 0);
    push_midi(u, 5, 1);
    MIDIEventList list = {.protocol = kMIDIProtocol_1_0, .numPackets = 1};
    list.packet[0].wordCount = 1;
    list.packet[0].words[0] = 0x20903C40u; /* MIDI 1.0 channel voice: note on */
    CHECK(au_v2_midi_event_list(u, 0, &list) == noErr);
    CHECK(fake_os_unfair_lock_acquisitions == 0);

    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    CHECK(render(u, 64, abl) == noErr);
    CHECK(atomic_load(&g_last_num_events) == 3);

    /* Back to "no audio thread known": four producers race the ring. */
    CHECK(au_v2_uninitialize(u) == noErr);
    CHECK(au_v2_initialize(u) == noErr);
    pthread_t t[4];
    ProducerArgs args[4];
    for (int i = 0; i < 4; i++) {
        args[i] = (ProducerArgs){u, (uint8_t)(10 + i)};
        pthread_create(&t[i], NULL, producer, &args[i]);
    }
    for (int i = 0; i < 4; i++) pthread_join(t[i], NULL);
    g_seen_count = 0;
    CHECK(render(u, 64, abl) == noErr);
    CHECK(g_seen_count == 240);
    for (int p = 0; p < 4; p++) {
        for (int i = 0; i < 60; i++) {
            int hits = 0;
            for (uint32_t k = 0; k < g_seen_count; k++)
                hits += g_seen_events[k][0] == 10 + p && g_seen_events[k][1] == i;
            CHECK(hits == 1);
        }
    }
    free_abl(abl);
    close_unit(u);
}

static int g_pre, g_post, g_post_error;
static OSStatus count_notify(void *ref, AudioUnitRenderActionFlags *f, const AudioTimeStamp *ts,
                             UInt32 bus, UInt32 frames, AudioBufferList *io) {
    (void)ref; (void)ts; (void)bus; (void)frames; (void)io;
    if (*f & kAudioUnitRenderAction_PreRender) g_pre++;
    if (*f & kAudioUnitRenderAction_PostRender) g_post++;
    if (*f & kAudioUnitRenderAction_PostRenderError) g_post_error++;
    return noErr;
}

/* PostRender used to be skipped on every early error return after
 * PreRender fired, and LastRenderError always read noErr. */
static void case_render_notify_symmetry_and_last_render_error(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(au_v2_initialize(u) == noErr);
    CHECK(au_v2_add_render_notify(u, count_notify, NULL) == noErr);
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    OSStatus last = 1;
    UInt32 size = sizeof(last);

    g_pre = g_post = g_post_error = 0;
    CHECK(render(u, 64, abl) == noErr);
    CHECK(g_pre == 1 && g_post == 1 && g_post_error == 0);

    /* Failing input pull. */
    set_input(u, input_fill);
    g_input_status = -1234;
    g_pre = g_post = g_post_error = 0;
    CHECK(render(u, 64, abl) == -1234);
    CHECK(g_pre == 1 && g_post == 1 && g_post_error == 1);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == -1234);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == noErr); /* cleared on read */
    g_input_status = noErr;

    /* Failing plugin process. */
    g_process_status = AU_PROCESS_INVALID;
    g_pre = g_post = g_post_error = 0;
    CHECK(render(u, 64, abl) == kAudioUnitErr_InvalidParameter);
    CHECK(g_pre == 1 && g_post == 1 && g_post_error == 1);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == kAudioUnitErr_InvalidParameter);
    g_process_status = AU_PROCESS_OK;

    /* A success does not overwrite a pending error. */
    g_process_status = AU_PROCESS_QUEUE_FULL;
    CHECK(render(u, 64, abl) == kAudioUnitErr_MIDIOutputBufferFull);
    g_process_status = AU_PROCESS_OK;
    CHECK(render(u, 64, abl) == noErr);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == kAudioUnitErr_MIDIOutputBufferFull);
    free_abl(abl);
    close_unit(u);
}

static UInt32 get_bypass(MooseAUv2 *u, OSStatus *st) {
    UInt32 v = 99, size = sizeof(v);
    *st = au_v2_get_property(u, kAudioUnitProperty_BypassEffect, kAudioUnitScope_Global, 0, &v,
                             &size);
    return v;
}

/* BypassEffect was advertised writable for instruments with nothing to
 * bypass, and without an IS_BYPASS param a set was silently dropped. */
static void case_bypass_effect(void) {
    OSStatus st;
    UInt32 size = 0;
    Boolean writable = false;

    /* Instrument, no bypass param: property absent. */
    configure(0, 2, UINT32_MAX);
    MooseAUv2 *inst = open_unit();
    CHECK(au_v2_get_property_info(inst, kAudioUnitProperty_BypassEffect, kAudioUnitScope_Global,
                                  0, &size, &writable) == kAudioUnitErr_InvalidProperty);
    CHECK(set_u32(inst, kAudioUnitProperty_BypassEffect, 1) == kAudioUnitErr_InvalidProperty);
    close_unit(inst);

    /* Effect, no bypass param: the shim round-trips and passes through. */
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *fx = open_unit();
    CHECK(au_v2_get_property_info(fx, kAudioUnitProperty_BypassEffect, kAudioUnitScope_Global, 0,
                                  &size, &writable) == noErr);
    CHECK(writable);
    CHECK(au_v2_initialize(fx) == noErr);
    set_input(fx, input_fill);
    g_input_value = 0.25f;
    CHECK(set_u32(fx, kAudioUnitProperty_BypassEffect, 1) == noErr);
    CHECK(get_bypass(fx, &st) == 1 && st == noErr);
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    unsigned before = atomic_load(&g_process_calls);
    CHECK(render(fx, 64, abl) == noErr);
    CHECK(atomic_load(&g_process_calls) == before); /* plugin not called */
    CHECK(((float *)abl->mBuffers[0].mData)[0] == 0.25f);
    CHECK(((float *)abl->mBuffers[1].mData)[63] == 0.25f);
    CHECK(set_u32(fx, kAudioUnitProperty_BypassEffect, 0) == noErr);
    CHECK(get_bypass(fx, &st) == 0 && st == noErr);
    CHECK(render(fx, 64, abl) == noErr);
    CHECK(atomic_load(&g_process_calls) == before + 1);
    CHECK(((float *)abl->mBuffers[0].mData)[0] == 0.5f);
    free_abl(abl);
    close_unit(fx);

    /* Effect with an IS_BYPASS param: routed through the param. */
    configure(2, 2, 7);
    MooseAUv2 *p = open_unit();
    g_params[7] = 0.0;
    CHECK(set_u32(p, kAudioUnitProperty_BypassEffect, 1) == noErr);
    CHECK(g_params[7] == 1.0);
    CHECK(get_bypass(p, &st) == 1 && st == noErr);
    close_unit(p);
}

/* ParameterStringFromValue / ValueFromString are GetProperty queries;
 * GetPropertyInfo used to report them writable. */
static void case_string_value_props_are_read_only(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    UInt32 size = 0;
    Boolean writable = true;
    CHECK(au_v2_get_property_info(u, kAudioUnitProperty_ParameterStringFromValue,
                                  kAudioUnitScope_Global, 0, &size, &writable) == noErr);
    CHECK(!writable);
    writable = true;
    CHECK(au_v2_get_property_info(u, kAudioUnitProperty_ParameterValueFromString,
                                  kAudioUnitScope_Global, 0, &size, &writable) == noErr);
    CHECK(!writable);
    close_unit(u);
}

/* SupportsMPE, ClassInfoFromDocument, SupportedChannelLayoutTags and
 * AudioChannelLayout matching the declared bus widths. */
static void case_mpe_document_and_channel_layouts(void) {
    configure(1, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    UInt32 size = 0, v = 99;
    Boolean writable = true;

    size = sizeof(v);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_SupportsMPE, kAudioUnitScope_Global, 0, &v,
                             &size) == noErr);
    CHECK(v == 0);
    CHECK(au_v2_get_property_info(u, kAudioUnitProperty_ClassInfoFromDocument,
                                  kAudioUnitScope_Global, 0, &size, &writable) == noErr);
    CHECK(writable && size == sizeof(CFPropertyListRef));

    UInt32 tags[4] = {0};
    size = sizeof(tags);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_SupportedChannelLayoutTags,
                             kAudioUnitScope_Output, 0, tags, &size) == noErr);
    CHECK(size == 2 * sizeof(UInt32));
    CHECK(tags[0] == kAudioChannelLayoutTag_Stereo);
    CHECK(tags[1] == (kAudioChannelLayoutTag_DiscreteInOrder | 2u));
    size = sizeof(tags);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_SupportedChannelLayoutTags,
                             kAudioUnitScope_Input, 0, tags, &size) == noErr);
    CHECK(size >= sizeof(UInt32) && tags[0] == kAudioChannelLayoutTag_Mono);
    CHECK(au_v2_get_property_info(u, kAudioUnitProperty_SupportedChannelLayoutTags,
                                  kAudioUnitScope_Global, 0, &size, &writable) ==
          kAudioUnitErr_InvalidScope);

    AudioChannelLayout layout;
    memset(&layout, 0, sizeof(layout));
    size = sizeof(layout);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             &layout, &size) == noErr);
    CHECK(layout.mChannelLayoutTag == kAudioChannelLayoutTag_Stereo);
    layout.mChannelLayoutTag = kAudioChannelLayoutTag_DiscreteInOrder | 2u;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             &layout, sizeof(layout)) == noErr);
    memset(&layout, 0, sizeof(layout));
    size = sizeof(layout);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             &layout, &size) == noErr);
    CHECK(layout.mChannelLayoutTag == (kAudioChannelLayoutTag_DiscreteInOrder | 2u));
    layout.mChannelLayoutTag = kAudioChannelLayoutTag_Mono; /* wrong width for this bus */
    CHECK(au_v2_set_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             &layout, sizeof(layout)) == kAudioUnitErr_InvalidPropertyValue);
    close_unit(u);
}

/* Jester B P1 #5: `AudioUnitReset` (off the audio thread) followed by the
 * host's downbeat ScheduleParameters + MIDIEvent and then Render used to
 * wipe the downbeat: render drained the reset flag after those calls had
 * staged their events. Pre-reset events must still go, and so must ring
 * MIDI queued before the reset, but MIDI queued after it survives. */
static void case_reset_keeps_downbeat_events(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(au_v2_initialize(u) == noErr);
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    CHECK(render(u, 64, abl) == noErr); /* this thread is now the audio thread */

    /* Pre-reset: staged on the audio thread, and queued off-thread. */
    push_midi(u, 0x11, 1);
    AudioUnitParameterEvent stale = {.parameter = 2, .eventType = kParameterEvent_Immediate};
    stale.eventValues.immediate.value = 0.1f;
    CHECK(au_v2_schedule_parameters(u, &stale, 1) == noErr);
    pthread_t t;
    OffThreadArgs before = {u, 2, 1, 0x22}; /* two ring notes, then the reset */
    pthread_create(&t, NULL, off_thread, &before);
    pthread_join(t, NULL);
    CHECK(__atomic_load_n(&u->resetPending, __ATOMIC_ACQUIRE) == 1u);
    OffThreadArgs after = {u, 1, 0, 0x33}; /* CoreMIDI note after the reset */
    pthread_create(&t, NULL, off_thread, &after);
    pthread_join(t, NULL);

    /* The host's downbeat: bar-1 automation and the first note. */
    AudioUnitParameterEvent downbeat = {.parameter = 3, .eventType = kParameterEvent_Immediate};
    downbeat.eventValues.immediate.value = 0.9f;
    CHECK(au_v2_schedule_parameters(u, &downbeat, 1) == noErr);
    CHECK(u->resetPending == 0u); /* applied before staging, not by render */
    push_midi(u, 0x44, 1);

    g_seen_count = 0;
    CHECK(render(u, 64, abl) == noErr);
    CHECK(atomic_load(&g_last_num_param_events) == 1);
    CHECK(g_last_param_events[0].param_id == 3 && g_last_param_events[0].end_value == 0.9f);
    CHECK(g_seen_count == 2);
    int downbeatNote = 0, lateNote = 0, stale_ = 0;
    for (uint32_t k = 0; k < g_seen_count; k++) {
        downbeatNote += g_seen_events[k][0] == 0x44;
        lateNote += g_seen_events[k][0] == 0x33;
        stale_ += g_seen_events[k][0] == 0x11 || g_seen_events[k][0] == 0x22;
    }
    CHECK(downbeatNote == 1 && lateNote == 1 && stale_ == 0);

    /* Same through MusicDeviceMIDIEventList on the audio thread. */
    OffThreadArgs resetOnly = {u, 0, 1, 0};
    pthread_create(&t, NULL, off_thread, &resetOnly);
    pthread_join(t, NULL);
    MIDIEventList list = {.protocol = kMIDIProtocol_1_0, .numPackets = 1};
    list.packet[0].wordCount = 1;
    list.packet[0].words[0] = 0x20903C40u;
    CHECK(au_v2_midi_event_list(u, 0, &list) == noErr);
    CHECK(render(u, 64, abl) == noErr);
    CHECK(atomic_load(&g_last_num_events) == 1);
    free_abl(abl);
    close_unit(u);
}

/* Shim bypass with unequal widths: 1->2 must silence the extra output and
 * 2->1 must pass the first input, and queued automation still lands while
 * the plugin is not called. */
static void case_asymmetric_bypass_applies_queued_params(void) {
    static const uint32_t widths[2][2] = {{1, 2}, {2, 1}};
    for (int w = 0; w < 2; w++) {
        configure(widths[w][0], widths[w][1], UINT32_MAX);
        MooseAUv2 *u = open_unit();
        CHECK(au_v2_initialize(u) == noErr);
        set_input(u, input_fill);
        g_input_value = 0.25f;
        CHECK(set_u32(u, kAudioUnitProperty_BypassEffect, 1) == noErr);
        AudioBufferList *abl = make_abl(widths[w][1], 64 * sizeof(float));
        CHECK(render(u, 64, abl) == noErr); /* claim the audio thread */
        AudioUnitParameterEvent ev = {.parameter = 5, .eventType = kParameterEvent_Ramped};
        ev.eventValues.ramp.startValue = 0.1f;
        ev.eventValues.ramp.endValue = 0.7f;
        ev.eventValues.ramp.durationInFrames = 64;
        g_params[5] = 0.0;
        CHECK(au_v2_schedule_parameters(u, &ev, 1) == noErr);
        CHECK(u->paramEventCount == 1);
        unsigned before = atomic_load(&g_process_calls);
        CHECK(render(u, 64, abl) == noErr);
        CHECK(atomic_load(&g_process_calls) == before);
        CHECK(g_params[5] == (double)0.7f);
        CHECK(u->paramEventCount == 0);
        CHECK(((float *)abl->mBuffers[0].mData)[63] == 0.25f);
        if (widths[w][1] == 2) CHECK(((float *)abl->mBuffers[1].mData)[0] == 0.0f);
        free_abl(abl);
        close_unit(u);
    }
}

/* A host may pass exactly the fixed AudioChannelLayout header (12 bytes,
 * no descriptions). Reads and writes must stay inside it under ASan. */
static void case_channel_layout_header_only_buffer(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    UInt32 n = (UInt32)offsetof(AudioChannelLayout, mChannelDescriptions);
    CHECK(n == 12);
    AudioChannelLayout *layout = malloc(n);
    UInt32 size = n;
    CHECK(au_v2_get_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             layout, &size) == noErr);
    CHECK(size == n && layout->mChannelLayoutTag == kAudioChannelLayoutTag_Stereo);
    layout->mChannelLayoutTag = kAudioChannelLayoutTag_DiscreteInOrder | 2u;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             layout, n) == noErr);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_AudioChannelLayout, kAudioUnitScope_Output, 0,
                             layout, n - 1) == kAudioUnitErr_InvalidPropertyValue);
    free(layout);
    close_unit(u);
}

static int g_cycle_calls;
static void cyclic_listener(void *ref, AudioUnit unit, AudioUnitPropertyID prop,
                            AudioUnitScope scope, AudioUnitElement elem) {
    (void)unit;
    g_cycle_calls++;
    notify_listeners((MooseAUv2 *)ref, prop, scope, elem); /* re-notify forever */
}

/* A host listener that re-notifies the property it observes used to recurse
 * until the stack overflowed. Depth is capped, the overflow is replayed
 * once, and the dispatch ends. */
static void case_cyclic_listener_recursion_is_capped(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(au_v2_add_property_listener(u, kAudioUnitProperty_ContextName, cyclic_listener, u) ==
          noErr);
    g_cycle_calls = 0;
    CHECK(notify_listeners(u, kAudioUnitProperty_ContextName, kAudioUnitScope_Global, 0));
    CHECK(g_cycle_calls == 2 * (int)AU_NOTIFY_MAX_DEPTH);
    CHECK(u->notifyDepth == 0 && u->notifyPendingCount == 0);
    /* Nothing deferred leaks into the next, unrelated dispatch. */
    g_cycle_calls = 0;
    CHECK(notify_listeners(u, kAudioUnitProperty_BypassEffect, kAudioUnitScope_Global, 0));
    CHECK(g_cycle_calls == 0);
    close_unit(u);
}

/* StreamFormat stored any sample rate (NaN, 0, negative) and, while
 * initialized, any element of a scope compared against element 0. */
static void case_stream_format_rejects_bad_rates_and_elements(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    AudioStreamBasicDescription f;
    static const double bad[] = {NAN, 0.0, -48000.0, INFINITY};
    for (size_t i = 0; i < sizeof(bad) / sizeof(bad[0]); i++) {
        build_asbd(&f, bad[i], 2);
        CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0,
                                 &f, sizeof(f)) == kAudioUnitErr_FormatNotSupported);
        CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0,
                                 &f, sizeof(f)) == kAudioUnitErr_FormatNotSupported);
    }
    CHECK(isfinite(u->sampleRate) && u->sampleRate > 0.0);
    build_asbd(&f, 48000.0, 2);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 3, &f,
                             sizeof(f)) == kAudioUnitErr_InvalidElement);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0, &f,
                             sizeof(f)) == noErr);
    CHECK(u->sampleRate == 48000.0);

    CHECK(au_v2_initialize(u) == noErr);
    AudioStreamBasicDescription cur = u->outputFormat;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 0, &cur,
                             sizeof(cur)) == noErr);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 5, &cur,
                             sizeof(cur)) == kAudioUnitErr_InvalidElement);
    cur = u->inputFormat;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 7, &cur,
                             sizeof(cur)) == kAudioUnitErr_InvalidElement);
    CHECK(au_v2_set_property(u, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 1, &cur,
                             sizeof(cur)) == kAudioUnitErr_InvalidElement); /* no sidechain */
    close_unit(u);
}

/* Renders rejected before PreRender left LastRenderError at noErr. */
static void case_early_render_rejection_sets_last_render_error(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    OSStatus last = 1;
    UInt32 size = sizeof(last);
    CHECK(render(u, 64, abl) == kAudioUnitErr_Uninitialized);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == kAudioUnitErr_Uninitialized);
    CHECK(set_u32(u, kAudioUnitProperty_MaximumFramesPerSlice, 64) == noErr);
    CHECK(au_v2_initialize(u) == noErr);
    CHECK(render(u, 128, abl) == kAudioUnitErr_TooManyFramesToProcess);
    CHECK(au_v2_get_property(u, kAudioUnitProperty_LastRenderError, kAudioUnitScope_Global, 0,
                             &last, &size) == noErr);
    CHECK(last == kAudioUnitErr_TooManyFramesToProcess);
    free_abl(abl);
    close_unit(u);
}

static OSStatus midi_out_sink(void *ud, const AudioTimeStamp *ts, UInt32 out,
                              const MIDIPacketList *list) {
    (void)ud; (void)ts; (void)out; (void)list;
    return noErr;
}

/* Every instance used to malloc 260 KiB of MIDI output scratch at
 * creation. It now waits for the host to install a receiver. */
static void case_sysex_buffers_allocated_only_for_midi_output(void) {
    configure(2, 2, UINT32_MAX);
    g_desc.has_midi_output = 1;
    MooseAUv2 *u = open_unit();
    CHECK(u->sysexPacketBuf == NULL && u->sysexFrameScratch == NULL);
    AUMIDIOutputCallbackStruct cb = {NULL, NULL};
    CHECK(au_v2_set_property(u, kAudioUnitProperty_MIDIOutputCallback, kAudioUnitScope_Global, 0,
                             &cb, sizeof(cb)) == noErr);
    CHECK(u->sysexPacketBuf == NULL); /* clearing the receiver allocates nothing */
    CHECK(au_v2_initialize(u) == noErr);
    AudioBufferList *abl = make_abl(2, 64 * sizeof(float));
    CHECK(render(u, 64, abl) == noErr);
    cb.midiOutputCallback = midi_out_sink;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_MIDIOutputCallback, kAudioUnitScope_Global, 0,
                             &cb, sizeof(cb)) == noErr);
    CHECK(u->sysexPacketBuf != NULL && u->sysexPacketBufSize == 132u * 1024u);
    CHECK(u->sysexFrameScratch != NULL && u->sysexFrameScratchSize == 128u * 1024u + 2u);
    Byte *first = u->sysexPacketBuf;
    CHECK(au_v2_set_property(u, kAudioUnitProperty_MIDIOutputCallback, kAudioUnitScope_Global, 0,
                             &cb, sizeof(cb)) == noErr);
    CHECK(u->sysexPacketBuf == first); /* allocated once */
    CHECK(render(u, 64, abl) == noErr);
    free_abl(abl);
    close_unit(u);
    g_desc.has_midi_output = 0;
}

/* SupportsMPE follows the declared MIDI 2.0 input instead of a constant. */
static void case_supports_mpe_follows_midi2_input(void) {
    configure(0, 2, UINT32_MAX);
    for (int midi2 = 0; midi2 < 2; midi2++) {
        g_desc.midi2_input = midi2;
        MooseAUv2 *u = open_unit();
        UInt32 v = 99, size = sizeof(v);
        CHECK(au_v2_get_property(u, kAudioUnitProperty_SupportsMPE, kAudioUnitScope_Global, 0,
                                 &v, &size) == noErr);
        CHECK(v == (UInt32)midi2);
        close_unit(u);
    }
    g_desc.midi2_input = 0;
}

static int g_seen_list, g_seen_info, g_seen_clump;
static void count_param_props(void *ref, AudioUnit unit, AudioUnitPropertyID prop,
                              AudioUnitScope scope, AudioUnitElement elem) {
    (void)ref; (void)unit; (void)scope; (void)elem;
    g_seen_list += prop == kAudioUnitProperty_ParameterList;
    g_seen_info += prop == kAudioUnitProperty_ParameterInfo;
    g_seen_clump += prop == kAudioUnitProperty_ParameterClumpName;
}

/* A metadata-only presentation change used to fire ParameterList, which
 * makes hosts rebuild their whole parameter UI. */
static void case_presentation_change_notifications_are_fine_grained(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    const AudioUnitPropertyID props[] = {kAudioUnitProperty_ParameterList,
                                         kAudioUnitProperty_ParameterInfo,
                                         kAudioUnitProperty_ParameterClumpName};
    for (int i = 0; i < 3; i++)
        CHECK(au_v2_add_property_listener(u, props[i], count_param_props, NULL) == noErr);
    g_seen_list = g_seen_info = g_seen_clump = 0;
    au_v2_sink_param_presentation_changed(u); /* rename only: same IDs */
    CHECK(g_seen_list == 0 && g_seen_info == 1 && g_seen_clump == 1);
    g_param_ids[0] = 3; g_param_ids[2] = 1; /* reorder */
    au_v2_sink_param_presentation_changed(u);
    CHECK(g_seen_list == 1);
    g_param_ids[3] = 9; g_param_id_count = 4; /* add one */
    au_v2_sink_param_presentation_changed(u);
    CHECK(g_seen_list == 2);
    g_param_ids[0] = 1; g_param_ids[2] = 3; g_param_id_count = 3;
    close_unit(u);
}

/* The render-context observer keeps the newest workgroup and bumps the
 * epoch on every change. */
static void case_render_context_workgroup_epoch(void) {
    configure(2, 2, UINT32_MAX);
    MooseAUv2 *u = open_unit();
    CHECK(u->renderWorkgroup == NULL && u->renderWorkgroupEpoch == 0);
    AudioUnitRenderContext ctx = {.workgroup = (os_workgroup_t)(uintptr_t)0x1000};
    au_v2_render_context_changed(u, ctx.workgroup);
    CHECK(u->renderWorkgroup == (void *)ctx.workgroup && u->renderWorkgroupEpoch == 1);
    au_v2_render_context_changed(u, NULL);
    CHECK(u->renderWorkgroup == NULL && u->renderWorkgroupEpoch == 2);
    close_unit(u);
}

int main(void) {
    moose_au_register_v3(&g_desc, &g_fake_callbacks);
    struct {
        const char *name;
        void (*run)(void);
    } cases[] = {
        {"live_format_changes_rejected_while_initialized",
         case_live_format_changes_rejected_while_initialized},
        {"null_and_short_buffers", case_null_and_short_buffers},
        {"off_thread_reset_is_flag_drained_by_render",
         case_off_thread_reset_is_flag_drained_by_render},
        {"concurrent_reset_and_render", case_concurrent_reset_and_render},
        {"pre_render_midi_never_locks", case_pre_render_midi_never_locks},
        {"render_notify_symmetry_and_last_render_error",
         case_render_notify_symmetry_and_last_render_error},
        {"bypass_effect", case_bypass_effect},
        {"string_value_props_are_read_only", case_string_value_props_are_read_only},
        {"mpe_document_and_channel_layouts", case_mpe_document_and_channel_layouts},
        {"reset_keeps_downbeat_events", case_reset_keeps_downbeat_events},
        {"asymmetric_bypass_applies_queued_params", case_asymmetric_bypass_applies_queued_params},
        {"channel_layout_header_only_buffer", case_channel_layout_header_only_buffer},
        {"cyclic_listener_recursion_is_capped", case_cyclic_listener_recursion_is_capped},
        {"stream_format_rejects_bad_rates_and_elements",
         case_stream_format_rejects_bad_rates_and_elements},
        {"early_render_rejection_sets_last_render_error",
         case_early_render_rejection_sets_last_render_error},
        {"sysex_buffers_allocated_only_for_midi_output",
         case_sysex_buffers_allocated_only_for_midi_output},
        {"supports_mpe_follows_midi2_input", case_supports_mpe_follows_midi2_input},
        {"presentation_change_notifications_are_fine_grained",
         case_presentation_change_notifications_are_fine_grained},
        {"render_context_workgroup_epoch", case_render_context_workgroup_epoch},
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        int before = g_failures;
        cases[i].run();
        printf("%s %s\n", g_failures == before ? "PASS" : "FAIL", cases[i].name);
    }
    printf("%d failure(s)\n", g_failures);
    return g_failures == 0 ? 0 : 1;
}
