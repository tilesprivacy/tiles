use serde::Deserialize;
use serde_json::json;
use tiles_license_core::error::ErrorCode;
use worker::{D1Database, Response, RouteContext, query};

use crate::auth::{Device, Limit};
use crate::license;
use crate::polar::{Polar, PolarError};
use crate::{ApiError, ApiResult};

pub(crate) const DEACTIVATE_DID_LIMIT: Limit = Limit::new("DEACTIVATE_DID_LIMIT", 60);

const LOOKUP: &str = "SELECT polar_activation_id AS activation_id, polar_license_key_id AS key_id
    FROM activations WHERE device_did = ?1 AND active = 1";

#[derive(Deserialize)]
struct Row {
    activation_id: String,
    key_id: String,
}

pub(crate) async fn deactivate(device: Device, ctx: RouteContext<()>) -> ApiResult {
    let did = device.did();
    let db = ctx.d1("DB")?;
    let held_until = license::lock(&db, did).await?;
    let result = deactivate_locked(did, &db, &ctx).await;
    license::unlock(&db, did, held_until).await;
    result
}

async fn deactivate_locked(did: &str, db: &D1Database, ctx: &RouteContext<()>) -> ApiResult {
    let now = license::now()?;
    let row: Option<Row> = query!(db, LOOKUP, did)?.first(None).await?;
    let Some(row) = row else {
        return Err(ApiError::new(
            ErrorCode::DeviceNotActivated,
            "device has no active license",
        ));
    };
    let polar = Polar::from_env(&ctx.env)?;
    let key_id = license::parse_uuid("key_id", &row.key_id)?;
    let activation_id = license::parse_uuid("activation_id", &row.activation_id)?;

    // polar 404 means the slot is already free, which is what the device asked for
    match polar.license_key(key_id).await {
        Ok(with) => match polar.deactivate(&with.license_key.key, activation_id).await {
            Ok(()) | Err(PolarError::NotFound) => {}
            Err(err) => return Err(err.into()),
        },
        Err(PolarError::NotFound) => {}
        Err(err) => return Err(err.into()),
    }
    license::deactivate(db, &row.activation_id, now)?
        .run()
        .await?;

    let mut response = Response::from_json(&json!({ "deactivated": true, "device_did": did }))?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}
