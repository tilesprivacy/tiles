//! `tiles remote`

use anyhow::Result;

use crate::api::{DaemonApi, RemoteInferenceStatus};

/// `tiles remote share`: shares local inference through the daemon and prints the peer command
pub async fn share_remote_inference(api: &DaemonApi) -> Result<()> {
    let ticket = api.share_remote_inference().await?;
    println!("{}", share_remote_output(&ticket));
    Ok(())
}

/// `tiles remote unshare`: stops sharing local inference through the daemon
pub async fn unshare_remote_inference(api: &DaemonApi) -> Result<()> {
    let message = api.unshare_remote_inference().await?;
    println!("{message}");
    Ok(())
}

/// `tiles remote status`: prints whether remote inference is shared and its ticket
pub async fn show_remote_inference_status(api: &DaemonApi) -> Result<()> {
    let status = api.fetch_remote_inference_status().await?;
    println!("{}", remote_status_output(&status));
    Ok(())
}

/// Connects to a peer's remote inference through the daemon and keeps the SSE stream alive
pub async fn connect_remote_inference(
    api: &DaemonApi,
    connect_param: &str,
) -> Result<tokio::task::JoinHandle<()>> {
    api.connect_remote_inference(connect_param).await
}

/// Disconnects an active remote inference client connection through the daemon
pub async fn disconnect_remote_inference(api: &DaemonApi) -> Result<()> {
    let message = api.disconnect_remote_inference().await?;
    println!("{message}");
    Ok(())
}

fn share_remote_output(ticket: &str) -> String {
    format!("\nUse `tiles run --remote {ticket}` on the other peer")
}

fn remote_status_output(status: &RemoteInferenceStatus) -> String {
    format!(
        "running: {}\nTicket: {}",
        status.running,
        status.ticket.as_deref().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_output_includes_remote_run_command() {
        assert_eq!(
            share_remote_output("ticket-abc"),
            "\nUse `tiles run --remote ticket-abc` on the other peer"
        );
    }

    #[test]
    fn status_output_prints_running_flag_and_optional_ticket() {
        assert_eq!(
            remote_status_output(&RemoteInferenceStatus {
                running: true,
                ticket: Some("ticket-abc".to_owned()),
            }),
            "running: true\nTicket: ticket-abc"
        );
        assert_eq!(
            remote_status_output(&RemoteInferenceStatus {
                running: false,
                ticket: None,
            }),
            "running: false\nTicket: "
        );
    }
}
