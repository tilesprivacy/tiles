use std::future::Future;
use std::net::IpAddr;

use jiff::Timestamp;
use tiles_license_core::error::ErrorCode;
use tiles_license_core::http_signature::{SignedRequest, verify_request};
use worker::{
    Date, Error, Method, Request, Response, Result, RouteContext, console_error, console_warn,
    query,
};

use crate::{ApiError, ApiResult};

const MAX_BODY: usize = 16 * 1024;

const DEVICE_IP_LIMIT: Limit = Limit::new("DEVICE_IP_LIMIT", 60);

pub(crate) struct Limit {
    binding: &'static str,
    period: u32,
}

impl Limit {
    pub(crate) const fn new(binding: &'static str, period: u32) -> Self {
        Self { binding, period }
    }

    pub(crate) async fn check(
        &self,
        ctx: &RouteContext<()>,
        key: String,
    ) -> std::result::Result<(), ApiError> {
        let outcome = match ctx.rate_limiter(self.binding) {
            Ok(limiter) => limiter.limit(key).await,
            Err(err) => Err(err),
        };
        match outcome {
            Ok(outcome) if !outcome.success => Err(ApiError::rate_limited(self.period)),
            Ok(_) => Ok(()),
            Err(err) => {
                console_error!("{} failed open: {err}", self.binding);
                Ok(())
            }
        }
    }
}

// one ipv6 host usually owns the whole /64
fn ip_key(req: &Request) -> Option<String> {
    let ip: IpAddr = req.headers().get("cf-connecting-ip").ok()??.parse().ok()?;
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                return Some(format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3]));
            }
        },
        v4 => v4,
    };
    Some(ip.to_string())
}

const INSERT_NONCE: &str = "INSERT INTO nonces (nonce, device_did, expires_at) VALUES (?1, ?2, ?3)
    ON CONFLICT (nonce) DO NOTHING";

pub(crate) struct Device {
    did: String,
    body: Vec<u8>,
}

impl Device {
    pub(crate) fn did(&self) -> &str {
        &self.did
    }

    #[allow(dead_code)]
    pub(crate) fn body(&self) -> &[u8] {
        &self.body
    }
}

pub(crate) async fn device<F, Fut>(
    req: Request,
    ctx: RouteContext<()>,
    did_limit: &Limit,
    handler: F,
) -> Result<Response>
where
    F: FnOnce(Device, RouteContext<()>) -> Fut,
    Fut: Future<Output = ApiResult>,
{
    let result = match guard(req, &ctx, did_limit).await {
        Ok(device) => handler(device, ctx).await,
        Err(err) => Err(err),
    };
    result.or_else(ApiError::into_response)
}

async fn guard(
    req: Request,
    ctx: &RouteContext<()>,
    did_limit: &Limit,
) -> std::result::Result<Device, ApiError> {
    match ip_key(&req) {
        Some(key) => DEVICE_IP_LIMIT.check(ctx, key).await?,
        None => console_warn!("no usable cf-connecting-ip, skipping ip limit"),
    }
    authenticate(req, ctx, did_limit).await
}

pub(crate) async fn read_body(
    req: &mut Request,
    max: usize,
) -> std::result::Result<Vec<u8>, ApiError> {
    if !matches!(req.method(), Method::Post | Method::Put | Method::Delete) {
        return Ok(Vec::new());
    }
    let Some(length) = req.headers().get("content-length")? else {
        return Err(ApiError::new(
            ErrorCode::LengthRequired,
            "content-length is required",
        ));
    };
    let length: usize = length
        .parse()
        .map_err(|_| ApiError::new(ErrorCode::InvalidRequest, "content-length is not a number"))?;
    if length > max {
        return Err(ApiError::new(
            ErrorCode::PayloadTooLarge,
            format!("request body is larger than {} KiB", max / 1024),
        ));
    }
    Ok(req.bytes().await?)
}

async fn authenticate(
    mut req: Request,
    ctx: &RouteContext<()>,
    did_limit: &Limit,
) -> std::result::Result<Device, ApiError> {
    let body = read_body(&mut req, MAX_BODY).await?;
    let url = req.url()?;
    let host = url.host_str().unwrap_or_default();
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let method = req.method().to_string();
    let owned: Vec<(String, String)> = req.headers().entries().collect();
    let headers: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let request = SignedRequest {
        method: &method,
        path: url.path(),
        query: url.query(),
        authority: &authority,
        headers: &headers,
        body: &body,
    };

    let allowed: Vec<String> =
        serde_json::from_str(&ctx.var("ALLOWED_AUTHORITIES")?.to_string())
            .map_err(|err| Error::RustError(format!("ALLOWED_AUTHORITIES: {err}")))?;
    let allowed: Vec<&str> = allowed.iter().map(String::as_str).collect();
    let now = Timestamp::from_millisecond(Date::now().as_millis() as i64)
        .map_err(|err| Error::RustError(format!("clock: {err}")))?;
    let verified = verify_request(&request, &allowed, now)
        .map_err(|err| ApiError::new(err.code(), err.to_string()))?;
    did_limit.check(ctx, verified.did.clone()).await?;

    let db = ctx.d1("DB")?;
    let inserted = query!(
        &db,
        INSERT_NONCE,
        verified.nonce.to_string(),
        &verified.did,
        verified.expires.as_microsecond(),
    )?
    .run()
    .await?;
    match inserted.meta()?.and_then(|meta| meta.changes) {
        Some(1) => Ok(Device {
            did: verified.did,
            body,
        }),
        Some(0) => Err(ApiError::new(
            ErrorCode::NonceReplayed,
            "nonce was already used",
        )),
        changes => Err(Error::RustError(format!("nonce insert changed {changes:?} rows")).into()),
    }
}
