//! `tiles data`

use anyhow::Result;
use owo_colors::OwoColorize;

use crate::api::DaemonApi;

/// `tiles data set-path <PATH>`: updates the user data directory through the daemon
pub async fn set_data_path(api: &DaemonApi, path: &str) -> Result<()> {
    let message = api.set_data_path(path).await?;
    println!("{}", message.green());
    Ok(())
}
