// QUIC over UDP — primary point-to-point Interface implementation.
// См. docs/architecture/networking-overlay.md §«Interface abstraction».
//
// Phase α-1 (2026-05-26): updated с production-grade additions:
// - Identity-derived TLS cert (via cert::derive_cert_from_signing_key) —
//   deterministic cert per identity, no random rcgen
// - **Outbound dials также spawn'ят recv loop** (раньше только incoming
//   имели recv loop — fix F2 из spike-results)
// - Custom verifier на client side остаётся AcceptAny (по design'у —
//   identity verification отдельно через challenge-response, см. cert.rs)
//
// Identity verification (challenge-response after handshake) — это
// Phase α-2 deliverable. Сейчас QuicOverUdpInterface обеспечивает только
// encrypted channel; trust gating живёт layer выше.

use crate::cert::derive_cert_from_signing_key;
use crate::inbound_limits::{AuthState, ConnCaps, Slot, AUTH_DEADLINE, MAX_INBOUND_CONNS, MAX_INBOUND_CONNS_PER_SOURCE};
use crate::interface::{BulkStream, Interface, InterfaceId, InterfaceKind, NeighborId};
use crate::stun_socket::StunSocket;
use crate::tcp_trace::{tcp_trace, trace_enabled};
use async_trait::async_trait;
use bytes::Bytes;
use ed25519_dalek::SigningKey;
use omni_net_primitives::bdp_cap::BdpCapSnapshot;
use omni_net_primitives::{bind_quic_udp_socket, omni_client_config_for, omni_server_config_for, TransportKind};
use parking_lot::Mutex as SyncMutex;
use quinn::{Endpoint, EndpointConfig, Runtime, TokioRuntime};
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex as AsyncMutex};

/// How long a peer's new bulk stream may take to say [`BULK_STREAM_PREFACE`]. The preface is read
/// before the stream reaches the bulk workers and their caps, and a peer that opened streams and
/// never sent it held a task each for as long as the connection lived (blind audit 2026-11-12,
/// pass 15).
const BULK_PREFACE_LIMIT: Duration = Duration::from_secs(10);
/// How long a peer's uni-stream (one reliable frame, at most 64 KiB) may take to arrive whole.
const UNI_STREAM_READ_LIMIT: Duration = Duration::from_secs(30);

/// Marks a QUIC bi-stream as belonging to the BULK plane (attachment transfer). Written by the
/// opener before any payload and verified by the acceptor, so a bi-stream opened for anything else
/// is rejected rather than mis-read as transfer data.
const BULK_STREAM_PREFACE: [u8; 4] = *b"OMNB";

/// From this many handshakes under way at once, an address that has not shown it receives our packets
/// is asked to (QUIC Retry, one more round trip) before it gets a slot. Without it forged source
/// addresses could take every slot, or a chosen victim's share. Below the per-source cap for that reason.
const RETRY_FROM_HANDSHAKES: usize = 32;

/// ALPN for mesh QUIC connections. Set to `h3` (the HTTP/3 ALPN) so the QUIC ClientHello — which an
/// on-path observer can read (QUIC v1 protects it only with the DCID-derived Initial secret) — carries
/// no Omni-specific fingerprint; combined with the chosen server name (`ServerNamePolicy`) the
/// handshake looks like HTTP/3 to a plausible host. This is **all-or-nothing**: the client offers ONLY
/// this ALPN (offering both would re-expose the old value in the list), so every node must run the same
/// value or the TLS handshake fails on no-common-ALPN. Pre-v1 flag-day (CONTRIBUTING.md: flip together,
/// no legacy) — a node on this binary cannot reach a peer/relay still on the old ALPN until it is
/// rebuilt. See docs/decisions/tls-server-name.md §ALPN.
const OMNI_MESH_ALPN: &[u8] = b"h3";

/// Placeholder server name sent when the setting is standard. Not a real hostname — the far end
/// uses an accept-any TLS verifier and ignores it; identity is the in-tunnel ed25519 challenge.
const DEFAULT_SERVER_NAME: &str = "localhost";

/// How the server name on an outgoing QUIC/TLS dial is chosen (mirrors `omni_types::TlsServerName`,
/// kept crate-local so omni-network stays decoupled — mesh-runtime maps between them). The
/// peer/relay ignores the name, so any syntactically valid value is safe and never breaks
/// connectivity. This does NOT change the ALPN. See docs/decisions/tls-server-name.md.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ServerNamePolicy {
    /// The built-in placeholder name.
    #[default]
    Standard,
    /// A fixed user-supplied name; falls back to the placeholder if it isn't a valid DNS name.
    Custom(String),
    /// A fresh random name per connection.
    Random,
}

impl ServerNamePolicy {
    /// The name string to present for one dial.
    pub(crate) fn resolve(&self) -> String {
        match self {
            ServerNamePolicy::Standard => DEFAULT_SERVER_NAME.to_string(),
            ServerNamePolicy::Custom(host) if is_valid_dns_server_name(host) => host.clone(),
            ServerNamePolicy::Custom(_) => DEFAULT_SERVER_NAME.to_string(),
            ServerNamePolicy::Random => random_plausible_server_name(),
        }
    }
}

/// Syntactic DNS-name check for a custom server name: rejects empty/oversized, IP literals, and
/// malformed labels — so a typo in the setting falls back to the placeholder rather than breaking
/// the dial.
fn is_valid_dns_server_name(host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return false; // must be a name, not an IP literal
    }
    host.split('.').all(|label| {
        let b = label.as_bytes();
        !b.is_empty()
            && b.len() <= 63
            && b[0] != b'-'
            && b[b.len() - 1] != b'-'
            && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
    })
}

/// A random, syntactically valid, plausible-looking hostname for the `Random` choice. Not
/// security-sensitive — `OsRng` just gives per-connection variety so the name is neither
/// `localhost` nor a stable value to correlate on.
fn random_plausible_server_name() -> String {
    use rand_core::{OsRng, RngCore};
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    const TLDS: [&str; 3] = ["com", "net", "org"];
    let mut buf = [0u8; 12];
    OsRng.fill_bytes(&mut buf);
    let mut label = String::with_capacity(11);
    label.push(char::from(b'a' + (buf[0] % 26))); // leading letter → always a valid label start
    for byte in &buf[1..9] {
        label.push(char::from(ALPHABET[(*byte as usize) % ALPHABET.len()]));
    }
    format!("{label}.{}", TLDS[(buf[9] as usize) % TLDS.len()])
}

// TLS client/server config + cert verifier теперь из omni-net-primitives
// (omni_client_config / omni_server_config / OmniServerCertVerifier).
// Identity verification — отдельный layer через challenge-response
// (cert.rs), выполняется after QUIC handshake'а. Pattern proven в
// iroh / libp2p. См. docs/bugs/mesh-vs-existing-duplication-audit.md.

/// One connection's answer state, as `liveness_loop` last saw it.
#[derive(Clone, Copy, Debug)]
struct PathAnswer {
    silent: bool,
    last_heard: Option<std::time::Instant>,
}

/// Point-to-point QUIC interface. Binds UDP socket, accepts incoming
/// connections, can dial outgoing.
/// Frames waiting for room on one connection: a gossip answer of many frames fits, a peer that takes
/// nothing costs no more than this.
const PARKED_BYTES_MAX: usize = 16 * 1024 * 1024;
/// And for this long: past it the frame is lost, as on a broken link, and asked for again.
const PARKED_FOR_MAX: Duration = Duration::from_secs(30);

pub struct QuicOverUdpInterface {
    id: InterfaceId,
    endpoint: Endpoint,
    // tokio::Mutex потому что recv_frame await'ит держа guard'а; std/parking_lot
    // mutex'ом не пропустим Send-границу.
    inbound_rx: AsyncMutex<mpsc::Receiver<(NeighborId, Vec<u8>)>>,
    // parking_lot для соединений — короткие критические секции, без await'а внутри.
    // Ключ — `connection_neighbor_id`: одно СОЕДИНЕНИЕ, а не адрес собеседника. `Arc` — чтобы
    // соединение убирало себя отсюда, когда закроется (см. `adopt_connection`).
    connections: Arc<SyncMutex<HashMap<NeighborId, quinn::Connection>>>,
    /// Whether each connection has passed the identity challenge (see `mark_verified`). Leaves with
    /// the connection.
    auth: Arc<SyncMutex<HashMap<NeighborId, Arc<AuthState>>>>,
    /// How long a connection may live without passing it.
    auth_deadline: Duration,
    /// Bytes of frames waiting for room on each connection (see `send_on`), by its `stable_id`.
    parked: Arc<SyncMutex<HashMap<usize, usize>>>,
    /// Each connection's answer state (see `crate::path_liveness`): kept by `liveness_loop`, read
    /// by path choice on every send and by the call's «path down / up». Leaves with the connection.
    liveness: Arc<SyncMutex<HashMap<NeighborId, PathAnswer>>>,
    // Sender для inbound recv loop'ов — даём outbound dial path'у возможность
    // spawn'ить recv loop для своих connection'ов (fix F2).
    inbound_tx: mpsc::Sender<(NeighborId, Vec<u8>)>,
    // Unreliable datagram plane (realtime media). Separate channel from the
    // stream/frame plane: datagrams carry raw bytes, no NetworkFrame header.
    datagram_rx: AsyncMutex<mpsc::Receiver<(NeighborId, Vec<u8>)>>,
    datagram_tx: mpsc::Sender<(NeighborId, Vec<u8>)>,
    // Connection-close plane: a neighbour's id is emitted here when its QUIC
    // connection ends (recv_loop's accept_uni errors). The mesh prunes that path
    // proactively. P2 PeerLink cleanup-on-close.
    closed_rx: AsyncMutex<mpsc::Receiver<(NeighborId, bool)>>,
    closed_tx: mpsc::Sender<(NeighborId, bool)>,
    // Bulk plane: long-lived ordered byte pipes (attachment transfer), one QUIC bi-stream each,
    // opened on the peer's EXISTING connection. Kept apart from the frame plane so a multi-gigabyte
    // transfer can never head-of-line-block chat/control frames.
    bulk_rx: AsyncMutex<mpsc::Receiver<(NeighborId, BulkStream)>>,
    bulk_tx: mpsc::Sender<(NeighborId, BulkStream)>,
    /// Whether our socket is IPv6 (incl. dual-stack `[::]`). A dual-stack socket must
    /// address IPv4 dial targets as v4-mapped (`::ffff:a.b.c.d`) or quinn can't route them —
    /// so binding v6 to gain native-v6 reach never regresses dialing v4 peers. `false` for
    /// the v4-only (proven) bind, where the mapping is a no-op.
    local_is_ipv6: bool,
    /// What the socket carries, for the network-adapter pin.
    socket_family: omni_net_primitives::egress_pin::SocketFamily,
    /// The server-name policy for outgoing dials (`resolve`d per connection). Standard = the
    /// built-in placeholder name. Live: [`set_server_name`](Self::set_server_name) changes it for
    /// the next dial without a restart.
    server_name: StdRwLock<ServerNamePolicy>,
    /// STUN on THIS endpoint's socket (Some for the native-UDP transport): the reflexive address it
    /// learns is the mapping a peer's dial actually reaches. See [`crate::stun_socket`].
    stun: Option<Arc<StunSocket>>,
    /// The socket again (a duplicate handle), for [`apply_egress`](Self::apply_egress).
    pin_handle: std::net::UdpSocket,
    /// Клиентский конфиг, которым дозваниваемся. Живёт ОТДЕЛЬНО от endpoint'а, потому что
    /// `set_default_client_config` требует `&mut`, а интерфейс живёт в `Arc`. Дозвон идёт через
    /// `connect_with`, так что смену контроллера перегрузки видит следующий же дозвон.
    client_config: SyncMutex<quinn::ClientConfig>,
    /// Пересобрать конфиги из ТЕКУЩЕГО решения о перегрузке. Замыкание, а не пара
    /// cert/key полями: ключи так не лежат в структуре и не переживают её отладочный вывод.
    rebuild_configs: Box<dyn Fn() -> io::Result<CarrierConfigs> + Send + Sync>,
}

/// What strangers may take of the interface; production uses the defaults.
struct InboundLimits {
    total: usize,
    per_source: usize,
    auth_deadline: Duration,
    retry_from: usize,
}

impl Default for InboundLimits {
    fn default() -> Self {
        Self {
            total: MAX_INBOUND_CONNS,
            per_source: MAX_INBOUND_CONNS_PER_SOURCE,
            auth_deadline: AUTH_DEADLINE,
            retry_from: RETRY_FROM_HANDSHAKES,
        }
    }
}

/// The endpoint's configs.
struct CarrierConfigs {
    server: quinn::ServerConfig,
    client: quinn::ClientConfig,
}

impl std::fmt::Debug for QuicOverUdpInterface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuicOverUdpInterface")
            .field("id", &self.id)
            .field("local_addr", &self.endpoint.local_addr())
            .finish_non_exhaustive()
    }
}

impl QuicOverUdpInterface {
    /// Bind the native UDP transport on `bind_addr` ("0.0.0.0:0" random / "127.0.0.1:8443" fixed).
    /// A TCP hop is a separate interface ([`crate::TcpHopInterface`]), not a transport of this one.
    pub fn bind(bind_addr: SocketAddr, signing_key: &SigningKey) -> io::Result<Arc<Self>> {
        Self::bind_udp(bind_addr, signing_key)
    }

    /// [`bind`](Self::bind) with an explicit server-name policy (used by the mesh-runtime).
    pub fn bind_with_server_name(
        bind_addr: SocketAddr,
        server_name: ServerNamePolicy,
        signing_key: &SigningKey,
    ) -> io::Result<Arc<Self>> {
        Self::bind_udp_with_server_name(bind_addr, server_name, signing_key)
    }

    /// Bind the native UDP transport.
    pub fn bind_udp(bind_addr: SocketAddr, signing_key: &SigningKey) -> io::Result<Arc<Self>> {
        Self::bind_udp_with_server_name(bind_addr, ServerNamePolicy::Standard, signing_key)
    }

    /// Bind the native UDP transport with an explicit server-name policy.
    pub fn bind_udp_with_server_name(
        bind_addr: SocketAddr,
        server_name: ServerNamePolicy,
        signing_key: &SigningKey,
    ) -> io::Result<Arc<Self>> {
        Self::bind_udp_configured(bind_addr, server_name, signing_key, None, InboundLimits::default())
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn bind_with_ack_liveness_timeout(
        bind_addr: SocketAddr,
        signing_key: &SigningKey,
        timeout: Duration,
    ) -> io::Result<Arc<Self>> {
        Self::bind_udp_configured(bind_addr, ServerNamePolicy::Standard, signing_key, Some(timeout), InboundLimits::default())
    }

    fn bind_udp_configured(
        bind_addr: SocketAddr,
        server_name: ServerNamePolicy,
        signing_key: &SigningKey,
        ack_timeout_override: Option<Duration>,
        limits: InboundLimits,
    ) -> io::Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();

        // Cert deriv'нут из identity. Config builders + cert verifier — из
        // omni-net-primitives (shared с omni-transport). ALPN `h3` (см. OMNI_MESH_ALPN) — чтобы
        // ClientHello не выдавал Omni (вид HTTP/3); идентичность — in-tunnel ed25519, не ALPN.
        // Конфиги строятся ЗАМЫКАНИЕМ, а не один раз: контроллер перегрузки выбирается внутри
        // `omni_transport_config`, и пересборка — единственный способ применить смену настройки,
        // не перезапуская меш (quinn не умеет менять контроллер на живом соединении).
        let signing_key_for_rebuild = signing_key.clone();
        let rebuild_configs = move || -> io::Result<CarrierConfigs> {
            let (cert, key) = derive_cert_from_signing_key(&signing_key_for_rebuild)
                .map_err(|e| io::Error::other(format!("cert derive: {e}")))?;
            let mut configs = CarrierConfigs {
                server: omni_server_config_for(
                    cert.clone(),
                    key.clone_key(),
                    OMNI_MESH_ALPN,
                    TransportKind::Udp,
                )
                .map_err(|e| io::Error::other(format!("server config: {e}")))?,
                client: omni_client_config_for(OMNI_MESH_ALPN, TransportKind::Udp)
                    .map_err(|e| io::Error::other(format!("client config: {e}")))?,
            };
            if let Some(timeout) = ack_timeout_override {
                let mut transport = omni_net_primitives::omni_transport_config_for(TransportKind::Udp);
                transport.ack_liveness_timeout(Some(timeout));
                let transport = Arc::new(transport);
                configs.server.transport_config(Arc::clone(&transport));
                configs.client.transport_config(transport);
            }
            Ok(configs)
        };
        let configs = rebuild_configs()?;
        let (server_config, client_config) = (configs.server, configs.client);

        // Bind socket через primitives' helper, build endpoint вручную
        // чтобы set'нуть и server и client config.
        let runtime = Arc::new(TokioRuntime);
        let socket = bind_quic_udp_socket(bind_addr)
            .map_err(|e| io::Error::other(format!("udp socket: {e}")))?;
        // A second handle on the same socket, for its outgoing-interface option (the manual
        // network-adapter pin): quinn keeps the first and exposes no way to reach it.
        let pin_handle = socket.try_clone()?;
        let raw_socket = runtime.wrap_udp_socket(socket)?;
        let stun_socket = StunSocket::new(raw_socket)?;
        let stun: Option<Arc<StunSocket>> = Some(Arc::clone(&stun_socket));
        let abstract_socket: Arc<dyn quinn::AsyncUdpSocket> = stun_socket;
        // What the socket can ACTUALLY batch, once per endpoint. Segmentation offload is the whole
        // ballgame on this path — a profile put 98% of the process's CPU in ntdll and the kernel, so
        // throughput tracks syscalls-per-byte, and the one change that ever moved it was letting the
        // socket batch (GSO). `tx` is send-side segments per syscall, `rx` is receive-side. A `1` here
        // means that direction is paying one syscall per packet and is the next thing worth fixing.
        tcp_trace(
            "quic/offload",
            &format!(
                "kind={:?} max_transmit_segments={} max_receive_segments={}",
                InterfaceKind::QuicOverUdp,
                abstract_socket.max_transmit_segments(),
                abstract_socket.max_receive_segments(),
            ),
        );
        // The endpoint must be willing to RECEIVE what the other side's MTU discovery may send, or
        // probing stops at quinn's 1452 default no matter what the path can carry.
        let mut endpoint_config = EndpointConfig::default();
        endpoint_config
            .max_udp_payload_size(omni_net_primitives::quic::QUIC_MAX_UDP_PAYLOAD_BYTES)
            .map_err(|error| io::Error::other(format!("max_udp_payload_size: {error}")))?;
        let mut endpoint = Endpoint::new_with_abstract_socket(
            endpoint_config,
            Some(server_config),
            abstract_socket,
            runtime,
        )?;
        endpoint.set_default_client_config(client_config.clone());

        let local_addr = endpoint.local_addr()?;
        let id = InterfaceId(format!("quic-udp-{local_addr}"));

        let (inbound_tx, inbound_rx) = mpsc::channel(1024);
        let (datagram_tx, datagram_rx) = mpsc::channel(1024);
        let (closed_tx, closed_rx) = mpsc::channel(256);
        // Bulk plane: one entry per INCOMING transfer, not per packet — a tiny queue is plenty.
        let (bulk_tx, bulk_rx) = mpsc::channel(32);

        let iface = Arc::new(Self {
            id,
            endpoint: endpoint.clone(),
            inbound_rx: AsyncMutex::new(inbound_rx),
            connections: Arc::new(SyncMutex::new(HashMap::new())),
            auth: Arc::default(),
            auth_deadline: limits.auth_deadline,
            parked: Arc::default(),
            liveness: Arc::new(SyncMutex::new(HashMap::new())),
            inbound_tx: inbound_tx.clone(),
            datagram_rx: AsyncMutex::new(datagram_rx),
            datagram_tx: datagram_tx.clone(),
            closed_rx: AsyncMutex::new(closed_rx),
            closed_tx: closed_tx.clone(),
            bulk_rx: AsyncMutex::new(bulk_rx),
            bulk_tx: bulk_tx.clone(),
            local_is_ipv6: local_addr.is_ipv6(),
            // `[::]` is dual-stack (`bind_quic_udp_socket`); an explicit IPv6 bind is IPv6 only.
            socket_family: match local_addr {
                addr if addr.is_ipv4() => omni_net_primitives::egress_pin::SocketFamily::V4,
                addr if addr.ip().is_unspecified() => omni_net_primitives::egress_pin::SocketFamily::DualStack,
                _ => omni_net_primitives::egress_pin::SocketFamily::V6Only,
            },
            server_name: StdRwLock::new(server_name),
            stun,
            pin_handle,
            client_config: SyncMutex::new(client_config),
            rebuild_configs: Box::new(rebuild_configs),
        });

        // Spawn accept loop: новые incoming connections обрабатываются.
        {
            let iface_clone = Arc::clone(&iface);
            let caps = ConnCaps::new(limits.total, limits.per_source);
            tokio::spawn(async move {
                while let Some(incoming) = endpoint.accept().await {
                    let from = incoming.remote_address();
                    tcp_trace("quic/incoming", &format!("from={from}"));
                    if caps.handshakes() >= limits.retry_from && !incoming.remote_address_validated() && incoming.may_retry() {
                        tcp_trace("quic/retry", &format!("from={from}"));
                        if let Err(e) = incoming.retry() {
                            tcp_trace("quic/retry", &format!("from={from} err={e}"));
                        }
                        continue;
                    }
                    let slot = match caps.take(from.ip()) {
                        Ok(slot) => slot,
                        Err(why) => {
                            tcp_trace("quic/refused", &why);
                            incoming.refuse();
                            continue;
                        }
                    };
                    let handshake = caps.handshake();
                    let iface = Arc::clone(&iface_clone);
                    let accepted = incoming.accept();
                    tokio::spawn(async move {
                        let connected = match accepted {
                            // Dropping an unfinished `Connecting` closes it.
                            Ok(connecting) => tokio::time::timeout(iface.auth_deadline, connecting)
                                .await
                                .unwrap_or(Err(quinn::ConnectionError::TimedOut)),
                            Err(e) => Err(e),
                        };
                        drop(handshake);
                        match connected {
                            Ok(conn) => {
                                spawn_conn_state_trace(conn.clone(), "in");
                                let neighbor =
                                    connection_neighbor_id(conn.remote_address(), &conn);
                                iface.adopt_connection(conn, neighbor, Some(slot));
                            }
                            Err(e) => {
                                tcp_trace("quic/accept-fail", &format!("from={from} err={e}"));
                                eprintln!("quic accept error: {e}");
                            }
                        }
                    });
                }
            });
        }

        Ok(iface)
    }

    /// Применить СМЕНУ контроллера перегрузки на живом узле.
    ///
    /// Зачем отдельный путь: контроллер выбирается при построении `TransportConfig`, а тот
    /// вмораживается в конфиги endpoint'а — то есть без пересборки настройка не подействовала бы
    /// вообще. Раньше оболочка добивалась этого перезапуском меша, и это стоило **больше минуты
    /// без связи**: перезапуск сносит не только сокеты, а ещё дискавери, анонсы, проброс порта и
    /// заставляет заново проходить рандеву (живьём 2026-08-31: `node_endpoints=none`,
    /// `link=searching` дольше 60 с).
    ///
    /// Здесь пересобираются только конфиги, а существующие соединения закрываются: quinn не умеет
    /// менять контроллер на живом соединении, поэтому старое обязано уйти — иначе настройка
    /// «применилась» бы только на бумаге. Меш увидит закрытие своим `closed` планом и передозвонится
    /// обычным путём.
    ///
    /// Возвращает, сколько соединений закрыто — ноль означает «менять было нечего», и вызывающий
    /// не должен принимать это за успешное применение к живому линку.
    pub fn refresh_congestion_control(&self) -> io::Result<usize> {
        let configs = (self.rebuild_configs)()?;
        self.endpoint.set_server_config(Some(configs.server));
        *self.client_config.lock() = configs.client;

        let closed: Vec<quinn::Connection> = {
            let mut conns = self.connections.lock();
            conns.drain().map(|(_, conn)| conn).collect()
        };
        for conn in &closed {
            conn.close(0u32.into(), b"congestion-control-changed");
        }
        Ok(closed.len())
    }

    /// The server-name policy applied to the next outgoing dial.
    pub fn server_name_policy(&self) -> ServerNamePolicy {
        self.server_name
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Change the server-name policy for the NEXT outgoing QUIC dial. quinn takes the name per
    /// connection (`connect_with`), so this takes effect without rebuilding the endpoint or
    /// restarting the mesh; an in-flight dial keeps the name it got.
    pub fn set_server_name(&self, server_name: ServerNamePolicy) {
        *self.server_name.write().unwrap_or_else(|e| e.into_inner()) = server_name;
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// Map an IPv4 dial target to its v4-mapped IPv6 form (`::ffff:a.b.c.d`) when our socket
    /// is dual-stack IPv6 — the OS then sends it as a normal IPv4 packet. A no-op for a v4
    /// socket or an already-v6 target, so the proven IPv4 dial path is unchanged.
    fn mapped_dial_target(&self, addr: SocketAddr) -> SocketAddr {
        match addr.ip() {
            std::net::IpAddr::V4(v4) if self.local_is_ipv6 => {
                SocketAddr::new(std::net::IpAddr::V6(v4.to_ipv6_mapped()), addr.port())
            }
            _ => addr,
        }
    }

    /// Connection to `addr`: a live one we already hold (dialed OR accepted — the same peer socket
    /// is the same peer, libp2p's "dial unless connected"), else a fresh dial. The returned
    /// [`NeighborId`] names that ONE connection (`connection_neighbor_id`).
    ///
    /// Phase α-1 fix (F2): **outbound dials также spawn'ят recv loop** (через `adopt_connection`,
    /// как и принятые) — иначе набравший мог бы слать, но не получать.
    pub async fn dial(&self, addr: SocketAddr) -> io::Result<NeighborId> {
        // Dial the v4-mapped form when our socket is dual-stack IPv6 (else quinn can't route a v4
        // target). No-op for v4. An accepted connection reports the mapped form too.
        let target = self.mapped_dial_target(addr);
        {
            // Reuse only a LIVE connection. A dead one — the peer/relay restarted, or its NAT
            // mapping dropped — must not be handed back: it silently drops every send, and a
            // re-dial after a relay PROCESS restart never reconnected (the warm-rejoin black-hole,
            // docs/bugs/relay-pairing-approval-gap.md). A closed connection removes itself
            // (`adopt_connection`); the `close_reason()` check covers the moment in between.
            let conns = self.connections.lock();
            let live = conns.iter().find(|(_, conn)| {
                conn.close_reason().is_none()
                    && (conn.remote_address() == target || conn.remote_address() == addr)
            });
            if let Some((neighbor, _)) = live {
                return Ok(neighbor.clone());
            }
        }
        // `connect_with`, а не `connect`: конфиг берём СВОЙ, чтобы смена контроллера перегрузки
        // подействовала со следующего дозвона, без пересоздания endpoint'а и перезапуска меша.
        let client_config = self.client_config.lock().clone();
        let server_name = self
            .server_name
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .resolve();
        let connecting = self
            .endpoint
            .connect_with(client_config, target, &server_name)
            .map_err(|e| io::Error::other(format!("connect init: {e}")))?;
        let conn = connecting
            .await
            .map_err(|e| io::Error::other(format!("connect: {e}")))?;
        spawn_conn_state_trace(conn.clone(), "out");
        let neighbor = connection_neighbor_id(addr, &conn);
        self.adopt_connection(conn, neighbor.clone(), None);
        Ok(neighbor)
    }

    /// Put a fresh connection (dialed or accepted — the two paths are identical from here) into
    /// `connections` and run its three planes — frames, datagrams (media), bulk (attachments) —
    /// for its life. When it closes, the frame plane reports it on `closed_tx` and the entry is
    /// removed: with a key per connection nothing ever overwrites it, and a dead handle kept here
    /// would pin the connection's state for the life of the node.
    ///
    /// One that does not pass the identity challenge in time is closed, dialed or accepted: nothing
    /// looks at it again otherwise, and its keep-alives hold it for good. `slot` is an accepted
    /// connection's place in the caps.
    fn adopt_connection(&self, conn: quinn::Connection, neighbor: NeighborId, slot: Option<Slot>) {
        let auth = Arc::new(AuthState::pending());
        self.auth.lock().insert(neighbor.clone(), Arc::clone(&auth));
        tokio::spawn(Self::auth_deadline_task(conn.clone(), neighbor.clone(), auth, self.auth_deadline));
        self.connections.lock().insert(neighbor.clone(), conn.clone());
        tokio::spawn(Self::liveness_loop(
            conn.clone(),
            neighbor.clone(),
            Arc::clone(&self.liveness),
        ));
        tokio::spawn(Self::datagram_loop(
            conn.clone(),
            neighbor.clone(),
            self.datagram_tx.clone(),
        ));
        // Either side may open a transfer, so the acceptor runs on dialed connections too.
        tokio::spawn(Self::bulk_loop(
            conn.clone(),
            neighbor.clone(),
            self.bulk_tx.clone(),
        ));
        let connections = Arc::clone(&self.connections);
        let auths = Arc::clone(&self.auth);
        let (inbound_tx, closed_tx) = (self.inbound_tx.clone(), self.closed_tx.clone());
        tokio::spawn(async move {
            Self::recv_loop(conn, neighbor.clone(), inbound_tx, closed_tx).await;
            connections.lock().remove(&neighbor);
            auths.lock().remove(&neighbor);
            drop(slot);
        });
    }

    /// Close `conn` at `deadline` unless the mesh has verified it by then.
    async fn auth_deadline_task(conn: quinn::Connection, neighbor: NeighborId, auth: Arc<AuthState>, deadline: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(deadline) => {}
            _ = conn.closed() => return,
        }
        if auth.begin_abort() {
            tcp_trace("quic/auth-timeout", &format!("{neighbor:?} not verified within {deadline:?}"));
            conn.close(0u32.into(), b"unverified");
        }
    }

    /// Watch whether the connection still answers, for its whole life (see `crate::path_liveness`).
    /// Ack-eliciting frames sent against packets received: QUIC answers the former within the
    /// peer's ack delay, so a gap past `silent_after` (a few round trips) is a path that is not delivering.
    async fn liveness_loop(
        conn: quinn::Connection,
        neighbor: NeighborId,
        answers: Arc<SyncMutex<HashMap<NeighborId, PathAnswer>>>,
    ) {
        use crate::path_liveness::{silent_after, PathLiveness, PROBE_EVERY};
        let mut liveness = PathLiveness::default();
        let mut last_probe = std::time::Instant::now();
        while conn.close_reason().is_none() {
            tokio::time::sleep(liveness.sample_interval(std::time::Instant::now())).await;
            // A silent path is asked every PROBE_EVERY: an empty datagram is ack-eliciting, so the
            // first one that gets through brings an answer back, even when the call above has
            // stopped sending because the path is down. The receiver drops it (`datagram_loop`).
            if liveness.is_silent() && last_probe.elapsed() >= PROBE_EVERY {
                last_probe = std::time::Instant::now();
                // A full datagram buffer or a closing connection: the next sample tries again.
                let _ = conn.send_datagram(Bytes::new());
            }
            let stats = conn.stats();
            let frames = &stats.frame_tx;
            let eliciting = frames.datagram + frames.stream + frames.ping + frames.crypto;
            let now = std::time::Instant::now();
            let changed =
                liveness.observe(now, stats.udp_rx.datagrams, eliciting, silent_after(conn.rtt()));
            answers.lock().insert(
                neighbor.clone(),
                PathAnswer { silent: liveness.is_silent(), last_heard: liveness.last_heard() },
            );
            if let Some(is_silent) = changed {
                tcp_trace(
                    "net/path-silent",
                    &format!("remote={} silent={is_silent}", conn.remote_address()),
                );
            }
        }
        answers.lock().remove(&neighbor);
    }

    /// Process incoming streams from a single connection until it closes. On
    /// close, emit the neighbour on `closed_tx` so the mesh prunes its path
    /// (P2 cleanup-on-close).
    async fn recv_loop(
        conn: quinn::Connection,
        neighbor: NeighborId,
        inbound_tx: mpsc::Sender<(NeighborId, Vec<u8>)>,
        closed_tx: mpsc::Sender<(NeighborId, bool)>,
    ) {
        loop {
            match conn.accept_uni().await {
                Ok(mut stream) => {
                    let neighbor = neighbor.clone();
                    let inbound_tx = inbound_tx.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        // Bounded in time as in size: a stream dripped a byte at a time held its task
                        // and its share of the connection's streams for good (blind audit
                        // 2026-11-12, pass 16).
                        let read = tokio::time::timeout(UNI_STREAM_READ_LIMIT, stream.read_to_end(crate::protocol::MAX_WIRE_FRAME)).await;
                        match read {
                            Ok(Ok(bytes)) => {
                                buf.extend_from_slice(&bytes);
                                let _ = inbound_tx.send((neighbor, buf)).await;
                            }
                            Ok(Err(e)) => {
                                eprintln!("recv stream error: {e}");
                            }
                            Err(_) => {
                                eprintln!("recv stream error: not whole within {UNI_STREAM_READ_LIMIT:?}");
                            }
                        }
                    });
                }
                Err(e) => {
                    // Connection closed; tell the mesh to prune this path, then exit.
                    eprintln!("conn closed: {e}");
                    let timed_out = matches!(e, quinn::ConnectionError::TimedOut);
                    if let Err(error) = closed_tx.send((neighbor, timed_out)).await {
                        eprintln!("QUIC close receiver dropped: {error}");
                    }
                    break;
                }
            }
        }
    }

    /// Accept inbound bulk streams (attachment transfer) on a connection until it closes.
    ///
    /// Each stream announces itself with [`BULK_STREAM_PREFACE`] before any payload, so a stream
    /// opened for some other future purpose on this connection is rejected here instead of being
    /// mis-fed to the transfer reader. Reading the preface is also what makes the accept loop
    /// yield only streams whose opener has actually started talking.
    async fn bulk_loop(
        conn: quinn::Connection,
        neighbor: NeighborId,
        bulk_tx: mpsc::Sender<(NeighborId, BulkStream)>,
    ) {
        // Ends when the connection closes — the frame plane's recv_loop reports the prune.
        while let Ok((send, mut recv)) = conn.accept_bi().await {
            let neighbor = neighbor.clone();
            let bulk_tx = bulk_tx.clone();
            // Per-stream task: a peer opening a second transfer must not wait behind the
            // preface read of the first.
            tokio::spawn(async move {
                let mut preface = [0_u8; BULK_STREAM_PREFACE.len()];
                if !matches!(tokio::time::timeout(BULK_PREFACE_LIMIT, recv.read_exact(&mut preface)).await, Ok(Ok(_))) {
                    return;
                }
                if preface != BULK_STREAM_PREFACE {
                    tcp_trace(
                        "quic/bulk-reject",
                        &format!("neighbor={} bad preface", neighbor.0),
                    );
                    return;
                }
                tcp_trace("quic/bulk-accept", &format!("neighbor={}", neighbor.0));
                let stream = BulkStream {
                    send: Box::new(send),
                    recv: Box::new(recv),
                };
                let _ = bulk_tx.send((neighbor, stream)).await;
            });
        }
    }

    /// Read unreliable datagrams from a single connection until it closes,
    /// forwarding each to the shared datagram channel tagged with `neighbor`.
    /// Raw bytes — no NetworkFrame header (the connection identifies the peer).
    async fn datagram_loop(
        conn: quinn::Connection,
        neighbor: NeighborId,
        datagram_tx: mpsc::Sender<(NeighborId, Vec<u8>)>,
    ) {
        // `read_datagram` erroring = connection closed → stop the pump.
        while let Ok(bytes) = conn.read_datagram().await {
            // An empty datagram is a liveness probe (`liveness_loop`): its job is done once QUIC
            // acknowledged it.
            if bytes.is_empty() {
                continue;
            }
            if datagram_tx
                .send((neighbor.clone(), bytes.to_vec()))
                .await
                .is_err()
            {
                break; // receiver dropped
            }
        }
    }
}

/// Upper bound on how long a stopping node waits for its CONNECTION_CLOSE frames to flush. The
/// close frame goes out on the first driver turn; the bound only stops a congested or unreachable
/// path from holding up app shutdown.
const QUIC_SHUTDOWN_FLUSH: Duration = Duration::from_millis(300);

impl QuicOverUdpInterface {
    /// Put the manual network-adapter pin on this socket: the outgoing interface (system option)
    /// and what the reader takes. `Missing` only stops traffic; the system option keeps its last
    /// value, which nothing uses meanwhile. When the option for an adapter does not take, traffic
    /// stops (as `Missing`) rather than leave through another adapter; the caller retries.
    pub fn apply_egress(&self, state: omni_net_primitives::egress_pin::PinState) -> io::Result<()> {
        use omni_net_primitives::egress_pin::{EgressPin, PinState};
        let result = if matches!(state, PinState::Missing) {
            Ok(())
        } else {
            let probe = EgressPin::default();
            probe.set(state.clone());
            probe.apply(socket2::SockRef::from(&self.pin_handle), self.socket_family)
        };
        if let Some(stun) = &self.stun {
            let effective = match (&result, &state) {
                (Err(_), PinState::Adapter { .. }) => PinState::Missing,
                _ => state,
            };
            stun.egress().set(effective);
        }
        result
    }

    /// Send `frame` on a stream of its own, never waiting for the peer: one task answers all peers of
    /// this interface, and a peer that gives no stream credit held it — and everyone else's frames —
    /// for as long as it liked, before it had proved who it is (audit 2026-12-25, 05 №1). A frame the
    /// connection has no room for now waits aside, up to [`PARKED_BYTES_MAX`] and [`PARKED_FOR_MAX`];
    /// frames of one connection have no order anyway, each has its stream.
    async fn send_on(&self, conn: quinn::Connection, frame: &[u8]) -> io::Result<()> {
        let (id, bytes) = (conn.stable_id(), frame.len());
        let frame = Bytes::copy_from_slice(frame);
        let mut sending = Box::pin(async move {
            let mut stream = conn.open_uni().await.map_err(|e| io::Error::other(format!("open_uni: {e}")))?;
            stream.write_chunk(frame).await.map_err(|e| io::Error::other(format!("write: {e}")))?;
            stream.finish().map_err(|e| io::Error::other(format!("finish: {e}")))
        });
        let at_once = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(match std::future::Future::poll(sending.as_mut(), cx) {
                std::task::Poll::Ready(sent) => Some(sent),
                std::task::Poll::Pending => None,
            })
        });
        if let Some(sent) = at_once.await {
            return sent;
        }
        {
            let mut parked = self.parked.lock();
            let waiting = parked.entry(id).or_default();
            if *waiting + bytes > PARKED_BYTES_MAX {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "the peer takes no more frames"));
            }
            *waiting += bytes;
        }
        let parked = self.parked.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(PARKED_FOR_MAX, sending).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tcp_trace("net/parked-frame", &format!("dropped: {error}")),
                Err(_) => tcp_trace("net/parked-frame", &format!("dropped: no room for {PARKED_FOR_MAX:?}")),
            }
            let mut parked = parked.lock();
            if let Some(waiting) = parked.get_mut(&id) {
                *waiting -= bytes;
                if *waiting == 0 {
                    parked.remove(&id);
                }
            }
        });
        Ok(())
    }

    /// Close every connection: after the pin changes, each is redialed under the new one (a
    /// connection we accepted keeps answering from the address it was reached at otherwise).
    pub fn close_all_neighbors(&self) {
        let connections: Vec<quinn::Connection> = self.connections.lock().values().cloned().collect();
        for conn in connections {
            conn.close(0u32.into(), b"adapter");
        }
    }
}

#[async_trait]
impl Interface for QuicOverUdpInterface {
    fn id(&self) -> InterfaceId {
        self.id.clone()
    }

    fn kind(&self) -> InterfaceKind {
        InterfaceKind::QuicOverUdp
    }

    fn mtu(&self) -> usize {
        // QUIC frames typically up to ~1200 bytes payload after overhead.
        1200
    }

    fn bandwidth_estimate(&self) -> u64 {
        // Local UDP: assume gigabit. Real implementation would measure.
        1_000_000_000
    }

    fn latency_estimate(&self) -> Duration {
        // LAN-ish default. Real impl measures via ping frames.
        Duration::from_millis(5)
    }

    fn reliable(&self) -> bool {
        true
    }

    fn broadcast_capable(&self) -> bool {
        false
    }

    async fn connect_endpoint(&self, endpoint: &str) -> io::Result<NeighborId> {
        let addr: SocketAddr = endpoint.parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a socket addr {endpoint:?}: {e}"),
            )
        })?;
        self.dial(addr).await
    }

    async fn send_frame(&self, neighbor: &NeighborId, frame: &[u8]) -> io::Result<()> {
        // The receiving hop reads a stream up to this and drops the rest: say so here instead.
        crate::protocol::check_wire_frame_size(frame)?;
        crate::frame_tally::note_sent(frame);
        let conn = self
            .connections
            .lock()
            .get(neighbor)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("no connection to {neighbor:?}"),
                )
            })?;
        self.send_on(conn, frame).await
    }

    async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
        let mut rx = self.inbound_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("inbound channel closed"))
    }

    async fn broadcast_frame(&self, frame: &[u8]) -> io::Result<()> {
        // QUIC is point-to-point — итерируем по известным connections.
        let conns: Vec<_> = self
            .connections
            .lock()
            .iter()
            .map(|(n, c)| (n.clone(), c.clone()))
            .collect();
        for (_neighbor, conn) in conns {
            crate::frame_tally::note_sent(frame);
            let _ = self.send_on(conn, frame).await; // a dead or full connection — skip
        }
        Ok(())
    }

    fn supports_datagrams(&self) -> bool {
        true
    }

    fn channel_binding(&self, neighbor: &NeighborId) -> Option<[u8; crate::cert::CHANNEL_BINDING_BYTES]> {
        let connection = self.connections.lock().get(neighbor).cloned()?;
        let mut binding = [0u8; crate::cert::CHANNEL_BINDING_BYTES];
        connection
            .export_keying_material(&mut binding, crate::cert::CHANNEL_BINDING_LABEL, b"")
            .ok()?;
        Some(binding)
    }

    fn remote_addr(&self, neighbor: &NeighborId) -> Option<std::net::SocketAddr> {
        self.connections
            .lock()
            .get(neighbor)
            .map(|c| c.remote_address())
    }

    fn owns_liveness(&self) -> bool {
        true
    }

    fn refresh_congestion_control(&self) -> io::Result<usize> {
        QuicOverUdpInterface::refresh_congestion_control(self)
    }

    fn path_silent(&self, neighbor: &NeighborId) -> bool {
        self.liveness.lock().get(neighbor).is_some_and(|answer| answer.silent)
    }

    fn path_last_heard(&self, neighbor: &NeighborId) -> Option<std::time::Instant> {
        self.liveness.lock().get(neighbor).and_then(|answer| answer.last_heard)
    }

    fn connection_rtt(&self, neighbor: &NeighborId) -> Option<std::time::Duration> {
        self.connections
            .lock()
            .get(neighbor)
            .map(|c| c.stats().path.rtt)
    }

    async fn stun_probe(
        &self,
        servers: &[&str],
        timeout: std::time::Duration,
    ) -> Option<omni_net_primitives::stun::StunProbe> {
        Some(self.stun.as_ref()?.probe(servers, timeout).await)
    }

    async fn send_datagram(&self, neighbor: &NeighborId, payload: &[u8]) -> io::Result<()> {
        let conn = self
            .connections
            .lock()
            .get(neighbor)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("no connection to {neighbor:?}"),
                )
            })?;
        // Прибор очереди датаграмм quinn — участка между нашим пейсером и проводом, за которым
        // до 2026-09-24 не смотрел никто: quinn при нехватке места МОЛЧА выбрасывает самую старую
        // датаграмму и возвращает Ok. Здесь видно и то, и другое: сколько в очереди стояло, и
        // сколько раз места не хватило. См. docs/bugs/datagrams-we-counted-as-sent-never-left.md.
        let capacity = omni_net_primitives::quic::datagram_send_buffer_bytes();
        if conn.datagram_send_buffer_space() < payload.len() {
            DATAGRAM_SEND_OVERFLOWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let sent = conn
            .send_datagram(Bytes::copy_from_slice(payload))
            .map_err(|error| {
                let kind = match error {
                    quinn::SendDatagramError::TooLarge => io::ErrorKind::InvalidInput,
                    quinn::SendDatagramError::UnsupportedByPeer | quinn::SendDatagramError::Disabled => {
                        io::ErrorKind::Unsupported
                    }
                    quinn::SendDatagramError::ConnectionLost(_) => io::ErrorKind::NotConnected,
                };
                io::Error::new(kind, error)
            });
        let queued = capacity.saturating_sub(conn.datagram_send_buffer_space());
        DATAGRAM_QUEUE_PEAK_BYTES.fetch_max(queued, std::sync::atomic::Ordering::Relaxed);
        sent
    }

    async fn recv_datagram(&self) -> io::Result<(NeighborId, Vec<u8>)> {
        let mut rx = self.datagram_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("datagram channel closed"))
    }

    async fn close(&self) {
        // quinn's own shutdown: CONNECTION_CLOSE to every peer, then wait (bounded) for the
        // endpoint to go idle so the close frames actually leave before the runtime is torn down.
        self.endpoint.close(0u32.into(), b"shutdown");
        let _ = tokio::time::timeout(QUIC_SHUTDOWN_FLUSH, self.endpoint.wait_idle()).await;
    }

    fn close_neighbor(&self, neighbor: &NeighborId) {
        let conn = self.connections.lock().get(neighbor).cloned();
        if let Some(conn) = conn {
            conn.close(0u32.into(), b"direct-off");
        }
    }

    fn mark_verified(&self, neighbor: &NeighborId) -> bool {
        self.auth.lock().get(neighbor).is_some_and(|auth| auth.mark_verified())
    }

    async fn recv_closed(&self) -> io::Result<NeighborId> {
        self.recv_closed_with_timeout().await.map(|(neighbor, _)| neighbor)
    }

    async fn recv_closed_with_timeout(&self) -> io::Result<(NeighborId, bool)> {
        let mut rx = self.closed_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("closed channel closed"))
    }

    fn supports_bulk_streams(&self) -> bool {
        true
    }

    async fn open_bulk_stream(&self, neighbor: &NeighborId) -> io::Result<BulkStream> {
        let conn = self
            .connections
            .lock()
            .get(neighbor)
            .cloned()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("no connection to {neighbor:?}"),
                )
            })?;
        // A stream on the EXISTING connection: no dial, no handshake, and it inherits whatever
        // transport that connection currently rides (incl. a TCP listener it migrated onto).
        let (mut send, recv) = conn
            .open_bi()
            .await
            .map_err(|e| io::Error::other(format!("open_bi: {e}")))?;
        send.write_all(&BULK_STREAM_PREFACE)
            .await
            .map_err(|e| io::Error::other(format!("bulk preface: {e}")))?;
        tcp_trace("quic/bulk-open", &format!("neighbor={}", neighbor.0));
        Ok(BulkStream {
            send: Box::new(send),
            recv: Box::new(recv),
        })
    }

    async fn accept_bulk_stream(&self) -> io::Result<(NeighborId, BulkStream)> {
        let mut rx = self.bulk_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("bulk channel closed"))
    }
}

/// The [`NeighborId`] of ONE QUIC connection: the peer's address plus quinn's per-endpoint
/// `stable_id`.
///
/// The address alone was the key before, and it named a PEER SOCKET, not a connection. A
/// simultaneous open (both sides dial at once — the punch, a reconnect race) yields TWO connections
/// on one 4-tuple; under one key they collapsed into one `connections` entry and one path, so the
/// mesh's "both sides pick the same connection" tie-break (`best_preferring`) had nothing to choose
/// from and each side sent over whichever it registered last. Worse, when the spare one closed, its
/// close was reported under the shared key and `prune_path` tore down the LIVE one's routing with
/// it. See docs/bugs/two-connections-shared-one-neighbour-id.md.
///
/// The address stays in the id for traces only — nothing parses it back.
fn connection_neighbor_id(addr: SocketAddr, conn: &quinn::Connection) -> NeighborId {
    NeighborId(format!("{addr}#{}", conn.stable_id()))
}

/// Per-connection quinn-state monitor for the `OMNI_TRACE_FILE` diagnostic sink (not spawned
/// when it is off). Emits `quic/conn-open` (dir=in|out), `quic/conn-closed` with quinn's
/// `close_reason` + age (distinguishes an idle-timeout from a peer close), `quic/path-migrated`
/// on a remote-address change (transport switch UDP↔TCP listener is a QUIC path migration), and
/// `quic/path-frames` when PATH_CHALLENGE/PATH_RESPONSE counters move (did the migration
/// path-validate?). Needed to see, on the TCP listener owner's side, whether a throttled peer's
/// connection ever establishes / idle-times-out / migrates — see
/// docs/bugs/relay-less-mobile-transport-findings.md §«REFINED on the live stand».
fn spawn_conn_state_trace(conn: quinn::Connection, dir: &'static str) {
    if !trace_enabled() {
        return;
    }
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        let mut remote = conn.remote_address();
        tcp_trace("quic/conn-open", &format!("dir={dir} remote={remote}"));
        // The controller this connection actually runs, wrappers included: the setting only says
        // what was asked (`preference=auto`), this says what the rule made of it.
        tcp_trace(
            "net/congestion",
            &format!(
                "dir={dir} remote={remote} cc={}",
                omni_net_primitives::quic::describe_controller(conn.congestion_state())
            ),
        );
        let (mut ch_rx, mut ch_tx, mut re_rx, mut re_tx) = (0u64, 0u64, 0u64, 0u64);
        let mut last_stat_sent = 0u64;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if let Some(reason) = conn.close_reason() {
                let s = conn.stats();
                tcp_trace(
                    "quic/conn-closed",
                    &format!(
                        "dir={dir} remote={remote} age_s={} reason=\"{reason}\" \
                         udp_rx={}p/{}B udp_tx={}p/{}B hs_done_rx={}",
                        started.elapsed().as_secs(),
                        s.udp_rx.datagrams,
                        s.udp_rx.bytes,
                        s.udp_tx.datagrams,
                        s.udp_tx.bytes,
                        s.frame_rx.handshake_done,
                    ),
                );
                tcp_trace(
                    "quic/stats",
                    &quic_stats_line(dir, remote, conn.stable_id(), &s, true, bdp_cap_snapshot(&conn), DatagramQueueSnapshot::take(), conn.congestion_state().pacing_rate()),
                );
                break;
            }
            let now = conn.remote_address();
            if now != remote {
                tcp_trace(
                    "quic/path-migrated",
                    &format!(
                        "dir={dir} old={remote} new={now} age_s={}",
                        started.elapsed().as_secs()
                    ),
                );
                remote = now;
            }
            let s = conn.stats();
            let (nch_rx, nch_tx) = (s.frame_rx.path_challenge, s.frame_tx.path_challenge);
            let (nre_rx, nre_tx) = (s.frame_rx.path_response, s.frame_tx.path_response);
            if (nch_rx, nch_tx, nre_rx, nre_tx) != (ch_rx, ch_tx, re_rx, re_tx) {
                tcp_trace(
                    "quic/path-frames",
                    &format!(
                        "dir={dir} remote={now} challenge_rx={nch_rx} challenge_tx={nch_tx} \
                         response_rx={nre_rx} response_tx={nre_tx} age_s={}",
                        started.elapsed().as_secs()
                    ),
                );
                (ch_rx, ch_tx, re_rx, re_tx) = (nch_rx, nch_tx, nre_rx, nre_tx);
            }
            // Loss/goodput snapshot, emitted every ~256 sent packets (silent when idle) so a
            // capture shows the real retransmit rate on the throttled uplink, not just byte totals.
            if s.path.sent_packets.saturating_sub(last_stat_sent) >= 256 {
                tcp_trace(
                    "quic/stats",
                    &quic_stats_line(dir, now, conn.stable_id(), &s, false, bdp_cap_snapshot(&conn), DatagramQueueSnapshot::take(), conn.congestion_state().pacing_rate()),
                );
                tcp_trace("media/order", &crate::media_order::take_line());
                last_stat_sent = s.path.sent_packets;
            }
        }
    });
}

/// One-line loss/congestion snapshot from quinn's `ConnectionStats`. `loss_pct` is the share of
/// sent packets declared lost (i.e. retransmitted) — the direct read on a policed transport.
///
/// `blocked=<conn>/<stream>` counts DATA_BLOCKED / STREAM_DATA_BLOCKED frames SENT: quinn emits one
/// only when it has bytes ready and the PEER'S flow-control window forbids sending them. That is the
/// one signal that separates the two reasons a sender can be slow while the wire is idle — the
/// congestion controller holding it back (cwnd, visible above) versus the receiver's window holding
/// it back (here). Both look identical from a stopwatch, and guessing between them cost real time.
/// Пик заполнения очереди исходящих датаграмм quinn и число отправок, при которых места не хватило
/// (quinn тогда выбрасывает самую старую датаграмму), — с прошлой строки `quic/stats`. На процесс, а
/// не на соединение: медиа идёт одним соединением.
static DATAGRAM_QUEUE_PEAK_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static DATAGRAM_SEND_OVERFLOWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The two counters above, read and reset by the stats emitter — the formatter stays pure.
#[derive(Clone, Copy, Debug, Default)]
struct DatagramQueueSnapshot {
    peak_bytes: usize,
    overflows: u64,
}

impl DatagramQueueSnapshot {
    fn take() -> Self {
        Self {
            peak_bytes: DATAGRAM_QUEUE_PEAK_BYTES.swap(0, std::sync::atomic::Ordering::Relaxed),
            overflows: DATAGRAM_SEND_OVERFLOWS.swap(0, std::sync::atomic::Ordering::Relaxed),
        }
    }
}

fn quic_stats_line(
    dir: &str,
    remote: SocketAddr,
    // The connection's half of its neighbour id (`<addr>#<id>`): two connections to one peer
    // share the address, and `media/path` names the one media went on by this.
    conn_id: usize,
    s: &quinn::ConnectionStats,
    final_: bool,
    bdp_cap: Option<BdpCapSnapshot>,
    datagram_queue: DatagramQueueSnapshot,
    pacing_rate: Option<u64>,
) -> String {
    let p = &s.path;
    let loss = if p.sent_packets > 0 {
        p.lost_packets as f64 * 100.0 / p.sent_packets as f64
    } else {
        0.0
    };
    format!(
        "dir={dir} remote={remote}{} conn={conn_id} rtt_ms={} cwnd={} pacing_mbit={} sent_pkts={} lost_pkts={} loss_pct={loss:.2} \
         udp_tx={}B udp_rx={}B lost_bytes={} cong={} mtu={} blackholes={} blocked={}/{} \
         dgram_q_peak={}B dgram_overflow={}{}",
        if final_ { " FINAL" } else { "" },
        p.rtt.as_millis(),
        p.cwnd,
        // The rate the controller paces at (BBR's own estimate × gain); `-` when it paces from the
        // window (Cubic). Without it a slow run could not tell a low estimate from a full window.
        pacing_rate.map_or_else(|| "-".to_string(), |bytes_per_sec| (bytes_per_sec * 8 / 1_000_000).to_string()),
        p.sent_packets,
        p.lost_packets,
        s.udp_tx.bytes,
        s.udp_rx.bytes,
        p.lost_bytes,
        p.congestion_events,
        p.current_mtu,
        p.black_holes_detected,
        s.frame_tx.data_blocked,
        s.frame_tx.stream_data_blocked,
        datagram_queue.peak_bytes,
        datagram_queue.overflows,
        bdp_cap.map(bdp_cap_fields).unwrap_or_default(),
    )
}

/// The BDP cap's own state, appended to the stats line when the cap is installed — on a connection
/// over UDP by default (`UDP_QUEUE_BUDGET`), off with `OMNI_QUIC_QUEUE_BUDGET_MS=off`.
///
/// `bdp_cap=<cap>/<uncapped>` is the whole point: equal values mean the cap never bound and the run
/// says nothing about it, a much smaller left number means Cubic was held back and by how much. The
/// two inputs follow so a suspicious cap can be blamed on the right estimate.
fn bdp_cap_fields(snapshot: BdpCapSnapshot) -> String {
    let cap = match snapshot.cap {
        Some(cap) => cap.to_string(),
        // Not enough of the path measured yet to judge; the cap deliberately does nothing here.
        None => "none".to_string(),
    };
    format!(
        " bdp_cap={cap}/{} cap_min_rtt_us={} cap_rate_mbit={:.2}",
        snapshot.uncapped_window,
        // Microseconds, not milliseconds: on a fast path the whole input rounds to "0 ms", which
        // hides the one number that explains why the cap collapsed to its floor.
        snapshot
            .min_rtt
            .map(|rtt| rtt.as_micros().to_string())
            .unwrap_or_else(|| "none".to_string()),
        snapshot.delivery_rate_bytes_per_sec * 8.0 / 1_000_000.0,
    )
}

/// Cheap only because it runs behind `OMNI_TRACE_FILE` and at most once per stats line: quinn hands
/// out the controller by cloning it under the connection lock.
fn bdp_cap_snapshot(conn: &quinn::Connection) -> Option<BdpCapSnapshot> {
    omni_net_primitives::bdp_cap::snapshot_from_controller(conn.congestion_state())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::OsRng;
    use std::net::{IpAddr, Ipv4Addr};

    fn loopback(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port)
    }

    fn fresh_signing_key() -> SigningKey {
        SigningKey::generate(&mut OsRng)
    }

    /// Смена контроллера обязана ЗАКРЫТЬ живое соединение: quinn не умеет менять контроллер на
    /// поднятом соединении, поэтому оставить его — значит применить настройку только на бумаге.
    #[tokio::test]
    async fn changing_the_controller_drops_the_connections_that_still_ride_the_old_one() {
        let a = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key())
            .expect("bind a");
        let b = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key())
            .expect("bind b");

        // Отрицательная половина, и она первая: пока соединений нет, закрывать нечего. Без неё
        // «закрыли >0» могло бы выполняться по любой причине.
        assert_eq!(
            a.refresh_congestion_control().expect("refresh on idle"),
            0,
            "на узле без соединений закрывать нечего"
        );

        let b_addr = b.local_addr().expect("b addr");
        a.dial(b_addr).await.expect("dial b");
        assert_eq!(a.connections.lock().len(), 1, "дозвон должен дать соединение");

        assert_eq!(
            a.refresh_congestion_control().expect("refresh with a link"),
            1,
            "живое соединение обязано быть закрыто, иначе оно доедет на старом контроллере"
        );
        assert!(
            a.connections.lock().is_empty(),
            "закрытые соединения не должны оставаться в кэше — иначе следующий дозвон переиспользует их"
        );

        // И узел остаётся рабочим: дозвон после смены проходит заново.
        a.dial(b_addr).await.expect("re-dial after the change");
        assert_eq!(a.connections.lock().len(), 1);
    }

    #[test]
    fn the_stats_line_mentions_the_bdp_cap_only_when_the_cap_is_installed() {
        let stats = quinn::ConnectionStats::default();
        let remote = loopback(4433);

        let without =
            quic_stats_line("out", remote, 0, &stats, false, None, DatagramQueueSnapshot::default(), None);
        assert!(
            !without.contains("bdp_cap"),
            "a default build has no cap; its trace must not grow a field about one: {without}"
        );

        let with = quic_stats_line(
            "out",
            remote, 0,
            &stats,
            false,
            Some(BdpCapSnapshot {
                uncapped_window: 2_097_152,
                cap: Some(245_760),
                min_rtt: Some(Duration::from_millis(44)),
                delivery_rate_bytes_per_sec: 2_300_000.0,
            }),
            DatagramQueueSnapshot::default(),
            None,
        );
        // The pair is the whole diagnostic: what the cap allowed vs what Cubic wanted.
        assert!(with.contains("bdp_cap=245760/2097152"), "{with}");
        assert!(with.contains("cap_min_rtt_us=44000"), "{with}");
        assert!(with.contains("cap_rate_mbit=18.40"), "{with}");
        assert!(
            with.starts_with(&without),
            "the cap fields must be appended, not woven in, so existing parsing keeps working"
        );
    }

    /// The datagram-queue instrument: what the emitter took is what the line says — peak bytes
    /// queued in quinn and how many sends found no room (quinn then drops the OLDEST datagram
    /// silently). A zero snapshot must print zeros, not vanish, so "never overflowed" is visible.
    #[test]
    fn the_stats_line_carries_the_datagram_queue_peak_and_overflows() {
        let stats = quinn::ConnectionStats::default();
        let quiet =
            quic_stats_line("out", loopback(4433), 0, &stats, false, None, DatagramQueueSnapshot::default(), None);
        assert!(quiet.contains("dgram_q_peak=0B dgram_overflow=0"), "{quiet}");
        let busy = quic_stats_line(
            "out",
            loopback(4433), 0,
            &stats,
            false,
            None,
            DatagramQueueSnapshot { peak_bytes: 11_441, overflows: 3 },
            None,
        );
        assert!(busy.contains("dgram_q_peak=11441B dgram_overflow=3"), "{busy}");
    }

    /// BBR paces at its own rate; Cubic paces from the window and has none to show.
    #[test]
    fn the_stats_line_carries_the_pacing_rate_when_the_controller_has_one() {
        let stats = quinn::ConnectionStats::default();
        let bbr = quic_stats_line("out", loopback(4433), 0, &stats, false, None, DatagramQueueSnapshot::default(), Some(12_500_000));
        assert!(bbr.contains("pacing_mbit=100 "), "{bbr}");
        let cubic = quic_stats_line("out", loopback(4433), 0, &stats, false, None, DatagramQueueSnapshot::default(), None);
        assert!(cubic.contains("pacing_mbit=- "), "{cubic}");
    }

    #[test]
    fn an_unmeasured_path_says_so_instead_of_printing_a_cap_of_zero() {
        let line = quic_stats_line(
            "in",
            loopback(4433), 0,
            &quinn::ConnectionStats::default(),
            false,
            Some(BdpCapSnapshot {
                uncapped_window: 12_000,
                cap: None,
                min_rtt: None,
                delivery_rate_bytes_per_sec: 0.0,
            }),
            DatagramQueueSnapshot::default(),
            None,
        );

        assert!(line.contains("bdp_cap=none/12000"), "{line}");
        assert!(line.contains("cap_min_rtt_us=none"), "{line}");
    }

    #[test]
    fn server_name_policy_resolves_per_choice_and_never_yields_an_invalid_name() {
        // Standard → the placeholder.
        assert_eq!(ServerNamePolicy::Standard.resolve(), DEFAULT_SERVER_NAME);
        // A valid custom host is presented as-is.
        assert_eq!(
            ServerNamePolicy::Custom("www.example.com".into()).resolve(),
            "www.example.com"
        );
        // Invalid customs fall back to the placeholder so a typo never breaks the dial.
        for bad in ["not a host", "127.0.0.1", "localhost", "-lead.com", "trail-.com", ""] {
            assert_eq!(
                ServerNamePolicy::Custom(bad.into()).resolve(),
                DEFAULT_SERVER_NAME,
                "invalid custom server name {bad:?} must fall back to the placeholder"
            );
        }
        // Random → a valid, non-placeholder DNS name that varies per call.
        let a = ServerNamePolicy::Random.resolve();
        let b = ServerNamePolicy::Random.resolve();
        assert!(is_valid_dns_server_name(&a), "random server name must be a valid DNS name: {a}");
        assert_ne!(a, DEFAULT_SERVER_NAME);
        assert_ne!(a, b, "random server name varies per connection");
    }

    /// A QUIC server whose cert resolver records the server name from each ClientHello, so a test
    /// can see exactly what the dialer presented on the wire.
    struct QuicServerNameCapture {
        cert: Arc<rustls::sign::CertifiedKey>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl std::fmt::Debug for QuicServerNameCapture {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("QuicServerNameCapture").finish_non_exhaustive()
        }
    }

    impl rustls::server::ResolvesServerCert for QuicServerNameCapture {
        fn resolve(
            &self,
            client_hello: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            if let Some(name) = client_hello.server_name() {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(name.to_string());
            }
            Some(Arc::clone(&self.cert))
        }
    }

    async fn spawn_quic_server_name_capture_server(
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> SocketAddr {
        let (cert, key_der) = derive_cert_from_signing_key(&fresh_signing_key()).expect("cert");
        let signing =
            rustls::crypto::ring::sign::any_supported_type(&key_der).expect("signing key");
        let certified = Arc::new(rustls::sign::CertifiedKey::new(vec![cert], signing));
        let resolver = Arc::new(QuicServerNameCapture { cert: certified, seen });
        let mut crypto = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_no_client_auth()
        .with_cert_resolver(resolver);
        crypto.alpn_protocols = vec![OMNI_MESH_ALPN.to_vec()];
        let server_config =
            quinn::ServerConfig::with_crypto(Arc::new(
                quinn::crypto::rustls::QuicServerConfig::try_from(crypto).expect("QUIC crypto"),
            ));
        let endpoint = Endpoint::server(server_config, loopback(0)).expect("server endpoint");
        let addr = endpoint.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    if let Ok(connecting) = incoming.accept() {
                        if let Ok(conn) = connecting.await {
                            let _ = conn.closed().await;
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_server_name_policy_changes_the_next_dial() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let first_addr = spawn_quic_server_name_capture_server(Arc::clone(&seen)).await;
        let second_addr = spawn_quic_server_name_capture_server(Arc::clone(&seen)).await;
        let client = QuicOverUdpInterface::bind_udp_with_server_name(
            loopback(0),
            ServerNamePolicy::Custom("first.example.com".into()),
            &fresh_signing_key(),
        )
        .expect("client");
        let first = client.dial(first_addr).await.expect("first dial");
        client.set_server_name(ServerNamePolicy::Custom("second.example.com".into()));
        let second = client.dial(second_addr).await.expect("second dial");
        let got = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            got,
            vec!["first.example.com".to_string(), "second.example.com".to_string()],
            "a live policy change reaches the next QUIC ClientHello"
        );
        client.close_neighbor(&first);
        client.close_neighbor(&second);
    }

    #[tokio::test]
    async fn bind_succeeds_on_ephemeral_port() {
        // H5: QUIC binding не требует special privileges и не конфликтует
        // с другими listeners — выбираем ephemeral port 0.
        let key = fresh_signing_key();
        let iface = QuicOverUdpInterface::bind(loopback(0), &key)
            .expect("bind should succeed on loopback");
        let local = iface.local_addr().unwrap();
        assert_eq!(local.ip(), Ipv4Addr::new(127, 0, 0, 1));
        assert!(local.port() != 0, "OS должна выдать non-zero port");
    }

    #[tokio::test]
    async fn id_includes_bound_address() {
        let key = fresh_signing_key();
        let iface = QuicOverUdpInterface::bind(loopback(0), &key).unwrap();
        let local = iface.local_addr().unwrap();
        let id_str = iface.id().0;
        assert!(id_str.starts_with("quic-udp-"));
        assert!(id_str.contains(&local.to_string()));
    }

    #[tokio::test]
    async fn bind_udp_reports_the_udp_carrier() {
        let key = fresh_signing_key();
        let udp = QuicOverUdpInterface::bind_udp(loopback(0), &key).unwrap();
        assert_eq!(udp.kind(), InterfaceKind::QuicOverUdp);
        assert!(udp.id().0.starts_with("quic-udp-"));
    }

    /// A frame of exactly `MAX_WIRE_FRAME` bytes arrives whole; one byte more is refused by the
    /// sender. Before, the sender wrote it and reported success while the receiving hop's stream
    /// read stopped at 64 KiB and dropped the frame — lost with nobody told.
    #[tokio::test]
    async fn a_frame_over_the_hop_limit_is_refused_by_the_sender_and_one_at_it_arrives() {
        use crate::protocol::MAX_WIRE_FRAME;
        let alice = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let bob = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let to_bob = alice.dial(bob.local_addr().unwrap()).await.expect("dial");

        let over = vec![9_u8; MAX_WIRE_FRAME + 1];
        let refused = alice.send_frame(&to_bob, &over).await.expect_err("over the limit");
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);

        let at = vec![7_u8; MAX_WIRE_FRAME];
        alice.send_frame(&to_bob, &at).await.expect("at the limit");
        let (_, got) = tokio::time::timeout(Duration::from_secs(5), bob.recv_frame())
            .await
            .expect("the frame at the limit arrives")
            .expect("recv ok");
        assert_eq!(got.len(), MAX_WIRE_FRAME);
    }

    /// A peer that lets us open no stream costs the sender nothing but the frames it does not take:
    /// the send returns at once, and past the limit it is refused.
    #[tokio::test]
    async fn a_peer_without_stream_credit_does_not_hold_the_sender() {
        let alice = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let mute = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let bob = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let to_mute = alice.dial(mute.local_addr().unwrap()).await.expect("dial");
        let to_bob = alice.dial(bob.local_addr().unwrap()).await.expect("dial");
        // All the credit there is, taken and never given back.
        let conn = alice.connections.lock().get(&to_mute).cloned().unwrap();
        let mut held = Vec::new();
        while let Ok(Ok(mut stream)) = tokio::time::timeout(Duration::from_millis(300), conn.open_uni()).await {
            stream.write_all(b"x").await.unwrap();
            held.push(stream);
        }
        let frame = vec![1_u8; 64 * 1024 - 64];
        let sends = async {
            let mut taken = 0;
            let refused = loop {
                match alice.send_frame(&to_mute, &frame).await {
                    Ok(()) => taken += 1,
                    Err(error) => break error,
                }
            };
            assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
            assert_eq!(taken, PARKED_BYTES_MAX / frame.len());
            alice.send_frame(&to_bob, b"for bob").await.expect("another peer is served");
            bob.recv_frame().await.expect("recv ok").1
        };
        let got = tokio::time::timeout(Duration::from_secs(5), sends).await.expect("no send waits for the peer");
        assert_eq!(got, b"for bob");
        // What waited leaves as soon as there is room.
        drop(held);
        let (_, first) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let got = mute.recv_frame().await.expect("recv ok");
                if got.1.len() == frame.len() {
                    break got;
                }
            }
        })
        .await
        .expect("a parked frame arrives");
        assert_eq!(first, frame);
    }

    #[tokio::test]
    async fn send_frame_to_unknown_neighbor_returns_error() {
        let key = fresh_signing_key();
        let iface = QuicOverUdpInterface::bind(loopback(0), &key).unwrap();
        let result = iface
            .send_frame(&NeighborId("nobody".to_string()), &[1, 2, 3])
            .await;
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotConnected);
    }

    /// Warm-rejoin: after a cached connection dies (peer/relay restart, NAT mapping
    /// drop), a re-dial of the SAME address must establish a FRESH connection instead
    /// of handing back the dead cached one. Regression for the relay-restart black-hole
    /// — `dial` reused a zombie connection, so every relayed send silently vanished and
    /// the mesh never reconnected to a restarted relay. See
    /// docs/bugs/relay-pairing-approval-gap.md.
    #[tokio::test]
    async fn redial_replaces_a_dead_cached_connection() {
        let alice_key = fresh_signing_key();
        let bob_key = fresh_signing_key();
        let alice = QuicOverUdpInterface::bind(loopback(0), &alice_key).unwrap();
        let bob = QuicOverUdpInterface::bind(loopback(0), &bob_key).unwrap();
        let bob_addr = bob.local_addr().unwrap();

        // First dial works.
        let n1 = alice.dial(bob_addr).await.expect("dial 1");
        alice.send_frame(&n1, b"first").await.expect("send 1");
        let (_, f1) = tokio::time::timeout(Duration::from_secs(3), bob.recv_frame())
            .await
            .expect("bob recv 1 within 3s")
            .expect("recv ok");
        assert_eq!(f1, b"first");

        // The cached connection dies (peer/relay went away).
        alice
            .connections
            .lock()
            .get(&n1)
            .expect("cached conn")
            .close(0u32.into(), b"bye");
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Re-dial the same address: must dial FRESH, not reuse the dead connection.
        // Without the fix this returns the zombie and the send below fails / never arrives.
        let n2 = alice.dial(bob_addr).await.expect("re-dial");
        alice
            .send_frame(&n2, b"after-restart")
            .await
            .expect("send over fresh conn");
        let got = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (_, f) = bob.recv_frame().await.expect("recv ok");
                if f == b"after-restart" {
                    return f;
                }
            }
        })
        .await
        .expect("bob receives over the fresh connection within 3s");
        assert_eq!(got, b"after-restart");
    }

    /// Встречный одновременный дозвон даёт ДВА соединения на одном 4-кортеже. У каждого — свой
    /// `NeighborId`: по каждому ходят кадры, и закрытие лишнего сообщается только под его id.
    /// Раньше id был адресом собеседника, оба соединения делили его, и закрытие лишнего сносило
    /// маршрут живого. См. docs/bugs/two-connections-shared-one-neighbour-id.md.
    #[tokio::test]
    async fn a_simultaneous_open_gives_two_connections_two_ids() {
        let a = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let b = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());

        // Both dials look for a live connection before either handshake can finish, so each
        // opens its own.
        let (ab, ba) = tokio::join!(a.dial(b_addr), b.dial(a_addr));
        let (ab, ba) = (ab.expect("a dials b"), ba.expect("b dials a"));

        a.send_frame(&ab, b"over-ab").await.expect("a sends over its dial");
        let (ab_at_b, f) = tokio::time::timeout(Duration::from_secs(3), b.recv_frame())
            .await
            .expect("b receives within 3s")
            .expect("recv ok");
        assert_eq!(f, b"over-ab");
        b.send_frame(&ba, b"over-ba").await.expect("b sends over its dial");
        let (ba_at_a, f) = tokio::time::timeout(Duration::from_secs(3), a.recv_frame())
            .await
            .expect("a receives within 3s")
            .expect("recv ok");
        assert_eq!(f, b"over-ba");
        assert_ne!(ab, ba_at_a, "на A два соединения обязаны различаться");
        assert_ne!(ba, ab_at_b, "на B тоже");

        // Negative half: the spare connection closes — the close names only it, and the other
        // connection keeps carrying frames.
        a.connections.lock().get(&ab).expect("a holds its dial").close(0u32.into(), b"spare");
        let closed_at_b = tokio::time::timeout(Duration::from_secs(3), b.recv_closed())
            .await
            .expect("b learns of the close within 3s")
            .expect("closed ok");
        assert_eq!(closed_at_b, ab_at_b, "закрытие сообщается под id закрытого соединения");
        b.send_frame(&ba, b"still-here").await.expect("the other connection is alive");
        let (_, f) = tokio::time::timeout(Duration::from_secs(3), a.recv_frame())
            .await
            .expect("a receives over the survivor within 3s")
            .expect("recv ok");
        assert_eq!(f, b"still-here");
        tokio::time::timeout(Duration::from_secs(3), async {
            while a.connections.lock().contains_key(&ab) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a closed connection removes itself from the table");
        assert!(a.connections.lock().contains_key(&ba_at_a), "выжившее остаётся");
    }

    /// A stopping node closes its connections, so the peer learns at once and drops the path,
    /// instead of sending into a dead connection until its liveness prune (~20 s) — the lost
    /// receipt after a client restart (docs/bugs/receipt-after-restart-fails-to-decrypt.md).
    /// Negative half: while the node is up, the peer hears no close.
    #[tokio::test]
    async fn closing_the_interface_tells_the_peer_at_once() {
        let a = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let b = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let ab = a.dial(b.local_addr().unwrap()).await.expect("a dials b");
        a.send_frame(&ab, b"hello").await.expect("send");
        let (at_b, _) = tokio::time::timeout(Duration::from_secs(3), b.recv_frame())
            .await
            .expect("b receives within 3s")
            .expect("recv ok");

        assert!(
            tokio::time::timeout(Duration::from_millis(300), b.recv_closed()).await.is_err(),
            "a live peer is not reported closed"
        );

        a.close().await;
        let closed = tokio::time::timeout(Duration::from_secs(1), b.recv_closed())
            .await
            .expect("b learns of the close well before any idle timeout")
            .expect("closed ok");
        assert_eq!(closed, at_b);
    }

    /// Обратный дозвон по адресу, с которого к нам уже пришло живое соединение, берёт его, а не
    /// открывает второе ("dial unless connected"). Отрицательная половина: после его закрытия
    /// дозвон открывает новое, с другим id.
    #[tokio::test]
    async fn dialing_back_reuses_the_accepted_connection_while_it_lives() {
        let a = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let b = QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).unwrap();
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());

        let ab = a.dial(b_addr).await.expect("a dials b");
        a.send_frame(&ab, b"hello").await.expect("send");
        let (accepted, _) = tokio::time::timeout(Duration::from_secs(3), b.recv_frame())
            .await
            .expect("b receives within 3s")
            .expect("recv ok");

        let back = b.dial(a_addr).await.expect("b dials back");
        assert_eq!(back, accepted, "живое принятое соединение переиспользуется");
        assert_eq!(b.connections.lock().len(), 1, "второе не открыто");

        b.connections.lock().get(&back).expect("held").close(0u32.into(), b"gone");
        let _ = tokio::time::timeout(Duration::from_secs(3), b.recv_closed()).await;
        let fresh = b.dial(a_addr).await.expect("b re-dials");
        assert_ne!(fresh, back, "мёртвое не возвращается — открыто новое соединение");
    }

    /// Phase α-1 F2 fix verification: outbound dial → bidirectional channel.
    /// Two interfaces, one dials the other, both can send + receive frames.
    #[tokio::test]
    async fn outbound_dial_supports_bidirectional_frames() {
        let alice_key = fresh_signing_key();
        let bob_key = fresh_signing_key();

        let alice = QuicOverUdpInterface::bind(loopback(0), &alice_key).unwrap();
        let bob = QuicOverUdpInterface::bind(loopback(0), &bob_key).unwrap();
        let bob_addr = bob.local_addr().unwrap();

        // Alice dials Bob.
        let bob_via_alice = alice.dial(bob_addr).await.expect("alice dials bob");

        // Alice sends → Bob receives.
        alice
            .send_frame(&bob_via_alice, b"hello bob")
            .await
            .expect("alice→bob send");

        let (alice_as_seen_by_bob, frame) = tokio::time::timeout(
            Duration::from_secs(3),
            bob.recv_frame(),
        )
        .await
        .expect("bob должен получить alice's frame в течение 3с")
        .expect("recv_frame не должен fail'нуть");
        assert_eq!(frame, b"hello bob");

        // Bob sends → Alice receives (this is the F2 fix path —
        // alice as outbound dialer должна также слушать).
        bob.send_frame(&alice_as_seen_by_bob, b"hello alice")
            .await
            .expect("bob→alice send");

        let (_, reply) = tokio::time::timeout(
            Duration::from_secs(3),
            alice.recv_frame(),
        )
        .await
        .expect("alice (outbound dialer) должна получить bob's reply — F2 fix")
        .expect("recv_frame не должен fail'нуть");
        assert_eq!(reply, b"hello alice");
    }

    #[tokio::test]
    async fn datagrams_flow_bidirectionally_over_dialed_connection() {
        // Media plane: once a connection exists, unreliable datagrams flow
        // both directions (opus/RTP rides this, not the reliable stream plane).
        let alice_key = fresh_signing_key();
        let bob_key = fresh_signing_key();

        let alice = QuicOverUdpInterface::bind(loopback(0), &alice_key).unwrap();
        let bob = QuicOverUdpInterface::bind(loopback(0), &bob_key).unwrap();
        assert!(alice.supports_datagrams() && bob.supports_datagrams());

        let bob_addr = bob.local_addr().unwrap();
        let bob_via_alice = alice.dial(bob_addr).await.expect("alice dials bob");

        // An opus-sized payload (≈ one 20 ms frame at 64 kbps).
        let media = vec![0xABu8; 160];
        alice
            .send_datagram(&bob_via_alice, &media)
            .await
            .expect("alice→bob datagram");

        let (alice_seen, got) =
            tokio::time::timeout(Duration::from_secs(3), bob.recv_datagram())
                .await
                .expect("bob receives datagram within 3s")
                .expect("recv_datagram ok");
        assert_eq!(got, media);

        // Reply on the same connection (outbound-dialer also receives — F2).
        bob.send_datagram(&alice_seen, b"pong")
            .await
            .expect("bob→alice datagram");
        let (_, reply) = tokio::time::timeout(Duration::from_secs(3), alice.recv_datagram())
            .await
            .expect("alice receives reply datagram within 3s")
            .expect("recv_datagram ok");
        assert_eq!(reply, b"pong");
    }

    mod path_flap;

    fn bound_with(limits: InboundLimits) -> Arc<QuicOverUdpInterface> {
        QuicOverUdpInterface::bind_udp_configured(loopback(0), ServerNamePolicy::Standard, &fresh_signing_key(), None, limits)
            .expect("bind")
    }

    fn dialer() -> Arc<QuicOverUdpInterface> {
        QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).expect("bind")
    }

    /// With two connections held, the third is refused at once, for the total and for one source
    /// alike; when one of the two ends, its place is free again. The server's own dials take none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connections_past_the_caps_are_refused_and_a_closed_one_gives_its_place_back() {
        for (total, per_source) in [(2, 100), (100, 2)] {
            let server = bound_with(InboundLimits { total, per_source, ..Default::default() });
            let at = server.local_addr().unwrap();
            let (a, b, c, reached) = (dialer(), dialer(), dialer(), dialer());
            server.dial(reached.local_addr().unwrap()).await.expect("the server's own dial");
            let held = a.dial(at).await.expect("first");
            b.dial(at).await.expect("second");
            let refused = tokio::time::timeout(Duration::from_secs(5), c.dial(at)).await.expect("refused at once, not timed out");
            assert!(refused.is_err(), "caps {total}/{per_source}: the third is refused");

            a.close_neighbor(&held);
            tokio::time::timeout(Duration::from_secs(10), async {
                while c.dial(at).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the place of the closed connection is free again");
        }
    }

    /// A connection that does not prove who it is ends at the deadline, however busy it is; a
    /// verified one goes on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unverified_connection_ends_at_the_deadline_and_a_verified_one_goes_on() {
        let deadline = Duration::from_millis(1500);
        let server = bound_with(InboundLimits { auth_deadline: deadline, ..Default::default() });
        let at = server.local_addr().unwrap();
        let (known, stranger) = (dialer(), dialer());
        let to_server = known.dial(at).await.expect("dial");
        known.send_frame(&to_server, b"who I am").await.unwrap();
        let (known_there, _) = tokio::time::timeout(Duration::from_secs(5), server.recv_frame()).await.unwrap().unwrap();
        assert!(server.mark_verified(&known_there));

        let from_stranger = stranger.dial(at).await.expect("dial");
        let busy = Arc::clone(&stranger);
        let on = from_stranger.clone();
        tokio::spawn(async move {
            while busy.send_frame(&on, b"hello").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        let closed = tokio::time::timeout(deadline + Duration::from_secs(5), stranger.recv_closed()).await
            .expect("the stranger is let go at the deadline").unwrap();
        assert_eq!(closed, from_stranger);
        assert!(known.connections.lock().contains_key(&to_server), "the verified one goes on");
        known.send_frame(&to_server, b"still here").await.expect("and carries frames");
        assert_eq!(server.auth.lock().len(), 1, "nothing is kept of the stranger");
        assert!(!server.mark_verified(&from_stranger), "a connection that is gone cannot be verified");
    }

    /// The deadline holds for a connection we dialed too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dialed_connection_left_unverified_is_closed() {
        let peer = dialer();
        let us = bound_with(InboundLimits { auth_deadline: Duration::from_millis(500), ..Default::default() });
        let neighbor = us.dial(peer.local_addr().unwrap()).await.expect("dial");
        let closed = tokio::time::timeout(Duration::from_secs(5), us.recv_closed()).await.expect("closed").unwrap();
        assert_eq!(closed, neighbor);
    }

    /// Under a pile of handshakes a new address is asked to show it receives our packets, and an
    /// ordinary dial passes that without noticing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dial_passes_the_address_check() {
        let server = bound_with(InboundLimits { retry_from: 0, ..Default::default() });
        let at = server.local_addr().unwrap();
        // A wire between the two, which notes the server's first packet.
        let wire = tokio::net::UdpSocket::bind(loopback(0)).await.unwrap();
        let wire_at = wire.local_addr().unwrap();
        let (first_tx, first_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut first_tx, mut client, mut buf) = (Some(first_tx), None, vec![0u8; 65536]);
            while let Ok((len, from)) = wire.recv_from(&mut buf).await {
                let to = if from == at {
                    if let Some(first) = first_tx.take() {
                        let _ = first.send(buf[0]);
                    }
                    client.expect("the client spoke first")
                } else {
                    client = Some(from);
                    at
                };
                let _ = wire.send_to(&buf[..len], to).await;
            }
        });
        let dialer = dialer();
        let neighbor = dialer.dial(wire_at).await.expect("dial through a retry");
        assert_eq!(first_rx.await.unwrap() & 0xF0, 0xF0, "the server's first packet is a QUIC Retry (RFC 9000, 17.2.5)");
        dialer.send_frame(&neighbor, b"through").await.unwrap();
        let (_, got) = tokio::time::timeout(Duration::from_secs(5), server.recv_frame()).await.unwrap().unwrap();
        assert_eq!(got, b"through");
    }
}
