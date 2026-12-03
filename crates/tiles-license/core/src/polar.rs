use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::entitlement::{LicenseKeyStatus, Subscription};

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct LicenseKeySecret(String);

impl LicenseKeySecret {
    pub fn new(key: String) -> Self {
        Self(key)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn sha256(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

impl fmt::Debug for LicenseKeySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LicenseKeySecret([redacted])")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LicenseKey {
    pub id: Uuid,
    pub customer_id: Uuid,
    pub benefit_id: Uuid,
    pub key: LicenseKeySecret,
    pub display_key: String,
    pub status: LicenseKeyStatus,
    pub limit_activations: Option<i64>,
    pub expires_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivationMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub did: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ActivationSummary {
    pub id: Uuid,
    pub label: String,
    #[serde(default)]
    pub meta: ActivationMeta,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LicenseKeyWithActivations {
    #[serde(flatten)]
    pub license_key: LicenseKey,
    pub activations: Vec<ActivationSummary>,
}

// activate and get-activation responses share these fields
#[derive(Debug, Clone, Deserialize)]
pub struct Activation {
    pub id: Uuid,
    pub license_key_id: Uuid,
    pub label: String,
    #[serde(default)]
    pub meta: ActivationMeta,
    pub license_key: LicenseKey,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GrantProperties {
    #[serde(default)]
    pub license_key_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BenefitGrant {
    pub benefit_id: Uuid,
    #[serde(default)]
    pub properties: GrantProperties,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CustomerState {
    pub id: Uuid,
    pub active_subscriptions: Vec<Subscription>,
    pub granted_benefits: Vec<BenefitGrant>,
}

impl CustomerState {
    pub fn benefit_granted(&self, benefit_id: Uuid) -> bool {
        self.granted_benefits
            .iter()
            .any(|grant| grant.benefit_id == benefit_id)
    }

    pub fn granted_key(&self, benefit_id: Uuid) -> Option<Uuid> {
        self.granted_benefits
            .iter()
            .find(|grant| grant.benefit_id == benefit_id)
            .and_then(|grant| grant.properties.license_key_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_fips_vector() {
        let digest = LicenseKeySecret::new("abc".into()).sha256();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn debug_hides_key() {
        let key = LicenseKeySecret::new("TILES-SECRET-1234".into());
        assert_eq!(format!("{key:?}"), "LicenseKeySecret([redacted])");
    }
}
