//! A QUIC connection whose client reaches us through a NAT (a VPN exit) that sends the client's
//! packets out of TWO public ports, while only one of them carries our replies back.
//!
//! Seen live (2026-12-03): a viewer behind a VPN tunnel; the sharer's QUIC connection switched its
//! remote address between two ports of the VPN exit every few seconds, PATH_CHALLENGEs sent to one
//! of them almost never reached the viewer, and the video stalled on every switch. quinn moved the
//! active path to a new address on the first non-probing packet from it, BEFORE that address had
//! answered a PATH_CHALLENGE, so everything we sent went into the dead port until validation timed
//! out — and the next packet from that port moved it there again.
//!
//! quinn-proto is patched (`core-rust/vendor/quinn-proto`, `OMNI PATCH (failed paths)`): while the
//! current path has not stalled (a packet we sent on it has waited two probe timeouts with nothing
//! acknowledged meanwhile), an address whose validation failed does not migrate the connection
//! again until a backoff ends (1 s, doubling, at most 15 s). Once the current path stalls, the hold
//! ends at once. Each try still costs the datagrams sent while the connection is on the dead port.
//! The exact timing is tested in simulated time next to the patch
//! (`vendor/quinn-proto/src/tests/failed_paths.rs`).
//!
//! The stand: `TwoExitNat` sits between the client and the server. The client talks to its front
//! socket; client→server packets leave through exit A or exit B (by `Exits`), and server→client
//! packets come back only through an exit whose return is open (by `Returns`).
//!
//! These tests run the product transport (`QuicOverUdpInterface`) on both ends, on loopback.

use super::*;

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex as StdMutex;
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

/// How long the measured part of a test runs.
const RUN: Duration = Duration::from_secs(10);
/// Server→client datagrams per second (a video-like stream) and their size.
const DOWN_RATE: u32 = 200;
const DOWN_BYTES: usize = 1000;
/// Client→server datagrams per second (receiver feedback). ACKs ride upstream too.
const UP_RATE: u32 = 25;
/// While flapping, how long the NAT keeps using one exit before it switches to the other.
/// Several switches a second, as in the live trace.
const FLAP_DWELL: Duration = Duration::from_millis(150);

/// One-way delay of the NAT, each direction: a round trip near the live one (~65 ms), so the
/// timers quinn derives from it (path validation is 3 PTO) are near the live ones too.
const NAT_DELAY: Duration = Duration::from_millis(30);

/// What leaves one socket of the NAT, `NAT_DELAY` later and in the order it came. (A sleep per
/// packet would let packets of the same millisecond overtake each other, and a 1-RTT packet that
/// overtakes the handshake is lost.)
struct DelayLine(tokio::sync::mpsc::UnboundedSender<(Instant, Vec<u8>, SocketAddr)>);

impl DelayLine {
    fn new(socket: Arc<UdpSocket>, tasks: &mut Vec<JoinHandle<()>>) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>, SocketAddr)>();
        tasks.push(tokio::spawn(async move {
            while let Some((release, data, dest)) = rx.recv().await {
                tokio::time::sleep_until(tokio::time::Instant::from_std(release)).await;
                // A failed send is a lost packet, which is what a UDP line may do with it.
                let _ = socket.send_to(&data, dest).await;
            }
        }));
        Self(tx)
    }

    fn send(&self, data: &[u8], dest: SocketAddr) {
        // Fails only once the NAT is dropped and its tasks are gone.
        let _ = self
            .0
            .send((Instant::now() + NAT_DELAY, data.to_vec(), dest));
    }
}

/// Which exit carries client→server packets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Exits {
    /// Always exit A.
    OnlyA = 0,
    /// Exit A and exit B in turn, `FLAP_DWELL` each.
    Flapping = 1,
    /// Always exit B (the NAT gave the client a new mapping for good).
    OnlyB = 2,
}

/// Which exits carry server→client packets back to the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Returns {
    Both = 0,
    /// Exit B's return is dead: what the server sends to it is dropped.
    OnlyA = 1,
    /// Exit A's mapping is gone: what the server sends to it is dropped.
    OnlyB = 2,
}

struct TwoExitNat {
    front: SocketAddr,
    exit_a: SocketAddr,
    exit_b: SocketAddr,
    exits: Arc<AtomicU8>,
    returns: Arc<AtomicU8>,
    /// Client→server packets that left through exit A and exit B.
    up_via: Arc<[AtomicUsize; 2]>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for TwoExitNat {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl TwoExitNat {
    async fn start(server: SocketAddr) -> Self {
        let front = Arc::new(UdpSocket::bind(loopback(0)).await.expect("front binds"));
        let exit_a = Arc::new(UdpSocket::bind(loopback(0)).await.expect("exit A binds"));
        let exit_b = Arc::new(UdpSocket::bind(loopback(0)).await.expect("exit B binds"));
        let exits = Arc::new(AtomicU8::new(Exits::OnlyA as u8));
        let returns = Arc::new(AtomicU8::new(Returns::Both as u8));
        let client: Arc<StdMutex<Option<SocketAddr>>> = Arc::new(StdMutex::new(None));
        let up_via = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let started = Instant::now();

        let mut tasks = Vec::new();
        let to_client = Arc::new(DelayLine::new(Arc::clone(&front), &mut tasks));
        let via_a = DelayLine::new(Arc::clone(&exit_a), &mut tasks);
        let via_b = DelayLine::new(Arc::clone(&exit_b), &mut tasks);
        {
            let front = Arc::clone(&front);
            let (exits, client, up_via) =
                (Arc::clone(&exits), Arc::clone(&client), Arc::clone(&up_via));
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                while let Ok((n, src)) = front.recv_from(&mut buf).await {
                    *client.lock().unwrap() = Some(src);
                    let use_b = match exits.load(Ordering::Relaxed) {
                        x if x == Exits::OnlyA as u8 => false,
                        x if x == Exits::OnlyB as u8 => true,
                        _ => (started.elapsed().as_millis() / FLAP_DWELL.as_millis()) % 2 == 1,
                    };
                    up_via[usize::from(use_b)].fetch_add(1, Ordering::Relaxed);
                    if use_b { &via_b } else { &via_a }.send(&buf[..n], server);
                }
            }));
        }
        for (exit, is_b) in [(Arc::clone(&exit_a), false), (Arc::clone(&exit_b), true)] {
            let (to_client, returns, client) = (
                Arc::clone(&to_client),
                Arc::clone(&returns),
                Arc::clone(&client),
            );
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 65_535];
                while let Ok((n, _)) = exit.recv_from(&mut buf).await {
                    let open = match returns.load(Ordering::Relaxed) {
                        x if x == Returns::OnlyA as u8 => !is_b,
                        x if x == Returns::OnlyB as u8 => is_b,
                        _ => true,
                    };
                    let dest = *client.lock().unwrap();
                    if let (true, Some(dest)) = (open, dest) {
                        to_client.send(&buf[..n], dest);
                    }
                }
            }));
        }
        Self {
            front: front.local_addr().expect("front addr"),
            exit_a: exit_a.local_addr().expect("exit A addr"),
            exit_b: exit_b.local_addr().expect("exit B addr"),
            exits,
            returns,
            up_via,
            tasks,
        }
    }

    /// Client→server packets that left through exit A and exit B so far.
    fn up_via(&self) -> (usize, usize) {
        (
            self.up_via[0].load(Ordering::Relaxed),
            self.up_via[1].load(Ordering::Relaxed),
        )
    }

    fn set(&self, exits: Exits, returns: Returns) {
        self.returns.store(returns as u8, Ordering::Relaxed);
        self.exits.store(exits as u8, Ordering::Relaxed);
    }
}

/// A client and a server joined through a `TwoExitNat`, with the server's neighbour id for the
/// client learned from the first client datagram (sent while only exit A is used).
struct Stand {
    nat: TwoExitNat,
    client: Arc<QuicOverUdpInterface>,
    server: Arc<QuicOverUdpInterface>,
    server_side: NeighborId,
    client_side: NeighborId,
}

async fn stand() -> Stand {
    let server =
        QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).expect("server binds");
    let client =
        QuicOverUdpInterface::bind(loopback(0), &fresh_signing_key()).expect("client binds");
    let nat = TwoExitNat::start(server.local_addr().expect("server addr")).await;
    let client_side = client
        .dial(nat.front)
        .await
        .expect("client dials through the NAT");
    client
        .send_datagram(&client_side, b"hello")
        .await
        .expect("first datagram");
    let (server_side, first) = tokio::time::timeout(Duration::from_secs(5), server.recv_datagram())
        .await
        .expect("server hears the client within 5 s")
        .expect("server datagram channel open");
    assert_eq!(first, b"hello");
    assert_eq!(
        server.remote_addr(&server_side),
        Some(nat.exit_a),
        "the connection starts on exit A"
    );
    Stand {
        nat,
        client,
        server,
        server_side,
        client_side,
    }
}

/// What one measured run saw.
#[derive(Debug)]
struct Run {
    /// Server→client datagrams sent and received.
    down_sent: usize,
    down_received: usize,
    /// Client→server datagrams sent and received.
    up_sent: usize,
    up_received: usize,
    /// How many times the server's view of the client's address changed, sampled on a 2 ms tick
    /// (Windows timers fire about every 15 ms). A switch and back between two samples is not seen,
    /// so this is a lower bound.
    flips: usize,
    /// The server's view of the client's address at the end.
    final_remote: Option<SocketAddr>,
}

/// Run both streams for `run`, counting from `count_after` (so a test can skip a settling time).
async fn measure(stand: &Stand, run: Duration, count_after: Duration) -> Run {
    let start = Instant::now();
    let counting = move || start.elapsed() >= count_after;
    let down_received = Arc::new(AtomicUsize::new(0));
    let up_received = Arc::new(AtomicUsize::new(0));

    let receiving_down = {
        let (client, received) = (Arc::clone(&stand.client), Arc::clone(&down_received));
        tokio::spawn(async move {
            while let Ok((_, payload)) = client.recv_datagram().await {
                if payload.first() == Some(&1) {
                    received.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };
    let receiving_up = {
        let (server, received) = (Arc::clone(&stand.server), Arc::clone(&up_received));
        tokio::spawn(async move {
            while let Ok((_, payload)) = server.recv_datagram().await {
                if payload.first() == Some(&1) {
                    received.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
    };

    let mut down_tick = tokio::time::interval(Duration::from_secs(1) / DOWN_RATE);
    let mut up_tick = tokio::time::interval(Duration::from_secs(1) / UP_RATE);
    let mut sample = tokio::time::interval(Duration::from_millis(2));
    for tick in [&mut down_tick, &mut up_tick, &mut sample] {
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    }
    let (mut down_sent, mut up_sent, mut flips) = (0, 0, 0);
    let (mut down_total, mut up_total) = (0usize, 0usize);
    let mut remote = stand.server.remote_addr(&stand.server_side);
    // A datagram counts only if it was sent in the counted window: first byte 1, else 0.
    let mut down_payload = vec![0u8; DOWN_BYTES];
    let mut up_payload = vec![0u8; 64];
    let mut down_at_count = 0;
    let mut up_at_count = 0;
    let mut was_counting = false;
    while start.elapsed() < run {
        let now_counting = counting();
        if now_counting && !was_counting {
            down_at_count = down_received.load(Ordering::Relaxed);
            up_at_count = up_received.load(Ordering::Relaxed);
            down_payload[0] = 1;
            up_payload[0] = 1;
            was_counting = true;
        }
        // A timer tick can be ~15 ms late on Windows, so each tick sends what is due by now.
        tokio::select! {
            _ = down_tick.tick() => {
                let due = (start.elapsed().as_secs_f64() * f64::from(DOWN_RATE)) as usize;
                while down_total < due {
                    down_total += 1;
                    if stand.server.send_datagram(&stand.server_side, &down_payload).await.is_ok() && now_counting {
                        down_sent += 1;
                    }
                }
            }
            _ = up_tick.tick() => {
                let due = (start.elapsed().as_secs_f64() * f64::from(UP_RATE)) as usize;
                while up_total < due {
                    up_total += 1;
                    if stand.client.send_datagram(&stand.client_side, &up_payload).await.is_ok() && now_counting {
                        up_sent += 1;
                    }
                }
            }
            _ = sample.tick() => {
                let now = stand.server.remote_addr(&stand.server_side);
                if now != remote {
                    flips += 1;
                    remote = now;
                }
            }
        }
    }
    // Let the last datagrams land.
    tokio::time::sleep(Duration::from_millis(300)).await;
    receiving_down.abort();
    receiving_up.abort();
    Run {
        down_sent,
        down_received: down_received
            .load(Ordering::Relaxed)
            .saturating_sub(down_at_count),
        up_sent,
        up_received: up_received
            .load(Ordering::Relaxed)
            .saturating_sub(up_at_count),
        flips,
        final_remote: stand.server.remote_addr(&stand.server_side),
    }
}

fn ratio(received: usize, sent: usize) -> f64 {
    if sent == 0 {
        0.0
    } else {
        received as f64 / sent as f64
    }
}

/// The live failure: the client's packets come from exit A and exit B in turn, several times a
/// second, and only exit A carries our replies back. Exit A keeps delivering, so the server may try
/// exit B, but after each failed try it waits out a backoff (1, 2, 4 s ... within this run) before
/// trying it again. Unpatched quinn moved there on every dwell: 66 address changes and ~15% of the
/// stream lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_nat_port_that_never_answers_is_tried_only_after_a_backoff() {
    let stand = stand().await;
    stand.nat.set(Exits::Flapping, Returns::OnlyA);
    let before = stand.nat.up_via();
    let run = measure(&stand, RUN, Duration::ZERO).await;
    let up_via = stand.nat.up_via();
    eprintln!(
        "flapping exits, return only via A: down {}/{} ({:.3}), up {}/{} ({:.3}), flips={}, final={:?} (A={}, B={}), up via A/B {:?}",
        run.down_received,
        run.down_sent,
        ratio(run.down_received, run.down_sent),
        run.up_received,
        run.up_sent,
        ratio(run.up_received, run.up_sent),
        run.flips,
        run.final_remote,
        stand.nat.exit_a,
        stand.nat.exit_b,
        up_via,
    );
    assert!(
        up_via.0 > before.0 && up_via.1 > before.1,
        "the client's packets left through both exits: {before:?} -> {up_via:?}"
    );
    // Tries at about 0, 1, 3 and 7 s. A try lasts until the next packet from exit A arrives: at
    // most one dwell (150 ms) plus a round trip (60 ms). 4 x 210 ms of a 200/s stream is 168 of
    // 2000 datagrams, so at least 91.6% arrive; unpatched quinn lost ~15%.
    assert!(
        ratio(run.down_received, run.down_sent) >= 0.9,
        "server→client datagrams keep arriving: {run:?}"
    );
    assert!(
        ratio(run.up_received, run.up_sent) >= 0.9,
        "client→server datagrams arrive: {run:?}"
    );
    // Each try is a move to exit B and back: 8 changes, fewer when sampling misses one. Unpatched
    // quinn made 66. At least one try is seen: the first move to B happens on B's first packet and
    // lasts until A's next (up to one 150 ms dwell), far longer than the sampling tick (2 ms, about 15 ms on Windows).
    assert!(run.flips >= 2, "exit B was tried: {run:?}");
    assert!(
        run.flips <= 10,
        "the dead port is tried only after a backoff: {run:?}"
    );
}

/// Real migration still works: the NAT gives the client a new port for good (exit B) and the old
/// mapping dies. The server moves to the new port and both directions keep flowing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_client_whose_nat_port_changes_for_good_is_followed_to_the_new_port() {
    let stand = stand().await;
    stand.nat.set(Exits::OnlyB, Returns::OnlyB);
    let before = stand.nat.up_via();
    // Skip the first two seconds: the move itself takes a round trip or a few.
    let run = measure(&stand, RUN, Duration::from_secs(2)).await;
    eprintln!(
        "permanent move to B: down {}/{} ({:.3}), up {}/{} ({:.3}), flips={}, final={:?} (B={})",
        run.down_received,
        run.down_sent,
        ratio(run.down_received, run.down_sent),
        run.up_received,
        run.up_sent,
        ratio(run.up_received, run.up_sent),
        run.flips,
        run.final_remote,
        stand.nat.exit_b,
    );
    let up_via = stand.nat.up_via();
    assert_eq!(
        up_via.0, before.0,
        "nothing left through exit A after the move: {up_via:?}"
    );
    assert!(
        up_via.1 > before.1,
        "the client's packets left through exit B: {up_via:?}"
    );
    assert_eq!(
        run.final_remote,
        Some(stand.nat.exit_b),
        "the server follows the client to its new port"
    );
    // After the move nothing is lost on the line; 10% is room for test-machine stalls, not for a
    // path problem (one wrong move back to A would cost far less than that, and `flips` sees it).
    assert!(
        ratio(run.down_received, run.down_sent) >= 0.9,
        "server→client datagrams flow on the new port: {run:?}"
    );
    assert!(
        ratio(run.up_received, run.up_sent) >= 0.9,
        "client→server datagrams flow on the new port: {run:?}"
    );
    assert!(run.flips <= 1, "one move, no going back: {run:?}");
}

/// Both ports work in both directions (a NAT that load-balances a flow over two ports). Either
/// port is a valid path; what matters is that the stream does not suffer from the switching.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_working_nat_ports_in_turn_keep_the_stream_flowing() {
    let stand = stand().await;
    stand.nat.set(Exits::Flapping, Returns::Both);
    let before = stand.nat.up_via();
    let run = measure(&stand, RUN, Duration::ZERO).await;
    let up_via = stand.nat.up_via();
    assert!(
        up_via.0 > before.0 && up_via.1 > before.1,
        "the client's packets left through both exits: {before:?} -> {up_via:?}"
    );
    eprintln!(
        "flapping exits, return via both: down {}/{} ({:.3}), up {}/{} ({:.3}), flips={}",
        run.down_received,
        run.down_sent,
        ratio(run.down_received, run.down_sent),
        run.up_received,
        run.up_sent,
        ratio(run.up_received, run.up_sent),
        run.flips,
    );
    // Both returns work, so a move costs nothing but packets reordered across it; 10% is room for
    // test-machine stalls.
    assert!(
        ratio(run.down_received, run.down_sent) >= 0.9,
        "server→client datagrams arrive: {run:?}"
    );
    assert!(
        ratio(run.up_received, run.up_sent) >= 0.9,
        "client→server datagrams arrive: {run:?}"
    );
}
