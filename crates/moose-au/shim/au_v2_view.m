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
#import <os/log.h>

#include <dlfcn.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>

#include "au_shim_types.h"

extern void moose_au_diag_view_event(void *ctx, int32_t is_error, const char *stage, const char *detail);

static void recordViewDiag(void *ctx, BOOL isError, const char *stage, const char *detail) {
    moose_au_diag_view_event(ctx, isError ? 1 : 0, stage, detail);
}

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
/// Host frame changes resize flexible editors. Fixed editors stay at their natural size.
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
        // fitEditorSubviews owns the direct child frames, including during attach.
        self.autoresizesSubviews = NO;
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

// AppKit can apply an autoresizing delta against a provisional parent
// frame. Reconcile the content view to the actual bounds without invalidating
// layer contents or sending another resize request to the editor.
- (void)fitEditorSubviews {
    NSRect bounds = self.bounds;
    for (NSView *subview in self.subviews) {
        if (!NSEqualRects(subview.frame, bounds)) {
            [subview setFrame:bounds];
        }
    }
}

- (void)setFrameSizeFromPlugin:(NSSize)size {
    BOOL previous = _inSetFrameSize;
    _inSetFrameSize = YES;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    [super setFrameSize:size];
    [self fitEditorSubviews];
    [CATransaction commit];
    _inSetFrameSize = previous;
}

- (void)setFrameSize:(NSSize)newSize {
    if (_inSetFrameSize) return;
    _inSetFrameSize = YES;
    if ([self isAttached]) {
        if (self.callbacks->gui_can_resize != NULL &&
            self.callbacks->gui_can_resize(self.rustCtx) != 0 && [self isAttached] &&
            self.callbacks->gui_set_size != NULL &&
            newSize.width >= 1.0 && newSize.width <= 16384.0 &&
            newSize.height >= 1.0 && newSize.height <= 16384.0) {
            self.callbacks->gui_set_size(self.rustCtx, (uint32_t)llround(newSize.width),
                                         (uint32_t)llround(newSize.height));
        }
        // Both fixed and flexible editors own their final, fitted dimensions.
        uint32_t w = 0, h = 0;
        if ([self isAttached]) self.callbacks->gui_get_size(self.rustCtx, &w, &h);
        if (w > 0 && h > 0) newSize = NSMakeSize(w, h);
    }
    [self setFrameSizeFromPlugin:newSize];
    _inSetFrameSize = NO;
}

// A visible-to-visible notification is intentional on first screen attachment.
- (void)notifyEditorVisible:(BOOL)visible {
    if (![self isAttached] || !self.editorOpen) return;
    self.editorHidden = !visible;
    if (self.callbacks->abi_version >= 0x4D41750Fu &&
        self.callbacks->gui_set_visible != NULL) {
        self.callbacks->gui_set_visible(self.rustCtx, visible ? 1 : 0);
    }
}

// A temporary removal pauses the editor while preserving its state.
- (void)viewWillMoveToWindow:(NSWindow *)newWindow {
    [[NSNotificationCenter defaultCenter] removeObserver:self
        name:NSWindowDidChangeScreenNotification object:self.window];
    [super viewWillMoveToWindow:newWindow];
    if (newWindow == nil && !self.editorHidden) [self notifyEditorVisible:NO];
}

- (void)showEditorInWindow {
    if (_inWindowSync || ![self isAttached] || self.window == nil) return;
    _inWindowSync = YES;
    BOOL prevInSetFrameSize = _inSetFrameSize;
    _inSetFrameSize = YES;

    [CATransaction begin];
    [CATransaction setDisableActions:YES];

    NSSize currentSize = self.frame.size;
    // Attachment is not a host resize. Replaying the frame here can persist
    // a transient size and cancel a pending editor resize.
    uint32_t w = 0, h = 0;
    self.callbacks->gui_get_size(self.rustCtx, &w, &h);
    if (w > 0 && h > 0 &&
        (fabs(currentSize.width - w) >= 0.5 || fabs(currentSize.height - h) >= 0.5)) {
        [super setFrameSize:NSMakeSize(w, h)];
    }

    [self fitEditorSubviews];
    [self setNeedsLayout:YES];
    os_log_debug(OS_LOG_DEFAULT, "Moose AU attach window=1 fitted=%u×%u returned=%.1f×%.1f",
                 w, h, self.bounds.size.width, self.bounds.size.height);

    [CATransaction commit];
    _inSetFrameSize = prevInSetFrameSize;

    [self notifyEditorVisible:self.window != nil && ![self isHidden]];
    _inWindowSync = NO;
}

// Some hosts attach the container before the window has a screen.
- (void)windowGainedScreen:(NSNotification *)note {
    if (note.object != self.window || self.window.screen == nil) return;
    [[NSNotificationCenter defaultCenter] removeObserver:self
        name:NSWindowDidChangeScreenNotification object:note.object];
    if (!self.editorHidden && ![self isHidden]) [self notifyEditorVisible:YES];
}

- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    if (![self isAttached] || self.window == nil || _inWindowSync) return;
    NSRect bounds = self.bounds;
    BOOL hasScreen = self.window.screen != nil;
    BOOL isHidden = [self isHidden];
    if (!self.editorOpen) {
        self.editorOpen = self.callbacks->gui_open(self.rustCtx, (__bridge void *)self) != 0;
        if (!self.editorOpen) {
            char detail[192];
            snprintf(detail, sizeof(detail),
                     "bounds=%.1fx%.1f window=1 screen=%d hidden=%d main=%d",
                     (double)bounds.size.width, (double)bounds.size.height,
                     hasScreen ? 1 : 0, isHidden ? 1 : 0, pthread_main_np() != 0 ? 1 : 0);
            os_log_error(OS_LOG_DEFAULT, "Moose AU reopen failed %{public}s", detail);
            recordViewDiag(self.rustCtx, YES, "au.view.reopen_failed", detail);
            return;
        }
    }
    {
        char detail[192];
        snprintf(detail, sizeof(detail),
                 "bounds=%.1fx%.1f screen=%d hidden=%d editor_open=%d main=%d",
                 (double)bounds.size.width, (double)bounds.size.height,
                 hasScreen ? 1 : 0, isHidden ? 1 : 0, self.editorOpen ? 1 : 0,
                 pthread_main_np() != 0 ? 1 : 0);
        recordViewDiag(self.rustCtx, NO, "au.view.window_attach", detail);
    }
    if (isHidden) {
        [self notifyEditorVisible:NO];
    } else {
        [self showEditorInWindow];
    }
    if ([self isAttached] && self.window != nil && self.window.screen == nil) {
        NSNotificationCenter *center = [NSNotificationCenter defaultCenter];
        [center removeObserver:self name:NSWindowDidChangeScreenNotification object:self.window];
        [center addObserver:self selector:@selector(windowGainedScreen:)
            name:NSWindowDidChangeScreenNotification object:self.window];
    }
}

- (void)setHidden:(BOOL)hidden {
    [super setHidden:hidden];
    if (self.window == nil || !self.editorOpen || hidden == self.editorHidden || _inWindowSync) return;
    if (hidden) {
        [self notifyEditorVisible:NO];
    } else {
        [self showEditorInWindow];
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

// Some factory failures precede a usable Rust instance. Keep this local
// diagnostic limited to stage, OSStatus, and geometry, with no document metadata or paths.
static NSView *viewFailure(void *ctx, const char *stage, const char *diagStage, OSStatus status,
                           BOOL canResize, BOOL hasWindow, NSSize preferred,
                           uint32_t w, uint32_t h) {
    char detail[192];
    snprintf(detail, sizeof(detail),
             "status=%d preferred=%.1fx%.1f fitted=%ux%u can_resize=%d window=%d main=%d",
             (int)status, (double)preferred.width, (double)preferred.height, w, h,
             canResize ? 1 : 0, hasWindow ? 1 : 0, pthread_main_np() != 0 ? 1 : 0);
    os_log_error(OS_LOG_DEFAULT,
                 "Moose AU open failed stage=%{public}s %{public}s returned=nil",
                 stage, detail);
    recordViewDiag(ctx, YES, diagStage, detail);
    return nil;
}

- (NSView *)uiViewForAudioUnit:(AudioUnit)au withSize:(NSSize)preferredSize {
    void *ctx = NULL;
    UInt32 ctxSize = sizeof(ctx);
    OSStatus ctxStatus = AudioUnitGetProperty(au, kMoosePrivateProperty_RustContext,
            kAudioUnitScope_Global, 0, &ctx, &ctxSize);
    void *diagCtx = (ctxStatus == noErr) ? ctx : NULL;
    {
        char detail[128];
        snprintf(detail, sizeof(detail), "preferred=%.1fx%.1f main=%d",
                 (double)preferredSize.width, (double)preferredSize.height,
                 pthread_main_np() != 0 ? 1 : 0);
        os_log_info(OS_LOG_DEFAULT, "Moose AU view factory enter %{public}s", detail);
        recordViewDiag(diagCtx, NO, "au.view_factory.enter", detail);
    }

    if (ctxStatus != noErr || !ctx) {
        return viewFailure(NULL, "context", "au.view_factory.context", ctxStatus, NO, NO,
                           preferredSize, 0, 0);
    }

    const AuCallbacks *cb = NULL;
    UInt32 cbSize = sizeof(cb);
    OSStatus cbStatus = AudioUnitGetProperty(au, kMoosePrivateProperty_AuCallbacks,
            kAudioUnitScope_Global, 0, &cb, &cbSize);
    if (cbStatus != noErr || !cb) {
        return viewFailure(ctx, "callbacks", "au.view_factory.callbacks", cbStatus, NO, NO,
                           preferredSize, 0, 0);
    }

    if (!cb->gui_has_editor(ctx)) {
        return viewFailure(ctx, "no-editor", "au.view_factory.no_editor", noErr, NO, NO,
                           preferredSize, 0, 0);
    }

    BOOL canResize = (cb->gui_can_resize != NULL && cb->gui_can_resize(ctx) != 0);
    // AUCocoaUIBase supplies a preference. Start at the editor's restored
    // size and accept actual host resizes through setFrameSize:.
    uint32_t w = 0, h = 0;
    cb->gui_get_size(ctx, &w, &h);
    if (w == 0 || h == 0) {
        return viewFailure(ctx, "size", "au.view_factory.size", noErr, canResize, NO,
                           preferredSize, w, h);
    }

    NSRect frame = NSMakeRect(0, 0, w, h);
    MOOSE_AU_FIXED_CONTAINER_NAME *container =
        [[MOOSE_AU_FIXED_CONTAINER_NAME alloc] initWithFrame:frame];
    if (!container) {
        return viewFailure(ctx, "container", "au.view_factory.container", noErr, canResize, NO,
                           preferredSize, w, h);
    }
    container.autoresizingMask =
        canResize ? (NSViewWidthSizable | NSViewHeightSizable) : NSViewNotSizable;
    container.rustCtx = ctx;
    container.callbacks = cb;
    if (!cb->gui_open(ctx, (__bridge void *)container)) {
        return viewFailure(ctx, "gui-open", "au.view_factory.gui_open", noErr, canResize,
                           container.window != nil, preferredSize, w, h);
    }
    {
        char detail[224];
        snprintf(detail, sizeof(detail),
                 "preferred=%.1fx%.1f fitted=%ux%u returned=%.1fx%.1f can_resize=%d window=%d hidden=%d main=%d",
                 (double)preferredSize.width, (double)preferredSize.height, w, h,
                 (double)container.frame.size.width, (double)container.frame.size.height,
                 canResize ? 1 : 0, container.window != nil ? 1 : 0,
                 [container isHidden] ? 1 : 0, pthread_main_np() != 0 ? 1 : 0);
        os_log_info(OS_LOG_DEFAULT, "Moose AU open ok %{public}s", detail);
        recordViewDiag(ctx, NO, "au.view_factory.ok", detail);
    }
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
