//! Run with `cargo test -p tiles --test lan_discovery_probe -- --ignored --nocapture`.

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use iroh::{Endpoint, endpoint::presets, endpoint_info::UserData};
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};
use tiles::core::{
    account::get_did_from_public_key,
    network::{lan::process_local_peer_discovery, ticket::EndpointUserData},
};
use tokio::{
    sync::RwLock,
    time::{Duration, Instant, timeout},
};

#[tokio::test]
#[ignore = "requires local UDP multicast"]
async fn compare_subscription_times() -> Result<()> {
    let service = format!("tiles{}", std::process::id());
    let listener = Endpoint::bind(presets::Minimal).await?;
    let lookup = MdnsAddressLookup::builder()
        .service_name(service.clone())
        .advertise(false)
        .build(listener.id())?;
    listener.address_lookup()?.add(lookup.clone());

    // Watch the same lookup as Tiles so we know exactly when it first sees the peer.
    let mut early = lookup.subscribe().await;
    let peers = Arc::new(RwLock::new(HashMap::new()));
    let discovery = process_local_peer_discovery(lookup.subscribe().await, Arc::clone(&peers));
    let worker = tokio::spawn(listener.closed().run_until(discovery));

    let peer = Endpoint::bind(presets::Minimal).await?;
    let did = get_did_from_public_key(peer.id().as_bytes())?;
    let data = EndpointUserData::new(&did, "Test Peer");
    peer.set_user_data_for_address_lookup(Some(UserData::try_from(data.to_string())?));
    let start = Instant::now();
    peer.address_lookup()?.add(
        MdnsAddressLookup::builder()
            .service_name(service)
            .build(peer.id())?,
    );
    let Some(DiscoveryEvent::Discovered { endpoint_info, .. }) =
        timeout(Duration::from_secs(8), early.next())
            .await
            .context("early subscriber timed out waiting for multicast discovery")?
    else {
        anyhow::bail!("expected a discovery event");
    };
    assert_eq!(endpoint_info.endpoint_id, peer.id());
    eprintln!(
        "Early subscriber discovered the peer after {:?}",
        start.elapsed()
    );

    // Subscribe only after the announcement has been cached.
    let mut late = lookup.subscribe().await;
    assert!(
        timeout(Duration::from_secs(3), late.next()).await.is_err(),
        "late subscriber received an event or the stream closed"
    );
    eprintln!("Late subscriber saw no replay within 3 seconds");
    assert_eq!(peers.read().await[&did].nickname, "Test Peer");

    // A changed announcement should still reach the late subscriber.
    let updated = EndpointUserData::new(&did, "Renamed Peer");
    let updated = UserData::try_from(updated.to_string())?;
    peer.set_user_data_for_address_lookup(Some(updated.clone()));
    let Some(DiscoveryEvent::Discovered { endpoint_info, .. }) =
        timeout(Duration::from_secs(8), late.next())
            .await
            .context("late subscriber missed the update")?
    else {
        anyhow::bail!("expected a discovery event for the renamed peer");
    };
    assert_eq!(endpoint_info.endpoint_id, peer.id());
    assert_eq!(endpoint_info.user_data(), Some(&updated));
    eprintln!("Late subscriber received the nickname change");

    listener.close().await;
    timeout(Duration::from_secs(1), worker).await??;
    peer.close().await;
    Ok(())
}
