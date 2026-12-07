use jiff::Timestamp;
use serde::Deserialize;
use tiles_license_core::entitlement::LicenseKeyStatus;
use tiles_license_core::polar::CustomerState;
use tiles_license_core::polar_webhook::{WebhookSecret, verify_polar_webhook};
use uuid::Uuid;
use worker::{
    Context, D1Database, Env, Error, Request, Response, Result, console_error, console_log,
    console_warn, query,
};

use crate::auth::read_body;
use crate::license;
use crate::migrate::Migration;
use crate::polar::{Polar, PolarError};
use crate::{ApiError, ApiResult};

const MAX_WEBHOOK_BODY: usize = 256 * 1024;
const STATE_CHANGED: &str = "customer.state_changed";

const SEEN: &str = "SELECT 1 AS seen FROM webhook_events WHERE webhook_id = ?1";
const KNOWN: &str = "SELECT period_end, cancel_at_period_end, state_synced_at
    FROM customers WHERE polar_customer_id = ?1";
const RECORD: &str =
    "INSERT INTO webhook_events (webhook_id, event_type, received_at) VALUES (?1, ?2, ?3)";
const REBOUGHT: &str = "SELECT
        (SELECT count(*) FROM license_keys WHERE polar_license_key_id = ?2) AS known_key,
        (SELECT count(*) FROM activations
            WHERE polar_customer_id = ?1 AND active = 1
                AND polar_license_key_id NOT IN (SELECT value FROM json_each(?3))) AS devices";
const CUSTOMER_KEYS: &str =
    "SELECT polar_license_key_id AS key_id FROM license_keys WHERE polar_customer_id = ?1";

#[derive(Deserialize)]
struct Known {
    period_end: Option<i64>,
    cancel_at_period_end: Option<i64>,
    state_synced_at: i64,
}

#[derive(Deserialize)]
struct Rebought {
    known_key: i64,
    devices: i64,
}

#[derive(Deserialize)]
struct KeyRow {
    key_id: String,
}

pub(crate) async fn polar(req: Request, env: Env, ctx: Context) -> Result<Response> {
    handle(req, env, ctx).await.or_else(ApiError::into_response)
}

async fn handle(mut req: Request, env: Env, ctx: Context) -> ApiResult {
    let body = read_body(&mut req, MAX_WEBHOOK_BODY).await?;
    let secret = WebhookSecret::parse(&env.secret("POLAR_WEBHOOK_SECRET")?.to_string())
        .map_err(|err| Error::RustError(format!("POLAR_WEBHOOK_SECRET: {err}")))?;
    let owned: Vec<(String, String)> = req.headers().entries().collect();
    let headers: Vec<(&str, &str)> = owned
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let now = license::now()?;
    let event = verify_polar_webhook(&secret, &headers, &body, now)
        .map_err(|err| ApiError::new(err.code(), err.to_string()))?;

    // acknowledged so polar neither retries nor counts it toward disabling the endpoint
    if event.event_type != STATE_CHANGED {
        console_log!("ignoring polar {} {}", event.event_type, event.id);
        return Ok(Response::empty()?.with_status(202));
    }
    let state: CustomerState = serde_json::from_str(event.data.get()).map_err(|err| {
        Error::RustError(format!(
            "polar {} data: {:?} at {}:{}",
            event.id,
            err.classify(),
            err.line(),
            err.column()
        ))
    })?;

    let db = env.d1("DB")?;
    let seen: Option<i64> = query!(&db, SEEN, &event.id)?.first(Some("seen")).await?;
    if seen.is_some() {
        return Ok(Response::empty()?);
    }
    // d1 only tracks customers who activated a device, /activate seeds the rest live
    let known: Option<Known> = query!(&db, KNOWN, state.id.to_string())?
        .first(None)
        .await?;
    let Some(known) = known else {
        return Ok(Response::empty()?);
    };
    if event.timestamp.as_microsecond() < known.state_synced_at {
        console_log!("ignoring stale polar {}", event.id);
        return Ok(Response::empty()?);
    }

    let benefit_id = license::benefit_id(&env)?;
    let previous = license::period(known.period_end, known.cancel_at_period_end)?;
    let row = license::customer_row(&state, benefit_id, previous);
    db.batch(vec![
        query!(
            &db,
            RECORD,
            &event.id,
            &event.event_type,
            now.as_microsecond()
        )?,
        license::upsert_customer(&db, state.id, &row, event.timestamp, now)?,
    ])
    .await?;

    let granted = state.granted_keys(benefit_id).collect();
    ctx.wait_until(follow_up(env, state.id, granted, benefit_id));
    Ok(Response::empty()?)
}

// failures here are picked up later by the lazy path on /refresh
async fn follow_up(env: Env, customer_id: Uuid, granted: Vec<Uuid>, benefit_id: Uuid) {
    if follow_up_inner(&env, customer_id, &granted, benefit_id)
        .await
        .is_err()
    {
        console_error!("webhook follow-up for {customer_id} failed");
    }
}

async fn follow_up_inner(
    env: &Env,
    customer_id: Uuid,
    granted: &[Uuid],
    benefit_id: Uuid,
) -> std::result::Result<(), ApiError> {
    let polar = Polar::from_env(env)?;
    let db = env.d1("DB")?;
    let now = license::now()?;
    sync_key_statuses(&polar, &db, customer_id, now).await?;

    let granted_json = serde_json::to_string(granted).map_err(Error::from)?;
    for &new_key in granted {
        let rebought: Option<Rebought> = query!(
            &db,
            REBOUGHT,
            customer_id.to_string(),
            new_key.to_string(),
            &granted_json
        )?
        .first(None)
        .await?;
        if rebought.is_some_and(|r| r.known_key == 0 && r.devices > 0) {
            Migration {
                polar: &polar,
                db: &db,
                benefit_id,
                customer_id,
                new_key,
                granted,
                now,
            }
            .run(None)
            .await?;
            break;
        }
    }
    Ok(())
}

async fn sync_key_statuses(
    polar: &Polar,
    db: &D1Database,
    customer_id: Uuid,
    now: Timestamp,
) -> std::result::Result<(), ApiError> {
    let keys: Vec<KeyRow> = query!(db, CUSTOMER_KEYS, customer_id.to_string())?
        .all()
        .await?
        .results()?;
    let mut statements = Vec::new();
    for row in keys {
        let key_id = license::parse_uuid("key_id", &row.key_id)?;
        let status = match polar.license_key(key_id).await {
            Ok(with) => with.license_key.status,
            Err(PolarError::NotFound) => LicenseKeyStatus::Revoked,
            Err(PolarError::Upstream) => {
                console_warn!("key status sync skipped {key_id}, polar is unreachable");
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        statements.push(license::set_key_status(db, &row.key_id, status, now)?);
    }
    if !statements.is_empty() {
        db.batch(statements).await?;
    }
    Ok(())
}
