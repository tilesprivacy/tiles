use jiff::Timestamp;
use serde::Deserialize;
use tiles_license_core::entitlement::LicenseKeyStatus;
use tiles_license_core::error::ErrorCode;
use tiles_license_core::polar::{LicenseKey, LicenseKeyWithActivations};
use uuid::Uuid;
use worker::{D1Database, Error, console_error, console_log, query};

use crate::ApiError;
use crate::license::{self, NewActivation};
use crate::polar::{Polar, PolarError};

const DEVICES: &str = "SELECT polar_activation_id AS activation_id, device_did AS did,
        device_label AS label
    FROM activations
    WHERE polar_customer_id = ?1 AND active = 1 AND polar_license_key_id != ?2
        AND polar_license_key_id NOT IN (SELECT value FROM json_each(?4))
        AND (?3 IS NULL OR device_did = ?3)
    ORDER BY last_refreshed_at DESC";
const STILL_ACTIVE: &str =
    "SELECT 1 AS active FROM activations WHERE polar_activation_id = ?1 AND active = 1";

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

pub(crate) struct Migration<'a> {
    pub(crate) polar: &'a Polar,
    pub(crate) db: &'a D1Database,
    pub(crate) benefit_id: Uuid,
    pub(crate) customer_id: Uuid,
    pub(crate) new_key: Uuid,
    pub(crate) granted: &'a [Uuid],
    pub(crate) now: Timestamp,
}

struct Slots {
    used: usize,
    limit: usize,
    key_saved: bool,
}

impl Migration<'_> {
    // moves a re-purchasing customer's active devices onto their new key, newest first, until the
    // new key's slots run out. `only` limits it to one device for the lazy refresh path.
    pub(crate) async fn run(
        &self,
        only: Option<&str>,
    ) -> Result<(LicenseKey, Vec<Moved>), ApiError> {
        let with = self
            .polar
            .license_key(self.new_key)
            .await
            .map_err(|err| match err {
                PolarError::NotFound => PolarError::Internal,
                err => err,
            })?;
        let new_key = &with.license_key;
        if new_key.customer_id != self.customer_id || new_key.benefit_id != self.benefit_id {
            console_error!(
                "migration target key {} is not this customer's plus key",
                self.new_key
            );
            return Err(ApiError::new(ErrorCode::InternalError, "internal error"));
        }
        if new_key.status != LicenseKeyStatus::Granted {
            console_error!("migration target key {} is not granted", self.new_key);
            return Err(license::revoked());
        }

        let granted = serde_json::to_string(self.granted).map_err(Error::from)?;
        let devices: Vec<DeviceRow> = query!(
            self.db,
            DEVICES,
            self.customer_id.to_string(),
            self.new_key.to_string(),
            only,
            granted
        )?
        .all()
        .await?
        .results()?;
        let mut slots = Slots {
            used: with.activations.len(),
            limit: usize::try_from(new_key.limit_activations.unwrap_or(0)).unwrap_or(0),
            key_saved: false,
        };
        let mut moved = Vec::new();
        for device in devices {
            let held_until = match license::lock(self.db, &device.did).await {
                Ok(held_until) => held_until,
                Err(err) if err.code() == ErrorCode::ActivationInProgress && only.is_none() => {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let result = self.move_device(&with, &device, &mut slots).await;
            license::unlock(self.db, &device.did, held_until).await;
            if let Some(activation_id) = result? {
                moved.push(Moved {
                    did: device.did,
                    activation_id,
                });
            }
        }
        console_log!(
            "migrated {} devices of {} to key {}",
            moved.len(),
            self.customer_id,
            self.new_key
        );
        Ok((with.license_key, moved))
    }

    async fn move_device(
        &self,
        with: &LicenseKeyWithActivations,
        device: &DeviceRow,
        slots: &mut Slots,
    ) -> Result<Option<Uuid>, ApiError> {
        let active: Option<i64> = query!(self.db, STILL_ACTIVE, &device.activation_id)?
            .first(Some("active"))
            .await?;
        if active.is_none() {
            return Ok(None);
        }
        let existing = with
            .activations
            .iter()
            .find(|a| a.meta.did.as_deref() == Some(device.did.as_str()));
        let activation_id = match existing {
            Some(existing) => existing.id,
            None if slots.used >= slots.limit => return Ok(None),
            None => {
                let label = device.label.as_deref().unwrap_or(license::DEFAULT_LABEL);
                match self
                    .polar
                    .activate(&with.license_key.key, label, &device.did)
                    .await
                {
                    Ok(created) => {
                        slots.used += 1;
                        created.id
                    }
                    Err(PolarError::NotPermitted) => {
                        slots.used = slots.limit;
                        return Ok(None);
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        let mut statements = Vec::with_capacity(3);
        if !slots.key_saved {
            statements.push(license::upsert_key(self.db, &with.license_key, self.now)?);
        }
        statements.push(license::deactivate(
            self.db,
            &device.activation_id,
            self.now,
        )?);
        statements.push(license::upsert_activation(
            self.db,
            &NewActivation {
                activation_id,
                did: &device.did,
                key_id: self.new_key,
                customer_id: self.customer_id,
                label: device.label.as_deref(),
            },
            self.now,
        )?);
        self.db.batch(statements).await?;
        slots.key_saved = true;
        Ok(Some(activation_id))
    }
}
