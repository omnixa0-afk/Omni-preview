//! The owner's limit on what this node forwards for strangers (docs/decisions/automatic-public-relay.md §4).
//!
//! None by default: then nothing here is counted. With one set, everything carried between two nodes the
//! owner does not know shares one budget; a pair with a known node in it (a contact, an own device) is
//! never held back. Within the budget messages go first, then calls, then files: each kind may use the
//! budget only down to its own floor, so what is left at the bottom is there for the more urgent. A pair
//! over its even share gives way to the ones under theirs in the same way.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, ReadBuf};

use crate::NodeAddress;

/// The budget holds this much of the rate: a keyframe or a burst of messages passes at once.
const BURST: Duration = Duration::from_millis(500);
/// At a low rate the budget still holds a few whole frames.
const BURST_MIN_BYTES: f64 = 128.0 * 1024.0;
/// A pair that carried nothing for this long no longer counts in the even share.
const PAIR_IDLE: Duration = Duration::from_secs(2);
/// A held-back stream still moves one read this often, or its ends would take it for dead.
const STREAM_HELD_MAX: Duration = Duration::from_secs(5);
/// Between two trace lines about dropped traffic.
const DROP_TRACE_EVERY: Duration = Duration::from_secs(10);

/// What is carried, most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Carried {
    /// Messages, requests, call signalling.
    Messages,
    /// Sound and picture of a call.
    Media,
    /// Files and other service streams.
    Streams,
}

impl Carried {
    /// The part of the budget this kind must leave, for a pair within its even share or over it.
    fn floor(self, within_share: bool) -> f64 {
        match (self, within_share) {
            (Self::Messages, true) => 0.0,
            (Self::Media, true) => 0.25,
            (Self::Messages | Self::Media, false) | (Self::Streams, true) => 0.5,
            (Self::Streams, false) => 0.75,
        }
    }
}

/// Bytes that may go now. Spending may take it below zero: a frame is never refused for its size.
struct Bucket {
    bytes: f64,
    at: Instant,
}

impl Bucket {
    fn refill(&mut self, rate: f64, now: Instant) {
        let passed = now.saturating_duration_since(self.at).as_secs_f64();
        self.bytes = (self.bytes + rate * passed).min(burst(rate));
        self.at = now;
    }

    fn spend(&mut self, bytes: usize, rate: f64) {
        self.bytes = (self.bytes - bytes as f64).max(-burst(rate));
    }
}

fn burst(rate: f64) -> f64 {
    (rate * BURST.as_secs_f64()).max(BURST_MIN_BYTES)
}

type Pair = (NodeAddress, NodeAddress);

fn pair(a: NodeAddress, b: NodeAddress) -> Pair {
    if a.as_bytes() <= b.as_bytes() { (a, b) } else { (b, a) }
}

#[derive(Default)]
struct State {
    known: HashSet<NodeAddress>,
    total: Option<Bucket>,
    pairs: HashMap<Pair, Bucket>,
    swept: Option<Instant>,
    dropped: u64,
    drop_traced: Option<Instant>,
}

#[derive(Default)]
pub struct CarryLimit {
    /// Bytes per second; 0 — no limit.
    rate: AtomicU64,
    state: Mutex<State>,
}

impl CarryLimit {
    /// `None` — no limit. `known` are the nodes whose traffic is never held back.
    pub fn set(&self, bytes_per_second: Option<u64>, known: HashSet<NodeAddress>) {
        let rate = bytes_per_second.unwrap_or(0);
        let mut state = self.state.lock();
        if self.rate.swap(rate, Ordering::Relaxed) != rate {
            *state = State::default();
        }
        state.known = known;
    }

    /// `Ok` — `bytes` between `a` and `b` go on, and are counted; `Err` — not now, and when to ask again.
    pub fn take(&self, kind: Carried, a: NodeAddress, b: NodeAddress, bytes: usize, now: Instant) -> Result<(), Duration> {
        let rate = self.rate.load(Ordering::Relaxed) as f64;
        if rate == 0.0 {
            return Ok(());
        }
        let mut state = self.state.lock();
        if state.known.contains(&a) || state.known.contains(&b) {
            return Ok(());
        }
        if let Some(wait) = state.wait(kind, pair(a, b), rate, now) {
            return Err(wait);
        }
        state.spend(pair(a, b), bytes, rate, now);
        Ok(())
    }

    /// [`take`](Self::take) for what cannot wait: whether it goes on. What does not is lost, as on any
    /// full link: a call lowers its bitrate, a message is sent again until it is acknowledged.
    pub fn admit(&self, kind: Carried, a: NodeAddress, b: NodeAddress, bytes: usize) -> bool {
        let now = Instant::now();
        if self.take(kind, a, b, bytes, now).is_ok() {
            return true;
        }
        let mut state = self.state.lock();
        state.dropped += 1;
        if state.drop_traced.is_none_or(|at| now.saturating_duration_since(at) >= DROP_TRACE_EVERY) {
            let line = format!("dropped={} pairs={}", state.dropped, state.pairs.len());
            state.dropped = 0;
            state.drop_traced = Some(now);
            drop(state);
            crate::tcp_trace::tcp_trace("relay/limit", &line);
        }
        false
    }
}

impl State {
    fn wait(&mut self, kind: Carried, pair: Pair, rate: f64, now: Instant) -> Option<Duration> {
        if self.swept.is_none_or(|at| now.saturating_duration_since(at) >= PAIR_IDLE / 4) {
            self.pairs.retain(|_, bucket| now.saturating_duration_since(bucket.at) < PAIR_IDLE);
            self.swept = Some(now);
        }
        let others = self.pairs.len() - usize::from(self.pairs.contains_key(&pair));
        let share = rate / (others + 1) as f64;
        let within_share = self.pairs.get_mut(&pair).is_none_or(|bucket| {
            bucket.refill(share, now);
            bucket.bytes > 0.0
        });
        let total = self.total.get_or_insert(Bucket { bytes: burst(rate), at: now });
        total.refill(rate, now);
        let short = kind.floor(within_share) * burst(rate) - total.bytes;
        (short >= 0.0).then(|| Duration::from_secs_f64(short / rate).clamp(Duration::from_millis(5), Duration::from_secs(1)))
    }

    fn spend(&mut self, pair: Pair, bytes: usize, rate: f64, now: Instant) {
        let share = rate / (self.pairs.len() + usize::from(!self.pairs.contains_key(&pair))) as f64;
        self.pairs.entry(pair).or_insert(Bucket { bytes: burst(share), at: now }).spend(bytes, share);
        if let Some(total) = &mut self.total {
            total.spend(bytes, rate);
        }
    }
}

/// One direction of a stream carried between `a` and `b`, read no faster than the limit lets it.
pub struct LimitedRead<R> {
    inner: R,
    limit: Arc<CarryLimit>,
    a: NodeAddress,
    b: NodeAddress,
    /// Read already and not yet counted.
    owed: usize,
    held_since: Option<Instant>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<R> LimitedRead<R> {
    pub fn new(inner: R, limit: Arc<CarryLimit>, a: NodeAddress, b: NodeAddress) -> Self {
        Self { inner, limit, a, b, owed: 0, held_since: None, sleep: None }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for LimitedRead<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while this.owed > 0 {
            if let Some(sleep) = &mut this.sleep {
                ready!(sleep.as_mut().poll(cx));
                this.sleep = None;
            }
            let now = tokio::time::Instant::now().into_std();
            match this.limit.take(Carried::Streams, this.a, this.b, this.owed, now) {
                Err(wait) if now.saturating_duration_since(*this.held_since.get_or_insert(now)) < STREAM_HELD_MAX => {
                    this.sleep = Some(Box::pin(tokio::time::sleep(wait)));
                }
                _ => {
                    this.owed = 0;
                    this.held_since = None;
                }
            }
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.owed = buf.filled().len() - before;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    const RATE: u64 = 1_000_000;

    fn node(n: u8) -> NodeAddress {
        NodeAddress::from_bytes([n; 20])
    }

    fn limited(known: &[NodeAddress]) -> CarryLimit {
        let limit = CarryLimit::default();
        limit.set(Some(RATE), known.iter().copied().collect());
        limit
    }

    /// Every sender offers `bytes` each millisecond for ten seconds; what each got through, a second.
    fn run(limit: &CarryLimit, senders: &[(Carried, u8, u8, usize)]) -> Vec<u64> {
        let start = Instant::now();
        let mut passed = vec![0_u64; senders.len()];
        for ms in 0..10_000 {
            let now = start + Duration::from_millis(ms);
            for (i, (kind, a, b, bytes)) in senders.iter().enumerate() {
                if limit.take(*kind, node(*a), node(*b), *bytes, now).is_ok() {
                    passed[i] += *bytes as u64;
                }
            }
        }
        passed.into_iter().map(|bytes| bytes / 10).collect()
    }

    #[test]
    fn without_a_limit_everything_goes_on() {
        let limit = CarryLimit::default();
        assert_eq!(run(&limit, &[(Carried::Streams, 1, 2, 50_000)]), [50_000_000]);
        assert!(limit.state.lock().pairs.is_empty(), "and nothing is counted");
    }

    #[test]
    fn strangers_share_the_limit_and_a_known_node_is_not_held_back() {
        let limit = limited(&[node(9)]);
        let got = run(&limit, &[(Carried::Media, 1, 2, 5_000), (Carried::Media, 3, 9, 5_000), (Carried::Media, 9, 4, 5_000)]);
        assert!((900_000..=1_100_000).contains(&got[0]), "{got:?}");
        assert_eq!(got[1..], [5_000_000, 5_000_000]);
    }

    #[test]
    fn messages_pass_calls_and_calls_pass_files() {
        let got = run(&limited(&[]), &[
            (Carried::Streams, 1, 2, 2_000),
            (Carried::Media, 3, 4, 400),
            (Carried::Messages, 5, 6, 100),
        ]);
        assert_eq!(got[2], 100_000, "every message: {got:?}");
        assert!(got[1] >= 390_000, "the call whole: {got:?}");
        assert!((400_000..=600_000).contains(&got[0]), "files take the rest: {got:?}");
    }

    #[test]
    fn a_greedy_pair_leaves_the_others_their_share() {
        let got = run(&limited(&[]), &[
            (Carried::Media, 1, 2, 20_000),
            (Carried::Media, 3, 4, 200),
            (Carried::Media, 5, 6, 200),
        ]);
        assert!(got[1] >= 190_000 && got[2] >= 190_000, "{got:?}");
        assert!(got[0] >= 450_000, "and what they leave is its: {got:?}");
    }

    #[test]
    fn both_directions_are_one_pair() {
        let limit = limited(&[]);
        run(&limit, &[(Carried::Media, 1, 2, 100), (Carried::Media, 2, 1, 100)]);
        assert_eq!(limit.state.lock().pairs.len(), 1);
    }

    #[test]
    fn a_limit_taken_off_holds_nothing_back() {
        let limit = limited(&[]);
        run(&limit, &[(Carried::Streams, 1, 2, 50_000)]);
        limit.set(None, HashSet::new());
        assert!(limit.admit(Carried::Streams, node(1), node(2), 50_000_000));
        assert!(limit.admit(Carried::Streams, node(1), node(2), 50_000_000));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_held_back_for_good_still_moves_and_ends_whole() {
        let limit = Arc::new(CarryLimit::default());
        limit.set(Some(1), HashSet::new());
        // Everything spent: at a byte a second it does not come back within this test.
        while limit.admit(Carried::Messages, node(1), node(2), 100_000) {}
        let data = vec![7_u8; 20_000];
        let mut read = Vec::new();
        let mut stream = LimitedRead::new(&data[..], limit, node(3), node(4));
        tokio::time::timeout(Duration::from_secs(600), stream.read_to_end(&mut read)).await.expect("it moves").unwrap();
        assert_eq!(read, data);
    }

    #[tokio::test]
    async fn a_stream_keeps_to_the_limit() {
        let limit = Arc::new(limited(&[]));
        let data = vec![7_u8; 1_500_000];
        let started = Instant::now();
        let mut stream = LimitedRead::new(&data[..], limit, node(1), node(2));
        let copied = tokio::io::copy(&mut stream, &mut tokio::io::sink()).await.unwrap();
        assert_eq!(copied, 1_500_000);
        // A burst goes at once, the rest at a megabyte a second.
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(900) && took < Duration::from_secs(4), "{took:?}");
    }
}
