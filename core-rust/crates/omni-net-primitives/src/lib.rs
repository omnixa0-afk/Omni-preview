// omni-net-primitives — shared, identity-agnostic networking primitives.
//
// Extracted 2026-05-28 (Strategy B из
// docs/bugs/mesh-vs-existing-duplication-audit.md) чтобы omni-transport
// и omni-network reuse'или один QUIC + multicast stack без дублирования.
//
// Содержит ТОЛЬКО transport-level plumbing — никаких app semantics
// (instance_id handshake, NodeAddress challenge, announce, routing).
// Те layer'ы строятся поверх в omni-transport и omni-network
// соответственно.

pub mod adapters;
pub mod bdp_cap;
pub mod cpu_time;
pub mod delay_cap;
pub mod egress_pin;
#[cfg(test)]
mod policer_bulk_tests;
#[cfg(test)]
mod quiet_then_burst_tests;
#[cfg(any(test, feature = "test-hooks"))]
pub mod impaired_udp;
pub mod multicast;
pub mod public_ip;
pub mod quic;
pub mod stun;
pub mod tcp_punch;
pub mod trace;

pub use multicast::{MulticastSocket, MulticastSocketConfig};
pub use public_ip::is_public_ip;
pub use trace::{trace_enabled, trace_line};

/// The peer stopped reading this bulk stream. The connection may still carry other streams.
#[derive(Debug, thiserror::Error)]
#[error("bulk stream stopped by peer")]
pub struct BulkReceiverStopped;

pub fn bulk_receiver_stopped(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|cause| {
        cause.is::<BulkReceiverStopped>()
            || matches!(cause.downcast_ref::<quinn::WriteError>(), Some(quinn::WriteError::Stopped(_)))
    })
}
pub use quic::{
    bind_quic_udp_socket, omni_client_config, omni_client_config_for, omni_server_config,
    omni_server_config_for, omni_transport_config, omni_transport_config_for, TransportKind,
    TCP_LISTENER_QUEUE_BUDGET, UDP_QUEUE_BUDGET,
    OmniServerCertVerifier, QuicPrimitiveError, QUIC_DATAGRAM_RECEIVE_BUFFER_BYTES,
    QUIC_KEEP_ALIVE_INTERVAL, QUIC_MAX_BIDI_STREAMS, QUIC_MAX_IDLE_TIMEOUT, QUIC_MAX_UNI_STREAMS,
};

/// Whether an IPv6 address is NATIVE globally-routable unicast (directly internet-reachable, no NAT).
/// Global unicast `2000::/3`, excluding documentation `2001:db8::/32` and the v6-over-v4 tunnels Teredo
/// (`2001:0::/32`) and 6to4 (`2002::/16`) — globally-routable on paper but ride flaky v4 relays, not the
/// directly-dialable native endpoint to advertise. See docs/decisions/mesh-network-binding.md.
pub fn is_global_ipv6(ip: std::net::Ipv6Addr) -> bool {
    let s = ip.segments();
    (s[0] & 0xe000) == 0x2000
        && !(s[0] == 0x2001 && s[1] == 0x0db8)
        && !(s[0] == 0x2001 && s[1] == 0x0000)
        && s[0] != 0x2002
}
