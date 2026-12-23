//! The TCP hop as an [`Interface`]: TLS 1.3 over TCP, with our own multiplexing
//! ([`crate::tcp_hop`]) on top. This is the transport for any neighbour that is reached over TCP,
//! a peer or a relay alike (`docs/decisions/tcp-neighbor-without-quic.md`).
//!
//! One TLS session per neighbour. The certificate is derived from the node's `SigningKey`, so it
//! matches what the QUIC side presents; the client accepts any cert and verifies handshake
//! signatures exactly like the outer TLS transport (`OmniServerCertVerifier`). No ALPN. The TLS
//! exporter (`CHANNEL_BINDING_LABEL`) is the channel binding for the identity challenge.
//!
//! The client presents the same server-name policy as the QUIC side ([`ServerNamePolicy`]): the
//! server ignores the name and accepts any.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Weak};
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ed25519_dalek::SigningKey;
use omni_net_primitives::OmniServerCertVerifier;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::cert::{derive_cert_from_signing_key, CHANNEL_BINDING_BYTES, CHANNEL_BINDING_LABEL};
use crate::interface::{BulkStream, Interface, InterfaceId, InterfaceKind, NeighborId};
use crate::quic_interface::ServerNamePolicy;
use crate::tcp_hop::{
    drop_oldest_queue, DropOldestReceiver, DropOldestSender, HopBulkReader, HopBulkWriter,
    HopInbound, HopLimits, HopRole, HopSession, HopTraceMeta,
};
use crate::tcp_hop_socket::{tune_with_send_buffer, SocketTuner};
use crate::tcp_trace::tcp_trace;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_WAIT: Duration = Duration::from_secs(2);
const BROADCAST_TIMEOUT: Duration = Duration::from_millis(100);
const FRAME_MTU: usize = 64 * 1024;

/// Total concurrent inbound hop connections we will hold. Each one costs tasks and a socket, so an
/// uncapped accept loop on a public address is a remotely-killable resource-exhaustion DoS.
const MAX_HOP_CONNS: usize = 1024;
/// Per-source-IP cap. Deliberately generous because carrier CGNAT puts many users behind one egress
/// IP; it only blunts a single-IP flood — the absolute bound is [`MAX_HOP_CONNS`].
const MAX_HOP_CONNS_PER_IP: usize = 64;
/// How long an inbound conn may take to finish the TLS handshake before it is dropped and its slot
/// goes back. A real client does it in one round trip; a slow mobile link in a few.
const INBOUND_TLS_HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// How long a hop may hold its slot without passing the mesh identity challenge. A TLS session
/// alone proves nothing about identity, and every frame (PING, padding) would otherwise keep its
/// idle timer alive — so one IP could hold all its slots, and ~16 IPs all [`MAX_HOP_CONNS`], of a
/// public relay listener with unverified peers. Dialed hops are held to the same deadline and are
/// closed unverified too.
const HOP_AUTH_DEADLINE: Duration = Duration::from_secs(15);

fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn tls_err<E: fmt::Display>(e: E) -> io::Error {
    io::Error::other(format!("tcp hop TLS: {e}"))
}

pub(crate) fn client_config() -> io::Result<rustls::ClientConfig> {
    let config = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .dangerous()
        .with_custom_certificate_verifier(OmniServerCertVerifier::new())
        .with_no_client_auth();
    // No ALPN: the decision keeps the hop an ordinary TLS 1.3 stream, not a pretend HTTP/2.
    Ok(config)
}

async fn connect_hop_tls<S: AsyncRead + AsyncWrite + Unpin>(
    connector: &TlsConnector,
    policy: &ServerNamePolicy,
    stream: S,
) -> io::Result<tokio_rustls::client::TlsStream<S>> {
    let server_name = ServerName::try_from(policy.resolve()).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("server name: {e}"))
    })?;
    timeout(INBOUND_TLS_HANDSHAKE_LIMIT, connector.connect(server_name, stream))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP hop client TLS handshake timed out"))?
}

/// Complete the same TLS handshake as a hop dial, then release the connection.
pub(crate) async fn probe_tcp_hop(addr: SocketAddr) -> io::Result<()> {
    let connector = TlsConnector::from(Arc::new(client_config()?));
    let stream = TcpStream::connect(addr).await?;
    connect_hop_tls(&connector, &ServerNamePolicy::Standard, stream).await?;
    Ok(())
}

pub(crate) fn server_config(signing_key: &SigningKey) -> io::Result<rustls::ServerConfig> {
    let (cert, key) = derive_cert_from_signing_key(signing_key).map_err(tls_err)?;
    rustls::ServerConfig::builder_with_provider(ring_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(tls_err)?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(tls_err)
}

pub(crate) fn export_binding_client(conn: &rustls::ClientConnection) -> io::Result<[u8; CHANNEL_BINDING_BYTES]> {
    let mut binding = [0u8; CHANNEL_BINDING_BYTES];
    conn.export_keying_material(binding.as_mut(), CHANNEL_BINDING_LABEL, Some(b""))
        .map_err(tls_err)?;
    Ok(binding)
}

pub(crate) fn export_binding_server(conn: &rustls::ServerConnection) -> io::Result<[u8; CHANNEL_BINDING_BYTES]> {
    let mut binding = [0u8; CHANNEL_BINDING_BYTES];
    conn.export_keying_material(binding.as_mut(), CHANNEL_BINDING_LABEL, Some(b""))
        .map_err(tls_err)?;
    Ok(binding)
}

/// Per-session state the interface needs after the session is registered.
#[derive(Clone)]
struct Conn {
    session: Arc<HopSession>,
    remote: SocketAddr,
    binding: [u8; CHANNEL_BINDING_BYTES],
    /// Whether the mesh identity challenge proved this neighbour (see `Interface::mark_verified`).
    /// A hop is closed at [`HOP_AUTH_DEADLINE`] unless this reaches `Verified` first.
    auth: Arc<AuthState>,
}

const AUTH_PENDING: u8 = 0;
const AUTH_VERIFIED: u8 = 1;
const AUTH_ABORTING: u8 = 2;

/// The verification state of an accepted hop, changed atomically so the mesh's `mark_verified` and
/// the auth watchdog cannot both act on the same session. Whichever `compare_exchange` wins decides:
/// a hop verified at the deadline instant is never aborted afterwards, and a watchdog that won
/// cannot be overtaken by a late verification.
struct AuthState(AtomicU8);

impl AuthState {
    fn pending() -> Self {
        Self(AtomicU8::new(AUTH_PENDING))
    }

    /// `Pending -> Verified`. Returns whether the hop is verified (either this call won or it already
    /// was). `false` means the watchdog has claimed it for aborting.
    fn mark_verified(&self) -> bool {
        match self
            .0
            .compare_exchange(AUTH_PENDING, AUTH_VERIFIED, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            Err(state) => state == AUTH_VERIFIED,
        }
    }

    /// `Pending -> Aborting`. Returns whether this watchdog won the right to abort the session.
    fn begin_abort(&self) -> bool {
        self.0
            .compare_exchange(AUTH_PENDING, AUTH_ABORTING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// Senders fed by each session's pump. Cloned into every pump task.
#[derive(Clone)]
struct Channels {
    inbound: mpsc::Sender<(NeighborId, Vec<u8>)>,
    datagram: DropOldestSender<(NeighborId, Vec<u8>)>,
    closed: mpsc::Sender<NeighborId>,
    bulk: mpsc::Sender<(NeighborId, BulkStream)>,
}

/// The TCP hop interface. Construct with [`TcpHopInterface::new`], then either
/// [`serve`](Self::serve) a bound listener (the "TCP-вход") or dial with
/// [`connect_endpoint`](Interface::connect_endpoint).
pub struct TcpHopInterface {
    id: InterfaceId,
    /// The server-name policy for outgoing dials, resolved per connection (the server accepts any).
    /// Live: [`set_server_name`](Self::set_server_name) changes it for the next dial without a
    /// restart.
    server_name: StdRwLock<ServerNamePolicy>,
    connector: TlsConnector,
    acceptor: TlsAcceptor,
    sessions: Arc<StdMutex<HashMap<NeighborId, Conn>>>,
    next_id: Arc<AtomicU64>,
    channels: Channels,
    inbound_rx: AsyncMutex<mpsc::Receiver<(NeighborId, Vec<u8>)>>,
    datagram_rx: AsyncMutex<DropOldestReceiver<(NeighborId, Vec<u8>)>>,
    closed_rx: AsyncMutex<mpsc::Receiver<NeighborId>>,
    bulk_rx: AsyncMutex<mpsc::Receiver<(NeighborId, BulkStream)>>,
    /// Set by `close()` / `Drop`; accept loops, in-flight handshakes and new registrations stop.
    stopped: Arc<AtomicBool>,
    stop: Arc<tokio::sync::Notify>,
    /// Connection caps shared by EVERY serve loop on this interface (the relay serves its TCP listener and its
    /// TCP listener set from one interface; the caps must not multiply per listener).
    conn_caps: StdMutex<Option<Arc<ConnCaps>>>,
    /// How long a hop may wait for the identity challenge before it is closed. Short in tests via
    /// [`serve_with`](Self::serve_with); production uses [`HOP_AUTH_DEADLINE`].
    auth_deadline: Duration,
    /// The manual network-adapter pin: dials leave through the chosen adapter, and only
    /// connections that arrived on its addresses are taken. See [`omni_net_primitives::egress_pin::EgressPin`].
    egress: omni_net_primitives::egress_pin::EgressPin,
    /// Test-only SO_SNDBUF override for the baseline stand (0 = product tuning).
    #[cfg(test)]
    test_send_buffer: std::sync::atomic::AtomicUsize,
}

impl fmt::Debug for TcpHopInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpHopInterface")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl TcpHopInterface {
    /// Build the interface from the node identity key with the standard (placeholder) name policy.
    /// `label` names it in traces/ids (`tcp-hop-<label>`); a served listener passes its local
    /// address, a dialer `"dial"`.
    pub fn new(signing_key: &SigningKey, label: impl Into<String>) -> io::Result<Arc<Self>> {
        Self::new_with_server_name(signing_key, label, ServerNamePolicy::Standard)
    }

    /// [`new`](Self::new) with an explicit server-name policy, mirroring the QUIC transport.
    pub fn new_with_server_name(
        signing_key: &SigningKey,
        label: impl Into<String>,
        server_name: ServerNamePolicy,
    ) -> io::Result<Arc<Self>> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let connector = TlsConnector::from(Arc::new(client_config()?));
        let acceptor = TlsAcceptor::from(Arc::new(server_config(signing_key)?));

        let (inbound_tx, inbound_rx) = mpsc::channel(1024);
        let (datagram_tx, datagram_rx) = drop_oldest_queue(1024);
        let (closed_tx, closed_rx) = mpsc::channel(256);
        let (bulk_tx, bulk_rx) = mpsc::channel(32);

        Ok(Arc::new(Self {
            id: InterfaceId(format!("tcp-hop-{}", label.into())),
            server_name: StdRwLock::new(server_name),
            connector,
            acceptor,
            sessions: Arc::new(StdMutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(0)),
            channels: Channels {
                inbound: inbound_tx,
                datagram: datagram_tx,
                closed: closed_tx,
                bulk: bulk_tx,
            },
            inbound_rx: AsyncMutex::new(inbound_rx),
            datagram_rx: AsyncMutex::new(datagram_rx),
            closed_rx: AsyncMutex::new(closed_rx),
            bulk_rx: AsyncMutex::new(bulk_rx),
            stopped: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(tokio::sync::Notify::new()),
            conn_caps: StdMutex::new(None),
            auth_deadline: HOP_AUTH_DEADLINE,
            egress: omni_net_primitives::egress_pin::EgressPin::default(),
            #[cfg(test)]
            test_send_buffer: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    /// Set the manual network-adapter pin (see [`omni_net_primitives::egress_pin::EgressPin`]): later dials and accepts obey it.
    pub fn apply_egress(&self, state: omni_net_primitives::egress_pin::PinState) {
        self.egress.set(state);
    }

    /// Close every hop: after the pin changes, each is redialed under the new one.
    pub fn close_all_neighbors(&self) {
        let sessions: Vec<Arc<HopSession>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|conn| Arc::clone(&conn.session))
            .collect();
        for session in sessions {
            session.close();
        }
    }

    /// Whether a connection that arrived on `stream` may be taken under the pin.
    fn admits(&self, stream: &TcpStream) -> bool {
        stream.local_addr().map_or(true, |local| self.egress.admits_local(local.ip()))
    }

    /// Accept TLS hop connections on an already-bound listener until it errors. Caps are
    /// [`MAX_HOP_CONNS`] / [`MAX_HOP_CONNS_PER_IP`], the handshake is bounded by
    /// [`INBOUND_TLS_HANDSHAKE_LIMIT`], and an accepted hop must be verified within
    /// [`HOP_AUTH_DEADLINE`].
    pub async fn serve(self: Arc<Self>, listener: TcpListener) -> io::Result<()> {
        let auth_deadline = self.auth_deadline;
        self.serve_with(
            listener,
            MAX_HOP_CONNS,
            MAX_HOP_CONNS_PER_IP,
            INBOUND_TLS_HANDSHAKE_LIMIT,
            auth_deadline,
        )
        .await
    }

    /// [`serve`](Self::serve) with explicit limits, for tests. Takes `Arc<Self>` because the
    /// accept loop holds only a `Weak`: otherwise the loop would keep the interface alive and its
    /// `Drop` could never stop it. The caller keeps its own strong handle.
    pub async fn serve_with(
        self: Arc<Self>,
        listener: TcpListener,
        max_total: usize,
        max_per_ip: usize,
        handshake: Duration,
        auth_deadline: Duration,
    ) -> io::Result<()> {
        let caps = self.conn_caps(max_total, max_per_ip);
        let weak = Arc::downgrade(&self);
        drop(self);
        serve_loop(weak, listener, handshake, auth_deadline, caps).await
    }

    /// Run the TLS client handshake over an already-connected TCP stream and start a dialer
    /// session. Used by [`connect_endpoint`](Interface::connect_endpoint) and by the TCP hole
    /// punch, which hands over a connected stream and decides who is the TLS client.
    pub async fn connect_over(&self, stream: TcpStream) -> io::Result<NeighborId> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err(closed_interface());
        }
        let remote = stream
            .peer_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let send_buffer = self.send_buffer_override();
        let (stream, tuner) = tune_with_send_buffer(stream, send_buffer);
        let server_name_policy = self
            .server_name
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let tls = connect_hop_tls(&self.connector, &server_name_policy, stream).await?;
        let binding = export_binding_client(tls.get_ref().1)?;
        self.register(tls, remote, binding, tuner, HopRole::Dialer)
    }

    /// Run the TLS server handshake over an already-connected TCP stream and start a listener
    /// session. The mirror of [`connect_over`](Self::connect_over) for the hole punch.
    pub async fn accept_over(&self, stream: TcpStream) -> io::Result<NeighborId> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err(closed_interface());
        }
        if !self.admits(&stream) {
            return Err(omni_net_primitives::egress_pin::adapter_missing());
        }
        let remote = stream
            .peer_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let send_buffer = self.send_buffer_override();
        let (stream, tuner) = tune_with_send_buffer(stream, send_buffer);
        let tls = timeout(
            INBOUND_TLS_HANDSHAKE_LIMIT,
            self.acceptor.accept(stream),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP hop server TLS handshake timed out"))??;
        let binding = export_binding_server(tls.get_ref().1)?;
        self.register(tls, remote, binding, tuner, HopRole::Listener)
    }

    fn register<S>(
        &self,
        tls: S,
        remote: SocketAddr,
        binding: [u8; CHANNEL_BINDING_BYTES],
        tuner: SocketTuner,
        role: HopRole,
    ) -> io::Result<NeighborId>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let dir = match role {
            HopRole::Dialer => "out",
            HopRole::Listener => "in",
        };
        let (session, inbound) = HopSession::start_traced(
            tls,
            role,
            HopLimits::default(),
            HopTraceMeta { dir, remote },
        );
        let neighbor = neighbor_id(&self.next_id, remote);
        spawn_session(
            Arc::clone(&self.sessions),
            self.channels.clone(),
            session,
            inbound,
            neighbor.clone(),
            remote,
            binding,
            tuner,
            None,
            Arc::clone(&self.stopped),
            Arc::new(AuthState::pending()),
            Some(self.auth_deadline),
        );
        if self.stopped.load(Ordering::Relaxed) {
            // `close()` raced the registration; `spawn_session` refused it.
            return Err(closed_interface());
        }
        Ok(neighbor)
    }

    /// Baseline-only: force SO_SNDBUF on the hop's sockets (0 restores product tuning).
    #[cfg(test)]
    pub(crate) fn set_test_send_buffer(&self, bytes: usize) {
        self.test_send_buffer.store(bytes, Ordering::Relaxed);
    }

    fn send_buffer_override(&self) -> Option<usize> {
        #[cfg(test)]
        {
            let bytes = self.test_send_buffer.load(Ordering::Relaxed);
            (bytes > 0).then_some(bytes)
        }
        #[cfg(not(test))]
        {
            None
        }
    }

    fn conn(&self, neighbor: &NeighborId) -> Option<Conn> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(neighbor)
            .cloned()
    }

    /// Test-only: a `Weak` to a registered session, so a test can see WHEN the interface and the
    /// watchdog drop their strong handles (a closed hop must not be held to the auth deadline).
    #[cfg(test)]
    pub(crate) fn session_weak(&self, neighbor: &NeighborId) -> Option<Weak<HopSession>> {
        self.conn(neighbor).map(|conn| Arc::downgrade(&conn.session))
    }

    /// The mesh identity challenge proved `neighbor`: lift its post-TLS auth deadline.
    fn mark_neighbor_verified(&self, neighbor: &NeighborId) -> bool {
        self.conn(neighbor).is_some_and(|conn| conn.auth.mark_verified())
    }

    /// The server-name policy applied to the next outgoing dial.
    pub fn server_name_policy(&self) -> ServerNamePolicy {
        self.server_name.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Change the server-name policy for the NEXT outgoing dial. The policy is resolved per
    /// connection, so this takes effect without a restart; an in-flight dial keeps the name it got.
    pub fn set_server_name(&self, server_name: ServerNamePolicy) {
        *self.server_name.write().unwrap_or_else(|e| e.into_inner()) = server_name;
    }

    /// The connection caps shared by every serve loop on this interface. The first `serve_with` sets
    /// them; later loops reuse them so a relay's two listeners cannot double the peer budget.
    fn conn_caps(&self, max_total: usize, max_per_ip: usize) -> Arc<ConnCaps> {
        let mut slot = self.conn_caps.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            slot.get_or_insert_with(|| Arc::new(ConnCaps::new(max_total, max_per_ip))),
        )
    }
}

/// The accept loop. A transient `accept()` error (ECONNABORTED, WSAECONNRESET, EMFILE) is traced
/// and retried, never fatal. The loop owns no strong reference to the interface, so dropping the
/// last owner stops it; `close()` also sets `stopped` and wakes it.
/// Connection caps shared by every serve loop on one interface.
struct ConnCaps {
    total: Arc<Semaphore>,
    per_ip: StdMutex<HashMap<IpAddr, usize>>,
    max_total: usize,
    max_per_ip: usize,
}

impl ConnCaps {
    fn new(max_total: usize, max_per_ip: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(max_total)),
            per_ip: StdMutex::new(HashMap::new()),
            max_total,
            max_per_ip,
        }
    }
}

async fn serve_loop(
    weak: Weak<TcpHopInterface>,
    listener: TcpListener,
    handshake: Duration,
    auth_deadline: Duration,
    caps: Arc<ConnCaps>,
) -> io::Result<()> {
    loop {
        let Some(this) = weak.upgrade() else {
            return Ok(());
        };
        if this.stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        let stop = Arc::clone(&this.stop);
        // Do not hold a strong reference while waiting: otherwise the last owner dropping its
        // `Arc` could not run `Drop` until the next timer tick.
        drop(this);
        let accepted = tokio::select! {
            biased;
            _ = stop.notified() => return Ok(()),
            // A missed notification cannot strand the loop: re-check once a second.
            _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
            res = listener.accept() => res,
        };

        let (tcp, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(err) => {
                tcp_trace("tcp-hop/accept-fail", &format!("{err}"));
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let ip = peer.ip();
        if weak.upgrade().is_some_and(|this| !this.admits(&tcp)) {
            tcp_trace("tcp-hop/drop", &format!("{peer} came in off the chosen network adapter"));
            continue;
        }
        let Ok(permit) = Arc::clone(&caps.total).try_acquire_owned() else {
            tcp_trace("tcp-hop/drop", &format!("at capacity {}; dropped {ip}", caps.max_total));
            continue;
        };
        {
            let mut map = caps.per_ip.lock().unwrap_or_else(|e| e.into_inner());
            let n = map.entry(ip).or_insert(0);
            if *n >= caps.max_per_ip {
                tcp_trace("tcp-hop/drop", &format!("per-ip cap {} for {ip}", caps.max_per_ip));
                continue;
            }
            *n += 1;
        }

        let slot = Slot {
            _permit: permit,
            caps: Arc::clone(&caps),
            ip,
        };
        let weak = weak.clone();
        tokio::spawn(async move {
            let Some(this) = weak.upgrade() else {
                return;
            };
            let acceptor = this.acceptor.clone();
            let sessions = Arc::clone(&this.sessions);
            let channels = this.channels.clone();
            let next_id = Arc::clone(&this.next_id);
            let stopped = Arc::clone(&this.stopped);
            let send_buffer = this.send_buffer_override();
            drop(this);

            let (tcp, tuner) = tune_with_send_buffer(tcp, send_buffer);
            let tls = match timeout(handshake, acceptor.accept(tcp)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(e)) => {
                    tcp_trace("tcp-hop/tls-fail", &format!("peer={peer} err={e}"));
                    return;
                }
                Err(_) => {
                    tcp_trace(
                        "tcp-hop/tls-fail",
                        &format!("peer={peer} no handshake within {handshake:?}"),
                    );
                    return;
                }
            };
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            let binding = match export_binding_server(tls.get_ref().1) {
                Ok(binding) => binding,
                Err(e) => {
                    tcp_trace("tcp-hop/binding-fail", &format!("peer={peer} err={e}"));
                    return;
                }
            };
            let (session, inbound) = HopSession::start_traced(
                tls,
                HopRole::Listener,
                HopLimits::default(),
                HopTraceMeta {
                    dir: "in",
                    remote: peer,
                },
            );
            let neighbor = neighbor_id(&next_id, peer);
            spawn_session(
                sessions,
                channels,
                session,
                inbound,
                neighbor,
                peer,
                binding,
                tuner,
                Some(slot),
                stopped,
                Arc::new(AuthState::pending()),
                Some(auth_deadline),
            );
        });
    }
}

fn neighbor_id(next_id: &AtomicU64, remote: SocketAddr) -> NeighborId {
    let n = next_id.fetch_add(1, Ordering::Relaxed);
    NeighborId(format!("tcp-{remote}-{n}"))
}

/// One accept slot: holds the global permit and the per-IP share until the session pump ends.
struct Slot {
    _permit: OwnedSemaphorePermit,
    caps: Arc<ConnCaps>,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut map = self.caps.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = map.get_mut(&self.ip) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_session(
    sessions: Arc<StdMutex<HashMap<NeighborId, Conn>>>,
    channels: Channels,
    session: HopSession,
    inbound: HopInbound,
    neighbor: NeighborId,
    remote: SocketAddr,
    binding: [u8; CHANNEL_BINDING_BYTES],
    tuner: SocketTuner,
    slot: Option<Slot>,
    stopped: Arc<AtomicBool>,
    auth: Arc<AuthState>,
    auth_deadline: Option<Duration>,
) {
    let session = Arc::new(session);
    {
        let mut map = sessions.lock().unwrap_or_else(|e| e.into_inner());
        // `close()` may have run while this handshake was in flight: never adopt a new neighbour.
        if stopped.load(Ordering::Relaxed) {
            return;
        }
        map.insert(
            neighbor.clone(),
            Conn {
                session: Arc::clone(&session),
                remote,
                binding,
                auth: Arc::clone(&auth),
            },
        );
    }

    // One task per plane: a slow control consumer backpressures only the control plane; media,
    // bulk accepts and close detection keep moving.
    let HopInbound {
        control,
        media,
        bulk,
        closed,
    } = inbound;
    tokio::spawn(control_task(control, channels.inbound, neighbor.clone()));
    tokio::spawn(media_task(media, channels.datagram, neighbor.clone()));
    tokio::spawn(bulk_task(bulk, channels.bulk, neighbor.clone()));

    // A hop that never passes the identity challenge must not keep its slot: frames on their own
    // (PING/padding) only keep the idle timer alive, they prove nothing. Abort it hard so
    // `closed_task` frees the slot at once.
    if let Some(deadline) = auth_deadline {
        tokio::spawn(auth_watchdog(
            neighbor.clone(),
            Arc::clone(&session),
            Arc::clone(&auth),
            deadline,
        ));
    }

    tokio::spawn(closed_task(
        sessions,
        channels.closed,
        neighbor,
        closed,
        tuner,
        slot,
    ));
}

/// Ends an accepted hop that the mesh has not verified by `deadline`. The deadline sleep is raced
/// against the session's own close, so a hop that goes away early releases the watchdog's strong
/// handle (and the sessions map is not held at all) at once instead of at the deadline. The abort is
/// decided by the [`AuthState`] compare-exchange: a verification that wins is never aborted.
async fn auth_watchdog(
    neighbor: NeighborId,
    session: Arc<HopSession>,
    auth: Arc<AuthState>,
    deadline: Duration,
) {
    tokio::select! {
        _ = tokio::time::sleep(deadline) => {}
        _ = session.wait_closed() => return,
    }
    if !auth.begin_abort() {
        return;
    }
    tcp_trace(
        "tcp-hop/auth-timeout",
        &format!("{neighbor:?} not verified within {deadline:?}"),
    );
    session.abort(io::Error::new(
        io::ErrorKind::TimedOut,
        "TCP hop not verified in time",
    ));
}

async fn control_task(
    mut rx: mpsc::Receiver<Vec<u8>>,
    tx: mpsc::Sender<(NeighborId, Vec<u8>)>,
    neighbor: NeighborId,
) {
    while let Some(frame) = rx.recv().await {
        if tx.send((neighbor.clone(), frame)).await.is_err() {
            break;
        }
    }
}

async fn media_task(
    mut rx: DropOldestReceiver<Vec<u8>>,
    tx: DropOldestSender<(NeighborId, Vec<u8>)>,
    neighbor: NeighborId,
) {
    while let Some(datagram) = rx.recv().await {
        tx.push((neighbor.clone(), datagram));
    }
}

async fn bulk_task(
    mut rx: mpsc::Receiver<(HopBulkWriter, HopBulkReader)>,
    tx: mpsc::Sender<(NeighborId, BulkStream)>,
    neighbor: NeighborId,
) {
    while let Some((send, recv)) = rx.recv().await {
        let stream = BulkStream {
            send: Box::new(send),
            recv: Box::new(recv),
        };
        if tx.send((neighbor.clone(), stream)).await.is_err() {
            break;
        }
    }
}

/// Watches the session's end, removes it and reports it with a non-blocking `try_send` (like
/// `quic_interface.rs`). It owns the accept slot and socket tuner and releases them here, with no
/// wait that could block on a slow consumer.
async fn closed_task(
    sessions: Arc<StdMutex<HashMap<NeighborId, Conn>>>,
    closed_tx: mpsc::Sender<NeighborId>,
    neighbor: NeighborId,
    closed: oneshot::Receiver<io::Error>,
    tuner: SocketTuner,
    slot: Option<Slot>,
) {
    let _ = closed.await;
    sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&neighbor);
    drop(slot);
    drop(tuner);
    let _ = closed_tx.try_send(neighbor);
}

#[async_trait]
impl Interface for TcpHopInterface {
    fn id(&self) -> InterfaceId {
        self.id.clone()
    }

    fn kind(&self) -> InterfaceKind {
        InterfaceKind::Tcp
    }

    fn mtu(&self) -> usize {
        // The control frame's own ceiling: one frame can be up to 64 KiB.
        FRAME_MTU
    }

    fn bandwidth_estimate(&self) -> u64 {
        1_000_000_000
    }

    fn latency_estimate(&self) -> Duration {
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
        let socket = if addr.is_ipv6() { tokio::net::TcpSocket::new_v6()? } else { tokio::net::TcpSocket::new_v4()? };
        if !self.egress.admits_remote(addr.ip()) {
            return Err(omni_net_primitives::egress_pin::family_missing());
        }
        // Tokio's IPv6 TCP socket is v6-only on Windows (the system default there).
        let family = if addr.is_ipv6() {
            omni_net_primitives::egress_pin::SocketFamily::V6Only
        } else {
            omni_net_primitives::egress_pin::SocketFamily::V4
        };
        self.egress.apply(socket2::SockRef::from(&socket), family)?;
        let stream = timeout(CONNECT_TIMEOUT, socket.connect(addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("TCP connect to {addr} timed out")))??;
        self.connect_over(stream).await
    }

    async fn connect_tcp_over(&self, stream: TcpStream) -> io::Result<NeighborId> {
        self.connect_over(stream).await
    }

    async fn accept_tcp_over(&self, stream: TcpStream) -> io::Result<NeighborId> {
        self.accept_over(stream).await
    }

    async fn send_frame(&self, neighbor: &NeighborId, frame: &[u8]) -> io::Result<()> {
        let conn = self.conn(neighbor).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("no TCP hop to {neighbor:?}"),
            )
        })?;
        crate::frame_tally::note_sent(frame);
        conn.session.send_control(frame).await
    }

    async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
        let mut rx = self.inbound_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("TCP hop inbound channel closed"))
    }

    async fn broadcast_frame(&self, frame: &[u8]) -> io::Result<()> {
        let sessions: Vec<(NeighborId, Arc<HopSession>)> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(neighbor, conn)| (neighbor.clone(), Arc::clone(&conn.session)))
            .collect();
        // Never let one stalled neighbour hold the whole broadcast: each send gets its own
        // short deadline and failures are only traced.
        for (neighbor, session) in sessions {
            match timeout(BROADCAST_TIMEOUT, session.send_control(frame)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tcp_trace("tcp-hop/broadcast-fail", &format!("{neighbor:?}: {e}"));
                }
                Err(_) => {
                    tcp_trace("tcp-hop/broadcast-fail", &format!("{neighbor:?}: timed out"));
                }
            }
        }
        Ok(())
    }

    fn supports_datagrams(&self) -> bool {
        true
    }

    async fn send_datagram(&self, neighbor: &NeighborId, payload: &[u8]) -> io::Result<()> {
        let conn = self.conn(neighbor).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("no TCP hop to {neighbor:?}"),
            )
        })?;
        conn.session.send_media(payload)
    }

    async fn recv_datagram(&self) -> io::Result<(NeighborId, Vec<u8>)> {
        let mut rx = self.datagram_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("TCP hop datagram channel closed"))
    }

    fn supports_bulk_streams(&self) -> bool {
        true
    }

    async fn open_bulk_stream(&self, neighbor: &NeighborId) -> io::Result<BulkStream> {
        let conn = self.conn(neighbor).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("no TCP hop to {neighbor:?}"),
            )
        })?;
        let (send, recv) = conn.session.open_bulk().await?;
        Ok(BulkStream {
            send: Box::new(send),
            recv: Box::new(recv),
        })
    }

    async fn accept_bulk_stream(&self) -> io::Result<(NeighborId, BulkStream)> {
        let mut rx = self.bulk_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("TCP hop bulk channel closed"))
    }

    async fn recv_closed(&self) -> io::Result<NeighborId> {
        let mut rx = self.closed_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("TCP hop closed channel closed"))
    }

    async fn close(&self) {
        // Stop every accept loop, in-flight handshake and new registration first.
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        self.stop.notify_one();

        let sessions: Vec<Arc<HopSession>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|conn| Arc::clone(&conn.session))
            .collect();
        for session in &sessions {
            session.close();
        }
        let deadline = Instant::now() + CLOSE_WAIT;
        while Instant::now() < deadline {
            let empty = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
            if empty {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn close_neighbor(&self, neighbor: &NeighborId) {
        if let Some(conn) = self.conn(neighbor) {
            conn.session.close();
        }
    }

    fn mark_verified(&self, neighbor: &NeighborId) -> bool {
        self.mark_neighbor_verified(neighbor)
    }

    fn channel_binding(&self, neighbor: &NeighborId) -> Option<[u8; CHANNEL_BINDING_BYTES]> {
        self.conn(neighbor).map(|conn| conn.binding)
    }

    fn remote_addr(&self, neighbor: &NeighborId) -> Option<SocketAddr> {
        self.conn(neighbor).map(|conn| conn.remote)
    }

    fn owns_liveness(&self) -> bool {
        true
    }

    fn connection_rtt(&self, neighbor: &NeighborId) -> Option<Duration> {
        // The hop measures RTT with PING/PONG (EWMA), not the kernel's TCP_INFO: one number per
        // neighbour that also works on every platform, and no second socket handle to keep.
        self.conn(neighbor).and_then(|conn| conn.session.rtt())
    }
}

impl Drop for TcpHopInterface {
    fn drop(&mut self) {
        // The accept loop holds only a `Weak`, so this runs when the last owner goes away. Stop
        // the loops, then tell every session to do its graceful close (a sync `Drop` cannot wait
        // for GOAWAY; the session tasks do that if the runtime is still alive).
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.notify_waiters();
        self.stop.notify_one();
        let sessions: Vec<Arc<HopSession>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|conn| Arc::clone(&conn.session))
            .collect();
        for session in &sessions {
            session.close();
        }
    }
}

fn closed_interface() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "TCP hop interface closed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interface::Interface;
    use ed25519_dalek::SigningKey;
    use rand_core::OsRng;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    fn key() -> SigningKey {
        SigningKey::generate(&mut OsRng)
    }

    async fn serve_on(listener: TcpListener) -> (Arc<TcpHopInterface>, SocketAddr) {
        let addr = listener.local_addr().expect("bound addr");
        let iface = TcpHopInterface::new(&key(), format!("listener-{addr}")).expect("interface");
        let server = Arc::clone(&iface);
        tokio::spawn(async move {
            let _ = server.serve(listener).await;
        });
        (iface, addr)
    }

    async fn listener_pair() -> (Arc<TcpHopInterface>, SocketAddr, Arc<TcpHopInterface>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let (server, addr) = serve_on(listener).await;
        let dialer = TcpHopInterface::new(&key(), "dial").expect("dialer");
        (server, addr, dialer)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_frames_flow_both_ways() {
        let (server, addr, dialer) = listener_pair().await;
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");

        dialer.send_frame(&nb, b"hello").await.expect("send");
        let (na, got) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        assert_eq!(got, b"hello");

        server.send_frame(&na, b"world").await.expect("reply");
        let (nb2, got) = timeout(Duration::from_secs(5), dialer.recv_frame())
            .await
            .expect("reply within time")
            .expect("recv");
        assert_eq!(nb2, nb);
        assert_eq!(got, b"world");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagrams_flow() {
        let (server, addr, dialer) = listener_pair().await;
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");
        dialer
            .send_datagram(&nb, b"media")
            .await
            .expect("send datagram");
        let (_na, got) = timeout(Duration::from_secs(5), server.recv_datagram())
            .await
            .expect("datagram within time")
            .expect("recv datagram");
        assert_eq!(got, b"media");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eight_mebibytes_of_bulk_arrive_byte_exact() {
        let (server, addr, dialer) = listener_pair().await;
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");

        let stream = dialer.open_bulk_stream(&nb).await.expect("open bulk");
        let (_na, peer) = timeout(Duration::from_secs(5), server.accept_bulk_stream())
            .await
            .expect("accept within time")
            .expect("accept bulk");

        let BulkStream { send, recv: _keep_send_side } = stream;
        let BulkStream {
            send: _keep_recv_side,
            mut recv,
        } = peer;
        let data: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 256) as u8).collect();
        let expected = data.clone();
        let writer = tokio::spawn(async move {
            let mut send = send;
            send.write_all(&data).await.expect("write bulk");
            send.shutdown().await.expect("shutdown bulk");
        });

        let mut got = Vec::new();
        timeout(Duration::from_secs(60), recv.read_to_end(&mut got))
            .await
            .expect("bulk within time")
            .expect("read bulk");
        writer.await.expect("writer task");
        assert_eq!(got.len(), expected.len());
        assert_eq!(got, expected);
    }

    /// Plan item 7c (see the plan doc): where a TCP hop loses speed against QUIC on
    /// loopback. One bulk stream of `OMNI_HOP_MEASURE_MIB` (default 256) through three stacks that
    /// add one layer each — the mux over memory, the mux over a plain loopback TCP socket, the full
    /// hop (TLS 1.3 over TCP). Release build; it only prints numbers.
    ///
    /// `cargo test --release -p omni-network hop_bulk_throughput_by_layer -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "measurement, prints numbers"]
    async fn hop_bulk_throughput_by_layer() {
        use crate::tcp_hop::{HopLimits, HopRole, HopSession};
        let mib: usize = std::env::var("OMNI_HOP_MEASURE_MIB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(256);
        let total = mib * 1024 * 1024;

        async fn pump(
            mut send: impl AsyncWrite + Unpin + Send + 'static,
            mut recv: impl AsyncRead + Unpin,
            total: usize,
        ) -> f64 {
            let writer = tokio::spawn(async move {
                let chunk = vec![0x5A_u8; 256 * 1024];
                let mut left = total;
                while left > 0 {
                    let n = left.min(chunk.len());
                    send.write_all(&chunk[..n]).await.expect("write");
                    left -= n;
                }
                send.shutdown().await.expect("finish");
            });
            let started = Instant::now();
            let mut buf = vec![0_u8; 256 * 1024];
            let mut got = 0_usize;
            loop {
                let n = recv.read(&mut buf).await.expect("read");
                if n == 0 {
                    break;
                }
                got += n;
            }
            writer.await.expect("writer");
            assert_eq!(got, total);
            total as f64 / 1_048_576.0 / started.elapsed().as_secs_f64()
        }

        for run in 0..3 {
            // 1. The mux alone, over an in-memory pipe.
            let (a, b) = tokio::io::duplex(1024 * 1024);
            let (sa, _ia, _sb, mut ib) = {
                let (sa, ia) = HopSession::start(a, HopRole::Dialer, HopLimits::default());
                let (sb, ib) = HopSession::start(b, HopRole::Listener, HopLimits::default());
                (sa, ia, sb, ib)
            };
            let (w, _r) = sa.open_bulk().await.expect("open");
            let (_pw, pr) = ib.bulk.recv().await.expect("accept");
            let memory = pump(w, pr, total).await;

            // 2. The mux over a plain loopback TCP socket, no TLS.
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let (dialed, accepted) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let dialed = dialed.expect("connect");
            let (accepted, _) = accepted.expect("accept");
            dialed.set_nodelay(true).expect("nodelay");
            accepted.set_nodelay(true).expect("nodelay");
            let (sa, _ia) = HopSession::start(dialed, HopRole::Dialer, HopLimits::default());
            let (_sb, mut ib) = HopSession::start(accepted, HopRole::Listener, HopLimits::default());
            let (w, _r) = sa.open_bulk().await.expect("open");
            let (_pw, pr) = ib.bulk.recv().await.expect("accept");
            let tcp = pump(w, pr, total).await;

            // 3. The full hop: TLS 1.3 over TCP, as the mesh uses it.
            let (server, addr, dialer) = listener_pair().await;
            let nb = dialer.connect_endpoint(&addr.to_string()).await.expect("dial");
            let stream = dialer.open_bulk_stream(&nb).await.expect("open bulk");
            let (_na, peer) = server.accept_bulk_stream().await.expect("accept bulk");
            let tls = pump(stream.send, peer.recv, total).await;

            eprintln!(
                "hop-measure run={run} size={mib}MiB memory={memory:.0} tcp={tcp:.0} tls={tls:.0} MB/s"
            );
        }
    }

    /// A plain byte pump that re-chunks every read (up to 4 KiB). It models the baseline's TCP
    /// forwarder: frames are split and merged, so the hop's parser must never assume one read is a
    /// whole frame.
    async fn pump_bytes<R, W>(mut r: R, mut w: W)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buf = [0u8; 4096];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_survives_a_rechunking_byte_pump() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let (server, tcp_listener) = serve_on(listener).await;
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let proxy = proxy_listener.local_addr().expect("proxy addr");
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = proxy_listener.accept().await else {
                    break;
                };
                let Ok(upstream) = TcpStream::connect(tcp_listener).await else {
                    continue;
                };
                let (client_r, client_w) = client.into_split();
                let (target_r, target_w) = upstream.into_split();
                tokio::spawn(pump_bytes(client_r, target_w));
                tokio::spawn(pump_bytes(target_r, client_w));
            }
        });

        let dialer = TcpHopInterface::new(&key(), "dial").expect("dialer");
        let nb = dialer
            .connect_endpoint(&proxy.to_string())
            .await
            .expect("dial through proxy");
        let stream = dialer.open_bulk_stream(&nb).await.expect("open bulk");
        let (_na, peer) = timeout(Duration::from_secs(5), server.accept_bulk_stream())
            .await
            .expect("accept within time")
            .expect("accept bulk");
        let BulkStream { send, recv: _keep_send_side } = stream;
        let BulkStream {
            send: _keep_recv_side,
            mut recv,
        } = peer;

        let data: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 256) as u8).collect();
        let expected = data.clone();
        let writer = tokio::spawn(async move {
            let mut send = send;
            send.write_all(&data).await.expect("write bulk");
            send.shutdown().await.expect("shutdown bulk");
        });
        let mut got = Vec::new();
        timeout(Duration::from_secs(60), recv.read_to_end(&mut got))
            .await
            .expect("bulk within time")
            .expect("read bulk");
        writer.await.expect("writer task");
        assert_eq!(got, expected, "bulk must survive split/merged reads");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn channel_binding_matches_within_a_session_and_differs_between_sessions() {
        let (server, addr, dialer) = listener_pair().await;

        let nb1 = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("first dial");
        dialer.send_frame(&nb1, b"one").await.expect("send one");
        let nb2 = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("second dial");
        dialer.send_frame(&nb2, b"two").await.expect("send two");

        let mut by_payload: HashMap<Vec<u8>, NeighborId> = HashMap::new();
        while by_payload.len() < 2 {
            let (na, payload) = timeout(Duration::from_secs(5), server.recv_frame())
                .await
                .expect("frame within time")
                .expect("recv");
            by_payload.insert(payload, na);
        }
        let na1 = by_payload[b"one".as_slice()].clone();
        let na2 = by_payload[b"two".as_slice()].clone();

        let s1 = server.channel_binding(&na1).expect("server binding 1");
        let s2 = server.channel_binding(&na2).expect("server binding 2");
        let d1 = dialer.channel_binding(&nb1).expect("dialer binding 1");
        let d2 = dialer.channel_binding(&nb2).expect("dialer binding 2");
        assert_eq!(s1, d1, "both ends of one TLS session export the same binding");
        assert_eq!(s2, d2);
        assert_ne!(s1, s2, "different TLS sessions export different bindings");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_neighbor_reports_closed_on_the_other_side() {
        let (server, addr, dialer) = listener_pair().await;
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");
        dialer.send_frame(&nb, b"x").await.expect("send");
        let (na, _) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");

        dialer.close_neighbor(&nb);
        let closed = timeout(Duration::from_secs(5), server.recv_closed())
            .await
            .expect("closed within time")
            .expect("recv closed");
        assert_eq!(closed, na);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn garbage_and_silent_clients_do_not_kill_the_listener_or_hold_their_slot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = TcpHopInterface::new(&key(), "capped").expect("interface");
        let s = Arc::clone(&server);
        tokio::spawn(async move {
            // One slot total: only a freed slot lets the valid client in.
            let _ = s
                .serve_with(
                    listener,
                    1,
                    8,
                    Duration::from_millis(300),
                    Duration::from_secs(30),
                )
                .await;
        });

        let mut garbage = TcpStream::connect(addr).await.expect("garbage connect");
        garbage.write_all(b"not TLS").await.expect("garbage write");
        drop(garbage);
        tokio::time::sleep(Duration::from_millis(150)).await;

        let silent = TcpStream::connect(addr).await.expect("silent connect");
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(silent);

        let dialer = TcpHopInterface::new(&key(), "dial").expect("dialer");
        let mut neighbor = None;
        for _ in 0..30 {
            match dialer.connect_endpoint(&addr.to_string()).await {
                Ok(n) => {
                    neighbor = Some(n);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        let neighbor = neighbor.expect("listener survived and freed the slot");
        dialer.send_frame(&neighbor, b"ok").await.expect("send");
        let (_, got) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        assert_eq!(got, b"ok");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn media_keeps_flowing_while_the_control_consumer_never_drains() {
        let (server, addr, dialer) = listener_pair().await;
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");

        // Fill the session control queue AND the interface-wide inbound control queue (1024
        // each) without ever calling server.recv_frame(). The blocked control forwarder must not
        // hold media hostage: 1100 frames leave the pump blocked on #1025 with plenty of room in
        // the session queue, so the dialer's writer is not itself backlogged.
        let flood = {
            let dialer = Arc::clone(&dialer);
            let nb = nb.clone();
            tokio::spawn(async move {
                for i in 0..1100u32 {
                    let payload = vec![(i % 251) as u8; 32];
                    if dialer.send_frame(&nb, &payload).await.is_err() {
                        break;
                    }
                }
            })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;

        dialer
            .send_datagram(&nb, b"fresh")
            .await
            .expect("send media");
        let (_na, got) = timeout(Duration::from_secs(2), server.recv_datagram())
            .await
            .expect("media must not wait for the blocked control consumer")
            .expect("recv datagram");
        assert_eq!(got, b"fresh");
        flood.abort();
        let _ = flood.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_over_and_accept_over_work_on_a_preconnected_pair() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let client = client.expect("client connect");
        let (server_tcp, _) = accepted.expect("accept");

        let server = TcpHopInterface::new(&key(), "over-server").expect("server");
        let dialer = TcpHopInterface::new(&key(), "over-dialer").expect("dialer");
        let (na, nb) = tokio::join!(
            server.accept_over(server_tcp),
            dialer.connect_over(client)
        );
        let na = na.expect("server TLS");
        let nb = nb.expect("client TLS");

        dialer.send_frame(&nb, b"over").await.expect("send");
        let (na2, got) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        assert_eq!(na2, na);
        assert_eq!(got, b"over");
    }

    /// A TLS server whose cert resolver records the server name from each ClientHello, so a test can
    /// see exactly what the dialer presented on the wire.
    struct ServerNameCapture {
        cert: Arc<rustls::sign::CertifiedKey>,
        seen: Arc<StdMutex<Vec<String>>>,
    }

    impl fmt::Debug for ServerNameCapture {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ServerNameCapture").finish_non_exhaustive()
        }
    }

    impl rustls::server::ResolvesServerCert for ServerNameCapture {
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

    async fn spawn_server_name_capture_server(seen: Arc<StdMutex<Vec<String>>>) -> SocketAddr {
        let (cert, key_der) = derive_cert_from_signing_key(&key()).expect("cert");
        let signing = rustls::crypto::ring::sign::any_supported_type(&key_der)
            .expect("signing key");
        let certified = Arc::new(rustls::sign::CertifiedKey::new(vec![cert], signing));
        let resolver = Arc::new(ServerNameCapture { cert: certified, seen });
        let config = rustls::ServerConfig::builder_with_provider(ring_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    // Hold the handshake open: only the server name is under test.
                    if let Ok(mut tls) = acceptor.accept(tcp).await {
                        let mut buf = [0u8; 256];
                        while tls.read(&mut buf).await.is_ok_and(|n| n > 0) {}
                    }
                });
            }
        });
        addr
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tcp_hop_custom_server_name_reaches_the_server_client_hello() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let addr = spawn_server_name_capture_server(Arc::clone(&seen)).await;
        let dialer = TcpHopInterface::new_with_server_name(
            &key(),
            "server-name-custom",
            ServerNamePolicy::Custom("hop.example.com".into()),
        )
        .expect("dialer");
        dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");
        let got = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            got,
            vec!["hop.example.com".to_string()],
            "the client presents the custom policy's server name"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tcp_hop_set_server_name_changes_the_next_dial() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let addr = spawn_server_name_capture_server(Arc::clone(&seen)).await;
        let dialer = TcpHopInterface::new_with_server_name(
            &key(),
            "server-name-live",
            ServerNamePolicy::Custom("first.example.com".into()),
        )
        .expect("dialer");
        let first = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("first dial");
        dialer.set_server_name(ServerNamePolicy::Custom("second.example.com".into()));
        // The first hop stays live but the next dial is a new TLS handshake with the new name.
        dialer.close_neighbor(&first);
        dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("second dial");
        let got = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            got,
            vec!["first.example.com".to_string(), "second.example.com".to_string()],
            "a live policy change reaches the next dial's ClientHello"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tcp_hop_random_server_name_differs_between_two_dials() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let addr = spawn_server_name_capture_server(Arc::clone(&seen)).await;
        let dialer =
            TcpHopInterface::new_with_server_name(&key(), "server-name-random", ServerNamePolicy::Random)
                .expect("dialer");
        dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("first dial");
        dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("second dial");
        let got = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(got.len(), 2, "two handshakes reached the server");
        assert_ne!(got[0], got[1], "random server name is fresh per connection");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tcp_hop_invalid_custom_server_name_falls_back_to_the_standard_name() {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let addr = spawn_server_name_capture_server(Arc::clone(&seen)).await;
        // Not a valid DNS name (no dot) → the policy must fall back to the placeholder.
        let dialer = TcpHopInterface::new_with_server_name(
            &key(),
            "server-name-bad",
            ServerNamePolicy::Custom("not-a-valid-host".into()),
        )
        .expect("dialer");
        dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("dial");
        let got = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            got,
            vec!["localhost".to_string()],
            "an invalid Custom host falls back to the standard server name"
        );
    }

    /// Overflow is shed at the accept caps: with two slots held, the third conn is closed while the
    /// held ones stay open. Checks both the total and the per-IP cap (loopback is one IP).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_with_sheds_overflow_connections_past_total_and_per_ip_caps() {
        for (max_total, max_per_ip) in [(2usize, 100usize), (100usize, 2usize)] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = TcpHopInterface::new(&key(), "capped").expect("interface");
            let s = Arc::clone(&server);
            tokio::spawn(async move {
                // Long handshake limit: a raw conn holds its slot until this test ends.
                let _ = s
                    .serve_with(
                        listener,
                        max_total,
                        max_per_ip,
                        Duration::from_secs(30),
                        Duration::from_secs(30),
                    )
                    .await;
            });

            let mut c1 = TcpStream::connect(addr).await.expect("c1 connect");
            let _c2 = TcpStream::connect(addr).await.expect("c2 connect");
            let mut c3 = TcpStream::connect(addr).await.expect("c3 connect");

            let mut b = [0u8; 1];
            let n = timeout(Duration::from_secs(2), c3.read(&mut b))
                .await
                .expect("over-cap conn read resolves")
                .expect("c3 read ok");
            assert_eq!(
                n, 0,
                "over-cap conn is shed (caps {max_total}/{max_per_ip})"
            );

            assert!(
                timeout(Duration::from_millis(400), c1.read(&mut b))
                    .await
                    .is_err(),
                "under-cap conn stays open (caps {max_total}/{max_per_ip})"
            );
        }
    }

    async fn serving_with_auth_deadline(
        label: &str,
        auth: Duration,
    ) -> (Arc<TcpHopInterface>, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = TcpHopInterface::new(&key(), label).expect("server");
        let serve = Arc::clone(&server);
        tokio::spawn(async move {
            let _ = serve
                .serve_with(listener, 8, 8, Duration::from_secs(5), auth)
                .await;
        });
        (server, addr)
    }

    /// A hop that completes TLS but never proves its identity holds a slot only until the auth
    /// deadline; `HOP_AUTH_DEADLINE` caps how long one IP can occupy a public listener.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accepted_tls_hop_silent_past_the_auth_deadline_is_closed() {
        let auth = Duration::from_millis(300);
        let (_server, addr) = serving_with_auth_deadline("auth-silent", auth).await;
        let dialer = TcpHopInterface::new(&key(), "auth-silent-dialer").expect("dialer");
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("TLS completes");
        let closed = timeout(auth + Duration::from_secs(2), dialer.recv_closed())
            .await
            .expect("the unverified accepted hop must be closed by the auth deadline")
            .expect("recv closed");
        assert_eq!(closed, nb);
    }

    /// Traffic on an accepted session (PING/padding) only resets the idle timer; it must NOT keep an
    /// unverified hop alive past the auth deadline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accepted_hop_pinging_past_the_auth_deadline_is_still_closed() {
        let auth = Duration::from_millis(300);
        let (_server, addr) = serving_with_auth_deadline("auth-ping", auth).await;
        let dialer = TcpHopInterface::new(&key(), "auth-ping-dialer").expect("dialer");
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("TLS completes");
        {
            let pinging = Arc::clone(&dialer);
            let nb = nb.clone();
            tokio::spawn(async move {
                loop {
                    if pinging.send_frame(&nb, b"ping").await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(40)).await;
                }
            });
        }
        let closed = timeout(auth + Duration::from_secs(2), dialer.recv_closed())
            .await
            .expect("pings must not keep an unverified hop past the auth deadline")
            .expect("recv closed");
        assert_eq!(closed, nb);
    }

    /// A hop the mesh has verified outlives the deadline and keeps carrying frames.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_verified_hop_outlives_the_auth_deadline() {
        let auth = Duration::from_millis(300);
        let (server, addr) = serving_with_auth_deadline("auth-verified", auth).await;
        let dialer = TcpHopInterface::new(&key(), "auth-verified-dialer").expect("dialer");
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("TLS completes");
        dialer.send_frame(&nb, b"hello").await.expect("send");
        let (na, got) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        assert_eq!(got, b"hello");
        // Stand in for the mesh identity challenge: it proved this neighbour.
        assert!(server.mark_neighbor_verified(&na));

        tokio::time::sleep(auth + Duration::from_millis(400)).await;
        assert!(
            timeout(Duration::from_millis(150), dialer.recv_closed()).await.is_err(),
            "a verified hop must outlive the auth deadline"
        );
        dialer.send_frame(&nb, b"still").await.expect("send after the deadline");
        let (_, got) = timeout(Duration::from_secs(2), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        assert_eq!(got, b"still");
    }

    #[test]
    fn auth_state_pending_verified_wins_over_a_later_abort() {
        let auth = AuthState::pending();
        assert!(auth.mark_verified());
        assert!(!auth.begin_abort(), "a verified hop must not be claimed for aborting");
        assert!(auth.mark_verified(), "marking an already-verified hop still reports verified");
    }

    #[test]
    fn auth_state_pending_aborting_wins_over_a_late_verification() {
        let auth = AuthState::pending();
        assert!(auth.begin_abort());
        assert!(!auth.mark_verified(), "a verification after the abort was claimed is refused");
        assert!(!auth.begin_abort(), "only one watchdog may claim the abort");
    }

    #[tokio::test]
    async fn a_dialed_tcp_hop_is_closed_when_its_auth_deadline_expires() {
        let (_server, addr) = serving_with_auth_deadline("outbound-auth-server", Duration::from_secs(60)).await;
        let mut dialer = TcpHopInterface::new(&key(), "outbound-auth-dialer").expect("dialer");
        Arc::get_mut(&mut dialer).unwrap().auth_deadline = Duration::from_secs(5);
        let neighbor = dialer.connect_endpoint(&addr.to_string()).await.expect("TLS completes");
        tokio::time::pause();
        let closed = timeout(Duration::from_secs(10), dialer.recv_closed()).await
            .expect("outbound auth watchdog closes the hop").expect("close notification");
        assert_eq!(closed, neighbor);
    }

    /// An accepted hop that closes on its own must release the watchdog's strong handle at once, not
    /// at the far-off auth deadline. With a 30 s deadline and the hop closed immediately, the last
    /// `Arc<HopSession>` must be gone well before the deadline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_hop_is_dropped_before_the_auth_deadline() {
        let auth = Duration::from_secs(30);
        let (server, addr) = serving_with_auth_deadline("early-close", auth).await;
        let dialer = TcpHopInterface::new(&key(), "early-close-dialer").expect("dialer");
        let nb = dialer
            .connect_endpoint(&addr.to_string())
            .await
            .expect("TLS completes");
        dialer.send_frame(&nb, b"hello").await.expect("send");
        let (na, _) = timeout(Duration::from_secs(5), server.recv_frame())
            .await
            .expect("frame within time")
            .expect("recv");
        let session = server.session_weak(&na).expect("the accepted hop is registered");

        dialer.close_neighbor(&nb);
        drop(dialer);

        timeout(Duration::from_secs(10), async {
            loop {
                if session.upgrade().is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a closed hop is dropped well before the 30 s auth deadline");
    }
}
