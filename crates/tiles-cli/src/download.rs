//! Model and GPU engine download bars over the daemon SSE streams

use std::io::{self, IsTerminal, Write};

use anyhow::{Result, bail};
use indicatif::{DecimalBytes, ProgressBar, ProgressDrawTarget, ProgressStyle};
use owo_colors::OwoColorize;
use serde_json::{Value, json};

use crate::api::{DaemonApi, EngineInstallState, ModelDownloadState};
use crate::sse::take_raw_events_bytes;

/// Downloads `model` through the daemon with a progress bar
pub(crate) async fn pull_model(api: &DaemonApi, model: &str) -> Result<()> {
    if api.start_model_download(model).await? == ModelDownloadState::Done {
        return Ok(());
    }

    let mut res = api.open_model_download_stream(model).await?;
    let mut bar: Option<ProgressBar> = None;
    let mut pending = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        pending.extend_from_slice(&chunk);
        for (_, raw) in take_raw_events_bytes(&mut pending) {
            match serde_json::from_str::<ModelDownloadState>(&raw)? {
                ModelDownloadState::Downloading { done, total, .. } => {
                    let bar = bar.get_or_insert_with(|| download_bar(total, done));
                    bar.set_message(model.to_owned());
                    bar.set_position(done);
                }
                ModelDownloadState::Verifying { done, total } => {
                    let bar = bar.get_or_insert_with(|| download_bar(total, done));
                    bar.set_message("Verifying the download…");
                }
                ModelDownloadState::Done => {
                    if let Some(bar) = &bar {
                        finish_bar(bar);
                    }
                    return Ok(());
                }
                ModelDownloadState::Paused { .. } => {
                    bail!("The download was paused. Run Tiles again to continue it");
                }
                ModelDownloadState::Failed { reason } => bail!(reason),
                ModelDownloadState::Idle => {}
            }
        }
    }
    bail!("The daemon closed the download before it finished")
}

/// Asks before downloading a GPU engine when one is available.
/// Answering no keeps models on the CPU unless an engine was picked by hand.
pub(crate) async fn offer_gpu_engine(api: &DaemonApi) -> Result<()> {
    if !io::stdin().is_terminal() {
        return Ok(());
    }
    let status = api.fetch_engine_status().await?;
    if status["override"].is_string() || status["needs_download"] != true {
        return Ok(());
    }

    let engine_entry = |engine: &Value| {
        status["engines"]
            .as_array()
            .and_then(|engines| engines.iter().find(|entry| &entry["engine"] == engine))
            .cloned()
            .unwrap_or_default()
    };
    let engine_label = |engine: &Value| {
        engine_entry(engine)["label"]
            .as_str()
            .unwrap_or("the GPU")
            .to_owned()
    };

    // follow a download the app already started instead of asking again
    let installing = matches!(
        status["download"]["state"].as_str(),
        Some("downloading" | "unpacking" | "checking")
    );
    if !installing {
        let engine = &status["engine"];
        let size = engine_entry(engine)["download"].as_u64().unwrap_or(0);
        print!(
            "Tiles can run models on your GPU with {}, a {} download. Download it now? [y/N] ",
            engine_label(engine),
            DecimalBytes(size)
        );
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            // keep a manual pick so the next run offers it again
            if status["pick"] != "auto" {
                println!(
                    "Models run on the CPU until {} is downloaded",
                    engine_label(engine)
                );
                return Ok(());
            }
            api.select_engine("cpu").await?;
            println!("Models run on the CPU. Pick an engine in the Tiles app to change it");
            return Ok(());
        }
        if let EngineInstallState::Done { .. } = api.start_engine_download().await? {
            return Ok(());
        }
    }

    show_engine_download(api, &engine_label).await
}

/// Shows the engine install progress until it finishes, pauses, or fails
async fn show_engine_download(
    api: &DaemonApi,
    engine_label: &impl Fn(&Value) -> String,
) -> Result<()> {
    let mut res = api.open_engine_download_stream().await?;
    let mut bar: Option<ProgressBar> = None;
    let mut pending = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        pending.extend_from_slice(&chunk);
        for (_, raw) in take_raw_events_bytes(&mut pending) {
            match serde_json::from_str::<EngineInstallState>(&raw)? {
                EngineInstallState::Downloading {
                    engine,
                    done,
                    total,
                    ..
                } => {
                    // start a fresh bar if it falls back to another engine
                    if bar.as_ref().is_none_or(|bar| bar.length() != Some(total)) {
                        bar = Some(download_bar(total, done));
                    }
                    if let Some(bar) = &bar {
                        bar.set_message(engine_label(&json!(engine)));
                        bar.set_position(done);
                    }
                }
                EngineInstallState::Unpacking { .. } => {
                    if let Some(bar) = &bar {
                        bar.set_message("Unpacking…");
                    }
                }
                EngineInstallState::Checking { engine } => {
                    if let Some(bar) = &bar {
                        bar.set_message(format!(
                            "Checking {} runs here…",
                            engine_label(&json!(engine))
                        ));
                    }
                }
                EngineInstallState::Done { engine } => {
                    if let Some(bar) = &bar {
                        bar.set_message(engine_label(&json!(engine)));
                        finish_bar(bar);
                    }
                    println!("Models run on {}", engine_label(&json!(engine)));
                    return Ok(());
                }
                EngineInstallState::Paused { .. } => {
                    println!("The engine download was paused. Models run on the CPU for now");
                    return Ok(());
                }
                EngineInstallState::Failed { reason, .. } => {
                    if let Some(bar) = &bar {
                        bar.abandon();
                    }
                    eprintln!(
                        "{} {reason}. Models run on the CPU for now",
                        "WARNING:".yellow()
                    );
                    return Ok(());
                }
                // deleted or daemon restarted before it got going
                EngineInstallState::Idle => {
                    eprintln!(
                        "{} The engine download stopped. Models run on the CPU for now",
                        "WARNING:".yellow()
                    );
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn download_bar(total: u64, done: u64) -> ProgressBar {
    let bar = ProgressBar::with_draw_target(Some(total), ProgressDrawTarget::hidden())
        .with_position(done)
        .with_style(bar_style(
            "{decimal_bytes:.dim}/{decimal_total_bytes:.dim}  {decimal_bytes_per_sec:.cyan}  ETA {eta}",
        ));
    // hidden first tick so resuming doesnt count bytes already on disk as speed
    bar.tick();
    bar.reset_eta();
    bar.set_draw_target(ProgressDrawTarget::stderr());
    bar
}

// final jump isnt real speed, so only show the total size
fn finish_bar(bar: &ProgressBar) {
    bar.set_style(bar_style("{decimal_total_bytes:.dim}"));
    bar.finish();
}

fn bar_style(details: &str) -> ProgressStyle {
    ProgressStyle::with_template(&format!(
        "{{msg:.bold}}  {{bar:32.226/238}} {{percent:>3}}%  {details}"
    ))
    .expect("download bar template is invalid")
    .progress_chars("▰▰▱")
}

#[cfg(test)]
mod tests {
    use reqwest::Client;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    use super::*;
    use crate::api::CLIENT_HEADER;

    fn api_for(server: &MockServer) -> DaemonApi {
        DaemonApi::new(Client::new(), server.uri())
    }

    #[tokio::test]
    async fn pull_model_returns_immediately_when_already_done() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "done" }
            })))
            .mount(&server)
            .await;

        pull_model(&api_for(&server), "org/repo:Q4_K_M")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn pull_model_streams_progress_to_done_and_reports_failure() {
        let ok_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "downloading", "done": 0, "total": 100, "bytes_per_sec": 0 }
            })))
            .mount(&ok_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/model/download"))
            .and(header(CLIENT_HEADER, "cli"))
            .and(query_param("model", "org/repo:Q4_K_M"))
            .and(query_param("pause_on_close", "true"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "event: state\ndata: {\"state\":\"downloading\",\"done\":50,\"total\":100,\"bytes_per_sec\":10}\n\n",
                        "event: state\ndata: {\"state\":\"verifying\",\"done\":100,\"total\":100}\n\n",
                        "event: state\ndata: {\"state\":\"done\"}\n\n",
                    )),
            )
            .mount(&ok_server)
            .await;

        pull_model(&api_for(&ok_server), "org/repo:Q4_K_M")
            .await
            .unwrap();

        let fail_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": "success",
                "data": { "state": "downloading", "done": 0, "total": 100, "bytes_per_sec": 0 }
            })))
            .mount(&fail_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/tilekit/model/download"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(
                        "event: state\ndata: {\"state\":\"failed\",\"reason\":\"disk full\"}\n\n",
                    ),
            )
            .mount(&fail_server)
            .await;

        let err = pull_model(&api_for(&fail_server), "org/repo:Q4_K_M")
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "disk full");
    }
}
