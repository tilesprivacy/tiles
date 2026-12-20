//! High level apis for sessions

use std::{sync::Arc, time::Duration};

use crate::utils::modelfile::Role;
use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    response::IntoResponse,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::error::Category;
use tokio_rusqlite::rusqlite::Connection;

use crate::core::{
    account::local::get_current_user,
    agent::pi::{self, PiAgent},
    chats::{self as sessionChats, ChatResponse, Chats},
    storage::db::get_db_conn,
};

use crate::utils::config::{
    ConfigProvider, DEFAULT_CONTEXT_LENGTH, DefaultProvider, get_current_model,
    get_pi_context_window,
};
use crate::{
    daemon::{
        ApiJson, ApiResponse, AppError, AppState,
        agent::{agent_start_params_from_modelfile, get_agent_start_params},
        model::picked_modelfile,
    },
    utils::config::{PY_PORT, REMOTE_BOUND_PORT},
};

#[derive(Serialize)]
struct Session {
    id: String,
}

/// An old chat Pi goes on with, in a Pi session of its own
pub struct ResumedChat {
    pub pi_session_id: String,
    pub chat_id: String,
    /// The chat so far, sent ahead of the next prompt and then dropped
    pub pending_history: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct NewSessionRequest {
    /// The text of a Modelfile. The chat runs on its model and system prompt
    /// instead of the picked model's
    modelfile: Option<String>,
    /// Route Pi to the remote inference proxy port instead of the local server
    #[serde(default)]
    remote: bool,
}

#[derive(Deserialize)]
struct ResumeRequest {
    session_id: String,
    /// As in [`NewSessionRequest`]
    modelfile: Option<String>,
    /// As in [`NewSessionRequest`]
    #[serde(default)]
    remote: bool,
}

fn target_port(remote: bool) -> u32 {
    if remote { REMOTE_BOUND_PORT } else { PY_PORT }
}

async fn session_params(
    provider: impl ConfigProvider,
    modelfile: Option<&str>,
    port: u32,
) -> Result<Option<(String, String)>, AppError> {
    if let Some(text) = modelfile {
        return agent_start_params_from_modelfile(text).map(Some);
    }
    if port == PY_PORT {
        return Ok(None);
    }

    // the peer names a model, the system prompt comes from our own bundle
    let ping = remote_ping(port).await.map_err(|_| {
        AppError::ServiceUnavailable("Could not reach the remote model server".into())
    })?;
    let selected = ping.pointer("/model/selected").ok_or_else(|| {
        AppError::Conflict("Update Tiles on the sharing device to report its model".into())
    })?;
    let selected = selected
        .as_str()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            AppError::Conflict("Select a downloaded model on the sharing device".into())
        })?;
    let dir = provider
        .get_lib_dir()
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let path = picked_modelfile(&dir.join("modelfiles"), selected).ok_or_else(|| {
        AppError::Conflict("This version of Tiles does not support the remote model".into())
    })?;
    let text =
        std::fs::read_to_string(path).map_err(|e| AppError::InternalServerError(e.to_string()))?;
    agent_start_params_from_modelfile(&text).map(Some)
}

async fn remote_ping(port: u32) -> anyhow::Result<serde_json::Value> {
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()?
        .get(format!("http://127.0.0.1:{port}/ping"))
        .send()
        .await?;
    anyhow::ensure!(response.status().is_success());
    let body = axum::body::Body::from_stream(response.bytes_stream());
    let bytes = axum::body::to_bytes(body, 16 * 1024).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

// the account and the model come from the daemon, so clients that still send
// `user_id` or `model_used` have them ignored
#[derive(Deserialize)]
struct SaveChatRequest {
    text: String,
    session_id: String,
    role: Role,
    parent_chat_id: Option<String>,
}

const TURN_BREAK: &str = "\n\n";

// factory type for Pi::new() fn, so that we can write some test
type CreateNewAgentFn = fn(&str, &str, u32) -> anyhow::Result<PiAgent>;

pub fn session_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/v1/tilekit/session/new", post(create_session))
        .route("/v1/tilekit/session/resume", post(resume_session))
        .route("/v1/tilekit/session/list", get(fetch_sessions))
        .route("/v1/tilekit/session/chat", post(save_chat))
        .route(
            "/v1/tilekit/session/{session_id}/chats",
            get(fetch_chats_by_session),
        )
}

// Creates a new session or starts the agent
async fn create_session(
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<impl IntoResponse, AppError> {
    let request = new_session_request_from_body(&body)?;
    let port = target_port(request.remote);
    let from_modelfile =
        session_params(DefaultProvider, request.modelfile.as_deref(), port).await?;
    do_create_session_on_port(
        state,
        pi::new,
        DefaultProvider,
        get_current_model,
        from_modelfile,
        port,
    )
    .await
}

// no body is the same as `{}`, the route took none before it took a Modelfile
fn new_session_request_from_body(body: &[u8]) -> Result<NewSessionRequest, AppError> {
    if body.trim_ascii().is_empty() {
        return Ok(NewSessionRequest::default());
    }
    serde_json::from_slice(body).map_err(|err| match err.classify() {
        Category::Data => AppError::CannotProcess(err.to_string()),
        _ => AppError::BadRequest(err.to_string()),
    })
}

#[cfg(test)]
async fn do_create_session(
    state: Arc<AppState>,
    create_agent_fn: CreateNewAgentFn,
    provider: impl ConfigProvider + Clone,
    picked: impl FnOnce() -> Option<String>,
    from_modelfile: Option<(String, String)>,
) -> Result<impl IntoResponse, AppError> {
    do_create_session_on_port(
        state,
        create_agent_fn,
        provider,
        picked,
        from_modelfile,
        PY_PORT,
    )
    .await
}

async fn do_create_session_on_port(
    state: Arc<AppState>,
    create_agent_fn: CreateNewAgentFn,
    provider: impl ConfigProvider + Clone,
    picked: impl FnOnce() -> Option<String>,
    from_modelfile: Option<(String, String)>,
    port: u32,
) -> Result<impl IntoResponse, AppError> {
    let mut agent = state.agent.lock().await;
    let id = start_pi_session(
        &state,
        &mut agent,
        create_agent_fn,
        provider,
        picked(),
        from_modelfile,
        port,
    )
    .await?;
    // a new chat ends the old one Pi went on with
    *state.resumed_chat.lock().expect("resumed chat lock") = None;
    Ok(ApiResponse::success(Session { id }))
}

/// A fresh Pi session, starting Pi when it isn't running. Returns Pi's id for it.
/// `picked` is read with the agent locked, so a model being deleted isn't used.
/// `from_modelfile` is the model and system prompt of a Modelfile the client sent,
/// used instead of the picked model's
async fn start_pi_session(
    state: &AppState,
    agent: &mut Option<PiAgent>,
    create_agent_fn: CreateNewAgentFn,
    provider: impl ConfigProvider + Clone,
    picked: Option<String>,
    from_modelfile: Option<(String, String)>,
    port: u32,
) -> Result<String, AppError> {
    let running = state
        .agent_model
        .lock()
        .expect("Failed to get agent_model lock")
        .clone();
    let port_changed = agent.as_ref().is_some_and(|pi| pi.port != port);
    let params = match from_modelfile {
        Some(params) => Some(params),
        // keep a running agent whose model isn't known, unless its port changed
        None if agent.is_none() || running.is_some() || port_changed => {
            Some(get_agent_start_params(provider.clone(), picked)?)
        }
        None => None,
    };
    // pi takes its model, system prompt and inference port when it starts
    if let (Some(pi), Some((model, system_prompt))) = (agent.as_ref(), &params)
        && (running.as_ref() != Some(model)
            || pi.system_prompt != *system_prompt
            || pi.port != port)
        && let Some(mut old) = agent.take()
    {
        log::info!("Restarting Pi for {model} on port {port}");
        let _ = old.process.kill().await;
    }
    if agent.is_some() {
        log::info!("Pi session already there, create a new session..");
        // a context window changed since Pi started reaches it here
        if let Some(model) = &running
            && let Err(err) = pi::write_models_json(provider, model, port)
        {
            log::warn!("Couldn't update Pi's models.json: {err:#}");
        }
        // agent already there, so lets create a new session
        let agent = agent.as_mut().ok_or(AppError::InternalServerError(
            "Failed to get a mutable agent instance".to_string(),
        ))?;

        let agent_state = agent
            .reader
            .create_new_session(&mut agent.writer)
            .await
            .map_err(|e| AppError::CannotProcess(e.to_string()))?;

        Ok(agent_state.session_id)
    } else {
        log::info!("Pi agent not started, so starting..");
        let (modelname, system_prompt) = params.ok_or_else(|| {
            AppError::InternalServerError("No model to start the agent with".to_owned())
        })?;
        let pi_agent = create_agent_fn(&modelname, &system_prompt, port)
            .map_err(|e| AppError::InternalServerError(e.to_string()))?;
        *agent = Some(pi_agent);
        *state
            .agent_model
            .lock()
            .expect("Failed to get agent_model lock") = Some(modelname);
        let agent = agent.as_mut().ok_or(AppError::InternalServerError(
            "No agent instance available, start one first".to_string(),
        ))?;

        let state = agent
            .reader
            .get_pi_state(&mut agent.writer)
            .await
            .map_err(|e| AppError::InternalServerError(e.to_string()))?;
        Ok(state.session_id)
    }
}

/// Goes on with an old chat. Pi can't load one, so it starts a fresh session and
/// the next prompt carries the chat so far, see [`with_history`]. Answers with the
/// chat's own id, which `agent/state` reports from then on
async fn resume_session(
    State(state): State<Arc<AppState>>,
    ApiJson(resume): ApiJson<ResumeRequest>,
) -> Result<impl IntoResponse, AppError> {
    let chat_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::CHAT)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let turns = load_chat_turns(&chat_db_conn, &resume.session_id)?;
    let history = newest_turns(&turns, history_budget(get_pi_context_window()));
    let port = target_port(resume.remote);
    let from_modelfile = session_params(DefaultProvider, resume.modelfile.as_deref(), port).await?;
    do_resume_session_on_port(
        state,
        pi::new,
        DefaultProvider,
        get_current_model,
        from_modelfile,
        port,
        resume.session_id,
        history,
    )
    .await
}

#[cfg(test)]
async fn do_resume_session(
    state: Arc<AppState>,
    create_agent_fn: CreateNewAgentFn,
    provider: impl ConfigProvider + Clone,
    picked: impl FnOnce() -> Option<String>,
    from_modelfile: Option<(String, String)>,
    chat: String,
    history: String,
) -> Result<impl IntoResponse, AppError> {
    do_resume_session_on_port(
        state,
        create_agent_fn,
        provider,
        picked,
        from_modelfile,
        PY_PORT,
        chat,
        history,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn do_resume_session_on_port(
    state: Arc<AppState>,
    create_agent_fn: CreateNewAgentFn,
    provider: impl ConfigProvider + Clone,
    picked: impl FnOnce() -> Option<String>,
    from_modelfile: Option<(String, String)>,
    port: u32,
    chat: String,
    history: String,
) -> Result<impl IntoResponse, AppError> {
    // a reply holds the agent for as long as it streams. held until the chat is
    // set, so the next prompt gets its history
    let mut agent = state.agent.try_lock().map_err(|_| {
        AppError::Conflict("A reply is still streaming, wait for it to finish".to_owned())
    })?;
    let pi_session_id = start_pi_session(
        &state,
        &mut agent,
        create_agent_fn,
        provider,
        picked(),
        from_modelfile,
        port,
    )
    .await?;
    *state.resumed_chat.lock().expect("resumed chat lock") = Some(ResumedChat {
        pi_session_id,
        chat_id: chat.clone(),
        pending_history: (!history.is_empty()).then_some(history),
    });
    Ok(ApiResponse::success(Session { id: chat }))
}

/// The saved chat as `User:` and `Assistant:` turns
fn load_chat_turns(chat_db_conn: &Connection, session_id: &str) -> Result<Vec<String>, AppError> {
    sessionChats::fetch_session(chat_db_conn, session_id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("No session {session_id}")))?;
    let delta = sessionChats::fetch_chats_by_session_id(chat_db_conn, session_id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let turns = delta
        .chats
        .iter()
        .filter_map(|chat| {
            let speaker = match chat.role {
                Role::User => "User",
                Role::Assistant => "Assistant",
                _ => return None,
            };
            Some(format!("{speaker}: {}", chat.content))
        })
        .collect();
    Ok(turns)
}

/// About half the context window in characters, at a rough 3 per token
fn history_budget(context_window: Option<u32>) -> usize {
    context_window.unwrap_or(DEFAULT_CONTEXT_LENGTH) as usize * 3 / 2
}

/// The newest turns that fit in `budget` characters, joined. Pi's compaction is
/// off, so a long chat would overflow the model's context
fn newest_turns(turns: &[String], budget: usize) -> String {
    let mut used = 0;
    let first = turns
        .iter()
        .rposition(|turn| {
            used += turn.len() + TURN_BREAK.len();
            used > budget
        })
        .map_or(0, |over| over + 1);
    let kept = turns[first..].join(TURN_BREAK);
    if first == 0 {
        kept
    } else {
        format!("(Older messages are left out){TURN_BREAK}{kept}")
    }
}

/// The prompt Pi gets for the first message after a resume. The UI shows and
/// saves only `message`
pub fn prompt_with_history(history: &str, message: &str) -> String {
    format!(
        "Here is our conversation so far, for context:\n\n{history}\n\nNow continue it. My next message:\n\n{message}"
    )
}

async fn fetch_sessions(State(state): State<Arc<AppState>>) -> Result<impl IntoResponse, AppError> {
    let chat_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::CHAT)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    do_fetch_sessions(state, chat_db_conn)
}

fn do_fetch_sessions(
    _state: Arc<AppState>,
    chat_db_conn: Connection,
) -> Result<impl IntoResponse, AppError> {
    let sessions = sessionChats::fetch_sessions(&chat_db_conn, None)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    Ok(ApiResponse::success(sessions))
}

async fn save_chat(
    State(state): State<Arc<AppState>>,
    ApiJson(save_request): ApiJson<SaveChatRequest>,
) -> Result<impl IntoResponse, AppError> {
    let chat_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::CHAT)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let user_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::COMMON)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    let result = do_save_chat(state, save_request, &chat_db_conn, &user_db_conn)?;

    Ok(ApiResponse::success(result))
}

fn do_save_chat(
    state: Arc<AppState>,
    save_request: SaveChatRequest,
    chat_db_conn: &Connection,
    user_db_conn: &Connection,
) -> Result<Chats, AppError> {
    let current_user = get_current_user(user_db_conn).map_err(|e| {
        match e.downcast_ref::<tokio_rusqlite::rusqlite::Error>() {
            Some(tokio_rusqlite::rusqlite::Error::QueryReturnedNoRows) => {
                AppError::NotFound("No local account, create one first".to_owned())
            }
            _ => AppError::InternalServerError(e.to_string()),
        }
    })?;

    let session = sessionChats::fetch_session(chat_db_conn, &save_request.session_id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;
    // only a user's message can start a session
    if session.is_none() && save_request.role != Role::User {
        return Err(AppError::NotFound("Session doesnt exist".to_owned()));
    }

    let session_name = save_request.text.clone();
    let chat_response = ChatResponse {
        input: save_request.text,
        session_id: save_request.session_id,
        role: save_request.role,
        parent_chat_id: save_request.parent_chat_id,
        model_used: agent_model(&state)?,
    };
    let saved = if session.is_none() {
        log::info!("Session doesn't exist, create it");
        sessionChats::save_first_chat(chat_db_conn, &current_user, &session_name, chat_response)
    } else {
        // older clients send what the daemon already saved
        sessionChats::save_chat_once(chat_db_conn, &current_user, chat_response)
    };

    saved.map_err(|e| AppError::InternalServerError(format!("Saving chat failed due to {}", e)))
}

/// The model the agent runs, or the one it will start with when it isn't running yet
pub(super) fn agent_model(state: &AppState) -> Result<String, AppError> {
    let running = state
        .agent_model
        .lock()
        .expect("Failed to get agent_model lock")
        .clone();
    match running {
        Some(model) => Ok(model),
        None => {
            get_agent_start_params(DefaultProvider, get_current_model()).map(|(model, _)| model)
        }
    }
}

async fn fetch_chats_by_session(
    Path(session_id): Path<String>,
) -> Result<impl IntoResponse, AppError> {
    let chat_db_conn = get_db_conn(&crate::core::storage::db::DBTYPE::CHAT)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    sessionChats::fetch_session(&chat_db_conn, &session_id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("No session {session_id}")))?;

    let delta = sessionChats::fetch_chats_by_session_id(&chat_db_conn, &session_id)
        .map_err(|e| AppError::InternalServerError(e.to_string()))?;

    Ok(ApiResponse::success(delta))
}

#[cfg(test)]
mod tests {

    use crate::{
        core::{
            account::local::{create_dummy_user, tests::setup_db_conn_v2},
            agent::pi::from_test_command,
            chats::tests::create_user,
        },
        daemon::account::tests::MockProvider,
    };
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use reqwest::StatusCode;
    use serde_json::json;
    use std::{
        fs::{self, File},
        io::Write,
        sync::Mutex,
    };
    use tempfile::tempdir;
    use tokio::sync::Mutex as AsyncMutex;
    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn test_create_new_session_when_agent_exists() {
        let pi_agent = from_test_command(
            "sh",
            &[
                "-c",
                r#"read request; id=${request#*'"id":"'}; id=${id%%'"'*}
  printf '{"type": "response", "id": "'"$id"'", "command": "new_session", "success": true, "data": {"cancelled": false}}\n'
    read request; id=${request#*'"id":"'}; id=${id%%'"'*}
 printf '{"type": "response", "id": "'"$id"'", "command": "get_state", "success": true, "data": {"sessionId": "session_id", "model": {"id": "id", "name": "model"}, "thinkingLevel": "high", "isStreaming": true}}\n'
  "#,
            ],
        )
        .unwrap();

        let state = AppState {
            agent: AsyncMutex::new(Some(pi_agent)),
            ..AppState::for_tests()
        };

        let body = json!({}).to_string();
        let agent_app = session_router();
        let response = agent_app
            .with_state(state.into())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .header("content-type", "application/json")
                    .uri("/v1/tilekit/session/new")
                    .body(Body::new(body))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body_bytes = response.into_body().collect().await.unwrap().to_bytes();

        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("session_id"));
    }

    #[tokio::test]
    async fn test_create_new_session_no_agent_exists() {
        let tmp_dir = tempdir().unwrap();
        let mock_provider = MockProvider {
            tmp_path: tmp_dir.path().to_path_buf(),
        };

        let _pi_agent = from_test_command(
            "sh",
            &[
                "-c",
                r#"read request; id=${request#*'"id":"'}; id=${id%%'"'*}
  printf '{"type": "response", "id": "'"$id"'", "command": "new_session", "success": true, "data": {"cancelled": false}}\n'
    read request; id=${request#*'"id":"'}; id=${id%%'"'*}
 printf '{"type": "response", "id": "'"$id"'", "command": "get_state", "success": true, "data": {"sessionId": "session_id", "model": {"id": "id", "name": "model"}, "thinkingLevel": "high", "isStreaming": true}}\n'
  "#,
            ],
        )
        .unwrap();

        let state = AppState {
            agent: AsyncMutex::new(None),
            ..AppState::for_tests()
        };

        fs::create_dir(mock_provider.tmp_path.join("modelfiles")).unwrap();
        let mut f =
            File::create(mock_provider.tmp_path.join("modelfiles/gemma-4-12b-gguf")).unwrap();
        f.write_all("FROM llama3.2\nSYSTEM hello\n".as_bytes())
            .unwrap();
        let res = do_create_session(
            Arc::new(state),
            create_test_agent,
            mock_provider,
            || None,
            None,
        )
        .await;

        assert!(res.is_ok());
        let response = res.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let body_bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(body.contains("session_id"))
    }

    #[tokio::test]
    async fn a_newly_picked_model_restarts_the_agent() {
        let tmp_dir = tempdir().unwrap();
        let mock_provider = MockProvider {
            tmp_path: tmp_dir.path().to_path_buf(),
        };
        fs::create_dir(mock_provider.tmp_path.join("modelfiles")).unwrap();
        fs::write(
            mock_provider.tmp_path.join("modelfiles/gemma-4-12b-gguf"),
            "FROM llama3.2\nSYSTEM hello\n",
        )
        .unwrap();
        // the old Pi answers a new session as "kept", the test fails if it's used
        let old = from_test_command(
            "sh",
            &[
                "-c",
                r#"read request; id=${request#*'"id":"'}; id=${id%%'"'*}
printf '%s\n' '{"type":"response","id":"'"$id"'","command":"new_session","success":true}'
read request; id=${request#*'"id":"'}; id=${id%%'"'*}
printf '%s\n' '{"type":"response","id":"'"$id"'","command":"get_state","success":true,"data":{"sessionId":"kept","model":{"id":"id","name":"old"},"thinkingLevel":"off","isStreaming":false}}'"#,
            ],
        )
        .unwrap();
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(old)),
            agent_model: Mutex::new(Some("org/old-GGUF:Q4_K_M".to_owned())),
            ..AppState::for_tests()
        });

        let res = do_create_session(
            state.clone(),
            create_test_agent,
            mock_provider,
            || None,
            None,
        )
        .await;

        let body = res
            .into_response()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(
            String::from_utf8(body.to_vec())
                .unwrap()
                .contains("session_id")
        );
        assert_eq!(
            state.agent_model.lock().unwrap().as_deref(),
            Some("llama3.2")
        );
    }

    #[tokio::test]
    async fn a_new_chat_gives_the_running_agent_the_context_window_set_now() {
        let tmp_dir = tempdir().unwrap();
        let mock_provider = MockProvider {
            tmp_path: tmp_dir.path().to_path_buf(),
        };
        fs::create_dir(mock_provider.tmp_path.join("modelfiles")).unwrap();
        fs::write(
            mock_provider.tmp_path.join("modelfiles/gemma-4-12b-gguf"),
            "FROM llama3.2\nSYSTEM hello\n",
        )
        .unwrap();
        // what Pi was started with
        let models_json = mock_provider.tmp_path.join("pi/agent/models.json");
        fs::create_dir_all(models_json.parent().unwrap()).unwrap();
        fs::write(
            &models_json,
            r#"{"providers":{"tiles":{"models":[{"contextWindow":1}]}}}"#,
        )
        .unwrap();
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(running_pi_started_with("hello"))),
            agent_model: Mutex::new(Some("llama3.2".to_owned())),
            ..AppState::for_tests()
        });

        let res = do_create_session(state, create_test_agent, mock_provider, || None, None).await;

        assert_eq!(res.into_response().status(), StatusCode::OK);
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&models_json).unwrap()).unwrap();
        let model = &written["providers"]["tiles"]["models"][0];
        assert_eq!(model["id"], "llama3.2");
        assert_eq!(model["contextWindow"], json!(get_pi_context_window()));
    }

    // Pi already running on `system_prompt`. it answers a new session as "kept", so a
    // test can tell it from one `create_test_agent` started
    fn running_pi_started_with(system_prompt: &str) -> PiAgent {
        let mut running = from_test_command(
            "sh",
            &[
                "-c",
                r#"read request; id=${request#*'"id":"'}; id=${id%%'"'*}
printf '%s\n' '{"type":"response","id":"'"$id"'","command":"new_session","success":true}'
read request; id=${request#*'"id":"'}; id=${id%%'"'*}
printf '%s\n' '{"type":"response","id":"'"$id"'","command":"get_state","success":true,"data":{"sessionId":"kept","model":{"id":"id","name":"old"},"thinkingLevel":"off","isStreaming":false}}'"#,
            ],
        )
        .unwrap();
        running.system_prompt = system_prompt.to_owned();
        running
    }

    async fn session_id_in(res: Result<impl IntoResponse, AppError>) -> String {
        let body = res
            .into_response()
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        body["data"]["id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn a_modelfile_sent_with_a_new_chat_starts_the_agent_on_its_model_and_prompt() {
        let state = Arc::new(AppState::for_tests());
        let provider = MockProvider {
            tmp_path: tempdir().unwrap().path().to_path_buf(),
        };
        let from_modelfile = Some(("org/custom-GGUF:Q4_K_M".to_owned(), "be brief".to_owned()));

        let res = do_create_session(
            state.clone(),
            create_test_agent,
            provider,
            || Some("org/picked-GGUF:Q4_K_M".to_owned()),
            from_modelfile,
        )
        .await;

        assert_eq!(session_id_in(res).await, "session_id");
        assert_eq!(
            state.agent_model.lock().unwrap().as_deref(),
            Some("org/custom-GGUF:Q4_K_M")
        );
        let agent = state.agent.lock().await;
        assert_eq!(agent.as_ref().unwrap().system_prompt, "be brief");
    }

    #[tokio::test]
    async fn another_system_prompt_restarts_the_agent_on_the_same_model() {
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(running_pi_started_with("hello"))),
            agent_model: Mutex::new(Some("llama3.2".to_owned())),
            ..AppState::for_tests()
        });
        let provider = MockProvider {
            tmp_path: tempdir().unwrap().path().to_path_buf(),
        };
        let from_modelfile = Some(("llama3.2".to_owned(), "be brief".to_owned()));

        let res = do_create_session(
            state.clone(),
            create_test_agent,
            provider,
            || None,
            from_modelfile,
        )
        .await;

        assert_eq!(session_id_in(res).await, "session_id");
        let agent = state.agent.lock().await;
        assert_eq!(agent.as_ref().unwrap().system_prompt, "be brief");
    }

    #[tokio::test]
    async fn the_modelfile_the_agent_runs_on_keeps_it_running() {
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(running_pi_started_with("be brief"))),
            agent_model: Mutex::new(Some("llama3.2".to_owned())),
            ..AppState::for_tests()
        });
        let provider = MockProvider {
            tmp_path: tempdir().unwrap().path().to_path_buf(),
        };
        let from_modelfile = Some(("llama3.2".to_owned(), "be brief".to_owned()));

        let res =
            do_create_session(state, create_test_agent, provider, || None, from_modelfile).await;

        assert_eq!(session_id_in(res).await, "kept");
    }

    #[test]
    fn a_new_session_needs_no_body() {
        for body in ["", "\n", "{}"] {
            let request = new_session_request_from_body(body.as_bytes()).unwrap();
            assert!(request.modelfile.is_none(), "{body:?}");
        }
    }

    #[test]
    fn a_new_session_body_still_has_to_be_valid() {
        let not_json = new_session_request_from_body(b"{").unwrap_err();
        assert!(matches!(not_json, AppError::BadRequest(_)));

        let wrong_type = new_session_request_from_body(br#"{"modelfile": 1}"#).unwrap_err();
        assert!(matches!(wrong_type, AppError::CannotProcess(_)));
    }

    #[tokio::test]
    async fn a_modelfile_with_a_line_it_cant_read_is_a_bad_request() {
        let request = Request::builder()
            .method("POST")
            .header("content-type", "application/json")
            .uri("/v1/tilekit/session/new")
            .body(Body::new(
                json!({ "modelfile": "FROM llama3.2\nINVALID instruction\nSYSTEM be brief" })
                    .to_string(),
            ))
            .unwrap();

        let response = session_router()
            .with_state(Arc::new(AppState::for_tests()))
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("INVALID instruction"), "{body}");
    }

    #[tokio::test]
    async fn a_modelfile_that_does_not_parse_is_a_bad_request() {
        let request = Request::builder()
            .method("POST")
            .header("content-type", "application/json")
            .uri("/v1/tilekit/session/new")
            .body(Body::new(
                json!({ "modelfile": "SYSTEM a prompt and no model" }).to_string(),
            ))
            .unwrap();

        let response = session_router()
            .with_state(Arc::new(AppState::for_tests()))
            .oneshot(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains("Invalid Modelfile"), "{body}");
    }

    // like `pi::new`, the agent remembers the system prompt and port it was started with
    fn create_test_agent(
        _: &str,
        system_prompt: &str,
        port: u32,
    ) -> Result<PiAgent, anyhow::Error> {
        let mut agent = created_test_agent()?;
        agent.system_prompt = system_prompt.to_owned();
        agent.port = port;
        Ok(agent)
    }

    fn created_test_agent() -> Result<PiAgent, anyhow::Error> {
        from_test_command(
            "sh",
            &[
                "-c",
                r#"
                    read request; id=${request#*'"id":"'}; id=${id%%'"'*}
 printf '{"type": "response", "id": "'"$id"'", "command": "get_state", "success": true, "data": {"sessionId": "session_id", "model": {"id": "id", "name": "model"}, "thinkingLevel": "high", "isStreaming": true}}\n'
                "#,
            ],
        )
    }

    #[tokio::test]
    async fn test_fetch_sessions_api() {
        let db_conn = setup_db_conn_v2();

        let user = create_user();
        if let Ok(None) = sessionChats::fetch_session(&db_conn.chat, "ad") {
            println!("No session created")
        }

        let _ =
            sessionChats::create_session(&db_conn.chat, "id-1", "sesh-1", &user.user_id).unwrap();

        let _ =
            sessionChats::create_session(&db_conn.chat, "id-2", "sesh-2", &user.user_id).unwrap();

        let _ =
            sessionChats::create_session(&db_conn.chat, "id-3", "sesh-3", &user.user_id).unwrap();

        let state = AppState {
            agent: AsyncMutex::new(None),
            ..AppState::for_tests()
        };

        let resp = do_fetch_sessions(state.into(), db_conn.chat)
            .unwrap()
            .into_response();

        assert_eq!(resp.status(), StatusCode::OK);

        let body = resp.into_body().collect().await.unwrap().to_bytes();

        println!("{:?}", String::from_utf8(body.to_vec()));
    }

    #[test]
    fn test_save_chat_api_session_dont_exist() {
        let db_conn = setup_db_conn_v2();

        let user = create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));

        let state = AppState {
            agent: AsyncMutex::new(None),
            agent_model: Mutex::new(Some("ada".to_owned())),
            ..AppState::for_tests()
        };

        // Test saving chat with new session

        let save_req = SaveChatRequest {
            text: "capital of India".to_string(),
            session_id: "id_non".to_owned(),
            role: Role::User,
            parent_chat_id: None,
        };

        let _res = do_save_chat(state.into(), save_req, &db_conn.chat, &db_conn.common).unwrap();

        assert!(
            sessionChats::fetch_session(&db_conn.chat, "id_non")
                .unwrap()
                .is_some()
        );

        let chats = sessionChats::fetch_chats_by_session_id(&db_conn.chat, "id_non").unwrap();

        assert_eq!(chats.chats.len(), 1);
        assert_eq!(chats.sessions.len(), 1);
        let chat = serde_json::to_value(&chats.chats[0]).unwrap();
        assert_eq!(chat["user_id"], user.user_id);
        assert_eq!(chat["model_name"], "ada");
    }

    #[test]
    fn test_save_chat_api_without_an_account() {
        let db_conn = setup_db_conn_v2();

        let state = AppState {
            agent: AsyncMutex::new(None),
            agent_model: Mutex::new(Some("ada".to_owned())),
            ..AppState::for_tests()
        };

        let save_req = SaveChatRequest {
            text: "capital of India".to_string(),
            session_id: "id_non".to_owned(),
            role: Role::User,
            parent_chat_id: None,
        };

        let err = do_save_chat(state.into(), save_req, &db_conn.chat, &db_conn.common).unwrap_err();
        println!("{:?}", err);
        assert!(matches!(err, AppError::NotFound(_)));
        assert!(
            sessionChats::fetch_session(&db_conn.chat, "id_non")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_save_chat_api_as_non_user_role_session_doesnt_exist() {
        let db_conn = setup_db_conn_v2();

        create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));

        let state = AppState {
            agent: AsyncMutex::new(None),
            agent_model: Mutex::new(Some("ada".to_owned())),
            ..AppState::for_tests()
        };

        // Test saving chat with new session

        let save_req = SaveChatRequest {
            text: "capital of India".to_string(),
            session_id: "id_non".to_owned(),
            role: Role::Assistant,
            parent_chat_id: None,
        };

        assert!(do_save_chat(state.into(), save_req, &db_conn.chat, &db_conn.common).is_err())
    }
    #[test]
    fn test_save_chat_api_session_exist_already() {
        let db_conn = setup_db_conn_v2();

        let user = create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));

        let _ =
            sessionChats::create_session(&db_conn.chat, "id-1", "sesh-1", &user.user_id).unwrap();

        let state = AppState {
            agent: AsyncMutex::new(None),
            agent_model: Mutex::new(Some("ada".to_owned())),
            ..AppState::for_tests()
        };

        let save_req = SaveChatRequest {
            text: "capital of India".to_string(),
            session_id: "id-1".to_owned(),
            role: Role::User,
            parent_chat_id: None,
        };

        let _res = do_save_chat(state.into(), save_req, &db_conn.chat, &db_conn.common).unwrap();

        assert!(
            sessionChats::fetch_session(&db_conn.chat, "id-1")
                .unwrap()
                .is_some()
        );

        let chats = sessionChats::fetch_chats_by_session_id(&db_conn.chat, "id-1").unwrap();

        assert_eq!(chats.chats.len(), 1);
        assert_eq!(chats.sessions.len(), 1);
    }

    // a fake Pi that opens a new session, then reports `session` as its id
    fn fake_pi_with_session(session: &str) -> PiAgent {
        let script = format!(
            r#"read request; id=${{request#*'"id":"'}}; id=${{id%%'"'*}}
printf '{{"type": "response", "id": "'"$id"'", "command": "new_session", "success": true, "data": {{"cancelled": false}}}}\n'
read request; id=${{request#*'"id":"'}}; id=${{id%%'"'*}}
printf '{{"type": "response", "id": "'"$id"'", "command": "get_state", "success": true, "data": {{"sessionId": "{session}", "model": {{"id": "id", "name": "model"}}, "thinkingLevel": "high", "isStreaming": false}}}}\n'"#
        );
        from_test_command("sh", &["-c", &script]).unwrap()
    }

    #[test]
    fn a_saved_chat_reads_back_as_turns() {
        let db_conn = setup_db_conn_v2();
        create_dummy_user(&db_conn.common, Some("did:key:xyz".to_owned()));
        let state: Arc<AppState> = AppState {
            agent_model: Mutex::new(Some("ada".to_owned())),
            ..AppState::for_tests()
        }
        .into();
        let mut parent = None;
        for (role, text) in [
            (Role::User, "capital of India?"),
            (Role::Assistant, "New Delhi"),
        ] {
            let save = SaveChatRequest {
                text: text.to_owned(),
                session_id: "old".to_owned(),
                role,
                parent_chat_id: parent,
            };
            parent = Some(
                do_save_chat(state.clone(), save, &db_conn.chat, &db_conn.common)
                    .unwrap()
                    .id,
            );
        }

        assert_eq!(
            load_chat_turns(&db_conn.chat, "old").unwrap(),
            ["User: capital of India?", "Assistant: New Delhi"]
        );
        assert!(matches!(
            load_chat_turns(&db_conn.chat, "gone"),
            Err(AppError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn resuming_goes_on_in_a_new_pi_session_under_the_chats_own_id() {
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(fake_pi_with_session("pi-2"))),
            ..AppState::for_tests()
        });

        let res = do_resume_session(
            state.clone(),
            create_test_agent,
            MockProvider {
                tmp_path: tempdir().unwrap().path().to_path_buf(),
            },
            || None,
            None,
            "old".to_owned(),
            "User: hi".to_owned(),
        )
        .await
        .into_response();
        assert_eq!(res.status(), StatusCode::OK);
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert!(
            String::from_utf8(body.to_vec())
                .unwrap()
                .contains(r#""id":"old""#)
        );

        let resumed = state.resumed_chat.lock().unwrap();
        let resumed = resumed.as_ref().unwrap();
        assert_eq!(
            (resumed.pi_session_id.as_str(), resumed.chat_id.as_str()),
            ("pi-2", "old")
        );
        assert_eq!(resumed.pending_history.as_deref(), Some("User: hi"));
    }

    #[test]
    fn a_long_chat_resumes_with_its_newest_turns() {
        let turns =
            ["User: one", "Assistant: two\n\nin two parts", "User: three"].map(String::from);
        assert_eq!(newest_turns(&turns, 1000), turns.join(TURN_BREAK));
        assert_eq!(
            newest_turns(&turns, 45),
            "(Older messages are left out)\n\nAssistant: two\n\nin two parts\n\nUser: three"
        );
        assert_eq!(newest_turns(&[], 45), "");
    }

    #[tokio::test]
    async fn a_streaming_reply_holds_off_a_resume() {
        let state = Arc::new(AppState::for_tests());
        let _streaming = state.agent.lock().await;

        let res = do_resume_session(
            state.clone(),
            create_test_agent,
            MockProvider {
                tmp_path: tempdir().unwrap().path().to_path_buf(),
            },
            || None,
            None,
            "old".to_owned(),
            "User: hi".to_owned(),
        )
        .await;
        assert!(matches!(res, Err(AppError::Conflict(_))));
        assert!(state.resumed_chat.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_new_chat_ends_the_resumed_one() {
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(fake_pi_with_session("pi-3"))),
            resumed_chat: Mutex::new(Some(ResumedChat {
                pi_session_id: "pi-2".to_owned(),
                chat_id: "old".to_owned(),
                pending_history: Some("User: hi".to_owned()),
            })),
            ..AppState::for_tests()
        });

        let res = do_create_session(
            state.clone(),
            create_test_agent,
            MockProvider {
                tmp_path: tempdir().unwrap().path().to_path_buf(),
            },
            || None,
            None,
        )
        .await;
        assert!(res.is_ok());
        assert!(state.resumed_chat.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn switching_between_local_and_remote_ports_restarts_the_agent() {
        let state = Arc::new(AppState {
            agent: AsyncMutex::new(Some(running_pi_started_with("be brief"))),
            agent_model: Mutex::new(Some("llama3.2".to_owned())),
            ..AppState::for_tests()
        });
        let provider = MockProvider {
            tmp_path: tempdir().unwrap().path().to_path_buf(),
        };
        let from_modelfile = Some(("llama3.2".to_owned(), "be brief".to_owned()));

        // running agent is on local port; requesting the remote port restarts it
        let res = do_create_session_on_port(
            state.clone(),
            create_test_agent,
            provider,
            || None,
            from_modelfile,
            REMOTE_BOUND_PORT,
        )
        .await;

        assert_eq!(session_id_in(res).await, "session_id");
        let agent = state.agent.lock().await;
        assert_eq!(agent.as_ref().unwrap().port, REMOTE_BOUND_PORT);
    }

    #[tokio::test]
    async fn remote_chats_take_the_hosts_pick_and_the_local_prompt() {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        let host = MockServer::start().await;
        let port = u32::from(host.address().port());
        let root = tempdir().unwrap();
        let provider = MockProvider {
            tmp_path: root.path().to_owned(),
        };
        let dir = root.path().join("modelfiles");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("gemma-4-e2b-gguf"),
            "FROM org/e2b:Q4_K_M\nSYSTEM local prompt\n",
        )
        .unwrap();
        fs::write(dir.join("gemma-4-12b-gguf"), "FROM org/12b:Q4_K_M\n").unwrap();

        Mock::given(method("GET"))
            .and(path("/ping"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "model": {"state":"none", "selected":"org/e2b:Q4_K_M", "system":"ignored"}
            })))
            .expect(2)
            .mount(&host)
            .await;
        let state = Arc::new(AppState::for_tests());
        let params = session_params(provider.clone(), None, port).await.unwrap();
        let picked = || Some("org/12b:Q4_K_M".into());
        do_create_session_on_port(
            state.clone(),
            create_test_agent,
            provider.clone(),
            picked,
            params,
            port,
        )
        .await
        .unwrap();
        assert_eq!(
            state.agent_model.lock().unwrap().as_deref(),
            Some("org/e2b:Q4_K_M")
        );
        assert_eq!(
            state.agent.lock().await.as_ref().unwrap().system_prompt,
            "local prompt"
        );

        *state.agent.lock().await = None;
        let params = session_params(provider.clone(), None, port).await.unwrap();
        do_resume_session_on_port(
            state.clone(),
            create_test_agent,
            provider,
            picked,
            params,
            port,
            "existing".into(),
            String::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            state.agent_model.lock().unwrap().as_deref(),
            Some("org/e2b:Q4_K_M")
        );
        assert_eq!(state.agent.lock().await.as_ref().unwrap().port, port);
    }

    #[tokio::test]
    async fn missing_or_unknown_remote_models_do_not_fall_back_to_the_local_default() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let host = MockServer::start().await;
        let port = u32::from(host.address().port());
        let root = tempdir().unwrap();
        let provider = MockProvider {
            tmp_path: root.path().to_owned(),
        };
        assert!(
            session_params(provider.clone(), None, PY_PORT)
                .await
                .unwrap()
                .is_none()
        );
        let explicit = session_params(provider.clone(), Some("FROM org/custom\n"), port)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(explicit.0, "org/custom");
        for model in [
            json!({"state":"none"}),
            json!({"selected":null}),
            json!({"selected":"org/unknown:Q4_K_M"}),
        ] {
            let _mock = Mock::given(path("/ping"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"model":model})))
                .expect(1)
                .mount_as_scoped(&host)
                .await;
            assert!(matches!(
                session_params(provider.clone(), None, port).await,
                Err(AppError::Conflict(_))
            ));
        }
        assert!(matches!(
            session_params(provider, None, port).await,
            Err(AppError::ServiceUnavailable(_))
        ));
    }

    #[test]
    fn new_session_request_defaults_remote_to_false_and_parses_true() {
        let default_req = new_session_request_from_body(b"").unwrap();
        assert!(!default_req.remote);

        let remote_req = new_session_request_from_body(br#"{"remote":true}"#).unwrap();
        assert!(remote_req.remote);
        assert!(remote_req.modelfile.is_none());
    }
}
