use std::process::ExitCode;

use captiond::{AppState, Config};
use tokio::net::TcpListener;
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("captiond=info,warn")),
        )
        .init();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            error!("{error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env()?;
    let listen = config.listen;
    let state = AppState::new(config)?;
    let listener = TcpListener::bind(listen).await?;
    info!(%listen, "captiond listening");
    captiond::http::serve(listener, state).await?;
    Ok(())
}
