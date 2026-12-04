#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    coterm_remote::headless_cli::windowless_main(std::env::args().skip(1).collect()).await
}
