use std::process::ExitCode;

/// Binary entry point. Delegates to [`symphony::cli::run`], which owns CLI parsing and
/// host lifecycle (SPEC §17.7).
#[tokio::main]
async fn main() -> ExitCode {
    symphony::cli::run().await
}
