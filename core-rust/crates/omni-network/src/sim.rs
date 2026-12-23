//! Deterministic in-process network simulator (test harness).
//!
//! A [`SimFabric`] is a shared virtual network; [`SimInterface`] implements
//! [`crate::interface::Interface`] over it, so real [`crate::network::Network`]
//! instances can be wired together without sockets. This is the gate harness the
//! external review calls for: multi-node scenarios (NAT classes, relay, partition,
//! loss, timing) driven deterministically. The frame plane is modelled; the
//! unreliable datagram (media) plane is not (mesh chat/control ride frames).
//!
//! NAT model: each node registers with a [`NatModel`]. On every outbound frame
//! the fabric computes the source address the *destination* sees (the node's
//! external mapping) and records a binding so replies to that mapped address
//! route back — exactly what reflexive discovery (P1) and hole-punching (P2) need
//! to reason about. `NatModel::Cone` yields one stable external address for all
//! destinations (endpoint-independent); `Symmetric` yields a distinct external
//! port per destination.

use crate::interface::{Interface, InterfaceId, InterfaceKind, NeighborId};
use async_trait::async_trait;
use parking_lot::Mutex as SyncMutex;
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex as AsyncMutex};

type Inbox = mpsc::Sender<(NeighborId, Vec<u8>)>;

/// How a node's source address is translated as seen by its peers.
#[derive(Clone, Debug)]
pub(crate) enum NatModel {
    /// Publicly reachable: peers see the node's registered (internal) address.
    Public,
    /// Endpoint-independent mapping (cone): one external address for every
    /// destination — stable, announceable, directly punchable.
    Cone { external: SocketAddr },
    /// A cone whose filter checks only the source IP: once it sent to an address, any port of that
    /// address gets in. Lets a symmetric peer, whose port towards us nobody knows, punch through.
    AddressRestrictedCone { external: SocketAddr },
    /// Address/port-dependent mapping (symmetric): a distinct external port per
    /// destination — no single stable external address.
    Symmetric { external_ip: IpAddr, base_port: u16 },
}

impl NatModel {
    /// Whether this node drops **unsolicited** inbound — i.e. inbound from a
    /// source it has never sent to (restricted-cone / symmetric filtering, the
    /// thing hole-punching defeats). `Public` accepts anything.
    fn filters(&self) -> bool {
        !matches!(self, NatModel::Public)
    }
}

#[derive(Default, Debug)]
struct FabricState {
    next_connection: u64,
    closed_connections: std::collections::HashSet<u64>,
    /// Registered nodes: internal address → (inbox, NAT model).
    nodes: HashMap<SocketAddr, (Inbox, NatModel)>,
    /// Registered nodes' connection-close planes: internal address → sender that makes the node's
    /// `recv_closed` yield the closed neighbour. `close_neighbor` delivers here, the way a real
    /// transport's CONNECTION_CLOSE reaches the peer.
    closes: HashMap<SocketAddr, mpsc::Sender<NeighborId>>,
    /// Per-node set of addresses it has sent to — the NAT pinholes. A filtering
    /// node accepts inbound only from a source already in its set.
    sent_to: HashMap<SocketAddr, std::collections::HashSet<SocketAddr>>,
    /// NAT bindings: external mapped address → owning node's internal address.
    /// Created on outbound frames so replies route back to the originator.
    bindings: HashMap<SocketAddr, SocketAddr>,
    /// Symmetric-NAT per-(src, dst) external port assignments — a stable binding
    /// allocated on first use, so a symmetric node presents a *distinct* external
    /// port to each destination (deterministically, in dial order).
    sym_ports: HashMap<(SocketAddr, SocketAddr), SocketAddr>,
    /// Directed loss injection: (src, dst) → how many more `ChallengeResponse`
    /// frames to eat. Models an asymmetric flow-throttle clamping right after the
    /// handshake's first packets (the live mobile-carrier failure), so tests can
    /// prove the mutual challenge recovers by RESENDING. Decremented per drop.
    drop_challenge_responses: HashMap<(SocketAddr, SocketAddr), u32>,
}

/// Shared virtual network fabric.
#[derive(Clone, Debug)]
pub(crate) struct SimFabric {
    state: Arc<SyncMutex<FabricState>>,
}

impl FabricState {
    /// The external address `dst` sees when internal node `src` sends to it, recording the NAT
    /// binding for the reply. `None` when `src` is not a registered node.
    fn map_source(&mut self, src: SocketAddr, dst: SocketAddr) -> Option<SocketAddr> {
        let nat = self.nodes.get(&src)?.1.clone();
        let mapped = match &nat {
            NatModel::Public => src,
            NatModel::Cone { external } | NatModel::AddressRestrictedCone { external } => *external,
            NatModel::Symmetric {
                external_ip,
                base_port,
            } => {
                // Stable per-(src, dst) external port: assign once (a NAT binding),
                // reuse thereafter. The allocation index (global map size) is
                // monotone, so distinct destinations get distinct ports.
                if let Some(&m) = self.sym_ports.get(&(src, dst)) {
                    m
                } else {
                    let idx = self.sym_ports.len() as u16;
                    let m = SocketAddr::new(*external_ip, base_port.wrapping_add(idx));
                    self.sym_ports.insert((src, dst), m);
                    m
                }
            }
        };
        self.bindings.insert(mapped, src);
        Some(mapped)
    }
}

impl SimFabric {
    pub(crate) fn new() -> Self {
        Self {
            state: Arc::new(SyncMutex::new(FabricState::default())),
        }
    }

    /// Create an interface for a node at internal address `addr` with NAT model
    /// `nat`, registering its inbox.
    pub(crate) fn interface(&self, addr: SocketAddr, nat: NatModel) -> Arc<SimInterface> {
        self.interface_with_kind(addr, nat, InterfaceKind::QuicOverUdp)
    }

    /// Like [`interface`](Self::interface) but with an explicit transport `kind`, so a test can model
    /// the TCP hop (`Tcp`) alongside UDP for connection-quality-ladder path ranking.
    pub(crate) fn interface_with_kind(
        &self,
        addr: SocketAddr,
        nat: NatModel,
        kind: InterfaceKind,
    ) -> Arc<SimInterface> {
        let (tx, rx) = mpsc::channel(1024);
        let (close_tx, close_rx) = mpsc::channel(64);
        self.state.lock().nodes.insert(addr, (tx, nat));
        self.state.lock().closes.insert(addr, close_tx.clone());
        Arc::new(SimInterface {
            id: InterfaceId(format!("sim-{addr}")),
            kind,
            addr,
            fabric: self.clone(),
            inbox: AsyncMutex::new(rx),
            close_tx,
            close_rx: AsyncMutex::new(close_rx),
        })
    }

    /// Arm directed loss: eat the next `n` `ChallengeResponse` frames sent
    /// `src` → `dst` (see `FabricState::drop_challenge_responses`).
    pub(crate) fn drop_next_challenge_responses(&self, src: SocketAddr, dst: SocketAddr, n: u32) {
        self.state.lock().drop_challenge_responses.insert((src, dst), n);
    }

    /// Deliver `frame` sent by internal node `src` toward `dst`. The destination
    /// sees the sender's mapped (external) address; a binding for that mapped
    /// address is recorded so replies route back. Best-effort (dropped if the
    /// destination resolves to no live node).
    fn deliver(&self, src: SocketAddr, dst: SocketAddr, connection: Option<u64>, frame: Vec<u8>) {
        let mut st = self.state.lock();
        if connection.is_some_and(|id| st.closed_connections.contains(&id)) {
            return;
        }
        // Directed loss injection (armed via `drop_next_challenge_responses`).
        if let Some(remaining) = st.drop_challenge_responses.get_mut(&(src, dst)) {
            if *remaining > 0
                && matches!(
                    crate::protocol::NetworkFrame::decode_from_wire(&frame),
                    Ok(crate::protocol::NetworkFrame::ChallengeResponse(_))
                )
            {
                *remaining -= 1;
                return;
            }
        }
        let Some(mapped) = st.map_source(src, dst) else {
            return; // unknown sender
        };
        // Record the outbound pinhole: src has now sent to dst.
        st.sent_to.entry(src).or_default().insert(dst);
        // Resolve destination: a registered node directly, or via an existing
        // NAT binding (a reply addressed to a mapped external address).
        let internal_dst = if st.nodes.contains_key(&dst) {
            dst
        } else if let Some(&internal) = st.bindings.get(&dst) {
            internal
        } else {
            return; // no node, no binding → unreachable
        };
        // A symmetric NAT's port was opened towards one address: only that address gets in by it.
        let symmetric = st
            .nodes
            .get(&internal_dst)
            .is_some_and(|(_, nat)| matches!(nat, NatModel::Symmetric { .. }));
        if symmetric && dst != internal_dst && st.sym_ports.get(&(internal_dst, mapped)) != Some(&dst) {
            return;
        }
        // NAT filtering: a filtering destination drops inbound from a source it
        // has never sent to (unsolicited). The pinhole is keyed by the source as
        // the destination ADDRESSES it — i.e. the sender's `mapped` (external)
        // address, not its internal one. So a node opens a pinhole for a NAT'd
        // peer by sending to that peer's reflexive endpoint (its mapped address) —
        // exactly what hole-punching arranges. (For a public sender mapped ==
        // internal, so this is identical for every non-punch path.)
        let by_address_only = st
            .nodes
            .get(&internal_dst)
            .is_some_and(|(_, nat)| matches!(nat, NatModel::AddressRestrictedCone { .. }));
        let filtered = st
            .nodes
            .get(&internal_dst)
            .map(|(_, nat)| nat.filters())
            .unwrap_or(false)
            && !st.sent_to.get(&internal_dst).is_some_and(|pinholes| {
                if by_address_only {
                    pinholes.iter().any(|hole| hole.ip() == mapped.ip())
                } else {
                    pinholes.contains(&mapped)
                }
            });
        if filtered {
            return;
        }
        if let Some((inbox, _)) = st.nodes.get(&internal_dst) {
            let _ = inbox.try_send((sim_neighbor(mapped, connection), frame));
        }
    }

    /// Deliver the connection close of internal node `src` to `dst` (the peer as `src`'s interface
    /// addresses it): the destination's `recv_closed` yields the source's mapped address, the way a
    /// real transport's CONNECTION_CLOSE reaches the peer's close plane. Best-effort.
    fn deliver_close(&self, src: SocketAddr, dst: SocketAddr, connection: Option<u64>) {
        let mut st = self.state.lock();
        if let Some(id) = connection {
            st.closed_connections.insert(id);
        }
        let Some(mapped) = st.map_source(src, dst) else {
            return;
        };
        let internal_dst = if st.nodes.contains_key(&dst) {
            dst
        } else if let Some(&internal) = st.bindings.get(&dst) {
            internal
        } else {
            return;
        };
        if let Some(close_tx) = st.closes.get(&internal_dst) {
            let _ = close_tx.try_send(sim_neighbor(mapped, connection));
        }
    }

    fn other_addrs(&self, exclude: SocketAddr) -> Vec<SocketAddr> {
        self.state
            .lock()
            .nodes
            .keys()
            .copied()
            .filter(|a| *a != exclude)
            .collect()
    }
}

fn sim_neighbor(addr: SocketAddr, connection: Option<u64>) -> NeighborId {
    NeighborId(match connection {
        Some(id) => format!("{addr}/{id}"),
        None => addr.to_string(),
    })
}

fn sim_endpoint(neighbor: &NeighborId) -> io::Result<(SocketAddr, Option<u64>)> {
    let mut parts = neighbor.0.splitn(2, '/');
    let addr = parts.next().unwrap_or_default().parse().map_err(io::Error::other)?;
    let connection = parts.next().map(str::parse).transpose().map_err(io::Error::other)?;
    Ok((addr, connection))
}

/// An [`Interface`] over a [`SimFabric`]. A dial allocates a connection ID shared by
/// both ends. Connectionless traffic keeps using the mapped address alone.
#[derive(Debug)]
pub(crate) struct SimInterface {
    id: InterfaceId,
    /// transport kind reported by `kind()` — configurable so a test can model the TCP hop
    /// (rung 0) alongside UDP (rungs 1–2) for connection-quality-ladder path ranking.
    kind: InterfaceKind,
    addr: SocketAddr,
    fabric: SimFabric,
    inbox: AsyncMutex<mpsc::Receiver<(NeighborId, Vec<u8>)>>,
    // Connection-close plane. `close_neighbor` delivers a peer's close through the fabric
    // (like a real CONNECTION_CLOSE); `inject_close` pushes a neighbour directly, so cleanup-
    // on-close can also be driven locally without a peer.
    close_tx: mpsc::Sender<NeighborId>,
    close_rx: AsyncMutex<mpsc::Receiver<NeighborId>>,
}

impl SimInterface {
    /// Hold queued close notifications until the guard is dropped. Acquire before starting the
    /// close dispatcher so a test can order the notification relative to another interface.
    pub(crate) async fn pause_close_events(&self) -> tokio::sync::MutexGuard<'_, mpsc::Receiver<NeighborId>> {
        self.close_rx.lock().await
    }

    /// Simulate the connection to `neighbor` closing on THIS side — drives recv_closed.
    pub(crate) fn inject_close(&self, neighbor: NeighborId) {
        let _ = self.close_tx.try_send(neighbor);
    }
}

#[async_trait]
impl Interface for SimInterface {
    fn id(&self) -> InterfaceId {
        self.id.clone()
    }

    fn kind(&self) -> InterfaceKind {
        self.kind
    }

    fn mtu(&self) -> usize {
        1200
    }

    fn bandwidth_estimate(&self) -> u64 {
        1_000_000_000
    }

    fn latency_estimate(&self) -> Duration {
        Duration::from_millis(1)
    }

    fn reliable(&self) -> bool {
        true
    }

    fn broadcast_capable(&self) -> bool {
        true
    }

    async fn connect_endpoint(&self, endpoint: &str) -> io::Result<NeighborId> {
        let addr: SocketAddr = endpoint.parse().map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("bad sim endpoint: {e}"))
        })?;
        // A real QUIC Initial toward `addr` opens our NAT pinhole (records our mapping). Model that
        // outbound so the net-sim doesn't mask a prod no-op: the hole-punch probe relies on connect
        // opening the pinhole. The frame is empty — it decodes to no FrameKind, so the peer drops it.
        let connection = {
            let mut state = self.fabric.state.lock();
            state.next_connection += 1;
            Some(state.next_connection)
        };
        self.fabric.deliver(self.addr, addr, connection, Vec::new());
        Ok(sim_neighbor(addr, connection))
    }

    async fn send_frame(&self, neighbor: &NeighborId, frame: &[u8]) -> io::Result<()> {
        let (dst, connection) = sim_endpoint(neighbor)?;
        self.fabric.deliver(self.addr, dst, connection, frame.to_vec());
        Ok(())
    }

    async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
        let mut rx = self.inbox.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "sim inbox closed"))
    }

    async fn broadcast_frame(&self, frame: &[u8]) -> io::Result<()> {
        for dst in self.fabric.other_addrs(self.addr) {
            self.fabric.deliver(self.addr, dst, None, frame.to_vec());
        }
        Ok(())
    }

    fn channel_binding(&self, neighbor: &NeighborId) -> Option<[u8; crate::cert::CHANNEL_BINDING_BYTES]> {
        let (_, connection) = sim_endpoint(neighbor).ok()?;
        let mut binding = [0x51u8; crate::cert::CHANNEL_BINDING_BYTES];
        if let Some(id) = connection {
            binding[..8].copy_from_slice(&id.to_le_bytes());
        }
        Some(binding)
    }

    fn remote_addr(&self, neighbor: &NeighborId) -> Option<SocketAddr> {
        sim_endpoint(neighbor).ok().map(|(addr, _)| addr)
    }

    fn close_neighbor(&self, neighbor: &NeighborId) {
        if let Ok((dst, connection)) = sim_endpoint(neighbor) {
            self.fabric.deliver_close(self.addr, dst, connection);
        }
        // A real transport reports its own close too (quinn: the connection's accept loop ends
        // with LocallyClosed and the neighbour goes out on recv_closed), so model that as well.
        self.inject_close(neighbor.clone());
    }

    async fn recv_closed(&self) -> io::Result<NeighborId> {
        let mut rx = self.close_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "sim close channel closed"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_neighbor_delivers_the_close_to_the_peer() {
        let fabric = SimFabric::new();
        let a: SocketAddr = "10.0.0.1:9".parse().unwrap();
        let b: SocketAddr = "10.0.0.2:9".parse().unwrap();
        let a_iface = fabric.interface(a, NatModel::Public);
        let b_iface = fabric.interface(b, NatModel::Public);

        a_iface.close_neighbor(&NeighborId(b.to_string()));

        let closed = tokio::time::timeout(Duration::from_secs(1), b_iface.recv_closed())
            .await
            .expect("close within time")
            .expect("recv close");
        assert_eq!(closed, NeighborId(a.to_string()));
    }
}
