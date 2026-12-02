//! Auto-hide decisions for the menu bar. Pure logic, no Win32, so it can be tested
//! without moving the real mouse.

use crate::dock::hide::{contains, IdleHide, IdleTimer, RevealZone};
use std::time::{Duration, Instant};

/// How long the cursor must be away from the bar before it hides.
pub const DELAY: Duration = Duration::from_millis(500);
/// Height of the top-edge strip (in DIPs) that reveals a hidden bar.
pub const REVEAL_DEPTH: f32 = 6.0;
/// Width (in DIPs) left free at each top corner for hot corners.
pub const CORNER: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Show,
    Hide,
}

pub struct BarAutoHide {
    hidden: bool,
    idle: IdleTimer,
    reveal: RevealZone,
}

impl Default for BarAutoHide {
    fn default() -> Self {
        Self {
            hidden: false,
            idle: IdleTimer::default(),
            reveal: RevealZone::new(false),
        }
    }
}

impl BarAutoHide {
    pub fn hidden(&self) -> bool {
        self.hidden
    }

    /// `bar` is the bar's screen rect as (x, y, w, h). `busy` means a menu or popup
    /// that belongs to the bar is open.
    pub fn tick(
        &mut self,
        now: Instant,
        cursor: (i32, i32),
        bar: (i32, i32, i32, i32),
        dpi: f32,
        busy: bool,
    ) -> Action {
        let (x, y, w, h) = bar;
        let corner = (CORNER * dpi).round() as i32;
        let depth = (REVEAL_DEPTH * dpi).round() as i32;
        let edge = contains((x + corner, y, x + w - corner, y + depth), cursor);
        if self.hidden {
            if self.reveal.should_reveal(now, edge) {
                return self.show();
            }
            return Action::None;
        }
        let over = contains((x, y, x + w, y + h), cursor);
        if self.idle.update(now, DELAY, busy || over, false) == IdleHide::Hide {
            self.hidden = true;
            // Only demand a fresh hover if the cursor is already sitting on the edge.
            self.reveal = RevealZone::new(edge);
            return Action::Hide;
        }
        Action::None
    }

    /// Show right away (cursor reached the notch, fullscreen ended, ...).
    pub fn show(&mut self) -> Action {
        self.idle = IdleTimer::default();
        if !self.hidden {
            return Action::None;
        }
        self.hidden = false;
        Action::Show
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;

    const BAR: (i32, i32, i32, i32) = (0, 0, 1920, 30);

    fn hidden_bar(start: Instant) -> BarAutoHide {
        let mut b = BarAutoHide::default();
        assert_eq!(b.tick(start, (960, 600), BAR, 1.0, false), None);
        assert_eq!(b.tick(start + DELAY, (960, 600), BAR, 1.0, false), Hide);
        b
    }

    #[test]
    fn hides_after_delay_once_cursor_leaves() {
        let start = Instant::now();
        let mut b = BarAutoHide::default();
        assert_eq!(b.tick(start, (960, 600), BAR, 1.0, false), None);
        let almost = start + DELAY - Duration::from_millis(1);
        assert_eq!(b.tick(almost, (960, 600), BAR, 1.0, false), None);
        assert_eq!(b.tick(start + DELAY, (960, 600), BAR, 1.0, false), Hide);
        assert!(b.hidden());
    }

    #[test]
    fn stays_while_cursor_on_bar_or_menu_open() {
        let start = Instant::now();
        let mut b = BarAutoHide::default();
        for i in 0..20 {
            let t = start + Duration::from_millis(100 * i);
            assert_eq!(b.tick(t, (300, 10), BAR, 1.0, false), None);
        }
        for i in 20..40 {
            let t = start + Duration::from_millis(100 * i);
            assert_eq!(b.tick(t, (300, 600), BAR, 1.0, true), None);
        }
        assert!(!b.hidden());
    }

    #[test]
    fn dwelling_on_top_edge_reveals() {
        let start = Instant::now();
        let mut b = hidden_bar(start);
        let t = start + Duration::from_secs(1);
        assert_eq!(b.tick(t, (300, 3), BAR, 1.0, false), None);
        let t2 = t + Duration::from_millis(120);
        assert_eq!(b.tick(t2, (300, 3), BAR, 1.0, false), Show);
        assert!(!b.hidden());
    }

    #[test]
    fn grazing_edge_or_corner_does_not_reveal() {
        let start = Instant::now();
        let mut b = hidden_bar(start);
        let t = start + Duration::from_secs(1);
        assert_eq!(b.tick(t, (300, 0), BAR, 1.0, false), None);
        assert_eq!(
            b.tick(t + Duration::from_millis(50), (300, 300), BAR, 1.0, false),
            None
        );
        for ms in [100, 300, 600] {
            let at = t + Duration::from_millis(ms);
            assert_eq!(b.tick(at, (2, 0), BAR, 1.0, false), None);
            assert_eq!(b.tick(at, (1918, 0), BAR, 1.0, false), None);
        }
        assert!(b.hidden());
    }

    #[test]
    fn below_reveal_strip_does_not_reveal() {
        let start = Instant::now();
        let mut b = hidden_bar(start);
        for ms in [1000, 1200, 1500] {
            let at = start + Duration::from_millis(ms);
            assert_eq!(b.tick(at, (300, 6), BAR, 1.0, false), None);
        }
    }

    #[test]
    fn show_forces_reveal_and_restarts_delay() {
        let start = Instant::now();
        let mut b = hidden_bar(start);
        let t = start + Duration::from_secs(2);
        assert_eq!(b.show(), Show);
        assert_eq!(b.show(), None);
        assert_eq!(b.tick(t, (960, 600), BAR, 1.0, false), None);
        assert_eq!(b.tick(t + DELAY, (960, 600), BAR, 1.0, false), Hide);
    }

    #[test]
    fn reveal_strip_scales_with_dpi() {
        let start = Instant::now();
        let mut b = hidden_bar(start);
        let t = start + Duration::from_secs(1);
        assert_eq!(b.tick(t, (300, 8), BAR, 1.5, false), None);
        assert_eq!(
            b.tick(t + Duration::from_millis(120), (300, 8), BAR, 1.5, false),
            Show
        );
    }
}
