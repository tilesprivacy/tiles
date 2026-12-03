use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_compact::{KeyPair, Seed};
use jiff::Timestamp;
use tiles_license_core::content_digest::content_digest;
use tiles_license_core::did_key::did_from_public_key;
use tiles_license_core::http_signature::{SignedRequest, sign_request};
use uuid::Uuid;

// rfc 9421 appendix b.1.4 test-key-ed25519, public and test only
const DEV_SEED: &str = "9f8362f87a484a954e6e740c5b4c0e84229139a20aa8ab56ff66586f6a7d29c5";
const USAGE: &str = "usage: sign <METHOD> <URL> [BODY] [--seed <64 hex>]";

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    exit(2);
}

fn parse_seed(hex: &str) -> [u8; 32] {
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes
        .try_into()
        .unwrap_or_else(|_| fail("seed must be 64 hex chars"))
}

fn split_url(url: &str) -> (&str, &str, Option<&str>) {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or_else(|| fail("url must start with http:// or https://"));
    let (authority, target) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    match target.split_once('?') {
        Some((path, query)) => (authority, path, Some(query)),
        None => (authority, target, None),
    }
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut seed = DEV_SEED.to_owned();
    if let Some(at) = args.iter().position(|arg| arg == "--seed") {
        if at + 1 >= args.len() {
            fail(USAGE);
        }
        seed = args.remove(at + 1);
        args.remove(at);
    }
    let (method, url, body) = match args.as_slice() {
        [method, url] => (method.as_str(), url.as_str(), ""),
        [method, url, body] => (method.as_str(), url.as_str(), body.as_str()),
        _ => fail(USAGE),
    };

    let key_pair = KeyPair::from_seed(Seed::new(parse_seed(&seed)));
    let (authority, path, query) = split_url(url);
    let mut headers: Vec<(String, String)> = Vec::new();
    if matches!(method, "POST" | "PUT" | "DELETE") {
        headers.push(("content-type".into(), "application/json".into()));
        headers.push(("content-digest".into(), content_digest(body.as_bytes())));
    }
    let borrowed: Vec<(&str, &str)> = headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let request = SignedRequest {
        method,
        path,
        query,
        authority,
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
