//! `StunSocket` — STUN on the mesh's own QUIC socket.
//!
//! The only reflexive address worth advertising is the NAT mapping of the socket that carries our
//! QUIC: that is the port a peer's dial actually lands on. The rendezvous helper used to ask STUN
//! from a throwaway socket of its own, closed right after the query, so the `ip:port` it put into
//! the beacon led nowhere — live 2026-09-24 the PC dialed the laptop at exactly that dead port.
//! This is how srflx candidates are gathered everywhere else too (ICE / libjuice / pion / iroh):
//! the binding request leaves from the socket that will carry the traffic.
//!
//! The wrapper sits directly on the raw UDP socket. It sends binding requests itself and, on
//! receive, takes out exactly the datagrams that answer a request it is waiting for (matching txid
//! AND the server that was asked); everything else — all of QUIC — passes through untouched.
//! See docs/bugs/every-nat-was-classified-symmetric.md.

use std::collections::HashMap;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use omni_net_primitives::stun::{
    build_binding_request, first_ipv4, fresh_txid, parse_mapped_address, reflexive_consensus,
    stun_transaction_id,
};
pub use omni_net_primitives::stun::{Reflexive, StunProbe};
use omni_net_primitives::egress_pin::EgressPin;
use futures_util::stream::{FuturesUnordered, StreamExt};
use parking_lot::Mutex;
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use tokio::sync::oneshot;

pub use omni_net_primitives::stun::DEFAULT_STUN_SERVERS;

/// How long one binding request waits for the socket to become writable.
const WRITABLE_WAIT: Duration = Duration::from_millis(500);
/// How long the other servers are waited for once one has answered.
const AFTER_THE_FIRST: Duration = Duration::from_secs(1);
/// How many times a request that met a not-writable socket is tried again.
const SEND_RETRIES_WHEN_NOT_WRITABLE: usize = 3;

/// A request in flight: who was asked (the answer must come from there) and who is waiting.
#[derive(Debug)]
struct Pending {
    server: SocketAddr,
    reply: oneshot::Sender<SocketAddr>,
}

#[derive(Debug)]
pub struct StunSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    local: SocketAddr,
    pending: Mutex<HashMap<[u8; 12], Pending>>,
    /// The manual network-adapter pin: while the chosen adapter is gone nothing is sent or taken,
    /// and only datagrams to its own addresses are taken while it is there. The outgoing interface
    /// itself is the socket's option, set by the owner ([`crate::QuicOverUdpInterface`]).
    egress: Arc<EgressPin>,
}

impl StunSocket {
    pub fn new(inner: Arc<dyn AsyncUdpSocket>) -> io::Result<Arc<Self>> {
        let local = inner.local_addr()?;
        Ok(Arc::new(Self {
            inner,
            local,
            pending: Mutex::new(HashMap::new()),
            egress: Arc::new(EgressPin::default()),
        }))
    }

    /// The pin this socket obeys.
    pub fn egress(&self) -> &Arc<EgressPin> {
        &self.egress
    }

    /// Ask every server in `servers` (`host:port`) at once, from this socket, and cross-check the
    /// answers (`reflexive_consensus`). Answers are taken as they come, and the first consensus is
    /// the result: two servers at different addresses that agree on the IP have settled it, and their
    /// ports have settled the NAT class (a symmetric NAT already gives two destinations two ports),
    /// so a later answer cannot change the verdict. `timeout` is spent only while there is none — a
    /// blocked operator (Google STUN does not answer from here) used to cost the full 3 s of every
    /// first contact, because the slowest server was awaited too.
    ///
    /// Once one server has answered, the rest get `AFTER_THE_FIRST` (or twice the time it took, on a slow
    /// network): where only one of four is reachable, every meeting stood 3 s for the silent ones
    /// (stand 2026-12-29).
    pub async fn reflexive(&self, servers: &[&str], timeout: Duration) -> Option<Reflexive> {
        self.probe(servers, timeout).await.consensus()
    }

    /// [`reflexive`](Self::reflexive) with what is behind its verdict: how many requests left (a
    /// server whose name did not resolve or whose request could not be sent is not counted) and every
    /// answer that came back before the consensus or the timeout.
    pub async fn probe(&self, servers: &[&str], timeout: Duration) -> StunProbe {
        let mut asked = Vec::new();
        let mut waiting = FuturesUnordered::new();
        let mut writable = Arc::clone(&self.inner).create_io_poller();
        // Names at once too: on a network just joined one slow lookup held the requests to all the others.
        let mut names: FuturesUnordered<_> = servers
            .iter()
            .map(|server| async move {
                let resolved = tokio::net::lookup_host(*server).await.ok()?;
                first_ipv4(server, resolved).ok()
            })
            .collect();
        let mut first_asked = None;
        let mut deadline = tokio::time::Instant::now() + timeout;
        let mut answers = Vec::new();
        while !(names.is_empty() && waiting.is_empty()) {
            tokio::select! {
                biased;
                Some(answer) = waiting.next() => {
                    let Ok(mapped) = answer else { continue };
                    answers.push(mapped);
                    if reflexive_consensus(&answers).is_some() {
                        break;
                    }
                    let now = tokio::time::Instant::now();
                    let took = first_asked.map_or(Duration::ZERO, |at| now.duration_since(at));
                    deadline = deadline.min(now + AFTER_THE_FIRST.max(took * 2));
                }
                Some(address) = names.next() => {
                    let Some(address) = address else { continue };
                    if let Ok((txid, reply)) = self.send_request(address, &mut writable).await {
                        asked.push(txid);
                        waiting.push(reply);
                        if first_asked.is_none() {
                            let now = tokio::time::Instant::now();
                            first_asked = Some(now);
                            deadline = now + timeout;
                        }
                    }
                }
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        let mut pending = self.pending.lock();
        for txid in &asked {
            pending.remove(txid);
        }
        StunProbe { asked: asked.len(), answers }
    }

    /// Send one binding request to `server`. A socket that is not writable at this instant answers
    /// `WouldBlock` — a fresh one does until its readiness has been reported once, and under load
    /// that is the first probe after the mesh starts — so wait for `writable` (bounded) and try again
    /// instead of dropping the request. Dropping it lost whole probes: `asked=0` on a busy machine.
    async fn send_request(
        &self,
        server: SocketAddr,
        writable: &mut Pin<Box<dyn UdpPoller>>,
    ) -> io::Result<([u8; 12], oneshot::Receiver<SocketAddr>)> {
        if !self.egress.admits_remote(server.ip()) {
            return Err(omni_net_primitives::egress_pin::adapter_missing());
        }
        let txid = fresh_txid();
        let (reply, answer) = oneshot::channel();
        self.pending.lock().insert(txid, Pending { server, reply });
        let request = build_binding_request(&txid);
        let transmit = Transmit {
            destination: self.addressable(server),
            ecn: None,
            contents: &request,
            segment_size: None,
            src_ip: None,
        };
        let mut sent = self.inner.try_send(&transmit);
        for _ in 0..SEND_RETRIES_WHEN_NOT_WRITABLE {
            match &sent {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => break,
            }
            let ready = std::future::poll_fn(|cx| writable.as_mut().poll_writable(cx));
            match tokio::time::timeout(WRITABLE_WAIT, ready).await {
                Ok(Ok(())) => sent = self.inner.try_send(&transmit),
                Ok(Err(error)) => sent = Err(error),
                Err(_) => break,
            }
        }
        if let Err(error) = sent {
            self.pending.lock().remove(&txid);
            return Err(error);
        }
        Ok((txid, answer))
    }

    /// The mesh socket is dual-stack IPv6 (`[::]:port`), where an IPv4 destination has to be spelt
    /// as v4-mapped — quinn does this for its own connections, we do it for ours.
    fn addressable(&self, server: SocketAddr) -> SocketAddr {
        match (self.local, server) {
            (SocketAddr::V6(_), SocketAddr::V4(v4)) => {
                SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port())
            }
            _ => server,
        }
    }

    /// If `datagram` answers a request we are waiting for, hand the mapped address over and report
    /// it consumed. Anything else — including a STUN-shaped datagram nobody asked for, or one from
    /// a different address than the server we asked — stays in the stream for QUIC.
    fn take_answer(&self, datagram: &[u8], from: SocketAddr) -> bool {
        let Some(txid) = stun_transaction_id(datagram) else {
            return false;
        };
        let mut pending = self.pending.lock();
        let Some(request) = pending.get(&txid) else {
            return false;
        };
        if canonical(request.server) != canonical(from) {
            return false;
        }
        let Some(mapped) = parse_mapped_address(datagram, &txid) else {
            return false;
        };
        let request = pending.remove(&txid).expect("looked up above");
        let _ = request.reply.send(mapped);
        true
    }

    /// Remove answered STUN datagrams from a receive batch, compacting the rest to the front.
    /// Returns how many entries remain. A GRO-coalesced entry (`stride < len`) holds several
    /// datagrams of one size from one source — never a STUN answer — and is left alone.
    fn filter_batch(&self, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta], count: usize) -> usize {
        let mut kept = 0;
        for index in 0..count {
            let entry = meta[index];
            // Not addressed to the chosen adapter (or it is gone): not ours to take.
            if entry.dst_ip.is_some_and(|ip| !self.egress.admits_local(ip)) || self.egress.is_missing() {
                continue;
            }
            let single = entry.stride >= entry.len;
            if single && self.take_answer(&bufs[index][..entry.len], entry.addr) {
                continue;
            }
            if kept != index {
                let (front, back) = bufs.split_at_mut(index);
                front[kept][..entry.len].copy_from_slice(&back[0][..entry.len]);
                meta[kept] = entry;
            }
            kept += 1;
        }
        kept
    }
}

/// `::ffff:a.b.c.d` and `a.b.c.d` are the same peer; the socket reports the former.
fn canonical(address: SocketAddr) -> SocketAddr {
    match address {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => address,
        },
        v4 => v4,
    }
}

impl AsyncUdpSocket for StunSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Arc::clone(&self.inner).create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        if !self.egress.admits_remote(transmit.destination.ip()) {
            // Dropped, as the network would: QUIC sees loss, and the link ends on its own. The
            // chosen adapter is gone, or has no address of the destination's family.
            return Ok(());
        }
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let count = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(count)) => count,
                other => return other,
            };
            let kept = self.filter_batch(bufs, meta, count);
            if kept > 0 || count == 0 {
                return Poll::Ready(Ok(kept));
            }
            // The whole batch was STUN. Poll again rather than report Pending: the inner socket was
            // Ready, so it registered no waker, and a Pending here would stall QUIC until some
            // unrelated wake-up.
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local)
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cert::derive_cert_from_signing_key;
    use ed25519_dalek::SigningKey;
    use omni_net_primitives::stun::STUN_MAGIC;
    use omni_net_primitives::{bind_quic_udp_socket, omni_client_config, omni_server_config};
    use quinn::{Endpoint, EndpointConfig, Runtime, TokioRuntime};
    use rand_core::OsRng;

    /// A Binding Success Response carrying XOR-MAPPED-ADDRESS `mapped` (IPv4) for `txid`.
    fn binding_response(txid: &[u8], mapped: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(v4) = canonical(mapped) else { panic!("IPv4 only") };
        let magic = STUN_MAGIC.to_be_bytes();
        let mut resp = vec![0x01, 0x01, 0x00, 0x0c];
        resp.extend_from_slice(&magic);
        resp.extend_from_slice(txid);
        resp.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        resp.extend_from_slice(&(v4.port() ^ (STUN_MAGIC >> 16) as u16).to_be_bytes());
        for (octet, m) in v4.ip().octets().iter().zip(magic) {
            resp.push(octet ^ m);
        }
        resp
    }

    /// A loopback STUN server answering every request with the source it saw. With `spoof`, the
    /// answer leaves from ANOTHER socket — an off-path party guessing at our requests.
    async fn fake_stun_server(spoof: bool) -> String {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let other = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                if n < 20 {
                    continue;
                }
                let answer = binding_response(&buf[8..20], from);
                let replier = if spoof { &other } else { &socket };
                let _ = replier.send_to(&answer, from).await;
            }
        });
        address.to_string()
    }

    /// A dual-stack `[::]` socket, as the mesh binds it, wrapped in `StunSocket`, with a quinn
    /// client endpoint on top — the production stack minus mux.
    fn mesh_like_endpoint() -> (Arc<StunSocket>, Endpoint, u16) {
        let runtime = Arc::new(TokioRuntime);
        let udp = bind_quic_udp_socket("[::]:0".parse().unwrap()).unwrap();
        let port = udp.local_addr().unwrap().port();
        let stun = StunSocket::new(runtime.wrap_udp_socket(udp).unwrap()).unwrap();
        let mut endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            None,
            Arc::clone(&stun) as Arc<dyn AsyncUdpSocket>,
            runtime,
        )
        .unwrap();
        endpoint.set_default_client_config(omni_client_config(b"stun-socket-test").unwrap());
        (stun, endpoint, port)
    }

    async fn echo_server() -> SocketAddr {
        let key = SigningKey::generate(&mut OsRng);
        let (cert, pk) = derive_cert_from_signing_key(&key).unwrap();
        let config = omni_server_config(cert, pk, b"stun-socket-test").unwrap();
        let endpoint = Endpoint::server(config, "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.local_addr().unwrap();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                        let Ok(request) = recv.read_to_end(64).await else { break };
                        let _ = send.write_all(&request).await;
                        let _ = send.finish();
                    }
                });
            }
        });
        address
    }

    async fn round_trip(conn: &quinn::Connection, message: &[u8]) -> Vec<u8> {
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(message).await.unwrap();
        send.finish().unwrap();
        recv.read_to_end(64).await.unwrap()
    }

    /// The point of the whole module: the address STUN reports is the port of the socket that
    /// carries QUIC — what a peer's dial reaches — and QUIC on that socket is untouched by it, both
    /// before and during a live connection.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stun_reports_the_quic_sockets_own_port_and_quic_keeps_flowing() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (stun, endpoint, port) = mesh_like_endpoint();
        let servers = [fake_stun_server(false).await, fake_stun_server(false).await];
        let servers: Vec<&str> = servers.iter().map(String::as_str).collect();

        let before = stun.reflexive(&servers, Duration::from_secs(3)).await.expect("consensus");
        assert_eq!(before.addr, SocketAddr::from(([127, 0, 0, 1], port)), "the QUIC socket's port");
        assert!(before.endpoint_independent, "one socket, one mapping");

        let server = echo_server().await;
        let conn = endpoint.connect(server, "localhost").unwrap().await.expect("QUIC handshake");
        assert_eq!(round_trip(&conn, b"before").await, b"before");

        let during = stun.reflexive(&servers, Duration::from_secs(3)).await.expect("consensus");
        assert_eq!(during, before, "same mapping while QUIC is live on the socket");
        assert_eq!(round_trip(&conn, b"after").await, b"after", "STUN did not eat QUIC");
        conn.close(0u32.into(), b"done");
    }

    /// Negative half: an answer with the right txid from a source we did not ask is not taken — so
    /// the positive test above can't pass by accepting anything STUN-shaped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_from_a_source_that_was_not_asked_is_not_taken() {
        let (stun, _endpoint, _port) = mesh_like_endpoint();
        let servers = [fake_stun_server(true).await, fake_stun_server(true).await];
        let servers: Vec<&str> = servers.iter().map(String::as_str).collect();
        assert_eq!(stun.reflexive(&servers, Duration::from_millis(500)).await, None);
        assert!(stun.pending.lock().is_empty(), "timed-out requests are forgotten");
    }

    /// A server that does not answer (blocked operator) costs nothing once two others agree: the
    /// verdict comes on their answers, not at the timeout. Live 2026-10-27 the silent Google servers
    /// held every first contact for the full 3 s.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_silent_server_does_not_hold_the_answer_once_two_agree() {
        let (stun, _endpoint, port) = mesh_like_endpoint();
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [
            silent.local_addr().unwrap().to_string(),
            fake_stun_server(false).await,
            fake_stun_server(false).await,
        ];
        let servers: Vec<&str> = servers.iter().map(String::as_str).collect();
        let started = std::time::Instant::now();
        let reflexive = stun.reflexive(&servers, Duration::from_secs(3)).await.expect("consensus");
        assert!(started.elapsed() < Duration::from_secs(1), "answered at {:?}", started.elapsed());
        assert_eq!(reflexive.addr, SocketAddr::from(([127, 0, 0, 1], port)));
        assert!(reflexive.endpoint_independent);
        assert!(stun.pending.lock().is_empty(), "the silent server's request is forgotten too");
    }

    /// One server answers, the other is silent: no consensus, but the probe still holds the answer
    /// and counts both requests — the case that left a node with no IPv4 in its beacon (2026-11-08).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lone_answer_is_kept_by_the_probe_when_the_other_servers_are_silent() {
        let (stun, _endpoint, port) = mesh_like_endpoint();
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [silent.local_addr().unwrap().to_string(), fake_stun_server(false).await];
        let servers: Vec<&str> = servers.iter().map(String::as_str).collect();

        let probe = stun.probe(&servers, Duration::from_millis(500)).await;
        assert_eq!(probe.asked, 2);
        assert_eq!(probe.consensus(), None);
        assert_eq!(probe.lone(), Some(SocketAddr::from(([127, 0, 0, 1], port))));
        assert!(stun.pending.lock().is_empty());
    }

    /// With one answer in hand the silent servers get a second, not the whole timeout; with none, all of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn after_the_first_answer_the_silent_servers_get_a_second() {
        let (stun, _endpoint, _port) = mesh_like_endpoint();
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent = silent.local_addr().unwrap().to_string();
        let answering = fake_stun_server(false).await;

        let started = std::time::Instant::now();
        let probe = stun
            .probe(&[&silent, &answering], Duration::from_secs(6))
            .await;
        assert!(probe.lone().is_some());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited {:?}",
            started.elapsed()
        );

        let started = std::time::Instant::now();
        let probe = stun.probe(&[&silent], Duration::from_millis(1500)).await;
        assert!(probe.lone().is_none());
        assert!(
            started.elapsed() >= Duration::from_millis(1500),
            "gave up after {:?}",
            started.elapsed()
        );
    }

    /// A socket that is not writable yet when the probe starts — a fresh one is not until its
    /// readiness has been reported — gets the request once it is, instead of losing it (`asked=0`
    /// on a busy machine made the STUN tests above fail at random, and the first probe of a mesh too).
    #[tokio::test]
    async fn a_request_that_finds_the_socket_not_writable_is_sent_when_it_is() {
        #[derive(Debug)]
        struct NotWritableAtFirst {
            refusals_left: std::sync::atomic::AtomicUsize,
            sent: std::sync::atomic::AtomicUsize,
        }
        #[derive(Debug)]
        struct ReadyPoller;
        impl UdpPoller for ReadyPoller {
            fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        impl AsyncUdpSocket for NotWritableAtFirst {
            fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
                Box::pin(ReadyPoller)
            }
            fn try_send(&self, _transmit: &Transmit) -> io::Result<()> {
                use std::sync::atomic::Ordering::SeqCst;
                if self.refusals_left.load(SeqCst) > 0 {
                    self.refusals_left.fetch_sub(1, SeqCst);
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.sent.fetch_add(1, SeqCst);
                Ok(())
            }
            fn poll_recv(&self, _cx: &mut Context, _bufs: &mut [IoSliceMut<'_>], _meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
                Poll::Pending
            }
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(SocketAddr::from(([127, 0, 0, 1], 1)))
            }
        }
        let socket = Arc::new(NotWritableAtFirst {
            refusals_left: std::sync::atomic::AtomicUsize::new(2),
            sent: std::sync::atomic::AtomicUsize::new(0),
        });
        let stun = StunSocket::new(Arc::clone(&socket) as Arc<dyn AsyncUdpSocket>).unwrap();
        let probe = stun.probe(&["127.0.0.1:9", "127.0.0.1:10"], Duration::from_millis(50)).await;
        assert_eq!(probe.asked, 2, "both requests left");
        assert_eq!(socket.sent.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Live, against the public servers from the mesh-like dual-stack socket. Needs internet.
    /// Run: `cargo test -p omni-network stun_live -- --ignored --nocapture`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn stun_live_public_servers_answer_on_the_mesh_socket() {
        let (stun, _endpoint, port) = mesh_like_endpoint();
        let reflexive = stun.reflexive(DEFAULT_STUN_SERVERS, Duration::from_secs(3)).await;
        println!("local port {port}, reflexive (consensus) = {reflexive:?}");
        assert!(reflexive.is_some(), "≥2 public STUN servers should agree");
    }
}