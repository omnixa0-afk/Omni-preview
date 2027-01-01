//! Rules of the bulk plane live with the service that uses it, not with the transport
//! (`docs/decisions/bulk-services.md`). Every inbound and outbound bulk stream starts with the
//! service's 4-byte tag; the service names its budget class (files or proxy) and sets the idle limit
//! and the first-request deadline. An unknown tag is closed. The receiver answers the tag with one
//! in-band byte (accepted / busy / unknown service) that the opener consumes on its first read, so
//! its first write is never held back by an extra round trip.
//!
//! Budgets are per class, never per service: the file services share 32 places per peer and 128 in
//! all, the proxy service has 128 per peer and 1024 in all. In every budget the last quarter of the
//! total is reserved for peers holding fewer than the budget's minimum. Streams still waiting for
//! their tag take places from a separate opening budget (4 per peer, 32 in all) and never from a
//! service budget.
//!
//! Handlers are typed: an async handler runs as a task on the mesh runtime, a blocking handler runs
//! on the bulk plane's own bounded blocking pool through `spawn_blocking`. After the mesh stops,
//! every live stream fails its next read or write at once, so a blocking handler leaves through its
//! error path instead of polling a timer of a runtime that is gone.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
use tokio::task::JoinSet;

use omni_network::BulkStream;

use crate::MeshNodeAddress;

/// Inbound streams in all, for one budget class.
pub const DEFAULT_BULK_MAX_TOTAL: usize = 128;
/// … and for one peer, for the files budget.
pub const DEFAULT_BULK_MAX_PER_PEER: usize = 32;
/// Threads for blocking service handlers, all services together.
pub const DEFAULT_BULK_BLOCKING_THREADS: usize = 128;
/// A read of a bulk stream that gets nothing for this long fails; so does a write the peer takes
/// nothing of for this long.
pub const DEFAULT_BULK_IDLE_LIMIT: Duration = Duration::from_secs(60);
/// How long an outbound stream may take to be handed over, for a file-like service.
pub const DEFAULT_BULK_OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a file-like service's handler has to see its first request after the tag. Short, so a
/// stream that carries nothing does not hold a service place for the whole idle limit.
pub(crate) const FILE_FIRST_REQUEST: Duration = Duration::from_secs(10);
/// The first 4 bytes of an inbound bulk stream — the service tag — must arrive within this, and a
/// stream waiting for its tag holds an opening-budget place.
pub(crate) const BULK_TAG_READ_LIMIT: Duration = Duration::from_secs(10);

/// Inbound streams waiting for their tag: per peer and in all. They take no service-budget place.
const OPENING_MAX_PER_PEER: usize = 4;
const OPENING_MAX_TOTAL: usize = 32;
/// The proxy budget: `OEXS` only (the per-session cap of 64 lives in the proxy service).
const PROXY_MAX_PER_PEER: usize = 128;
const PROXY_MAX_TOTAL: usize = 1024;
/// The last quarter of every budget belongs to peers below the class minimum.
const FILES_RESERVED_MIN: usize = 4;
const PROXY_RESERVED_MIN: usize = 16;
/// How often a refusal is counted in the journal after the first one for a (peer, reason) pair.
const REFUSAL_TRACE_INTERVAL: Duration = Duration::from_secs(10);
/// How long a refusal (its byte and the finish after it) may wait for a peer that takes nothing.
const REFUSAL_WRITE_LIMIT: Duration = Duration::from_secs(5);

const ACCEPT_ACCEPTED: u8 = 0;
const ACCEPT_BUSY: u8 = 1;
const ACCEPT_UNKNOWN_SERVICE: u8 = 2;

// --- a service stream through relays (docs/decisions/bulk-services-through-relay.md) ------------
//
// A pair linked only through relays has no stream of its own. The opener asks its neighbour on a
// relayed path to carry one: `RELAY_OUT_TAG`, the receiver's address, how many further relays may
// carry it. That relay opens onward — on its direct path to the receiver with `RELAY_IN_TAG`, or,
// with relays left, through a relay of its own in the same way — answers one status byte and copies
// bytes both ways; each hop keeps its own transport, retransmission and congestion control. Over the
// spliced stream the two ends run TLS with identity proofs (`omni_network::relayed_tls`), and the
// service's tag and answer travel inside it: the receiver learns the opener from its proof, never
// from a relay's word, and no relay reads or changes the service's bytes or learns which service it is.

/// "Carry a stream to that node for me" — to a relay.
pub(crate) const RELAY_OUT_TAG: [u8; 4] = *b"ORLO";
/// "A stream carried from someone; its TLS starts now" — the last relay to the receiver.
pub(crate) const RELAY_IN_TAG: [u8; 4] = *b"ORLI";
/// The receiver's address and how many further relays may carry the stream.
const RELAY_HEADER_LEN: usize = 20 + 1;
/// Most relays one stream goes through; bounds a loop of relays pointing at each other.
pub(crate) const MAX_RELAYS: u8 = 4;

/// How this node opens a stream toward a node for a relayed stream: on the direct path with
/// `RELAY_IN_TAG`, or through a relay with the relays left (see [`open_toward`]); the stream is
/// ready for the receiver's TLS.
pub(crate) type OnwardOpener =
    Arc<dyn Fn(MeshNodeAddress, u8) -> Pin<Box<dyn Future<Output = std::io::Result<BulkStream>> + Send>> + Send + Sync>;

/// Ask a relay (the stream `relay` opens to it) to carry a stream to `to`, with `relays_left`
/// further relays allowed; `Ok` once it answers that the stream is carried. Its refusal comes back
/// as the in-band busy error.
pub(crate) async fn open_through_relay(
    relay: impl Future<Output = std::io::Result<BulkStream>>,
    to: MeshNodeAddress,
    relays_left: u8,
) -> std::io::Result<BulkStream> {
    let mut stream = relay.await?;
    let mut request = RELAY_OUT_TAG.to_vec();
    request.extend_from_slice(to.as_bytes());
    request.push(relays_left);
    stream.send.write_all(&request).await?;
    let mut status = [0_u8; 1];
    stream.recv.read_exact(&mut status).await?;
    match status[0] {
        ACCEPT_ACCEPTED => Ok(stream),
        _ => Err(busy_error()),
    }
}

/// Open a stream toward `to` for a relayed stream: on the direct path (`direct`) introduced with
/// `RELAY_IN_TAG`; with no direct path and relays left, through a relay (`relay`).
pub(crate) async fn open_toward<F>(
    direct: impl Future<Output = std::io::Result<BulkStream>>,
    relay: impl FnOnce() -> F,
    to: MeshNodeAddress,
    relays_left: u8,
) -> std::io::Result<BulkStream>
where
    F: Future<Output = std::io::Result<BulkStream>>,
{
    match direct.await {
        Ok(mut stream) => {
            stream.send.write_all(&RELAY_IN_TAG).await?;
            Ok(stream)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected && relays_left > 0 => {
            open_through_relay(relay(), to, relays_left - 1).await
        }
        Err(error) => Err(error),
    }
}

/// Which shared budget a service draws its stream places from. Services of one class share its
/// places; different classes never take each other's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BulkBudgetClass {
    Files,
    Proxy,
}

/// The numbers a budget class enforces. Read at every admission so a test override applies to a
/// mesh that is already running.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BudgetLimits {
    per_peer: usize,
    total: usize,
    reserved_min: usize,
}

impl BulkBudgetClass {
    #[cfg(any(test, feature = "test-hooks"))]
    fn index(self) -> usize {
        match self {
            Self::Files => 0,
            Self::Proxy => 1,
        }
    }

    fn default_limits(self) -> BudgetLimits {
        match self {
            Self::Files => BudgetLimits {
                per_peer: DEFAULT_BULK_MAX_PER_PEER,
                total: DEFAULT_BULK_MAX_TOTAL,
                reserved_min: FILES_RESERVED_MIN,
            },
            Self::Proxy => BudgetLimits {
                per_peer: PROXY_MAX_PER_PEER,
                total: PROXY_MAX_TOTAL,
                reserved_min: PROXY_RESERVED_MIN,
            },
        }
    }

    fn limits(self) -> BudgetLimits {
        #[cfg(any(test, feature = "test-hooks"))]
        {
            if let Some(overridden) = BUDGET_OVERRIDES.lock().ok().and_then(|guard| guard.map(|all| all[self.index()])) {
                return overridden;
            }
        }
        self.default_limits()
    }

    /// The class's per-peer cap with no test override applied.
    pub fn max_per_peer(self) -> usize {
        self.default_limits().per_peer
    }

    /// The class's total cap with no test override applied.
    pub fn max_total(self) -> usize {
        self.default_limits().total
    }

    /// The number of streams a peer needs before it may take the reserved quarter.
    pub fn reserved_min(self) -> usize {
        self.default_limits().reserved_min
    }
}

#[cfg(any(test, feature = "test-hooks"))]
static BUDGET_OVERRIDES: std::sync::Mutex<Option<[BudgetLimits; 2]>> = std::sync::Mutex::new(None);

/// Lower one class's budget for a test (`docs/decisions/bulk-services.md`). Applies to meshes that
/// are already running; pair it with [`clear_bulk_budget_overrides_for_tests`] through a drop guard.
/// Only compiled for the crate's own tests and for `test-hooks` (omni-app's dev-dependencies).
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn override_bulk_budget_for_tests(class: BulkBudgetClass, per_peer: usize, total: usize, reserved_min: usize) {
    if let Ok(mut guard) = BUDGET_OVERRIDES.lock() {
        let all = guard.get_or_insert_with(|| {
            [BulkBudgetClass::Files.default_limits(), BulkBudgetClass::Proxy.default_limits()]
        });
        all[class.index()] = BudgetLimits { per_peer, total, reserved_min };
    }
}

/// Remove every test budget override.
#[cfg(any(test, feature = "test-hooks"))]
#[doc(hidden)]
pub fn clear_bulk_budget_overrides_for_tests() {
    if let Ok(mut guard) = BUDGET_OVERRIDES.lock() {
        *guard = None;
    }
}

/// The rules a bulk service sets for its own streams.
#[derive(Clone, Copy, Debug)]
pub struct BulkServiceRules {
    /// How long a read (or a write the peer takes nothing of) may wait before the stream fails;
    /// `None` = no bound (the proxy session answers for its streams).
    pub idle: Option<Duration>,
    /// The budget class whose places this service uses.
    pub budget: BulkBudgetClass,
    /// How long opening an outbound stream of this service may take.
    pub open_timeout: Duration,
    /// How long after the tag the handler has to see its first request (`established`).
    pub first_request: Duration,
}

impl BulkServiceRules {
    /// The file services' rules: 60 s idle, the files budget, 60 s to open, and 10 s to see the
    /// first request.
    pub fn file_like() -> Self {
        Self {
            idle: Some(DEFAULT_BULK_IDLE_LIMIT),
            budget: BulkBudgetClass::Files,
            open_timeout: DEFAULT_BULK_OPEN_TIMEOUT,
            first_request: FILE_FIRST_REQUEST,
        }
    }

    /// The exit proxy's rules: no idle limit (the proxy session answers for its streams), the proxy
    /// budget, a short opening deadline and 10 s to see the first request.
    pub fn proxy(open_timeout: Duration) -> Self {
        Self {
            idle: None,
            budget: BulkBudgetClass::Proxy,
            open_timeout,
            first_request: Duration::from_secs(10),
        }
    }
}

impl Default for BulkServiceRules {
    fn default() -> Self {
        Self::file_like()
    }
}

/// What an async bulk service's handler returns: a future that owns the stream and the peer.
pub type BulkServiceFuture = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;
/// An async bulk service handler: `(peer, stream) -> future`, run on the mesh runtime.
pub type AsyncBulkServiceHandler = Arc<dyn Fn(MeshNodeAddress, AsyncBulkStream) -> BulkServiceFuture + Send + Sync>;
/// A blocking bulk service handler: `(peer, stream)`, run on the bulk blocking pool.
pub type BlockingBulkServiceHandler = Arc<dyn Fn(MeshNodeAddress, BlockingBulkStream) + Send + Sync>;

/// The two handler kinds, kept apart by type so a blocking body can never run on the mesh runtime
/// and an async body can never take an OS thread from the bulk pool.
#[derive(Clone)]
pub enum BulkServiceHandler {
    Async(AsyncBulkServiceHandler),
    Blocking(BlockingBulkServiceHandler),
}

/// The first-request phase of an inbound handler stream, handed to the handler so it can declare the
/// request complete. Cloneable: a blocking handler can pass it into the serve function before it
/// gives the raw halves away.
#[derive(Clone)]
pub struct BulkEstablishment {
    opening: Arc<OpeningState>,
}

impl BulkEstablishment {
    /// The handler has read and validated its first request; the first-request deadline no longer
    /// applies.
    pub fn established(&self) {
        self.opening.established();
    }
}

/// A stream handed to an async handler. It behaves as the transport stream (`send`/`recv`) and
/// carries the `established()` declaration for the first-request deadline.
pub struct AsyncBulkStream {
    pub send: Box<dyn AsyncWrite + Send + Unpin>,
    pub recv: Box<dyn AsyncRead + Send + Unpin>,
    opening: Arc<OpeningState>,
}

impl AsyncBulkStream {
    fn new(stream: BulkStream, opening: Arc<OpeningState>) -> Self {
        Self { send: stream.send, recv: stream.recv, opening }
    }

    /// The handler has read and validated its first request; the first-request deadline no longer
    /// applies.
    pub fn established(&self) {
        self.opening.established();
    }

    /// The underlying transport stream, for code that only needs the halves.
    pub fn into_stream(self) -> BulkStream {
        BulkStream { send: self.send, recv: self.recv }
    }
}

impl std::fmt::Debug for AsyncBulkStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncBulkStream").finish_non_exhaustive()
    }
}

/// A stream handed to a blocking handler. The handler drives the transport halves on a runtime of
/// its own; `established` tells the transport the first request has arrived.
pub struct BlockingBulkStream {
    stream: BulkStream,
    opening: Arc<OpeningState>,
}

impl BlockingBulkStream {
    fn new(stream: BulkStream, opening: Arc<OpeningState>) -> Self {
        Self { stream, opening }
    }

    /// The handler has seen its first request; the first-request deadline no longer applies.
    pub fn established(&self) {
        self.opening.established();
    }

    /// A handle a serve function can keep after taking the raw halves.
    pub fn establishment(&self) -> BulkEstablishment {
        BulkEstablishment { opening: Arc::clone(&self.opening) }
    }

    /// The underlying stream for the handler's own runtime.
    pub fn into_stream(self) -> BulkStream {
        self.stream
    }
}

/// The streams of one service, with its rules and handler.
pub(crate) struct BulkService {
    pub(crate) rules: BulkServiceRules,
    handler: BulkServiceHandler,
}

impl BulkService {
    fn new(rules: BulkServiceRules, handler: BulkServiceHandler) -> Self {
        Self { rules, handler }
    }
}

/// Places of one budget class, shared by every service of that class.
struct BulkBudget {
    class: BulkBudgetClass,
    counts: Arc<Mutex<PeerCounts>>,
}

/// A stream's place in a budget, given back when the stream is done.
struct BudgetSlot {
    counts: Arc<Mutex<PeerCounts>>,
    peer: MeshNodeAddress,
}

impl BulkBudget {
    fn new(class: BulkBudgetClass) -> Self {
        Self { class, counts: Arc::new(Mutex::new(PeerCounts::default())) }
    }

    fn take(&self, peer: MeshNodeAddress) -> Option<BudgetSlot> {
        if self.counts.lock().take(self.class.limits(), peer) {
            Some(BudgetSlot { counts: Arc::clone(&self.counts), peer })
        } else {
            None
        }
    }
}

#[derive(Default)]
struct PeerCounts {
    per_peer: HashMap<MeshNodeAddress, usize>,
    total: usize,
}

impl PeerCounts {
    /// Take a place under `limits`; the last quarter of the total is out of reach of a peer at or
    /// above `reserved_min`.
    fn take(&mut self, limits: BudgetLimits, peer: MeshNodeAddress) -> bool {
        let mine = self.per_peer.get(&peer).copied().unwrap_or(0);
        if mine >= limits.per_peer || self.total >= limits.total {
            return false;
        }
        let reserved = limits.total / 4;
        let unreserved = limits.total - reserved;
        if mine >= limits.reserved_min && self.total >= unreserved {
            return false;
        }
        self.total += 1;
        self.per_peer.insert(peer, mine + 1);
        true
    }

    fn release(&mut self, peer: MeshNodeAddress) {
        self.total = self.total.saturating_sub(1);
        if let Some(count) = self.per_peer.get_mut(&peer) {
            *count -= 1;
            if *count == 0 {
                self.per_peer.remove(&peer);
            }
        }
    }
}

impl Drop for BudgetSlot {
    fn drop(&mut self) {
        self.counts.lock().release(self.peer);
    }
}

/// The streams still waiting for their tag, per peer and in all. Separate from the service budgets.
struct OpeningBudget {
    counts: Mutex<PeerCounts>,
}

impl OpeningBudget {
    fn new() -> Self {
        Self { counts: Mutex::new(PeerCounts::default()) }
    }

    fn take(&self, peer: MeshNodeAddress) -> Option<OpeningSlot<'_>> {
        // Reserved_min 1, not 0: with 0 the untouched last quarter (8 of 32) is out of reach of
        // every peer, so only 24 places are reachable. With 1 a peer holding no opening place may
        // take the reserve, which keeps the full 32 reachable across peers while still refusing a
        // peer that already holds one.
        let limits = BudgetLimits { per_peer: OPENING_MAX_PER_PEER, total: OPENING_MAX_TOTAL, reserved_min: 1 };
        if self.counts.lock().take(limits, peer) {
            Some(OpeningSlot { counts: &self.counts, peer })
        } else {
            None
        }
    }
}

struct OpeningSlot<'a> {
    counts: &'a Mutex<PeerCounts>,
    peer: MeshNodeAddress,
}

impl Drop for OpeningSlot<'_> {
    fn drop(&mut self) {
        self.counts.lock().release(self.peer);
    }
}

/// Why an inbound stream was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RefusalReason {
    TagTimeout,
    UnknownTag,
    OverBudget,
    FirstRequestTimeout,
    AcceptWriteTimeout,
    RefusalWriteTimeout,
    HandlerPanicked,
    Closed,
}

impl RefusalReason {
    fn trace_key(self) -> &'static str {
        match self {
            Self::TagTimeout => "bulk-pump/tag-timeout",
            Self::UnknownTag => "bulk-pump/unknown-tag",
            Self::OverBudget => "bulk-pump/over-budget",
            Self::FirstRequestTimeout => "bulk-pump/first-request-timeout",
            Self::AcceptWriteTimeout => "bulk-pump/accept-write-timeout",
            Self::RefusalWriteTimeout => "bulk-pump/refusal-write-timeout",
            Self::HandlerPanicked => "bulk-pump/handler-panicked",
            Self::Closed => "bulk-pump/closed",
        }
    }
}

/// A (peer, reason) pair whose later refusals are being counted until its aggregation window ends.
struct PendingRefusal {
    window_start: Instant,
    pending: usize,
    last_seen: Instant,
}

/// Refusals counted per (peer, reason): the first one is traced at once, later ones as a count every
/// [`REFUSAL_TRACE_INTERVAL`]. A peer opening streams in a loop cannot flood the journal. Pairs whose
/// window is over are flushed and pruned, and every pending count is flushed when the mesh stops, so
/// the map cannot grow without bound and no count is lost.
#[derive(Default)]
struct RefusalLog {
    state: Mutex<RefusalState>,
    #[cfg(test)]
    counted: Mutex<HashMap<RefusalReason, usize>>,
    /// Aggregated counts that reached the trace (test-only: the trace sink is off in tests).
    #[cfg(test)]
    traced: Mutex<Vec<(RefusalReason, usize)>>,
}

#[derive(Default)]
struct RefusalState {
    entries: HashMap<(MeshNodeAddress, RefusalReason), PendingRefusal>,
    last_prune: Option<Instant>,
}

impl RefusalLog {
    fn note(&self, peer: MeshNodeAddress, reason: RefusalReason) {
        let now = Instant::now();
        #[cfg(test)]
        {
            *self.counted.lock().entry(reason).or_insert(0) += 1;
        }
        let mut state = self.state.lock();
        match state.entries.get_mut(&(peer, reason)) {
            None => {
                omni_network::diag_trace(reason.trace_key(), &format!("peer={peer:?}"));
                state.entries.insert((peer, reason), PendingRefusal { window_start: now, pending: 0, last_seen: now });
            }
            Some(entry) => {
                entry.pending += 1;
                entry.last_seen = now;
                if entry.window_start.elapsed() >= REFUSAL_TRACE_INTERVAL {
                    let count = entry.pending;
                    entry.pending = 0;
                    entry.window_start = now;
                    self.trace_count(peer, reason, count);
                }
            }
        }
        if state.last_prune.is_none_or(|at| now.saturating_duration_since(at) >= REFUSAL_TRACE_INTERVAL) {
            state.last_prune = Some(now);
            let trace = |peer, reason, count| self.trace_count(peer, reason, count);
            Self::prune_older_than(&mut state, now, REFUSAL_TRACE_INTERVAL, &trace);
        }
    }

    fn trace_count(&self, peer: MeshNodeAddress, reason: RefusalReason, count: usize) {
        #[cfg(test)]
        self.traced.lock().push((reason, count));
        omni_network::diag_trace(reason.trace_key(), &format!("peer={peer:?} count={count}"));
    }

    /// Trace and drop every pair whose last refusal is older than `max_age`; a pending count is not
    /// lost. Shared with the test-only direct call so the pruning path is the production one.
    fn prune_older_than(state: &mut RefusalState, now: Instant, max_age: Duration, trace: &dyn Fn(MeshNodeAddress, RefusalReason, usize)) {
        let stale: Vec<_> = state
            .entries
            .iter()
            .filter(|(_, entry)| now.saturating_duration_since(entry.last_seen) >= max_age)
            .map(|(key, entry)| (*key, entry.pending))
            .collect();
        for ((peer, reason), pending) in stale {
            if pending > 0 {
                trace(peer, reason, pending);
            }
            state.entries.remove(&(peer, reason));
        }
    }

    /// Trace every pending aggregated count and drop all pairs; called when the mesh stops.
    fn flush(&self) {
        let mut state = self.state.lock();
        for ((peer, reason), entry) in state.entries.drain() {
            if entry.pending > 0 {
                self.trace_count(peer, reason, entry.pending);
            }
        }
        state.last_prune = None;
    }

    #[cfg(test)]
    fn total(&self, reason: RefusalReason) -> usize {
        self.counted.lock().get(&reason).copied().unwrap_or(0)
    }

    #[cfg(test)]
    fn entry_count(&self) -> usize {
        self.state.lock().entries.len()
    }

    #[cfg(test)]
    fn traced_counts(&self, reason: RefusalReason) -> Vec<usize> {
        self.traced.lock().iter().filter(|(why, _)| *why == reason).map(|(_, count)| *count).collect()
    }
}

/// Panic messages of handlers, counted like refusals so a handler that panics in a loop is summed.
#[derive(Default)]
struct PanicLog {
    last: Mutex<Option<(Instant, usize)>>,
}

impl PanicLog {
    fn note(&self, message: &str) {
        let mut last = self.last.lock();
        match last.as_mut() {
            None => {
                omni_network::diag_trace(RefusalReason::HandlerPanicked.trace_key(), &format!("panic={message}"));
                *last = Some((Instant::now(), 0));
            }
            Some((at, pending)) => {
                *pending += 1;
                if at.elapsed() >= REFUSAL_TRACE_INTERVAL {
                    let count = *pending;
                    *pending = 0;
                    *at = Instant::now();
                    omni_network::diag_trace(RefusalReason::HandlerPanicked.trace_key(), &format!("count={count} panic={message}"));
                }
            }
        }
    }
}

/// Wakes the halves of a stream that are parked on it (shutdown, first-request expiry).
#[derive(Default)]
struct WakeSet {
    wakers: Mutex<Vec<Waker>>,
}

impl WakeSet {
    fn register(&self, waker: &Waker) {
        let mut wakers = self.wakers.lock();
        if !wakers.iter().any(|known| known.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }

    fn wake_all(&self) {
        let wakers = std::mem::take(&mut *self.wakers.lock());
        for waker in wakers {
            waker.wake();
        }
    }
}

/// Set when the mesh stops: every live stream fails its next read or write at once. A stream holds
/// one `Notify` registration (its `StopGate`), removed when the gate is dropped; nothing is added to
/// a shared list on each poll, so a long-lived stream does not grow anything.
pub(crate) struct StopSignal {
    closed: AtomicBool,
    notify: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

impl StopSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            closed: AtomicBool::new(false),
            notify: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            waiters: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// How many stop gates hold a registration right now (test-only: the `Notify` waiter list is
    /// private, so the gates count themselves).
    #[cfg(test)]
    fn waiters_for_tests(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }
}

const OPENING: u8 = 0;
const ESTABLISHED: u8 = 1;
const EXPIRED: u8 = 2;

/// The first-request phase of an inbound stream, shared by both halves, the handler and the
/// inbound task. `established()` moves it out of the phase; the task's deadline moves it to
/// `EXPIRED` only while it is still opening.
struct OpeningState {
    phase: AtomicU8,
    wakers: WakeSet,
    on_expire: Arc<dyn Fn() + Send + Sync>,
}

impl OpeningState {
    fn new(on_expire: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self { phase: AtomicU8::new(OPENING), wakers: WakeSet::default(), on_expire })
    }

    fn established(&self) {
        let _ = self.phase.compare_exchange(OPENING, ESTABLISHED, Ordering::SeqCst, Ordering::SeqCst);
    }

    fn is_expired(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == EXPIRED
    }

    /// Move the phase to `EXPIRED` only if the handler has not established it; trace the refusal
    /// and wake both halves. Returns whether the deadline won.
    fn expire_if_opening(&self) -> bool {
        if self.phase.compare_exchange(OPENING, EXPIRED, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            (self.on_expire)();
            self.wakers.wake_all();
            true
        } else {
            false
        }
    }

    fn register(&self, waker: &Waker) {
        self.wakers.register(waker);
    }
}

fn stopped_error() -> std::io::Error {
    std::io::Error::other("the mesh runtime stopped")
}

fn first_request_timeout_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "the handler saw no first request in time")
}

/// The services registered on a mesh, their budgets, the opening budget and the tasks of the
/// inbound streams. `shutdown` closes admission, fails every live stream and aborts every task.
pub(crate) struct BulkServices {
    by_tag: Mutex<HashMap<[u8; 4], Arc<BulkService>>>,
    files_budget: BulkBudget,
    proxy_budget: BulkBudget,
    opening: OpeningBudget,
    closed: AtomicBool,
    stop: Arc<StopSignal>,
    refusals: RefusalLog,
    panics: PanicLog,
    mesh_tasks: Mutex<JoinSet<()>>,
    blocking_tasks: Mutex<JoinSet<()>>,
    /// Blocking service handlers run here (it is dropped in `shutdown`, never on drop of the struct).
    blocking: Mutex<Option<tokio::runtime::Runtime>>,
    blocking_handle: tokio::runtime::Handle,
    /// How this node, as a relay, opens onward. Set once by the runtime when its links exist;
    /// without it a relay request is refused.
    onward: std::sync::OnceLock<OnwardOpener>,
    /// The owner's limit on what we carry for strangers.
    carry_limit: std::sync::OnceLock<Arc<omni_network::CarryLimit>>,
    /// Our node key: the receiver's end of a relayed stream's TLS proves it. Without it a relayed
    /// stream is refused.
    identity: std::sync::OnceLock<ed25519_dalek::SigningKey>,
}

impl Default for BulkServices {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkServices {
    pub(crate) fn new() -> Self {
        let blocking = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(DEFAULT_BULK_BLOCKING_THREADS)
            .thread_name("omni-bulk-blocking")
            .enable_all()
            .build()
            .expect("the bulk blocking runtime");
        let blocking_handle = blocking.handle().clone();
        Self {
            by_tag: Mutex::new(HashMap::new()),
            files_budget: BulkBudget::new(BulkBudgetClass::Files),
            proxy_budget: BulkBudget::new(BulkBudgetClass::Proxy),
            opening: OpeningBudget::new(),
            closed: AtomicBool::new(false),
            stop: StopSignal::new(),
            refusals: RefusalLog::default(),
            panics: PanicLog::default(),
            mesh_tasks: Mutex::new(JoinSet::new()),
            blocking_tasks: Mutex::new(JoinSet::new()),
            blocking: Mutex::new(Some(blocking)),
            blocking_handle,
            onward: std::sync::OnceLock::new(),
            carry_limit: std::sync::OnceLock::new(),
            identity: std::sync::OnceLock::new(),
        }
    }

    /// Let this node take and carry relayed streams: `identity` is our node key, `onward` opens a
    /// stream toward a node.
    pub(crate) fn set_relaying(&self, identity: ed25519_dalek::SigningKey, onward: OnwardOpener) {
        let _ = self.identity.set(identity);
        let _ = self.onward.set(onward);
    }

    /// Keep the streams carried for strangers to `limit`.
    pub(crate) fn set_carry_limit(&self, limit: Arc<omni_network::CarryLimit>) {
        let _ = self.carry_limit.set(limit);
    }

    /// Our node key, once set.
    pub(crate) fn identity(&self) -> Option<&ed25519_dalek::SigningKey> {
        self.identity.get()
    }

    pub(crate) fn register(&self, tag: [u8; 4], rules: BulkServiceRules, handler: BulkServiceHandler) {
        self.by_tag.lock().insert(tag, Arc::new(BulkService::new(rules, handler)));
    }

    pub(crate) fn get(&self, tag: &[u8; 4]) -> Option<Arc<BulkService>> {
        self.by_tag.lock().get(tag).cloned()
    }

    pub(crate) fn stop_signal(&self) -> Arc<StopSignal> {
        Arc::clone(&self.stop)
    }

    fn budget(&self, class: BulkBudgetClass) -> &BulkBudget {
        match class {
            BulkBudgetClass::Files => &self.files_budget,
            BulkBudgetClass::Proxy => &self.proxy_budget,
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn note_refusal(&self, peer: MeshNodeAddress, reason: RefusalReason) {
        self.refusals.note(peer, reason);
    }

    /// Run one inbound stream as a tracked task: `shutdown` aborts it, and its handler is never
    /// started once the services are closed.
    pub(crate) fn spawn_inbound(self: &Arc<Self>, peer: MeshNodeAddress, stream: BulkStream, timers: tokio::runtime::Handle) {
        let mut tasks = self.mesh_tasks.lock();
        if self.is_closed() {
            self.note_refusal(peer, RefusalReason::Closed);
            return;
        }
        let services = Arc::clone(self);
        tasks.spawn(async move {
            handle_inbound(peer, stream, &services, &timers).await;
        });
    }

    /// Start the async handler of a stream whose tag and places are taken, as a tracked task.
    fn spawn_async_handler(&self, tag: [u8; 4], fut: BulkServiceFuture) {
        let mut tasks = self.mesh_tasks.lock();
        if self.is_closed() {
            omni_network::diag_trace(RefusalReason::Closed.trace_key(), &format!("tag={tag:?}"));
            return;
        }
        tasks.spawn(fut);
    }

    /// Run a blocking handler on the bulk pool through `spawn_blocking`; its panic is re-raised in
    /// the tracked task so `reap` traces it with the panic message.
    fn spawn_blocking_handler(
        &self,
        tag: [u8; 4],
        peer: MeshNodeAddress,
        handler: BlockingBulkServiceHandler,
        stream: BlockingBulkStream,
        slot: BudgetSlot,
        opening: Arc<OpeningState>,
        first_request: Duration,
    ) {
        let mut tasks = self.blocking_tasks.lock();
        if self.is_closed() {
            omni_network::diag_trace(RefusalReason::Closed.trace_key(), &format!("tag={tag:?}"));
            return;
        }
        let running = async move {
            let join = tokio::task::spawn_blocking(move || handler(peer, stream));
            tokio::pin!(join);
            let deadline = tokio::time::sleep(first_request);
            tokio::pin!(deadline);
            let result = tokio::select! {
                biased;
                result = &mut join => result,
                _ = &mut deadline => {
                    // The deadline closes the stream (the next read or write fails); the body keeps
                    // its budget place until it actually returns, so a body that ignores its own
                    // errors cannot oversubscribe the blocking pool. A panic after the deadline is
                    // still re-raised and traced below.
                    opening.expire_if_opening();
                    join.await
                }
            };
            drop(slot);
            match result {
                Ok(()) => {}
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => {}
            }
        };
        tasks.spawn_on(running, &self.blocking_handle);
    }

    /// Reap finished tasks and trace the ones whose handler panicked; returns how many panicked.
    pub(crate) fn reap(&self) -> usize {
        let mut panics = 0;
        {
            let mut tasks = self.mesh_tasks.lock();
            while let Some(result) = tasks.try_join_next() {
                panics += self.log_join(result);
            }
        }
        {
            let mut tasks = self.blocking_tasks.lock();
            while let Some(result) = tasks.try_join_next() {
                panics += self.log_join(result);
            }
        }
        panics
    }

    fn log_join(&self, result: Result<(), tokio::task::JoinError>) -> usize {
        match result {
            Ok(()) => 0,
            Err(error) if error.is_panic() => {
                self.panics.note(&panic_message(error));
                1
            }
            Err(_) => 0,
        }
    }

    /// Close admission, fail every live stream (both halves of both handler kinds) and abort every
    /// inbound task, tag readers included. No handler starts after this.
    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.stop.close();
        self.refusals.flush();
        self.mesh_tasks.lock().abort_all();
        self.blocking_tasks.lock().abort_all();
        if let Some(runtime) = self.blocking.lock().take() {
            runtime.shutdown_background();
        }
    }

    #[cfg(test)]
    fn refusal_count(&self, reason: RefusalReason) -> usize {
        self.refusals.total(reason)
    }
}

fn panic_message(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic".to_string()
    }
}

impl Drop for BulkServices {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A wrapper that fails as soon as the mesh stops, and wakes a parked read or write when it does.
/// Its `Notify` registration lives in the future it owns, so it is removed with the gate and never
/// accumulates per poll.
struct StopGate<R> {
    inner: R,
    stop: Arc<StopSignal>,
    notified: Pin<Box<tokio::sync::futures::OwnedNotified>>,
}

impl<R> StopGate<R> {
    fn new(inner: R, stop: Arc<StopSignal>) -> Self {
        #[cfg(test)]
        stop.waiters.fetch_add(1, Ordering::SeqCst);
        let notified = Box::pin(Arc::clone(&stop.notify).notified_owned());
        Self { inner, stop, notified }
    }

    /// Register first, then read the flag. `close()` sets the flag before notifying, so a close that
    /// races this poll either is seen here or wakes the registration just made — never lost.
    fn stopped(&mut self, cx: &mut Context<'_>) -> bool {
        if self.notified.as_mut().poll(cx).is_ready() {
            return true;
        }
        self.stop.is_closed()
    }
}

impl<R> Drop for StopGate<R> {
    fn drop(&mut self) {
        #[cfg(test)]
        self.stop.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for StopGate<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.stopped(cx) {
            return Poll::Ready(Err(stopped_error()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<R: AsyncWrite + Unpin> AsyncWrite for StopGate<R> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        if this.stopped(cx) {
            return Poll::Ready(Err(stopped_error()));
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.stopped(cx) {
            return Poll::Ready(Err(stopped_error()));
        }
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.stopped(cx) {
            return Poll::Ready(Err(stopped_error()));
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// A half that fails its I/O once the inbound task has declared the first-request deadline expired.
/// It registers its waker so the expiry wakes a parked read or write at once.
struct OpeningLimited<R> {
    inner: R,
    state: Arc<OpeningState>,
}

impl<R> OpeningLimited<R> {
    fn new(inner: R, state: Arc<OpeningState>) -> Self {
        Self { inner, state }
    }

    fn bounded<T>(&mut self, cx: &mut Context<'_>, polled: Poll<std::io::Result<T>>) -> Poll<std::io::Result<T>> {
        if self.state.is_expired() {
            return Poll::Ready(Err(first_request_timeout_error()));
        }
        if polled.is_pending() {
            self.state.register(cx.waker());
            if self.state.is_expired() {
                return Poll::Ready(Err(first_request_timeout_error()));
            }
        }
        polled
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for OpeningLimited<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        this.bounded(cx, polled)
    }
}

impl<R: AsyncWrite + Unpin> AsyncWrite for OpeningLimited<R> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.bounded(cx, polled)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_flush(cx);
        this.bounded(cx, polled)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.bounded(cx, polled)
    }
}

/// A reader that fails with `TimedOut` when a read waits `limit` without a byte — or a write,
/// flush or shutdown waits `limit` without the peer taking any. The wait counts from when a read
/// starts waiting, not from the last byte.
pub(crate) struct IdleLimited<R> {
    inner: R,
    limit: Duration,
    timers: tokio::runtime::Handle,
    waiting: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<R> IdleLimited<R> {
    pub(crate) fn new(inner: R, limit: Duration, timers: tokio::runtime::Handle) -> Self {
        Self { inner, limit, timers, waiting: None }
    }

    /// `polled` as it is when ready; when pending, pending until `limit` runs out, then `TimedOut`.
    fn bounded<T>(&mut self, cx: &mut Context<'_>, polled: Poll<std::io::Result<T>>, what: &'static str) -> Poll<std::io::Result<T>> {
        match polled {
            Poll::Ready(result) => {
                self.waiting = None;
                Poll::Ready(result)
            }
            Poll::Pending => {
                let (limit, timers) = (self.limit, &self.timers);
                let sleep = self.waiting.get_or_insert_with(|| {
                    let _on = timers.enter();
                    Box::pin(tokio::time::sleep(limit))
                });
                match sleep.as_mut().poll(cx) {
                    Poll::Ready(()) => {
                        self.waiting = None;
                        Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, what)))
                    }
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for IdleLimited<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_read(cx, buf);
        this.bounded(cx, polled, "the peer sent nothing on the bulk stream")
    }
}

impl<R: AsyncWrite + Unpin> AsyncWrite for IdleLimited<R> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.bounded(cx, polled, "the peer took nothing of the bulk stream")
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_flush(cx);
        this.bounded(cx, polled, "the peer took nothing of the bulk stream")
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_shutdown(cx);
        this.bounded(cx, polled, "the peer took nothing of the bulk stream")
    }
}

/// The in-band answer to a tag, consumed on the opener's first read or awaited explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AcceptState {
    Pending,
    Accepted,
    Busy,
    Unknown,
    /// The receiver closed before it answered.
    Closed,
}

fn accept_state_for(byte: u8) -> AcceptState {
    match byte {
        ACCEPT_ACCEPTED => AcceptState::Accepted,
        ACCEPT_BUSY => AcceptState::Busy,
        ACCEPT_UNKNOWN_SERVICE => AcceptState::Unknown,
        _ => AcceptState::Unknown,
    }
}

fn invalid_accept_byte(byte: u8) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bulk accept byte {byte}"))
}

/// The accept byte of an outbound stream, shared between the gate on the receive half (which reads
/// the byte before payload) and an explicit waiter (which reaches it before the first payload read).
/// Both read through the same lock, so the byte is consumed exactly once.
struct AcceptChannel {
    reader: Mutex<Box<dyn AsyncRead + Send + Unpin>>,
    answer: Mutex<AcceptState>,
    wakers: WakeSet,
}

impl AcceptChannel {
    fn new(reader: Box<dyn AsyncRead + Send + Unpin>) -> Arc<Self> {
        Arc::new(Self {
            reader: Mutex::new(reader),
            answer: Mutex::new(AcceptState::Pending),
            wakers: WakeSet::default(),
        })
    }

    fn state(&self) -> AcceptState {
        *self.answer.lock()
    }

    /// Publish the answer unless one is already settled, and wake every waiter.
    fn settle(&self, state: AcceptState) {
        let mut answer = self.answer.lock();
        if *answer != AcceptState::Pending {
            return;
        }
        *answer = state;
        drop(answer);
        self.wakers.wake_all();
    }

    /// Read exactly the accept byte once; `Ready(Ok(()))` means the answer is settled.
    fn poll_accept_byte(&self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let mut reader = self.reader.lock();
        // Another poller may have settled the answer between our state check and this lock; never
        // take the payload byte as the accept byte.
        if self.state() != AcceptState::Pending {
            return Poll::Ready(Ok(()));
        }
        let mut one = [0_u8; 1];
        let mut byte = ReadBuf::new(&mut one);
        match Pin::new(&mut *reader).poll_read(cx, &mut byte) {
            Poll::Pending => {
                drop(reader);
                self.wakers.register(cx.waker());
                // A settlement that raced the registration is not lost: the caller re-reads state.
                if self.state() != AcceptState::Pending {
                    cx.waker().wake_by_ref();
                }
                Poll::Pending
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Ready(Ok(())) => {
                let (state, invalid) = match byte.filled() {
                    [] => (AcceptState::Closed, None),
                    [value, ..] => (accept_state_for(*value), (*value != ACCEPT_UNKNOWN_SERVICE).then_some(*value)),
                };
                // Settle before releasing the reader: a second poller must not take the next byte
                // (payload) as the accept byte in the gap.
                self.settle(state);
                drop(reader);
                match state {
                    AcceptState::Unknown => match invalid {
                        Some(value) => Poll::Ready(Err(invalid_accept_byte(value))),
                        None => Poll::Ready(Ok(())),
                    },
                    _ => Poll::Ready(Ok(())),
                }
            }
        }
    }

    /// Drive the answer to a settled state.
    fn poll_answer(&self, cx: &mut Context<'_>) -> Poll<std::io::Result<AcceptState>> {
        loop {
            match self.state() {
                AcceptState::Pending => match self.poll_accept_byte(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(())) => continue,
                },
                settled => return Poll::Ready(Ok(settled)),
            }
        }
    }

    fn poll_payload(&self, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let mut reader = self.reader.lock();
        Pin::new(&mut *reader).poll_read(cx, buf)
    }
}

/// Reads the receiver's accept byte before the payload: accepted (0) is transparent, busy (1) and
/// unknown service (2) become distinct errors, and end-of-stream before the byte ends the stream.
/// Plain `AsyncRead` semantics: a read of `buf` first consumes the accept byte on the opener's
/// behalf, then fills `buf`; a zero-length read behaves like any other empty read.
struct AcceptGate {
    channel: Arc<AcceptChannel>,
}

/// The wait for an outbound stream's in-band accept byte. Pollable on any tokio runtime and bounded
/// by the service's open timeout; a receiver that never answers becomes an error that says so.
pub struct BulkAcceptedWaiter {
    channel: Arc<AcceptChannel>,
    timeout: Duration,
    deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl BulkAcceptedWaiter {
    fn new(channel: Arc<AcceptChannel>, timeout: Duration) -> Self {
        Self { channel, timeout, deadline: None }
    }
}

impl Future for BulkAcceptedWaiter {
    type Output = std::io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        match this.channel.poll_answer(cx) {
            Poll::Pending => {}
            Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
            Poll::Ready(Ok(AcceptState::Accepted)) => return Poll::Ready(Ok(())),
            Poll::Ready(Ok(AcceptState::Busy)) => return Poll::Ready(Err(busy_error())),
            Poll::Ready(Ok(AcceptState::Unknown)) => return Poll::Ready(Err(unknown_service_error())),
            Poll::Ready(Ok(AcceptState::Closed)) => return Poll::Ready(Err(closed_before_accepting_error())),
            Poll::Ready(Ok(AcceptState::Pending)) => unreachable!("poll_answer only settles"),
        }
        let timeout = this.timeout;
        let deadline = this.deadline.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        match deadline.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(receiver_did_not_answer(timeout))),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn receiver_did_not_answer(timeout: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("the receiver did not answer the bulk open within {timeout:?}"),
    )
}

/// The exit proxy had no free place for the stream.
#[derive(Debug)]
pub struct BulkBusy;
impl std::fmt::Display for BulkBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the bulk service has no free place")
    }
}
impl std::error::Error for BulkBusy {}

/// The peer has no service for the tag.
#[derive(Debug)]
pub struct BulkUnknownService;
impl std::fmt::Display for BulkUnknownService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the peer has no service for the bulk tag")
    }
}
impl std::error::Error for BulkUnknownService {}

/// Whether `error` is the in-band "busy" answer to a bulk open.
pub fn is_bulk_busy(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<BulkBusy>())
}

/// Whether `error` is the in-band "unknown service" answer to a bulk open.
pub fn is_bulk_unknown_service(error: &std::io::Error) -> bool {
    error.get_ref().is_some_and(|inner| inner.is::<BulkUnknownService>())
}

fn busy_error() -> std::io::Error {
    std::io::Error::other(BulkBusy)
}

fn unknown_service_error() -> std::io::Error {
    std::io::Error::other(BulkUnknownService)
}

fn closed_before_accepting_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "the bulk stream closed before the accept byte")
}

impl AsyncRead for AcceptGate {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let this = &mut *self;
        if buf.remaining() == 0 {
            // Plain `AsyncRead` semantics: an empty read fills nothing and consumes nothing.
            return Poll::Ready(Ok(()));
        }
        loop {
            match this.channel.state() {
                AcceptState::Accepted => return this.channel.poll_payload(cx, buf),
                AcceptState::Busy => return Poll::Ready(Err(busy_error())),
                AcceptState::Unknown => return Poll::Ready(Err(unknown_service_error())),
                AcceptState::Closed => return Poll::Ready(Ok(())),
                AcceptState::Pending => match this.channel.poll_answer(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Ready(Ok(_)) => continue,
                },
            }
        }
    }
}

/// The other end stopped taking bytes (it dropped its read half). quinn reports this as a connection
/// reset, the TCP hop as a broken pipe.
fn peer_stopped_taking(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe)
}

/// Answer a refused inbound stream in band and finish the send half before dropping it, so the byte
/// arrives instead of a reset. Bounded by [`REFUSAL_WRITE_LIMIT`]: a peer that takes nothing of the
/// answer must not hold the stream (and the task) for good. Returns whether the byte was finished;
/// on a write failure or a timeout the opener is gone or stuck and the stream is dropped.
async fn refuse_stream(send: &mut Box<dyn AsyncWrite + Send + Unpin>, byte: u8) -> bool {
    let answered = async {
        send.write_all(&[byte]).await?;
        send.shutdown().await
    };
    tokio::time::timeout(REFUSAL_WRITE_LIMIT, answered).await.is_ok_and(|result| result.is_ok())
}

/// An opened outbound stream of a service: the ordered halves with the service's rules applied, plus
/// the explicit wait for the receiver's in-band answer. The answer is consumed on the first payload
/// read if `accepted` is never awaited, so a caller that does not care still works.
pub struct OpenedBulkStream {
    pub send: Box<dyn AsyncWrite + Send + Unpin>,
    pub recv: Box<dyn AsyncRead + Send + Unpin>,
    accept: Arc<AcceptChannel>,
    open_timeout: Duration,
}

impl OpenedBulkStream {
    /// Wait for the receiver's answer to the tag before the first payload read. Bounded by the
    /// service's open timeout; on timeout the error says the receiver did not answer.
    pub async fn accepted(&mut self) -> std::io::Result<()> {
        self.accept_waiter().await
    }

    /// The answer wait as a standalone future, for callers that hand the halves elsewhere.
    pub fn accept_waiter(&self) -> BulkAcceptedWaiter {
        BulkAcceptedWaiter::new(Arc::clone(&self.accept), self.open_timeout)
    }

    /// The halves alone, with the answer consumed on the first read.
    pub fn into_stream(self) -> BulkStream {
        BulkStream { send: self.send, recv: self.recv }
    }
}

impl std::fmt::Debug for OpenedBulkStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenedBulkStream").finish_non_exhaustive()
    }
}

/// One outbound stream of a service: the opening deadline bounds the handover and the tag write,
/// the answer gate consumes the receiver's byte on the first read, and the idle rule bounds both
/// halves.
pub(crate) async fn open_bounded<F>(
    opening: F,
    preface: &[u8],
    rules: &BulkServiceRules,
    timers: &tokio::runtime::Handle,
    stop: Arc<StopSignal>,
) -> std::io::Result<OpenedBulkStream>
where
    F: Future<Output = std::io::Result<BulkStream>>,
{
    let stream = tokio::time::timeout(rules.open_timeout, async {
        let mut stream = opening.await?;
        // A receiver with no free place may answer and stop taking before the preface is written: its
        // answer waits on the receive half, and the opener must see it, not "stopped by peer".
        match stream.send.write_all(preface).await {
            Err(error) if !peer_stopped_taking(&error) => return Err(error),
            _ => {}
        }
        Ok::<BulkStream, std::io::Error>(stream)
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, format!("no bulk stream within {:?}", rules.open_timeout)))??;

    let BulkStream { send, recv } = stream;
    let accept = AcceptChannel::new(recv);
    let recv: Box<dyn AsyncRead + Send + Unpin> = Box::new(AcceptGate { channel: Arc::clone(&accept) });
    let recv: Box<dyn AsyncRead + Send + Unpin> = match rules.idle {
        Some(limit) => Box::new(IdleLimited::new(recv, limit, timers.clone())),
        None => recv,
    };
    let recv = Box::new(StopGate::new(recv, Arc::clone(&stop)));
    let send: Box<dyn AsyncWrite + Send + Unpin> = match rules.idle {
        Some(limit) => Box::new(IdleLimited::new(send, limit, timers.clone())),
        None => send,
    };
    let send = Box::new(StopGate::new(send, stop));
    Ok(OpenedBulkStream { send, recv, accept, open_timeout: rules.open_timeout })
}

/// How long a relay waits for its onward stream (the whole chain behind it) before answering busy.
const RELAY_ONWARD_LIMIT: Duration = Duration::from_secs(30);

/// The relay's part: read whom the opener wants, take a files place for the opener, open onward,
/// answer the status byte and copy both ways until either side ends. The bytes are the two ends' TLS.
async fn relay_stream(opener: MeshNodeAddress, mut stream: BulkStream, services: &Arc<BulkServices>) {
    let mut header = [0_u8; RELAY_HEADER_LEN];
    match tokio::time::timeout(BULK_TAG_READ_LIMIT, stream.recv.read_exact(&mut header)).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => return,
        Err(_) => {
            services.note_refusal(opener, RefusalReason::TagTimeout);
            return;
        }
    }
    let mut to = [0_u8; 20];
    to.copy_from_slice(&header[..20]);
    let to = MeshNodeAddress::from_bytes(to);
    let relays_left = header[20].min(MAX_RELAYS - 1);
    let refuse = |why: &str| omni_network::diag_trace("bulk/relay-refused", &format!("from={opener} to={to} why={why}"));
    // A carried stream holds a files place of the opener's here, like any stream it opens to us.
    let slot = services.budget(BulkBudgetClass::Files).take(opener);
    let onward = match (slot.is_some(), services.onward.get()) {
        (false, _) => {
            services.note_refusal(opener, RefusalReason::OverBudget);
            Err("over_budget")
        }
        (true, None) => Err("no_opener"),
        (true, Some(open)) => match tokio::time::timeout(RELAY_ONWARD_LIMIT, open(to, relays_left)).await {
            Ok(Ok(onward)) => Ok(onward),
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::PermissionDenied => Err("relaying_off"),
            Ok(Err(error)) if is_bulk_busy(&error) => Err("busy_further"),
            Ok(Err(_)) => Err("no_path"),
            Err(_) => Err("open_timeout"),
        },
    };
    let mut onward = match onward {
        Ok(onward) => onward,
        Err(why) => {
            refuse(why);
            if !refuse_stream(&mut stream.send, ACCEPT_BUSY).await {
                services.note_refusal(opener, RefusalReason::RefusalWriteTimeout);
            }
            return;
        }
    };
    if stream.send.write_all(&[ACCEPT_ACCEPTED]).await.is_err() {
        let _ = onward.send.shutdown().await;
        return;
    }
    omni_network::diag_trace("bulk/relay", &format!("from={opener} to={to} relays_left={relays_left} open"));
    let started = Instant::now();
    let BulkStream { send: mut to_opener, recv: from_opener } = stream;
    let BulkStream { send: mut to_receiver, recv: from_receiver } = onward;
    let limit = services.carry_limit.get().cloned().unwrap_or_default();
    let mut from_opener = omni_network::LimitedRead::new(from_opener, Arc::clone(&limit), opener, to);
    let mut from_receiver = omni_network::LimitedRead::new(from_receiver, limit, opener, to);
    // Each direction ends on its own: a sender that finishes its half (a file sender does) must not
    // cut the receiver's answers that are still on their way back.
    let forward = async {
        let copied = tokio::io::copy(&mut from_opener, &mut to_receiver).await;
        let _ = to_receiver.shutdown().await;
        copied
    };
    let backward = async {
        let copied = tokio::io::copy(&mut from_receiver, &mut to_opener).await;
        let _ = to_opener.shutdown().await;
        copied
    };
    let (forward, backward) = tokio::join!(forward, backward);
    drop(slot);
    omni_network::diag_trace(
        "bulk/relay",
        &format!(
            "from={opener} to={to} closed after={}ms forward={} backward={}",
            started.elapsed().as_millis(),
            forward.map_or_else(|e| format!("error:{e}"), |n| n.to_string()),
            backward.map_or_else(|e| format!("error:{e}"), |n| n.to_string()),
        ),
    );
}

/// One inbound stream: take an opening place, read the tag within [`BULK_TAG_READ_LIMIT`], answer
/// it in band, take the service budget's place, apply the idle and first-request rules and start the
/// handler under its type. Every refusal is traced with its reason.
pub(crate) async fn handle_inbound(
    peer: MeshNodeAddress,
    mut stream: BulkStream,
    services: &Arc<BulkServices>,
    timers: &tokio::runtime::Handle,
) {
    let Some(opening) = services.opening.take(peer) else {
        services.note_refusal(peer, RefusalReason::OverBudget);
        if !refuse_stream(&mut stream.send, ACCEPT_BUSY).await {
            services.note_refusal(peer, RefusalReason::RefusalWriteTimeout);
        }
        return;
    };
    let mut tag = [0_u8; 4];
    match tokio::time::timeout(BULK_TAG_READ_LIMIT, stream.recv.read_exact(&mut tag)).await {
        Ok(Ok(_)) => {}
        Ok(Err(_)) => return,
        Err(_) => {
            services.note_refusal(peer, RefusalReason::TagTimeout);
            return;
        }
    }
    let mut peer = peer;
    if tag == RELAY_OUT_TAG {
        drop(opening);
        relay_stream(peer, stream, services).await;
        return;
    }
    if tag == RELAY_IN_TAG {
        // The opening place stays taken through the handshake: it is the relay's, and bounds how
        // many handshakes it can make us run at once.
        let Some(identity) = services.identity() else {
            services.note_refusal(peer, RefusalReason::UnknownTag);
            return;
        };
        let via = peer;
        let (opener, mut secured) = match omni_network::relayed_tls::secure_as_receiver(stream, identity).await {
            Ok(secured) => secured,
            Err(error) => {
                omni_network::diag_trace("bulk/relayed-in", &format!("via={via} refused why={error}"));
                return;
            }
        };
        match tokio::time::timeout(BULK_TAG_READ_LIMIT, secured.recv.read_exact(&mut tag)).await {
            Ok(Ok(_)) => {}
            Ok(Err(_)) => return,
            Err(_) => {
                services.note_refusal(opener, RefusalReason::TagTimeout);
                return;
            }
        }
        omni_network::diag_trace("bulk/relayed-in", &format!("via={via} from={opener} tag={tag:?}"));
        // From here on the stream is the opener's, as proven: its budget, its handler, and the
        // answer byte inside its TLS.
        peer = opener;
        stream = secured;
    }
    drop(opening);
    let Some(service) = services.get(&tag) else {
        services.note_refusal(peer, RefusalReason::UnknownTag);
        if !refuse_stream(&mut stream.send, ACCEPT_UNKNOWN_SERVICE).await {
            services.note_refusal(peer, RefusalReason::RefusalWriteTimeout);
        }
        return;
    };
    let budget = services.budget(service.rules.budget);
    let Some(slot) = budget.take(peer) else {
        services.note_refusal(peer, RefusalReason::OverBudget);
        if !refuse_stream(&mut stream.send, ACCEPT_BUSY).await {
            services.note_refusal(peer, RefusalReason::RefusalWriteTimeout);
        }
        return;
    };
    let first_request = service.rules.first_request;
    // The accept byte is written here, before any handler byte can be queued. It is bounded by the
    // service's first-request deadline: one byte fits a fresh stream's window, but a peer that grants
    // no credit must not hold the place and this task for good. A failed write is not always a
    // refusal: a one-way opener (a file sender that writes its frames and finishes) may already have
    // dropped its read half, so our send half is stopped while its frames still wait in our receive
    // half. Dropping the stream here lost them (an empty file's only frame). On that error the
    // handler still runs; its own writes, if any, fail through its error path. Any other write
    // failure, or a timeout, means the stream is gone or stuck, so it is closed and the place drops.
    match tokio::time::timeout(first_request, stream.send.write_all(&[ACCEPT_ACCEPTED])).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if peer_stopped_taking(&error) => {}
        Ok(Err(_)) => return,
        Err(_) => {
            services.note_refusal(peer, RefusalReason::AcceptWriteTimeout);
            return;
        }
    }

    let state = {
        let weak = Arc::downgrade(services);
        OpeningState::new(Arc::new(move || {
            if let Some(services) = weak.upgrade() {
                services.note_refusal(peer, RefusalReason::FirstRequestTimeout);
            }
        }))
    };
    let stream = guard_handler_stream(stream, service.rules, timers, Arc::clone(&services.stop), Arc::clone(&state));

    match &service.handler {
        BulkServiceHandler::Async(handler) => {
            let handler = Arc::clone(handler);
            let stream = AsyncBulkStream::new(stream, Arc::clone(&state));
            let running = Box::pin(async move {
                let mut running = handler(peer, stream);
                let deadline = tokio::time::sleep(first_request);
                tokio::pin!(deadline);
                tokio::select! {
                    biased;
                    _ = &mut running => {}
                    _ = &mut deadline => {
                        // An async handler that has not seen its first request by the deadline is
                        // cancelled: dropping its future frees the stream and the place at once,
                        // even when it is parked on a future that never becomes ready. One that
                        // established just in time simply runs on. A blocking body keeps its place
                        // instead (below), so a body that ignores its own errors cannot
                        // oversubscribe the pool.
                        if !state.expire_if_opening() {
                            running.await;
                        }
                    }
                }
                drop(slot);
            });
            services.spawn_async_handler(tag, running);
        }
        BulkServiceHandler::Blocking(handler) => {
            let handler = Arc::clone(handler);
            let blocking = BlockingBulkStream::new(stream, Arc::clone(&state));
            services.spawn_blocking_handler(tag, peer, handler, blocking, slot, state, first_request);
        }
    }
}

/// Apply the stop gate, the idle rule (when any) and the first-request guard to a handler stream.
fn guard_handler_stream(
    stream: BulkStream,
    rules: BulkServiceRules,
    timers: &tokio::runtime::Handle,
    stop: Arc<StopSignal>,
    opening: Arc<OpeningState>,
) -> BulkStream {
    let BulkStream { send, recv } = stream;

    let recv: Box<dyn AsyncRead + Send + Unpin> = Box::new(OpeningLimited::new(recv, Arc::clone(&opening)));
    let recv: Box<dyn AsyncRead + Send + Unpin> = match rules.idle {
        Some(limit) => Box::new(IdleLimited::new(recv, limit, timers.clone())),
        None => recv,
    };
    let recv = Box::new(StopGate::new(recv, Arc::clone(&stop)));

    let send: Box<dyn AsyncWrite + Send + Unpin> = Box::new(OpeningLimited::new(send, opening));
    let send: Box<dyn AsyncWrite + Send + Unpin> = match rules.idle {
        Some(limit) => Box::new(IdleLimited::new(send, limit, timers.clone())),
        None => send,
    };
    let send = Box::new(StopGate::new(send, stop));

    BulkStream { send, recv }
}

/// Budget overrides are global; the crate's tests (including the ones in `lib.rs`) run in parallel,
/// so every test that changes a budget takes turns.
#[cfg(test)]
pub(crate) static BUDGET_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub(crate) async fn budget_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    BUDGET_TEST_LOCK.lock().await
}

#[cfg(test)]
pub(crate) fn budget_test_lock_blocking() -> tokio::sync::MutexGuard<'static, ()> {
    BUDGET_TEST_LOCK.blocking_lock()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use tokio::sync::mpsc;

    async fn test_lock() -> tokio::sync::MutexGuard<'static, ()> {
        budget_test_lock().await
    }

    fn duplex_streams() -> (BulkStream, BulkStream) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (a_recv, a_send) = tokio::io::split(a);
        let (b_recv, b_send) = tokio::io::split(b);
        (
            BulkStream { send: Box::new(a_send), recv: Box::new(a_recv) },
            BulkStream { send: Box::new(b_send), recv: Box::new(b_recv) },
        )
    }

    fn registry_with(tag: [u8; 4], rules: BulkServiceRules, handler: BulkServiceHandler) -> Arc<BulkServices> {
        let services = Arc::new(BulkServices::default());
        services.register(tag, rules, handler);
        services
    }

    fn async_handler<F>(handler: F) -> BulkServiceHandler
    where
        F: Fn(MeshNodeAddress, AsyncBulkStream) -> BulkServiceFuture + Send + Sync + 'static,
    {
        BulkServiceHandler::Async(Arc::new(handler))
    }

    fn rules(budget: BulkBudgetClass, idle: Option<Duration>, first_request: Duration) -> BulkServiceRules {
        BulkServiceRules { idle, budget, open_timeout: Duration::from_secs(5), first_request }
    }

    /// A stream whose peer sends nothing fails its read after the limit; one that sends goes on.
    #[tokio::test(start_paused = true)]
    async fn a_silent_bulk_stream_fails_its_read_after_the_limit() {
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut limited = IdleLimited::new(reader, Duration::from_secs(60), tokio::runtime::Handle::current());
        let mut byte = [0u8; 1];
        tokio::io::AsyncWriteExt::write_all(&mut writer, b"x").await.unwrap();
        assert_eq!(limited.read(&mut byte).await.unwrap(), 1);
        let error = limited.read(&mut byte).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    /// A write the peer takes nothing of fails after the limit; one it takes goes through.
    #[tokio::test(start_paused = true)]
    async fn a_write_the_peer_does_not_take_fails_after_the_limit() {
        let (writer, mut reader) = tokio::io::duplex(8);
        let mut limited = IdleLimited::new(writer, Duration::from_secs(60), tokio::runtime::Handle::current());
        limited.write_all(b"12345678").await.unwrap();
        let mut taken = [0u8; 8];
        reader.read_exact(&mut taken).await.unwrap();
        limited.write_all(b"12345678").await.unwrap();
        let error = limited.write_all(b"more than fits").await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    /// A tag no service registered is closed, the opener reads the unknown-service byte, and no
    /// handler runs.
    #[tokio::test]
    async fn an_unknown_tag_gives_the_opener_the_unknown_service_error() {
        let _lock = test_lock().await;
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&ran);
        let services = registry_with(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let (near, far) = duplex_streams();
        let mut opened = open_bounded(
            async move { Ok(near) },
            b"ZZZZ",
            &BulkServiceRules::file_like(),
            &handle,
            services.stop_signal(),
        )
        .await
        .unwrap();
        tokio::spawn({
            let services = Arc::clone(&services);
            let handle = handle.clone();
            async move { handle_inbound(MeshNodeAddress::from_bytes([1; 20]), far, &services, &handle).await }
        });
        let mut byte = [0_u8; 1];
        let error = opened.recv.read(&mut byte).await.unwrap_err();
        assert!(is_bulk_unknown_service(&error), "the opener sees the unknown-service answer: {error}");
        assert_eq!(ran.load(Ordering::SeqCst), 0, "no handler for an unknown tag");
        assert_eq!(services.refusal_count(RefusalReason::UnknownTag), 1);
    }

    /// A busy answer reaches the opener as a distinct error, not as payload.
    #[tokio::test]
    async fn a_busy_answer_gives_the_opener_the_busy_error() {
        let _lock = test_lock().await;
        let services = Arc::new(BulkServices::default());
        override_bulk_budget_for_tests(BulkBudgetClass::Files, 1, 0, 0);
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(|_peer, _stream| Box::pin(async {})),
        );
        let handle = tokio::runtime::Handle::current();
        let (near, far) = duplex_streams();
        let mut opened = open_bounded(
            async move { Ok(near) },
            b"AAAA",
            &BulkServiceRules::file_like(),
            &handle,
            services.stop_signal(),
        )
        .await
        .unwrap();
        tokio::spawn({
            let services = Arc::clone(&services);
            let handle = handle.clone();
            async move { handle_inbound(MeshNodeAddress::from_bytes([1; 20]), far, &services, &handle).await }
        });
        let mut byte = [0_u8; 1];
        let error = opened.recv.read(&mut byte).await.unwrap_err();
        clear_bulk_budget_overrides_for_tests();
        assert!(is_bulk_busy(&error), "the opener sees the busy answer: {error}");
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1);
    }

    /// The crate's tests run in parallel; budget overrides are global.
    fn budget_override_guard(class: BulkBudgetClass, per_peer: usize, total: usize, reserved_min: usize) -> impl Drop {
        override_bulk_budget_for_tests(class, per_peer, total, reserved_min);
        struct Guard;
        impl Drop for Guard {
            fn drop(&mut self) {
                clear_bulk_budget_overrides_for_tests();
            }
        }
        Guard
    }

    /// A service's over-cap stream is refused by the shared budget; the refusal is counted, so the
    /// test cannot pass before the over-cap stream would have reached the handler.
    #[tokio::test]
    async fn a_service_at_its_cap_does_not_block_another_service() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 1, 8, 0);
        let releases = Arc::new(tokio::sync::Semaphore::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        for (tag, budget) in [(*b"AAAA", BulkBudgetClass::Files), (*b"OEXS", BulkBudgetClass::Proxy)] {
            let started = Arc::clone(&started);
            let releases = Arc::clone(&releases);
            services.register(
                tag,
                rules(budget, None, Duration::from_secs(10)),
                async_handler(move |_peer, _stream| {
                    let started = Arc::clone(&started);
                    let releases = Arc::clone(&releases);
                    Box::pin(async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        let _ = releases.acquire().await;
                    })
                }),
            );
        }
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut a1, a1_in) = duplex_streams();
        a1.send.write_all(b"AAAA").await.unwrap();
        let (mut a2, a2_in) = duplex_streams();
        a2.send.write_all(b"AAAA").await.unwrap();
        let (mut b1, b1_in) = duplex_streams();
        b1.send.write_all(b"OEXS").await.unwrap();

        let first = tokio::spawn({
            let services = Arc::clone(&services);
            let handle = handle.clone();
            async move { handle_inbound(peer, a1_in, &services, &handle).await }
        });
        for _ in 0..50 {
            if started.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        let second = tokio::spawn({
            let services = Arc::clone(&services);
            let handle = handle.clone();
            async move { handle_inbound(peer, a2_in, &services, &handle).await }
        });
        let other = tokio::spawn({
            let services = Arc::clone(&services);
            let handle = handle.clone();
            async move { handle_inbound(peer, b1_in, &services, &handle).await }
        });
        for _ in 0..50 {
            if started.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 2, "A's second stream is refused, B's first runs");
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1, "A at its per-peer cap was refused");
        releases.add_permits(2);
        first.await.unwrap();
        other.await.unwrap();
        second.await.unwrap();
        assert_eq!(started.load(Ordering::SeqCst), 2, "the over-cap stream never reached A's handler");
    }

    /// The per-peer cap refuses the next stream while the total still has free places.
    #[tokio::test]
    async fn the_per_peer_cap_refuses_while_the_total_is_free() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 2, 16, 0);
        let releases = Arc::new(tokio::sync::Semaphore::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        let started_handler = Arc::clone(&started);
        let releases_handler = Arc::clone(&releases);
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let started = Arc::clone(&started_handler);
                let releases = Arc::clone(&releases_handler);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = releases.acquire().await;
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let mut senders = Vec::new();
        for tag in [b"AAAA", b"AAAA"] {
            let (mut sender, incoming) = duplex_streams();
            sender.send.write_all(tag).await.unwrap();
            services.spawn_inbound(peer, incoming, handle.clone());
            senders.push(sender);
        }
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 2);
        let (mut third, third_in) = duplex_streams();
        third.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(peer, third_in, handle.clone());
        let mut byte = [0_u8; 1];
        let error = tokio::time::timeout(Duration::from_secs(2), third.recv.read(&mut byte)).await;
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1);
        assert!(error.is_ok(), "the refused stream is answered");
        releases.add_permits(2);
    }

    /// The total cap refuses a fresh peer while its own per-peer places are free.
    #[tokio::test]
    async fn the_total_cap_refuses_even_a_fresh_peer() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 4, 2, 0);
        let releases = Arc::new(tokio::sync::Semaphore::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        let started_handler = Arc::clone(&started);
        let releases_handler = Arc::clone(&releases);
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let started = Arc::clone(&started_handler);
                let releases = Arc::clone(&releases_handler);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _ = releases.acquire().await;
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let mut senders = Vec::new();
        for peer_index in 0_u8..2 {
            let peer = MeshNodeAddress::from_bytes([peer_index + 1; 20]);
            let (mut sender, incoming) = duplex_streams();
            sender.send.write_all(b"AAAA").await.unwrap();
            services.spawn_inbound(peer, incoming, handle.clone());
            senders.push(sender);
        }
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 2, "the total is spent");
        let fresh = MeshNodeAddress::from_bytes([9; 20]);
        let (mut sender, incoming) = duplex_streams();
        sender.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(fresh, incoming, handle.clone());
        let mut byte = [0_u8; 1];
        let _ = tokio::time::timeout(Duration::from_secs(2), sender.recv.read(&mut byte)).await;
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1, "a fresh peer is refused at the total");
        releases.add_permits(2);
    }

    /// A full files budget does not refuse a proxy stream: the two classes never take each other's
    /// places.
    #[tokio::test]
    async fn a_full_files_budget_does_not_refuse_the_proxy_budget() {
        let _lock = test_lock().await;
        let _files = budget_override_guard(BulkBudgetClass::Files, 1, 1, 0);
        let releases = Arc::new(tokio::sync::Semaphore::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"OATT",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler({
                let releases = Arc::clone(&releases);
                move |_peer, _stream| {
                    let releases = Arc::clone(&releases);
                    Box::pin(async move {
                        let _ = releases.acquire().await;
                    })
                }
            }),
        );
        services.register(
            *b"OEXS",
            rules(BulkBudgetClass::Proxy, None, Duration::from_secs(10)),
            async_handler({
                let started = Arc::clone(&started);
                move |_peer, _stream| {
                    let started = Arc::clone(&started);
                    Box::pin(async move {
                        started.fetch_add(1, Ordering::SeqCst);
                    })
                }
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut file, file_in) = duplex_streams();
        file.send.write_all(b"OATT").await.unwrap();
        services.spawn_inbound(peer, file_in, handle.clone());
        let (mut proxy, proxy_in) = duplex_streams();
        proxy.send.write_all(b"OEXS").await.unwrap();
        services.spawn_inbound(peer, proxy_in, handle.clone());
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 1, "the proxy stream ran while files were full");
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 0);
        releases.add_permits(1);
    }

    /// The last quarter of a budget is reserved for a peer below the class minimum.
    #[tokio::test]
    async fn the_reserve_lets_a_small_peer_in_when_a_greedy_peer_filled_the_rest() {
        let _lock = test_lock().await;
        // Four places, so the last one is reserved for a peer under the minimum of one.
        let _budget = budget_override_guard(BulkBudgetClass::Files, 4, 4, 1);
        let releases = Arc::new(tokio::sync::Semaphore::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler({
                let started = Arc::clone(&started);
                let releases = Arc::clone(&releases);
                move |_peer, _stream| {
                    let started = Arc::clone(&started);
                    let releases = Arc::clone(&releases);
                    Box::pin(async move {
                        started.fetch_add(1, Ordering::SeqCst);
                        let _ = releases.acquire().await;
                    })
                }
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let greedy = MeshNodeAddress::from_bytes([1; 20]);
        let mut senders = Vec::new();
        for _ in 0..3 {
            let (mut sender, incoming) = duplex_streams();
            sender.send.write_all(b"AAAA").await.unwrap();
            services.spawn_inbound(greedy, incoming, handle.clone());
            senders.push(sender);
        }
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) == 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        // The greedy peer holds three of the four places; the last one is reserved for a peer below
        // the minimum of one. The fresh peer gets it, the greedy peer's fourth stream does not.
        let (mut greedy_fourth, greedy_fourth_in) = duplex_streams();
        greedy_fourth.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(greedy, greedy_fourth_in, handle.clone());
        let small = MeshNodeAddress::from_bytes([2; 20]);
        let (mut small_first, small_first_in) = duplex_streams();
        small_first.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(small, small_first_in, handle.clone());
        for _ in 0..200 {
            if started.load(Ordering::SeqCst) >= 4 {
                break;
            }
            tokio::task::yield_now().await;
        }
        senders.push(greedy_fourth);
        senders.push(small_first);
        assert_eq!(started.load(Ordering::SeqCst), 4, "the reserve let the small peer in");
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1, "the greedy peer was refused at the reserve");
        // WHICH peer was refused: the answer byte goes to the greedy fourth, not to the small peer.
        let mut byte = [0_u8; 1];
        let greedy_answer = tokio::time::timeout(Duration::from_secs(2), senders[3].recv.read(&mut byte))
            .await
            .expect("the refused stream is answered instead of hanging")
            .expect("the greedy peer's answer");
        assert_eq!(greedy_answer, 1, "the greedy peer's fourth stream is answered");
        assert_eq!(byte[0], 1, "the greedy peer's fourth stream gets busy, not a place");
        let small_answer = tokio::time::timeout(Duration::from_secs(2), senders[4].recv.read(&mut byte))
            .await
            .expect("the admitted stream is answered instead of hanging")
            .expect("the small peer's answer");
        assert_eq!(small_answer, 1, "the small peer's first stream is answered");
        assert_eq!(byte[0], 0, "the small peer's first stream is accepted");
        releases.add_permits(4);
    }

    /// The idle rule is the service's: the proxy (`OEXS`, `None`) keeps a silent stream past the
    /// file services' 60 s limit (`OCNT`). Both handlers park on their second read first.
    #[tokio::test(start_paused = true)]
    async fn a_service_without_an_idle_rule_keeps_a_silent_stream_open() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (no_idle_tx, mut no_idle_rx) = mpsc::channel(1);
        let (idle_tx, mut idle_rx) = mpsc::channel(1);
        let (no_idle_parked_tx, mut no_idle_parked_rx) = mpsc::channel(1);
        let (idle_parked_tx, mut idle_parked_rx) = mpsc::channel(1);
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"OEXS",
            rules(BulkBudgetClass::Proxy, None, Duration::from_secs(10)),
            async_handler(move |_peer, mut stream| {
                let tx = no_idle_tx.clone();
                let parked = no_idle_parked_tx.clone();
                Box::pin(async move {
                    let mut byte = [0u8; 1];
                    let _ = stream.recv.read(&mut byte).await;
                    stream.established();
                    let _ = parked.send(()).await;
                    let result = stream.recv.read(&mut byte).await;
                    let _ = tx.send(result.map(|_| ()).map_err(|error| error.kind())).await;
                })
            }),
        );
        services.register(
            *b"OCNT",
            rules(BulkBudgetClass::Files, Some(Duration::from_secs(60)), Duration::from_secs(60)),
            async_handler(move |_peer, mut stream| {
                let tx = idle_tx.clone();
                let parked = idle_parked_tx.clone();
                Box::pin(async move {
                    let mut byte = [0u8; 1];
                    let _ = stream.recv.read(&mut byte).await;
                    stream.established();
                    let _ = parked.send(()).await;
                    let result = stream.recv.read(&mut byte).await;
                    let _ = tx.send(result.map(|_| ()).map_err(|error| error.kind())).await;
                })
            }),
        );
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut none, none_in) = duplex_streams();
        none.send.write_all(b"OEXS").await.unwrap();
        none.send.write_all(b"x").await.unwrap();
        let (mut some, some_in) = duplex_streams();
        some.send.write_all(b"OCNT").await.unwrap();
        some.send.write_all(b"x").await.unwrap();

        services.spawn_inbound(peer, none_in, handle.clone());
        services.spawn_inbound(peer, some_in, handle.clone());
        no_idle_parked_rx.recv().await.expect("the unbounded handler is parked");
        idle_parked_rx.recv().await.expect("the bounded handler is parked");
        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;
        let bounded = idle_rx.recv().await.expect("the bounded service reports");
        assert_eq!(bounded, Err(std::io::ErrorKind::TimedOut));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert!(no_idle_rx.try_recv().is_err(), "the unbounded service's stream is still open");
    }

    /// A peer that sends `OEXS` plus one byte of the session id and stalls is closed at the
    /// first-request deadline: the deadline covers the whole first request, not its first byte.
    #[tokio::test(start_paused = true)]
    async fn a_stream_with_a_partial_first_request_is_closed_at_the_deadline() {
        let _lock = test_lock().await;
        let (established_tx, mut established_rx) = mpsc::channel(1);
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"OEXS",
            rules(BulkBudgetClass::Proxy, None, Duration::from_secs(10)),
            async_handler(move |_peer, mut stream| {
                let established_tx = established_tx.clone();
                Box::pin(async move {
                    let mut session_id = [0_u8; 8];
                    if stream.recv.read_exact(&mut session_id).await.is_ok() {
                        stream.established();
                        let _ = established_tx.send(()).await;
                    }
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut sender, incoming) = duplex_streams();
        sender.send.write_all(b"OEXS").await.unwrap();
        sender.send.write_all(&[0xAB]).await.unwrap();
        services.spawn_inbound(peer, incoming, handle.clone());
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        assert_eq!(services.refusal_count(RefusalReason::FirstRequestTimeout), 1);
        assert!(established_rx.try_recv().is_err(), "the handler never completed the first request");
        // The accept byte then end-of-stream: the deadline closed the stream.
        let mut byte = [0_u8; 1];
        tokio::time::timeout(Duration::from_secs(5), sender.recv.read(&mut byte))
            .await
            .expect("the closed stream reports instead of hanging")
            .expect("the accept byte");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), sender.recv.read(&mut byte))
                .await
                .expect("the closed stream reports instead of hanging")
                .expect("a read on the closed stream"),
            0,
            "the stream is closed after the first-request deadline"
        );
    }

    /// Once the handler declares the first request complete, the deadline no longer applies: a
    /// silent proxy stream stays open past it.
    #[tokio::test(start_paused = true)]
    async fn an_established_stream_is_not_closed_at_the_first_request_deadline() {
        let _lock = test_lock().await;
        let (established_tx, mut established_rx) = mpsc::channel(1);
        let (result_tx, mut result_rx) = mpsc::channel(1);
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"OEXS",
            rules(BulkBudgetClass::Proxy, None, Duration::from_secs(10)),
            async_handler(move |_peer, mut stream| {
                let established_tx = established_tx.clone();
                let result_tx = result_tx.clone();
                Box::pin(async move {
                    let mut session_id = [0_u8; 8];
                    stream.recv.read_exact(&mut session_id).await.expect("the first request");
                    stream.established();
                    let _ = established_tx.send(()).await;
                    let mut byte = [0_u8; 1];
                    let result = stream.recv.read(&mut byte).await.map_err(|error| error.kind());
                    let _ = result_tx.send(result).await;
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut sender, incoming) = duplex_streams();
        sender.send.write_all(b"OEXS").await.unwrap();
        sender.send.write_all(&[0_u8; 8]).await.unwrap();
        services.spawn_inbound(peer, incoming, handle.clone());
        established_rx.recv().await.expect("the handler established the stream");
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::task::yield_now().await;
        sender.send.write_all(b"z").await.unwrap();
        let result = result_rx.recv().await.expect("the handler reports its read");
        assert_eq!(result, Ok(1), "an established stream is not cut by the first-request deadline");
    }

    /// Outbound opening honours the service's open deadline.
    #[tokio::test(start_paused = true)]
    async fn outbound_open_honours_the_service_open_timeout() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let rules = BulkServiceRules { open_timeout: Duration::from_secs(5), ..BulkServiceRules::file_like() };
        let opening = tokio::spawn({
            let handle = handle.clone();
            let stop = StopSignal::new();
            async move {
                open_bounded(
                    std::future::pending::<std::io::Result<BulkStream>>(),
                    b"SLOW",
                    &rules,
                    &handle,
                    stop,
                )
                .await
            }
        });
        let watchdog = tokio::spawn(async move { tokio::time::timeout(Duration::from_secs(30), opening).await });
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        let opening = watchdog.await.expect("the watchdog task ran");
        let error = opening
            .expect("open_bounded must be bounded by the service's open timeout")
            .unwrap()
            .expect_err("no stream within the deadline");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    /// Outbound opening writes the service's tag as the first four bytes; the accept byte is
    /// transparent to the opener.
    #[tokio::test]
    async fn outbound_open_writes_the_service_tag() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let rules = BulkServiceRules::file_like();
        let (near, mut far) = duplex_streams();
        let opened = open_bounded(async move { Ok(near) }, b"TAGG", &rules, &handle, StopSignal::new()).await.unwrap();
        let mut tag = [0_u8; 4];
        far.recv.read_exact(&mut tag).await.unwrap();
        assert_eq!(&tag, b"TAGG");
        far.send.write_all(&[ACCEPT_ACCEPTED]).await.unwrap();
        far.send.write_all(b"ok").await.unwrap();
        let mut got = [0u8; 2];
        let mut opened = opened;
        opened.recv.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ok");
    }

    /// The explicit accept wait resolves as soon as the receiver writes its accept byte, without
    /// waiting for its handler or for end-of-stream.
    #[tokio::test]
    async fn accepted_resolves_on_the_byte_while_the_receiver_stays_silent() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (near, mut far) = duplex_streams();
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &BulkServiceRules::file_like(), &handle, StopSignal::new())
            .await
            .unwrap();
        far.send.write_all(&[ACCEPT_ACCEPTED]).await.unwrap();
        tokio::time::timeout(Duration::from_millis(500), opened.accepted())
            .await
            .expect("the accept byte resolves promptly, not at the receiver's end")
            .expect("the receiver accepted");
        // The receiver is still open and silent here; the opener was not held by it.
        drop(far);
    }

    /// End-of-stream before the accept byte is an error, not an empty acceptance.
    #[tokio::test]
    async fn accepted_errors_when_the_receiver_closes_before_answering() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (near, mut far) = duplex_streams();
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &BulkServiceRules::file_like(), &handle, StopSignal::new())
            .await
            .unwrap();
        far.send.shutdown().await.unwrap();
        drop(far);
        let error = tokio::time::timeout(Duration::from_millis(500), opened.accepted())
            .await
            .expect("the closed stream resolves instead of hanging")
            .expect_err("closed before the accept byte");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// A busy answer is the distinct busy error from the explicit accept wait.
    #[tokio::test]
    async fn accepted_reports_busy() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (near, mut far) = duplex_streams();
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &BulkServiceRules::file_like(), &handle, StopSignal::new())
            .await
            .unwrap();
        far.send.write_all(&[ACCEPT_BUSY]).await.unwrap();
        let error = opened.accepted().await.expect_err("busy is an error");
        assert!(is_bulk_busy(&error), "the accept wait surfaces the busy answer: {error}");
    }

    /// A receiver that refused and stopped taking before the tag was written is still busy, not a
    /// failed open: the opener waits and tries again only on "busy".
    #[tokio::test]
    async fn a_busy_answer_is_seen_when_the_tag_could_not_be_written() {
        struct Stopped;
        impl AsyncWrite for Stopped {
            fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<std::io::Result<usize>> {
                Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "sending stopped by peer: error 0")))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (near, mut far) = duplex_streams();
        far.send.write_all(&[ACCEPT_BUSY]).await.unwrap();
        let near = BulkStream { send: Box::new(Stopped), recv: near.recv };
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &BulkServiceRules::file_like(), &handle, StopSignal::new())
            .await
            .expect("the answer is still to be read");
        let error = opened.accepted().await.expect_err("busy is an error");
        assert!(is_bulk_busy(&error), "{error}");
    }

    /// The explicit accept wait leaves the payload after the accept byte intact for a normal read.
    #[tokio::test]
    async fn a_payload_byte_after_acceptance_is_read_normally_after_accepted() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let (near, mut far) = duplex_streams();
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &BulkServiceRules::file_like(), &handle, StopSignal::new())
            .await
            .unwrap();
        far.send.write_all(&[ACCEPT_ACCEPTED]).await.unwrap();
        far.send.write_all(b"hi").await.unwrap();
        opened.accepted().await.expect("the receiver accepted");
        let mut got = [0_u8; 2];
        opened.recv.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hi", "the accept wait did not eat the payload");
    }

    /// A receiver that never answers is bounded by the service's open timeout, and the error says
    /// the receiver did not answer.
    #[tokio::test(start_paused = true)]
    async fn accepted_times_out_when_the_receiver_does_not_answer() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let rules = BulkServiceRules { open_timeout: Duration::from_secs(5), ..BulkServiceRules::file_like() };
        let (near, _far) = duplex_streams();
        let mut opened = open_bounded(async move { Ok(near) }, b"TAGG", &rules, &handle, StopSignal::new())
            .await
            .unwrap();
        let error = opened.accepted().await.expect_err("no answer arrives");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("did not answer"), "{error}");
    }

    /// Shutdown aborts a stream still waiting for its tag: the tag arriving afterwards starts no
    /// handler.
    #[tokio::test]
    async fn shutdown_aborts_a_stream_waiting_for_its_tag_and_no_handler_starts_after() {
        let _lock = test_lock().await;
        let ran = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&ran);
        let services = registry_with(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    seen.fetch_add(1, Ordering::SeqCst);
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut sender, incoming) = duplex_streams();
        services.spawn_inbound(peer, incoming, handle.clone());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        services.shutdown();
        let _ = sender.send.write_all(b"AAAA").await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert_eq!(ran.load(Ordering::SeqCst), 0, "no handler starts after shutdown");
    }

    /// A blocking handler parked in a read returns an error promptly after shutdown, and leaves
    /// through its error path.
    #[test]
    fn a_blocking_handler_parked_in_a_read_leaves_after_shutdown() {
        let _lock = budget_test_lock_blocking();
        let (tx, rx) = std::sync::mpsc::channel();
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"BLK1",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            BulkServiceHandler::Blocking(Arc::new(move |_peer, bulk| {
                let stream = bulk.into_stream();
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let mut recv = stream.recv;
                let mut byte = [0u8; 1];
                // The production path: the handler drives the guarded halves on its own runtime.
                let _ = tx.send(rt.block_on(recv.read(&mut byte)).map_err(|error| error.kind()));
            })),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let handle = runtime.handle().clone();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut sender, incoming) = duplex_streams();
        runtime.block_on(async {
            sender.send.write_all(b"BLK1").await.unwrap();
            services.spawn_inbound(peer, incoming, handle.clone());
            // Let the blocking handler reach its parked read.
            tokio::time::sleep(Duration::from_millis(200)).await;
            services.shutdown();
        });
        let result = rx.recv_timeout(Duration::from_secs(5)).expect("the blocking handler leaves after shutdown");
        assert!(result.is_err(), "the parked read fails after shutdown: {result:?}");
    }

    /// A panicking handler gives back its budget place and the panic is reaped and traced with its
    /// message, not swallowed.
    #[tokio::test]
    async fn a_panicking_handler_releases_its_places_and_is_traced() {
        let _lock = test_lock().await;
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = Arc::clone(&calls);
        let services = registry_with(
            *b"PANI",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let calls = Arc::clone(&handler_calls);
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        panic!("the first bulk handler panics");
                    }
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut first, first_in) = duplex_streams();
        first.send.write_all(b"PANI").await.unwrap();
        services.spawn_inbound(peer, first_in, handle.clone());
        let mut panics = 0;
        for _ in 0..200 {
            tokio::task::yield_now().await;
            panics += services.reap();
            if panics > 0 {
                break;
            }
        }
        assert!(panics > 0, "the handler's JoinError is reaped and traced");
        let (mut second, second_in) = duplex_streams();
        second.send.write_all(b"PANI").await.unwrap();
        services.spawn_inbound(peer, second_in, handle.clone());
        for _ in 0..200 {
            if calls.load(Ordering::SeqCst) == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the panicking handler's place is free again");
    }

    /// Blocking handlers run on the bulk plane's own blocking pool: two of them run at the same time
    /// while an async handler also runs. A single worker thread could not park two blocking bodies.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_services_use_the_bulk_blocking_pool() {
        let _lock = test_lock().await;
        let (both_tx, mut both_rx) = mpsc::channel::<()>(2);
        let (async_tx, mut async_rx) = mpsc::channel::<()>(1);
        let services = Arc::new(BulkServices::default());
        for tag in [*b"BLK1", *b"BLK2"] {
            let both_tx = both_tx.clone();
            services.register(
                tag,
                rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
                BulkServiceHandler::Blocking(Arc::new(move |_peer, bulk| {
                    let _ = both_tx.try_send(());
                    let stream = bulk.into_stream();
                    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                    let mut recv = stream.recv;
                    let mut byte = [0u8; 1];
                    // Park on the stream until the test shuts the mesh down.
                    let _ = rt.block_on(recv.read(&mut byte));
                })),
            );
        }
        services.register(
            *b"ASY1",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |_peer, _stream| {
                let async_tx = async_tx.clone();
                Box::pin(async move {
                    let _ = async_tx.send(()).await;
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        for tag in [b"BLK1", b"BLK2"] {
            let (mut sender, incoming) = duplex_streams();
            sender.send.write_all(tag).await.unwrap();
            services.spawn_inbound(peer, incoming, handle.clone());
            // Keep the sender alive so the handler's read stays parked.
            std::mem::forget(sender);
        }
        let (mut asynchronous, async_in) = duplex_streams();
        asynchronous.send.write_all(b"ASY1").await.unwrap();
        services.spawn_inbound(peer, async_in, handle.clone());
        tokio::time::timeout(Duration::from_secs(5), both_rx.recv()).await.expect("the first blocking handler runs").expect("a handler");
        tokio::time::timeout(Duration::from_secs(5), both_rx.recv()).await.expect("the second blocking handler runs").expect("a handler");
        tokio::time::timeout(Duration::from_secs(5), async_rx.recv()).await.expect("the async handler runs on the mesh runtime").expect("a handler");
        services.shutdown();
    }

    /// The stop gate's registrations are one per stream and removed with it, so a stream that is
    /// polled many times (or thousands of finished streams) leaves no growing shared registry.
    #[tokio::test]
    async fn stop_gate_registrations_do_not_grow_with_polls_or_finished_streams() {
        struct PendingRead;
        impl AsyncRead for PendingRead {
            fn poll_read(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }
        let stop = StopSignal::new();
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..1000 {
            let mut gate = StopGate::new(PendingRead, Arc::clone(&stop));
            let mut byte = [0_u8; 1];
            let mut read = ReadBuf::new(&mut byte);
            assert!(Pin::new(&mut gate).poll_read(&mut context, &mut read).is_pending());
            // A second poll reuses the same registration instead of adding another.
            let mut read = ReadBuf::new(&mut byte);
            assert!(Pin::new(&mut gate).poll_read(&mut context, &mut read).is_pending());
            assert_eq!(stop.waiters_for_tests(), 1, "one registration per live gate");
            drop(gate);
            assert_eq!(stop.waiters_for_tests(), 0, "the registration goes with the stream");
        }
    }

    /// The opening budget's last quarter must be reachable: without the reserve minimum of 1 only
    /// 24 of the 32 places are admitted, so the 32nd stream is refused even though it should fit.
    #[tokio::test]
    async fn the_opening_budget_admits_all_32_places_across_peers() {
        let budget = OpeningBudget::new();
        let mut held = Vec::new();
        let mut peer_index = 0_u8;
        while held.len() < OPENING_MAX_TOTAL {
            assert!(peer_index < 100, "the opening budget has reserved places nobody can take");
            let peer = MeshNodeAddress::from_bytes([peer_index + 1; 20]);
            for _ in 0..OPENING_MAX_PER_PEER {
                match budget.take(peer) {
                    Some(slot) => held.push(slot),
                    None => break,
                }
            }
            peer_index += 1;
        }
        assert_eq!(held.len(), OPENING_MAX_TOTAL, "all 32 opening places are reachable across peers");
        let extra = MeshNodeAddress::from_bytes([200; 20]);
        assert!(budget.take(extra).is_none(), "the 33rd opening stream is refused");
        drop(held);
        assert!(budget.take(extra).is_some(), "a place is free again once the streams finish");
    }

    /// After the first-request deadline a blocking body may still be running; its budget place is
    /// not released until the body returns, so a stream that ignored the closed I/O cannot
    /// oversubscribe the blocking pool.
    #[tokio::test]
    async fn a_blocking_handler_keeps_its_place_after_the_deadline_until_its_body_returns() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 1, 1, 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let services = Arc::new(BulkServices::default());
        services.register(
            *b"BLK1",
            rules(BulkBudgetClass::Files, None, Duration::from_millis(100)),
            BulkServiceHandler::Blocking(Arc::new({
                let calls = Arc::clone(&calls);
                let release_rx = Arc::clone(&release_rx);
                move |_peer, _bulk| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let _ = release_rx.lock().unwrap().recv();
                    let _ = done_tx.send(());
                }
            })),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut first, first_in) = duplex_streams();
        first.send.write_all(b"BLK1").await.unwrap();
        services.spawn_inbound(peer, first_in, handle.clone());
        let started = Instant::now() + Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < started, "the blocking body is running");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the blocking body is running");
        tokio::time::sleep(Duration::from_millis(400)).await;
        // The deadline has passed. The body still holds the only place.
        let (mut second, second_in) = duplex_streams();
        second.send.write_all(b"BLK1").await.unwrap();
        services.spawn_inbound(peer, second_in, handle.clone());
        let mut byte = [0_u8; 1];
        let answer = tokio::time::timeout(Duration::from_secs(2), second.recv.read(&mut byte))
            .await
            .expect("the refused stream is answered instead of hanging")
            .expect("the answer byte");
        assert_eq!(answer, 1, "the running body keeps its place past the deadline: {answer}");
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 1, "the second stream was refused");
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).expect("the body returned and released its place");
        // The slot is dropped once the outer task joins the returned body; retry a fresh stream
        // until it is admitted instead of assuming the join has already run.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut probes = Vec::new();
        while calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            let (mut probe, probe_in) = duplex_streams();
            probe.send.write_all(b"BLK1").await.unwrap();
            services.spawn_inbound(peer, probe_in, handle.clone());
            probes.push(probe);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the place is free again once the body returned");
        let _ = release_tx.send(());
        services.shutdown();
    }

    /// A writer that buffers and only hands bytes to the transport on `shutdown` — the TCP hop's
    /// rule (its drop discards buffered bytes and resets) without its framing.
    struct FinishOnlyWriter<W> {
        inner: W,
        pending: Vec<u8>,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for FinishOnlyWriter<W> {
        fn poll_write(mut self: Pin<&mut Self>, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
            self.pending.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            loop {
                if this.pending.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                match Pin::new(&mut this.inner).poll_write(cx, &this.pending) {
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "accept writer took nothing")));
                    }
                    Poll::Ready(Ok(n)) => {
                        this.pending.drain(..n);
                    }
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }
    }

    /// A refusal byte is finished into the transport before the send half is dropped, so the opener
    /// reads it instead of a reset (the TCP hop discards buffered bytes on drop).
    #[tokio::test]
    async fn a_refusal_byte_is_finished_before_the_send_half_is_dropped() {
        let _lock = test_lock().await;
        let services = Arc::new(BulkServices::default());
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut opener, far) = duplex_streams();
        opener.send.write_all(b"ZZZZ").await.unwrap();
        let stream = BulkStream {
            send: Box::new(FinishOnlyWriter { inner: far.send, pending: Vec::new() }),
            recv: far.recv,
        };
        handle_inbound(peer, stream, &services, &handle).await;
        let mut byte = [0_u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(2), opener.recv.read(&mut byte))
            .await
            .expect("the refusal is answered instead of hanging")
            .expect("the refusal byte");
        assert_eq!(n, 1);
        assert_eq!(byte[0], ACCEPT_UNKNOWN_SERVICE, "the refusal byte arrives, not a reset");
        assert_eq!(services.refusal_count(RefusalReason::UnknownTag), 1);
    }

    /// A send half whose accept write fails.
    struct FailingWriter(std::io::ErrorKind);

    impl AsyncWrite for FailingWriter {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Err(std::io::Error::new(self.0, "the accept write failed")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// When the accept write fails because the opener stopped taking bytes, the handler still runs:
    /// a one-way sender's frames wait in the receive half. Any other accept write failure closes the
    /// stream and the handler never starts.
    #[tokio::test]
    async fn a_stopped_accept_write_keeps_the_handler_and_another_failure_closes_the_stream() {
        let _lock = test_lock().await;
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);

        for (kind, handler_should_run) in [
            (std::io::ErrorKind::BrokenPipe, true),
            (std::io::ErrorKind::ConnectionReset, true),
            (std::io::ErrorKind::Other, false),
        ] {
            let ran = Arc::new(AtomicUsize::new(0));
            let ran_handler = Arc::clone(&ran);
            let services = registry_with(
                *b"AAAA",
                rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
                async_handler(move |_peer, mut stream| {
                    let ran = Arc::clone(&ran_handler);
                    Box::pin(async move {
                        let mut byte = [0_u8; 1];
                        if stream.recv.read(&mut byte).await.is_ok() {
                            ran.fetch_add(1, Ordering::SeqCst);
                        }
                    })
                }),
            );
            let (mut opener, far) = duplex_streams();
            opener.send.write_all(b"AAAA").await.unwrap();
            opener.send.write_all(b"x").await.unwrap();
            let stream = BulkStream { send: Box::new(FailingWriter(kind)), recv: far.recv };
            handle_inbound(peer, stream, &services, &handle).await;
            for _ in 0..100 {
                if ran.load(Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let got = ran.load(Ordering::SeqCst);
            if handler_should_run {
                assert_eq!(got, 1, "{kind:?}: the handler still runs on a stopped opener");
            } else {
                assert_eq!(got, 0, "{kind:?}: another accept write failure closes the stream");
            }
        }
    }

    /// A send half that never takes a byte: the accept write cannot finish.
    struct NeverTakes;

    impl AsyncWrite for NeverTakes {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<std::io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    /// The accept write is bounded by the first-request deadline: a peer that grants no credit
    /// cannot hold the place, the task or the stream. Both attempts time out and neither is refused
    /// for want of a place, so the first stream's place was released.
    #[tokio::test(start_paused = true)]
    async fn an_accept_write_the_peer_never_takes_times_out_and_releases_the_place() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 1, 1, 0);
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        let started_handler = Arc::clone(&started);
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_millis(100)),
            async_handler(move |_peer, _stream| {
                let started = Arc::clone(&started_handler);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        for attempt in 1..=2 {
            let (mut opener, far) = duplex_streams();
            opener.send.write_all(b"AAAA").await.unwrap();
            let stream = BulkStream { send: Box::new(NeverTakes), recv: far.recv };
            handle_inbound(peer, stream, &services, &handle).await;
            assert_eq!(
                services.refusal_count(RefusalReason::AcceptWriteTimeout),
                attempt,
                "the accept write is bounded by the deadline"
            );
            assert_eq!(services.refusal_count(RefusalReason::OverBudget), 0, "the place was released");
            assert_eq!(started.load(Ordering::SeqCst), 0, "the handler never started");
        }
    }

    /// A refusal write is bounded too: a peer that takes nothing of the answer must not hold the
    /// stream and the task for good.
    #[tokio::test(start_paused = true)]
    async fn a_refusal_write_the_peer_never_takes_times_out() {
        let _lock = test_lock().await;
        let services = Arc::new(BulkServices::default());
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut opener, far) = duplex_streams();
        opener.send.write_all(b"ZZZZ").await.unwrap();
        let stream = BulkStream { send: Box::new(NeverTakes), recv: far.recv };
        handle_inbound(peer, stream, &services, &handle).await;
        assert_eq!(services.refusal_count(RefusalReason::UnknownTag), 1, "the unknown tag is counted");
        assert_eq!(
            services.refusal_count(RefusalReason::RefusalWriteTimeout),
            1,
            "the refusal write gave up after its bound"
        );
    }

    /// An async handler parked on a future that never becomes ready is cancelled at the first-request
    /// deadline; its place is free even though the handler never returned.
    #[tokio::test(start_paused = true)]
    async fn an_async_handler_parked_forever_is_cancelled_at_the_deadline_and_releases_its_place() {
        let _lock = test_lock().await;
        let _budget = budget_override_guard(BulkBudgetClass::Files, 1, 1, 0);
        let started = Arc::new(AtomicUsize::new(0));
        let services = Arc::new(BulkServices::default());
        let started_handler = Arc::clone(&started);
        services.register(
            *b"AAAA",
            rules(BulkBudgetClass::Files, None, Duration::from_millis(100)),
            async_handler(move |_peer, _stream| {
                let started = Arc::clone(&started_handler);
                Box::pin(async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                })
            }),
        );
        let handle = tokio::runtime::Handle::current();
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        let (mut first, first_in) = duplex_streams();
        first.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(peer, first_in, handle.clone());
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 1, "the parked handler started");
        tokio::time::advance(Duration::from_millis(200)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(services.refusal_count(RefusalReason::FirstRequestTimeout), 1, "the deadline won");
        let (mut second, second_in) = duplex_streams();
        second.send.write_all(b"AAAA").await.unwrap();
        services.spawn_inbound(peer, second_in, handle.clone());
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(started.load(Ordering::SeqCst), 2, "the cancelled handler released its place");
    }

    /// The refusal journal flushes the aggregated count at shutdown and prunes a pair whose window
    /// is over, so neither the count nor the map is left to grow.
    #[tokio::test]
    async fn refusals_are_flushed_on_shutdown_and_stale_pairs_are_pruned() {
        let _lock = test_lock().await;
        let services = Arc::new(BulkServices::default());
        let peer = MeshNodeAddress::from_bytes([1; 20]);
        for _ in 0..3 {
            services.note_refusal(peer, RefusalReason::OverBudget);
        }
        assert_eq!(services.refusals.entry_count(), 1, "one pair is aggregated");
        assert!(
            services.refusals.traced_counts(RefusalReason::OverBudget).is_empty(),
            "later refusals wait for their window or shutdown"
        );
        services.shutdown();
        assert_eq!(
            services.refusals.traced_counts(RefusalReason::OverBudget),
            vec![2],
            "the pending count is flushed at shutdown"
        );
        assert_eq!(services.refusals.entry_count(), 0);
        assert_eq!(services.refusal_count(RefusalReason::OverBudget), 3, "every refusal is counted");
        services.note_refusal(peer, RefusalReason::TagTimeout);
        assert_eq!(services.refusals.entry_count(), 1);
        let mut state = services.refusals.state.lock();
        RefusalLog::prune_older_than(&mut state, Instant::now(), Duration::ZERO, &|_, _, _| {});
        drop(state);
        assert_eq!(services.refusals.entry_count(), 0, "a pair older than the window is pruned");
    }

    // --- a service stream through relays (docs/decisions/bulk-services-through-relay.md) --------

    fn key(byte: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[byte; 32])
    }

    fn node(key: &ed25519_dalek::SigningKey) -> MeshNodeAddress {
        MeshNodeAddress::from_pubkey(&key.verifying_key())
    }

    fn no_direct_path() -> std::io::Result<BulkStream> {
        Err(std::io::Error::new(std::io::ErrorKind::NotConnected, "no direct path"))
    }

    /// A stream from `from` into `services`' dispatcher, as `services` would take it from that neighbour.
    fn stream_into(from: MeshNodeAddress, services: &Arc<BulkServices>) -> BulkStream {
        let (near, far) = duplex_streams();
        let services = Arc::clone(services);
        tokio::spawn(async move {
            let handle = tokio::runtime::Handle::current();
            handle_inbound(from, far, &services, &handle).await
        });
        near
    }

    /// A relay whose direct path leads to `direct` (when `Some`) and whose relayed path leads to
    /// `further` (when `Some`); counts its onward opens.
    fn relay(me: u8, direct: Option<Arc<BulkServices>>, further: Option<Arc<BulkServices>>, opens: Arc<AtomicUsize>) -> Arc<BulkServices> {
        let relay = Arc::new(BulkServices::default());
        let me = key(me);
        let my_node = node(&me);
        relay.set_relaying(me, Arc::new(move |to, relays_left| {
            opens.fetch_add(1, Ordering::SeqCst);
            let (direct, further) = (direct.clone(), further.clone());
            Box::pin(async move {
                let direct = async { direct.map(|next| stream_into(my_node, &next)).map_or_else(no_direct_path, Ok) };
                let further = || async { further.map(|next| stream_into(my_node, &next)).map_or_else(no_direct_path, Ok) };
                open_toward(direct, further, to, relays_left).await
            })
        }));
        relay
    }

    /// The receiver: an echo service on `tag` that records whom it served.
    fn receiver(me: u8, seen: Arc<Mutex<Option<MeshNodeAddress>>>) -> Arc<BulkServices> {
        let services = registry_with(
            *b"RELA",
            rules(BulkBudgetClass::Files, None, Duration::from_secs(10)),
            async_handler(move |peer, mut stream| {
                *seen.lock() = Some(peer);
                Box::pin(async move {
                    stream.established();
                    let mut ping = [0_u8; 4];
                    stream.recv.read_exact(&mut ping).await.unwrap();
                    stream.send.write_all(b"pong").await.unwrap();
                    stream.send.shutdown().await.unwrap();
                })
            }),
        );
        services.set_relaying(key(me), Arc::new(|_, _| Box::pin(async { no_direct_path() })));
        services
    }

    /// The opener's side, as the runtime does it: ask `first` to carry a stream to `to`, TLS to `to`,
    /// then the service tag inside.
    async fn open_relayed(first: &Arc<BulkServices>, opener: u8, to: MeshNodeAddress, relays_left: u8) -> std::io::Result<OpenedBulkStream> {
        let opener = key(opener);
        let carried = stream_into(node(&opener), first);
        let opening = async move {
            let carried = open_through_relay(async { Ok(carried) }, to, relays_left).await?;
            omni_network::relayed_tls::secure_as_opener(carried, &opener, &to).await
        };
        let handle = tokio::runtime::Handle::current();
        open_bounded(opening, b"RELA", &BulkServiceRules::file_like(), &handle, first.stop_signal()).await
    }

    async fn ping_pong(mut opened: OpenedBulkStream) -> Vec<u8> {
        opened.accepted().await.expect("the receiver's service accepted");
        opened.send.write_all(b"ping").await.unwrap();
        let mut answer = Vec::new();
        opened.recv.read_to_end(&mut answer).await.unwrap();
        answer
    }

    /// Through one relay the stream reaches the receiver's service as the opener's, as its TLS proof
    /// says, both ways, and the service's own answer is what the opener waits for.
    #[tokio::test]
    async fn a_relayed_stream_reaches_the_service_as_the_proven_opener() {
        let _lock = test_lock().await;
        let seen = Arc::new(Mutex::new(None));
        let receiver = receiver(0xC3, Arc::clone(&seen));
        let opens = Arc::new(AtomicUsize::new(0));
        let relay = relay(0xB2, Some(receiver), None, Arc::clone(&opens));
        let opened = open_relayed(&relay, 0xA1, node(&key(0xC3)), MAX_RELAYS - 1).await.unwrap();
        assert_eq!(ping_pong(opened).await, b"pong");
        assert_eq!(*seen.lock(), Some(node(&key(0xA1))), "the service sees the opener, not the relay");
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    /// A relay with no direct path to the receiver passes the stream on through a relay of its own.
    #[tokio::test]
    async fn a_stream_goes_through_a_chain_of_relays() {
        let _lock = test_lock().await;
        let seen = Arc::new(Mutex::new(None));
        let receiver = receiver(0xC3, Arc::clone(&seen));
        let opens = Arc::new(AtomicUsize::new(0));
        let second = relay(0xB3, Some(receiver), None, Arc::clone(&opens));
        let first = relay(0xB2, None, Some(second), Arc::clone(&opens));
        let opened = open_relayed(&first, 0xA1, node(&key(0xC3)), MAX_RELAYS - 1).await.unwrap();
        assert_eq!(ping_pong(opened).await, b"pong");
        assert_eq!(*seen.lock(), Some(node(&key(0xA1))));
        assert_eq!(opens.load(Ordering::SeqCst), 2, "each relay opened onward once");
    }

    /// With no relays left a relay without a direct path answers busy; it does not pass the stream on.
    #[tokio::test]
    async fn a_relay_with_no_relays_left_does_not_pass_the_stream_on() {
        let _lock = test_lock().await;
        let receiver = receiver(0xC3, Arc::new(Mutex::new(None)));
        let opens = Arc::new(AtomicUsize::new(0));
        let second = relay(0xB3, Some(receiver), None, Arc::clone(&opens));
        let first = relay(0xB2, None, Some(second), Arc::clone(&opens));
        let error = open_relayed(&first, 0xA1, node(&key(0xC3)), 0).await.unwrap_err();
        assert!(is_bulk_busy(&error), "the opener sees the relay's busy answer: {error}");
        assert_eq!(opens.load(Ordering::SeqCst), 1, "the second relay was never asked");
    }

    /// A relay that leads the stream to some other node cannot pass it off as the receiver: the
    /// opener's TLS wants the receiver's proof, and nothing of the service is sent.
    #[tokio::test]
    async fn a_relay_cannot_pass_another_node_off_as_the_receiver() {
        let _lock = test_lock().await;
        let seen = Arc::new(Mutex::new(None));
        let impostor = receiver(0xEE, Arc::clone(&seen));
        let relay = relay(0xB2, Some(impostor), None, Arc::new(AtomicUsize::new(0)));
        let error = open_relayed(&relay, 0xA1, node(&key(0xC3)), MAX_RELAYS - 1).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied, "{error}");
        assert_eq!(*seen.lock(), None, "the impostor's service never ran");
    }
}
