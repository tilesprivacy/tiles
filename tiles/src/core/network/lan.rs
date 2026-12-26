//! Module for handling networkin related to LAN
use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use futures_util::{Stream, StreamExt};
use iroh::{
    Endpoint, EndpointId, PublicKey, endpoint::ConnectionError, endpoint_info::EndpointInfo,
    protocol::ProtocolHandler,
};
use iroh_mdns_address_lookup::DiscoveryEvent;
use log::info;
use tokio::sync::RwLock as AsyncRwLock;

use crate::core::{
    account::{get_did_from_public_key, get_public_key_from_did},
    network::ticket::EndpointUserData,
};
#[derive(Debug, serde::Serialize)]
pub struct LanPeerInfo {
    pub did: String,
    pub nickname: String,
    pub mailbox: Vec<String>,
}

pub const ALPN: &[u8] = b"lan-message";
const MAX_REQUEST_LIMIT: usize = 1024 * 10;

#[derive(Debug)]
pub struct LanComms {
    pub local_peer_info: Arc<AsyncRwLock<HashMap<String, LanPeerInfo>>>,
}

impl ProtocolHandler for LanComms {
    async fn accept(
        &self,
        connection: iroh::endpoint::Connection,
    ) -> std::result::Result<(), iroh::protocol::AcceptError> {
        let peer_endpoint_id = connection.remote_id();
        info!("Accepted connection from endpoint {:?}", peer_endpoint_id);
        let peer_did = get_did_from_public_key(&peer_endpoint_id)
            .map_err(|_err| ConnectionError::LocallyClosed)?;
        let (mut send, mut recv) = connection.accept_bi().await?;

        let msg = recv
            .read_to_end(MAX_REQUEST_LIMIT)
            .await
            .map_err(|_err| ConnectionError::LocallyClosed)?;

        let full_msg = String::from_utf8_lossy(&msg).to_string();

        let added = {
            let mut peer_info = self.local_peer_info.write().await;

            if let Some(p_info) = peer_info.get_mut(&peer_did) {
                p_info.mailbox.push(full_msg);
                info!("Added to mailbox");
                true
            } else {
                false
            }
        };

        if added {
            send.write_all("ok".as_bytes())
                .await
                .map_err(|_err| ConnectionError::LocallyClosed)?;
        } else {
            send.write_all("err".as_bytes())
                .await
                .map_err(|_err| ConnectionError::LocallyClosed)?;
        }

        send.finish()?;

        connection.closed().await;
        info!("Connection closed at receiver");
        Ok(())
    }
}
/// Updates the local peer list from mDNS discovery events.
pub async fn process_local_peer_discovery(
    mut events: impl Stream<Item = DiscoveryEvent> + Unpin,
    local_peer_info: Arc<AsyncRwLock<HashMap<String, LanPeerInfo>>>,
) {
    info!("Starting the peer discovery..");
    while let Some(event) = events.next().await {
        let result = match event {
            DiscoveryEvent::Discovered { endpoint_info, .. } => {
                info!("MDNS discovered: {:?}", endpoint_info);
                on_peer_discovered_event(local_peer_info.clone(), endpoint_info).await
            }
            DiscoveryEvent::Expired { endpoint_id } => {
                info!("MDNS expired: {endpoint_id}");
                on_peer_expired_event(local_peer_info.clone(), endpoint_id).await
            }
            _ => continue,
        };
        if let Err(err) = result {
            log::warn!("Failed to process mDNS peer event: {err:#}");
        }
    }
}

async fn on_peer_discovered_event(
    local_peer_info: Arc<AsyncRwLock<HashMap<String, LanPeerInfo>>>,
    endpoint_info: EndpointInfo,
) -> Result<()> {
    let did = get_did_from_public_key(&endpoint_info.endpoint_id)?;

    let nickname = if let Some(data) = endpoint_info.user_data() {
        let datum: EndpointUserData = EndpointUserData::try_from(data.to_string())?;
        datum.nickname
    } else {
        did.clone()
    };

    let mut peer_info = local_peer_info.write().await;

    let info = if let Some(v) = peer_info.get(&did) {
        LanPeerInfo {
            did: v.did.to_owned(),
            nickname,
            mailbox: v.mailbox.clone(),
        }
    } else {
        LanPeerInfo {
            did: did.clone(),
            nickname,
            mailbox: vec![],
        }
    };

    peer_info.insert(did.clone(), info);
    Ok(())
}

async fn on_peer_expired_event(
    local_peer_info: Arc<AsyncRwLock<HashMap<String, LanPeerInfo>>>,
    endpoint_id: EndpointId,
) -> Result<()> {
    let mut peer_info = local_peer_info.write().await;
    let did = get_did_from_public_key(&endpoint_id)?;
    if peer_info.contains_key(&did) {
        peer_info.remove_entry(&did);
    } else {
        info!("DID {} not present in the peer info", did);
    }

    Ok(())
}

/// Sends msgs (string) to peer in LAN only
pub async fn send(endpoint: Endpoint, did: &str, msg: &str) -> Result<()> {
    let pub_key = get_public_key_from_did(&did)?;
    let endpoint_id = PublicKey::from_bytes(&pub_key)?;
    let connection = endpoint.connect(endpoint_id, ALPN).await?;

    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(msg.as_bytes()).await?;
    send.finish()?;

    info!("Send msg to {}", did);
    let _res = recv.read_to_end(MAX_REQUEST_LIMIT).await?;
    connection.close(0u32.into(), "ok".as_bytes());
    info!("Connection closed by sender");
    Ok(())
}
