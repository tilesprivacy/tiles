use std::sync::Arc;
use std::time::Duration;

use iroh_base::EndpointId;
use iroh_relay::server::clients::Clients;
use n0_error::{Result, StdResultExt, ensure_any};
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};
use url::Url;

use crate::access::TilesAccess;

const INTERVAL: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK: usize = 10_000;
const MAX_FAILURES: u32 = 3;

#[derive(Serialize)]
struct BatchRequest<'a> {
    endpoint_ids: &'a [EndpointId],
}

#[derive(Deserialize)]
struct BatchResponse {
    revoked: Vec<EndpointId>,
}

pub(crate) async fn run(
    client: reqwest::Client,
    url: Url,
    access: Arc<TilesAccess>,
    clients: Clients,
) {
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ticker.tick().await;
    let mut failures = 0;
    loop {
        ticker.tick().await;
        access.limiter.retain_recent();
        access.limiter.shrink_to_fit();
        let connected = access.connected();
        let mut revoked = 0;
        let mut complete = true;
        for chunk in connected.chunks(CHUNK) {
            match check(&client, &url, chunk).await {
                Ok(ids) => {
                    revoked += ids.len();
                    for id in ids {
                        clients.disconnect(id, None);
                    }
                }
                Err(err) => {
                    warn!("batch check failed: {err:#}");
                    complete = false;
                    break;
                }
            }
        }
        if complete {
            failures = 0;
            info!(checked = connected.len(), revoked, "sweep done");
            continue;
        }
        failures += 1;
        if failures >= MAX_FAILURES {
            error!(
                failures,
                dropped = connected.len(),
                "worker unreachable too long, dropping everyone"
            );
            for id in connected {
                clients.disconnect(id, None);
            }
        }
    }
}

async fn check(
    client: &reqwest::Client,
    url: &Url,
    chunk: &[EndpointId],
) -> Result<Vec<EndpointId>> {
    let body = serde_json::to_vec(&BatchRequest {
        endpoint_ids: chunk,
    })
    .std_context("encode batch")?;
    let response = client
        .post(url.clone())
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .timeout(TIMEOUT)
        .send()
        .await
        .std_context("send batch")?;
    let status = response.status();
    let text = response.text().await.std_context("read batch")?;
    ensure_any!(status == StatusCode::OK, "batch got {status}: {text}");
    let parsed: BatchResponse = serde_json::from_str(&text).std_context("parse batch")?;
    Ok(parsed.revoked)
}
