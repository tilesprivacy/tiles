//! Tilekit apis related to networking

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use crate::core::account::local::{UserQueryOptions, fetch_users, get_current_user};
use crate::core::network::inference::{RemoteInference, connect};
use crate::core::network::{
    self as core_network, create_endpoint, create_endpoint_ticket, get_full_alpns,
    get_unshare_alpns,
};
use crate::core::storage::db::get_db_conn;
use crate::daemon::server::ping_server;
use crate::daemon::{
    ApiJson, ApiResponse, AppError, AppState, SimpleResponse, daemon_client, daemon_url,
};
use anyhow::{Context, Result, anyhow};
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
use iroh::Endpoint;
use iroh_blobs::store::mem::MemStore;
use iroh_gossip::Gossip;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tiles_cli::take_events;
use tokio::sync::mpsc::{self, Sender};
use tokio_rusqlite::rusqlite::Connection;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

pub const API_TIMEOUT: u16 = 30;
#[derive(Debug, Clone)]
pub struct NetworkState {
    pub is_endpoint_running: bool,
    pub main_network_sender: tokio::sync::mpsc::Sender<NetworkApiEvent>,
    pub endpoint: Endpoint,
    pub gossip: Gossip,
    pub blob_mem_store: MemStore,
    pub remote_inference: Arc<RemoteInference>,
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
    // TODO: this could be optional later
    token: String,
    // TODO: later add an optional  DID of the renter (or dial by nickname, if linked)
    //TODO: maybe add optionl port
}

#[derive(serde::Deserialize, serde::Serialize)]
pub struct RemoteStatus {
    running: bool,
    ticket: Option<String>,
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
}

/// Starts a p2p iroh endpoint and creates a gossip network for the device over which all the message based communication btw peers happen
#[debug_handler]
async fn start_network(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let user_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::NotFound(e.to_string()))?;
    do_start_network(state, user_db_conn).await
}

async fn do_start_network(
    state: Arc<AppState>,
    db_conn: Connection,
) -> Result<impl IntoResponse, AppError> {
    let mut network_state = state.network_state.write().await;
    if let Some(net_state) = network_state.as_ref()
        && net_state.is_endpoint_running
    {
        log::info!("network already running");
        return Ok(ApiResponse::success(SimpleResponse {
            message: "Tiles Network already running".to_string(),
        }));
    }

    let user = get_current_user(&db_conn).map_err(|e| AppError::NotFound(e.to_string()))?;
    let endpoint = create_endpoint(&user)
        .await
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    let (api_resp_sendx, mut api_resp_recvx) = mpsc::channel::<NetworkApiEvent>(10);

    let remote_inference = Arc::new(RemoteInference::new());
    let handle = tokio::spawn(core_network::start_network(
        user,
        endpoint.clone(),
        api_resp_sendx.clone(),
        Arc::clone(&remote_inference),
    ));

    // waiting for the confrimation from the above process that network has
    // been started
    match tokio::time::timeout(
        Duration::from_secs(API_TIMEOUT as u64),
        api_resp_recvx.recv(),
    )
    .await
    {
        Ok(Some(NetworkApiEvent::NetworkStarted((gossip, main_network_sender, mem_store)))) => {
            *network_state = Some(NetworkState {
                is_endpoint_running: true,
                main_network_sender,
                endpoint: endpoint.clone(),
                gossip,
                blob_mem_store: mem_store,
                remote_inference: remote_inference.clone(),
            });

            Ok(ApiResponse::success(SimpleResponse {
                message: "Started Tiles Network successfully".to_string(),
            }))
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

/// Stops the tiles network that is running in background
#[debug_handler]
async fn stop_network(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let mut network_state = state.network_state.write().await;

    if let Some(net_state) = network_state.as_mut()
        && net_state.is_endpoint_running
    {
        let _ = net_state
            .main_network_sender
            .send(NetworkApiEvent::StopNetwork)
            .await;
        net_state.is_endpoint_running = false;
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
        // if is_connect_to_remote_inference(net_state).await {
        //     return Err(AppError::AlreadyExists(
        //         "Already connected to a peer, please disconnect and reconnect".to_string(),
        //     ));
        // }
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
        let token = params.token.clone();
        // create a channel for streaming response
        let (tx, rx) = mpsc::channel::<Event>(10);
        let disconnect_token_clone = disconnect_token.clone();
        let inference = Arc::clone(&net_state.remote_inference);
        *token_guard = Some(disconnect_token.clone());
        drop(token_guard);
        // start a task, and start connect
        tokio::spawn(async move {
            let _res = connect(token, endpoint, disconnect_token_clone, tx).await;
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
) -> Result<impl IntoResponse, AppError> {
    if !is_network_up(state.clone()).await {
        return Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ));
    }

    // Checking if inference server is running
    ping_server().await?;

    share_remote_inference_ready(state).await
}

async fn share_remote_inference_ready(state: Arc<AppState>) -> Result<impl IntoResponse, AppError> {
    let (endpoint, inference) = {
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
        )
    };

    match tokio::time::timeout(Duration::from_secs(API_TIMEOUT as u64), endpoint.online()).await {
        Ok(_) => (),
        Err(err) => {
            log::error!(
                "Error due to timeout waiting for endpoint to be online, reason {:?}",
                err
            );
            return Err(AppError::RequestTimeout);
        }
    };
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
        let mut token_guard = net_state
            .remote_inference
            .host_disconnect_token
            .lock()
            .await;
        if let Some(_token) = token_guard.as_ref() {
            return Err(AppError::AlreadyExists(
                "Remote inference is already shared".to_string(),
            ));
        }

        endpoint.set_alpns(get_full_alpns());
        let disconnect_token = CancellationToken::new();
        let ticket = create_endpoint_ticket(endpoint);
        *token_guard = Some(disconnect_token);
        let mut ticket_guard = net_state.remote_inference.ticket.lock().await;
        *ticket_guard = Some(ticket.clone());
        Ok(ApiResponse::success(SimpleResponse { message: ticket }))
    } else {
        Err(AppError::ServiceUnavailable(
            "Network not up, please start network".to_string(),
        ))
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
        let mut ticket_guard = net_state.remote_inference.ticket.lock().await;
        if let Some(host_token) = token_guard.take() {
            host_token.cancel();
        }
        *ticket_guard = None;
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
        let ticket_guard = net_state.remote_inference.ticket.lock().await;

        Ok(ApiResponse::success(RemoteStatus {
            running: is_running,
            ticket: ticket_guard.as_deref().map(|s| s.to_string()),
        }))
    } else {
        Err(AppError::CannotProcess(
            "Failed to fetch the network state".to_string(),
        ))
    }
}

fn get_did_from_device_handle(handle: String, common_db_conn: &Connection) -> Result<String> {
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

/////////////  CLI command functions

pub async fn start_network_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/start-network"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;
    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<SimpleResponse>>().await?;
        println!("{}", resp_struct.data.message);
    } else {
        eprintln!(
            "Failed to start the tiles network  {}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }

    Ok(())
}

pub async fn stop_network_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/stop-network"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;

    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<SimpleResponse>>().await?;
        println!("{}", resp_struct.data.message);
    } else {
        eprintln!(
            "Stopping Tiles network failed due to {:?}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }

    Ok(())
}

pub async fn fetch_network_status_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/status"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;

    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<NetworkStatusResponse>>().await?;
        println!("Network Running: {}", resp_struct.data.is_network_running)
    } else {
        eprintln!(
            "Failed to get the network status due to {:?}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }
    Ok(())
}

pub async fn sync_with_peer_cli(handle: String) -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/sync-with-device"))
        .body(json!(SyncParams { handle }).to_string())
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;
    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<SimpleResponse>>().await?;
        println!("{}", resp_struct.data.message);
    } else {
        eprintln!(
            "Failed to process the sync due to {}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }
    Ok(())
}

/// Connect through the daemon and keep its event stream open until the REPL exits.
pub async fn connect_remote_inference_cli(token: &str) -> Result<tokio::task::JoinHandle<()>> {
    let response = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/inference/connect"))
        .json(&ConnectRemoteInferenceParams {
            token: token.to_owned(),
        })
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "Remote inference connection failed ({status}): {body}"
        ));
    }

    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
    let task = tokio::spawn(async move {
        let mut response = response;
        let mut pending = String::new();
        let mut ready_tx = Some(ready_tx);

        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    pending.push_str(&String::from_utf8_lossy(&chunk));
                    for (name, data) in take_events(&mut pending) {
                        match name.as_str() {
                            "connected" => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                            }
                            "error" => {
                                let reason =
                                    data["reason"].as_str().unwrap_or("Remote inference failed");
                                let detail = data["detail"].as_str().unwrap_or_default();
                                let message = if detail.is_empty() {
                                    reason.to_owned()
                                } else {
                                    format!("{reason}: {detail}")
                                };
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(anyhow!(message)));
                                    return;
                                } else {
                                    eprintln!("Remote inference: {message}");
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok(None) => {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(anyhow!(
                            "The daemon closed remote inference before connecting"
                        )));
                    }
                    return;
                }
                Err(err) => {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(err.into()));
                    } else {
                        eprintln!("Remote inference event stream failed: {err}");
                    }
                    return;
                }
            }
        }
    });

    ready_rx
        .await
        .context("Remote inference event task stopped before connecting")??;
    Ok(task)
}

pub async fn share_remote_inference_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/inference/share"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;
    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<SimpleResponse>>().await?;
        println!(
            "\nUse `tiles run --remote {}` on the other peer",
            resp_struct.data.message
        );
    } else {
        eprintln!(
            "Failed to share remote inference {}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }
    Ok(())
}

pub async fn unshare_remote_inference_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .post(daemon_url("/v1/tilekit/net/inference/unshare"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;
    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<SimpleResponse>>().await?;
        println!("{}", resp_struct.data.message);
    } else {
        eprintln!(
            "Failed to share remote inference {}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }
    Ok(())
}
pub async fn get_remote_inference_status_cli() -> Result<()> {
    let res = daemon_client()
        .await?
        .get(daemon_url("/v1/tilekit/net/inference/status"))
        .header("content-type", "application/json")
        .send()
        .await
        .context("Could not reach the Tiles daemon")?;
    if res.status().is_success() {
        let resp_struct = res.json::<ApiResponse<RemoteStatus>>().await?;
        println!(
            "running: {}\nTicket: {}",
            resp_struct.data.running,
            resp_struct.data.ticket.unwrap_or_default()
        );
    } else {
        eprintln!(
            "Failed to share remote inference {}",
            res.text()
                .await
                .unwrap_or_else(|_| "Couldn't read the body".to_string())
        )
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::account::local::{create_dummy_user, tests::setup_db_conn_v2};
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use reqwest::StatusCode;
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_starting_network() {
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));
        let shared_state = Arc::new(AppState::for_tests());
        let res = do_start_network(shared_state.clone(), db_conn.common)
            .await
            .unwrap();
        let res_into = res.into_response();
        assert_eq!(res_into.status(), StatusCode::OK);
        let body_bytes = res_into.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("Started Tiles Network successfully"));
        assert!(
            shared_state
                .network_state
                .read()
                .await
                .clone()
                .unwrap()
                .is_endpoint_running
        )
    }

    #[tokio::test]
    async fn test_stopping_network() {
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));
        let shared_state = Arc::new(AppState::for_tests());
        let res = do_start_network(shared_state.clone(), db_conn.common)
            .await
            .unwrap();
        let res_into = res.into_response();
        assert_eq!(res_into.status(), StatusCode::OK);
        let body_bytes = res_into.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("Started Tiles Network successfully"));
        assert!(
            shared_state
                .network_state
                .read()
                .await
                .clone()
                .unwrap()
                .is_endpoint_running
        );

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
        assert!(
            !shared_state
                .network_state
                .read()
                .await
                .clone()
                .unwrap()
                .is_endpoint_running
        );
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
        let db_conn = setup_db_conn_v2();
        let _user = create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));
        let shared_state = Arc::new(AppState::for_tests());
        let res = do_start_network(shared_state.clone(), db_conn.common)
            .await
            .unwrap();
        let res_into = res.into_response();
        assert_eq!(res_into.status(), StatusCode::OK);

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
        let db_conn = setup_db_conn_v2();
        create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));
        let state = Arc::new(AppState::for_tests());
        do_start_network(state.clone(), db_conn.common)
            .await
            .unwrap();
        let app = network_router().with_state(state.clone());

        let share = share_remote_inference_ready(state.clone())
            .await
            .unwrap()
            .into_response();
        assert_eq!(share.status(), StatusCode::OK);
        let body = share.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = body["data"]["message"].as_str().unwrap();
        ticket
            .parse::<iroh_tickets::endpoint::EndpointTicket>()
            .unwrap();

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
        assert_eq!(body["data"]["ticket"], ticket);

        let duplicate = share_remote_inference_ready(state.clone()).await;
        assert!(matches!(duplicate, Err(AppError::AlreadyExists(_))));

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

        let share_after_stop = share_remote_inference_ready(state).await;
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
                    .body(Body::from(r#"{"token":"invalid"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn test_connect_remote_inference_reports_connected() {
        let host_db = setup_db_conn_v2();
        create_dummy_user(&host_db.common, Some("did:key:host".to_owned()));
        let host_state = Arc::new(AppState::for_tests());
        do_start_network(host_state.clone(), host_db.common)
            .await
            .unwrap();
        let share = share_remote_inference_ready(host_state.clone())
            .await
            .unwrap()
            .into_response();
        let body = share.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ticket = body["data"]["message"].as_str().unwrap();

        let client_db = setup_db_conn_v2();
        create_dummy_user(&client_db.common, Some("did:key:client".to_owned()));
        let client_state = Arc::new(AppState::for_tests());
        do_start_network(client_state.clone(), client_db.common)
            .await
            .unwrap();

        let response = network_router()
            .with_state(client_state.clone())
            .oneshot(
                Request::post("/v1/tilekit/net/inference/connect")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "token": ticket }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut body = response.into_body();
        let frame = tokio::time::timeout(Duration::from_secs(10), body.frame())
            .await
            .expect("timed out waiting for connect event")
            .expect("connect event stream ended")
            .expect("failed to read connect event");
        let event = std::str::from_utf8(frame.data_ref().unwrap()).unwrap();
        assert!(
            event.contains("event: connected"),
            "unexpected event: {event}"
        );
        drop(body);

        stop_network(State(client_state)).await.unwrap();
        stop_network(State(host_state)).await.unwrap();
    }
}
