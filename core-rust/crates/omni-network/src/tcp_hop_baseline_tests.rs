//! Baseline for one mesh hop carried over TCP: control RTT, media one-way delay and
//! pauses, and bulk throughput on a line with delay and a byte rate.
//!
//! This is step 0 of `docs/decisions/tcp-neighbor-without-quic.md`: numbers to compare
//! later work against, not a pass/fail test.
//!
//! Run it with:
//! `cargo test -p omni-network tcp_hop_baseline -- --ignored --nocapture`
//!
//! UDP paths go through `omni_net_primitives::impaired_udp::ImpairedUdpForwarder` (delay, rate, loss); TCP paths through
//! `ImpairedTcpForwarder` (delay, rate). A TCP forwarder pumps bytes, so it cannot drop
//! them: `lossy` is only run for the UDP path — loss on a TCP hop needs a real line.
//!
//! Kernel-level effects of a real long path (ISB / the socket buffer being mostly bytes in
//! flight, and TCP's own congestion control) are NOT visible here: the forwarder terminates TCP
//! on loopback, so the kernel sees no bytes in flight. Those are measured live, not on this stand.
use super::*;

use crate::TcpHopInterface;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use omni_net_primitives::impaired_udp::{ImpairedUdpForwarder, LossModel, PathImpairment};
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const RUN: Duration = Duration::from_secs(10);
const TCP_CHUNK: usize = 16 * 1024;
const BULK_CHUNK: usize = 64 * 1024;
const MIN_QUEUE_BYTES: usize = 256 * 1024;

/// How many bytes a direction may hold: the line's capacity over the delay plus 100 ms of
/// slack, never below `MIN_QUEUE_BYTES`.
fn queue_capacity(delay: Duration, rate: usize) -> usize {
    let budget = if rate == 0 {
        0
    } else {
        (rate as f64 * (delay.as_secs_f64() + 0.1)) as usize
    };
    budget.max(MIN_QUEUE_BYTES)
}

/// The shared UDP forwarder applies the delay after the rate cap, so its queue counts only the
/// bottleneck backlog, not the bytes in flight over the delay. The old UDP forwarder sized its
/// delay queue at `rate * (delay + 0.1)`; the equivalent bottleneck queue is that minus the BDP,
/// i.e. the 100 ms backlog, never below the old minimum.
fn udp_queue_limit(rate: usize) -> u64 {
    ((rate as f64 * 0.1) as usize).max(MIN_QUEUE_BYTES) as u64
}

/// The old UDP token bucket started full at `max(rate * 0.1, 64 KiB)`; the shared forwarder's rate
/// cap starts empty, so give it the same initial burst. Unlimited (rate 0) keeps no burst.
fn udp_rate_burst(rate: usize) -> u64 {
    if rate == 0 {
        0
    } else {
        ((rate as f64 * 0.1) as usize).max(64 * 1024) as u64
    }
}

async fn sleep_until(deadline: Instant) {
    let now = Instant::now();
    if deadline > now {
        tokio::time::sleep(deadline - now).await;
    }
}

/// One queued packet/chunk, stamped with its earliest release time. The permit is dropped
/// when the item leaves the queue, returning its bytes to the bounded room.
struct Queued {
    release: Instant,
    data: Vec<u8>,
    room: OwnedSemaphorePermit,
}

/// Bounded, delay-ordered queue of a TCP forwarder direction. Writers block for room (TCP
/// backpressure).
struct DelayQueue {
    items: Mutex<VecDeque<Queued>>,
    not_empty: Notify,
    room: Arc<Semaphore>,
    closed: AtomicBool,
}

impl DelayQueue {
    fn new(capacity: usize) -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            not_empty: Notify::new(),
            room: Arc::new(Semaphore::new(capacity)),
            closed: AtomicBool::new(false),
        }
    }

    async fn push_wait(&self, release: Instant, data: Vec<u8>) {
        let n = data.len() as u32;
        let permit = self
            .room
            .clone()
            .acquire_many_owned(n)
            .await
            .expect("forwarder queue stays open");
        let mut items = self.items.lock().await;
        items.push_back(Queued { release, data, room: permit });
        drop(items);
        self.not_empty.notify_one();
    }

    async fn pop(&self) -> Option<(Instant, Vec<u8>)> {
        loop {
            {
                let mut items = self.items.lock().await;
                if let Some(item) = items.pop_front() {
                    let Queued { release, data, room } = item;
                    drop(room); // room is freed when the item leaves the queue
                    return Some((release, data));
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            self.not_empty.notified().await;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.not_empty.notify_one();
    }
}

/// Token bucket over bytes; rate 0 means unlimited.
struct TokenBucket {
    rate: f64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(rate_bytes_per_sec: usize) -> Self {
        let rate = rate_bytes_per_sec as f64;
        let capacity = if rate > 0.0 { (rate * 0.1).max(64.0 * 1024.0) } else { 0.0 };
        Self { rate, capacity, tokens: capacity, last: Instant::now() }
    }

    async fn acquire(&mut self, bytes: usize) {
        if self.rate == 0.0 {
            return;
        }
        loop {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
            self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
            self.last = now;
            let need = bytes as f64;
            if self.tokens >= need {
                self.tokens -= need;
                return;
            }
            let wait = (need - self.tokens) / self.rate;
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }
}

/// Pumps a TCP connection to the TCP listener. Each direction is read, stamped with the one-way
/// delay, rate-limited and then written on; the bounded queue gives backpressure.
struct ImpairedTcpForwarder {
    addr: SocketAddr,
    accept: JoinHandle<()>,
    flows: Arc<StdMutex<Vec<JoinHandle<()>>>>,
}

impl Drop for ImpairedTcpForwarder {
    fn drop(&mut self) {
        self.accept.abort();
        if let Ok(mut flows) = self.flows.lock() {
            for flow in flows.drain(..) {
                flow.abort();
            }
        }
    }
}

async fn start_tcp_forwarder(target: SocketAddr, delay: Duration, rate: usize) -> ImpairedTcpForwarder {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("tcp forwarder binds");
    let addr = listener.local_addr().expect("tcp forwarder address");
    let flows: Arc<StdMutex<Vec<JoinHandle<()>>>> = Arc::new(StdMutex::new(Vec::new()));
    let spawned = Arc::clone(&flows);
    let accept = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else { break };
            let Ok(upstream) = TcpStream::connect(target).await else { continue };
            let (client_rx, client_tx) = client.into_split();
            let (target_rx, target_tx) = upstream.into_split();
            let capacity = queue_capacity(delay, rate);
            let mut handles = spawn_tcp_flow(client_rx, target_tx, delay, rate, capacity);
            handles.extend(spawn_tcp_flow(target_rx, client_tx, delay, rate, capacity));
            if let Ok(mut flows) = spawned.lock() {
                flows.extend(handles);
            }
        }
    });
    ImpairedTcpForwarder { addr, accept, flows }
}

fn spawn_tcp_flow<R, W>(
    mut reader: R,
    mut writer: W,
    delay: Duration,
    rate: usize,
    capacity: usize,
) -> Vec<JoinHandle<()>>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let queue = Arc::new(DelayQueue::new(capacity));
    let reader_queue = Arc::clone(&queue);
    let reading = tokio::spawn(async move {
        let mut buf = vec![0u8; TCP_CHUNK];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => reader_queue.push_wait(Instant::now() + delay, buf[..n].to_vec()).await,
            }
        }
        reader_queue.close();
    });
    let writing = tokio::spawn(async move {
        let mut bucket = TokenBucket::new(rate);
        while let Some((release, data)) = queue.pop().await {
            sleep_until(release).await;
            bucket.acquire(data.len()).await;
            if writer.write_all(&data).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    vec![reading, writing]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HopPath {
    Udp,
    TcpFresh,
    TcpMoved,
}

impl HopPath {
    fn name(self) -> &'static str {
        match self {
            HopPath::Udp => "udp",
            HopPath::TcpFresh => "tcp-fresh",
            HopPath::TcpMoved => "tcp-moved",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cond {
    Clean,
    Line,
    Lossy,
}

impl Cond {
    fn name(self) -> &'static str {
        match self {
            Cond::Clean => "clean",
            Cond::Line => "line",
            Cond::Lossy => "lossy",
        }
    }

    /// One-way delay, rate (bytes/s, 0 = unlimited), UDP loss probability.
    fn impairment(self) -> (Duration, usize, f64) {
        match self {
            Cond::Clean => (Duration::ZERO, 0, 0.0),
            Cond::Line => (Duration::from_millis(20), 5_000_000, 0.0),
            Cond::Lossy => (Duration::from_millis(20), 5_000_000, 0.005),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Idle,
    File,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Workload::Idle => "idle",
            Workload::File => "file",
        }
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Everything one run owns; dropping it shuts the nodes down and aborts the forwarders.
struct Env {
    alice: Arc<Network>,
    bob: Arc<Network>,
    tcp_listener: AbortOnDrop,
    tcp_listener_addr: SocketAddr,
    udp: Option<ImpairedUdpForwarder>,
    tcp: Option<ImpairedTcpForwarder>,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.alice.shutdown();
        self.bob.shutdown();
        self.tcp_listener.0.abort();
        drop(self.udp.take());
        drop(self.tcp.take());
    }
}

type Setup = (Env, Arc<Link>, Arc<Link>, Option<BulkStream>, Option<BulkStream>);

async fn setup(path: HopPath, cond: Cond, load: Workload, ack_timeout: Option<Duration>) -> Result<Setup, String> {
    let (delay, rate, loss) = cond.impairment();
    let alice_key = fresh_signing();
    let bob_key = fresh_signing();
    let alice_pub = alice_key.verifying_key();
    let bob_pub = bob_key.verifying_key();
    let bind = |key: &SigningKey| {
        if let Some(timeout) = ack_timeout {
            QuicOverUdpInterface::bind_with_ack_liveness_timeout("127.0.0.1:0".parse().unwrap(), key, timeout)
                .expect("bind QUIC with test liveness period")
        } else {
            bind_quic(key)
        }
    };
    let alice_quic = bind(&alice_key);
    let bob_quic = bind(&bob_key);
    let bob_udp = bob_quic.local_addr().map_err(|e| e.to_string())?;

    // Bob's TCP listener: a native TLS hop (the "TCP-вход"), not a QUIC-over-TCP tunnel.
    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| e.to_string())?;
    let tcp_listener = listener.local_addr().map_err(|e| e.to_string())?;
    let bob_tcp = TcpHopInterface::new(&bob_key, format!("baseline-bob-{tcp_listener}"))
        .map_err(|e| e.to_string())?;
    if cond != Cond::Clean {
        // Stand artifact: the forwarder terminates TCP on loopback, so the kernel sees no bytes in
        // flight and its 1 MiB loopback floor would be pure UNSENT queue ahead of media (200 ms at
        // 5 MB/s). A real long path's ISB is mostly in flight; emulate that with a small unsent
        // queue for the line conditions only.
        bob_tcp.set_test_send_buffer(64 * 1024);
    }
    let bob_tcp_serve = Arc::clone(&bob_tcp);
    let tcp_listener_task = tokio::spawn(async move {
        let _ = bob_tcp_serve.serve(listener).await;
    });
    let alice_tcp =
        TcpHopInterface::new(&alice_key, "baseline-alice").map_err(|e| e.to_string())?;
    if cond != Cond::Clean {
        alice_tcp.set_test_send_buffer(64 * 1024);
    }

    let mut udp_forwarder = if path == HopPath::TcpFresh {
        None
    } else {
        let line = PathImpairment {
            delay,
            loss: if loss > 0.0 { LossModel::Random(loss) } else { LossModel::None },
            rate_bytes_per_sec: rate as u64,
            queue_limit_bytes: udp_queue_limit(rate),
            rate_burst_bytes: udp_rate_burst(rate),
            ..PathImpairment::CLEAN
        };
        Some(
            ImpairedUdpForwarder::start(bob_udp, line, line, 0x9E37_79B9_7F4A_7C15)
                .map_err(|e| e.to_string())?,
        )
    };
    let tcp_forwarder = if path == HopPath::Udp {
        None
    } else {
        Some(start_tcp_forwarder(tcp_listener, delay, rate).await)
    };
    let udp_addr = udp_forwarder.as_ref().map(ImpairedUdpForwarder::addr);
    let tcp_addr = tcp_forwarder.as_ref().map(|f| f.addr);
    let seed_addr = match path {
        HopPath::TcpFresh => tcp_addr.expect("tcp forwarder for tcp-fresh"),
        HopPath::Udp | HopPath::TcpMoved => udp_addr.expect("udp forwarder for udp paths"),
    };

    let alice = Arc::new(Network::new(
        alice_key,
        vec![
            alice_quic as Arc<dyn Interface>,
            alice_tcp as Arc<dyn Interface>,
        ],
    ));
    let bob = Arc::new(Network::new(
        bob_key,
        vec![bob_quic as Arc<dyn Interface>, bob_tcp as Arc<dyn Interface>],
    ));
    seed_peer(&alice, bob_pub, vec![seed_addr]);
    seed_peer(&bob, alice_pub, Vec::new());
    alice.start();
    bob.start();

    let alice_link = match path {
        HopPath::TcpFresh => {
            let tcp_listener = tcp_addr.expect("tcp forwarder for tcp-fresh");
            timeout(Duration::from_secs(15), alice.dial_over_tcp_listener(bob.local_address(), tcp_listener))
                .await
                .map_err(|_| "dial_over_tcp_listener timed out".to_string())?
                .map_err(|e| e.to_string())?
        }
        HopPath::Udp | HopPath::TcpMoved => {
            timeout(Duration::from_secs(15), alice.dial(bob.local_address()))
                .await
                .map_err(|_| "dial timed out".to_string())?
                .map_err(|e| e.to_string())?
        }
    };

    if path == HopPath::TcpMoved {
        let tcp_listener = tcp_addr.expect("tcp forwarder for tcp-moved");
        let moved = timeout(
            Duration::from_secs(15),
            alice.route_peer_over_tcp(&bob.local_address(), tcp_listener),
        )
        .await
        .map_err(|_| "route_peer_over_tcp timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if !moved {
            return Err("route_peer_over_tcp reported no movable path".to_string());
        }
        // The move stands in for UDP dying on the line: the link keeps going over the TCP hop.
        drop(udp_forwarder.take());
    }

    let bob_link = timeout(Duration::from_secs(15), bob.accept())
        .await
        .map_err(|_| "bob.accept timed out".to_string())?
        .ok_or_else(|| "bob.accept returned None".to_string())?;

    warm(&alice_link, &bob_link).await?;

    let (alice_bulk, bob_bulk) = if load == Workload::File {
        let (opened, accepted) = tokio::join!(
            timeout(Duration::from_secs(10), alice_link.open_bulk_stream()),
            timeout(Duration::from_secs(10), bob.recv_bulk_stream()),
        );
        let alice_bulk = opened
            .map_err(|_| "open_bulk_stream timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let (_peer, bob_bulk) = accepted
            .map_err(|_| "recv_bulk_stream timed out".to_string())?
            .map_err(|e| e.to_string())?;
        (Some(alice_bulk), Some(bob_bulk))
    } else {
        (None, None)
    };

    let env = Env {
        alice: Arc::clone(&alice),
        bob: Arc::clone(&bob),
        tcp_listener: AbortOnDrop(tcp_listener_task),
        tcp_listener_addr: tcp_listener,
        udp: udp_forwarder,
        tcp: tcp_forwarder,
    };
    Ok((env, Arc::new(alice_link), Arc::new(bob_link), alice_bulk, bob_bulk))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_fails_over_when_its_outbound_hop_is_blackholed() {
    let (env, _viewer, sender, _, _) = setup(HopPath::Udp, Cond::Clean, Workload::Idle, Some(Duration::from_millis(1200)))
        .await.expect("two nodes linked over loopback QUIC");
    let peer = env.bob.local_address();
    env.alice.remember_tcp_listener(peer, env.tcp_listener_addr);
    let udp = env.udp.as_ref().expect("UDP forwarder");
    let delivered_before_cut = udp.down_counters().delivered;
    let started = Instant::now();
    udp.set_impairment(PathImpairment {
        loss: LossModel::Random(1.0),
        ..PathImpairment::CLEAN
    }, PathImpairment::CLEAN);

    // Inbound UDP keeps arriving while all viewer-to-sender packets disappear, including ACKs.
    let sender_media = Arc::clone(&sender);
    let inbound = AbortOnDrop(tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tick.tick().await;
            if sender_media.send_datagram(b"inbound media").await.is_err() {
                break;
            }
        }
    }));
    let recovered = timeout(Duration::from_secs(6), env.alice.accept()).await;
    let elapsed = started.elapsed().as_millis();
    let downstream = udp.down_counters().delivered - delivered_before_cut;
    println!("one-way UDP cut: inbound packets={downstream} TCP recovery={elapsed}ms accepted={}", matches!(recovered, Ok(Some(_))));
    drop(inbound);
    assert!(downstream > 5, "inbound traffic exercised the one-way cut");
    let recovered = recovered.expect("TCP fallback within six seconds").expect("fallback link");
    assert_eq!(recovered.destination(), peer);
    assert!(env.alice.peer_on_tcp_listener(&peer));
    let remote = timeout(Duration::from_secs(5), env.bob.accept()).await
        .expect("sender sees the TCP link").expect("sender's TCP link");
    assert_eq!(remote.destination(), env.alice.local_address());
    recovered.send(b"over TCP").await.expect("send after failover");
    assert_eq!(timeout(Duration::from_secs(5), sender.recv()).await.expect("receive after failover").expect("TCP frame"), b"over TCP");
    udp.set_impairment(PathImpairment::CLEAN, PathImpairment::CLEAN);
    assert!(env.alice.udp_upgrade_not_before(&peer).is_some(), "timeout starts the cooldown");
    assert!(!env.alice.upgrade_peer_to_udp(peer, udp.addr()).await, "an eager upgrade leaves TCP in place");
    assert!(env.alice.peer_on_tcp_listener(&peer));
}

async fn warm(alice_link: &Link, bob_link: &Link) -> Result<(), String> {
    for _ in 0..50 {
        let sent = alice_link.send(b"warm").await.is_ok();
        let echoed = sent
            && matches!(
                timeout(Duration::from_millis(120), bob_link.recv()).await,
                Ok(Ok(frame)) if frame == b"warm"
            );
        if echoed {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err("warm frame did not cross the link".to_string())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx]
}

async fn measure(
    alice_link: Arc<Link>,
    bob_link: Arc<Link>,
    alice_bulk: Option<BulkStream>,
    bob_bulk: Option<BulkStream>,
    load: Workload,
) -> Result<String, String> {
    let start = Instant::now();
    let file_streams = match load {
        Workload::File => Some((
            alice_bulk.ok_or_else(|| "file load without an Alice bulk stream".to_string())?,
            bob_bulk.ok_or_else(|| "file load without a Bob bulk stream".to_string())?,
        )),
        Workload::Idle => None,
    };

    let sent_at: Arc<StdMutex<HashMap<u64, Instant>>> = Arc::new(StdMutex::new(HashMap::new()));

    // Bob echoes every reliable control frame.
    let echo_link = Arc::clone(&bob_link);
    let echo = tokio::spawn(async move {
        while let Ok(frame) = echo_link.recv().await {
            let _ = echo_link.send(&frame).await;
        }
    });

    // Control: 8-byte sequence number every 50 ms.
    let control_link = Arc::clone(&alice_link);
    let control_sent = Arc::clone(&sent_at);
    let control_tx = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut seq = 0u64;
        loop {
            if start.elapsed() >= RUN {
                break;
            }
            ticker.tick().await;
            if start.elapsed() >= RUN {
                break;
            }
            control_sent.lock().unwrap().insert(seq, Instant::now());
            if control_link.send(&seq.to_be_bytes()).await.is_err() {
                break;
            }
            seq += 1;
        }
    });

    let control_link = Arc::clone(&alice_link);
    let control_sent = Arc::clone(&sent_at);
    let control_rx = tokio::spawn(async move {
        let mut rtt_ms = Vec::new();
        while let Some(remaining) = RUN.checked_sub(start.elapsed()) {
            match timeout(remaining, control_link.recv()).await {
                Ok(Ok(frame)) if frame.len() == 8 => {
                    let seq = u64::from_be_bytes(frame.as_slice().try_into().unwrap());
                    if let Some(sent) = control_sent.lock().unwrap().remove(&seq) {
                        rtt_ms.push(sent.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        rtt_ms
    });

    // Media: 1200-byte datagram every 20 ms; seq + send time (ns since `start`) in the
    // first 16 bytes.
    let media_link = Arc::clone(&alice_link);
    let media_tx = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(20));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut seq = 0u64;
        let mut sent = 0u64;
        let mut worst_tick = Duration::ZERO;
        loop {
            if start.elapsed() >= RUN {
                break;
            }
            let waited = Instant::now();
            ticker.tick().await;
            worst_tick = worst_tick.max(waited.elapsed());
            if start.elapsed() >= RUN {
                break;
            }
            let mut payload = vec![0u8; 1200];
            let sent_ns = start.elapsed().as_nanos() as u64;
            payload[..8].copy_from_slice(&seq.to_be_bytes());
            payload[8..16].copy_from_slice(&sent_ns.to_be_bytes());
            if media_link.send_datagram(&payload).await.is_ok() {
                sent += 1;
            }
            seq += 1;
        }
        (sent, worst_tick)
    });

    let media_link = Arc::clone(&bob_link);
    let media_rx = tokio::spawn(async move {
        let mut owd_ms = Vec::new();
        let mut arrivals = Vec::new();
        while let Some(remaining) = RUN.checked_sub(start.elapsed()) {
            match timeout(remaining, media_link.recv_datagram()).await {
                Ok(Ok(data)) if data.len() >= 16 => {
                    let sent_ns = u64::from_be_bytes(data[8..16].try_into().unwrap());
                    let recv_ns = start.elapsed().as_nanos() as u64;
                    owd_ms.push(recv_ns.saturating_sub(sent_ns) as f64 / 1e6);
                    arrivals.push(recv_ns);
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        (owd_ms, arrivals)
    });

    // File: one bulk stream, 64 KiB chunks until the run ends.
    let (file_tx, file_rx) = match file_streams {
        Some((alice_bulk, bob_bulk)) => {
            // Only the used half of each BulkStream is held: directions are independent, so the
            // unused reader/writer being dropped must not disturb the transfer.
            let mut out = alice_bulk;
            let tx = tokio::spawn(async move {
                let chunk = vec![0x5Au8; BULK_CHUNK];
                while let Some(remaining) = RUN.checked_sub(start.elapsed()) {
                    if !matches!(timeout(remaining, out.send.write_all(&chunk)).await, Ok(Ok(()))) {
                        break;
                    }
                }
                let _ = timeout(Duration::from_secs(1), out.send.shutdown()).await;
            });
            let mut incoming = bob_bulk;
            let rx = tokio::spawn(async move {
                let mut buf = vec![0u8; BULK_CHUNK];
                let mut total = 0u64;
                while let Some(remaining) = RUN.checked_sub(start.elapsed()) {
                    match timeout(remaining, incoming.recv.read(&mut buf)).await {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => total += n as u64,
                        _ => break,
                    }
                }
                total
            });
            (Some(tx), Some(rx))
        }
        None => (None, None),
    };

    let rtt_ms = control_rx.await.map_err(|e| e.to_string())?;
    let (media_sent, worst_tick) = media_tx.await.map_err(|e| e.to_string())?;
    let (owd_ms, mut arrivals) = media_rx.await.map_err(|e| e.to_string())?;
    let file_bytes = match file_rx {
        Some(rx) => Some(rx.await.map_err(|e| e.to_string())?),
        None => None,
    };
    let _ = control_tx.await;
    if let Some(tx) = file_tx {
        let _ = tx.await;
    }
    echo.abort();

    let mut rtt_sorted = rtt_ms;
    rtt_sorted.sort_by(f64::total_cmp);
    let rtt_p50 = percentile(&rtt_sorted, 0.5);
    let rtt_p95 = percentile(&rtt_sorted, 0.95);
    let rtt_max = rtt_sorted.last().copied().unwrap_or(0.0);

    let mut owd_sorted = owd_ms;
    owd_sorted.sort_by(f64::total_cmp);
    let owd_p50 = percentile(&owd_sorted, 0.5);
    let owd_p95 = percentile(&owd_sorted, 0.95);

    arrivals.sort_unstable();
    let mut pauses = 0usize;
    let mut longest_ms = 0.0_f64;
    for pair in arrivals.windows(2) {
        let gap_ms = (pair[1] - pair[0]) as f64 / 1e6;
        if gap_ms > 100.0 {
            pauses += 1;
        }
        if gap_ms > longest_ms {
            longest_ms = gap_ms;
        }
    }

    let file = match file_bytes {
        Some(bytes) => format!("file={:.2} MB/s | ", bytes as f64 / RUN.as_secs_f64() / 1e6),
        None => String::new(),
    };
    // The 20 ms media tick waits at most one Windows timer step longer; a tick that waited far
    // longer means this process's timers stalled (the forwarders run on them too), so the run
    // measured the stand, not the hop.
    let stand = if worst_tick > Duration::from_millis(200) {
        format!(" | STAND STALLED: a 20 ms tick took {} ms, discard this run", worst_tick.as_millis())
    } else {
        String::new()
    };
    Ok(format!(
        "{file}control n={} p50={:.1} p95={:.1} max={:.1} ms | media sent={media_sent} recv={} owd p50={:.1} p95={:.1} ms pauses={pauses} longest={longest_ms:.0} ms{stand}",
        rtt_sorted.len(),
        rtt_p50,
        rtt_p95,
        rtt_max,
        owd_sorted.len(),
        owd_p50,
        owd_p95,
    ))
}

/// Baseline for a mesh hop carried over TCP (step 0 of
/// `docs/decisions/tcp-neighbor-without-quic.md`).
///
/// For each path — `udp` (Alice dials through a UDP forwarder), `tcp-fresh` (first contact over
/// Bob's `TcpHopInterface` listener through a TCP forwarder) and `tcp-moved` (a UDP link with a
/// `Tcp` hop added by `route_peer_over_tcp`; the UDP forwarder is then dropped — a change of HOP,
/// not a migration of one QUIC connection) — and each condition — `clean`, `line` (20 ms one-way,
/// 40 Mbit/s) and, UDP only, `lossy` (0.5 %) — it runs 10 s of control RTT, media one-way delay
/// and bulk file throughput. It only prints numbers.
///
/// Run with:
/// `cargo test -p omni-network tcp_hop_baseline -- --ignored --nocapture`
///
/// The TCP forwarder adds delay and rate but cannot drop bytes, so a TCP hop cannot be made
/// lossy here; real loss needs a real line. On Windows a 20 ms timer sleeps to the next
/// system tick, so the line's real one-way delay is what the idle media `owd p50` shows
/// (about 32 ms), not 20 ms; the paths are compared on the same line, so that is fine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measurement, prints numbers"]
async fn tcp_hop_baseline_over_impaired_forwarders() {
    let mut tcp_loss_note = false;
    for path in [HopPath::Udp, HopPath::TcpFresh, HopPath::TcpMoved] {
        for cond in [Cond::Clean, Cond::Line, Cond::Lossy] {
            if path != HopPath::Udp && cond == Cond::Lossy {
                if !tcp_loss_note {
                    eprintln!(
                        "note: a TCP forwarder adds delay and rate but cannot lose bytes; tcp paths run clean and line only (loss on a TCP hop needs a real line)"
                    );
                    tcp_loss_note = true;
                }
                continue;
            }
            for load in [Workload::Idle, Workload::File] {
                let label = format!("path={} cond={} load={}", path.name(), cond.name(), load.name());
                match timeout(Duration::from_secs(15), setup(path, cond, load, None)).await {
                    Err(_) => eprintln!("baseline {label}: SETUP FAILED timed out after 15s"),
                    Ok(Err(reason)) => eprintln!("baseline {label}: SETUP FAILED {reason}"),
                    Ok(Ok((env, alice_link, bob_link, alice_bulk, bob_bulk))) => {
                        let measured = measure(alice_link, bob_link, alice_bulk, bob_bulk, load).await;
                        // A TCP run that ended back on UDP measured the wrong hop.
                        let on_door = env.alice.peer_on_tcp_listener(&env.bob.local_address());
                        match measured {
                            Ok(stats) => eprintln!("baseline {label}: {stats} | on_door={on_door}"),
                            Err(reason) => eprintln!("baseline {label}: RUN FAILED {reason}"),
                        }
                        drop(env);
                    }
                }
            }
        }
    }
}
