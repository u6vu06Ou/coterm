//! # coterm-ssf
//!
//! A faithful Rust port of [SheetJS's `ssf`](https://github.com/SheetJS/ssf)
//! (SpreadSheet Format) — renders a value with an Excel number-format code to a
//! display string. This is the piece needed to implement Excel's
//! `TEXT(value, format_text)` natively in Rust.
//!
//! Within LogiSheets it backs `TEXT()` and number-to-text conversion in
//! `logisheets_controller`, and the browser's `format_number` /
//! `format_text` exports in `logisheets_wasm_server`. It has no LogiSheets
//! dependencies and can be used on its own.
//!
//! **Attribution:** derived from `ssf` v0.11.2, `(C) 2013-present SheetJS LLC`,
//! licensed under Apache-2.0. See `NOTICE` and `README.md`. Changes from
//! upstream are documented in `NOTICE`.
//!
//! ```
//! use ssf_rs::format_str;
//! assert_eq!(format_str("0.00%", 0.1234).unwrap(), "12.34%");
//! assert_eq!(format_str("#,##0.00", 1234.5).unwrap(), "1,234.50");
//! ```

// Keep the vendored SheetJS grammar recognizable for future parity updates.
// The differential tests, rather than style-only rewrites, guard its behavior.
#![allow(
    clippy::collapsible_if,
    clippy::manual_ignore_case_cmp,
    clippy::manual_range_contains,
    clippy::needless_range_loop,
    clippy::redundant_locals,
    clippy::unnecessary_map_or,
    clippy::unnecessary_to_owned,
    clippy::while_let_loop
)]

pub mod datecode;
pub mod evalfmt;
pub mod format;
pub mod general;
pub mod helpers;
pub mod jsnum;
pub mod tables;
pub mod writenum;

pub use evalfmt::{Value, fmt_is_date as is_date};
pub use format::{format, format_id};

/// Convenience: format a number `val` with a string format code.
pub fn format_str(fmt: &str, val: f64) -> Result<String, String> {
    format::format(fmt, &Value::Num(val), false)
}

/// Convenience: format text `val` with a string format code.
pub fn format_text(fmt: &str, val: &str) -> Result<String, String> {
    format::format(fmt, &Value::Text(val.to_string()), false)
}

#[cfg(test)]
mod tests {
    use super::{Value, format, format_str};

    #[test]
    fn sheetjs_regressions_cover_custom_number_and_date_formats() {
        let cases = [
            ("0.00", 1.005, "1.00"),
            ("0.00", 2.675, "2.68"),
            ("#,##0.00", 2.675, "2.67"),
            ("0.00%", 0.12345, "12.35%"),
            ("#,##0.00;[Red](#,##0.00);\"-\"", -1234.5, "(1,234.50)"),
            ("yyyy-mm-dd hh:mm:ss", 46023.5416667, "2026-01-01 13:00:00"),
            (
                "[$-409]dddd, mmmm d, yyyy",
                46023.0,
                "Thursday, January 1, 2026",
            ),
            ("[h]:mm:ss", 1.5, "36:00:00"),
            ("# ??/??", 1.625, "1  5/8 "),
            ("0.00E+00", 12345.678, "1.23E+04"),
            (
                "_($* #,##0.00_);_($* (#,##0.00);_($* \"-\"??_);_(@_)",
                1234.5,
                " $1,234.50 ",
            ),
            ("[>=100]0.0,\"K\";0.0", 125000.0, "125.0K"),
        ];
        for (code, value, expected) in cases {
            assert_eq!(
                format_str(code, value).unwrap(),
                expected,
                "{code} of {value}"
            );
        }
        assert_eq!(
            format("yyyy-mm-dd", &Value::Num(0.0), true).unwrap(),
            "1904-01-01"
        );
        assert_eq!(
            format(
                "0.00;[Red](0.00);\"zero\";@",
                &Value::Text("測試".into()),
                false
            )
            .unwrap(),
            "測試"
        );
    }
}
