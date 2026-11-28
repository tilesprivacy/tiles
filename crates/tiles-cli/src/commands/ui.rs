//! `tiles ui`

use anyhow::{Result, bail};

use crate::{
    api::{DaemonApi, WebUiState},
    browser::open_in_browser,
};

/// `tiles ui`: asks the daemon for the web UI URL and opens it in the browser
pub async fn open_web_ui(api: &DaemonApi) -> Result<()> {
    let state = api
        .fetch_web_ui_state()
        .await
        .map_err(|_| anyhow::anyhow!("Couldn't ask the Tiles daemon about the web UI"))?;
    let url = web_ui_url(state)?;
    println!("Opening {url}");
    open_in_browser(&url);
    Ok(())
}

fn web_ui_url(state: WebUiState) -> Result<String> {
    match state {
        WebUiState::Serving { url } => Ok(url),
        WebUiState::PortInUse { reason } => bail!(
            "The Tiles web UI couldn't start: {reason}. Free the port, then restart Tiles with `tiles daemon stop` and `tiles ui`"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_ui_url_returns_serving_url_or_port_in_use_guidance() {
        assert_eq!(
            web_ui_url(WebUiState::Serving {
                url: "http://127.0.0.1:1730".to_owned(),
            })
            .unwrap(),
            "http://127.0.0.1:1730"
        );

        let err = web_ui_url(WebUiState::PortInUse {
            reason: "Port 1730 is in use".to_owned(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("Port 1730 is in use"));
        assert!(err.to_string().contains("tiles daemon stop"));
    }
}
