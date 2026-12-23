//! An inner QUIC connection between two mesh nodes, carried inside their [`Link`] — whatever the path
//! (direct, or relayed by any number of ordinary nodes) and whatever each hop's transport (QUIC/UDP or
//! TLS-over-TCP). Stage 1 of `docs/architecture/friend-exit-proxy.md`: the proxy needs an ordered,
//! flow-controlled, many-stream byte pipe from A to the exit C, and a `Link` gives only frames (relayed,
//! may be dropped at a full inbox, no end-to-end acknowledgement) and datagrams (lossy). quinn on top
//! brings what is missing end to end: ordering, acknowledgements, windows, independent streams and a
//! clean half-close.
//!
//! [`LinkTunnelSocket`] is a [`quinn::AsyncUdpSocket`] whose "UDP packets" go out as the link's
//! payloads — on one of two planes ([`TunnelPlane`]):
//! - **datagrams** (`Link::send_datagram`, the media plane) — the choice. No hop retransmits; the inner
//!   QUIC alone recovers. A packet the path's datagram cannot hold (a hop with a small MTU) goes as a
//!   frame instead, and the receiver listens on both planes, so a small hop slows the tunnel down
//!   rather than breaking it.
//! - **frames** (`Link::send`) — kept for comparison only. Every frame rides its own uni-stream on each
//!   hop, so frames arrive out of order; QUIC reads reordering as loss and backs off. Measured on
//!   loopback (2026-11-29, 32 MiB, one stream): frames 174–194 Mbit/s direct and 118–148 through a
//!   relay, with ~15–23 thousand "lost" inner packets of which ~100 were really lost; datagrams 561–574
//!   direct and 472–551 through a relay, no loss (`tunnel_throughput_by_plane_and_path`).
//!
//! A relay sees what it sees of any `Data`: neighbours, the mesh addresses, sizes and timing. The inner
//! TLS runs end to end between A and C.
//!
//! The inner TLS is mutual and pinned ([`TunnelIdentity`]): each end takes only the certificate whose
//! fingerprint came over the two devices' secure session. Telling tunnel payloads apart from the app's
//! own on one link is the mesh runtime's (`TUNNEL_MAGIC` there).

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use parking_lot::Mutex;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::mpsc;

use crate::network::Link;

/// The inner connection's QUIC library, for the layers above (one version, the mesh's).
pub use quinn;

/// The inner connection's ALPN: not the mesh's (`h3` camouflage) — it never shows on a wire.
pub const TUNNEL_ALPN: &[u8] = b"omni-exit/1";
/// The server name the inner client asks for (the certificate is ephemeral; see the module docs).
pub const TUNNEL_SERVER_NAME: &str = "omni-exit";
/// How many inbound packets wait for quinn at most; past it they are dropped as on a full link. quinn
/// reads promptly — this is a burst budget (some 6 MB of full packets), not a steady-state one.
pub const INBOUND_QUEUE_PACKETS: usize = 4096;
/// How many streams of one proxy session the inner connection holds at once: the transport config's
/// [`omni_net_primitives::quic::QUIC_MAX_BIDI_STREAMS`], which `tunnel_endpoint` uses for the inner
/// connection. A browser's own concurrency budget; the exit refuses the next with `OverLimit`.
pub const TUNNEL_MAX_BIDI_STREAMS: usize = omni_net_primitives::quic::QUIC_MAX_BIDI_STREAMS as usize;

/// Which plane of the link carries the inner packets. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TunnelPlane {
    Frames,
    Datagrams,
}

/// The two ends' made-up addresses: quinn needs a peer address per connection, and the tunnel has
/// exactly one peer, so every packet is reported from it. Documentation-range addresses, never dialed.
pub const TUNNEL_CLIENT_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)), 1);
pub const TUNNEL_SERVER_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 2)), 1);

/// Counters of one tunnel end, for the measurements and the trace.
#[derive(Debug, Default)]
pub struct TunnelCounters {
    pub packets_out: AtomicU64,
    pub bytes_out: AtomicU64,
    /// Packets the link refused to carry (no path, a datagram over the outer size): lost to quinn.
    pub send_failures: AtomicU64,
    pub packets_in: AtomicU64,
    /// Inbound packets dropped at a full queue.
    pub dropped_in: AtomicU64,
    /// Packets the datagram plane could not carry and sent as frames.
    pub frame_fallbacks: AtomicU64,
}

/// Loss and reordering injected on the inbound side — tests only reach for it.
#[derive(Debug, Clone, Copy, Default)]
pub struct TunnelImpairment {
    /// Drop one inbound packet in this many (0 — none).
    pub drop_one_in: u64,
    /// Hold one inbound packet in this many back behind the next (0 — none).
    pub reorder_one_in: u64,
    /// Treat a datagram longer than this as one the path cannot carry (0 — the path decides): a hop
    /// with a small MTU, on loopback.
    pub datagram_limit: usize,
}

/// See the module docs.
pub struct LinkTunnelSocket {
    local: SocketAddr,
    peer: SocketAddr,
    out_tx: mpsc::UnboundedSender<Vec<u8>>,
    in_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
    counters: Arc<TunnelCounters>,
}

impl fmt::Debug for LinkTunnelSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkTunnelSocket").field("local", &self.local).field("peer", &self.peer).finish_non_exhaustive()
    }
}

impl LinkTunnelSocket {
    /// Start carrying packets over `link`: outbound as `prefix` + packet on `plane`, inbound from
    /// `inbound` (whoever reads the link hands this tunnel's packets there, prefix stripped — the mesh
    /// runtime's demultiplexer, or [`own_link_inboxes`]). `client` — this end dials (its address is
    /// [`TUNNEL_CLIENT_ADDR`], the peer's [`TUNNEL_SERVER_ADDR`]), else the other way round. The two
    /// pumps live on the current tokio runtime; they end when `inbound` closes or the socket goes.
    pub fn start(
        link: Arc<Link>,
        prefix: Vec<u8>,
        mut inbound: mpsc::Receiver<Vec<u8>>,
        plane: TunnelPlane,
        client: bool,
        impairment: TunnelImpairment,
    ) -> Arc<Self> {
        let (local, peer) = if client {
            (TUNNEL_CLIENT_ADDR, TUNNEL_SERVER_ADDR)
        } else {
            (TUNNEL_SERVER_ADDR, TUNNEL_CLIENT_ADDR)
        };
        // Outbound unbounded: a drop here is a loss the congestion controller does not hear in time
        // (a BBR transport ran a transfer into the void); the inner connection's own window bounds what
        // can wait.
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(INBOUND_QUEUE_PACKETS);
        let counters = Arc::new(TunnelCounters::default());

        let sending = Arc::clone(&link);
        let out_counters = Arc::clone(&counters);
        tokio::spawn(async move {
            while let Some(packet) = out_rx.recv().await {
                let mut packet = packet;
                if !prefix.is_empty() {
                    packet.splice(0..0, prefix.iter().copied());
                }
                let sent = match plane {
                    TunnelPlane::Frames => sending.send(&packet).await,
                    TunnelPlane::Datagrams => {
                        let fits = impairment.datagram_limit == 0 || packet.len() <= impairment.datagram_limit;
                        match fits {
                            true => match sending.send_datagram(&packet).await {
                                Ok(()) => Ok(()),
                                Err(_) => {
                                    out_counters.frame_fallbacks.fetch_add(1, Ordering::Relaxed);
                                    sending.send(&packet).await
                                }
                            },
                            false => {
                                out_counters.frame_fallbacks.fetch_add(1, Ordering::Relaxed);
                                sending.send(&packet).await
                            }
                        }
                    }
                };
                match sent {
                    Ok(()) => {
                        out_counters.packets_out.fetch_add(1, Ordering::Relaxed);
                        out_counters.bytes_out.fetch_add(packet.len() as u64, Ordering::Relaxed);
                    }
                    // Lost, as on a link: the inner connection retransmits or gives up.
                    Err(_) => {
                        out_counters.send_failures.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });

        let in_counters = Arc::clone(&counters);
        tokio::spawn(async move {
            let mut seen = 0_u64;
            let mut held: Option<Vec<u8>> = None;
            while let Some(packet) = inbound.recv().await {
                seen += 1;
                if impairment.drop_one_in > 0 && seen.is_multiple_of(impairment.drop_one_in) {
                    continue;
                }
                let mut ready = vec![packet];
                if impairment.reorder_one_in > 0 && seen.is_multiple_of(impairment.reorder_one_in) && held.is_none() {
                    held = ready.pop();
                    continue;
                }
                if let Some(late) = held.take() {
                    ready.push(late);
                }
                for packet in ready {
                    in_counters.packets_in.fetch_add(1, Ordering::Relaxed);
                    match in_tx.try_send(packet) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            in_counters.dropped_in.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                    }
                }
            }
        });

        Arc::new(Self { local, peer, out_tx, in_rx: Mutex::new(in_rx), counters })
    }

    pub fn counters(&self) -> Arc<TunnelCounters> {
        Arc::clone(&self.counters)
    }
}

/// A link whose inboxes are the tunnel's alone (tests, experiments): everything it receives on
/// `plane` (on the datagram plane: frames too) goes to the returned queue as is.
pub fn own_link_inboxes(link: Arc<Link>, plane: TunnelPlane) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(INBOUND_QUEUE_PACKETS);
    tokio::spawn(async move {
        loop {
            let packet = match plane {
                TunnelPlane::Frames => link.recv().await,
                TunnelPlane::Datagrams => tokio::select! {
                    packet = link.recv_datagram() => packet,
                    packet = link.recv() => packet,
                },
            };
            let Ok(packet) = packet else { break };
            if tx.send(packet).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Always writable: the outbound queue is unbounded (see [`LinkTunnelSocket::start`]). Never
/// `WouldBlock` — quinn would retry it forever.
#[derive(Debug)]
struct AlwaysWritable;

impl UdpPoller for AlwaysWritable {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl AsyncUdpSocket for LinkTunnelSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(AlwaysWritable)
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        // One packet per transmit (`max_transmit_segments` is 1); one peer, whatever the destination.
        self.out_tx
            .send(transmit.contents.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "tunnel link closed"))
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [std::io::IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        if bufs.is_empty() {
            return Poll::Pending;
        }
        let mut rx = self.in_rx.lock();
        // Fill as many buffers as there are packets waiting; a packet leaves the queue only into a
        // buffer (taking one with no buffer left would drop it).
        let first = match rx.poll_recv(cx) {
            Poll::Ready(Some(packet)) => packet,
            Poll::Ready(None) => return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "tunnel link closed"))),
            Poll::Pending => return Poll::Pending,
        };
        let mut placed = 0;
        let mut next = Some(first);
        while let Some(packet) = next.take() {
            let copy = packet.len().min(bufs[placed].len());
            bufs[placed][..copy].copy_from_slice(&packet[..copy]);
            meta[placed] = RecvMeta { addr: self.peer, len: copy, stride: copy, ..Default::default() };
            placed += 1;
            if placed < bufs.len() && placed < meta.len() {
                next = rx.try_recv().ok();
            }
        }
        Poll::Ready(Ok(placed))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn max_transmit_segments(&self) -> usize {
        1
    }

    fn max_receive_segments(&self) -> usize {
        1
    }

    fn may_fragment(&self) -> bool {
        false
    }
}

/// One end's ephemeral TLS identity for a tunnel session: a fresh certificate per session, whose
/// fingerprint the two ends exchange over their secure session before the inner handshake.
pub struct TunnelIdentity {
    cert: rustls::pki_types::CertificateDer<'static>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
}

impl fmt::Debug for TunnelIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TunnelIdentity").field("fingerprint", &self.fingerprint()).finish_non_exhaustive()
    }
}

impl TunnelIdentity {
    pub fn generate() -> io::Result<Self> {
        let key = ed25519_dalek::SigningKey::generate(&mut rand_core::OsRng);
        let (cert, key) = crate::cert::derive_cert_from_signing_key(&key).map_err(|e| io::Error::other(format!("tunnel cert: {e}")))?;
        Ok(Self { cert, key })
    }

    /// What the other end pins: BLAKE3 of the certificate (DER).
    pub fn fingerprint(&self) -> [u8; 32] {
        certificate_fingerprint(&self.cert)
    }
}

fn certificate_fingerprint(cert: &rustls::pki_types::CertificateDer<'_>) -> [u8; 32] {
    *blake3::hash(cert.as_ref()).as_bytes()
}

/// Accepts exactly the certificate whose fingerprint came over the secure session; the TLS 1.3
/// handshake signature then proves the peer holds its key. Either side's.
#[derive(Debug)]
struct PinnedPeer {
    fingerprint: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl PinnedPeer {
    fn new(fingerprint: [u8; 32]) -> Arc<Self> {
        Arc::new(Self { fingerprint, provider: Arc::new(rustls::crypto::ring::default_provider()) })
    }

    fn check(&self, cert: &rustls::pki_types::CertificateDer<'_>) -> Result<(), rustls::Error> {
        if certificate_fingerprint(cert) == self.fingerprint {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(rustls::CertificateError::ApplicationVerificationFailure))
        }
    }

    fn verify13(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

impl rustls::client::danger::ServerCertVerifier for PinnedPeer {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        self.check(end_entity).map(|()| rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // QUIC is TLS 1.3 only.
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.schemes()
    }
}

impl rustls::server::danger::ClientCertVerifier for PinnedPeer {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        self.check(end_entity).map(|()| rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::Tls12NotOffered))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.verify13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.schemes()
    }
}

/// The inner QUIC endpoint over `socket`. `server` — the exit's end: it accepts; else the asking end:
/// it dials [`TUNNEL_SERVER_ADDR`] as [`TUNNEL_SERVER_NAME`]. Mutual TLS: each end presents `own` and
/// takes only the certificate of `peer_fingerprint` (both exchanged over the secure session); anyone
/// else — a relay on the path, an old session's certificate — fails the handshake. 0-RTT is off.
/// `idle` — how long a silent inner connection lives (a broken path ends its streams with an error
/// after it; keepalives go at a third of it).
///
/// The inner packets are kept at the QUIC minimum of 1200 bytes, MTU discovery off — on purpose, do
/// not raise it. 1200 is what every QUIC path carries (RFC 9000 §14.1). The outer mesh QUIC finds its
/// own size per hop: 1471 on a measured mobile carrier (decisions/tls-server-name.md, 2026-08-08), but
/// down to the 1200 floor where its black-hole detector trips (bugs/cubic-caps-this-path-at-four-percent.md,
/// omni-net-primitives quic.rs). An inner packet rides inside the outer one with the tunnel prefix and
/// the routing envelope (~60 bytes), so where the outer path holds at 1200 even this one goes as a
/// frame; a bigger one would only help where every hop found more. Loopback, 2026-11-29: ~1440-byte
/// inner packets gave +40 % — measured, not adopted.
pub fn tunnel_endpoint(
    socket: Arc<LinkTunnelSocket>,
    own: &TunnelIdentity,
    peer_fingerprint: [u8; 32],
    server: bool,
    idle: std::time::Duration,
) -> io::Result<quinn::Endpoint> {
    use omni_net_primitives::quic::{omni_transport_config_for, TransportKind};
    let _ = rustls::crypto::ring::default_provider().install_default();
    // The mesh's own transport (windows, congestion controller), with the inner packet size fixed.
    let mut transport = omni_transport_config_for(TransportKind::Udp);
    transport.mtu_discovery_config(None);
    transport.initial_mtu(1200);
    transport.max_idle_timeout(Some(quinn::IdleTimeout::try_from(idle).map_err(io::Error::other)?));
    // The inner connection follows the tunnel session's configured idle deadline.
    transport.ack_liveness_timeout(None);
    transport.keep_alive_interval(Some(idle / 3));
    let transport = Arc::new(transport);
    let runtime = Arc::new(quinn::TokioRuntime);
    let pinned = PinnedPeer::new(peer_fingerprint);
    let tls = |e: rustls::Error| io::Error::other(format!("tunnel TLS: {e}"));
    let quic = |e: quinn::crypto::rustls::NoInitialCipherSuite| io::Error::other(format!("tunnel QUIC: {e}"));
    if server {
        let mut crypto = rustls::ServerConfig::builder()
            .with_client_cert_verifier(pinned)
            .with_single_cert(vec![own.cert.clone()], own.key.clone_key())
            .map_err(tls)?;
        crypto.alpn_protocols = vec![TUNNEL_ALPN.to_vec()];
        crypto.max_early_data_size = 0;
        let mut config = quinn::ServerConfig::with_crypto(Arc::new(quinn::crypto::rustls::QuicServerConfig::try_from(crypto).map_err(quic)?));
        config.transport_config(Arc::clone(&transport));
        quinn::Endpoint::new_with_abstract_socket(quinn::EndpointConfig::default(), Some(config), socket, runtime)
    } else {
        let mut crypto = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(pinned)
            .with_client_auth_cert(vec![own.cert.clone()], own.key.clone_key())
            .map_err(tls)?;
        crypto.alpn_protocols = vec![TUNNEL_ALPN.to_vec()];
        crypto.enable_early_data = false;
        let mut config = quinn::ClientConfig::new(Arc::new(quinn::crypto::rustls::QuicClientConfig::try_from(crypto).map_err(quic)?));
        config.transport_config(transport);
        let mut endpoint = quinn::Endpoint::new_with_abstract_socket(quinn::EndpointConfig::default(), None, socket, runtime)?;
        endpoint.set_default_client_config(config);
        Ok(endpoint)
    }
}
