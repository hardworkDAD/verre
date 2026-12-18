use std::{io, process::ExitCode};

use clap::Subcommand;
use verre_core::server::{
    control_get, control_read, control_wait, read_control_status, WaitOutcome,
};

use super::Result;

#[derive(Subcommand)]
pub(super) enum Command {
    /// List running, waiting, or attached sessions (no message text).
    Status,
    /// Inspect a resident thread and its latest known completion (no message text).
    Get { thread_id: String },
    /// Wait for the current turn (latest if idle), or the first completion after an end ID.
    Wait {
        thread_id: String,
        #[arg(long, value_name = "END_ID")]
        after: Option<String>,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u16).range(1..=300))]
        timeout: u16,
    },
    /// Read the last settled answer at this exact completion. Requires --control-results.
    Read { thread_id: String, end_id: String },
}

pub(super) async fn run(command: Command, port: u16) -> Result<ExitCode> {
    let at = |err: io::Error| {
        io::Error::new(err.kind(), format!("Verre local control on port {port} (check --local-control, the service account and VERRE_HOME): {err}"))
    };
    let (json, exit) = match command {
        Command::Status => (
            serde_json::to_string_pretty(&read_control_status(port).await.map_err(at)?)?,
            0,
        ),
        Command::Get { thread_id } => (
            serde_json::to_string_pretty(&control_get(port, &thread_id, None).await.map_err(at)?)?,
            0,
        ),
        Command::Read { thread_id, end_id } => (
            serde_json::to_string_pretty(
                &control_read(port, &thread_id, &end_id).await.map_err(at)?,
            )?,
            0,
        ),
        Command::Wait {
            thread_id,
            after,
            timeout,
        } => {
            let waited = control_wait(port, &thread_id, after.as_deref(), timeout)
                .await
                .map_err(at)?;
            let exit = match waited.outcome {
                WaitOutcome::Completed => 0,
                WaitOutcome::AwaitingInput => 2,
                WaitOutcome::TimedOut => 3,
                WaitOutcome::Cancelled
                | WaitOutcome::Failed
                | WaitOutcome::MaxTokens
                | WaitOutcome::Refused => 4,
            };
            (serde_json::to_string_pretty(&waited)?, exit)
        }
    };
    println!("{json}");
    Ok(ExitCode::from(exit))
}
