//! A producer that speaks only the previous mount protocol refuses the
//! handshake of a current consumer. The consumer must recognise that refusal
//! as "another version", the one dial failure that retrying never fixes, and
//! not report it as an unreachable peer.

use std::time::Duration;

use agent_share_mount::{OTHER_VERSION, refused_protocol};
use agent_share_proto::framing::MOUNT_ALPN;
use habilis_network::iroh::endpoint::presets;
use habilis_network::iroh::{Endpoint, RelayMode};

/// The ALPN of the mount protocol before `/2`.
const PREVIOUS_MOUNT_ALPN: &[u8] = b"agent-share/mount/1";

async fn bind(alpns: Vec<Vec<u8>>) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .alpns(alpns)
        .bind()
        .await
        .expect("bind endpoint")
}

#[tokio::test]
async fn a_producer_on_the_previous_mount_protocol_is_named_as_another_version() {
    let producer = bind(vec![PREVIOUS_MOUNT_ALPN.to_vec()]).await;
    let accepting = producer.clone();
    tokio::spawn(async move {
        while let Some(incoming) = accepting.accept().await {
            // The handshake fails inside; there is no connection to serve.
            let _ = incoming.await;
        }
    });
    let consumer = bind(vec![]).await;

    let error = tokio::time::timeout(
        Duration::from_secs(20),
        consumer.connect(producer.addr(), MOUNT_ALPN),
    )
    .await
    .expect("the handshake ends")
    .expect_err("a producer without the current ALPN must refuse");

    assert!(
        refused_protocol(&error),
        "the refusal was not recognised: {error}"
    );
    assert!(OTHER_VERSION.contains("different version of agent-share"));
}
