use std::{convert::Infallible, sync::Arc};

use axum::{
    Router,
    extract::{Path, State},
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use axum_macros::debug_handler;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::mpsc, task::JoinHandle};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::{
    core::{
        account::atproto::{self, HandleNotFound, LOGIN_TIMEOUT, SignInExpired},
        chats::session_snapshot,
        storage::db::{DBTYPE, call_error, get_async_db_conn, get_db_conn},
    },
    daemon::{ApiJson, ApiResponse, AppError, AppState},
};

/// A sign in waiting for the browser. Cancelling it frees the callback port
#[derive(Debug)]
pub struct LoginTask {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Serialize, Deserialize)]
pub struct AtLoginReq {
    user_handle: String,
}
// atproto apis needed
// login, logout
pub fn atproto_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/atproto/login", post(login))
        .route("/v1/tilekit/atproto/logout", post(logout))
        .route("/v1/tilekit/atproto/status", get(status))
        .route(
            "/v1/tilekit/atproto/share-session/{session_id}",
            post(share_session),
        )
}

#[derive(Deserialize)]
struct ShareRequest {
    // encrypted, with the key only in the link
    #[serde(default)]
    is_private: bool,
}

/// Publishes a chat to the user's PDS and answers with its link
#[debug_handler]
async fn share_session(
    Path(session_id): Path<String>,
    ApiJson(request): ApiJson<ShareRequest>,
) -> Result<impl IntoResponse, AppError> {
    let internal = |err: anyhow::Error| AppError::InternalServerError(format!("{err:#}"));
    let chats = get_async_db_conn(&DBTYPE::CHAT).map_err(internal)?;
    let id = session_id.clone();
    let snapshot = chats
        .call(move |conn| session_snapshot(conn, &id))
        .await
        .map_err(|err| internal(call_error(err)))?
        .ok_or_else(|| AppError::NotFound(format!("No chat {session_id}")))?;

    let common = get_async_db_conn(&DBTYPE::COMMON).map_err(internal)?;
    let url = atproto::share_session(&common, &snapshot, request.is_private)
        .await
        .map_err(app_error_for_failed_share)?;
    Ok(ApiResponse::success(
        json!({ "url": url, "is_private": request.is_private }),
    ))
}

// 403 when a sign in would fix it, clients offer one on that
fn app_error_for_failed_share(err: anyhow::Error) -> AppError {
    if err.to_string() == "NOT_LOGGED_IN" {
        AppError::Forbidden(
            "Sign in to an ATmosphere account to share, the chat is stored there".to_owned(),
        )
    } else if err.downcast_ref::<SignInExpired>().is_some() {
        AppError::Forbidden(err.to_string())
    } else {
        AppError::InternalServerError(format!("{err:#}"))
    }
}

#[debug_handler]
pub async fn login(
    State(state): State<Arc<AppState>>,
    ApiJson(login_request): ApiJson<AtLoginReq>,
) -> Result<impl IntoResponse, AppError> {
    // the handle is resolved before the stream, so a bad one is a plain error
    let pending = atproto::begin_login(&login_request.user_handle)
        .await
        .map_err(|e| {
            if e.downcast_ref::<HandleNotFound>().is_some() {
                AppError::NotFound(e.to_string())
            } else {
                AppError::CannotProcess(e.to_string())
            }
        })?;

    // a new sign in replaces one still waiting, which has to let go of the port first
    let mut current = state.login.lock().await;
    if let Some(previous) = current.take() {
        previous.cancel.cancel();
        let _ = previous.task.await;
    }

    let (tx, rx) = mpsc::channel(4);
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        let _ = tx
            .send(event("authorize", json!({ "url": pending.url })))
            .await;

        let outcome = tokio::select! {
            _ = task_cancel.cancelled() => return,
            outcome = pending.finish(LOGIN_TIMEOUT) => outcome,
        };
        let last = match outcome {
            Ok(account) => event("signed_in", json!(account)),
            Err(err) => event("error", json!({ "reason": err.to_string() })),
        };
        let _ = tx.send(last).await;
    });
    *current = Some(LoginTask {
        cancel: cancel.clone(),
        task,
    });
    drop(current);

    // closing the stream cancels the sign in. the guard is made here, not inside the
    // stream, which runs nothing until it is polled and would miss a drop before that
    let cancel_on_close = cancel.drop_guard();
    let stream = async_stream::stream! {
        let _cancel_on_close = cancel_on_close;
        let mut events = ReceiverStream::new(rx);
        while let Some(event) = events.next().await {
            yield Ok::<_, Infallible>(event);
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

pub fn event(name: &str, data: Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

pub async fn logout() -> Result<impl IntoResponse, AppError> {
    let user_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    // core::logout errors with cli wording when nobody is signed in, so check first and answer 404
    let Some(signed_in) = atproto::fetch_logged_in_data(&user_db_conn)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?
    else {
        return Err(AppError::NotFound(
            "No ATmosphere account is signed in".to_owned(),
        ));
    };

    atproto::logout(&user_db_conn).map_err(|e| AppError::CannotProcess(e.to_string()))?;

    Ok(ApiResponse::success(json!({
        "handle": signed_in.handle,
        "did": signed_in.key
    })))
}

pub async fn status() -> Result<impl IntoResponse, AppError> {
    let user_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?;

    if let Some(atproto_user) = atproto::fetch_logged_in_data(&user_db_conn)
        .map_err(|e| AppError::CannotProcess(e.to_string()))?
    {
        Ok(ApiResponse::success(json!({
            "handle": atproto_user.handle,
            "did": atproto_user.key
        })))
    } else {
        Err(AppError::NotFound("Not logged-in".to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::account::atproto::AtprotoAccount;
    use anyhow::anyhow;
    use axum::http::StatusCode;
    use futures_util::stream;
    use http_body_util::BodyExt;
    use tiles_cli::take_events;

    #[tokio::test]
    async fn an_expired_sign_in_is_answered_like_a_missing_one() {
        let expired = SignInExpired {
            handle: "alice.bsky.social".to_owned(),
        };
        let response = app_error_for_failed_share(expired.into()).into_response();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("@alice.bsky.social has expired"), "{body}");

        let missing = app_error_for_failed_share(anyhow!("NOT_LOGGED_IN")).into_response();
        assert_eq!(missing.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn any_other_failed_share_stays_a_server_error() {
        let response = app_error_for_failed_share(anyhow!("the pds is down")).into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    // the bytes axum sends for these events, so the tests read what a client really gets
    async fn wire(events: Vec<Event>) -> String {
        let body = Sse::new(stream::iter(events.into_iter().map(Ok::<_, Infallible>)))
            .into_response()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn sign_in_reads_every_event_the_daemon_sends() {
        let account = AtprotoAccount {
            handle: "alice.bsky.social".to_owned(),
            did: "did:plc:alice".to_owned(),
        };
        let mut pending = wire(vec![
            event("authorize", json!({ "url": "https://bsky.social/oauth" })),
            event("signed_in", json!(account)),
            event("error", json!({ "reason": "The sign in timed out" })),
        ])
        .await;

        let events = take_events(&mut pending);
        assert!(pending.is_empty());
        let names: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["authorize", "signed_in", "error"]);

        // the same fields sign_in reads
        assert_eq!(events[0].1["url"], "https://bsky.social/oauth");
        let signed_in: tiles_cli::AtprotoAccount =
            serde_json::from_value(events[1].1.clone()).unwrap();
        assert_eq!(signed_in.handle, "alice.bsky.social");
        assert_eq!(signed_in.did, "did:plc:alice");
        assert_eq!(events[2].1["reason"], "The sign in timed out");
    }

    #[tokio::test]
    async fn an_event_cut_across_chunks_is_read_once_it_is_whole() {
        let sent = wire(vec![event(
            "authorize",
            json!({ "url": "https://bsky.social/oauth" }),
        )])
        .await;
        let (first, rest) = sent.split_at(sent.len() / 2);

        let mut pending = first.to_owned();
        assert!(take_events(&mut pending).is_empty());

        pending.push_str(rest);
        let events = take_events(&mut pending);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1["url"], "https://bsky.social/oauth");
    }
}
