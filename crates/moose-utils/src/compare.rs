//! Generic A/B comparison state and bypass flag types.
//!
//! Pure, dependency-free value types shared across plugin editors and
//! state layers:
//!
//! - [`CompareSlot`] and [`Compare<T>`] implement zero-allocation A/B
//!   slot switching, copy-active-to-inactive, and content swap.
//! - [`BypassState`] models active vs. bypassed processing state without
//!   ambiguous bare booleans.

use std::fmt;
use std::str::FromStr;

use crate::preset_browser::AbSlot;

/// Active slot selector for [`Compare<T>`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CompareSlot {
    /// Primary comparison slot.
    #[default]
    A,
    /// Secondary comparison slot.
    B,
}

impl CompareSlot {
    /// Return the opposite slot (`A` → `B`, `B` → `A`).
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }

    /// Stable single-character label (`"A"` or `"B"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
        }
    }
}

impl fmt::Display for CompareSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing a [`CompareSlot`] or [`BypassState`] from text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseStateError {
    expected: &'static str,
}

impl fmt::Display for ParseStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected {expected}", expected = self.expected)
    }
}

impl std::error::Error for ParseStateError {}

impl FromStr for CompareSlot {
    type Err = ParseStateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("a") {
            Ok(Self::A)
        } else if s.eq_ignore_ascii_case("b") {
            Ok(Self::B)
        } else {
            Err(ParseStateError {
                expected: "\"A\" or \"B\"",
            })
        }
    }
}

impl From<AbSlot> for CompareSlot {
    fn from(slot: AbSlot) -> Self {
        match slot {
            AbSlot::A => Self::A,
            AbSlot::B => Self::B,
        }
    }
}

impl From<CompareSlot> for AbSlot {
    fn from(slot: CompareSlot) -> Self {
        match slot {
            CompareSlot::A => Self::A,
            CompareSlot::B => Self::B,
        }
    }
}

/// Generic two-slot A/B comparison container.
///
/// Switching slots via [`Self::toggle`] or [`Self::select`] and swapping
/// contents via [`Self::swap`] never allocate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compare<T> {
    slot: CompareSlot,
    a: T,
    b: T,
}

impl<T: Default> Default for Compare<T> {
    fn default() -> Self {
        Self {
            slot: CompareSlot::A,
            a: T::default(),
            b: T::default(),
        }
    }
}

impl<T> Compare<T> {
    /// Construct a comparison state initialized to `initial` in both slots,
    /// with [`CompareSlot::A`] active.
    #[must_use]
    pub fn new(initial: T) -> Self
    where
        T: Clone,
    {
        let b = initial.clone();
        Self {
            slot: CompareSlot::A,
            a: initial,
            b,
        }
    }

    /// Construct from distinct `a` and `b` values with [`CompareSlot::A`] active.
    #[must_use]
    pub const fn from_pair(a: T, b: T) -> Self {
        Self {
            slot: CompareSlot::A,
            a,
            b,
        }
    }

    /// Construct from an explicit active slot and both slot values.
    ///
    /// Useful for deserializing saved editor state without requiring `serde`
    /// in this dependency-free crate.
    #[must_use]
    pub const fn with_slot(slot: CompareSlot, a: T, b: T) -> Self {
        Self { slot, a, b }
    }

    /// Currently active slot selector.
    #[must_use]
    pub const fn slot(&self) -> CompareSlot {
        self.slot
    }

    /// Immutable reference to the active slot value.
    #[must_use]
    pub const fn active(&self) -> &T {
        match self.slot {
            CompareSlot::A => &self.a,
            CompareSlot::B => &self.b,
        }
    }

    /// Mutable reference to the active slot value.
    #[must_use]
    pub const fn active_mut(&mut self) -> &mut T {
        match self.slot {
            CompareSlot::A => &mut self.a,
            CompareSlot::B => &mut self.b,
        }
    }

    /// Immutable reference to the inactive slot value.
    #[must_use]
    pub const fn inactive(&self) -> &T {
        match self.slot {
            CompareSlot::A => &self.b,
            CompareSlot::B => &self.a,
        }
    }

    /// Mutable reference to the inactive slot value.
    #[must_use]
    pub const fn inactive_mut(&mut self) -> &mut T {
        match self.slot {
            CompareSlot::A => &mut self.b,
            CompareSlot::B => &mut self.a,
        }
    }

    /// Immutable reference to a specific slot value.
    #[must_use]
    pub const fn get(&self, slot: CompareSlot) -> &T {
        match slot {
            CompareSlot::A => &self.a,
            CompareSlot::B => &self.b,
        }
    }

    /// Mutable reference to a specific slot value.
    #[must_use]
    pub const fn get_mut(&mut self, slot: CompareSlot) -> &mut T {
        match slot {
            CompareSlot::A => &mut self.a,
            CompareSlot::B => &mut self.b,
        }
    }

    /// Borrow both slot values in `(A, B)` order.
    #[must_use]
    pub const fn pair(&self) -> (&T, &T) {
        (&self.a, &self.b)
    }

    /// Borrow `(active_slot, &a, &b)` for external serialization.
    #[must_use]
    pub const fn to_parts(&self) -> (CompareSlot, &T, &T) {
        (self.slot, &self.a, &self.b)
    }

    /// Reconstruct from `(active_slot, a, b)` produced by external deserialization.
    #[must_use]
    pub const fn from_parts(slot: CompareSlot, a: T, b: T) -> Self {
        Self::with_slot(slot, a, b)
    }

    /// Consume `self` and return `(a, b)`.
    #[must_use]
    pub fn into_pair(self) -> (T, T) {
        (self.a, self.b)
    }

    /// Select `slot` as active without allocating and return a reference to it.
    pub const fn select(&mut self, slot: CompareSlot) -> &T {
        self.slot = slot;
        self.active()
    }

    /// Flip the active slot between `A` and `B` without allocating and
    /// return the newly active slot.
    pub const fn toggle(&mut self) -> CompareSlot {
        self.slot = self.slot.toggle();
        self.slot
    }

    /// Copy the active slot value into the inactive slot, reusing any
    /// existing allocation via [`Clone::clone_from`].
    pub fn copy_active_to_inactive(&mut self)
    where
        T: Clone,
    {
        match self.slot {
            CompareSlot::A => self.b.clone_from(&self.a),
            CompareSlot::B => self.a.clone_from(&self.b),
        }
    }

    /// Exchange the contents of slots `A` and `B` in place without
    /// allocating. The active [`CompareSlot`] tag remains unchanged.
    pub const fn swap(&mut self) {
        std::mem::swap(&mut self.a, &mut self.b);
    }

    /// Replace the active slot value with `value`.
    pub fn set_active(&mut self, value: T) {
        *self.active_mut() = value;
    }

    /// Replace the active slot value with `value`, returning the previous value.
    #[must_use]
    pub fn replace_active(&mut self, value: T) -> T {
        std::mem::replace(self.active_mut(), value)
    }

    /// Returns `true` when slots `A` and `B` differ.
    #[must_use]
    pub fn is_different(&self) -> bool
    where
        T: PartialEq,
    {
        self.a != self.b
    }

    /// Reset both slots to `value` and select [`CompareSlot::A`].
    pub fn reset(&mut self, value: T)
    where
        T: Clone,
    {
        self.b.clone_from(&value);
        self.a = value;
        self.slot = CompareSlot::A;
    }
}

/// Processing bypass state (active vs. bypassed).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BypassState {
    /// Normal signal processing is engaged.
    #[default]
    Active,
    /// Processing is bypassed.
    Bypassed,
}

impl BypassState {
    /// Construct from a boolean bypass flag (`true` → [`Self::Bypassed`]).
    #[must_use]
    pub const fn from_bypassed(bypassed: bool) -> Self {
        if bypassed {
            Self::Bypassed
        } else {
            Self::Active
        }
    }

    /// Returns `true` when bypassed.
    #[must_use]
    pub const fn is_bypassed(self) -> bool {
        matches!(self, Self::Bypassed)
    }

    /// Returns `true` when actively processing.
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    /// Return the opposite state without mutating `self`.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Active => Self::Bypassed,
            Self::Bypassed => Self::Active,
        }
    }

    /// Flip between [`Self::Active`] and [`Self::Bypassed`], returning the
    /// new `is_bypassed()` state.
    pub const fn toggle(&mut self) -> bool {
        *self = self.toggled();
        self.is_bypassed()
    }

    /// Engage bypass.
    pub const fn engage(&mut self) {
        *self = Self::Bypassed;
    }

    /// Disengage bypass (resume active processing).
    pub const fn disengage(&mut self) {
        *self = Self::Active;
    }

    /// Set the state from a boolean bypass flag.
    pub const fn set(&mut self, bypassed: bool) {
        *self = Self::from_bypassed(bypassed);
    }

    /// Stable lowercase label (`"active"` or `"bypassed"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Bypassed => "bypassed",
        }
    }
}

impl fmt::Display for BypassState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BypassState {
    type Err = ParseStateError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("active") {
            Ok(Self::Active)
        } else if s.eq_ignore_ascii_case("bypassed") {
            Ok(Self::Bypassed)
        } else {
            Err(ParseStateError {
                expected: "\"active\" or \"bypassed\"",
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_new_toggle_and_accessors() {
        let mut cmp = Compare::new(vec![1.0_f32, 2.0, 3.0]);
        assert_eq!(cmp.slot(), CompareSlot::A);
        assert!(!cmp.is_different());

        // Capture backing pointers to verify toggle never reallocates or moves data.
        let a_ptr = cmp.active().as_ptr();
        assert_eq!(cmp.toggle(), CompareSlot::B);
        let b_ptr = cmp.active().as_ptr();
        assert_ne!(a_ptr, b_ptr);

        cmp.active_mut().push(4.0);
        assert!(cmp.is_different());
        assert_eq!(cmp.get(CompareSlot::A), &[1.0, 2.0, 3.0]);
        assert_eq!(cmp.get(CompareSlot::B), &[1.0, 2.0, 3.0, 4.0]);

        assert_eq!(cmp.toggle(), CompareSlot::A);
        assert_eq!(cmp.active().as_ptr(), a_ptr);
        assert_eq!(cmp.inactive(), &[1.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn compare_copy_active_to_inactive_reuses_capacity() {
        let mut cmp = Compare::from_pair(Vec::with_capacity(16), Vec::with_capacity(16));
        cmp.active_mut().extend_from_slice(&[10, 20, 30]);
        let b_cap_ptr = cmp.inactive().as_ptr();
        cmp.copy_active_to_inactive();
        assert!(!cmp.is_different());
        assert_eq!(cmp.inactive(), &[10, 20, 30]);
        assert_eq!(cmp.inactive().as_ptr(), b_cap_ptr);

        // Reverse direction: B -> A.
        cmp.toggle();
        cmp.active_mut().push(40);
        let a_cap_ptr = cmp.inactive().as_ptr();
        cmp.copy_active_to_inactive();
        assert!(!cmp.is_different());
        assert_eq!(cmp.get(CompareSlot::A), &[10, 20, 30, 40]);
        assert_eq!(cmp.get(CompareSlot::A).as_ptr(), a_cap_ptr);
    }

    #[test]
    fn compare_swap_preserves_slot_tag_and_exchanges_contents() {
        let mut cmp = Compare::from_pair("warm", "bright");
        cmp.toggle();
        assert_eq!(cmp.slot(), CompareSlot::B);
        assert_eq!(*cmp.active(), "bright");

        cmp.swap();
        assert_eq!(cmp.slot(), CompareSlot::B);
        assert_eq!(*cmp.active(), "warm");
        assert_eq!(*cmp.inactive(), "bright");
        assert_eq!(cmp.pair(), (&"bright", &"warm"));
    }

    #[test]
    fn compare_set_replace_reset_and_parts() {
        let mut cmp = Compare::from_parts(CompareSlot::B, 1, 2);
        assert_eq!(cmp.to_parts(), (CompareSlot::B, &1, &2));
        assert_eq!(*cmp.active(), 2);

        let old = cmp.replace_active(99);
        assert_eq!(old, 2);
        assert_eq!(*cmp.active(), 99);

        cmp.set_active(42);
        assert_eq!(*cmp.active(), 42);
        assert!(cmp.is_different());

        cmp.reset(7);
        assert_eq!(cmp.slot(), CompareSlot::A);
        assert_eq!(cmp.into_pair(), (7, 7));
    }

    #[test]
    fn compare_slot_ab_slot_and_str_round_trips() {
        assert_eq!(CompareSlot::from(AbSlot::A), CompareSlot::A);
        assert_eq!(CompareSlot::from(AbSlot::B), CompareSlot::B);
        assert_eq!(AbSlot::from(CompareSlot::A), AbSlot::A);
        assert_eq!(AbSlot::from(CompareSlot::B), AbSlot::B);

        assert_eq!("a".parse::<CompareSlot>(), Ok(CompareSlot::A));
        assert_eq!("B".parse::<CompareSlot>(), Ok(CompareSlot::B));
        assert!("C".parse::<CompareSlot>().is_err());
        assert_eq!(CompareSlot::A.to_string(), "A");
        assert_eq!(CompareSlot::B.to_string(), "B");
    }

    #[test]
    fn bypass_state_transitions_and_parsing() {
        let mut bypass = BypassState::default();
        assert!(bypass.is_active());
        assert!(!bypass.is_bypassed());
        assert_eq!(bypass.toggled(), BypassState::Bypassed);

        assert!(bypass.toggle());
        assert!(bypass.is_bypassed());
        assert!(!bypass.is_active());

        bypass.disengage();
        assert!(bypass.is_active());
        bypass.engage();
        assert!(bypass.is_bypassed());
        bypass.set(false);
        assert_eq!(bypass, BypassState::Active);

        assert_eq!(BypassState::from_bypassed(true), BypassState::Bypassed);
        assert_eq!("active".parse::<BypassState>(), Ok(BypassState::Active));
        assert_eq!("BYPASSED".parse::<BypassState>(), Ok(BypassState::Bypassed));
        assert!("maybe".parse::<BypassState>().is_err());
        assert_eq!(BypassState::Bypassed.to_string(), "bypassed");
    }
}
