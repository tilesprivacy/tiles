use std::{path::Path, time::Duration};

use anyhow::{Result, ensure};
use axum::{
    body::{Body, to_bytes},
    response::IntoResponse,
};
use reqwest::{Client, Url, redirect};
use serde::{Deserialize, Serialize};

use super::{ApiResponse, AppError};
use crate::utils::config::{ConfigProvider, DefaultProvider};

#[derive(Deserialize, Serialize)]
struct Catalog {
    title: String,
    description: String,
    plans: Vec<Plan>,
    #[serde(skip_deserializing)]
    offline: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Plan {
    id: String,
    name: String,
    tagline: Option<String>,
    features_intro: Option<String>,
    features: Vec<String>,
    cta_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cadence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

pub(super) async fn get() -> Result<impl IntoResponse, AppError> {
    let dir = DefaultProvider.get_data_dir().ok();
    load("https://tiles.run/api/plans", dir.as_deref())
        .await
        .map(ApiResponse::success)
        .map_err(|_| AppError::ServiceUnavailable("plans_unavailable".into()))
}

async fn fetch(url: &str) -> Result<Catalog> {
    let response = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(redirect::Policy::none())
        .build()?
        .get(url)
        .send()
        .await?;
    ensure!(response.status().is_success());
    let body = to_bytes(Body::from_stream(response.bytes_stream()), 64 * 1024).await?;
    parse(&body, false)
}

fn parse(body: &[u8], offline: bool) -> Result<Catalog> {
    let mut catalog: Catalog = serde_json::from_slice(body)?;
    ensure!(!catalog.title.trim().is_empty() && !catalog.plans.is_empty());
    catalog.offline = offline;
    for plan in &mut catalog.plans {
        ensure!(!plan.id.is_empty() && !plan.name.trim().is_empty());
        if plan.id == "pro" {
            plan.price = None;
            plan.cadence = None;
        }
        plan.url = plan
            .url
            .take()
            .filter(|link| !offline && allowed(&plan.id, link));
    }
    Ok(catalog)
}

fn allowed(id: &str, link: &str) -> bool {
    let Ok(url) = Url::parse(link) else {
        return false;
    };
    match (id, url.scheme(), url.authority()) {
        ("plus", "https", "buy.polar.sh") => true,
        ("pro", "https", "tiles.run") => !url.path().starts_with("/api/polar/"),
        _ => false,
    }
}

async fn load(url: &str, dir: Option<&Path>) -> Result<Catalog> {
    let fresh = fetch(url).await;
    let Some(dir) = dir else { return fresh };
    let path = dir.join("plans.json");
    match fresh {
        Ok(catalog) => {
            // a read-only data directory shouldn't hide live plans
            if let Ok(file) = tempfile::NamedTempFile::new_in(dir)
                && serde_json::to_writer(&file, &catalog).is_ok()
            {
                let _ = file.persist(path);
            }
            Ok(catalog)
        }
        Err(_) => parse(&tokio::fs::read(path).await?, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::license::tests::reply;
    use serde_json::json;
    use wiremock::{MockServer, ResponseTemplate};

    #[tokio::test]
    async fn only_live_plans_have_links() -> Result<()> {
        let server = MockServer::start().await;
        let url = format!("{}/api/plans", server.uri());
        let dir = tempfile::tempdir()?;
        let cache = Some(dir.path());
        assert!(load(&url, cache).await.is_err());
        let checkout = "https://buy.polar.sh/test";
        let body = json!({
            "title": "Plans", "description": "Support Tiles",
            "plans": [
                {"id":"plus", "name":"Plus", "features":[], "ctaLabel":"Subscribe",
                 "url":checkout, "price":"$4"},
                {"id":"pro", "name":"Pro", "features":[], "ctaLabel":"Waitlist",
                 "url":"https://tiles.run/waitlist", "price":"old", "cadence":"/mo"}
            ]
        });
        reply(
            &server,
            "/api/plans",
            ResponseTemplate::new(200).set_body_json(body),
        )
        .await;
        let live = load(&url, cache).await?;
        assert!(!live.offline);
        assert_eq!(live.plans[0].url.as_deref(), Some(checkout));
        assert!(live.plans[1].url.is_some());
        assert!(live.plans[1].price.is_none() && live.plans[1].cadence.is_none());

        for status in [200, 503] {
            reply(
                &server,
                "/api/plans",
                ResponseTemplate::new(status).set_body_string("bad"),
            )
            .await;
            let cached = load(&url, cache).await?;
            assert!(cached.offline);
            assert_eq!(cached.plans[0].price.as_deref(), Some("$4"));
            assert!(cached.plans.iter().all(|p| p.url.is_none()));
        }
        Ok(())
    }

    #[test]
    fn reject_unrelated_destinations() {
        assert!(!allowed("plus", "https://buy.polar.sh.example.org/"));
        assert!(!allowed("plus", "http://buy.polar.sh/test"));
        assert!(!allowed("plus", "blob:https://buy.polar.sh/test"));
        assert!(!allowed("pro", "https://buy.polar.sh/test"));
        assert!(!allowed("pro", "https://tiles.run/api/polar/checkout/pro"));
    }
}
