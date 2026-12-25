//! Small parts of a preset browser that need no window: natural name order
//! and the hover rule for cascading folders.

use std::cmp::Ordering;
use std::time::{Duration, Instant};

/// Default hover dwell duration before switching cascading menu folders
/// while the pointer is moving inside the safe-triangle aim cone.
pub const DEFAULT_HOVER_DWELL: Duration = Duration::from_millis(180);

/// Default maximum time since the last rail movement for which the
/// diagonal safe-triangle aim cone remains active.
pub const DEFAULT_AIM_CONE_TIMEOUT: Duration = Duration::from_millis(300);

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
