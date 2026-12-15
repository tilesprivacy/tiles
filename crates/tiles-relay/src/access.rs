use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use governor::DefaultKeyedRateLimiter;
use iroh_base::EndpointId;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId};
use jiff::Timestamp;
use reqwest::StatusCode;
use serde::Deserialize;
use tiles_license_core::did_key::did_from_endpoint_id;
use tiles_license_core::entitlement::Entitlement;
use tiles_license_core::error::ErrorCode;
use tiles_license_core::keyset::KeySet;
use tiles_license_core::token::{TokenError, verify_token};
use tracing::{debug, info, warn};
use url::Url;

use crate::keys::Keys;

const TIMEOUT: Duration = Duration::from_secs(5);
const UNAVAILABLE: &str = "relay_unavailable";
pub(crate) const CHECKS_PER_MINUTE: NonZeroU32 = NonZeroU32::new(6).unwrap();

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
    pub(crate) issuer: String,
    pub(crate) keys: Keys,
    pub(crate) limiter: DefaultKeyedRateLimiter<EndpointId>,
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

    async fn check_token(&self, id: EndpointId, token: Option<&str>) -> Result<(), ErrorCode> {
        let token = token.ok_or(ErrorCode::TokenMissing)?;
        let did = did_from_endpoint_id(&id.to_string()).map_err(|_| ErrorCode::InvalidToken)?;
        let verify =
            |keys: &KeySet| verify_token(token, keys, &self.issuer, &did, Timestamp::now());
        let claims = match verify(&self.keys.current()) {
            Err(TokenError::UnknownKid(_)) => verify(&*self.keys.refetch().await),
            verified => verified,
        };
        match claims {
            Ok(claims) if claims.entitlements.contains(&Entitlement::PlusRelay) => Ok(()),
            Err(TokenError::Expired) => Err(ErrorCode::TokenExpired),
            _ => Err(ErrorCode::InvalidToken),
        }
    }
}

impl AccessControl for TilesAccess {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        if let Err(code) = self.check_token(id, request.auth_token().as_deref()).await {
            debug!(endpoint = %id.fmt_short(), reason = code.as_str(), "denied");
            return Access::Deny {
                reason: Some(code.as_str().into()),
            };
        }
        if self.limiter.check_key(&id).is_err() {
            info!(endpoint = %id.fmt_short(), "rate limited");
            return Access::Deny {
                reason: Some(ErrorCode::RateLimited.as_str().into()),
            };
        }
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
