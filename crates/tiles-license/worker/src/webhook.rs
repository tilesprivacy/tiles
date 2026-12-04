use serde::Deserialize;
use tiles_license_core::polar::CustomerState;
use tiles_license_core::polar_webhook::{WebhookSecret, verify_polar_webhook};
use uuid::Uuid;
use worker::{Context, Env, Error, Request, Response, Result, console_error, console_log, query};

use crate::auth::read_body;
use crate::license;
use crate::migrate;
use crate::polar::Polar;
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
            WHERE polar_customer_id = ?1 AND active = 1 AND polar_license_key_id != ?2) AS devices";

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

    for new_key in state.granted_keys(benefit_id) {
        let rebought: Option<Rebought> =
            query!(&db, REBOUGHT, state.id.to_string(), new_key.to_string())?
                .first(None)
                .await?;
        if rebought.is_some_and(|r| r.known_key == 0 && r.devices > 0) {
            ctx.wait_until(run_migration(env, state.id, new_key, benefit_id));
            break;
        }
    }
    Ok(Response::empty()?)
}

// failures here are picked up later by the lazy path on /refresh
async fn run_migration(env: Env, customer_id: Uuid, new_key: Uuid, benefit_id: Uuid) {
    let outcome = async {
        let polar = Polar::from_env(&env)?;
        let db = env.d1("DB")?;
        let now = license::now()?;
        migrate::migrate(&polar, &db, benefit_id, customer_id, new_key, None, now)
            .await
            .map(|_| ())
    };
    if outcome.await.is_err() {
        console_error!("background migration of {customer_id} to {new_key} failed");
    }
}
