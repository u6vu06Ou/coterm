//! Shared local-PTY geometry ownership between the desktop window and web
//! (phone) viewers. Port of `src/shared/pty-geometry.ts`
//! (`decideRemoteGeometryClaim`), which the Rust cutover had dropped: without
//! it a phone claim and a focused desktop tile resized the same PTY back and
//! forth, and every flip made Claude Code repaint its bottom prompt/status
//! block at another size (stacked copies on the phone, 2026-11-30 report).
//!
//! Rules:
//! 1. While the desktop window is visible AND focused, and the desktop has
//!    asserted a grid for this terminal, a web claim that disagrees with that
//!    assertion is ignored. The phone keeps mirroring the desktop grid.
//! 2. Otherwise the claim applies; the desktop tile re-asserts its fitted grid
//!    when its window regains focus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grid {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimDecision {
    Apply(Grid),
    IgnoreNoChange,
    IgnoreDesktopActive,
}

/// Bounds for a web viewer's claim: tiny phone grids are unreadable, and a
/// stray huge claim must not inflate a shared PTY (TS kept rows to 8..=160).
pub const MIN_CLAIM_COLS: u16 = 20;
pub const MAX_CLAIM_COLS: u16 = 1_000;
pub const MIN_CLAIM_ROWS: u16 = 8;
pub const MAX_CLAIM_ROWS: u16 = 160;

pub fn clamp_claim(claim: Grid) -> Grid {
    Grid {
        cols: claim.cols.clamp(MIN_CLAIM_COLS, MAX_CLAIM_COLS),
        rows: claim.rows.clamp(MIN_CLAIM_ROWS, MAX_CLAIM_ROWS),
    }
}

pub fn decide_claim(
    claim: Grid,
    current: Option<Grid>,
    desktop_assertion: Option<Grid>,
    desktop_active: bool,
) -> ClaimDecision {
    if current == Some(claim) {
        return ClaimDecision::IgnoreNoChange;
    }
    if desktop_active && desktop_assertion.is_some_and(|asserted| asserted != claim) {
        return ClaimDecision::IgnoreDesktopActive;
    }
    ClaimDecision::Apply(claim)
}

type ActiveProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Remembers the desktop's per-terminal assertions and asks the window host
/// whether the desktop is in use right now.
#[derive(Clone, Default)]
pub struct GeometryArbiter {
    assertions: Arc<Mutex<HashMap<String, Grid>>>,
    desktop_active: Arc<RwLock<Option<ActiveProbe>>>,
}

impl GeometryArbiter {
    pub fn set_desktop_active_probe(&self, probe: impl Fn() -> bool + Send + Sync + 'static) {
        *self
            .desktop_active
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(probe));
    }

    pub fn note_desktop_assertion(&self, terminal_id: &str, grid: Grid) {
        self.assertions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(terminal_id.to_owned(), grid);
    }

    pub fn forget(&self, terminal_id: &str) {
        self.assertions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(terminal_id);
    }

    pub fn decide(&self, terminal_id: &str, claim: Grid, current: Option<Grid>) -> ClaimDecision {
        let assertion = self
            .assertions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(terminal_id)
            .copied();
        let probe = self
            .desktop_active
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let active = probe.is_some_and(|probe| probe());
        decide_claim(claim, current, assertion, active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP: Grid = Grid {
        cols: 160,
        rows: 48,
    };
    const PHONE: Grid = Grid { cols: 44, rows: 30 };

    #[test]
    fn active_desktop_keeps_its_asserted_grid() {
        assert_eq!(
            decide_claim(PHONE, Some(DESKTOP), Some(DESKTOP), true),
            ClaimDecision::IgnoreDesktopActive
        );
    }

    #[test]
    fn inactive_desktop_lets_the_phone_fit_the_pty() {
        assert_eq!(
            decide_claim(PHONE, Some(DESKTOP), Some(DESKTOP), false),
            ClaimDecision::Apply(PHONE)
        );
    }

    #[test]
    fn no_desktop_assertion_lets_the_phone_fit_the_pty() {
        assert_eq!(
            decide_claim(PHONE, Some(DESKTOP), None, true),
            ClaimDecision::Apply(PHONE)
        );
    }

    #[test]
    fn matching_claims_are_no_ops() {
        assert_eq!(
            decide_claim(PHONE, Some(PHONE), Some(DESKTOP), false),
            ClaimDecision::IgnoreNoChange
        );
        assert_eq!(
            decide_claim(DESKTOP, Some(PHONE), Some(DESKTOP), true),
            ClaimDecision::Apply(DESKTOP)
        );
    }

    #[test]
    fn arbiter_uses_the_live_probe_and_per_terminal_assertions() {
        let arbiter = GeometryArbiter::default();
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = Arc::clone(&active);
        arbiter.set_desktop_active_probe(move || flag.load(std::sync::atomic::Ordering::SeqCst));
        arbiter.note_desktop_assertion("t1", DESKTOP);
        assert_eq!(
            arbiter.decide("t1", PHONE, Some(DESKTOP)),
            ClaimDecision::IgnoreDesktopActive
        );
        assert_eq!(
            arbiter.decide("t2", PHONE, Some(DESKTOP)),
            ClaimDecision::Apply(PHONE)
        );
        active.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            arbiter.decide("t1", PHONE, Some(DESKTOP)),
            ClaimDecision::Apply(PHONE)
        );
        active.store(true, std::sync::atomic::Ordering::SeqCst);
        arbiter.forget("t1");
        assert_eq!(
            arbiter.decide("t1", PHONE, Some(DESKTOP)),
            ClaimDecision::Apply(PHONE)
        );
    }

    #[test]
    fn claims_are_clamped() {
        assert_eq!(
            clamp_claim(Grid { cols: 3, rows: 2 }),
            Grid { cols: 20, rows: 8 }
        );
        assert_eq!(
            clamp_claim(Grid {
                cols: 5_000,
                rows: 900
            }),
            Grid {
                cols: 1_000,
                rows: 160
            }
        );
    }
}
