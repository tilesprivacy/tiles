use std::borrow::Cow;

use ed25519_compact::{KeyPair, PublicKey, Signature};
use jiff::{SignedDuration, Timestamp};
use sfv::{
    DictSerializer, Dictionary, InnerList, Integer, KeyRef, ListEntry, ListSerializer, Parser,
    StringRef,
};
use uuid::{Uuid, Variant, Version};

use crate::content_digest::{ContentDigestError, verify_content_digest};
use crate::did_key::{DidKeyError, did_from_public_key, public_key_from_did};
use crate::error::ErrorCode;

pub struct SignedRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: Option<&'a str>,
    pub authority: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub did: String,
    pub public_key: PublicKey,
    pub nonce: Uuid,
    pub expires: Timestamp,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HttpSignatureError {
    #[error("missing {0} header")]
    MissingHeader(&'static str),
    #[error("{0} is not a valid structured field dictionary")]
    MalformedHeader(&'static str),
    #[error("no well-formed sig1 in signature-input and signature")]
    MissingSig1,
    #[error("covered component is not a string")]
    InvalidComponent,
    #[error("covered component {0} is not lowercase")]
    NonLowercaseComponent(String),
    #[error("covered component {0} is not supported")]
    UnsupportedComponent(String),
    #[error("covered component {0} is listed twice")]
    DuplicateComponent(String),
    #[error("covered component {0} has parameters")]
    ComponentParameters(String),
    #[error("covered component {0} is not present in the request")]
    MissingField(String),
    #[error("covered component value contains non-ascii or cr/lf bytes")]
    InvalidBaseChar,
    #[error("signature parameter {0} is missing")]
    MissingParameter(&'static str),
    #[error("signature parameter {0} has the wrong type or is out of range")]
    InvalidParameter(&'static str),
    #[error("alg is not ed25519")]
    UnsupportedAlg,
    #[error("required component {0} is not covered")]
    MissingComponent(&'static str),
    #[error("authority is not allowed")]
    AuthorityNotAllowed,
    #[error("nonce is not a lowercase hyphenated uuidv7")]
    InvalidNonce,
    #[error("keyid is not a valid did:key: {0}")]
    InvalidKeyId(#[from] DidKeyError),
    #[error("created is outside the allowed clock skew")]
    ClockSkew,
    #[error("signature has expired")]
    Expired,
    #[error("expires is not after created")]
    ExpiresBeforeCreated,
    #[error("expires - created exceeds the maximum lifetime")]
    LifetimeTooLong,
    #[error(transparent)]
    ContentDigest(#[from] ContentDigestError),
    #[error("signature is not 64 bytes")]
    InvalidSignatureLength,
    #[error("ed25519 signature verification failed")]
    BadSignature,
}

impl HttpSignatureError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::MissingHeader(_)
            | Self::MalformedHeader(_)
            | Self::MissingSig1
            | Self::InvalidComponent
            | Self::NonLowercaseComponent(_)
            | Self::DuplicateComponent(_)
            | Self::MissingField(_)
            | Self::InvalidBaseChar
            | Self::InvalidParameter(_)
            | Self::ContentDigest(_) => ErrorCode::InvalidRequest,
            Self::ComponentParameters(_)
            | Self::UnsupportedComponent(_)
            | Self::MissingParameter(_)
            | Self::UnsupportedAlg
            | Self::MissingComponent(_)
            | Self::AuthorityNotAllowed
            | Self::InvalidNonce
            | Self::InvalidKeyId(_)
            | Self::InvalidSignatureLength
            | Self::BadSignature => ErrorCode::InvalidSignature,
            Self::ClockSkew
            | Self::Expired
            | Self::ExpiresBeforeCreated
            | Self::LifetimeTooLong => ErrorCode::SignatureExpired,
        }
    }
}

const LABEL: &KeyRef = KeyRef::constant("sig1");
const MAX_CLOCK_SKEW: SignedDuration = SignedDuration::from_secs(60);
const MAX_LIFETIME: SignedDuration = SignedDuration::from_secs(120);

struct Sig1 {
    covered: InnerList,
    signature: [u8; 64],
}

struct Params<'a> {
    alg: &'a str,
    created: Timestamp,
    expires: Timestamp,
    nonce: &'a str,
    keyid: &'a str,
}

fn header_value(headers: &[(&str, &str)], name: &str) -> Option<String> {
    let mut joined: Option<String> = None;
    for (_, value) in headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)) {
        let value = value.trim_matches([' ', '\t']);
        match &mut joined {
            Some(acc) => {
                acc.push_str(", ");
                acc.push_str(value);
            }
            None => joined = Some(value.to_owned()),
        }
    }
    joined
}

fn parse_dictionary(
    headers: &[(&str, &str)],
    name: &'static str,
) -> Result<Dictionary, HttpSignatureError> {
    let value = header_value(headers, name).ok_or(HttpSignatureError::MissingHeader(name))?;
    Parser::new(&value)
        .parse()
        .map_err(|_| HttpSignatureError::MalformedHeader(name))
}

fn parse_sig1(headers: &[(&str, &str)]) -> Result<Sig1, HttpSignatureError> {
    let mut inputs = parse_dictionary(headers, "signature-input")?;
    let mut signatures = parse_dictionary(headers, "signature")?;

    let Some(ListEntry::InnerList(covered)) = inputs.swap_remove(LABEL) else {
        return Err(HttpSignatureError::MissingSig1);
    };
    let Some(ListEntry::Item(item)) = signatures.swap_remove(LABEL) else {
        return Err(HttpSignatureError::MissingSig1);
    };
    let bytes = item
        .bare_item
        .as_byte_sequence()
        .ok_or(HttpSignatureError::MissingSig1)?;
    let signature = bytes
        .try_into()
        .map_err(|_| HttpSignatureError::InvalidSignatureLength)?;

    Ok(Sig1 { covered, signature })
}

impl Sig1 {
    fn components(&self) -> Result<Vec<&str>, HttpSignatureError> {
        let mut names: Vec<&str> = Vec::with_capacity(self.covered.items.len());
        for item in &self.covered.items {
            let name = item
                .bare_item
                .as_string()
                .ok_or(HttpSignatureError::InvalidComponent)?
                .as_str();
            if name.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err(HttpSignatureError::NonLowercaseComponent(name.to_owned()));
            }
            if !item.params.is_empty() {
                return Err(HttpSignatureError::ComponentParameters(name.to_owned()));
            }
            if names.contains(&name) {
                return Err(HttpSignatureError::DuplicateComponent(name.to_owned()));
            }
            names.push(name);
        }
        Ok(names)
    }

    fn params(&self) -> Result<Params<'_>, HttpSignatureError> {
        let params = &self.covered.params;
        let get = |key: &'static str| {
            params
                .get(KeyRef::constant(key))
                .ok_or(HttpSignatureError::MissingParameter(key))
        };
        let string = |key: &'static str| {
            get(key)?
                .as_string()
                .map(|s| s.as_str())
                .ok_or(HttpSignatureError::InvalidParameter(key))
        };
        let timestamp = |key: &'static str| {
            get(key)?
                .as_integer()
                .and_then(|seconds| Timestamp::from_second(i64::from(seconds)).ok())
                .ok_or(HttpSignatureError::InvalidParameter(key))
        };

        Ok(Params {
            alg: string("alg")?,
            created: timestamp("created")?,
            expires: timestamp("expires")?,
            nonce: string("nonce")?,
            keyid: string("keyid")?,
        })
    }
}

pub fn method_has_body(method: &str) -> bool {
    matches!(method, "POST" | "PUT" | "PATCH" | "DELETE")
}

fn required_components(request: &SignedRequest<'_>) -> Vec<&'static str> {
    let mut required = vec!["@method", "@path", "@authority"];
    if request.query.is_some_and(|q| !q.is_empty()) {
        required.push("@query");
    }
    if method_has_body(request.method) {
        required.extend(["content-type", "content-digest"]);
    }
    required
}

fn check_coverage(
    request: &SignedRequest<'_>,
    components: &[&str],
) -> Result<(), HttpSignatureError> {
    match required_components(request)
        .into_iter()
        .find(|required| !components.contains(required))
    {
        Some(missing) => Err(HttpSignatureError::MissingComponent(missing)),
        None => Ok(()),
    }
}

fn check_time(
    created: Timestamp,
    expires: Timestamp,
    now: Timestamp,
) -> Result<(), HttpSignatureError> {
    if created.duration_since(now).abs() > MAX_CLOCK_SKEW {
        return Err(HttpSignatureError::ClockSkew);
    }
    if expires <= now {
        return Err(HttpSignatureError::Expired);
    }
    check_lifetime(created.as_second(), expires.as_second())
}

fn check_lifetime(created: i64, expires: i64) -> Result<(), HttpSignatureError> {
    if expires <= created {
        return Err(HttpSignatureError::ExpiresBeforeCreated);
    }
    if expires - created > MAX_LIFETIME.as_secs() {
        return Err(HttpSignatureError::LifetimeTooLong);
    }
    Ok(())
}

fn check_nonce(uuid: Uuid) -> Result<Uuid, HttpSignatureError> {
    if uuid.get_version() != Some(Version::SortRand) || uuid.get_variant() != Variant::RFC4122 {
        return Err(HttpSignatureError::InvalidNonce);
    }
    Ok(uuid)
}

fn parse_nonce(nonce: &str) -> Result<Uuid, HttpSignatureError> {
    if nonce.len() != 36 || nonce.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(HttpSignatureError::InvalidNonce);
    }
    check_nonce(Uuid::try_parse(nonce).map_err(|_| HttpSignatureError::InvalidNonce)?)
}

fn component_value<'a>(
    request: &SignedRequest<'a>,
    name: &str,
) -> Result<Cow<'a, str>, HttpSignatureError> {
    let value = match name {
        "@method" => Cow::Borrowed(request.method),
        "@path" if request.path.is_empty() => Cow::Borrowed("/"),
        "@path" => Cow::Borrowed(request.path),
        "@authority" => Cow::Borrowed(request.authority),
        "@query" => Cow::Owned(format!("?{}", request.query.unwrap_or(""))),
        derived if derived.starts_with('@') => {
            return Err(HttpSignatureError::UnsupportedComponent(derived.to_owned()));
        }
        field => Cow::Owned(
            header_value(request.headers, field)
                .ok_or_else(|| HttpSignatureError::MissingField(field.to_owned()))?,
        ),
    };
    if !value.is_ascii() || value.contains(['\r', '\n']) {
        return Err(HttpSignatureError::InvalidBaseChar);
    }
    Ok(value)
}

fn serialize_covered(covered: &InnerList) -> String {
    let mut params = String::new();
    let mut list = ListSerializer::with_buffer(&mut params);
    let mut inner = list.inner_list();
    inner.items(&covered.items);
    inner.finish().parameters(&covered.params);
    params
}

fn signature_base(
    request: &SignedRequest<'_>,
    components: &[&str],
    signature_params: &str,
) -> Result<String, HttpSignatureError> {
    let mut base = String::new();
    for name in components {
        let value = component_value(request, name)?;
        base.push('"');
        base.push_str(name);
        base.push_str("\": ");
        base.push_str(&value);
        base.push('\n');
    }
    base.push_str("\"@signature-params\": ");
    base.push_str(signature_params);
    Ok(base)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureHeaders {
    pub signature_input: String,
    pub signature: String,
}

pub fn sign_request(
    request: &SignedRequest<'_>,
    key_pair: &KeyPair,
    created: Timestamp,
    expires: Timestamp,
    nonce: Uuid,
) -> Result<SignatureHeaders, HttpSignatureError> {
    check_lifetime(created.as_second(), expires.as_second())?;
    let nonce = check_nonce(nonce)?.hyphenated().to_string();
    let components = required_components(request);
    let did = did_from_public_key(&key_pair.pk);
    let ascii = |value| StringRef::from_str(value).expect("did:key and uuid are plain ascii");

    let mut params = String::new();
    let mut list = ListSerializer::with_buffer(&mut params);
    let mut inner = list.inner_list();
    for name in &components {
        inner.bare_item(StringRef::constant(name));
    }
    inner
        .finish()
        .parameter(KeyRef::constant("alg"), StringRef::constant("ed25519"))
        .parameter(
            KeyRef::constant("created"),
            Integer::constant(created.as_second()),
        )
        .parameter(
            KeyRef::constant("expires"),
            Integer::constant(expires.as_second()),
        )
        .parameter(KeyRef::constant("nonce"), ascii(&nonce))
        .parameter(KeyRef::constant("keyid"), ascii(&did));

    let base = signature_base(request, &components, &params)?;
    let signature = key_pair.sk.sign(base, None);
    let mut header = DictSerializer::new();
    header.bare_item(LABEL, signature.as_slice());
    Ok(SignatureHeaders {
        signature_input: format!("sig1={params}"),
        signature: header
            .finish()
            .expect("a one member dictionary always serializes"),
    })
}

pub fn verify_request(
    request: &SignedRequest<'_>,
    allowed_authorities: &[&str],
    now: Timestamp,
) -> Result<Verified, HttpSignatureError> {
    let sig1 = parse_sig1(request.headers)?;
    let components = sig1.components()?;
    let params = sig1.params()?;

    if params.alg != "ed25519" {
        return Err(HttpSignatureError::UnsupportedAlg);
    }
    check_coverage(request, &components)?;
    if !allowed_authorities.contains(&request.authority) {
        return Err(HttpSignatureError::AuthorityNotAllowed);
    }
    check_time(params.created, params.expires, now)?;
    let nonce = parse_nonce(params.nonce)?;

    if components.contains(&"content-digest") {
        let header = header_value(request.headers, "content-digest")
            .ok_or_else(|| HttpSignatureError::MissingField("content-digest".to_owned()))?;
        verify_content_digest(&header, request.body)?;
    }

    let public_key = public_key_from_did(params.keyid)?;
    let base = signature_base(request, &components, &serialize_covered(&sig1.covered))?;
    public_key
        .verify(base, &Signature::new(sig1.signature))
        .map_err(|_| HttpSignatureError::BadSignature)?;

    Ok(Verified {
        did: params.keyid.to_owned(),
        public_key,
        nonce,
        expires: params.expires,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_compact::{KeyPair, Seed};
    use sfv::{BareItem, DictSerializer};

    const RFC_PUBLIC_KEY: [u8; 32] = [
        0x26, 0xb4, 0x0b, 0x8f, 0x93, 0xff, 0xf3, 0xd8, 0x97, 0x11, 0x2f, 0x7e, 0xbc, 0x58, 0x2b,
        0x23, 0x2d, 0xbd, 0x72, 0x51, 0x7d, 0x08, 0x2f, 0xe8, 0x3c, 0xfb, 0x30, 0xdd, 0xce, 0x43,
        0xd1, 0xbb,
    ];
    const RFC_SEED: [u8; 32] = [
        0x9f, 0x83, 0x62, 0xf8, 0x7a, 0x48, 0x4a, 0x95, 0x4e, 0x6e, 0x74, 0x0c, 0x5b, 0x4c, 0x0e,
        0x84, 0x22, 0x91, 0x39, 0xa2, 0x0a, 0xa8, 0xab, 0x56, 0xff, 0x66, 0x58, 0x6f, 0x6a, 0x7d,
        0x29, 0xc5,
    ];
    const DID: &str = "did:key:z6Mkh4LmfP1ev9MNPGr7JbEbtD6BD4fsu1duEj83PMCs3xHG";
    const NONCE: &str = "019ad0c4-7e1a-7b3c-8d2e-4f5a6b7c8d9e";
    const NOW: i64 = 1_764_460_800;
    const AUTHORITY: &str = "license.tiles.run";
    const BODY: &[u8] = br#"{"hello": "world"}"#;
    const BODY_DIGEST: &str = "sha-256=:X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE=:";
    const POST_COMPONENTS: &str =
        r#"("@method" "@path" "@authority" "content-type" "content-digest")"#;

    fn at(seconds: i64) -> Timestamp {
        Timestamp::from_second(seconds).unwrap()
    }

    fn params(created: i64, expires: i64, nonce: &str) -> String {
        format!(
            r#";alg="ed25519";created={created};expires={expires};nonce="{nonce}";keyid="{DID}""#
        )
    }

    fn post_input() -> String {
        format!("{POST_COMPONENTS}{}", params(NOW, NOW + 60, NONCE))
    }

    struct TestRequest {
        method: &'static str,
        path: &'static str,
        query: Option<&'static str>,
        authority: &'static str,
        headers: Vec<(String, String)>,
        body: &'static [u8],
    }

    impl TestRequest {
        fn post() -> Self {
            Self {
                method: "POST",
                path: "/v1/license/refresh",
                query: None,
                authority: AUTHORITY,
                headers: vec![
                    ("content-type".into(), "application/json".into()),
                    ("content-digest".into(), BODY_DIGEST.into()),
                ],
                body: BODY,
            }
        }

        fn get() -> Self {
            Self {
                method: "GET",
                path: "/v1/license/status",
                query: Some("verbose=1"),
                authority: AUTHORITY,
                headers: Vec::new(),
                body: b"",
            }
        }

        fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.into(), value.into()));
            self
        }

        fn with<R>(&self, f: impl FnOnce(&SignedRequest<'_>) -> R) -> R {
            let headers: Vec<(&str, &str)> = self
                .headers
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect();
            f(&SignedRequest {
                method: self.method,
                path: self.path,
                query: self.query,
                authority: self.authority,
                headers: &headers,
                body: self.body,
            })
        }

        fn sign(self, input: &str) -> Self {
            let value = format!("sig1={input}");
            let dictionary: Dictionary = Parser::new(&value).parse().unwrap();
            let Some(ListEntry::InnerList(covered)) = dictionary.get(LABEL) else {
                panic!("test input has no sig1 inner list");
            };
            let names: Vec<&str> = covered
                .items
                .iter()
                .filter_map(|item| item.bare_item.as_string().map(|s| s.as_str()))
                .collect();
            let base = self
                .with(|request| signature_base(request, &names, &serialize_covered(covered)))
                .unwrap_or_default();
            let signature = KeyPair::from_seed(Seed::new(RFC_SEED)).sk.sign(base, None);
            let signature = BareItem::from(signature.to_vec());
            let mut header = DictSerializer::new();
            header.bare_item(LABEL, &signature);
            self.header("signature-input", &value)
                .header("signature", &header.finish().unwrap())
        }

        fn verify(&self) -> Result<Verified, HttpSignatureError> {
            self.with(|request| verify_request(request, &[AUTHORITY], at(NOW)))
        }

        fn sign_with_key(&self) -> Result<SignatureHeaders, HttpSignatureError> {
            let key_pair = KeyPair::from_seed(Seed::new(RFC_SEED));
            let nonce = Uuid::parse_str(NONCE).unwrap();
            self.with(|request| sign_request(request, &key_pair, at(NOW), at(NOW + 60), nonce))
        }
    }

    #[test]
    fn signed_requests_verify() {
        for request in [TestRequest::get(), TestRequest::post()] {
            let headers = request.sign_with_key().unwrap();
            let verified = request
                .header("signature-input", &headers.signature_input)
                .header("signature", &headers.signature)
                .verify()
                .unwrap();
            assert_eq!(verified.did, DID);
            assert_eq!(verified.nonce.to_string(), NONCE);
        }
    }

    #[test]
    fn signing_needs_covered_headers() {
        let mut request = TestRequest::post();
        request.headers.retain(|(name, _)| name != "content-digest");
        assert_eq!(
            request.sign_with_key(),
            Err(HttpSignatureError::MissingField("content-digest".into()))
        );
    }

    #[test]
    fn signing_rejects_what_verify_would() {
        let key_pair = KeyPair::from_seed(Seed::new(RFC_SEED));
        let v7 = Uuid::parse_str(NONCE).unwrap();
        let sign = |created: Timestamp, expires: Timestamp, nonce: Uuid| {
            TestRequest::get().with(|request| {
                sign_request(request, &key_pair, created, expires, nonce).map(|_| ())
            })
        };
        let millis = |ms: i64| Timestamp::from_millisecond(ms).unwrap();
        assert_eq!(
            sign(at(NOW), at(NOW + 60), Uuid::nil()),
            Err(HttpSignatureError::InvalidNonce)
        );
        assert_eq!(
            sign(millis(NOW * 1000 + 200), millis(NOW * 1000 + 800), v7),
            Err(HttpSignatureError::ExpiresBeforeCreated)
        );
        assert_eq!(
            sign(at(NOW), at(NOW + 121), v7),
            Err(HttpSignatureError::LifetimeTooLong)
        );
        assert_eq!(sign(at(NOW), at(NOW + 120), v7), Ok(()));
    }

    #[test]
    fn reproduces_rfc_9421_ed25519_vector() {
        let request = TestRequest {
            method: "POST",
            path: "/foo",
            query: Some("param=Value&Pet=dog"),
            authority: "example.com",
            headers: vec![
                ("Date".into(), "Tue, 20 Apr 2021 02:07:55 GMT".into()),
                ("Content-Type".into(), "application/json".into()),
                ("Content-Length".into(), "18".into()),
            ],
            body: BODY,
        }
        .header(
            "Signature-Input",
            r#"sig1=("date" "@method" "@path" "@authority" "content-type" "content-length");created=1618884473;keyid="test-key-ed25519""#,
        )
        .header(
            "Signature",
            "sig1=:wqcAqbmYJ2ji2glfAMaRy4gruYYnx2nEFN2HN6jrnDnQCK1u02Gb04v9EDgwUPiu4A0w6vuQv5lIp5WPpBKRCw==:",
        );
        let expected = concat!(
            "\"date\": Tue, 20 Apr 2021 02:07:55 GMT\n",
            "\"@method\": POST\n",
            "\"@path\": /foo\n",
            "\"@authority\": example.com\n",
            "\"content-type\": application/json\n",
            "\"content-length\": 18\n",
            "\"@signature-params\": (\"date\" \"@method\" \"@path\" \"@authority\" \"content-type\" \"content-length\");created=1618884473;keyid=\"test-key-ed25519\"",
        );

        request.with(|request| {
            let sig1 = parse_sig1(request.headers).unwrap();
            let components = sig1.components().unwrap();
            let base =
                signature_base(request, &components, &serialize_covered(&sig1.covered)).unwrap();
            assert_eq!(base, expected);
            PublicKey::new(RFC_PUBLIC_KEY)
                .verify(base, &Signature::new(sig1.signature))
                .unwrap();
        });
    }

    #[test]
    fn accepts_signed_post() {
        let verified = TestRequest::post().sign(&post_input()).verify().unwrap();
        assert_eq!(verified.did, DID);
        assert_eq!(*verified.public_key, RFC_PUBLIC_KEY);
        assert_eq!(verified.nonce.to_string(), NONCE);
        assert_eq!(verified.expires, at(NOW + 60));
    }

    #[test]
    fn accepts_signed_get_with_query() {
        let input = format!(
            r#"("@method" "@path" "@query" "@authority"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        assert!(TestRequest::get().sign(&input).verify().is_ok());
    }

    #[test]
    fn accepts_extra_components_and_unknown_params() {
        let input = format!(
            r#"("@method" "@path" "@authority" "content-type" "content-digest" "date"){};tag="tiles""#,
            params(NOW, NOW + 60, NONCE)
        );
        let request = TestRequest::post().header("date", "Sun, 30 Nov 2025 00:00:00 GMT");
        assert!(request.sign(&input).verify().is_ok());
    }

    #[test]
    fn ignores_other_labels() {
        let request = TestRequest::post()
            .header("signature-input", r#"sig2=("@method");created=1"#)
            .header("signature", "sig2=:AAAA:")
            .sign(&post_input());
        assert!(request.verify().is_ok());
    }

    #[test]
    fn joins_and_trims_repeated_headers() {
        let headers = [("X-Test", " a \t"), ("content-type", "b"), ("x-test", "c")];
        assert_eq!(header_value(&headers, "x-test").as_deref(), Some("a, c"));
        assert_eq!(header_value(&headers, "missing"), None);
    }

    #[test]
    fn rejects_missing_signature_headers() {
        assert_eq!(
            TestRequest::post().verify(),
            Err(HttpSignatureError::MissingHeader("signature-input"))
        );
        let request =
            TestRequest::post().header("signature-input", &format!("sig1={}", post_input()));
        assert_eq!(
            request.verify(),
            Err(HttpSignatureError::MissingHeader("signature"))
        );
    }

    #[test]
    fn rejects_malformed_signature_input() {
        let request = TestRequest::post()
            .header("signature-input", "sig1=(")
            .header("signature", "sig1=:AAAA:");
        assert_eq!(
            request.verify(),
            Err(HttpSignatureError::MalformedHeader("signature-input"))
        );
    }

    #[test]
    fn rejects_missing_sig1() {
        let request = TestRequest::post()
            .header("signature-input", &format!("sig2={}", post_input()))
            .header("signature", "sig2=:AAAA:");
        assert_eq!(request.verify(), Err(HttpSignatureError::MissingSig1));
    }

    #[test]
    fn rejects_short_signature() {
        let request = TestRequest::post()
            .header("signature-input", &format!("sig1={}", post_input()))
            .header("signature", "sig1=:AAAA:");
        assert_eq!(
            request.verify(),
            Err(HttpSignatureError::InvalidSignatureLength)
        );
    }

    #[test]
    fn rejects_bad_component_lists() {
        let cases = [
            (r#"(1 "@method")"#, HttpSignatureError::InvalidComponent),
            (
                r#"("@method" "Content-Type")"#,
                HttpSignatureError::NonLowercaseComponent("Content-Type".into()),
            ),
            (
                r#"("@method" "@method")"#,
                HttpSignatureError::DuplicateComponent("@method".into()),
            ),
            (
                r#"("@method" "content-type";sf)"#,
                HttpSignatureError::ComponentParameters("content-type".into()),
            ),
        ];
        for (components, expected) in cases {
            let input = format!("{components}{}", params(NOW, NOW + 60, NONCE));
            assert_eq!(TestRequest::post().sign(&input).verify(), Err(expected));
        }
    }

    #[test]
    fn rejects_unsupported_derived_component() {
        let input = format!(
            r#"("@method" "@path" "@authority" "content-type" "content-digest" "@target-uri"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        assert_eq!(
            TestRequest::post().sign(&input).verify(),
            Err(HttpSignatureError::UnsupportedComponent(
                "@target-uri".into()
            ))
        );
    }

    #[test]
    fn rejects_covered_field_missing_from_request() {
        let input = format!(
            r#"("@method" "@path" "@authority" "content-type" "content-digest" "date"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        assert_eq!(
            TestRequest::post().sign(&input).verify(),
            Err(HttpSignatureError::MissingField("date".into()))
        );
    }

    #[test]
    fn rejects_non_ascii_and_crlf_values() {
        let input = format!(
            r#"("@method" "@path" "@authority" "content-type" "content-digest" "x-note"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        for value in ["caf\u{e9}", "a\r\n\"@method\": GET"] {
            let request = TestRequest::post().header("x-note", value).sign(&input);
            assert_eq!(request.verify(), Err(HttpSignatureError::InvalidBaseChar));
        }
    }

    #[test]
    fn rejects_bad_params() {
        let missing_nonce = format!(
            r#"{POST_COMPONENTS};alg="ed25519";created={NOW};expires={};keyid="{DID}""#,
            NOW + 60
        );
        let string_created = format!(
            r#"{POST_COMPONENTS};alg="ed25519";created="{NOW}";expires={};nonce="{NONCE}";keyid="{DID}""#,
            NOW + 60
        );
        let out_of_range_expires = format!(
            "{POST_COMPONENTS}{}",
            params(NOW, 999_999_999_999_999, NONCE)
        );
        let wrong_alg = post_input().replace(r#"alg="ed25519""#, r#"alg="rsa-pss-sha512""#);
        let cases = [
            (missing_nonce, HttpSignatureError::MissingParameter("nonce")),
            (
                string_created,
                HttpSignatureError::InvalidParameter("created"),
            ),
            (
                out_of_range_expires,
                HttpSignatureError::InvalidParameter("expires"),
            ),
            (wrong_alg, HttpSignatureError::UnsupportedAlg),
        ];
        for (input, expected) in cases {
            assert_eq!(TestRequest::post().sign(&input).verify(), Err(expected));
        }
    }

    #[test]
    fn rejects_missing_required_components() {
        let no_digest = format!(
            r#"("@method" "@path" "@authority" "content-type"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        assert_eq!(
            TestRequest::post().sign(&no_digest).verify(),
            Err(HttpSignatureError::MissingComponent("content-digest"))
        );
        let no_query = format!(
            r#"("@method" "@path" "@authority"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        assert_eq!(
            TestRequest::get().sign(&no_query).verify(),
            Err(HttpSignatureError::MissingComponent("@query"))
        );
        let mut patch = TestRequest::post().sign(&no_digest);
        patch.method = "PATCH";
        assert_eq!(
            patch.verify(),
            Err(HttpSignatureError::MissingComponent("content-digest"))
        );
    }

    #[test]
    fn rejects_unlisted_authority() {
        let mut request = TestRequest::post();
        request.authority = "evil.example";
        assert_eq!(
            request.sign(&post_input()).verify(),
            Err(HttpSignatureError::AuthorityNotAllowed)
        );
    }

    #[test]
    fn rejects_bad_nonces() {
        for nonce in [
            "019AD0C4-7E1A-7B3C-8D2E-4F5A6B7C8D9E",
            "019ad0c47e1a7b3c8d2e4f5a6b7c8d9e",
            "{019ad0c4-7e1a-7b3c-8d2e-4f5a6b7c8d9e}",
            "019ad0c4-7e1a-4b3c-8d2e-4f5a6b7c8d9e",
            "019ad0c4-7e1a-7b3c-cd2e-4f5a6b7c8d9e",
            "019ad0c4-7e1a-7b3c-8d2e-4f5a6b7c8d9g",
        ] {
            let input = format!("{POST_COMPONENTS}{}", params(NOW, NOW + 60, nonce));
            assert_eq!(
                TestRequest::post().sign(&input).verify(),
                Err(HttpSignatureError::InvalidNonce),
                "{nonce}"
            );
        }
    }

    #[test]
    fn rejects_non_did_key_keyid() {
        let input = post_input().replace(DID, "did:plc:mbk6wgmxiatotzy5b3q57naw");
        assert_eq!(
            TestRequest::post().sign(&input).verify(),
            Err(HttpSignatureError::InvalidKeyId(DidKeyError::NotDidKey))
        );
    }

    #[test]
    fn enforces_time_bounds() {
        let now = at(NOW);
        assert_eq!(check_time(at(NOW - 60), at(NOW + 60), now), Ok(()));
        assert_eq!(check_time(now, at(NOW + 120), now), Ok(()));
        assert_eq!(
            check_time(at(NOW - 61), at(NOW + 59), now),
            Err(HttpSignatureError::ClockSkew)
        );
        assert_eq!(
            check_time(at(NOW + 61), at(NOW + 62), now),
            Err(HttpSignatureError::ClockSkew)
        );
        assert_eq!(
            check_time(at(NOW - 10), now, now),
            Err(HttpSignatureError::Expired)
        );
        assert_eq!(
            check_time(at(NOW + 50), at(NOW + 10), now),
            Err(HttpSignatureError::ExpiresBeforeCreated)
        );
        assert_eq!(
            check_time(now, at(NOW + 121), now),
            Err(HttpSignatureError::LifetimeTooLong)
        );
        assert_eq!(
            check_time(now, Timestamp::MAX, now),
            Err(HttpSignatureError::LifetimeTooLong)
        );
    }

    #[test]
    fn rejects_expired_signature_end_to_end() {
        let input = format!("{POST_COMPONENTS}{}", params(NOW - 60, NOW, NONCE));
        assert_eq!(
            TestRequest::post().sign(&input).verify(),
            Err(HttpSignatureError::Expired)
        );
    }

    #[test]
    fn rejects_tampered_body() {
        let mut request = TestRequest::post().sign(&post_input());
        request.body = br#"{"hello": "world!"}"#;
        assert_eq!(
            request.verify(),
            Err(HttpSignatureError::ContentDigest(
                ContentDigestError::Mismatch
            ))
        );
    }

    #[test]
    fn checks_covered_digest_on_get() {
        let input = format!(
            r#"("@method" "@path" "@query" "@authority" "content-digest"){}"#,
            params(NOW, NOW + 60, NONCE)
        );
        let request = TestRequest::get()
            .header("content-digest", BODY_DIGEST)
            .sign(&input);
        assert_eq!(
            request.verify(),
            Err(HttpSignatureError::ContentDigest(
                ContentDigestError::Mismatch
            ))
        );
    }

    #[test]
    fn rejects_tampered_path() {
        let mut request = TestRequest::post().sign(&post_input());
        request.path = "/v1/license/deactivate";
        assert_eq!(request.verify(), Err(HttpSignatureError::BadSignature));
    }

    #[test]
    fn maps_errors_to_spec_codes() {
        assert_eq!(
            HttpSignatureError::MalformedHeader("signature")
                .code()
                .as_str(),
            "invalid_request"
        );
        assert_eq!(
            HttpSignatureError::BadSignature.code().as_str(),
            "invalid_signature"
        );
        assert_eq!(
            HttpSignatureError::Expired.code().as_str(),
            "signature_expired"
        );
    }
}
