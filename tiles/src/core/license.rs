use std::{fmt, time::Duration};

use anyhow::{Result, ensure};
use ed25519_compact::KeyPair;
use jiff::{SignedDuration, Timestamp};
use reqwest::{Client, Method, StatusCode, Url, header::RETRY_AFTER, redirect};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tiles_license_core::{
    content_digest::content_digest,
    did_key::did_from_public_key,
    entitlement::Entitlement,
    error::ErrorCode,
    http_signature::{SignedRequest, sign_request},
    keyset::KeySet,
    polar::LicenseKeySecret,
    token::{Claims, TokenError, verify_token},
};
use tokio::sync::{Mutex, watch};
use tokio_rusqlite::{Connection, rusqlite::OptionalExtension};
use uuid::Uuid;

use crate::core::storage::db::call_error;

const STATUS: &str = "/v1/license/status";
const DEACTIVATE: &str = "/v1/license/deactivate";
const ACTIVATE: &str = "/v1/license/activate";
const REFRESH: &str = "/v1/license/refresh";
const KEYS: &str = "/.well-known/tiles-licensing-keys.json";
const REFRESH_AFTER: SignedDuration = SignedDuration::from_hours(12);
const RETRY: Duration = Duration::from_secs(300);

pub struct License {
    http: Client,
    issuer: String,
    did: String,
    key: KeyPair,
    db: Connection,
    // serialize worker calls through the cache write, including deactivation
    update: Mutex<()>,
    changed: watch::Sender<()>,
}

#[derive(Deserialize, Serialize)]
pub struct Status {
    pub activated: bool,
    pub status: String,
    pub display_key: String,
    pub entitlements: Vec<Entitlement>,
    pub period_end: Option<Timestamp>,
    pub cancel_at_period_end: Option<bool>,
}

#[derive(Debug)]
pub struct WorkerError {
    pub status: StatusCode,
    pub code: String,
    pub retry_after: Option<Duration>,
}

impl fmt::Display for WorkerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code)
    }
}

#[derive(Deserialize)]
struct Issued {
    token: String,
}

impl License {
    pub fn new(issuer: &str, secret: &iroh::SecretKey, db: Connection) -> Result<Self> {
        let url = Url::parse(issuer)?;
        ensure!(
            (url.scheme() == "https" || cfg!(test) && url.host_str() == Some("127.0.0.1"))
                && url.origin().ascii_serialization() == issuer,
            "expected a license worker origin"
        );
        let key = KeyPair::try_from_seed(secret.to_bytes().into())?;
        Ok(Self {
            http: Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(redirect::Policy::none())
                .build()?,
            issuer: issuer.to_owned(),
            did: did_from_public_key(&key.pk),
            key,
            db,
            update: Mutex::new(()),
            changed: watch::Sender::new(()),
        })
    }

    async fn request<T: DeserializeOwned>(
        &self,
        path: &str,
        body: Option<Value>,
    ) -> Result<(T, i64)> {
        let generation = self.generation().await?;
        let url = Url::parse(&format!("{}{path}", self.issuer))?;
        let bytes = body.map(|json| json.to_string());
        let digest = bytes.as_deref().map(|b| content_digest(b.as_bytes()));
        let method = if bytes.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        let headers: &[(&str, &str)] = match &digest {
            Some(digest) => &[
                ("content-type", "application/json"),
                ("content-digest", digest),
            ],
            None => &[],
        };
        let input = SignedRequest {
            method: method.as_str(),
            authority: url.authority(),
            path,
            query: None,
            headers,
            body: bytes.as_deref().unwrap_or_default().as_bytes(),
        };
        let now = Timestamp::now();
        let sig = sign_request(
            &input,
            &self.key,
            now,
            now + SignedDuration::from_secs(60),
            Uuid::now_v7(),
        )?;
        let mut req = self.http.request(method, url);
        for &(name, value) in headers {
            req = req.header(name, value);
        }
        if let Some(bytes) = bytes {
            req = req.body(bytes);
        }
        let response = req
            .header("signature-input", sig.signature_input)
            .header("signature", sig.signature)
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok((response.json().await?, generation));
        }

        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|h| h.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let body: Value = response.json().await.unwrap_or_default();
        let code = body["error"]["code"].as_str().unwrap_or("invalid_response");
        // a rejected replacement key says nothing about the current activation
        if path != ACTIVATE
            && [
                ErrorCode::LicenseRevoked,
                ErrorCode::DeviceNotActivated,
                ErrorCode::ActivationNotFound,
            ]
            .iter()
            .any(|err| err.as_str() == code && err.status() == status)
        {
            self.store(generation, None).await?;
        }
        Err(anyhow::Error::msg(WorkerError {
            status,
            code: code.to_owned(),
            retry_after,
        }))
    }

    pub async fn status(&self) -> Result<Status> {
        let _guard = self.update.lock().await;
        let (status, generation) = self.request::<Status>(STATUS, None).await?;
        if status.status == "revoked" || !status.activated {
            self.store(generation, None).await?;
        }
        Ok(status)
    }

    pub async fn activate(&self, key: &LicenseKeySecret, label: Option<&str>) -> Result<Claims> {
        let body = json!({"license_key": key.as_str(), "device_label": label});
        let _guard = self.update.lock().await;
        self.issue(ACTIVATE, body).await
    }

    pub async fn deactivate(&self) -> Result<()> {
        let _guard = self.update.lock().await;
        let (result, generation) = self.request::<Value>(DEACTIVATE, Some(json!({}))).await?;
        ensure!(
            result["deactivated"] == true && result["device_did"] == self.did,
            "invalid deactivation response"
        );
        self.store(generation, None).await
    }

    pub async fn refresh(&self) -> Result<Claims> {
        let _guard = self.update.lock().await;
        self.issue(REFRESH, json!({})).await
    }

    async fn issue(&self, path: &str, body: Value) -> Result<Claims> {
        let (Issued { token }, generation) = self.request(path, Some(body)).await?;
        let (keys, claims) = self.verify_issued(&token).await?;
        // a stale refresh response would wake the timer again immediately
        ensure!(
            path != REFRESH || claims.iat.checked_add(REFRESH_AFTER)? > Timestamp::now(),
            "stale refresh response"
        );
        self.store(generation, Some((token, keys))).await?;
        Ok(claims)
    }

    fn verify(&self, token: &str, keys: &KeySet) -> Result<Claims, TokenError> {
        verify_token(token, keys, &self.issuer, &self.did, Timestamp::now())
    }

    async fn verify_issued(&self, token: &str) -> Result<(KeySet, Claims)> {
        if let Some((_, keys)) = self.load().await? {
            match self.verify(token, &keys) {
                Err(TokenError::UnknownKid(_)) => (),
                result => return Ok((keys, result?)),
            }
        }
        let response = self
            .http
            .get(format!("{}{KEYS}", self.issuer))
            .send()
            .await?;
        ensure!(
            response.status() == StatusCode::OK,
            "license keys unavailable"
        );
        let keys = KeySet::from_json(&response.text().await?)?;
        let claims = self.verify(token, &keys)?;
        Ok((keys, claims))
    }

    async fn load(&self) -> Result<Option<(String, KeySet)>> {
        let (issuer, did) = (self.issuer.clone(), self.did.clone());
        let row = self
            .db
            .call(move |db| {
                db.query_one(
                    "SELECT token, keys FROM licenses WHERE issuer = ?1 AND did = ?2",
                    (issuer, did),
                    |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
            })
            .await?;
        row.map(|(token, keys)| Ok((token, KeySet::from_json(&keys)?)))
            .transpose()
    }

    async fn generation(&self) -> Result<i64> {
        let (issuer, did) = (self.issuer.clone(), self.did.clone());
        let generation = self
            .db
            .call(move |db| {
                db.query_one(
                    "SELECT generation FROM license_generations WHERE issuer = ?1 AND did = ?2",
                    (issuer, did),
                    |row| row.get(0),
                )
                .optional()
            })
            .await?;
        Ok(generation.unwrap_or(0))
    }

    async fn store(&self, generation: i64, grant: Option<(String, KeySet)>) -> Result<()> {
        let (issuer, did) = (self.issuer.clone(), self.did.clone());
        let changed = self.changed.clone();
        self.db.call(move |db| -> Result<()> {
            let tx = db.transaction()?;
            let updated = tx.execute(
                "INSERT INTO license_generations (issuer, did, generation) VALUES (?1, ?2, 1)
                 ON CONFLICT (issuer, did) DO UPDATE SET generation = generation + 1
                 WHERE generation = ?3",
                (&issuer, &did, generation),
            )?;
            ensure!(updated == 1, "license changed during request");
            match grant {
                Some((token, keys)) => tx.execute(
                    "INSERT INTO licenses (issuer, did, token, keys) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (issuer, did) DO UPDATE SET token = excluded.token, keys = excluded.keys",
                    (issuer, did, token, keys.to_json()),
                ),
                None => tx.execute("DELETE FROM licenses WHERE issuer = ?1 AND did = ?2", (issuer, did)),
            }?;
            tx.commit()?;
            changed.send_replace(());
            Ok(())
        }).await.map_err(call_error)
    }

    pub async fn cached(&self) -> Result<Option<(String, Claims)>> {
        let Some((token, keys)) = self.load().await? else {
            return Ok(None);
        };
        match self.verify(&token, &keys) {
            Err(TokenError::Expired) => Ok(None),
            claims => Ok(Some((token, claims?))),
        }
    }

    async fn refresh_due(&self) -> Result<Option<Duration>> {
        let _guard = self.update.lock().await;
        let Some((token, keys)) = self.load().await? else {
            return Ok(None);
        };
        match self.verify(&token, &keys) {
            Err(TokenError::Expired) => (),
            Err(err) => return Err(err.into()),
            Ok(claims) => {
                let due = claims.iat.checked_add(REFRESH_AFTER)?.min(claims.exp);
                if let Ok(delay) = Duration::try_from(due.duration_since(Timestamp::now())) {
                    return Ok(Some(delay));
                }
            }
        }
        self.issue(REFRESH, json!({})).await?;
        Ok(None)
    }

    pub(crate) fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub async fn run(&self) {
        let mut changed = self.changes();
        loop {
            let delay = match self.refresh_due().await {
                Ok(None) => {
                    let _ = changed.changed().await;
                    continue;
                }
                Ok(Some(delay)) => delay,
                Err(err) => {
                    log::warn!("license refresh failed: {err}");
                    err.downcast_ref::<WorkerError>()
                        .and_then(|e| e.retry_after)
                        .unwrap_or_default()
                        .max(RETRY)
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => (),
                _ = changed.changed() => (),
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::storage::db::COMMON_MIGRATIONS;
    use std::collections::HashSet;
    use tiles_license_core::{
        http_signature::verify_request,
        token::{LicenseStatus, SigningKey, sign_token},
    };
    use tokio_rusqlite::rusqlite;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    // public test vector from tiles-license-core
    const TEST_SECRET: &str = "k4.secret.n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcUmtAuPk__z2JcRL368WCsjLb1yUX0IL-g8-zDdzkPRuw";
    const TEST_PUBLIC: &str = "k4.public.JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs";

    fn device_key() -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&[7; 32])
    }

    pub(crate) fn client(server: &MockServer) -> Result<License> {
        let mut db = rusqlite::Connection::open_in_memory()?;
        COMMON_MIGRATIONS.to_latest(&mut db)?;
        License::new(&server.uri(), &device_key(), db.into())
    }

    pub(crate) async fn reply(server: &MockServer, route: &str, response: ResponseTemplate) {
        Mock::given(path(route))
            .respond_with(response)
            .up_to_n_times(1)
            .expect(1)
            .mount(server)
            .await;
    }

    pub(crate) fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    pub(crate) async fn keys(server: &MockServer, kid: &str) {
        reply(
            server,
            KEYS,
            ok(json!({"keys": [{
                "kid": kid, "status": "active", "paserk": TEST_PUBLIC, "created_at": Timestamp::now()
            }]})),
        )
        .await;
    }

    fn token(license: &License, kid: &str, age: i64) -> Result<String> {
        let iat = Timestamp::now() - SignedDuration::from_hours(age);
        let claims = Claims {
            iss: license.issuer.clone(),
            sub: license.did.clone(),
            iat,
            exp: iat + SignedDuration::from_hours(24),
            jti: Uuid::now_v7(),
            license_status: LicenseStatus::Active,
            entitlements: vec![Entitlement::PlusRelay],
            period_end: None,
        };
        Ok(sign_token(
            &SigningKey::from_paserk(kid, TEST_SECRET)?,
            &claims,
        )?)
    }

    pub(crate) fn issued(license: &License, kid: &str, age: i64) -> Result<ResponseTemplate> {
        let token = token(license, kid, age)?;
        Ok(ok(json!({"token": token})))
    }

    #[tokio::test]
    async fn worker_accepts_signed_requests_and_deactivation_clears_the_cache() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "first").await;
        reply(&server, ACTIVATE, issued(&license, "first", 0)?).await;
        let claims = license
            .activate(&LicenseKeySecret::new("dummy".into()), Some("desk"))
            .await?;
        assert_eq!(license.cached().await?.unwrap().1, claims);

        reply(&server, STATUS, ok(json!({
            "activated":true, "status":"active", "display_key":"***", "entitlements":["plus:relay"]
        }))).await;
        assert_eq!(license.status().await?.entitlements, claims.entitlements);
        reply(
            &server,
            DEACTIVATE,
            ok(json!({
                "deactivated":true, "device_did":license.did
            })),
        )
        .await;
        license.deactivate().await?;
        assert!(license.cached().await?.is_none());

        let mut nonces = HashSet::new();
        for req in server.received_requests().await.unwrap() {
            if req.url.path() == KEYS {
                continue;
            }
            let headers: Vec<_> = req
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.to_str().unwrap()))
                .collect();
            let signed = SignedRequest {
                method: req.method.as_str(),
                path: req.url.path(),
                query: req.url.query(),
                authority: req.headers["host"].to_str()?,
                headers: &headers,
                body: &req.body,
            };
            let verified = verify_request(
                &signed,
                &[server.address().to_string().as_str()],
                Timestamp::now(),
            )?;
            assert_eq!(verified.did, license.did);
            assert!(nonces.insert(verified.nonce));
            if signed.path == ACTIVATE {
                assert_eq!(
                    req.body_json::<Value>()?,
                    json!({"license_key":"dummy","device_label":"desk"})
                );
            }
        }
        assert_eq!(nonces.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn offline_cache_is_scoped_and_only_confirmed_revocation_clears_it() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        reply(&server, REFRESH, issued(&license, "one", 1)?).await;
        let claims = license.refresh().await?;
        let delay = license.refresh_due().await?.unwrap();
        assert!(delay.abs_diff(Duration::from_secs(11 * 3600)) < Duration::from_secs(10));

        let secret = device_key();
        let other = License::new("https://example.com", &secret, license.db.clone())?;
        assert!(other.cached().await?.is_none());
        let device = License::new(
            &server.uri(),
            &iroh::SecretKey::generate(),
            license.db.clone(),
        )?;
        assert!(device.cached().await?.is_none());
        reply(&server, REFRESH, issued(&device, "one", 0)?).await;
        assert!(matches!(
            license.refresh().await.unwrap_err().downcast_ref(),
            Some(TokenError::WrongSubject)
        ));

        reply(
            &server,
            REFRESH,
            ResponseTemplate::new(429)
                .insert_header("retry-after", "600")
                .set_body_json(json!({"error":{"code":"rate_limited"}})),
        )
        .await;
        let err = license.refresh().await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<WorkerError>().unwrap().retry_after,
            Some(Duration::from_secs(600))
        );
        let restored = License::new(&server.uri(), &secret, license.db.clone())?;
        assert_eq!(restored.cached().await?.unwrap().1, claims);
        reply(
            &server,
            REFRESH,
            ResponseTemplate::new(403).set_body_json(json!({"error":{"code":"license_revoked"}})),
        )
        .await;
        assert!(restored.refresh().await.is_err());
        assert!(restored.cached().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_stores_notify_only_after_commit() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        let token = token(&license, "one", 0)?;
        let (keys, _) = license.verify_issued(&token).await?;
        let mut changes = license.changed.subscribe();
        for grant in [Some((token, keys)), None] {
            let present = grant.is_some();
            let generation = license.generation().await?;
            // hold the database thread until the queued caller is gone
            let (release, wait) = std::sync::mpsc::channel();
            let mut gate = std::pin::pin!(license.db.call_raw(move |_| wait.recv()));
            assert!(futures_util::poll!(&mut gate).is_pending());
            {
                let store = std::pin::pin!(license.store(generation, grant));
                assert!(futures_util::poll!(store).is_pending());
            }
            release.send(())?;
            gate.await??;
            assert_eq!(license.cached().await?.is_some(), present);
            assert!(changes.has_changed()?);
            changes.borrow_and_update();
        }
        let generation = license.generation().await?;
        license
            .db
            .call(|db| db.execute("DROP TABLE licenses", []))
            .await?;
        assert!(license.store(generation, None).await.is_err());
        assert_eq!(license.generation().await?, generation);
        assert!(!changes.has_changed()?);
        Ok(())
    }

    #[tokio::test]
    async fn stale_refresh_cannot_undo_another_clients_deactivation() -> Result<()> {
        let server = MockServer::start().await;
        let file = tempfile::NamedTempFile::new()?;
        let open = || -> Result<License> {
            let mut db = rusqlite::Connection::open(file.path())?;
            COMMON_MIGRATIONS.to_latest(&mut db)?;
            License::new(&server.uri(), &device_key(), db.into())
        };
        let (first, second) = (open()?, open()?);
        keys(&server, "one").await;
        reply(&server, REFRESH, issued(&first, "one", 1)?).await;
        first.refresh().await?;
        assert!(second.cached().await?.is_some());
        reply(&server, REFRESH, issued(&first, "one", 0)?).await;
        let (Issued { token }, generation) = first.request(REFRESH, Some(json!({}))).await?;
        let (keys, _) = first.verify_issued(&token).await?;
        reply(
            &server,
            DEACTIVATE,
            ok(json!({
                "deactivated":true, "device_did":second.did
            })),
        )
        .await;
        second.deactivate().await?;
        let changes = first.changed.subscribe();
        let err = first
            .store(generation, Some((token, keys)))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "license changed during request");
        assert!(!changes.has_changed()?);
        assert!(first.cached().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn refresh_wakes_on_activation_and_rotates_keys() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        keys(&server, "two").await;
        reply(&server, ACTIVATE, issued(&license, "one", 13)?).await;
        reply(&server, REFRESH, issued(&license, "two", 0)?).await;
        let mut changes = license.changed.subscribe();
        let check = async {
            license
                .activate(&LicenseKeySecret::new("dummy".into()), None)
                .await?;
            loop {
                changes.changed().await?;
                if license.load().await?.unwrap().1.active().kid == "two" {
                    break;
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            _ = license.run() => unreachable!(),
            result = tokio::time::timeout(Duration::from_secs(5), check) => result??,
        }
        Ok(())
    }

    #[tokio::test]
    async fn expired_cache_refreshes_on_boot_but_never_grants_offline_access() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        reply(&server, REFRESH, issued(&license, "one", 0)?).await;
        license.refresh().await?;
        let (_, keys) = license.load().await?.unwrap();
        license
            .store(
                license.generation().await?,
                Some((token(&license, "one", 25)?, keys)),
            )
            .await?;
        assert!(license.cached().await?.is_none());
        reply(&server, REFRESH, issued(&license, "one", 13)?).await;
        assert!(license.refresh_due().await.is_err());
        assert!(license.cached().await?.is_none());
        reply(&server, REFRESH, issued(&license, "one", 0)?).await;
        license.refresh_due().await?;
        assert!(license.cached().await?.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn expired_grants_and_redirects_are_refused() -> Result<()> {
        let server = MockServer::start().await;
        let license = client(&server)?;
        keys(&server, "one").await;
        reply(&server, REFRESH, issued(&license, "one", 25)?).await;
        assert!(matches!(
            license.refresh().await.unwrap_err().downcast_ref(),
            Some(TokenError::Expired)
        ));
        assert!(license.cached().await?.is_none());
        reply(
            &server,
            ACTIVATE,
            ResponseTemplate::new(307).insert_header("location", "/elsewhere"),
        )
        .await;
        assert!(
            license
                .activate(&LicenseKeySecret::new("dummy".into()), None)
                .await
                .is_err()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        Ok(())
    }
}
