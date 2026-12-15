//! Module for handling networking for remote inference

use std::{future::Future, time::Duration};

use anyhow::{Result, bail};
use axum::response::sse::Event;
use dialog_ucan::time::TimeRange;
use futures_util::TryFutureExt;
use iroh::{
    Endpoint, PublicKey,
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
    time::sleep,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    core::{
        account::{
            authz::{
                capability::{Capability, RemoteInferenceCaps, RemoteInferenceCapsCommand},
                token::{
                    
                    Token, add_token, create_invocation_token, fetch_current_device_linked_token,
                    parse_invocation_token, verify_invocation,
                    
                },
            },
            get_did_from_public_key, get_public_key_from_did,
            local::get_current_user,
        },
        storage::db::{DBTYPE, call_error, get_async_db_conn, get_db_conn},
    },
    daemon::{
        atproto::event,
        net::{API_TIMEOUT, ConnectRemoteInferenceParams, get_did_from_device_handle},
    },
    utils::{
        config::{PY_PORT, REMOTE_BOUND_PORT},
        get_seconds_from_timerange,
    },
};

pub const ALPN: &[u8] = b"remote-inference/v2";

const MAX_REQUEST_LIMIT: usize = 1024;
const AUTH_ACCEPTED: u8 = 1;
const AUTH_REJECTED: u8 = 0;
const INFERENCE_CONNECTION_TIME_EXPIRED: u8 = 2;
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
        let peer_endpoint_id = connection.remote_id();
        info!("Accepted connection from endpoint {:?}", peer_endpoint_id);

        let res = match tokio::time::timeout(
            Duration::from_secs(API_TIMEOUT.into()),
            authorize_connection(connection.clone(), &peer_endpoint_id),
        )
        .await
        {
            Err(_err) => {
                log::error!("Authorization process timedout");
                Err(ConnectionError::TimedOut.into())
            }
            Ok(res) => res,
        };
        let time_range = res?;

        // TODO: how to fix these error conversions
        info!("timerange {:?}", time_range);
        let timeout_sec = get_seconds_from_timerange(time_range).map_err(|err| {
            log::error!("Failed to parse seconds {:?}", err);
            ConnectionError::LocallyClosed
        })?;

        info!(
            "Adding a timeout of {} for the remote inference connection",
            timeout_sec
        );

        let timeout = sleep(Duration::from_secs(timeout_sec));
        tokio::pin!(timeout);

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
                _ = &mut timeout => {
                    info!("Connection timeout expiry, cancelling the connection");
                    connection.close(INFERENCE_CONNECTION_TIME_EXPIRED.into(), b"Inference connection time expired");
                    break Ok(());
                }
                _  = host_disconnect_token.cancelled() => {
                    break Ok(());
                }
                result = connection.accept_bi() => {
                    match result {
                        Ok((send, recv)) => {
                            workers.spawn(share(send, recv));
                        }
                        Err(ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed) => {
                            let conn_did = get_did_from_public_key(peer_endpoint_id.as_bytes());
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

async fn authorize_connection(
    connection: Connection,
    peer_endpoint_id: &PublicKey,
) -> Result<TimeRange, AcceptError> {
    let (mut send, mut recv) = connection.accept_bi().await?;
    let request = recv
        .read_to_end(MAX_REQUEST_LIMIT)
        .await
        .map_err(|_err| ConnectionError::LocallyClosed)?;

    let token = String::from_utf8_lossy(&request).to_string();

    println!("invocation token {:?}", token);
    // validate request
    match verify_invocation_token_for_consume(&token, peer_endpoint_id.to_owned()).await {
        Ok(res) => {
            let accepted_byte = [AUTH_ACCEPTED; 1];
            send.write_all(&accepted_byte)
                .await
                .map_err(|_err| ConnectionError::LocallyClosed)?;

            send.finish()?;
            Ok(res)
        }
        Err(err) => {
            let err_str = format!("Authorization denied due to {err}");
            log::error!("{}", err_str);
            connection.close(AUTH_REJECTED.into(), err_str.as_bytes());
            Err(ConnectionError::LocallyClosed.into())
        }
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
    let common_db = report_connect_error(
        get_async_db_conn(&DBTYPE::COMMON),
        &event_sender,
        "Failed to open the common database",
    )
    .await?;

    let process_params_result = async {
        let token = process_connect_params(conn_params, common_db.clone()).await?;

        let subject_did = token.get_subject_did()?;
        let issuer_pub_key = get_public_key_from_did(&subject_did)?;
        let endpoint_id = PublicKey::from_bytes(&issuer_pub_key)?;
        Ok::<_, anyhow::Error>((endpoint_id, token))
    }
    .await;

    let (endpoint_id, token) = report_connect_error(
        process_params_result,
        &event_sender,
        "Failed to process the connect params",
    )
    .await?;

    let invocation_token = get_invocation_token(token, common_db.clone())
        .or_else(|err| async {
            handle_inference_error(
                &event_sender,
                "Failed to generate an authorization token",
                &err.to_string(),
            )
            .await;
            Err(err)
        })
        .await?;

    let token_bytes = invocation_token.as_bytes();
    info!("Connecting to peer..");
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
    info!("Authorizing with the peer");
    match wait_for_authorization(
        request_auth_to_host(connection.clone(), token_bytes),
        &disconnect_token,
        Duration::from_secs(API_TIMEOUT.into()),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(err) => {
            handle_inference_error(&event_sender, "Authorization failed", &err.to_string()).await;
            return Err(err);
        }
    }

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

async fn report_connect_error<T>(
    result: Result<T>,
    event_sender: &Sender<Event>,
    reason: &str,
) -> Result<T> {
    if let Err(err) = &result {
        handle_inference_error(event_sender, reason, &err.to_string()).await;
    }
    result
}

/// Returns the EndpointId and the corresponding DID of it
async fn process_connect_params(
    conn_params: ConnectRemoteInferenceParams,
    db_conn: tokio_rusqlite::Connection,
) -> Result<Token> {
    // try to parse it as a ucan token, if parse, add_token, then return DID
    
    if let Ok(token) = Token::parse_ucan_delegation(&conn_params.connect_param) {
        let nickname = token.nickname.as_deref();
        add_token(&conn_params.connect_param, db_conn.clone(), nickname).await
        
    } else {
        let did = db_conn
            .call(|conn| get_did_from_device_handle(conn_params.connect_param, conn))
            .await
            .map_err(call_error)?;

        let did_owned = did.to_string();
        db_conn
            .call(move |conn| fetch_current_device_linked_token(conn, &did_owned))
            .await
            .map_err(call_error)
    }
}

async fn get_invocation_token(token: Token, db_conn: tokio_rusqlite::Connection) -> Result<String> {
    create_invocation_token(
        token,
        db_conn,
        Capability::RemoteInference(RemoteInferenceCaps {
            command: RemoteInferenceCapsCommand::Use,
        }),
    )
    .await
}

async fn verify_invocation_token_for_consume(
    auth_token: &str,
    peer_id: PublicKey,
) -> Result<TimeRange> {
    let conn = get_db_conn(&DBTYPE::COMMON)?;
    verify_invocation_token_for_consume_with_conn(auth_token, peer_id, conn).await
}

async fn verify_invocation_token_for_consume_with_conn(
    auth_token: &str,
    peer_id: PublicKey,
    conn: tokio_rusqlite::rusqlite::Connection,
) -> Result<TimeRange> {
    let invocation = parse_invocation_token(auth_token)?;
    if invocation.command().segments().join("/") != RemoteInferenceCapsCommand::Use.to_string() {
        bail!("Invocation command requested is not valid")
    }
    let user = get_current_user(&conn)?;
    let peer_did = get_did_from_public_key(peer_id.as_bytes())?;
    if invocation.issuer().as_str() != peer_did || invocation.subject().as_str() != user.user_id {
        bail!("Invocation issuer or subject is wrong");
    }
    verify_invocation(invocation, conn.into()).await
}

async fn request_auth_to_host(connection: Connection, token_bytes: &[u8]) -> Result<()> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(token_bytes).await?;
    send.finish()?;

    let mut status = [0u8; 1];
    match recv.read_exact(&mut status).await {
        Ok(()) if status[0] == AUTH_ACCEPTED => Ok(()),
        Ok(_) => bail!("Authorization failed due to invalid code"),
        // TODO: can differentiate w other error, once log how the invlaid error looks like
        Err(err) => {
            log::error!("{:?}", err);
            bail!("Invalid auth token")
        }
    }
}

async fn wait_for_authorization<F>(
    authorization: F,
    disconnect_token: &CancellationToken,
    timeout: Duration,
) -> Result<bool>
where
    F: Future<Output = Result<()>>,
{
    tokio::select! {
        biased;
        _ = disconnect_token.cancelled() => Ok(false),
        result = tokio::time::timeout(timeout, authorization) => {
            result.map_err(|_| anyhow::anyhow!("Authorization timed out"))??;
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::account::local::{create_dummy_user, tests::setup_db_conn_v2};
    use axum::response::{IntoResponse, Sse};
    use dialog_credentials::Ed25519Signer;
    use dialog_ucan::{
        Container, DelegationBuilder, DelegationChain, Invocation, InvocationBuilder,
        InvocationChain, Tag, subject::Subject,
    };
    use dialog_varsig::{AnySignature, Did, eddsa::Ed25519Signature};
    use http_body_util::BodyExt;
    use std::convert::Infallible;
    use std::str::FromStr;

    #[tokio::test]
    async fn authorization_wait_observes_cancel_and_timeout() {
        let token = CancellationToken::new();
        let cancel = token.clone();
        let (cancelled, ()) = tokio::join!(
            wait_for_authorization(std::future::pending(), &token, Duration::from_secs(1)),
            async move {
                tokio::task::yield_now().await;
                cancel.cancel();
            }
        );
        let cancelled = cancelled.unwrap();
        assert!(!cancelled);

        let token = CancellationToken::new();
        let timed_out =
            wait_for_authorization(std::future::pending(), &token, Duration::from_millis(10))
                .await
                .unwrap_err();
        assert!(timed_out.to_string().contains("Authorization timed out"));

        let authorized =
            wait_for_authorization(std::future::ready(Ok(())), &token, Duration::from_secs(1))
                .await
                .unwrap();
        assert!(authorized);
    }

    #[tokio::test]
    async fn connect_database_failure_sends_error_event() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let result: Result<()> = report_connect_error(
            Err(anyhow::anyhow!("database unavailable")),
            &sender,
            "Failed to open the common database",
        )
        .await;
        assert!(result.is_err());

        let event = receiver.recv().await.expect("missing error event");
        let response = Sse::new(tokio_stream::once(Ok::<_, Infallible>(event))).into_response();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("event: error"), "unexpected event: {body}");
        assert!(body.contains("Failed to open the common database"));
        assert!(body.contains("database unavailable"));
    }

    async fn invocation_fixture(
        delegation_command: Vec<String>,
        command: Vec<String>,
        wrong_subject: bool,
        store_proof: bool,
    ) -> Result<(String, PublicKey, tokio_rusqlite::rusqlite::Connection)> {
        let host_signer = Ed25519Signer::import(&[80; 32]).await?;
        let client_signer = Ed25519Signer::import(&[100; 32]).await?;
        let host_did = Did::from_str(&host_signer.ed25519_did().to_string())?;
        let client_did = Did::from_str(&client_signer.ed25519_did().to_string())?;

        let db = setup_db_conn_v2();
        create_dummy_user(&db.common, Some(host_did.to_string()));

        let delegation = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(host_signer)
            .audience(&client_did)
            .subject(Subject::Specific(host_did.clone()))
            .command(delegation_command)
            .try_build()
            .await?;
        let delegation_chain =
            DelegationChain::from_delegation_bytes(vec![delegation.encoded().to_vec()])?;
        if store_proof {
            
            let encoded =
                String::from_utf8(Container::from(&delegation_chain).encode(Tag::Base64)?)?;
            let token = Token::parse_ucan_delegation(&encoded)?;
            db.common.execute(
                "INSERT INTO tokens (id, did, token, cid, created_at, updated_at, type, aud_did, nickname, delegation_chain) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                
                tokio_rusqlite::rusqlite::params![
                    token.id,
                    token.did,
                    token.token,
                    token.cid,
                    token.created_at as f64,
                    token.updated_at as f64,
                    token.r#type,
                    token.aud_did,
                    token.nickname,
                    
                    token.delegation_chain,
                    
                ],
            )?;
        }

        let subject = if wrong_subject {
            &client_did
        } else {
            &host_did
        };
        let invocation = InvocationBuilder::<Ed25519Signature>::new()
            .issuer(client_signer)
            .audience(&host_did)
            .subject(subject)
            .command(command)
            .proofs(vec![delegation.to_cid()])
            .try_build()
            .await?;
        let invocation_any: Invocation<AnySignature> =
            serde_ipld_dagcbor::from_slice(&serde_ipld_dagcbor::to_vec(&invocation)?)?;
        let invocation_chain =
            InvocationChain::new(invocation_any, delegation_chain.export().collect());
        let encoded = String::from_utf8(Container::from(&invocation_chain).encode(Tag::Base64)?)?;
        let peer_id = PublicKey::from_bytes(&get_public_key_from_did(client_did.as_str())?)?;
        Ok((encoded, peer_id, db.common))
    }

    #[tokio::test]
    async fn verify_consume_invocation() -> Result<()> {
        let use_command = || vec!["remote_inference".to_owned(), "use".to_owned()];
        let inference_delegation = || vec!["remote_inference".to_owned()];
        let sync_pull = || vec!["sync".to_owned(), "pull".to_owned()];

        let (token, peer, db) =
            invocation_fixture(inference_delegation(), use_command(), false, true).await?;
        verify_invocation_token_for_consume_with_conn(&token, peer, db).await?;

        let (token, peer, db) =
            invocation_fixture(inference_delegation(), vec!["sync".to_owned()], false, true)
                .await?;
        assert!(
            verify_invocation_token_for_consume_with_conn(&token, peer, db)
                .await
                .is_err()
        );

        // A sync-only grant cannot be used for inference, even if the invocation
        // requests the inference command expected by the network protocol.
        let (token, peer, db) = invocation_fixture(sync_pull(), use_command(), false, true).await?;
        let err = verify_invocation_token_for_consume_with_conn(&token, peer, db)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "Claimed command '/remote_inference/use' is not authorized by command '/sync/pull"
            ),
            "{err}"
        );

        let (token, peer, db) = invocation_fixture(sync_pull(), sync_pull(), false, true).await?;
        let err = verify_invocation_token_for_consume_with_conn(&token, peer, db)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Invocation command requested is not valid")
        );

        let (token, _, db) =
            invocation_fixture(inference_delegation(), use_command(), false, true).await?;
        let host_peer = PublicKey::from_bytes(&get_public_key_from_did(
            &Ed25519Signer::import(&[80; 32])
                .await?
                .ed25519_did()
                .to_string(),
        )?)?;
        assert!(
            verify_invocation_token_for_consume_with_conn(&token, host_peer, db)
                .await
                .is_err()
        );

        let (token, peer, db) =
            invocation_fixture(inference_delegation(), use_command(), true, true).await?;
        assert!(
            verify_invocation_token_for_consume_with_conn(&token, peer, db)
                .await
                .is_err()
        );

        let (token, peer, db) =
            invocation_fixture(inference_delegation(), use_command(), false, false).await?;
        assert!(
            verify_invocation_token_for_consume_with_conn(&token, peer, db)
                .await
                .is_err()
        );

        Ok(())
    }
}
