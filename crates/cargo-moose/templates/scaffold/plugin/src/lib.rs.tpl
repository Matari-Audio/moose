use moose::prelude::*;

{params_struct | unescaped}

{descriptor_block | unescaped}{struct_decl | unescaped}

impl Plugin for {struct_name} \{
    type Shared = {struct_name}Params;
    type MainThread = ();
    type Processor = {processor_type | unescaped};

    fn main_thread(_shared: &Arc<{struct_name}Params>) \{}

{activate_method | unescaped}{reset_method | unescaped}{bus_layouts_method | unescaped}{process_body | unescaped}
}

{plugin_macro | unescaped}

// Installs the real-time allocation checker under `--features rt-paranoid`
// (a no-op otherwise). Wrap a driver run in `assert_no_audio_alloc` to
// fail a test if `process` ever allocates. See the audio-testing guide.
moose::enable_rt_paranoid!();
