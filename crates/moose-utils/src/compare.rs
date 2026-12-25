//! A/B comparison: two sets of a plugin's state, one of them live.

/// The set that is not live, and which one that is. The live set is the plugin itself, so it is
/// never stored twice. Until the second set is used it is a copy of the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compare<T> {
    other: Option<T>,
    second: bool,
}

impl<T> Default for Compare<T> {
    fn default() -> Self {
        Self {
            other: None,
            second: false,
        }
    }
}

impl<T: Clone> Compare<T> {
    /// Keeps `live` and makes the other set the live one. Returns the state to load.
    #[must_use]
    pub fn switch(&mut self, live: T) -> T {
        self.second = !self.second;
        let next = self.other.take().unwrap_or_else(|| live.clone());
        self.other = Some(live);
        next
    }
}

impl<T> Compare<T> {
    /// Makes the other set a copy of `live`.
    pub fn copy(&mut self, live: T) {
        self.other = Some(live);
    }

    /// Whether B is the live set.
    #[must_use]
    pub const fn second(&self) -> bool {
        self.second
    }
}
