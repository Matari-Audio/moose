# moose-morf

[MORF](https://github.com/Matari-Audio/MORF) editors for moose plugins. Enable
this crate through the facade with `moose = { features = ["morf"] }` and import
from `moose::morf`.

- `MorfEditor` implements moose's `Editor`: a baseview child window under the
  host's, a wgpu surface on it, and one `Ui` frame per native event.
- `Bridge` binds widget ids to parameters. A drag, key step or click becomes
  the host's begin/perform/end; host automation or a state load is the value
  the next tree reads.
- `widget_id(param)` is the id `Bridge::bind` gives a parameter's widget.
- `HostScale` / `ParentWindow` turn moose's scale calls and parent handle into
  what `morf-baseview` opens with. The last host scale survives a reopened
  editor (MORF#48).
- `window` is `morf-baseview` re-exported, `morf` is the toolkit itself.

```rust
use moose::morf::MorfEditor;
use moose::morf::morf::prelude::*;

fn editor(params: Arc<GainParams>) -> Box<dyn Editor> {
    MorfEditor::new(params, Ui::default(), (300, 200), |ui, bridge| {
        let gain = bridge.bind(ui, P::Gain, |ui, id, v| knob(ui, id, "Gain", v, 0.0..=1.0));
        col![gain, title(bridge.text(P::Gain))].pad(L).fill(Role::Surface)
    })
    .resizable((260, 180))
    .into_editor()
}
```

Build plugins with panics that unwind (`CARGO_PROFILE_RELEASE_PANIC=unwind
cargo moose build ...`): the window callbacks catch UI panics, which only
works when the cdylib unwinds.

## Dependencies

The MORF crates are git dependencies, so this crate is `publish = false`.
`morf`, `morf-baseview`, and the window backend use one MORF commit selected in
the workspace dependencies. The lockfile records that source for all editor
backends. Update these workspace pins together and run both model and native
editor tests before promoting a new stack.
