//! The `cpu_miner_sv2` binary: loads the configuration, runs one `CpuMinerSv2` and turns
//! its outcome into the exit status.

mod args;

use cpu_miner_sv2::client::CpuMinerSv2;
use std::process::ExitCode;
use stratum_apps::{config_helpers::logging::init_logging, utils::shutdown::ShutdownListener};

use crate::args::process_cli_args;

#[tokio::main]
async fn main() -> ExitCode {
    let config = process_cli_args().unwrap_or_else(|e| {
        eprintln!("Sv2 CPU Miner config error: {e}");
        std::process::exit(1);
    });

    init_logging(config.log_file.as_deref());

    let mut shutdown_listener = ShutdownListener::new().unwrap_or_else(|e| {
        tracing::error!("Sv2 CPU Miner could not listen for shutdown signals: {e}");
        std::process::exit(1);
    });

    // Create and start the client
    let mut client = CpuMinerSv2::new(config).await;

    // Wait for either client completion or a stop signal
    let exit_code = tokio::select! {
        result = client.start() => match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                tracing::error!("Client error: {e}");
                ExitCode::FAILURE
            }
        },
        signal = shutdown_listener.wait() => {
            tracing::info!("{signal} received, shutting down...");
            ExitCode::SUCCESS
        }
    };

    // Shutdown the client
    client.shutdown().await;
    exit_code
}
