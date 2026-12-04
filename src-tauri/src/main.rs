// Release builds are GUI apps on Windows: no console window. Debug builds keep
// the console for local development logs.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    coterm_tauri_lib::run();
}
