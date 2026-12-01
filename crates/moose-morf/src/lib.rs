//! MORF editors inside moose plugins.
//!
//! [`MorfEditor`] is moose's `Editor`: a child window under the host's, a
//! wgpu surface, and a `Ui` frame per native event. [`Bridge`] binds widget
//! ids to moose parameters, so a drag is the host's begin/perform/end and
//! host automation is the value the next tree reads. [`window`] is the half
//! that knows no plugin framework: the `morf-baseview` crate, re-exported.
//!
//! The moose port of MORF's `morf-truce`; the MORF crates themselves (`morf`,
//! `morf-baseview`) come from <https://github.com/Matari-Audio/MORF>.
#![deny(unsafe_code)]
pub mod bridge;
mod editor;
mod platform;

pub use bridge::{Bridge, widget_id};
pub use editor::{EditorWaker, MorfEditor, shared_font};
/// The MORF toolkit itself, so a plugin can `use moose_morf::morf::prelude::*`
/// without naming the git dependency.
pub use morf;
pub use morf_baseview as window;
pub use platform::{HostScale, ParentWindow};
