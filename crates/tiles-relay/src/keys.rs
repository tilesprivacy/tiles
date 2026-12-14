use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use n0_error::{Result, StdResultExt, ensure_any};
use reqwest::StatusCode;
use tiles_license_core::keyset::KeySet;
use tokio::sync::Mutex;
use tracing::{info, warn};
use url::Url;

const TIMEOUT: Duration = Duration::from_secs(5);
const REFETCH: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(crate) struct Keys {
    client: reqwest::Client,
    url: Url,
    set: RwLock<Arc<KeySet>>,
    fetched: Mutex<Instant>,
}

impl Keys {
    pub(crate) async fn load(client: reqwest::Client, url: Url) -> Result<Self> {
        let set = fetch(&client, &url).await?;
        Ok(Self {
            client,
            url,
            set: RwLock::new(Arc::new(set)),
            fetched: Mutex::new(Instant::now()),
        })
    }

    pub(crate) fn current(&self) -> Arc<KeySet> {
        self.set
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn refetch(&self) -> Arc<KeySet> {
        let mut fetched = self.fetched.lock().await;
        if fetched.elapsed() >= REFETCH {
            *fetched = Instant::now();
            match fetch(&self.client, &self.url).await {
                Ok(set) => {
                    info!("key set refetched");
                    *self.set.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(set);
                }
                Err(err) => warn!("key set refetch failed: {err:#}"),
            }
        }
        self.current()
    }
}

async fn fetch(client: &reqwest::Client, url: &Url) -> Result<KeySet> {
    let response = client
        .get(url.clone())
        .timeout(TIMEOUT)
        .send()
        .await
        .std_context("fetch key set")?;
    let status = response.status();
    ensure_any!(status == StatusCode::OK, "key set fetch got {status}");
    let body = response.text().await.std_context("read key set")?;
    KeySet::from_json(&body).std_context("parse key set")
}
