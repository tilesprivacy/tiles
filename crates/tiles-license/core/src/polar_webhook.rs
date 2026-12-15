use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, HeaderName, HeaderValue};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::value::RawValue;
use standardwebhooks::{Webhook, WebhookError};

use crate::error::ErrorCode;

const SECRET_PREFIX: &str = "whsec_";
const SECRET_LEN: usize = 32;
const ID: &str = "webhook-id";
const TIMESTAMP: &str = "webhook-timestamp";
const SIGNATURE: &str = "webhook-signature";

#[derive(Debug)]
pub struct WebhookSecret(Webhook);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WebhookSecretError {
    #[error("webhook secret does not start with whsec_")]
    MissingPrefix,
    #[error("webhook secret is not valid base64")]
    InvalidBase64,
    #[error("webhook secret is {0} bytes, expected 32")]
    WrongLength(usize),
}

impl WebhookSecret {
    pub fn parse(secret: &str) -> Result<Self, WebhookSecretError> {
        let encoded = secret
            .strip_prefix(SECRET_PREFIX)
            .ok_or(WebhookSecretError::MissingPrefix)?;
        let key = STANDARD
            .decode(encoded)
            .map_err(|_| WebhookSecretError::InvalidBase64)?;
        if key.len() != SECRET_LEN {
            return Err(WebhookSecretError::WrongLength(key.len()));
        }
        let webhook = Webhook::from_bytes(key).expect("a 32-byte key is never empty");
        Ok(Self(webhook))
    }
}

#[derive(Debug)]
pub struct PolarWebhook {
    pub id: String,
    pub event_type: String,
    pub timestamp: Timestamp,
    pub data: Box<RawValue>,
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "type")]
    event_type: String,
    timestamp: Timestamp,
    data: Box<RawValue>,
}

#[derive(Debug, thiserror::Error)]
pub enum PolarWebhookError {
    #[error("missing {0} header")]
    MissingHeader(&'static str),
    #[error("{0} header appears more than once")]
    DuplicateHeader(&'static str),
    #[error("{0} header is not a valid header value")]
    InvalidHeader(&'static str),
    #[error("webhook-timestamp is not an integer")]
    InvalidTimestamp,
    #[error("webhook-timestamp is too old")]
    TimestampTooOld,
    #[error("webhook-timestamp is too far in the future")]
    TimestampInFuture,
    #[error("webhook body is not utf-8")]
    NonUtf8Body,
    #[error("webhook signature does not match")]
    BadSignature,
    #[error("webhook payload is not a polar event: {0}")]
    InvalidEnvelope(serde_json::Error),
}

impl PolarWebhookError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::MissingHeader(_)
            | Self::DuplicateHeader(_)
            | Self::InvalidHeader(_)
            | Self::InvalidTimestamp
            | Self::NonUtf8Body
            | Self::InvalidEnvelope(_) => ErrorCode::InvalidRequest,
            Self::TimestampTooOld | Self::TimestampInFuture | Self::BadSignature => {
                ErrorCode::InvalidWebhookSignature
            }
        }
    }
}

fn full_name(name: &'static str) -> &'static str {
    match name {
        "id" => ID,
        "timestamp" => TIMESTAMP,
        _ => SIGNATURE,
    }
}

impl From<WebhookError> for PolarWebhookError {
    fn from(error: WebhookError) -> Self {
        match error {
            WebhookError::MissingHeader(name) => Self::MissingHeader(full_name(name)),
            WebhookError::InvalidHeader(name) => Self::InvalidHeader(full_name(name)),
            WebhookError::InvalidTimestamp => Self::InvalidTimestamp,
            WebhookError::TimestampTooOldError => Self::TimestampTooOld,
            WebhookError::FutureTimestampError => Self::TimestampInFuture,
            WebhookError::InvalidPayload => Self::NonUtf8Body,
            // secret errors only come from the constructors, fail closed anyway
            WebhookError::InvalidSignature
            | WebhookError::InvalidSecret(_)
            | WebhookError::EmptySecret => Self::BadSignature,
        }
    }
}

fn header_map(headers: &[(&str, &str)]) -> Result<HeaderMap, PolarWebhookError> {
    let mut map = HeaderMap::new();
    for name in [ID, TIMESTAMP, SIGNATURE] {
        let mut values = headers
            .iter()
            .filter(|(header, _)| header.eq_ignore_ascii_case(name));
        let Some((_, value)) = values.next() else {
            continue;
        };
        if values.next().is_some() {
            return Err(PolarWebhookError::DuplicateHeader(name));
        }
        let value =
            HeaderValue::from_str(value).map_err(|_| PolarWebhookError::InvalidHeader(name))?;
        map.insert(HeaderName::from_static(name), value);
    }
    Ok(map)
}

pub fn verify_polar_webhook(
    secret: &WebhookSecret,
    headers: &[(&str, &str)],
    body: &[u8],
    now: Timestamp,
) -> Result<PolarWebhook, PolarWebhookError> {
    let map = header_map(headers)?;
    // standardwebhooks 1.4 stopped rejecting these before the mac check
    std::str::from_utf8(body).map_err(|_| PolarWebhookError::NonUtf8Body)?;
    secret
        .0
        .verify_with_timestamp(body, &map, now.as_second())?;

    let id = map
        .get(ID)
        .and_then(|value| value.to_str().ok())
        .ok_or(PolarWebhookError::MissingHeader(ID))?
        .to_owned();
    let envelope: Envelope =
        serde_json::from_slice(body).map_err(PolarWebhookError::InvalidEnvelope)?;
    Ok(PolarWebhook {
        id,
        event_type: envelope.event_type,
        timestamp: envelope.timestamp,
        data: envelope.data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    const NOW: i64 = 1_796_040_000;
    const MSG_ID: &str = "0193a5b2-7c4e-7d21-9f3a-5b6c7d8e9f01";
    const BODY: &str = r#"{"type":"customer.state_changed","timestamp":"2026-11-30T11:59:58.123456Z","api_version":"2026-01","data":{"id":"cus_1","active_subscriptions":[]}}"#;
    const PYTHON_SIGNATURE: &str = "v1,vpaN6/0tIr/xY5mY7kB+8dmvTwtV/PRnRGQXWtJmRTY=";

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    fn secret() -> WebhookSecret {
        WebhookSecret::parse(SECRET).unwrap()
    }

    fn sign(timestamp: i64, body: &[u8]) -> String {
        secret().0.sign(MSG_ID, timestamp, body).unwrap()
    }

    fn verify(headers: &[(&str, &str)], body: &[u8]) -> Result<PolarWebhook, PolarWebhookError> {
        verify_polar_webhook(&secret(), headers, body, at(NOW))
    }

    fn signed_headers(signature: &str) -> [(&'static str, String); 3] {
        [
            (ID, MSG_ID.to_owned()),
            (TIMESTAMP, NOW.to_string()),
            (SIGNATURE, signature.to_owned()),
        ]
    }

    fn borrowed<'a>(headers: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect()
    }

    #[test]
    fn passes_hmac_on_official_vector() {
        let official =
            WebhookSecret(Webhook::new("whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD").unwrap());
        let headers = [
            (ID, "msg_27UH4WbU6Z5A5EzD8u03UvzRbpk"),
            (TIMESTAMP, "1649367553"),
            (SIGNATURE, "v1,tZ1I4/hDygAJgO5TYxiSd6Sd0kDW6hPenDe+bTa3Kkw="),
        ];
        let body = br#"{"email":"test@example.com","username":"test_user"}"#;
        let result = verify_polar_webhook(&official, &headers, body, at(1_649_367_553));
        assert!(matches!(result, Err(PolarWebhookError::InvalidEnvelope(_))));
    }

    #[test]
    fn accepts_python_signed_delivery() {
        let headers = signed_headers(PYTHON_SIGNATURE);
        let webhook = verify(&borrowed(&headers), BODY.as_bytes()).unwrap();
        assert_eq!(webhook.id, MSG_ID);
        assert_eq!(webhook.event_type, "customer.state_changed");
        assert_eq!(
            webhook.timestamp,
            "2026-11-30T11:59:58.123456Z".parse::<Timestamp>().unwrap()
        );
        assert_eq!(
            webhook.data.get(),
            r#"{"id":"cus_1","active_subscriptions":[]}"#
        );
    }

    #[test]
    fn parses_only_32_byte_whsec_secrets() {
        let cases = [
            (
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
                WebhookSecretError::MissingPrefix,
            ),
            ("whsec_not base64!", WebhookSecretError::InvalidBase64),
            (
                "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD",
                WebhookSecretError::WrongLength(24),
            ),
            (
                "whsec_Ab3dEf6hIj9kLm2nOp5qRs8tUv1wXy4zAb7dEf0hIj3",
                WebhookSecretError::InvalidBase64,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                WebhookSecret::parse(input).unwrap_err(),
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_tampered_body_and_wrong_signature() {
        let headers = signed_headers(PYTHON_SIGNATURE);
        let tampered = BODY.replace("cus_1", "cus_2");
        assert!(matches!(
            verify(&borrowed(&headers), tampered.as_bytes()),
            Err(PolarWebhookError::BadSignature)
        ));
        let wrong = signed_headers("v1,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        assert!(matches!(
            verify(&borrowed(&wrong), BODY.as_bytes()),
            Err(PolarWebhookError::BadSignature)
        ));
    }

    #[test]
    fn accepts_any_matching_signature_in_list() {
        let list = format!("v1,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= {PYTHON_SIGNATURE}");
        let headers = signed_headers(&list);
        assert!(verify(&borrowed(&headers), BODY.as_bytes()).is_ok());
    }

    fn verify_sent_at(timestamp: i64) -> Result<PolarWebhook, PolarWebhookError> {
        let headers = [
            (ID, MSG_ID.to_owned()),
            (TIMESTAMP, timestamp.to_string()),
            (SIGNATURE, sign(timestamp, BODY.as_bytes())),
        ];
        verify(&borrowed(&headers), BODY.as_bytes())
    }

    #[test]
    fn enforces_300s_window() {
        assert!(verify_sent_at(NOW - 300).is_ok());
        assert!(verify_sent_at(NOW + 300).is_ok());
        assert!(matches!(
            verify_sent_at(NOW - 301),
            Err(PolarWebhookError::TimestampTooOld)
        ));
        assert!(matches!(
            verify_sent_at(NOW + 301),
            Err(PolarWebhookError::TimestampInFuture)
        ));
    }

    #[test]
    fn rejects_bad_headers() {
        let missing_id = [(TIMESTAMP, "1796040000"), (SIGNATURE, PYTHON_SIGNATURE)];
        assert!(matches!(
            verify(&missing_id, BODY.as_bytes()),
            Err(PolarWebhookError::MissingHeader(ID))
        ));
        let duplicate = [
            (ID, MSG_ID),
            (TIMESTAMP, "1796040000"),
            ("Webhook-Signature", PYTHON_SIGNATURE),
            (SIGNATURE, PYTHON_SIGNATURE),
        ];
        assert!(matches!(
            verify(&duplicate, BODY.as_bytes()),
            Err(PolarWebhookError::DuplicateHeader(SIGNATURE))
        ));
        let newline = [
            (ID, "msg\nid"),
            (TIMESTAMP, "1796040000"),
            (SIGNATURE, PYTHON_SIGNATURE),
        ];
        assert!(matches!(
            verify(&newline, BODY.as_bytes()),
            Err(PolarWebhookError::InvalidHeader(ID))
        ));
        let not_integer = [
            (ID, MSG_ID),
            (TIMESTAMP, "soon"),
            (SIGNATURE, PYTHON_SIGNATURE),
        ];
        assert!(matches!(
            verify(&not_integer, BODY.as_bytes()),
            Err(PolarWebhookError::InvalidTimestamp)
        ));
    }

    #[test]
    fn matches_header_names_case_insensitively() {
        let headers = [
            ("Webhook-Id", MSG_ID),
            ("WEBHOOK-TIMESTAMP", "1796040000"),
            ("Webhook-Signature", PYTHON_SIGNATURE),
        ];
        assert!(verify(&headers, BODY.as_bytes()).is_ok());
    }

    #[test]
    fn rejects_non_utf8_body() {
        let headers = signed_headers(PYTHON_SIGNATURE);
        assert!(matches!(
            verify(&borrowed(&headers), b"\xff\xfe"),
            Err(PolarWebhookError::NonUtf8Body)
        ));
    }

    #[test]
    fn rejects_signed_body_without_envelope_fields() {
        let body = br#"{"type":"customer.state_changed","data":{}}"#;
        let headers = signed_headers(&sign(NOW, body));
        assert!(matches!(
            verify(&borrowed(&headers), body),
            Err(PolarWebhookError::InvalidEnvelope(_))
        ));
    }

    #[test]
    fn maps_errors_to_codes() {
        assert_eq!(
            PolarWebhookError::DuplicateHeader(ID).code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            PolarWebhookError::NonUtf8Body.code(),
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            PolarWebhookError::TimestampTooOld.code(),
            ErrorCode::InvalidWebhookSignature
        );
        assert_eq!(
            PolarWebhookError::BadSignature.code(),
            ErrorCode::InvalidWebhookSignature
        );
        assert_eq!(
            PolarWebhookError::from(WebhookError::EmptySecret).code(),
            ErrorCode::InvalidWebhookSignature
        );
    }
}
