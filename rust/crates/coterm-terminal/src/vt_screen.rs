use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, TermMode};

const SCROLLBACK_LINES: usize = 200;
const MAX_SNAPSHOT_LINES: usize = 80;
const MAX_SNAPSHOT_UTF16: usize = 16_384;
use alacritty_terminal::vte::ansi::Processor;

#[derive(Clone, Copy)]
struct ScreenDimensions {
    columns: usize,
    rows: usize,
}

impl ScreenDimensions {
    fn new(columns: u16, rows: u16) -> Self {
        Self {
            columns: usize::from(columns.max(1)),
            rows: usize::from(rows.max(1)),
        }
    }
}

impl Dimensions for ScreenDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

#[derive(Clone, Default)]
struct ScreenListener {
    title: Arc<Mutex<String>>,
}

impl EventListener for ScreenListener {
    fn send_event(&self, event: Event) {
        match event {
            Event::Title(title) => {
                *self.title.lock().expect("VT title mutex poisoned") = title;
            }
            Event::ResetTitle => {
                self.title.lock().expect("VT title mutex poisoned").clear();
            }
            _ => {}
        }
    }
}

/// Main-process-owned terminal grid. Raw bytes are consumed here and only the
/// bounded, active-buffer text snapshot is exposed to the detection subsystem.
pub struct VtScreen {
    term: Term<ScreenListener>,
    processor: Processor,
    title: Arc<Mutex<String>>,
}

impl VtScreen {
    pub fn new(columns: u16, rows: u16) -> Self {
        let dimensions = ScreenDimensions::new(columns, rows);
        let config = Config {
            scrolling_history: SCROLLBACK_LINES,
            ..Config::default()
        };
        let listener = ScreenListener::default();
        Self {
            term: Term::new(config, &dimensions, listener.clone()),
            processor: Processor::new(),
            title: listener.title,
        }
    }

    pub fn ingest(&mut self, data: &str) {
        self.processor.advance(&mut self.term, data.as_bytes());
    }

    pub fn resize(&mut self, columns: u16, rows: u16) {
        self.term.resize(ScreenDimensions::new(columns, rows));
    }

    pub fn snapshot(&self) -> VtSnapshot {
        let grid = self.term.grid();
        let start =
            (grid.screen_lines() as i32 - MAX_SNAPSHOT_LINES as i32).max(grid.topmost_line().0);
        let mut lines = Vec::with_capacity(MAX_SNAPSHOT_LINES);
        for line in start..grid.screen_lines() as i32 {
            lines.push(row_text(grid, Line(line)));
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        VtSnapshot {
            columns: grid.columns(),
            rows: grid.screen_lines(),
            alternate_screen: self.term.mode().contains(TermMode::ALT_SCREEN),
            title: self.title.lock().expect("VT title mutex poisoned").clone(),
            lines,
        }
    }
}

fn row_text(
    grid: &alacritty_terminal::Grid<alacritty_terminal::term::cell::Cell>,
    line: Line,
) -> String {
    let row = &grid[line];
    let mut text = String::new();
    for column in 0..grid.columns() {
        let cell = &row[Column(column)];
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        text.push(cell.c);
        for character in cell.zerowidth().into_iter().flatten() {
            text.push(*character);
        }
    }
    text.trim_end().to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VtSnapshot {
    pub columns: usize,
    pub rows: usize,
    pub alternate_screen: bool,
    pub title: String,
    pub lines: Vec<String>,
}

impl VtSnapshot {
    pub fn bounded(&self) -> Self {
        let mut bounded = self.clone();
        let mut total = 0usize;
        let mut lines = Vec::new();
        for line in self.lines.iter().rev() {
            total += line.encode_utf16().count() + 1;
            if total > MAX_SNAPSHOT_UTF16 {
                break;
            }
            lines.push(line.clone());
        }
        lines.reverse();
        bounded.lines = lines;
        bounded
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_detection_vt_screen_applies_redraw_and_keeps_bounded_scrollback() {
        let mut screen = VtScreen::new(12, 3);
        screen.ingest("first\r\nsecond\r\nthird");
        screen.ingest("\u{1b}[1;1Hfirst edited\u{1b}[K");
        let snapshot = screen.snapshot();
        assert!(snapshot.text().contains("first edited"));
        assert!(!snapshot.text().contains("first\r"));

        for index in 0..240 {
            screen.ingest(&format!("\r\nline {index}"));
        }
        let snapshot = screen.snapshot();
        assert!(snapshot.lines.len() <= MAX_SNAPSHOT_LINES);
        assert!(!snapshot.text().contains("line 0"));
        assert!(snapshot.text().contains("line 239"));
    }

    #[test]
    fn agent_detection_vt_screen_uses_only_active_alternate_buffer() {
        let mut screen = VtScreen::new(20, 4);
        screen.ingest("normal buffer");
        screen.ingest("\u{1b}[?1049h\u{1b}[Halternate");
        let alternate = screen.snapshot();
        assert!(alternate.alternate_screen);
        assert!(alternate.text().contains("alternate"), "{alternate:?}");
        assert!(!alternate.text().contains("normal buffer"), "{alternate:?}");

        screen.ingest("\u{1b}[?1049l");
        let normal = screen.snapshot();
        assert!(!normal.alternate_screen);
        assert!(normal.text().contains("normal buffer"));
        assert!(!normal.text().contains("alternate"));
    }

    #[test]
    fn agent_detection_vt_screen_overwrites_captures_title_and_bounds_utf16_text() {
        let mut screen = VtScreen::new(40, 5);
        screen.ingest("line1\rspin-A\rspin-B");
        screen.ingest("\u{1b}]0;⠋ claude\u{7}");
        let snapshot = screen.snapshot();
        assert_eq!(snapshot.lines, ["spin-B"]);
        assert_eq!(snapshot.title, "⠋ claude");

        let mut screen = VtScreen::new(300, 5);
        for index in 0..120 {
            screen.ingest(&format!("{}\n", "🙂".repeat(200)));
            screen.ingest(&format!("row {index}\r"));
        }
        let bounded = screen.snapshot().bounded();
        assert!(bounded.lines.len() <= MAX_SNAPSHOT_LINES);
        assert!(bounded.text().encode_utf16().count() <= MAX_SNAPSHOT_UTF16);
    }

    #[test]
    fn agent_detection_vt_screen_resizes_and_preserves_unicode_without_padding() {
        let mut screen = VtScreen::new(8, 4);
        screen.ingest("繁中🙂");
        let original = screen.snapshot();
        assert!(original.lines.iter().any(|line| line == "繁中🙂"));
        assert!(original.lines.iter().all(|line| !line.ends_with(' ')));

        screen.resize(20, 5);
        let resized = screen.snapshot();
        assert_eq!((resized.columns, resized.rows), (20, 5));
        assert!(resized.text().contains("繁中🙂"));
    }
}
