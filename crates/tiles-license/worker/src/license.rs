use jiff::{SignedDuration, Timestamp};
use serde::{Serialize, Serializer};
use serde_json::json;
use tiles_license_core::entitlement::{Entitlement, LicenseKeyStatus, Period};
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::{CustomerState, LicenseKey};
use tiles_license_core::token::{Claims, LicenseStatus, SigningKey, sign_token};
use uuid::Uuid;
use worker::{
    D1Database, D1PreparedStatement, Date, Env, Error, Response, Result, console_warn, query,
};

use crate::{ApiError, ApiResult};

pub(crate) const TOKEN_TTL: SignedDuration = SignedDuration::from_hours(24);
pub(crate) const RECHECK_AFTER: SignedDuration = SignedDuration::from_hours(12);
pub(crate) const DEFAULT_LABEL: &str = "Tiles device";

pub(crate) fn now() -> Result<Timestamp> {
    Timestamp::from_millisecond(Date::now().as_millis() as i64)
        .map_err(|err| Error::RustError(format!("clock: {err}")))
}

pub(crate) fn from_micros(value: i64) -> Result<Timestamp> {
    Timestamp::from_microsecond(value).map_err(|err| Error::RustError(format!("timestamp: {err}")))
}

pub(crate) fn parse_uuid(name: &str, value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|err| Error::RustError(format!("{name}: {err}")))
}

pub(crate) fn benefit_id(env: &Env) -> Result<Uuid> {
    parse_uuid(
        "POLAR_LICENSE_BENEFIT_ID",
        &env.var("POLAR_LICENSE_BENEFIT_ID")?.to_string(),
    )
}

pub(crate) fn plus_products(env: &Env) -> Result<Vec<Uuid>> {
    serde_json::from_str(&env.var("POLAR_PLUS_PRODUCT_IDS")?.to_string())
        .map_err(|err| Error::RustError(format!("POLAR_PLUS_PRODUCT_IDS: {err}")))
}

pub(crate) fn key_status(value: &str) -> Result<LicenseKeyStatus> {
    match value {
        "granted" => Ok(LicenseKeyStatus::Granted),
        "revoked" => Ok(LicenseKeyStatus::Revoked),
        "disabled" => Ok(LicenseKeyStatus::Disabled),
        other => Err(Error::RustError(format!("key status {other}"))),
    }
}

fn key_status_str(status: LicenseKeyStatus) -> &'static str {
    match status {
        LicenseKeyStatus::Granted => "granted",
        LicenseKeyStatus::Revoked => "revoked",
        LicenseKeyStatus::Disabled | LicenseKeyStatus::Unknown => "disabled",
    }
}

// query! goes through serde, and a plain &[u8] would bind as a js number array
pub(crate) struct Blob<'a>(pub(crate) &'a [u8]);

impl Serialize for Blob<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

pub(crate) fn period(end: Option<i64>, cancel_at_end: Option<i64>) -> Result<Option<Period>> {
    end.map(|end| {
        Ok(Period {
            end: from_micros(end)?,
            cancel_at_end: cancel_at_end == Some(1),
        })
    })
    .transpose()
}

pub(crate) struct CustomerRow {
    pub(crate) benefit_granted: bool,
    pub(crate) period: Option<Period>,
}

// same period rule as resolve(), stored even when the benefit is gone
pub(crate) fn customer_row(
    state: &CustomerState,
    benefit_id: Uuid,
    previous: Option<Period>,
) -> CustomerRow {
    let benefit_granted = state.benefit_granted(benefit_id);
    let latest = state
        .active_subscriptions
        .iter()
        .max_by_key(|subscription| subscription.current_period_end)
        .map(|subscription| Period {
            end: subscription.current_period_end,
            cancel_at_end: subscription.cancel_at_period_end,
        });
    CustomerRow {
        benefit_granted,
        period: latest.or(previous.filter(|_| benefit_granted)),
    }
}

const PREVIOUS_PERIOD: &str =
    "SELECT period_end, cancel_at_period_end FROM customers WHERE polar_customer_id = ?1";

#[derive(serde::Deserialize)]
struct PeriodRow {
    period_end: Option<i64>,
    cancel_at_period_end: Option<i64>,
}

pub(crate) async fn previous_period(db: &D1Database, customer_id: Uuid) -> Result<Option<Period>> {
    let row: Option<PeriodRow> = query!(db, PREVIOUS_PERIOD, customer_id.to_string())?
        .first(None)
        .await?;
    match row {
        Some(row) => period(row.period_end, row.cancel_at_period_end),
        None => Ok(None),
    }
}

// a stale webhook never overwrites a newer sync
const UPSERT_CUSTOMER: &str = "INSERT INTO customers (polar_customer_id, benefit_granted,
        period_end, cancel_at_period_end, state_synced_at, updated_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6)
    ON CONFLICT (polar_customer_id) DO UPDATE SET
        benefit_granted = excluded.benefit_granted,
        period_end = excluded.period_end,
        cancel_at_period_end = excluded.cancel_at_period_end,
        state_synced_at = excluded.state_synced_at,
        updated_at = excluded.updated_at
    WHERE excluded.state_synced_at >= customers.state_synced_at";

pub(crate) fn upsert_customer(
    db: &D1Database,
    customer_id: Uuid,
    row: &CustomerRow,
    synced_at: Timestamp,
    now: Timestamp,
) -> Result<D1PreparedStatement> {
    query!(
        db,
        UPSERT_CUSTOMER,
        customer_id.to_string(),
        i64::from(row.benefit_granted),
        row.period.map(|period| period.end.as_microsecond()),
        row.period.map(|period| i64::from(period.cancel_at_end)),
        synced_at.as_microsecond(),
        now.as_microsecond(),
    )
}

const UPSERT_KEY: &str = "INSERT INTO license_keys (polar_license_key_id, polar_customer_id,
        polar_benefit_id, key_hash, display_key, status, limit_activations, updated_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
    ON CONFLICT (polar_license_key_id) DO UPDATE SET
        display_key = excluded.display_key,
        status = excluded.status,
        limit_activations = excluded.limit_activations,
        updated_at = excluded.updated_at
    WHERE excluded.updated_at >= license_keys.updated_at";

pub(crate) fn upsert_key(
    db: &D1Database,
    key: &LicenseKey,
    now: Timestamp,
) -> Result<D1PreparedStatement> {
    let limit = key
        .limit_activations
        .ok_or_else(|| Error::RustError(format!("license key {} has no limit", key.id)))?;
    query!(
        db,
        UPSERT_KEY,
        key.id.to_string(),
        key.customer_id.to_string(),
        key.benefit_id.to_string(),
        Blob(&key.key.sha256()),
        &key.display_key,
        key_status_str(key.status),
        limit,
        now.as_microsecond(),
    )
}

const SET_KEY_STATUS: &str = "UPDATE license_keys SET status = ?2, updated_at = ?3
    WHERE polar_license_key_id = ?1 AND updated_at <= ?3";

pub(crate) fn set_key_status(
    db: &D1Database,
    key_id: &str,
    status: LicenseKeyStatus,
    now: Timestamp,
) -> Result<D1PreparedStatement> {
    query!(
        db,
        SET_KEY_STATUS,
        key_id,
        key_status_str(status),
        now.as_microsecond()
    )
}

// reactivates the row when polar hands back an activation d1 already marked inactive
const UPSERT_ACTIVATION: &str = "INSERT INTO activations (polar_activation_id, device_did,
        polar_license_key_id, polar_customer_id, device_label, active, created_at,
        last_refreshed_at, last_polar_verified_at, deactivated_at)
    VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6, ?6, NULL)
    ON CONFLICT (polar_activation_id) DO UPDATE SET
        device_label = coalesce(excluded.device_label, activations.device_label),
        active = 1,
        last_refreshed_at = excluded.last_refreshed_at,
        last_polar_verified_at = excluded.last_polar_verified_at,
        deactivated_at = NULL";

pub(crate) struct NewActivation<'a> {
    pub(crate) activation_id: Uuid,
    pub(crate) did: &'a str,
    pub(crate) key_id: Uuid,
    pub(crate) customer_id: Uuid,
    pub(crate) label: Option<&'a str>,
}

pub(crate) fn upsert_activation(
    db: &D1Database,
    activation: &NewActivation<'_>,
    now: Timestamp,
) -> Result<D1PreparedStatement> {
    query!(
        db,
        UPSERT_ACTIVATION,
        activation.activation_id.to_string(),
        activation.did,
        activation.key_id.to_string(),
        activation.customer_id.to_string(),
        activation.label,
        now.as_microsecond(),
    )
}

const DEACTIVATE: &str = "UPDATE activations SET active = 0, deactivated_at = ?2
    WHERE polar_activation_id = ?1 AND active = 1";

pub(crate) fn deactivate(
    db: &D1Database,
    activation_id: &str,
    now: Timestamp,
) -> Result<D1PreparedStatement> {
    query!(db, DEACTIVATE, activation_id, now.as_microsecond())
}

const LOCK: &str = "INSERT INTO activation_locks (device_did, expires_at) VALUES (?1, ?2)
    ON CONFLICT (device_did) DO UPDATE SET expires_at = excluded.expires_at
    WHERE activation_locks.expires_at <= ?3";
const UNLOCK: &str = "DELETE FROM activation_locks WHERE device_did = ?1 AND expires_at = ?2";
const LOCK_TTL_US: i64 = 30_000_000;

pub(crate) async fn lock(db: &D1Database, did: &str) -> std::result::Result<i64, ApiError> {
    let now = now()?.as_microsecond();
    let held_until = now + LOCK_TTL_US;
    let locked = query!(db, LOCK, did, held_until, now)?.run().await?;
    match locked.meta()?.and_then(|meta| meta.changes) {
        Some(1) => Ok(held_until),
        Some(0) => Err(ApiError::new(
            ErrorCode::ActivationInProgress,
            "another activation for this device is in progress",
        )),
        changes => {
            Err(Error::RustError(format!("activation lock changed {changes:?} rows")).into())
        }
    }
}

pub(crate) async fn unlock(db: &D1Database, did: &str, held_until: i64) {
    let unlocked = match query!(db, UNLOCK, did, held_until) {
        Ok(statement) => statement.run().await.map(|_| ()),
        Err(err) => Err(err),
    };
    if let Err(err) = unlocked {
        console_warn!("activation unlock failed for {did}: {err}");
    }
}

pub(crate) fn revoked() -> ApiError {
    ApiError::new(ErrorCode::LicenseRevoked, "license is no longer active")
}

pub(crate) fn token_response(
    env: &Env,
    did: &str,
    entitlements: Vec<Entitlement>,
    period: Option<Period>,
    now: Timestamp,
) -> ApiResult {
    let kid = env.var("PASETO_ACTIVE_KID")?.to_string();
    let secret = env.secret("PASETO_ACTIVE_SECRET")?.to_string();
    let key = SigningKey::from_paserk(&kid, &secret)
        .map_err(|err| Error::RustError(format!("PASETO_ACTIVE_SECRET: {err}")))?;
    let expires_at = now + TOKEN_TTL;
    let claims = Claims {
        iss: env.var("TOKEN_ISSUER")?.to_string(),
        sub: did.to_owned(),
        iat: now,
        exp: expires_at,
        jti: Uuid::now_v7(),
        license_status: LicenseStatus::Active,
        entitlements,
        period_end: period.map(|period| period.end),
    };
    let token =
        sign_token(&key, &claims).map_err(|err| Error::RustError(format!("sign token: {err}")))?;
    let mut response = Response::from_json(&json!({
        "token": token,
        "expires_at": expires_at,
        "status": "active",
        "entitlements": claims.entitlements,
    }))?;
    response.headers_mut().set("cache-control", "no-store")?;
    Ok(response)
}
