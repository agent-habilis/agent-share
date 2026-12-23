//! The lookup layer, vendored from agent-habilis/swarm's `src/lookup/mod.rs` —
//! trimmed to building the iroh endpoint and wiring the selected lookups onto
//! it. Each lookup mechanism lives in its own submodule — [`mdns`] (LAN
//! multicast), [`dht`] (mainline DHT), and [`relay`] (the relay-mode mapping).
//! The gossip/beacon machinery (`build_swarm`, `probe_connect`, capability) is not
//! needed by mount.

use std::net::{Ipv4Addr, SocketAddrV4};

use anyhow::{Context, Result};
use habilis_network::iroh::{
    Endpoint, RelayMode, SecretKey,
    endpoint::{PortmapperConfig, presets},
};
use habilis_network::net::direct::SignalAdmission;

pub(crate) use self::relay::pinned_ladder;
use crate::protocol::swarm::{LookupOpts, RelayChoice};

mod dht;
mod mdns;
mod relay;

/// Build an iroh endpoint for a swarm's lookups.
///
/// - `lookups`: which address-lookups (mDNS / DHT) and relay to wire.
///   When any lookup is on, the builder is composed from
///   `presets::Minimal` plus the selected lookups; the relay maps via
///   [`relay::relay_mode`]. An all-off (loopback-only) set wires none of
///   them.
/// - `secret_key`: `Some` pins a deterministic identity; `None` lets iroh
///   generate a fresh random key (the normal participant endpoint).
/// - `bind_port`: loopback-only — `Some(port)` binds `127.0.0.1:port`.
///   `None` binds an ephemeral port. Ignored when lookups are on (N0
///   manages binding).
pub(crate) async fn build_endpoint(
    lookups: &LookupOpts,
    secret_key: Option<SecretKey>,
    bind_port: Option<u16>,
    alpns: Vec<Vec<u8>>,
    webrtc: Option<habilis_network_iroh_webrtc_transport::WebRtcHandle>,
    // When true, strip IP/UDP transports so the endpoint cannot hole-punch
    // or upgrade off a relay path (used by the relay bench).
    clear_ip: bool,
) -> Result<Endpoint> {
    build_endpoint_with_admission(
        lookups, secret_key, bind_port, alpns, webrtc, clear_ip, None,
    )
    .await
}

/// [`build_endpoint`] for an endpoint that joins a mesh.
///
/// The mesh enforces its direct-peer cap on `admission`, and refuses a table
/// that no endpoint reports to. So the table is made before the endpoint and
/// its connection hook is installed here, and the caller hands that same table
/// to the mesh in `InjectedEndpoint`.
pub(crate) async fn build_endpoint_with_admission(
    lookups: &LookupOpts,
    secret_key: Option<SecretKey>,
    bind_port: Option<u16>,
    alpns: Vec<Vec<u8>>,
    webrtc: Option<habilis_network_iroh_webrtc_transport::WebRtcHandle>,
    clear_ip: bool,
    admission: Option<&SignalAdmission>,
) -> Result<Endpoint> {
    // A pinned key alone no longer means "beacon": a producer pins one so the
    // WebRTC transport can advertise the same identity the endpoint binds.
    let is_beacon = secret_key.is_some() && webrtc.is_none();
    let network = lookups.network_label();
    let mut builder = if lookups.is_loopback() {
        debug_assert!(
            !lookups.mdns && !lookups.dht && lookups.relay == RelayChoice::Disabled,
            "loopback-only swarm must resolve to all-off lookups"
        );
        // Loopback-only = strictly loopback, **zero external network calls**.
        // `Minimal` picks the rustls crypto provider without N0's
        // DNS/relay defaults; we then lock down every path that could
        // touch a non-loopback host: `bind_addr` 127.0.0.1,
        // `RelayMode::Disabled` (no relay; no address-lookup is wired
        // for a loopback-only swarm so no DNS/pkarr/mDNS/DHT either), and
        // `PortmapperConfig::Disabled` — the one remaining default-on
        // reach (UPnP/PCP/NAT-PMP to the LAN gateway, on even with the
        // relay off). With relay + portmapper off, iroh's netcheck has
        // no external targets (local-interface report only).
        Endpoint::builder(presets::Minimal)
            .bind_addr(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                bind_port.unwrap_or(0),
            ))
            .context("failed to set bind address")?
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
    } else {
        // `Minimal` (not `presets::N0`): N0-DNS is intentionally not
        // wired (the relay ladder is the fast path; DHT is the
        // operator-free eternal backstop). `Minimal` still sets the
        // rustls crypto provider. The mDNS / DHT address-lookups are
        // wired **after** bind (below) — in iroh 1.0 they live in
        // companion crates and need the bound endpoint's id.
        habilis_network::endpoint_builder(presets::Minimal)
            .relay_mode(relay::relay_mode(&lookups.relay))
    };

    if let Some(secret_key) = secret_key {
        builder = builder.secret_key(secret_key);
    }

    // ALPNs the endpoint accepts inbound connections for. The mount producer
    // passes its `MOUNT_ALPN` so it can `endpoint.accept()` directly.
    if !alpns.is_empty() {
        builder = builder.alpns(alpns);
    }

    // Additive, never a `Preset`: a preset would make WebRTC this endpoint's
    // *only* transport. Right for a browser, wrong for a native peer that
    // should still prefer iroh's own hole-punched paths — WebRTC is the
    // browser's only way in, and a fallback for NATs that defeat
    // hole-punching but not ICE.
    if let Some(handle) = webrtc {
        builder = builder.add_custom_transport(handle.transport());
        // Tier order ip > webrtc > relay. On a native peer iroh's own
        // hole-punched IP path still wins; this only says the relay is a
        // rendezvous rather than a data path.
        builder = builder.path_selector(handle.path_selector());
    }

    if let Some(admission) = admission {
        builder = builder.hooks(admission.connection_hook());
    }

    if clear_ip {
        // Without this, a relay-only dial still upgrades to direct once both
        // peers learn each other's IPs (same machine / LAN). See iroh's
        // `endpoint_two_relay_only_becomes_direct` test.
        builder = builder.clear_ip_transports();
    }

    // Transport config is intentionally left at iroh's defaults: iroh tunes
    // keep-alive / idle (and the per-path multipath settings) for its
    // holepunching, and its own docs warn that adjusting them "may cause
    // suboptimal usage".
    let endpoint = builder.bind().await.context("failed to bind endpoint")?;
    // Post-bind address-lookup wiring: in iroh 1.0 the mDNS / mainline-DHT
    // providers are companion crates built from the bound endpoint's id and
    // added to its lookup services. Loopback-only swarms wire none (asserted
    // above). The relay leg is configured pre-bind via `relay_mode`.
    if lookups.mdns {
        mdns::wire(&endpoint)?;
    }
    if lookups.dht {
        dht::wire(&endpoint)?;
    }
    tracing::info!(
        network,
        mdns = lookups.mdns,
        dht = lookups.dht,
        relay = ?lookups.relay,
        role = if is_beacon { "beacon" } else { "participant" },
        endpoint_id = %endpoint.id(),
        "endpoint bound"
    );
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use habilis_network::ClientIdentity;
    use habilis_network::iroh::RelayUrl;
    use habilis_network_iroh_webrtc_transport::test_override;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::{LookupOpts, RelayChoice, build_endpoint};

    // Binds the `Minimal`-based reachable branch (the default relay
    // ladder, no lookup wired) and the loopback all-off branch. mDNS
    // multicast / mainline-DHT socket setup is environment-dependent, so
    // it is not exercised here.

    #[tokio::test]
    async fn loopback_all_off_binds() {
        let endpoint = build_endpoint(&LookupOpts::loopback(), None, None, Vec::new(), None, false)
            .await
            .expect("loopback endpoint must bind");
        endpoint.close().await;
    }

    #[tokio::test]
    async fn public_default_relay_binds() {
        // No lookup wired: exercises the `Minimal` + pinned-ladder
        // composition. `bind()` is non-blocking wrt the relay, so this
        // is offline-safe even with the relay ladder configured.
        let endpoint = build_endpoint(
            &LookupOpts::public_preset(),
            None,
            None,
            Vec::new(),
            None,
            false,
        )
        .await
        .expect("endpoint with pinned relay ladder must bind");
        endpoint.close().await;
    }

    /// The `User-Agent` of the first request that a relay of ours gets from the
    /// endpoint that `build_endpoint` makes.
    ///
    /// The relay is a bare socket on this machine: the request head is all the
    /// test needs, so it answers nothing. The override makes the loopback relay
    /// one of ours, as hn's own tests do.
    async fn user_agent_of_the_first_relay_request() -> Option<String> {
        let identity = ClientIdentity::new("agent-share", "9.9.9").expect("a valid identity");
        let _set = test_override::set(Some(identity));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the relay");
        let url: RelayUrl = format!("http://{}/", listener.local_addr().expect("relay address"))
            .parse()
            .expect("the relay URL parses");
        let lookups = LookupOpts {
            mdns: false,
            dht: false,
            relay: RelayChoice::Custom(vec![url]),
        };
        let endpoint = build_endpoint(&lookups, None, None, Vec::new(), None, false)
            .await
            .expect("the endpoint binds");
        // The relay probe (`GET /ping`) comes first and carries no identity;
        // the request that opens the relay session is the `WebSocket` upgrade.
        let upgrade = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accept a dial");
                let head = request_head(&mut stream).await;
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    return head;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                    .await;
            }
        })
        .await
        .expect("the endpoint opens a relay session within 15 s");
        endpoint.close().await;
        upgrade.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("user-agent")
                .then(|| value.trim().to_owned())
        })
    }

    /// Read one request head, up to the blank line, from `stream`.
    async fn request_head(stream: &mut tokio::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut chunk).await.unwrap_or(0);
            if read == 0 {
                break;
            }
            head.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8_lossy(&head).into_owned()
    }

    /// An endpoint that reaches a relay of ours says who it is. A plain
    /// `Endpoint::builder` here sends no `User-Agent`, which is what habilis-network
    /// 0.9.3 changed: the identity comes from its builder, not from iroh.
    #[tokio::test]
    async fn the_relay_endpoint_sends_the_client_identity() {
        assert_eq!(
            user_agent_of_the_first_relay_request().await.as_deref(),
            Some("agent-share/9.9.9")
        );
    }
}
