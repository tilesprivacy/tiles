mod plans;

use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{HeaderValue, StatusCode, header::CACHE_CONTROL},
    response::IntoResponse,
    routing::{get, post},
};
use iroh::{RelayMap, RelayUrl};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use tiles_license_core::{entitlement::Entitlement, polar::LicenseKeySecret, token::Claims};
use tower_http::set_header::SetResponseHeaderLayer;

use super::{ApiJson, ApiResponse, AppError, AppState, net, watch_shutdown};
use crate::core::{
    account::local::{get_app_secret_key, get_current_user},
    license::{License, WorkerError},
};

const WORKER: &str = if cfg!(any(debug_assertions, test)) {
    "https://sandbox-license.tiles.run"
} else {
    match option_env!("TILES_LICENSE_URL") {
        Some(url) => url,
        None => "",
    }
};
static RELAYS: LazyLock<Vec<RelayUrl>> = LazyLock::new(|| {
    relay_urls(if cfg!(any(debug_assertions, test)) {
        "https://relay-sandbox.tiles.run"
    } else {
        option_env!("TILES_RELAY_URLS").unwrap_or_default()
    })
});

fn relay_urls(urls: &str) -> Vec<RelayUrl> {
    urls.split(',')
        .enumerate()
        .filter_map(|(i, entry)| {
            let entry = entry.trim();
            if entry.starts_with("https://")
                && let Ok(url) = entry.parse::<RelayUrl>()
                && url.username().is_empty()
                && url.password().is_none()
            {
                return Some(url);
            }
            log::warn!("skipping invalid TILES_RELAY_URLS entry {}", i + 1);
            None
        })
        .collect()
}

pub(super) fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/license/plans", get(plans::get))
        .route("/v1/tilekit/license/activate", post(activate))
        .route("/v1/tilekit/license/refresh", post(refresh))
        .route("/v1/tilekit/license/deactivate", post(deactivate))
        .route("/v1/tilekit/license/status", get(status))
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
}

fn unavailable() -> AppError {
    AppError::ServiceUnavailable("license_unavailable".into())
}

fn failure(err: anyhow::Error) -> AppError {
    match err.downcast::<WorkerError>() {
        Ok(err) if err.status.is_client_error() || err.status.is_server_error() => {
            AppError::License(err.status, err.code)
        }
        _ => unavailable(),
    }
}

pub(super) async fn open(db: &tokio_rusqlite::Connection) -> Result<Arc<License>, AppError> {
    if WORKER.is_empty() || RELAYS.is_empty() {
        return Err(unavailable());
    }
    let secret = db
        .call(|db| {
            let user = get_current_user(db)?;
            get_app_secret_key(&user.user_id)
        })
        .await
        .map_err(|_| AppError::NotFound("device_unavailable".into()))?;
    License::new(WORKER, &secret, db.clone())
        .map(Arc::new)
        .map_err(failure)
}

pub(super) async fn client(state: &AppState) -> Result<Arc<License>, AppError> {
    let db = state.async_db_conn.read().await;
    if let Some(client) = state.license.borrow().clone() {
        return Ok(client);
    }
    let license = open(&db.common).await?;
    state.license.send_if_modified(|current| {
        let new = current.is_none();
        current.get_or_insert(license);
        new
    });
    state.license.borrow().clone().ok_or_else(unavailable)
}

#[derive(Deserialize)]
struct Activation {
    license_key: LicenseKeySecret,
    device_label: Option<String>,
}

fn active(claims: Claims, offline: bool) -> Value {
    json!({
        "activated": true,
        "status": claims.license_status,
        "entitlements": claims.entitlements,
        "period_end": claims.period_end,
        "expires_at": claims.exp,
        "offline": offline,
    })
}

async fn activate(
    State(state): State<Arc<AppState>>,
    ApiJson(body): ApiJson<Activation>,
) -> Result<impl IntoResponse, AppError> {
    let claims = client(&state)
        .await?
        .activate(&body.license_key, body.device_label.as_deref())
        .await
        .map_err(failure)?;
    Ok(ApiResponse::success(active(claims, false)))
}

async fn refresh(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let claims = client(&state).await?.refresh().await.map_err(failure)?;
    Ok(ApiResponse::success(active(claims, false)))
}

async fn deactivate(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    client(&state).await?.deactivate().await.map_err(failure)?;
    Ok(ApiResponse::success(json!({"deactivated": true})))
}

fn temporary(err: &anyhow::Error) -> bool {
    err.downcast_ref::<WorkerError>()
        .is_some_and(|e| e.status.is_server_error() || e.status == StatusCode::TOO_MANY_REQUESTS)
        || err
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout())
}

async fn status(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let license = client(&state).await?;
    let data = match license.status().await {
        Ok(status) => {
            let mut data = json!(status);
            data["offline"] = false.into();
            data
        }
        Err(err) if temporary(&err) => {
            let (_, claims) = license
                .cached()
                .await
                .map_err(failure)?
                .ok_or_else(|| failure(err))?;
            active(claims, true)
        }
        Err(err) => return Err(failure(err)),
    };
    Ok(ApiResponse::success(data))
}

pub(super) async fn relay(state: &AppState) -> Option<(RelayMap, Claims)> {
    let license = state.license.borrow().clone()?;
    let (token, claims) = license.cached().await.ok()??;
    if !claims.entitlements.contains(&Entitlement::PlusRelay) {
        return None;
    }
    let relays = RelayMap::from_iter(RELAYS.iter().cloned());
    Some((relays.with_auth_token(token), claims))
}

async fn update(state: &AppState) -> Option<Duration> {
    let relay = relay(state).await;
    let expires = relay.as_ref().map(|(_, claims)| claims.exp);
    if let Err(err) = net::update_relay(state, relay).await {
        log::warn!("relay update failed: {err:?}");
        return None;
    }
    expires.map(|exp| {
        exp.duration_since(Timestamp::now())
            .try_into()
            .unwrap_or_default()
    })
}

pub(super) async fn run(state: Arc<AppState>) {
    let mut current = state.license.subscribe();
    let shutdown = watch_shutdown(state.shutdown_sender.subscribe());
    tokio::pin!(shutdown);
    loop {
        let license = current.borrow_and_update().clone();
        let Some(license) = license else {
            update(&state).await;
            tokio::select! {
                _ = &mut shutdown => return,
                _ = current.changed() => continue,
            }
        };
        let mut changed = license.changes();
        let refresh = license.run();
        tokio::pin!(refresh);
        loop {
            let ttl = update(&state).await;
            tokio::select! {
                _ = &mut shutdown => return,
                _ = current.changed() => break,
                _ = &mut refresh => return,
                _ = changed.changed() => (),
                _ = tokio::time::sleep(ttl.unwrap_or(Duration::MAX)), if ttl.is_some() => (),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::license::tests::{client, issued, keys, ok, reply};
    use anyhow::Result;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;
    use wiremock::{MockServer, ResponseTemplate};

    async fn call(app: &Router, route: &str, status: u16) -> Result<Value> {
        let body = if route == "activate" {
            r#"{"license_key":"dummy"}"#
        } else {
            "{}"
        };
        let request = Request::builder()
            .method(if route == "status" { "GET" } else { "POST" })
            .uri(format!("/v1/tilekit/license/{route}"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(body))?;
        let response = app.clone().oneshot(request).await?;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 4096).await?;
        let text = std::str::from_utf8(&body)?;
        for secret in ["dummy", "v4.public.", "activation_id", "device_did"] {
            assert!(!text.contains(secret));
        }
        Ok(serde_json::from_slice(&body)?)
    }

    #[test]
    fn skips_invalid_relays_without_losing_other_regions() {
        let urls = relay_urls(
            "https://us.test, http://insecure.test, https://eu.test, bad, https://sg.test",
        );
        let hosts: Vec<_> = urls.iter().filter_map(|url| url.host_str()).collect();
        assert_eq!(hosts, ["us.test", "eu.test", "sg.test"]);
        assert!(relay_urls(",https://,https://user@host.test").is_empty());
    }

    #[tokio::test]
    async fn tilekit_rotates_and_clears_the_relay_token() -> Result<()> {
        let server = MockServer::start().await;
        let license = Arc::new(client(&server)?);
        let state = Arc::new(AppState::for_tests());
        state.license.send_replace(Some(license.clone()));
        let app = super::super::router(state.clone());
        assert!(relay(&state).await.is_none());
        keys(&server, "one").await;
        reply(&server, "/v1/license/activate", issued(&license, "one", 0)?).await;
        let data = call(&app, "activate", 200).await?;
        assert_eq!(data["data"]["entitlements"], json!(["plus:relay"]));
        let (relays, claims) = relay(&state).await.unwrap();
        let sandbox = "https://relay-sandbox.tiles.run".parse()?;
        assert_eq!(relays.len(), 1);
        let config = relays.get(&sandbox).unwrap();
        assert!(config.auth_token.is_some());

        reply(&server, "/v1/license/status", ok(json!({
            "activated":true, "status":"active", "display_key":"***", "entitlements":["plus:relay"],
            "activation_id":"internal", "license_key":"dummy", "token":"v4.public.secret"
        }))).await;
        let data = call(&app, "status", 200).await?;
        assert_eq!(data["data"]["display_key"], "***");
        assert_eq!(data["data"]["offline"], false);

        reply(&server, "/v1/license/status", ResponseTemplate::new(503)).await;
        let data = call(&app, "status", 200).await?;
        assert_eq!(data["data"]["offline"], true);
        assert_eq!(data["data"]["expires_at"], json!(claims.exp));

        reply(&server, "/v1/license/refresh", issued(&license, "one", 0)?).await;
        call(&app, "refresh", 200).await?;
        let (fresh, rotated) = relay(&state).await.unwrap();
        assert_ne!(claims.jti, rotated.jti);
        assert!(config.auth_token != fresh.get(&sandbox).unwrap().auth_token);

        reply(
            &server,
            "/v1/license/deactivate",
            ok(json!({
                "deactivated":true,"device_did":claims.sub
            })),
        )
        .await;
        call(&app, "deactivate", 200).await?;
        assert!(relay(&state).await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn revocation_overrides_offline_access() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        reply(&server, "/v1/license/refresh", issued(&license, "one", 0)?).await;
        license.refresh().await?;
        let state = Arc::new(AppState::for_tests());
        state.license.send_replace(Some(Arc::new(license)));
        let app = super::super::router(state.clone());
        reply(
            &server,
            "/v1/license/status",
            ResponseTemplate::new(403).set_body_json(json!({"error":{"code":"license_revoked"}})),
        )
        .await;
        let error = call(&app, "status", 403).await?;
        assert_eq!(error, json!({"status":"failed","reason":"license_revoked"}));
        assert!(relay(&state).await.is_none());
        reply(&server, "/v1/license/status", ResponseTemplate::new(503)).await;
        call(&app, "status", 503).await?;
        Ok(())
    }
}
