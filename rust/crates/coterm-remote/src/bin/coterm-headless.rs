use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    coterm_remote::headless_cli::console_main(std::env::args().skip(1).collect()).await
}
