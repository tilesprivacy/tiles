mod access;
mod config;
mod sweep;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use iroh_relay::server::Server;
use n0_error::{Result, StdResultExt, bail_any, ensure_any};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};

use crate::access::TilesAccess;
use crate::config::Config;
use crate::sweep::Sweeper;

const ENV_HTTP_BEARER_TOKEN: &str = "IROH_RELAY_HTTP_BEARER_TOKEN";

/// iroh relay gated by the tiles license api
#[derive(Parser, Debug)]
#[clap(version, about)]
struct Cli {
    /// path to relay.toml
    #[clap(long, short)]
    config_path: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            fmt::layer()
                .without_time()
                .with_ansi(std::io::stderr().is_terminal())
                .with_writer(std::io::stderr),
        )
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("failed to set default crypto provider");

    let cli = Cli::parse();
    let cfg = Config::load(&cli.config_path).await?;
    let token = std::env::var(ENV_HTTP_BEARER_TOKEN)
        .ok()
        .or_else(|| cfg.access.http.bearer_token.clone())
        .unwrap_or_default();
    ensure_any!(
        !token.is_empty(),
        "set {ENV_HTTP_BEARER_TOKEN} or access.http.bearer_token"
    );

    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .build()
        .std_context("http client")?;
    let tiles = &cfg.tiles;
    let access = Arc::new(TilesAccess::new(
        client.clone(),
        cfg.access.http.url.clone(),
        token.clone(),
        Duration::from_secs(tiles.connect_timeout_secs.get()),
    ));

    let server_config = config::build_relay_config(&cfg, access.clone()).await?;
    let mut relay = Server::spawn(server_config).await?;
    let clients = relay
        .relay_service()
        .std_context("relay service is not running")?
        .clients()
        .clone();

    let mut sweeper = tokio::spawn(
        Sweeper {
            client,
            url: tiles.batch_url.clone(),
            token,
            timeout: Duration::from_secs(tiles.sweep_timeout_secs.get()),
            interval: Duration::from_secs(tiles.sweep_interval_secs.get()),
            chunk: tiles.batch_chunk.get(),
            max_failures: tiles.max_failed_sweeps.get(),
            access,
            clients,
        }
        .run(),
    );

    let stop = tokio::select! {
        biased;
        signal = stop_signal() => Stop::Signal(signal),
        exited = relay.join() => Stop::Relay(exited),
        swept = &mut sweeper => Stop::Sweeper(swept),
    };
    sweeper.abort();
    match stop {
        Stop::Signal(signal) => {
            relay.shutdown().await?;
            signal.std_context("signal handler")?;
        }
        Stop::Relay(exited) => exited.std_context("relay supervisor panicked")??,
        Stop::Sweeper(swept) => {
            relay.shutdown().await?;
            swept.std_context("sweeper panicked")?;
            bail_any!("sweeper stopped");
        }
    }
    Ok(())
}

enum Stop<R, S> {
    Signal(std::io::Result<()>),
    Relay(R),
    Sweeper(S),
}

async fn stop_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            signal = tokio::signal::ctrl_c() => signal,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
