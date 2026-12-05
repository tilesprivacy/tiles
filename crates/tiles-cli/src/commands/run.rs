//! Interactive `tiles run` REPL over the Tiles daemon API

use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use owo_colors::OwoColorize;
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use crate::api::{AgentState, DaemonApi, ModelLoadOutcome, ServerState, Session};
use crate::commands::remote::connect_remote_inference;
use crate::commands::repl::{
    resume_daemon_session, send_prompt, set_reasoning_command, share_session_command,
    show_session_list, show_skills, show_status, start_new_session,
};
use crate::download::{offer_gpu_engine, pull_model};
use crate::input::{InputType, create_line_editor, handle_input};

const MAX_LOAD_MODEL_RETRIES: u8 = 3;

/// Options for launching the `tiles run` REPL
#[derive(Debug, Default)]
pub struct RunOptions {
    /// Optional path to a custom Modelfile; uses the picked or default model when none
    pub modelfile_path: Option<PathBuf>,
    /// Optional llama.cpp settings passed on the command line
    pub llama_settings: Map<String, Value>,
    /// Peer ticket for `--remote` inference
    pub remote: Option<String>,
    /// Start and stop the local inference server automatically
    pub manage_server: bool,
}

/// Runs `tiles run` over `DaemonApi`
pub async fn run(api: &DaemonApi, options: RunOptions) -> Result<()> {
    let modelfile_text = options
        .modelfile_path
        .as_deref()
        .map(|path| {
            fs::read_to_string(path)
                .with_context(|| format!("Failed to read Modelfile at {}", path.display()))
        })
        .transpose()?;

    if !options.llama_settings.is_empty() {
        api.set_llama_settings(&options.llama_settings)
            .await
            .context("Failed to update llama config")?;
    }

    if let Some(connect_param) = options.remote.as_deref() {
        let remote_task = connect_remote_inference(api, connect_param).await?;
        let mut guard = RemoteTaskGuard::new(remote_task);
        let result = run_repl(api, modelfile_text.as_deref(), true, false).await;
        guard.shutdown().await;
        return result;
    }

    let server_started = if options.manage_server {
        match api.start_server().await {
            Ok(ServerState::Started) => true,
            Ok(_) => false,
            Err(err) => {
                eprintln!("Failed to start inference server: {err}");
                false
            }
        }
    } else {
        false
    };

    if let Err(err) = offer_gpu_engine(api).await {
        log::warn!("Couldn't offer the GPU engine: {err:#}");
    }

    if let Err(err) = ensure_model_loaded(api, modelfile_text.as_deref()).await {
        if server_started {
            stop_managed_server(api).await;
        }
        return Err(err);
    }

    let result = run_repl(api, modelfile_text.as_deref(), false, options.manage_server).await;
    if result.is_err() && server_started {
        stop_managed_server(api).await;
    }
    result
}

/// Loads the model in the local inference server, downloading and retrying if missing
async fn ensure_model_loaded(api: &DaemonApi, modelfile: Option<&str>) -> Result<String> {
    let mut retries = 0u8;
    loop {
        match api.load_model(modelfile).await? {
            ModelLoadOutcome::Loaded { model, warnings } => {
                for warning in warnings {
                    println!("{} {warning}", "WARNING:".yellow());
                }
                return Ok(model);
            }
            ModelLoadOutcome::NeedsDownload { model } => {
                if retries > MAX_LOAD_MODEL_RETRIES {
                    bail!("Model loading failed after {retries} retries for {model}");
                }
                pull_model(api, &model)
                    .await
                    .with_context(|| format!("Download failed for {model}"))?;
                println!("\nDownloading completed \n");
                retries += 1;
            }
        }
    }
}

/// Aborts the background remote-inference SSE task if dropped early
struct RemoteTaskGuard(Option<JoinHandle<()>>);

impl RemoteTaskGuard {
    fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }

    async fn shutdown(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

impl Drop for RemoteTaskGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplState {
    session_id: String,
    session_name: Option<String>,
    model: String,
    reasoning: String,
}

impl ReplState {
    fn from_agent_state(session_id: String, state: &AgentState) -> Self {
        let model = if state.model.name.is_empty() {
            state.model.id.clone()
        } else {
            state.model.name.clone()
        };
        let reasoning = if state.thinking_level.is_empty() {
            "low".to_owned()
        } else {
            state.thinking_level.clone()
        };
        Self {
            session_id,
            session_name: None,
            model,
            reasoning,
        }
    }

    fn started_session(&self) -> Option<Session> {
        self.session_name.as_ref().map(|name| Session {
            id: self.session_id.clone(),
            name: name.clone(),
        })
    }

    fn record_started(&mut self, first_input: &str) {
        if self.session_name.is_none() {
            self.session_name = Some(first_input.to_owned());
        }
    }

    fn apply_resumed(&mut self, loaded: Session) {
        self.session_id = loaded.id;
        self.session_name = Some(loaded.name);
    }

    fn update_reasoning(&mut self, level: String) {
        if matches!(level.as_str(), "low" | "medium" | "high") {
            self.reasoning = level;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlashCommand {
    Status,
    Sessions,
    Share,
    Resume,
    Reasoning,
    Skills,
    Unknown,
}

impl FromStr for SlashCommand {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "status" => Self::Status,
            "sessions" => Self::Sessions,
            "share" => Self::Share,
            "resume" => Self::Resume,
            "reasoning" => Self::Reasoning,
            "skills" => Self::Skills,
            _ => Self::Unknown,
        })
    }
}

async fn run_repl(
    api: &DaemonApi,
    modelfile: Option<&str>,
    remote: bool,
    manage_server: bool,
) -> Result<()> {
    let session_id = start_new_session(api, modelfile, remote).await?;
    let agent_state = api.fetch_agent_state().await?;
    let mut repl = ReplState::from_agent_state(session_id, &agent_state);

    println!("Running {}", repl.model);

    let mut editor = create_line_editor().context("Failed to create editor")?;

    loop {
        let input = match editor.readline(">>> ") {
            Ok(line) => line.trim().to_owned(),
            Err(_) => {
                exit_repl(api, manage_server).await;
                break;
            }
        };

        if input.is_empty() {
            continue;
        }

        match handle_input(&input) {
            InputType::Skip => continue,
            InputType::Exit => {
                exit_repl(api, manage_server).await;
                break;
            }
            InputType::Prompt => {
                if !matches!(
                    send_prompt_interruptible(api, &input).await,
                    PromptOutcome::Failed
                ) {
                    repl.record_started(&input);
                }
            }
            InputType::Skill => {
                let skill_name = input.strip_prefix('$').unwrap_or(&input);
                let skill_prompt = format!("/skill:{skill_name}");
                if !matches!(
                    send_prompt_interruptible(api, &skill_prompt).await,
                    PromptOutcome::Failed
                ) {
                    repl.record_started(&input);
                }
            }
            InputType::Command(cmd) => {
                handle_slash_command(api, &cmd, &mut repl, modelfile, remote).await;
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptOutcome {
    Completed,
    Interrupted,
    Failed,
}

/// Streams a prompt and lets Ctrl-C cancel it.
/// Dropping the stream closes the HTTP request, so the daemon aborts Pi and saves what it can.
async fn send_prompt_interruptible(api: &DaemonApi, message: &str) -> PromptOutcome {
    tokio::select! {
        res = send_prompt(api, message) => {
            match res {
                Ok(()) => PromptOutcome::Completed,
                Err(err) => {
                    eprintln!("Failed to send prompt: {err}");
                    PromptOutcome::Failed
                }
            }
        }
        sig = tokio::signal::ctrl_c() => {
            match sig {
                Ok(()) => {
                    log::info!("Ctrl-C detected while streaming, aborting prompt");
                    println!();
                }
                Err(err) => log::warn!("Failed to listen for Ctrl-C: {err}"),
            }
            PromptOutcome::Interrupted
        }
    }
}

async fn handle_slash_command(
    api: &DaemonApi,
    cmd: &str,
    repl: &mut ReplState,
    modelfile: Option<&str>,
    remote: bool,
) {
    let args: Vec<&str> = cmd.split_whitespace().collect();
    let Some(&main_cmd) = args.first() else {
        return;
    };
    let command = main_cmd
        .parse::<SlashCommand>()
        .expect("SlashCommand::from_str is infallible");

    match command {
        SlashCommand::Unknown => {
            println!("Unknown command: /{cmd}. Type /help for available commands.");
        }
        SlashCommand::Status => {
            let session = repl.started_session();
            if let Err(err) = show_status(api, session.as_ref(), &repl.model, &repl.reasoning).await
            {
                println!("Failed to display status due to {err}");
            }
        }
        SlashCommand::Sessions => {
            if let Err(err) = show_session_list(api).await {
                println!("Failed to list sessions due to {err}");
            }
        }
        SlashCommand::Share => {
            let session_id = args.get(1).copied().unwrap_or(&repl.session_id);
            if let Err(err) = share_session_command(api, session_id).await {
                eprintln!("Failed to share session due to {err:?}");
            }
        }
        SlashCommand::Resume => match resume_daemon_session(api, &args, modelfile, remote).await {
            Ok(loaded) => repl.apply_resumed(loaded),
            Err(err) => println!("{err}"),
        },
        SlashCommand::Reasoning => match set_reasoning_command(api, &args).await {
            Ok(level) => repl.update_reasoning(level),
            Err(err) => println!("Failed to set reasoning effort due to {err}"),
        },
        SlashCommand::Skills => {
            if let Err(err) = show_skills(api).await {
                println!("Failed to list skills due to {err}");
            }
        }
    }
}

async fn exit_repl(api: &DaemonApi, manage_server: bool) {
    if let Err(err) = api.end_agent_session().await {
        log::warn!("Couldn't end agent session cleanly: {err:#}");
    }
    println!("Exiting interactive mode");

    if manage_server {
        stop_managed_server(api).await;
    }
}

async fn stop_managed_server(api: &DaemonApi) {
    match api.fetch_inference_daemon().await {
        Ok(false) => match api.stop_server().await {
            Ok(state) => println!("{state}"),
            Err(err) => log::warn!("Couldn't stop inference server: {err:#}"),
        },
        Ok(true) => {}
        Err(err) => log::warn!("Couldn't check inference daemon setting: {err:#}"),
    }
}

#[cfg(test)]
mod tests {
    use reqwest::Client;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::*;
    use crate::api::AgentModelInfo;

    fn api_for(server: &MockServer) -> DaemonApi {
        DaemonApi::new(Client::new(), server.uri())
    }

    #[test]
    fn slash_command_parses_case_insensitively() {
        assert_eq!(
            "status".parse::<SlashCommand>().unwrap(),
            SlashCommand::Status
        );
        assert_eq!(
            "SESSIONS".parse::<SlashCommand>().unwrap(),
            SlashCommand::Sessions
        );
        assert_eq!(
            "Share".parse::<SlashCommand>().unwrap(),
            SlashCommand::Share
        );
        assert_eq!(
            "resume".parse::<SlashCommand>().unwrap(),
            SlashCommand::Resume
        );
        assert_eq!(
            "reasoning".parse::<SlashCommand>().unwrap(),
            SlashCommand::Reasoning
        );
        assert_eq!(
            "skills".parse::<SlashCommand>().unwrap(),
            SlashCommand::Skills
        );
        assert_eq!(
            "nope".parse::<SlashCommand>().unwrap(),
            SlashCommand::Unknown
        );
    }

    #[test]
    fn repl_state_tracks_session_start_resume_and_reasoning() {
        let agent_state = AgentState {
            model: AgentModelInfo {
                id: "org/repo:Q4_K_M".to_owned(),
                name: "org/repo:Q4_K_M".to_owned(),
            },
            thinking_level: "medium".to_owned(),
            is_streaming: false,
            session_id: "sess-1".to_owned(),
        };

        let mut repl = ReplState::from_agent_state("sess-1".to_owned(), &agent_state);
        assert!(repl.started_session().is_none());

        repl.record_started("hello world");
        assert_eq!(
            repl.started_session(),
            Some(Session {
                id: "sess-1".to_owned(),
                name: "hello world".to_owned(),
            })
        );
        // later prompts keep the original session name
        repl.record_started("second message");
        assert_eq!(repl.started_session().unwrap().name, "hello world");

        repl.update_reasoning("high".to_owned());
        assert_eq!(repl.reasoning, "high");
        // unknown fallback levels from pi leave the shown reasoning alone
        repl.update_reasoning("off".to_owned());
        assert_eq!(repl.reasoning, "high");

        repl.apply_resumed(Session {
            id: "sess-old".to_owned(),
            name: "old chat".to_owned(),
        });
        assert_eq!(
            repl.started_session(),
            Some(Session {
                id: "sess-old".to_owned(),
                name: "old chat".to_owned(),
            })
        );
    }

    #[tokio::test]
    async fn ensure_model_loaded_downloads_once_and_then_loads() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/load"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "needs_download", "model": "org/repo:Q4_K_M" }
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "done" }
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/load"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": {
                    "state": "loaded",
                    "model": "org/repo:Q4_K_M",
                    "warnings": ["MTP head missing"]
                }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let model = ensure_model_loaded(&api_for(&server), None).await.unwrap();
        assert_eq!(model, "org/repo:Q4_K_M");
    }

    #[tokio::test]
    async fn ensure_model_loaded_stops_after_max_retries() {
        let server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/load"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "needs_download", "model": "org/repo:Q4_K_M" }
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "done" }
            })))
            .mount(&server)
            .await;

        let err = ensure_model_loaded(&api_for(&server), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Model loading failed"), "{err}");
    }

    #[tokio::test]
    async fn exit_repl_stops_server_only_when_inference_daemon_is_false() {
        let stop_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/end_session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "ok" }
            })))
            .expect(1)
            .mount(&stop_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/inference"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "daemon": false }
            })))
            .expect(1)
            .mount(&stop_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/server/stop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "stopped" }
            })))
            .expect(1)
            .mount(&stop_server)
            .await;

        exit_repl(&api_for(&stop_server), true).await;

        let keep_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/agent/end_session"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "message": "ok" }
            })))
            .expect(1)
            .mount(&keep_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/config/inference"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "daemon": true }
            })))
            .expect(1)
            .mount(&keep_server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/server/stop"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&keep_server)
            .await;

        exit_repl(&api_for(&keep_server), true).await;
    }
}
