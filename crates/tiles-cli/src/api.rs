//! Calls to the Tiles daemon

use std::fmt;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url, header::CONTENT_TYPE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::sse::take_raw_events_bytes;

/// The running daemon's HTTP API, as the CLI calls it
#[derive(Debug, Clone)]
pub struct DaemonApi {
    client: Client,
    address: String,
}

/// Saved chat session
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Session {
    pub id: String,
    pub name: String,
}

/// A saved message in a session
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ChatMessage {
    pub content: String,
}

/// Saved messages and session metadata for `/resume`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct SessionChats {
    pub chats: Vec<ChatMessage>,
    pub sessions: Vec<Session>,
}

/// The ATmosphere account that is signed in
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AtprotoAccount {
    pub handle: String,
    pub did: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShareVisibility {
    /// Encrypted, with the key only in the link
    Private,
    Public,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShareOutcome {
    Shared { url: String },
    NotSignedIn,
    NoSuchSession,
}

#[derive(Deserialize)]
struct SharedLink {
    url: String,
}

/// One llama.cpp setting reported by the daemon
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct LlamaSetting {
    pub name: String,
    pub value: Option<Value>,
    pub default: String,
    #[serde(default)]
    pub choices: Vec<SettingChoice>,
    pub help: String,
}

/// One allowed value for a choice setting
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct SettingChoice {
    pub value: String,
}

#[derive(Deserialize)]
struct SettingsResponse {
    settings: Vec<LlamaSetting>,
}

/// What starting or stopping the inference server did
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ServerState {
    Started,
    AlreadyRunning,
    Stopped,
    NotRunning,
}

impl fmt::Display for ServerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Started => "Inference server started",
            Self::AlreadyRunning => "Inference server is already running",
            Self::Stopped => "Inference server stopped",
            Self::NotRunning => "Inference server is not running",
        })
    }
}

#[derive(Deserialize)]
struct ServerStateResponse {
    state: ServerState,
}

/// A linked peer device returned by the daemon
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct PeerDevice {
    pub user_id: String,
    pub username: Option<String>,
}

#[derive(Deserialize)]
struct CreatedToken {
    delegation_chain: String,
}

#[derive(Deserialize)]
struct SimpleMessage {
    message: String,
}

#[derive(Deserialize)]
struct NetworkStatus {
    is_network_running: bool,
}

/// Local root account stored by the daemon
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LocalAccount {
    pub id: String,
    pub nickname: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CreateAccountOutcome {
    Created(LocalAccount),
    AlreadyExists(String),
}

/// check if daemon's web UI is serving or its port was already taken
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum WebUiState {
    Serving { url: String },
    PortInUse { reason: String },
}

#[derive(Deserialize)]
struct InferenceDaemonResponse {
    daemon: bool,
}

#[derive(Deserialize)]
struct DataPathResponse {
    path: String,
}

/// Model identity reported by the daemon's running agent
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AgentModelInfo {
    pub id: String,
    pub name: String,
}

/// Current state of the daemon's running agent
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentState {
    pub model: AgentModelInfo,
    pub thinking_level: String,
    pub is_streaming: bool,
    pub session_id: String,
}

/// A skill loaded by the daemon's agent
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
}

/// Streamed events emitted by `POST /v1/tilekit/agent/prompt`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptEvent {
    TextStart,
    TextDelta(String),
    TextEnd,
    ThinkingStart,
    ThinkingDelta(String),
    ThinkingEnd,
    ToolcallStart,
    ToolcallDelta(String),
    ToolcallEnd,
    TurnEnd,
    AgentSettled,
    SaveFailed(String),
    Error(String),
}

#[derive(Deserialize)]
struct SessionIdResponse {
    id: String,
}

#[derive(Deserialize)]
struct ThinkingLevelResponse {
    level: String,
}

#[derive(Deserialize)]
struct SkillsResponse {
    skills: Vec<Skill>,
}

/// Header required by daemon download SSE streams when `pause_on_close=true`
pub(crate) const CLIENT_HEADER: &str = "x-tiles-client";

/// Remote inference sharing status returned by the daemon
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RemoteInferenceStatus {
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, Default)]
pub struct RemoteInferenceShare {
    pub handle: Option<String>,
    pub expire_time_from_now: Option<u64>,
}

/// Outcome of asking the daemon to load a model into the local inference server
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelLoadOutcome {
    Loaded {
        model: String,
        warnings: Vec<String>,
    },
    NeedsDownload {
        model: String,
    },
}

/// Progress state streamed by `/v1/tilekit/model/download`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum ModelDownloadState {
    Idle,
    Downloading {
        done: u64,
        total: u64,
        #[allow(dead_code)]
        bytes_per_sec: u64,
    },
    Verifying {
        done: u64,
        total: u64,
    },
    Paused {
        #[allow(dead_code)]
        done: u64,
        #[allow(dead_code)]
        total: u64,
    },
    Done,
    Failed {
        reason: String,
    },
}

/// Progress state streamed by `/v1/tilekit/engine/download`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum EngineInstallState {
    Idle,
    Downloading {
        engine: String,
        done: u64,
        total: u64,
        #[allow(dead_code)]
        bytes_per_sec: u64,
    },
    Unpacking {
        #[allow(dead_code)]
        engine: String,
    },
    Checking {
        engine: String,
    },
    Paused {
        #[allow(dead_code)]
        engine: String,
        #[allow(dead_code)]
        done: u64,
        #[allow(dead_code)]
        total: u64,
    },
    Done {
        engine: String,
    },
    Failed {
        #[allow(dead_code)]
        engine: String,
        reason: String,
    },
}

impl DaemonApi {
    /// `address` is where the daemon listens, like `http://127.0.0.1:1729`
    pub fn new(client: Client, address: String) -> Self {
        Self { client, address }
    }

    pub(crate) async fn fetch_sessions(&self) -> Result<Vec<Session>> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/session/list", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    /// `None` when no session with `session_id` exists
    pub(crate) async fn fetch_session_chats(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionChats>> {
        let res = self
            .client
            .get(self.session_chats_url(session_id)?)
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response_data(res).await.map(Some)
    }

    /// `None` when nobody is signed in
    pub(crate) async fn fetch_signed_in_account(&self) -> Result<Option<AtprotoAccount>> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/atproto/status", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response_data(res).await.map(Some)
    }

    pub(crate) async fn share_session(
        &self,
        session_id: &str,
        visibility: ShareVisibility,
    ) -> Result<ShareOutcome> {
        let is_private = visibility == ShareVisibility::Private;
        let res = self
            .client
            .post(self.share_session_url(session_id)?)
            .json(&json!({ "is_private": is_private }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        match res.status() {
            StatusCode::FORBIDDEN => Ok(ShareOutcome::NotSignedIn),
            StatusCode::NOT_FOUND => Ok(ShareOutcome::NoSuchSession),
            _ => {
                let link: SharedLink = response_data(res).await?;
                Ok(ShareOutcome::Shared { url: link.url })
            }
        }
    }

    // the id is typed by the user, so it's kept as one part of the path
    fn share_session_url(&self, session_id: &str) -> Result<Url> {
        let mut url = Url::parse(&self.address)?;
        url.path_segments_mut()
            .map_err(|_| anyhow!("{} is not an address to call", self.address))?
            .extend(["v1", "tilekit", "atproto", "share-session", session_id]);
        Ok(url)
    }

    fn session_chats_url(&self, session_id: &str) -> Result<Url> {
        let mut url = Url::parse(&self.address)?;
        url.path_segments_mut()
            .map_err(|_| anyhow!("{} is not an address to call", self.address))?
            .extend(["v1", "tilekit", "session", session_id, "chats"]);
        Ok(url)
    }

    pub(crate) async fn fetch_llama_settings(&self) -> Result<Vec<LlamaSetting>> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/config/llama", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SettingsResponse = response_data(res).await?;
        Ok(response.settings)
    }

    pub(crate) async fn set_llama_settings(
        &self,
        values: &Map<String, Value>,
    ) -> Result<Vec<LlamaSetting>> {
        let res = self
            .post_json("/v1/tilekit/config/llama/set", &json!({ "values": values }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SettingsResponse = response_data(res).await?;
        Ok(response.settings)
    }

    pub(crate) async fn reset_llama_settings(
        &self,
        names: &[String],
        all: bool,
    ) -> Result<Vec<LlamaSetting>> {
        let res = self
            .post_json(
                "/v1/tilekit/config/llama/reset",
                &json!({ "names": names, "all": all }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SettingsResponse = response_data(res).await?;
        Ok(response.settings)
    }

    pub(crate) async fn logout_atproto(&self) -> Result<AtprotoAccount> {
        let res = self
            .post_empty("/v1/tilekit/atproto/logout")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn start_server(&self) -> Result<ServerState> {
        let res = self
            .post_empty("/v1/tilekit/server/start")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: ServerStateResponse = response_data(res).await?;
        Ok(response.state)
    }

    pub(crate) async fn stop_server(&self) -> Result<ServerState> {
        let res = self
            .post_empty("/v1/tilekit/server/stop")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: ServerStateResponse = response_data(res).await?;
        Ok(response.state)
    }

    pub(crate) async fn create_link_token(&self, aud_did: &str) -> Result<String> {
        let res = self
            .post_json(
                "/v1/tilekit/authz/create-token",
                &json!({
                    "aud_did": aud_did,
                    "capability": { "type": "all" },
                    "aud_nickname": Value::Null,
                    "expiration_from_now_secs": 86400 * 365
                }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let created: CreatedToken = response_data(res).await?;
        Ok(created.delegation_chain)
    }

    pub(crate) async fn add_link_token(
        &self,
        delegated_token: &str,
        issuer_nickname: Option<&str>,
    ) -> Result<()> {
        let res = self
            .post_json(
                "/v1/tilekit/authz/add-token",
                &json!({
                    "delegated_token": delegated_token,
                    "issuer_nickname": issuer_nickname,
                }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let _: Value = response_data(res).await?;
        Ok(())
    }

    pub(crate) async fn link_device(&self, token: &str) -> Result<String> {
        let res = self
            .post_json("/v1/tilekit/net/link-device", &json!({ "token": token }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    pub(crate) async fn list_linked_devices(&self) -> Result<Vec<PeerDevice>> {
        let res = self
            .post_empty("/v1/tilekit/peers/list-linked-devices")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn revoke_peer(&self, peer_did: &str) -> Result<String> {
        let res = self
            .post_json("/v1/tilekit/peers/revoke", &json!({ "peer_did": peer_did }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    pub(crate) async fn start_network(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/net/start-network")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    pub(crate) async fn stop_network(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/net/stop-network")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    pub(crate) async fn fetch_network_status(&self) -> Result<bool> {
        let res = self
            .post_empty("/v1/tilekit/net/status")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: NetworkStatus = response_data(res).await?;
        Ok(response.is_network_running)
    }

    pub(crate) async fn sync_with_device(&self, handle: &str) -> Result<String> {
        let res = self
            .post_json(
                "/v1/tilekit/net/sync-with-device",
                &json!({ "handle": handle }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// `None` when no local account has been created yet
    pub(crate) async fn fetch_local_account(&self) -> Result<Option<LocalAccount>> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/account/status", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response_data(res).await.map(Some)
    }

    pub(crate) async fn create_local_account(
        &self,
        nickname: Option<&str>,
    ) -> Result<CreateAccountOutcome> {
        let res = self
            .post_json(
                "/v1/tilekit/account/create",
                &json!({ "nickname": nickname }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if res.status() == StatusCode::CONFLICT {
            let body: Value = res
                .json()
                .await
                .context("The Tiles daemon didn't answer in JSON")?;
            let reason = body["reason"]
                .as_str()
                .unwrap_or("Local Identity already exists")
                .to_owned();
            return Ok(CreateAccountOutcome::AlreadyExists(reason));
        }
        response_data(res).await.map(CreateAccountOutcome::Created)
    }

    /// `None` when no local account has been created yet
    pub(crate) async fn set_local_account_nickname(
        &self,
        nickname: &str,
    ) -> Result<Option<LocalAccount>> {
        let res = self
            .post_json(
                "/v1/tilekit/account/set-nickname",
                &json!({ "nickname": nickname }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        response_data(res).await.map(Some)
    }

    pub(crate) async fn fetch_web_ui_state(&self) -> Result<WebUiState> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/ui", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn fetch_inference_daemon(&self) -> Result<bool> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/config/inference", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: InferenceDaemonResponse = response_data(res).await?;
        Ok(response.daemon)
    }

    pub(crate) async fn set_inference_daemon(&self, daemon: bool) -> Result<bool> {
        let res = self
            .post_json("/v1/tilekit/config/inference", &json!({ "daemon": daemon }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: InferenceDaemonResponse = response_data(res).await?;
        Ok(response.daemon)
    }

    pub(crate) async fn fetch_data_path(&self) -> Result<String> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/config/data/path", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: DataPathResponse = response_data(res).await?;
        Ok(response.path)
    }

    pub(crate) async fn set_data_path(&self, path: &str) -> Result<String> {
        let res = self
            .post_json("/v1/tilekit/config/data/set-path", &json!({ "path": path }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Starts the daemon's agent if it isn't running yet
    pub async fn start_agent(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/agent/start")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Ends the daemon agent's current session gracefully
    pub async fn end_agent_session(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/agent/end_session")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Reads the running agent's current model, thinking level, and session id
    pub async fn fetch_agent_state(&self) -> Result<AgentState> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/agent/state", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    /// Updates the running agent's thinking level, returning the level active afterwards
    pub async fn set_thinking_level(&self, level: &str) -> Result<String> {
        let res = self
            .post_json(
                "/v1/tilekit/agent/thinking-level",
                &json!({ "level": level }),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: ThinkingLevelResponse = response_data(res).await?;
        Ok(response.level)
    }

    /// Lists the skills loaded by the running agent
    pub async fn fetch_skills(&self) -> Result<Vec<Skill>> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/agent/skills", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SkillsResponse = response_data(res).await?;
        Ok(response.skills)
    }

    /// Starts a fresh chat session in the daemon, optionally from raw Modelfile text.
    /// Set `remote` to route Pi to the remote inference proxy port.
    pub async fn create_session(&self, modelfile: Option<&str>, remote: bool) -> Result<String> {
        let mut body = Map::new();
        if let Some(text) = modelfile {
            body.insert("modelfile".to_owned(), Value::String(text.to_owned()));
        }
        if remote {
            body.insert("remote".to_owned(), Value::Bool(true));
        }
        let res = self
            .post_json("/v1/tilekit/session/new", &Value::Object(body))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SessionIdResponse = response_data(res).await?;
        Ok(response.id)
    }

    /// Resumes an existing chat session in the daemon, optionally overriding the Modelfile
    pub async fn resume_session(
        &self,
        session_id: &str,
        modelfile: Option<&str>,
        remote: bool,
    ) -> Result<String> {
        let mut body = Map::new();
        body.insert(
            "session_id".to_owned(),
            Value::String(session_id.to_owned()),
        );
        if let Some(text) = modelfile {
            body.insert("modelfile".to_owned(), Value::String(text.to_owned()));
        }
        if remote {
            body.insert("remote".to_owned(), Value::Bool(true));
        }
        let res = self
            .post_json("/v1/tilekit/session/resume", &Value::Object(body))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SessionIdResponse = response_data(res).await?;
        Ok(response.id)
    }

    /// Loads the picked or supplied model into the local inference server
    pub async fn load_model(&self, modelfile: Option<&str>) -> Result<ModelLoadOutcome> {
        let body = match modelfile {
            Some(text) => json!({ "modelfile": text }),
            None => json!({}),
        };
        let res = self
            .post_json("/v1/tilekit/model/load", &body)
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn start_model_download(&self, model: &str) -> Result<ModelDownloadState> {
        let res = self
            .post_json("/v1/tilekit/model/download", &json!({ "model": model }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn open_model_download_stream(&self, model: &str) -> Result<Response> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/model/download", self.address))
            .header(CLIENT_HEADER, "cli")
            .query(&[("model", model), ("pause_on_close", "true")])
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        ensure_stream_ok(res, "The Tiles daemon refused the download").await
    }

    pub(crate) async fn fetch_engine_status(&self) -> Result<Value> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/engine/status", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn select_engine(&self, engine: &str) -> Result<()> {
        let res = self
            .post_json("/v1/tilekit/engine/select", &json!({ "engine": engine }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let _: Value = response_data(res).await?;
        Ok(())
    }

    pub(crate) async fn start_engine_download(&self) -> Result<EngineInstallState> {
        let res = self
            .post_json("/v1/tilekit/engine/download", &json!({}))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    pub(crate) async fn open_engine_download_stream(&self) -> Result<Response> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/engine/download", self.address))
            .header(CLIENT_HEADER, "cli")
            .query(&[("pause_on_close", "true")])
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        ensure_stream_ok(res, "The Tiles daemon refused the engine download").await
    }

    /// Sends a prompt to the daemon agent and streams parsed SSE events to `on_event`
    pub async fn stream_prompt(
        &self,
        message: &str,
        mut on_event: impl FnMut(PromptEvent),
    ) -> Result<()> {
        let res = self
            .post_json("/v1/tilekit/agent/prompt", &json!({ "message": message }))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        if !res.status().is_success() {
            let body: Value = res.json().await.unwrap_or_default();
            let reason = body["reason"]
                .as_str()
                .unwrap_or("The Tiles daemon refused the prompt");
            bail!("{reason}");
        }

        let mut res = res;
        let mut pending = Vec::new();
        while let Some(chunk) = res.chunk().await? {
            pending.extend_from_slice(&chunk);
            for (name, raw) in take_raw_events_bytes(&mut pending) {
                if let Some(event) = parse_prompt_event(&name, &raw) {
                    on_event(event);
                }
            }
        }
        Ok(())
    }

    /// Starts sharing local inference over the P2P network, returning the peer ticket
    pub async fn share_remote_inference(&self, params: RemoteInferenceShare) -> Result<String> {
        let params_json =
            serde_json::to_value(params).context("Failed to parse the remote inference params")?;
        let res = self
            .post_json("/v1/tilekit/net/inference/share", &params_json)
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Stops sharing local inference over the P2P network
    pub async fn unshare_remote_inference(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/net/inference/unshare")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Reads whether local inference is currently shared and its ticket
    pub async fn fetch_remote_inference_status(&self) -> Result<RemoteInferenceStatus> {
        let res = self
            .client
            .get(format!("{}/v1/tilekit/net/inference/status", self.address))
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        response_data(res).await
    }

    /// Disconnects the active remote inference client session
    pub async fn disconnect_remote_inference(&self) -> Result<String> {
        let res = self
            .post_empty("/v1/tilekit/net/inference/disconnect")
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;
        let response: SimpleMessage = response_data(res).await?;
        Ok(response.message)
    }

    /// Connects to a peer's shared inference over the daemon's SSE stream, waiting for
    /// `connected` and keeping the stream task alive until the caller aborts it
    pub async fn connect_remote_inference(
        &self,
        connect_param: &str,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let response = self
            .post_json(
                "/v1/tilekit/net/inference/connect",
                &json!({ "connect_param": connect_param}),
            )
            .send()
            .await
            .context("Could not reach the Tiles daemon")?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            let reason = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|v| v["reason"].as_str().map(str::to_owned));
            match reason {
                Some(reason) => bail!("{reason}"),
                None => bail!("Remote inference connection failed ({status}): {body}"),
            }
        }

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<()>>();
        let task = tokio::spawn(async move {
            let mut response = response;
            let mut pending = Vec::new();
            let mut ready_tx = Some(ready_tx);

            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        pending.extend_from_slice(&chunk);
                        for (name, raw) in take_raw_events_bytes(&mut pending) {
                            match name.as_str() {
                                "connected" => {
                                    if let Some(tx) = ready_tx.take() {
                                        let _ = tx.send(Ok(()));
                                    }
                                }
                                "error" => {
                                    let message = parse_remote_error(&raw);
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

    pub(crate) fn post_json(&self, path: &str, body: &Value) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.address))
            .json(body)
    }

    fn post_empty(&self, path: &str) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.address))
            .header(CONTENT_TYPE, "application/json")
    }
}

fn parse_remote_error(raw: &str) -> String {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return if raw.is_empty() {
            "Remote inference failed".to_owned()
        } else {
            raw.to_owned()
        };
    };
    let reason = data["reason"].as_str().unwrap_or("Remote inference failed");
    let detail = data["detail"].as_str().unwrap_or_default();
    if detail.is_empty() {
        reason.to_owned()
    } else {
        format!("{reason}: {detail}")
    }
}

fn parse_prompt_event(name: &str, raw: &str) -> Option<PromptEvent> {
    match name {
        "message_update" => {
            let value: Value = serde_json::from_str(raw).ok()?;
            let event = value.get("assistantMessageEvent")?;
            let kind = event.get("type")?.as_str()?;
            let delta = event
                .get("delta")
                .and_then(Value::as_str)
                .map(str::to_owned);
            match kind {
                "text_start" => Some(PromptEvent::TextStart),
                "text_delta" => delta.map(PromptEvent::TextDelta),
                "text_end" => Some(PromptEvent::TextEnd),
                "thinking_start" => Some(PromptEvent::ThinkingStart),
                "thinking_delta" => delta.map(PromptEvent::ThinkingDelta),
                "thinking_end" => Some(PromptEvent::ThinkingEnd),
                "toolcall_start" => Some(PromptEvent::ToolcallStart),
                "toolcall_delta" => delta.map(PromptEvent::ToolcallDelta),
                "toolcall_end" => Some(PromptEvent::ToolcallEnd),
                _ => None,
            }
        }
        "turn_end" => Some(PromptEvent::TurnEnd),
        "agent_settled" => Some(PromptEvent::AgentSettled),
        "save_failed" => {
            let reason = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v["reason"].as_str().map(str::to_owned))
                .unwrap_or_else(|| raw.to_owned());
            Some(PromptEvent::SaveFailed(reason))
        }
        "error" => {
            let reason = serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v["reason"].as_str().map(str::to_owned))
                .unwrap_or_else(|| raw.to_owned());
            Some(PromptEvent::Error(reason))
        }
        _ => None,
    }
}

async fn ensure_stream_ok(res: Response, fallback: &str) -> Result<Response> {
    if res.status().is_success() {
        return Ok(res);
    }
    let body: Value = res.json().await.unwrap_or_default();
    let reason = body["reason"].as_str().unwrap_or(fallback);
    bail!("{reason}");
}

async fn response_data<T: DeserializeOwned>(res: Response) -> Result<T> {
    let ok = res.status().is_success();
    let mut body: Value = res
        .json()
        .await
        .context("The Tiles daemon didn't answer in JSON")?;
    if !ok {
        bail!(
            "{}",
            body["reason"]
                .as_str()
                .unwrap_or("The Tiles daemon refused it")
        );
    }
    Ok(serde_json::from_value(body["data"].take())?)
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, header, method, path},
    };

    use super::*;

    const SHARE_PATH: &str = "/v1/tilekit/atproto/share-session/abc";

    async fn daemon_answering(verb: &str, route: &str, status: u16, body: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        server
    }

    fn api_for(server: &MockServer) -> DaemonApi {
        DaemonApi::new(Client::new(), server.uri())
    }

    #[tokio::test]
    async fn sessions_are_read_from_the_daemons_answer() {
        // as the daemon sends it, with the fields the CLI doesn't use
        let server = daemon_answering(
            "GET",
            "/v1/tilekit/session/list",
            200,
            json!({
                "status": "success",
                "data": [
                    {
                        "id": "019a2b6e-0000-7000-8000-000000000002",
                        "name": "what is 2+2",
                        "created_at": 1763540000,
                        "creator_id": "did:key:abc",
                        "snapshot": null
                    },
                    {
                        "id": "019a2b6e-0000-7000-8000-000000000001",
                        "name": "hello",
                        "created_at": 1763530000,
                        "creator_id": "did:key:abc",
                        "snapshot": "{}"
                    }
                ]
            }),
        )
        .await;

        let sessions = api_for(&server).fetch_sessions().await.unwrap();

        assert_eq!(
            sessions,
            vec![
                Session {
                    id: "019a2b6e-0000-7000-8000-000000000002".to_owned(),
                    name: "what is 2+2".to_owned(),
                },
                Session {
                    id: "019a2b6e-0000-7000-8000-000000000001".to_owned(),
                    name: "hello".to_owned(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn session_chats_are_read_and_missing_session_is_none() {
        let route = "/v1/tilekit/session/abc/chats";
        let server = daemon_answering(
            "GET",
            route,
            200,
            json!({
                "status": "success",
                "data": {
                    "chats": [
                        { "id": "c1", "content": "hi", "role": "user" },
                        { "id": "c2", "content": "hello", "role": "assistant" }
                    ],
                    "sessions": [
                        { "id": "abc", "name": "hi", "created_at": 1, "creator_id": "did:key:a", "snapshot": "{}" }
                    ]
                }
            }),
        )
        .await;

        let loaded = api_for(&server)
            .fetch_session_chats("abc")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.chats.len(), 2);
        assert_eq!(loaded.chats[1].content, "hello");
        assert_eq!(
            loaded.sessions[0],
            Session {
                id: "abc".to_owned(),
                name: "hi".to_owned(),
            }
        );

        let missing = daemon_answering(
            "GET",
            route,
            404,
            json!({ "status": "failed", "reason": "No session abc" }),
        )
        .await;
        assert_eq!(
            api_for(&missing).fetch_session_chats("abc").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_refusal_gives_the_daemons_reason() {
        let server = daemon_answering(
            "GET",
            "/v1/tilekit/session/list",
            500,
            json!({ "status": "failed", "reason": "database is locked" }),
        )
        .await;

        let err = api_for(&server).fetch_sessions().await.unwrap_err();

        assert_eq!(err.to_string(), "database is locked");
    }

    #[tokio::test]
    async fn a_daemon_that_is_not_running_is_reported() {
        let api = DaemonApi::new(Client::new(), "http://127.0.0.1:1".to_owned());

        let err = api.fetch_sessions().await.unwrap_err();

        assert_eq!(err.to_string(), "Could not reach the Tiles daemon");
    }

    #[tokio::test]
    async fn the_signed_in_account_is_read_and_nobody_signed_in_is_none() {
        let route = "/v1/tilekit/atproto/status";
        let signed_in = json!({
            "status": "success",
            "data": { "handle": "alice.test", "did": "did:plc:alice" }
        });
        let server = daemon_answering("GET", route, 200, signed_in).await;
        let account = api_for(&server).fetch_signed_in_account().await.unwrap();
        assert_eq!(
            account,
            Some(AtprotoAccount {
                handle: "alice.test".to_owned(),
                did: "did:plc:alice".to_owned(),
            })
        );

        let nobody = json!({ "status": "failed", "reason": "Not logged-in" });
        let server = daemon_answering("GET", route, 404, nobody).await;
        let account = api_for(&server).fetch_signed_in_account().await.unwrap();
        assert_eq!(account, None);
    }

    #[tokio::test]
    async fn a_share_sends_the_private_choice_and_reads_the_link() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(SHARE_PATH))
            .and(body_json(json!({ "is_private": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "url": "https://tiles.run/share/abc", "is_private": true }
            })))
            .mount(&server)
            .await;

        let outcome = api_for(&server)
            .share_session("abc", ShareVisibility::Private)
            .await
            .unwrap();

        assert_eq!(
            outcome,
            ShareOutcome::Shared {
                url: "https://tiles.run/share/abc".to_owned()
            }
        );
    }

    #[tokio::test]
    async fn a_share_without_a_sign_in_or_a_session_is_told_apart() {
        let refusal = |reason: &str| json!({ "status": "failed", "reason": reason });

        let server = daemon_answering("POST", SHARE_PATH, 403, refusal("Sign in first")).await;
        let outcome = api_for(&server)
            .share_session("abc", ShareVisibility::Public)
            .await
            .unwrap();
        assert_eq!(outcome, ShareOutcome::NotSignedIn);

        let server = daemon_answering("POST", SHARE_PATH, 404, refusal("No chat abc")).await;
        let outcome = api_for(&server)
            .share_session("abc", ShareVisibility::Public)
            .await
            .unwrap();
        assert_eq!(outcome, ShareOutcome::NoSuchSession);
    }

    #[tokio::test]
    async fn a_failed_share_gives_the_daemons_reason() {
        let server = daemon_answering(
            "POST",
            SHARE_PATH,
            500,
            json!({ "status": "failed", "reason": "The PDS refused the record" }),
        )
        .await;

        let err = api_for(&server)
            .share_session("abc", ShareVisibility::Public)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "The PDS refused the record");
    }

    #[test]
    fn a_typed_session_id_cannot_reach_another_route() {
        let api = DaemonApi::new(Client::new(), "http://127.0.0.1:1729".to_owned());

        let url = api.share_session_url("../logout").unwrap();
        assert_eq!(url.path(), "/v1/tilekit/atproto/share-session/..%2Flogout");

        let chats_url = api.session_chats_url("../list").unwrap();
        assert_eq!(chats_url.path(), "/v1/tilekit/session/..%2Flist/chats");
    }

    #[tokio::test]
    async fn llama_settings_are_read_from_the_daemons_answer() {
        let server = daemon_answering(
            "GET",
            "/v1/tilekit/config/llama",
            200,
            json!({
                "status": "success",
                "data": {
                    "settings": [
                        {
                            "name": "context_length",
                            "label": "Context length",
                            "value": 65536,
                            "default": "65536",
                            "kind": "number",
                            "min": 4096,
                            "help": "Max context size"
                        },
                        {
                            "name": "load_mode",
                            "label": "Load mode",
                            "value": null,
                            "default": "auto",
                            "kind": "choice",
                            "choices": [
                                { "value": "auto", "label": "Auto" },
                                { "value": "mmap", "label": "Memory map" }
                            ],
                            "help": "How the model is loaded"
                        }
                    ]
                }
            }),
        )
        .await;

        let settings = api_for(&server).fetch_llama_settings().await.unwrap();

        assert_eq!(
            settings,
            vec![
                LlamaSetting {
                    name: "context_length".to_owned(),
                    value: Some(json!(65536)),
                    default: "65536".to_owned(),
                    choices: vec![],
                    help: "Max context size".to_owned(),
                },
                LlamaSetting {
                    name: "load_mode".to_owned(),
                    value: None,
                    default: "auto".to_owned(),
                    choices: vec![
                        SettingChoice {
                            value: "auto".to_owned(),
                        },
                        SettingChoice {
                            value: "mmap".to_owned(),
                        },
                    ],
                    help: "How the model is loaded".to_owned(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn set_and_reset_llama_settings_send_their_bodies() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/llama/set"))
            .and(body_json(json!({ "values": { "flash_attn": "false" } })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "settings": [{
                        "name": "flash_attn",
                        "value": false,
                        "default": "true",
                        "help": "Flash attention"
                    }]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/llama/reset"))
            .and(body_json(json!({ "names": ["flash_attn"], "all": false })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "settings": [{
                        "name": "flash_attn",
                        "value": null,
                        "default": "true",
                        "help": "Flash attention"
                    }]
                }
            })))
            .mount(&server)
            .await;

        let mut values = Map::new();
        values.insert("flash_attn".to_owned(), json!("false"));
        let updated = api_for(&server).set_llama_settings(&values).await.unwrap();
        assert_eq!(updated[0].value, Some(json!(false)));

        let reset = api_for(&server)
            .reset_llama_settings(&["flash_attn".to_owned()], false)
            .await
            .unwrap();
        assert_eq!(reset[0].value, None);
    }

    #[tokio::test]
    async fn atproto_logout_sends_json_content_type_and_reads_account() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/atproto/logout"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "handle": "alice.test", "did": "did:plc:alice" }
            })))
            .mount(&server)
            .await;

        let account = api_for(&server).logout_atproto().await.unwrap();
        assert_eq!(
            account,
            AtprotoAccount {
                handle: "alice.test".to_owned(),
                did: "did:plc:alice".to_owned(),
            }
        );

        let not_signed_in = daemon_answering(
            "POST",
            "/v1/tilekit/atproto/logout",
            404,
            json!({ "status": "failed", "reason": "No ATmosphere account is signed in" }),
        )
        .await;
        let err = api_for(&not_signed_in).logout_atproto().await.unwrap_err();
        assert_eq!(err.to_string(), "No ATmosphere account is signed in");
    }

    #[tokio::test]
    async fn server_start_and_stop_send_json_content_type_and_read_state() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/server/start"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "already_running" }
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/server/stop"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "stopped" }
            })))
            .mount(&server)
            .await;

        assert_eq!(
            api_for(&server).start_server().await.unwrap(),
            ServerState::AlreadyRunning
        );
        assert_eq!(
            api_for(&server).stop_server().await.unwrap(),
            ServerState::Stopped
        );

        let port_in_use = daemon_answering(
            "POST",
            "/v1/tilekit/server/start",
            409,
            json!({ "status": "failed", "reason": "Port 6969 is in use by another process" }),
        )
        .await;
        let err = api_for(&port_in_use).start_server().await.unwrap_err();
        assert_eq!(err.to_string(), "Port 6969 is in use by another process");
    }

    #[tokio::test]
    async fn link_and_peer_routes_send_expected_bodies_and_read_answers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/authz/create-token"))
            .and(body_json(json!({
                "aud_did": "did:key:peer",
                "capability": { "type": "all" },
                "aud_nickname": null,
                "expiration_from_now_secs": 86400 * 365
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "delegation_chain": "delegated-token", "cid": "bafy-token" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/authz/add-token"))
            .and(body_json(json!({
                "delegated_token": "delegated-token",
                "issuer_nickname": "laptop"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "token": "delegated-token" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/link-device"))
            .and(body_json(json!({ "token": "delegated-token" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Device linked" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/peers/list-linked-devices"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": [{
                    "id": "u1",
                    "user_id": "did:key:peer",
                    "username": "laptop",
                    "account_type": "PEER"
                }]
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/peers/revoke"))
            .and(body_json(json!({ "peer_did": "did:key:peer" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Successfully revoked" }
            })))
            .mount(&server)
            .await;

        let api = api_for(&server);
        assert_eq!(
            api.create_link_token("did:key:peer").await.unwrap(),
            "delegated-token"
        );
        api.add_link_token("delegated-token", Some("laptop"))
            .await
            .unwrap();
        assert_eq!(
            api.link_device("delegated-token").await.unwrap(),
            "Device linked"
        );
        assert_eq!(
            api.list_linked_devices().await.unwrap(),
            vec![PeerDevice {
                user_id: "did:key:peer".to_owned(),
                username: Some("laptop".to_owned()),
            }]
        );
        assert_eq!(
            api.revoke_peer("did:key:peer").await.unwrap(),
            "Successfully revoked"
        );
    }

    #[tokio::test]
    async fn network_and_sync_routes_send_expected_requests_and_read_answers() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/start-network"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Started Tiles Network successfully" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/stop-network"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Stopped Tiles Network" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/status"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "is_network_running": true }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/sync-with-device"))
            .and(body_json(json!({ "handle": "laptop" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Sync completed" }
            })))
            .mount(&server)
            .await;

        let api = api_for(&server);
        assert_eq!(
            api.start_network().await.unwrap(),
            "Started Tiles Network successfully"
        );
        assert_eq!(api.stop_network().await.unwrap(), "Stopped Tiles Network");
        assert!(api.fetch_network_status().await.unwrap());
        assert_eq!(
            api.sync_with_device("laptop").await.unwrap(),
            "Sync completed"
        );
    }

    #[tokio::test]
    async fn local_account_status_create_and_set_nickname_work() {
        let account_json = json!({ "id": "did:key:root", "nickname": "alice" });
        let status_server = daemon_answering(
            "GET",
            "/v1/tilekit/account/status",
            200,
            json!({ "status": "success", "data": account_json }),
        )
        .await;
        assert_eq!(
            api_for(&status_server).fetch_local_account().await.unwrap(),
            Some(LocalAccount {
                id: "did:key:root".to_owned(),
                nickname: "alice".to_owned(),
            })
        );

        let missing_server = daemon_answering(
            "GET",
            "/v1/tilekit/account/status",
            404,
            json!({ "status": "failed", "reason": "Not local account found, please create one" }),
        )
        .await;
        assert_eq!(
            api_for(&missing_server)
                .fetch_local_account()
                .await
                .unwrap(),
            None
        );

        let create_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/account/create"))
            .and(body_json(json!({ "nickname": "alice" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "did:key:root", "nickname": "alice" }
            })))
            .mount(&create_server)
            .await;
        assert_eq!(
            api_for(&create_server)
                .create_local_account(Some("alice"))
                .await
                .unwrap(),
            CreateAccountOutcome::Created(LocalAccount {
                id: "did:key:root".to_owned(),
                nickname: "alice".to_owned(),
            })
        );

        let conflict_server = daemon_answering(
            "POST",
            "/v1/tilekit/account/create",
            409,
            json!({ "status": "failed", "reason": "Local Identity exists with id: did:key:root" }),
        )
        .await;
        assert_eq!(
            api_for(&conflict_server)
                .create_local_account(None)
                .await
                .unwrap(),
            CreateAccountOutcome::AlreadyExists(
                "Local Identity exists with id: did:key:root".to_owned()
            )
        );

        let nick_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/account/set-nickname"))
            .and(body_json(json!({ "nickname": "bob" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "did:key:root", "nickname": "bob" }
            })))
            .mount(&nick_server)
            .await;
        assert_eq!(
            api_for(&nick_server)
                .set_local_account_nickname("bob")
                .await
                .unwrap(),
            Some(LocalAccount {
                id: "did:key:root".to_owned(),
                nickname: "bob".to_owned(),
            })
        );

        let missing_nick = daemon_answering(
            "POST",
            "/v1/tilekit/account/set-nickname",
            404,
            json!({ "status": "failed", "reason": "Not local account found, please create one" }),
        )
        .await;
        assert_eq!(
            api_for(&missing_nick)
                .set_local_account_nickname("bob")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn web_ui_inference_daemon_and_data_path_routes_work() {
        let serving = daemon_answering(
            "GET",
            "/v1/tilekit/ui",
            200,
            json!({
                "status": "success",
                "data": { "state": "serving", "url": "http://127.0.0.1:1730" }
            }),
        )
        .await;
        assert_eq!(
            api_for(&serving).fetch_web_ui_state().await.unwrap(),
            WebUiState::Serving {
                url: "http://127.0.0.1:1730".to_owned(),
            }
        );

        let busy = daemon_answering(
            "GET",
            "/v1/tilekit/ui",
            200,
            json!({
                "status": "success",
                "data": { "state": "port_in_use", "reason": "Port 1730 is in use" }
            }),
        )
        .await;
        assert_eq!(
            api_for(&busy).fetch_web_ui_state().await.unwrap(),
            WebUiState::PortInUse {
                reason: "Port 1730 is in use".to_owned(),
            }
        );

        let config_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/inference"))
            .and(body_json(json!({ "daemon": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "daemon": true }
            })))
            .mount(&config_server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/config/data/set-path"))
            .and(body_json(json!({ "path": "/tmp/tiles-data" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "path": "/tmp/tiles-data",
                    "message": "Memory path set successfully at /tmp/tiles-data"
                }
            })))
            .mount(&config_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/data/path"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "path": "/tmp/tiles-data" }
            })))
            .mount(&config_server)
            .await;

        let api = api_for(&config_server);
        assert!(api.set_inference_daemon(true).await.unwrap());
        assert_eq!(api.fetch_data_path().await.unwrap(), "/tmp/tiles-data");
        assert_eq!(
            api.set_data_path("/tmp/tiles-data").await.unwrap(),
            "Memory path set successfully at /tmp/tiles-data"
        );
    }

    #[tokio::test]
    async fn agent_and_session_routes_round_trip() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/start"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "started agent" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/end_session"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Successfully ended current session" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/tilekit/agent/state"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "model": { "id": "llama", "name": "Llama 3" },
                    "thinkingLevel": "medium",
                    "isStreaming": false,
                    "sessionId": "sess-1"
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/thinking-level"))
            .and(body_json(json!({ "level": "high" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "level": "high" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/tilekit/agent/skills"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "skills": [
                        { "name": "review", "description": "Review code changes" }
                    ]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/session/new"))
            .and(body_json(json!({ "modelfile": "FROM qwen" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "sess-new" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/session/resume"))
            .and(body_json(json!({ "session_id": "sess-old" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "sess-old" }
            })))
            .mount(&server)
            .await;

        let api = api_for(&server);
        assert_eq!(api.start_agent().await.unwrap(), "started agent");
        assert_eq!(
            api.end_agent_session().await.unwrap(),
            "Successfully ended current session"
        );
        assert_eq!(
            api.fetch_agent_state().await.unwrap(),
            AgentState {
                model: AgentModelInfo {
                    id: "llama".to_owned(),
                    name: "Llama 3".to_owned(),
                },
                thinking_level: "medium".to_owned(),
                is_streaming: false,
                session_id: "sess-1".to_owned(),
            }
        );
        assert_eq!(api.set_thinking_level("high").await.unwrap(), "high");
        assert_eq!(
            api.fetch_skills().await.unwrap(),
            vec![Skill {
                name: "review".to_owned(),
                description: "Review code changes".to_owned(),
            }]
        );
        assert_eq!(
            api.create_session(Some("FROM qwen"), false).await.unwrap(),
            "sess-new"
        );
        assert_eq!(
            api.resume_session("sess-old", None, false).await.unwrap(),
            "sess-old"
        );
    }

    #[tokio::test]
    async fn stream_prompt_parses_sse_updates_errors_and_settlement() {
        let server = MockServer::start().await;
        let sse_body = concat!(
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"thinking_start\"}}\n\n",
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"thinking_delta\",\"delta\":\"hmm\"}}\n\n",
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"thinking_end\"}}\n\n",
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"text_start\"}}\n\n",
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"text_delta\",\"delta\":\"hello\"}}\n\n",
            "event: turn_end\n",
            "data: {\"type\":\"turn_end\"}\n\n",
            "event: save_failed\n",
            "data: {\"type\":\"save_failed\",\"reason\":\"db locked\"}\n\n",
            "event: error\n",
            "data: Pi didn't take the prompt\n\n",
            "event: agent_settled\n",
            "data: {\"type\":\"agent_settled\"}\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/prompt"))
            .and(body_json(json!({ "message": "hi" })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let mut events = Vec::new();
        api_for(&server)
            .stream_prompt("hi", |event| events.push(event))
            .await
            .unwrap();

        assert_eq!(
            events,
            vec![
                PromptEvent::ThinkingStart,
                PromptEvent::ThinkingDelta("hmm".to_owned()),
                PromptEvent::ThinkingEnd,
                PromptEvent::TextStart,
                PromptEvent::TextDelta("hello".to_owned()),
                PromptEvent::TurnEnd,
                PromptEvent::SaveFailed("db locked".to_owned()),
                PromptEvent::Error("Pi didn't take the prompt".to_owned()),
                PromptEvent::AgentSettled,
            ]
        );
    }

    #[tokio::test]
    async fn stream_prompt_delivers_save_failed_after_agent_settled() {
        let server = MockServer::start().await;
        let sse_body = concat!(
            "event: message_update\n",
            "data: {\"type\":\"message_update\",\"assistantMessageEvent\":{\"type\":\"text_delta\",\"delta\":\"café\"}}\n\n",
            "event: agent_settled\n",
            "data: {\"type\":\"agent_settled\"}\n\n",
            "event: save_failed\n",
            "data: {\"type\":\"save_failed\",\"reason\":\"disk full\"}\n\n",
        );

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/prompt"))
            .and(body_json(json!({ "message": "hi" })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse_body),
            )
            .mount(&server)
            .await;

        let mut events = Vec::new();
        api_for(&server)
            .stream_prompt("hi", |event| events.push(event))
            .await
            .unwrap();

        assert_eq!(
            events,
            vec![
                PromptEvent::TextDelta("café".to_owned()),
                PromptEvent::AgentSettled,
                PromptEvent::SaveFailed("disk full".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn remote_inference_routes_round_trip() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/inference/share"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "ticket-123" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/v1/tilekit/net/inference/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "running": true, "ticket": "ticket-123" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/inference/unshare"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Remote inference unshared" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/inference/disconnect"))
            .and(header("content-type", "application/json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "Remote inference disconnected" }
            })))
            .mount(&server)
            .await;

        let api = api_for(&server);
        assert_eq!(
            api.share_remote_inference(RemoteInferenceShare::default())
                .await
                .unwrap(),
            "ticket-123"
        );
        assert_eq!(
            api.fetch_remote_inference_status().await.unwrap(),
            RemoteInferenceStatus { running: true }
        );
        assert_eq!(
            api.unshare_remote_inference().await.unwrap(),
            "Remote inference unshared"
        );
        assert_eq!(
            api.disconnect_remote_inference().await.unwrap(),
            "Remote inference disconnected"
        );
    }

    #[tokio::test]
    async fn connect_remote_inference_waits_for_connected_and_surfaces_errors() {
        let ok_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/inference/connect"))
            .and(body_json(json!({ "connect_param": "good-ticket" })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string("event: connected\ndata: \"\"\n\n"),
            )
            .mount(&ok_server)
            .await;

        let handle = api_for(&ok_server)
            .connect_remote_inference("good-ticket")
            .await
            .unwrap();
        handle.abort();
        let _ = handle.await;

        let err_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/net/inference/connect"))
            .and(body_json(json!({ "connect_param": "bad-ticket" })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "event: error\ndata: {\"reason\":\"Failed to parse the ticket\",\"detail\":\"bad\"}\n\n",
                    ),
            )
            .mount(&err_server)
            .await;

        let err = api_for(&err_server)
            .connect_remote_inference("bad-ticket")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to parse the ticket: bad");

        let down_server = daemon_answering(
            "POST",
            "/v1/tilekit/net/inference/connect",
            503,
            json!({ "status": "failed", "reason": "Network not up, please start network" }),
        )
        .await;
        let err = api_for(&down_server)
            .connect_remote_inference("any")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Network not up, please start network");
    }

    #[tokio::test]
    async fn load_model_and_inference_daemon_config_round_trip() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/inference"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "daemon": true }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/load"))
            .and(body_json(json!({ "modelfile": "FROM org/repo:Q4_K_M" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "state": "loaded",
                    "model": "org/repo:Q4_K_M",
                    "warnings": ["MTP head missing"]
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/load"))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "state": "needs_download",
                    "model": "org/default:Q4_K_M"
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/session/new"))
            .and(body_json(json!({ "remote": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "sess-remote" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/session/resume"))
            .and(body_json(json!({ "session_id": "sess-1", "remote": true })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "id": "sess-1" }
            })))
            .mount(&server)
            .await;

        let api = api_for(&server);
        assert!(api.fetch_inference_daemon().await.unwrap());
        assert_eq!(
            api.load_model(Some("FROM org/repo:Q4_K_M")).await.unwrap(),
            ModelLoadOutcome::Loaded {
                model: "org/repo:Q4_K_M".to_owned(),
                warnings: vec!["MTP head missing".to_owned()],
            }
        );
        assert_eq!(
            api.load_model(None).await.unwrap(),
            ModelLoadOutcome::NeedsDownload {
                model: "org/default:Q4_K_M".to_owned(),
            }
        );
        assert_eq!(api.create_session(None, true).await.unwrap(), "sess-remote");
        assert_eq!(
            api.resume_session("sess-1", None, true).await.unwrap(),
            "sess-1"
        );
    }
}
