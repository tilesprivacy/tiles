use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use reqwest::StatusCode;
use serde::Deserialize;
use tracing::{info, warn};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(5);
const UNAVAILABLE: &str = "relay_unavailable";

#[derive(Deserialize)]
struct Denied {
    error: DeniedBody,
}

#[derive(Deserialize)]
struct DeniedBody {
    code: String,
}

#[derive(Debug)]
pub(crate) struct TilesAccess {
    pub(crate) client: reqwest::Client,
    pub(crate) url: Url,
    pub(crate) connected: Mutex<HashMap<EndpointId, HashSet<ConnectionId>>>,
}

impl TilesAccess {
    pub(crate) fn connected(&self) -> Vec<EndpointId> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<EndpointId, HashSet<ConnectionId>>> {
        self.connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn ask(&self, id: EndpointId) -> reqwest::Result<(StatusCode, String)> {
        let response = self
            .client
            .post(self.url.clone())
            .header("x-iroh-endpoint-id", id.to_string())
            .timeout(TIMEOUT)
            .send()
            .await?;
        let status = response.status();
        Ok((status, response.text().await?))
    }
}

impl AccessControl for TilesAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        let reason = match self.ask(id).await {
            Ok((status, body)) if status == StatusCode::OK && body == "true" => {
                self.lock()
                    .entry(id)
                    .or_default()
                    .insert(request.connection_id());
                return Access::Allow;
            }
            Ok((status, body)) => match serde_json::from_str::<Denied>(&body) {
                Ok(denied) => {
                    info!(endpoint = %id.fmt_short(), reason = %denied.error.code, "denied");
                    denied.error.code
                }
                Err(_) => {
                    warn!(endpoint = %id.fmt_short(), %status, "access check got an unexpected response");
                    UNAVAILABLE.into()
                }
            },
            Err(err) => {
                warn!(endpoint = %id.fmt_short(), "access check failed: {err:#}");
                UNAVAILABLE.into()
            }
        };
        Access::Deny {
            reason: Some(reason),
        }
    }

    fn on_disconnect(&self, id: EndpointId, connection: ConnectionId) {
        if let Entry::Occupied(mut entry) = self.lock().entry(id) {
            entry.get_mut().remove(&connection);
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}
