// adapted from iroh-relay v1.6.0 src/main.rs, copyright n0, MIT OR Apache-2.0

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iroh_base::RelayUrl;
use iroh_relay::defaults::{
    DEFAULT_HTTP_PORT, DEFAULT_HTTPS_PORT, DEFAULT_METRICS_PORT, DEFAULT_RELAY_QUIC_PORT,
};
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::{
    self as relay, AcmeConfig, ClientRateLimit, DEFAULT_CERT_RELOAD_INTERVAL, DynAccessControl,
    QuicConfig, reloading_resolver,
};
use n0_error::{Result, StdResultExt, bail_any, ensure_any};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::Deserialize;
use tracing::warn;
use url::Url;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(default = "defaults::enable_relay")]
    enable_relay: bool,
    http_bind_addr: Option<SocketAddr>,
    tls: Option<TlsConfig>,
    #[serde(default)]
    enable_quic_addr_discovery: bool,
    limits: Option<Limits>,
    #[serde(default = "defaults::enable_metrics")]
    enable_metrics: bool,
    metrics_bind_addr: Option<SocketAddr>,
    key_cache_capacity: Option<usize>,
    listen_backlog: Option<u32>,
    pub(crate) access: AccessConfig,
    #[serde(default, deserialize_with = "relay_urls")]
    relay_urls: Option<relay::RelayUrls>,
    #[serde(default, deserialize_with = "protocol_version")]
    min_protocol_version: Option<ProtocolVersion>,
    pub(crate) tiles: TilesConfig,
}

// stock defaults to access = everyone, so a missing [access.http] has to be a hard error
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccessConfig {
    pub(crate) http: HttpAccessConfig,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HttpAccessConfig {
    pub(crate) url: Url,
    pub(crate) bearer_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TilesConfig {
    pub(crate) batch_url: Url,
    #[serde(default = "defaults::sweep_interval_secs")]
    pub(crate) sweep_interval_secs: NonZeroU64,
    #[serde(default = "defaults::max_failed_sweeps")]
    pub(crate) max_failed_sweeps: NonZeroU32,
    #[serde(default = "defaults::connect_timeout_secs")]
    pub(crate) connect_timeout_secs: NonZeroU64,
    #[serde(default = "defaults::sweep_timeout_secs")]
    pub(crate) sweep_timeout_secs: NonZeroU64,
    #[serde(default = "defaults::batch_chunk")]
    pub(crate) batch_chunk: NonZeroUsize,
}

#[derive(Debug, Clone, Copy, Deserialize)]
enum CertMode {
    Manual,
    LetsEncrypt,
    Reloading,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsConfig {
    https_bind_addr: Option<SocketAddr>,
    quic_bind_addr: Option<SocketAddr>,
    #[serde(default, deserialize_with = "string_or_seq")]
    hostname: Vec<String>,
    cert_mode: CertMode,
    cert_dir: Option<PathBuf>,
    manual_cert_path: Option<PathBuf>,
    manual_key_path: Option<PathBuf>,
    #[serde(default = "defaults::prod_tls")]
    prod_tls: bool,
    contact: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    client: Option<PerClientRateLimitConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PerClientRateLimitConfig {
    rx: Option<RateLimitConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RateLimitConfig {
    bytes_per_second: Option<u32>,
    max_burst_bytes: Option<u32>,
}

mod defaults {
    use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};

    pub(super) fn enable_relay() -> bool {
        true
    }

    pub(super) fn enable_metrics() -> bool {
        true
    }

    pub(super) fn prod_tls() -> bool {
        true
    }

    pub(super) fn sweep_interval_secs() -> NonZeroU64 {
        NonZeroU64::new(600).unwrap()
    }

    pub(super) fn max_failed_sweeps() -> NonZeroU32 {
        NonZeroU32::new(3).unwrap()
    }

    pub(super) fn connect_timeout_secs() -> NonZeroU64 {
        NonZeroU64::new(5).unwrap()
    }

    pub(super) fn sweep_timeout_secs() -> NonZeroU64 {
        NonZeroU64::new(30).unwrap()
    }

    pub(super) fn batch_chunk() -> NonZeroUsize {
        NonZeroUsize::new(10_000).unwrap()
    }
}

const MAX_BATCH_CHUNK: usize = 15_000;

fn relay_urls<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<relay::RelayUrls>, D::Error> {
    Option::<Vec<RelayUrl>>::deserialize(deserializer)?
        .map(|urls| relay::RelayUrls::new(urls).map_err(serde::de::Error::custom))
        .transpose()
}

fn protocol_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<ProtocolVersion>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|version| {
            version.parse().map_err(|_| {
                serde::de::Error::custom(format!("unsupported relay protocol version {version:?}"))
            })
        })
        .transpose()
}

fn string_or_seq<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StringOrVec {
        One(String),
        Many(Vec<String>),
    }
    Ok(match StringOrVec::deserialize(deserializer)? {
        StringOrVec::One(s) => vec![s],
        StringOrVec::Many(v) => v,
    })
}

impl Config {
    pub(crate) async fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            bail_any!("config path {} is not a file", path.display());
        }
        let text = tokio::fs::read_to_string(path)
            .await
            .std_context("unable to read config")?;
        Self::from_str(&text)
    }

    fn from_str(text: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(text).std_context("config must be valid toml")?;
        ensure_any!(
            cfg.tiles.batch_chunk.get() <= MAX_BATCH_CHUNK,
            "batch_chunk must be at most {MAX_BATCH_CHUNK}, the worker caps batch bodies at 1 MiB"
        );
        Ok(cfg)
    }

    fn http_bind_addr(&self) -> SocketAddr {
        self.http_bind_addr
            .unwrap_or((Ipv6Addr::UNSPECIFIED, DEFAULT_HTTP_PORT).into())
    }

    fn metrics_bind_addr(&self) -> SocketAddr {
        self.metrics_bind_addr
            .unwrap_or((Ipv4Addr::LOCALHOST, DEFAULT_METRICS_PORT).into())
    }

    fn relay_urls(&self) -> Option<relay::RelayUrls> {
        if let Some(urls) = &self.relay_urls {
            return Some(urls.clone());
        }
        let tls = self.tls.as_ref()?;
        let port = match tls.https_bind_addr.map(|addr| addr.port()) {
            Some(0) => return None,
            Some(port) if port != 443 => format!(":{port}"),
            _ => String::new(),
        };
        let urls = tls.hostname.iter().filter_map(|hostname| {
            let url = url::Host::parse(hostname)
                .ok()
                .and_then(|host| format!("https://{host}{port}/").parse::<RelayUrl>().ok())
                .filter(|url| url.signature_canonical().is_some());
            if url.is_none() {
                warn!("ignoring tls.hostname {hostname:?} for relay_urls");
            }
            url
        });
        relay::RelayUrls::new(urls).ok()
    }
}

impl TlsConfig {
    fn https_bind_addr(&self, cfg: &Config) -> SocketAddr {
        self.https_bind_addr
            .unwrap_or_else(|| SocketAddr::new(cfg.http_bind_addr().ip(), DEFAULT_HTTPS_PORT))
    }

    fn quic_bind_addr(&self, cfg: &Config) -> SocketAddr {
        self.quic_bind_addr.unwrap_or_else(|| {
            SocketAddr::new(self.https_bind_addr(cfg).ip(), DEFAULT_RELAY_QUIC_PORT)
        })
    }

    fn cert_dir(&self) -> PathBuf {
        self.cert_dir.clone().unwrap_or_else(|| PathBuf::from("."))
    }

    fn cert_path(&self) -> PathBuf {
        self.manual_cert_path
            .clone()
            .unwrap_or_else(|| self.cert_dir().join("default.crt"))
    }

    fn key_path(&self) -> PathBuf {
        self.manual_key_path
            .clone()
            .unwrap_or_else(|| self.cert_dir().join("default.key"))
    }
}

async fn load_cert_config(tls: &TlsConfig) -> Result<relay::CertConfig> {
    let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("protocols supported by ring")
    .with_no_client_auth();

    let cert_config = match tls.cert_mode {
        CertMode::Manual => {
            let cert_path = tls.cert_path();
            let key_path = tls.key_path();
            let (key, certs) = tokio::task::spawn_blocking(move || {
                let key = PrivateKeyDer::from_pem_file(&key_path).std_context("read tls key")?;
                let certs = CertificateDer::pem_file_iter(&cert_path)
                    .std_context("open tls cert")?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .std_context("read tls cert")?;
                n0_error::Ok((key, certs))
            })
            .await
            .std_context("join")??;
            let server_config = server_config
                .with_single_cert(certs, key)
                .std_context("tls config")?;
            relay::CertConfig::Manual { server_config }
        }
        CertMode::LetsEncrypt => {
            ensure_any!(
                !tls.hostname.is_empty(),
                "LetsEncrypt needs at least one hostname"
            );
            let contact = tls
                .contact
                .clone()
                .std_context("LetsEncrypt needs a contact email")?;
            let acme_config = AcmeConfig::letsencrypt(tls.prod_tls)
                .domains(tls.hostname.clone())
                .contact(vec![format!("mailto:{contact}")])
                .cache_path(tls.cert_dir());
            relay::CertConfig::LetsEncrypt {
                acme_config,
                server_config_builder: server_config,
            }
        }
        CertMode::Reloading => {
            let resolver = reloading_resolver(
                server_config.crypto_provider(),
                tls.cert_path(),
                tls.key_path(),
                DEFAULT_CERT_RELOAD_INTERVAL,
            )
            .await?;
            relay::CertConfig::Manual {
                server_config: server_config.with_cert_resolver(resolver),
            }
        }
    };
    Ok(cert_config)
}

fn limits(limits: &Limits) -> Result<relay::Limits> {
    let client_rx = match limits.client.as_ref().and_then(|client| client.rx.as_ref()) {
        Some(rx) => {
            ensure_any!(
                rx.bytes_per_second.is_some() || rx.max_burst_bytes.is_none(),
                "bytes_per_second must be set to enable the rate limiter"
            );
            match rx.bytes_per_second {
                Some(bps) => {
                    let bps = NonZeroU32::try_from(bps)
                        .std_context("bytes_per_second must be non-zero")?;
                    let mut limit = ClientRateLimit::new(bps);
                    limit.max_burst_bytes = rx
                        .max_burst_bytes
                        .map(|v| {
                            NonZeroU32::try_from(v).std_context("max_burst_bytes must be non-zero")
                        })
                        .transpose()?;
                    Some(limit)
                }
                None => None,
            }
        }
        None => None,
    };
    let mut out = relay::Limits::default();
    out.client_rx = client_rx;
    Ok(out)
}

pub(crate) async fn build_relay_config(
    cfg: &Config,
    access: Arc<dyn DynAccessControl>,
) -> Result<relay::ServerConfig> {
    ensure_any!(
        cfg.enable_relay,
        "enable_relay = false leaves nothing to gate, run stock iroh-relay instead"
    );
    let (tls_config, quic_config) = match &cfg.tls {
        Some(tls) => {
            let cert = load_cert_config(tls).await?;
            let quic = cfg
                .enable_quic_addr_discovery
                .then(|| QuicConfig::new(tls.quic_bind_addr(cfg)));
            (
                Some(relay::TlsConfig::new(tls.https_bind_addr(cfg), cert)),
                quic,
            )
        }
        None => {
            ensure_any!(
                !cfg.enable_quic_addr_discovery,
                "quic address discovery needs tls"
            );
            (None, None)
        }
    };

    let mut relay_config = relay::RelayConfig::new(cfg.http_bind_addr());
    relay_config.tls = tls_config;
    relay_config.limits = match &cfg.limits {
        Some(l) => limits(l)?,
        None => Default::default(),
    };
    relay_config.key_cache_capacity = cfg.key_cache_capacity;
    relay_config.listen_backlog = cfg.listen_backlog;
    relay_config.access = access;
    relay_config.relay_urls = cfg.relay_urls();
    relay_config.min_protocol_version = cfg.min_protocol_version.unwrap_or(ProtocolVersion::OLDEST);
    if relay_config.relay_urls.is_none() {
        ensure_any!(
            relay_config.min_protocol_version < ProtocolVersion::V3,
            "min_protocol_version v3 needs relay_urls"
        );
        warn!("no relay_urls configured, relay protocol v3 is disabled");
    }

    let mut server_config = relay::ServerConfig::default();
    server_config.relay = Some(relay_config);
    server_config.quic = quic_config;
    server_config.metrics_addr = cfg.enable_metrics.then(|| cfg.metrics_bind_addr());
    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
        [access.http]
        url = "https://license.example/v1/relay/access"
        [tiles]
        batch_url = "https://license.example/v1/relay/access/batch"
    "#;

    #[test]
    fn tiles_defaults() -> Result {
        let cfg = Config::from_str(BASE)?;
        assert_eq!(cfg.tiles.sweep_interval_secs.get(), 600);
        assert_eq!(cfg.tiles.max_failed_sweeps.get(), 3);
        assert_eq!(cfg.tiles.connect_timeout_secs.get(), 5);
        assert_eq!(cfg.tiles.sweep_timeout_secs.get(), 30);
        assert_eq!(cfg.tiles.batch_chunk.get(), 10_000);
        assert!(cfg.access.http.bearer_token.is_none());
        assert_eq!(cfg.metrics_bind_addr(), "127.0.0.1:9090".parse().unwrap());
        Ok(())
    }

    #[test]
    fn rejects_open_or_unknown_config() {
        for bad in [
            "",
            r#"access = "everyone""#,
            "[access.http]\nurl = \"https://x/\"",
            &format!("min_protocol_versoin = \"iroh-relay-v3\"\n{BASE}"),
            &BASE.replace("[tiles]", "[tiles]\nsweep_interval_secs = 0"),
            &BASE.replace("[tiles]", "[tiles]\nbatch_chunk = 0"),
            &BASE.replace("[tiles]", "[tiles]\nbatch_chunk = 15001"),
            &format!("{BASE}\n[limits]\naccept_conn_limit = 10.0"),
            &format!("{BASE}\n[access.allowlist]"),
        ] {
            assert!(Config::from_str(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn v3_needs_relay_urls() -> Result {
        let access: Arc<dyn DynAccessControl> = Arc::new(relay::AllowAll);
        let cfg = Config::from_str(&format!("min_protocol_version = \"iroh-relay-v3\"\n{BASE}"))?;
        assert!(build_relay_config(&cfg, access.clone()).await.is_err());

        let cfg = Config::from_str(&format!(
            "min_protocol_version = \"iroh-relay-v3\"\nrelay_urls = [\"https://Relay.Example.com.:443\"]\n{BASE}"
        ))?;
        let relay = build_relay_config(&cfg, access)
            .await?
            .relay
            .expect("relay config");
        assert_eq!(relay.min_protocol_version, ProtocolVersion::V3);
        assert_eq!(
            relay.relay_urls.expect("urls").iter().collect::<Vec<_>>(),
            ["https://relay.example.com/"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn rate_limit_config() -> Result {
        let cfg = Config::from_str(&format!(
            "[limits.client.rx]\nbytes_per_second = 400\nmax_burst_bytes = 800\n{BASE}"
        ))?;
        let relay = build_relay_config(&cfg, Arc::new(relay::AllowAll))
            .await?
            .relay
            .expect("relay config");
        let rx = relay.limits.client_rx.expect("rate limit");
        assert_eq!(rx.bytes_per_second.get(), 400);
        assert_eq!(rx.max_burst_bytes.map(NonZeroU32::get), Some(800));
        Ok(())
    }
}
