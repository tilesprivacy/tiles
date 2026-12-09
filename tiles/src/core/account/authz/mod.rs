use serde::{Deserialize, Serialize};

use crate::core::account::authz::capability::Capability;

pub mod capability;
pub mod token;

/// Request format for `/create-token`
/// - aud_did: receiver DID,
/// - capability: Define the capability the token should be authorized for.
/// - aud_nickname (Optional): Nickname, which can be used to identify the peer who you want to delegate the token, easily
/// - expiration_from_now_secs: When should the token expire from the time of minting
#[derive(Deserialize, Serialize)]
pub struct TokenCreateRequest {
    pub aud_did: String,
    pub capability: Capability,
    pub aud_nickname: Option<String>,
    pub expiration_from_now_secs: u64,
}
