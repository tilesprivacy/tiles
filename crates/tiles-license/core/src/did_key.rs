use ed25519_compact::PublicKey;

const DID_KEY_BASE58BTC_PREFIX: &str = "did:key:z";
const ED25519_PUB_MULTICODEC: [u8; 2] = [0xed, 0x01];

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DidKeyError {
    #[error("not a base58btc did:key")]
    NotDidKey,
    #[error("invalid base58btc encoding")]
    InvalidBase58,
    #[error("did:key payload is not 34 bytes")]
    InvalidLength,
    #[error("did:key is not an ed25519 public key")]
    NotEd25519,
    #[error("ed25519 public key is not a valid point or has small order")]
    InvalidPublicKey,
    #[error("endpoint id is not 64 lowercase hex chars")]
    InvalidHex,
}

pub fn public_key_from_did(did: &str) -> Result<PublicKey, DidKeyError> {
    let encoded = did
        .strip_prefix(DID_KEY_BASE58BTC_PREFIX)
        .ok_or(DidKeyError::NotDidKey)?;

    let mut decoded = [0u8; 34];
    let len = bs58::decode(encoded)
        .onto(&mut decoded)
        .map_err(|err| match err {
            bs58::decode::Error::BufferTooSmall => DidKeyError::InvalidLength,
            _ => DidKeyError::InvalidBase58,
        })?;
    if len != decoded.len() {
        return Err(DidKeyError::InvalidLength);
    }

    let [c0, c1, key @ ..] = decoded;
    if [c0, c1] != ED25519_PUB_MULTICODEC {
        return Err(DidKeyError::NotEd25519);
    }

    let public_key = PublicKey::new(key);
    public_key
        .validate()
        .map_err(|_| DidKeyError::InvalidPublicKey)?;
    Ok(public_key)
}

pub fn did_from_public_key(public_key: &PublicKey) -> String {
    let mut payload = [0u8; 34];
    payload[..2].copy_from_slice(&ED25519_PUB_MULTICODEC);
    payload[2..].copy_from_slice(public_key.as_ref());
    let mut encoded = [0u8; 48];
    let len = bs58::encode(payload)
        .onto(&mut encoded[..])
        .expect("34 bytes fit in 48 base58 chars");
    let mut did = String::from(DID_KEY_BASE58BTC_PREFIX);
    did.push_str(core::str::from_utf8(&encoded[..len]).expect("base58 output is ascii"));
    did
}

// iroh endpoint ids are the raw ed25519 key, printed as lowercase hex
pub fn did_from_endpoint_id(hex: &str) -> Result<String, DidKeyError> {
    let hex = hex.as_bytes();
    if hex.len() != 64 {
        return Err(DidKeyError::InvalidHex);
    }
    let mut key = [0u8; 32];
    for (byte, pair) in key.iter_mut().zip(hex.chunks_exact(2)) {
        *byte = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    let public_key = PublicKey::new(key);
    public_key
        .validate()
        .map_err(|_| DidKeyError::InvalidPublicKey)?;
    Ok(did_from_public_key(&public_key))
}

fn nibble(c: u8) -> Result<u8, DidKeyError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        _ => Err(DidKeyError::InvalidHex),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_w3c_vector() {
        let did = "did:key:z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp";
        assert_eq!(did_from_public_key(&public_key_from_did(did).unwrap()), did);
    }

    #[test]
    fn decodes_w3c_vector() {
        let did = "did:key:z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp";
        let expected = [
            0x3b, 0x6a, 0x27, 0xbc, 0xce, 0xb6, 0xa4, 0x2d, 0x62, 0xa3, 0xa8, 0xd0, 0x2a, 0x6f,
            0x0d, 0x73, 0x65, 0x32, 0x15, 0x77, 0x1d, 0xe2, 0x43, 0xa6, 0x3a, 0xc0, 0x48, 0xa1,
            0x8b, 0x59, 0xda, 0x29,
        ];
        assert_eq!(*public_key_from_did(did).unwrap(), expected);
    }

    #[test]
    fn decodes_tiles_client_vector() {
        let did = "did:key:z6MkqkPYU3eUSs7Pg4NsSTNbm9hKZ4MU997wKFbBwt9gD5k5";
        let expected = [
            0xa7, 0xd3, 0xe8, 0x65, 0xa7, 0x67, 0x80, 0x99, 0x14, 0x11, 0xc1, 0x08, 0x8c, 0xe7,
            0xff, 0xfc, 0x60, 0x3a, 0xa7, 0xcb, 0xf8, 0x78, 0x9e, 0xd9, 0xd2, 0xd0, 0xae, 0xfd,
            0x2c, 0x1f, 0xfe, 0x62,
        ];
        assert_eq!(*public_key_from_did(did).unwrap(), expected);
    }

    #[test]
    fn rejects_non_did_key() {
        for did in [
            "did:plc:mbk6wgmxiatotzy5b3q57naw",
            "did:key:u7QE7aie8zrakLWKjqNAqbw1zZTIVdx3iQ6rASKGLWdop",
            "",
        ] {
            assert_eq!(public_key_from_did(did), Err(DidKeyError::NotDidKey));
        }
    }

    #[test]
    fn rejects_invalid_base58() {
        let did = "did:key:z6Mk0OIl";
        assert_eq!(public_key_from_did(did), Err(DidKeyError::InvalidBase58));
    }

    #[test]
    fn rejects_wrong_length() {
        for did in [
            "did:key:z",
            "did:key:z2DQVsnzKoPrzWGGeSt3PXeA8HH4gfaP66XgS4nugS6VH3P",
            "did:key:zQebwxbUfKbDPuAUmUde1kQpEDcqfXph2kNM8d9ABdCBXaJaT",
        ] {
            assert_eq!(public_key_from_did(did), Err(DidKeyError::InvalidLength));
        }
    }

    #[test]
    fn rejects_non_ed25519_codec() {
        let x25519 = "did:key:z6LSfg76x3LLQjPg3AmMPWo7kdWPHeXbnDLDEbYPBESjbxWC";
        assert_eq!(public_key_from_did(x25519), Err(DidKeyError::NotEd25519));
    }

    #[test]
    fn converts_endpoint_id() {
        let hex = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
        assert_eq!(
            did_from_endpoint_id(hex).unwrap(),
            "did:key:z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp"
        );
    }

    #[test]
    fn rejects_bad_endpoint_ids() {
        let hex = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";
        for bad in [
            &hex.to_uppercase(),
            &hex[..62],
            &format!("{hex}00"),
            &hex.replacen('3', "g", 1),
            "",
        ] {
            assert_eq!(did_from_endpoint_id(bad), Err(DidKeyError::InvalidHex));
        }
        let identity = "0100000000000000000000000000000000000000000000000000000000000000";
        assert_eq!(
            did_from_endpoint_id(identity),
            Err(DidKeyError::InvalidPublicKey)
        );
    }

    #[test]
    fn rejects_small_order_key() {
        let identity = "did:key:z6MkeXATEjyXENzBXBxgC5EHk2JE5aqd7qMGGtDpLUH1e2Sj";
        assert_eq!(
            public_key_from_did(identity),
            Err(DidKeyError::InvalidPublicKey)
        );
    }
}
