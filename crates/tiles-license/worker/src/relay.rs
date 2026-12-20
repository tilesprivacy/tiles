use std::collections::BTreeMap;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tiles_license_core::did_key::did_from_endpoint_id;
use tiles_license_core::error::ErrorCode;
use worker::{Error, Request, Response, Result, RouteContext, query};

use crate::auth::{Limit, read_body};
use crate::{ApiError, ApiResult};

const RELAY_DID_LIMIT: Limit = Limit::new("RELAY_DID_LIMIT", 60);
const RELAY_BATCH_LIMIT: Limit = Limit::new("RELAY_BATCH_LIMIT", 60);

const MAX_BATCH_BODY: usize = 1024 * 1024;
const MAX_BATCH_IDS: usize = 15_000;

const LOOKUP: &str = "SELECT k.status = 'granted' AND c.benefit_granted = 1 AS plus
    FROM activations a
    JOIN license_keys k ON k.polar_license_key_id = a.polar_license_key_id
    JOIN customers c ON c.polar_customer_id = a.polar_customer_id
    WHERE a.device_did = ?1 AND a.active = 1";

// one bound param for any batch size, d1 caps a query at 100
const BATCH_LOOKUP: &str = "SELECT a.device_did AS did
    FROM json_each(?1) j
    JOIN activations a ON a.device_did = j.value AND a.active = 1
    JOIN license_keys k ON k.polar_license_key_id = a.polar_license_key_id
    JOIN customers c ON c.polar_customer_id = a.polar_customer_id
    WHERE k.status = 'granted' AND c.benefit_granted = 1";

#[derive(Deserialize)]
struct Row {
    plus: i64,
}

#[derive(Deserialize)]
struct DidRow {
    did: String,
}

#[derive(Deserialize)]
struct BatchRequest {
    endpoint_ids: Vec<String>,
}

#[derive(Serialize)]
struct BatchResponse {
    revoked: Vec<String>,
}

pub(crate) async fn access(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    check(req, ctx).await.or_else(ApiError::into_response)
}

pub(crate) async fn batch(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    check_batch(req, ctx).await.or_else(ApiError::into_response)
}

async fn check(req: Request, ctx: RouteContext<()>) -> ApiResult {
    authorize(&req, &ctx)?;
    let endpoint = req.headers().get("x-iroh-endpoint-id")?.unwrap_or_default();
    let did = did_from_endpoint_id(&endpoint).map_err(|err| {
        ApiError::new(
            ErrorCode::InvalidRequest,
            format!("x-iroh-endpoint-id: {err}"),
        )
    })?;
    RELAY_DID_LIMIT.check(&ctx, did.clone()).await?;

    let db = ctx.d1("DB")?;
    let row: Option<Row> = query!(&db, LOOKUP, &did)?.first(None).await?;
    match row {
        None => Err(ApiError::new(
            ErrorCode::DeviceNotActivated,
            "device has no active license",
        )),
        Some(Row { plus: 0 }) => Err(ApiError::new(
            ErrorCode::LicenseRevoked,
            "license is revoked",
        )),
        Some(_) => {
            let mut response = Response::ok("true")?;
            response.headers_mut().set("cache-control", "no-store")?;
            Ok(response)
        }
    }
}

async fn check_batch(mut req: Request, ctx: RouteContext<()>) -> ApiResult {
    let ip = authorize(&req, &ctx)?;
    RELAY_BATCH_LIMIT.check(&ctx, ip.to_string()).await?;
    let body = read_body(&mut req, MAX_BATCH_BODY).await?;
    let request: BatchRequest = serde_json::from_slice(&body)
        .map_err(|err| ApiError::new(ErrorCode::InvalidRequest, format!("body: {err}")))?;
    if request.endpoint_ids.len() > MAX_BATCH_IDS {
        return Err(ApiError::new(
            ErrorCode::InvalidRequest,
            format!("at most {MAX_BATCH_IDS} endpoint_ids per batch"),
        ));
    }

    let mut endpoints = BTreeMap::new();
    for (i, endpoint) in request.endpoint_ids.into_iter().enumerate() {
        let did = did_from_endpoint_id(&endpoint).map_err(|err| {
            ApiError::new(
                ErrorCode::InvalidRequest,
                format!("endpoint_ids[{i}]: {err}"),
            )
        })?;
        endpoints.insert(did, endpoint);
    }

    if !endpoints.is_empty() {
        let dids =
            serde_json::to_string(&endpoints.keys().collect::<Vec<_>>()).map_err(Error::from)?;
        let db = ctx.d1("DB")?;
        let rows: Vec<DidRow> = query!(&db, BATCH_LOOKUP, &dids)?.all().await?.results()?;
        for row in rows {
            endpoints.remove(&row.did);
        }
    }

    let revoked = endpoints.into_values().collect();
    let mut response = Response::from_json(&BatchResponse { revoked })?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}

fn authorize(req: &Request, ctx: &RouteContext<()>) -> std::result::Result<IpAddr, ApiError> {
    let secret = ctx.secret("RELAY_BEARER_TOKEN")?.to_string();
    if secret.is_empty() {
        return Err(Error::RustError("RELAY_BEARER_TOKEN is empty".into()).into());
    }
    let presented = req.headers().get("authorization")?.unwrap_or_default();
    let token_ok: bool = presented
        .as_bytes()
        .ct_eq(format!("Bearer {secret}").as_bytes())
        .into();

    let allowed: Vec<IpAddr> = serde_json::from_str(&ctx.var("RELAY_ALLOWED_IPS")?.to_string())
        .map_err(|err| Error::RustError(format!("RELAY_ALLOWED_IPS: {err}")))?;
    let ip = req
        .headers()
        .get("cf-connecting-ip")?
        .and_then(|ip| ip.parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .filter(|ip| allowed.contains(ip));

    match ip {
        Some(ip) if token_ok => Ok(ip),
        _ => Err(ApiError::new(
            ErrorCode::RelayUnauthorized,
            "relay is not allowed",
        )),
    }
}
