// omni-mesh-runtime — synchronous facade over the async omni-network mesh.
//
// omni-network is tokio/async; omni-app (and the FFI it backs) are synchronous.
// This crate owns a tokio runtime + a `Network`, runs the background loops
// (announce, accept, per-link inbound pumps), and exposes a small *blocking*
// API so omni-app can drive the mesh the same way it drives omni-transport —
// without tokio leaking into the otherwise-sync orchestration layer.
//
// Decision + seam: docs/decisions/mesh-transport-integration-seam.md.
// What the mesh itself does: docs/architecture/networking-overlay.md.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use omni_network::{
    DurableDataFrame, Interface, Link, MulticastConfig, MulticastInterface, Network,
    QuicOverUdpInterface, TcpHopInterface,
};
use parking_lot::Mutex;
use thiserror::Error;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

mod adapter_choice;
pub use adapter_choice::{AdapterChoice, AdapterStatus};
pub use omni_net_primitives::adapters::{list_network_adapters, NetworkAdapter};
mod dial;
pub use dial::{DirectDialRace, DirectDialTargets};
#[cfg(any(test, feature = "test-hooks"))]
pub use dial::UdpUpgradeEvent;

/// Re-export so omni-app maps contacts ↔ addresses without depending on
/// omni-network directly.
pub use omni_network::NodeAddress as MeshNodeAddress;
pub use omni_network::path_liveness::set_idle_sampling;
/// Where media packets fall out of order (`media/order` trace), see `omni_network::media_order`.
pub use omni_network::media_order;
/// The largest data frame a mesh link carries; a bigger one is dropped by the receiver.
pub use omni_network::MAX_DATA_PAYLOAD as MESH_DATA_FRAME_MAX_BYTES;
pub use omni_network::{is_local_dial_address, pack_ipv4_peers, DhtProxyOp as MeshDhtProxyOp};
/// Re-export the public connectivity-state types so omni-app builds the honest
/// connection-state DTO without depending on omni-network directly.
pub use omni_network::{
    BulkStream, FriendExitAdmission, NatFacts as MeshNatFacts, NatMapping as MeshNatMapping, PunchNat as MeshPunchNat, InterfaceKind as MeshInterfaceKind, LinkQuality as MeshLinkQuality,
    PeerLinkFacts as MeshPeerLinkFacts, ReachabilityState as MeshReachabilityState,
};

/// Called for each inbound media datagram, tagged with the verified peer it
/// came from. omni-app maps the peer → dialog_key and pushes into its
/// existing realtime-media queue.
pub type MeshMediaCallback = Arc<dyn Fn(MeshNodeAddress, Vec<u8>) + Send + Sync>;

/// Called for each inbound reliable frame (chat / call-control wire-envelope),
/// tagged with the verified peer. omni-app decodes it + reconstructs a
/// ReceivedChatContext and dispatches it like a legacy transport event.
pub type MeshWireCallback = Arc<dyn Fn(MeshNodeAddress, Vec<u8>) + Send + Sync>;

/// What the app made of a durable frame addressed to us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshDurableOutcome {
    /// Handled — taken in, or rejected for good (a frame that will never open). It is marked
    /// handled: our high-water covers it and holders may drop their copy.
    Handled,
    /// It failed on something that passes (storage busy, no route or session yet): offer it to the
    /// app again later, and keep it unhandled meanwhile so no holder drops it.
    Retry,
    /// It may open later, but nothing says when (a group message of an epoch we are far from): offered
    /// again through the pauses, then left unhandled for this run — a holder offers it after a restart.
    /// Held for as long as the network holds it, such frames took every place the app has for frames
    /// on their way (`DurableInFlight`), and new ones were not taken in (blind audit 2026-11-13, pass 21).
    RetryAWhile,
}

/// What waits for the app's single wire thread, at most: it drains frames one by one while the
/// network takes them in at link speed. Unbounded, a peer sending faster than the app could handle
/// filled the memory (blind audit 2026-11-10).
const ON_WIRE_QUEUE_BYTES_MAX: usize = 64 * 1024 * 1024;
const ON_WIRE_QUEUE_FRAMES_MAX: usize = 16 * 1024;

type OnWireItem = (MeshNodeAddress, Vec<u8>, Option<MeshDurableDone>);

/// The queue to the app's wire thread, with what is in it counted against
/// [`ON_WIRE_QUEUE_BYTES_MAX`] / [`ON_WIRE_QUEUE_FRAMES_MAX`].
#[derive(Clone)]
struct OnWireQueue {
    tx: Arc<std::sync::Mutex<std::sync::mpsc::Sender<OnWireItem>>>,
    counts: OnWireCounts,
}

/// What is in the queue: bytes and frames. The wire thread holds only these.
#[derive(Clone, Default)]
struct OnWireCounts {
    bytes: Arc<std::sync::atomic::AtomicUsize>,
    frames: Arc<std::sync::atomic::AtomicUsize>,
}

impl OnWireCounts {
    /// One frame of `size` bytes left the queue.
    fn taken(&self, size: usize) {
        use std::sync::atomic::Ordering;
        self.frames.fetch_sub(1, Ordering::SeqCst);
        self.bytes.fetch_sub(size, Ordering::SeqCst);
    }
}

impl OnWireQueue {
    fn new() -> (Self, std::sync::mpsc::Receiver<OnWireItem>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let queue = OnWireQueue { tx: Arc::new(std::sync::Mutex::new(tx)), counts: OnWireCounts::default() };
        (queue, rx)
    }

    fn counts(&self) -> OnWireCounts {
        self.counts.clone()
    }

    /// Queue it, or hand it back when the queue is full (or the wire thread is gone).
    fn push(&self, item: OnWireItem) -> Result<(), OnWireItem> {
        use std::sync::atomic::Ordering;
        let size = item.1.len();
        let frames = self.counts.frames.fetch_add(1, Ordering::SeqCst);
        let bytes = self.counts.bytes.fetch_add(size, Ordering::SeqCst);
        if frames >= ON_WIRE_QUEUE_FRAMES_MAX || bytes + size > ON_WIRE_QUEUE_BYTES_MAX {
            self.counts.taken(size);
            return Err(item);
        }
        let sent = match self.tx.lock() {
            Ok(tx) => tx.send(item).map_err(|error| error.0),
            Err(_) => Err(item),
        };
        if sent.is_err() {
            self.counts.taken(size);
        }
        sent
    }
}

/// Answer for one durable frame, called once the app has finished with it. Dropped unanswered (the
/// app is shutting down), it leaves the frame unhandled: a holder offers it again after a restart.
pub type MeshDurableDone = Box<dyn FnOnce(MeshDurableOutcome) + Send>;

/// Called for each durable (store-and-forward) frame addressed to us; like [`MeshWireCallback`],
/// plus the answer. `None` in [`MeshCallbacks`]: `on_wire` handles durable frames too, and a frame
/// counts as handled when it returns.
pub type MeshDurableWireCallback = Arc<dyn Fn(MeshNodeAddress, Vec<u8>, MeshDurableDone) + Send + Sync>;

/// Pauses before each new offer of a durable frame the app answered `Retry`; past the last one the
/// frame is offered at that pause for as long as the network holds it ([`durable_retry_delay`]).
const DURABLE_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// How long until a durable frame answered `Retry` for the `attempts`-th time is offered again;
/// `None` — it is given up. Given up after the last pause, a frame the app could not take for eight
/// minutes (no session to read it with yet) never reached it in this run: the network's marks said
/// we had it, so no holder offered it again (blind audit 2026-11-11, M4). A frame the network no
/// longer holds — gone by its TTL or a quota — is given up; the frames waiting are bounded by what
/// the store holds and by `DurableInFlight`.
fn durable_retry_delay(attempts: usize, still_held: bool) -> Option<Duration> {
    match DURABLE_RETRY_DELAYS.get(attempts) {
        Some(delay) => Some(*delay),
        None if still_held => DURABLE_RETRY_DELAYS.last().copied(),
        None => None,
    }
}

/// Builds the app-level hello blob (a serialized `SessionHelloV1`) to send as
/// the first reliable frame when a Link comes up, given the verified peer. The
/// facade stays identity-agnostic — it only ships the bytes omni-app produces.
/// The flag: we brought this link up (a dial of ours), not the peer. Empty — no
/// hello to this peer on link-up.
pub type MeshHelloMaker = Arc<dyn Fn(MeshNodeAddress, bool) -> Vec<u8> + Send + Sync>;

/// Called when a peer becomes fully unreachable (its last mesh path was pruned), so
/// the app can tear down stale session state (a stale verified-connection would
/// otherwise make the next message try a dead link instead of going durable).
pub type MeshPeerDownCallback = Arc<dyn Fn(MeshNodeAddress) + Send + Sync>;

/// A DHT-proxy request a peer asked us to run on our local DHT (R7 Phase 2 mode b). The app gates
/// (opt-in) + runs the BEP44 op on its `omni-dht-helper` and returns the result. The facade fills the
/// routing (`from`/`req_id`) and ships the response. See docs/decisions/dht-over-peer.md.
#[derive(Debug, Clone)]
pub struct MeshDhtProxyRequest {
    /// The requester (the response is routed back to it).
    pub from: MeshNodeAddress,
    /// Correlator echoed in the response.
    pub req_id: u64,
    /// BEP44 put (`value` is the sealed beacon) / get, or BEP 5 `get_peers` (the info-hash in the
    /// first 20 bytes of `key`).
    pub op: omni_network::DhtProxyOp,
    /// The per-bucket `dht_key` seed (the helper derives the keypair).
    pub key: [u8; 32],
    /// The BEP44 slot salt.
    pub salt: Vec<u8>,
    /// The sealed beacon to publish for a put (empty for a get).
    pub value: Vec<u8>,
}

/// The app's answer to a [`MeshDhtProxyRequest`]: whether the op succeeded + the get result.
#[derive(Debug, Clone, Default)]
pub struct MeshDhtProxyResult {
    pub ok: bool,
    /// The get result (empty for a put / an empty slot).
    pub value: Vec<u8>,
}

/// Called when a peer asks US to run a DHT op on its behalf (DHT-as-a-service over the mesh). The app
/// serves it (opt-in gate → local `omni-dht-helper` IPC) and returns the result; the facade routes the
/// response back. Runs on a blocking worker (the IPC blocks), never the async pump. `None` = we do not
/// act as a DHT proxy (a plain client). See docs/decisions/dht-over-peer.md.
pub type MeshDhtProxyCallback = Arc<dyn Fn(MeshDhtProxyRequest) -> MeshDhtProxyResult + Send + Sync>;

/// Called when a DIRECT neighbour asks us for the in-segment DHT bootstrap addresses we know (step B).
/// The app returns its configured bootstrap candidates (gated on DHT-rendezvous-enabled); the facade
/// ships them back on the link. `None` = we don't share (default off). The answer is independent of who
/// asks — the gate is "am I sharing", not "who". See docs/decisions/dht-bootstrap-mesh-propagation.md.
pub type MeshDhtBootstrapCallback = Arc<dyn Fn() -> Vec<std::net::SocketAddr> + Send + Sync>;

/// Inbound callbacks for the two planes multiplexed on one verified mesh Link
/// (one QUIC session per peer): reliable wire frames + unreliable media, plus
/// an optional app-handshake hello sent on link-up.
///
/// `on_wire` / `make_hello` are optional: while the omni-app session handshake
/// (which reconstructs a `ReceivedChatContext` from the exchanged hellos) is
/// not yet wired, callers pass `None` — the reliable-plane pump isn't spawned
/// and no hello is sent (no silent drop). Outbound `send_wire` is always
/// available.
#[derive(Clone)]
pub struct MeshCallbacks {
    pub on_wire: Option<MeshWireCallback>,
    /// Optional: durable frames addressed to us, with an answer (see [`MeshDurableWireCallback`]).
    /// Used only together with `on_wire`.
    pub on_durable_wire: Option<MeshDurableWireCallback>,
    pub on_media: MeshMediaCallback,
    pub make_hello: Option<MeshHelloMaker>,
    /// Optional: fired when a peer's last mesh path drops (proactive teardown).
    pub on_peer_down: Option<MeshPeerDownCallback>,
    /// Optional: fired when a peer asks us to run a DHT op on its behalf (DHT-over-peer, mode b).
    /// `None` = not a DHT proxy. See docs/decisions/dht-over-peer.md.
    pub on_dht_proxy_request: Option<MeshDhtProxyCallback>,
    /// Optional: fired when a direct neighbour asks for our DHT bootstrap seeds (step B). `None` = we
    /// don't share. See docs/decisions/dht-bootstrap-mesh-propagation.md.
    pub on_dht_bootstrap_request: Option<MeshDhtBootstrapCallback>,
    #[cfg(test)]
    after_inbound: Option<InboundObserver>,
}

/// Default cadence for re-broadcasting our announce so peers' soft-state
/// entries don't expire. Shorter than the 5-min announce TTL.
pub const DEFAULT_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(20);

/// Metadata hygiene — idle-loop jitter (network audit 2026-07-12, finding 2). The maintenance loops
/// below (announce, reconcile, UPnP refresh, AutoNAT) all slept EXACTLY `announce_interval`, so an
/// on-path observer saw a metronome: a packet burst every 20.000 s, clock-aligned and identical on
/// every node. That regular beat is a fingerprint on its own — it survives encryption, and it says
/// "Omni" without reading a byte. Each sleep is now drawn from `[interval, interval + 25%]`, and
/// **re-drawn every cycle** — a fixed per-node offset would only move the metronome, not remove it.
///
/// Upper bound stays far inside the 5-min announce TTL (20 s → ≤25 s), so soft state never expires
/// between beats. Mirrors `app_mesh.rs::jittered_rendezvous_sweep_interval_secs` (R7 publish jitter).
const IDLE_LOOP_JITTER_PERCENT: u32 = 25;

/// One jittered maintenance interval: `base + rand(0..=base*25%)`. `OsRng` is not doing anything
/// security-sensitive here (this is timing hygiene, not a secret) — it just needs to be
/// unpredictable enough that the gaps don't form a pattern of their own.
fn jittered(base: Duration) -> Duration {
    use rand_core::{OsRng, RngCore};
    let span_ms = (base.as_millis() as u64).saturating_mul(u64::from(IDLE_LOOP_JITTER_PERCENT)) / 100;
    if span_ms == 0 {
        return base;
    }
    base + Duration::from_millis(OsRng.next_u64() % (span_ms + 1))
}

/// How many linked peers to ask for DHT bootstrap seeds per attempt (step B). We only need one working
/// seed to join the swarm, so keep the fan-out small. See docs/decisions/dht-bootstrap-mesh-propagation.md.
pub const DHT_BOOT_SEED_PEER_FANOUT: usize = 3;

/// How many announce intervals to skip between re-confirmations of a TCP listener that is ALREADY
/// confirmed on the SAME candidate.
///
/// The AutoNAT loop asked for a TCP listener confirmation every interval regardless of what it already knew,
/// which on a live mobile link meant a verifier TCP-connecting to our TCP listener roughly every 25 s
/// forever, plus the radio wake that goes with it, to re-learn an unchanged answer. Byte-wise this is
/// pennies; the objection is that it is repeated work with a known result, and on a phone every
/// avoidable wake is battery (docs/bugs/uplink-goodput-retransmit.md §P3).
///
/// Not skipped forever, because a UPnP lease can lapse and a NAT can remap: at eight intervals the
/// re-check still lands every few minutes, far inside the hour-long UPnP lease. Never skipped while
/// the answer is still UNKNOWN — that first confirmation gates advertising the TCP listener at all, and its
/// latency was already worth an explicit fix once.
const TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS: u32 = 8;

/// One cycle of the TCP listener re-confirmation budget: given whether the TCP listener is already confirmed on the
/// current candidate and how many cycles are still to be skipped, say whether to probe now and what
/// the budget becomes. Split out of the AutoNAT loop so the policy can be tested without a network.
fn next_tcp_listener_reconfirm_step(already_confirmed: bool, skips_left: u32) -> (bool, u32) {
    if already_confirmed && skips_left > 0 {
        return (false, skips_left - 1);
    }
    // Confirmed → earn a fresh skip budget. Unknown → no budget at all: an unconfirmed TCP listener is
    // probed every cycle until it answers, because nothing can be advertised until it does.
    let next = if already_confirmed {
        TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS
    } else {
        0
    };
    (true, next)
}

#[derive(Debug, Error)]
pub enum MeshRuntimeError {
    #[error("failed to build tokio runtime: {0}")]
    Runtime(String),
    #[error("failed to bind QUIC interface: {0}")]
    QuicBind(String),
    #[error("dial failed: {0}")]
    Dial(String),
    #[error("no active mesh link to peer")]
    NoLink,
    #[error("send failed: {0}")]
    Send(String),
    #[error("invalid Ed25519 public key: {0}")]
    InvalidPubkey(String),
}

/// The transport of our own hops (see `MeshConfig::transport_policy`).
pub use omni_network::{TcpListenerStatus, TransportPreference};
pub use omni_network::network::TcpListenerHints as MeshTcpListenerHints;

/// Configuration for starting the mesh.
pub struct MeshConfig {
    /// Account Ed25519 authority signing key (the mesh identity). NodeAddress
    /// derives from its public half.
    pub signing_key_bytes: [u8; 32],
    /// Where the QUIC interface binds. Use `127.0.0.1:0` for same-host tests;
    /// a LAN address for cross-host (address selection is a later refinement).
    pub quic_bind: SocketAddr,
    /// IP_MULTICAST_LOOP — true so two instances on one host see each other.
    pub multicast_loopback: bool,
    /// Local interface (by IPv4) to send/join multicast on. `UNSPECIFIED` = the OS
    /// default route, which is fine on a single-homed host but ambiguous on a
    /// multi-homed one (e.g. a box with a Docker/Hyper-V virtual adapter) — set it
    /// to the real LAN IP for cross-host discovery there.
    pub multicast_iface: Ipv4Addr,
    /// Concrete IPv4 to ADVERTISE in announces, decoupled from `quic_bind` — so a node can
    /// bind dual-stack `[::]` (listening on v4 + v6) yet still announce a dialable LAN v4 and
    /// drive UPnP off it. `None` → advertise the bound `quic_addr` as-is (same-host/loopback).
    /// The live bound port is filled in after bind.
    pub advertise_ipv4: Option<Ipv4Addr>,
    /// Concrete NATIVE global IPv6 to ADVERTISE alongside v4 when bound dual-stack (`None`
    /// on an IPv4-only host). Lets a dual-stack peer dial us directly with no NAT — the
    /// cheapest cross-network reachability path. See docs/decisions/mesh-network-binding.md.
    pub advertise_ipv6: Option<Ipv6Addr>,
    /// How often to re-broadcast our announce.
    pub announce_interval: Duration,
    /// The transport of our own hops — which transport(s) `start()` binds and how they are used
    /// (`select_transports`, `omni_network::TransportPreference`). See docs/decisions/connection-quality-ladder.md.
    pub transport_policy: omni_types::TransportPolicy,
    /// The relay's TCP listener address (the rung-0 anchor target), from the `network_nodes`
    /// registry — dialed over the `Tcp` hop in `Tcp` and `Auto`; `None` → no relay TCP anchor.
    pub relay_tcp_endpoint: Option<SocketAddr>,
    /// A relay SERVER's own TCP listener (its TCP listener), set programmatically. `None` → the
    /// `OMNI_TCP_LISTEN` environment variable supplies it. A relay serves this address with its TCP
    /// hop as its TCP listener and announces its bound port; a bind failure leaves it with no TCP listener, exactly
    /// like a normal node whose TCP listener bind fails.
    pub relay_tcp_listen: Option<SocketAddr>,
    /// Discover external listener addresses using port mapping and TCP hole-punch discovery.
    /// Disable for isolated runtimes that only use local endpoints.
    pub discover_nat_endpoints: bool,
    /// Opt in as a DHT proxy (DHT-as-a-service over the mesh, R7 Phase 2 mode b): advertise the
    /// `ANNOUNCE_CAP_DHT_PROXY` role so peers may delegate `dht_get/put_over_peer` to us, and serve
    /// those requests on our local `omni-dht-helper`. Default false (a plain client). The app sets it
    /// from the DHT-proxy opt-in. See docs/decisions/dht-over-peer.md.
    pub dht_proxy: bool,
    /// Opt in as a **friend-proxy** (Axis 2): advertise `ANNOUNCE_CAP_FRIEND_RELAY` so friends can
    /// discover us as a willing carrier. *Whom* we actually carry is gated by per-friend consent
    /// (`consent_to_relay_for`), NOT this flag. Default false. See docs/decisions/friend-proxy-by-consent.md.
    pub friend_relay: bool,
    /// Opt in as a **friend-exit** (Axis 2, Phase D): advertise `ANNOUNCE_CAP_FRIEND_EXIT` so a friend
    /// can see that we let friends' couriers out through our connection. *Whom* is gated by the
    /// per-friend exit consent ([`MeshRuntime::set_exit_consents`]), NOT this flag. Default false.
    /// See docs/decisions/friend-proxy-by-consent.md (Phase D2).
    pub friend_exit: bool,
    /// The server name sent on outgoing dials (QUIC ClientHello + the TCP hop's TLS). Safe to change
    /// unilaterally (the far end ignores the name). Standard = the built-in placeholder.
    /// See docs/decisions/tls-server-name.md.
    pub tls_server_name: omni_types::TlsServerName,
    /// Fixed port for the direct-TCP listener (the `TcpHopInterface` listener), so a user WITH
    /// router access can port-forward a KNOWN port and get a rock-solid relay-less inbound path —
    /// the ephemeral UPnP port (`None`) proved unreliable live (mobile peer's `tcp/reconnect-fail`
    /// to a phantom-forwarded map). `None` = ephemeral bind (rely on UPnP). `Some(p)` = bind that
    /// port; falls back to ephemeral if the port is already taken (e.g. a second same-host instance).
    /// See tcp-direct-peer-fallback.md.
    pub tcp_listen_port: Option<u16>,
    /// The QUIC port to try FIRST when `quic_bind` asks for any port (`:0`) — the app passes the
    /// port of the previous run. A peer that remembered our address (its peer book, a beacon still
    /// on a courier) then reaches us after a restart with no rendezvous at all; with a random port
    /// every restart killed every address anyone knew, and reconnecting waited for the free couriers
    /// (live 2026-10-03: 25–331 s for the PC, docs/bugs/reconnect-hangs-on-public-couriers.md).
    /// Taken (a second instance, another app) → falls back to `quic_bind` as given. Ignored when
    /// `quic_bind` names a port of its own.
    pub preferred_quic_port: Option<u16>,
    /// The direct-TCP listener port of the previous run, tried first when no FIXED TCP listener port is set
    /// (`tcp_listen_port`) — the same reason as `preferred_quic_port`: a peer that remembered our
    /// TCP listener from a beacon can still reach it after a restart, and UPnP asks the
    /// router for external = internal, so the mapping stays the same too. Taken → any port.
    pub preferred_tcp_listen_port: Option<u16>,
    /// Direct TCP listener hints retained for the lifetime of the active profile.
    pub tcp_listener_hints: MeshTcpListenerHints,
    /// The bulk services this mesh serves, registered before the interfaces start accepting streams
    /// (see [`BulkServiceRegistration`] and docs/decisions/bulk-services.md).
    pub bulk_services: Vec<BulkServiceRegistration>,
    /// Test-only: allow publishing the bound loopback as the local endpoint (same-host integration
    /// tests). Product nodes leave this false so a loopback-bound mesh (offline start /
    /// `OMNI_MESH_QUIC_BIND`) publishes NO local endpoint.
    pub local_loopback_for_test: bool,
    /// Which network adapter the mesh uses («Сетевой адаптер»): `Fixed` keeps the start-time
    /// addresses (tests, an explicit bind), `Auto` follows the route, `Adapter` pins one adapter.
    /// See [`AdapterChoice`] and docs/bugs/quic-stays-bound-to-the-old-interface.md.
    pub adapter_choice: AdapterChoice,
}

/// Whether the mesh may ask the router for port mappings (UPnP-IGD / NAT-PMP, both transports).
/// `OMNI_PORTMAP=off` turns it off — a diagnostic switch that lets a two-machine stand model the
/// common case of two NATs WITHOUT a forwarded port (the case a relay exists for) on routers that
/// do speak UPnP. Default: on.
fn portmap_enabled() -> bool {
    std::env::var("OMNI_PORTMAP").map(|v| v.trim() != "off").unwrap_or(true)
}

impl MeshConfig {
    /// Same-host defaults: loopback QUIC + multicast loopback on, suitable for
    /// the two-instance audio acceptance test on one machine. For real cross-host
    /// the caller overrides `quic_bind` (to a LAN address, so the announced QUIC
    /// address is dialable) and optionally `multicast_iface`.
    pub fn same_host(signing_key_bytes: [u8; 32]) -> Self {
        Self {
            signing_key_bytes,
            quic_bind: "127.0.0.1:0".parse().expect("valid loopback addr"),
            multicast_loopback: true,
            // The default route's adapter, not the OS's pick: left UNSPECIFIED, Windows joins the
            // group on the 224.0.0.0/4 route with the lowest metric — a VPN adapter (Radmin, metric 1)
            // that refuses the join (10065), and the mesh started without LAN multicast. Nor
            // 127.0.0.1: Windows loops multicast back only through a real adapter (2026-10-27; the
            // same finding as omni-network's `test_iface`, 2026-10-16). No network — loopback.
            multicast_iface: detect_primary_lan_ipv4().unwrap_or(Ipv4Addr::LOCALHOST),
            advertise_ipv4: None,
            advertise_ipv6: None,
            announce_interval: DEFAULT_ANNOUNCE_INTERVAL,
            transport_policy: omni_types::TransportPolicy::Auto,
            relay_tcp_endpoint: None,
            relay_tcp_listen: None,
            discover_nat_endpoints: true,
            dht_proxy: false,
            friend_relay: false,
            friend_exit: false,
            tls_server_name: omni_types::TlsServerName::default(),
            tcp_listen_port: None,
            preferred_quic_port: None,
            preferred_tcp_listen_port: None,
            adapter_choice: AdapterChoice::Fixed,
            tcp_listener_hints: MeshTcpListenerHints::default(),
            bulk_services: Vec::new(),
            local_loopback_for_test: false,
        }
    }
}

fn transport_preference_of(policy: omni_types::TransportPolicy) -> TransportPreference {
    match policy {
        omni_types::TransportPolicy::Auto => TransportPreference::Auto,
        omni_types::TransportPolicy::Tcp => TransportPreference::Tcp,
        omni_types::TransportPolicy::Quic => TransportPreference::Quic,
    }
}

/// Map the persisted server-name choice to the network-layer policy (decoupled types).
fn server_name_policy_of(name: &omni_types::TlsServerName) -> omni_network::ServerNamePolicy {
    match name {
        omni_types::TlsServerName::Standard => omni_network::ServerNamePolicy::Standard,
        omni_types::TlsServerName::Custom(host) => omni_network::ServerNamePolicy::Custom(host.clone()),
        omni_types::TlsServerName::Random => omni_network::ServerNamePolicy::Random,
    }
}

/// Bind the single UDP QUIC transport `start()` runs on. The TCP hop is a separate interface
/// ([`TcpHopInterface`]) created unconditionally after this, so the policy only decides which hops we
/// PREFER — the transport set itself is the same for `Auto`, `Tcp` and `Quic`. A relay server is our own
/// infra, so it presents the standard server name on its outgoing dials. Extracted as a free fn so it
/// is unit-testable. See docs/decisions/connection-quality-ladder.md.
fn select_transports(
    quic_bind: SocketAddr,
    is_relay_server: bool,
    server_name: omni_network::ServerNamePolicy,
    signing: &SigningKey,
) -> std::io::Result<Vec<Arc<QuicOverUdpInterface>>> {
    let udp = if is_relay_server {
        QuicOverUdpInterface::bind_udp(quic_bind, signing)?
    } else {
        QuicOverUdpInterface::bind_udp_with_server_name(quic_bind, server_name, signing)?
    };
    Ok(vec![udp])
}

type LinkMap = Arc<Mutex<HashMap<MeshNodeAddress, Arc<Link>>>>;

// --- tunnels inside a link (friend-exit stage 2, docs/architecture/friend-exit-proxy.md) ---------
//
// A tunnel's packets share the link with the app's frames and media: each starts with
// [`TUNNEL_MAGIC`] and the session id, and the runtime hands them to that session's queue before the
// app sees anything. A packet of a session that is not open here is dropped: an unknown id creates no
// task and no state. The magic is no RTP v2 first byte (0x80–0xBF), no ASCII and no UTF-8 lead byte,
// so it is not the start of anything the app sends.

/// The first bytes of a tunnel packet on a link.
pub const TUNNEL_MAGIC: [u8; 4] = [0xF5, b'O', b'T', b'N'];
/// A tunnel session's id on one link (random, chosen by the two ends over their secure session).
pub type TunnelSessionId = [u8; 8];
const TUNNEL_PREFIX_LEN: usize = TUNNEL_MAGIC.len() + 8;
pub use omni_network::link_tunnel::{quinn as tunnel_quinn, tunnel_endpoint, LinkTunnelSocket, TunnelCounters, TunnelIdentity, TUNNEL_MAX_BIDI_STREAMS, TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME};

type TunnelRoutes = Arc<Mutex<HashMap<(MeshNodeAddress, TunnelSessionId), tokio::sync::mpsc::Sender<Vec<u8>>>>>;

/// `bytes` is a tunnel packet: hand it to its session (if open here) and say so — it never reaches
/// the app either way. Past the session's queue the packet is dropped, as on a full link.
fn divert_tunnel_packet(routes: &TunnelRoutes, peer: MeshNodeAddress, bytes: &[u8]) -> bool {
    if bytes.len() < TUNNEL_PREFIX_LEN || bytes[..TUNNEL_MAGIC.len()] != TUNNEL_MAGIC {
        return false;
    }
    let mut session = [0_u8; 8];
    session.copy_from_slice(&bytes[TUNNEL_MAGIC.len()..TUNNEL_PREFIX_LEN]);
    if let Some(queue) = routes.lock().get(&(peer, session)) {
        let _ = queue.try_send(bytes[TUNNEL_PREFIX_LEN..].to_vec());
    }
    true
}

#[cfg(test)]
use omni_network::link_tunnel::TunnelPlane;
#[cfg(test)]
type InboundObserver = Arc<dyn Fn(TunnelPlane, MeshNodeAddress, &[u8]) + Send + Sync>;

fn with_tunnel_diversion(
    routes: &TunnelRoutes,
    app_callback: MeshWireCallback,
    #[cfg(test)] plane: TunnelPlane,
    #[cfg(test)] after_inbound: Option<InboundObserver>,
) -> MeshWireCallback {
    let routes = Arc::clone(routes);
    Arc::new(move |peer, bytes| {
        #[cfg(test)]
        let observed = after_inbound.as_ref().map(|_| bytes.clone());
        if !divert_tunnel_packet(&routes, peer, &bytes) {
            app_callback(peer, bytes);
        }
        #[cfg(test)]
        if let (Some(observer), Some(bytes)) = (&after_inbound, observed) {
            observer(plane, peer, &bytes);
        }
    })
}

/// Puts the adapter choice's current state on the mesh's sockets.
struct AdapterApply {
    addresses: Arc<adapter_choice::AddressSource>,
    udp: Arc<QuicOverUdpInterface>,
    tcp_hop: Option<Arc<TcpHopInterface>>,
    tcp_punch: Arc<tcp_punch::TcpPunchState>,
    /// LAN multicast, when it came up: it follows the LAN address.
    multicast: Option<Arc<MulticastInterface>>,
    /// What is on the sockets now. One lock around read-and-apply: the refresh loop and a choice
    /// change never put their states on in the wrong order.
    applied: Mutex<Applied>,
}

#[derive(Default)]
struct Applied {
    /// The pin on the holders (`None`: nothing applied yet).
    pin: Option<omni_net_primitives::egress_pin::PinState>,
    /// The QUIC socket's own option failed: retried on every read until it takes.
    socket_retry: bool,
    status: Option<AdapterStatus>,
    /// The LAN address multicast failed to move to (logged once, retried every read).
    multicast_failed_on: Option<Ipv4Addr>,
}

impl AdapterApply {
    /// Re-read the system and put any change on the sockets.
    fn refresh(&self) {
        let mut applied = self.applied.lock();
        let now = self.addresses.refresh(false);
        self.put(&mut applied, &now);
    }

    /// A new choice: resolved and put on at once.
    fn choose(&self, choice: AdapterChoice) {
        let mut applied = self.applied.lock();
        self.addresses.set_choice(choice);
        let now = self.addresses.current();
        self.put(&mut applied, &now);
    }

    /// The state now, without a read (the start).
    fn apply_current(&self) {
        let mut applied = self.applied.lock();
        let now = self.addresses.current();
        self.put(&mut applied, &now);
    }

    fn put(&self, applied: &mut Applied, now: &adapter_choice::Resolved) {
        use omni_net_primitives::egress_pin::PinState;
        if applied.pin.as_ref() != Some(&now.pin) {
            applied.socket_retry = self.pin_quic_socket(&now.pin).is_err();
            if let Some(hop) = &self.tcp_hop {
                hop.apply_egress(now.pin.clone());
            }
            self.tcp_punch.egress.set(now.pin.clone());
            if let Some(multicast) = &self.multicast {
                multicast.set_blocked(now.pin == PinState::Missing);
            }
            // A link made through another adapter (or none) is redialed through this one. Only when
            // the route itself changed: an address added or renewed on the same adapter keeps them.
            if let Some(before) = &applied.pin {
                if pin_route(before) != pin_route(&now.pin) {
                    self.udp.close_all_neighbors();
                    if let Some(hop) = &self.tcp_hop {
                        hop.close_all_neighbors();
                    }
                }
            }
            applied.pin = Some(now.pin.clone());
        } else if applied.socket_retry {
            applied.socket_retry = self.pin_quic_socket(&now.pin).is_err();
        }
        if now.status != AdapterStatus::Fixed {
            if let (Some(multicast), Some(v4)) = (&self.multicast, now.lan_v4) {
                match multicast.move_to(v4) {
                    Ok(()) => applied.multicast_failed_on = None,
                    Err(error) => {
                        if applied.multicast_failed_on != Some(v4) {
                            omni_network::diag_trace("net/adapter", &format!("LAN multicast to {v4}: {error}"));
                            applied.multicast_failed_on = Some(v4);
                        }
                    }
                }
            }
        }
        if applied.status.as_ref() != Some(&now.status) {
            if let Some(before) = &applied.status {
                omni_network::diag_trace("net/adapter", &format!("{before:?} -> {:?}", now.status));
            }
            applied.status = Some(now.status.clone());
        }
    }

    fn pin_quic_socket(&self, pin: &omni_net_primitives::egress_pin::PinState) -> std::io::Result<()> {
        self.udp.apply_egress(pin.clone()).inspect_err(|error| {
            omni_network::diag_trace("net/adapter", &format!("pin the QUIC socket: {error}"));
        })
    }
}

/// The part of a pin that decides where traffic goes (its addresses may change under it).
fn pin_route(pin: &omni_net_primitives::egress_pin::PinState) -> (u8, u32, u32) {
    use omni_net_primitives::egress_pin::PinState;
    match pin {
        PinState::Any => (0, 0, 0),
        PinState::Adapter { index_v4, index_v6, .. } => (1, *index_v4, *index_v6),
        PinState::Missing => (2, 0, 0),
    }
}

/// Running mesh service. Drop tears down the runtime (and all loops).
pub struct MeshRuntime {
    dialer: dial::Dialer,
    /// `ManuallyDrop` so `Drop` can `shutdown_background()` it instead of letting the tokio `Runtime`'s
    /// own Drop BLOCK on in-flight `spawn_blocking` tasks (a relay reconnect's blocking `connect_timeout`
    /// to a dead relay) — which froze app close. See docs/bugs/mesh-start-dead-relay-fatal.md.
    runtime: std::mem::ManuallyDrop<Runtime>,
    network: Arc<Network>,
    local_address: MeshNodeAddress,
    quic_addr: SocketAddr,
    /// The adapter choice and the addresses it gives now — the one source for the announce loop,
    /// the beacon's local endpoints, UPnP and LAN multicast.
    addresses: Arc<adapter_choice::AddressSource>,
    /// Puts a change of the choice's state on the sockets.
    adapter_apply: Arc<AdapterApply>,
    /// Test-only: a loopback-bound mesh may publish the bound loopback as its local endpoint. Product
    /// nodes leave it false, so an offline start / `OMNI_MESH_QUIC_BIND` publishes nothing.
    local_loopback_for_test: bool,
    links: LinkMap,
    /// Open tunnel sessions by peer and id; see `TUNNEL_MAGIC`.
    tunnel_routes: TunnelRoutes,
    callbacks: MeshCallbacks,
    /// The bulk services registered by tag; inbound streams are routed to them and their rules apply.
    bulk_services: Arc<bulk_guard::BulkServices>,
    background: Mutex<Vec<JoinHandle<()>>>,
    /// The public external endpoint of our router port mapping — via UPnP-IGD or, if the
    /// router speaks that instead, NAT-PMP — once established (None if not mapped / CGNAT).
    /// This is the address a peer behind a DIFFERENT NAT can actually dial; exposed so the
    /// rendezvous beacon advertises it (the mesh announce is LAN-local). See
    /// docs/decisions/serverless-bootstrap-rendezvous.md.
    mapped_external: Arc<Mutex<Option<SocketAddr>>>,
    /// The port the direct-TCP listener actually listens on this run (`None` = no TCP listener).
    tcp_listen_port: Option<u16>,
    /// Our TCP hop, when one came up. Kept so `set_server_name_policy` can change its name on the
    /// running mesh.
    tcp_hop: Option<Arc<TcpHopInterface>>,
    /// Our UDP QUIC transport. Kept so `set_server_name_policy` can change the name its next dial
    /// presents (quinn takes the name per connection; the endpoint is not rebuilt).
    udp_transport: Option<Arc<QuicOverUdpInterface>>,
    /// The server-name policy currently applied to outgoing dials. A change (not a re-save of the
    /// same choice) is what closes our outbound TLS hops; `Random` is one policy, not a new one per
    /// draw. See [`set_server_name_policy`](Self::set_server_name_policy).
    server_name_policy: Mutex<omni_network::ServerNamePolicy>,
    /// The TCP hole punch: our TCP listener's external address and the running windows.
    /// See docs/decisions/tcp-hole-punch.md.
    tcp_punch: Arc<tcp_punch::TcpPunchState>,
    /// The relay whose TCP listener is our rung-0 anchor (`Some` only in dual-transport Auto/Tcp).
    /// The autoconnect dials THIS relay over both transports (`dial_relay_dual_transport`); other registry
    /// relays stay single-transport UDP. See docs/decisions/connection-quality-ladder.md.
    dual_transport_relay_tcp: Option<SocketAddr>,
    /// Whether this runtime is a relay SERVER (it serves `relay_tcp_listen`/`OMNI_TCP_LISTEN`).
    /// A relay deliberately dials with the standard server name, so `set_server_name_policy`
    /// ignores changes for it.
    is_relay_server: bool,
    /// The two roles we advertise, kept so either setter recomputes the whole capabilities bitfield
    /// without clobbering the other bit. The DHT-proxy role follows our own Mainline: the app turns it
    /// off while our engine sees no swarm, so a friend does not pick a proxy that cannot serve
    /// ([`set_dht_proxy_advertised`](Self::set_dht_proxy_advertised)).
    dht_proxy_advertised: std::sync::atomic::AtomicBool,
    friend_relay_advertised: std::sync::atomic::AtomicBool,
    friend_exit_advertised: std::sync::atomic::AtomicBool,
    /// When our transport was last switched on this mesh (`switch_transport_policy`): the links it closed
    /// are redialed over the new transport in seconds, and a rendezvous for them meanwhile only costs
    /// the free providers (`transport_switch_settling`).
    transport_switched_at: Mutex<Option<std::time::Instant>>,
}

/// How long after a transport switch the links it closed are left to the redial before a rendezvous
/// looks for them: the TCP listener redial takes ~2-3 s on the stand.
pub const TRANSPORT_SWITCH_SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

/// Durable store-and-forward TTL for a 1:1 message: held this long for an offline
/// recipient before GC, counted from the send. Generous so non-overlapping online windows still
/// bridge.
const DURABLE_TTL_SECS: u32 = 7 * 24 * 60 * 60;

/// Seconds since the unix epoch: the send time a durable frame carries.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Milliseconds on a monotonic clock (a fixed process start): the friend-exit windows and the speed
/// bucket must not jump when the wall clock is changed.
fn monotonic_now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// Upper bound on one reliable send (`send_wire` / `send_durable`). A QUIC uni-stream open can
/// park INDEFINITELY when the peer's MAX_STREAMS credit updates can't reach us (asymmetric mobile
/// flow-throttle eats peer→us packets while our sends keep opening streams) — and a blocking send
/// facade re-entered from the wire pump then parks the RECEIVE plane too. Bounded: a link that
/// can't accept a send in this window is effectively dead for the live path; callers already
/// treat a send error as "fall back to durable/retry".
const RELIABLE_SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an ended tunnel session is kept to let its close out and drain (three probe timeouts of the
/// inner QUIC, seconds at most on a slow path).
const TUNNEL_CLOSE_DRAIN: Duration = Duration::from_secs(5);

/// UPnP port-mapping lease (seconds); refreshed at ~80% so the mapping never lapses.
const MESH_UPNP_LEASE_SECS: u32 = 60 * 60;

/// Why the router did or did not give us a port: stderr for the headless harness, `trace.log`
/// (`net/port-map`) for the app, which has no stderr. Stand 2026-11-08: neither side got a TCP listener,
/// the trace said only `mapped_tcp=None`, and the reason — no gateway, a refused mapping, a non-public
/// external address — was lost. See docs/bugs/contact-request-said-sent-without-a-link.md.
fn port_map_trace(message: &str) {
    eprintln!("[omni-upnp] {message}");
    omni_net_primitives::trace_line("net/port-map", message);
}

/// The TCP listener's own listener (bind, adopt, end): same two sinks as [`port_map_trace`],
/// `net/tcp-listener` in the trace. A TCP listener that never bound has no port for the router to map.
fn tcp_listener_trace(message: &str) {
    eprintln!("[omni-mesh] {message}");
    omni_net_primitives::trace_line("net/tcp-listener", message);
}

/// Best-effort: ask the local router (UPnP-IGD) to forward a UDP port to our mesh QUIC
/// `internal_port` on `lan_ip`, returning the **public** external endpoint to advertise.
/// `None` if no IGD gateway answers, the request fails, or the external IP isn't
/// internet-public (CGNAT — inbound still blocked upstream). This makes a node behind a
/// UPnP-capable router directly dialable even on an otherwise-symmetric NAT, so the peer
/// connects OUT to it without a relay. See docs/decisions/serverless-bootstrap-rendezvous.md.
async fn map_upnp(
    lan_ip: Ipv4Addr,
    internal_port: u16,
    protocol: igd_next::PortMappingProtocol,
) -> Option<SocketAddr> {
    let options = igd_next::SearchOptions {
        bind_addr: SocketAddr::new(IpAddr::V4(lan_ip), 0),
        timeout: Some(Duration::from_secs(4)),
        ..Default::default()
    };
    // Instrumented (silent `.ok()?` swallowed the reason live): the automatic UPnP TCP listener is the
    // relay-less target path, so each failure point must be visible in the harness (daemon stderr).
    let gateway = match igd_next::aio::tokio::search_gateway(options).await {
        Ok(gateway) => gateway,
        Err(error) => {
            port_map_trace(&format!("{protocol:?}: no IGD gateway on {lan_ip} ({error})"));
            return None;
        }
    };
    let local = SocketAddr::new(IpAddr::V4(lan_ip), internal_port);
    // Request a STABLE external port EQUAL to the internal one (AddPortMapping) rather than letting
    // the router pick (AddAnyPortMapping): some routers hand out a NEW external port on every
    // refresh, so the TCP listener we advertised goes stale within one announce cycle and the peer's dial
    // times out (live harness finding: router rotated 57169→54046→46919→… every cycle). A fixed
    // external port keeps the advertised TCP listener valid across refreshes. Fall back to any-port only if
    // the specific port is rejected (already mapped / router policy).
    let external = match gateway
        .add_port(protocol, internal_port, local, MESH_UPNP_LEASE_SECS, "Omni mesh")
        .await
    {
        Ok(()) => match gateway.get_external_ip().await {
            Ok(ip) => SocketAddr::new(ip, internal_port),
            Err(error) => {
                port_map_trace(&format!("{protocol:?}: mapped {internal_port} but get_external_ip failed ({error})"));
                return None;
            }
        },
        Err(add_error) => match gateway
            .get_any_address(protocol, local, MESH_UPNP_LEASE_SECS, "Omni mesh")
            .await
        {
            Ok(external) => {
                port_map_trace(&format!("{protocol:?}: fixed-port add_port({internal_port}) rejected ({add_error}); router chose {external} (may rotate)"));
                external
            }
            Err(error) => {
                port_map_trace(&format!("{protocol:?}: AddPortMapping+AddAnyPortMapping both failed ({error})"));
                return None;
            }
        },
    };
    match external.ip() {
        // A private/CGNAT external means inbound from the internet is still blocked by an upstream
        // NAT: the mapping would not help a remote peer reach us.
        ip @ IpAddr::V4(_) if omni_net_primitives::is_public_ip(ip) => {
            port_map_trace(&format!("{protocol:?}: mapped {lan_ip}:{internal_port} -> {external} (public)"));
            Some(external)
        }
        other => {
            port_map_trace(&format!("{protocol:?}: external {other} is not internet-public (CGNAT) — withheld"));
            None
        }
    }
}

/// NAT-PMP (RFC 6886) wire helpers — pure encode/decode, no I/O. NAT-PMP is the simple
/// predecessor to PCP; some routers offer it instead of UPnP-IGD (notably Apple, and
/// security setups with UPnP off), so trying it as a fallback reaches more home routers —
/// the same "any reachable path" approach a torrent client takes. The UDP exchange +
/// gateway discovery are in `map_nat_pmp_udp`. Encoding is fixed-width + big-endian.
mod bulk_guard;
pub use bulk_guard::{
    is_bulk_busy, is_bulk_unknown_service, AsyncBulkServiceHandler, AsyncBulkStream,
    BlockingBulkServiceHandler, BlockingBulkStream, BulkAcceptedWaiter, BulkBudgetClass, BulkBusy,
    BulkEstablishment, BulkServiceFuture, BulkServiceHandler, BulkServiceRules, BulkUnknownService,
    OpenedBulkStream,
    DEFAULT_BULK_BLOCKING_THREADS, DEFAULT_BULK_IDLE_LIMIT, DEFAULT_BULK_MAX_PER_PEER,
    DEFAULT_BULK_MAX_TOTAL, DEFAULT_BULK_OPEN_TIMEOUT,
};
#[cfg(any(test, feature = "test-hooks"))]
pub use bulk_guard::{clear_bulk_budget_overrides_for_tests, override_bulk_budget_for_tests};

/// One bulk service handed to [`MeshRuntime::start`]: its tag, its rules and its handler. Services
/// are registered before the interfaces start accepting streams, so no early stream meets an
/// unregistered tag, and there is no registration after start.
#[derive(Clone)]
pub struct BulkServiceRegistration {
    pub tag: [u8; 4],
    pub rules: BulkServiceRules,
    pub handler: BulkServiceHandler,
}
mod tcp_punch;
pub use tcp_punch::{tcp_punch_epoch, tcp_punch_role, TcpPunchRole, TcpPunchStart, TCP_PUNCH_EPOCH_SECS};

mod nat_pmp {
    use std::net::Ipv4Addr;

    /// NAT-PMP listens on the default gateway, UDP.
    pub const PORT: u16 = 5351;
    const VERSION: u8 = 0;
    const OP_EXTERNAL_ADDR: u8 = 0;
    /// Map-request opcodes (RFC 6886): 1 = UDP, 2 = TCP. `pub` so the protocol-generic
    /// `map_nat_pmp` can pass the matching op to `parse_map_response`.
    pub const OP_MAP_UDP: u8 = 1;
    pub const OP_MAP_TCP: u8 = 2;
    /// A response op is the request op + 128.
    const RESPONSE_FLAG: u8 = 128;

    /// "Public address request" packet: `[version=0, op=0]`.
    pub fn external_address_request() -> [u8; 2] {
        [VERSION, OP_EXTERNAL_ADDR]
    }

    /// Parse the public-address response (≥12 bytes: `ver, op, result(2), epoch(4), ip(4)`).
    /// Returns the external IPv4 on result-code 0, else None.
    pub fn parse_external_address_response(buf: &[u8]) -> Option<Ipv4Addr> {
        if buf.len() < 12 || buf[0] != VERSION || buf[1] != OP_EXTERNAL_ADDR + RESPONSE_FLAG {
            return None;
        }
        if u16::from_be_bytes([buf[2], buf[3]]) != 0 {
            return None; // non-zero result code
        }
        Some(Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]))
    }

    /// "Map port" request: `ver, op, reserved(2)=0, internal(2), suggested_external(2),
    /// lifetime(4)`. `op` selects the protocol (`OP_MAP_UDP` / `OP_MAP_TCP`).
    fn map_request(op: u8, internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        let internal = internal_port.to_be_bytes();
        let external = suggested_external.to_be_bytes();
        let lifetime = lifetime_secs.to_be_bytes();
        [
            VERSION, op, 0, 0, internal[0], internal[1], external[0], external[1],
            lifetime[0], lifetime[1], lifetime[2], lifetime[3],
        ]
    }

    /// Map a UDP port (op 1) — the QUIC endpoint.
    pub fn map_udp_request(internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        map_request(OP_MAP_UDP, internal_port, suggested_external, lifetime_secs)
    }

    /// Map a TCP port (op 2) — the direct-TCP listener (task 3 NAT-PMP fallback).
    pub fn map_tcp_request(internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        map_request(OP_MAP_TCP, internal_port, suggested_external, lifetime_secs)
    }

    /// Parse the map response (≥16 bytes: `ver, op, result(2), epoch(4), internal(2),
    /// external(2), lifetime(4)`). `op` is the request op (`OP_MAP_UDP` / `OP_MAP_TCP`); the
    /// response op must be `op + 128` (so a UDP response can't satisfy a TCP map and vice
    /// versa). Returns the mapped external port on result-code 0 with a matching internal port.
    pub fn parse_map_response(buf: &[u8], op: u8, expected_internal: u16) -> Option<u16> {
        if buf.len() < 16 || buf[0] != VERSION || buf[1] != op + RESPONSE_FLAG {
            return None;
        }
        if u16::from_be_bytes([buf[2], buf[3]]) != 0 {
            return None; // non-zero result code
        }
        if u16::from_be_bytes([buf[8], buf[9]]) != expected_internal {
            return None; // response is for a different internal port
        }
        Some(u16::from_be_bytes([buf[10], buf[11]]))
    }
}

/// The IPv4 default gateway (router) — needed to address NAT-PMP requests. Windows:
/// `GetBestRoute` for the default route (dest `0.0.0.0`); its next-hop is the gateway. Raw
/// `iphlpapi` (no Windows crate, per CONTRIBUTING.md §Android readiness). Other platforms return
/// None (fail-closed — the host supplies routing later), so NAT-PMP simply doesn't run there.
#[cfg(windows)]
fn detect_default_gateway_ipv4() -> Option<Ipv4Addr> {
    // MIB_IPFORWARDROW (Win32) — all DWORDs; we only read `next_hop` (network byte order).
    #[repr(C)]
    struct MibIpForwardRow {
        dest: u32,
        mask: u32,
        policy: u32,
        next_hop: u32,
        if_index: u32,
        fwd_type: u32,
        proto: u32,
        age: u32,
        next_hop_as: u32,
        metric1: u32,
        metric2: u32,
        metric3: u32,
        metric4: u32,
        metric5: u32,
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetBestRoute(dest_addr: u32, source_addr: u32, best_route: *mut MibIpForwardRow) -> u32;
    }
    let mut row: MibIpForwardRow = unsafe { std::mem::zeroed() };
    // dest 0.0.0.0 → the default route; src 0 → let the stack choose. NO_ERROR == 0.
    if unsafe { GetBestRoute(0, 0, &mut row) } != 0 {
        return None;
    }
    // `next_hop` is a network-order DWORD; its native bytes are the octets in order.
    let gateway = Ipv4Addr::from(row.next_hop.to_ne_bytes());
    if gateway.is_unspecified() || gateway.is_loopback() {
        None
    } else {
        Some(gateway)
    }
}

#[cfg(not(windows))]
fn detect_default_gateway_ipv4() -> Option<Ipv4Addr> {
    None
}

/// Best-effort NAT-PMP port-map fallback (when UPnP-IGD didn't answer): ask the default
/// `gateway` to forward our `internal_port` for `protocol` (UDP = the QUIC endpoint, TCP = the
/// direct-TCP listener), returning the **public** external endpoint to advertise. `None` if
/// the gateway doesn't speak NAT-PMP, the request times out, or the external IP isn't
/// internet-public (CGNAT — inbound still blocked upstream). Mirrors `map_upnp`.
/// See docs/decisions/mesh-network-binding.md.
async fn map_nat_pmp(
    lan_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    internal_port: u16,
    protocol: igd_next::PortMappingProtocol,
) -> Option<SocketAddr> {
    match try_map_nat_pmp(lan_ip, gateway, internal_port, protocol).await {
        Ok(external) => {
            port_map_trace(&format!(
                "{protocol:?}: NAT-PMP mapped {lan_ip}:{internal_port} -> {external} (public)"
            ));
            Some(external)
        }
        Err(reason) => {
            port_map_trace(&format!("{protocol:?}: NAT-PMP via {gateway}: {reason}"));
            None
        }
    }
}

/// [`map_nat_pmp`] with the step that failed named.
async fn try_map_nat_pmp(
    lan_ip: Ipv4Addr,
    gateway: Ipv4Addr,
    internal_port: u16,
    protocol: igd_next::PortMappingProtocol,
) -> Result<SocketAddr, String> {
    let socket = tokio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(lan_ip), 0))
        .await
        .map_err(|e| format!("bind on {lan_ip} failed ({e})"))?;
    socket
        .connect(SocketAddr::new(IpAddr::V4(gateway), nat_pmp::PORT))
        .await
        .map_err(|e| format!("connect failed ({e})"))?;
    let mut buf = [0u8; 32];

    // 1. Learn our public IP (a non-NAT-PMP gateway never answers → timeout).
    socket
        .send(&nat_pmp::external_address_request())
        .await
        .map_err(|e| format!("send failed ({e})"))?;
    let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
        .await
        .map_err(|_| "no answer in 2 s (no NAT-PMP on this gateway)".to_string())?
        .map_err(|e| format!("recv failed ({e})"))?;
    let external_ip = nat_pmp::parse_external_address_response(&buf[..n])
        .ok_or_else(|| "unreadable external-address answer".to_string())?;
    if !omni_net_primitives::is_public_ip(IpAddr::V4(external_ip)) {
        // CGNAT external — the mapping wouldn't be reachable from the internet.
        return Err(format!("external {external_ip} is not internet-public (CGNAT) — withheld"));
    }

    // 2. Map the port for the requested protocol (suggest the same external port; lifetime = the
    // refresh lease). The response op must match, so a UDP gateway reply can't satisfy a TCP map.
    let (request, op) = match protocol {
        igd_next::PortMappingProtocol::TCP => (
            nat_pmp::map_tcp_request(internal_port, internal_port, MESH_UPNP_LEASE_SECS),
            nat_pmp::OP_MAP_TCP,
        ),
        _ => (
            nat_pmp::map_udp_request(internal_port, internal_port, MESH_UPNP_LEASE_SECS),
            nat_pmp::OP_MAP_UDP,
        ),
    };
    socket
        .send(&request)
        .await
        .map_err(|e| format!("map send failed ({e})"))?;
    let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
        .await
        .map_err(|_| "no answer to the map request in 2 s".to_string())?
        .map_err(|e| format!("map recv failed ({e})"))?;
    let external_port = nat_pmp::parse_map_response(&buf[..n], op, internal_port)
        .ok_or_else(|| "mapping refused or unreadable answer".to_string())?;
    Ok(SocketAddr::new(IpAddr::V4(external_ip), external_port))
}

/// This host's primary LAN IPv4 — the source address the OS would use to reach the internet RIGHT NOW.
/// Re-evaluated each announce cycle so it FOLLOWS a network change (Wi-Fi → mobile, dock, VPN): a node
/// that roamed must stop advertising the previous network's address. No packet is sent — `connect` on a
/// UDP socket only resolves the route's source. `None` on loopback/unspecified/no route.
pub fn detect_primary_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(8, 8, 8, 8), 53)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

pub use omni_net_primitives::is_global_ipv6;

/// The IPv4 and native IPv6 the adapter `choice` gives right now (what a starting mesh names first).
pub fn adapter_addresses_now(choice: &AdapterChoice) -> (Option<Ipv4Addr>, Option<Ipv6Addr>) {
    adapter_choice::resolve(choice, None, None, &list_network_adapters)
        .map_or((None, None), |resolved| (resolved.lan_v4, resolved.global_v6))
}

/// This host's primary global IPv6 source address (or `None`). Re-evaluated each announce cycle (same
/// roaming reason as [`detect_primary_lan_ipv4`]); no packet sent (UDP-connect route trick to Google DNS).
pub fn detect_global_ipv6() -> Option<Ipv6Addr> {
    let socket = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    socket
        .connect((Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888), 53))
        .ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(ip) if is_global_ipv6(ip) => Some(ip),
        _ => None,
    }
}

/// Test helper: bind a relay's TCP listener at `addr` and serve a [`TcpHopInterface`] on it. The
/// product path binds the relay TCP listener inside `start` (before announcing it); tests use this to stand
/// up a relay listener directly. Returns the accept-loop handle; a bind failure is returned so the
/// caller can decide.
#[cfg(test)]
async fn serve_relay_tcp_listener(
    hop: Arc<TcpHopInterface>,
    addr: SocketAddr,
) -> std::io::Result<JoinHandle<()>> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    Ok(tokio::spawn(async move {
        if let Err(e) = hop.serve(listener).await {
            eprintln!("[omni-mesh] relay TCP listener ended: {e}");
        }
    }))
}

/// Assemble the QUIC addresses to ADVERTISE (announce) from the resolved advertise config +
/// the live bound port + the current UPnP external mapping. With explicit `advertise_ipv4`/
/// `advertise_ipv6` (networked / dual-stack), advertise those at the bound port — NOT the
/// bind address, which for a dual-stack socket is the undialable unspecified `[::]`. With
/// neither (same-host / loopback), fall back to the bound `quic_addr` unchanged — so the
/// proven IPv4/loopback path is byte-identical. The UPnP external (its own port) is appended
/// when present. Pure → unit-tested. See docs/decisions/mesh-network-binding.md.
fn build_advertised_addresses(
    advertise_ipv4: Option<Ipv4Addr>,
    advertise_ipv6: Option<Ipv6Addr>,
    port: u16,
    quic_addr: SocketAddr,
    mapped_external: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    // A socket bound to loopback is reached at loopback only: the LAN address the route names is
    // nobody's there, and the peer's dial to it fails («no reachable address» — two same-host
    // instances, 2026-10-27).
    if quic_addr.ip().is_loopback() {
        return vec![quic_addr];
    }
    let mut addrs = Vec::new();
    if let Some(v4) = advertise_ipv4 {
        addrs.push(SocketAddr::new(IpAddr::V4(v4), port));
    }
    if let Some(v6) = advertise_ipv6 {
        addrs.push(SocketAddr::new(IpAddr::V6(v6), port));
    }
    // An explicit bind names its own address; a socket on all addresses (`0.0.0.0` / `[::]`) has
    // none to name, and with no route there is none to give — never the unspecified one.
    if addrs.is_empty() && !quic_addr.ip().is_unspecified() {
        addrs.push(quic_addr);
    }
    if let Some(ext) = mapped_external {
        addrs.push(ext);
    }
    addrs
}

/// The local endpoints from already-resolved inputs: the bound loopback for a same-host mesh, else
/// the primary PRIVATE LAN IPv4 at the QUIC port; the TCP listener at that same address when it is
/// on. A loopback-bound mesh publishes nothing unless `loopback_allowed` (tests only). Pure →
/// unit-tested. `lan_v4` is the adapter choice's address now (`AddressSource::lan_v4`).
fn local_endpoints_from(
    quic_addr: SocketAddr,
    lan_v4: Option<Ipv4Addr>,
    tcp_port: Option<u16>,
    tcp_on: bool,
    loopback_allowed: bool,
) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
    // A socket bound to loopback is reached at loopback only (the same rule as
    // `build_advertised_addresses`): the LAN address the route names is nobody's there. A product
    // mesh (offline start / `OMNI_MESH_QUIC_BIND`) publishes nothing at all; only a test asks for
    // the loopback endpoint.
    let loopback_bound = quic_addr.ip().is_loopback();
    if loopback_bound && !loopback_allowed {
        return (Vec::new(), Vec::new());
    }
    let local_ip = if loopback_bound {
        Some(quic_addr.ip())
    } else {
        // RFC1918 private only: this excludes loopback, link-local 169.254/16, CGNAT 100.64/10 and
        // any WAN address, so a peer on another network never gets an undialable hint.
        lan_v4.filter(Ipv4Addr::is_private).map(IpAddr::V4)
    };
    let udp = if loopback_bound {
        vec![quic_addr]
    } else {
        local_ip
            .map(|ip| SocketAddr::new(ip, quic_addr.port()))
            .into_iter()
            .collect()
    };
    let tcp = match (tcp_on, tcp_port, local_ip) {
        (true, Some(port), Some(ip)) => vec![SocketAddr::new(ip, port)],
        _ => Vec::new(),
    };
    (udp, tcp)
}

impl MeshRuntime {
    /// Start the mesh: bind interfaces, start the dispatcher, and spawn the
    /// announce + accept loops. Blocks until setup completes.
    pub fn start(mut config: MeshConfig, mut callbacks: MeshCallbacks) -> Result<Self, MeshRuntimeError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| MeshRuntimeError::Runtime(e.to_string()))?;

        // Move `on_wire` OFF the tokio workers onto a dedicated OS thread. The app's on_wire makes
        // BLOCKING mesh sends (the symmetric hello-reply's `send_wire`, receipts) — and `send_wire`
        // routes through `run_blocking`, which, when it detects it is ON a tokio worker, spawns the
        // send and blocks the worker on a channel waiting for it. Called from the wire pump (itself a
        // tokio task) that meant a worker blocked on a task the same starved runtime had to drive:
        // the `RELIABLE_SEND_TIMEOUT` never fired and the pump hung forever on frame 1 (live-stand
        // pairs #6-#9: `on_wire/hello sending hello reply (send_wire)` with no successor). Running
        // on_wire on a plain OS thread makes `run_blocking` take its off-runtime `block_on` branch,
        // which drives the timeout itself — no worker is ever blocked. A single serial executor
        // preserves frame order and matches the app's own session-lock serialization. See
        // docs/bugs/relay-less-mobile-transport-findings.md §RESOLVED.
        //
        // A durable frame carries its answer (`MeshDurableDone`), given once the app has actually
        // handled it: marking it at the enqueue said "handled" for a frame still waiting in a queue,
        // and a holder that drops what our high-water covers would lose it on a crash or a sign-out.
        // The app's `on_durable_wire` may queue the frame further (its own receive dispatcher) and
        // answer from there; without one, `on_wire` returning is the answer.
        // Tunnel packets leave both planes here, before the app's handlers (see `TUNNEL_MAGIC`).
        let tunnel_routes: TunnelRoutes = Arc::new(Mutex::new(HashMap::new()));
        if let Some(app_on_wire) = callbacks.on_wire.take() {
            callbacks.on_wire = Some(with_tunnel_diversion(
                &tunnel_routes,
                app_on_wire,
                #[cfg(test)]
                TunnelPlane::Frames,
                #[cfg(test)]
                callbacks.after_inbound.clone(),
            ));
        }
        callbacks.on_media = with_tunnel_diversion(
            &tunnel_routes,
            callbacks.on_media,
            #[cfg(test)]
            TunnelPlane::Datagrams,
            #[cfg(test)]
            callbacks.after_inbound.take(),
        );
        let mut durable_on_wire: Option<MeshDurableWireCallback> = None;
        if let Some(real_on_wire) = callbacks.on_wire.take() {
            let real_on_durable_wire = callbacks.on_durable_wire.take();
            let (queue, rx) = OnWireQueue::new();
            // Only the counts go to the thread, not a sender: holding one, its channel never closed
            // and the thread — with the app's handler and its open database — outlived the runtime.
            let taken = queue.counts();
            std::thread::Builder::new()
                .name("omni-on-wire".to_string())
                .spawn(move || {
                    while let Ok((peer, bytes, done)) = rx.recv() {
                        taken.taken(bytes.len());
                        match (done, real_on_durable_wire.as_ref()) {
                            (None, _) => real_on_wire(peer, bytes),
                            (Some(done), Some(on_durable_wire)) => on_durable_wire(peer, bytes, done),
                            (Some(done), None) => {
                                real_on_wire(peer, bytes);
                                done(MeshDurableOutcome::Handled);
                            }
                        }
                    }
                })
                .map_err(|e| MeshRuntimeError::Runtime(format!("on_wire executor: {e}")))?;
            let durable_queue = queue.clone();
            callbacks.on_wire = Some(Arc::new(move |peer, bytes| {
                // Fire-and-forget enqueue — never blocks the caller (safe on a tokio worker). Past
                // the queue's budget the frame is dropped: its sender retries until it is answered.
                let _ = queue.push((peer, bytes, None));
            }));
            durable_on_wire = Some(Arc::new(move |peer, bytes, done| {
                // Past the budget a durable frame is answered «retry»: its holder keeps it and offers
                // it again.
                if let Err((_, _, Some(done))) = durable_queue.push((peer, bytes, Some(done))) {
                    done(MeshDurableOutcome::Retry);
                }
            }));
        }

        let signing = SigningKey::from_bytes(&config.signing_key_bytes);
        let links: LinkMap = Arc::new(Mutex::new(HashMap::new()));
        let announce_interval = config.announce_interval;
        let quic_bind = config.quic_bind;
        let multicast_loopback = config.multicast_loopback;
        let multicast_iface = config.multicast_iface;
        let advertise_ipv4 = config.advertise_ipv4;
        let advertise_ipv6 = config.advertise_ipv6;
        let addresses = Arc::new(adapter_choice::AddressSource::new(
            config.adapter_choice.clone(),
            advertise_ipv4,
            advertise_ipv6,
        ));
        let local_loopback_for_test = config.local_loopback_for_test;
        let transport_policy = config.transport_policy;
        let relay_tcp_endpoint = config.relay_tcp_endpoint;
        let preferred_quic_bind = config
            .preferred_quic_port
            .filter(|port| *port != 0 && quic_bind.port() == 0)
            .map(|port| SocketAddr::new(quic_bind.ip(), port));
        // Map the per-profile server-name choice to the network-layer policy (decoupled types).
        let server_name_policy = server_name_policy_of(&config.tls_server_name);
        let initial_server_name_policy = server_name_policy.clone();
        // Roles we advertise in our announce (R7 2e-4 + friend-proxy Axis 2), OR'd together.
        let dht_proxy_advertised = config.dht_proxy;
        let advertised_capabilities = (if config.dht_proxy {
            omni_network::ANNOUNCE_CAP_DHT_PROXY
        } else {
            0
        }) | (if config.friend_relay {
            omni_network::ANNOUNCE_CAP_FRIEND_RELAY
        } else {
            0
        }) | (if config.friend_exit {
            omni_network::ANNOUNCE_CAP_FRIEND_EXIT
        } else {
            0
        });
        // The relay's own TCP listener (`OMNI_TCP_LISTEN=host:port`, or `MeshConfig::relay_tcp_listen`).
        // A relay server serves clients on that listener as its TCP listener and never acts as a TCP
        // CLIENT of a relay itself — hence no server-name choice and no dual-transport autoconnect to
        // itself. A bad address is logged and the node starts as a normal client with its own TCP listener.
        let relay_listen: Option<SocketAddr> = config.relay_tcp_listen.or_else(|| {
            match std::env::var("OMNI_TCP_LISTEN") {
                Ok(raw) => match raw.parse() {
                    Ok(addr) => Some(addr),
                    Err(e) => {
                        eprintln!("[omni-mesh] bad OMNI_TCP_LISTEN '{raw}': {e}");
                        None
                    }
                },
                Err(_) => None,
            }
        });
        let is_relay_server = relay_listen.is_some();

        // The relay whose TCP listener is our rung-0 anchor. It does NOT depend on the start policy:
        // a mesh started under Quic and later switched to Tcp/Auto must still dial this relay at its
        // TCP endpoint (`autoconnect_network_node` ignores the anchor under a Quic preference). Never
        // for a relay server (it does not dual-transport-dial itself).
        let dual_transport_relay_tcp = if is_relay_server {
            None
        } else {
            relay_tcp_endpoint
        };

        // Prefer the configured fixed port, else the previous run's TCP listener port, else any port.
        let wanted_tcp_listen_port = config
            .tcp_listen_port
            .or(config.preferred_tcp_listen_port)
            .filter(|port| *port != 0);
        // Bound for port reuse: the TCP hole punch sends from this same port (tcp-hole-punch.md).
        let bind_tcp_listener = omni_net_primitives::tcp_punch::bind_tcp_listener;

        // All interface binds + spawns must happen inside the runtime context.
        let setup = runtime.block_on(async move {
            // Bind the single UDP QUIC transport; the TCP hop is created unconditionally below.
            let bind_at = |bind: SocketAddr| {
                select_transports(bind, is_relay_server, server_name_policy.clone(), &signing)
            };
            // The previous run's port first (see `MeshConfig::preferred_quic_port`), any port if
            // it is taken — start never fails on it.
            let transports = match preferred_quic_bind {
                Some(preferred) => bind_at(preferred).or_else(|error| {
                    omni_network::diag_trace(
                        "mesh/bind",
                        &format!("preferred QUIC port {} unavailable ({error}); any port", preferred.port()),
                    );
                    bind_at(quic_bind)
                }),
                None => bind_at(quic_bind),
            }
            .map_err(|e| MeshRuntimeError::QuicBind(e.to_string()))?;
            // Announce the native UDP socket (what peers dial for a direct rung-2 path); fall back to
            // the sole transport when there is no native UDP socket.
            let announce_transport = transports
                .iter()
                .find(|c| c.kind() == MeshInterfaceKind::QuicOverUdp)
                .or_else(|| transports.first())
                .cloned()
                .expect("select_transports yields at least one transport");
            let quic_addr = announce_transport
                .local_addr()
                .map_err(|e| MeshRuntimeError::QuicBind(e.to_string()))?;
            // Kept for a live server-name change (`set_server_name_policy`); the interface is also
            // one of `interfaces` below.
            let udp_transport = Arc::clone(&announce_transport);

            // LAN neighbours are a bonus, not the way in. A network that refuses the multicast socket
            // (live 2026-10-13: a hotspot answering WSAEHOSTUNREACH, 10065) used to fail the WHOLE start
            // — no mesh, no contacts, no calls — while QUIC, the TCP listener and the couriers would
            // all have worked. Now the mesh starts without the LAN interface and says why.
            let multicast = match MulticastInterface::bind(MulticastConfig {
                loopback: multicast_loopback,
                local_iface: multicast_iface,
                ..MulticastConfig::default()
            }) {
                Ok(multicast) => Some(multicast),
                Err(error) => {
                    omni_network::diag_trace("mesh/bind", &format!("no LAN multicast ({error}); starting without LAN neighbours"));
                    None
                }
            };

            // The TCP hop interface exists regardless of whether our own listener binds: a node must
            // still be able to DIAL a relay or a peer over TCP. A relay server's `OMNI_TCP_LISTEN`
            // listener IS its TCP listener, so both roles bind their TCP listener HERE — before anything is
            // announced — and a failed bind leaves the node with no TCP listener at all.
            let (tcp_listener, wanted_port) = if is_relay_server {
                let addr = relay_listen.expect("a relay server has a listener address");
                match tokio::net::TcpListener::bind(addr).await {
                    Ok(listener) => {
                        let port = listener.local_addr().ok().map(|a| a.port());
                        (Some(listener), port)
                    }
                    Err(e) => {
                        tcp_listener_trace(&format!("relay TCP listener bind {addr} failed: {e}"));
                        (None, None)
                    }
                }
            } else {
                let direct_tcp_listener = match wanted_tcp_listen_port {
                    Some(port) => bind_tcp_listener(port).or_else(|e| {
                        tcp_listener_trace(&format!("direct-tcp port {port} unavailable ({e}); using ephemeral"));
                        bind_tcp_listener(0)
                    }),
                    None => bind_tcp_listener(0),
                };
                match direct_tcp_listener {
                    Ok(std_listener) => {
                        let port = std_listener.local_addr().ok().map(|a| a.port());
                        let listener = if port.is_some() {
                            std_listener.set_nonblocking(true).ok();
                            match tokio::net::TcpListener::from_std(std_listener) {
                                Ok(listener) => Some(listener),
                                Err(e) => {
                                    tcp_listener_trace(&format!("direct-tcp listener adopt failed: {e}"));
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        (listener, port)
                    }
                    Err(e) => {
                        tcp_listener_trace(&format!("direct-tcp bind failed: {e}"));
                        (None, None)
                    }
                }
            };
            let label = tcp_listener
                .as_ref()
                .and_then(|listener| listener.local_addr().ok())
                .map(|addr| addr.to_string())
                .or_else(|| relay_listen.map(|addr| addr.to_string()))
                .unwrap_or_else(|| "dial".into());
            // Non-fatal: a node without a TCP hop still reaches the mesh over UDP.
            let tcp_hop = if is_relay_server {
                TcpHopInterface::new(&signing, format!("hop-{label}"))
            } else {
                TcpHopInterface::new_with_server_name(&signing, format!("hop-{label}"), server_name_policy.clone())
            }
            .map_err(|e| tcp_listener_trace(&format!("tcp hop init failed ({e}); running without a TCP hop")))
            .ok();
            let tcp_listen_internal = if tcp_hop.is_some() && tcp_listener.is_some() {
                wanted_port
            } else {
                None
            };
            let tcp_serve = match (tcp_hop.as_ref(), tcp_listener) {
                (Some(hop), Some(listener)) => {
                    let serve = Arc::clone(hop);
                    Some(tokio::spawn(async move {
                        let _ = serve.serve(listener).await;
                    }))
                }
                _ => None,
            };

            let interfaces: Vec<Arc<dyn Interface>> = transports
                .into_iter()
                .map(|c| c as Arc<dyn Interface>)
                .chain(tcp_hop.clone().map(|i| i as Arc<dyn Interface>))
                .chain(multicast.clone().map(|m| m as Arc<dyn Interface>))
                .collect();
            let network = Arc::new(Network::new(signing, interfaces).with_tcp_listener_hints(config.tcp_listener_hints));
            network.set_capabilities(advertised_capabilities);
            network.set_transport_preference(transport_preference_of(transport_policy));
            let local_address = network.local_address();
            network.start();

            Ok::<_, MeshRuntimeError>((
                network,
                local_address,
                quic_addr,
                tcp_listen_internal,
                tcp_serve,
                tcp_hop,
                udp_transport,
                multicast,
            ))
        })?;
        let (network, local_address, quic_addr, tcp_listen_internal, tcp_serve, tcp_hop, udp_transport, multicast) =
            setup;
        let dialer = dial::Dialer::new(runtime.handle().clone(), Arc::clone(&network), links.clone(), callbacks.clone());

        let mut background = Vec::new();

        // The TCP listener listener (a normal node's own, or a relay's `OMNI_TCP_LISTEN`) was bound in
        // setup and is served by the `TcpHopInterface` created there; keep its accept-loop handle for
        // shutdown. A relay whose listener failed to bind has no handle and no TCP listener.
        if let Some(handle) = tcp_serve {
            background.push(handle);
        }
        // The TCP hole punch learns the TCP listener's external address (STUN over TCP from the TCP listener's port).
        // A relay server is reachable already and punches nobody.
        let tcp_punch = Arc::new(tcp_punch::TcpPunchState::default());
        // The adapter choice onto the sockets: now, and on every change the refresh loop sees.
        let adapter_apply = Arc::new(AdapterApply {
            addresses: Arc::clone(&addresses),
            udp: Arc::clone(&udp_transport),
            tcp_hop: tcp_hop.clone(),
            tcp_punch: Arc::clone(&tcp_punch),
            multicast,
            applied: Mutex::new(Applied::default()),
        });
        adapter_apply.apply_current();
        {
            let apply = Arc::clone(&adapter_apply);
            background.push(runtime.spawn(async move {
                loop {
                    tokio::time::sleep(adapter_choice::REFRESH_EVERY).await;
                    apply.refresh();
                }
            }));
        }
        if let (Some(tcp_listen_port), false, true) =
            (tcp_listen_internal, is_relay_server, config.discover_nat_endpoints)
        {
            background.push(runtime.spawn(tcp_punch::keep_own_address(
                Arc::clone(&network),
                Arc::clone(&tcp_punch),
                tcp_listen_port,
                announce_interval,
            )));
        }
        network.set_tcp_listen_port(tcp_listen_internal.unwrap_or(0));

        // UPnP-IGD reachability (networked binds only): ask the local router to forward our
        // QUIC UDP port and advertise the public external endpoint, so a peer can dial us
        // directly even behind an otherwise-symmetric NAT (it connects OUT to us — no relay
        // needed, the "torrent-like" reachability win). Best-effort + refreshed before the
        // lease expires; loopback / unspecified / CGNAT yield nothing. See
        // docs/decisions/serverless-bootstrap-rendezvous.md §Integration.
        // The v4 LAN address UPnP forwards to: the explicit `advertise_ipv4` (set when bound
        // dual-stack `[::]`, where `quic_addr.ip()` is the unspecified `::`), else the bound
        // v4 address (the proven networked path). loopback / unspecified / IPv4-less → skip.
        // Bound explicit-v4 fallback (when the route trick yields nothing but we bound a specific v4).
        let bound_v4 = match quic_addr.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
            _ => None,
        };
        let mapped_external: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        if config.discover_nat_endpoints && portmap_enabled() {
            let slot = Arc::clone(&mapped_external);
            let net = Arc::clone(&network);
            let tcp_internal = tcp_listen_internal;
            let internal_port = quic_addr.port();
            let upnp_addresses = Arc::clone(&addresses);
            background.push(runtime.spawn(async move {
                // Re-derive the LAN IPv4 EACH cycle so a network change (roaming) re-maps on the NEW
                // interface and DROPS a stale mapping from the previous network — checked at the announce
                // cadence, NOT the hour-long lease, so a roamed node stops advertising a dead endpoint
                // promptly (the home→mobile bug). No LAN IPv4 (CGNAT/mobile) → no UPnP endpoint advertised.
                let mut last_lan: Option<Ipv4Addr> = None;
                let mut last_mapped = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(MESH_UPNP_LEASE_SECS as u64))
                    .unwrap_or_else(std::time::Instant::now);
                loop {
                    // Prefer the interface the QUIC socket is actually BOUND to (`bound_v4`) over the
                    // 8.8.8.8 route-trick guess: the UPnP mapping must forward to the socket's real
                    // interface, and the route trick is hijacked by a capturing VPN/proxy (live: a
                    // the VPN's tunnel adapter picked the tunnel's `172.19.0.1`, so SSDP went to a network with no
                    // IGD → no TCP listener). When bound dual-stack `[::]`/unspecified (`bound_v4` = None) we
                    // still fall back to the route trick. See tcp-direct-peer-fallback.md.
                    let lan = bound_v4.or_else(|| upnp_addresses.mapping_lan_v4());
                    let lease_due = last_mapped.elapsed()
                        >= Duration::from_secs(MESH_UPNP_LEASE_SECS as u64 * 4 / 5);
                    if lan != last_lan || lease_due {
                        if lan != last_lan {
                            // The old mapping forwards to an address that is no longer ours: never
                            // advertise it while the new one is being asked for.
                            net.set_mapped_tcp_address(None);
                            *slot.lock() = None;
                        }
                        if lan.is_none() {
                            port_map_trace("no LAN IPv4 (no route, or a mobile/CGNAT link) — nothing to map");
                        }
                        if tcp_internal.is_none() {
                            port_map_trace("TCP: the TCP listener has no listening port — nothing to map");
                        }
                        let external = match lan {
                            // Prefer UPnP-IGD; fall back to NAT-PMP so a router with EITHER is reached.
                            // The gateway is re-detected here too (it changes on roaming).
                            Some(ip) => {
                                let mut e =
                                    map_upnp(ip, internal_port, igd_next::PortMappingProtocol::UDP)
                                        .await;
                                if e.is_none() {
                                    match detect_default_gateway_ipv4() {
                                        Some(gw) => {
                                            e = map_nat_pmp(ip, gw, internal_port, igd_next::PortMappingProtocol::UDP).await;
                                        }
                                        None => port_map_trace("UDP: no default IPv4 gateway — NAT-PMP not tried"),
                                    }
                                }
                                e
                            }
                            None => None,
                        };
                        *slot.lock() = external;
                        // Task 3: map the direct-TCP listener's port too, so a peer can dial us
                        // over TCP-direct when UDP is throttled. Prefer UPnP-IGD; fall back to
                        // NAT-PMP-TCP so a router with EITHER is reached (mirrors the UDP path).
                        // Best-effort, same lease cadence as the UDP mapping.
                        let tcp_external = match (lan, tcp_internal) {
                            (Some(ip), Some(tport)) => {
                                let mut e =
                                    map_upnp(ip, tport, igd_next::PortMappingProtocol::TCP).await;
                                if e.is_none() {
                                    match detect_default_gateway_ipv4() {
                                        Some(gw) => {
                                            e = map_nat_pmp(
                                                ip,
                                                gw,
                                                tport,
                                                igd_next::PortMappingProtocol::TCP,
                                            )
                                            .await;
                                        }
                                        None => port_map_trace("TCP: no default IPv4 gateway — NAT-PMP not tried"),
                                    }
                                }
                                e
                            }
                            _ => None,
                        };
                        net.set_mapped_tcp_address(tcp_external);
                        last_lan = lan;
                        last_mapped = std::time::Instant::now();
                    }
                    tokio::time::sleep(jittered(announce_interval)).await;
                }
            }));
        } else {
            omni_network::diag_trace("mesh/upnp", "router port mapping disabled for this runtime");
        }

        // Announce loop: re-derive advertised v4/v6 EACH cycle (prefer the live route, fall back to the
        // configured hint) + the live UPnP mapping — so a roamed node advertises its CURRENT network and
        // never a stale endpoint from a previous one.
        {
            let net = Arc::clone(&network);
            let upnp = Arc::clone(&mapped_external);
            let port = quic_addr.port();
            let announce_addresses = Arc::clone(&addresses);
            background.push(runtime.spawn(async move {
                loop {
                    let v4 = announce_addresses.lan_v4();
                    // Only a socket that listens on IPv6 can be reached there.
                    let v6 = announce_addresses.global_v6().filter(|_| quic_addr.is_ipv6());
                    let addrs = build_advertised_addresses(v4, v6, port, quic_addr, *upnp.lock());
                    let _ = net.announce(addrs).await;
                    tokio::time::sleep(jittered(announce_interval)).await;
                }
            }));
        }

        // Durable reconcile + relay→direct upgrade loop: periodically re-sync
        // store-and-forward frames with all peers (so held frames propagate A→B→C over
        // time, not only on a fresh link — P4 durable delivery), AND try to hole-punch
        // relay-only peers up to a direct link (P2 — the real-NAT path; without this the
        // punch lived only in tests and a cross-network peer stayed relay-only forever).
        {
            let net = Arc::clone(&network);
            background.push(runtime.spawn(async move {
                loop {
                    tokio::time::sleep(jittered(announce_interval)).await;
                    net.reconcile_all_peers().await;
                    net.upgrade_relay_links_via_punch().await;
                    // R1a connection-quality ladder — transport climb: register a UDP relay path
                    // alongside the TCP one when we hold both transport links to a relay. No-op until
                    // the dual-transport autoconnect lands (STEP 2b wiring). See connection-quality-ladder.md.
                    net.upgrade_relay_transports();
                    // GC the soft-state path table (R3): expiry was only enforced lazily at lookup,
                    // so flood-learned (PathReply) + announce routes that went stale accumulated.
                    // Drive the periodic sweep here alongside the other maintenance.
                    net.path_table().evict_expired(std::time::Instant::now());
                }
            }));
        }

        // AutoNAT self-reachability (P2 — validate before advertise). Before we tell a contact "dial me
        // at this WAN endpoint", confirm it is ACTUALLY reachable from outside: ask a direct WAN peer
        // (the relay) to dial our UPnP mapping back (`request_dial_back` → the verifier's `DialBackProbe`
        // returns). Until confirmed, `reachability` stays Unknown and the app advertises NO WAN endpoint,
        // so a peer never chases a phantom UPnP port (the cross-NAT instability we hit live — a router
        // that reports a mapping it doesn't actually forward). Provider-independent: the verifier is a
        // peer we already hold. Without this loop the AutoNAT machinery was dead (only a test triggered
        // it). См. docs/decisions/connectivity-upgrade-via-peer-relay.md (Phase B).
        {
            let net = Arc::clone(&network);
            let upnp = Arc::clone(&mapped_external);
            let tcp_punch = Arc::clone(&tcp_punch);
            let fixed_tcp_port = tcp_listen_internal.filter(|port| {
                is_relay_server || config.tcp_listen_port == Some(*port)
            });
            let public_relay_ip = relay_listen.map(|addr| addr.ip()).filter(|ip| {
                ip.is_ipv4() && omni_net_primitives::is_public_ip(*ip)
            });
            // Leave room for jitter and the reply window. A confirmation also expires if there
            // is no verifier to run the usual recheck after nine announce intervals.
            let tcp_confirmation_lifetime = announce_interval
                .saturating_mul(2 * (TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS + 1))
                .saturating_add(Duration::from_secs(10));
            background.push(runtime.spawn(async move {
                // Intervals still to skip before re-confirming an already-confirmed TCP listener.
                // See TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS.
                let mut tcp_listener_reconfirm_skips_left: u32 = 0;
                loop {
                    let candidate = *upnp.lock();
                    if let (Some(candidate), Some(verifier)) = (candidate, net.verified_wan_peer()) {
                        let _ = net.request_dial_back(&verifier, candidate).await;
                    }
                    let verifier = net.verified_tcp_wan_peer();
                    // A fixed listener can have a manual forward. Prefer the verifier's observation
                    // because that peer checks the source IP on the request.
                    net.set_manual_tcp_address(fixed_tcp_port.and_then(|port| {
                        public_relay_ip
                            .or_else(|| verifier.and_then(|peer| net.tcp_verifier_observed_ip(&peer)))
                            .or_else(|| tcp_punch.address_to_publish().map(|addr| addr.ip()))
                            .or_else(|| candidate.map(|addr| addr.ip()))
                            .map(|ip| SocketAddr::new(ip, port))
                    }));
                    if let (Some(tcp_candidate), Some(verifier)) = (net.tcp_reachability_candidate(), verifier) {
                        let already_confirmed = net.confirmed_tcp_address() == Some(tcp_candidate);
                        let (probe_now, skips_left) =
                            next_tcp_listener_reconfirm_step(already_confirmed, tcp_listener_reconfirm_skips_left);
                        tcp_listener_reconfirm_skips_left = skips_left;
                        if probe_now {
                            if let Err(err) = net.request_tcp_reachability(&verifier, tcp_candidate, tcp_confirmation_lifetime).await {
                                tcp_listener_trace(&format!("reachability request to {verifier:?} failed: {err}"));
                            }
                        }
                    }
                    // A newly verified neighbor or changed TCP mapping wakes this loop. The interval
                    // is the backstop for retries and periodic rechecks.
                    tokio::select! {
                        _ = net.autonat_triggered() => {}
                        _ = tokio::time::sleep(jittered(announce_interval)) => {}
                    }
                }
            }));
        }

        // Event-driven relay→direct upgrade: punch a peer the INSTANT it becomes relay-only (a fresh
        // relay link came up, or a direct link dropped back to relay), instead of waiting up to a full
        // reconcile interval. The periodic sweep above stays the backstop/retry; this removes the
        // first-punch latency so direct comes up "почти сразу". См. docs/decisions/mesh-hole-punching.md.
        {
            let net = Arc::clone(&network);
            background.push(runtime.spawn(async move {
                while let Some(peer) = net.next_relay_upgrade().await {
                    net.punch_upgrade_peer(peer).await;
                }
            }));
        }

        // Accept loop: register inbound Links and pump both planes.
        {
            let owner = dialer.clone();
            dialer.tasks.spawn(None, async move {
                while let Some(link) = owner.network.accept().await {
                    if owner.stopped() {
                        break;
                    }
                    register_link(link, &owner.links, &owner.callbacks, &owner.tasks, false);
                }
            });
        }

        // Durable inbound loop: drain store-and-forward frames addressed to us
        // (delivered via reconcile) and feed each through the SAME on_wire path as
        // direct mesh wire — so a held 1:1 message arriving while we are online is
        // handled identically. P4 offline delivery. (A frame from a peer we have no
        // mesh session/ctx for is dropped by on_wire today — true never-linked
        // offline delivery needs the ctx-from-durable step, see
        // docs/decisions/mesh-durable-delivery.md, variant (b).)
        let on_wire = callbacks.on_wire.clone();
        let on_peer_down = callbacks.on_peer_down.clone();
        // Bulk plane pump: each inbound stream is routed by its 4-byte service tag and handled as a
        // tracked task under that service's own rules and the common budget
        // (docs/decisions/bulk-services.md). A blocking handler runs on the bulk plane's own bounded
        // pool; no OS thread per stream here. Registered before the pump accepts the first stream.
        let bulk_services: Arc<bulk_guard::BulkServices> = Arc::new(bulk_guard::BulkServices::default());
        for service in config.bulk_services.drain(..) {
            bulk_services.register(service.tag, service.rules, service.handler);
        }
        {
            // Relayed streams: our key for the receiver's end of their TLS, and how we open onward as
            // a relay — direct, or through a relay of ours with relays left — only where this node
            // forwards for others at all, the same gate as relayed frames and media.
            let links = Arc::clone(&links);
            let net = Arc::clone(&network);
            bulk_services.set_relaying(SigningKey::from_bytes(&config.signing_key_bytes), Arc::new(move |to, relays_left| {
                let link = links.lock().get(&to).cloned();
                let relaying = net.relay_enabled();
                Box::pin(async move {
                    if !relaying {
                        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "this node does not relay"));
                    }
                    let Some(link) = link else {
                        return Err(std::io::Error::new(std::io::ErrorKind::NotConnected, "no link to the receiver"));
                    };
                    bulk_guard::open_toward(link.open_bulk_stream(), || link.open_relay_bulk_stream(), to, relays_left).await
                })
            }));
        }
        {
            let net = Arc::clone(&network);
            let services = Arc::clone(&bulk_services);
            let timers = runtime.handle().clone();
            background.push(runtime.spawn(async move {
                while let Ok((peer, stream)) = net.recv_bulk_stream().await {
                    services.spawn_inbound(peer, stream, timers.clone());
                }
            }));
        }
        // Reap finished inbound tasks so a handler's panic is traced instead of quietly kept.
        {
            let services = Arc::clone(&bulk_services);
            background.push(runtime.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    services.reap();
                }
            }));
        }

        let on_dht_proxy = callbacks.on_dht_proxy_request.clone();
        let on_dht_bootstrap = callbacks.on_dht_bootstrap_request.clone();
        if on_wire.is_some()
            || on_peer_down.is_some()
            || on_dht_proxy.is_some()
            || on_dht_bootstrap.is_some()
        {
            let net = Arc::clone(&network);
            let links_for_down = Arc::clone(&links);
            // Durable frames the app answered `Retry`: (offer again at, attempts so far, frame).
            // A frame stays counted as on its way through the app (`DurableInFlight`) while it waits
            // here to be offered again: the network takes no more in for the app past its limit, so
            // what waits here is bounded too (blind audit 2026-11-11, L1).
            type DurableRetry = (std::time::Instant, usize, omni_network::DurableDataFrame, omni_network::DurableInFlight);
            let durable_retries: Arc<Mutex<Vec<DurableRetry>>> = Arc::new(Mutex::new(Vec::new()));
            background.push(runtime.spawn(async move {
                loop {
                    if let Some(on_wire) = durable_on_wire.as_ref() {
                        let due: Vec<(usize, omni_network::DurableDataFrame, omni_network::DurableInFlight)> = {
                            let mut retries = durable_retries.lock();
                            let now = std::time::Instant::now();
                            let (due, later) = retries.drain(..).partition(|(at, _, _, _)| *at <= now);
                            *retries = later;
                            due.into_iter().map(|(_, attempts, frame, in_flight)| (attempts, frame, in_flight)).collect()
                        };
                        let fresh = std::iter::from_fn(|| net.try_recv_durable_in_flight()).map(|(frame, in_flight)| (0, frame, in_flight));
                        for (attempts, frame, in_flight) in due.into_iter().chain(fresh) {
                            // Same bracket as the wire pump's — tells the two on_wire lanes apart
                            // (a hang here stalls durable delivery; a hang there stalls live).
                            omni_network::diag_trace(
                                "durable-pump/frame",
                                &format!(
                                    "from={:?} attempt={attempts} tid={:?}",
                                    frame.from,
                                    std::thread::current().id()
                                ),
                            );
                            let (from, ciphertext) = (frame.from, frame.ciphertext.clone());
                            // Handled once the app says so: from then on it is persisted, so our
                            // high-water survives a restart and holders stop re-offering it (and
                            // may drop their copy). A frame to try again waits in `durable_retries`.
                            let handled_net = Arc::clone(&net);
                            let retries = Arc::clone(&durable_retries);
                            on_wire(
                                from,
                                ciphertext,
                                Box::new(move |outcome| match outcome {
                                    MeshDurableOutcome::Handled => {
                                        handled_net.note_durable_frame_handled(&frame);
                                        // Its group moved on: what waited for that goes in again.
                                        handled_net.redeliver_given_up_to(&frame.to);
                                    }
                                    outcome @ (MeshDurableOutcome::Retry | MeshDurableOutcome::RetryAWhile) => match durable_retry_delay(
                                        attempts,
                                        outcome == MeshDurableOutcome::Retry
                                            && handled_net.holds_durable_frame(&frame.feed_id, frame.seq),
                                    ) {
                                        Some(delay) => {
                                            retries.lock().push((std::time::Instant::now() + delay, attempts.saturating_add(1), frame, in_flight));
                                            handled_net.notify_app_retry();
                                        }
                                        None => {
                                            if outcome == MeshDurableOutcome::RetryAWhile {
                                                handled_net.note_durable_given_up(frame.feed_id, frame.seq);
                                            }
                                            omni_network::diag_trace(
                                                "durable-pump/frame-left-unhandled",
                                                &format!("from={:?} seq={} attempts={attempts}", frame.from, frame.seq),
                                            )
                                        }
                                    },
                                }),
                            );
                            omni_network::diag_trace(
                                "durable-pump/frame-queued",
                                &format!("from={from:?}"),
                            );
                        }
                    }
                    // Proactive teardown: a peer whose last path dropped (close event
                    // or ping-liveness declaring it dead). Drop our cached Link to it
                    // so `has_link` and the send path stop choosing the now-dead mesh
                    // route, then let the app clear its stale session state — so the
                    // next message falls through to durable without a process restart.
                    while let Some(peer) = net.try_recv_peer_down() {
                        links_for_down.lock().remove(&peer);
                        if let Some(on_peer_down) = on_peer_down.as_ref() {
                            on_peer_down(peer);
                        }
                    }
                    // DHT-over-peer (mode b): a peer asked us to run a BEP44 op on our DHT. The serve
                    // BLOCKS (omni-dht-helper IPC), so run it off this pump on a blocking worker, then
                    // route the response back toward the requester. See docs/decisions/dht-over-peer.md.
                    if let Some(on_dht_proxy) = on_dht_proxy.as_ref() {
                        while let Some(req) = net.try_recv_dht_proxy_request() {
                            let cb = Arc::clone(on_dht_proxy);
                            let net_resp = Arc::clone(&net);
                            let from = req.from;
                            let req_id = req.req_id;
                            let info = MeshDhtProxyRequest {
                                from,
                                req_id,
                                op: req.op,
                                key: req.key,
                                salt: req.salt,
                                value: req.value,
                            };
                            tokio::spawn(async move {
                                if let Ok(result) =
                                    tokio::task::spawn_blocking(move || cb(info)).await
                                {
                                    net_resp
                                        .send_dht_proxy_response(from, req_id, result.ok, result.value)
                                        .await;
                                }
                            });
                        }
                    }
                    // DHT bootstrap seed exchange (step B): a direct neighbour asked for the in-segment
                    // DHT bootstrap addresses we know. The app returns its configured list (a cheap
                    // sidecar read, gated on DHT-rendezvous-enabled); we ship it back on the link. See
                    // docs/decisions/dht-bootstrap-mesh-propagation.md.
                    if let Some(on_dht_bootstrap) = on_dht_bootstrap.as_ref() {
                        while let Some((from, req_id)) = net.try_recv_dht_boot_request() {
                            let nodes = on_dht_bootstrap();
                            net.send_dht_boot_response(from, req_id, nodes).await;
                        }
                    }
                    let next = durable_retries.lock().iter().map(|retry| retry.0).min();
                    if let Some(deadline) = next {
                        tokio::select! {
                            _ = net.wait_for_app_work() => {}
                            _ = tokio::time::sleep_until(deadline.into()) => {}
                        }
                    } else {
                        net.wait_for_app_work().await;
                    }
                }
            }));
        }

        Ok(Self {
            dialer,
            runtime: std::mem::ManuallyDrop::new(runtime),
            network,
            local_address,
            quic_addr,
            addresses,
            adapter_apply,
            local_loopback_for_test,
            links,
            tunnel_routes,
            callbacks,
            bulk_services,
            background: Mutex::new(background),
            mapped_external,
            tcp_listen_port: tcp_listen_internal,
            tcp_hop,
            udp_transport: Some(udp_transport),
            server_name_policy: Mutex::new(initial_server_name_policy),
            tcp_punch,
            dual_transport_relay_tcp,
            is_relay_server,
            dht_proxy_advertised: std::sync::atomic::AtomicBool::new(dht_proxy_advertised),
            friend_relay_advertised: std::sync::atomic::AtomicBool::new(config.friend_relay),
            friend_exit_advertised: std::sync::atomic::AtomicBool::new(config.friend_exit),
            transport_switched_at: Mutex::new(None),
        })
    }

    /// Friend-proxy (Axis 2) — turn the advertised `ANNOUNCE_CAP_FRIEND_RELAY` role on/off on a
    /// RUNNING mesh (peers pick it up on our next periodic announce). The app derives `advertised`
    /// from its persisted per-contact consent set (any consent → advertise), so a consent toggle
    /// takes effect without a mesh restart. Recomputes the whole bitfield to preserve the
    /// DHT-proxy bit. See docs/decisions/friend-proxy-by-consent.md.
    pub fn set_friend_relay_advertised(&self, advertised: bool) {
        self.friend_relay_advertised.store(advertised, std::sync::atomic::Ordering::Relaxed);
        self.apply_advertised_capabilities();
    }

    /// Friend-exit (Axis 2, Phase D2) — turn the advertised `ANNOUNCE_CAP_FRIEND_EXIT` role on/off on
    /// a RUNNING mesh, the same way as [`set_friend_relay_advertised`](Self::set_friend_relay_advertised):
    /// the app derives it from its persisted per-contact exit consents (any → advertise).
    pub fn set_friend_exit_advertised(&self, advertised: bool) {
        self.friend_exit_advertised.store(advertised, std::sync::atomic::Ordering::Relaxed);
        self.apply_advertised_capabilities();
    }

    /// Turn the advertised DHT-proxy role on/off on a RUNNING mesh (peers pick it up on our next
    /// periodic announce). The app keeps it on only while our own Mainline sees the swarm — a proxy
    /// whose engine is dead only costs a friend a timeout. See docs/decisions/dht-over-peer.md.
    pub fn set_dht_proxy_advertised(&self, advertised: bool) {
        if self.dht_proxy_advertised.swap(advertised, std::sync::atomic::Ordering::Relaxed) != advertised {
            self.apply_advertised_capabilities();
        }
    }

    fn apply_advertised_capabilities(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let capabilities = (if self.dht_proxy_advertised.load(Relaxed) {
            omni_network::ANNOUNCE_CAP_DHT_PROXY
        } else {
            0
        }) | (if self.friend_relay_advertised.load(Relaxed) {
            omni_network::ANNOUNCE_CAP_FRIEND_RELAY
        } else {
            0
        }) | (if self.friend_exit_advertised.load(Relaxed) {
            omni_network::ANNOUNCE_CAP_FRIEND_EXIT
        } else {
            0
        });
        self.network.set_capabilities(capabilities);
    }

    /// The public external endpoint of our router port mapping (UPnP-IGD or NAT-PMP), if
    /// established (None until mapped, or never on loopback/CGNAT). A peer behind a
    /// different NAT dials this.
    pub fn mapped_external_endpoint(&self) -> Option<SocketAddr> {
        *self.mapped_external.lock()
    }

    /// Our currently confirmed external TCP listener for beacon publication.
    pub fn tcp_listen_endpoint(&self) -> Option<SocketAddr> {
        self.network.confirmed_tcp_address()
    }

    /// External reachability of the current TCP listener candidate.
    pub fn tcp_listener_status(&self) -> TcpListenerStatus {
        self.network.tcp_listener_status()
    }

    /// The router-reported TCP mapping for diagnostics.
    pub fn mapped_tcp_external_endpoint(&self) -> Option<SocketAddr> {
        self.network.mapped_tcp_address()
    }

    /// Master relay→direct **upgrade** gate (the `ConnectionPrivacyMode::RelayOnly` privacy choice).
    /// `false` ⇒ the node keeps its working relay paths and never climbs to a direct P2P link, so a
    /// contact can't learn its IP. The app forwards the persisted privacy mode here on mesh-start and
    /// on change. Gates the UDP hole-punch (inside the network) AND the rendezvous direct-dial (the
    /// worker reads `allows_direct_punch` below). See docs/decisions/connection-quality-ladder.md.
    pub fn set_allow_direct_punch(&self, allow: bool) {
        self.network.set_allow_direct_punch(allow);
    }

    /// Where the hole punch reads our NAT mapping and a peer's (the app's NAT registry). See
    /// omni-network `Network::set_nat_facts`.
    pub fn set_nat_facts(&self, facts: Option<omni_network::NatFacts>) {
        self.network.set_nat_facts(facts);
    }

    /// Let our traffic go through other nodes, or not («Без посредников»). See omni-network
    /// `Network::set_allow_routes`.
    pub fn set_allow_routes(&self, allow: bool) {
        self.network.set_allow_routes(allow);
    }

    /// Hold direct links only with `allowed` (the relays), or with anyone (`None`): the rest are
    /// closed now and refused when they come — those peers go on through a relay. Pairs with
    /// `set_allow_direct_punch(false)`. See omni-network `Network::keep_direct_only_with`.
    pub fn keep_direct_links_only_with(&self, allowed: Option<std::collections::HashSet<MeshNodeAddress>>) {
        let network = Arc::clone(&self.network);
        self.runtime.spawn(async move { network.keep_direct_only_with(allowed).await });
    }

    /// Hold no direct link with `refused` (blocked contacts' nodes), whatever else allows it: theirs
    /// is closed now and their dial refused. Only a change is applied, so the app hands the whole set
    /// every tick. See omni-network `Network::refuse_direct_with`.
    pub fn refuse_direct_links_with(&self, refused: std::collections::HashSet<MeshNodeAddress>) {
        if self.network.refuses_direct_with_exactly(&refused) {
            return;
        }
        // Applied before this returns: spawned, a block reported done while the blocked contact's
        // link was still up (blind audit 2026-11-11, G7). `run_blocking` is safe from any thread.
        let network = Arc::clone(&self.network);
        self.run_blocking(async move { network.refuse_direct_with(refused).await });
    }

    /// Whether the nodes we hold no direct link with are exactly `refused`.
    pub fn refuses_direct_links_with_exactly(&self, refused: &std::collections::HashSet<MeshNodeAddress>) -> bool {
        self.network.refuses_direct_with_exactly(refused)
    }

    /// Whether the relay→direct upgrade is currently permitted. The rendezvous dial worker reads this
    /// live so a `RelayOnly` profile skips the direct-dial leg (UDP-direct + TCP-direct), keeping the
    /// "one setting gates both transports" invariant of follow-up d. See tcp-direct-peer-fallback.md.
    pub fn transport_preference(&self) -> TransportPreference {
        self.network.transport_preference()
    }

    /// Remember the peer's advertised TCP listener for transport-owned recovery.
    pub fn remember_tcp_listener(&self, peer: MeshNodeAddress, listener: SocketAddr) {
        self.network.remember_tcp_listener(peer, listener);
    }

    /// The last advertised TCP listener for this peer.
    pub fn known_tcp_listener(&self, peer: &MeshNodeAddress) -> Option<SocketAddr> {
        self.network.known_tcp_listener(peer)
    }

    /// Change the transport of our hops on this running mesh, at once (`Network::switch_transport_preference`:
    /// a connection the new transport refuses closes and is redialed on it; `TCP listeners` — the TCP listeners we
    /// know of our peers, for that redial in TCP mode). The TCP hop is always present (it is dialed,
    /// not bound at start), so the switch is always made in place — no mesh restart.
    pub fn switch_transport_policy(
        &self,
        policy: omni_types::TransportPolicy,
        tcp_listeners: std::collections::HashMap<MeshNodeAddress, SocketAddr>,
    ) {
        let preference = transport_preference_of(policy);
        let net = Arc::clone(&self.network);
        let closed = self.run_blocking(async move { net.switch_transport_preference(preference, &tcp_listeners).await });
        omni_network::diag_trace("mesh/transport-switch", &format!("preference={preference:?} closed={closed}"));
        *self.transport_switched_at.lock() = Some(std::time::Instant::now());
    }

    /// Change the server-name policy on the running mesh, at once. Both TLS carriers resolve it per
    /// dial — the `Tcp` hop and the UDP QUIC transport (quinn takes the name per connection) — so the
    /// next dial uses the new name. Every direct hop WE opened over TLS under the old policy is closed
    /// (`Network::close_stale_server_name_paths`) and the autoconnect / warm rejoin makes it again
    /// with the new name; an inbound hop is left (its name was the peer's choice). A relay SERVER
    /// ignores this: it deliberately dials with the standard server name.
    /// See docs/decisions/tls-server-name.md.
    pub fn set_server_name_policy(&self, name: &omni_types::TlsServerName) {
        if self.is_relay_server {
            // A relay server deliberately dials with the standard server name; do not let a
            // client-side choice reach its outgoing dials.
            omni_network::diag_trace(
                "mesh/server-name",
                "relay server keeps the standard server name on outgoing dials",
            );
            return;
        }
        let policy = server_name_policy_of(name);
        {
            let mut current = self.server_name_policy.lock();
            if *current == policy {
                // Re-saving the same choice is not a change: no hop is stale, and `Random` must not
                // churn every connection just because it draws a fresh name per dial.
                return;
            }
            *current = policy.clone();
        }
        if let Some(hop) = &self.tcp_hop {
            hop.set_server_name(policy.clone());
        }
        if let Some(udp) = &self.udp_transport {
            udp.set_server_name(policy.clone());
        }
        let closed = self.network.close_stale_server_name_paths();
        omni_network::diag_trace(
            "mesh/server-name",
            &format!("policy={policy:?} closed={closed}"),
        );
    }

    /// Whether the transport was switched less than `TRANSPORT_SWITCH_SETTLE` ago: the links it closed
    /// are still being redialed over the new transport, so a rendezvous for them waits. Stand
    /// 2026-10-17: every switch set off a sweep of each contact, twice in one tick, 4 couriers a fetch.
    pub fn transport_switch_settling(&self) -> bool {
        self.transport_switched_at
            .lock()
            .is_some_and(|at| at.elapsed() < TRANSPORT_SWITCH_SETTLE)
    }

    pub fn allows_direct_punch(&self) -> bool {
        self.network.allows_direct_punch()
    }

    /// Whether this mesh may treat a peer's loopback `local` endpoint as dialable: only the
    /// same-host test configuration (`MeshConfig::local_loopback_for_test`), the same flag that lets
    /// [`local_endpoints`](Self::local_endpoints) publish the bound loopback. Product nodes never.
    pub fn local_loopback_allowed(&self) -> bool {
        self.local_loopback_for_test
    }

    /// Our TCP listener's external TCP address for the TCP hole punch — to publish in the beacon's
    /// `tcp_punch` — when two STUN servers saw exactly the same public address from the TCP listener's port.
    /// `None` without a TCP listener, on a QUIC-only transport, or when direct links are off. Outside a punch
    /// window a remapped port of the same IP is not given out (`TcpPunchState::address_to_publish`:
    /// it would make every sweep a courier publication). See docs/decisions/tcp-hole-punch.md.
    pub fn tcp_punch_endpoint(&self) -> Option<SocketAddr> {
        if !self.network.allows_direct_punch() || self.network.transport_preference() == TransportPreference::Quic {
            return None;
        }
        self.tcp_listen_port.and(self.tcp_punch.address_to_publish())
    }

    /// How many times our punch address has been asked so far — a caller that just started a window
    /// waits for this to move to know the address it then reads is the NAT's current one.
    pub fn tcp_punch_probes(&self) -> u64 {
        self.tcp_punch.probes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a punch window towards `peer` is running (it ends on its own, or when the peer links).
    pub fn tcp_punch_window_open(&self, peer: &MeshNodeAddress) -> bool {
        self.tcp_punch.window_open(peer)
    }

    /// Punch a TCP path to `peer`, whose beacon published `punch`: start a window in the background,
    /// or extend the running one. Never waits — the window runs on the mesh runtime and links the peer
    /// by itself (`on_link_up`). Both sides call this when they open each other's beacon; the roles
    /// come out opposite without an exchange (`tcp_punch_role`). See docs/decisions/tcp-hole-punch.md.
    pub fn start_tcp_punch(&self, peer: MeshNodeAddress, punch: SocketAddr) -> TcpPunchStart {
        let Some(tcp_listen_port) = self.tcp_listen_port else {
            return TcpPunchStart::NoTcpListener;
        };
        if !self.network.allows_direct_punch() || self.network.transport_preference() == TransportPreference::Quic {
            return TcpPunchStart::NotAllowed;
        }
        if self.tcp_punch.own_address.lock().is_none() {
            return TcpPunchStart::NoOwnAddress;
        }
        if self.links.lock().contains_key(&peer)
            && matches!(self.network.peer_link_quality(&peer), Some(MeshLinkQuality::Direct))
        {
            return TcpPunchStart::AlreadyLinked;
        }
        if !self.tcp_punch.open_window(peer, punch) {
            return TcpPunchStart::Extended;
        }
        let window = tcp_punch::TcpPunchWindow {
            network: Arc::clone(&self.network),
            links: Arc::clone(&self.links),
            callbacks: self.callbacks.clone(),
            state: Arc::clone(&self.tcp_punch),
            tasks: Arc::clone(&self.dialer.tasks),
            tcp_listen_port,
            local: self.local_address,
            peer,
        };
        if self.dialer.tasks.spawn(None, window.run()).is_some() {
            TcpPunchStart::Started
        } else {
            self.tcp_punch.close_window(&peer);
            TcpPunchStart::NotAllowed
        }
    }

    /// Our advertised native-global-IPv6 endpoint (else None). Directly dialable with no NAT — carried
    /// in the rendezvous beacon so a dual-stack peer on another network reaches us without a relay.
    /// Re-detected LIVE each call (cheap UDP-connect route trick) so it FOLLOWS a network change rather
    /// than returning a stale global v6 from a previous network. See `detect_global_ipv6`.
    pub fn advertised_ipv6_endpoint(&self) -> Option<SocketAddr> {
        // Only a socket that listens on IPv6 can be reached there.
        if !self.quic_addr.is_ipv6() {
            return None;
        }
        self.addresses.global_v6().map(|v6| SocketAddr::new(IpAddr::V6(v6), self.quic_addr.port()))
    }

    /// Our IPv4 on the network now (the adapter choice's address) at the QUIC port; `None` with no
    /// route or while the chosen adapter is gone.
    pub fn lan_ipv4_endpoint(&self) -> Option<SocketAddr> {
        self.addresses.lan_v4().map(|v4| SocketAddr::new(IpAddr::V4(v4), self.quic_addr.port()))
    }

    /// Our NodeAddress (blake3 of the account Ed25519 public key).
    pub fn node_address(&self) -> MeshNodeAddress {
        self.local_address
    }

    /// Whether the peer's canonical inbound inbox has a live receiver. A black-holed inbox (one whose
    /// pump exited while its sender stayed installed) answers `false`; diagnostics/tests use it.
    pub fn canonical_inbox_is_live(&self, peer: &MeshNodeAddress) -> bool {
        self.network.canonical_inbox_is_live(peer)
    }

    /// Outbound identity challenges still awaiting an answer. A dial that completed (or a dropped
    /// future whose guard ran) leaves none behind; diagnostics/tests use it.
    pub fn pending_outbound_challenges(&self) -> usize {
        self.network.pending_outbound_challenges()
    }

    /// This node's endpoints inside its OWN network: the UDP QUIC endpoint at its primary private LAN
    /// IPv4, and its TCP listener at that same address when it is BOUND and direct-TCP is
    /// policy-allowed (direct punch on, transport not Quic-only). Publishes nothing when direct is
    /// disallowed (RelayOnly), and nothing when loopback-bound unless the test-only
    /// `local_loopback_for_test` flag is set (a product offline start / `OMNI_MESH_QUIC_BIND` must
    /// not leak 127.0.0.1). It does NOT wait for an external address to be confirmed: a peer on this
    /// LAN dials the listener at the private address, which needs no reachability check from outside
    /// (same reasoning as `Network::announced_tcp_listen_port`). The SAME address source the announce
    /// loop uses (`AddressSource::lan_v4`: under a tunnel, the card that carries it).
    /// Published in the rendezvous beacon so a peer that can route into this network dials it
    /// directly when the public endpoints fail (same public IP, no hairpin NAT). Private-only: no WAN, loopback (except a test same-host mesh), link-local or
    /// CGNAT address. See docs/decisions/invite-bootstrap-rendezvous.md «Local endpoints».
    pub fn local_endpoints(&self) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
        // A RelayOnly mesh advertises no local endpoint at all: the source withholds them so no
        // caller can publish one by mistake.
        if !self.allows_direct_punch() {
            return (Vec::new(), Vec::new());
        }
        // "On" is the listener actually bound plus the policy that enables direct TCP — the same
        // `tcp_listener_enabled()` condition in omni-network, and NOT an externally confirmed address
        // (which stays absent on a strict-router LAN and would drop the local TCP endpoint entirely).
        let tcp_on = self.tcp_listen_port.is_some()
            && self.allows_direct_punch()
            && self.transport_preference() != TransportPreference::Quic;
        local_endpoints_from(
            self.quic_addr,
            self.addresses.lan_v4(),
            self.tcp_listen_port,
            tcp_on,
            self.local_loopback_for_test,
        )
    }

    /// Change the network-adapter choice on the running mesh: re-read at once and put on the
    /// sockets (links made through another adapter are redialed). No restart.
    pub fn set_adapter_choice(&self, choice: AdapterChoice) {
        self.adapter_apply.choose(choice);
    }

    /// The adapter choice this mesh runs with.
    pub fn adapter_choice(&self) -> AdapterChoice {
        self.addresses.choice()
    }

    /// Where the adapter choice stands now (what «Связь» shows).
    pub fn adapter_status(&self) -> AdapterStatus {
        self.addresses.current().status
    }

    /// The QUIC address we advertise (what peers dial).
    pub fn quic_addr(&self) -> SocketAddr {
        self.quic_addr
    }

    /// The local port the direct-TCP listener listens on this run (`None` = no TCP listener) — what the app
    /// remembers for the next run's `MeshConfig::preferred_tcp_listen_port`.
    pub fn tcp_listen_port(&self) -> Option<u16> {
        self.tcp_listen_port
    }

    /// DHT-over-peer (R7 Phase 2, mode b): read a BEP44 slot via `proxy`'s DHT over the mesh. Sync
    /// wrapper over [`Network::dht_get_over_peer`] (blocks on the runtime, like `dial_at`), so the
    /// blocking rendezvous worker can use it. `Some(value)` on a good response (an empty value = empty
    /// slot); `None` on timeout / no route / proxy error. See docs/decisions/dht-over-peer.md.
    pub fn dht_get_over_peer(
        &self,
        proxy: MeshNodeAddress,
        key: [u8; 32],
        salt: Vec<u8>,
        deadline: Duration,
    ) -> Option<Vec<u8>> {
        let net = Arc::clone(&self.network);
        self.run_blocking(async move { net.dht_get_over_peer(proxy, key, salt, deadline).await })
    }

    /// DHT-over-peer (mode b): write a BEP44 slot via `proxy`'s DHT over the mesh. Sync wrapper over
    /// [`Network::dht_put_over_peer`]; `true` if the proxy reported success. See dht-over-peer.md.
    /// BEP 5 `get_peers` via `proxy`'s DHT over the mesh (the relay directory's Mainline shelves when
    /// our own Mainline is dead). Sync wrapper over [`Network::dht_peers_over_peer`].
    pub fn dht_peers_over_peer(
        &self,
        proxy: MeshNodeAddress,
        info_hash: [u8; 20],
        deadline: Duration,
    ) -> Option<Vec<std::net::SocketAddrV4>> {
        let net = Arc::clone(&self.network);
        self.run_blocking(async move { net.dht_peers_over_peer(proxy, info_hash, deadline).await })
    }

    pub fn dht_put_over_peer(
        &self,
        proxy: MeshNodeAddress,
        key: [u8; 32],
        salt: Vec<u8>,
        value: Vec<u8>,
        deadline: Duration,
    ) -> bool {
        let net = Arc::clone(&self.network);
        self.run_blocking(async move { net.dht_put_over_peer(proxy, key, salt, value, deadline).await })
    }

    /// Peers to delegate DHT ops to (mode b): every linked peer that ADVERTISED the DHT-proxy role
    /// (`ANNOUNCE_CAP_DHT_PROXY`) in its verified announce (R7 2e-4), nearest first by the link's
    /// measured RTT (unmeasured last). Role-based, so we don't waste a delegate round on a peer that
    /// doesn't serve — and a peer advertises it only while its own Mainline sees the swarm. Empty if
    /// none. The caller tries them in order. See docs/decisions/dht-over-peer.md.
    pub fn dht_proxy_candidates(&self) -> Vec<MeshNodeAddress> {
        let peers: Vec<MeshNodeAddress> = self
            .links
            .lock()
            .keys()
            .filter(|peer| self.network.peer_advertises_dht_proxy(peer))
            .cloned()
            .collect();
        let mut ranked: Vec<(Option<std::time::Duration>, MeshNodeAddress)> = peers
            .into_iter()
            .map(|peer| (self.network.peer_link_facts(&peer).and_then(|facts| facts.rtt), peer))
            .collect();
        ranked.sort_by_key(|(rtt, _)| (rtt.is_none(), *rtt));
        ranked.into_iter().map(|(_, peer)| peer).collect()
    }

    /// Ask a linked `peer` for the in-segment DHT bootstrap addresses it knows (step B, requester side).
    /// Sync wrapper over [`Network::request_dht_bootstrap`] (blocks on the runtime, like the over-peer
    /// legs), so the blocking rendezvous worker can use it. Empty = no route / no answer / peer not
    /// sharing. The result is candidates to MERGE into our own bootstrap list — a lying peer can only
    /// return junk that never dials (fail-closed). See docs/decisions/dht-bootstrap-mesh-propagation.md.
    /// Hand out `card` as a public relay (`Some`), or stop (`None`). While set, this node answers
    /// «whoever you are» at its address and gives the card to whoever asks over that link — the way a
    /// searcher holding only a Mainline `ip:port` learns who the relay is. Relay directory stage 2.
    pub fn set_relay_card(&self, card: Option<Vec<u8>>) {
        self.network.set_relay_card(card);
    }

    /// Who sits at `endpoint`, and its relay card: the identity proven by the key that answered, the
    /// card exactly as handed over — the caller checks it is signed by that identity. `None` — nobody
    /// answered, not a relay, or no card in time. Leaves no link the app sees (no app hello goes to a
    /// stranger); the bare network connection idles out.
    pub fn probe_relay_at(&self, endpoint: SocketAddr, deadline: Duration) -> Option<(MeshNodeAddress, Vec<u8>)> {
        let net = Arc::clone(&self.network);
        self.run_blocking(self.dialer.run(None, async move {
            let (peer, _link) = tokio::time::timeout(deadline, net.dial_unknown(endpoint)).await.ok()?.ok()?;
            let card = net.request_relay_card(peer, deadline).await?;
            Some((peer, card))
        })).flatten()
    }

    pub fn request_dht_bootstrap(
        &self,
        peer: MeshNodeAddress,
        deadline: Duration,
    ) -> Vec<std::net::SocketAddr> {
        let net = Arc::clone(&self.network);
        self.run_blocking(async move { net.request_dht_bootstrap(peer, deadline).await })
            .unwrap_or_default()
    }

    /// Linked peers to ask for DHT bootstrap seeds (step B), DHT-proxy-advertising peers first (they are
    /// definitionally in the DHT, so most likely to hold good seeds), then any other linked peer (e.g. a
    /// LAN neighbour that simply shares its configured list — the auto-LAN-seed path). Capped at
    /// `DHT_BOOT_SEED_PEER_FANOUT` — we only need one working seed. See dht-bootstrap-mesh-propagation.md.
    pub fn dht_bootstrap_seed_peers(&self) -> Vec<MeshNodeAddress> {
        let mut peers: Vec<MeshNodeAddress> = self.links.lock().keys().cloned().collect();
        // `false` (an advertiser) sorts before `true` — so proxy-advertising peers come first.
        peers.sort_by_key(|peer| !self.network.peer_advertises_dht_proxy(peer));
        peers.truncate(DHT_BOOT_SEED_PEER_FANOUT);
        peers
    }

    /// Friend-proxy (Axis 2) — opt in to carry `peer`'s traffic through us. Per-friend, off by
    /// default, revocable. Advertising the role (`MeshConfig::friend_relay`) says we're *willing*;
    /// this records *for whom*. See docs/decisions/friend-proxy-by-consent.md.
    pub fn consent_to_relay_for(&self, peer: MeshNodeAddress) {
        self.network.consent_to_relay_for(peer);
    }

    /// Name every node we carry traffic for, the whole set each time. See omni-network
    /// `Network::set_relay_consents`.
    pub fn set_relay_consents(&self, peers: std::collections::HashSet<MeshNodeAddress>) {
        self.network.set_relay_consents(peers);
    }

    /// Withdraw a prior [`consent_to_relay_for`](Self::consent_to_relay_for) — effective immediately.
    pub fn revoke_relay_consent(&self, peer: &MeshNodeAddress) {
        self.network.revoke_relay_consent(peer);
    }

    /// Whether we've consented to friend-proxy for `peer`.
    pub fn relay_consent_for(&self, peer: &MeshNodeAddress) -> bool {
        self.network.relay_consent_for(peer)
    }

    /// Pick a friend to route our traffic through: the first LINKED peer that advertised the
    /// friend-relay role (`ANNOUNCE_CAP_FRIEND_RELAY`). `None` if none. Like `dht_proxy_candidates`, first only.
    pub fn friend_relay_candidate(&self) -> Option<MeshNodeAddress> {
        self.links
            .lock()
            .keys()
            .find(|peer| self.network.peer_advertises_friend_relay(peer))
            .cloned()
    }

    /// Friend-exit (Axis 2, Phase D) — opt in to EGRESS `peer`'s traffic through us. Distinct from
    /// [`consent_to_relay_for`](Self::consent_to_relay_for) (egress lends our uplink + IP): its own
    /// consent set, off by default, revocable. The Phase D egress leg gates on this + destination/byte
    /// caps. See docs/decisions/friend-proxy-by-consent.md (Phase D).
    pub fn consent_to_exit_for(&self, peer: MeshNodeAddress) {
        self.network.consent_to_exit_for(peer);
    }

    /// Name every node we egress for — the whole set, as the app's contacts stand now (mirrors
    /// [`set_relay_consents`](Self::set_relay_consents)).
    pub fn set_exit_consents(&self, peers: std::collections::HashSet<MeshNodeAddress>) {
        self.network.set_exit_consents(peers);
    }

    /// The owner's per-exit speed cap as bytes per second (`exit_settings.limit_mbit`); `None` — no
    /// cap (the default). See `Network::set_friend_exit_rate_limit`.
    pub fn set_friend_exit_rate_limit(&self, bytes_per_second: Option<u64>) {
        self.network.set_friend_exit_rate_limit(bytes_per_second);
    }

    /// Admit (or pace) egressing `bytes` more toward `destination` for `origin`: its exit consent
    /// AND the per-origin new-destination rate and speed bucket (`Network::admit_friend_exit`). The
    /// friend-exit leg (omni-app `app_exit_proxy`) asks once when a stream opens (0 bytes — the
    /// destination cap) and again for every chunk it moves, either way. The clock is monotonic: the
    /// windows must not jump when the wall clock does.
    pub fn admit_friend_exit(&self, origin: &MeshNodeAddress, destination: &[u8], bytes: u64) -> FriendExitAdmission {
        self.network.admit_friend_exit(origin, destination, bytes, monotonic_now_ms())
    }

    /// Whether `peer` advertised the friend-exit role in its verified announce.
    pub fn peer_advertises_friend_exit(&self, peer: &MeshNodeAddress) -> bool {
        self.network.peer_advertises_friend_exit(peer)
    }

    /// Withdraw a prior [`consent_to_exit_for`](Self::consent_to_exit_for) — effective immediately.
    pub fn revoke_exit_consent(&self, peer: &MeshNodeAddress) {
        self.network.revoke_exit_consent(peer);
    }

    /// Whether we've consented to friend-exit for `peer`.
    pub fn exit_consent_for(&self, peer: &MeshNodeAddress) -> bool {
        self.network.exit_consent_for(peer)
    }

    /// Pick a friend to egress our traffic through: the first LINKED peer that advertised the
    /// friend-exit role (`ANNOUNCE_CAP_FRIEND_EXIT`). `None` if none. Mirrors `friend_relay_candidate`.
    pub fn friend_exit_candidate(&self) -> Option<MeshNodeAddress> {
        self.links
            .lock()
            .keys()
            .find(|peer| self.network.peer_advertises_friend_exit(peer))
            .cloned()
    }

    /// Ask our consenting friend `friend` to carry `payload` (opaque, already E2E-sealed for `to`)
    /// toward `to`. The friend gates on its own consent + per-origin cap. See friend-proxy-by-consent.md.
    pub async fn carry_via_friend(
        &self,
        friend: MeshNodeAddress,
        to: MeshNodeAddress,
        payload: Vec<u8>,
    ) -> std::io::Result<()> {
        self.network.carry_via_friend(friend, to, payload).await
    }

    /// Establish a verified Link to a peer discovered through an announce.
    pub fn dial(&self, peer: MeshNodeAddress) -> Result<(), MeshRuntimeError> {
        self.run_blocking(self.dial_async(peer))
    }

    /// Async entry point for a dial from Tokio.
    pub async fn dial_async(&self, peer: MeshNodeAddress) -> Result<(), MeshRuntimeError> {
        let dialer = self.dialer.clone();
        self.dialer.run(None, async move {
            if !dialer.links.lock().contains_key(&peer) {
                let link = dialer.network.dial(peer).await
                    .map_err(|error| MeshRuntimeError::Dial(error.to_string()))?;
                register_link(link, &dialer.links, &dialer.callbacks, &dialer.tasks, true);
            }
            Ok(())
        }).await.ok_or_else(dial::stopped)?
    }

    /// Drop the runtime's registered Link to `peer`, so subsequent `dial` / `dial_at` calls
    /// re-run the full `register_link` path (which sends a fresh SessionHello via `make_hello`).
    /// Used by the app layer when a contact is forgotten: the underlying QUIC connection may
    /// stay warm (there's no protocol shutdown handshake here), but our handshake state is
    /// zeroed so the peer must re-introduce itself on the next dial. Idempotent: returns true
    /// when a Link entry was actually removed.
    ///
    /// Deliberately does NOT close the QUIC connection or prune verified_neighbors: the mesh's
    /// `reuse_live_direct_link` will happily reuse the warm connection on the next dial and
    /// then re-emit the app hello, which is the same self-healing path a coalesced re-dial
    /// takes. See `docs/bugs/relay-pairing-approval-gap.md` for the sibling case.
    ///
    /// The Link's inboxes go with it (`Network::release_link_channels`). Kept, the dropped Link's
    /// pump went on reading the peer's frames while we had no Link to answer on, and the PEER's
    /// dial made none (the inbox looked live): the side that forgot never dials, so a re-request
    /// over the warm connection deadlocked (live 2026-12-11). Released, the peer's next frame opens
    /// a fresh incoming Link, with our hello.
    pub fn drop_link(&self, peer: &MeshNodeAddress) -> bool {
        let dropped = self.links.lock().remove(peer).is_some();
        self.network.release_link_channels(peer);
        dropped
    }

    /// R1a connection-quality-ladder FAIL-BACK: flag `peer`'s direct-UDP path as degraded so the mesh
    /// sends over the reliable direct-TCP listener instead, for a bounded window. Called when a message
    /// stayed undelivered over the (phantom) UDP link — the asymmetric-mobile case where UDP inbound
    /// keeps the path alive-looking while outbound is dead. Unlike `drop_link` this KEEPS the link (and
    /// its TCP transport), just deprioritises UDP — no drop/re-dial churn. See tcp-direct-peer-fallback.md.
    pub fn demote_udp_direct(&self, peer: &MeshNodeAddress) -> bool {
        self.network.demote_udp_direct(peer)
    }

    /// Meta-B fail-down: route `peer`'s single quinn connection over its direct-TCP listener at `TCP listener` —
    /// the connection MIGRATES onto the TCP listener (same connection id, no separate transport, no re-dial).
    /// `false` if the peer isn't dialed over UDP yet. See omni-network `mux_socket`.
    pub fn route_peer_over_tcp(
        &self,
        peer: &MeshNodeAddress,
        tcp_listener: SocketAddr,
    ) -> std::io::Result<bool> {
        // Runs on the mesh runtime (not the caller's thread): establishing the TCP listener connection
        // handshakes and spawns on the runtime, which needs a runtime context. Same reason the sync
        // dial facades use `run_blocking` (block_on-in-runtime fix).
        let net = Arc::clone(&self.network);
        let peer = *peer;
        self.run_blocking(self.dialer.run(None, async move { net.route_peer_over_tcp(&peer, tcp_listener).await }))
            .unwrap_or_else(|| Err(std::io::Error::other(dial::stopped())))
    }

    /// What public STUN says about our address, asked from the mesh's own QUIC socket — the mapping a
    /// peer's dial reaches (a query from any other socket describes a port nobody listens on). All
    /// servers are asked at once; bounded by one `timeout`. See `omni_network::stun_socket`.
    pub fn stun_probe(&self) -> Option<omni_network::stun_socket::StunProbe> {
        let net = Arc::clone(&self.network);
        self.run_blocking(async move {
            net.stun_probe(
                omni_network::stun_socket::DEFAULT_STUN_SERVERS,
                std::time::Duration::from_secs(3),
            )
            .await
        })
    }

    /// Close the peer's TCP hop path(s) — switch back to UDP.
    pub fn route_peer_over_udp(&self, peer: &MeshNodeAddress) -> bool {
        let net = Arc::clone(&self.network);
        let peer = *peer;
        self.run_blocking(async move { net.route_peer_over_udp(&peer).await })
    }

    // Sync entry points run from app threads. Compensate for a legacy sync call from a
    // multi-thread Tokio runtime while async callers use the async dial entry points.
    fn run_blocking<F>(&self, fut: F) -> F::Output
    where
        F: std::future::Future + Send,
        F::Output: Send,
    {
        match tokio::runtime::Handle::try_current().map(|handle| handle.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => {
                tokio::task::block_in_place(|| self.runtime.block_on(fut))
            }
            Ok(_) => std::thread::scope(|scope| {
                scope.spawn(|| self.runtime.block_on(fut)).join()
                    .expect("mesh sync facade")
            }),
            Err(_) => self.runtime.block_on(fut),
        }
    }

    /// Dial a peer using out-of-band endpoints and the live transport preference.
    pub fn dial_at(
        &self,
        peer: MeshNodeAddress,
        endpoints: Vec<SocketAddr>,
    ) -> Result<(), MeshRuntimeError> {
        self.run_blocking(self.dial_at_async(peer, endpoints, None))
    }

    pub async fn dial_at_async(
        &self,
        peer: MeshNodeAddress,
        endpoints: Vec<SocketAddr>,
        limit: Option<Duration>,
    ) -> Result<(), MeshRuntimeError> {
        let deadline = limit.map(|limit| tokio::time::Instant::now() + limit);
        let Some(over_a_route) = self.link_to_upgrade(&peer) else {
            return Ok(());
        };
        let owner = self.dialer.clone();
        let work = async move {
            let link = owner.network.dial_at_endpoints(peer, endpoints).await
                .map_err(|e| MeshRuntimeError::Dial(e.to_string()))?;
            register_dialed_link(link, over_a_route, &owner)
        };
        let result = match deadline {
            Some(at) => tokio::time::timeout_at(at, self.dialer.run(deadline, async move {
                tokio::time::timeout_at(at, work).await
            })).await.ok().flatten().and_then(Result::ok),
            None => self.dialer.run(None, work).await,
        };
        result.ok_or_else(|| {
            if self.dialer.stopped() { dial::stopped() }
            else { MeshRuntimeError::Dial("dial deadline expired".to_string()) }
        })?
    }

    /// Whether a dial at out-of-band endpoints has anything to do: `None` when the peer is already
    /// linked DIRECTLY, otherwise whether the link it has is a route through other nodes.
    ///
    /// A routed link is a fallback, not the destination — the rendezvous sweep dials a beacon's
    /// endpoints precisely to get off it. Returning early on ANY link made that a no-op: live
    /// 2026-10-10 the laptop accepted an invite of a profile on the PC, at once had a route to it
    /// through the PC's other node — one that delivered nothing — and the fresh beacon's endpoints
    /// were never dialed; the pairing hello went down the dead route for minutes.
    fn link_to_upgrade(&self, peer: &MeshNodeAddress) -> Option<bool> {
        if !self.links.lock().contains_key(peer) {
            return Some(false);
        }
        matches!(self.network.peer_link_quality(peer), Some(MeshLinkQuality::Relay { .. }) | None)
            .then_some(true)
    }

    /// [`dial_at`](Self::dial_at), given up after `limit`. For callers on a shared thread, where a
    /// stale address must not stall everyone queued behind it for a whole handshake timeout.
    pub fn dial_at_within(
        &self,
        peer: MeshNodeAddress,
        endpoints: Vec<SocketAddr>,
        limit: std::time::Duration,
    ) -> Result<(), MeshRuntimeError> {
        self.run_blocking(self.dial_at_async(peer, endpoints, Some(limit)))
    }

    /// Dial the peer's TCP listener when it has no direct path.
    pub fn dial_peer_tcp_direct(
        &self,
        peer: MeshNodeAddress,
        endpoints: Vec<SocketAddr>,
    ) -> Result<bool, MeshRuntimeError> {
        if endpoints.is_empty() {
            return Ok(false);
        }
        if self.link_to_upgrade(&peer).is_none() {
            return Ok(true);
        }
        self.dial_direct_race(peer, None, Some(endpoints), None).tcp
            .unwrap_or_else(|| Err(dial::stopped()))
    }

    pub fn dial_direct_race(
        &self,
        peer: MeshNodeAddress,
        udp: Option<Vec<SocketAddr>>,
        tcp: Option<Vec<SocketAddr>>,
        within: Option<Duration>,
    ) -> DirectDialRace {
        self.run_blocking(self.dial_direct_race_async(peer, udp, tcp, within))
    }

    /// Race the selected direct transports on this mesh executor. The budget bounds admission
    /// and waiting here. An admitted leg has its own transport deadline and remains tracked.
    pub async fn dial_direct_race_async(
        &self,
        peer: MeshNodeAddress,
        udp: Option<Vec<SocketAddr>>,
        tcp: Option<Vec<SocketAddr>>,
        within: Option<Duration>,
    ) -> DirectDialRace {
        let deadline = within.map(|limit| tokio::time::Instant::now() + limit);
        let selected = (udp.is_some(), tcp.is_some());
        let race = self.dialer.run(deadline, self.dialer.clone().race(peer, udp, tcp, deadline, false));
        let result = match deadline {
            Some(at) => tokio::time::timeout_at(at, race).await.ok().flatten(),
            None => race.await,
        };
        result.unwrap_or_else(|| dial::unavailable_race(selected, self.dialer.stopped()))
    }

    /// Try a relay path after the direct race.
    pub fn dial_relay_fallback(&self, peer: MeshNodeAddress, within: Option<Duration>) -> bool {
        let owner = self.dialer.clone();
        let deadline = within.map(|limit| tokio::time::Instant::now() + limit);
        self.run_blocking(self.dialer.run(deadline, async move {
            owner.relay_fallback(peer, deadline).await
        })).unwrap_or(false)
    }

    /// Queue cached peers for policy-aware direct dials in batches.
    pub fn warm_rejoin(&self, targets: Vec<DirectDialTargets>, budget: Duration) {
        self.dialer.warm_rejoin(targets, budget);
    }

    pub fn queue_redial(&self, target: DirectDialTargets, budget: Duration) -> bool {
        self.dialer.queue_redial(target, budget)
    }

    #[cfg(feature = "test-hooks")]
    pub fn remember_udp_dial_hint_for_test(&self, peer: MeshNodeAddress, addr: SocketAddr) {
        self.network.remember_udp_dial_hints(peer, vec![addr]);
    }

    /// The UDP endpoints the peer book holds for `peer` (test-only: lets a test assert that a link
    /// formed over a local-class address left nothing position-dependent behind).
    #[cfg(feature = "test-hooks")]
    pub fn udp_dial_hints_for_test(&self, peer: &MeshNodeAddress) -> Vec<SocketAddr> {
        self.network.udp_dial_hints(peer)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn udp_upgrade_events(&self) -> tokio::sync::broadcast::Receiver<(MeshNodeAddress, UdpUpgradeEvent)> {
        self.dialer.upgrade_events()
    }

    /// R1a connection-quality ladder — establish the transport link(s) to a registry relay. When this
    /// relay is the bound rung-0 TCP anchor (dual-transport Auto), hold BOTH transports
    /// (`dial_relay_dual_transport`); otherwise today's single-transport `dial_at` to the UDP endpoint.
    /// The app's relay-dial sites call this in place of `dial_at` so the transport choice lives in one
    /// place. Idempotent / a no-op when the relay's link(s) are already up.
    pub fn autoconnect_network_node(
        &self,
        relay: MeshNodeAddress,
        udp_endpoint: SocketAddr,
        node_tcp_endpoint: Option<SocketAddr>,
    ) -> Result<(), MeshRuntimeError> {
        // QUIC for our hops: the relay over UDP only, whatever transport was bound at start.
        let tcp_anchor = self
            .dual_transport_relay_tcp
            .filter(|_| self.network.transport_preference() != TransportPreference::Quic);
        match (tcp_anchor, node_tcp_endpoint) {
            // This relay is the bound rung-0 TCP anchor → hold both A↔R transports.
            (Some(bound), Some(node_tcp)) if bound == node_tcp => {
                self.dial_relay_dual_transport(relay, udp_endpoint, node_tcp)
            }
            // Single transport (UDP-only Auto, Quic, or a non-anchor relay): today's
            // path. `dial_at` is a no-op when already linked.
            _ => {
                if self.has_link(&relay) {
                    return Ok(());
                }
                self.dial_at(relay, vec![udp_endpoint])
            }
        }
    }

    /// R1a — hold BOTH A↔R transport links to the rung-0 TCP anchor relay (STEP 2b-2 activation):
    ///  1. the **TCP base** (rung 0) synchronously — the relay's canonical Link (drives `has_link` /
    ///     send). The `Tcp` hop is dialed at the relay's TCP listener here. Skipped if the relay is
    ///     already linked.
    ///  2. an **additive UDP A↔R link** (rung 1) in the BACKGROUND — a SECOND Direct path to the same
    ///     relay at a DISTINCT neighbour (its `:443`), so `Network::upgrade_relay_transports` can climb
    ///     relayed peers onto UDP and fail back to TCP. Background because on a UDP-hostile path
    ///     this dial just times out WITHOUT touching the already-up TCP base. Idempotent (skipped if
    ///     the UDP transport path already exists). The produced Link is discarded — only the Direct PATH
    ///     it registers matters; the identity-keyed inbox is reused, never orphaned.
    ///
    /// See docs/decisions/connection-quality-ladder.md.
    pub fn dial_relay_dual_transport(
        &self,
        relay: MeshNodeAddress,
        udp_endpoint: SocketAddr,
        tcp_endpoint: SocketAddr,
    ) -> Result<(), MeshRuntimeError> {
        if !self.has_link(&relay) {
            let net = Arc::clone(&self.network);
            let links = Arc::clone(&self.links);
            let callbacks = self.callbacks.clone();
            let tasks = Arc::clone(&self.dialer.tasks);
            let tcp_base = self.run_blocking(self.dialer.run(None, async move {
                let link = net
                    .dial_over_transport(relay, &tcp_endpoint.to_string(), MeshInterfaceKind::Tcp)
                    .await
                    .map_err(|e| MeshRuntimeError::Dial(e.to_string()))?;
                register_link(link, &links, &callbacks, &tasks, true);
                Ok::<_, MeshRuntimeError>(())
            })).unwrap_or_else(|| Err(dial::stopped()));
            // No TCP base → the relay over UDP, the single-transport way. Returning the TCP error here
            // left a relay whose TCP would not come up never dialed at all, UDP included (stand
            // 2026-10-14: the PC relay from a contact's bundle became the TCP anchor by being the
            // first row with a TCP address; its TCP failed at once every tick, so the profile never
            // reached the relay and its contact stayed «searching»).
            if tcp_base.is_err() {
                return self.dial_at(relay, vec![udp_endpoint]);
            }
        }
        // Additive UDP A↔R link, off the calling thread (the mesh executor times it out on a UDP-hostile path
        // without blocking the autoconnect worker). One dial in flight per tick; the
        // `has_transport_path` guard stops re-dialing once it's up. Not when our hops are TCP.
        if self.network.transport_preference() == omni_network::TransportPreference::Tcp {
            return Ok(());
        }
        let net = Arc::clone(&self.network);
        self.dialer.tasks.spawn(None, async move {
            if !net.has_transport_path(&relay, MeshInterfaceKind::QuicOverUdp) {
                let _ = net
                    .dial_over_transport(relay, &udp_endpoint.to_string(), MeshInterfaceKind::QuicOverUdp)
                    .await;
            }
        });
        Ok(())
    }

    /// Send a media datagram to `peer` over its verified mesh Link (unreliable).
    pub fn send_media(&self, peer: MeshNodeAddress, payload: &[u8]) -> Result<(), MeshRuntimeError> {
        let link = self
            .links
            .lock()
            .get(&peer)
            .cloned()
            .ok_or(MeshRuntimeError::NoLink)?;
        // ONE POLL, INLINE — NOT `run_blocking`.
        //
        // The media engine calls this per packet from its own threads (the pacer; the RTCP built
        // inside the receive path, i.e. from the mesh pump's tokio task). `run_blocking` there would
        // block a tokio worker until another worker ran the send — and the send never actually
        // waits: path choice is a sync lock and quinn's `send_datagram` is synchronous. So the
        // future completes on its first poll; the runtime is entered only so tokio resources work if
        // an interface ever does await, and a still-pending send is handed to the runtime instead
        // of being waited for (a media datagram late is as good as lost). See
        // docs/bugs/media-rode-the-shells-timer.md.
        use std::future::Future as _;
        let _entered = self.runtime.enter();
        let outcome = {
            let mut send = std::pin::pin!(link.send_datagram(payload));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            send.as_mut().poll(&mut cx)
        };
        match outcome {
            std::task::Poll::Ready(result) => {
                result.map_err(|e| MeshRuntimeError::Send(e.to_string()))
            }
            std::task::Poll::Pending => {
                omni_network::media_order::note_deferred();
                let payload = payload.to_vec();
                self.runtime.spawn(async move {
                    let _ = link.send_datagram(&payload).await;
                });
                Ok(())
            }
        }
    }

    /// Send a small control datagram (remote input) to `peer` on two of its paths at once, so one
    /// path's hole does not stop it (`Link::send_datagram_on_two_paths`). One poll inline, as in
    /// [`Self::send_media`]; a send still pending is handed to the runtime and tried whole again
    /// there — a second copy the receiver drops by its counter.
    pub fn send_input(&self, peer: MeshNodeAddress, payload: &[u8]) -> Result<(), MeshRuntimeError> {
        let link = self
            .links
            .lock()
            .get(&peer)
            .cloned()
            .ok_or(MeshRuntimeError::NoLink)?;
        use std::future::Future as _;
        let _entered = self.runtime.enter();
        let outcome = {
            let mut send = std::pin::pin!(link.send_datagram_on_two_paths(payload));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            send.as_mut().poll(&mut cx)
        };
        match outcome {
            std::task::Poll::Ready(result) => result.map_err(|e| MeshRuntimeError::Send(e.to_string())),
            std::task::Poll::Pending => {
                omni_network::media_order::note_deferred();
                let payload = payload.to_vec();
                self.runtime.spawn(async move {
                    let _ = link.send_datagram_on_two_paths(&payload).await;
                });
                Ok(())
            }
        }
    }

    /// Send a reliable wire frame (chat / call-control envelope) to `peer` over
    /// its verified mesh Link.
    pub fn send_wire(&self, peer: MeshNodeAddress, payload: &[u8]) -> Result<(), MeshRuntimeError> {
        let link = self
            .links
            .lock()
            .get(&peer)
            .cloned()
            .ok_or(MeshRuntimeError::NoLink)?;
        let payload = payload.to_vec();
        self.run_blocking(async move {
            match tokio::time::timeout(RELIABLE_SEND_TIMEOUT, link.send(&payload)).await {
                Ok(result) => result.map_err(|e| MeshRuntimeError::Send(e.to_string())),
                Err(_) => Err(MeshRuntimeError::Send(format!(
                    "send_wire timed out after {RELIABLE_SEND_TIMEOUT:?} (no stream credit / dead transport)"
                ))),
            }
        })
    }

    /// Open a BULK stream of the service `tag` to `peer` over its verified mesh Link — the lane for
    /// file transfer, git, project content and the proxy.
    ///
    /// A dedicated ordered, flow-controlled stream on the peer's EXISTING connection: no second
    /// dial, no extra handshake, and it inherits whatever transport that connection currently rides
    /// (including a TCP listener it migrated onto). The transport supplies ordering and retransmission,
    /// so the caller streams straight through at constant memory — which is what makes
    /// multi-gigabyte files possible, unlike frame-by-frame sending where the receiver must hold
    /// out-of-order gaps in RAM.
    ///
    /// The service's tag is written first; its idle rule is applied to both halves and its opening
    /// deadline bounds the open. `NoLink` when the peer has no verified link; `Send` when no current
    /// path offers a bulk plane or the service is not registered. Callers treat both as "no mesh
    /// lane" and fall back.
    pub fn open_bulk_stream(&self, peer: MeshNodeAddress, tag: [u8; 4]) -> Result<OpenedBulkStream, MeshRuntimeError> {
        let service = self
            .bulk_services
            .get(&tag)
            .ok_or_else(|| MeshRuntimeError::Send(format!("no bulk service for tag {tag:?}")))?;
        let link = self
            .links
            .lock()
            .get(&peer)
            .cloned()
            .ok_or(MeshRuntimeError::NoLink)?;
        let timers = self.runtime.handle().clone();
        let rules = service.rules;
        let stop = self.bulk_services.stop_signal();
        let identity = self.bulk_services.identity().cloned();
        // The opening too: a peer that gave no stream credit (or never took the preface) held it
        // before the bounds applied. The service's open timeout is the caller's "no stream will come".
        self.run_blocking(async move {
            let direct = bulk_guard::open_bounded(link.open_bulk_stream(), &tag, &rules, &timers, Arc::clone(&stop)).await;
            match direct {
                Ok(opened) => Ok(opened),
                // No direct path at all: relays carry the stream, and the two ends run TLS over it
                // with identity proofs; the tag and the answer byte travel inside
                // (docs/decisions/bulk-services-through-relay.md). A direct path that failed or timed
                // out is not a reason to wait the whole opening deadline again through relays.
                Err(direct_error) if direct_error.kind() == std::io::ErrorKind::NotConnected => {
                    let Some(key) = identity else {
                        return Err(MeshRuntimeError::Send(direct_error.to_string()));
                    };
                    let opening = async {
                        let carried = bulk_guard::open_through_relay(link.open_relay_bulk_stream(), peer, bulk_guard::MAX_RELAYS - 1).await?;
                        omni_network::relayed_tls::secure_as_opener(carried, &key, &peer).await
                    };
                    bulk_guard::open_bounded(opening, &tag, &rules, &timers, stop)
                        .await
                        .inspect(|_| omni_network::diag_trace("bulk/relay-open", &format!("to={peer} tag={tag:?}")))
                        .map_err(|relay_error| MeshRuntimeError::Send(format!("{direct_error}; through relays: {relay_error}")))
                }
                Err(direct_error) => Err(MeshRuntimeError::Send(direct_error.to_string())),
            }
        })
    }

    /// Try to upgrade a TCP listener-carried peer onto direct UDP: "start reliable, then move to fast".
    ///
    /// Only meaningful while the peer is linked over its TCP listener; a peer already on UDP, or with no
    /// link at all, answers `false` and nothing happens. The upgrade never risks the live link —
    /// Add a verified UDP path to a peer currently using its TCP listener.
    pub fn upgrade_peer_to_udp(&self, peer: MeshNodeAddress, udp_endpoints: Vec<SocketAddr>) -> bool {
        if udp_endpoints.is_empty() || !self.links.lock().contains_key(&peer) {
            return false;
        }
        let net = Arc::clone(&self.network);
        self.run_blocking(self.dialer.run(None, async move {
            for udp in udp_endpoints {
                if net.upgrade_peer_to_udp(peer, udp).await {
                    return true;
                }
            }
            false
        })).unwrap_or(false)
    }

    /// Hold a 1:1 message for `to` in the durable store-and-forward layer and
    /// best-effort reconcile it there (P4 offline delivery). `ciphertext` is the
    /// already-E2E-encrypted wire-envelope bytes — opaque to the mesh. Held even
    /// with no path; anti-entropy delivers it once the recipient is reachable.
    /// feed_id is per-(from,to) directional; `seq` is the per-recipient monotone
    /// the CALLER persists (omni-storage `next_durable_seq`) so it survives restart.
    pub fn send_durable(
        &self,
        to: MeshNodeAddress,
        ciphertext: &[u8],
        seq: u64,
    ) -> Result<(), MeshRuntimeError> {
        let from = self.local_address;
        let feed_id = omni_network::direct_feed_id(&from, &to);
        let msg_id = u64::from_le_bytes(feed_id[8..16].try_into().expect("8 bytes")) ^ seq;
        let frame = DurableDataFrame {
            to,
            from,
            feed_id,
            seq,
            msg_id,
            ttl_secs: DURABLE_TTL_SECS,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: ciphertext.to_vec(),
            signature: Vec::new(), // signed by `Network::send_durable`
        };
        let network = Arc::clone(&self.network);
        self.run_blocking(async move {
            match tokio::time::timeout(RELIABLE_SEND_TIMEOUT, network.send_durable(frame)).await {
                Ok(result) => result.map_err(|e| MeshRuntimeError::Send(e.to_string())),
                Err(_) => Err(MeshRuntimeError::Send(format!(
                    "send_durable timed out after {RELIABLE_SEND_TIMEOUT:?} (no stream credit / dead transport)"
                ))),
            }
        })
    }

    /// True if a verified Link to `peer` exists AND is reachable (call before routing media). The
    /// `links` map membership alone is not enough: a relay-only peer's path can be re-added (autoconnect
    /// re-dial / transport upgrade) after the peer died, so we also require `peer_link_quality` to report
    /// a path — which, for a Relay best-path, is gated on proven-fresh end-to-end liveness. So a dead
    /// relay-reachable peer reads `has_link == false` (the honest connection-state invariant; the
    /// relay-presence-false-online fix). A Direct link is unaffected (always reachable while present).
    /// See docs/bugs/relay-presence-false-online-dead-peer.md.
    /// Open tunnel session `session` to `peer` over our link to it (direct or routed): its packets go
    /// as the link's datagrams (frames where a hop's datagram cannot hold them), and the packets of
    /// that session arriving from `peer` come to it. `client` — this end dials the inner connection.
    /// Replaces a session of the same id. Closed by [`close_tunnel`](Self::close_tunnel) (the inner
    /// connection then fails at once) or with the mesh.
    pub fn open_tunnel(
        &self,
        peer: MeshNodeAddress,
        session: TunnelSessionId,
        client: bool,
    ) -> Result<Arc<LinkTunnelSocket>, MeshRuntimeError> {
        let link = self
            .links
            .lock()
            .get(&peer)
            .cloned()
            .ok_or_else(|| MeshRuntimeError::Dial(format!("no link to {peer:?}")))?;
        let (queue, inbound) = tokio::sync::mpsc::channel(omni_network::link_tunnel::INBOUND_QUEUE_PACKETS);
        self.tunnel_routes.lock().insert((peer, session), queue);
        let mut prefix = TUNNEL_MAGIC.to_vec();
        prefix.extend_from_slice(&session);
        let _inside = self.runtime.enter();
        Ok(LinkTunnelSocket::start(
            link,
            prefix,
            inbound,
            omni_network::link_tunnel::TunnelPlane::Datagrams,
            client,
            omni_network::link_tunnel::TunnelImpairment::default(),
        ))
    }

    /// Close tunnel session `session` to `peer`: its packets are dropped from now on.
    pub fn close_tunnel(&self, peer: MeshNodeAddress, session: TunnelSessionId) {
        self.tunnel_routes.lock().remove(&(peer, session));
    }

    /// End tunnel session `session` to `peer`: `endpoint` closes at once with `reason`, and its packets
    /// are taken until the close is out and drained. Cut off together with the close, the endpoint
    /// stopped before it sent it, and the other side kept a dead session until its idle limit
    /// (docs/bugs/one-shot-notices-lost.md).
    pub fn end_tunnel(&self, peer: MeshNodeAddress, session: TunnelSessionId, endpoint: tunnel_quinn::Endpoint, reason: &[u8]) {
        endpoint.close(0u32.into(), reason);
        let routes = Arc::clone(&self.tunnel_routes);
        self.runtime.spawn(async move {
            let _ = tokio::time::timeout(TUNNEL_CLOSE_DRAIN, endpoint.wait_idle()).await;
            routes.lock().remove(&(peer, session));
        });
    }

    /// How many tunnel sessions are open (the trace, the tests).
    pub fn open_tunnel_count(&self) -> usize {
        self.tunnel_routes.lock().len()
    }

    /// The inner QUIC endpoint over a tunnel socket, on this mesh's runtime: mutual TLS with `own` and
    /// only the peer certificate of `peer_fingerprint` (`server` — the exit's end). See
    /// `omni_network::link_tunnel::tunnel_endpoint`.
    pub fn tunnel_endpoint(
        &self,
        socket: Arc<LinkTunnelSocket>,
        own: &TunnelIdentity,
        peer_fingerprint: [u8; 32],
        server: bool,
        idle: Duration,
    ) -> Result<tunnel_quinn::Endpoint, MeshRuntimeError> {
        let _inside = self.runtime.enter();
        tunnel_endpoint(socket, own, peer_fingerprint, server, idle).map_err(|e| MeshRuntimeError::Runtime(format!("tunnel endpoint: {e}")))
    }

    /// Run `future` on this mesh's runtime (the tunnel's streams live there).
    pub fn spawn<F>(&self, future: F) -> JoinHandle<F::Output>
    where
        F: std::future::Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.runtime.spawn(future)
    }

    /// See [`omni_network::Network::take_direct_upgrade_turn`].
    pub fn take_direct_upgrade_turn(&self, peer: &MeshNodeAddress) -> bool {
        self.network.take_direct_upgrade_turn(peer)
    }

    /// Whether we still hold `peer`'s link. It is let go before `on_peer_down` is called, so a frame
    /// of it handled later (it waited in the queue) can tell that the link it came on is gone.
    pub fn holds_link(&self, peer: &MeshNodeAddress) -> bool {
        self.links.lock().contains_key(peer)
    }

    pub fn has_link(&self, peer: &MeshNodeAddress) -> bool {
        self.links.lock().contains_key(peer) && self.network.peer_link_quality(peer).is_some()
    }

    /// Quality of the current best path to `peer` — `Direct` vs `Relay { hops }` — or
    /// None if there is no path. Finer than `has_link` (binary); lets the shell render an
    /// honest per-contact link state ("online — direct" vs "online — via N hops").
    /// See docs/decisions/omni-network-model.md (honest connection-state surface).
    pub fn peer_link_quality(&self, peer: &MeshNodeAddress) -> Option<MeshLinkQuality> {
        self.network.peer_link_quality(peer)
    }

    /// Whether some path to `peer` answers right now (`None` — no path): a call's «network
    /// up / down» (docs/decisions/media-on-a-flaky-path.md).
    pub fn peer_path_answering(&self, peer: &MeshNodeAddress) -> Option<bool> {
        self.network.peer_path_answering(peer)
    }

    /// Применить смену контроллера перегрузки на живом меше: пересобрать конфиги интерфейсов и
    /// закрыть соединения, которые едут на прежнем. Возвращает число закрытых соединений.
    ///
    /// Нужно вместо перезапуска меша — тот сносит дискавери, анонсы и проброс порта и стоит больше
    /// минуты без связи (замер 2026-08-31).
    pub fn refresh_congestion_control(&self) -> std::io::Result<usize> {
        self.network.refresh_congestion_control()
    }

    /// The node the best path to `peer` goes through (`None` when direct or unlinked). See omni-network
    /// `Network::peer_relay_node`.
    pub fn peer_relay_node(&self, peer: &MeshNodeAddress) -> Option<MeshNodeAddress> {
        self.network.peer_relay_node(peer)
    }

    /// The transport of the best path to `peer` (R1a) — distinguishes a TCP-relay (rung 0) from a
    /// UDP-relay (rung 1), which `peer_link_quality` collapses to the same `Relay { hops }`.
    pub fn peer_best_transport(&self, peer: &MeshNodeAddress) -> Option<MeshInterfaceKind> {
        self.network.peer_best_transport(peer)
    }

    /// Факты живого линка: адрес соединения и ИЗМЕРЕННЫЙ транспортом RTT.
    /// См. `omni_network::Network::peer_link_facts`.
    pub fn peer_link_facts(&self, peer: &MeshNodeAddress) -> Option<MeshPeerLinkFacts> {
        self.network.peer_link_facts(peer)
    }

    /// Whether `peer`'s best path is the native `Tcp` hop rather than UDP — the honest
    /// `direct:tcp`/`relay:tcp` distinction from `direct:udp`. A `Tcp` hop and a UDP path can sit
    /// side by side; the BEST path decides.
    pub fn peer_on_tcp_listener(&self, peer: &MeshNodeAddress) -> bool {
        self.network.peer_on_tcp_listener(peer)
    }

    /// Whether `peer`'s best path rides the `Tcp` hop either way — our dial or its. The honest
    /// transport label for both ends (`Network::peer_through_tcp_listener`).
    pub fn peer_through_tcp_listener(&self, peer: &MeshNodeAddress) -> bool {
        self.network.peer_through_tcp_listener(peer)
    }

    /// This node's AutoNAT reachability verdict (Unknown / Reachable / Unreachable):
    /// whether a fresh peer can dial us directly. Feeds the node-state ("online &
    /// reachable" vs "online, behind NAT") of the honest connection-state surface.
    pub fn reachability_state(&self) -> MeshReachabilityState {
        self.network.reachability_state()
    }

    /// The WAN candidate AutoNAT has confirmed externally reachable (a verifier dialed it back), if
    /// any. The app advertises THIS to a contact instead of an unconfirmed UPnP/reflexive guess —
    /// so the peer dials a port we proved is open, not a phantom. См. connectivity-upgrade-via-peer-relay.md.
    pub fn confirmed_reachable_endpoint(&self) -> Option<SocketAddr> {
        self.network.reachable_address()
    }

    /// Snapshot the last-good DIRECT endpoint per peer for the warm-rejoin cache (G3): `(node,
    /// endpoint)` pairs the app persists (omni-storage `mesh_peer_book`) and, on the next start,
    /// re-dials via `dial_at` before LAN/UPnP/rendezvous discovery completes. Relay-only peers are
    /// skipped. See docs/decisions/omni-network-model.md (D7).
    pub fn snapshot_peer_book(&self) -> Vec<(MeshNodeAddress, String, MeshInterfaceKind)> {
        self.network.snapshot_peer_book()
    }

    /// The per-(group, sender node) feed id for the app (see `omni_network::FeedId`): our feed in
    /// the group, under the node this profile runs as.
    pub fn group_feed_id_for(
        domain: &str,
        group_id: &str,
        sender_pub: &str,
        sender_node: &MeshNodeAddress,
    ) -> [u8; 16] {
        omni_network::group_feed_id(domain, group_id, sender_pub, sender_node)
    }

    /// Subscribe to a group's synthetic mesh destination (G3): inbound durable
    /// frames addressed to it are delivered to the app's on_wire path, and each
    /// newly stored frame is gossip-pushed once to `members` with live paths.
    /// Call BEFORE `import_durable_rows` at start so persisted group frames
    /// re-deliver. Re-subscribing replaces the member push set.
    /// The nodes trusted to carry our 1:1 frames: our own devices and our contacts'. See
    /// omni-network `Network::set_durable_carriers`.
    pub fn set_durable_carriers(&self, carriers: std::collections::HashSet<MeshNodeAddress>) {
        self.network.set_durable_carriers(carriers);
    }

    pub fn subscribe_group_destination(
        &self,
        group_id: &str,
        members: Vec<MeshNodeAddress>,
    ) {
        self.network
            .subscribe_group_destination(omni_network::group_destination_address(group_id), members);
    }

    pub fn unsubscribe_group_destination(&self, group_id: &str) {
        self.network
            .unsubscribe_group_destination(&omni_network::group_destination_address(group_id));
    }

    /// Publish one entry of a group feed (chat or ops) into the durable layer:
    /// stored locally, gossip-pushed to linked co-members, healed everywhere else
    /// by anti-entropy. `feed_id`/`seq` come from the app (seq is the persisted
    /// per-feed monotone); `ciphertext` is the opaque feed-item JSON.
    pub fn send_group_durable(
        &self,
        group_id: &str,
        feed_id: [u8; 16],
        seq: u64,
        ciphertext: &[u8],
    ) -> Result<(), MeshRuntimeError> {
        let frame = DurableDataFrame {
            to: omni_network::group_destination_address(group_id),
            from: self.local_address,
            feed_id,
            seq,
            msg_id: omni_network::group_msg_id(&feed_id, seq),
            ttl_secs: DURABLE_TTL_SECS,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: ciphertext.to_vec(),
            signature: Vec::new(), // signed by `Network::send_durable`
        };
        let network = Arc::clone(&self.network);
        self.run_blocking(async move {
            match tokio::time::timeout(RELIABLE_SEND_TIMEOUT, network.send_durable(frame)).await {
                Ok(result) => result.map_err(|e| MeshRuntimeError::Send(e.to_string())),
                Err(_) => Err(MeshRuntimeError::Send(format!(
                    "send_group_durable timed out after {RELIABLE_SEND_TIMEOUT:?} (no stream credit / dead transport)"
                ))),
            }
        })
    }

    /// Snapshot the store-and-forward durable frames we hold for others, as
    /// `(feed_id, seq, wire, handled)` rows for the app to persist (omni-storage) so
    /// they survive a restart. The runtime owns the wire encode/decode so omni-app
    /// deals only with opaque bytes. P4 durable persistence.
    pub fn export_durable_rows(&self) -> Vec<(Vec<u8>, i64, Vec<u8>, bool)> {
        self.network
            .export_durable()
            .into_iter()
            .map(|frame| {
                let feed_id = frame.feed_id.to_vec();
                let seq = frame.seq as i64;
                let handled = self.network.durable_frame_handled(&frame.feed_id, frame.seq);
                let wire = omni_network::NetworkFrame::DurableData(frame).encode_to_wire();
                (feed_id, seq, wire, handled)
            })
            .collect()
    }

    /// The frames the app has handled and the store no longer holds, as `(feed_id, seq, expires_at)`:
    /// persisted with `export_durable_rows`.
    pub fn export_durable_done_rows(&self) -> Vec<(Vec<u8>, i64, i64)> {
        self.network
            .export_durable_done()
            .into_iter()
            .map(|(feed, seq, expires_at)| (feed.to_vec(), seq as i64, expires_at as i64))
            .collect()
    }

    /// Put `export_durable_done_rows` back at startup.
    pub fn import_durable_done_rows(&self, rows: Vec<(Vec<u8>, i64, i64)>) {
        self.network.restore_durable_done(
            rows.into_iter().filter_map(|(feed, seq, expires_at)| Some((feed.try_into().ok()?, seq as u64, expires_at as u64))),
        );
    }

    /// Changes when `export_durable_rows` would give something else; costs no copy of a frame.
    pub fn durable_export_marks(&self) -> u64 {
        self.network.durable_export_marks()
    }

    /// Restore persisted durable-frame wire blobs and their handled marks into the store at
    /// startup. Best-effort: an undecodable blob is skipped. P4 durable persistence.
    pub fn import_durable_rows(&self, rows: Vec<(Vec<u8>, bool)>) {
        let frames: Vec<(omni_network::DurableDataFrame, bool)> = rows
            .into_iter()
            .filter_map(
                |(wire, handled)| match omni_network::NetworkFrame::decode_from_wire(&wire) {
                    Ok(omni_network::NetworkFrame::DurableData(frame)) => Some((frame, handled)),
                    _ => None,
                },
            )
            .collect();
        self.network.restore_durable_handled(
            frames.iter().filter(|(_, handled)| *handled).map(|(f, _)| (f.feed_id, f.seq)),
        );
        self.network.import_durable(frames.into_iter().map(|(frame, _)| frame).collect());
    }

    /// Stop the dispatcher + background loops. Drop completes teardown.
    pub fn shutdown(&self) {
        self.dialer.stop();
        self.network.set_tcp_listen_port(0);
        // Adopted connections close when the cancelled futures drop. Drain those tasks
        // before taking down the dispatchers and the registered connections.
        self.run_blocking(async {
            self.dialer.drained().await;
            self.network.close_interfaces().await;
        });
        self.links.lock().clear();
        self.network.shutdown();
        for handle in self.background.lock().drain(..) {
            handle.abort();
        }
        // Abort the inbound bulk streams too: one still waiting for its tag, or one whose handler is
        // queued for the blocking pool, must not start against a stopped profile's database.
        self.bulk_services.shutdown();
    }
}

impl Drop for MeshRuntime {
    fn drop(&mut self) {
        self.shutdown();
        // Take the runtime out and shut it down in the BACKGROUND (does not wait for tasks to finish).
        // Letting the `Runtime` field drop normally would block the caller until every in-flight
        // `spawn_blocking` task returned — e.g. a relay reconnect stuck in a 10 s blocking connect to a
        // dead relay — which is what froze app close. Tasks are already aborted by `shutdown()` above.
        // SAFETY: we are in `drop`; `self.runtime` is never touched again after this take.
        unsafe { std::mem::ManuallyDrop::take(&mut self.runtime) }.shutdown_background();
    }
}

/// Derive a peer's NodeAddress from its Ed25519 identity signing public key
/// (32 bytes) — the same key shared in `PrekeyBundleV1`.
pub fn node_address_from_ed25519_pubkey(
    pubkey_bytes: [u8; 32],
) -> Result<MeshNodeAddress, MeshRuntimeError> {
    let verifying = ed25519_dalek::VerifyingKey::from_bytes(&pubkey_bytes)
        .map_err(|e| MeshRuntimeError::InvalidPubkey(e.to_string()))?;
    Ok(MeshNodeAddress::from_pubkey(&verifying))
}

/// Register the Link a dial at endpoints produced. Over an existing ROUTED link only a direct path
/// counts: the dial falls back to the route when the endpoints do not answer, and re-registering that
/// would report a dial that reached nothing. A direct one is registered — its hello goes down the
/// direct path, which is what an invite's pairing waited for.
fn register_dialed_link(
    link: Link,
    over_a_route: bool,
    owner: &dial::Dialer,
) -> Result<(), MeshRuntimeError> {
    let peer = link.destination();
    if over_a_route && !matches!(owner.network.peer_link_quality(&peer), Some(MeshLinkQuality::Direct)) {
        return Err(MeshRuntimeError::Dial(
            "the endpoints did not answer; the peer stays on its route".to_string(),
        ));
    }
    register_link(link, &owner.links, &owner.callbacks, &owner.tasks, true);
    Ok(())
}

fn register_link(
    link: Link, links: &LinkMap, callbacks: &MeshCallbacks, tasks: &dial::DialTasks, dialed_by_us: bool,
) {
    let link = Arc::new(link);
    let peer = link.destination();
    if !tasks.while_running(|| {
        links.lock().insert(peer, Arc::clone(&link));
    }) {
        return;
    }

    // App handshake: on link-up, send the app-provided hello as the first
    // reliable frame (the peer reads it as the first `on_wire` frame). Done in
    // the async context here — never blocks the caller.
    if let Some(make_hello) = &callbacks.make_hello {
        let hello = make_hello(peer, dialed_by_us);
        if !hello.is_empty() {
            let hello_link = Arc::clone(&link);
            tasks.spawn(None, async move {
                let _ = hello_link.send(&hello).await;
            });
        }
    }

    // Reliable wire plane (chat / call-control) — only pumped when a handler
    // is installed; otherwise reliable frames are left unread (no silent drop).
    if let Some(on_wire) = callbacks.on_wire.clone() {
        let wire_link = Arc::clone(&link);
        tasks.spawn(None, async move {
            while let Ok(bytes) = wire_link.recv().await {
                // Diagnostic bracket (OMNI_TRACE_FILE): a `pump/frame` with no matching
                // `pump/frame-done` = the app callback HUNG on this frame (the live stand's
                // receive-death signature); `pump/exit` = the inbox closed under us.
                omni_network::diag_trace(
                    "pump/frame",
                    &format!(
                        "peer={peer:?} len={} tid={:?}",
                        bytes.len(),
                        std::thread::current().id()
                    ),
                );
                on_wire(peer, bytes);
                omni_network::diag_trace("pump/frame-done", &format!("peer={peer:?}"));
            }
            omni_network::diag_trace("pump/exit", &format!("peer={peer:?}"));
        });
    }

    // Unreliable media plane.
    let on_media = Arc::clone(&callbacks.on_media);
    tasks.spawn(None, async move {
        while let Ok(bytes) = link.recv_datagram().await {
            on_media(peer, bytes);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::OsRng;
    use std::sync::mpsc;
    use std::time::Instant;

    /// Blind audit 2026-11-10: the queue to the app's single wire thread had no bound, so a peer
    /// sending faster than the app handles filled the memory. Past its budget a frame is handed back
    /// (a durable one is then answered «retry»), and room comes back as the thread takes frames.
    #[test]
    fn the_queue_to_the_wire_thread_takes_no_more_than_its_budget() {
        let (queue, rx) = OnWireQueue::new();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let frame = vec![0u8; 1024 * 1024];
        let fits = ON_WIRE_QUEUE_BYTES_MAX / frame.len();
        for _ in 0..fits {
            assert!(queue.push((peer, frame.clone(), None)).is_ok());
        }
        assert!(queue.push((peer, frame.clone(), None)).is_err(), "past the byte budget");
        let (_, taken, _) = rx.recv().unwrap();
        queue.counts().taken(taken.len());
        assert!(queue.push((peer, frame.clone(), None)).is_ok(), "a frame taken frees its room");
        while let Ok((_, taken, _)) = rx.try_recv() {
            queue.counts().taken(taken.len());
        }
        for _ in 0..ON_WIRE_QUEUE_FRAMES_MAX {
            assert!(queue.push((peer, Vec::new(), None)).is_ok());
        }
        assert!(queue.push((peer, Vec::new(), None)).is_err(), "past the frame budget");

        // The wire thread holds only the counts: once the queue goes, its channel closes and the
        // thread ends (holding a sender, it never did, nor let go of the app's open database).
        let counts = queue.counts();
        drop(queue);
        while rx.try_recv().is_ok() {}
        assert!(rx.recv().is_err(), "the channel closes");
        drop(counts);
    }

    fn fresh_key_bytes() -> [u8; 32] {
        SigningKey::generate(&mut OsRng).to_bytes()
    }

    /// Runs the TCP listener budget over `cycles` AutoNAT cycles and returns which ones probed.
    fn tcp_listener_probe_pattern(already_confirmed: impl Fn(usize) -> bool, cycles: usize) -> Vec<bool> {
        let mut skips_left = 0;
        (0..cycles)
            .map(|cycle| {
                let (probe, next) = next_tcp_listener_reconfirm_step(already_confirmed(cycle), skips_left);
                skips_left = next;
                probe
            })
            .collect()
    }

    #[test]
    fn an_unconfirmed_tcp_listener_is_probed_every_single_cycle() {
        // Nothing can be advertised until the TCP listener answers, so this is the one case where the full
        // cadence is the point. A backoff here would only delay the first confirmation.
        assert_eq!(tcp_listener_probe_pattern(|_| false, 5), vec![true; 5]);
    }

    #[test]
    fn a_confirmed_tcp_listener_is_rechecked_only_once_every_few_cycles() {
        let pattern = tcp_listener_probe_pattern(|_| true, 2 + 2 * TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS as usize);

        assert!(pattern[0], "the first cycle has no budget yet and must probe");
        let skipped = TCP_DOOR_RECONFIRM_SKIPPED_INTERVALS as usize;
        assert!(
            pattern[1..=skipped].iter().all(|probe| !probe),
            "a confirmed, unchanged TCP listener must not be re-probed for {skipped} cycles: {pattern:?}"
        );
        assert!(pattern[skipped + 1], "and then re-checked: {pattern:?}");
        // Never off for good: a UPnP lease can lapse and a NAT can remap.
        assert!(
            pattern.iter().filter(|probe| **probe).count() >= 2,
            "{pattern:?}"
        );
    }

    #[test]
    fn a_tcp_listener_candidate_that_changed_is_probed_immediately_mid_budget() {
        // `already_confirmed` compares the CONFIRMED address with the CURRENT candidate, so a UPnP
        // remap reads as false here — and must cut the skip budget short rather than wait it out.
        let pattern = tcp_listener_probe_pattern(|cycle| cycle != 3, 6);

        assert!(pattern[0], "{pattern:?}");
        assert!(!pattern[1], "still inside the budget: {pattern:?}");
        assert!(pattern[3], "the candidate moved: {pattern:?}");
        assert!(
            pattern[4],
            "an interrupted budget starts over rather than resuming: {pattern:?}"
        );
    }

    /// The maintenance loops used to sleep EXACTLY 20 s, which is a fingerprint by itself. Two things
    /// have to hold for the jitter to actually remove the metronome: it must stay inside the announce
    /// TTL, and it must be re-drawn per cycle — a constant per-node offset would just shift the beat.
    #[test]
    fn jittered_stays_in_bounds_and_varies_between_draws() {
        let base = DEFAULT_ANNOUNCE_INTERVAL;
        let max = base + base * IDLE_LOOP_JITTER_PERCENT / 100;
        let draws: Vec<Duration> = (0..64).map(|_| jittered(base)).collect();

        for draw in &draws {
            assert!(
                *draw >= base && *draw <= max,
                "draw {draw:?} outside [{base:?}, {max:?}] — a beat may outlive the announce TTL"
            );
        }
        assert!(
            draws.iter().collect::<std::collections::HashSet<_>>().len() > 1,
            "every draw identical — that is a shifted metronome, not jitter"
        );
        // A zero-length base has no room to jitter; it must not panic (modulo by zero).
        assert_eq!(jittered(Duration::ZERO), Duration::ZERO);
    }

    #[tokio::test]
    async fn select_transports_binds_one_udp_carrier() {
        use omni_network::InterfaceKind;
        let key = SigningKey::from_bytes(&fresh_key_bytes());
        let udp_bind: SocketAddr = "127.0.0.1:0".parse().unwrap();

        // A client binds the single native UDP transport; the TCP hop is a separate interface created in
        // `start()`, so the policy only picks which hop is preferred, never the transport set.
        let client = select_transports(udp_bind, false, omni_network::ServerNamePolicy::Standard, &key).unwrap();
        assert_eq!(client.len(), 1);
        assert_eq!(client[0].kind(), InterfaceKind::QuicOverUdp);

        // A relay server (our own infra, standard server name) binds the same single UDP transport.
        let relay_server =
            select_transports(udp_bind, true, omni_network::ServerNamePolicy::Standard, &key).unwrap();
        assert_eq!(relay_server.len(), 1, "relay server binds a single transport");
        assert_eq!(relay_server[0].kind(), InterfaceKind::QuicOverUdp);
    }

    #[test]
    fn build_advertised_addresses_decouples_advertise_from_bind() {
        let lan: Ipv4Addr = "192.168.0.12".parse().unwrap();
        let v6: Ipv6Addr = "2606:4700::1111".parse().unwrap();
        let bind: SocketAddr = "0.0.0.0:5000".parse().unwrap();
        let upnp: SocketAddr = "203.0.113.7:6000".parse().unwrap();

        // IPv4-only (proven path): advertise the LAN v4 at the bound port — NOT the bind
        // addr. With no UPnP that's exactly [lan:port], matching the old `vec![quic_addr]`.
        assert_eq!(
            build_advertised_addresses(Some(lan), None, 4444, bind, None),
            vec![SocketAddr::new(IpAddr::V4(lan), 4444)],
        );
        assert_eq!(
            build_advertised_addresses(Some(lan), None, 4444, bind, Some(upnp)),
            vec![SocketAddr::new(IpAddr::V4(lan), 4444), upnp],
        );
        // Dual-stack: advertise BOTH the LAN v4 and the global v6 at the bound port (+ UPnP).
        assert_eq!(
            build_advertised_addresses(Some(lan), Some(v6), 4444, bind, Some(upnp)),
            vec![
                SocketAddr::new(IpAddr::V4(lan), 4444),
                SocketAddr::new(IpAddr::V6(v6), 4444),
                upnp,
            ],
        );
        // No route: a socket on all addresses has nothing to name — never `0.0.0.0` (this test
        // used to lock that in; docs/bugs/quic-stays-bound-to-the-old-interface.md).
        assert!(build_advertised_addresses(None, None, 4444, bind, None).is_empty());
        let unspecified_v6: SocketAddr = "[::]:5000".parse().unwrap();
        assert!(build_advertised_addresses(None, None, 4444, unspecified_v6, None).is_empty());
        // An explicit bind names its own address.
        let explicit: SocketAddr = "192.168.0.40:5000".parse().unwrap();
        assert_eq!(build_advertised_addresses(None, None, 4444, explicit, None), vec![explicit]);
        // Same-host (bound to loopback): only loopback reaches it — never the LAN address the route
        // names, nor a mapping.
        let loopback: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        assert_eq!(
            build_advertised_addresses(Some(lan), Some(v6), 4444, loopback, Some(upnp)),
            vec![loopback],
        );
    }

    #[test]
    fn local_endpoints_publish_only_a_private_lan_address() {
        // A non-loopback QUIC socket: only a private LAN address may become the published endpoint.
        let quic: SocketAddr = "203.0.113.1:5000".parse().unwrap();
        let at = |ip: &str| SocketAddr::new(ip.parse::<Ipv4Addr>().unwrap().into(), 5000);
        assert_eq!(
            local_endpoints_from(quic, Some("10.0.0.5".parse().unwrap()), None, false, false).0,
            vec![at("10.0.0.5")],
        );
        assert_eq!(
            local_endpoints_from(quic, Some("192.168.1.5".parse().unwrap()), None, false, false).0,
            vec![at("192.168.1.5")],
        );
        // WAN, loopback, link-local and CGNAT are not this network's LAN address: publish nothing.
        for rejected in ["8.8.8.8", "127.0.0.1", "169.254.1.1", "100.64.0.1"] {
            assert!(
                local_endpoints_from(quic, Some(rejected.parse().unwrap()), None, false, false)
                    .0
                    .is_empty(),
                "{rejected} is not a private LAN address",
            );
        }
        assert!(local_endpoints_from(quic, None, None, false, false).0.is_empty());

        // TCP follows the same local address, and only when the listener is on and has a port.
        let lan: Ipv4Addr = "192.168.1.5".parse().unwrap();
        let (_, tcp) = local_endpoints_from(quic, Some(lan), Some(8443), true, false);
        assert_eq!(
            tcp,
            vec![SocketAddr::new(lan.into(), 8443)],
        );
        assert!(local_endpoints_from(quic, Some(lan), Some(8443), false, false).1.is_empty());
        assert!(local_endpoints_from(quic, Some(lan), None, true, false).1.is_empty());
    }

    #[test]
    fn local_endpoints_from_loopback_bound_uses_loopback_for_tcp() {
        // The LAN hint is ignored: a loopback-bound socket is reached at loopback only.
        let quic: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let (udp, tcp) = local_endpoints_from(
            quic,
            Some("8.8.8.8".parse().unwrap()),
            Some(8443),
            true,
            true,
        );
        assert_eq!(udp, vec![quic]);
        assert_eq!(tcp, vec!["127.0.0.1:8443".parse().unwrap()]);
    }

    #[test]
    fn local_endpoints_from_loopback_bound_needs_the_test_flag() {
        // A product mesh (flag false) bound to loopback publishes nothing, whatever the LAN hint.
        let quic: SocketAddr = "127.0.0.1:5000".parse().unwrap();
        let private: Ipv4Addr = "192.168.1.5".parse().unwrap();
        assert_eq!(
            local_endpoints_from(quic, Some(private), Some(8443), true, false),
            (Vec::new(), Vec::new()),
        );
        // The test flag (true) gives the bound loopback as before.
        let (udp, tcp) = local_endpoints_from(quic, Some(private), Some(8443), true, true);
        assert_eq!(udp, vec!["127.0.0.1:5000".parse().unwrap()]);
        assert_eq!(tcp, vec!["127.0.0.1:8443".parse().unwrap()]);
    }

    #[test]
    fn nat_pmp_requests_and_responses_round_trip() {
        // The public-address request is the fixed 2-byte probe.
        assert_eq!(nat_pmp::external_address_request(), [0, 0]);
        // Public-address response: IP on result 0; non-zero result / wrong op / truncated → None.
        let addr_ok = [0u8, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 7];
        assert_eq!(
            nat_pmp::parse_external_address_response(&addr_ok),
            Some(Ipv4Addr::new(203, 0, 113, 7))
        );
        let addr_err = [0u8, 128, 0, 1, 0, 0, 0, 1, 203, 0, 113, 7]; // result code 1
        assert_eq!(nat_pmp::parse_external_address_response(&addr_err), None);
        let addr_wrong_op = [0u8, 129, 0, 0, 0, 0, 0, 1, 203, 0, 113, 7];
        assert_eq!(nat_pmp::parse_external_address_response(&addr_wrong_op), None);
        assert_eq!(nat_pmp::parse_external_address_response(&[0, 128]), None);

        // Map request encodes op + internal/external ports + lifetime big-endian (3600 = 0x0E10).
        assert_eq!(
            nat_pmp::map_udp_request(0x1234, 0x5678, 3600),
            [0, 1, 0, 0, 0x12, 0x34, 0x56, 0x78, 0, 0, 0x0E, 0x10]
        );
        // The TCP map request is identical but op = 2 (the direct-TCP listener's NAT-PMP fallback).
        assert_eq!(
            nat_pmp::map_tcp_request(0x1234, 0x5678, 3600),
            [0, 2, 0, 0, 0x12, 0x34, 0x56, 0x78, 0, 0, 0x0E, 0x10]
        );
        // Map response: external port on result 0 + matching internal + matching op; else None.
        let map_ok = [0u8, 129, 0, 0, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_UDP, 0x1234), Some(0x9ABC));
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_UDP, 0x0001), None); // wrong internal
        // A UDP response (op 129) must NOT satisfy a TCP map (expects op 130), and vice versa.
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_TCP, 0x1234), None);
        let map_tcp_ok = [0u8, 130, 0, 0, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_tcp_ok, nat_pmp::OP_MAP_TCP, 0x1234), Some(0x9ABC));
        assert_eq!(nat_pmp::parse_map_response(&map_tcp_ok, nat_pmp::OP_MAP_UDP, 0x1234), None);
        let map_err = [0u8, 129, 0, 2, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_err, nat_pmp::OP_MAP_UDP, 0x1234), None); // result code 2
        assert_eq!(nat_pmp::parse_map_response(&[0, 129], nat_pmp::OP_MAP_UDP, 1), None);
    }

    // Test helper: the return tuple bundles the callbacks + their capture channels.
    #[allow(clippy::type_complexity)]
    fn recording_callbacks(
        hello: Vec<u8>,
    ) -> (
        MeshCallbacks,
        mpsc::Receiver<(MeshNodeAddress, Vec<u8>)>,
        mpsc::Receiver<(MeshNodeAddress, Vec<u8>)>,
    ) {
        let (wire_tx, wire_rx) = mpsc::channel::<(MeshNodeAddress, Vec<u8>)>();
        let (media_tx, media_rx) = mpsc::channel::<(MeshNodeAddress, Vec<u8>)>();
        let callbacks = MeshCallbacks {
            on_wire: Some(Arc::new(move |peer, bytes| {
                let _ = wire_tx.send((peer, bytes));
            })),
            on_durable_wire: None,
            on_media: Arc::new(move |peer, bytes| {
                let _ = media_tx.send((peer, bytes));
            }),
            make_hello: Some(Arc::new(move |_peer, _| hello.clone())),
            on_peer_down: None,
            on_dht_proxy_request: None,
            on_dht_bootstrap_request: None,
            after_inbound: None,
        };
        (callbacks, wire_rx, media_rx)
    }

    /// The mesh comes back on the port of its previous run when it is free, and on any port when it
    /// is not — a restart must keep the address peers remember, and must never fail on it.
    #[test]
    fn mesh_takes_the_preferred_port_when_free_and_any_port_when_taken() {
        // A port that is free right now: bind, read it, let go.
        let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.preferred_quic_port = Some(free);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("mesh starts on the free preferred port");
        assert_eq!(mesh.quic_addr().port(), free, "the preferred port, not a random one");

        // Negative half: that port is now held (by this mesh), so a second mesh asking for it must
        // still start — elsewhere — instead of failing or sharing the socket.
        let mut second = MeshConfig::same_host(fresh_key_bytes());
        second.preferred_quic_port = Some(free);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let other = MeshRuntime::start(second, callbacks).expect("a taken preferred port is not fatal");
        assert_ne!(other.quic_addr().port(), free, "a held port is never shared");

        other.shutdown();
        mesh.shutdown();
    }

    /// The TCP hop is dialed, not bound at start, so a transport switch is always made in place — it
    /// never asks for a mesh restart, whether or not the relay's TCP anchor answers.
    #[test]
    fn a_transport_switch_is_made_in_place_and_the_tcp_hop_is_always_present() {
        let dead = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.relay_tcp_endpoint = Some(dead);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("a dead relay is not fatal");
        assert!(
            mesh.network.has_interface(MeshInterfaceKind::Tcp),
            "the Tcp hop exists to dial with, whatever the relay answers"
        );

        mesh.switch_transport_policy(omni_types::TransportPolicy::Tcp, Default::default());
        assert_eq!(mesh.transport_preference(), TransportPreference::Tcp);
        mesh.switch_transport_policy(omni_types::TransportPolicy::Auto, Default::default());
        assert_eq!(mesh.transport_preference(), TransportPreference::Auto);
        mesh.shutdown();
    }

    /// A relay's TCP listener (the `OMNI_TCP_LISTEN` address) serves the mesh's `TcpHopInterface` to
    /// a client that dials it, so a UDP-throttled client reaches the relay over TCP.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_relay_tcp_listener_accepts_a_clients_tcp_hop() {
        let relay_hop = TcpHopInterface::new(
            &SigningKey::from_bytes(&fresh_key_bytes()),
            "relay-hop",
        )
        .expect("relay hop");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind probe");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let _serve = serve_relay_tcp_listener(Arc::clone(&relay_hop), addr)
            .await
            .expect("the relay listener binds");

        let client_hop =
            TcpHopInterface::new(&SigningKey::from_bytes(&fresh_key_bytes()), "client-hop")
                .expect("client hop");
        let neighbor = tokio::time::timeout(
            Duration::from_secs(10),
            client_hop.connect_endpoint(&addr.to_string()),
        )
        .await
        .expect("connect within time")
        .expect("client dials the relay's TCP hop");
        client_hop
            .send_frame(&neighbor, b"over-the-relay-tcp-listener")
            .await
            .expect("send");
        let (_, got) = tokio::time::timeout(Duration::from_secs(10), relay_hop.recv_frame())
            .await
            .expect("frame within time")
            .expect("relay receives");
        assert_eq!(got, b"over-the-relay-tcp-listener");
    }

    /// A node whose preferred TCP listener port is taken still has a `Tcp` interface to dial a relay or a
    /// peer with — the hop is created regardless of whether its own listener binds.
    #[test]
    fn a_node_whose_tcp_listen_port_is_taken_still_has_a_tcp_hop() {
        let held = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let taken = held.local_addr().unwrap().port();
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.tcp_listen_port = Some(taken);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("a taken TCP listener port is not fatal");
        assert!(
            mesh.network.has_interface(MeshInterfaceKind::Tcp),
            "the Tcp hop exists to dial with even after the preferred TCP listener bind failed"
        );
        mesh.shutdown();
    }

    /// The transport switch no longer recomputes (and the deleted restart no longer remakes) the TCP
    /// anchor: a mesh started under `Quic` must still dial the relay at its TCP ENDPOINT after a
    /// switch to `Tcp`, not fall back to `dial_at` against the relay's UDP port.
    #[test]
    fn a_quic_start_switched_to_tcp_dials_the_relay_at_its_tcp_endpoint() {
        let relay_key = SigningKey::from_bytes(&fresh_key_bytes());
        let relay_addr = node_address_from_ed25519_pubkey(relay_key.verifying_key().to_bytes())
            .expect("relay address");
        // A free loopback port for the relay's TCP listener (bound by `serve_relay_tcp_listener`).
        let tcp_addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();

        let relay_rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (relay_hop, _relay_network) = {
            let _guard = relay_rt.enter();
            let hop = TcpHopInterface::new(&relay_key, "relay-tcp").expect("relay hop");
            let network = Arc::new(Network::new(
                relay_key,
                vec![Arc::clone(&hop) as Arc<dyn Interface>],
            ));
            network.start();
            (hop, network)
        };
        relay_rt
            .block_on(serve_relay_tcp_listener(Arc::clone(&relay_hop), tcp_addr))
            .expect("the relay's TCP listener binds");

        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.transport_policy = omni_types::TransportPolicy::Quic;
        config.relay_tcp_endpoint = Some(tcp_addr);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("mesh starts under Quic");

        mesh.switch_transport_policy(omni_types::TransportPolicy::Tcp, Default::default());
        // Under Tcp preference `dial_at(udp_endpoint)` would dial TCP to the UDP port; the anchor dial
        // must instead use the relay's TCP endpoint.
        mesh.autoconnect_network_node(
            relay_addr,
            "127.0.0.1:9".parse().unwrap(),
            Some(tcp_addr),
        )
        .expect("the relay dials over the Tcp hop");
        assert!(
            mesh.has_link(&relay_addr),
            "the switched mesh linked to the relay over its TCP listener"
        );
        mesh.shutdown();
    }

    /// A relay SERVER whose `OMNI_TCP_LISTEN` address is already taken must not announce or map a
    /// dead TCP listener: the relay listener is bound before anything is announced, so a failed bind leaves
    /// the relay with no TCP listener port exactly like a normal node whose TCP listener bind failed.
    #[test]
    fn a_relay_whose_bridge_address_is_taken_has_no_tcp_listener() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = held.local_addr().unwrap();
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.relay_tcp_listen = Some(taken);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("a taken listener port is not fatal");
        assert_eq!(
            mesh.tcp_listen_port(),
            None,
            "a relay whose listener port could not be bound has no TCP listener to announce"
        );
        assert!(
            mesh.network.has_interface(MeshInterfaceKind::Tcp),
            "the relay still has a Tcp hop to dial with"
        );
        assert!(
            mesh.mapped_tcp_external_endpoint().is_none(),
            "no TCP listener port means nothing for UPnP to map"
        );
        mesh.shutdown();
    }

    /// A relay server deliberately dials with the standard server name, so a client-side change must
    /// not reach its TCP hop.
    #[test]
    fn a_relay_server_ignores_set_server_name_policy() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let relay_addr = probe.local_addr().unwrap();
        drop(probe);
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.relay_tcp_listen = Some(relay_addr);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("relay starts");
        assert_eq!(
            mesh.tcp_listen_port(),
            Some(relay_addr.port()),
            "the relay serves its listener as its TCP listener"
        );

        mesh.set_server_name_policy(&omni_types::TlsServerName::Random);
        let hop = mesh.tcp_hop.as_ref().expect("the relay has a TCP hop");
        assert!(
            matches!(hop.server_name_policy(), omni_network::ServerNamePolicy::Standard),
            "a relay server keeps the standard server name whatever the client asks for"
        );
        mesh.shutdown();
    }

    /// A client's server-name change reaches BOTH TLS carriers live: the TCP hop and the UDP QUIC
    /// transport resolve the policy per dial, so no restart is needed.
    #[test]
    fn a_client_applies_the_server_name_to_both_tls_carriers() {
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.tls_server_name =
            omni_types::TlsServerName::Custom("first.example.com".into());
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("mesh starts");
        let first = omni_network::ServerNamePolicy::Custom("first.example.com".into());
        assert_eq!(
            mesh.tcp_hop.as_ref().expect("client has a TCP hop").server_name_policy(),
            first
        );
        assert_eq!(
            mesh.udp_transport.as_ref().expect("client has a UDP transport").server_name_policy(),
            first
        );

        mesh.set_server_name_policy(&omni_types::TlsServerName::Custom(
            "second.example.com".into(),
        ));
        let second = omni_network::ServerNamePolicy::Custom("second.example.com".into());
        assert_eq!(
            mesh.tcp_hop.as_ref().expect("client has a TCP hop").server_name_policy(),
            second
        );
        assert_eq!(
            mesh.udp_transport.as_ref().expect("client has a UDP transport").server_name_policy(),
            second
        );
        mesh.shutdown();
    }

    /// The TCP listener comes back on the previous run's port when it is free, and on any port when it is
    /// taken — the TCP twin of the QUIC test above.
    #[test]
    fn the_tcp_listener_takes_the_preferred_port_when_free_and_any_port_when_taken() {
        let free = std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.preferred_tcp_listen_port = Some(free);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let mesh = MeshRuntime::start(config, callbacks).expect("mesh starts");
        assert_eq!(mesh.tcp_listen_port(), Some(free), "the preferred TCP listener port, not a random one");

        // Negative half: held by the first mesh, so the second one's TCP listener lands elsewhere.
        let mut second = MeshConfig::same_host(fresh_key_bytes());
        second.preferred_tcp_listen_port = Some(free);
        let (callbacks, _wire, _media) = recording_callbacks(b"hello".to_vec());
        let other = MeshRuntime::start(second, callbacks).expect("a taken TCP listener port is not fatal");
        let other_port = other.tcp_listen_port().expect("a TCP listener on some port");
        assert_ne!(other_port, free, "a held TCP listener port is never shared");

        other.shutdown();
        mesh.shutdown();
    }

    /// Two mesh runtimes on one host discover each other via multicast, dial,
    /// and exchange BOTH planes over the single verified Link: an unreliable
    /// media datagram and a reliable wire frame (chat / call-control) — the
    /// "one channel, all data" path the app rides. Skips gracefully if the host
    /// has no multicast-capable adapter.
    #[test]
    fn two_runtimes_discover_dial_and_exchange_both_planes() {
        let alice_key = fresh_key_bytes();
        let bob_key = fresh_key_bytes();

        let alice_hello = b"mesh-hello-alice".to_vec();
        let bob_hello = b"mesh-hello-bob".to_vec();
        let (mut alice_cb, alice_wire_rx, _alice_media_rx) = recording_callbacks(alice_hello.clone());
        let (mut bob_cb, bob_wire_rx, bob_media_rx) = recording_callbacks(bob_hello.clone());
        // Who brought the link up reaches the hello maker: the app sends its hello unasked only on a
        // link of its own or to a peer it knows.
        let (flag_tx, flag_rx) = mpsc::channel::<(&'static str, bool)>();
        for (callbacks, who, hello) in [(&mut alice_cb, "alice", alice_hello.clone()), (&mut bob_cb, "bob", bob_hello.clone())] {
            let flag_tx = flag_tx.clone();
            callbacks.make_hello = Some(Arc::new(move |_peer, dialed_by_us| {
                let _ = flag_tx.send((who, dialed_by_us));
                hello.clone()
            }));
        }

        let alice = MeshRuntime::start(MeshConfig::same_host(alice_key), alice_cb)
            .expect("alice mesh starts");
        let bob =
            MeshRuntime::start(MeshConfig::same_host(bob_key), bob_cb).expect("bob mesh starts");

        let bob_address = bob.node_address();

        // Wait for Alice to discover Bob via multicast announce (best-effort —
        // skip if no multicast adapter, mirroring omni-network's own tests).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut dialed = false;
        let mut last_error = None;
        while Instant::now() < deadline {
            match alice.dial(bob_address) {
                Ok(()) => {
                    dialed = true;
                    break;
                }
                Err(error) => last_error = Some(error),
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if !dialed {
            eprintln!("SKIP: multicast discovery unavailable on this host (last dial: {last_error:?})");
            return;
        }

        // Media plane: send continuously like an audio stream (~20 ms). Early
        // packets may race ahead of Bob's inbound Link registration and drop —
        // media is loss-tolerant — so keep sending and assert one arrives. This
        // also confirms the Link is fully up on both sides.
        let media = vec![0x42u8; 160];
        let mut media_received = None;
        let media_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < media_deadline {
            alice
                .send_media(bob_address, &media)
                .expect("alice sends media");
            if let Ok(pair) = bob_media_rx.recv_timeout(Duration::from_millis(20)) {
                media_received = Some(pair);
                break;
            }
        }
        let (media_from, media_got) =
            media_received.expect("bob receives a media datagram within 5s");
        assert_eq!(media_from, alice.node_address());
        assert_eq!(media_got, media);

        // App handshake: each side sent its hello on link-up; assert the peer
        // received it as the first reliable frame.
        let (bob_hello_from, bob_hello_got) = bob_wire_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("bob receives alice's hello within 5s");
        assert_eq!(bob_hello_from, alice.node_address());
        assert_eq!(bob_hello_got, alice_hello);

        let (alice_hello_from, alice_hello_got) = alice_wire_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("alice receives bob's hello within 5s");
        assert_eq!(alice_hello_from, bob_address);
        assert_eq!(alice_hello_got, bob_hello);
        let mut flags: Vec<(&str, bool)> = flag_rx.try_iter().collect();
        flags.sort();
        assert_eq!(flags, vec![("alice", true), ("bob", false)], "alice dialed, bob accepted");

        // Wire plane: a subsequent reliable frame is delivered in order after
        // the hello (no retry — reliable, ordered, same Link).
        let chat = b"chat-hello-over-mesh".to_vec();
        alice
            .send_wire(bob_address, &chat)
            .expect("alice sends wire frame");
        let (wire_from, wire_got) = bob_wire_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("bob receives the chat frame within 5s");
        assert_eq!(wire_from, alice.node_address());
        assert_eq!(wire_got, chat);

        alice.shutdown();
        bob.shutdown();
    }

    #[test]
    fn the_detached_udp_leg_keeps_frame_delivery_live_after_the_tcp_winner_returns() {
        let (alice_cb, alice_wire, _alice_media) = recording_callbacks(Vec::new());
        let (bob_cb, bob_wire, _bob_media) = recording_callbacks(Vec::new());
        let alice = Arc::new(MeshRuntime::start(MeshConfig::same_host(fresh_key_bytes()), alice_cb).unwrap());
        let bob = MeshRuntime::start(MeshConfig::same_host(fresh_key_bytes()), bob_cb).unwrap();
        let (alice_node, bob_node) = (alice.node_address(), bob.node_address());
        let bob_tcp = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), bob.tcp_listen_port().unwrap());

        let (entered, udp_entered) = tokio::sync::oneshot::channel();
        let (release, proceed) = tokio::sync::oneshot::channel();
        let (registered, udp_registered) = tokio::sync::oneshot::channel();
        *alice.dialer.udp_gate.lock() = Some(dial::UdpLegGate { entered, proceed, registered });

        let bob_udp = bob.quic_addr();
        let mesh_worker = Arc::clone(&alice);
        let race = alice.spawn(async move {
            mesh_worker.dial_direct_race_async(
                bob_node, Some(vec![bob_udp]), Some(vec![bob_tcp]), Some(Duration::from_secs(8)),
            ).await
        });
        let race = alice.runtime.block_on(race).unwrap();
        let mut udp_entered = udp_entered;
        assert_eq!(udp_entered.try_recv(), Ok(()));
        assert!(matches!(race.tcp, Some(Ok(true))));
        assert!(matches!(race.udp, Some(Err(_))));
        assert_eq!(alice.peer_best_transport(&bob_node), Some(MeshInterfaceKind::Tcp));

        alice.send_wire(bob_node, b"via TCP").unwrap();
        assert_eq!(bob_wire.recv_timeout(Duration::from_secs(10)).unwrap(), (alice_node, b"via TCP".to_vec()));
        bob.send_wire(alice_node, b"TCP reply").unwrap();
        assert_eq!(alice_wire.recv_timeout(Duration::from_secs(10)).unwrap(), (bob_node, b"TCP reply".to_vec()));

        release.send(()).unwrap();
        alice.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), udp_registered).await
                .expect("the detached UDP dial completes").expect("the UDP path was verified");
        });
        assert!(alice.route_peer_over_udp(&bob_node), "close the TCP hop to force a UDP send");
        assert_eq!(alice.peer_best_transport(&bob_node), Some(MeshInterfaceKind::QuicOverUdp));
        alice.send_wire(bob_node, b"via UDP").unwrap();
        assert_eq!(bob_wire.recv_timeout(Duration::from_secs(10)).unwrap(), (alice_node, b"via UDP".to_vec()));
        bob.send_wire(alice_node, b"UDP reply").unwrap();
        assert_eq!(alice_wire.recv_timeout(Duration::from_secs(10)).unwrap(), (bob_node, b"UDP reply".to_vec()));
        assert!(alice.canonical_inbox_is_live(&bob_node));
        assert_eq!(alice.pending_outbound_challenges(), 0);
        alice.shutdown();
        bob.shutdown();
    }

    #[test]
    fn local_endpoints_are_the_bound_loopback_for_a_same_host_mesh() {
        let (callbacks, _wire, _media) = recording_callbacks(Vec::new());
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.local_loopback_for_test = true;
        let runtime = MeshRuntime::start(config, callbacks)
            .expect("same-host mesh starts");
        assert!(runtime.quic_addr().ip().is_loopback());
        // A bound listener with direct-TCP policy on is enough; no external candidate is needed.
        let tcp_port = runtime.tcp_listen_port().expect("a same-host mesh has a TCP listener");
        let (udp, tcp) = runtime.local_endpoints();
        assert_eq!(udp, vec![runtime.quic_addr()]);
        assert_eq!(
            tcp,
            vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), tcp_port)],
        );
        runtime.shutdown();
    }

    #[test]
    fn a_loopback_bound_product_mesh_publishes_no_local_endpoint() {
        let (callbacks, _wire, _media) = recording_callbacks(Vec::new());
        // The product default: same_host leaves local_loopback_for_test false.
        let config = MeshConfig::same_host(fresh_key_bytes());
        let runtime = MeshRuntime::start(config, callbacks)
            .expect("same-host mesh starts");
        assert!(runtime.quic_addr().ip().is_loopback());
        assert_eq!(runtime.local_endpoints(), (Vec::new(), Vec::new()));
        runtime.shutdown();
    }

    #[test]
    fn local_endpoints_is_empty_when_direct_is_disallowed() {
        let (callbacks, _wire, _media) = recording_callbacks(Vec::new());
        let mut config = MeshConfig::same_host(fresh_key_bytes());
        config.local_loopback_for_test = true;
        let runtime = MeshRuntime::start(config, callbacks)
            .expect("same-host mesh starts");
        assert!(!runtime.local_endpoints().0.is_empty(), "the flag yields a local endpoint");
        runtime.set_allow_direct_punch(false);
        assert_eq!(runtime.local_endpoints(), (Vec::new(), Vec::new()));
        runtime.shutdown();
    }

    /// Friend-exit stage 2: a tunnel session rides an ordinary link beside the app's traffic. The inner
    /// QUIC carries a stream both ways intact while the app's frames still reach its handler; a packet
    /// of a session not open here reaches neither the app's frame nor its media handler (and opens
    /// nothing); a closed session takes no more packets. Dialed by address — no multicast needed.
    #[test]
    fn a_tunnel_session_rides_a_link_beside_the_app_and_strange_sessions_are_dropped() {
        const PROBE: &[u8] = b"tunnel session probe";
        let (alice_cb, _alice_wire, _alice_media) = recording_callbacks(b"hello-a".to_vec());
        let (mut bob_cb, bob_wire, bob_media) = recording_callbacks(b"hello-b".to_vec());
        let (wire_processed, wire_probe) = mpsc::channel();
        let (media_processed, media_probe) = mpsc::channel();
        bob_cb.after_inbound = Some(Arc::new(move |plane, peer, bytes| {
            if bytes.starts_with(&TUNNEL_MAGIC) && bytes.get(TUNNEL_PREFIX_LEN..) == Some(PROBE) {
                let processed = match plane {
                    TunnelPlane::Frames => &wire_processed,
                    TunnelPlane::Datagrams => &media_processed,
                };
                processed.send((peer, bytes.to_vec())).expect("report the processed probe");
            }
        }));
        // This pair dials by address, independently of the crate's multicast tests.
        let mut alice_config = MeshConfig::same_host(fresh_key_bytes());
        let mut bob_config = MeshConfig::same_host(fresh_key_bytes());
        alice_config.multicast_loopback = false;
        bob_config.multicast_loopback = false;
        let alice = MeshRuntime::start(alice_config, alice_cb).expect("alice mesh starts");
        let bob = MeshRuntime::start(bob_config, bob_cb).expect("bob mesh starts");
        let (alice_node, bob_node) = (alice.node_address(), bob.node_address());
        let bob_at = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), bob.quic_addr().port());
        alice.dial_at(bob_node, vec![bob_at]).expect("alice dials bob by address");
        let (from, hello) = bob_wire.recv_timeout(Duration::from_secs(5)).expect("bob's app gets the hello");
        assert_eq!((from, hello.as_slice()), (alice_node, &b"hello-a"[..]));

        let session = [7_u8; 8];
        let alice_end = alice.open_tunnel(bob_node, session, true).expect("alice opens the session");
        let bob_end = bob.open_tunnel(alice_node, session, false).expect("bob opens the session");
        let (alice_id, bob_id) = (TunnelIdentity::generate().unwrap(), TunnelIdentity::generate().unwrap());
        let client = alice.tunnel_endpoint(alice_end, &alice_id, bob_id.fingerprint(), false, Duration::from_secs(10)).unwrap();
        let server = bob.tunnel_endpoint(bob_end, &bob_id, alice_id.fingerprint(), true, Duration::from_secs(10)).unwrap();
        let (release_echo, echo_released) = tokio::sync::oneshot::channel();
        let echo = bob.spawn(async move {
            let connection = server.accept().await.expect("incoming").await.expect("handshake on bob");
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let got = recv.read_to_end(1 << 20).await.unwrap();
            send.write_all(&got).await.unwrap();
            send.finish().unwrap();
            // Keep the server connection alive until Alice has read the reply.
            echo_released.await.expect("Alice releases the echo server");
        });
        let payload: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        let sent = payload.clone();
        let asking = alice.spawn(async move {
            let connection = client.connect(TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME).unwrap().await.expect("handshake on alice");
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            send.write_all(&sent).await.unwrap();
            send.finish().unwrap();
            recv.read_to_end(1 << 20).await.unwrap()
        });
        let waiter = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let back = waiter.block_on(async { tokio::time::timeout(Duration::from_secs(10), asking).await }).expect("in time").unwrap();
        assert_eq!(back, payload, "the stream came back intact through the tunnel");

        alice.send_wire(bob_node, b"chat beside the tunnel").expect("an app frame");
        let (from, chat) = bob_wire.recv_timeout(Duration::from_secs(5)).expect("the app frame reaches the app");
        assert_eq!((from, chat.as_slice()), (alice_node, &b"chat beside the tunnel"[..]));
        release_echo.send(()).expect("the echo server is waiting");
        waiter.block_on(echo).expect("the echo server finishes");

        let probe = |id: TunnelSessionId| [TUNNEL_MAGIC.as_slice(), &id, PROBE].concat();
        let stranger = probe([9; 8]);
        let stranger_frame = (alice_node, stranger);
        alice.send_wire(bob_node, &stranger_frame.1).expect("send an unknown session frame");
        assert_eq!(wire_probe.recv_timeout(Duration::from_secs(5)).expect("Bob processes the frame"), stranger_frame);
        // Media is unreliable. Resend only while waiting for the receiver to process a probe.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            alice.send_media(bob_node, &stranger_frame.1).expect("send an unknown session datagram");
            match media_probe.recv_timeout(Duration::from_millis(100)) {
                Ok(processed) => {
                    assert_eq!(processed, stranger_frame);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(error) => panic!("Bob processes the unknown session datagram: {error}"),
            }
        }
        assert_eq!(bob_wire.try_recv(), Err(mpsc::TryRecvError::Empty), "the app gets no unknown session frame");
        assert_eq!(bob_media.try_recv(), Err(mpsc::TryRecvError::Empty), "the app gets no unknown session datagram");
        assert_eq!(bob.open_tunnel_count(), 1, "and it opened nothing");

        bob.close_tunnel(alice_node, session);
        assert_eq!(bob.open_tunnel_count(), 0);
        let closed = probe(session);
        alice.send_wire(bob_node, &closed).expect("send a closed session frame");
        assert_eq!(wire_probe.recv_timeout(Duration::from_secs(5)).expect("Bob processes the closed session frame"), (alice_node, closed));
        assert_eq!(bob_wire.try_recv(), Err(mpsc::TryRecvError::Empty), "the app gets no closed session frame");
        assert_eq!(bob.open_tunnel_count(), 0);
        alice.shutdown();
        bob.shutdown();
    }

    /// A bulk service handed to `start` is pumping and reachable at once: an opened stream of its
    /// tag reaches the registered handler over a real loopback pair, and the handler's answer comes
    /// back on the same stream.
    #[test]
    fn an_inbound_bulk_stream_reaches_the_registered_service_handler() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        const TAG: [u8; 4] = *b"TST1";
        let (alice_cb, _alice_wire, _alice_media) = recording_callbacks(b"hello-a".to_vec());
        let (bob_cb, bob_wire, _bob_media) = recording_callbacks(b"hello-b".to_vec());
        let seen = Arc::new(parking_lot::Mutex::new(None::<(MeshNodeAddress, Vec<u8>)>));
        let seen_handler = Arc::clone(&seen);
        let registration = BulkServiceRegistration {
            tag: TAG,
            rules: BulkServiceRules { idle: None, ..BulkServiceRules::default() },
            handler: BulkServiceHandler::Async(Arc::new(move |peer, mut stream| {
                let seen = Arc::clone(&seen_handler);
                Box::pin(async move {
                    let mut got = [0_u8; 5];
                    stream.recv.read_exact(&mut got).await.expect("the handler reads the request");
                    stream.send.write_all(&got).await.expect("the handler answers");
                    stream.send.flush().await.expect("the answer goes out");
                    *seen.lock() = Some((peer, got.to_vec()));
                })
            })),
        };
        // The opener needs the service's rules too, so both ends register it; only bob's handler runs.
        let mut alice_config = MeshConfig::same_host(fresh_key_bytes());
        alice_config.bulk_services = vec![registration.clone()];
        let mut bob_config = MeshConfig::same_host(fresh_key_bytes());
        bob_config.bulk_services = vec![registration];
        let alice = MeshRuntime::start(alice_config, alice_cb).expect("alice mesh starts");
        let bob = MeshRuntime::start(bob_config, bob_cb).expect("bob mesh starts");
        let (alice_node, bob_node) = (alice.node_address(), bob.node_address());
        let bob_at = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), bob.quic_addr().port());
        alice.dial_at(bob_node, vec![bob_at]).expect("alice dials bob by address");
        // Bob's link is up once his app receives alice's hello; only then can his pump route a stream.
        bob_wire.recv_timeout(Duration::from_secs(5)).expect("bob's link is up");

        let mut opened = alice.open_bulk_stream(bob_node, TAG).expect("a bulk stream of the registered service");
        let waiter = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        waiter.block_on(async {
            opened.send.write_all(b"hello").await.expect("the request goes out");
            opened.send.flush().await.expect("the request flushes");
            let mut back = [0_u8; 5];
            tokio::time::timeout(Duration::from_secs(10), opened.recv.read_exact(&mut back))
                .await
                .expect("the handler answers in time")
                .expect("the answer arrives");
            assert_eq!(&back, b"hello");
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.lock().is_none() {
            assert!(Instant::now() < deadline, "the registered handler ran");
            std::thread::sleep(Duration::from_millis(20));
        }
        let (from, got) = seen.lock().clone().expect("the handler reported");
        assert_eq!(from, alice_node);
        assert_eq!(got, b"hello");
        alice.shutdown();
        bob.shutdown();
    }

    /// A refused inbound bulk stream reaches the opener as the in-band `Busy` answer over a real
    /// loopback QUIC pair, not as a reset: the send half is finished before it is dropped.
    #[test]
    fn a_busy_bulk_answer_reaches_the_opener_over_a_loopback_pair() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt as _;
        const TAG: [u8; 4] = *b"BUSY";
        struct ClearBudget;
        impl Drop for ClearBudget {
            fn drop(&mut self) {
                super::clear_bulk_budget_overrides_for_tests();
            }
        }
        let _lock = super::bulk_guard::budget_test_lock_blocking();
        // One proxy place, so the second stream is refused without opening 32 of them.
        super::override_bulk_budget_for_tests(BulkBudgetClass::Proxy, 1, 1, 0);
        let _budget = ClearBudget;
        let (alice_cb, _alice_wire, _alice_media) = recording_callbacks(b"hello-a".to_vec());
        let (bob_cb, bob_wire, _bob_media) = recording_callbacks(b"hello-b".to_vec());
        let started = Arc::new(AtomicUsize::new(0));
        let handler_started = Arc::clone(&started);
        let registration = BulkServiceRegistration {
            tag: TAG,
            rules: BulkServiceRules {
                idle: None,
                budget: BulkBudgetClass::Proxy,
                first_request: Duration::from_secs(60),
                ..BulkServiceRules::default()
            },
            handler: BulkServiceHandler::Async(Arc::new(move |_peer, _stream| {
                let started = Arc::clone(&handler_started);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    // Hold the place until the mesh stops.
                    std::future::pending::<()>().await;
                })
            })),
        };
        // The opener needs the service's rules too; only bob's handler runs. Discovery is off: the
        // pair is dialed by address, and the crate's other loopback tests must not meet these nodes
        // through multicast while they run in parallel.
        let mut alice_config = MeshConfig::same_host(fresh_key_bytes());
        alice_config.multicast_loopback = false;
        alice_config.bulk_services = vec![registration.clone()];
        let mut bob_config = MeshConfig::same_host(fresh_key_bytes());
        bob_config.multicast_loopback = false;
        bob_config.bulk_services = vec![registration];
        let alice = MeshRuntime::start(alice_config, alice_cb).expect("alice mesh starts");
        let bob = MeshRuntime::start(bob_config, bob_cb).expect("bob mesh starts");
        let bob_node = bob.node_address();
        let bob_at = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), bob.quic_addr().port());
        alice.dial_at(bob_node, vec![bob_at]).expect("alice dials bob by address");
        bob_wire.recv_timeout(Duration::from_secs(5)).expect("bob's link is up");

        let held = alice.open_bulk_stream(bob_node, TAG).expect("the one bulk place");
        let deadline = Instant::now() + Duration::from_secs(10);
        while started.load(Ordering::SeqCst) < 1 {
            assert!(Instant::now() < deadline, "the place is taken by a running handler");
            std::thread::sleep(Duration::from_millis(5));
        }

        let mut refused = alice.open_bulk_stream(bob_node, TAG).expect("the stream opens; the service answers Busy");
        let waiter = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        waiter.block_on(async {
            let mut byte = [0_u8; 1];
            let error = tokio::time::timeout(Duration::from_secs(10), refused.recv.read(&mut byte))
                .await
                .expect("the refusal is answered instead of hanging")
                .expect_err("the stream is refused");
            assert!(is_bulk_busy(&error), "the opener sees Busy over the loopback pair, not a reset: {error}");
        });
        drop(held);
        alice.shutdown();
        bob.shutdown();
    }

    /// Blind audit 2026-11-11, M4: past the last pause a frame still held is offered at that pause;
    /// one the network let go is given up.
    #[test]
    fn a_durable_frame_answered_retry_is_offered_for_as_long_as_it_is_held() {
        let last = DURABLE_RETRY_DELAYS.len();
        assert_eq!(durable_retry_delay(0, false), Some(DURABLE_RETRY_DELAYS[0]));
        assert_eq!(durable_retry_delay(last - 1, false), DURABLE_RETRY_DELAYS.last().copied());
        assert_eq!(durable_retry_delay(last, true), DURABLE_RETRY_DELAYS.last().copied(), "held: offered again");
        assert_eq!(durable_retry_delay(last + 100, true), DURABLE_RETRY_DELAYS.last().copied());
        assert_eq!(durable_retry_delay(last, false), None, "let go: given up");
    }

    /// V-05: a durable frame counts as handled only when the app says so. One the app could not take
    /// yet (`Retry`) stays unhandled — out of the export that restores our high-water, so no holder
    /// drops it — and is offered again after the pause; answered `Handled`, it is marked.
    #[test]
    fn a_durable_frame_the_app_answers_retry_is_offered_again_and_marked_only_when_handled() {
        let (alice_cb, _alice_wire, _alice_media) = recording_callbacks(b"hello-a".to_vec());
        let (mut bob_cb, _bob_wire, _bob_media) = recording_callbacks(b"hello-b".to_vec());
        let (offer_tx, offer_rx) = mpsc::channel::<Vec<u8>>();
        let offers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        bob_cb.on_durable_wire = Some(Arc::new(move |_peer, bytes, done| {
            let first = offers.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let _ = offer_tx.send(bytes);
            done(if first { MeshDurableOutcome::Retry } else { MeshDurableOutcome::Handled });
        }));
        let alice = MeshRuntime::start(MeshConfig::same_host(fresh_key_bytes()), alice_cb).expect("alice mesh starts");
        let bob = MeshRuntime::start(MeshConfig::same_host(fresh_key_bytes()), bob_cb).expect("bob mesh starts");
        let bob_address = bob.node_address();

        let deadline = Instant::now() + Duration::from_secs(5);
        while alice.dial(bob_address).is_err() {
            if Instant::now() > deadline {
                eprintln!("SKIP: multicast discovery unavailable on this host");
                return;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        // The link is verified on both sides once the hellos have crossed; until then bob does not
        // admit a durable frame, so send until the first offer arrives.
        let first = (0..50)
            .find_map(|_| {
                let _ = alice.send_durable(bob_address, b"offline-message", 1);
                offer_rx.recv_timeout(Duration::from_millis(200)).ok()
            })
            .expect("bob's app is offered the durable frame");
        assert_eq!(first, b"offline-message");
        assert!(bob.export_durable_rows().is_empty(), "answered Retry: not handled, not exported");
        assert_eq!(bob.network.durable_in_flight(), 1, "and still on its way through the app, counted (L1)");

        let again = offer_rx
            .recv_timeout(DURABLE_RETRY_DELAYS[0] + Duration::from_secs(3))
            .expect("offered again after the first pause");
        assert_eq!(again, b"offline-message");
        let deadline = Instant::now() + Duration::from_secs(2);
        while bob.export_durable_rows().is_empty() {
            assert!(Instant::now() < deadline, "answered Handled: marked and exported");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The frame is marked first and let go of right after: under load the count is seen a moment
        // before it drops.
        while bob.network.durable_in_flight() != 0 {
            assert!(Instant::now() < deadline, "settled");
            std::thread::sleep(Duration::from_millis(20));
        }

        alice.shutdown();
        bob.shutdown();
    }
}
