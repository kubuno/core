//! Tap versus long press: the recogniser the shells feed with one finger's touch events.
//!
//! A finger that goes down and comes up without leaving a small radius is a **tap**; one that stays down within that
//! radius for [`LONG_PRESS`] is a **long press**, fired once while the finger is still down (not at lift), and the lift
//! that follows is then not a tap. Moving beyond the slop makes the touch a drag (neither). Time is passed in by the
//! caller (any monotonic clock as a [`Duration`]), so the logic is deterministic and testable without a device.
//!
//! The shells keep their own drag, pan and pinch handling; this only decides tap / long press, and must be told when a
//! second finger lands ([`PressTracker::cancel`]) since a pinch is neither.

use std::time::Duration;

/// How long a finger must stay put to be a long press.
pub const LONG_PRESS: Duration = Duration::from_millis(500);

/// How far (physical px) a finger may wander and still be a tap / a long press. About 5 mm on a phone.
pub const SLOP: f32 = 18.0;

/// What a finger gesture turned out to be, at the moment its finger lifts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PressEnd {
    /// A quick tap at this point (where the finger went down).
    Tap(f32, f32),
    /// Nothing to do: the touch dragged, was cancelled, or already fired its long press.
    None,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Idle,
    /// Finger down at the point since `since`, still within the slop; a long press may fire.
    Pressed { x: f32, y: f32, since: Duration },
    /// Finger down, but no long press can happen (no handler under it): it can still be a tap.
    TapOnly { x: f32, y: f32 },
    /// The long press fired: the lift is not a tap.
    Fired,
    /// The finger dragged or a second finger came: neither a tap nor a long press.
    Spent,
}

/// One finger's tap / long-press state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PressTracker {
    state: State,
}

impl Default for PressTracker {
    fn default() -> Self {
        Self { state: State::Idle }
    }
}

impl PressTracker {
    /// The finger went down at `(x, y)` at time `now`.
    pub fn down(&mut self, x: f32, y: f32, now: Duration) {
        self.state = State::Pressed { x, y, since: now };
    }

    /// The finger moved to `(x, y)`: beyond the slop it is a drag.
    pub fn moved(&mut self, x: f32, y: f32) {
        let origin = match self.state {
            State::Pressed { x, y, .. } | State::TapOnly { x, y } => (x, y),
            _ => return,
        };
        if ((x - origin.0).powi(2) + (y - origin.1).powi(2)).sqrt() > SLOP {
            self.state = State::Spent;
        }
    }

    /// A second finger landed, or the system took the touch away: no tap, no long press.
    pub fn cancel(&mut self) {
        if self.state != State::Idle {
            self.state = State::Spent;
        }
    }

    /// The finger lifted: a [`PressEnd::Tap`] when it was a plain tap.
    pub fn up(&mut self) -> PressEnd {
        let end = match self.state {
            State::Pressed { x, y, .. } | State::TapOnly { x, y } => PressEnd::Tap(x, y),
            _ => PressEnd::None,
        };
        self.state = State::Idle;
        end
    }

    /// How long until a long press is due (zero when it is), `None` when no press is waiting. A shell uses it as the
    /// timeout of its event wait, so the long press fires on time rather than at the next poll.
    pub fn due_in(&self, now: Duration) -> Option<Duration> {
        match self.state {
            State::Pressed { since, .. } => Some((since + LONG_PRESS).saturating_sub(now)),
            _ => None,
        }
    }

    /// Call every loop iteration. When the long-press time has passed with the finger still, asks `has_handler(x, y)`
    /// whether anything under the finger handles a long press: if so the gesture becomes a long press, returned once as
    /// its point (and the lift is no tap); if not, the touch stays a plain tap.
    pub fn tick(&mut self, now: Duration, has_handler: impl FnOnce(f32, f32) -> bool) -> Option<(f32, f32)> {
        let State::Pressed { x, y, since } = self.state else { return None };
        if now < since + LONG_PRESS {
            return None;
        }
        if has_handler(x, y) {
            self.state = State::Fired;
            Some((x, y))
        } else {
            self.state = State::TapOnly { x, y };
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_quick_touch_is_a_tap_at_its_start_point() {
        let mut t = PressTracker::default();
        t.down(10.0, 20.0, ms(0));
        t.moved(12.0, 22.0);
        assert_eq!(t.tick(ms(100), |_, _| true), None);
        assert_eq!(t.up(), PressEnd::Tap(10.0, 20.0));
        assert_eq!(t.up(), PressEnd::None);
    }

    #[test]
    fn a_still_finger_fires_one_long_press_and_the_lift_is_no_tap() {
        let mut t = PressTracker::default();
        t.down(5.0, 6.0, ms(1000));
        assert_eq!(t.due_in(ms(1100)), Some(ms(400)));
        assert_eq!(t.tick(ms(1499), |_, _| true), None);
        assert_eq!(t.tick(ms(1500), |_, _| true), Some((5.0, 6.0)));
        assert_eq!(t.due_in(ms(1600)), None);
        assert_eq!(t.tick(ms(2500), |_, _| true), None, "fires only once");
        assert_eq!(t.up(), PressEnd::None);
    }

    #[test]
    fn a_drag_is_neither_a_tap_nor_a_long_press() {
        let mut t = PressTracker::default();
        t.down(0.0, 0.0, ms(0));
        t.moved(10.0, 10.0);
        assert_eq!(t.tick(ms(600), |_, _| true), Some((0.0, 0.0)), "still within the slop (14 px)");
        let mut t = PressTracker::default();
        t.down(0.0, 0.0, ms(0));
        t.moved(30.0, 0.0);
        assert_eq!(t.tick(ms(600), |_, _| true), None);
        assert_eq!(t.up(), PressEnd::None);
    }

    #[test]
    fn a_second_finger_cancels_everything() {
        let mut t = PressTracker::default();
        t.down(0.0, 0.0, ms(0));
        t.cancel();
        assert_eq!(t.tick(ms(900), |_, _| true), None);
        assert_eq!(t.up(), PressEnd::None);
        t.cancel();
        assert_eq!(t.up(), PressEnd::None, "idle stays idle");
    }

    #[test]
    fn without_a_handler_a_long_touch_is_still_a_tap() {
        let mut t = PressTracker::default();
        t.down(3.0, 4.0, ms(0));
        assert_eq!(t.tick(ms(700), |_, _| false), None);
        assert_eq!(t.due_in(ms(800)), None, "asked once");
        t.moved(5.0, 5.0);
        assert_eq!(t.up(), PressEnd::Tap(3.0, 4.0));
    }
}
