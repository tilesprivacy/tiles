use jiff::Timestamp;
use pasetors::keys::AsymmetricPublicKey;
use pasetors::paserk::FormatAsPaserk;
use pasetors::version4::V4;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyStatus {
    #[serde(rename = "next")]
    Next,
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "retiring")]
    Retiring,
}

#[derive(Serialize, Deserialize)]
struct PublishedKey {
    kid: String,
    paserk: String,
    status: KeyStatus,
    created_at: Timestamp,
}

#[derive(Serialize, Deserialize)]
struct Document {
    keys: Vec<PublishedKey>,
}

#[derive(Debug, Clone)]
pub struct KeyEntry {
    pub kid: String,
    pub key: AsymmetricPublicKey<V4>,
    pub status: KeyStatus,
    pub created_at: Timestamp,
}

#[derive(Debug, Clone)]
pub struct KeySet {
    entries: Vec<KeyEntry>,
}

#[derive(Debug, thiserror::Error)]
pub enum KeySetError {
    #[error("key set is not valid json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("kid {0} appears more than once")]
    DuplicateKid(String),
    #[error("key {0} is not a valid k4.public paserk")]
    InvalidPaserk(String),
    #[error("key set has {0} active keys, expected exactly one")]
    ActiveCount(usize),
}

fn parse_public_key(paserk: &str) -> Option<AsymmetricPublicKey<V4>> {
    let key = AsymmetricPublicKey::<V4>::try_from(paserk).ok()?;
    let point = ed25519_compact::PublicKey::from_slice(key.as_bytes()).ok()?;
    point.validate().ok()?;
    Some(key)
}

impl KeySet {
    pub fn from_json(json: &str) -> Result<Self, KeySetError> {
        let document: Document = serde_json::from_str(json)?;
        let mut entries: Vec<KeyEntry> = Vec::with_capacity(document.keys.len());
        for published in document.keys {
            if entries.iter().any(|entry| entry.kid == published.kid) {
                return Err(KeySetError::DuplicateKid(published.kid));
            }
            let Some(key) = parse_public_key(&published.paserk) else {
                return Err(KeySetError::InvalidPaserk(published.kid));
            };
            entries.push(KeyEntry {
                kid: published.kid,
                key,
                status: published.status,
                created_at: published.created_at,
            });
        }

        let active = entries
            .iter()
            .filter(|entry| entry.status == KeyStatus::Active)
            .count();
        if active != 1 {
            return Err(KeySetError::ActiveCount(active));
        }
        Ok(Self { entries })
    }

    pub fn get(&self, kid: &str) -> Option<&AsymmetricPublicKey<V4>> {
        self.entries
            .iter()
            .find(|entry| entry.kid == kid)
            .map(|entry| &entry.key)
    }

    pub fn active(&self) -> &KeyEntry {
        self.entries
            .iter()
            .find(|entry| entry.status == KeyStatus::Active)
            .expect("from_json guarantees exactly one active key")
    }

    pub fn to_json(&self) -> String {
        let keys = self
            .entries
            .iter()
            .map(|entry| {
                let mut paserk = String::new();
                FormatAsPaserk::fmt(&entry.key, &mut paserk)
                    .expect("a 32-byte key always encodes as paserk");
                PublishedKey {
                    kid: entry.kid.clone(),
                    paserk,
                    status: entry.status,
                    created_at: entry.created_at,
                }
            })
            .collect();
        serde_json::to_string(&Document { keys }).expect("key set has only string-keyed fields")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC_KEY: &str = "k4.public.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";
    const TILES_KEY: &str = "k4.public.p9PoZadngJkUEcEIjOf__GA6p8v4eJ7Z0tCu_Swf_mI";
    const IDENTITY_KEY: &str = "k4.public.AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn entry(kid: &str, paserk: &str, status: &str) -> String {
        format!(
            r#"{{"kid":"{kid}","paserk":"{paserk}","status":"{status}","created_at":"2026-11-29T00:00:00Z"}}"#
        )
    }

    fn document(entries: &[String]) -> String {
        format!(r#"{{"keys":[{}]}}"#, entries.join(","))
    }

    #[test]
    fn parses_rotation_set() {
        let json = document(&[
            entry("tiles-lic-2026-01", RFC_KEY, "retiring"),
            entry("tiles-lic-2026-02", TILES_KEY, "active"),
        ]);
        let set = KeySet::from_json(&json).unwrap();
        assert_eq!(set.active().kid, "tiles-lic-2026-02");
        assert_eq!(
            set.get("tiles-lic-2026-01").unwrap().as_bytes()[..2],
            [0x26, 0xb4]
        );
        assert!(set.get("tiles-lic-2099-01").is_none());
    }

    #[test]
    fn round_trips_through_json() {
        let json = document(&[
            entry("tiles-lic-2026-01", RFC_KEY, "active"),
            entry("tiles-lic-2026-02", TILES_KEY, "next"),
        ]);
        assert_eq!(KeySet::from_json(&json).unwrap().to_json(), json);
    }

    #[test]
    fn rejects_duplicate_kid() {
        let json = document(&[
            entry("tiles-lic-2026-01", RFC_KEY, "active"),
            entry("tiles-lic-2026-01", TILES_KEY, "next"),
        ]);
        assert!(matches!(
            KeySet::from_json(&json),
            Err(KeySetError::DuplicateKid(kid)) if kid == "tiles-lic-2026-01"
        ));
    }

    #[test]
    fn rejects_invalid_paserk() {
        for paserk in [
            IDENTITY_KEY,
            "k4.secret.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs",
            "k2.public.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs",
            "k4.public.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0",
        ] {
            let json = document(&[entry("tiles-lic-2026-01", paserk, "active")]);
            assert!(
                matches!(KeySet::from_json(&json), Err(KeySetError::InvalidPaserk(_))),
                "{paserk}"
            );
        }
    }

    #[test]
    fn requires_exactly_one_active_key() {
        let none = document(&[entry("tiles-lic-2026-01", RFC_KEY, "next")]);
        let two = document(&[
            entry("tiles-lic-2026-01", RFC_KEY, "active"),
            entry("tiles-lic-2026-02", TILES_KEY, "active"),
        ]);
        assert!(matches!(
            KeySet::from_json(&none),
            Err(KeySetError::ActiveCount(0))
        ));
        assert!(matches!(
            KeySet::from_json(&two),
            Err(KeySetError::ActiveCount(2))
        ));
    }

    #[test]
    fn rejects_unknown_status_and_bad_json() {
        let json = document(&[entry("tiles-lic-2026-01", RFC_KEY, "revoked")]);
        assert!(matches!(
            KeySet::from_json(&json),
            Err(KeySetError::Json(_))
        ));
        assert!(matches!(KeySet::from_json("{"), Err(KeySetError::Json(_))));
    }
}
