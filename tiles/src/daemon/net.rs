//! Tilekit apis related to networking

use std::sync::Arc;
use std::time::Duration;
use std::{collections::HashMap, convert::Infallible};

use crate::core::account::authz::{
    TokenCreateRequest,
    capability::{RemoteInferenceCaps, RemoteInferenceCapsCommand},
    token::create_token,
};
use crate::core::account::local::{UserQueryOptions, fetch_users, get_current_user};
use crate::core::network::inference::{RemoteInference, connect};
use crate::core::network::lan::{self, LanComms, LanPeerInfo, process_local_peer_discovery};
use crate::core::network::{
    self as core_network, create_endpoint, get_full_alpns, get_unshare_alpns,
};
use crate::core::storage::db::get_db_conn;
use crate::daemon::server::ping_server;
use crate::daemon::{ApiJson, ApiResponse, AppError, AppState, SimpleResponse};
use anyhow::{Result, anyhow};

use axum::response::Sse;
use axum::response::sse::{Event, KeepAlive};
use axum::{
    Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use axum_macros::debug_handler;
use futures_util::StreamExt;
use iroh::{Endpoint, RelayMap, RelayMode, endpoint::default_relay_mode};
use iroh_blobs::store::mem::MemStore;
use iroh_gossip::Gossip;
use serde::{Deserialize, Serialize};
use tiles_license_core::token::Claims;
use tokio::sync::RwLock as AsyncRwLock;
use tokio::sync::mpsc::{self, Sender};
use tokio_rusqlite::rusqlite::Connection;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
pub const API_TIMEOUT: u16 = 30;
const DEV_RELAYS: bool = cfg!(all(debug_assertions, not(test)));

#[derive(Debug, Clone)]
pub struct NetworkState {
    pub is_endpoint_running: bool,
    pub main_network_sender: tokio::sync::mpsc::Sender<NetworkApiEvent>,
    pub endpoint: Endpoint,
    license_id: Option<Uuid>,
    pub gossip: Gossip,
    pub blob_mem_store: MemStore,
    pub remote_inference: Arc<RemoteInference>,
    pub local_peer_info: Arc<AsyncRwLock<HashMap<String, LanPeerInfo>>>,
}

/// Events emitted as part of other tile's processes communicating with the main network
///
/// For ex: A tilekit api communicating with network to stop it
#[derive(Debug)]
pub enum NetworkApiEvent {
    NetworkStarted((Gossip, Sender<NetworkApiEvent>, MemStore)),
    // command event to stop the network
    StopNetwork,
    // confirmation event after stopping a network
    NetworkStopped,
    SyncListenerStarted,
    DirectSyncDone,
    DeviceLinkFailed(String),
    DeviceLinkSuccess,
    SyncFailed(String),
    SyncSuccess,
    Error(String),
    Timeout,
}

#[derive(Serialize, Deserialize)]
pub struct NetworkStatusResponse {
    is_network_running: bool,
}

#[derive(Serialize, Deserialize)]
pub struct DeviceLinkParams {
    pub token: String,
}
#[derive(Serialize, Deserialize)]
pub struct SyncParams {
    /// Handle to identify the device. It can be DID (did:key:z6Mk) or AT proto handle (@) or nickname given by user during linking
    handle: String,
}

#[derive(Serialize, Deserialize)]
pub struct ConnectRemoteInferenceParams {
    // Can be a handle (DID) or UCAN token
    pub connect_param: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct RemoteStatus {
    running: bool,
}

#[derive(serde::Deserialize)]
pub struct ShareRemoteInferenceParams {
    pub handle: Option<String>,
    pub expire_time_from_now: Option<u64>,
}

pub fn network_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/net/start-network", post(start_network))
        .route("/v1/tilekit/net/stop-network", post(stop_network))
        .route("/v1/tilekit/net/status", post(get_network_status))
        .route("/v1/tilekit/net/link-device", post(link_device))
        .route("/v1/tilekit/net/sync-with-device", post(sync_with_device))
        .route(
            "/v1/tilekit/net/inference/connect",
            post(connect_remote_inference),
        )
        .route(
            "/v1/tilekit/net/inference/disconnect",
            post(disconnect_remote_inference),
        )
        .route(
            "/v1/tilekit/net/inference/share",
            post(share_remote_inference),
        )
        .route(
            "/v1/tilekit/net/inference/unshare",
            post(unshare_remote_inference),
        )
        .route(
            "/v1/tilekit/net/inference/status",
            get(get_remote_inference_status),
        )
        .route("/v1/tilekit/peers/lan/info", get(get_lan_peer_info))
        .route("/v1/tilekit/net/lan/send", post(send_lan_msg))
}

/// Starts a p2p iroh endpoint and creates a gossip network for the device over which all the message based communication btw peers happen
#[debug_handler]
async fn start_network(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let _ = super::license::client(&state).await;
    let mut network_state = state.network_state.write().await;
    if let Some(net_state) = network_state.as_ref()
        && net_state.is_endpoint_running
    {
        log::info!("network already running");
        return Ok(ApiResponse::success(SimpleResponse {
            message: "Tiles Network already running".to_string(),
        }));
    }

    let relay = super::license::relay(&state).await;
    *network_state = Some(start(&state, relay).await?);
    Ok(ApiResponse::success(SimpleResponse {
        message: "Started Tiles Network successfully".to_string(),
    }))
}

async fn wait_for_relay(endpoint: &Endpoint, license_id: Option<Uuid>) -> Result<(), AppError> {
    // iroh's online() waits forever without a relay
    if DEV_RELAYS || license_id.is_some() {
        tokio::time::timeout(Duration::from_secs(API_TIMEOUT as u64), endpoint.online())
            .await
            .map_err(|_| AppError::RequestTimeout)?;
    }
    Ok(())
}

async fn start(
    state: &AppState,
    relay: Option<(RelayMap, Claims)>,
) -> Result<NetworkState, AppError> {
    let db = state.async_db_conn.read().await.common.clone();
    let user = db
        .call(|db| get_current_user(db))
        .await
        .map_err(|err| AppError::NotFound(err.to_string()))?;
    let (mode, license_id) = match relay {
        Some((relays, claims)) if claims.sub == user.user_id => {
            (RelayMode::Custom(relays), Some(claims.jti))
        }
        _ if DEV_RELAYS => (default_relay_mode(), None),
        _ => (RelayMode::Disabled, None),
    };
    let (endpoint, mdns) = create_endpoint(&user, mode)
        .await
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;
    let local_peer_info = Arc::new(AsyncRwLock::new(HashMap::new()));
    if let Some(mdns) = mdns {
        let events = mdns.subscribe().await;
        let discovery = process_local_peer_discovery(events, Arc::clone(&local_peer_info));
        tokio::spawn(endpoint.closed().run_until(discovery));
    }
    if wait_for_relay(&endpoint, license_id).await.is_err() {
        log::warn!("relay timed out, continuing with direct connections");
    }

    let (api_resp_sendx, mut api_resp_recvx) = mpsc::channel::<NetworkApiEvent>(10);

    let lan_comms = LanComms {
        local_peer_info: local_peer_info.clone(),
    };
    let remote_inference = Arc::new(RemoteInference::new());
    let handle = tokio::spawn(core_network::start_network(
        user,
        endpoint.clone(),
        api_resp_sendx,
        Arc::clone(&remote_inference),
        lan_comms,
    ));

    match tokio::time::timeout(
        Duration::from_secs(API_TIMEOUT as u64),
        api_resp_recvx.recv(),
    )
    .await
    {
        Ok(Some(NetworkApiEvent::NetworkStarted((gossip, main_network_sender, mem_store)))) => {
            Ok(NetworkState {
                is_endpoint_running: true,
                main_network_sender,
                endpoint,
                license_id,
                gossip,
                blob_mem_store: mem_store,
                remote_inference,
                local_peer_info,
            })
        }
        Ok(Some(_) | None) => {
            handle.abort();
            Err(AppError::CannotProcess(
                "Failed to start network due to received wrong event on creating network"
                    .to_string(),
            ))
        }
        Err(_err) => {
            handle.abort();
            Err(AppError::RequestTimeout)
        }
    }
}

async fn stop(network: &mut NetworkState) {
    network.is_endpoint_running = false;
    let _ = network
        .main_network_sender
        .send(NetworkApiEvent::StopNetwork)
        .await;
}

pub(super) async fn update_relay(
    state: &AppState,
    relay: Option<(RelayMap, Claims)>,
) -> Result<(), AppError> {
    let mut slot = state.network_state.write().await;
    let Some(network) = slot.as_mut() else {
        return Ok(());
    };
    if !network.is_endpoint_running || network.license_id == relay.as_ref().map(|(_, c)| c.jti) {
        return Ok(());
    }
    // iroh 1.7 copies the token when the relay actor starts
    stop(network).await;
    network.endpoint.close().await;
    *network = start(state, relay).await?;
    Ok(())
}

/// Stops the tiles network that is running in background
#[debug_handler]
async fn stop_network(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let mut network_state = state.network_state.write().await;

    if let Some(net_state) = network_state.as_mut()
        && net_state.is_endpoint_running
    {
        stop(net_state).await;
        log::info!("Stopped the network ");

        return Ok(ApiResponse::success(SimpleResponse {
            message: "Stopped Tiles network successfully".to_string(),
        }));
    }

    Err(AppError::NotFound("Tiles Network not running".to_string()))
}

pub async fn get_network_status(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, AppError> {
    let network_state = state.network_state.read().await;

    let is_running = if let Some(net_state) = network_state.as_ref() {
        log::info!("Endpoint addr: {:?}", net_state.endpoint.addr());
        net_state.is_endpoint_running
    } else {
        false
    };

    Ok(ApiResponse::success(NetworkStatusResponse {
        is_network_running: is_running,
    }))
}

#[debug_handler]
pub async fn link_device(
    State(state): State<Arc<AppState>>,
    ApiJson(params): ApiJson<DeviceLinkParams>,
) -> Result<impl IntoResponse, AppError> {
    let gossip_clone = {
        let network_state = state.network_state.read().await;
        network_state
            .as_ref()
            .map(|net_state| net_state.gossip.clone())
    };

    if let Some(gossip) = gossip_clone {
        let handle = tokio::spawn(async move {
            core_network::initiate_device_linking(&params.token, gossip).await
        });

        match handle
            .await
            .map_err(|e| AppError::InternalServerError(e.to_string()))?
        {
            Ok(_res) => Ok(ApiResponse::success(SimpleResponse {
                message: "Device linking successfull".to_string(),
            })),
            Err(err) => Err(AppError::CannotProcess(err.to_string())),
        }
    } else {
        log::error!("Failed to get the gossip state");
        Err(AppError::CannotProcess(
            "Failed to get the network state".to_string(),
        ))
    }
}

#[debug_handler]
pub async fn sync_with_device(
    State(state): State<Arc<AppState>>,
    ApiJson(params): ApiJson<SyncParams>,
) -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;
    let did = get_did_from_device_handle(params.handle, &common_db_conn)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;
    let net_objs = {
        let network_state = state.network_state.read().await;

        network_state.as_ref().map(|net_state| {
            (
                net_state.endpoint.clone(),
                net_state.gossip.clone(),
                net_state.blob_mem_store.clone(),
            )
        })
    };

    if let Some((endpoint, gossip, blob_store)) = net_objs {
        let handle =
            tokio::spawn(
                async move { core_network::sync(&did, gossip, endpoint, blob_store).await },
            );

        match handle
            .await
            .map_err(|e| AppError::InternalServerError(e.to_string()))?
        {
            Ok(_) => Ok(ApiResponse::success(SimpleResponse {
                message: "syncing successfull".to_string(),
            })),
            Err(err) => Err(AppError::CannotProcess(err.to_string())),
        }
    } else {
        log::error!("Failed to get the endpoint and gossip objs");
        Err(AppError::CannotProcess(
            "Failed to get the network state".to_string(),
        ))
    }
}

pub async fn connect_remote_inference(
    State(state): State<Arc<AppState>>,
    ApiJson(params): ApiJson<ConnectRemoteInferenceParams>,
) -> Result<impl IntoResponse, AppError> {
    if !is_network_up(state.clone()).await {
        return Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ));
    }

    if let Some(net_state) = state.network_state.read().await.as_ref() {
        let endpoint = net_state.endpoint.clone();

        let mut token_guard = net_state
            .remote_inference
            .client_disconnect_token
            .lock()
            .await;

        if let Some(_host_token) = token_guard.as_ref() {
            return Err(AppError::AlreadyExists(
                "Already connected to a peer, please disconnect and reconnect".to_string(),
            ));
        }
        let disconnect_token = CancellationToken::new();
        // create a channel for streaming response
        let (tx, rx) = mpsc::channel::<Event>(10);
        let disconnect_token_clone = disconnect_token.clone();
        let inference = Arc::clone(&net_state.remote_inference);
        *token_guard = Some(disconnect_token.clone());
        drop(token_guard);
        // start a task, and start connect
        tokio::spawn(async move {
            let _res = connect(params, endpoint, disconnect_token_clone, tx).await;
            let mut token_guard = inference.client_disconnect_token.lock().await;
            if let Some(client_token) = token_guard.take() {
                client_token.cancel();
            }
        });

        let cancel_on_close = disconnect_token.drop_guard();

        let stream = async_stream::stream! {
            let _cancel_on_close = cancel_on_close;
            let mut events = ReceiverStream::new(rx);
            while let Some(event) = events.next().await {
                yield Ok::<_, Infallible>(event);
            }
        };

        Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
    } else {
        Err(AppError::CannotProcess(
            "Failed to fetch the network state".to_string(),
        ))
    }
}

pub async fn disconnect_remote_inference(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, AppError> {
    if let Some(net_state) = state.network_state.read().await.as_ref() {
        let token_guard = net_state
            .remote_inference
            .client_disconnect_token
            .lock()
            .await;
        if let Some(client_token) = token_guard.as_ref() {
            client_token.cancel();
        } else {
            return Err(AppError::NotFound(
                "Not connected to any peer for inference".to_string(),
            ));
        }
        Ok(ApiResponse::success(SimpleResponse {
            message: "Remote inference disconnected".to_string(),
        }))
    } else {
        Err(AppError::CannotProcess(
            "Failed to fetch the network state".to_string(),
        ))
    }
}

async fn is_network_up(state: Arc<AppState>) -> bool {
    state
        .network_state
        .read()
        .await
        .as_ref()
        .is_some_and(|net_state| net_state.is_endpoint_running && !net_state.endpoint.is_closed())
}

async fn is_remote_inference_running(net_state: &NetworkState) -> bool {
    net_state
        .remote_inference
        .host_disconnect_token
        .lock()
        .await
        .is_some()
}

pub async fn share_remote_inference(
    State(state): State<Arc<AppState>>,
    ApiJson(params): ApiJson<ShareRemoteInferenceParams>,
) -> Result<impl IntoResponse, AppError> {
    // Checking if inference server is running
    ping_server().await?;

    if params.handle.is_some() && params.expire_time_from_now.is_none() {
        return Err(AppError::BadRequest(
            "Expiration time cannot be empty when handle is provided".to_string(),
        ));
    }
    share_remote_inference_ready(state, params).await
}

async fn share_remote_inference_ready(
    state: Arc<AppState>,
    params: ShareRemoteInferenceParams,
) -> Result<impl IntoResponse, AppError> {
    let (endpoint, inference, license_id) = {
        let network_state = state.network_state.read().await;
        let net_state = network_state.as_ref().ok_or_else(|| {
            AppError::ServiceUnavailable("Network not up, please start network".to_string())
        })?;
        if !net_state.is_endpoint_running || net_state.endpoint.is_closed() {
            return Err(AppError::ServiceUnavailable(
                "Network not up, please start network".to_string(),
            ));
        }
        (
            net_state.endpoint.clone(),
            Arc::clone(&net_state.remote_inference),
            net_state.license_id,
        )
    };

    wait_for_relay(&endpoint, license_id).await?;
    let addr = endpoint.addr();
    log::info!("addr {:?}", addr);
    // This is to make sure we are dealing with the same remote inference clone after the endpoint online check
    if let Some(net_state) = state.network_state.read().await.as_ref() {
        if !net_state.is_endpoint_running
            || net_state.endpoint.is_closed()
            || !Arc::ptr_eq(&inference, &net_state.remote_inference)
        {
            return Err(AppError::ServiceUnavailable(
                "Network not up, please start network".to_string(),
            ));
        }

        let ticket = create_share_token(params).await?;
        let mut token_guard = net_state
            .remote_inference
            .host_disconnect_token
            .lock()
            .await;
        if token_guard.as_ref().is_none() {
            endpoint.set_alpns(get_full_alpns());
            let disconnect_token = CancellationToken::new();
            *token_guard = Some(disconnect_token);
        } else {
            log::info!("Remote inference already shared");
        }

        Ok(ApiResponse::success(SimpleResponse { message: ticket }))
    } else {
        Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ))
    }
}

async fn create_share_token(share_params: ShareRemoteInferenceParams) -> Result<String, AppError> {
    if let Some(peer_handle) = share_params.handle {
        let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
            .map_err(|err| AppError::InternalServerError(err.to_string()))?;

        let did = get_did_from_device_handle(peer_handle, &common_db_conn)
            .map_err(|err| AppError::BadRequest(err.to_string()))?;
        let token = create_token(
            TokenCreateRequest {
                aud_did: did,
                aud_nickname: None,
                capability: crate::core::account::authz::capability::Capability::RemoteInference(
                    RemoteInferenceCaps {
                        command: RemoteInferenceCapsCommand::Use,
                    },
                ),
                expiration_from_now_secs: share_params.expire_time_from_now.unwrap_or_default(),
            },
            common_db_conn.into(),
        )
        .await
        .map_err(|err| AppError::CannotProcess(err.to_string()))?;
        Ok(token.token)
    } else {
        Ok("".to_owned())
    }
}

pub async fn unshare_remote_inference(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, AppError> {
    if !is_network_up(state.clone()).await {
        return Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ));
    }

    if let Some(net_state) = state.network_state.write().await.as_mut() {
        if !is_remote_inference_running(net_state).await {
            return Err(AppError::NotFound(
                "Remote inference is not shared".to_string(),
            ));
        }
        let endpoint = net_state.endpoint.clone();
        endpoint.set_alpns(get_unshare_alpns());
        let mut token_guard = net_state
            .remote_inference
            .host_disconnect_token
            .lock()
            .await;
        if let Some(host_token) = token_guard.take() {
            host_token.cancel();
        }
        Ok(ApiResponse::success(SimpleResponse {
            message: "Remote inference unshared".to_string(),
        }))
    } else {
        Err(AppError::CannotProcess(
            "Failed to fetch the network state".to_string(),
        ))
    }
}

pub async fn get_remote_inference_status(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, AppError> {
    if !is_network_up(state.clone()).await {
        return Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ));
    }

    if let Some(net_state) = state.network_state.read().await.as_ref() {
        // net_state.remote_inference.ticket
        let is_running = net_state
            .remote_inference
            .host_disconnect_token
            .lock()
            .await
            .is_some();

        Ok(ApiResponse::success(RemoteStatus {
            running: is_running,
        }))
    } else {
        Err(AppError::CannotProcess(
            "Failed to fetch the network state".to_string(),
        ))
    }
}

pub async fn get_lan_peer_info(
    State(state): State<Arc<AppState>>,
) -> Result<impl IntoResponse, AppError> {
    let local_peer_info = state
        .network_state
        .read()
        .await
        .as_ref()
        .map(|net| Arc::clone(&net.local_peer_info))
        .ok_or_else(|| AppError::CannotProcess("Failed to fetch the network state".to_string()))?;
    let peers = local_peer_info.read().await;
    let info_list: Vec<_> = peers.values().collect();
    Ok(ApiResponse::success(info_list).into_response())
}

pub async fn send_lan_msg(
    State(state): State<Arc<AppState>>,
    ApiJson(params): ApiJson<serde_json::Value>,
) -> Result<impl IntoResponse, AppError> {
    let sender_did = if let Some(did) = params["did"].as_str() {
        did
    } else {
        return Err(AppError::BadRequest("Expected DID as param".to_string()));
    };

    let msg = if let Some(msg) = params["msg"].as_str() {
        msg
    } else {
        return Err(AppError::BadRequest("Expected msg as param".to_string()));
    };

    let endpoint = state
        .network_state
        .read()
        .await
        .as_ref()
        .map(|net| net.endpoint.clone())
        .ok_or_else(|| AppError::CannotProcess("Failed to fetch network state".to_string()))?;

    lan::send(endpoint, sender_did, msg)
        .await
        .map_err(|err| AppError::CannotProcess(err.to_string()))?;
    Ok(ApiResponse::success(SimpleResponse {
        message: "msg send success".to_string(),
    }))
}

pub fn get_did_from_device_handle(handle: String, common_db_conn: &Connection) -> Result<String> {
    if handle.starts_with("did:key") {
        Ok(handle)
    } else {
        // Else we assume the handle is a nickname, and get the peer by the nickname
        let users = fetch_users(
            common_db_conn,
            UserQueryOptions {
                username: Some(handle.clone()),
                ..Default::default()
            },
        )?;

        if users.is_empty() {
            Err(anyhow!("No peer found by the nickname {}", &handle))
        } else {
            users
                .first()
                .map(|u| u.user_id.clone())
                .ok_or(anyhow!("Failed to fetch the user details"))
        }
    }
}

/// Starts the P2P network directly when the daemon boots
pub(crate) async fn start_network_on_boot(state: Arc<AppState>) {
    if let Err(err) = start_network(State(state)).await {
        log::warn!("Could not start Tiles network on boot: {err:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::account::create_identity;
    use crate::core::account::local::create_dummy_user;
    use crate::utils::config::get_app_name;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use reqwest::StatusCode;
    use serde_json::json;
    use tower::ServiceExt;

    async fn started_network() -> Arc<AppState> {
        static KEYRING: std::sync::Once = std::sync::Once::new();
        KEYRING.call_once(|| {
            keyring_core::set_default_store(keyring_core::sample::Store::new().unwrap())
        });
        let did = create_identity(&get_app_name()).await.unwrap();
        let state = Arc::new(AppState::for_tests());
        state
            .async_db_conn
            .read()
            .await
            .common
            .call(move |db| {
                create_dummy_user(db, Some(did));
                Ok::<_, anyhow::Error>(())
            })
            .await
            .unwrap();
        let res = start_network(State(state.clone()))
            .await
            .unwrap()
            .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("Started Tiles Network successfully")
        );
        state
    }

    #[tokio::test]
    async fn only_a_change_of_credentials_restarts_the_endpoint() {
        let state = started_network().await;
        let old = state
            .network_state
            .read()
            .await
            .as_ref()
            .unwrap()
            .endpoint
            .clone();
        update_relay(&state, None).await.unwrap();
        assert!(!old.is_closed());
        {
            let mut slot = state.network_state.write().await;
            let network = slot.as_mut().unwrap();
            assert!(network.is_endpoint_running);
            assert!(network.license_id.is_none());
            network.license_id = Some(Uuid::now_v7());
        }
        update_relay(&state, None).await.unwrap();
        assert!(old.is_closed());
        let slot = state.network_state.read().await;
        let network = slot.as_ref().unwrap();
        assert!(network.is_endpoint_running);
        assert!(network.license_id.is_none());
        assert!(!network.endpoint.is_closed());
        for url in default_relay_mode().relay_map().urls::<Vec<_>>() {
            assert!(network.endpoint.remove_relay(&url).await.is_none());
        }
    }

    #[tokio::test]
    async fn test_stopping_network() {
        let shared_state = started_network().await;
        let body = json!({}).to_string();
        let agent_app = network_router();
        let response = agent_app
            .with_state(shared_state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("content-type", "application/json")
                    .uri("/v1/tilekit/net/stop-network")
                    .body(Body::new(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let res_into = response.into_response();
        assert_eq!(res_into.status(), StatusCode::OK);
        let body_bytes = res_into.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("Stopped Tiles network successfully"));
        {
            let mut slot = shared_state.network_state.write().await;
            slot.as_mut().unwrap().license_id = Some(Uuid::now_v7());
        }
        update_relay(&shared_state, None).await.unwrap();
        let slot = shared_state.network_state.read().await;
        assert!(!slot.as_ref().unwrap().is_endpoint_running);
    }

    #[tokio::test]
    async fn test_stopping_network_but_network_not_up() {
        let shared_state = Arc::new(AppState::for_tests());

        let body = json!({}).to_string();
        let agent_app = network_router();
        let response = agent_app
            .with_state(shared_state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("content-type", "application/json")
                    .uri("/v1/tilekit/net/stop-network")
                    .body(Body::new(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let res_into = response.into_response();
        assert_eq!(res_into.status(), StatusCode::NOT_FOUND);
        let body_bytes = res_into.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("Network not running"));
    }

    #[tokio::test]
    async fn test_network_status_api() {
        let shared_state = started_network().await;
        let body = json!({}).to_string();
        let agent_app = network_router();
        let response = agent_app
            .with_state(shared_state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("content-type", "application/json")
                    .uri("/v1/tilekit/net/status")
                    .body(Body::new(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let res_into = response.into_response();
        assert_eq!(res_into.status(), StatusCode::OK);
        let body_bytes = res_into.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        println!("{}", body);
        assert!(body.contains("\"is_network_running\":true"));
    }

    #[tokio::test]
    async fn test_remote_inference_share_lifecycle() {
        let state = started_network().await;
        let app = network_router().with_state(state.clone());

        let share = share_remote_inference_ready(
            state.clone(),
            ShareRemoteInferenceParams {
                handle: None,
                expire_time_from_now: None,
            },
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(share.status(), StatusCode::OK);
        let body = share.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = body["data"]["message"].as_str().unwrap();
        assert!(ticket.is_empty());

        let status = app
            .clone()
            .oneshot(
                Request::get("/v1/tilekit/net/inference/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status.status(), StatusCode::OK);
        let body = status.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["running"], true);

        let duplicate = share_remote_inference_ready(
            state.clone(),
            ShareRemoteInferenceParams {
                handle: None,
                expire_time_from_now: None,
            },
        )
        .await;
        assert!(duplicate.is_ok());

        let unshare = app
            .clone()
            .oneshot(
                Request::post("/v1/tilekit/net/inference/unshare")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unshare.status(), StatusCode::OK);

        let status = app
            .clone()
            .oneshot(
                Request::get("/v1/tilekit/net/inference/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = status.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["running"], false);
        assert!(body["data"]["ticket"].is_null());

        let stop = app
            .oneshot(
                Request::post("/v1/tilekit/net/stop-network")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop.status(), StatusCode::OK);

        let share_after_stop = share_remote_inference_ready(
            state,
            ShareRemoteInferenceParams {
                handle: None,
                expire_time_from_now: None,
            },
        )
        .await;
        assert!(matches!(
            share_after_stop,
            Err(AppError::ServiceUnavailable(_))
        ));
    }

    #[tokio::test]
    async fn test_connect_remote_inference_requires_network() {
        let state = Arc::new(AppState::for_tests());
        let response = network_router()
            .with_state(state)
            .oneshot(
                Request::post("/v1/tilekit/net/inference/connect")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"connect_param":"invalid"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
