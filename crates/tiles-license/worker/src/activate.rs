use serde::Deserialize;
use tiles_license_core::entitlement::{LicenseKeyStatus, LicenseState, Resolution, resolve};
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::{LicenseKey, LicenseKeySecret};
use uuid::Uuid;
use worker::{D1Database, Error, RouteContext, console_warn, query};

use crate::auth::{Device, Limit};
use crate::license::{self, Blob, CustomerRow, NewActivation};
use crate::polar::{Polar, PolarError};
use crate::{ApiError, ApiResult};

pub(crate) const ACTIVATE_DID_LIMIT: Limit = Limit::new("ACTIVATE_DID_LIMIT", 60);

const MAX_KEY_LEN: usize = 128;
const MAX_LABEL_CHARS: usize = 64;

#[derive(Deserialize)]
struct ActivateRequest {
    license_key: String,
    #[serde(default)]
    device_label: Option<String>,
}

const CURRENT: &str = "SELECT a.polar_activation_id AS activation_id,
        a.polar_license_key_id AS key_id, k.status AS key_status, k.key_hash = ?2 AS same_key
    FROM activations a
    JOIN license_keys k ON k.polar_license_key_id = a.polar_license_key_id
    WHERE a.device_did = ?1 AND a.active = 1";

#[derive(Deserialize)]
struct Current {
    activation_id: String,
    key_id: String,
    key_status: String,
    same_key: i64,
}

const KNOWN_KEY: &str = "SELECT 1 AS known FROM license_keys WHERE key_hash = ?1";

const UNLISTED: &str = "SELECT polar_activation_id AS activation_id FROM activations
    WHERE polar_license_key_id = ?1 AND active = 1
        AND polar_activation_id NOT IN (SELECT value FROM json_each(?2))";

#[derive(Deserialize)]
struct Unlisted {
    activation_id: String,
}

const LOCK: &str = "INSERT INTO activation_locks (device_did, expires_at) VALUES (?1, ?2)
    ON CONFLICT (device_did) DO UPDATE SET expires_at = excluded.expires_at
    WHERE activation_locks.expires_at <= ?3";
const UNLOCK: &str = "DELETE FROM activation_locks WHERE device_did = ?1 AND expires_at = ?2";
const LOCK_TTL_US: i64 = 30_000_000;

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ApiError {
    ApiError::new(ErrorCode::InvalidRequest, message)
}

fn check_key(key: String) -> Result<LicenseKeySecret, ApiError> {
    if key.is_empty() || key.len() > MAX_KEY_LEN || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(
            "license_key must be 1 to 128 printable ascii characters",
        ));
    }
    Ok(LicenseKeySecret::new(key))
}

fn check_label(label: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(label) = label else {
        return Ok(None);
    };
    let label = label.trim();
    if label.chars().any(char::is_control) {
        return Err(invalid("device_label must not contain control characters"));
    }
    if label.chars().count() > MAX_LABEL_CHARS {
        return Err(invalid("device_label is longer than 64 characters"));
    }
    Ok((!label.is_empty()).then(|| label.to_owned()))
}

// polar's validate 404 can't tell revoked from unknown, so a key we've seen counts as revoked
// even when d1 still says granted, its status lags until the next refresh check
async fn missing_key(db: &D1Database, hash: &[u8; 32]) -> Result<ApiError, ApiError> {
    let known: Option<i64> = query!(db, KNOWN_KEY, Blob(hash))?
        .first(Some("known"))
        .await?;
    Ok(match known {
        Some(_) => license::revoked(),
        None => ApiError::new(ErrorCode::LicenseNotFound, "license key not found"),
    })
}

struct Bound {
    license_key: LicenseKey,
    activation_id: Uuid,
    // every activation polar has on the key, only known on a fresh bind
    live: Option<Vec<Uuid>>,
}

async fn lock(db: &D1Database, did: &str, now: i64, held_until: i64) -> Result<(), ApiError> {
    let locked = query!(db, LOCK, did, held_until, now)?.run().await?;
    match locked.meta()?.and_then(|meta| meta.changes) {
        Some(1) => Ok(()),
        Some(0) => Err(ApiError::new(
            ErrorCode::ActivationInProgress,
            "another activation for this device is in progress",
        )),
        changes => {
            Err(Error::RustError(format!("activation lock changed {changes:?} rows")).into())
        }
    }
}

async fn unlock(db: &D1Database, did: &str, held_until: i64) -> worker::Result<()> {
    query!(db, UNLOCK, did, held_until)?.run().await?;
    Ok(())
}

pub(crate) async fn activate(device: Device, ctx: RouteContext<()>) -> ApiResult {
    let db = ctx.d1("DB")?;
    let now = license::now()?.as_microsecond();
    let held_until = now + LOCK_TTL_US;
    lock(&db, device.did(), now, held_until).await?;
    let result = activate_locked(&device, &ctx).await;
    if let Err(err) = unlock(&db, device.did(), held_until).await {
        console_warn!("activation unlock failed for {}: {err}", device.did());
    }
    result
}

async fn activate_locked(device: &Device, ctx: &RouteContext<()>) -> ApiResult {
    let request: ActivateRequest =
        serde_json::from_slice(device.body()).map_err(|err| invalid(format!("body: {err}")))?;
    let key = check_key(request.license_key)?;
    let label = check_label(request.device_label)?;
    let hash = key.sha256();
    let did = device.did();
    let now = license::now()?;
    let benefit_id = license::benefit_id(&ctx.env)?;
    let plus_products = license::plus_products(&ctx.env)?;
    let polar = Polar::from_env(&ctx.env)?;
    let db = ctx.d1("DB")?;

    let current: Option<Current> = query!(&db, CURRENT, did, Blob(&hash))?.first(None).await?;
    let mut stale = None;
    let mut bound = None;
    if let Some(current) = current {
        let same_key = current.same_key == 1;
        let dead_key = current.key_status != "granted";
        if !same_key && dead_key {
            stale = Some(current.activation_id);
        } else {
            let key_id = license::parse_uuid("key_id", &current.key_id)?;
            let activation_id = license::parse_uuid("activation_id", &current.activation_id)?;
            match polar.activation(key_id, activation_id).await {
                Ok(activation) if same_key => {
                    bound = Some(Bound {
                        license_key: activation.license_key,
                        activation_id,
                        live: None,
                    })
                }
                // d1's key status lags polar until the next refresh check
                Ok(activation) if activation.license_key.status != LicenseKeyStatus::Granted => {
                    stale = Some(current.activation_id)
                }
                Ok(_) => {
                    return Err(ApiError::new(
                        ErrorCode::AlreadyActivated,
                        "device is active on another license key, deactivate it first",
                    ));
                }
                Err(PolarError::NotFound) => stale = Some(current.activation_id),
                Err(err) => return Err(err.into()),
            }
        }
    }

    let bound = match bound {
        Some(bound) => bound,
        None => bind(&polar, &db, &key, &hash, benefit_id, did, label.as_deref()).await?,
    };
    let license_key = bound.license_key;

    let previous = license::previous_period(&db, license_key.customer_id).await?;
    let state = polar
        .customer_state(license_key.customer_id)
        .await
        .map_err(|err| match err {
            PolarError::NotFound => PolarError::Internal,
            err => err,
        })?;
    let row = license::customer_row(&state, benefit_id, previous);

    let mut statements = vec![
        license::upsert_customer(&db, license_key.customer_id, &row, now, now)?,
        license::upsert_key(&db, &license_key, now)?,
    ];
    if let Some(stale) = &stale {
        statements.push(license::deactivate(&db, stale, now)?);
    }
    if let Some(live) = &bound.live {
        let live: Vec<String> = live.iter().map(Uuid::to_string).collect();
        let unlisted: Vec<Unlisted> = query!(
            &db,
            UNLISTED,
            license_key.id.to_string(),
            serde_json::to_string(&live)?,
        )?
        .all()
        .await?
        .results()?;
        for Unlisted { activation_id } in unlisted {
            let id = license::parse_uuid("activation_id", &activation_id)?;
            match polar.activation(license_key.id, id).await {
                Ok(_) => {}
                Err(PolarError::NotFound) => {
                    statements.push(license::deactivate(&db, &activation_id, now)?)
                }
                Err(_) => console_warn!("reconcile skipped {activation_id}, polar check failed"),
            }
        }
    }
    statements.push(license::upsert_activation(
        &db,
        &NewActivation {
            activation_id: bound.activation_id,
            did,
            key_id: license_key.id,
            customer_id: license_key.customer_id,
            label: label.as_deref(),
        },
        now,
    )?);
    db.batch(statements).await?;

    let CustomerRow {
        benefit_granted, ..
    } = row;
    let resolution = resolve(&LicenseState {
        benefit_granted,
        key_status: license_key.status,
        subscriptions: &state.active_subscriptions,
        plus_products: &plus_products,
        previous_period: previous,
    });
    match resolution {
        Resolution::Licensed {
            entitlements,
            period,
        } => license::token_response(&ctx.env, did, entitlements, period, now),
        Resolution::Revoked => Err(license::revoked()),
    }
}

async fn bind(
    polar: &Polar,
    db: &D1Database,
    key: &LicenseKeySecret,
    hash: &[u8; 32],
    benefit_id: Uuid,
    did: &str,
    label: Option<&str>,
) -> Result<Bound, ApiError> {
    let validated = match polar.validate(key, benefit_id).await {
        Ok(validated) => validated,
        Err(PolarError::NotFound) => return Err(missing_key(db, hash).await?),
        Err(err) => return Err(err.into()),
    };
    let not_found = || ApiError::new(ErrorCode::LicenseNotFound, "license key not found");
    let with = match polar.license_key(validated.id).await {
        Ok(with) => with,
        Err(PolarError::NotFound) => return Err(not_found()),
        Err(err) => return Err(err.into()),
    };
    let mut live: Vec<Uuid> = with.activations.iter().map(|a| a.id).collect();
    // a retry after a failed d1 write finds its own activation instead of taking a new slot
    let existing = with
        .activations
        .iter()
        .find(|a| a.meta.did.as_deref() == Some(did));
    let activation_id = match existing {
        Some(existing) => existing.id,
        None => {
            let created = match polar
                .activate(key, label.unwrap_or(license::DEFAULT_LABEL), did)
                .await
            {
                Ok(created) => created,
                Err(PolarError::NotPermitted) => {
                    return Err(ApiError::new(
                        ErrorCode::ActivationLimitReached,
                        "license key has reached its device limit, free one in the polar customer portal",
                    ));
                }
                Err(PolarError::NotFound) => return Err(not_found()),
                Err(err) => return Err(err.into()),
            };
            live.push(created.id);
            created.id
        }
    };
    Ok(Bound {
        license_key: with.license_key,
        activation_id,
        live: Some(live),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_key_shape() {
        assert!(check_key("TILES_PLUS-0D517709-AAAA-4BBB-8CCC-DDDDDDDDDDDD".into()).is_ok());
        assert!(check_key(String::new()).is_err());
        assert!(check_key("has space".into()).is_err());
        assert!(check_key("ключ".into()).is_err());
        assert!(check_key("a".repeat(129)).is_err());
        assert!(check_key("a".repeat(128)).is_ok());
    }

    #[test]
    fn cleans_label() {
        assert_eq!(check_label(None).ok(), Some(None));
        assert_eq!(check_label(Some("   ".into())).ok(), Some(None));
        assert_eq!(
            check_label(Some("  Harsh's Laptop ".into())).ok(),
            Some(Some("Harsh's Laptop".into()))
        );
        assert!(check_label(Some("tab\there".into())).is_err());
        assert!(check_label(Some("é".repeat(64))).is_ok());
        assert!(check_label(Some("é".repeat(65))).is_err());
    }
}
