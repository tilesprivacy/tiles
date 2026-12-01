// Module that handles local-only CLI commands (must work when the daemon is down)

use std::io;

use anyhow::{Context, Result, anyhow};
use owo_colors::OwoColorize;
use tiles::core::health;
use tiles::core::server::ping;
use tiles::daemon::{ping as ping_daemon, stop_cmd};
use tiles::utils::installer::{UpdateInfo, get_update_info, try_update};
use tiles::utils::uninstaller;

const FTUE_UPDATE_COMMAND: &str = "tiles update";

pub async fn try_app_update() -> Result<()> {
    // no need to check updates in dev mode
    if cfg!(debug_assertions) {
        return Ok(());
    }
    let update_info: UpdateInfo = get_update_info().await?;
    if update_info.can_update {
        let update_str = format!(
            "Update available {} -> {}\n",
            update_info.current_version, update_info.latest_version
        );

        println!("{}", update_str.yellow());
        println!("You can always update Tiles later via:");
        println!("  {}\n", FTUE_UPDATE_COMMAND.bright_blue().bold());
        println!("{}", "Do you want to update now? (Y/n)".to_string().green());

        let stdin = io::stdin();
        let mut input = String::new();
        stdin.read_line(&mut input)?;
        let clean_input = input.trim();
        if clean_input.to_lowercase() == "y" {
            try_update(Some(update_info)).await?;
        }
    }

    Ok(())
}

pub async fn check_health() -> Result<()> {
    health::check_health().await
}

pub async fn uninstall_tiles(all: bool) -> Result<()> {
    if ping().await.is_ok() {
        return Err(anyhow!(
            "Inference server is still running. Stop it with `tiles server stop` and try again."
        ));
    }

    if ping_daemon(None).await.is_ok() {
        stop_cmd()
            .await
            .context("Failed to stop Tiles daemon before uninstall")?;
    }

    uninstaller::uninstall(all)
}
