use jiff::Timestamp;
use serde::Deserialize;
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::LicenseKey;
use uuid::Uuid;
use worker::{D1Database, console_error, console_log, query};

use crate::ApiError;
use crate::license::{self, NewActivation};
use crate::polar::{Polar, PolarError};

const DEVICES: &str = "SELECT polar_activation_id AS activation_id, device_did AS did,
        device_label AS label
    FROM activations
    WHERE polar_customer_id = ?1 AND active = 1 AND polar_license_key_id != ?2
        AND (?3 IS NULL OR device_did = ?3)
    ORDER BY last_refreshed_at DESC";

#[derive(Deserialize)]
struct DeviceRow {
    activation_id: String,
    did: String,
    label: Option<String>,
}

pub(crate) struct Moved {
    pub(crate) did: String,
    pub(crate) activation_id: Uuid,
}

// moves a re-purchasing customer's active devices onto their new key, newest first, until the
// new key's slots run out. `only` limits it to one device for the lazy refresh path.
pub(crate) async fn migrate(
    polar: &Polar,
    db: &D1Database,
    benefit_id: Uuid,
    customer_id: Uuid,
    new_key_id: Uuid,
    only: Option<&str>,
    now: Timestamp,
) -> Result<(LicenseKey, Vec<Moved>), ApiError> {
    let with = polar
        .license_key(new_key_id)
        .await
        .map_err(|err| match err {
            PolarError::NotFound => PolarError::Internal,
            err => err,
        })?;
    let new_key = with.license_key;
    if new_key.customer_id != customer_id || new_key.benefit_id != benefit_id {
        console_error!("migration target key {new_key_id} is not this customer's plus key");
        return Err(ApiError::new(ErrorCode::InternalError, "internal error"));
    }
    license::upsert_key(db, &new_key, now)?.run().await?;

    let devices: Vec<DeviceRow> = query!(
        db,
        DEVICES,
        customer_id.to_string(),
        new_key_id.to_string(),
        only
    )?
    .all()
    .await?
    .results()?;
    let limit = usize::try_from(new_key.limit_activations.unwrap_or(0)).unwrap_or(0);
    let mut used = with.activations.len();
    let mut moved = Vec::new();
    for device in devices {
        let existing = with
            .activations
            .iter()
            .find(|a| a.meta.did.as_deref() == Some(device.did.as_str()));
        let activation_id = match existing {
            Some(existing) => existing.id,
            None if used >= limit => continue,
            None => {
                let label = device.label.as_deref().unwrap_or(license::DEFAULT_LABEL);
                match polar.activate(&new_key.key, label, &device.did).await {
                    Ok(created) => {
                        used += 1;
                        created.id
                    }
                    Err(PolarError::NotPermitted) => {
                        used = limit;
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        db.batch(vec![
            license::deactivate(db, &device.activation_id, now)?,
            license::upsert_activation(
                db,
                &NewActivation {
                    activation_id,
                    did: &device.did,
                    key_id: new_key_id,
                    customer_id,
                    label: device.label.as_deref(),
                },
                now,
            )?,
        ])
        .await?;
        moved.push(Moved {
            did: device.did,
            activation_id,
        });
    }
    console_log!(
        "migrated {} devices of {customer_id} to key {new_key_id}",
        moved.len()
    );
    Ok((new_key, moved))
}
