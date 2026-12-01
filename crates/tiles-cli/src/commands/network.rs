//! `tiles network` and `tiles sync`

use anyhow::Result;

use crate::api::DaemonApi;

/// `tiles network start`: starts the P2P Tiles network through the daemon
pub async fn start_network(api: &DaemonApi) -> Result<()> {
    println!("{}", api.start_network().await?);
    Ok(())
}

/// `tiles network stop`: stops the P2P Tiles network through the daemon
pub async fn stop_network(api: &DaemonApi) -> Result<()> {
    println!("{}", api.stop_network().await?);
    Ok(())
}

/// `tiles network status`: prints whether the P2P Tiles network is running
pub async fn show_network_status(api: &DaemonApi) -> Result<()> {
    println!("{}", network_status_line(api.fetch_network_status().await?));
    Ok(())
}

/// `tiles sync <DID|NICKNAME>`: syncs chats with a linked peer
pub async fn sync_with_peer(api: &DaemonApi, handle: &str) -> Result<()> {
    println!("{}", api.sync_with_device(handle).await?);
    Ok(())
}

fn network_status_line(is_running: bool) -> String {
    format!("Network Running: {is_running}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_status_line_matches_cli_format() {
        assert_eq!(network_status_line(true), "Network Running: true");
        assert_eq!(network_status_line(false), "Network Running: false");
    }
}
