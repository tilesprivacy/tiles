//! `tiles data`

use anyhow::{Context, Result, anyhow};
use owo_colors::OwoColorize;

use crate::api::DaemonApi;

/// `tiles data set-path <PATH>`: updates the user data directory through the daemon
pub async fn set_data_path(api: &DaemonApi, path: &str) -> Result<()> {
    let resolved = resolve_data_path(path)?;
    let message = api.set_data_path(&resolved).await?;
    println!("{}", message.green());
    Ok(())
}

/// Resolves a user-supplied path against the caller's working directory before sending it to the daemon
pub(crate) fn resolve_data_path(path: &str) -> Result<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Not a valid path {trimmed}"));
    }
    let absolute =
        std::fs::canonicalize(trimmed).with_context(|| format!("Not a valid path {trimmed}"))?;
    absolute
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow!("Data path is not valid UTF-8: {trimmed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_data_path_turns_relative_path_into_absolute_and_rejects_missing() {
        let resolved = resolve_data_path(".").unwrap();
        assert!(std::path::Path::new(&resolved).is_absolute(), "{resolved}");
        assert!(resolve_data_path("").is_err());
        assert!(resolve_data_path("/definitely/not/a/real/tiles/path").is_err());
    }
}
