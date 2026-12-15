use std::io::Read;
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_compact::{KeyPair, Seed};
use jiff::Timestamp;
use tiles_license_core::content_digest::content_digest;
use tiles_license_core::did_key::did_from_public_key;
use tiles_license_core::http_signature::{SignedRequest, method_has_body, sign_request};
use url::Url;
use uuid::Uuid;

// rfc 9421 appendix b.1.4 test-key-ed25519, public and test only
const DEV_SEED: &str = "9f8362f87a484a954e6e740c5b4c0e84229139a20aa8ab56ff66586f6a7d29c5";
const USAGE: &str =
    "usage: sign <METHOD> <URL> [BODY] [--seed -]  (--seed - reads 64 hex from stdin)";

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    exit(2);
}

fn parse_seed(hex: &str) -> [u8; 32] {
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        fail("seed must be 64 hex chars");
    }
    let mut seed = [0u8; 32];
    for (i, byte) in seed.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    seed
}

fn read_seed() -> String {
    let mut seed = String::new();
    std::io::stdin()
        .read_to_string(&mut seed)
        .unwrap_or_else(|err| fail(&format!("reading seed from stdin: {err}")));
    seed.trim().to_owned()
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut seed = DEV_SEED.to_owned();
    if let Some(at) = args.iter().position(|arg| arg == "--seed") {
        if args.get(at + 1).map(String::as_str) != Some("-") {
            fail(USAGE);
        }
        args.drain(at..at + 2);
        seed = read_seed();
    }
    let (method, url, body) = match args.as_slice() {
        [method, url] => (method.as_str(), url.as_str(), ""),
        [method, url, body] => (method.as_str(), url.as_str(), body.as_str()),
        _ => fail(USAGE),
    };

    let key_pair = KeyPair::try_from_seed(Seed::new(parse_seed(&seed)))
        .unwrap_or_else(|err| fail(&format!("seed: {err}")));
    let url = Url::parse(url).unwrap_or_else(|err| fail(&format!("url: {err}")));
    if !matches!(url.scheme(), "http" | "https") {
        fail("url must start with http:// or https://");
    }
    let host = url.host_str().unwrap_or_else(|| fail("url has no host"));
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    if method_has_body(method) {
        headers.push(("content-type".into(), "application/json".into()));
        headers.push(("content-digest".into(), content_digest(body.as_bytes())));
    }
    let borrowed: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let request = SignedRequest {
        method,
        path: url.path(),
        query: url.query(),
        authority: &authority,
        headers: &borrowed,
        body: body.as_bytes(),
    };

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let created = Timestamp::from_second(seconds).unwrap();
    let expires = Timestamp::from_second(seconds + 60).unwrap();
    let signed = sign_request(&request, &key_pair, created, expires, Uuid::now_v7())
        .unwrap_or_else(|err| fail(&err.to_string()));

    eprintln!("{}", did_from_public_key(&key_pair.pk));
    for (name, value) in &headers {
        println!("{name}: {value}");
    }
    println!("signature-input: {}", signed.signature_input);
    println!("signature: {}", signed.signature);
}
