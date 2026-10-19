//! Gesture-driven scrolling for `ScrollArea` viewports.
//!
//! A `ScrollArea` clips its content to its box; this module gives it a vertical scroll offset so the content taller
//! than the box can be dragged into view. The renderer stays free of app logic: while it lays a view out it records
//! every `ScrollArea`'s content and viewport height here and reads back the clamped offset ([`clamp_and_get`]), and
//! the OS shell turns a one-finger drag over a `ScrollArea` into [`scroll_by`]. Each `ScrollArea` is keyed by a
//! stable id (namespaced per screen, derived from the view source and the area's position), so its offset survives a
//! re-render. Scrolling bumps a version the painter folds into its cache key, so a scroll re-rasterises even when the
//! view source did not change. Like the data context and the text input, the offsets live on the UI thread.
//!
//! No per-scroll allocation: the offsets are a small map keyed by the stable ids, so it holds one entry per distinct
//! `ScrollArea` the app ever shows (a handful), never one per drag.

// `OFFSETS` wraps a `HashMap` (whose `new()` is not a const fn), so the `thread_local!` below cannot use a `const`
// initializer; some clippy versions mis-flag it (the suggested `const` fix does not compile). The attribute has to
// sit on the module, because the lint fires on the macro invocation, where an item-level `allow` is ignored.
#![allow(clippy::missing_const_for_thread_local)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// A `ScrollArea`'s scroll position and the range it may move in, both measured at the last layout.
#[derive(Clone, Copy)]
struct ScrollState {
    /// The current vertical offset (physical px): the content is shifted up by this much.
    offset: f32,
    /// The maximum offset = `max(0, content_height - viewport_height)` from the last layout.
    max: f32,
    /// This area anchors to the end (`Anchor="End"`, e.g. a chat opening on the newest message): it opens at the
    /// bottom, and while the user is already at the bottom, content growing (new messages) keeps it pinned there.
    /// A user scroll up detaches it until they scroll back down.
    anchor_end: bool,
    /// Whether the offset has been positioned at least once (so an `Anchor="End"` area jumps to the bottom only on
    /// its first layout, not every time).
    initialised: bool,
}

thread_local! {
    static OFFSETS: RefCell<HashMap<u64, ScrollState>> = RefCell::new(HashMap::new());
}

/// Bumped on every offset change; process-global (like the text input's), folded into the painter's cache key.
static VERSION: AtomicU64 = AtomicU64::new(0);

/// The scroll version (part of the painter's cache key), so a scroll repaints.
pub(crate) fn version() -> u64 {
    VERSION.load(Ordering::Relaxed)
}

/// Record a `ScrollArea`'s content and viewport height (physical px) from the current layout and return its clamped
/// offset. Called while laying the view out (for both painting and hit collection), so the offset is always kept
/// within `[0, max(0, content - viewport)]`, even after the content shrinks under the current offset.
///
/// `anchor_end` is the area's `Anchor="End"`: such an area opens at the bottom (its first layout), and while the
/// user is at the bottom, content growing keeps it pinned there (a chat scrolled to the newest message stays on
/// the newest message as more arrive). Scrolling up detaches the pin until the user returns to the bottom.
pub(crate) fn clamp_and_get(id: u64, viewport: f32, content: f32, anchor_end: bool) -> f32 {
    let max = (content - viewport).max(0.0);
    OFFSETS.with(|m| {
        let mut m = m.borrow_mut();
        let st =
            m.entry(id).or_insert(ScrollState { offset: 0.0, max, anchor_end, initialised: false });
        // Was the area resting at the bottom under the previous layout (before `max` is updated below)?
        let was_at_bottom = st.offset >= st.max - 0.5;
        st.anchor_end = anchor_end;
        st.max = max;
        if !st.initialised {
            // First layout of this area: an End-anchored one opens at the bottom, others at the top.
            st.initialised = true;
            if anchor_end {
                st.offset = max;
            }
        } else if anchor_end && was_at_bottom {
            // Already at the bottom and more content arrived: stay pinned to the newest.
            st.offset = max;
        }
        st.offset = st.offset.clamp(0.0, max);
        st.offset
    })
}

/// Scroll the `ScrollArea` `id` by a one-finger drag of `finger_dy` physical px. The content follows the finger:
/// dragging down (`finger_dy > 0`) reveals earlier content, so the offset decreases. Clamps to the range measured at
/// the last layout. Returns whether the offset actually moved, so the shell knows a repaint is due.
pub fn scroll_by(id: u64, finger_dy: f32) -> bool {
    OFFSETS.with(|m| {
        let mut m = m.borrow_mut();
        let Some(st) = m.get_mut(&id) else { return false };
        let want = (st.offset - finger_dy).clamp(0.0, st.max);
        if (want - st.offset).abs() > f32::EPSILON {
            st.offset = want;
            VERSION.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    })
}

/// Jump the `ScrollArea` `id` to its end (the bottom of its content), from the range measured at the last layout.
/// The app calls it to reveal the newest content imperatively (e.g. after it sends a chat message), using the id it
/// gets from [`crate::scroll_area_id`]. Returns whether the offset moved (so the shell knows a repaint is due).
/// A no-op (returns `false`) for an id that has not been laid out yet.
pub fn scroll_to_end(id: u64) -> bool {
    OFFSETS.with(|m| {
        let mut m = m.borrow_mut();
        let Some(st) = m.get_mut(&id) else { return false };
        if (st.offset - st.max).abs() > f32::EPSILON {
            st.offset = st.max;
            VERSION.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    })
}

/// Whether the `ScrollArea` `id` can scroll at all (its content is taller than its viewport), from the last layout.
/// The shell asks this to decide whether a drag over it should scroll it or fall through to the host controls.
pub(crate) fn is_scrollable(id: u64) -> bool {
    OFFSETS.with(|m| m.borrow().get(&id).is_some_and(|s| s.max > 0.5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_and_scrolls_within_the_measured_range() {
        let id = 0xA1;
        // Content 1000, viewport 300 => it can scroll 700 px; the offset starts at the top.
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 0.0);
        assert!(is_scrollable(id));
        // Dragging the finger up 500 px scrolls the content up by 500.
        assert!(scroll_by(id, -500.0));
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 500.0);
        // Another 500 up clamps at the bottom (700), not 1000.
        assert!(scroll_by(id, -500.0));
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 700.0);
        // At the bottom already: a further up-drag changes nothing.
        assert!(!scroll_by(id, -100.0));
        // A big down-drag clamps back to the top.
        assert!(scroll_by(id, 10_000.0));
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 0.0);
    }

    #[test]
    fn content_that_fits_is_not_scrollable() {
        let id = 0xB2;
        assert_eq!(clamp_and_get(id, 300.0, 200.0, false), 0.0);
        assert!(!is_scrollable(id));
        assert!(!scroll_by(id, -100.0), "a drag over a non-scrollable area is a no-op");
    }

    #[test]
    fn a_shrunk_content_reclamps_the_offset() {
        let id = 0xC3;
        // Scroll near the bottom of a tall list.
        clamp_and_get(id, 300.0, 1000.0, false);
        scroll_by(id, -650.0);
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 650.0);
        // The list then shrinks (e.g. a filter): the offset is pulled back to the new maximum.
        assert_eq!(clamp_and_get(id, 300.0, 500.0, false), 200.0);
    }

    #[test]
    fn an_end_anchored_area_opens_at_the_bottom_and_sticks_while_growing() {
        let id = 0xD4;
        // First layout of an End-anchored area (a chat opening on the newest message): it opens at the bottom.
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, true), 700.0, "opens at the end, not the top");
        // More content arrives while resting at the bottom: it stays pinned to the newest.
        assert_eq!(clamp_and_get(id, 300.0, 1400.0, true), 1100.0, "stays pinned as content grows");
        // The user scrolls up to read history: the pin detaches.
        assert!(scroll_by(id, 400.0));
        assert_eq!(clamp_and_get(id, 300.0, 1400.0, true), 700.0);
        // New content arrives while detached: the offset does not jump to the bottom.
        assert_eq!(clamp_and_get(id, 300.0, 1600.0, true), 700.0, "detached: not yanked down");
    }

    #[test]
    fn scroll_to_end_jumps_to_the_bottom() {
        let id = 0xE5;
        clamp_and_get(id, 300.0, 1000.0, false);
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 0.0, "a plain area opens at the top");
        assert!(scroll_to_end(id), "jumps to the measured bottom");
        assert_eq!(clamp_and_get(id, 300.0, 1000.0, false), 700.0);
        assert!(!scroll_to_end(id), "already at the bottom: a no-op");
        // An id that has never been laid out cannot be scrolled.
        assert!(!scroll_to_end(0xBAD));
    }
}
