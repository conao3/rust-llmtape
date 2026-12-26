use clap::Parser;
use llmtape::cli::{Cli, run};
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("llmtape: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
