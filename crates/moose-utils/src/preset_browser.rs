//! Headless preset browser core: natural sorting, multi-word search
//! highlighting, cascading menu hover intent (barycentric safe-triangle
//! aim-cone + dwell hysteresis), 2-step confirmation arming, A/B slot
//! tracking, LRU recents, audition keep/cancel state, and filtered
//! navigation.
//!
//! Pure `std`-only logic with zero UI framework dependencies so any
//! plugin editor or host wrapper can drive a consistent preset browser.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

use crate::presets::{PresetRef, PresetScope};

/// Default hover dwell duration before switching cascading menu folders
/// while the pointer is moving inside the safe-triangle aim cone.
pub const DEFAULT_HOVER_DWELL: Duration = Duration::from_millis(180);

/// Default maximum time since the last rail movement for which the
/// diagonal safe-triangle aim cone remains active.
pub const DEFAULT_AIM_CONE_TIMEOUT: Duration = Duration::from_millis(300);

/// Default maximum number of entries retained in the LRU recent list.
pub const DEFAULT_MAX_RECENT: usize = 32;

/// Headless preset metadata consumed by [`PresetBrowserState`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct PresetMeta {
    /// Stable unique identifier for the preset.
    pub id: String,
    /// Human-readable display name.
    pub name: String,
    /// Folder or bank name containing the preset.
    pub folder: String,
    /// Musical or functional category (e.g. `"Bass"`, `"Leads"`).
    pub category: String,
    /// Preset author or sound designer.
    pub author: String,
    /// Searchable descriptive tags.
    pub tags: Vec<String>,
    /// `true` for read-only factory/bundled presets; `false` for user presets.
    pub is_factory: bool,
    /// `true` when starred/favorited by the user.
    pub is_favorite: bool,
    /// `true` when this preset is the library's default/init sound.
    pub is_default: bool,
}

/// Alias for [`PresetMeta`] when imported alongside [`crate::preset::PresetMeta`].
pub type PresetEntry = PresetMeta;

impl From<&PresetRef> for PresetMeta {
    fn from(preset: &PresetRef) -> Self {
        let category = preset.category.clone().unwrap_or_default();
        Self {
            id: preset.uuid.clone(),
            name: preset.name.clone(),
            folder: category.clone(),
            category,
            author: preset.author.clone().unwrap_or_default(),
            tags: preset.tags.clone(),
            is_factory: preset.scope == PresetScope::Factory,
            is_favorite: false,
            is_default: preset.default,
        }
    }
}

/// Top-level preset shelf filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PresetShelf {
    /// Show every preset regardless of origin.
    #[default]
    All,
    /// Show only factory/bundled presets (`is_factory == true`).
    Factory,
    /// Show only user-created presets (`is_factory == false`).
    User,
    /// Show only favorited presets (`is_favorite == true`).
    Favorites,
    /// Show recently loaded presets in LRU order.
    Recent,
}

/// Active A/B comparison slot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum AbSlot {
    /// Primary comparison slot.
    #[default]
    A,
    /// Secondary comparison slot.
    B,
}

impl AbSlot {
    /// Flip `A` to `B` or `B` to `A`.
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

/// Outcome requested when concluding a live preset audition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditionAction {
    /// Commit the currently auditioned preset and discard the saved origin.
    Keep,
    /// Abandon the audition and restore [`AuditionOrigin`].
    Cancel,
}

/// Snapshot of browser selection state captured when an audition starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditionOrigin {
    /// Active preset ID before auditioning began.
    pub active_id: Option<String>,
    /// Dirty flag before auditioning began.
    pub dirty: bool,
}

/// Natural alphanumeric comparator (case-insensitive, e.g. `"Kick 2" < "Kick 10"`).
///
/// Digit runs are compared by numerical value without fixed-width integer
/// overflow. When two strings compare equal under case-insensitive natural
/// ordering (such as `"Kick 02"` vs `"Kick 2"` or `"kick"` vs `"Kick"`),
/// raw lexicographical order breaks the tie so the relation is a strict
/// total order.
#[must_use]
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut a_rest = a;
    let mut b_rest = b;

    while !a_rest.is_empty() && !b_rest.is_empty() {
        let a_digit = a_rest.as_bytes()[0].is_ascii_digit();
        let b_digit = b_rest.as_bytes()[0].is_ascii_digit();

        if a_digit && b_digit {
            let a_end = a_rest
                .bytes()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(a_rest.len());
            let b_end = b_rest
                .bytes()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(b_rest.len());

            let a_num = a_rest[..a_end].trim_start_matches('0');
            let b_num = b_rest[..b_end].trim_start_matches('0');

            let ord = a_num.len().cmp(&b_num.len()).then_with(|| a_num.cmp(b_num));
            if ord != Ordering::Equal {
                return ord;
            }

            a_rest = &a_rest[a_end..];
            b_rest = &b_rest[b_end..];
            continue;
        }

        let Some(ca) = a_rest.chars().next() else {
            break;
        };
        let Some(cb) = b_rest.chars().next() else {
            break;
        };

        let ord = ca.to_lowercase().cmp(cb.to_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }

        a_rest = &a_rest[ca.len_utf8()..];
        b_rest = &b_rest[cb.len_utf8()..];
    }

    match (a_rest.is_empty(), b_rest.is_empty()) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => a.cmp(b),
    }
}

/// Case-insensitive multi-word search returning sorted, non-overlapping
/// byte ranges `(start, end)` in `haystack` for UI highlighting.
///
/// - An empty or whitespace-only `query` matches with `Some(Vec::new())`.
/// - Every whitespace-separated word in `query` must appear at least once
///   in `haystack`; otherwise returns `None`.
/// - All returned byte indices are guaranteed to lie on UTF-8 char
///   boundaries of `haystack`.
#[must_use]
pub fn match_spans(haystack: &str, query: &str) -> Option<Vec<(usize, usize)>> {
    let tokens: Vec<Vec<char>> = query
        .split_whitespace()
        .map(|tok| tok.chars().flat_map(char::to_lowercase).collect())
        .collect();

    if tokens.is_empty() {
        return Some(Vec::new());
    }

    // Fold haystack into lowercase characters while preserving each
    // character's original UTF-8 byte span in `haystack`.
    let mut folded: Vec<(char, usize, usize)> = Vec::with_capacity(haystack.len());
    for (byte_idx, ch) in haystack.char_indices() {
        let byte_end = byte_idx + ch.len_utf8();
        for lower in ch.to_lowercase() {
            folded.push((lower, byte_idx, byte_end));
        }
    }

    let mut raw_spans: Vec<(usize, usize)> = Vec::new();
    for needle in &tokens {
        let needle_len = needle.len();
        if needle_len == 0 || needle_len > folded.len() {
            return None;
        }

        let mut found_any = false;
        let mut idx = 0;
        while idx + needle_len <= folded.len() {
            let matches = (0..needle_len).all(|offset| folded[idx + offset].0 == needle[offset]);
            if matches {
                let start = folded[idx].1;
                let end = folded[idx + needle_len - 1].2;
                raw_spans.push((start, end));
                found_any = true;
                idx += needle_len;
            } else {
                idx += 1;
            }
        }

        if !found_any {
            return None;
        }
    }

    raw_spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_spans.len());
    for (start, end) in raw_spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            if end > last.1 {
                last.1 = end;
            }
        } else {
            merged.push((start, end));
        }
    }

    Some(merged)
}

/// Lightweight 2D point for headless pointer geometry.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Point2 {
    pub x: f32,
    pub y: f32,
}

impl Point2 {
    /// Construct a 2D point.
    #[must_use]
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// Lightweight axis-aligned rectangle for headless hit/aim-cone tests.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect2 {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect2 {
    /// Construct a rectangle from origin `(x, y)` and size `(w, h)`.
    #[must_use]
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    /// Returns `true` when `p` lies inside or on the boundary of `self`.
    #[must_use]
    pub fn contains(self, p: Point2) -> bool {
        p.x >= self.x && p.x <= self.x + self.w && p.y >= self.y && p.y <= self.y + self.h
    }
}

/// Exact barycentric/cross-product point-in-triangle test for the diagonal
/// safe-triangle aim cone.
#[inline]
#[must_use]
pub fn point_in_triangle(p: Point2, a: Point2, b: Point2, c: Point2) -> bool {
    let sign = |p1: Point2, p2: Point2, p3: Point2| {
        (p1.x - p3.x) * (p2.y - p3.y) - (p2.x - p3.x) * (p1.y - p3.y)
    };
    let d1 = sign(p, a, b);
    let d2 = sign(p, b, c);
    let d3 = sign(p, c, a);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

/// Result of a single [`HoverIntent::update`] step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverOutcome {
    /// New folder/target ID to activate, if the hover switched this step.
    pub switched_to: Option<String>,
    /// `true` when a dwell timer is actively counting down and the caller
    /// should schedule another tick/frame.
    pub needs_frame: bool,
}

/// Cascading-menu hover intent controller using a barycentric
/// safe-triangle aim cone plus 180 ms dwell hysteresis.
#[derive(Debug, Clone)]
pub struct HoverIntent {
    dwell: Duration,
    aim_cone_timeout: Duration,
    last_rail_pos: Option<Point2>,
    last_move_at: Option<Instant>,
    pending_target: Option<(String, Instant)>,
}

impl Default for HoverIntent {
    fn default() -> Self {
        Self::new()
    }
}

impl HoverIntent {
    /// Create a hover intent controller with the default 180 ms dwell
    /// and 300 ms aim-cone timeout.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_timings(DEFAULT_HOVER_DWELL, DEFAULT_AIM_CONE_TIMEOUT)
    }

    /// Create a hover intent controller with custom dwell and aim-cone
    /// timeout durations.
    #[must_use]
    pub const fn with_timings(dwell: Duration, aim_cone_timeout: Duration) -> Self {
        Self {
            dwell,
            aim_cone_timeout,
            last_rail_pos: None,
            last_move_at: None,
            pending_target: None,
        }
    }

    /// Configured dwell hysteresis duration.
    #[must_use]
    pub const fn dwell(&self) -> Duration {
        self.dwell
    }

    /// Configured aim-cone timeout duration.
    #[must_use]
    pub const fn aim_cone_timeout(&self) -> Duration {
        self.aim_cone_timeout
    }

    /// Target currently waiting out the dwell timer, if any.
    #[must_use]
    pub fn pending_target(&self) -> Option<&str> {
        self.pending_target.as_ref().map(|(id, _)| id.as_str())
    }

    /// Clear all tracked pointer and pending dwell state.
    pub fn reset(&mut self) {
        self.last_rail_pos = None;
        self.last_move_at = None;
        self.pending_target = None;
    }

    /// Advance the hover state machine for one pointer sample.
    ///
    /// - When the pointer enters `flyout_rect`, hover tracking resets and
    ///   no switch occurs.
    /// - When moving diagonally toward `flyout_rect` inside the
    ///   safe-triangle aim cone within `aim_cone_timeout`, switching to
    ///   `hovered_target` is deferred until the pointer dwells on the same
    ///   target for at least `dwell` (default 180 ms).
    /// - Otherwise, hovering a different target switches immediately.
    #[must_use]
    pub fn update(
        &mut self,
        active_target: &str,
        pointer: Option<Point2>,
        hovered_target: Option<&str>,
        flyout_rect: Option<Rect2>,
        now: Instant,
    ) -> HoverOutcome {
        if let (Some(p), Some(fr)) = (pointer, flyout_rect)
            && fr.contains(p)
        {
            self.reset();
            return HoverOutcome {
                switched_to: None,
                needs_frame: false,
            };
        }

        let Some(cand) = hovered_target else {
            self.pending_target = None;
            return HoverOutcome {
                switched_to: None,
                needs_frame: false,
            };
        };

        if cand == active_target {
            if let Some(p) = pointer {
                self.last_rail_pos = Some(p);
                self.last_move_at = Some(now);
            }
            self.pending_target = None;
            return HoverOutcome {
                switched_to: None,
                needs_frame: false,
            };
        }

        let in_aim_cone = if let (Some(cur), Some(fr), Some(prev), Some(last_at)) =
            (pointer, flyout_rect, self.last_rail_pos, self.last_move_at)
            && now.saturating_duration_since(last_at) < self.aim_cone_timeout
        {
            let edge_x = if prev.x <= fr.x { fr.x } else { fr.x + fr.w };
            let moving_toward_flyout = (cur.x - prev.x) * (edge_x - prev.x) > 0.0;
            let v_top = Point2::new(edge_x, fr.y);
            let v_bot = Point2::new(edge_x, fr.y + fr.h);
            moving_toward_flyout && point_in_triangle(cur, prev, v_top, v_bot)
        } else {
            false
        };

        if in_aim_cone {
            match &self.pending_target {
                Some((pf, since)) if pf == cand => {
                    if now.saturating_duration_since(*since) >= self.dwell {
                        self.pending_target = None;
                        if let Some(p) = pointer {
                            self.last_rail_pos = Some(p);
                            self.last_move_at = Some(now);
                        }
                        return HoverOutcome {
                            switched_to: Some(cand.to_owned()),
                            needs_frame: false,
                        };
                    }
                    return HoverOutcome {
                        switched_to: None,
                        needs_frame: true,
                    };
                }
                _ => {
                    self.pending_target = Some((cand.to_owned(), now));
                    return HoverOutcome {
                        switched_to: None,
                        needs_frame: true,
                    };
                }
            }
        }

        self.pending_target = None;
        if let Some(p) = pointer {
            self.last_rail_pos = Some(p);
            self.last_move_at = Some(now);
        }
        HoverOutcome {
            switched_to: Some(cand.to_owned()),
            needs_frame: false,
        }
    }
}

/// Two-step confirmation guard for destructive actions (delete / overwrite).
///
/// Tracks the armed target ID so changing or deleting the target
/// automatically disarms the pending confirmation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfirmArm {
    armed_id: Option<String>,
}

impl ConfirmArm {
    /// Create a disarmed confirmation guard.
    #[must_use]
    pub const fn new() -> Self {
        Self { armed_id: None }
    }

    /// Currently armed target ID, if any.
    #[must_use]
    pub fn armed_id(&self) -> Option<&str> {
        self.armed_id.as_deref()
    }

    /// Returns `true` if any target is currently armed.
    #[must_use]
    pub const fn is_armed(&self) -> bool {
        self.armed_id.is_some()
    }

    /// Returns `true` if `id` is the currently armed target.
    #[must_use]
    pub fn is_armed_for(&self, id: &str) -> bool {
        self.armed_id.as_deref() == Some(id)
    }

    /// Arm confirmation for `id`, replacing any previous target.
    pub fn arm(&mut self, id: impl Into<String>) {
        self.armed_id = Some(id.into());
    }

    /// Disarm unconditionally.
    pub fn cancel(&mut self) {
        self.armed_id = None;
    }

    /// Disarm if `id` matches the armed target (e.g. when `id` is deleted).
    /// Returns `true` if an armed state was cleared.
    pub fn cancel_if_matches(&mut self, id: &str) -> bool {
        if self.is_armed_for(id) {
            self.armed_id = None;
            true
        } else {
            false
        }
    }

    /// Keep arming only if `current_target` still matches the armed ID;
    /// otherwise disarm. Returns `true` if an armed state was cleared.
    pub fn sync_target(&mut self, current_target: Option<&str>) -> bool {
        match (&self.armed_id, current_target) {
            (Some(armed), Some(cur)) if armed == cur => false,
            (Some(_), _) => {
                self.armed_id = None;
                true
            }
            (None, _) => false,
        }
    }

    /// Two-step trigger: returns `true` (and disarms) if `id` was already
    /// armed; otherwise arms `id` and returns `false`.
    pub fn trigger(&mut self, id: &str) -> bool {
        if self.is_armed_for(id) {
            self.armed_id = None;
            true
        } else {
            self.armed_id = Some(id.to_owned());
            false
        }
    }
}

/// Complete headless state for an audio-plugin preset browser.
#[derive(Debug, Clone)]
pub struct PresetBrowserState {
    /// Currently loaded preset ID, if any.
    pub active_id: Option<String>,
    /// `true` when parameters have been modified since loading `active_id`.
    pub dirty: bool,
    /// Active A/B comparison slot.
    pub ab_slot: AbSlot,
    /// Active top-level shelf filter.
    pub shelf: PresetShelf,
    /// Optional folder filter.
    pub folder: Option<String>,
    /// Optional category filter.
    pub category: Option<String>,
    /// Optional tag filter (matched case-insensitively).
    pub tag: Option<String>,
    /// Live multi-word search query.
    pub query: String,
    /// Recently loaded preset IDs in LRU order (most recent first).
    pub recent: Vec<String>,
    /// Maximum number of entries kept in [`Self::recent`].
    pub max_recent: usize,
    /// Saved origin when auditioning presets (`Keep` commits, `Cancel` restores).
    pub audition_origin: Option<AuditionOrigin>,
    /// Two-step confirmation state for preset deletion.
    pub delete_arm: ConfirmArm,
    /// Two-step confirmation state for preset overwrite.
    pub overwrite_arm: ConfirmArm,
    /// Cascading-menu hover intent controller.
    pub hover_intent: HoverIntent,
}

impl Default for PresetBrowserState {
    fn default() -> Self {
        Self::new()
    }
}

impl PresetBrowserState {
    /// Construct a clean browser state with default limits and empty filters.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active_id: None,
            dirty: false,
            ab_slot: AbSlot::A,
            shelf: PresetShelf::All,
            folder: None,
            category: None,
            tag: None,
            query: String::new(),
            recent: Vec::new(),
            max_recent: DEFAULT_MAX_RECENT,
            audition_origin: None,
            delete_arm: ConfirmArm::new(),
            overwrite_arm: ConfirmArm::new(),
            hover_intent: HoverIntent::new(),
        }
    }

    /// Record `id` as the most recently used preset (LRU move-to-front).
    pub fn record_recent(&mut self, id: impl Into<String>) {
        if self.max_recent == 0 {
            return;
        }
        let id = id.into();
        if id.is_empty() {
            return;
        }
        self.recent.retain(|existing| existing != &id);
        self.recent.insert(0, id);
        self.recent.truncate(self.max_recent);
    }

    /// Remove `id` from the recent list.
    pub fn remove_recent(&mut self, id: &str) {
        self.recent.retain(|existing| existing != id);
    }

    /// Select a new active preset, clearing `dirty`, updating recents,
    /// and syncing delete/overwrite confirmation arms.
    pub fn set_active(&mut self, id: Option<String>) {
        self.active_id = id;
        self.dirty = false;
        if let Some(ref active) = self.active_id {
            let active_clone = active.clone();
            self.record_recent(active_clone);
        }
        let cur = self.active_id.as_deref();
        self.delete_arm.sync_target(cur);
        self.overwrite_arm.sync_target(cur);
    }

    /// Update the search query and disarm pending destructive actions.
    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.delete_arm.cancel();
        self.overwrite_arm.cancel();
    }

    /// Update the active shelf and disarm pending destructive actions.
    pub fn set_shelf(&mut self, next_shelf: PresetShelf) {
        self.shelf = next_shelf;
        self.delete_arm.cancel();
        self.overwrite_arm.cancel();
    }

    /// Toggle the A/B comparison slot and return the new active slot.
    pub fn toggle_ab(&mut self) -> AbSlot {
        self.ab_slot = self.ab_slot.toggle();
        self.ab_slot
    }

    /// Begin an audition session, capturing the current `active_id` and
    /// `dirty` flag if no audition is already active.
    pub fn begin_audition(&mut self) {
        if self.audition_origin.is_none() {
            self.audition_origin = Some(AuditionOrigin {
                active_id: self.active_id.clone(),
                dirty: self.dirty,
            });
        }
    }

    /// Finish an audition session.
    ///
    /// - [`AuditionAction::Keep`]: commits the current selection, clears
    ///   `audition_origin`, and returns `None`.
    /// - [`AuditionAction::Cancel`]: restores `active_id` and `dirty` from
    ///   `audition_origin` and returns `Some(origin)` so the caller can
    ///   restore DSP state.
    pub fn finish_audition(&mut self, action: AuditionAction) -> Option<AuditionOrigin> {
        self.delete_arm.cancel();
        self.overwrite_arm.cancel();
        let origin = self.audition_origin.take()?;
        match action {
            AuditionAction::Keep => None,
            AuditionAction::Cancel => {
                self.active_id.clone_from(&origin.active_id);
                self.dirty = origin.dirty;
                Some(origin)
            }
        }
    }

    /// Notify the browser that preset `id` was deleted, automatically
    /// disarming confirmations, removing it from recents, and clearing
    /// stale active/audition references.
    pub fn on_preset_deleted(&mut self, id: &str) {
        self.delete_arm.cancel_if_matches(id);
        self.overwrite_arm.cancel_if_matches(id);
        self.remove_recent(id);
        if self.active_id.as_deref() == Some(id) {
            self.active_id = None;
            self.dirty = false;
        }
        if let Some(ref mut origin) = self.audition_origin
            && origin.active_id.as_deref() == Some(id)
        {
            origin.active_id = None;
        }
    }

    /// Return indices into `presets` matching all active filters, sorted
    /// with [`natural_cmp`] on preset name (or LRU recency order when
    /// browsing [`PresetShelf::Recent`] with an empty query).
    #[must_use]
    pub fn filtered_indices(&self, presets: &[PresetMeta]) -> Vec<usize> {
        let has_query = !self.query.trim().is_empty();

        let mut indices: Vec<usize> = presets
            .iter()
            .enumerate()
            .filter(|(_, preset)| self.matches_preset(preset, has_query))
            .map(|(idx, _)| idx)
            .collect();

        if self.shelf == PresetShelf::Recent && !has_query {
            indices.sort_by(|&a, &b| {
                let ra = self
                    .recent
                    .iter()
                    .position(|id| id == &presets[a].id)
                    .unwrap_or(usize::MAX);
                let rb = self
                    .recent
                    .iter()
                    .position(|id| id == &presets[b].id)
                    .unwrap_or(usize::MAX);
                ra.cmp(&rb)
                    .then_with(|| natural_cmp(&presets[a].name, &presets[b].name))
                    .then_with(|| presets[a].id.cmp(&presets[b].id))
            });
        } else {
            indices.sort_by(|&a, &b| {
                natural_cmp(&presets[a].name, &presets[b].name)
                    .then_with(|| presets[a].id.cmp(&presets[b].id))
            });
        }

        indices
    }

    /// Step through the currently filtered preset list by `delta`
    /// (wrapping around at both ends) and return the target index in
    /// `presets`.
    ///
    /// Returns `None` when the filtered list is empty.
    #[must_use]
    pub fn step(&self, presets: &[PresetMeta], delta: isize) -> Option<usize> {
        let list = self.filtered_indices(presets);
        if list.is_empty() {
            return None;
        }

        let len = list.len();
        let current_pos = self
            .active_id
            .as_deref()
            .and_then(|active| list.iter().position(|&idx| presets[idx].id == active));

        let next_pos = match current_pos {
            Some(pos) => {
                if delta >= 0 {
                    let step = delta.unsigned_abs() % len;
                    (pos + step) % len
                } else {
                    let step = delta.unsigned_abs() % len;
                    (pos + len - step) % len
                }
            }
            None => {
                if delta < 0 {
                    len - 1
                } else {
                    0
                }
            }
        };

        Some(list[next_pos])
    }

    fn matches_preset(&self, preset: &PresetMeta, has_query: bool) -> bool {
        let shelf_ok = match self.shelf {
            PresetShelf::All => true,
            PresetShelf::Factory => preset.is_factory,
            PresetShelf::User => !preset.is_factory,
            PresetShelf::Favorites => preset.is_favorite,
            PresetShelf::Recent => self.recent.iter().any(|id| id == &preset.id),
        };
        if !shelf_ok {
            return false;
        }

        if let Some(ref folder) = self.folder
            && preset.folder != *folder
        {
            return false;
        }

        if let Some(ref category) = self.category
            && preset.category != *category
        {
            return false;
        }

        if let Some(ref tag) = self.tag
            && !preset.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
        {
            return false;
        }

        if has_query {
            let mut searchable = String::with_capacity(
                preset.name.len()
                    + preset.folder.len()
                    + preset.category.len()
                    + preset.author.len()
                    + 16,
            );
            searchable.push_str(&preset.name);
            for field in [&preset.folder, &preset.category, &preset.author] {
                if !field.is_empty() {
                    searchable.push(' ');
                    searchable.push_str(field);
                }
            }
            for tag in &preset.tags {
                if !tag.is_empty() {
                    searchable.push(' ');
                    searchable.push_str(tag);
                }
            }
            if match_spans(&searchable, &self.query).is_none() {
                return false;
            }
        }

        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_presets() -> Vec<PresetMeta> {
        vec![
            PresetMeta {
                id: "p10".into(),
                name: "Kick 10".into(),
                folder: "Drums".into(),
                category: "Kick".into(),
                author: "Studio".into(),
                tags: vec!["punchy".into(), "club".into()],
                is_factory: true,
                is_favorite: false,
                is_default: false,
            },
            PresetMeta {
                id: "p2".into(),
                name: "Kick 2".into(),
                folder: "Drums".into(),
                category: "Kick".into(),
                author: "Studio".into(),
                tags: vec!["deep".into(), "club".into()],
                is_factory: true,
                is_favorite: true,
                is_default: true,
            },
            PresetMeta {
                id: "p1".into(),
                name: "Kick 1".into(),
                folder: "Drums".into(),
                category: "Kick".into(),
                author: "Alex".into(),
                tags: vec!["tight".into()],
                is_factory: false,
                is_favorite: true,
                is_default: false,
            },
            PresetMeta {
                id: "b1".into(),
                name: "Warm Sub Bass".into(),
                folder: "Synth".into(),
                category: "Bass".into(),
                author: "Alex".into(),
                tags: vec!["warm".into(), "analog".into()],
                is_factory: false,
                is_favorite: false,
                is_default: false,
            },
        ]
    }

    #[test]
    fn natural_cmp_orders_numbers_naturally() {
        assert_eq!(natural_cmp("Kick 2", "Kick 10"), Ordering::Less);
        assert_eq!(natural_cmp("Kick 10", "Kick 2"), Ordering::Greater);
        assert_eq!(natural_cmp("Preset 1", "Preset 1"), Ordering::Equal);
        assert_eq!(natural_cmp("a1b2", "a1b10"), Ordering::Less);
        assert_eq!(natural_cmp("bass 09", "Bass 10"), Ordering::Less);

        // Arbitrarily large digit runs do not overflow.
        let big_a = "Track 99999999999999999999999999999";
        let big_b = "Track 100000000000000000000000000000";
        assert_eq!(natural_cmp(big_a, big_b), Ordering::Less);

        // Total order tie-breaking on case/leading-zero variants.
        assert_ne!(natural_cmp("Kick 02", "Kick 2"), Ordering::Equal);
        assert_eq!(
            natural_cmp("Kick 02", "Kick 2"),
            natural_cmp("Kick 2", "Kick 02").reverse()
        );
    }

    #[test]
    fn match_spans_handles_multi_word_case_insensitive_and_utf8() {
        assert_eq!(match_spans("Warm Sub Bass", ""), Some(vec![]));
        assert_eq!(match_spans("Warm Sub Bass", "   "), Some(vec![]));

        let spans = match_spans("Warm Sub Bass", "bass warm").expect("should match");
        assert_eq!(spans, vec![(0, 4), (9, 13)]);
        assert_eq!(&"Warm Sub Bass"[spans[0].0..spans[0].1], "Warm");
        assert_eq!(&"Warm Sub Bass"[spans[1].0..spans[1].1], "Bass");

        // Overlapping / adjacent tokens merge cleanly.
        let merged = match_spans("SubBass", "sub bass").expect("should match");
        assert_eq!(merged, vec![(0, 7)]);

        // Missing token fails the match.
        assert_eq!(match_spans("Warm Sub Bass", "warm lead"), None);

        // Multi-byte UTF-8 boundaries stay valid.
        let text = "Café Éclair";
        let utf8_spans = match_spans(text, "café éclair").expect("utf8 match");
        for (start, end) in utf8_spans {
            assert!(text.is_char_boundary(start));
            assert!(text.is_char_boundary(end));
            assert!(start < end);
        }
    }

    #[test]
    fn hover_intent_safe_triangle_and_180ms_dwell() {
        let mut intent = HoverIntent::new();
        assert_eq!(intent.dwell(), Duration::from_millis(180));

        let flyout = Rect2::new(120.0, 0.0, 200.0, 200.0);
        let t0 = Instant::now();

        // Establish rail position on the active folder ("Drums").
        let r0 = intent.update(
            "Drums",
            Some(Point2::new(20.0, 50.0)),
            Some("Drums"),
            Some(flyout),
            t0,
        );
        assert_eq!(r0.switched_to, None);
        assert!(!r0.needs_frame);

        // Move diagonally toward the flyout over another folder ("Synth")
        // within the safe triangle: should defer switching and request a frame.
        let t1 = t0 + Duration::from_millis(50);
        let r1 = intent.update(
            "Drums",
            Some(Point2::new(60.0, 80.0)),
            Some("Synth"),
            Some(flyout),
            t1,
        );
        assert_eq!(r1.switched_to, None);
        assert!(r1.needs_frame);
        assert_eq!(intent.pending_target(), Some("Synth"));

        // Still inside aim cone before 180 ms dwell completes: keep waiting.
        let t2 = t1 + Duration::from_millis(100);
        let r2 = intent.update(
            "Drums",
            Some(Point2::new(70.0, 85.0)),
            Some("Synth"),
            Some(flyout),
            t2,
        );
        assert_eq!(r2.switched_to, None);
        assert!(r2.needs_frame);

        // Once 180 ms dwell elapses, commit the switch.
        let t3 = t1 + Duration::from_millis(180);
        let r3 = intent.update(
            "Drums",
            Some(Point2::new(70.0, 85.0)),
            Some("Synth"),
            Some(flyout),
            t3,
        );
        assert_eq!(r3.switched_to.as_deref(), Some("Synth"));
        assert!(!r3.needs_frame);
        assert_eq!(intent.pending_target(), None);

        // Moving straight vertically (not toward flyout) switches immediately.
        let t4 = t3 + Duration::from_millis(20);
        let r4 = intent.update(
            "Synth",
            Some(Point2::new(70.0, 120.0)),
            Some("FX"),
            Some(flyout),
            t4,
        );
        assert_eq!(r4.switched_to.as_deref(), Some("FX"));
        assert!(!r4.needs_frame);

        // Entering the flyout resets hover intent without switching.
        let t5 = t4 + Duration::from_millis(20);
        let r5 = intent.update(
            "FX",
            Some(Point2::new(150.0, 100.0)),
            Some("Drums"),
            Some(flyout),
            t5,
        );
        assert_eq!(r5.switched_to, None);
        assert!(!r5.needs_frame);
    }

    #[test]
    fn confirm_arm_two_step_and_target_change_auto_cancel() {
        let mut arm = ConfirmArm::new();
        assert!(!arm.is_armed());

        // First trigger arms the target.
        assert!(!arm.trigger("p1"));
        assert!(arm.is_armed_for("p1"));

        // Switching target via sync_target auto-cancels.
        assert!(arm.sync_target(Some("p2")));
        assert!(!arm.is_armed());

        // Arming a different ID replaces the previous one rather than confirming.
        assert!(!arm.trigger("p1"));
        assert!(!arm.trigger("p2"));
        assert!(arm.is_armed_for("p2"));

        // Deleting the armed target auto-cancels.
        assert!(arm.cancel_if_matches("p2"));
        assert!(!arm.is_armed());

        // Two consecutive triggers on the same ID confirm and disarm.
        assert!(!arm.trigger("p3"));
        assert!(arm.trigger("p3"));
        assert!(!arm.is_armed());
    }

    #[test]
    fn filtered_indices_sorts_naturally_and_respects_filters() {
        let presets = sample_presets();
        let mut state = PresetBrowserState::new();

        // All presets sorted naturally: Kick 1, Kick 2, Kick 10, Warm Sub Bass.
        let all = state.filtered_indices(&presets);
        let names: Vec<&str> = all.iter().map(|&i| presets[i].name.as_str()).collect();
        assert_eq!(names, vec!["Kick 1", "Kick 2", "Kick 10", "Warm Sub Bass"]);

        // Shelf filters.
        state.set_shelf(PresetShelf::Factory);
        assert_eq!(state.filtered_indices(&presets), vec![1, 0]);

        state.set_shelf(PresetShelf::User);
        assert_eq!(state.filtered_indices(&presets), vec![2, 3]);

        state.set_shelf(PresetShelf::Favorites);
        assert_eq!(state.filtered_indices(&presets), vec![2, 1]);

        // Recent shelf preserves LRU order.
        state.record_recent("p10");
        state.record_recent("b1");
        state.set_shelf(PresetShelf::Recent);
        assert_eq!(state.filtered_indices(&presets), vec![3, 0]);

        // Multi-word query across name + tags + author.
        state.set_shelf(PresetShelf::All);
        state.set_query("club deep");
        assert_eq!(state.filtered_indices(&presets), vec![1]);

        // Folder / category / tag filters.
        state.set_query("");
        state.folder = Some("Drums".into());
        state.tag = Some("CLUB".into());
        assert_eq!(state.filtered_indices(&presets), vec![1, 0]);
    }

    #[test]
    fn step_wraps_and_audition_keep_cancel_work() {
        let presets = sample_presets();
        let mut state = PresetBrowserState::new();

        // With no active preset, +1 selects first, -1 selects last.
        assert_eq!(state.step(&presets, 1), Some(2)); // "Kick 1"
        assert_eq!(state.step(&presets, -1), Some(3)); // "Warm Sub Bass"

        // Forward and backward wrap-around from active preset.
        state.set_active(Some("p1".into())); // index 2 ("Kick 1", pos 0)
        assert_eq!(state.step(&presets, 1), Some(1)); // "Kick 2" (pos 1)
        assert_eq!(state.step(&presets, -1), Some(3)); // wraps to "Warm Sub Bass" (pos 3)
        assert_eq!(state.step(&presets, 4), Some(2)); // full cycle back to "Kick 1"

        // Empty filtered list returns None.
        state.set_query("nonexistent_xyz");
        assert_eq!(state.step(&presets, 1), None);
        state.set_query("");

        // Audition Cancel restores original active_id and dirty flag.
        state.dirty = true;
        state.begin_audition();
        state.set_active(Some("b1".into()));
        assert!(!state.dirty);
        let restored = state
            .finish_audition(AuditionAction::Cancel)
            .expect("cancel returns origin");
        assert_eq!(restored.active_id.as_deref(), Some("p1"));
        assert!(restored.dirty);
        assert_eq!(state.active_id.as_deref(), Some("p1"));
        assert!(state.dirty);

        // Audition Keep commits new selection.
        state.begin_audition();
        state.set_active(Some("p2".into()));
        assert_eq!(state.finish_audition(AuditionAction::Keep), None);
        assert_eq!(state.active_id.as_deref(), Some("p2"));

        // Deleting active preset disarms and clears references.
        state.delete_arm.arm("p2");
        state.on_preset_deleted("p2");
        assert!(!state.delete_arm.is_armed());
        assert_eq!(state.active_id, None);
        assert!(!state.recent.iter().any(|id| id == "p2"));

        // A/B slot toggles cleanly.
        assert_eq!(state.ab_slot, AbSlot::A);
        assert_eq!(state.toggle_ab(), AbSlot::B);
        assert_eq!(state.toggle_ab(), AbSlot::A);
    }
}
