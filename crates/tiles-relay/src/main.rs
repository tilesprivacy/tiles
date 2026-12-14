mod access;
mod keys;
mod sweep;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use governor::{Quota, RateLimiter};
use iroh_base::RelayUrl;
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::{self as relay, AcmeConfig, CertConfig, QuicConfig, Server};
use n0_error::{Result, StdResultExt, bail_any, ensure_any};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, fmt};
use url::Url;

use crate::access::{CHECKS_PER_MINUTE, TilesAccess};
use crate::keys::Keys;

fn var(name: &str) -> Result<String> {
    std::env::var(name).std_context(name)
}

fn parse<T: FromStr>(name: &str) -> Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    var(name)?.parse().std_context(name)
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
    Arc::unwrap_or_clone(iroh_relay::tls::default_provider())
        .install_default()
        .expect("failed to set default crypto provider");

    let token = var("TILES_RELAY_TOKEN")?;
    ensure_any!(!token.is_empty(), "TILES_RELAY_TOKEN is empty");
    let mut auth = HeaderValue::try_from(format!("Bearer {token}")).std_context("token")?;
    auth.set_sensitive(true);
    let client = reqwest::Client::builder()
        .use_rustls_tls()
        .default_headers(HeaderMap::from_iter([(AUTHORIZATION, auth)]))
        .build()
        .std_context("http client")?;
    let url: Url = parse("TILES_RELAY_ACCESS_URL")?;
    let keys_url = url
        .join("/.well-known/tiles-licensing-keys.json")
        .std_context("key set url")?;
    let access = Arc::new(TilesAccess {
        client: client.clone(),
        issuer: url.origin().ascii_serialization(),
        url,
        keys: Keys::load(
            reqwest::Client::builder()
                .use_rustls_tls()
                .build()
                .std_context("key set client")?,
            keys_url,
        )
        .await?,
        limiter: RateLimiter::keyed(Quota::per_minute(CHECKS_PER_MINUTE)),
        connected: Mutex::default(),
    });

    let mut relay_config = relay::RelayConfig::new(parse::<SocketAddr>("TILES_RELAY_HTTP_ADDR")?);
    relay_config.access = access.clone();
    let mut server_config = relay::ServerConfig::default();
    server_config.metrics_addr = Some(parse("TILES_RELAY_METRICS_ADDR")?);
    if std::env::var("TILES_RELAY_DEV").as_deref() != Ok("1") {
        let hostname = var("TILES_RELAY_HOSTNAME")?;
        let acme_config = AcmeConfig::letsencrypt(true)
            .domains(vec![hostname.clone()])
            .contact(vec![format!("mailto:{}", var("TILES_RELAY_ACME_CONTACT")?)])
            .cache_path(parse::<PathBuf>("TILES_RELAY_CERT_DIR")?);
        let cert = CertConfig::LetsEncrypt {
            acme_config,
            server_config_builder: rustls::ServerConfig::builder().with_no_client_auth(),
        };
        let https = parse::<SocketAddr>("TILES_RELAY_HTTPS_ADDR")?;
        relay_config.tls = Some(relay::TlsConfig::new(https, cert));
        let url: RelayUrl = format!("https://{hostname}/")
            .parse()
            .std_context("relay url")?;
        relay_config.relay_urls = Some(relay::RelayUrls::new([url]).std_context("relay url")?);
        relay_config.min_protocol_version = ProtocolVersion::V3;
        server_config.quic = Some(QuicConfig::new(parse::<SocketAddr>(
            "TILES_RELAY_QUIC_ADDR",
        )?));
    }
    server_config.relay = Some(relay_config);

    let mut relay = Server::spawn(server_config).await?;
    let clients = relay
        .relay_service()
        .std_context("relay service is not running")?
        .clients()
        .clone();
    let batch_url = parse("TILES_RELAY_BATCH_URL")?;
    let sweeper = tokio::spawn(sweep::run(client, batch_url, access, clients));
    tokio::select! {
        exited = relay.join() => exited.std_context("relay supervisor panicked")??,
        swept = sweeper => {
            swept.std_context("sweeper panicked")?;
            bail_any!("sweeper stopped");
        }
    }
    Ok(())
}
