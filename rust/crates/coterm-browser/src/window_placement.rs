//! Electron-compatible geometry for agent-created Chromium windows.
//!
//! Native desktop code supplies physical work areas and the current main-window
//! bounds. The sidecar receives only the resulting rectangle; it cannot query
//! displays, focus windows, or choose arbitrary Chromium window arguments.

use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserWindowPlacement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub type BrowserWindowPlacementProvider =
    std::sync::Arc<dyn Fn() -> Option<BrowserWindowPlacement> + Send + Sync>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BrowserDisplay {
    pub work_area: BrowserWindowPlacement,
}

/// Place a popout on another display when possible. Otherwise use a large,
/// movable window rather than covering the whole current display.
pub fn compute_agent_browser_window_placement(
    displays: &[BrowserDisplay],
    main_window: Option<BrowserWindowPlacement>,
) -> Option<BrowserWindowPlacement> {
    match main_window {
        Some(main) => {
            let center_x = f64::from(main.x) + f64::from(main.width) / 2.0;
            let center_y = f64::from(main.y) + f64::from(main.height) / 2.0;
            let excluded = displays
                .iter()
                .copied()
                .filter(|display| !contains(display.work_area, center_x, center_y))
                .collect::<Vec<_>>();
            pick_display(if excluded.is_empty() {
                displays
            } else {
                &excluded
            })
            .map(|work_area| {
                if displays.len() > 1 && !excluded.is_empty() {
                    work_area
                } else {
                    windowed(work_area)
                }
            })
        }
        None => pick_display(displays).map(windowed),
    }
}

fn contains(rect: BrowserWindowPlacement, x: f64, y: f64) -> bool {
    x >= f64::from(rect.x)
        && x < f64::from(rect.x) + f64::from(rect.width)
        && y >= f64::from(rect.y)
        && y < f64::from(rect.y) + f64::from(rect.height)
}

fn pick_display(displays: &[BrowserDisplay]) -> Option<BrowserWindowPlacement> {
    displays
        .iter()
        .map(|display| display.work_area)
        .reduce(|best, current| {
            let best_area = u64::from(best.width) * u64::from(best.height);
            let current_area = u64::from(current.width) * u64::from(current.height);
            if current_area > best_area || (current_area == best_area && current.x > best.x) {
                current
            } else {
                best
            }
        })
}

fn windowed(work_area: BrowserWindowPlacement) -> BrowserWindowPlacement {
    let width = js_round(f64::from(work_area.width) * 0.55) as u32;
    let height = js_round(f64::from(work_area.height) * 0.8) as u32;
    BrowserWindowPlacement {
        x: work_area.x + work_area.width as i32 - width as i32,
        y: work_area.y + js_round(f64::from(work_area.height - height) / 2.0) as i32,
        width,
        height,
    }
}

fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: i32, y: i32, width: u32, height: u32) -> BrowserDisplay {
        BrowserDisplay {
            work_area: BrowserWindowPlacement {
                x,
                y,
                width,
                height,
            },
        }
    }

    #[test]
    fn popout_geometry_matches_the_typescript_multi_display_contract() {
        let displays = [display(0, 0, 1920, 1042), display(1920, 0, 1920, 1042)];
        let main = BrowserWindowPlacement {
            x: 0,
            y: 0,
            width: 1600,
            height: 940,
        };
        assert_eq!(
            compute_agent_browser_window_placement(&displays, Some(main)),
            Some(displays[1].work_area)
        );
        assert_eq!(
            compute_agent_browser_window_placement(&displays[..1], Some(main)),
            Some(BrowserWindowPlacement {
                x: 864,
                y: 104,
                width: 1056,
                height: 834,
            })
        );
    }

    #[test]
    fn popout_geometry_handles_negative_coordinates_and_missing_windows() {
        assert_eq!(compute_agent_browser_window_placement(&[], None), None);
        let displays = [display(-1000, -101, 1000, 101), display(0, 0, 800, 600)];
        assert_eq!(
            compute_agent_browser_window_placement(&displays[..1], None),
            Some(BrowserWindowPlacement {
                x: -550,
                y: -91,
                width: 550,
                height: 81,
            })
        );
    }
}
