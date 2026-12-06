use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use http::StatusCode;
use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::{debug, warn};
use url::Url;

pub(crate) const UNAVAILABLE: &str = "relay_unavailable";
const MAX_INFLIGHT_CHECKS: usize = 64;

#[derive(Deserialize)]
struct WorkerError {
    error: WorkerErrorBody,
}

#[derive(Deserialize)]
struct WorkerErrorBody {
    code: String,
}

pub(crate) struct TilesAccess {
    client: reqwest::Client,
    url: Url,
    token: String,
    timeout: Duration,
    inflight: Semaphore,
    // live connections per endpoint, the sweep re-checks these keys
    connected: Mutex<HashMap<EndpointId, usize>>,
}

impl std::fmt::Debug for TilesAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TilesAccess")
            .field("url", &self.url.as_str())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl TilesAccess {
    pub(crate) fn new(client: reqwest::Client, url: Url, token: String, timeout: Duration) -> Self {
        Self {
            client,
            url,
            token,
            timeout,
            inflight: Semaphore::new(MAX_INFLIGHT_CHECKS),
            connected: Mutex::default(),
        }
    }

    pub(crate) fn connected(&self) -> Vec<EndpointId> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<EndpointId, usize>> {
        self.connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn check(&self, id: EndpointId) -> Result<(), String> {
        let deadline = Instant::now() + self.timeout;
        let Ok(Ok(_permit)) = tokio::time::timeout_at(deadline, self.inflight.acquire()).await
        else {
            warn!(endpoint = %id.fmt_short(), "access check queue timed out");
            return Err(UNAVAILABLE.into());
        };
        let sent = self
            .client
            .post(self.url.clone())
            .header("x-iroh-endpoint-id", id.to_string())
            .bearer_auth(&self.token)
            .timeout(deadline.saturating_duration_since(Instant::now()))
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(err) => {
                warn!(endpoint = %id.fmt_short(), "access check failed: {err:#}");
                return Err(UNAVAILABLE.into());
            }
        };
        let status = response.status();
        let body = match response.text().await {
            Ok(body) => body,
            Err(err) => {
                warn!(endpoint = %id.fmt_short(), "access check body failed: {err:#}");
                return Err(UNAVAILABLE.into());
            }
        };
        if status == StatusCode::OK && body == "true" {
            return Ok(());
        }
        match serde_json::from_str::<WorkerError>(&body) {
            Ok(err) => Err(err.error.code),
            Err(_) => {
                warn!(endpoint = %id.fmt_short(), %status, "access check got an unexpected response");
                Err(UNAVAILABLE.into())
            }
        }
    }
}

impl AccessControl for TilesAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        match self.check(id).await {
            Ok(()) => {
                *self.lock().entry(id).or_default() += 1;
                Access::Allow
            }
            Err(reason) => {
                debug!(endpoint = %id.fmt_short(), %reason, "denied");
                Access::Deny {
                    reason: Some(reason),
                }
            }
        }
    }

    fn on_disconnect(&self, id: EndpointId, _: ConnectionId) {
        if let Entry::Occupied(mut entry) = self.lock().entry(id) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}
