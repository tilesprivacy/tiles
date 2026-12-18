use std::{collections::HashSet, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    body::{Body, to_bytes},
    response::IntoResponse,
};
use reqwest::{Client, Url, redirect};
use serde::{Deserialize, Serialize};

use super::{ApiResponse, AppError};
use crate::utils::config::{ConfigProvider, DefaultProvider};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_version: Option<u8>,
    title: String,
    description: String,
    plans: Vec<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    footnote: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    footnotes: Option<Vec<Footnote>>,
    #[serde(flatten)]
    sections: Option<Sections>,
    #[serde(skip_deserializing)]
    offline: bool,
}

#[derive(Deserialize, Serialize)]
struct Footnote {
    marker: String,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<Link>,
}

#[derive(Deserialize, Serialize)]
struct Sections {
    license: LicensePrompt,
    sponsor: Sponsor,
    faq: Faq,
    legal: Vec<Part>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LicensePrompt {
    prompt: String,
    cta_label: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Sponsor {
    title: String,
    description: String,
    cta_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Faq {
    title: String,
    items: Vec<Question>,
}

#[derive(Deserialize, Serialize)]
struct Question {
    question: String,
    answer: String,
    #[serde(alias = "inlineLink", skip_serializing_if = "Option::is_none")]
    link: Option<Link>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Part {
    Text(String),
    Link(Link),
}

#[derive(Deserialize, Serialize)]
struct Link {
    label: String,
    url: String,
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
    availability_label: Option<String>,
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
    match catalog.schema_version {
        None => catalog.sections = None,
        Some(1) => {
            ensure!(catalog.plans.len() == 3);
            for id in ["free", "plus", "pro"] {
                ensure!(catalog.plans.iter().any(|plan| plan.id == id));
            }
            let sections = catalog.sections.as_mut().context("missing plan sections")?;
            sections.check(offline)?;
            if let Some(notes) = &mut catalog.footnotes {
                let mut markers = HashSet::new();
                for note in notes {
                    ensure!(!note.marker.trim().is_empty() && !note.text.trim().is_empty());
                    ensure!(markers.insert(note.marker.trim()));
                    if let Some(link) = &note.link {
                        ensure!(link.url == "https://tiles.run/download");
                        ensure!(!link.label.trim().is_empty() && note.text.contains(&link.label));
                    }
                    if offline {
                        note.link = None;
                    }
                }
            }
        }
        Some(_) => anyhow::bail!("unsupported plans version"),
    }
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

impl Sections {
    fn check(&mut self, offline: bool) -> Result<()> {
        ensure!(!self.faq.title.trim().is_empty() && !self.faq.items.is_empty());
        ensure!(
            !self.license.prompt.trim().is_empty() && !self.license.cta_label.trim().is_empty()
        );
        ensure!(!self.sponsor.title.trim().is_empty() && !self.sponsor.cta_label.trim().is_empty());
        let sponsor = self.sponsor.url.as_deref();
        ensure!(matches!(
            sponsor,
            Some("https://github.com/sponsors/tilesprivacy" | "https://tiles.run/sponsor")
        ));
        if offline {
            self.sponsor.url = None;
        }
        for item in &mut self.faq.items {
            ensure!(!item.question.trim().is_empty() && !item.answer.trim().is_empty());
            if let Some(link) = &item.link {
                ensure!(!link.label.trim().is_empty());
                ensure!(
                    tiles_mailto(&link.url)
                        || matches!(
                            link.url.as_str(),
                            "https://tiles.run/support"
                                | "https://polar.sh/tilesprivacy/portal/"
                                | "https://polar.sh"
                                | "https://tiles.run/sponsor"
                                | "https://www.tiles.run/about#sponsor"
                                | "https://github.com/sponsors/tilesprivacy"
                        )
                );
            }
            if offline {
                item.link = None;
            }
        }
        let mut required = HashSet::from([
            "https://tiles.run/terms",
            "https://tiles.run/privacy",
            "https://tiles.run/refund-policy",
        ]);
        for part in &mut self.legal {
            if let Part::Link(link) = part {
                ensure!(!link.label.trim().is_empty());
                ensure!(required.remove(link.url.as_str()));
                if offline {
                    *part = Part::Text(std::mem::take(&mut link.label));
                }
            }
        }
        ensure!(required.is_empty());
        Ok(())
    }
}

// one mailbox, without extra recipients or mail headers
fn tiles_mailto(url: &str) -> bool {
    let Some((local, domain)) = url.strip_prefix("mailto:").and_then(|s| s.split_once('@')) else {
        return false;
    };
    let domain = domain.to_ascii_lowercase();
    (domain == "tiles.run" || domain.ends_with(".tiles.run"))
        && local.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c))
        })
        && domain.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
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

    fn page() -> serde_json::Value {
        let plans = ["free", "plus", "pro"].map(|id| {
            json!({
                "id":id,"name":id,"features":["Feature"],"ctaLabel":"Choose"
            })
        });
        json!({
            "schemaVersion":1,"title":"Plans","description":"Pricing","plans":plans,
            "license":{"prompt":"Have a key?","ctaLabel":"Enter key"},
            "sponsor":{"title":"Sponsor","description":"Support Tiles","ctaLabel":"Sponsor us",
                "url":"https://github.com/sponsors/tilesprivacy"},
            "faq":{"title":"FAQ","items":[{"question":"Billing?","answer":"Use the portal.",
                "link":{"label":"Portal","url":"https://polar.sh/tilesprivacy/portal/"}}]},
            "legal":["Read ",{"label":"terms","url":"https://tiles.run/terms"},
                {"label":"privacy","url":"https://tiles.run/privacy"},
                {"label":"refunds","url":"https://tiles.run/refund-policy"}]
        })
    }

    #[test]
    fn cached_page_retains_copy_without_external_actions() -> Result<()> {
        let mut data = page();
        data["footnote"] = json!("* Coming soon");
        data["plans"][2]["availabilityLabel"] = json!("Coming soon");
        let live = serde_json::to_value(parse(&serde_json::to_vec(&data)?, false)?)?;
        assert_eq!(live["faq"], data["faq"]);
        assert_eq!(live["legal"], data["legal"]);
        assert_eq!(live["plans"][2]["availabilityLabel"], "Coming soon");
        let cached = serde_json::to_value(parse(&serde_json::to_vec(&live)?, true)?)?;
        assert_eq!(cached["license"], data["license"]);
        assert_eq!(cached["footnote"], data["footnote"]);
        assert_eq!(cached["faq"]["items"][0]["answer"], "Use the portal.");
        assert_eq!(cached["legal"][1], "terms");
        assert!(!cached.to_string().contains("https://"));
        Ok(())
    }

    #[test]
    fn plan_footnotes_keep_their_markers_online_and_offline() -> Result<()> {
        let mut data = page();
        data["footnote"] = json!("Coming soon. ** In Canary.");
        data["footnotes"] = json!([
            {"marker":"**","text":"In Canary."},
            {"marker":"*","text":"Coming soon."}
        ]);
        let live = serde_json::to_value(parse(&serde_json::to_vec(&data)?, false)?)?;
        let cached = serde_json::to_value(parse(&serde_json::to_vec(&live)?, true)?)?;
        for catalog in [&live, &cached] {
            assert_eq!(catalog["footnotes"], data["footnotes"]);
            assert_eq!(catalog["footnote"], data["footnote"]);
        }
        data["footnotes"][1]["marker"] = json!("**");
        assert!(parse(&serde_json::to_vec(&data)?, false).is_err());
        Ok(())
    }

    #[test]
    fn canary_footnote_links_only_to_downloads_and_only_online() -> Result<()> {
        let mut data = page();
        data["footnotes"] = json!([{
            "marker":"**","text":"Plugins are available in Tiles Canary.",
            "link":{"label":"Tiles Canary","url":"https://tiles.run/download"}
        }]);
        let live = serde_json::to_value(parse(&serde_json::to_vec(&data)?, false)?)?;
        assert_eq!(live["footnotes"], data["footnotes"]);
        let cached = serde_json::to_value(parse(&serde_json::to_vec(&live)?, true)?)?;
        assert_eq!(cached["footnotes"][0]["text"], data["footnotes"][0]["text"]);
        assert!(cached["footnotes"][0].get("link").is_none());
        data["footnotes"][0]["link"]["url"] = json!("https://tiles.run.example/download");
        assert!(parse(&serde_json::to_vec(&data)?, false).is_err());
        Ok(())
    }

    #[test]
    fn faq_mail_links_are_limited_to_one_tiles_address() {
        for address in [
            "hello@tiles.run",
            "support@tiles.run",
            "dev.team+oss@eu.mail.TILES.run",
        ] {
            assert!(tiles_mailto(&format!("mailto:{address}")));
        }
        for address in [
            "@tiles.run",
            "hi@nottiles.run",
            "hi@tiles.run.example",
            "hi@.tiles.run",
            "hi@a,tiles.run",
            "hi@elsewhere.com,b@tiles.run",
            "hi@tiles.run?bcc=b@tiles.run",
            "hi%0A@tiles.run",
            "hi@a..tiles.run",
        ] {
            assert!(!tiles_mailto(&format!("mailto:{address}")), "{address}");
        }
    }

    #[test]
    fn contributor_address_remains_readable_offline() -> Result<()> {
        let mut data = page();
        data["faq"]["items"][0] = json!({
            "question":"Contributors?", "answer":"Email hello@tiles.run to apply.",
            "inlineLink":{"label":"hello@tiles.run","url":"mailto:hello@tiles.run"}
        });
        let live = serde_json::to_value(parse(&serde_json::to_vec(&data)?, false)?)?;
        assert_eq!(
            live["faq"]["items"][0]["link"]["url"],
            "mailto:hello@tiles.run"
        );
        let saved = serde_json::to_value(parse(&serde_json::to_vec(&live)?, true)?)?;
        let item = &saved["faq"]["items"][0];
        assert_eq!(item["answer"], "Email hello@tiles.run to apply.");
        assert!(item.get("link").is_none());
        Ok(())
    }

    #[test]
    fn invalid_sections_cannot_replace_the_cache() {
        for (path, bad) in [
            ("/schemaVersion", json!(2)),
            ("/faq/items", json!([])),
            ("/faq/items/0/link/url", json!("javascript:alert(1)")),
            ("/sponsor/url", json!("https://github.com/sponsors/other")),
            (
                "/legal/0",
                json!({"label":"terms","url":"https://tiles.run/terms"}),
            ),
            ("/legal/1/url", json!("https://tiles.run.example.com/terms")),
            ("/plans/0/id", json!("plus")),
            ("/license", json!(null)),
        ] {
            let mut data = page();
            *data.pointer_mut(path).unwrap() = bad;
            assert!(parse(data.to_string().as_bytes(), false).is_err(), "{path}");
        }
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
