mod auth;
mod relay;
mod status;

use std::borrow::Cow;

use tiles_license_core::error::ErrorCode;
use tiles_license_core::keyset::KeySet;
use worker::{
    Context, Env, Error, Request, Response, ResponseBuilder, Result, RouteContext, Router,
    ScheduleContext, ScheduledEvent, console_error, console_log, event, query,
};

const HEALTH: &str = "/health";
const KEYS: &str = "/.well-known/tiles-licensing-keys.json";
const STATUS: &str = "/v1/license/status";
const RELAY_ACCESS: &str = "/v1/relay/access";
const RELAY_ACCESS_BATCH: &str = "/v1/relay/access/batch";

const ALLOWED: &[(&str, &str)] = &[
    (HEALTH, "GET, HEAD"),
    (KEYS, "GET, HEAD"),
    (STATUS, "GET"),
    (RELAY_ACCESS, "POST"),
    (RELAY_ACCESS_BATCH, "POST"),
];

pub(crate) struct ApiError {
    code: ErrorCode,
    message: Cow<'static, str>,
    retry_after: Option<u32>,
}

impl ApiError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    pub(crate) fn rate_limited(period: u32) -> Self {
        Self {
            retry_after: Some(period),
            ..Self::new(ErrorCode::RateLimited, "too many requests")
        }
    }

    fn into_response(self) -> Result<Response> {
        let mut response = error(self.code, &self.message)?;
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .set("retry-after", &seconds.to_string())?;
        }
        Ok(response)
    }
}

impl From<Error> for ApiError {
    fn from(err: Error) -> Self {
        console_error!("{err}");
        Self::new(ErrorCode::InternalError, "internal error")
    }
}

pub(crate) type ApiResult = std::result::Result<Response, ApiError>;

const PURGE_NONCES: &str = "DELETE FROM nonces WHERE expires_at < ?1";

#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    if let Err(err) = purge_nonces(&env, event.schedule()).await {
        console_error!("nonce purge failed: {err}");
    }
}

async fn purge_nonces(env: &Env, scheduled_ms: f64) -> Result<()> {
    let cutoff = scheduled_ms as i64 * 1000;
    let db = env.d1("DB")?;
    let result = query!(&db, PURGE_NONCES, cutoff)?.run().await?;
    if let Some(meta) = result.meta()? {
        console_log!(
            "purged {:?} nonces, rows read {:?}, rows written {:?}",
            meta.changes,
            meta.rows_read,
            meta.rows_written
        );
    }
    Ok(())
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, _ctx: Context) -> Result<Response> {
    let path = req.path();
    let result = Router::new()
        .get(HEALTH, health)
        .head(HEALTH, health)
        .get(KEYS, keys)
        .head(KEYS, keys)
        .get_async(STATUS, |req, ctx| {
            auth::device(req, ctx, &status::STATUS_DID_LIMIT, status::status)
        })
        .post_async(RELAY_ACCESS, relay::access)
        .post_async(RELAY_ACCESS_BATCH, relay::batch)
        .or_else_any_method("/", not_found)
        .or_else_any_method("/*path", not_found)
        .run(req, env)
        .await;
    match result {
        // no handler returns 405, so this is always the router's plain text one
        Ok(response) if response.status_code() == 405 => method_not_allowed(&path),
        Ok(response) => Ok(response),
        Err(err) => {
            console_error!("{err}");
            error(ErrorCode::InternalError, "internal error")
        }
    }
}

fn error(code: ErrorCode, message: &str) -> Result<Response> {
    let body = serde_json::json!({ "error": { "code": code.as_str(), "message": message } });
    Ok(Response::from_json(&body)?.with_status(code.status().as_u16()))
}

fn not_found(_: Request, _: RouteContext<()>) -> Result<Response> {
    error(ErrorCode::NotFound, "route not found")
}

fn method_not_allowed(path: &str) -> Result<Response> {
    let mut response = error(ErrorCode::MethodNotAllowed, "method not allowed")?;
    if let Some((_, allow)) = ALLOWED.iter().find(|(route, _)| *route == path) {
        response.headers_mut().set("allow", allow)?;
    }
    Ok(response)
}

fn health(_: Request, _: RouteContext<()>) -> Result<Response> {
    let mut response = Response::from_json(&serde_json::json!({ "status": "ok" }))?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}

fn keys(_: Request, ctx: RouteContext<()>) -> Result<Response> {
    let json = ctx.var("PASETO_PUBLIC_KEYS_JSON")?.to_string();
    let keys = KeySet::from_json(&json)
        .map_err(|err| Error::RustError(format!("PASETO_PUBLIC_KEYS_JSON: {err}")))?;
    Ok(ResponseBuilder::new()
        .with_header("content-type", "application/json")?
        .with_header("cache-control", "public, max-age=3600")?
        .fixed(keys.to_json().into_bytes()))
}
