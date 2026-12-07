use sfv::{DictSerializer, Dictionary, KeyRef, ListEntry, Parser};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const SHA256_KEY: &KeyRef = KeyRef::constant("sha-256");

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ContentDigestError {
    #[error("content-digest is not a valid structured field dictionary")]
    Malformed,
    #[error("content-digest has no sha-256 byte sequence")]
    MissingSha256,
    #[error("content-digest does not match the request body")]
    Mismatch,
}

pub fn verify_content_digest(header: &str, body: &[u8]) -> Result<(), ContentDigestError> {
    let dictionary: Dictionary = Parser::new(header)
        .parse()
        .map_err(|_| ContentDigestError::Malformed)?;

    let expected = match dictionary.get(SHA256_KEY) {
        Some(ListEntry::Item(item)) => item.bare_item.as_byte_sequence(),
        _ => None,
    }
    .ok_or(ContentDigestError::MissingSha256)?;

    let computed = Sha256::digest(body);
    if bool::from(computed.as_slice().ct_eq(expected)) {
        Ok(())
    } else {
        Err(ContentDigestError::Mismatch)
    }
}

pub fn content_digest(body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let mut header = DictSerializer::new();
    header.bare_item(SHA256_KEY, digest.as_slice());
    header
        .finish()
        .expect("a one member dictionary always serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &[u8] = br#"{"hello": "world"}"#;
    const BODY_SHA256: &str = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:";
    const BODY_SHA512: &str = "sha-512=:WZDPaVn/7XgHaAy8pmojAkGWoRx2UFChF41A2svX+TaPm+AbwAgBWnrIiYllu7BNNyealdVLvRwEmTHWXvJwew==:";

    #[test]
    fn builds_digest_header() {
        assert_eq!(content_digest(BODY), BODY_SHA256);
    }

    #[test]
    fn accepts_matching_digest() {
        assert_eq!(verify_content_digest(BODY_SHA256, BODY), Ok(()));
    }

    #[test]
    fn accepts_empty_body_digest() {
        let header = "sha-256=:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=:";
        assert_eq!(verify_content_digest(header, b""), Ok(()));
    }

    #[test]
    fn ignores_other_algorithms() {
        let header = format!("{BODY_SHA512}, {BODY_SHA256}");
        assert_eq!(verify_content_digest(&header, BODY), Ok(()));
    }

    #[test]
    fn rejects_modified_body() {
        assert_eq!(
            verify_content_digest(BODY_SHA256, br#"{"hello": "world!"}"#),
            Err(ContentDigestError::Mismatch)
        );
    }

    #[test]
    fn rejects_truncated_digest() {
        let header = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBA==:";
        assert_eq!(
            verify_content_digest(header, BODY),
            Err(ContentDigestError::Mismatch)
        );
    }

    #[test]
    fn rejects_missing_sha256() {
        for header in [
            BODY_SHA512,
            "sha-256=\"X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=\"",
            "sha-256=(:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:)",
        ] {
            assert_eq!(
                verify_content_digest(header, BODY),
                Err(ContentDigestError::MissingSha256)
            );
        }
    }

    #[test]
    fn rejects_malformed_header() {
        assert_eq!(
            verify_content_digest("sha-256=:not base64!:", BODY),
            Err(ContentDigestError::Malformed)
        );
    }
}
