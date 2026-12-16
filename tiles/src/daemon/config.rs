//! APIs for the Tiles config, one section per route

use std::{path::Path, sync::Arc};

use anyhow::Result;
use axum::{
    Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    core::{
        account::local::get_root_user_details,
        init_account,
        storage::db::{DbconnAsync, init_db},
    },
    daemon::{ApiJson, ApiResponse, AppError, AppState},
    utils::config::{
        ConfigProvider, DefaultProvider, InferenceConfig, InvalidSetting, LlamaSetting,
        get_inference_config, get_llama_settings, get_or_create_config, llama_setting_names,
        set_user_data_path, update_inference_config, update_llama_settings,
    },
};

const LLAMA_PATH: &str = "/v1/tilekit/config/llama";

pub fn config_router() -> Router<Arc<AppState>> {
    Router::new()
        .route(LLAMA_PATH, get(list_llama_settings))
        .route("/v1/tilekit/config/llama/set", post(set_llama_settings))
        .route("/v1/tilekit/config/llama/reset", post(reset_llama_settings))
        .route(
            "/v1/tilekit/config/inference",
            get(get_inference_daemon_config).post(set_inference_config),
        )
        .route("/v1/tilekit/config/data/path", get(get_data_path))
        .route("/v1/tilekit/config/data/set-path", post(set_data_path))
}

async fn list_llama_settings() -> Result<impl IntoResponse, AppError> {
    settings_response(get_llama_settings())
}

#[derive(Deserialize)]
struct SetRequest {
    values: Map<String, Value>,
}

async fn set_llama_settings(
    ApiJson(body): ApiJson<SetRequest>,
) -> Result<impl IntoResponse, AppError> {
    if body.values.is_empty() {
        return Err(AppError::BadRequest("No settings to set".to_owned()));
    }
    let changes: Vec<_> = body
        .values
        .into_iter()
        .map(|(name, value)| (name, Some(value)))
        .collect();
    settings_response(update_llama_settings(&changes))
}

#[derive(Deserialize)]
struct ResetRequest {
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    all: bool,
}

async fn reset_llama_settings(
    ApiJson(body): ApiJson<ResetRequest>,
) -> Result<impl IntoResponse, AppError> {
    let names: Vec<String> = match (body.all, body.names.is_empty()) {
        (true, true) => llama_setting_names().map(str::to_owned).collect(),
        (false, false) => body.names,
        _ => {
            return Err(AppError::BadRequest(
                "Name the settings to reset, or send all".to_owned(),
            ));
        }
    };
    let changes: Vec<_> = names.into_iter().map(|name| (name, None)).collect();
    settings_response(update_llama_settings(&changes))
}

fn settings_response(settings: Result<Vec<LlamaSetting>>) -> Result<impl IntoResponse, AppError> {
    match settings {
        Ok(settings) => Ok(ApiResponse::success(json!({ "settings": settings }))),
        Err(err) => Err(match err.downcast_ref::<InvalidSetting>() {
            Some(invalid) => AppError::BadRequest(invalid.to_string()),
            None => AppError::InternalServerError(format!("Couldn't use config.toml: {err}")),
        }),
    }
}

#[derive(Deserialize)]
struct InferenceConfigRequest {
    daemon: bool,
}

async fn get_inference_daemon_config() -> Result<impl IntoResponse, AppError> {
    inference_daemon_response(get_inference_config())
}

fn inference_daemon_response(
    config: Result<Option<InferenceConfig>>,
) -> Result<impl IntoResponse, AppError> {
    let config = config
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?
        .unwrap_or_default();
    Ok(ApiResponse::success(json!({ "daemon": config.daemon })))
}

async fn set_inference_config(
    ApiJson(body): ApiJson<InferenceConfigRequest>,
) -> Result<impl IntoResponse, AppError> {
    let mut config = get_inference_config()
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?
        .unwrap_or_else(InferenceConfig::default);
    config.daemon = body.daemon;
    update_inference_config(config)
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?;
    Ok(ApiResponse::success(json!({ "daemon": body.daemon })))
}

async fn get_data_path() -> Result<impl IntoResponse, AppError> {
    get_data_path_with(DefaultProvider)
}

fn get_data_path_with(provider: impl ConfigProvider) -> Result<impl IntoResponse, AppError> {
    let path = provider
        .get_user_data_dir()
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?;
    Ok(ApiResponse::success(json!({
        "path": path.display().to_string(),
    })))
}

#[derive(Deserialize)]
struct DataPathRequest {
    path: String,
}

async fn set_data_path(
    State(state): State<Arc<AppState>>,
    ApiJson(body): ApiJson<DataPathRequest>,
) -> Result<impl IntoResponse, AppError> {
    let path = body.path.trim();
    let exists = !path.is_empty()
        && Path::new(path)
            .try_exists()
            .map_err(|err| AppError::InternalServerError(err.to_string()))?;
    if !exists {
        return Err(AppError::BadRequest(format!("Not a valid path {path}")));
    }
    let message = set_user_data_path(path)
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?;
    // Initialize SQLite databases (and sync any existing local account) in the newly selected directory
    let db_conn = init_db().map_err(|err| {
        AppError::InternalServerError(format!("Couldn't initialize storage in {path}: {err}"))
    })?;

    let config = get_or_create_config(DefaultProvider)
        .map_err(|err| AppError::InternalServerError(format!("Couldn't use config.toml: {err}")))?;
    let root_user = get_root_user_details(&config).map_err(|err| {
        AppError::InternalServerError(format!("Couldn't read root account: {err}"))
    })?;
    if !root_user.id.is_empty() {
        init_account(&db_conn).map_err(|err| {
            AppError::InternalServerError(format!("Couldn't sync account to storage: {err}"))
        })?;
    }

    let db = DbconnAsync::from(db_conn);
    let license = super::license::open(&db.common).await.ok();
    let mut current = state.async_db_conn.write().await;
    *current = db;
    state.license.send_replace(license);
    Ok(ApiResponse::success(
        json!({ "path": path, "message": message }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn call_route(request: Request<Body>) -> (u16, Value) {
        let res = config_router()
            .with_state(Arc::new(AppState::for_tests()))
            .oneshot(request)
            .await
            .unwrap();
        let status = res.status().as_u16();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    fn post_json(path: &str, body: Value) -> Request<Body> {
        Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn a_wrong_name_or_value_is_a_bad_request() {
        let set = "/v1/tilekit/config/llama/set";
        let (status, body) =
            call_route(post_json(set, json!({ "values": { "context_size": 1 } }))).await;
        assert_eq!(status, 400);
        assert_eq!(body["reason"], "No setting named context_size");

        let (status, body) = call_route(post_json(
            set,
            json!({ "values": { "flash_attn": "maybe" } }),
        ))
        .await;
        assert_eq!(status, 400);
        assert_eq!(body["reason"], "flash_attn needs true or false, not maybe");

        let (status, _) = call_route(post_json(set, json!({ "values": {} }))).await;
        assert_eq!(status, 400);

        let reset = "/v1/tilekit/config/llama/reset";
        let (status, _) = call_route(post_json(reset, json!({}))).await;
        assert_eq!(status, 400);
        let (status, body) = call_route(post_json(reset, json!({ "names": ["nope"] }))).await;
        assert_eq!(status, 400);
        assert_eq!(body["reason"], "No setting named nope");
    }

    #[tokio::test]
    async fn an_invalid_data_path_is_a_bad_request() {
        let route = "/v1/tilekit/config/data/set-path";
        let (status, body) = call_route(post_json(route, json!({ "path": "" }))).await;
        assert_eq!(status, 400);
        assert!(
            body["reason"]
                .as_str()
                .unwrap()
                .contains("Not a valid path")
        );

        let (status, body) = call_route(post_json(
            route,
            json!({ "path": "/definitely/not/a/real/tiles/path" }),
        ))
        .await;
        assert_eq!(status, 400);
        assert!(
            body["reason"]
                .as_str()
                .unwrap()
                .contains("Not a valid path")
        );
    }

    #[tokio::test]
    async fn data_path_returns_the_providers_user_data_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = crate::daemon::account::tests::MockProvider {
            tmp_path: tmp.path().to_path_buf(),
        };
        let response = get_data_path_with(provider).unwrap().into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["path"], tmp.path().display().to_string());
    }

    #[tokio::test]
    async fn inference_daemon_defaults_to_false_and_reflects_saved_flag() {
        let default_res = inference_daemon_response(Ok(None)).unwrap().into_response();
        assert_eq!(default_res.status(), axum::http::StatusCode::OK);
        let body = default_res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["daemon"], false);

        let enabled_res = inference_daemon_response(Ok(Some(InferenceConfig { daemon: true })))
            .unwrap()
            .into_response();
        assert_eq!(enabled_res.status(), axum::http::StatusCode::OK);
        let body = enabled_res.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["daemon"], true);

        let err = inference_daemon_response(Err(anyhow::anyhow!("disk error")))
            .err()
            .unwrap();
        assert!(matches!(err, AppError::InternalServerError(_)));
    }
}
