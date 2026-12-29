// Bridging header: exposes C types from the Rust AU framework to Swift.
#import "au_shim_types.h"

// Swift can't use C macros, so provide inline helpers.
static inline uint32_t au_fourcc(const uint8_t b[4]) {
    return ((uint32_t)b[0] << 24) | ((uint32_t)b[1] << 16) |
           ((uint32_t)b[2] << 8)  | (uint32_t)b[3];
}

// Relaxed atomic helpers for realtime-safe state shared between main and audio
// threads without requiring macOS 15+ Swift Synchronization.Atomic.
static inline uint32_t au_atomic_load_u32(const uint32_t *p) {
    return __atomic_load_n(p, __ATOMIC_RELAXED);
}

static inline void au_atomic_store_u32(uint32_t *p, uint32_t v) {
    __atomic_store_n(p, v, __ATOMIC_RELAXED);
}
