use std::borrow::Cow;

use jiff::Timestamp;
use pasetors::Public;
use pasetors::keys::{AsymmetricPublicKey, AsymmetricSecretKey};
use pasetors::token::UntrustedToken;
use pasetors::version4::{PublicToken, V4};
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::entitlement::Entitlement;
use crate::keyset::KeySet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LicenseStatus {
    #[serde(rename = "active")]
    Active,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub iss: String,
    pub sub: String,
    pub iat: Timestamp,
    pub exp: Timestamp,
    /// unique token id, regenerated on each refresh
    pub jti: Uuid,
    pub license_status: LicenseStatus,
    #[serde(deserialize_with = "known_entitlements")]
    pub entitlements: Vec<Entitlement>,
    pub period_end: Option<Timestamp>,
}

fn known_entitlements<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Entitlement>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Item {
        Known(Entitlement),
        Unknown(IgnoredAny),
    }
    Ok(Vec::<Item>::deserialize(deserializer)?
        .into_iter()
        .filter_map(|item| match item {
            Item::Known(entitlement) => Some(entitlement),
            Item::Unknown(_) => None,
        })
        .collect())
}

#[derive(Serialize, Deserialize)]
struct Footer<'a> {
    #[serde(borrow)]
    kid: Cow<'a, str>,
}

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("signing key is not a valid k4.secret paserk")]
    InvalidSigningKey,
    #[error("token signing failed")]
    Sign,
    #[error("token is not a well-formed v4.public token")]
    Malformed,
    #[error("token footer is not json with a kid")]
    InvalidFooter,
    #[error("kid {0} is not in the key set")]
    UnknownKid(String),
    #[error("token signature is invalid")]
    BadSignature,
    #[error("token claims do not match the schema: {0}")]
    InvalidClaims(serde_json::Error),
    #[error("token issuer does not match")]
    WrongIssuer,
    #[error("token subject does not match")]
    WrongSubject,
    #[error("token has expired")]
    Expired,
}

pub struct SigningKey {
    kid: String,
    key: AsymmetricSecretKey<V4>,
}

// pasetors panics on an all-zero seed. 32 zero bytes are 42 'A's plus a char
// whose top 4 bits are zero, so check the text and never decode the secret.
fn has_zero_seed(paserk: &str) -> bool {
    let Some(encoded) = paserk.strip_prefix("k4.secret.") else {
        return false;
    };
    let chars = encoded.as_bytes();
    chars.len() > 42 && chars[..42].iter().all(|&c| c == b'A') && matches!(chars[42], b'A'..=b'D')
}

impl SigningKey {
    pub fn from_paserk(kid: &str, paserk: &str) -> Result<Self, TokenError> {
        if has_zero_seed(paserk) {
            return Err(TokenError::InvalidSigningKey);
        }
        let key = AsymmetricSecretKey::<V4>::try_from(paserk)
            .map_err(|_| TokenError::InvalidSigningKey)?;
        Ok(Self {
            kid: kid.to_owned(),
            key,
        })
    }

    pub fn kid(&self) -> &str {
        &self.kid
    }

    pub fn public_key(&self) -> AsymmetricPublicKey<V4> {
        AsymmetricPublicKey::<V4>::try_from(&self.key)
            .expect("validated secret key always has a 32-byte public half")
    }
}

fn sign_payload(key: &SigningKey, payload: &[u8]) -> Result<String, TokenError> {
    let footer = serde_json::to_vec(&Footer {
        kid: Cow::Borrowed(&key.kid),
    })
    .map_err(|_| TokenError::Sign)?;
    PublicToken::sign(&key.key, payload, Some(&footer), None).map_err(|_| TokenError::Sign)
}

pub fn sign_token(key: &SigningKey, claims: &Claims) -> Result<String, TokenError> {
    let payload = serde_json::to_vec(claims).map_err(|_| TokenError::Sign)?;
    sign_payload(key, &payload)
}

fn verify_payload(token: &str, keys: &KeySet) -> Result<String, TokenError> {
    let untrusted =
        UntrustedToken::<Public, V4>::try_from(token).map_err(|_| TokenError::Malformed)?;
    let footer: Footer = serde_json::from_slice(untrusted.untrusted_footer())
        .map_err(|_| TokenError::InvalidFooter)?;
    let key = keys
        .get(&footer.kid)
        .ok_or_else(|| TokenError::UnknownKid(footer.kid.into_owned()))?;
    let trusted =
        PublicToken::verify(key, &untrusted, None, None).map_err(|_| TokenError::BadSignature)?;
    Ok(trusted.payload().to_owned())
}

pub fn verify_token(
    token: &str,
    keys: &KeySet,
    issuer: &str,
    subject: &str,
    now: Timestamp,
) -> Result<Claims, TokenError> {
    let payload = verify_payload(token, keys)?;
    let claims: Claims = serde_json::from_str(&payload).map_err(TokenError::InvalidClaims)?;
    if claims.iss != issuer {
        return Err(TokenError::WrongIssuer);
    }
    if claims.sub != subject {
        return Err(TokenError::WrongSubject);
    }
    if claims.exp <= now {
        return Err(TokenError::Expired);
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VECTOR_KID: &str = "zVhMiPBP9fRf2snEcT7gFTioeA9COcNy9DfgL1W60haN";
    const VECTOR_SECRET: &str = "k4.secret.tMv7Q99M4hByfZU-SnEzB_oZu32fhQQUONnhG5QqN3Qeudu7vAR8A_1wYE4AcfCYfhayi3VyJcEfAEFdDiCxog";
    const VECTOR_PUBLIC: &str = "k4.public.Hrnbu7wEfAP9cGBOAHHwmH4Wsot1ciXBHwBBXQ4gsaI";
    const VECTOR_PAYLOAD: &str =
        r#"{"data":"this is a signed message","exp":"2022-01-01T00:00:00+00:00"}"#;
    const VECTOR_4_S_2: &str = "v4.public.eyJkYXRhIjoidGhpcyBpcyBhIHNpZ25lZCBtZXNzYWdlIiwiZXhwIjoiMjAyMi0wMS0wMVQwMDowMDowMCswMDowMCJ9v3Jt8mx_TdM2ceTGoqwrh4yDFn0XsHvvV_D0DtwQxVrJEBMl0F2caAdgnpKlt4p7xBnx1HcO-SPo8FPp214HDw.eyJraWQiOiJ6VmhNaVBCUDlmUmYyc25FY1Q3Z0ZUaW9lQTlDT2NOeTlEZmdMMVc2MGhhTiJ9";
    const VECTOR_4_S_3: &str = "v4.public.eyJkYXRhIjoidGhpcyBpcyBhIHNpZ25lZCBtZXNzYWdlIiwiZXhwIjoiMjAyMi0wMS0wMVQwMDowMDowMCswMDowMCJ9NPWciuD3d0o5eXJXG5pJy-DiVEoyPYWs1YSTwWHNJq6DZD3je5gf-0M4JR9ipdUSJbIovzmBECeaWmaqcaP0DQ.eyJraWQiOiJ6VmhNaVBCUDlmUmYyc25FY1Q3Z0ZUaW9lQTlDT2NOeTlEZmdMMVc2MGhhTiJ9";

    const RFC_KID: &str = "tiles-lic-2026-01";
    const RFC_SECRET: &str = "k4.secret.n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcUmtAuPk__z2JcRL368WCsjLb1yUX0IL-g8-zDdzkPRuw";
    const RFC_PUBLIC: &str = "k4.public.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";

    const ISSUER: &str = "https://license.tiles.run";
    const DEVICE: &str = "did:key:z6MkpTHR8VNsBxYAAWHut2Geadd9jSwuBV8xRoAnwWsdvktH";
    const SPEC_CLAIMS_JSON: &str = r#"{"iss":"https://license.tiles.run","sub":"did:key:z6MkpTHR8VNsBxYAAWHut2Geadd9jSwuBV8xRoAnwWsdvktH","iat":"2026-11-29T03:00:00Z","exp":"2026-11-30T03:00:00Z","jti":"019a1b2c-7d8e-7000-8000-000000000001","license_status":"active","entitlements":["plus:relay"],"period_end":"2026-12-29T03:00:00Z"}"#;

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    fn spec_claims() -> Claims {
        Claims {
            iss: ISSUER.into(),
            sub: DEVICE.into(),
            iat: ts("2026-11-29T03:00:00Z"),
            exp: ts("2026-11-30T03:00:00Z"),
            jti: "019a1b2c-7d8e-7000-8000-000000000001".parse().unwrap(),
            license_status: LicenseStatus::Active,
            entitlements: vec![Entitlement::PlusRelay],
            period_end: Some(ts("2026-12-29T03:00:00Z")),
        }
    }

    fn key_set(entries: &[(&str, &str, &str)]) -> KeySet {
        let keys: Vec<String> = entries
            .iter()
            .map(|(kid, paserk, status)| {
                format!(
                    r#"{{"kid":"{kid}","paserk":"{paserk}","status":"{status}","created_at":"2026-11-29T00:00:00Z"}}"#
                )
            })
            .collect();
        KeySet::from_json(&format!(r#"{{"keys":[{}]}}"#, keys.join(","))).unwrap()
    }

    fn rfc_key() -> SigningKey {
        SigningKey::from_paserk(RFC_KID, RFC_SECRET).unwrap()
    }

    fn rfc_set() -> KeySet {
        key_set(&[(RFC_KID, RFC_PUBLIC, "active")])
    }

    fn during_validity() -> Timestamp {
        ts("2026-11-29T12:00:00Z")
    }

    #[test]
    fn signs_paseto_vector_4_s_2_exactly() {
        let key = SigningKey::from_paserk(VECTOR_KID, VECTOR_SECRET).unwrap();
        assert_eq!(
            sign_payload(&key, VECTOR_PAYLOAD.as_bytes()).unwrap(),
            VECTOR_4_S_2
        );
    }

    #[test]
    fn verifies_paseto_vector_4_s_2() {
        let keys = key_set(&[(VECTOR_KID, VECTOR_PUBLIC, "active")]);
        assert_eq!(verify_payload(VECTOR_4_S_2, &keys).unwrap(), VECTOR_PAYLOAD);
        assert!(matches!(
            verify_token(VECTOR_4_S_2, &keys, ISSUER, DEVICE, during_validity()),
            Err(TokenError::InvalidClaims(_))
        ));
    }

    #[test]
    fn rejects_vector_with_implicit_assertion() {
        let keys = key_set(&[(VECTOR_KID, VECTOR_PUBLIC, "active")]);
        assert!(matches!(
            verify_payload(VECTOR_4_S_3, &keys),
            Err(TokenError::BadSignature)
        ));
    }

    #[test]
    fn serializes_claims_like_the_spec() {
        assert_eq!(
            serde_json::to_string(&spec_claims()).unwrap(),
            SPEC_CLAIMS_JSON
        );
    }

    #[test]
    fn round_trips_signed_claims() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        assert!(token.starts_with("v4.public."));
        let claims = verify_token(&token, &rfc_set(), ISSUER, DEVICE, during_validity()).unwrap();
        assert_eq!(claims, spec_claims());
    }

    #[test]
    fn round_trips_kid_that_needs_escaping() {
        let key = SigningKey::from_paserk(r#"tiles"lic\1"#, RFC_SECRET).unwrap();
        let set = key_set(&[(r#"tiles\"lic\\1"#, RFC_PUBLIC, "active")]);
        let token = sign_token(&key, &spec_claims()).unwrap();
        assert!(verify_token(&token, &set, ISSUER, DEVICE, during_validity()).is_ok());
    }

    #[test]
    fn accepts_tokens_from_any_published_status() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        for status in ["next", "retiring"] {
            let keys = key_set(&[
                (RFC_KID, RFC_PUBLIC, status),
                (VECTOR_KID, VECTOR_PUBLIC, "active"),
            ]);
            assert!(verify_token(&token, &keys, ISSUER, DEVICE, during_validity()).is_ok());
        }
    }

    #[test]
    fn exposes_matching_public_key() {
        let key = rfc_key();
        assert_eq!(key.kid(), RFC_KID);
        assert_eq!(
            key.public_key().as_bytes(),
            rfc_set().get(RFC_KID).unwrap().as_bytes()
        );
    }

    #[test]
    fn rejects_bad_signing_keys() {
        let mismatched = "k4.secret.n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcUeudu7vAR8A_1wYE4AcfCYfhayi3VyJcEfAEFdDiCxog";
        for paserk in [mismatched, RFC_PUBLIC, "k4.secret.short"] {
            assert!(matches!(
                SigningKey::from_paserk(RFC_KID, paserk),
                Err(TokenError::InvalidSigningKey)
            ));
        }
    }

    #[test]
    fn rejects_zero_seed_without_panicking() {
        let zero = "k4.secret.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA7aie8zrakLWKjqNAqbw1zZTIVdx3iQ6Y6wEihi1naKQ";
        assert!(matches!(
            SigningKey::from_paserk(RFC_KID, zero),
            Err(TokenError::InvalidSigningKey)
        ));
        let last_bit_set = "k4.secret.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAFMtav2rXn79au8yvzCadhc0mUe1LiFtYafJBrt8KW6KQ";
        assert!(SigningKey::from_paserk(RFC_KID, last_bit_set).is_ok());
    }

    #[test]
    fn rejects_unknown_kid() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        let keys = key_set(&[(VECTOR_KID, VECTOR_PUBLIC, "active")]);
        assert!(matches!(
            verify_token(&token, &keys, ISSUER, DEVICE, during_validity()),
            Err(TokenError::UnknownKid(kid)) if kid == RFC_KID
        ));
    }

    #[test]
    fn rejects_malformed_tokens() {
        for token in ["", "garbage", "v4.local.AAAA", "v2.public.AAAA.AAAA"] {
            assert!(
                matches!(
                    verify_token(token, &rfc_set(), ISSUER, DEVICE, during_validity()),
                    Err(TokenError::Malformed)
                ),
                "{token}"
            );
        }
    }

    #[test]
    fn rejects_token_without_kid_footer() {
        let secret = AsymmetricSecretKey::<V4>::try_from(RFC_SECRET).unwrap();
        let payload = SPEC_CLAIMS_JSON.as_bytes();
        for footer in [None, Some(br#"{"key":"x"}"#.as_slice())] {
            let token = PublicToken::sign(&secret, payload, footer, None).unwrap();
            assert!(matches!(
                verify_token(&token, &rfc_set(), ISSUER, DEVICE, during_validity()),
                Err(TokenError::InvalidFooter)
            ));
        }
    }

    #[test]
    fn rejects_tampered_token() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        let in_payload = "v4.public.".len() + 10;
        let in_signature = token.rfind('.').unwrap() - 5;
        for index in [in_payload, in_signature] {
            let mut bytes = token.clone().into_bytes();
            bytes[index] = if bytes[index] == b'A' { b'B' } else { b'A' };
            let tampered = String::from_utf8(bytes).unwrap();
            assert!(
                matches!(
                    verify_token(&tampered, &rfc_set(), ISSUER, DEVICE, during_validity()),
                    Err(TokenError::BadSignature)
                ),
                "{index}"
            );
        }
    }

    #[test]
    fn rejects_wrong_issuer_or_subject() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        let other = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        assert!(matches!(
            verify_token(
                &token,
                &rfc_set(),
                "https://sandbox-license.tiles.run",
                DEVICE,
                during_validity()
            ),
            Err(TokenError::WrongIssuer)
        ));
        assert!(matches!(
            verify_token(&token, &rfc_set(), ISSUER, other, during_validity()),
            Err(TokenError::WrongSubject)
        ));
    }

    #[test]
    fn rejects_expired_token() {
        let token = sign_token(&rfc_key(), &spec_claims()).unwrap();
        let just_before = ts("2026-11-30T02:59:59Z");
        assert!(verify_token(&token, &rfc_set(), ISSUER, DEVICE, just_before).is_ok());
        for now in [ts("2026-11-30T03:00:00Z"), ts("2026-12-01T00:00:00Z")] {
            assert!(matches!(
                verify_token(&token, &rfc_set(), ISSUER, DEVICE, now),
                Err(TokenError::Expired)
            ));
        }
    }

    #[test]
    fn skips_unknown_entitlements() {
        let json = SPEC_CLAIMS_JSON.replace(
            r#"["plus:relay"]"#,
            r#"["plus:future","plus:relay",{"kind":"x"}]"#,
        );
        let claims: Claims = serde_json::from_str(&json).unwrap();
        assert_eq!(claims, spec_claims());
    }
}
