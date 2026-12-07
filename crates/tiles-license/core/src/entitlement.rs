use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entitlement {
    #[serde(rename = "plus:relay")]
    PlusRelay,
}

pub const PLUS_ENTITLEMENTS: [Entitlement; 1] = [Entitlement::PlusRelay];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Subscription {
    pub current_period_end: Timestamp,
    pub cancel_at_period_end: bool,
    pub product_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseKeyStatus {
    Granted,
    Revoked,
    Disabled,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Period {
    pub end: Timestamp,
    pub cancel_at_end: bool,
}

#[derive(Debug, Clone)]
pub struct LicenseState<'a> {
    pub benefit_granted: bool,
    pub key_status: LicenseKeyStatus,
    pub subscriptions: &'a [Subscription],
    pub plus_products: &'a [Uuid],
    pub previous_period: Option<Period>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Licensed {
        entitlements: Vec<Entitlement>,
        period: Option<Period>,
    },
    Revoked,
}

pub fn resolve(state: &LicenseState<'_>) -> Resolution {
    if !state.benefit_granted || state.key_status != LicenseKeyStatus::Granted {
        return Resolution::Revoked;
    }

    // polar drops past_due subs from active_subscriptions but keeps the benefit
    let period = state
        .subscriptions
        .iter()
        .filter(|subscription| state.plus_products.contains(&subscription.product_id))
        .max_by_key(|subscription| subscription.current_period_end)
        .map(|subscription| Period {
            end: subscription.current_period_end,
            cancel_at_end: subscription.cancel_at_period_end,
        })
        .or(state.previous_period);

    Resolution::Licensed {
        entitlements: PLUS_ENTITLEMENTS.to_vec(),
        period,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    fn subscription(period_end: &str, cancel_at_period_end: bool) -> Subscription {
        Subscription {
            current_period_end: at(period_end),
            cancel_at_period_end,
            product_id: PLUS,
        }
    }

    const PLUS: Uuid = Uuid::from_u128(1);

    fn state(subscriptions: &[Subscription]) -> LicenseState<'_> {
        LicenseState {
            benefit_granted: true,
            key_status: LicenseKeyStatus::Granted,
            subscriptions,
            plus_products: &[PLUS],
            previous_period: None,
        }
    }

    fn licensed(period: Option<(&str, bool)>) -> Resolution {
        Resolution::Licensed {
            entitlements: vec![Entitlement::PlusRelay],
            period: period.map(|(end, cancel_at_end)| Period {
                end: at(end),
                cancel_at_end,
            }),
        }
    }

    #[test]
    fn revokes_without_benefit_or_granted_key() {
        let subscriptions = [subscription("2026-12-29T03:00:00Z", false)];
        let no_benefit = LicenseState {
            benefit_granted: false,
            ..state(&subscriptions)
        };
        assert_eq!(resolve(&no_benefit), Resolution::Revoked);
        for key_status in [
            LicenseKeyStatus::Revoked,
            LicenseKeyStatus::Disabled,
            LicenseKeyStatus::Unknown,
        ] {
            let key = LicenseState {
                key_status,
                ..state(&subscriptions)
            };
            assert_eq!(resolve(&key), Resolution::Revoked);
        }
    }

    #[test]
    fn ignores_subscriptions_of_other_products() {
        let subscriptions = [
            subscription("2026-12-29T03:00:00Z", false),
            Subscription {
                product_id: Uuid::from_u128(2),
                ..subscription("2027-12-03T13:59:42Z", true)
            },
        ];
        assert_eq!(
            resolve(&state(&subscriptions)),
            licensed(Some(("2026-12-29T03:00:00Z", false)))
        );
        assert_eq!(resolve(&state(&subscriptions[1..])), licensed(None));
    }

    #[test]
    fn takes_period_from_latest_subscription() {
        let subscriptions = [
            subscription("2026-12-29T03:00:00Z", false),
            subscription("2027-12-03T13:59:42Z", true),
        ];
        assert_eq!(
            resolve(&state(&subscriptions)),
            licensed(Some(("2027-12-03T13:59:42Z", true)))
        );
    }

    #[test]
    fn keeps_previous_period_only_without_active_subscriptions() {
        let previous = Some(Period {
            end: at("2026-11-29T03:00:00Z"),
            cancel_at_end: true,
        });
        let past_due = LicenseState {
            previous_period: previous,
            ..state(&[])
        };
        assert_eq!(
            resolve(&past_due),
            licensed(Some(("2026-11-29T03:00:00Z", true)))
        );
        assert_eq!(resolve(&state(&[])), licensed(None));

        let renewed = [subscription("2026-12-29T03:00:00Z", false)];
        let stale = LicenseState {
            previous_period: previous,
            ..state(&renewed)
        };
        assert_eq!(
            resolve(&stale),
            licensed(Some(("2026-12-29T03:00:00Z", false)))
        );
    }

    #[test]
    fn serializes_plus_entitlements() {
        assert_eq!(
            serde_json::to_string(&PLUS_ENTITLEMENTS).unwrap(),
            r#"["plus:relay"]"#
        );
    }

    #[test]
    fn deserializes_polar_subscription_json() {
        let json = r#"{"id":"00000000-0000-4000-8000-0000000000aa","status":"active","amount":2000,"currency":"usd","recurring_interval":"month","current_period_start":"2026-11-29T03:00:00.123456Z","current_period_end":"2026-12-29T03:00:00.123456Z","cancel_at_period_end":false,"product_id":"00000000-0000-4000-8000-000000000002","discount_id":null,"metadata":{},"meters":[]}"#;
        let parsed: Subscription = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.current_period_end, at("2026-12-29T03:00:00.123456Z"));
        assert!(!parsed.cancel_at_period_end);
        assert_eq!(
            parsed.product_id,
            "00000000-0000-4000-8000-000000000002"
                .parse::<Uuid>()
                .unwrap()
        );
        let renamed = json.replace(r#""status":"active""#, r#""status":"paused""#);
        assert_eq!(
            serde_json::from_str::<Subscription>(&renamed).unwrap(),
            parsed
        );
    }

    #[test]
    fn unknown_key_status_is_not_granted() {
        let status: LicenseKeyStatus = serde_json::from_str(r#""suspended""#).unwrap();
        assert_eq!(status, LicenseKeyStatus::Unknown);
    }
}
