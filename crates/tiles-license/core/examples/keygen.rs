use std::io::{IsTerminal, Write};
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use pasetors::keys::{AsymmetricKeyPair, Generate};
use pasetors::paserk::FormatAsPaserk;
use pasetors::version4::V4;
use tiles_license_core::token::SigningKey;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [kid, status] = args.as_slice() else {
        eprintln!(
            "usage: keygen <kid> active | wrangler secret put PASETO_ACTIVE_SECRET  (and set PASETO_ACTIVE_KID=<kid>)\n       keygen <kid> next | pass insert -m <entry>  (keep offline until promotion)"
        );
        exit(2);
    };
    if status != "active" && status != "next" {
        eprintln!("status must be active or next");
        exit(2);
    }
    if std::io::stdout().is_terminal() {
        eprintln!("refusing to print a secret key to a terminal, pipe stdout instead");
        exit(1);
    }

    let pair = AsymmetricKeyPair::<V4>::generate().expect("ed25519 key generation failed");
    let mut secret = String::new();
    let mut public = String::new();
    pair.secret
        .fmt(&mut secret)
        .expect("secret key paserk encoding failed");
    pair.public
        .fmt(&mut public)
        .expect("public key paserk encoding failed");
    SigningKey::from_paserk(kid, &secret).expect("generated key failed the signing key checks");

    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let created_at = Timestamp::from_second(seconds as i64).unwrap();
    let entry = serde_json::json!({
        "kid": kid,
        "paserk": public,
        "status": status,
        "created_at": created_at,
    });
    eprintln!("{entry}");

    // wrangler secret put stores stdin byte for byte, a trailing newline would end up in the key
    let mut stdout = std::io::stdout();
    stdout.write_all(secret.as_bytes()).unwrap();
    stdout.flush().unwrap();
}
