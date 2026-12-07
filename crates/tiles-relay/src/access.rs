use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use reqwest::StatusCode;
use tracing::warn;
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(crate) struct TilesAccess {
    pub(crate) client: reqwest::Client,
    pub(crate) url: Url,
    pub(crate) connected: Mutex<HashMap<EndpointId, usize>>,
}

impl TilesAccess {
    pub(crate) fn connected(&self) -> Vec<EndpointId> {
        self.lock().keys().copied().collect()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<EndpointId, usize>> {
        self.connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn allowed(&self, id: EndpointId) -> reqwest::Result<bool> {
        let response = self
            .client
            .post(self.url.clone())
            .header("x-iroh-endpoint-id", id.to_string())
            .timeout(TIMEOUT)
            .send()
            .await?;
        Ok(response.status() == StatusCode::OK && response.text().await? == "true")
    }
}

impl AccessControl for TilesAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        match self.allowed(id).await {
            Ok(true) => {
                *self.lock().entry(id).or_default() += 1;
                Access::Allow
            }
            Ok(false) => Access::Deny { reason: None },
            Err(err) => {
                warn!(endpoint = %id.fmt_short(), "access check failed: {err:#}");
                Access::Deny { reason: None }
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
