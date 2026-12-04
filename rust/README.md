# Coterm Rust workspace

This workspace replaces the Electron main process in reviewable phases. The seven core crates mirror the module boundaries in `docs/rust-port/PLAN.md`; each starts without business logic and gains its parity tests with the corresponding phase.

## Shared foundations

The root `Cargo.toml` owns dependency versions for `tokio`, `serde`, and `tracing`, plus the Rust and Clippy lint policy. Crates inherit these settings with `workspace = true`.

## Platform and optional-feature boundaries

Linux and Windows are the supported desktop targets. Put Windows-only behavior behind `#[cfg(windows)]` and Linux-specific behavior behind `#[cfg(target_os = "linux")]`; shared code must not assume PowerShell, ConPTY, or Windows paths. The Tauri entry point rejects other targets explicitly.

Browser automation is enabled in release builds through the default `browser-sidecar` feature on `coterm-tauri`; its runtime remains lazy until the first compliant action. Live voice remains opt-in through `live-voice-sidecar`. Their sidecar protocols and runtime wiring are implemented only in P8.
