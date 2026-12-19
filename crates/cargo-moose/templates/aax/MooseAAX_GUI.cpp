#include "MooseAAX_GUI.h"
#include "MooseAAX_Parameters.h"

#include "AAX_GUITypes.h"
#include "AAX_IViewContainer.h"
#include "AAX_Enums.h"

#include <cmath>
#ifdef _WIN32
#include <windows.h>
#endif

#ifdef __APPLE__
extern "C" void* objc_autoreleasePoolPush();
extern "C" void objc_autoreleasePoolPop(void*);
#endif

AAX_IEffectGUI* AAX_CALLBACK MooseAAX_GUI::Create() {
    return new MooseAAX_GUI();
}

MooseAAX_GUI::MooseAAX_GUI()
    : AAX_CEffectGUI()
    , mEditorExists(false)
    , mViewOpen(false) {}

MooseAAX_GUI::~MooseAAX_GUI() {
    auto* params = dynamic_cast<MooseAAX_Parameters*>(GetEffectParameters());
    if (params) params->SetActiveGUI(nullptr);
}

void* MooseAAX_GUI::GetRustCtx() const {
    auto* params = dynamic_cast<MooseAAX_Parameters*>(
        const_cast<MooseAAX_GUI*>(this)->GetEffectParameters());
    return params ? params->GetRustCtx() : nullptr;
}

void MooseAAX_GUI::CreateViewContents() {
    const MooseAaxCallbacks* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    if (!ctx || !cbs) return;
    mEditorExists = (cbs->editor_has(ctx) != 0);
    auto* params = dynamic_cast<MooseAAX_Parameters*>(GetEffectParameters());
    if (params) params->SetActiveGUI(this);
}

void MooseAAX_GUI::CreateViewContainer() {
    if (!mEditorExists) return;
    const MooseAaxCallbacks* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    if (!ctx || !cbs) return;

    void* parentView = GetViewContainerPtr();
    if (!parentView) return;
    int32_t platform = MOOSE_AAX_VIEW_UNKNOWN;
    switch (GetViewContainerType()) {
        case AAX_eViewContainer_Type_NSView: platform = MOOSE_AAX_VIEW_NSVIEW; break;
        case AAX_eViewContainer_Type_HWND:   platform = MOOSE_AAX_VIEW_HWND; break;
        default:                             platform = MOOSE_AAX_VIEW_UNKNOWN; break;
    }

    // Mark `mViewOpen` before `editor_open` so synchronous `RequestHostResize`
    // calls during `cb_editor_open` (e.g. Windows HiDPI `window_scale() != 1.0`
    // container resize) reach `AAX_IViewContainer::SetViewSize`.
#ifdef _WIN32
    mLastDpi = 0;
#endif
    mViewOpen = true;
    if (cbs->editor_open(ctx, parentView, platform) == 0) {
        mViewOpen = false;
        return;
    }
    uint32_t w = 0, h = 0;
    if (cbs->editor_get_size(ctx, &w, &h) && w > 0 && h > 0) {
        RequestHostResize(w, h);
    }
}

void MooseAAX_GUI::DeleteViewContainer() {
    if (!mViewOpen) return;
    const MooseAaxCallbacks* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    if (ctx && cbs) {
#ifdef __APPLE__
        void* pool = objc_autoreleasePoolPush();
        cbs->editor_close(ctx);
        objc_autoreleasePoolPop(pool);
#else
        cbs->editor_close(ctx);
#endif
    }
    mViewOpen = false;
}

AAX_Result MooseAAX_GUI::GetViewSize(AAX_Point* oViewSize) const {
    const MooseAaxCallbacks* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    if (!ctx || !mEditorExists || !cbs || !oViewSize) {
        return AAX_ERROR_NULL_OBJECT;
    }
    uint32_t w = 0, h = 0;
    if (cbs->editor_get_size(ctx, &w, &h)) {
        oViewSize->horz = static_cast<float>(w);
        oViewSize->vert = static_cast<float>(h);
        return AAX_SUCCESS;
    }
    return AAX_ERROR_NULL_OBJECT;
}

AAX_Result MooseAAX_GUI::NotificationReceived(AAX_CTypeID type, const void* data, uint32_t size) {
    const auto result = AAX_CEffectGUI::NotificationReceived(type, data, size);
    if (type != AAX_eNotificationEvent_MaxViewSizeChanged || !mViewOpen || mFittingView ||
        !data || size != sizeof(AAX_Point)) return result;

    const auto& limit = *static_cast<const AAX_Point*>(data);
    if (!std::isfinite(limit.horz) || !std::isfinite(limit.vert) ||
        limit.horz < 1 || limit.vert < 1) return result;
    const auto* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    uint32_t w = 0, h = 0;
    if (!ctx || !cbs || !cbs->editor_can_resize(ctx) || !cbs->editor_get_size(ctx, &w, &h))
        return result;
    const auto fit = [](uint32_t current, float maxSize) {
        return maxSize < static_cast<double>(current) ? static_cast<uint32_t>(maxSize) : current;
    };
    const auto targetW = fit(w, limit.horz);
    const auto targetH = fit(h, limit.vert);
    if (w == targetW && h == targetH) return result;

    // Rust applies aspect and minimum constraints. Ask for the accepted size,
    // rolling back if the container cannot accommodate it.
    mFittingView = true;
    if (cbs->editor_set_size(ctx, targetW, targetH)) {
        uint32_t actualW = 0, actualH = 0;
        if (!cbs->editor_get_size(ctx, &actualW, &actualH) ||
            actualW > limit.horz || actualH > limit.vert ||
            !RequestHostResize(actualW, actualH)) {
            cbs->editor_set_size(ctx, w, h);
        }
    }
    mFittingView = false;
    return result;
}

AAX_Result MooseAAX_GUI::TimerWakeup() {
    const MooseAaxCallbacks* cbs = MooseAax_Callbacks();
    void* ctx = GetRustCtx();
    if (ctx && cbs) {
        if (mViewOpen && mEditorExists) {
#ifdef _WIN32
            // GetDpiForWindow arrived in Windows 10 version 1607.
            using GetDpi = UINT (WINAPI*)(HWND);
            static const auto getDpi = reinterpret_cast<GetDpi>(
                GetProcAddress(GetModuleHandleW(L"user32.dll"), "GetDpiForWindow"));
            if (getDpi && GetViewContainerType() == AAX_eViewContainer_Type_HWND) {
                const UINT dpi = getDpi(static_cast<HWND>(GetViewContainerPtr()));
                if (dpi && dpi != mLastDpi) {
                    mLastDpi = dpi;
                    cbs->editor_set_scale(ctx, dpi / 96.0);
                }
            }
#endif
            if (mViewOpen) cbs->editor_idle(ctx);
        }
        cbs->drain_host_queue(ctx);
    }
    return AAX_SUCCESS;
}

AAX_Result MooseAAX_GUI::ParameterUpdated(AAX_CParamID /*paramID*/) {
    return AAX_SUCCESS;
}

bool MooseAAX_GUI::RequestHostResize(uint32_t width, uint32_t height) {
    if (!mViewOpen) return false;
    AAX_IViewContainer* container = GetViewContainer();
    if (!container) return false;
    AAX_Point size;
    size.horz = static_cast<float>(width);
    size.vert = static_cast<float>(height);
    return container->SetViewSize(size) == AAX_SUCCESS;
}
