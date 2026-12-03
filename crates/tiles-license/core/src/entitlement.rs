use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entitlement {
    #[serde(rename = "plus:relay")]
    PlusRelay,
}

pub const PLUS_ENTITLEMENTS: [Entitlement; 1] = [Entitlement::PlusRelay];
