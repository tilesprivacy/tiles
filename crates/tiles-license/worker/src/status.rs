use jiff::Timestamp;
use serde::Deserialize;
use serde_json::json;
use tiles_license_core::entitlement::PLUS_ENTITLEMENTS;
use tiles_license_core::error::ErrorCode;
use worker::{Error, Response, RouteContext, query};

use crate::auth::{Device, Limit};
use crate::{ApiError, ApiResult};

pub(crate) const STATUS_DID_LIMIT: Limit = Limit::new("STATUS_DID_LIMIT", 60);

const LOOKUP: &str = "SELECT k.display_key, k.status AS key_status, c.benefit_granted,
        c.period_end, c.cancel_at_period_end
    FROM activations a
    JOIN license_keys k ON k.polar_license_key_id = a.polar_license_key_id
    JOIN customers c ON c.polar_customer_id = a.polar_customer_id
    WHERE a.device_did = ?1 AND a.active = 1";

#[derive(Deserialize)]
struct Row {
    display_key: String,
    key_status: String,
    benefit_granted: i64,
    period_end: Option<i64>,
    cancel_at_period_end: Option<i64>,
}

pub(crate) async fn status(device: Device, ctx: RouteContext<()>) -> ApiResult {
    let db = ctx.d1("DB")?;
    let row: Option<Row> = query!(&db, LOOKUP, device.did())?.first(None).await?;
    let Some(row) = row else {
        return Err(ApiError::new(
            ErrorCode::DeviceNotActivated,
            "device has no active license",
        ));
    };

    let body = if row.benefit_granted == 1 && row.key_status == "granted" {
        let period_end = row
            .period_end
            .map(Timestamp::from_microsecond)
            .transpose()
            .map_err(|err| Error::RustError(format!("period_end: {err}")))?;
        json!({
            "activated": true,
            "status": "active",
            "entitlements": PLUS_ENTITLEMENTS,
            "display_key": row.display_key,
            "period_end": period_end,
            "cancel_at_period_end": row.cancel_at_period_end.map(|flag| flag == 1),
        })
    } else {
        json!({
            "activated": true,
            "status": "revoked",
            "entitlements": [],
            "display_key": row.display_key,
            "period_end": null,
            "cancel_at_period_end": null,
        })
    };
    let mut response = Response::from_json(&body)?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}
