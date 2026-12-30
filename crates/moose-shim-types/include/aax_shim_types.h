#ifndef MOOSE_AAX_SHIM_TYPES_H
#define MOOSE_AAX_SHIM_TYPES_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* =========================================================================
 * Moose AAX C ABI (static-linked single-vtable bridge)
 *
 * Shared between `crates/moose-aax` (Rust runtime) and the C++
 * `AAX_CMonolithicParameters` template in `crates/cargo-moose/templates/aax`.
 *
 * Magic: 'MAx\0' (0x4D417800). Low byte is the monotonically increasing
 * revision counter. Any incompatible layout change increments it.
 * ========================================================================= */

#define MOOSE_AAX_ABI_MAGIC   0x4D417800u
#define MOOSE_AAX_ABI_VERSION 0x4D417802u

/* Parameter taper hints matching moose_params::ParamRange. */
#define MOOSE_AAX_RANGE_LINEAR   0u
#define MOOSE_AAX_RANGE_LOG      1u
#define MOOSE_AAX_RANGE_DISCRETE 2u
#define MOOSE_AAX_RANGE_CUSTOM   3u

/* Sentinel when the plugin declares no IS_BYPASS parameter. */
#define MOOSE_AAX_NO_BYPASS_PARAM 0xFFFFFFFFu

/* Parameter flag bits in MooseAaxParamInfo::flags. */
#define MOOSE_AAX_PARAM_FLAG_AUTOMATABLE (1u << 0)
#define MOOSE_AAX_PARAM_FLAG_READ_ONLY   (1u << 1)
#define MOOSE_AAX_PARAM_FLAG_HIDDEN      (1u << 2)
#define MOOSE_AAX_PARAM_FLAG_BYPASS      (1u << 3)

/* Native MIDI event kinds & transactional status codes. */
#define MOOSE_AAX_NATIVE_EVENT_MIDI1 0u
#define MOOSE_AAX_NATIVE_EVENT_SYSEX 1u

#define MOOSE_AAX_EVENT_END         0u
#define MOOSE_AAX_EVENT_EMITTED     1u
#define MOOSE_AAX_EVENT_QUEUE_FULL  2u
#define MOOSE_AAX_EVENT_INVALID     3u
#define MOOSE_AAX_EVENT_UNSUPPORTED 4u

#define MOOSE_AAX_NATIVE_EVENT_CAP 256u
#define MOOSE_AAX_SYSEX_POOL_CAP   4096u

/* Editor parent view platform discriminants matching AAX_EViewContainer_Type. */
#define MOOSE_AAX_VIEW_UNKNOWN 0
#define MOOSE_AAX_VIEW_NSVIEW  1
#define MOOSE_AAX_VIEW_HWND    2

/* One declared main-bus channel width pair (in_channels, out_channels). */
typedef struct MooseAaxBusLayout {
    int16_t in_channels;
    int16_t out_channels;
} MooseAaxBusLayout;

/* Immutable plugin descriptor returned by moose_aax_descriptor(). */
typedef struct MooseAaxDescriptor {
    uint32_t abi_version;
    uint32_t _reserved;
    const char* name;
    const char* vendor;
    const char* plugin_id;
    uint32_t version_packed;
    uint32_t manufacturer_id;
    uint32_t product_id;
    uint32_t plugin_type_id;
    uint32_t category;
    uint32_t num_inputs;
    uint32_t num_outputs;
    uint32_t sidechain_in_channels;
    uint32_t bypass_param_id;
    uint32_t has_editor;
    uint32_t wants_input_midi;
    uint32_t emits_midi;
    uint32_t num_layouts;
    const MooseAaxBusLayout* layouts;
    uint32_t num_legacy_chunk_ids;
    const uint32_t* legacy_chunk_ids;
} MooseAaxDescriptor;

/* Per-parameter metadata queried dynamically from the live catalog. */
typedef struct MooseAaxParamInfo {
    uint32_t id;
    char name[128];
    char unit[32];
    double min_value;
    double max_value;
    double default_value;
    uint32_t step_count;
    uint32_t flags;
    uint8_t range_type;
    uint8_t _pad[3];
} MooseAaxParamInfo;

/* One ordered MIDI 1.0 or SysEx event in a process block. */
typedef struct MooseAaxNativeEvent {
    uint32_t sample_offset;
    uint32_t kind;
    uint32_t data_len;
    uint8_t midi[4];
    const uint8_t* sysex;
} MooseAaxNativeEvent;

/* Bitmask flags stored in `MooseAaxTransportSnapshot::valid`.
 * Bit 0 (`MOOSE_AAX_TRANSPORT_VALID_ANY`) stays set whenever any
 * `AAX_ITransport` query succeeded so legacy `valid != 0` checks remain
 * compatible, while bits 1..7 record which independent queries succeeded
 * instead of collapsing them into a single boolean. */
#define MOOSE_AAX_TRANSPORT_VALID_ANY       (1 << 0)
#define MOOSE_AAX_TRANSPORT_VALID_PLAYING   (1 << 1)
#define MOOSE_AAX_TRANSPORT_VALID_TEMPO     (1 << 2)
#define MOOSE_AAX_TRANSPORT_VALID_METER     (1 << 3)
#define MOOSE_AAX_TRANSPORT_VALID_SAMPLES   (1 << 4)
#define MOOSE_AAX_TRANSPORT_VALID_BEATS     (1 << 5)
#define MOOSE_AAX_TRANSPORT_VALID_BAR_START (1 << 6)
#define MOOSE_AAX_TRANSPORT_VALID_LOOP      (1 << 7)

/* Transport snapshot read from AAX_ITransport once per RenderAudio block. */
typedef struct MooseAaxTransportSnapshot {
    int32_t valid; /* 0 if none, else MOOSE_AAX_TRANSPORT_* bitmask */
    int32_t playing;
    double tempo;
    int32_t time_sig_num;
    int32_t time_sig_den;
    double position_samples;
    double position_beats;
    double bar_start_beats;
    int32_t loop_active;
    int32_t _pad;
    double loop_start_beats;
    double loop_end_beats;
} MooseAaxTransportSnapshot;

/* Host callback sink passed to create_with_sink().
 *
 * Every function pointer is invoked strictly on the host UI/main thread
 * during `drain_host_queue` (driven by AAX `TimerWakeup`) or editor hooks.
 * `size` must be set to `sizeof(MooseAaxHostSink)` for prefix-safe copies.
 */
typedef struct MooseAaxHostSink {
    uint32_t size;
    uint32_t _reserved;
    void* user_data;
    void (*release_user_data)(void* user_data);
    void (*touch_param)(void* user_data, uint32_t param_id);
    void (*set_param_normalized)(void* user_data, uint32_t param_id, double normalized);
    void (*release_param)(void* user_data, uint32_t param_id);
    void (*latency_changed)(void* user_data, uint32_t samples);
    void (*state_dirty)(void* user_data);
    void (*param_values_changed)(void* user_data);
    void (*param_presentation_changed)(void* user_data);
    int32_t (*request_resize)(void* user_data, uint32_t width, uint32_t height);
} MooseAaxHostSink;

/* Single callback vtable returned by moose_aax_callbacks(). */
typedef struct MooseAaxCallbacks {
    uint32_t abi_version;
    uint32_t _reserved;

    /* Lifecycle */
    void* (*create_with_sink)(const MooseAaxHostSink* sink);
    void (*destroy)(void* ctx);
    void (*reset)(void* ctx, double sample_rate, uint32_t max_frames);
    void (*set_render_mode)(void* ctx, uint32_t mode);

    /* Audio & strict MIDI event processing */
    uint32_t (*process_native)(
        void* ctx,
        const float* const* inputs,
        float* const* outputs,
        uint32_t num_input_channels,
        uint32_t num_output_channels,
        uint32_t input_bus_active,
        uint32_t output_bus_active,
        uint32_t num_frames,
        const MooseAaxNativeEvent* events,
        uint32_t num_events,
        uint32_t input_status,
        const MooseAaxTransportSnapshot* transport);
    void (*begin_output_events)(void* ctx, uint32_t num_frames);
    uint32_t (*next_output_event)(void* ctx, MooseAaxNativeEvent* out_event);
    void (*finish_output_events)(void* ctx, uint32_t status);

    /* Live parameter catalog & value/text/taper operations */
    uint32_t (*param_count)(void* ctx);
    uint32_t (*param_ids)(void* ctx, uint32_t* out_ids, uint32_t cap);
    int32_t (*param_info_by_id)(void* ctx, uint32_t param_id, MooseAaxParamInfo* out_info);
    double (*param_get)(void* ctx, uint32_t param_id);
    void (*param_set)(void* ctx, uint32_t param_id, double value);
    uint32_t (*param_format)(
        void* ctx, uint32_t param_id, double value, char* out, uint32_t out_len);
    int32_t (*param_parse)(void* ctx, uint32_t param_id, const char* text, double* out_plain);
    double (*param_normalize)(void* ctx, uint32_t param_id, double plain);
    double (*param_denormalize)(void* ctx, uint32_t param_id, double normalized);

    /* State chunks & foreign migration */
    uint32_t (*state_save)(void* ctx, uint8_t** out_data);
    int32_t (*state_load)(void* ctx, const uint8_t* data, uint32_t len);
    int32_t (*state_load_foreign)(
        void* ctx, uint32_t chunk_id, const uint8_t* data, uint32_t len);
    void (*state_free)(uint8_t* data, uint32_t len);

    /* Delay & main-thread HostQueue drain */
    uint32_t (*latency_samples)(void* ctx);
    uint32_t (*tail_samples)(void* ctx);
    void (*drain_host_queue)(void* ctx);

    /* Editor */
    int32_t (*editor_has)(void* ctx);
    int32_t (*editor_get_size)(void* ctx, uint32_t* width, uint32_t* height);
    int32_t (*editor_open)(void* ctx, void* parent_view, int32_t platform);
    void (*editor_close)(void* ctx);
    void (*editor_idle)(void* ctx);
    int32_t (*editor_can_resize)(void* ctx);
    int32_t (*editor_set_size)(void* ctx, uint32_t width, uint32_t height);
    int32_t (*editor_set_scale)(void* ctx, double scale);
} MooseAaxCallbacks;

/* Compile-time ABI layout verification (64-bit) shared across C11 and C++11+. */
#if defined(__cplusplus)
#define MOOSE_AAX_STATIC_ASSERT(cond, msg) static_assert(cond, msg)
#define MOOSE_AAX_ALIGNOF(T) alignof(T)
#elif defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
#define MOOSE_AAX_STATIC_ASSERT(cond, msg) _Static_assert(cond, msg)
#define MOOSE_AAX_ALIGNOF(T) _Alignof(T)
#endif

#if defined(MOOSE_AAX_STATIC_ASSERT) && UINTPTR_MAX == UINT64_MAX
MOOSE_AAX_STATIC_ASSERT(sizeof(MooseAaxCallbacks) == 264, "MooseAaxCallbacks size mismatch");
MOOSE_AAX_STATIC_ASSERT(MOOSE_AAX_ALIGNOF(MooseAaxCallbacks) == 8, "MooseAaxCallbacks align mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_has) == 200, "editor_has offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_get_size) == 208, "editor_get_size offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_open) == 216, "editor_open offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_close) == 224, "editor_close offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_idle) == 232, "editor_idle offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_can_resize) == 240, "editor_can_resize offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_set_size) == 248, "editor_set_size offset mismatch");
MOOSE_AAX_STATIC_ASSERT(offsetof(MooseAaxCallbacks, editor_set_scale) == 256, "editor_set_scale offset mismatch");
#endif

#ifdef MOOSE_AAX_STATIC_ASSERT
#undef MOOSE_AAX_STATIC_ASSERT
#undef MOOSE_AAX_ALIGNOF
#endif

/* Static-linked entry points exported by moose_aax::export_aax!(). */
extern uint32_t moose_aax_abi_version(void);
extern const MooseAaxDescriptor* moose_aax_descriptor(void);
extern const MooseAaxCallbacks* moose_aax_callbacks(void);

/* Additive static-link helpers. The v2 table and reset signature stay intact.
 * The worker callback runs synchronously while the instance queue is open.
 * Only the GUI timer may invoke drain_host_queue or operate on the editor. */
#define MOOSE_AAX_UPDATE_VALUES       (1u << 0)
#define MOOSE_AAX_UPDATE_DIRTY        (1u << 1)
#define MOOSE_AAX_UPDATE_PRESENTATION (1u << 2)
#define MOOSE_AAX_UPDATE_LATENCY      (1u << 3)
typedef void (*MooseAaxParameterUpdate)(void* user_data, uint32_t flags, uint32_t latency);
extern int32_t moose_aax_reset_checked(void* ctx, double sample_rate, uint32_t max_frames);
extern void moose_aax_drain_host_queue_parameters(
    void* ctx, void* user_data, MooseAaxParameterUpdate update);

#ifdef __cplusplus
}
#endif

#endif /* MOOSE_AAX_SHIM_TYPES_H */
