#pragma once

#include "AAX_CEffectGUI.h"
#include "MooseAAX_Bridge.h"

class MooseAAX_GUI : public AAX_CEffectGUI {
public:
    MooseAAX_GUI();
    ~MooseAAX_GUI() override;

    static AAX_IEffectGUI* AAX_CALLBACK Create();

    void CreateViewContents() override;
    void CreateViewContainer() override;
    void DeleteViewContainer() override;

    AAX_Result GetViewSize(AAX_Point* oViewSize) const override;
    AAX_Result TimerWakeup() override;
    AAX_Result NotificationReceived(AAX_CTypeID type, const void* data, uint32_t size) override;
    AAX_Result ParameterUpdated(AAX_CParamID paramID) override;

    bool RequestHostResize(uint32_t width, uint32_t height);

private:
    void* GetRustCtx() const;
#ifdef _WIN32
    void SyncWindowsDpiScale(const MooseAaxCallbacks* cbs, void* ctx, bool force);
#endif

    bool mEditorExists;
    bool mViewOpen;
    bool mFittingView = false;
#ifdef _WIN32
    uint32_t mLastDpi = 0;
#endif
};
