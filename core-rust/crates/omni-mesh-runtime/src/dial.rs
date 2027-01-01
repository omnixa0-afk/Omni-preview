use std::collections::{HashMap, HashSet};
use std::future::{pending, Future};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use omni_network::Network;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    register_link, LinkMap, MeshCallbacks, MeshInterfaceKind, MeshNodeAddress, MeshRuntimeError,
    TransportPreference,
};

const AUTO_TCP_HEAD_START: Duration = Duration::from_millis(500);
/// How a peer riding TCP for lack of UDP tries to get back onto QUIC: the first attempt `initial`
/// after the cooldown, each next one twice as far from the previous start up to `max`, each given
/// `attempt` to finish. Tests run the same loop on a shorter clock.
#[derive(Clone, Copy, Debug)]
struct UpgradeSchedule {
    initial: Duration,
    max: Duration,
    attempt: Duration,
}

const UDP_UPGRADE_SCHEDULE: UpgradeSchedule = UpgradeSchedule {
    initial: Duration::from_secs(2),
    max: Duration::from_secs(180),
    attempt: Duration::from_secs(2),
};
const WARM_REJOIN_CONCURRENCY: usize = 4;

type DialResult<T> = Result<T, MeshRuntimeError>;
type UpgradeKey = (u64, u64);

/// The outcome available when the caller's wait ends. An admitted leg can still be running.
#[derive(Default)]
pub struct DirectDialRace {
    pub udp: Option<DialResult<()>>,
    pub tcp: Option<DialResult<bool>>,
}

/// Out-of-band addresses for one peer, partitioned by hop transport.
pub struct DirectDialTargets {
    pub peer: MeshNodeAddress,
    pub udp: Vec<SocketAddr>,
    pub tcp: Vec<SocketAddr>,
}

pub(crate) struct DialTasks {
    executor: Handle,
    admit: Mutex<()>,
    stop: CancellationToken,
    tracker: TaskTracker,
}

impl DialTasks {
    fn new(executor: Handle) -> Self {
        Self {
            executor,
            admit: Mutex::new(()),
            stop: CancellationToken::new(),
            tracker: TaskTracker::new(),
        }
    }

    pub(crate) fn spawn<F>(
        &self,
        deadline: Option<Instant>,
        future: F,
    ) -> Option<JoinHandle<Option<F::Output>>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.spawn_if(deadline, future, || true)
    }

    fn spawn_if<F>(
        &self,
        deadline: Option<Instant>,
        future: F,
        admitted: impl FnOnce() -> bool,
    ) -> Option<JoinHandle<Option<F::Output>>>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let _gate = self.admit.lock();
        if self.stop.is_cancelled()
            || !admitted()
            || deadline.is_some_and(|at| Instant::now() >= at)
        {
            return None;
        }
        let stop = self.stop.clone();
        Some(self.tracker.spawn_on(
            async move {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => None,
                    result = future => Some(result),
                }
            },
            &self.executor,
        ))
    }

    pub(crate) fn while_running(&self, operation: impl FnOnce()) -> bool {
        let _gate = self.admit.lock();
        if self.stop.is_cancelled() {
            return false;
        }
        operation();
        true
    }

    fn close(&self, network: &Network) {
        let _admit = self.admit.lock();
        network.stop_registration();
        self.stop.cancel();
        self.tracker.close();
    }
}

/// A runtime's dial state. Tasks hold this state without retaining the mesh runtime itself.
#[derive(Clone)]
pub(crate) struct Dialer {
    pub(crate) tasks: Arc<DialTasks>,
    pub(crate) network: Arc<Network>,
    pub(crate) links: LinkMap,
    pub(crate) callbacks: MeshCallbacks,
    upgrades: Arc<Mutex<HashMap<MeshNodeAddress, UpgradeKey>>>,
    redials: Arc<Mutex<HashSet<MeshNodeAddress>>>,
    upgrade_schedule: Arc<Mutex<UpgradeSchedule>>,
    #[cfg(test)]
    pub(crate) udp_gate: Arc<Mutex<Option<UdpLegGate>>>,
    #[cfg(any(test, feature = "test-hooks"))]
    upgrade_events: tokio::sync::broadcast::Sender<(MeshNodeAddress, UdpUpgradeEvent)>,
}

#[cfg(test)]
pub(crate) struct UdpLegGate {
    pub(crate) entered: oneshot::Sender<()>,
    pub(crate) proceed: oneshot::Receiver<()>,
    pub(crate) registered: oneshot::Sender<()>,
}

#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UdpUpgradeEvent {
    Attempt,
    Finished,
}

impl Dialer {
    pub(crate) fn new(
        executor: Handle,
        network: Arc<Network>,
        links: LinkMap,
        callbacks: MeshCallbacks,
    ) -> Self {
        let dialer = Self {
            tasks: Arc::new(DialTasks::new(executor)),
            network,
            links,
            callbacks,
            upgrades: Arc::new(Mutex::new(HashMap::new())),
            redials: Arc::new(Mutex::new(HashSet::new())),
            upgrade_schedule: Arc::new(Mutex::new(UDP_UPGRADE_SCHEDULE)),
            #[cfg(test)]
            udp_gate: Arc::new(Mutex::new(None)),
            #[cfg(any(test, feature = "test-hooks"))]
            upgrade_events: tokio::sync::broadcast::channel(32).0,
        };
        let tasks = Arc::clone(&dialer.tasks);
        dialer.network.set_dial_spawner(move |work| {
            tasks.spawn(None, work);
        });
        let (registered, mut events) = tokio::sync::mpsc::unbounded_channel();
        dialer.network.observe_direct_paths(registered);
        let changes = dialer.network.direct_path_changes();
        let owner = dialer.clone();
        dialer.tasks.spawn(None, async move {
            while let Some((peer, at, key)) = events.recv().await {
                owner.schedule_upgrade(peer, at, key, changes.clone());
            }
        });
        dialer
    }

    pub(crate) fn stop(&self) {
        self.tasks.close(&self.network);
        self.upgrades.lock().clear();
        self.redials.lock().clear();
    }

    pub(crate) async fn drained(&self) {
        self.tasks.tracker.wait().await;
    }

    pub(crate) fn stopped(&self) -> bool {
        self.tasks.stop.is_cancelled()
    }

    pub(crate) async fn run<F>(&self, deadline: Option<Instant>, work: F) -> Option<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.tasks.spawn(deadline, work)?.await.ok().flatten()
    }

    pub(crate) async fn race(
        self,
        peer: MeshNodeAddress,
        udp: Option<Vec<SocketAddr>>,
        tcp: Option<Vec<SocketAddr>>,
        deadline: Option<Instant>,
        remember_local_hints: bool,
    ) -> DirectDialRace {
        if let Some(endpoints) = &udp {
            // Keep local addresses from a warm rejoin or a beacon for a peer already on TCP so
            // scheduled upgrades can use them. Local candidates from first-contact beacons are
            // position-dependent and are otherwise used only for this dial.
            let remembered = if remember_local_hints || self.network.peer_on_tcp_listener(&peer) {
                endpoints.clone()
            } else {
                endpoints
                    .iter()
                    .copied()
                    .filter(|a| !omni_network::is_local_dial_address(a.ip()))
                    .collect()
            };
            self.network.remember_udp_dial_hints(peer, remembered);
        }
        let udp = udp.map(|endpoints| {
            let dialer = self.clone();
            async move { dialer.dial_udp(peer, endpoints).await }
        });
        let tcp = tcp.map(|listeners| {
            let dialer = self.clone();
            async move { dialer.dial_tcp(peer, listeners).await }
        });
        dial_direct_race(&self.tasks, udp, tcp, deadline).await
    }

    async fn known_targets(self, targets: DirectDialTargets, deadline: Instant) {
        let preference = self.network.transport_preference();
        let result = self
            .clone()
            .race(
                targets.peer,
                (preference != TransportPreference::Tcp).then_some(targets.udp),
                (preference != TransportPreference::Quic).then_some(targets.tcp),
                Some(deadline),
                true,
            )
            .await;
        if !matches!(result.udp, Some(Ok(())))
            && !matches!(result.tcp, Some(Ok(true)))
            && Instant::now() < deadline
        {
            self.relay_fallback(targets.peer, Some(deadline)).await;
        }
    }

    pub(crate) async fn relay_fallback(
        &self,
        peer: MeshNodeAddress,
        deadline: Option<Instant>,
    ) -> bool {
        let fallback = async {
            if let Some(link) = self.network.dial_relay_fallback(peer).await {
                register_link(link, &self.links, &self.callbacks, &self.tasks, true);
                return true;
            }
            false
        };
        match deadline {
            Some(at) => tokio::time::timeout_at(at, fallback).await.unwrap_or(false),
            None => fallback.await,
        }
    }

    pub(crate) fn warm_rejoin(&self, targets: Vec<DirectDialTargets>, budget: Duration) {
        if targets.is_empty() {
            return;
        }
        let dialer = self.clone();
        self.tasks.spawn(None, async move {
            let mut targets = targets.into_iter();
            loop {
                let batch: Vec<_> = targets
                    .by_ref()
                    .take(WARM_REJOIN_CONCURRENCY)
                    .filter_map(|target| {
                        let deadline = Instant::now() + budget;
                        dialer.tasks.spawn(
                            Some(deadline),
                            dialer.clone().known_targets(target, deadline),
                        )
                    })
                    .collect();
                if batch.is_empty() {
                    break;
                }
                for dial in batch {
                    // The runtime owns the other batch members even if this coordinator is cancelled.
                    if let Err(error) = dial.await {
                        eprintln!("[omni-mesh-runtime] warm-rejoin task: {error}");
                    }
                }
            }
        });
    }

    pub(crate) fn queue_redial(&self, target: DirectDialTargets, budget: Duration) -> bool {
        let peer = target.peer;
        let mut redials = self.redials.lock();
        if !redials.insert(peer) {
            return true;
        }
        let dialer = self.clone();
        let deadline = Instant::now() + budget;
        if self
            .tasks
            .spawn(Some(deadline), async move {
                dialer.clone().known_targets(target, deadline).await;
                dialer.redials.lock().remove(&peer);
            })
            .is_some()
        {
            true
        } else {
            redials.remove(&peer);
            false
        }
    }

    async fn dial_udp(&self, peer: MeshNodeAddress, endpoints: Vec<SocketAddr>) -> DialResult<()> {
        if self.network.transport_preference() == TransportPreference::Tcp {
            return Err(MeshRuntimeError::Dial(
                "the hop policy requires TCP".to_string(),
            ));
        }
        if self
            .network
            .has_transport_path(&peer, MeshInterfaceKind::QuicOverUdp)
            && self.links.lock().contains_key(&peer)
        {
            return Ok(());
        }
        if self.network.transport_preference() == TransportPreference::Auto
            && self.network.udp_upgrade_not_before(&peer).is_some()
        {
            return Err(MeshRuntimeError::Dial("UDP upgrade is cooling down after a timeout".into()));
        }
        #[cfg(test)]
        let registered = {
            let gate = self.udp_gate.lock().take();
            if let Some(gate) = gate {
                gate.entered.send(()).expect("test waiting for the UDP leg");
                gate.proceed.await.expect("test releases the UDP leg");
                Some(gate.registered)
            } else {
                None
            }
        };
        // `None`: another dial got a live QUIC path while this one waited its turn; the link it
        // registered is the one to keep (the check above, now under the network's turn).
        if let Some(link) = self
            .network
            .dial_udp_direct(peer, endpoints)
            .await
            .map_err(|error| MeshRuntimeError::Dial(error.to_string()))?
        {
            register_link(link, &self.links, &self.callbacks, &self.tasks, true);
        }
        #[cfg(test)]
        if let Some(registered) = registered {
            registered
                .send(())
                .expect("test waiting for the verified UDP path");
        }
        Ok(())
    }

    async fn dial_tcp(
        &self,
        peer: MeshNodeAddress,
        listeners: Vec<SocketAddr>,
    ) -> DialResult<bool> {
        if self.network.transport_preference() == TransportPreference::Quic {
            return Err(MeshRuntimeError::Dial(
                "the hop policy requires QUIC".to_string(),
            ));
        }
        if self
            .network
            .has_transport_path(&peer, MeshInterfaceKind::Tcp)
            && self.links.lock().contains_key(&peer)
        {
            return Ok(true);
        }
        if listeners.is_empty() {
            return Ok(false);
        }
        let link = self
            .network
            .dial_over_tcp_listeners(peer, listeners)
            .await
            .map_err(|error| MeshRuntimeError::Dial(error.to_string()))?;
        register_link(link, &self.links, &self.callbacks, &self.tasks, true);
        Ok(true)
    }

    fn schedule_upgrade(
        &self,
        peer: MeshNodeAddress,
        at: Instant,
        key: UpgradeKey,
        changes: watch::Receiver<u64>,
    ) {
        // A peer with no UDP address waits for a hint to schedule its own upgrade.
        if self.network.udp_upgrade_key(&peer) != Some(key)
            || self.network.udp_dial_hints(&peer).is_empty()
        {
            return;
        }
        let mut upgrades = self.upgrades.lock();
        if upgrades.get(&peer) == Some(&key) {
            return;
        }
        let dialer = self.clone();
        if self
            .tasks
            .spawn(None, async move {
                dialer.upgrade_on_schedule(peer, at, key, changes).await;
                let mut upgrades = dialer.upgrades.lock();
                if upgrades.get(&peer) == Some(&key) {
                    upgrades.remove(&peer);
                }
                #[cfg(any(test, feature = "test-hooks"))]
                let _ = dialer
                    .upgrade_events
                    .send((peer, UdpUpgradeEvent::Finished));
            })
            .is_some()
        {
            upgrades.insert(peer, key);
        }
    }

    async fn upgrade_on_schedule(
        &self,
        peer: MeshNodeAddress,
        at: Instant,
        key: UpgradeKey,
        mut changes: watch::Receiver<u64>,
    ) {
        let at = self.network.udp_upgrade_not_before(&peer)
            .map_or(at, |until| at.max(Instant::from_std(until)));
        let schedule = *self.upgrade_schedule.lock();
        let mut backoff = schedule.initial;
        let mut scheduled = at + backoff;
        loop {
            if !self
                .while_upgrade_needed(&peer, key, &mut changes, sleep_until(scheduled))
                .await
            {
                return;
            }
            let endpoints = self.network.udp_dial_hints(&peer);
            if endpoints.is_empty() {
                return;
            }
            let started = Instant::now();
            let attempt = async {
                #[cfg(any(test, feature = "test-hooks"))]
                let _ = self.upgrade_events.send((peer, UdpUpgradeEvent::Attempt));
                self.dial_udp(peer, endpoints).await
            };
            if !self
                .while_upgrade_needed(
                    &peer,
                    key,
                    &mut changes,
                    tokio::time::timeout_at(started + schedule.attempt, attempt),
                )
                .await
            {
                return;
            }
            backoff = (2 * backoff).min(schedule.max);
            scheduled = started + backoff;
        }
    }

    async fn while_upgrade_needed<F>(
        &self,
        peer: &MeshNodeAddress,
        key: UpgradeKey,
        changes: &mut watch::Receiver<u64>,
        work: F,
    ) -> bool
    where
        F: Future,
    {
        tokio::pin!(work);
        while self.network.udp_upgrade_key(peer) == Some(key) {
            tokio::select! {
                biased;
                _ = changes.changed() => {}
                _ = &mut work => return self.network.udp_upgrade_key(peer) == Some(key),
            }
        }
        false
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn upgrade_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<(MeshNodeAddress, UdpUpgradeEvent)> {
        self.upgrade_events.subscribe()
    }
}

#[cfg(test)]
mod udp_recovery_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use omni_net_primitives::impaired_udp::{ImpairedUdpForwarder, LossModel, PathImpairment};
    use omni_network::{QuicOverUdpInterface, TcpHopInterface};
    use tokio::net::TcpListener;
    use tokio::time::{sleep, timeout};

    #[tokio::test]
    async fn udp_recovers_after_the_original_upgrade_attempts_are_exhausted() {
        let loopback = (std::net::Ipv4Addr::LOCALHOST, 0).into();
        let liveness = Duration::from_millis(1200);
        let cooldown = Duration::from_secs(1);
        let client_key = SigningKey::from_bytes(&[1; 32]);
        let server_key = SigningKey::from_bytes(&[2; 32]);
        let bind_quic = |key: &SigningKey| {
            QuicOverUdpInterface::bind_with_ack_liveness_timeout(loopback, key, liveness).unwrap()
        };
        let server_quic = bind_quic(&server_key);
        let forwarder = ImpairedUdpForwarder::start(
            server_quic.local_addr().unwrap(),
            PathImpairment::CLEAN,
            PathImpairment::CLEAN,
            1,
        )
        .unwrap();
        let listener = TcpListener::bind(loopback).await.unwrap();
        let tcp = listener.local_addr().unwrap();
        let server_tcp = TcpHopInterface::new(&server_key, "recovery-server").unwrap();
        let serve = {
            let server_tcp = Arc::clone(&server_tcp);
            tokio::spawn(async move { server_tcp.serve(listener).await })
        };
        let server = Arc::new(Network::new(server_key, vec![server_quic, server_tcp]));
        let client_quic = bind_quic(&client_key);
        let client_tcp = TcpHopInterface::new(&client_key, "recovery-client").unwrap();
        let mut client = Network::new(client_key, vec![client_quic, client_tcp]);
        client.set_udp_timeout_cooldown_for_test(cooldown);
        let client = Arc::new(client);
        let dialer = Dialer::new(
            Handle::current(),
            Arc::clone(&client),
            LinkMap::default(),
            super::tests::silent_callbacks(),
        );
        client.start();
        server.start();
        let peer = server.local_address();
        client.remember_tcp_listener(peer, tcp);
        // The production loop on a shorter clock: 100 ms, doubling to 400 ms, 300 ms per attempt.
        *dialer.upgrade_schedule.lock() = UpgradeSchedule {
            initial: Duration::from_millis(100),
            max: Duration::from_millis(400),
            attempt: Duration::from_millis(300),
        };
        let mut events = dialer.upgrade_events();
        let link = timeout(
            Duration::from_secs(5),
            client.dial_at_endpoints(peer, vec![forwarder.addr()]),
        )
        .await.unwrap().unwrap();
        let remote = timeout(Duration::from_secs(5), server.accept()).await.unwrap().unwrap();
        link.send(b"before the cut").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), remote.recv()).await.unwrap().unwrap(), b"before the cut");

        let cut = PathImpairment { loss: LossModel::Random(1.0), ..PathImpairment::CLEAN };
        forwarder.set_impairment(cut, cut);
        // A path is given up after max(1.2 s, 3 PTO), and the PTO follows the measured round trip: on a
        // loaded machine the handshake alone took 0.85 s, and that is 7 s of patience.
        let fallback = timeout(Duration::from_secs(30), client.accept()).await.unwrap().unwrap();
        assert!(client.peer_on_tcp_listener(&peer));
        assert!(client.udp_upgrade_not_before(&peer).is_some());
        fallback.send(b"during the cut").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), remote.recv()).await.unwrap().unwrap(), b"during the cut");

        // More attempts than the old schedule ever made (three): it gave up, this one keeps trying.
        for _ in 0..5 {
            assert_eq!(
                timeout(Duration::from_secs(4), events.recv()).await.unwrap().unwrap(),
                (peer, UdpUpgradeEvent::Attempt)
            );
        }
        assert!(client.peer_on_tcp_listener(&peer));
        forwarder.set_impairment(PathImpairment::CLEAN, PathImpairment::CLEAN);
        let restored = Instant::now();
        let recovered = timeout(Duration::from_secs(5), async {
            while !client.has_transport_path(&peer, MeshInterfaceKind::QuicOverUdp) {
                sleep(Duration::from_millis(20)).await;
            }
        }).await;
        println!("UDP restored after five failed upgrade attempts: recovered={}", recovered.is_ok());
        recovered.expect("the same TCP link must return to QUIC");
        println!("QUIC recovered {:?} after restoring UDP", restored.elapsed());
        assert!(!client.peer_on_tcp_listener(&peer));
        fallback.send(b"after recovery").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), remote.recv()).await.unwrap().unwrap(), b"after recovery");
        dialer.stop();
        dialer.drained().await;
        client.shutdown();
        server.shutdown();
        serve.abort();
    }
}

fn spawn_leg<F, T>(
    tasks: &Arc<DialTasks>,
    deadline: Option<Instant>,
    work: F,
    admitted: impl FnOnce() -> bool,
) -> Option<oneshot::Receiver<DialResult<T>>>
where
    F: Future<Output = DialResult<T>> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let gate = Arc::clone(tasks);
    tasks.spawn_if(
        deadline,
        async move {
            let outcome = work.await;
            let _publish = gate.admit.lock();
            if !gate.stop.is_cancelled() {
                let _ = tx.send(outcome);
            }
        },
        admitted,
    )?;
    Some(rx)
}

async fn wait_leg<T>(receiver: &mut Option<oneshot::Receiver<DialResult<T>>>) -> DialResult<T> {
    match receiver {
        Some(rx) => rx.await.unwrap_or_else(|_| Err(stopped())),
        None => pending().await,
    }
}

pub(crate) fn stopped() -> MeshRuntimeError {
    MeshRuntimeError::Dial("the mesh runtime stopped".to_string())
}

pub(crate) fn unavailable_race(selected: (bool, bool), shutdown: bool) -> DirectDialRace {
    let reason = || {
        if shutdown {
            stopped()
        } else {
            MeshRuntimeError::Dial("dial deadline expired".to_string())
        }
    };
    DirectDialRace {
        udp: selected.0.then(|| Err(reason())),
        tcp: selected.1.then(|| Err(reason())),
    }
}

fn unfinished(spawned: bool) -> MeshRuntimeError {
    let reason = if spawned {
        "the dial leg is still running"
    } else {
        "the dial leg was not admitted"
    };
    MeshRuntimeError::Dial(reason.to_string())
}

async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => pending().await,
    }
}

// Both the production entry point and the controlled-time tests drive this coordinator.
async fn dial_direct_race<U, T>(
    tasks: &Arc<DialTasks>,
    udp: Option<U>,
    mut tcp: Option<T>,
    deadline: Option<Instant>,
) -> DirectDialRace
where
    U: Future<Output = DialResult<()>> + Send + 'static,
    T: Future<Output = DialResult<bool>> + Send + 'static,
{
    let want_udp = udp.is_some();
    let want_tcp = tcp.is_some();
    let head_start = Instant::now() + AUTO_TCP_HEAD_START;
    let mut udp_rx = udp.and_then(|leg| spawn_leg(tasks, deadline, leg, || true));
    let mut tcp_rx = None;
    let mut result = DirectDialRace::default();
    loop {
        if matches!(result.udp, Some(Ok(()))) || matches!(result.tcp, Some(Ok(true))) {
            break;
        }
        if tcp.is_some() && (udp_rx.is_none() || Instant::now() >= head_start) {
            tcp_rx = tcp.take().and_then(|leg| {
                spawn_leg(tasks, deadline, leg, || {
                    // Serialize the final check with the UDP leg's publication.
                    if let Some(rx) = &mut udp_rx {
                        if let Ok(done) = rx.try_recv() {
                            result.udp = Some(done);
                            udp_rx = None;
                        }
                    }
                    !matches!(result.udp, Some(Ok(())))
                })
            });
        }
        if udp_rx.is_none() && tcp_rx.is_none() && tcp.is_none() {
            break;
        }
        tokio::select! {
            biased;
            done = wait_leg(&mut udp_rx) => {
                result.udp = Some(done);
                udp_rx = None;
            }
            done = wait_leg(&mut tcp_rx) => {
                result.tcp = Some(done);
                tcp_rx = None;
            }
            () = tasks.stop.cancelled() => break,
            () = wait_until(deadline) => break,
            () = wait_until(tcp.as_ref().map(|_| head_start)) => {}
        }
    }
    if want_udp && result.udp.is_none() {
        result.udp = Some(Err(unfinished(udp_rx.is_some())));
    }
    if want_tcp && result.tcp.is_none() {
        result.tcp = Some(Err(unfinished(tcp_rx.is_some())));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    pub(super) fn silent_callbacks() -> MeshCallbacks {
        MeshCallbacks {
            on_wire: None,
            on_durable_wire: None,
            on_media: Arc::new(|_, _| {}),
            make_hello: None,
            on_peer_down: None,
            on_dht_proxy_request: None,
            on_dht_bootstrap_request: None,
            after_inbound: None,
        }
    }

    /// Run `Dialer::race` on a fresh Network and return what it left in the peer book. The empty
    /// interface set makes the UDP leg fail at once, so only the book write is observed.
    async fn hints_after_race(remember_local_hints: bool) -> Vec<SocketAddr> {
        use ed25519_dalek::SigningKey;
        use rand_core::OsRng;

        let network = Arc::new(Network::new(
            SigningKey::generate(&mut OsRng),
            Vec::new(),
        ));
        let peer = MeshNodeAddress::from_pubkey(&SigningKey::generate(&mut OsRng).verifying_key());
        let dialer = Dialer::new(
            Handle::current(),
            Arc::clone(&network),
            LinkMap::default(),
            silent_callbacks(),
        );
        let public: SocketAddr = "203.0.113.7:51820".parse().unwrap();
        let private: SocketAddr = "10.0.0.5:51820".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:51820".parse().unwrap();

        dialer
            .clone()
            .race(
                peer,
                Some(vec![public, private, loopback]),
                None,
                Some(Instant::now() + Duration::from_secs(1)),
                remember_local_hints,
            )
            .await;
        dialer.stop();
        network.udp_dial_hints(&peer)
    }

    /// The rendezvous race merges only public hints into the peer book; a private or loopback
    /// candidate stays out of it (position-dependent, re-supplied by the beacon) even though the
    /// UDP leg still receives the full list.
    #[tokio::test(start_paused = true)]
    async fn rendezvous_race_remembers_only_public_hints() {
        let public: SocketAddr = "203.0.113.7:51820".parse().unwrap();
        assert_eq!(
            hints_after_race(false).await,
            vec![public],
            "only the public hint reaches the peer book"
        );
    }

    /// The warm-rejoin/redial race keeps local hints in the book: `upgrade_on_schedule` sources the
    /// UDP endpoint only from `udp_dial_hints`, so a same-host loopback/LAN row needs it to climb
    /// TCP→UDP.
    #[tokio::test(start_paused = true)]
    async fn warm_rejoin_race_remembers_local_hints_for_the_upgrade() {
        let public: SocketAddr = "203.0.113.7:51820".parse().unwrap();
        let private: SocketAddr = "10.0.0.5:51820".parse().unwrap();
        let loopback: SocketAddr = "127.0.0.1:51820".parse().unwrap();
        assert_eq!(
            hints_after_race(true).await,
            vec![public, private, loopback],
            "warm rejoin keeps every hint, local ones included"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn udp_completion_wins_when_the_auto_head_start_is_also_ready() {
        let tasks = Arc::new(DialTasks::new(Handle::current()));
        let start = Instant::now();
        let (udp_ready, ready) = oneshot::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let tcp_calls = Arc::clone(&calls);
        let mut race = Box::pin(dial_direct_race(
            &tasks,
            Some(async move {
                sleep_until(start + AUTO_TCP_HEAD_START).await;
                udp_ready.send(()).unwrap();
                Ok(())
            }),
            Some(async move {
                tcp_calls.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            }),
            Some(start + Duration::from_secs(8)),
        ));
        // Hold the coordinator after arming its timer until both the timer and the UDP
        // completion are ready on the same poll.
        assert!(matches!(
            race.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        ready.await.unwrap();
        assert_eq!(Instant::now(), start + AUTO_TCP_HEAD_START);
        let result = race.await;
        assert!(matches!(result.udp, Some(Ok(()))));
        assert_eq!(tasks.tracker.len(), 0, "the TCP leg was never spawned");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_udp_failure_admits_tcp_before_the_head_start_expires() {
        let tasks = Arc::new(DialTasks::new(Handle::current()));
        let start = Instant::now();
        let failure = start + Duration::from_millis(100);
        let (tcp_started, started) = oneshot::channel();
        let result = dial_direct_race(
            &tasks,
            Some(async move {
                sleep_until(failure).await;
                Err(MeshRuntimeError::Dial(
                    "UDP refused the connection".to_string(),
                ))
            }),
            Some(async move {
                tcp_started.send(Instant::now()).unwrap();
                Ok(true)
            }),
            Some(start + Duration::from_secs(8)),
        )
        .await;
        assert_eq!(started.await.unwrap(), failure);
        assert!(matches!(result.udp, Some(Err(_))));
        assert!(matches!(result.tcp, Some(Ok(true))));
    }

    #[tokio::test(start_paused = true)]
    async fn a_spent_budget_admits_neither_direct_leg() {
        let tasks = Arc::new(DialTasks::new(Handle::current()));
        let result = dial_direct_race(
            &tasks,
            Some(async { panic!("the expired budget admitted UDP") }),
            Some(async { panic!("the expired budget admitted TCP") }),
            Some(Instant::now()),
        )
        .await;
        assert!(matches!(result.udp, Some(Err(_))));
        assert!(matches!(result.tcp, Some(Err(_))));
        assert_eq!(tasks.tracker.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn caller_deadline_detaches_udp_and_never_admits_tcp_after_expiry() {
        let tasks = Arc::new(DialTasks::new(Handle::current()));
        let deadline = Instant::now() + Duration::from_millis(200);
        let (release, gate) = oneshot::channel();
        let (completed, completion) = oneshot::channel();
        let result = dial_direct_race(
            &tasks,
            Some(async {
                gate.await.unwrap();
                completed.send(()).unwrap();
                Ok(())
            }),
            Some(async { panic!("TCP was admitted after the caller deadline") }),
            Some(deadline),
        )
        .await;
        assert_eq!(Instant::now(), deadline);
        assert!(matches!(result.udp, Some(Err(_))));
        assert!(matches!(result.tcp, Some(Err(_))));
        assert_eq!(tasks.tracker.len(), 1, "UDP is detached and still tracked");
        release.send(()).unwrap();
        completion.await.unwrap();
        assert_eq!(tasks.tracker.len(), 0);
    }
}
