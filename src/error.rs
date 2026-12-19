use std::{io, process::ExitCode};
use thiserror::Error;

#[derive(Debug, Error)]
#[error("{variable} must be {expected}")]
pub struct ConfigError {
    pub variable: &'static str,
    pub expected: &'static str,
}

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("test key file missing, run `gemcp serve` once to generate it")]
    Missing,
    #[error("invalid test key file, expected 43 base64url characters without padding")]
    Invalid,
    #[error("could not generate a test key from the OS random source")]
    Random,
    #[error("test key file operation failed: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("gateway I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("health check did not return HTTP 200")]
    Unhealthy,
}

pub fn exit_code(result: Result<(), GatewayError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("gemcp: {error}");
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("worker isolation check failed")]
    Isolation,
    #[error("worker socket path exists and is not a socket")]
    NotSocket,
    #[error("worker I/O error: {0}")]
    Io(#[from] io::Error),
}
