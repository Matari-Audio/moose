//! Lets an editor rest while there is nothing to show, and wakes it on the first sound.

use std::sync::atomic::{AtomicBool, Ordering};

/// Peaks up to this are no sound: -120 dB.
pub const SILENCE: f32 = 1e-6;

/// Whether anything in `block` is louder than [`SILENCE`].
#[must_use]
pub fn heard(block: &[f32]) -> bool {
    block.iter().any(|x| x.abs() > SILENCE)
}

/// The one switch between the audio thread and a resting editor.
///
/// The editor calls [`Self::rest`] at the end of each frame. While it rests, the first
/// [`Self::on_audio`] with something to show calls the wake function, once.
pub struct EditorGate {
    resting: AtomicBool,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl EditorGate {
    /// `wake` runs on the audio thread, so it must not wait or allocate. For a MORF editor it is
    /// `moose_morf::WakeSlot::waker`, which does nothing while no editor is open.
    #[must_use]
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            resting: AtomicBool::new(false),
            wake: Box::new(wake),
        }
    }

    /// Editor: whether it draws no more frames until something wakes it.
    pub fn rest(&self, resting: bool) {
        self.resting.store(resting, Ordering::Release);
    }

    #[must_use]
    pub fn is_resting(&self) -> bool {
        self.resting.load(Ordering::Acquire)
    }

    /// Audio thread: wakes a resting editor if `news` says that there is something to show.
    /// While the editor is awake this is one relaxed load, and `news` does not run.
    #[inline]
    pub fn on_audio(&self, news: impl FnOnce() -> bool) {
        if self.resting.load(Ordering::Relaxed)
            && news()
            && self.resting.swap(false, Ordering::AcqRel)
        {
            (self.wake)();
        }
    }
}

impl std::fmt::Debug for EditorGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditorGate")
            .field("resting", &self.is_resting())
            .finish_non_exhaustive()
    }
}
