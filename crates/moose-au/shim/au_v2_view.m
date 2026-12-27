/**
 * AU v2 Cocoa UI view factory.
 *
 * Defines the `AUCocoaUIBase` class the host instantiates after
 * reading our `kAudioUnitProperty_CocoaUI`. The class is compiled
 * into every moose plugin dylib so it appears in `__objc_classlist`,
 * which `[NSBundle classNamed:]`-based hosts (REAPER) require.
 *
 * The class name MUST be unique per plugin. AppKit/AudioUnit hosts
 * load every installed `.component` into one process; if two plugins
 * publish a class with the same name, `libobjc` keeps the first one
 * and `[NSBundle classNamed:name]` on the loser's bundle returns nil
 * - the host then thinks the plugin has no GUI. Uniqueness comes
 * from the `MOOSE_AU_PLUGIN_ID` env var that `cargo-moose` sets at
 * build time; the build.rs sanitises and passes it as a `-D` define.
 * Without that env (plain `cargo build` for unit tests), the class
 * falls back to a default name - fine for isolated tests, not for
 * multi-plugin hosting.
 */

@import AppKit;
@import AudioToolbox;
@import QuartzCore;
#import <AudioUnit/AUCocoaUIView.h>

#include <dlfcn.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>

#include "au_shim_types.h"

// Pin the Mach-O image containing registered Objective-C classes so a host
// calling `dlclose` / `CFBundleUnloadExecutable` can never unmap live
// `__objc_classlist` metadata out from under `libobjc`.
static void moose_au_pin_objc_dylib(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        Dl_info info;
        if (dladdr((const void *)&moose_au_pin_objc_dylib, &info) != 0 &&
            info.dli_fname != NULL) {
            (void)dlopen(info.dli_fname, RTLD_NOLOAD | RTLD_NODELETE);
        }
    });
}

__attribute__((constructor))
static void moose_au_v2_view_init(void) {
    moose_au_pin_objc_dylib();
}

// Private properties exposed by `au_v2_shim.c`:
//   64000: AuPlugin context pointer (rustCtx)
//   64001: pointer to the AU's AuCallbacks table (g_callbacks of the
//          dylib that owns this AudioUnit). Reading both via the AU
//          dispatch table keeps the methods plugin-agnostic - per-
//          dylib globals reached are always the right ones.
#define kMoosePrivateProperty_RustContext  64000
#define kMoosePrivateProperty_AuCallbacks  64001

#ifndef MOOSE_AU_VIEW_FACTORY_NAME
// Default name when `MOOSE_AU_PLUGIN_ID` is unset - keeps `cargo build`
// of the workspace cdylibs working for unit tests.
#define MOOSE_AU_VIEW_FACTORY_NAME MooseAUCocoaViewProxy
#endif
#ifndef MOOSE_AU_FIXED_CONTAINER_NAME
#define MOOSE_AU_FIXED_CONTAINER_NAME MooseAuFixedContainer
#endif

/// Container NSView the host parents the editor into.
/// Supports both resizable editors (forwarding host-initiated frame resizes and
/// `preferredSize` through `gui_set_size` / `gui_get_size`) and fixed-size
/// editors (pinned to their natural size from `gui_get_size`).
@interface MOOSE_AU_FIXED_CONTAINER_NAME : NSView
@property(nonatomic, assign) void *rustCtx;
@property(nonatomic, assign) const AuCallbacks *callbacks;
@property(nonatomic, assign) BOOL editorOpen;
@property(nonatomic, assign) BOOL editorHidden;
- (void)setFrameSizeFromPlugin:(NSSize)size;
@end

@implementation MOOSE_AU_FIXED_CONTAINER_NAME {
    // Set (from any thread) once the instance is gone. Every method checks
    // it before touching `rustCtx`, so a teardown off the main thread can
    // cut the container loose without racing AppKit for its properties.
    atomic_bool _detached;
    BOOL _inSetFrameSize;
    BOOL _inWindowSync;
}

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self != nil) {
        // macOS 14 Sonoma / 15 Sequoia flipped `NSView.clipsToBounds` default
        // from `YES` to `NO`, allowing subviews/layers to bleed outside the
        // AUv2 container bounds. Re-enable clipping when supported at runtime.
#if defined(__MAC_14_0)
        if (@available(macOS 14.0, *)) {
            if ([self respondsToSelector:@selector(setClipsToBounds:)]) {
                self.clipsToBounds = YES;
            }
        }
#else
        SEL setClipsSel = NSSelectorFromString(@"setClipsToBounds:");
        if (setClipsSel != NULL && [self respondsToSelector:setClipsSel]) {
            void (*setter)(id, SEL, BOOL) =
                (void (*)(id, SEL, BOOL))[self methodForSelector:setClipsSel];
            if (setter != NULL) {
                setter(self, setClipsSel, YES);
            }
        }
#endif
    }
    return self;
}

- (BOOL)isAttached {
    return !atomic_load_explicit(&_detached, memory_order_acquire) && self.rustCtx != NULL &&
           self.callbacks != NULL;
}

- (void)markDetached {
    atomic_store_explicit(&_detached, true, memory_order_release);
}

- (void)setFrameSizeFromPlugin:(NSSize)size {
    _inSetFrameSize = YES;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    [super setFrameSize:size];
    [CATransaction commit];
    _inSetFrameSize = NO;
}

- (void)setFrameSize:(NSSize)newSize {
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    NSSize target = newSize;
    BOOL locked = NO;
    if (!_inSetFrameSize && [self isAttached]) {
        if (self.callbacks->gui_can_resize != NULL &&
            self.callbacks->gui_can_resize(self.rustCtx) != 0) {
            uint32_t reqW = (newSize.width >= 1.0 && newSize.width <= 16384.0)
                                ? (uint32_t)llround(newSize.width)
                                : 0;
            uint32_t reqH = (newSize.height >= 1.0 && newSize.height <= 16384.0)
                                ? (uint32_t)llround(newSize.height)
                                : 0;
            _inSetFrameSize = YES;
            locked = YES;
            if (reqW > 0 && reqH > 0 && self.callbacks->gui_set_size != NULL) {
                self.callbacks->gui_set_size(self.rustCtx, reqW, reqH);
            }
            uint32_t fitW = 0, fitH = 0;
            self.callbacks->gui_get_size(self.rustCtx, &fitW, &fitH);
            if (fitW > 0 && fitH > 0) {
                target = NSMakeSize((CGFloat)fitW, (CGFloat)fitH);
            }
        } else {
            // Non-resizable editors stay pinned to their natural size.
            uint32_t natW = 0, natH = 0;
            self.callbacks->gui_get_size(self.rustCtx, &natW, &natH);
            if (natW > 0 && natH > 0) {
                target = NSMakeSize((CGFloat)natW, (CGFloat)natH);
            }
        }
    }
    [super setFrameSize:target];
    if (locked) {
        _inSetFrameSize = NO;
    }
    [CATransaction commit];
}

/// Hide-vs-close separation: removing the container from its window
/// (`viewWillMoveToWindow:nil`) happens during transient host hides, tab
/// switches, and view reparenting. Pause timers and notify `gui_set_visible(0)`
/// without calling `gui_close`, preserving editor state for reattachment.
- (void)viewWillMoveToWindow:(NSWindow *)newWindow {
    [super viewWillMoveToWindow:newWindow];
    if (![self isAttached]) return;
    if (newWindow == nil && self.editorOpen && !self.editorHidden) {
        self.editorHidden = YES;
        if (self.callbacks->abi_version >= 0x4D41750Fu &&
            self.callbacks->gui_set_visible != NULL) {
            self.callbacks->gui_set_visible(self.rustCtx, 0);
        }
    }
}

/// Synchronizes container size, direct subview frames, layout/display flags,
/// and (when `notifyVisible` is set) editor visibility once attached to a live
/// `NSWindow`. Guarded by `_inWindowSync` and `_inSetFrameSize` so AUv2 hosts
/// attaching the view after `uiViewForAudioUnit:` get an immediate bounds/scale
/// sync without re-entrancy loops.
- (void)syncBoundsAndVisibilityForWindow:(BOOL)notifyVisible {
    if (_inWindowSync || ![self isAttached] || self.window == nil) return;
    _inWindowSync = YES;
    BOOL prevInSetFrameSize = _inSetFrameSize;
    _inSetFrameSize = YES;

    [CATransaction begin];
    [CATransaction setDisableActions:YES];

    NSSize currentSize = self.frame.size;
    NSSize target = currentSize;
    if (self.callbacks->gui_can_resize != NULL &&
        self.callbacks->gui_can_resize(self.rustCtx) != 0) {
        uint32_t reqW = (currentSize.width >= 1.0 && currentSize.width <= 16384.0)
                            ? (uint32_t)llround(currentSize.width)
                            : 0;
        uint32_t reqH = (currentSize.height >= 1.0 && currentSize.height <= 16384.0)
                            ? (uint32_t)llround(currentSize.height)
                            : 0;
        if (reqW > 0 && reqH > 0 && self.callbacks->gui_set_size != NULL) {
            self.callbacks->gui_set_size(self.rustCtx, reqW, reqH);
        }
        if ([self isAttached]) {
            uint32_t fitW = 0, fitH = 0;
            self.callbacks->gui_get_size(self.rustCtx, &fitW, &fitH);
            if (fitW > 0 && fitH > 0) {
                target = NSMakeSize((CGFloat)fitW, (CGFloat)fitH);
            }
        }
    } else {
        uint32_t natW = 0, natH = 0;
        self.callbacks->gui_get_size(self.rustCtx, &natW, &natH);
        if (natW > 0 && natH > 0) {
            target = NSMakeSize((CGFloat)natW, (CGFloat)natH);
        }
    }

    if (fabs(currentSize.width - target.width) >= 0.5 ||
        fabs(currentSize.height - target.height) >= 0.5) {
        [super setFrameSize:target];
    }

    NSRect bounds = self.bounds;
    for (NSView *subview in self.subviews) {
        if (!NSEqualRects(subview.frame, bounds)) {
            [subview setFrame:bounds];
        }
        [subview setNeedsLayout:YES];
        [subview setNeedsDisplay:YES];
    }
    [self setNeedsLayout:YES];
    [self setNeedsDisplay:YES];

    [CATransaction commit];
    _inSetFrameSize = prevInSetFrameSize;

    if (notifyVisible && [self isAttached] &&
        self.callbacks->abi_version >= 0x4D41750Fu &&
        self.callbacks->gui_set_visible != NULL) {
        self.callbacks->gui_set_visible(self.rustCtx, 1);
    }
    _inWindowSync = NO;
}

/// Reattaching to a window restores visibility without tearing down or
/// recreating editor state; only if the editor was never opened (or was
/// explicitly closed) do we call `gui_open`. When already open and not hidden
/// (including initial host attach right after `uiViewForAudioUnit:`), sync
/// bounds, subview frames, display/layout, and visibility immediately.
- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    if (![self isAttached]) return;
    if (self.window != nil) {
        BOOL notifyVisible = NO;
        if (self.editorOpen && self.editorHidden && ![self isHidden]) {
            self.editorHidden = NO;
            notifyVisible = YES;
        } else if (self.editorOpen && !self.editorHidden && ![self isHidden]) {
            notifyVisible = YES;
        } else if (!self.editorOpen) {
            self.editorOpen = self.callbacks->gui_open(self.rustCtx, (__bridge void *)self) != 0;
            self.editorHidden = NO;
        }
        if (self.editorOpen && !self.editorHidden) {
            [self syncBoundsAndVisibilityForWindow:notifyVisible];
        }
    }
}

/// Forward explicit `[NSView setHidden:]` transitions while in a window.
- (void)setHidden:(BOOL)hidden {
    [super setHidden:hidden];
    if (![self isAttached] || !self.editorOpen || self.window == nil) return;
    if (hidden && !self.editorHidden) {
        self.editorHidden = YES;
        if (self.callbacks->abi_version >= 0x4D41750Fu &&
            self.callbacks->gui_set_visible != NULL) {
            self.callbacks->gui_set_visible(self.rustCtx, 0);
        }
    } else if (!hidden && self.editorHidden) {
        self.editorHidden = NO;
        if (self.callbacks->abi_version >= 0x4D41750Fu &&
            self.callbacks->gui_set_visible != NULL) {
            self.callbacks->gui_set_visible(self.rustCtx, 1);
        }
    }
}

/// Actual container teardown: close the editor if still open and attached.
/// Rust holds a retain on this container from `gui_open` until the
/// instance is destroyed, and detaches it before releasing it, so by the
/// time this runs after instance destruction `rustCtx` is already NULL.
- (void)dealloc {
    if (self.editorOpen && [self isAttached]) {
        self.editorOpen = NO;
        self.editorHidden = NO;
        self.callbacks->gui_close(self.rustCtx);
    }
}
@end

/// Called from the AudioUnit's destroy, before Rust drops its retain on
/// `view`: the instance is gone, so a host that cached the view (Logic) and
/// re-shows it later must not call back into it. Any thread: off the main
/// thread only the atomic flag is set, and the properties are cleared by the
/// main-queue release. `view` may be an AU v3 Swift `NSView`, which has none
/// of these properties.
void moose_au_view_detach(void *view) {
    NSView *v = (__bridge NSView *)view;
    if (![v isKindOfClass:[MOOSE_AU_FIXED_CONTAINER_NAME class]]) return;
    MOOSE_AU_FIXED_CONTAINER_NAME *container = (MOOSE_AU_FIXED_CONTAINER_NAME *)v;
    [container markDetached];
    if (!pthread_main_np()) return;
    container.rustCtx = NULL;
    container.callbacks = NULL;
    container.editorOpen = NO;
    container.editorHidden = NO;
}

static void moose_au_view_release_on_main(void *view) {
    moose_au_view_detach(view);
    CFRelease(view);
}

/// Detach `view` and drop the retain Rust took in `gui_open`. The last
/// release of an `NSView` must happen on the main thread (Main Thread
/// Checker), and AU v3 may tear an instance down on a background thread:
/// there the release is queued with `dispatch_async_f`, never
/// `dispatch_sync`, which would deadlock a main thread waiting on teardown.
void moose_au_view_detach_and_release(void *view) {
    if (!view) return;
    if (pthread_main_np()) {
        moose_au_view_release_on_main(view);
        return;
    }
    moose_au_view_detach(view);
    dispatch_async_f(dispatch_get_main_queue(), view, moose_au_view_release_on_main);
}

/// The editor resized itself (`request_resize`, main thread). AU v2: the
/// fixed container re-pins to the editor's new natural size. AU v3: `view` is
/// the Swift shim's container inside the AUViewController's view; resize it
/// and announce the size, and the host's next layout re-syncs the shim.
void moose_au_view_fit(void *view, uint32_t w, uint32_t h) {
    NSView *v = (__bridge NSView *)view;
    NSSize size = NSMakeSize((CGFloat)w, (CGFloat)h);
    if ([v isKindOfClass:[MOOSE_AU_FIXED_CONTAINER_NAME class]]) {
        [(MOOSE_AU_FIXED_CONTAINER_NAME *)v setFrameSizeFromPlugin:size];
        return;
    }
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    [v setFrameSize:size];
    NSResponder *owner = v.superview.nextResponder;
    if ([owner isKindOfClass:[NSViewController class]]) {
        ((NSViewController *)owner).preferredContentSize = size;
    }
    [CATransaction commit];
}

@interface MOOSE_AU_VIEW_FACTORY_NAME : NSObject <AUCocoaUIBase>
@end

@implementation MOOSE_AU_VIEW_FACTORY_NAME

+ (void)load {
    moose_au_pin_objc_dylib();
}

- (unsigned)interfaceVersion {
    return 0;
}

- (NSView *)uiViewForAudioUnit:(AudioUnit)au withSize:(NSSize)preferredSize {
    void *ctx = NULL;
    UInt32 ctxSize = sizeof(ctx);
    if (AudioUnitGetProperty(au, kMoosePrivateProperty_RustContext,
            kAudioUnitScope_Global, 0, &ctx, &ctxSize) != noErr || !ctx) {
        return nil;
    }

    const AuCallbacks *cb = NULL;
    UInt32 cbSize = sizeof(cb);
    if (AudioUnitGetProperty(au, kMoosePrivateProperty_AuCallbacks,
            kAudioUnitScope_Global, 0, &cb, &cbSize) != noErr || !cb) {
        return nil;
    }

    if (!cb->gui_has_editor(ctx)) return nil;

    BOOL canResize = (cb->gui_can_resize != NULL && cb->gui_can_resize(ctx) != 0);
    if (canResize && cb->gui_set_size != NULL &&
        preferredSize.width >= 1.0 && preferredSize.height >= 1.0 &&
        preferredSize.width <= 16384.0 && preferredSize.height <= 16384.0) {
        cb->gui_set_size(ctx,
                         (uint32_t)llround(preferredSize.width),
                         (uint32_t)llround(preferredSize.height));
    }
    uint32_t w = 0, h = 0;
    cb->gui_get_size(ctx, &w, &h);
    if (w == 0 || h == 0) return nil;

    NSRect frame = NSMakeRect(0, 0, w, h);
    MOOSE_AU_FIXED_CONTAINER_NAME *container =
        [[MOOSE_AU_FIXED_CONTAINER_NAME alloc] initWithFrame:frame];
    container.autoresizingMask =
        canResize ? (NSViewWidthSizable | NSViewHeightSizable) : NSViewNotSizable;
    container.rustCtx = ctx;
    container.callbacks = cb;
    if (!cb->gui_open(ctx, (__bridge void *)container)) return nil;
    container.editorOpen = YES;
    container.editorHidden = NO;
    return container;
}

@end

// Stringify the class name for the v2 shim's `kAudioUnitProperty_CocoaUI`
// response. Two-step macro so the argument is expanded before stringification.
#define _MOOSE_STRINGIFY(x) #x
#define MOOSE_STRINGIFY(x) _MOOSE_STRINGIFY(x)

const char *moose_au_view_factory_class_name(void) {
    return MOOSE_STRINGIFY(MOOSE_AU_VIEW_FACTORY_NAME);
}
