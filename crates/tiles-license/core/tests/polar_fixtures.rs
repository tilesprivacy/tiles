// scrubbed sandbox captures from 2026-12-03, ids replaced consistently so relations still hold

use tiles_license_core::entitlement::{LicenseKeyStatus, SubscriptionStatus};
use tiles_license_core::polar::{
    Activation, ActivationMeta, CustomerState, LicenseKeySecret, LicenseKeyWithActivations,
};
use uuid::Uuid;

const KEY_ID: &str = "00000000-0000-4000-8000-000000000002";
const CUSTOMER_ID: &str = "00000000-0000-4000-8000-000000000004";
const BENEFIT_ID: &str = "00000000-0000-4000-8000-000000000006";

fn id(value: &str) -> Uuid {
    value.parse().unwrap()
}

#[test]
fn parses_activate_and_get_activation() {
    for json in [
        include_str!("fixtures/polar/activate.json"),
        include_str!("fixtures/polar/get_activation.json"),
    ] {
        let activation: Activation = serde_json::from_str(json).unwrap();
        assert_eq!(activation.license_key_id, id(KEY_ID));
        assert_eq!(activation.meta, ActivationMeta::default());
        let key = activation.license_key;
        assert_eq!(key.id, id(KEY_ID));
        assert_eq!(key.customer_id, id(CUSTOMER_ID));
        assert_eq!(key.benefit_id, id(BENEFIT_ID));
        assert_eq!(key.status, LicenseKeyStatus::Granted);
        assert_eq!(key.limit_activations, Some(5));
        assert_eq!(
            key.key,
            LicenseKeySecret::new("TILES_PLUS-00000000-0000-4000-8000-00000000FFFF".into())
        );
    }
}

#[test]
fn parses_license_key_with_activations() {
    let json = include_str!("fixtures/polar/get_license_key_with_activation.json");
    let with: LicenseKeyWithActivations = serde_json::from_str(json).unwrap();
    assert_eq!(with.license_key.id, id(KEY_ID));
    assert_eq!(with.activations.len(), 1);
    assert_eq!(with.activations[0].meta.did, None);
}

#[test]
fn parses_customer_state() {
    let json = include_str!("fixtures/polar/customer_state.json");
    let state: CustomerState = serde_json::from_str(json).unwrap();
    assert_eq!(state.id, id(CUSTOMER_ID));
    assert_eq!(state.active_subscriptions.len(), 1);
    assert_eq!(
        state.active_subscriptions[0].status,
        SubscriptionStatus::Trialing
    );
    assert!(state.benefit_granted(id(BENEFIT_ID)));
    assert!(state.granted_keys(id(BENEFIT_ID)).eq([id(KEY_ID)]));
    assert_eq!(state.granted_keys(id(KEY_ID)).next(), None);
}

#[test]
fn reads_did_from_activation_meta() {
    let json = include_str!("fixtures/polar/get_license_key_with_activation.json").replacen(
        r#""meta": {}"#,
        r#""meta": {"did": "did:key:z6MkpTHR8VNsBxYAAWHut2Geadd9jSwuBV8xRoAnwWsdvktH", "other": 1}"#,
        1,
    );
    let with: LicenseKeyWithActivations = serde_json::from_str(&json).unwrap();
    assert_eq!(
        with.activations[0].meta.did.as_deref(),
        Some("did:key:z6MkpTHR8VNsBxYAAWHut2Geadd9jSwuBV8xRoAnwWsdvktH")
    );
}
