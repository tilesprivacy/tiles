use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use http::header::CONTENT_TYPE;
use iroh_base::EndpointId;
use iroh_relay::server::clients::Clients;
use n0_error::{Result, StdResultExt, ensure_any};
use serde::{Deserialize, Serialize};
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};
use url::Url;

use crate::access::TilesAccess;

#[derive(Serialize)]
struct BatchRequest {
    endpoint_ids: Vec<String>,
}

#[derive(Deserialize)]
struct BatchResponse {
    revoked: Vec<String>,
}

pub(crate) struct Sweeper {
    pub(crate) client: reqwest::Client,
    pub(crate) url: Url,
    pub(crate) token: String,
    pub(crate) timeout: Duration,
    pub(crate) interval: Duration,
    pub(crate) chunk: usize,
    pub(crate) max_failures: u32,
    pub(crate) access: Arc<TilesAccess>,
    pub(crate) clients: Clients,
}

impl Sweeper {
    pub(crate) async fn run(self) {
        let mut ticker = tokio::time::interval(self.interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticker.tick().await;
        let mut failures = 0u32;
        loop {
            ticker.tick().await;
            let connected = self.access.connected();
            if connected.is_empty() {
                failures = 0;
                continue;
            }
            let (revoked, complete) = self.sweep(&connected).await;
            for id in &revoked {
                self.clients.disconnect(*id, None);
            }
            if complete {
                failures = 0;
                info!(
                    checked = connected.len(),
                    revoked = revoked.len(),
                    "sweep done"
                );
                continue;
            }
            failures = failures.saturating_add(1);
            if failures < self.max_failures {
                warn!(failures, "sweep failed, keeping connections");
                continue;
            }
            error!(
                failures,
                dropped = connected.len(),
                "worker unreachable too long, dropping everyone"
            );
            for id in connected {
                self.clients.disconnect(id, None);
            }
        }
    }

    // revocations from chunks that made it still apply when a later chunk fails
    async fn sweep(&self, connected: &[EndpointId]) -> (Vec<EndpointId>, bool) {
        let mut revoked = Vec::new();
        for chunk in connected.chunks(self.chunk) {
            match self.check(chunk).await {
                Ok(ids) => revoked.extend(ids),
                Err(err) => {
                    warn!("batch check failed: {err:#}");
                    return (revoked, false);
                }
            }
        }
        (revoked, true)
    }

    async fn check(&self, chunk: &[EndpointId]) -> Result<Vec<EndpointId>> {
        let body = serde_json::to_vec(&BatchRequest {
            endpoint_ids: chunk.iter().map(ToString::to_string).collect(),
        })
        .std_context("encode batch")?;
        let response = self
            .client
            .post(self.url.clone())
            .bearer_auth(&self.token)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .timeout(self.timeout)
            .send()
            .await
            .std_context("send batch")?;
        let status = response.status();
        let text = response.text().await.std_context("read batch")?;
        ensure_any!(status == StatusCode::OK, "batch got {status}: {text}");
        let parsed: BatchResponse = serde_json::from_str(&text).std_context("parse batch")?;
        parsed
            .revoked
            .iter()
            .map(|id| id.parse().std_context("revoked id"))
            .collect()
    }
}
