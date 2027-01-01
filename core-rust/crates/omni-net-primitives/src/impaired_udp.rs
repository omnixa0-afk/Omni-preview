//! A UDP forwarder on loopback that impairs what passes through it: one-way delay with jitter
//! (in order or with reordering), random or bursty (Gilbert–Elliott) loss, and a rate cap in
//! front of a drop-tail queue of a given size. A test stand's model of a long, lossy path.
//!
//! Test support only (`cfg(test)` or the `test-hooks` feature); never part of the product build.
//!
//! The forwarder owns one socket on 127.0.0.1. The first datagram that does not come from
//! `target` names the client; from then on client → target is the "up" direction and
//! target → client the "down" one, each with its own [`PathImpairment`] and counters.
//!
//! Each direction is modelled in the order a real path applies it: the loss model decides first
//! (the packet is lost on the line before any queue), then the bottleneck (rate cap with a
//! drop-tail queue measured in bytes), then propagation delay plus jitter. The line is a FIFO:
//! jitter delays the whole queue, so without a reorder model a packet never overtakes the one
//! before it. [`Reorder`] adds the rare, shallow reordering measured on real paths: a small
//! fraction of packets is held back by an extra delay and may be overtaken.
//!
//! Threads, not tasks: the stand runs the forwarder next to runtimes it does not own, and the
//! release times need ~1 ms precision (the stand raises the Windows timer resolution itself).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// IPv4 + UDP header bytes, counted against the rate cap with each datagram.
const UDP_IP_OVERHEAD_BYTES: u64 = 28;
/// How often the blocked threads look at the stop flag.
const POLL: Duration = Duration::from_millis(20);
/// Kernel send/receive buffer of the forwarder's socket (the mesh's own sockets use 4 MB too).
const SOCKET_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// How a direction loses packets on the line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LossModel {
    None,
    /// Each packet is lost with this probability, independently.
    Random(f64),
    /// Two-state Markov loss: in the good state a packet is lost with `loss_good`, in the bad one
    /// with `loss_bad`; after each packet the state flips with `good_to_bad` / `bad_to_good`.
    GilbertElliott { good_to_bad: f64, bad_to_good: f64, loss_good: f64, loss_bad: f64 },
}

impl LossModel {
    /// A Gilbert–Elliott model with mean loss `mean` whose bad bursts last `mean_burst` packets on
    /// average and lose `loss_bad` of what passes in them; the good state loses nothing.
    ///
    /// `loss_bad` must be positive: the stationary share is `mean / loss_bad`, so zero with
    /// `mean == 0` is NaN and any zero makes a meaningless model.
    pub fn bursty(mean: f64, mean_burst: f64, loss_bad: f64) -> Self {
        debug_assert!(loss_bad > 0.0, "LossModel::bursty needs loss_bad > 0");
        let bad_to_good = 1.0 / mean_burst.max(1.0);
        // Stationary share of the bad state: pi_bad = g2b / (g2b + b2g); loss = pi_bad * loss_bad.
        let pi_bad = (mean / loss_bad).clamp(0.0, 0.999);
        let good_to_bad = pi_bad * bad_to_good / (1.0 - pi_bad);
        LossModel::GilbertElliott { good_to_bad, bad_to_good, loss_good: 0.0, loss_bad }
    }
}

/// Rare, shallow reordering: a fraction of packets is held back by an extra delay, so the FIFO
/// line no longer keeps them ahead of packets sent after them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reorder {
    /// Probability that a packet is held back; the draw comes from the line's seeded PRNG.
    pub fraction: f64,
    /// Longest extra hold-back; the actual extra is uniform in (0, max_extra].
    pub max_extra: Duration,
}

/// One direction of the path.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathImpairment {
    /// Mean one-way propagation delay.
    pub delay: Duration,
    /// Standard deviation of the one-way delay (normal, truncated at zero delay).
    pub jitter: Duration,
    /// Rare, shallow reordering; `None` keeps the FIFO line in order.
    pub reorder: Option<Reorder>,
    pub loss: LossModel,
    /// Bottleneck rate in bytes per second, IP/UDP headers included; 0 is unlimited.
    pub rate_bytes_per_sec: u64,
    /// Bytes the bottleneck queue holds before it drops new arrivals (drop-tail). Unused when the
    /// rate is unlimited or policed. A rate set with neither a queue nor a policer drops every
    /// datagram; debug builds assert against that.
    pub queue_limit_bytes: u64,
    /// Extra bytes the rate cap may send before it starts pacing — a token bucket's initial burst.
    /// It is a bounded per-idle credit in wire bytes, so it cannot lift the long-run rate; 0 paces
    /// from the first byte. Ignored when the rate is unlimited or policed.
    pub rate_burst_bytes: u64,
    /// When nonzero, the rate is POLICED instead of queued: a token bucket of this many bytes,
    /// refilled at `rate_bytes_per_sec`. A datagram that finds enough tokens passes with no added
    /// delay, one that does not is dropped — what a mobile operator's policer does, where a router
    /// queue would hold it. Above the rate the path shows loss but no queueing delay. A burst
    /// smaller than one datagram drops all of them; debug builds assert against that.
    pub policer_burst_bytes: u64,
    /// Largest UDP payload the path carries; bigger datagrams are dropped, as a link with that
    /// MTU drops them. 0 is no limit. Loopback's own MTU is far larger than any real path's, and
    /// QUIC's path-MTU discovery would otherwise settle on it and pack several datagrams into one
    /// packet that a real path could not carry.
    pub max_datagram_bytes: usize,
}

impl PathImpairment {
    /// No delay, no loss, no limit.
    pub const CLEAN: PathImpairment = PathImpairment {
        delay: Duration::ZERO,
        jitter: Duration::ZERO,
        reorder: None,
        loss: LossModel::None,
        rate_bytes_per_sec: 0,
        queue_limit_bytes: 0,
        rate_burst_bytes: 0,
        policer_burst_bytes: 0,
        max_datagram_bytes: 0,
    };

    /// The UDP payload of a 1500-byte Ethernet MTU (IPv4).
    pub const ETHERNET_UDP_PAYLOAD: usize = 1472;

    /// A queue that holds `queue` worth of the bottleneck rate.
    pub fn queue_of(rate_bytes_per_sec: u64, queue: Duration) -> u64 {
        (rate_bytes_per_sec as f64 * queue.as_secs_f64()) as u64
    }

    /// Settings that would make a profile measure nothing, caught in debug builds, plus the
    /// reorder ceiling, which must hold in release too: a huge extra hold would panic later in
    /// `Instant + Duration`.
    fn debug_assert_usable(&self) {
        debug_assert!(
            self.rate_bytes_per_sec == 0 || self.queue_limit_bytes > 0 || self.policer_burst_bytes > 0,
            "a rate cap with no queue and no policer drops every datagram"
        );
        debug_assert!(
            self.policer_burst_bytes == 0 || self.policer_burst_bytes > UDP_IP_OVERHEAD_BYTES,
            "a policer burst smaller than one datagram drops all of them"
        );
        if let LossModel::GilbertElliott { loss_bad, .. } = self.loss {
            debug_assert!(loss_bad > 0.0, "Gilbert-Elliott loss_bad must be positive, or the share is NaN");
        }
        debug_assert!(
            self.delay.as_secs_f64().is_finite() && self.jitter.as_secs_f64().is_finite(),
            "a non-finite delay panics in Duration::from_secs_f64"
        );
        if let Some(reorder) = self.reorder {
            debug_assert!(
                reorder.fraction.is_finite() && (0.0..=1.0).contains(&reorder.fraction),
                "reorder fraction must be in [0, 1]"
            );
            assert!(
                reorder.max_extra <= Duration::from_secs(1),
                "reorder max_extra must be at most 1 s, got {:?}",
                reorder.max_extra
            );
        }
    }
}

/// What one direction did with the datagrams it received.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirectionCounters {
    pub received: u64,
    /// UDP payload bytes received (QUIC packets, headers of the IP/UDP layer not counted).
    pub received_bytes: u64,
    pub lost_on_line: u64,
    pub dropped_by_queue: u64,
    /// Found the policer's token bucket short.
    pub dropped_by_policer: u64,
    /// Larger than `max_datagram_bytes` (QUIC's path-MTU probes, mostly).
    pub dropped_too_big: u64,
    /// Reached release with no client to send it to. The receive loop never routes a down datagram
    /// before a client is known, so this should stay 0; it is counted so a regression is visible.
    pub dropped_no_client: u64,
    pub delivered: u64,
    pub delivered_bytes: u64,
    /// Delivered after a datagram that arrived at the forwarder later than it.
    pub delivered_out_of_order: u64,
    /// Packets selected for hold-back by the reorder model.
    pub reorder_held: u64,
    /// Largest amount by which a delivered packet was late relative to a later-sent packet that
    /// overtook it, in microseconds: the observed reorder depth.
    pub max_reorder_depth_us: u64,
    /// Longest time a datagram waited in the bottleneck queue, in microseconds.
    pub max_queue_delay_us: u64,
    /// Longest time a datagram was sent after its release time, in microseconds: delay the
    /// forwarder added by not getting the CPU, which the profile did not ask for.
    pub max_release_late_us: u64,
}

#[derive(Default)]
struct AtomicCounters {
    received: AtomicU64,
    received_bytes: AtomicU64,
    lost_on_line: AtomicU64,
    dropped_by_queue: AtomicU64,
    dropped_by_policer: AtomicU64,
    dropped_too_big: AtomicU64,
    dropped_no_client: AtomicU64,
    delivered: AtomicU64,
    delivered_bytes: AtomicU64,
    delivered_out_of_order: AtomicU64,
    reorder_held: AtomicU64,
    max_reorder_depth_us: AtomicU64,
    max_queue_delay_us: AtomicU64,
    max_release_late_us: AtomicU64,
}

impl AtomicCounters {
    fn snapshot(&self) -> DirectionCounters {
        DirectionCounters {
            received: self.received.load(Ordering::Relaxed),
            received_bytes: self.received_bytes.load(Ordering::Relaxed),
            lost_on_line: self.lost_on_line.load(Ordering::Relaxed),
            dropped_by_queue: self.dropped_by_queue.load(Ordering::Relaxed),
            dropped_by_policer: self.dropped_by_policer.load(Ordering::Relaxed),
            dropped_too_big: self.dropped_too_big.load(Ordering::Relaxed),
            dropped_no_client: self.dropped_no_client.load(Ordering::Relaxed),
            delivered: self.delivered.load(Ordering::Relaxed),
            delivered_bytes: self.delivered_bytes.load(Ordering::Relaxed),
            delivered_out_of_order: self.delivered_out_of_order.load(Ordering::Relaxed),
            reorder_held: self.reorder_held.load(Ordering::Relaxed),
            max_reorder_depth_us: self.max_reorder_depth_us.load(Ordering::Relaxed),
            max_queue_delay_us: self.max_queue_delay_us.load(Ordering::Relaxed),
            max_release_late_us: self.max_release_late_us.load(Ordering::Relaxed),
        }
    }
}

/// Small fixed-seed xorshift PRNG: a lossy run is repeatable without a new dependency.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 1 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform in [0, 1).
    fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Standard normal (Box–Muller).
    fn next_normal(&mut self) -> f64 {
        let u1 = self.next_f64().max(f64::MIN_POSITIVE);
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

/// A datagram waiting for its release time; ordered by release, then by arrival.
struct Pending {
    release: Instant,
    arrival_seq: u64,
    data: Vec<u8>,
}

impl PartialEq for Pending {
    fn eq(&self, other: &Self) -> bool {
        (self.release, self.arrival_seq) == (other.release, other.arrival_seq)
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Pending {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.release, self.arrival_seq).cmp(&(other.release, other.arrival_seq))
    }
}

/// One direction's line: the impairment state on the receive side and the release heap the
/// sending thread drains.
struct Line {
    counters: AtomicCounters,
    state: Mutex<LineState>,
    ready: Condvar,
}

struct LineState {
    /// Read under the lock on every arrival, so a stand can change it mid-run.
    impairment: PathImpairment,
    /// Loss and jitter draws. Kept separate from the reorder draws so enabling reordering does
    /// not change the loss and jitter pattern for the same seed (A/B runs stay like-for-like).
    rng: XorShift64,
    /// Reorder draws: hold-back decisions and extra delays.
    reorder_rng: XorShift64,
    in_bad_state: bool,
    /// When the bottleneck finishes sending everything already admitted.
    bottleneck_free_at: Instant,
    /// Policer tokens in bytes, as of `tokens_at`.
    tokens: f64,
    tokens_at: Instant,
    /// Latest release time handed out (keeps a FIFO line in order).
    last_release: Instant,
    next_arrival_seq: u64,
    heap: BinaryHeap<Reverse<Pending>>,
}

impl Line {
    fn new(impairment: PathImpairment, seed: u64) -> Self {
        impairment.debug_assert_usable();
        let now = Instant::now();
        // Start the bottleneck with the rate cap's burst already "spent" in the past, so the first
        // datagrams pass unpaced like the full token bucket the burst models.
        let initial_burst = if impairment.rate_bytes_per_sec > 0 {
            Duration::from_secs_f64(
                impairment.rate_burst_bytes as f64 / impairment.rate_bytes_per_sec as f64,
            )
        } else {
            Duration::ZERO
        };
        let starts_at = now.checked_sub(initial_burst).unwrap_or(now);
        Self {
            counters: AtomicCounters::default(),
            state: Mutex::new(LineState {
                impairment,
                rng: XorShift64::new(seed),
                reorder_rng: XorShift64::new(seed ^ 0x5265_6F72_6465_7221),
                in_bad_state: false,
                bottleneck_free_at: starts_at,
                tokens: impairment.policer_burst_bytes as f64,
                tokens_at: now,
                last_release: now,
                next_arrival_seq: 0,
                heap: BinaryHeap::new(),
            }),
            ready: Condvar::new(),
        }
    }

    /// Run one arriving datagram through loss, the bottleneck and the delay; queue it for release
    /// or count why it is gone.
    fn admit(&self, data: Vec<u8>, now: Instant) {
        self.counters.received.fetch_add(1, Ordering::Relaxed);
        self.counters.received_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let imp = state.impairment;
        if imp.max_datagram_bytes > 0 && data.len() > imp.max_datagram_bytes {
            self.counters.dropped_too_big.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let lost = match imp.loss {
            LossModel::None => false,
            LossModel::Random(p) => state.rng.next_f64() < p,
            LossModel::GilbertElliott { good_to_bad, bad_to_good, loss_good, loss_bad } => {
                let p = if state.in_bad_state { loss_bad } else { loss_good };
                let lost = state.rng.next_f64() < p;
                let flip = if state.in_bad_state { bad_to_good } else { good_to_bad };
                if state.rng.next_f64() < flip {
                    state.in_bad_state = !state.in_bad_state;
                }
                lost
            }
        };
        if lost {
            self.counters.lost_on_line.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let leaves_bottleneck = if imp.rate_bytes_per_sec == 0 {
            now
        } else if imp.policer_burst_bytes > 0 {
            let refill = now.saturating_duration_since(state.tokens_at).as_secs_f64() * imp.rate_bytes_per_sec as f64;
            state.tokens = (state.tokens + refill).min(imp.policer_burst_bytes as f64);
            state.tokens_at = now;
            let wire_bytes = (data.len() as u64 + UDP_IP_OVERHEAD_BYTES) as f64;
            if state.tokens < wire_bytes {
                self.counters.dropped_by_policer.fetch_add(1, Ordering::Relaxed);
                return;
            }
            state.tokens -= wire_bytes;
            now
        } else {
            // A burst lets the first `rate_burst_bytes` pass without pacing, as a token bucket's
            // full start did. The credit is capped at the burst size, so a long idle stretch cannot
            // bank an unbounded one; 0 (the default) paces from the first byte.
            let burst = Duration::from_secs_f64(
                imp.rate_burst_bytes as f64 / imp.rate_bytes_per_sec as f64,
            );
            let earliest = now.checked_sub(burst).unwrap_or(now);
            let start = state.bottleneck_free_at.max(earliest);
            let backlog = start.saturating_duration_since(now);
            let backlog_bytes = (backlog.as_secs_f64() * imp.rate_bytes_per_sec as f64) as u64;
            let wire_bytes = data.len() as u64 + UDP_IP_OVERHEAD_BYTES;
            if backlog_bytes + wire_bytes > imp.queue_limit_bytes {
                self.counters.dropped_by_queue.fetch_add(1, Ordering::Relaxed);
                return;
            }
            self.counters
                .max_queue_delay_us
                .fetch_max(backlog.as_micros() as u64, Ordering::Relaxed);
            let serialize = Duration::from_secs_f64(wire_bytes as f64 / imp.rate_bytes_per_sec as f64);
            state.bottleneck_free_at = start + serialize;
            start + serialize
        };
        let jitter_s = if imp.jitter.is_zero() {
            0.0
        } else {
            state.rng.next_normal() * imp.jitter.as_secs_f64()
        };
        let one_way = (imp.delay.as_secs_f64() + jitter_s).max(0.0);
        debug_assert!(one_way.is_finite(), "delay + jitter became non-finite; Duration::from_secs_f64 would panic");
        let base = leaves_bottleneck + Duration::from_secs_f64(one_way);
        // A held packet gets its FIFO release plus an extra uniform delay. A FIFO packet is
        // clamped to `last_release`, so it never overtakes anything; only held packets can be
        // overtaken. A held packet must not move `last_release`, or the packets behind it would
        // inherit its delay and it would stop being reordering.
        let hold_back = match imp.reorder {
            Some(reorder) if reorder.fraction > 0.0 && state.reorder_rng.next_f64() < reorder.fraction => {
                let extra =
                    Duration::from_secs_f64(state.reorder_rng.next_f64() * reorder.max_extra.as_secs_f64());
                self.counters.reorder_held.fetch_add(1, Ordering::Relaxed);
                Some(extra)
            }
            _ => None,
        };
        let mut release = base.max(state.last_release);
        match hold_back {
            Some(extra) => release += extra,
            None => state.last_release = release,
        }
        let arrival_seq = state.next_arrival_seq;
        state.next_arrival_seq += 1;
        state.heap.push(Reverse(Pending { release, arrival_seq, data }));
        drop(state);
        self.ready.notify_one();
    }
}

/// The running forwarder. Dropping it stops and joins its threads.
pub struct ImpairedUdpForwarder {
    addr: SocketAddr,
    up: Arc<Line>,
    down: Arc<Line>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl ImpairedUdpForwarder {
    /// Bind 127.0.0.1:0 and forward to `target` with `up` on client → target and `down` on
    /// target → client. `seed` makes the loss and jitter draws repeatable.
    pub fn start(
        target: SocketAddr,
        up: PathImpairment,
        down: PathImpairment,
        seed: u64,
    ) -> io::Result<Self> {
        // Large kernel buffers: the default 64 KB receive buffer on Windows drops a video burst
        // before the forwarder reads it — loss the profile did not ask for.
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
        socket.set_recv_buffer_size(SOCKET_BUFFER_BYTES)?;
        socket.set_send_buffer_size(SOCKET_BUFFER_BYTES)?;
        socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())?;
        let socket: UdpSocket = socket.into();
        socket.set_read_timeout(Some(POLL))?;
        let addr = socket.local_addr()?;
        let socket = Arc::new(socket);
        let up = Arc::new(Line::new(up, seed ^ 0x9E37_79B9_7F4A_7C15));
        let down = Arc::new(Line::new(down, seed ^ 0xC2B2_AE3D_27D4_EB4F));
        let stop = Arc::new(AtomicBool::new(false));
        let client: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));

        let mut threads = Vec::new();
        {
            let (socket, up, down, stop, client) =
                (Arc::clone(&socket), Arc::clone(&up), Arc::clone(&down), Arc::clone(&stop), Arc::clone(&client));
            threads.push(
                std::thread::Builder::new()
                    .name("impaired-udp-recv".to_string())
                    .spawn(move || {
                        raise_thread_priority();
                        receive_loop(&socket, target, &up, &down, &stop, &client)
                    })?,
            );
        }
        for (line, to_target) in [(Arc::clone(&up), true), (Arc::clone(&down), false)] {
            let (socket, stop, client) = (Arc::clone(&socket), Arc::clone(&stop), Arc::clone(&client));
            threads.push(
                std::thread::Builder::new()
                    .name(if to_target { "impaired-udp-up" } else { "impaired-udp-down" }.to_string())
                    .spawn(move || {
                        raise_thread_priority();
                        release_loop(&socket, &line, &stop, || {
                            if to_target {
                                Some(target)
                            } else {
                                *client.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
                            }
                        })
                    })?,
            );
        }
        Ok(Self { addr, up, down, stop, threads })
    }

    /// Where clients send to reach `target` through the impaired path.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Apply new impairments from the next arriving datagram on; datagrams already admitted keep
    /// the release times they got.
    pub fn set_impairment(&self, up: PathImpairment, down: PathImpairment) {
        for (line, impairment) in [(&self.up, up), (&self.down, down)] {
            impairment.debug_assert_usable();
            line.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).impairment = impairment;
        }
    }

    /// Client → target counters.
    pub fn up_counters(&self) -> DirectionCounters {
        self.up.counters.snapshot()
    }

    /// Target → client counters.
    pub fn down_counters(&self) -> DirectionCounters {
        self.down.counters.snapshot()
    }
}

impl Drop for ImpairedUdpForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.up.ready.notify_all();
        self.down.ready.notify_all();
        for thread in self.threads.drain(..) {
            // A panicked forwarder thread already printed its panic; the stand reads the counters.
            if thread.join().is_err() {
                eprintln!("impaired-udp: a forwarder thread panicked");
            }
        }
    }
}

/// Run the forwarder's threads above normal priority. A thread woken by a timer gets no priority
/// boost on Windows, so on a machine with every core busy (two encoders, a parallel build) the
/// release threads sat out for 0.8-2 s and the forwarder added delay no profile asked for.
#[cfg(windows)]
fn raise_thread_priority() {
    const THREAD_PRIORITY_HIGHEST: i32 = 2;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn SetThreadPriority(thread: *mut core::ffi::c_void, priority: i32) -> i32;
    }
    // SAFETY: GetCurrentThread returns a pseudo-handle valid in the calling thread, which is the
    // only place it is used.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0 {
        eprintln!("impaired-udp: could not raise the forwarder thread priority");
    }
}

#[cfg(not(windows))]
fn raise_thread_priority() {}

fn receive_loop(
    socket: &UdpSocket,
    target: SocketAddr,
    up: &Line,
    down: &Line,
    stop: &AtomicBool,
    client: &Mutex<Option<SocketAddr>>,
) {
    let mut buf = vec![0u8; 65_535];
    while !stop.load(Ordering::Acquire) {
        // The wait is a peek: on Windows a receive cancelled by its timeout loses the datagram that
        // arrives at that moment — loss the profile did not ask for. A peek into one byte copies
        // nothing; that the datagram is longer is an error on Windows, and the read below takes it.
        if let Err(error) = socket.peek_from(&mut [0u8; 1]) {
            if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
                continue;
            }
        }
        let (n, src) = match socket.recv_from(&mut buf) {
            Ok(received) => received,
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            // Windows reports an ICMP port-unreachable from an earlier send as a receive error
            // (WSAECONNRESET); the socket is still usable.
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => continue,
            Err(error) => {
                eprintln!("impaired-udp: receive loop stopped: {error:?}");
                break;
            }
        };
        let now = Instant::now();
        let line = if src == target {
            if client.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).is_none() {
                continue;
            }
            down
        } else {
            // Loopback test tool: there is no handshake, so any non-target sender is the client.
            *client.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(src);
            up
        };
        line.admit(buf[..n].to_vec(), now);
    }
}

fn release_loop(
    socket: &UdpSocket,
    line: &Line,
    stop: &AtomicBool,
    destination: impl Fn() -> Option<SocketAddr>,
) {
    let mut highest_delivered_seq: Option<u64> = None;
    let mut highest_delivered_release: Option<Instant> = None;
    loop {
        let due = {
            let mut state = line.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let now = Instant::now();
                let wait = match state.heap.peek() {
                    Some(Reverse(next)) if next.release <= now => break,
                    Some(Reverse(next)) => (next.release - now).min(POLL),
                    None => POLL,
                };
                state = line
                    .ready
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
            match state.heap.pop() {
                Some(Reverse(pending)) => pending,
                None => continue,
            }
        };
        let Some(dest) = destination() else {
            line.counters.dropped_no_client.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let late = Instant::now().saturating_duration_since(due.release);
        line.counters
            .max_release_late_us
            .fetch_max(u64::try_from(late.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
        if socket.send_to(&due.data, dest).is_ok() {
            line.counters.delivered.fetch_add(1, Ordering::Relaxed);
            line.counters.delivered_bytes.fetch_add(due.data.len() as u64, Ordering::Relaxed);
            match highest_delivered_seq {
                Some(highest) if due.arrival_seq < highest => {
                    line.counters.delivered_out_of_order.fetch_add(1, Ordering::Relaxed);
                    if let Some(release) = highest_delivered_release {
                        let depth = due.release.saturating_duration_since(release);
                        line.counters.max_reorder_depth_us.fetch_max(
                            u64::try_from(depth.as_micros()).unwrap_or(u64::MAX),
                            Ordering::Relaxed,
                        );
                    }
                }
                _ => {
                    highest_delivered_seq = Some(due.arrival_seq);
                    highest_delivered_release = Some(due.release);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An echo server on loopback; returns its address. Stops with the process.
    fn echo_server() -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("echo binds");
        let addr = socket.local_addr().expect("echo address");
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = socket.recv_from(&mut buf) {
                if socket.send_to(&buf[..n], src).is_err() {
                    break;
                }
            }
        });
        addr
    }

    fn client(forwarder: &ImpairedUdpForwarder) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("client binds");
        socket.connect(forwarder.addr()).expect("client connects");
        // Collection ends after this much quiet. With every core busy (a parallel build) the
        // forwarder threads went unscheduled for more than 200 ms, so the quiet gap is generous.
        socket.set_read_timeout(Some(Duration::from_secs(2))).expect("read timeout");
        socket
    }

    /// Poll `done` until it holds or `limit` passes; returns whether it held.
    fn wait_until(limit: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        done()
    }

    /// Send `count` numbered datagrams `gap` apart, then collect the echoes until quiet.
    fn round_trip(socket: &UdpSocket, count: u32, gap: Duration) -> Vec<u32> {
        for i in 0..count {
            socket.send(&i.to_be_bytes()).expect("client sends");
            if !gap.is_zero() {
                std::thread::sleep(gap);
            }
        }
        let mut got = Vec::new();
        let mut buf = [0u8; 16];
        while let Ok(n) = socket.recv(&mut buf) {
            if n == 4 {
                got.push(u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]));
            }
        }
        got
    }

    #[test]
    fn impaired_udp_clean_path_delivers_everything_in_order() {
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), PathImpairment::CLEAN, PathImpairment::CLEAN, 1)
                .expect("forwarder starts");
        let got = round_trip(&client(&forwarder), 200, Duration::ZERO);
        assert_eq!(got, (0..200).collect::<Vec<_>>());
        assert_eq!(forwarder.up_counters().delivered, 200);
        assert_eq!(forwarder.up_counters().received_bytes, 800);
        assert_eq!(forwarder.down_counters().delivered, 200);
    }

    #[test]
    fn impaired_udp_delay_holds_each_direction_back() {
        let line = PathImpairment { delay: Duration::from_millis(40), ..PathImpairment::CLEAN };
        let forwarder = ImpairedUdpForwarder::start(echo_server(), line, line, 2).expect("forwarder starts");
        let socket = client(&forwarder);
        let sent = Instant::now();
        socket.send(&7u32.to_be_bytes()).expect("client sends");
        let mut buf = [0u8; 4];
        if let Err(error) = socket.recv(&mut buf) {
            panic!(
                "echo did not return: {error}; up {:?}; down {:?}",
                forwarder.up_counters(),
                forwarder.down_counters()
            );
        }
        let rtt = sent.elapsed();
        // Two 40 ms legs. The wall-clock bound is loose: with every core busy the test's own
        // client and echo threads (normal priority) came back up to 0.4 s late. The forwarder's
        // own lateness is checked separately; under that load it stayed under 10 ms.
        let (up, down) = (forwarder.up_counters(), forwarder.down_counters());
        assert!(rtt >= Duration::from_millis(80), "rtt {rtt:?}");
        assert!(rtt < Duration::from_secs(2), "rtt {rtt:?}; up {up:?}; down {down:?}");
        assert!(up.max_release_late_us.max(down.max_release_late_us) < 200_000, "up {up:?}; down {down:?}");
    }

    #[test]
    fn impaired_udp_random_loss_drops_about_the_configured_share() {
        let up = PathImpairment { loss: LossModel::Random(0.2), ..PathImpairment::CLEAN };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 3).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), 2000, Duration::ZERO);
        let lost = forwarder.up_counters().lost_on_line;
        assert_eq!(lost + got.len() as u64, 2000);
        assert!((250..=550).contains(&lost), "lost {lost} of 2000 at 20 %");
    }

    #[test]
    fn impaired_udp_bursty_loss_comes_in_runs() {
        let up = PathImpairment { loss: LossModel::bursty(0.05, 8.0, 0.8), ..PathImpairment::CLEAN };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 4).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), 4000, Duration::ZERO);
        let lost = 4000 - got.len();
        assert!((60..=500).contains(&lost), "lost {lost} of 4000 at a 5 % mean");
        // Runs: consecutive losses happen far more often than independent 5 % loss would give.
        let mut adjacent_pairs = 0;
        let received: std::collections::HashSet<u32> = got.into_iter().collect();
        for i in 1..4000 {
            if !received.contains(&i) && !received.contains(&(i - 1)) {
                adjacent_pairs += 1;
            }
        }
        // Independent loss at 5 %: ~0.25 % of pairs (~10). Bursts of 8 with 80 % loss: far more.
        assert!(adjacent_pairs >= 40, "only {adjacent_pairs} adjacent lost pairs: loss is not bursty");
    }

    #[test]
    fn impaired_udp_reorder_holds_about_the_configured_fraction_out_of_order() {
        const PACKETS: u32 = 2000;
        let max_extra = Duration::from_millis(10);
        let up = PathImpairment {
            delay: Duration::from_millis(5),
            jitter: Duration::ZERO,
            reorder: Some(Reorder { fraction: 0.02, max_extra }),
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 5).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), PACKETS, Duration::ZERO);
        let counters = forwarder.up_counters();
        let mut sorted = got.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..PACKETS).collect::<Vec<_>>(), "{counters:?}");
        // The hold-back selection does not depend on the send interval: about 2 % of the
        // arriving packets are held whether the sends are spaced or not. Allow 1.0-3.5 %.
        let held_share = counters.reorder_held as f64 / counters.delivered as f64;
        assert!((0.010..=0.035).contains(&held_share), "held share {held_share:.3}; {counters:?}");
        // Some held packets are overtaken, but never more packets than were held: a non-held
        // packet cannot leave its place on the FIFO line.
        assert!(counters.delivered_out_of_order >= 1, "{counters:?}");
        assert!(
            counters.delivered_out_of_order <= counters.reorder_held,
            "out-of-order {} exceeds held {}; {counters:?}",
            counters.delivered_out_of_order,
            counters.reorder_held
        );
        // Release times make the depth exact: the extra hold is at most max_extra, and the
        // microsecond counter only rounds. Scheduling cannot inflate it.
        let limit = (max_extra + Duration::from_millis(2)).as_micros() as u64;
        assert!(counters.max_reorder_depth_us <= limit, "{counters:?}");
    }

    #[test]
    fn impaired_udp_reorder_with_zero_fraction_keeps_order() {
        let up = PathImpairment {
            delay: Duration::from_millis(20),
            jitter: Duration::from_millis(10),
            reorder: Some(Reorder { fraction: 0.0, max_extra: Duration::from_millis(10) }),
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 6).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), 300, Duration::from_millis(1));
        assert_eq!(got, (0..300).collect::<Vec<_>>());
        let counters = forwarder.up_counters();
        assert_eq!((counters.reorder_held, counters.delivered_out_of_order), (0, 0), "{counters:?}");
    }

    #[test]
    fn impaired_udp_reorder_only_holds_the_selected_packets_out_of_order() {
        const PACKETS: u32 = 2000;
        let up = PathImpairment {
            delay: Duration::from_millis(20),
            // Large enough that the old i.i.d. jitter model reordered most packets. With the
            // FIFO clamp only held packets may leave their place.
            jitter: Duration::from_millis(30),
            reorder: Some(Reorder { fraction: 0.02, max_extra: Duration::from_millis(50) }),
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 11).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), PACKETS, Duration::from_millis(1));
        let counters = forwarder.up_counters();
        let mut sorted = got.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..PACKETS).collect::<Vec<_>>(), "{counters:?}");
        assert!(counters.reorder_held > 0, "{counters:?}");
        assert!(counters.delivered_out_of_order > 0, "{counters:?}");
        // Every non-held packet is clamped to the FIFO line, so it is delivered in its sending
        // order relative to the other non-held packets. Only a held packet can be the one that
        // arrives after a later-sent one, so the out-of-order count cannot exceed the held count.
        assert!(
            counters.delivered_out_of_order <= counters.reorder_held,
            "out-of-order {} exceeds held {}; non-held packets reordered: {counters:?}",
            counters.delivered_out_of_order,
            counters.reorder_held
        );
    }

    #[test]
    fn impaired_udp_jitter_without_reordering_keeps_order() {
        let up = PathImpairment {
            delay: Duration::from_millis(20),
            jitter: Duration::from_millis(10),
            reorder: None,
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 7).expect("forwarder starts");
        let got = round_trip(&client(&forwarder), 300, Duration::from_millis(1));
        assert_eq!(got, (0..300).collect::<Vec<_>>());
        let counters = forwarder.up_counters();
        assert_eq!((counters.reorder_held, counters.delivered_out_of_order), (0, 0), "{counters:?}");
    }

    #[test]
    fn impaired_udp_new_impairment_applies_to_later_datagrams() {
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), PathImpairment::CLEAN, PathImpairment::CLEAN, 8)
                .expect("forwarder starts");
        let socket = client(&forwarder);
        assert_eq!(round_trip(&socket, 50, Duration::ZERO).len(), 50);
        let drop_all = PathImpairment { loss: LossModel::Random(1.0), ..PathImpairment::CLEAN };
        forwarder.set_impairment(drop_all, PathImpairment::CLEAN);
        assert!(round_trip(&socket, 50, Duration::ZERO).is_empty());
        // Everything that arrived after the change was lost on the line; nothing more delivered.
        // (Loopback itself may drop one of a back-to-back burst under the parallel tests: 49 of
        // 50 arrived in 2 of 6 runs, so the count is not pinned to 50.)
        let up = forwarder.up_counters();
        assert_eq!(up.delivered, 50, "{up:?}");
        assert_eq!(up.lost_on_line, up.received - 50, "{up:?}");
        assert!(up.lost_on_line >= 40, "{up:?}");
    }

    #[test]
    fn impaired_udp_drops_datagrams_larger_than_the_path_carries() {
        let up = PathImpairment { max_datagram_bytes: 1000, ..PathImpairment::CLEAN };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 9).expect("forwarder starts");
        let socket = client(&forwarder);
        socket.send(&[1u8; 1000]).expect("client sends");
        socket.send(&[2u8; 1001]).expect("client sends");
        let mut buf = [0u8; 2048];
        match socket.recv(&mut buf) {
            Ok(n) => assert_eq!(n, 1000),
            Err(error) => panic!(
                "the fitting datagram did not return: {error}; up {:?}; down {:?}",
                forwarder.up_counters(),
                forwarder.down_counters()
            ),
        }
        let counters = forwarder.up_counters();
        assert_eq!((counters.delivered, counters.dropped_too_big), (1, 1), "{counters:?}");
    }

    #[test]
    fn impaired_udp_rate_cap_drops_the_tail_of_a_burst() {
        // 100 kB/s with a 10 kB queue: a burst of 200 x 1000 B arrives at once, so only about the
        // queue's worth gets through.
        let up = PathImpairment {
            rate_bytes_per_sec: 100_000,
            queue_limit_bytes: 10_000,
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 7).expect("forwarder starts");
        let socket = client(&forwarder);
        let payload = vec![0u8; 1000];
        for _ in 0..200 {
            socket.send(&payload).expect("client sends");
        }
        let settled = wait_until(Duration::from_secs(5), || {
            let counters = forwarder.up_counters();
            counters.received == 200 && counters.delivered + counters.dropped_by_queue == 200
        });
        let counters = forwarder.up_counters();
        assert!(settled, "{counters:?}");
        assert_eq!(counters.received, 200);
        assert!(counters.dropped_by_queue >= 150, "{counters:?}");
        assert!(counters.delivered >= 5, "{counters:?}");
        assert_eq!(counters.delivered + counters.dropped_by_queue, 200, "{counters:?}");
    }

    #[test]
    fn impaired_udp_policer_drops_above_the_rate_without_queueing() {
        // 100 kB/s policed with a 10 kB bucket: a burst of 200 x 1000 B gets about the bucket
        // through and nothing waits — a policer drops where a queue would delay.
        let up = PathImpairment {
            rate_bytes_per_sec: 100_000,
            policer_burst_bytes: 10_000,
            ..PathImpairment::CLEAN
        };
        let forwarder =
            ImpairedUdpForwarder::start(echo_server(), up, PathImpairment::CLEAN, 10).expect("forwarder starts");
        let socket = client(&forwarder);
        let payload = vec![0u8; 1000];
        for _ in 0..200 {
            socket.send(&payload).expect("client sends");
        }
        let settled = wait_until(Duration::from_secs(5), || {
            let counters = forwarder.up_counters();
            counters.received == 200 && counters.delivered + counters.dropped_by_policer == 200
        });
        let counters = forwarder.up_counters();
        assert!(settled, "{counters:?}");
        // The bucket (9 datagrams of 1028 wire bytes) plus what refills while the burst arrives.
        assert!((9..=120).contains(&counters.delivered), "{counters:?}");
        assert_eq!((counters.dropped_by_queue, counters.max_queue_delay_us), (0, 0), "{counters:?}");
    }
}
