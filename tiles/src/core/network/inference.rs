//! Module for handling networking for remote inference

use anyhow::Result;
use axum::response::sse::Event;
use futures_util::TryFutureExt;
use iroh::{
    Endpoint, EndpointId, PublicKey,
    endpoint::{Connection, ConnectionError, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};

use log::info;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy},
    net::{
        TcpListener, TcpStream,
        tcp::{ReadHalf, WriteHalf},
    },
    sync::{Mutex, mpsc::Sender},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    core::{
        account::{get_did_from_public_key, get_public_key_from_did},
        storage::db::{DBTYPE, call_error, get_async_db_conn},
    },
    daemon::{
        atproto::event,
        net::{ConnectRemoteInferenceParams, get_did_from_device_handle},
    },
    utils::config::{PY_PORT, REMOTE_BOUND_PORT},
};

pub const ALPN: &[u8] = b"remote-inference/v2";

#[derive(Debug)]
pub struct RemoteInference {
    pub host_disconnect_token: Mutex<Option<CancellationToken>>,
    pub client_disconnect_token: Mutex<Option<CancellationToken>>,
}

impl RemoteInference {
    pub fn new() -> Self {
        Self {
            host_disconnect_token: Mutex::new(None),
            client_disconnect_token: Mutex::new(None),
        }
    }
}

impl Default for RemoteInference {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolHandler for RemoteInference {
    async fn on_accepting(
        &self,
        accepting: iroh::endpoint::Accepting,
    ) -> std::result::Result<Connection, AcceptError> {
        log::info!("Inference ALPN dispatched");
        let connection = match accepting.await {
            Ok(connection) => connection,
            Err(err) => {
                log::error!("Inference accepting failed: {err:?}");
                return Err(err.into());
            }
        };

        log::info!("Inference connection accepted");
        Ok(connection)
    }
    async fn accept(&self, connection: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        let endpoint_id = connection.remote_id();
        info!("Accepted connection from endpoint {:?}", endpoint_id);

        let mut workers = JoinSet::new();

        let host_disconnect_token =
            if let Some(disconnect_token) = self.host_disconnect_token.lock().await.as_ref() {
                disconnect_token.clone()
            } else {
                //TODO: Can change the error
                return Err(Into::into(ConnectionError::LocallyClosed));
            };

        let result: Result<(), AcceptError> = loop {
            tokio::select! {
                _  = host_disconnect_token.cancelled() => {
                    break Ok(());
                }
                result = connection.accept_bi() => {
                    match result {
                        Ok((send, recv)) => {
                            workers.spawn(share(send, recv));
                        }
                        Err(ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed) => {
                            let conn_did = get_did_from_public_key(endpoint_id.as_bytes());
                            info!("Connection closed with the endpoint {:?}", conn_did);
                            break Ok(());
                        }
                        Err(err) => break Err(err.into()),
                    }
                }
                joined = workers.join_next(), if !workers.is_empty() => {
                    match joined {
                        Some(Ok(Ok(()))) => {}
                        Some(Ok(Err(err))) => log::error!("Remote inference stream worker failed: {err:#}"),
                        Some(Err(err)) => log::error!("Remote inference stream worker stopped: {err}"),
                        None => {}
                    }
                }
            }
        };
        workers.shutdown().await;
        result
    }
}

async fn share(mut iroh_send: SendStream, mut iroh_recv: RecvStream) -> Result<()> {
    let addr = format!("127.0.0.1:{}", PY_PORT);
    let mut local_tcp = match TcpStream::connect(addr).await {
        Ok(stream) => stream,
        Err(err) => {
            // reset stream, so err can be received by client
            let _ = iroh_send.reset(0_u32.into());
            return Err(err.into());
        }
    };

    let (mut local_read, mut local_write) = local_tcp.split();
    let conn_id = Uuid::now_v7().to_string();
    let local_to_remote = send_response_to_peer(&mut local_read, &mut iroh_send, &conn_id);
    let remote_to_local = accept_request_from_peer(&mut local_write, &mut iroh_recv, &conn_id);

    tokio::pin!(local_to_remote, remote_to_local);
    tokio::select! {
        biased;

        response = &mut remote_to_local => {
            response?;
            local_to_remote.await?;
        }
        request = &mut local_to_remote => {
            request?;
        }
    }
    Ok(())
}

/// Connects to the endpoint represented by the token, then send and receive bytes from the remote inference server.
pub async fn connect(
    conn_params: ConnectRemoteInferenceParams,
    endpoint: Endpoint,
    disconnect_token: CancellationToken,
    event_sender: Sender<Event>,
) -> Result<()> {
    // TODO: Will add support for UCAN tokens token in nxt phase

    // we need one endpointID (host DID)
    // - either get from conn_params.handle or issuer of token

    // get_endpoint_id -> try to get from handles. If not
    // then try to decode the token and the issuer from it.
    //
    // We also need invocation token
    // - I think once we add the token, we can use same function of creating
    // invocationt token.
    //
    //
    // if handle not None, try fetching DID, else error invalid handle
    // connect expect either or handle or token to be present at a time, not both
    // if token not None. parse it to delegationToken, add_token, return issuer for endpointId
    //
    //

    // let ticket: EndpointTicket = match token.parse() {
    //     Ok(endpoint_ticket) => endpoint_ticket,
    //     Err(err) => {
    //         handle_inference_error(
    //             &event_sender,
    //             "Failed to parse the ticket",
    //             &err.to_string(),
    //         )
    //         .await;
    //         anyhow::bail!(err);
    //     }
    // };

    let common_db = get_async_db_conn(&DBTYPE::COMMON)?;
    let endpoint_id = process_connect_params(conn_params, common_db.clone())
        .or_else(|err| async {
            handle_inference_error(
                &event_sender,
                "Failed to process connect params",
                &err.to_string(),
            )
            .await;
            Err(err)
        })
        .await?;

    let addr = format!("127.0.0.1:{}", REMOTE_BOUND_PORT);

    // Open a TCP connection locally
    let local_tcp_listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            handle_inference_error(
                &event_sender,
                "Failed to bind at TCP port",
                &err.to_string(),
            )
            .await;
            anyhow::bail!(err);
        }
    };

    // Establish connection with peer
    let connection = match endpoint.connect(endpoint_id, ALPN).await {
        Ok(conn) => {
            for path in conn.paths().iter() {
                log::info!(
                    "inference path: relay={}, direct={}",
                    path.is_relay(),
                    path.is_ip()
                );
            }
            conn
        }
        Err(err) => {
            let err_reason = format!(
                "Failed to establish a connection with the peer {}",
                endpoint_id
            );
            handle_inference_error(&event_sender, &err_reason, &err.to_string()).await;
            anyhow::bail!(err);
        }
    };

    event_sender.send(event("connected", json!(""))).await?;

    info!("Connected to remote inference");

    loop {
        tokio::select! {
            err = connection.closed() => {
                    disconnect_token.cancel();
                    handle_inference_error(
                        &event_sender,
                        "Peer disconnected",
                        &err.to_string(),
                        )
                        .await;
                        anyhow::bail!(err);
            }
            _ = disconnect_token.cancelled() => break,
            // For every TCP request, we open a quic bi-directional stream
            accept_tcp_result = local_tcp_listener.accept() => {
                let conn_id =  Uuid::now_v7().to_string();
                info!("TCP request with id {}", conn_id);
                let (local_tcp, _) = match accept_tcp_result {
                    Ok((stream, socket)) => (stream, socket),
                    Err(err) => {
                        handle_inference_error(
                            &event_sender,
                            "Error on accepting a new TCP connection (client)",
                            &err.to_string(),
                        )
                        .await;
                        anyhow::bail!(err);
                    }
                };
                let conn = connection.clone();
                let event_senderx = event_sender.clone();
                let disconnect_token_clone = disconnect_token.clone();
                let conn_id_clone = conn_id.clone();
                tokio::spawn(disconnect_token_clone.run_until_cancelled_owned(process_tcp_requests(conn, event_senderx, local_tcp, conn_id_clone)));
                continue;

            }
        };
    }
    event_sender
        .send(event("DONE", json!("")))
        .await
        .map_err(Into::into)
}

async fn process_tcp_requests(
    conn: Connection,
    event_sender: Sender<Event>,
    local_tcp: TcpStream,
    session_id: String,
) -> Result<((), ())> {
    let mut local_tcp = local_tcp;
    let (mut iroh_send, mut iroh_recv) = match conn.open_bi().await {
        Ok((send, recv)) => (send, recv),
        Err(err) => {
            handle_inference_error(
                &event_sender,
                "Failed to initiate a bi-directional stream",
                &err.to_string(),
            )
            .await;
            anyhow::bail!(err);
        }
    };
    info!("TCP session {session_id}: QUIC stream opened");
    let (mut local_read, mut local_write) = local_tcp.split();
    let local_to_remote =
        send_local_request(&mut local_read, &mut iroh_send, &event_sender, &session_id);
    let remote_to_local =
        accept_remote_response(&mut local_write, &mut iroh_recv, &event_sender, &session_id);

    tokio::pin!(local_to_remote, remote_to_local);
    tokio::select! {
        biased;

        response = &mut remote_to_local => {
            response?;
            Ok(((), ()))
        }
        request = &mut local_to_remote => {
            request?;
            remote_to_local.await?;
            Ok(((), ()))
        }
    }
}

async fn send_local_request(
    local_read: &mut ReadHalf<'_>,
    iroh_send: &mut SendStream,
    event_sender: &Sender<Event>,
    session_id: &str,
) -> std::result::Result<(), anyhow::Error> {
    info!("TCP session {session_id}: forwarding local request started");
    let mut buffer = [0_u8; 8192];
    let mut bytes_forwarded = 0_u64;
    loop {
        let bytes_read = match local_read.read(&mut buffer).await {
            Ok(0) => break,
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                log::error!("TCP session {session_id}: local TCP read failed: {err}");
                handle_inference_error(
                    event_sender,
                    "Failed reading local request",
                    &err.to_string(),
                )
                .await;
                return Err(err.into());
            }
        };

        if let Err(err) = iroh_send.write_all(&buffer[..bytes_read]).await {
            log::error!("TCP session {session_id}: QUIC request write failed: {err}");
            handle_inference_error(
                event_sender,
                "Failed writing local request to peer",
                &err.to_string(),
            )
            .await;
            return Err(err.into());
        }
        bytes_forwarded += bytes_read as u64;
    }
    info!("TCP session {session_id}: local request reached EOF after {bytes_forwarded} bytes");

    // TODO:  shoule we do this?, does this disconnect smthng?
    if let Err(err) = iroh_send.finish() {
        handle_inference_error(
            event_sender,
            "Failed closing the conn after sending",
            &err.to_string(),
        )
        .await;
        return Err(err.into());
    }
    info!("TCP session {session_id}: QUIC request send stream finished");
    Result::<()>::Ok(())
}

async fn send_response_to_peer(
    local_read: &mut ReadHalf<'_>,
    iroh_send: &mut SendStream,
    session_id: &str,
) -> Result<()> {
    info!("TCP session {session_id}: forwarding local request started");
    let mut buffer = [0_u8; 8192];
    let mut bytes_forwarded = 0_u64;
    loop {
        let bytes_read = match local_read.read(&mut buffer).await {
            Ok(0) => break,
            Ok(bytes_read) => bytes_read,
            Err(err) => {
                log::error!("TCP session {session_id}: local TCP read failed: {err}");
                return Err(err.into());
            }
        };

        if let Err(err) = iroh_send.write_all(&buffer[..bytes_read]).await {
            log::error!("TCP session {session_id}: QUIC request write failed: {err}");

            return Err(err.into());
        }
        bytes_forwarded += bytes_read as u64;
    }
    info!("TCP session {session_id}: local request reached EOF after {bytes_forwarded} bytes");

    if let Err(err) = iroh_send.finish() {
        log::error!("Iroh send finish error due to {:?}", err);
        return Err(err.into());
    }
    info!("TCP session {session_id}: QUIC request send stream finished");

    Result::<()>::Ok(())
}
async fn accept_remote_response(
    local_write: &mut WriteHalf<'_>,
    iroh_recv: &mut RecvStream,
    event_sender: &Sender<Event>,
    session_id: &str,
) -> std::result::Result<(), anyhow::Error> {
    info!("TCP session {session_id}: forwarding peer response started");
    match copy(iroh_recv, local_write).await {
        Ok(bytes) => {
            info!("TCP session {session_id}: peer response reached EOF after {bytes} bytes")
        }
        Err(err) => {
            log::error!("TCP session {session_id}: peer response copy failed: {err}");
            handle_inference_error(
                event_sender,
                "Failed forwarding peer response to local",
                &err.to_string(),
            )
            .await;
            return Err(err.into());
        }
    }

    if let Err(err) = local_write.shutdown().await {
        handle_inference_error(
            event_sender,
            "Failed closing local TCP writer",
            &err.to_string(),
        )
        .await;
        return Err(err.into());
    }
    info!("TCP session {session_id}: local response write half shut down");

    Result::<()>::Ok(())
}

async fn accept_request_from_peer(
    local_write: &mut WriteHalf<'_>,
    iroh_recv: &mut RecvStream,
    session_id: &str,
) -> Result<()> {
    info!("TCP session {session_id}: forwarding peer response started");
    match copy(iroh_recv, local_write).await {
        Ok(bytes) => {
            info!("TCP session {session_id}: peer response reached EOF after {bytes} bytes")
        }
        Err(err) => {
            log::error!("TCP session {session_id}: peer response copy failed: {err}");

            return Err(err.into());
        }
    }

    if let Err(err) = local_write.shutdown().await {
        log::error!("shutting down local writer failed due to {:?}", err);
        return Err(err.into());
    }
    info!("TCP session {session_id}: local response write half shut down");

    Result::<()>::Ok(())
}

async fn handle_inference_error(event_sender: &Sender<Event>, err_reason: &str, err_detail: &str) {
    let data = json!(
        {
            "reason": err_reason,
            "detail": err_detail
        }
    );
    log::error!("{}", data);
    let _ = event_sender.send(event("error", data)).await;
}

async fn process_connect_params(
    conn_params: ConnectRemoteInferenceParams,
    db_conn: tokio_rusqlite::Connection,
) -> Result<EndpointId> {
    // if handle not None, try fetching DID, else error invalid handle
    // connect expect either or handle or token to be present at a time, not both
    // if token not None. parse it to delegationToken, add_token, return issuer for endpointId. NEXT PHASE
    let did = if let Some(handle) = conn_params.handle {
        db_conn
            .call(|conn| get_did_from_device_handle(handle, conn))
            .await
            .map_err(call_error)?
    } else {
        panic!("Expected handle")
    };
    let issuer_pub_key = get_public_key_from_did(&did)?;

    let issuer_endpoint_id = PublicKey::from_bytes(&issuer_pub_key)?;
    Ok(issuer_endpoint_id)
}

pub fn parse_remote_ticket() {
    
}
