//! Embedded template files for AU v3 and AAX builds.
//!
//! These are compiled into the binary via `include_str!` so the tool
//! works without external template directories.

// ---------------------------------------------------------------------------
// AAX template files (static-linked AAX_CMonolithicParameters C++ wrapper)
// ---------------------------------------------------------------------------

#[cfg_attr(not(any(target_os = "macos", target_os = "windows")), allow(dead_code))]
pub mod aax {
    pub const SHIM_TYPES_H: &str = moose_shim_types::AAX_SHIM_TYPES_H;
    pub const CMAKE_LISTS: &str = include_str!("../templates/aax/CMakeLists.txt");
    pub const INFO_PLIST_IN: &str = include_str!("../templates/aax/Info.plist.in");
    pub const BRIDGE_H: &str = include_str!("../templates/aax/MooseAAX_Bridge.h");
    pub const DESCRIBE_CPP: &str = include_str!("../templates/aax/MooseAAX_Describe.cpp");
    pub const SDK_CMAKE: &str = include_str!("../templates/aax/AAXSDK.cmake");
    pub const PARAMETERS_H: &str = include_str!("../templates/aax/MooseAAX_Parameters.h");
    pub const PARAMETERS_CPP: &str = include_str!("../templates/aax/MooseAAX_Parameters.cpp");
    pub const GUI_H: &str = include_str!("../templates/aax/MooseAAX_GUI.h");
    pub const GUI_CPP: &str = include_str!("../templates/aax/MooseAAX_GUI.cpp");

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn aax_templates_link_statically_and_use_vtable() {
            assert!(CMAKE_LISTS.contains("MOOSE_RUST_STATICLIB"));
            assert!(BRIDGE_H.contains("MOOSE_AAX_ABI_VERSION"));
            assert!(BRIDGE_H.contains("moose_aax_callbacks"));
            assert!(!BRIDGE_H.contains("dlopen("));
            assert!(!DESCRIBE_CPP.contains("dlopen("));
            assert!(!DESCRIBE_CPP.contains("LoadLibrary"));
            assert!(PARAMETERS_CPP.contains("drain_host_queue"));
            assert!(PARAMETERS_CPP.contains("CompareActiveChunk"));
            assert!(SHIM_TYPES_H.contains("MooseAaxCallbacks"));
            assert!(GUI_CPP.contains("kMooseAaxViewScalingUpdated"));
            assert!(GUI_CPP.contains("editor_set_scale"));
            assert!(GUI_CPP.contains("mLastDpi = dpi;"));
            assert!(GUI_CPP.contains("ReconcileWindowsContainerExtent"));
        }

        #[cfg(unix)]
        #[test]
        fn aax_bridge_cpp_rejects_v1_and_accepts_v2() {
            use std::process::Command;

            if Command::new("c++").arg("--version").output().is_err() {
                return;
            }
            let dir = std::env::temp_dir()
                .join(format!("moose-aax-bridge-abi-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            std::fs::write(dir.join("aax_shim_types.h"), SHIM_TYPES_H).expect("write header");
            std::fs::write(dir.join("MooseAAX_Bridge.h"), BRIDGE_H).expect("write bridge");

            let driver = r#"
#include "MooseAAX_Bridge.h"
#include <cstdlib>

static uint32_t g_abi = MOOSE_AAX_ABI_VERSION;
static MooseAaxDescriptor g_desc = {};
static MooseAaxCallbacks g_cbs = {};

extern "C" uint32_t moose_aax_abi_version(void) { return g_abi; }
extern "C" const MooseAaxDescriptor* moose_aax_descriptor(void) { return &g_desc; }
extern "C" const MooseAaxCallbacks* moose_aax_callbacks(void) { return &g_cbs; }

int main() {
    g_desc.abi_version = MOOSE_AAX_ABI_VERSION;
    g_cbs.abi_version = MOOSE_AAX_ABI_VERSION;

    // 1. Matching v2 accepted.
    g_abi = 0x4D417802u;
    if (MooseAax_Descriptor() == nullptr) return 1;
    if (MooseAax_Callbacks() == nullptr) return 2;

    // 2. Mixed v1 handshake rejected by v2 bridge.
    g_abi = 0x4D417801u;
    if (MooseAax_Descriptor() != nullptr) return 3;
    if (MooseAax_Callbacks() != nullptr) return 4;

    // 3. Matching v2 handshake with stale v1 struct abi_version rejected.
    g_abi = 0x4D417802u;
    g_desc.abi_version = 0x4D417801u;
    g_cbs.abi_version = 0x4D417801u;
    if (MooseAax_Descriptor() != nullptr) return 5;
    if (MooseAax_Callbacks() != nullptr) return 6;

    return 0;
}
"#;
            let src = dir.join("bridge_test.cpp");
            let bin = dir.join("bridge_test");
            std::fs::write(&src, driver).expect("write driver");

            let compile = Command::new("c++")
                .args(["-std=c++17", "-Wall", "-Wextra", "-Werror", "-I"])
                .arg(&dir)
                .arg(&src)
                .arg("-o")
                .arg(&bin)
                .output()
                .expect("run c++");
            assert!(
                compile.status.success(),
                "c++ compile failed:\n{}",
                String::from_utf8_lossy(&compile.stderr)
            );

            let run = Command::new(&bin).output().expect("run bridge_test");
            let _ = std::fs::remove_dir_all(&dir);
            assert!(
                run.status.success(),
                "bridge_test failed with code {:?}:\n{}",
                run.status.code(),
                String::from_utf8_lossy(&run.stderr)
            );
        }
    }
}

// ---------------------------------------------------------------------------
// AU v3 template files
// ---------------------------------------------------------------------------

// AU is macOS-only; also compiled under `cfg(test)` so plist template
// regression tests execute on every platform.
#[cfg(any(target_os = "macos", test))]
pub mod au3 {
    #[cfg(target_os = "macos")]
    pub use moose_shim_types::AU_SHIM_TYPES_H as SHIM_TYPES_H;
    #[cfg(any(target_os = "macos", test))]
    pub const SWIFT_SOURCE: &str = include_str!("../templates/au3/AudioUnitFactory.swift");
    #[cfg(target_os = "macos")]
    pub const BRIDGING_HEADER: &str = include_str!("../templates/au3/BridgingHeader.h");
    #[cfg(target_os = "macos")]
    pub const APP_MAIN_M: &str = include_str!("../templates/au3/main.m");
    #[cfg(target_os = "macos")]
    pub const APPEX_ENTITLEMENTS: &str = include_str!("../templates/au3/AUExt.entitlements");
    #[cfg(target_os = "macos")]
    pub const APP_ENTITLEMENTS: &str = include_str!("../templates/au3/App.entitlements");
    pub const APPEX_INFO_PLIST: &str = include_str!("../templates/au3/AUExt-Info.plist");
    #[cfg(target_os = "macos")]
    pub const APP_INFO_PLIST: &str = include_str!("../templates/au3/App-Info.plist");

    /// Values substituted into `APPEX_INFO_PLIST` by
    /// [`render_appex_info_plist`]. A new placeholder added to the
    /// template forces a struct-field update, so a missed substitution is
    /// a compile error rather than a runtime `(null) platform` bundle
    /// rejection. Xcode `$(...)` tokens stay for xcodebuild to expand
    /// from the pbxproj.
    pub struct AppexPlistValues<'a> {
        pub au_name: &'a str,
        pub au_type: &'a str,
        pub au_sub: &'a str,
        pub au_mfr: &'a str,
        pub au_tag: &'a str,
        pub au_ver: &'a str,
        pub short_version: &'a str,
        pub packed_version: u32,
        pub min_os: &'a str,
        pub supported_platform: &'a str,
    }

    /// Render `APPEX_INFO_PLIST` against `values`. After substitution,
    /// asserts every placeholder we tried to replace is actually gone -
    /// catches typos where the renderer says `MINIOS` but the template
    /// was renamed to `MIN_OS` (or vice versa) before they ship as a
    /// literal token in the bundle.
    pub fn render_appex_info_plist(values: &AppexPlistValues<'_>) -> String {
        use crate::preset_codec::xml_escape;

        let au_name = xml_escape(values.au_name);
        let au_type = xml_escape(values.au_type);
        let au_sub = xml_escape(values.au_sub);
        let au_mfr = xml_escape(values.au_mfr);
        let au_tag = xml_escape(values.au_tag);
        let au_ver = xml_escape(values.au_ver);
        let short_version = xml_escape(values.short_version);
        let packed = values.packed_version.to_string();
        let min_os = xml_escape(values.min_os);
        let supported_platform = xml_escape(values.supported_platform);
        let subs: [(&str, &str); 10] = [
            ("AUNAME", &au_name),
            ("AUTYPE", &au_type),
            ("AUSUB", &au_sub),
            ("AUMFR", &au_mfr),
            ("AUTAG", &au_tag),
            ("AUVER", &au_ver),
            ("AUSHORTVER", &short_version),
            ("AUPACKEDVER", &packed),
            ("MINIOS", &min_os),
            ("SUPPORTEDPLAT", &supported_platform),
        ];
        let mut plist = APPEX_INFO_PLIST.to_string();
        for (placeholder, value) in &subs {
            plist = plist.replace(placeholder, value);
        }
        for (placeholder, _) in &subs {
            assert!(
                !plist.contains(placeholder),
                "appex Info.plist still contains `{placeholder}` after substitution; \
                 template and renderer disagree on token spelling",
            );
        }
        plist
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn macos_values() -> AppexPlistValues<'static> {
            AppexPlistValues {
                au_name: "Acme: Tremolo",
                au_type: "aufx",
                au_sub: "Trem",
                au_mfr: "Acme",
                au_tag: "Effect",
                au_ver: "1",
                short_version: "1.4.2",
                packed_version: (1 << 16) | (4 << 8) | 2,
                min_os: "13.0",
                supported_platform: "MacOSX",
            }
        }

        #[test]
        fn macos_render_substitutes_platform_and_min_os() {
            // Direct regression test for the (null)-platform xcodebuild
            // failure: the appex's CFBundleSupportedPlatforms must be
            // `MacOSX`, not the placeholder `SUPPORTEDPLAT`, and
            // MinimumOSVersion must match the pbxproj's
            // MACOSX_DEPLOYMENT_TARGET (13.0).
            let plist = render_appex_info_plist(&macos_values());
            assert!(plist.contains("<string>MacOSX</string>"));
            assert!(plist.contains("<string>13.0</string>"));
            assert!(!plist.contains("SUPPORTEDPLAT"));
            assert!(!plist.contains("MINIOS"));
            // macOS path leaves Xcode tokens for xcodebuild to expand.
            assert!(plist.contains("$(PRODUCT_BUNDLE_IDENTIFIER)"));
        }

        #[test]
        fn render_substitutes_audio_component_fields() {
            let plist = render_appex_info_plist(&macos_values());
            assert!(plist.contains("<string>aufx</string>"));
            assert!(plist.contains("<string>Trem</string>"));
            assert!(plist.contains("<string>Acme</string>"));
            assert!(plist.contains("<string>Effect</string>"));
            assert!(plist.contains("<string>Acme: Tremolo</string>"));
            assert!(plist.contains("<string>1.4.2</string>"));
            assert!(plist.contains("<integer>66562</integer>"));
        }

        #[test]
        fn render_xml_escapes_appex_fields() {
            let mut vals = macos_values();
            vals.au_name = "Acme & Co: Dry < Wet";
            vals.au_mfr = "A&C";
            vals.au_tag = "FX & Tools";
            let plist = render_appex_info_plist(&vals);
            assert!(plist.contains("<string>Acme &amp; Co: Dry &lt; Wet</string>"));
            assert!(plist.contains("<string>A&amp;C</string>"));
            assert!(plist.contains("<string>FX &amp; Tools</string>"));
        }

        #[test]
        fn au3_swift_checks_gui_open_before_latching_gui_setup() {
            let fn_start = SWIFT_SOURCE
                .find("private func setupGUIIfReady()")
                .expect("AudioUnitFactory.swift must define setupGUIIfReady()");
            let body = &SWIFT_SOURCE[fn_start..];
            let open_guard = body
                .find("guard cb.pointee.gui_open(ctx, Unmanaged.passUnretained(container).toOpaque()) != 0 else")
                .expect("setupGUIIfReady must guard on gui_open return value != 0");
            let requery_size = body
                .find("cb.pointee.gui_get_size(ctx, &openW, &openH)")
                .expect("setupGUIIfReady must re-query gui_get_size after gui_open succeeds");
            let commit_size = body
                .find("guiPtSize = targetPtSize")
                .expect("setupGUIIfReady must commit targetPtSize after re-query");
            let remove_subviews = body
                .find("for sub in self.view.subviews { sub.removeFromSuperview() }")
                .expect("setupGUIIfReady must replace subviews after open");
            let add_subview = body
                .find("self.view.addSubview(container)")
                .expect("setupGUIIfReady must add container after open");
            let latch = body
                .find("guiSetUp = true")
                .expect("setupGUIIfReady must set guiSetUp = true after open");
            assert!(open_guard < requery_size);
            assert!(requery_size < commit_size);
            assert!(commit_size < remove_subviews);
            assert!(open_guard < add_subview);
            assert!(open_guard < latch);
        }
    }
}
