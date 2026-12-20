//! APIs to deal with authorization tokens (UCAN)

use std::{collections::BTreeMap, sync::Arc};

use anyhow::Result;
use axum::{
    Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use axum_macros::debug_handler;
use dialog_ucan::time::timestamp::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    core::{
        account::{
            authz::{
                TokenCreateRequest,
                token::{
                    SameDidDelegation, TokenQueryOptions, TokenType, fetch_tokens, inspect_grant,
                },
            },
            local::{self, UserQueryOptions, fetch_users, get_current_user, update_user},
        },
        storage::db::get_db_conn,
    },
    daemon::{ApiJson, ApiResponse, AppError, AppState, SimpleResponse},
};

/// Request format for `/add-token`
/// - delegated_token: The delegated token string,
/// - issuer_nickname(Optional): Nickname, which can be used to identify the peer who delegated the token, easily
#[derive(Deserialize, Serialize)]
pub struct TokenAddRequest {
    delegated_token: String,
    issuer_nickname: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct RevokeParams {
    peer_did: String,
}

#[derive(Deserialize, Serialize)]
pub struct FetchTokenParams {
    cid: String,
}

#[derive(Deserialize, Serialize)]
pub struct UpdatePeerParams {
    pub user_did: String,
    pub username: Option<String>,
}

pub fn authz_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/authz/create-token", post(create_token))
        .route("/v1/tilekit/authz/add-token", post(add_token))
        .route("/v1/tilekit/authz/preview-token", post(preview_token))
        .route("/v1/tilekit/authz/token-info", post(fetch_token_info))
        .route(
            "/v1/tilekit/peers/list-linked-devices",
            post(fetch_linked_devices),
        )
        .route("/v1/tilekit/peers/compute", get(compute_peers))
        .route("/v1/tilekit/peers/revoke", post(revoke_peer))
        .route("/v1/tilekit/peers/update-peer", post(update_peer))
}

#[derive(Serialize)]
struct TokenPreview {
    did: String,
    access_type: &'static str,
    expires_at: u64,
}

async fn preview_token(
    State(state): State<Arc<AppState>>,
    ApiJson(request): ApiJson<TokenAddRequest>,
) -> Result<impl IntoResponse, AppError> {
    let invalid = || AppError::CannotProcess("Invalid pairing token".into());
    let grant = inspect_grant(&request.delegated_token)
        .await
        .map_err(|_| invalid())?;
    let db = state.async_db_conn.read().await.common.clone();
    let user = db
        .call(|conn| get_current_user(conn))
        .await
        .map_err(|_| AppError::NotFound("No active account".into()))?;
    let expires = grant.expiration().ok_or_else(invalid)?;
    if grant.audience().as_str() != user.user_id || expires <= Timestamp::now() {
        return Err(invalid());
    }
    let access_type = match grant.command().segments().as_slice() {
        [] => "trusted",
        [scope, action] if scope == "remote_inference" && action == "use" => "compute_only",
        _ => return Err(invalid()),
    };
    Ok(ApiResponse::success(TokenPreview {
        did: grant.issuer().to_string(),
        access_type,
        expires_at: expires.to_unix(),
    }))
}

#[derive(Serialize)]
struct ComputePeer {
    user_id: String,
    username: Option<String>,
    direction: &'static str,
    /// Unix seconds, including past expirations.
    expires_at: u64,
}

async fn compute_peers(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let db = state.async_db_conn.read().await.common.clone();
    let peers = list_compute_peers(&db)
        .await
        .map_err(|_| AppError::InternalServerError("Could not load compute devices".into()))?;
    Ok(ApiResponse::success(peers))
}

async fn list_compute_peers(db: &tokio_rusqlite::Connection) -> Result<Vec<ComputePeer>> {
    let (account, rows) = db
        .call(|conn| -> Result<_> {
            let account = get_current_user(conn)?.user_id;
            let mut stmt = conn.prepare(
                "SELECT t.token, u.user_id, u.username FROM tokens t
                 JOIN users u ON u.user_id = CASE WHEN t.did = ?1 THEN t.aud_did ELSE t.did END
                 WHERE t.type = 'peer' AND (t.did = ?1 OR t.aud_did = ?1)",
            )?;
            let rows = stmt
                .query_map([&account], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((account, rows))
        })
        .await
        .map_err(crate::core::storage::db::call_error)?;

    let mut peers = BTreeMap::new();
    for (token, user_id, username) in rows {
        // a bad row shouldn't hide other devices
        let Ok(grant) = inspect_grant(&token).await else {
            continue;
        };
        if grant.command().segments().as_slice() != ["remote_inference", "use"] {
            continue;
        }
        let issuer = grant.issuer().as_str();
        let audience = grant.audience().as_str();
        let direction = if issuer == account && audience == user_id {
            "outgoing"
        } else if audience == account && issuer == user_id {
            "incoming"
        } else {
            continue;
        };
        let Some(expiry) = grant.expiration() else {
            continue;
        };
        let expires_at = expiry.to_unix();
        // an older grant can outlive a more recent one
        let peer = peers
            .entry((user_id.clone(), direction))
            .or_insert(ComputePeer {
                user_id,
                username,
                direction,
                expires_at,
            });
        peer.expires_at = peer.expires_at.max(expires_at);
    }
    Ok(peers.into_values().collect())
}

#[debug_handler]
pub async fn create_token(
    State(state): State<Arc<AppState>>,
    ApiJson(create_token_req): ApiJson<TokenCreateRequest>,
) -> Result<impl IntoResponse, AppError> {
    let common_conn = {
        let db = state.async_db_conn.read().await;
        db.common.clone()
    };
    let token = crate::core::account::authz::token::create_token(create_token_req, common_conn)
        .await
        .map_err(|e| {
            if e.downcast_ref::<SameDidDelegation>().is_some() {
                AppError::BadRequest("Audience DID cannot be same as user DID".to_string())
            } else {
                AppError::CannotProcess(e.to_string())
            }
        })?;

    Ok(ApiResponse::success(token))
}

#[debug_handler]
pub async fn add_token(
    State(state): State<Arc<AppState>>,
    ApiJson(add_token_req): ApiJson<TokenAddRequest>,
) -> Result<impl IntoResponse, AppError> {
    let common_conn = {
        let db = state.async_db_conn.read().await;
        db.common.clone()
    };
    let token = crate::core::account::authz::token::add_token(
        &add_token_req.delegated_token,
        common_conn,
        add_token_req.issuer_nickname.as_deref(),
    )
    .await
    .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    Ok(ApiResponse::success(token))
}

#[debug_handler]
pub async fn fetch_token_info(
    ApiJson(params): ApiJson<FetchTokenParams>,
) -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let token = crate::core::account::local::fetch_token_by_cid(&params.cid, &common_db_conn)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    if let Some(token_struct) = token {
        Ok(ApiResponse::success(token_struct))
    } else {
        Err(AppError::NotFound("Token not found".to_owned()))
    }
}

#[debug_handler]
pub async fn fetch_linked_devices() -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    let user = get_current_user(&common_db_conn).map_err(|e| AppError::NotFound(e.to_string()))?;

    // fetch the auth tokens delegated to this device and which are linked.
    let tokens = fetch_tokens(
        &common_db_conn,
        TokenQueryOptions {
            aud_did: Some(user.user_id.clone()),
            token_type: Some(TokenType::Linked),
            ..Default::default()
        },
    )
    .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    if tokens.is_empty() {
        return Ok(ApiResponse::success(vec![]));
    }

    let peer_ids = tokens.into_iter().map(|t| t.did).collect::<Vec<String>>();

    let peers = fetch_users(
        &common_db_conn,
        UserQueryOptions {
            user_ids: Some(peer_ids),
            ..Default::default()
        },
    )
    .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    Ok(ApiResponse::success(peers))
}

#[debug_handler]
pub async fn fetch_all_delegated_tokens() -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    let user = get_current_user(&common_db_conn).map_err(|e| AppError::NotFound(e.to_string()))?;

    // fetch the auth tokens delegated to this device and which are linked.
    let tokens = fetch_tokens(
        &common_db_conn,
        TokenQueryOptions {
            issuer_did: Some(user.user_id.clone()),
            ..Default::default()
        },
    )
    .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    if tokens.is_empty() {
        return Ok(ApiResponse::success(vec![]));
    }

    Ok(ApiResponse::success(tokens))
}

#[debug_handler]
pub async fn revoke_peer(
    ApiJson(revoke_params): ApiJson<RevokeParams>,
) -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    let user = get_current_user(&common_db_conn).map_err(|e| AppError::NotFound(e.to_string()))?;
    if user.user_id == revoke_params.peer_did {
        return Err(AppError::BadRequest(
            "Peer to be revoked can be same as this device".to_string(),
        ));
    }
    local::revoke_peer(&revoke_params.peer_did, &common_db_conn)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    Ok(ApiResponse::success(SimpleResponse {
        message: "Successfully revoked".to_string(),
    }))
}

#[debug_handler]
pub async fn update_peer(
    ApiJson(update_params): ApiJson<UpdatePeerParams>,
) -> Result<impl IntoResponse, AppError> {
    let common_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    let user = update_peer_in_db(&common_db_conn, update_params)?;

    Ok(ApiResponse::success(user))
}

fn update_peer_in_db(
    common_db_conn: &tokio_rusqlite::rusqlite::Connection,
    update_params: UpdatePeerParams,
) -> Result<local::User, AppError> {
    let users = fetch_users(
        common_db_conn,
        UserQueryOptions {
            user_id: Some(update_params.user_did.clone()),
            ..Default::default()
        },
    )
    .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    if users.is_empty() {
        return Err(AppError::NotFound("Peer not found".to_string()));
    };

    update_user(common_db_conn, update_params).map_err(|e| AppError::CannotProcess(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::account::local::{save_peer_account_db, tests::setup_db_conn_v2};
    use crate::core::account::{authz::token::add_token, local::create_dummy_user};
    use dialog_credentials::Ed25519Signer;
    use dialog_ucan::{DelegationBuilder, subject::Subject};
    use dialog_varsig::{Did, eddsa::Ed25519Signature};
    use serde_json::json;
    use std::time::{Duration, SystemTime};

    async fn grant(
        signer: &Ed25519Signer,
        audience: &Did,
        command: &[&str],
        expires: Timestamp,
    ) -> String {
        let grant = DelegationBuilder::<Ed25519Signature>::new()
            .issuer(signer.clone())
            .audience(audience)
            .subject(Subject::Specific(
                signer.ed25519_did().to_string().parse().unwrap(),
            ))
            .command(command.iter().map(|s| s.to_string()).collect())
            .expiration(expires)
            .try_build()
            .await
            .unwrap();
        data_encoding::BASE64.encode(&serde_ipld_dagcbor::to_vec(&grant).unwrap())
    }

    #[tokio::test]
    async fn inventory_keeps_each_directions_longest_grant_without_credentials() {
        let me = Ed25519Signer::import(&[1; 32]).await.unwrap();
        let peer = Ed25519Signer::import(&[2; 32]).await.unwrap();
        let my_did: Did = me.ed25519_did().to_string().parse().unwrap();
        let peer_did: Did = peer.ed25519_did().to_string().parse().unwrap();
        let db = setup_db_conn_v2();
        create_dummy_user(&db.common, Some(my_did.to_string()));
        let db: tokio_rusqlite::Connection = db.common.into();
        let later = Timestamp::new(SystemTime::now() + Duration::from_secs(7200)).unwrap();
        let sooner = Timestamp::five_minutes_from_now();
        let compute = ["remote_inference", "use"];
        for token in [
            grant(&me, &peer_did, &compute, later).await,
            grant(&me, &peer_did, &compute, sooner).await,
            grant(&peer, &my_did, &compute, sooner).await,
            grant(&peer, &my_did, &["sync", "push"], later).await,
        ] {
            add_token(&token, db.clone(), Some("Studio")).await.unwrap();
        }
        let result = list_compute_peers(&db).await.unwrap();
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!([
                {"user_id":peer_did.to_string(),"username":"Studio","direction":"incoming","expires_at":sooner.to_unix()},
                {"user_id":peer_did.to_string(),"username":"Studio","direction":"outgoing","expires_at":later.to_unix()}
            ])
        );
        let expired = Timestamp::new(SystemTime::now() - Duration::from_secs(60)).unwrap();
        let past = grant(&me, &peer_did, &compute, expired).await;
        db.call(move |conn| -> Result<()> {
            conn.execute(
                "UPDATE tokens SET token = ?1 WHERE did = ?2",
                (&past, my_did.as_str()),
            )?;
            conn.execute(
                "UPDATE tokens SET token = 'bad' WHERE did = ?1",
                [peer_did.as_str()],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let result = list_compute_peers(&db).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].expires_at, expired.to_unix());
    }

    #[tokio::test]
    async fn preview_checks_the_recipient_and_scope_without_storing_tokens() {
        let state = Arc::new(AppState::for_tests());
        let db = state.async_db_conn.read().await.common.clone();
        let me = Ed25519Signer::import(&[1; 32]).await.unwrap();
        let peer = Ed25519Signer::import(&[2; 32]).await.unwrap();
        let my_did: Did = me.ed25519_did().to_string().parse().unwrap();
        let peer_did: Did = peer.ed25519_did().to_string().parse().unwrap();
        let account = my_did.to_string();
        db.call(move |conn| -> Result<()> {
            create_dummy_user(conn, Some(account));
            Ok(())
        })
        .await
        .unwrap();
        let preview = |delegated_token| {
            preview_token(
                State(state.clone()),
                ApiJson(TokenAddRequest {
                    delegated_token,
                    issuer_nickname: None,
                }),
            )
        };
        let expires = Timestamp::five_minutes_from_now();
        let compute = ["remote_inference", "use"];
        for (command, kind) in [(&compute[..], "compute_only"), (&[][..], "trusted")] {
            let response = preview(grant(&peer, &my_did, command, expires).await)
                .await
                .unwrap()
                .into_response();
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                body["data"],
                json!({"did":peer_did.to_string(),"access_type":kind,"expires_at":expires.to_unix()})
            );
        }
        // changing the recipient must invalidate the signature
        let other = Ed25519Signer::import(&[3; 32]).await.unwrap();
        let other_did: Did = other.ed25519_did().to_string().parse().unwrap();
        let original = grant(&peer, &other_did, &compute, expires).await;
        let mut bytes = data_encoding::BASE64.decode(original.as_bytes()).unwrap();
        let recipient = other_did.as_str().as_bytes();
        let start = bytes
            .windows(recipient.len())
            .position(|w| w == recipient)
            .unwrap();
        bytes[start..start + recipient.len()].copy_from_slice(my_did.as_str().as_bytes());
        let expired = Timestamp::new(SystemTime::now() - Duration::from_secs(60)).unwrap();
        for token in [
            data_encoding::BASE64.encode(&bytes),
            grant(&peer, &my_did, &compute, expired).await,
            grant(&me, &peer_did, &compute, expires).await,
            grant(&peer, &my_did, &["sync", "push"], expires).await,
            "bad".into(),
        ] {
            assert!(preview(token).await.is_err());
        }
        assert!(
            db.call(|conn| fetch_tokens(conn, TokenQueryOptions::default()))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn update_peer_updates_existing_peer_username() {
        let db = setup_db_conn_v2();
        let peer_did = "did:key:peer";
        save_peer_account_db(&db.common, peer_did, "old-name").unwrap();

        let user = update_peer_in_db(
            &db.common,
            UpdatePeerParams {
                user_did: peer_did.to_owned(),
                username: Some("new-name".to_owned()),
            },
        )
        .unwrap();

        assert_eq!(user.user_id, peer_did);
        assert_eq!(user.username.as_deref(), Some("new-name"));
    }
}
