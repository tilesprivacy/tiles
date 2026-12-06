use serde::Deserialize;
use tiles_license_core::entitlement::{LicenseKeyStatus, LicenseState, Resolution, resolve};
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::CustomerState;
use uuid::Uuid;
use worker::{D1Database, D1PreparedStatement, RouteContext, console_warn, query};

use crate::auth::{Device, Limit};
use crate::license::{self, RECHECK_AFTER};
use crate::migrate::Migration;
use crate::polar::{Polar, PolarError};
use crate::{ApiError, ApiResult};

pub(crate) const REFRESH_DID_LIMIT: Limit = Limit::new("REFRESH_DID_LIMIT", 60);

const LOOKUP: &str = "SELECT a.polar_activation_id AS activation_id,
        a.polar_license_key_id AS key_id, a.polar_customer_id AS customer_id,
        a.last_polar_verified_at AS verified_at, k.status AS key_status, c.benefit_granted,
        c.period_end, c.cancel_at_period_end, c.state_synced_at
    FROM activations a
    JOIN license_keys k ON k.polar_license_key_id = a.polar_license_key_id
    JOIN customers c ON c.polar_customer_id = a.polar_customer_id
    WHERE a.device_did = ?1 AND a.active = 1";

#[derive(Deserialize)]
struct Row {
    activation_id: String,
    key_id: String,
    customer_id: String,
    verified_at: i64,
    key_status: String,
    benefit_granted: i64,
    period_end: Option<i64>,
    cancel_at_period_end: Option<i64>,
    state_synced_at: i64,
}

const VERIFIED: &str =
    "UPDATE activations SET last_polar_verified_at = ?2 WHERE polar_activation_id = ?1";
const TOUCH: &str = "UPDATE activations SET last_refreshed_at = ?2 WHERE polar_activation_id = ?1";
const CUSTOMER_GONE: &str = "UPDATE customers SET benefit_granted = 0, state_synced_at = ?2,
        updated_at = ?2
    WHERE polar_customer_id = ?1";

struct Sync<'a> {
    polar: &'a Polar,
    db: &'a D1Database,
    benefit_id: Uuid,
    customer_id: Uuid,
    now: jiff::Timestamp,
}

impl Sync<'_> {
    // polar being down never locks a device out, the d1 copy stands in
    async fn state(
        &self,
        previous: Option<tiles_license_core::entitlement::Period>,
        statements: &mut Vec<D1PreparedStatement>,
    ) -> Result<Option<(CustomerState, license::CustomerRow)>, ApiError> {
        match self.polar.customer_state(self.customer_id).await {
            Ok(state) => {
                let row = license::customer_row(&state, self.benefit_id, previous);
                statements.push(license::upsert_customer(
                    self.db,
                    self.customer_id,
                    &row,
                    self.now,
                    self.now,
                )?);
                Ok(Some((state, row)))
            }
            Err(PolarError::Upstream) => {
                console_warn!("refresh using cached state for {}", self.customer_id);
                Ok(None)
            }
            Err(PolarError::NotFound) => {
                query!(
                    self.db,
                    CUSTOMER_GONE,
                    self.customer_id.to_string(),
                    self.now.as_microsecond()
                )?
                .run()
                .await?;
                Err(license::revoked())
            }
            Err(err) => Err(err.into()),
        }
    }
}

pub(crate) async fn refresh(device: Device, ctx: RouteContext<()>) -> ApiResult {
    let did = device.did();
    let now = license::now()?;
    let db = ctx.d1("DB")?;
    let row: Option<Row> = query!(&db, LOOKUP, did)?.first(None).await?;
    let Some(row) = row else {
        return Err(ApiError::new(
            ErrorCode::DeviceNotActivated,
            "device has no active license",
        ));
    };
    let polar = Polar::from_env(&ctx.env)?;
    let plus_products = license::plus_products(&ctx.env)?;
    let sync = Sync {
        polar: &polar,
        db: &db,
        benefit_id: license::benefit_id(&ctx.env)?,
        customer_id: license::parse_uuid("customer_id", &row.customer_id)?,
        now,
    };
    let mut statements = Vec::new();
    let mut activation_id = row.activation_id.clone();
    let mut key_status = license::key_status(&row.key_status)?;

    if now.duration_since(license::from_micros(row.verified_at)?) >= RECHECK_AFTER {
        let key_id = license::parse_uuid("key_id", &row.key_id)?;
        let polar_activation = license::parse_uuid("activation_id", &row.activation_id)?;
        match polar.activation(key_id, polar_activation).await {
            Ok(activation) => {
                key_status = activation.license_key.status;
                statements.push(query!(
                    &db,
                    VERIFIED,
                    &row.activation_id,
                    now.as_microsecond()
                )?);
                statements.push(license::set_key_status(&db, &row.key_id, key_status, now)?);
            }
            Err(PolarError::NotFound) => {
                license::deactivate(&db, &row.activation_id, now)?
                    .run()
                    .await?;
                return Err(ApiError::new(
                    ErrorCode::ActivationNotFound,
                    "device was deactivated in the polar customer portal",
                ));
            }
            Err(PolarError::Upstream) => {
                console_warn!(
                    "refresh skipping activation check for {}",
                    row.activation_id
                );
            }
            Err(err) => return Err(err.into()),
        }
    }

    let previous = license::period(row.period_end, row.cancel_at_period_end)?;
    let mut benefit_granted = row.benefit_granted == 1;
    let synced_at = license::from_micros(row.state_synced_at)?;
    let mut state = None;
    let stale = now.duration_since(synced_at) >= RECHECK_AFTER
        || previous.is_some_and(|period| now >= period.end);
    // a dead key needs the current grant to find the key the customer re-bought
    if stale || key_status != LicenseKeyStatus::Granted {
        state = sync.state(previous, &mut statements).await?;
    }
    if key_status != LicenseKeyStatus::Granted
        && let Some((state, _)) = &state
    {
        let granted: Vec<Uuid> = state.granted_keys(sync.benefit_id).collect();
        for &new_key in granted.iter().filter(|key| key.to_string() != row.key_id) {
            let migration = Migration {
                polar: &polar,
                db: &db,
                benefit_id: sync.benefit_id,
                customer_id: sync.customer_id,
                new_key,
                granted: &granted,
                now,
            };
            match migration.run(Some(did)).await {
                Ok((key, moved)) => {
                    if let Some(moved) = moved.into_iter().find(|moved| moved.did == did) {
                        activation_id = moved.activation_id.to_string();
                        key_status = key.status;
                        break;
                    }
                }
                Err(err) if err.code() == ErrorCode::ActivationInProgress => return Err(err),
                Err(_) => console_warn!("lazy migration of {did} to {new_key} failed"),
            }
        }
    }
    if let Some((_, customer)) = &state {
        benefit_granted = customer.benefit_granted;
    }

    let subscriptions = state
        .as_ref()
        .map(|(state, _)| state.active_subscriptions.as_slice())
        .unwrap_or_default();
    let resolution = resolve(&LicenseState {
        benefit_granted,
        key_status,
        subscriptions,
        plus_products: &plus_products,
        previous_period: previous,
    });
    if matches!(resolution, Resolution::Licensed { .. }) {
        statements.push(query!(&db, TOUCH, &activation_id, now.as_microsecond())?);
    }
    if !statements.is_empty() {
        db.batch(statements).await?;
    }
    match resolution {
        Resolution::Licensed {
            entitlements,
            period,
        } => license::token_response(&ctx.env, did, entitlements, period, now),
        Resolution::Revoked => Err(license::revoked()),
    }
}
