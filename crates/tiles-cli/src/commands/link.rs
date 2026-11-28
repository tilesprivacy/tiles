//! `tiles link`

use anyhow::Result;

use crate::api::{DaemonApi, PeerDevice};

/// `tiles link create [PEER_DID]`: mints a link token for another device
pub async fn create_link(api: &DaemonApi, aud_did: Option<&str>) -> Result<()> {
    let Some(audience_did) = aud_did else {
        // TODO: will implement a synchronized linking over offline network
        eprintln!("Expected peer DID");
        return Ok(());
    };
    let token = api.create_link_token(audience_did).await?;
    println!(
        "Use the below token to link your other device `{audience_did}`\n using `tiles link join <token> <nickname>` on that device\n{token}"
    );
    Ok(())
}

/// `tiles link join <TOKEN> [NICKNAME]`: stores the delegated token and completes device linking
pub async fn join_link(api: &DaemonApi, token: &str, nickname: Option<&str>) -> Result<()> {
    api.add_link_token(token, nickname).await?;
    let message = api.link_device(token).await?;
    println!("{message}");
    Ok(())
}

/// `tiles link devices`: prints linked peer devices
pub async fn list_linked_devices(api: &DaemonApi) -> Result<()> {
    let devices = api.list_linked_devices().await?;
    println!();
    for entry in linked_device_entries(&devices) {
        println!("{entry}\n");
    }
    Ok(())
}

/// `tiles link revoke <DID>`: revokes a linked peer
pub async fn revoke_peer(api: &DaemonApi, peer_did: &str) -> Result<()> {
    let message = api.revoke_peer(peer_did).await?;
    println!("{message}");
    Ok(())
}

fn linked_device_entries(devices: &[PeerDevice]) -> Vec<String> {
    devices
        .iter()
        .map(|peer| {
            format!(
                "Nickname: {}\nDID: {}\n",
                peer.username.as_deref().unwrap_or(""),
                peer.user_id,
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_devices_format_nickname_and_did() {
        let devices = [
            PeerDevice {
                user_id: "did:key:one".to_owned(),
                username: Some("laptop".to_owned()),
            },
            PeerDevice {
                user_id: "did:key:two".to_owned(),
                username: None,
            },
        ];

        assert_eq!(
            linked_device_entries(&devices),
            [
                "Nickname: laptop\nDID: did:key:one\n",
                "Nickname: \nDID: did:key:two\n",
            ]
        );
    }
}
