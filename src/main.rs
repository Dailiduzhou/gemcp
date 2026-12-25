pub mod config;
mod error;
pub mod gateway;
mod key;
pub mod protocol;
pub mod worker;

use clap::{Parser, Subcommand};
use config::{KeyConfig, Loaded, ProbeConfig, ServeConfig, WorkerConfig};
use error::GatewayError;
use key::KeyStore;
use std::{net::SocketAddr, process::ExitCode};

#[derive(Parser)]
#[command(version, about = "MCP ping gateway")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Default)]
enum Command {
    /// Start the gateway (default).
    #[default]
    Serve,
    /// Start the Unix socket sandbox worker.
    Worker,
    /// Test outbound isolation against all forbidden targets.
    ProbeIsolation,
    /// Manage the test endpoint credential.
    #[command(subcommand)]
    Key(KeyAction),
    /// Probe the local HTTP health endpoint.
    Healthcheck {
        #[arg(long, default_value = "127.0.0.1:8765")]
        addr: SocketAddr,
    },
}

#[derive(Subcommand)]
enum KeyAction {
    /// Print the existing endpoint URL.
    Show,
    /// Replace the key and print the new endpoint URL.
    Rotate,
}

async fn dispatch(command: Command) -> Result<(), GatewayError> {
    match command {
        Command::Serve => {
            let Loaded { config, logging } = ServeConfig::load()?;
            gateway::init_logging(logging);
            gateway::run(config).await
        }
        Command::Worker => {
            let Loaded {
                config: cfg,
                logging,
            } = WorkerConfig::load()?;
            gateway::init_logging(logging);
            Ok(worker::run(cfg).await?)
        }
        Command::ProbeIsolation => {
            let cfg = ProbeConfig::load()?;
            let report = worker::isolation::check(cfg.forbidden_targets.as_slice()).await;
            if report.is_isolated() {
                println!("isolated");
                Ok(())
            } else {
                println!("NOT isolated: {}", report.targets());
                Err(error::WorkerError::Isolation.into())
            }
        }
        Command::Key(action) => {
            let Loaded {
                config: cfg,
                logging,
            } = KeyConfig::load()?;
            gateway::init_logging(logging);
            let key = match action {
                KeyAction::Show => KeyStore::show(&cfg.key_dir)?,
                KeyAction::Rotate => KeyStore::rotate(&cfg.key_dir)?,
            };
            println!("{}", cfg.endpoint(&key));
            Ok(())
        }
        Command::Healthcheck { addr } => gateway::health::healthcheck(addr),
    }
}

#[actix_web::main]
async fn main() -> ExitCode {
    error::exit_code(dispatch(Cli::parse().command.unwrap_or_default()).await)
}
