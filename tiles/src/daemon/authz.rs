//! APIs to deal with authorization tokens (UCAN)

use std::sync::Arc;

use anyhow::Result;
use axum::{
    Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use axum_macros::debug_handler;
use serde::{Deserialize, Serialize};

use crate::{
    core::{
        account::{
            authz::{
                TokenCreateRequest,
                token::{SameDidDelegation, Token, TokenQueryOptions, TokenType, fetch_tokens},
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
pub struct InspectTokenParams {
    delegated_token: String,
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
        .route("/v1/tilekit/authz/inspect-token", post(inspect_token))
        .route("/v1/tilekit/authz/token-info", post(fetch_token_info))
        .route(
            "/v1/tilekit/peers/list-linked-devices",
            post(fetch_linked_devices),
        )
        .route("/v1/tilekit/peers/revoke", post(revoke_peer))
        .route("/v1/tilekit/peers/update-peer", post(update_peer))
        .route(
            "/v1/internal/token/list-all-delegations",
            get(fetch_all_delegated_tokens),
        )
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
pub async fn inspect_token(
    ApiJson(params): ApiJson<InspectTokenParams>,
) -> Result<impl IntoResponse, AppError> {
    let delegations = Token::inspect_delegation_chain(&params.delegated_token)
        .map_err(|e| AppError::BadRequest(e.to_string()))?;
    Ok(ApiResponse::success(delegations))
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
