//! Actual CLAP main-thread completion delivery with no editor created.
use super::host_value_fixture::TestPlugin;
use super::*;
use crate::test_host::{HostExtensions, MockHost};

#[test]
fn closed_editor_completion_is_main_thread_coalesced_noop_safe_and_teardown_safe() {
    // SAFETY: own both plugins, descriptors and host handles through teardown.
    unsafe {
        // Deliberately expose only `CLAP_EXT_STATE` (no params extension or flush).
        let host = MockHost::new(HostExtensions {
            state: true,
            ..HostExtensions::default()
        })
        .with_dirty_thread(std::thread::current().id());
        let calls = host.state();
        let descriptor = DescriptorHolder::new(&TestPlugin::info());
        let plugin =
            create_plugin_instance::<TestPlugin>(&raw const descriptor.descriptor, host.as_ptr());
        let other =
            create_plugin_instance::<TestPlugin>(&raw const descriptor.descriptor, host.as_ptr());
        assert!(clap_plugin_init::<TestPlugin>(plugin));
        assert!(clap_plugin_init::<TestPlugin>(other));
        let data = data_from_plugin::<TestPlugin>(plugin);
        let params = data.params_arc.clone();
        let other_params = data_from_plugin::<TestPlugin>(other).params_arc.clone();
        assert!(data.gui.enter().editor.is_none());
        assert!(!data.gui.enter().gui_created);
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    params.completion.complete(5);
                    params.completion.complete(5);
                })
                .join()
                .unwrap();
        });
        assert_eq!(calls.callbacks.load(Ordering::Relaxed), 1);
        assert_eq!(
            params.get_normalized(1),
            Some(0.5),
            "worker did not edit host parameters"
        );
        clap_plugin_on_main_thread::<TestPlugin>(plugin);
        assert!(matches!(
            data.gui_changes.pop(),
            Some(GuiParamChange::GestureBegin(1))
        ));
        assert!(matches!(
            data.gui_changes.pop(),
            Some(GuiParamChange::Value(1, 0.25))
        ));
        assert!(matches!(
            data.gui_changes.pop(),
            Some(GuiParamChange::GestureEnd(1))
        ));
        assert!(data.gui_changes.pop().is_none());
        assert_eq!(params.get_normalized(1), Some(0.25));
        assert_eq!(other_params.get_normalized(1), Some(0.5));
        assert_eq!(calls.dirty.load(Ordering::Relaxed), 1);
        params.completion.complete(5); // completed identical bytes
        clap_plugin_on_main_thread::<TestPlugin>(plugin);
        assert!(data.gui_changes.pop().is_none());
        assert_eq!(
            calls.dirty.load(Ordering::Relaxed),
            1,
            "no dirty call for identical bytes"
        );
        let signal = params.completion.signal().unwrap();
        clap_plugin_destroy::<TestPlugin>(plugin);
        let requests = calls.callbacks.load(Ordering::Relaxed);
        params.completion.complete(6);
        signal.notify(); // even a worker-retained signal is closed
        assert_eq!(calls.callbacks.load(Ordering::Relaxed), requests);
        clap_plugin_destroy::<TestPlugin>(other);
    }
}
