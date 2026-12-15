mod activate;
mod auth;
mod deactivate;
mod license;
mod migrate;
mod polar;
mod refresh;
mod relay;
mod status;
mod webhook;

use std::borrow::Cow;

use tiles_license_core::error::ErrorCode;
use tiles_license_core::keyset::KeySet;
use worker::{
    Context, Env, Error, Method, Request, Response, ResponseBuilder, Result, RouteContext, Router,
    ScheduleContext, ScheduledEvent, console_error, console_log, event, query,
};

const HEALTH: &str = "/health";
const KEYS: &str = "/.well-known/tiles-licensing-keys.json";
const ACTIVATE: &str = "/v1/license/activate";
const REFRESH: &str = "/v1/license/refresh";
const DEACTIVATE: &str = "/v1/license/deactivate";
const STATUS: &str = "/v1/license/status";
const WEBHOOK: &str = "/v1/webhooks/polar";
const RELAY_ACCESS: &str = "/v1/relay/access";
const RELAY_ACCESS_BATCH: &str = "/v1/relay/access/batch";

const ALLOWED: &[(&str, &str)] = &[
    (HEALTH, "GET, HEAD"),
    (KEYS, "GET, HEAD"),
    (ACTIVATE, "POST"),
    (REFRESH, "POST"),
    (DEACTIVATE, "POST"),
    (STATUS, "GET"),
    (WEBHOOK, "POST"),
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

    pub(crate) fn code(&self) -> ErrorCode {
        self.code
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
const NONCE_PURGE_MARGIN_US: i64 = 60_000_000;
const PURGE_ACTIVATION_LOCKS: &str = "DELETE FROM activation_locks WHERE expires_at < ?1";
// polar's retries end within hours, the rest is debugging history
const PURGE_WEBHOOK_EVENTS: &str = "DELETE FROM webhook_events WHERE received_at < ?1";
const WEBHOOK_EVENT_RETENTION_US: i64 = 7 * 24 * 3_600_000_000;

#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    let now_us = event.schedule() as i64 * 1000;
    let cutoff = now_us - NONCE_PURGE_MARGIN_US;
    if let Err(err) = purge(&env, "nonces", PURGE_NONCES, cutoff).await {
        console_error!("nonce purge failed: {err}");
    }
    if let Err(err) = purge(&env, "activation locks", PURGE_ACTIVATION_LOCKS, now_us).await {
        console_error!("activation lock purge failed: {err}");
    }
    let cutoff = now_us - WEBHOOK_EVENT_RETENTION_US;
    if let Err(err) = purge(&env, "webhook events", PURGE_WEBHOOK_EVENTS, cutoff).await {
        console_error!("webhook event purge failed: {err}");
    }
}

async fn purge(env: &Env, what: &str, sql: &str, cutoff: i64) -> Result<()> {
    let db = env.d1("DB")?;
    let result = query!(&db, sql, cutoff)?.run().await?;
    if let Some(meta) = result.meta()? {
        console_log!(
            "purged {:?} {what}, rows read {:?}, rows written {:?}",
            meta.changes,
            meta.rows_read,
            meta.rows_written
        );
    }
    Ok(())
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    let path = req.path();
    // the router can't hand over ctx, and the webhook needs wait_until
    if path == WEBHOOK {
        return match req.method() {
            Method::Post => webhook::polar(req, env, ctx).await,
            _ => method_not_allowed(&path),
        };
    }
    let result = Router::new()
        .get(HEALTH, health)
        .head(HEALTH, health)
        .get(KEYS, keys)
        .head(KEYS, keys)
        .post_async(ACTIVATE, |req, ctx| {
            auth::device(req, ctx, &activate::ACTIVATE_DID_LIMIT, activate::activate)
        })
        .post_async(REFRESH, |req, ctx| {
            auth::device(req, ctx, &refresh::REFRESH_DID_LIMIT, refresh::refresh)
        })
        .post_async(DEACTIVATE, |req, ctx| {
            auth::device(
                req,
                ctx,
                &deactivate::DEACTIVATE_DID_LIMIT,
                deactivate::deactivate,
            )
        })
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
