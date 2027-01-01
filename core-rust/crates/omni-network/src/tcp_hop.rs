//! Multiplexing session for a TCP mesh hop.
//!
//! This is piece A of replacing "QUIC inside TLS over TCP" with "TLS 1.3 over TCP plus our own
//! multiplexing" (see `docs/decisions/tcp-neighbor-without-quic.md`, section «Как устроен участок
//! по TCP»). It is generic over any byte stream: TLS and sockets are wired in by the next step.
//!
//! The stream carries a sequence of frames. Every integer is big-endian. There is no magic and no
//! version; each side's first frame is a PADDING of random length so the stream does not start with
//! a fixed-size header.
//!
//! | type | name        | fields                                  |
//! |------|-------------|-----------------------------------------|
//! | 0x00 | PADDING     | `len: u16`, `len` random bytes          |
//! | 0x01 | CONTROL     | `len: u32`, bytes (max 64 KiB)          |
//! | 0x02 | MEDIA       | `len: u16`, bytes (max 65535)           |
//! | 0x03 | BULK_OPEN   | `stream: u32`                           |
//! | 0x04 | BULK_DATA   | `stream: u32`, `len: u16`, bytes        |
//! | 0x05 | BULK_CREDIT | `stream: u32`, `add: u32`               |
//! | 0x06 | BULK_FIN    | `stream: u32`                           |
//! | 0x07 | BULK_RESET  | `stream: u32`                           |
//! | 0x08 | PING        | `token: u64`                            |
//! | 0x09 | PONG        | `token: u64` (echo of PING)             |
//! | 0x0A | GOAWAY      | none                                    |
//! | 0x0B | BULK_STOP   | `stream: u32`                           |
//! | 0x0C | BULK_DELIVERED | `stream: u32`, `add: u32` (receipt ack, rate/RTT signal) |
//! | 0x0D | BULK_SESSION_CREDIT | `add: u32` (session receive credit returned) |
//!
//! The writer task is the scheduler: control and internal frames first, then media (stale
//! datagrams are dropped before they reach the socket), then bulk data round-robin across streams
//! with credit. Bulk streams have per-direction credit windows, so one stalled stream cannot stall
//! the others, control or media.
//!
//! Flow control (memory only) is fixed, as in QUIC: each direction of a stream starts with an
//! implicit `BULK_STREAM_WINDOW` (8 MiB, `omni_net_primitives::QUIC_STREAM_RECEIVE_WINDOW_BYTES`)
//! of credit, and the session has one receive window of `BULK_SESSION_WINDOW` (32 MiB, the analogue
//! of QUIC's connection window) over all streams. The sender sends at most the smaller of the two
//! credits and never queues more than the session window across all writers. Grants are plain
//! consumed bytes, sent once a quarter of the window has been consumed; session credit is also
//! returned as soon as the peer has only a quarter window left, so a deferred read can never stall
//! the session. The receiver window must never limit a path's rate. Session credit is returned when
//! the application reads bytes and when received bytes are discarded, so a byte that arrived always
//! returns its credit exactly once. See `docs/decisions/tcp-neighbor-without-quic.md`, section
//! «Почему TCP-участок медленнее QUIC на петле».
//!
//! Queue control (sender, one window for all bulk streams of the session, `BulkWindow`): bulk bytes
//! sent and not yet acknowledged as received by BULK_DELIVERED are capped by a window that starts
//! at 256 KiB. BULK_DELIVERED is a receipt ack, not an application read: the receiver reports each
//! BULK_DATA frame as it arrives, coalesced by stream and sent with the priority frames. Each
//! frame's send time is kept; the receipt ack that covers it gives a data RTT sample. Once per
//! round (~1 data RTT) the extra delay = round minimum − path minimum (last 10 s) decides: ≤ 15 ms
//! and the window in use → grow by a quarter; > 30 ms → shrink toward the 15 ms target and skip
//! one round while the old queue drains. A window, not a pacer: Windows timers are too coarse for
//! millisecond pacing, and receipt acks clock the sends. Control, media, CREDIT, PING and PONG are
//! never held by it, so media waits behind at most about the 15 ms of bulk in the line queue.
//!
//! Directions are independent, like QUIC. A graceful FIN closes only the writer's direction.
//! Dropping a `HopBulkWriter` without shutdown is a graceful finish, as quinn's `SendStream` drop:
//! the buffered bytes go out and then FIN, and the peer's reader sees end-of-stream; the peer's
//! writer is unaffected. Dropping a `HopBulkReader` sends `BULK_STOP` (QUIC STOP_SENDING): the
//! peer's writer fails, while our writer is unaffected. A stream's buffers are freed as each
//! direction finishes; an entry whose halves are both gone lingers only until its queued bytes and
//! FIN have been written.
//!
//! `close()` writes the already-accepted control frames and then GOAWAY, bounded by a short
//! deadline; media and unsent bulk data are discarded. A timer task runs independently of the
//! writer, so idle timeout and the close deadline still fire while a write is blocked.
//!
//! A control consumer that stops draining its receiver backpressures the reader; if it stays
//! blocked for longer than `idle_timeout`, no frames are received and the session ends with
//! `TimedOut`. Dropping the `HopSession` performs the same graceful close as `close()` and then
//! ends its open bulk streams.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use parking_lot::Mutex;
use rand_core::{OsRng, RngCore};
use tokio::io::{split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::time::Instant;

use crate::tcp_trace::{tcp_trace, trace_enabled};

const FRAME_PADDING: u8 = 0x00;
const FRAME_CONTROL: u8 = 0x01;
const FRAME_MEDIA: u8 = 0x02;
const FRAME_BULK_OPEN: u8 = 0x03;
const FRAME_BULK_DATA: u8 = 0x04;
const FRAME_BULK_CREDIT: u8 = 0x05;
const FRAME_BULK_FIN: u8 = 0x06;
const FRAME_BULK_RESET: u8 = 0x07;
const FRAME_BULK_STOP: u8 = 0x0B;
const FRAME_BULK_DELIVERED: u8 = 0x0C;
const FRAME_BULK_SESSION_CREDIT: u8 = 0x0D;
const FRAME_PING: u8 = 0x08;
const FRAME_PONG: u8 = 0x09;
const FRAME_GOAWAY: u8 = 0x0A;

const MAX_CONTROL_PAYLOAD: usize = crate::protocol::MAX_WIRE_FRAME;
const MAX_MEDIA_PAYLOAD: usize = u16::MAX as usize;
const MAX_BULK_DATA: usize = u16::MAX as usize; // one frame, up to ~64 KiB
const MAX_WRITE_BATCH: usize = 1024 * 1024;
/// Fixed per-direction stream receive window, agreed implicitly. Same value and reason as QUIC's
/// `QUIC_STREAM_RECEIVE_WINDOW_BYTES`: the window must not measure the network, because the
/// receiver is often slower than the sender while it drains a chunk to disk.
const BULK_STREAM_WINDOW: usize = 8 * 1024 * 1024;
/// Session-wide receive window over all bulk streams, the analogue of QUIC's connection window
/// (`QUIC_CONNECTION_WINDOW_BYTES`): bounds receiver memory when many streams are open.
const BULK_SESSION_WINDOW: usize = 32 * 1024 * 1024;
/// PING/PONG samples older than this are dropped, so min RTT follows a route change.
const RTT_MEMORY: Duration = Duration::from_secs(10);
const CLOSE_FLUSH_LIMIT: Duration = Duration::from_secs(1);
/// PING cadence while bulk flows: frequent enough to see the queue build in the RTT sample.
const BULK_PING_INTERVAL: Duration = Duration::from_millis(100);
/// After this long without bulk traffic the keepalive cadence applies again.
const BULK_ACTIVE_WINDOW: Duration = Duration::from_secs(1);

/// Control frames waiting for a peer that does not read: past this a new one is refused.
const CONTROL_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Which side of the hop this session is. Decides the parity of locally opened bulk stream ids:
/// the dialer opens odd ids, the listener even ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HopRole {
    Dialer,
    Listener,
}

/// Tunables for one hop session.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HopLimits {
    pub(crate) media_deadline: Duration,
    pub(crate) media_queue: usize,
    pub(crate) control_queue: usize,
    pub(crate) max_bulk_streams: usize,
    pub(crate) bulk_accept_queue: usize,
    pub(crate) keepalive: Duration,
    pub(crate) idle_timeout: Duration,
}

impl Default for HopLimits {
    fn default() -> Self {
        Self {
            media_deadline: Duration::from_millis(150),
            media_queue: 256,
            control_queue: 1024,
            max_bulk_streams: 64,
            bulk_accept_queue: 64,
            keepalive: omni_net_primitives::QUIC_KEEP_ALIVE_INTERVAL,
            idle_timeout: omni_net_primitives::QUIC_MAX_IDLE_TIMEOUT,
        }
    }
}

/// One `tcp-hop/stats` snapshot: cumulative counters plus the interval maxima and busy sums since
/// the previous snapshot. Both the trace line and the tests read this struct, so the line cannot
/// drift from what a test checks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HopStats {
    pub(crate) age: Duration,
    pub(crate) rtt: Option<Duration>,
    pub(crate) rtt_base: Option<Duration>,
    pub(crate) media_q: usize,
    pub(crate) media_q_peak: usize,
    pub(crate) media_sent: u64,
    pub(crate) media_stale: u64,
    pub(crate) media_overflow: u64,
    pub(crate) media_age_max: Duration,
    pub(crate) ctl_bytes: u64,
    pub(crate) bulk_bytes: u64,
    pub(crate) tx_bytes: u64,
    pub(crate) write_block_max: Duration,
    pub(crate) write_busy: Duration,
    pub(crate) rx_bytes: u64,
    pub(crate) media_rx: u64,
    pub(crate) read_gap_max: Duration,
    pub(crate) bulk_inflight: usize,
    pub(crate) send_credit: usize,
}

/// Per-session counters. The writer and reader update these without taking the state lock, so the
/// one-second stats task can read them while a write is blocked.
#[derive(Default)]
struct HopCounters {
    media_sent: AtomicU64,
    media_stale: AtomicU64,
    media_overflow: AtomicU64,
    media_age_max_ms: AtomicU64,
    ctl_bytes: AtomicU64,
    bulk_bytes: AtomicU64,
    tx_bytes: AtomicU64,
    write_block_max_ms: AtomicU64,
    write_busy_ms: AtomicU64,
    rx_bytes: AtomicU64,
    media_rx: AtomicU64,
    read_gap_max_ms: AtomicU64,
}

impl HopCounters {
    fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    fn max(counter: &AtomicU64, n: u64) {
        counter.fetch_max(n, Ordering::Relaxed);
    }

    fn take_max(counter: &AtomicU64) -> u64 {
        counter.swap(0, Ordering::Relaxed)
    }

    fn take_sum(counter: &AtomicU64) -> u64 {
        counter.swap(0, Ordering::Relaxed)
    }

    fn note_write(&self, elapsed: Duration) {
        let ms = elapsed.as_millis() as u64;
        Self::add(&self.write_busy_ms, ms);
        Self::max(&self.write_block_max_ms, ms);
    }
}

/// Read-side counters need the time of the last raw socket read to measure the gap. The lock is
/// held only for the two instants, never across the read itself.
struct CountingRead<R> {
    inner: R,
    counters: Arc<HopCounters>,
    last_read: Mutex<Instant>,
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingRead<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let n = buf.filled().len().saturating_sub(before);
            if n > 0 {
                HopCounters::add(&this.counters.rx_bytes, n as u64);
                let now = Instant::now();
                let gap = {
                    let mut last = this.last_read.lock();
                    let gap = now.duration_since(*last);
                    *last = now;
                    gap
                };
                HopCounters::max(&this.counters.read_gap_max_ms, gap.as_millis() as u64);
            }
        }
        poll
    }
}

/// Diagnostic identity of a session: which side of the hop and the peer address to print.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HopTraceMeta {
    pub(crate) dir: &'static str,
    pub(crate) remote: SocketAddr,
}

/// A running hop session. Cloning is not needed; share it as `Arc<HopSession>` or by reference.
pub(crate) struct HopSession {
    inner: Arc<Inner>,
}

/// Receivers the owner drains. Dropping `control` ends the session (the owner is gone); dropping
/// `media` only discards incoming datagrams and leaves the hop running; dropping `bulk` ends the
/// session because no one can accept peer-opened streams any more.
pub(crate) struct HopInbound {
    pub(crate) control: mpsc::Receiver<Vec<u8>>,
    pub(crate) media: DropOldestReceiver<Vec<u8>>,
    pub(crate) bulk: mpsc::Receiver<(HopBulkWriter, HopBulkReader)>,
    pub(crate) closed: oneshot::Receiver<io::Error>,
}

/// A bounded queue that drops the OLDEST item when full. Media is realtime: under backpressure the
/// newest datagram is the useful one. The sender never blocks.
pub(crate) struct DropOldestSender<T> {
    shared: Arc<DropOldestShared<T>>,
}

pub(crate) struct DropOldestReceiver<T> {
    shared: Arc<DropOldestShared<T>>,
}

struct DropOldestShared<T> {
    state: Mutex<DropOldestState<T>>,
    notify: Notify,
}

struct DropOldestState<T> {
    items: VecDeque<T>,
    capacity: usize,
    closed: bool,
}

pub(crate) fn drop_oldest_queue<T>(
    capacity: usize,
) -> (DropOldestSender<T>, DropOldestReceiver<T>) {
    let shared = Arc::new(DropOldestShared {
        state: Mutex::new(DropOldestState {
            items: VecDeque::new(),
            capacity: capacity.max(1),
            closed: false,
        }),
        notify: Notify::new(),
    });
    (
        DropOldestSender {
            shared: Arc::clone(&shared),
        },
        DropOldestReceiver { shared },
    )
}

impl<T> Clone for DropOldestSender<T> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> DropOldestSender<T> {
    pub(crate) fn push(&self, item: T) {
        let mut state = self.shared.state.lock();
        if state.closed {
            return;
        }
        if state.items.len() >= state.capacity {
            state.items.pop_front();
        }
        state.items.push_back(item);
        drop(state);
        self.shared.notify.notify_one();
    }

    pub(crate) fn close(&self) {
        let mut state = self.shared.state.lock();
        if state.closed {
            return;
        }
        state.closed = true;
        drop(state);
        self.shared.notify.notify_one();
    }
}

impl<T> DropOldestReceiver<T> {
    pub(crate) async fn recv(&mut self) -> Option<T> {
        loop {
            {
                let mut state = self.shared.state.lock();
                if let Some(item) = state.items.pop_front() {
                    return Some(item);
                }
                if state.closed {
                    return None;
                }
            }
            self.shared.notify.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Option<T> {
        self.shared.state.lock().items.pop_front()
    }
}

/// The reader owns this; dropping it closes the inbound media queue and wakes the consumer.
struct MediaSender(DropOldestSender<Vec<u8>>);

impl MediaSender {
    fn push(&self, payload: Vec<u8>) {
        self.0.push(payload);
    }
}

impl Drop for MediaSender {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl HopSession {
    /// Start the session over an already-established stream (later: a TLS stream). Spawns one
    /// reader and one writer task. Test-only: product sessions go through
    /// [`start_traced`](Self::start_traced).
    #[cfg(test)]
    pub(crate) fn start<S>(stream: S, role: HopRole, limits: HopLimits) -> (HopSession, HopInbound)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::start_inner(stream, role, limits, None)
    }

    /// Like [`start`](Self::start), with the identity printed by the periodic `tcp-hop/stats` line.
    pub(crate) fn start_traced<S>(
        stream: S,
        role: HopRole,
        limits: HopLimits,
        trace: HopTraceMeta,
    ) -> (HopSession, HopInbound)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        Self::start_inner(stream, role, limits, Some(trace))
    }

    fn start_inner<S>(
        stream: S,
        role: HopRole,
        limits: HopLimits,
        trace: Option<HopTraceMeta>,
    ) -> (HopSession, HopInbound)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (read_half, write_half) = split(stream);
        let counters = Arc::new(HopCounters::default());
        let read_half = CountingRead {
            inner: read_half,
            counters: counters.clone(),
            last_read: Mutex::new(Instant::now()),
        };
        let (control_in_tx, control_in_rx) = mpsc::channel(limits.control_queue.max(1));
        let (media_in_tx, media_in_rx) = drop_oldest_queue(limits.media_queue.max(1));
        let media_in_tx = MediaSender(media_in_tx);
        let (bulk_in_tx, bulk_in_rx) = mpsc::channel(limits.bulk_accept_queue.max(1));
        let (closed_tx, closed_rx) = oneshot::channel();
        let (control_tx, control_rx) = mpsc::unbounded_channel::<OutControl>();

        let inner = Arc::new(Inner {
            role,
            limits,
            state: Mutex::new(State::new()),
            control_tx,
            control_bytes: AtomicUsize::new(0),
            write_wake: Notify::new(),
            writer_stop: Notify::new(),
            reader_stop: Notify::new(),
            timer_stop: Notify::new(),
            timer_wake: Notify::new(),
            closed_notify: Notify::new(),
            closed_tx: Mutex::new(Some(closed_tx)),
            counters,
            started: Instant::now(),
        });

        tokio::spawn(writer_task(write_half, inner.clone(), control_rx));
        tokio::spawn(reader_task(
            read_half,
            inner.clone(),
            control_in_tx,
            media_in_tx,
            bulk_in_tx,
        ));
        tokio::spawn(timer_task(inner.clone()));
        if let Some(trace) = trace {
            spawn_stats_trace(inner.clone(), trace);
        }

        (
            HopSession {
                inner: inner.clone(),
            },
            HopInbound {
                control: control_in_rx,
                media: media_in_rx,
                bulk: bulk_in_rx,
                closed: closed_rx,
            },
        )
    }

    /// Reliable, in-order control message. Never waits for the peer — one task answers all of them, and
    /// one that does not read held it: past [`CONTROL_BYTES_MAX`] waiting the frame is refused.
    pub(crate) async fn send_control(&self, frame: &[u8]) -> io::Result<()> {
        if frame.len() > MAX_CONTROL_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "control frame exceeds 64 KiB",
            ));
        }
        if self.is_closed() {
            return Err(closed_error());
        }
        // The final check and the send happen under the state lock, so `close()` can never
        // interleave between them: a frame that `send_control` accepted is already in the writer's
        // queue when the writer observes `closing`.
        {
            let st = self.inner.state.lock();
            if st.closed || st.closing {
                return Err(closed_error());
            }
            // Checked and added under the state lock, like every send: the limit holds.
            if self.inner.control_bytes.load(Ordering::Relaxed) + frame.len() > CONTROL_BYTES_MAX {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "the peer takes no more frames"));
            }
            self.inner.control_bytes.fetch_add(frame.len(), Ordering::Relaxed);
            self.inner.control_tx.send(OutControl::App(frame.to_vec())).map_err(|_| closed_error())?;
        }
        self.inner.write_wake.notify_one();
        Ok(())
    }

    /// Unreliable datagram. Never blocks: on a full queue the oldest datagram is dropped.
    pub(crate) fn send_media(&self, datagram: &[u8]) -> io::Result<()> {
        if datagram.len() > MAX_MEDIA_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "media datagram exceeds 65535 bytes",
            ));
        }
        let mut st = self.inner.state.lock();
        if st.closed || st.closing {
            return Err(closed_error());
        }
        if st.media.len() >= self.inner.limits.media_queue {
            st.media.pop_front();
            HopCounters::add(&self.inner.counters.media_overflow, 1);
        }
        st.media.push_back(MediaItem {
            data: datagram.to_vec(),
            queued_at: Instant::now(),
        });
        st.media_peak = st.media_peak.max(st.media.len());
        drop(st);
        self.inner.write_wake.notify_one();
        Ok(())
    }

    /// Open a new bidirectional bulk stream. Its id uses this side's parity.
    pub(crate) async fn open_bulk(&self) -> io::Result<(HopBulkWriter, HopBulkReader)> {
        let mut st = self.inner.state.lock();
        if st.closed || st.closing {
            return Err(closed_error());
        }
        let active = st.streams.values().filter(|s| !s.closed).count();
        if active >= self.inner.limits.max_bulk_streams {
            return Err(io::Error::other("bulk stream limit reached"));
        }

        let base = match self.inner.role {
            HopRole::Dialer => 1u32,
            HopRole::Listener => 0u32,
        };
        let mut next = st.next_local;
        let id = loop {
            let candidate = base.wrapping_add(next.wrapping_mul(2));
            next = next.wrapping_add(1);
            if !st.streams.contains_key(&candidate) {
                break candidate;
            }
        };
        st.next_local = next;

        st.streams.insert(id, new_stream());
        st.priority.push_back(encode_open(id));
        drop(st);
        self.inner.write_wake.notify_one();

        Ok((
            HopBulkWriter {
                inner: self.inner.clone(),
                id,
            },
            HopBulkReader {
                inner: self.inner.clone(),
                id,
            },
        ))
    }

    /// Graceful close. Within the close deadline the writer sends the control frames that
    /// `send_control` already accepted, then GOAWAY; media and unsent bulk data are discarded. A
    /// timer task ends the session at the deadline even if a write is blocked.
    pub(crate) fn close(&self) {
        let mut st = self.inner.state.lock();
        if st.closed || st.closing {
            return;
        }
        st.closing = true;
        st.close_deadline = Some(Instant::now() + CLOSE_FLUSH_LIMIT);
        st.priority.clear();
        st.bulk_acks.clear();
        st.session_credit_due = false;
        st.session_credit_out = 0;
        st.media.clear();
        st.ready.clear();
        for s in st.streams.values_mut() {
            s.out.clear_data();
            s.out.in_ready = false;
        }
        // Enqueue GOAWAY behind every control frame `send_control` already accepted.
        let _ = self.inner.control_tx.send(OutControl::Goaway); // no writer: the session has ended
        drop(st);
        self.inner.write_wake.notify_one();
        // Wake the timer so it switches to the earlier close deadline.
        self.inner.timer_wake.notify_one();
        self.inner.closed_notify.notify_one();
    }

    /// True after `close()` and after the session has ended.
    pub(crate) fn is_closed(&self) -> bool {
        let st = self.inner.state.lock();
        st.closed || st.closing
    }

    /// Resolves once the session starts closing (`close()`) or has ended. The check and the await are
    /// ordered so a close between them is not missed: `Notify` keeps one permit for `notify_one`.
    pub(crate) async fn wait_closed(&self) {
        loop {
            let notified = self.inner.closed_notify.notified();
            if self.is_closed() {
                return;
            }
            notified.await;
        }
    }

    /// End the session NOW, without the graceful GOAWAY flush. Used when an accepted hop has not
    /// passed the mesh identity challenge by its deadline: the slot must come back at once, and an
    /// unverified peer has nothing worth a flush.
    pub(crate) fn abort(&self, err: io::Error) {
        self.inner.end_session(err);
    }

    /// Smoothed round-trip time from PING/PONG, if a sample exists yet.
    pub(crate) fn rtt(&self) -> Option<Duration> {
        self.inner.state.lock().srtt
    }

    /// One diagnostic snapshot. Cumulative fields keep growing; the interval maxima and busy sums
    /// are reset, so the next snapshot covers only the time since this call.
    #[cfg(test)]
    pub(crate) fn stats(&self) -> HopStats {
        self.inner.stats_snapshot()
    }

    /// Test-only: session credit this side may still send. With the peer's `session_unreturned`,
    /// their sum must stay at `BULK_SESSION_WINDOW` once the session is quiet.
    #[cfg(test)]
    fn session_send_credit(&self) -> usize {
        self.inner.state.lock().session_send_credit
    }

    /// Test-only: consistent snapshot of (unreturned bytes, buffered bytes, pending return), all
    /// taken under one lock so they can be compared.
    #[cfg(test)]
    fn session_receive_state(&self) -> (usize, usize, usize) {
        let st = self.inner.state.lock();
        let buffered: usize = st.streams.values().map(|s| s.inb.buffered()).sum();
        (st.session_unreturned, buffered, st.session_return_pending)
    }
}

impl Drop for HopSession {
    fn drop(&mut self) {
        // Dropping the owner performs the same graceful close as `close()` (accepted control
        // frames, then GOAWAY, then the open bulk streams fail). This must NOT call
        // `end_session` directly, or `let _ = session; close(); drop(session)` would abort the
        // graceful teardown. The tasks hold `Arc<Inner>`, so they live until close finishes and
        // the timer enforces the close deadline.
        let (closed, closing) = {
            let st = self.inner.state.lock();
            (st.closed, st.closing)
        };
        if closed {
            self.inner.end_session(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "hop session dropped",
            ));
        } else if !closing {
            self.close();
        }
    }
}

/// Writer half of a bulk stream: `AsyncWrite`, `shutdown` sends FIN.
pub(crate) struct HopBulkWriter {
    inner: Arc<Inner>,
    id: u32,
}

/// Reader half of a bulk stream: `AsyncRead`, EOF on FIN, error on RESET.
pub(crate) struct HopBulkReader {
    inner: Arc<Inner>,
    id: u32,
}

impl Drop for HopBulkWriter {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock();
        let mut mark_ready = false;
        let remove = {
            let Some(s) = st.streams.get_mut(&self.id) else {
                return;
            };
            if !s.out_finished {
                if s.out.fin_sent || s.out_stopped || s.closed {
                    // Already finished, or nothing can be sent any more: free the queued bytes.
                    s.out.clear_data();
                } else if s.out.fin_queued {
                    // `shutdown()` was called and returned Pending: keep the queued data and let
                    // the writer drain it and send FIN.
                    mark_ready = true;
                } else {
                    // A graceful finish, like quinn's SendStream drop: the buffered bytes go out
                    // and then FIN. `reset()` is the explicit abort path.
                    s.out.fin_queued = true;
                    mark_ready = true;
                }
            } else {
                s.out.clear_data();
            }
            s.handles = s.handles.saturating_sub(1);
            // The entry stays while bytes or the FIN are still to go out; the write loop removes it
            // once the FIN is on the wire. Removing it here would discard them.
            s.handles == 0 && !out_still_pending(s)
        };
        // Dropping may have freed queued bytes: the shared session budget grew for other writers.
        wake_all_out_wakers(&mut st);
        if remove {
            st.streams.remove(&self.id);
        }
        if mark_ready && !remove {
            try_mark_ready(&mut st, self.id);
        }
        drop(st);
        if remove || mark_ready {
            self.inner.write_wake.notify_one();
        }
    }
}

impl Drop for HopBulkReader {
    fn drop(&mut self) {
        let mut st = self.inner.state.lock();
        let mut send_stop = false;
        let (remove, discarded) = {
            let Some(s) = st.streams.get_mut(&self.id) else {
                return;
            };
            if !s.in_finished {
                if s.inb.fin || s.closed {
                    s.in_finished = true;
                } else {
                    // QUIC STOP_SENDING: ask the peer to stop its writer. Our writer is untouched.
                    s.in_finished = true;
                    s.inb.stop_sent = true;
                    send_stop = true;
                }
            }
            // No reader remains: buffered incoming bytes can never be delivered. Their session
            // credit must still come back, or the session window leaks until it stalls.
            let discarded = s.inb.buffered();
            s.inb.clear_buffer();
            s.inb.consumed = 0;
            wake_in(s);
            s.handles = s.handles.saturating_sub(1);
            // Same as the writer: the last handle may be dropped while our FIN and data are still
            // queued for the peer's reader; they must go out before the entry can be freed.
            (s.handles == 0 && !out_still_pending(s), discarded)
        };
        // Not capped: at most one per stream, and a lost STOP would leave the peer's bulk window
        // counting bytes we will never ack.
        if send_stop {
            st.priority.push_back(encode_stop(self.id));
        }
        let session_credit_queued = st.return_session_credit(discarded);
        if remove {
            st.streams.remove(&self.id);
        }
        drop(st);
        if send_stop || remove || session_credit_queued {
            self.inner.write_wake.notify_one();
        }
    }
}

impl AsyncWrite for HopBulkWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut st = this.inner.state.lock();
        let end_kind = st.end_kind;
        // Session budget at write time: queued-but-unsent bytes plus sent-but-unreturned must not
        // exceed the session window, or 64 streams could hoard 64 x 8 MiB in memory. This equals
        // allowing queued bytes only up to the session credit still available.
        let session_allowance = st.session_send_credit.saturating_sub(st.session_queued());
        let mut wake_writer = false;
        let result;
        {
            let Some(s) = st.streams.get_mut(&this.id) else {
                return Poll::Ready(Err(stream_gone()));
            };
            if s.out_stopped {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    omni_net_primitives::BulkReceiverStopped,
                )));
            }
            if s.out_finished {
                return Poll::Ready(Err(if s.out_reset {
                    reset_error()
                } else {
                    io::Error::new(io::ErrorKind::BrokenPipe, "bulk stream finished")
                }));
            }
            if s.closed {
                return Poll::Ready(Err(session_error(end_kind)));
            }
            if s.out.fin_queued || s.out.fin_sent {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "bulk stream shut down",
                )));
            }
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            let cap = BULK_STREAM_WINDOW.saturating_sub(s.out.pending());
            // Do not buffer ahead of the receiver's credit: queued-but-unsent bytes still count
            // against the stream window and the shared session budget, so the writer goes Pending
            // once either is committed.
            let allowance = (s.out.credit as usize).saturating_sub(s.out.pending());
            if cap == 0 || allowance == 0 || session_allowance == 0 {
                s.out.write_waker = Some(cx.waker().clone());
                result = Poll::Pending;
            } else {
                let n = buf.len().min(cap).min(allowance).min(session_allowance);
                s.out.data.extend(&buf[..n]);
                result = Poll::Ready(Ok(n));
                wake_writer = true;
            }
        }
        if wake_writer {
            try_mark_ready(&mut st, this.id);
        }
        drop(st);
        if wake_writer {
            this.inner.write_wake.notify_one();
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut st = this.inner.state.lock();
        let end_kind = st.end_kind;
        let mut pending = false;
        {
            let Some(s) = st.streams.get_mut(&this.id) else {
                return Poll::Ready(Err(stream_gone()));
            };
            if s.out_stopped {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    omni_net_primitives::BulkReceiverStopped,
                )));
            }
            if s.closed {
                return Poll::Ready(Err(session_error(end_kind)));
            }
            if s.out_finished {
                return Poll::Ready(Err(if s.out_reset {
                    reset_error()
                } else {
                    io::Error::new(io::ErrorKind::BrokenPipe, "bulk stream finished")
                }));
            }
            if s.out.pending() > 0 {
                s.out.flush_waker = Some(cx.waker().clone());
                pending = true;
            }
        }
        if pending {
            try_mark_ready(&mut st, this.id);
        }
        drop(st);
        if pending {
            this.inner.write_wake.notify_one();
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut st = this.inner.state.lock();
        let end_kind = st.end_kind;
        let mut pending = false;
        {
            let Some(s) = st.streams.get_mut(&this.id) else {
                return Poll::Ready(Err(stream_gone()));
            };
            if s.out_stopped {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    omni_net_primitives::BulkReceiverStopped,
                )));
            }
            if s.closed {
                return Poll::Ready(Err(session_error(end_kind)));
            }
            if s.out.fin_sent {
                return Poll::Ready(Ok(()));
            }
            if s.out_finished {
                return Poll::Ready(Err(if s.out_reset {
                    reset_error()
                } else {
                    io::Error::new(io::ErrorKind::BrokenPipe, "bulk stream finished")
                }));
            }
            if !s.out.fin_sent {
                s.out.fin_queued = true;
                s.out.shutdown_waker = Some(cx.waker().clone());
                pending = true;
            }
        }
        if pending {
            try_mark_ready(&mut st, this.id);
        }
        drop(st);
        if pending {
            this.inner.write_wake.notify_one();
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

impl AsyncRead for HopBulkReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut st = this.inner.state.lock();
        let end_kind = st.end_kind;
        let mut credit_queued = false;
        let mut session_return = 0usize;
        let result;
        {
            let Some(s) = st.streams.get_mut(&this.id) else {
                return Poll::Ready(Err(stream_gone()));
            };
            // Buffered bytes always come first: a FIN/RESET/GOAWAY must not hide data already
            // received, and a RESET is reported only after that data is delivered.
            if s.inb.buffered() > 0 {
                let n = buf.remaining().min(s.inb.buffered());
                if n > 0 {
                    let end = s.inb.head + n;
                    buf.put_slice(&s.inb.buffer[s.inb.head..end]);
                    s.inb.head = end;
                    if s.inb.head == s.inb.buffer.len() {
                        s.inb.clear_buffer();
                    } else if s.inb.head >= 64 * 1024 && s.inb.head * 2 >= s.inb.buffer.len() {
                        s.inb.buffer.drain(..s.inb.head);
                        s.inb.head = 0;
                    }
                }
                s.inb.consumed += n;
                session_return = n;
                // Flow control (memory bound): grant plain consumed credit once a quarter of the
                // fixed stream window has been consumed. One frame per grant; the sender never
                // waits for a read.
                let grant_threshold = (BULK_STREAM_WINDOW / 4).max(1);
                if s.inb.consumed >= grant_threshold {
                    let add = s.inb.consumed;
                    s.inb.consumed = 0;
                    s.inb.pending_credit = s.inb.pending_credit.saturating_add(add as u32);
                    credit_queued = true;
                }
                result = Poll::Ready(Ok(()));
            } else if s.in_reset {
                result = Poll::Ready(Err(reset_error()));
            } else if s.inb.fin {
                result = Poll::Ready(Ok(()));
            } else if s.closed {
                result = Poll::Ready(Err(session_error(end_kind)));
            } else if s.in_finished {
                result = Poll::Ready(Ok(()));
            } else {
                s.inb.read_waker = Some(cx.waker().clone());
                result = Poll::Pending;
            }
        }
        // Evaluate the session-credit rule even when nothing was read: a Pending read is exactly
        // when a deferred flush must happen, or the sender could wait forever for credit.
        let session_credit_queued = st.return_session_credit(session_return);
        drop(st);
        if credit_queued || session_credit_queued {
            this.inner.write_wake.notify_one();
        }
        result
    }
}

/// Below this extra delay over the path minimum the bulk window may grow; above twice it, shrinks.
const BULK_QUEUE_TARGET: Duration = Duration::from_millis(15);
const BULK_MIN_CWND: usize = MAX_BULK_DATA + 1;
const BULK_MAX_CWND: usize = 16 * 1024 * 1024;
/// Initial in-flight window (`cwnd`), independent of the stream and session receive windows.
const BULK_INITIAL_CWND: usize = 256 * 1024;
/// Bucket width of the windowed minimum RTT.
const RTT_BUCKET: Duration = Duration::from_secs(1);

/// Sender-side bulk queue control: one window of bulk bytes in flight for the whole session, steered
/// by the delay of the data itself (sent -> consumed by the peer -> BULK_DELIVERED back). It is a
/// window, not a pacer on timers: Windows timers are 1-15 ms coarse, and a window is clocked by the
/// deliveries. Grows by a quarter per round while the extra delay stays under `BULK_QUEUE_TARGET`
/// and the window is in use; shrinks toward the target when the extra delay passes twice that, then
/// skips one round so the old queue drains before it judges again.
struct BulkWindow {
    cwnd: usize,
    /// Minimum data RTT per `RTT_BUCKET`, kept `RTT_MEMORY`, so a route change is relearned.
    base: VecDeque<(Instant, Duration)>,
    srtt: Option<Duration>,
    round_start: Option<Instant>,
    round_min: Option<Duration>,
    round_peak_inflight: usize,
    skip_round: bool,
}

impl BulkWindow {
    fn new() -> Self {
        Self {
            cwnd: BULK_INITIAL_CWND,
            base: VecDeque::new(),
            srtt: None,
            round_start: None,
            round_min: None,
            round_peak_inflight: 0,
            skip_round: false,
        }
    }

    fn note_inflight(&mut self, inflight: usize) {
        self.round_peak_inflight = self.round_peak_inflight.max(inflight);
    }

    fn base_rtt(&self) -> Option<Duration> {
        self.base.iter().map(|(_, rtt)| *rtt).min()
    }

    fn on_sample(&mut self, now: Instant, sample: Duration) {
        match self.base.back_mut() {
            Some((at, min)) if now.duration_since(*at) < RTT_BUCKET => *min = (*min).min(sample),
            _ => self.base.push_back((now, sample)),
        }
        while self
            .base
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) > RTT_MEMORY)
        {
            self.base.pop_front();
        }
        self.srtt = Some(match self.srtt {
            None => sample,
            Some(srtt) => srtt.mul_f64(7.0 / 8.0) + sample.mul_f64(1.0 / 8.0),
        });
        self.round_min = Some(self.round_min.map_or(sample, |min| min.min(sample)));
        let round = self.srtt.unwrap_or(sample).max(Duration::from_millis(1));
        // The first sample only starts the round: it must not close one on its own.
        let Some(round_start) = self.round_start else {
            self.round_start = Some(now);
            return;
        };
        if now.duration_since(round_start) < round {
            return;
        }
        let round_min = self.round_min.take().unwrap_or(sample);
        let peak = std::mem::take(&mut self.round_peak_inflight);
        self.round_start = Some(now);
        if std::mem::take(&mut self.skip_round) {
            return;
        }
        let base = self.base_rtt().unwrap_or(round_min);
        let queue = round_min.saturating_sub(base);
        if queue > BULK_QUEUE_TARGET * 2 {
            let factor = ((base + BULK_QUEUE_TARGET).as_secs_f64()
                / round_min.as_secs_f64().max(1e-6))
            .clamp(0.5, 0.85);
            self.cwnd = ((self.cwnd as f64 * factor) as usize).max(BULK_MIN_CWND);
            self.skip_round = true;
        } else if queue <= BULK_QUEUE_TARGET && peak * 2 >= self.cwnd {
            self.cwnd = (self.cwnd + (self.cwnd / 4).max(MAX_BULK_DATA)).min(BULK_MAX_CWND);
        }
    }
}

struct Inner {
    role: HopRole,
    limits: HopLimits,
    state: Mutex<State>,
    control_tx: mpsc::UnboundedSender<OutControl>,
    /// Bytes of control frames waiting for the writer, up to [`CONTROL_BYTES_MAX`].
    control_bytes: AtomicUsize,
    write_wake: Notify,
    writer_stop: Notify,
    reader_stop: Notify,
    timer_stop: Notify,
    timer_wake: Notify,
    /// Wakes a waiter once the session starts closing or has ended (`wait_closed`).
    closed_notify: Notify,
    closed_tx: Mutex<Option<oneshot::Sender<io::Error>>>,
    counters: Arc<HopCounters>,
    started: Instant,
}

struct State {
    priority: VecDeque<Vec<u8>>,
    /// Receipt acks (stream -> bytes) merged by stream id; drained into the next write batch. Only
    /// live stream ids are kept, so the number of entries is bounded by the open streams.
    bulk_acks: HashMap<u32, u32>,
    /// Session receive credit returned to the peer but not yet encoded into a frame.
    session_credit_out: u32,
    /// Whether a BULK_SESSION_CREDIT frame is owed to the peer.
    session_credit_due: bool,
    media: VecDeque<MediaItem>,
    /// High-water mark of the media queue since the last stats snapshot.
    media_peak: usize,
    ready: VecDeque<u32>,
    streams: HashMap<u32, StreamShared>,
    next_local: u32,
    srtt: Option<Duration>,
    /// Last time bulk data was sent or received; drives the fast PING cadence.
    last_bulk: Option<Instant>,
    bulk_window: BulkWindow,
    /// Sender-side session credit still available to send DATA, starts implicitly at the window.
    session_send_credit: usize,
    /// Receiver-side bytes received and not yet returned to the peer by BULK_SESSION_CREDIT.
    session_unreturned: usize,
    /// Receiver-side bytes read or discarded since the last BULK_SESSION_CREDIT was queued.
    session_return_pending: usize,

    pings: HashMap<u64, Instant>,
    next_ping_token: u64,
    last_received: Instant,
    last_ping_sent: Option<Instant>,
    closing: bool,
    closed: bool,
    end_kind: Option<io::ErrorKind>,
    close_deadline: Option<Instant>,
}

impl State {
    fn new() -> Self {
        Self {
            priority: VecDeque::new(),
            bulk_acks: HashMap::new(),
            session_credit_out: 0,
            session_credit_due: false,
            media: VecDeque::new(),
            media_peak: 0,
            ready: VecDeque::new(),
            streams: HashMap::new(),
            next_local: 0,
            srtt: None,
            last_bulk: None,
            bulk_window: BulkWindow::new(),
            session_send_credit: BULK_SESSION_WINDOW,
            session_unreturned: 0,
            session_return_pending: 0,
            pings: HashMap::new(),
            next_ping_token: 0,
            last_received: Instant::now(),
            last_ping_sent: None,
            closing: false,
            closed: false,
            end_kind: None,
            close_deadline: None,
        }
    }
}

impl State {
    /// Bulk bytes sent and not yet consumed by the peer, over all open streams.
    fn bulk_inflight(&self) -> usize {
        self.streams
            .values()
            .filter(|s| !s.closed)
            .map(|s| s.out.sent.saturating_sub(s.out.delivered) as usize)
            .sum()
    }

    /// Merge one receipt ack in O(1). Unknown stream ids are ignored: a removed stream's sender
    /// side is already gone, and accepting arbitrary ids would let a peer grow `bulk_acks` without
    /// bound. Returns whether anything was recorded.
    fn merge_bulk_ack(&mut self, id: u32, bytes: u32) -> bool {
        if self.closed || !self.streams.contains_key(&id) {
            return false;
        }
        let entry = self.bulk_acks.entry(id).or_insert(0);
        *entry = entry.saturating_add(bytes);
        true
    }

    /// Account for `n` received DATA bytes against the session receive window. The peer may have at
    /// most `BULK_SESSION_WINDOW` bytes received and not yet returned; more is a protocol error.
    fn receive_session_bytes(&mut self, n: usize) -> io::Result<()> {
        if self.session_unreturned.saturating_add(n) > BULK_SESSION_WINDOW {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session window exceeded",
            ));
        }
        self.session_unreturned += n;
        Ok(())
    }

    /// Bytes queued in the writers' buffers but not yet sent, over all open streams. Together with
    /// the sent-not-returned bytes it is the sender's session budget.
    fn session_queued(&self) -> usize {
        self.streams
            .values()
            .filter(|s| !s.closed)
            .map(|s| s.out.pending())
            .sum()
    }

    /// Add `n` read-or-discarded bytes to the return backlog and flush if the state says so. Called
    /// on every read, discard and receipt of DATA, so the decision never depends on a later event.
    fn return_session_credit(&mut self, n: usize) -> bool {
        if n > 0 && !self.closed {
            self.session_return_pending = self.session_return_pending.saturating_add(n);
        }
        self.flush_session_credit()
    }

    /// QUIC-style rule, evaluated whenever the backlog or the sender-visible credit changes:
    /// return when a quarter of the window is pending, or when the peer has no more than a quarter
    /// of the window left to send and anything is pending.
    fn flush_session_credit(&mut self) -> bool {
        if self.closed || self.session_return_pending == 0 {
            return false;
        }
        let quarter = BULK_SESSION_WINDOW / 4;
        let peer_credit = BULK_SESSION_WINDOW.saturating_sub(self.session_unreturned);
        if self.session_return_pending < quarter && peer_credit > quarter {
            return false;
        }
        let add = self.session_return_pending;
        self.session_return_pending = 0;
        debug_assert!(self.session_unreturned >= add);
        self.session_unreturned = self.session_unreturned.saturating_sub(add);
        debug_assert!(self.session_credit_out as usize + add <= u32::MAX as usize);
        self.session_credit_out += add as u32;
        self.session_credit_due = true;
        true
    }
}

/// Wake every application writer waiting in `poll_write`: session credit is shared, so a grant can
/// unblock any of them, not just the last one polled.
fn wake_all_out_wakers(st: &mut State) {
    for s in st.streams.values_mut() {
        if let Some(w) = s.out.write_waker.take() {
            w.wake();
        }
    }
}

struct MediaItem {
    data: Vec<u8>,
    queued_at: Instant,
}

/// Application control frames share one FIFO with the graceful-close GOAWAY. Putting GOAWAY in
/// the same channel guarantees it is written after every frame `send_control` already accepted,
/// even if the writer sampled `closing` just before `close()`.
enum OutControl {
    App(Vec<u8>),
    Goaway,
}

fn encode_out_control(item: OutControl) -> Vec<u8> {
    match item {
        OutControl::App(payload) => encode_control(&payload),
        OutControl::Goaway => encode_goaway(),
    }
}

struct StreamShared {
    out: OutStream,
    inb: InStream,
    /// Our outbound direction has ended (FIN, RESET or the peer's STOP).
    out_finished: bool,
    /// Outbound ended with RESET (the peer's reader reports ConnectionReset).
    out_reset: bool,
    /// The peer sent BULK_STOP; our writer fails.
    out_stopped: bool,
    /// The inbound direction has ended (FIN, RESET or our STOP).
    in_finished: bool,
    /// Inbound ended with RESET (our reader errors after draining buffered bytes).
    in_reset: bool,
    /// The whole session ended; the reader drains buffered bytes then reports this error.
    closed: bool,
    handles: u8,
}

struct OutStream {
    data: Vec<u8>,
    head: usize,
    credit: u32,
    /// Bulk data bytes sent, and received by the peer (BULK_DELIVERED receipt ack): in-flight.
    sent: u64,
    delivered: u64,
    /// End offset and send time of each data frame not yet receipt-acked: the data RTT samples.
    sent_marks: VecDeque<(u64, Instant)>,
    fin_queued: bool,
    fin_in_flight: bool,
    fin_sent: bool,
    in_ready: bool,
    write_waker: Option<Waker>,
    flush_waker: Option<Waker>,
    shutdown_waker: Option<Waker>,
    notify: Arc<Notify>,
}

struct InStream {
    buffer: Vec<u8>,
    head: usize,
    /// Bytes consumed since the last stream-credit grant.
    consumed: usize,
    /// Stream credit owed to the peer but not yet encoded into a CREDIT frame.
    pending_credit: u32,
    fin: bool,
    /// We sent BULK_STOP because this half was dropped.
    stop_sent: bool,
    read_waker: Option<Waker>,
    notify: Arc<Notify>,
}

fn new_stream() -> StreamShared {
    let window = BULK_STREAM_WINDOW.min(u32::MAX as usize) as u32;
    StreamShared {
        out: OutStream {
            data: Vec::new(),
            head: 0,
            credit: window,
            sent: 0,
            delivered: 0,
            sent_marks: VecDeque::new(),
            fin_queued: false,
            fin_in_flight: false,
            fin_sent: false,
            in_ready: false,
            write_waker: None,
            flush_waker: None,
            shutdown_waker: None,
            notify: Arc::new(Notify::new()),
        },
        inb: InStream {
            buffer: Vec::new(),
            head: 0,
            consumed: 0,
            pending_credit: 0,
            fin: false,
            stop_sent: false,
            read_waker: None,
            notify: Arc::new(Notify::new()),
        },
        out_finished: false,
        out_reset: false,
        out_stopped: false,
        in_finished: false,
        in_reset: false,
        closed: false,
        handles: 2,
    }
}

impl OutStream {
    fn pending(&self) -> usize {
        self.data.len().saturating_sub(self.head)
    }

    fn clear_data(&mut self) {
        self.data.clear();
        self.head = 0;
    }

}

impl InStream {
    fn buffered(&self) -> usize {
        self.buffer.len().saturating_sub(self.head)
    }

    fn clear_buffer(&mut self) {
        self.buffer.clear();
        self.head = 0;
    }
}

fn wake_out(s: &mut StreamShared) {
    if let Some(w) = s.out.write_waker.take() {
        w.wake();
    }
    if let Some(w) = s.out.flush_waker.take() {
        w.wake();
    }
    if let Some(w) = s.out.shutdown_waker.take() {
        w.wake();
    }
    s.out.notify.notify_one();
}

fn wake_in(s: &mut StreamShared) {
    if let Some(w) = s.inb.read_waker.take() {
        w.wake();
    }
    s.inb.notify.notify_one();
}

/// Whether an entry with no handles left must linger: the peer's reader has not yet seen the bytes
/// we already queued (all within credit, so they can go out) nor the FIN that follows them.
fn out_still_pending(s: &StreamShared) -> bool {
    !s.out_finished
        && !s.out_stopped
        && !s.closed
        && (s.out.pending() > 0 || (s.out.fin_queued && !s.out.fin_sent))
}

/// Session end: unsent outgoing data is dropped; buffered incoming bytes stay readable so
/// `poll_read` can deliver them before EOF/the session error.
fn session_close_stream(s: &mut StreamShared) {
    s.closed = true;
    s.out_finished = true;
    s.out.clear_data();
    s.out.in_ready = false;
    s.inb.consumed = 0;
    wake_out(s);
    wake_in(s);
}

fn try_mark_ready(st: &mut State, id: u32) {
    let ready = {
        let Some(s) = st.streams.get_mut(&id) else {
            return;
        };
        if s.out_finished || s.out.in_ready {
            return;
        }
        let ready = if s.out.pending() == 0 {
            s.out.fin_queued && !s.out.fin_sent && !s.out.fin_in_flight
        } else {
            s.out.credit > 0
        };
        if ready {
            s.out.in_ready = true;
        }
        ready
    };
    if ready {
        st.ready.push_back(id);
    }
}

impl Inner {
    fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    fn is_closing(&self) -> bool {
        let st = self.state.lock();
        st.closing || st.closed
    }

    fn stats_snapshot(&self) -> HopStats {
        let (media_q, media_q_peak, rtt, rtt_base, bulk_inflight, send_credit) = {
            let mut st = self.state.lock();
            let peak = st.media_peak;
            st.media_peak = st.media.len();
            let rtt = st.srtt;
            let rtt_base = st.bulk_window.base_rtt();
            let bulk_inflight = st.bulk_inflight();
            let send_credit = st.session_send_credit;
            (
                st.media.len(),
                peak,
                rtt,
                rtt_base,
                bulk_inflight,
                send_credit,
            )
        };
        let c = &self.counters;
        HopStats {
            age: self.started.elapsed(),
            rtt,
            rtt_base,
            media_q,
            media_q_peak,
            media_sent: c.media_sent.load(Ordering::Relaxed),
            media_stale: c.media_stale.load(Ordering::Relaxed),
            media_overflow: c.media_overflow.load(Ordering::Relaxed),
            media_age_max: Duration::from_millis(HopCounters::take_max(&c.media_age_max_ms)),
            ctl_bytes: c.ctl_bytes.load(Ordering::Relaxed),
            bulk_bytes: c.bulk_bytes.load(Ordering::Relaxed),
            tx_bytes: c.tx_bytes.load(Ordering::Relaxed),
            write_block_max: Duration::from_millis(HopCounters::take_max(&c.write_block_max_ms)),
            write_busy: Duration::from_millis(HopCounters::take_sum(&c.write_busy_ms)),
            rx_bytes: c.rx_bytes.load(Ordering::Relaxed),
            media_rx: c.media_rx.load(Ordering::Relaxed),
            read_gap_max: Duration::from_millis(HopCounters::take_max(&c.read_gap_max_ms)),
            bulk_inflight,
            send_credit,
        }
    }

    fn priority_cap(&self) -> usize {
        (self
            .limits
            .control_queue
            .saturating_add(self.limits.max_bulk_streams)
            .saturating_add(64))
        .saturating_mul(4)
    }

    /// A control frame leaves the queue for the wire.
    fn take_control(&self, item: OutControl) -> Vec<u8> {
        if let OutControl::App(payload) = &item {
            self.control_bytes.fetch_sub(payload.len(), Ordering::Relaxed);
        }
        encode_out_control(item)
    }

    fn pop_priority(&self) -> Option<Vec<u8>> {
        self.state.lock().priority.pop_front()
    }

    /// Record that a BULK_DATA frame of `bytes` arrived for `id`. This is a receipt ack: it frees
    /// the sender's bulk window and clocks an RTT sample. It is recorded for a live stream in any
    /// state (open, closed, finished, stopped); unknown ids are ignored.
    fn note_bulk_receipt(&self, id: u32, bytes: u32) {
        let mut st = self.state.lock();
        if !st.merge_bulk_ack(id, bytes) {
            return;
        }
        drop(st);
        self.write_wake.notify_one();
    }

    /// Drain the coalesced receipt acks into the write batch as BULK_DELIVERED frames.
    fn drain_bulk_acks_into(&self, bytes: &mut Vec<u8>) -> usize {
        let mut st = self.state.lock();
        if st.bulk_acks.is_empty() {
            return 0;
        }
        let before = bytes.len();
        for (id, add) in st.bulk_acks.drain() {
            if add > 0 {
                bytes.extend_from_slice(&encode_delivered(id, add));
            }
        }
        bytes.len() - before
    }

    /// Drain the pending CREDIT frames into the write batch.
    /// Drain owed credit into the write batch without allocating: at most one BULK_SESSION_CREDIT
    /// frame and at most one CREDIT frame per stream. The counters are reset, so a later drain only
    /// sees new credit.
    fn drain_credits_into(&self, bytes: &mut Vec<u8>) -> usize {
        let mut st = self.state.lock();
        let before = bytes.len();
        if st.session_credit_due {
            let add = st.session_credit_out;
            st.session_credit_due = false;
            st.session_credit_out = 0;
            if add > 0 {
                bytes.push(FRAME_BULK_SESSION_CREDIT);
                bytes.extend_from_slice(&add.to_be_bytes());
            }
        }
        let state = &mut *st;
        for (id, s) in state.streams.iter_mut() {
            if s.inb.pending_credit > 0 {
                let add = std::mem::take(&mut s.inb.pending_credit);
                bytes.push(FRAME_BULK_CREDIT);
                bytes.extend_from_slice(&id.to_be_bytes());
                bytes.extend_from_slice(&add.to_be_bytes());
            }
        }
        bytes.len() - before
    }

    /// Pop the oldest queued datagram. Freshness is checked right before the actual write, not
    /// here: the writer may spend time on a batch before it reaches this frame.
    fn pop_media(&self) -> Option<MediaItem> {
        self.state.lock().media.pop_front()
    }

    /// Append one ready bulk frame (data, or FIN) directly to `bytes`, avoiding a per-frame
    /// allocation. FIN ids are recorded so they are marked written after the batch flush.
    fn pop_bulk_into(&self, bytes: &mut Vec<u8>, fins: &mut Vec<u32>) -> usize {
        let mut st = self.state.lock();
        let before = bytes.len();
        let room = st.bulk_window.cwnd.saturating_sub(st.bulk_inflight());
        // Session credit applies at send time: data already accepted by the writer may wait in its
        // buffer, but no DATA byte leaves without both stream and session credit.
        let session = st.session_send_credit;
        // Data streams skipped only because the session window is full. They go back to the
        // FRONT of `ready` in their original order, so a FIN-only stream behind them still runs.
        let mut blocked: Vec<u32> = Vec::new();
        // Once one data stream is blocked on room, no other DATA is served this pass: the room
        // freed by later acks goes to the oldest waiting stream, not to smaller ones behind it.
        let mut blocked_data = false;
        while let Some(id) = st.ready.pop_front() {
            let mut more = false;
            let mut bulk_sent = false;
            let mut fin_sent = false;
            let mut session_take = 0usize;
            {
                let Some(s) = st.streams.get_mut(&id) else {
                    continue;
                };
                if s.out_finished {
                    s.out.in_ready = false;
                    continue;
                }
                if s.out.pending() == 0 {
                    if s.out.fin_queued && !s.out.fin_sent && !s.out.fin_in_flight {
                        s.out.fin_in_flight = true;
                        s.out.in_ready = false;
                        bytes.extend_from_slice(&encode_fin(id));
                        fins.push(id);
                        fin_sent = true;
                    } else {
                        s.out.in_ready = false;
                        continue;
                    }
                } else if s.out.credit == 0 {
                    s.out.in_ready = false;
                    continue;
                } else {
                    // Do not send a silly-window frame: wait for the next DELIVERED unless there
                    // is room for at least a small frame (or all of the stream's pending data).
                    // Once any data stream is blocked, later data streams wait behind it.
                    // Session credit needs no check here: poll_write's session_allowance never
                    // queues more than `session_send_credit` across all streams, so a pass can
                    // always send at least `need`.
                    let need = s.out.pending().min(s.out.credit as usize).min(16 * 1024);
                    if blocked_data || room < need {
                        blocked_data = true;
                        blocked.push(id);
                        continue;
                    }
                    let take = s
                        .out
                        .pending()
                        .min(MAX_BULK_DATA)
                        .min(s.out.credit as usize)
                        .min(room)
                        .min(session);
                    session_take = take;
                    s.out.sent = s.out.sent.saturating_add(take as u64);
                    s.out.sent_marks.push_back((s.out.sent, Instant::now()));
                    bulk_sent = true;
                    bytes.push(FRAME_BULK_DATA);
                    bytes.extend_from_slice(&id.to_be_bytes());
                    bytes.extend_from_slice(&(take as u16).to_be_bytes());
                    let end = s.out.head + take;
                    bytes.extend_from_slice(&s.out.data[s.out.head..end]);
                    s.out.head = end;
                    s.out.credit -= take as u32;
                    if s.out.head == s.out.data.len() {
                        s.out.data.clear();
                        s.out.head = 0;
                        if let Some(w) = s.out.flush_waker.take() {
                            w.wake();
                        }
                    } else if s.out.head >= 64 * 1024 && s.out.head * 2 >= s.out.data.len() {
                        s.out.data.drain(..s.out.head);
                        s.out.head = 0;
                    }
                    if let Some(w) = s.out.write_waker.take() {
                        w.wake();
                    }
                    more = s.out.pending() > 0 && s.out.credit > 0;
                    let fin_after = s.out.pending() == 0
                        && s.out.fin_queued
                        && !s.out.fin_sent
                        && !s.out.fin_in_flight;
                    s.out.in_ready = more;
                    if fin_after {
                        s.out.fin_in_flight = true;
                        bytes.extend_from_slice(&encode_fin(id));
                        fins.push(id);
                    }
                }
            }
            if session_take > 0 {
                st.session_send_credit = st.session_send_credit.saturating_sub(session_take);
            }
            if bulk_sent {
                st.last_bulk = Some(Instant::now());
                let inflight = st.bulk_inflight();
                st.bulk_window.note_inflight(inflight);
            }
            if !blocked.is_empty() {
                for id in blocked.drain(..).rev() {
                    st.ready.push_front(id);
                }
            }
            if more {
                st.ready.push_back(id);
            }
            if fin_sent || bulk_sent {
                return bytes.len() - before;
            }
        }
        if !blocked.is_empty() {
            for id in blocked.drain(..).rev() {
                st.ready.push_front(id);
            }
        }
        bytes.len() - before
    }

    /// Called after a frame has been written and flushed. FIN only counts as sent once it is on the
    /// stream, so `poll_shutdown` cannot report success before that.
    fn mark_frame_written(&self, frame: &[u8]) {
        if frame.first() != Some(&FRAME_BULK_FIN) || frame.len() != 5 {
            return;
        }
        let id = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
        let mut st = self.state.lock();
        let mut remove = false;
        if let Some(s) = st.streams.get_mut(&id) {
            s.out.fin_in_flight = false;
            s.out.fin_sent = true;
            s.out_finished = true;
            s.out.clear_data();
            s.out.in_ready = false;
            if let Some(w) = s.out.shutdown_waker.take() {
                w.wake();
            }
            // Both handles may already be gone, kept only for this FIN and the bytes before it.
            remove = s.handles == 0;
        }
        if remove {
            st.streams.remove(&id);
        }
    }

    fn note_received(&self) {
        let mut st = self.state.lock();
        st.last_received = Instant::now();
        st.last_ping_sent = None;
    }

    fn timer_deadline(&self) -> Instant {
        let st = self.state.lock();
        let mut deadline = st.last_received + self.limits.idle_timeout;
        // While closing, keepalive is irrelevant (and its deadline may already be in the past,
        // which would spin the timer).
        if !st.closing {
            let now = Instant::now();
            let bulk = st
                .last_bulk
                .is_some_and(|at| now.duration_since(at) < BULK_ACTIVE_WINDOW);
            let interval = if bulk {
                BULK_PING_INTERVAL
            } else {
                self.limits.keepalive
            };
            let keepalive = match st.last_ping_sent {
                Some(sent) => sent + interval,
                None => st.last_received + interval,
            };
            deadline = deadline.min(keepalive);
        }
        if let Some(close) = st.close_deadline {
            deadline = deadline.min(close);
        }
        deadline
    }

    fn check_timers(&self) {
        let now = Instant::now();
        let (idle, keepalive_due, close_expired) = {
            let st = self.state.lock();
            if st.closed {
                return;
            }
            let idle = now.duration_since(st.last_received) >= self.limits.idle_timeout;
            let bulk = st
                .last_bulk
                .is_some_and(|at| now.duration_since(at) < BULK_ACTIVE_WINDOW);
            let interval = if bulk {
                BULK_PING_INTERVAL
            } else {
                self.limits.keepalive
            };
            let keepalive_due = match st.last_ping_sent {
                Some(sent) => now.duration_since(sent) >= interval,
                None => now.duration_since(st.last_received) >= interval,
            };
            let close_expired = st.close_deadline.is_some_and(|deadline| now >= deadline);
            (idle, keepalive_due, close_expired)
        };
        if close_expired {
            self.end_session(io::Error::new(
                io::ErrorKind::TimedOut,
                "close deadline elapsed",
            ));
            return;
        }
        if idle {
            self.end_session(io::Error::new(io::ErrorKind::TimedOut, "idle timeout"));
            return;
        }
        if keepalive_due && !self.state.lock().closing {
            self.queue_ping();
        }
    }

    fn queue_ping(&self) {
        let mut st = self.state.lock();
        if st.closed {
            return;
        }
        let now = Instant::now();
        let token = st.next_ping_token;
        st.next_ping_token = st.next_ping_token.wrapping_add(1);
        st.pings.insert(token, now);
        st.pings
            .retain(|_, sent| now.duration_since(*sent) < self.limits.idle_timeout);
        st.priority.push_back(encode_ping(token));
        st.last_ping_sent = Some(now);
        drop(st);
        self.write_wake.notify_one();
    }

    fn queue_pong(&self, token: u64) {
        let mut st = self.state.lock();
        if st.closed {
            return;
        }
        if st.priority.len() < self.priority_cap() {
            st.priority.push_back(encode_pong(token));
        }
        drop(st);
        self.write_wake.notify_one();
    }

    fn on_pong(&self, token: u64) {
        let mut st = self.state.lock();
        let Some(sent) = st.pings.remove(&token) else {
            return;
        };
        let sample = Instant::now().duration_since(sent);
        st.srtt = Some(match st.srtt {
            None => sample,
            Some(srtt) => srtt.mul_f64(7.0 / 8.0) + sample.mul_f64(1.0 / 8.0),
        });
    }

    fn on_bulk_data(&self, id: u32, data: Vec<u8>) -> io::Result<()> {
        let mut st = self.state.lock();
        st.last_bulk = Some(Instant::now());
        // Every DATA byte counts against the session window, whatever happens to it below.
        st.receive_session_bytes(data.len())?;
        let len = data.len();
        let discard = {
            match st.streams.get_mut(&id) {
                // Unknown or already ended stream: nothing can deliver these bytes.
                None => true,
                Some(s) => {
                    if s.closed {
                        true
                    } else if s.inb.stop_sent {
                        // We asked the peer to stop (our reader was dropped): data it sent before
                        // our STOP reached it is still in flight and is not a protocol error.
                        true
                    } else if s.in_finished {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "bulk data after stream end",
                        ));
                    } else if s.inb.buffered() + len > BULK_STREAM_WINDOW {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "bulk window exceeded",
                        ));
                    } else {
                        if s.inb.buffered() == 0 {
                            // The common case: the application drained the buffer, so take the
                            // received Vec as-is instead of copying it into a queue.
                            s.inb.buffer = data;
                            s.inb.head = 0;
                        } else {
                            s.inb.buffer.extend(data);
                        }
                        if let Some(w) = s.inb.read_waker.take() {
                            w.wake();
                        }
                        s.inb.notify.notify_one();
                        false
                    }
                }
            }
        };
        // Discarded bytes were received but will never be read: return their session credit.
        // Accepted bytes changed the sender-visible credit, so re-evaluate the flush rule there
        // too: the peer filling the window must release any backlog held from earlier reads.
        let queued = if discard {
            st.return_session_credit(len)
        } else {
            st.flush_session_credit()
        };
        drop(st);
        if queued {
            self.write_wake.notify_one();
        }
        Ok(())
    }

    /// The peer received `add` more bytes of stream `id` (a receipt ack): frees bulk window and
    /// gives a data RTT sample from the newest frame now fully received.
    fn on_bulk_delivered(&self, id: u32, add: u32) {
        let mut st = self.state.lock();
        let now = Instant::now();
        let mut sample = None;
        if let Some(s) = st.streams.get_mut(&id) {
            s.out.delivered = s.out.delivered.saturating_add(add as u64).min(s.out.sent);
            while let Some(&(end, at)) = s.out.sent_marks.front() {
                if end > s.out.delivered {
                    break;
                }
                s.out.sent_marks.pop_front();
                sample = Some(now.duration_since(at));
            }
        }
        if let Some(sample) = sample {
            st.bulk_window.on_sample(now, sample);
        }
        drop(st);
        self.write_wake.notify_one();
    }

    /// A grant only adds stream credit; it is never an error. The receiver enforces its fixed
    /// stream window on DATA.
    fn on_bulk_credit(&self, id: u32, add: u32) -> io::Result<()> {
        let mut st = self.state.lock();
        {
            let Some(s) = st.streams.get_mut(&id) else {
                return Ok(());
            };
            if s.closed || s.out_finished {
                return Ok(());
            }
            s.out.credit = s.out.credit.saturating_add(add);
            if let Some(w) = s.out.write_waker.take() {
                w.wake();
            }
            if let Some(w) = s.out.flush_waker.take() {
                w.wake();
            }
        }
        try_mark_ready(&mut st, id);
        drop(st);
        self.write_wake.notify_one();
        Ok(())
    }

    /// The peer returned `add` session credit (BULK_SESSION_CREDIT): the sender may send that many
    /// more DATA bytes over the session. Wakes the writer and re-marks every stream with pending
    /// data, because several streams may have been waiting on the session window.
    /// The peer returned `add` session credit (BULK_SESSION_CREDIT). The peer cannot return more
    /// than it was sent and has not returned yet; anything above that is a protocol error.
    fn on_bulk_session_credit(&self, add: u32) -> io::Result<()> {
        let mut st = self.state.lock();
        if st.closed {
            return Ok(());
        }
        let returnable = BULK_SESSION_WINDOW - st.session_send_credit;
        if add as usize > returnable {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session credit exceeds sent data",
            ));
        }
        st.session_send_credit += add as usize;
        // Session credit is shared: every writer blocked on it must be woken, and every stream with
        // pending data re-marked ready, not just the stream that happened to be served last.
        let state = &mut *st;
        for (id, s) in state.streams.iter_mut() {
            if let Some(w) = s.out.write_waker.take() {
                w.wake();
            }
            if s.out_finished || s.out.in_ready || s.out.pending() == 0 {
                continue;
            }
            if s.out.credit > 0 {
                s.out.in_ready = true;
                state.ready.push_back(*id);
            }
        }
        drop(st);
        self.write_wake.notify_one();
        Ok(())
    }

    fn on_bulk_fin(&self, id: u32) {
        let mut st = self.state.lock();
        if let Some(s) = st.streams.get_mut(&id) {
            s.inb.fin = true;
            s.in_finished = true;
            wake_in(s);
        }
    }

    /// The peer's writer was dropped: only OUR inbound direction ends (buffered data stays
    /// readable, then ConnectionReset). Our writer is untouched.
    fn on_bulk_reset(&self, id: u32) {
        let mut st = self.state.lock();
        if let Some(s) = st.streams.get_mut(&id) {
            s.in_finished = true;
            s.in_reset = true;
            wake_in(s);
        }
    }

    /// The peer stopped reading: only OUR outbound direction ends (writer fails). Our reader is
    /// untouched.
    fn on_bulk_stop(&self, id: u32) {
        let mut st = self.state.lock();
        let mut remove = false;
        if let Some(s) = st.streams.get_mut(&id) {
            s.out_finished = true;
            s.out_stopped = true;
            s.out.clear_data();
            s.out.in_ready = false;
            // These bytes may never be receipt-acked (the stream can be removed first); release
            // them now so the session window is not held by a stopped stream.
            s.out.delivered = s.out.sent;
            s.out.sent_marks.clear();
            wake_out(s);
            // A lingering entry with no handles has no FIN to wait for: it can never send again.
            remove = s.handles == 0;
        }
        // Clearing the stream's queued bytes frees shared session budget for other writers.
        wake_all_out_wakers(&mut st);
        if remove {
            st.streams.remove(&id);
        }
    }

    /// Refuse a peer-opened stream (over the limit / accept queue full): tell the peer to stop
    /// sending with BULK_STOP, and close our (unused) sides.
    fn abort_stream(&self, id: u32) {
        let mut st = self.state.lock();
        let discarded = {
            let Some(s) = st.streams.get_mut(&id) else {
                return;
            };
            let discarded = s.inb.buffered();
            s.in_finished = true;
            s.inb.stop_sent = true;
            s.inb.clear_buffer();
            s.out_finished = true;
            s.out.clear_data();
            s.out.in_ready = false;
            wake_out(s);
            wake_in(s);
            discarded
        };
        // Not capped: one per known stream (see `HopBulkReader::drop`).
        {
            st.priority.push_back(encode_stop(id));
        }
        let queued = st.return_session_credit(discarded);
        wake_all_out_wakers(&mut st);
        drop(st);
        if queued {
            self.write_wake.notify_one();
        }
    }

    fn end_session(&self, err: io::Error) {
        let kind = err.kind();
        let mut st = self.state.lock();
        if st.closed {
            return;
        }
        st.closed = true;
        st.closing = true;
        st.end_kind = Some(kind);
        st.priority.clear();
        st.bulk_acks.clear();
        st.session_credit_due = false;
        st.session_credit_out = 0;
        st.media.clear();
        st.ready.clear();
        for s in st.streams.values_mut() {
            // Unsent outgoing data is dropped, but bytes already received stay readable so
            // `poll_read` can deliver them before EOF/the session error.
            session_close_stream(s);
        }
        // A stream kept alive only for a FIN can never send it now; free it. Entries with live
        // halves stay for their readers to drain buffered bytes and report the session error.
        st.streams.retain(|_, s| s.handles > 0);
        let tx = self.closed_tx.lock().take();
        drop(st);
        if let Some(tx) = tx {
            let _ = tx.send(err);
        }
        self.reader_stop.notify_one();
        self.writer_stop.notify_one();
        self.timer_stop.notify_one();
        self.write_wake.notify_one();
        self.closed_notify.notify_one();
    }
}

fn accept_bulk_arc(
    inner: &Arc<Inner>,
    id: u32,
    bulk_tx: &mpsc::Sender<(HopBulkWriter, HopBulkReader)>,
) -> io::Result<()> {
    // The peer is the opposite role, so its locally-opened ids use the opposite parity.
    let peer_should_be_odd = matches!(inner.role, HopRole::Listener);
    if ((id & 1) == 1) != peer_should_be_odd {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "BULK_OPEN with the wrong stream-id parity",
        ));
    }

    let mut st = inner.state.lock();
    if st.closed {
        return Ok(());
    }
    let active = st.streams.values().filter(|s| !s.closed).count();
    if st.streams.contains_key(&id) || active >= inner.limits.max_bulk_streams {
        // A duplicate ids a live stream we already know (ours use the other parity), so only the
        // peer's stream is reset; nothing local is touched.
        if st.priority.len() < inner.priority_cap() {
            st.priority.push_back(encode_reset(id));
        }
        drop(st);
        inner.write_wake.notify_one();
        return Ok(());
    }

    st.streams.insert(id, new_stream());
    drop(st);

    let pair = (
        HopBulkWriter {
            inner: inner.clone(),
            id,
        },
        HopBulkReader {
            inner: inner.clone(),
            id,
        },
    );
    match bulk_tx.try_send(pair) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Full(pair)) => {
            inner.abort_stream(id);
            drop(pair);
            Ok(())
        }
        Err(mpsc::error::TrySendError::Closed(pair)) => {
            drop(pair);
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "bulk receiver gone",
            ))
        }
    }
}

async fn writer_task<W>(
    mut w: W,
    inner: Arc<Inner>,
    mut control_rx: mpsc::UnboundedReceiver<OutControl>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    // The first frame is random padding: no fixed-size magic/version at the start of the stream.
    let padding = encode_padding(random_padding_len());
    if write_raw(&mut w, &padding, &inner).await.is_err() {
        inner.end_session(write_failed());
        return;
    }
    if flush_stream(&mut w, &inner).await.is_err() {
        inner.end_session(write_failed());
        return;
    }
    // One PING right away so rtt() has a sample quickly.
    inner.queue_ping();

    loop {
        if inner.is_closed() {
            return;
        }
        let closing = inner.is_closing();
        let mut bytes: Vec<u8> = Vec::with_capacity(MAX_WRITE_BATCH);
        let mut fins: Vec<u32> = Vec::new();

        while bytes.len() < MAX_WRITE_BATCH {
            let mut progressed = false;
            if closing {
                // Accepted control first, then GOAWAY and the other internal frames.
                if let Ok(item) = control_rx.try_recv() {
                    let frame = inner.take_control(item);
                    HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                    bytes.extend_from_slice(&frame);
                    progressed = true;
                } else if let Some(frame) = inner.pop_priority() {
                    HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                    bytes.extend_from_slice(&frame);
                    progressed = true;
                }
            } else if let Some(frame) = inner.pop_priority() {
                HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                bytes.extend_from_slice(&frame);
                progressed = true;
            } else {
                // Receipt acks are the RTT signal: drain them into this pass, ahead of bulk.
                let acks = inner.drain_bulk_acks_into(&mut bytes);
                let credits = inner.drain_credits_into(&mut bytes);
                HopCounters::add(&inner.counters.ctl_bytes, (acks + credits) as u64);
                if acks > 0 || credits > 0 {
                    progressed = true;
                } else if let Ok(item) = control_rx.try_recv() {
                    let frame = inner.take_control(item);
                    HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                    bytes.extend_from_slice(&frame);
                    progressed = true;
                }
            }

            if progressed {
                continue;
            }
            if closing {
                break;
            }
            // Higher-priority work is checked every iteration, so bulk is only added while no
            // control or media is waiting.
            if let Some(item) = inner.pop_media() {
                // Picked immediately before this batch is written; a stale datagram is dropped.
                let age = Instant::now().duration_since(item.queued_at);
                if age <= inner.limits.media_deadline {
                    HopCounters::add(&inner.counters.media_sent, 1);
                    HopCounters::max(&inner.counters.media_age_max_ms, age.as_millis() as u64);
                    bytes.extend_from_slice(&encode_media(&item.data));
                } else {
                    HopCounters::add(&inner.counters.media_stale, 1);
                }
                continue;
            }
            let bulk = inner.pop_bulk_into(&mut bytes, &mut fins);
            if bulk > 0 {
                HopCounters::add(&inner.counters.bulk_bytes, bulk as u64);
                continue;
            }
            break;
        }

        if !bytes.is_empty() {
            if write_raw(&mut w, &bytes, &inner).await.is_err() {
                inner.end_session(write_failed());
                return;
            }
            if flush_stream(&mut w, &inner).await.is_err() {
                inner.end_session(write_failed());
                return;
            }
            for id in fins {
                inner.mark_frame_written(&encode_fin(id));
            }
            // Re-check the queues immediately: a full batch usually has more work, and waiting
            // on `write_wake` here would stall until some unrelated wake-up.
            continue;
        }

        if inner.is_closing() {
            if !inner.state.lock().priority.is_empty() {
                continue;
            }
            match control_rx.try_recv() {
                Ok(item) => {
                    let frame = inner.take_control(item);
                    HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                    if write_raw(&mut w, &frame, &inner).await.is_err() {
                        inner.end_session(write_failed());
                        return;
                    }
                    if flush_stream(&mut w, &inner).await.is_err() {
                        inner.end_session(write_failed());
                        return;
                    }
                    inner.mark_frame_written(&frame);
                    continue;
                }
                Err(mpsc::error::TryRecvError::Empty)
                | Err(mpsc::error::TryRecvError::Disconnected) => {}
            }
            // Everything accepted has been written; the timer cancels this at the close deadline.
            let _ = tokio::select! {
                biased;
                _ = inner.writer_stop.notified() => Err(()),
                res = w.shutdown() => res.map_err(|_| ()),
            };
            inner.end_session(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "session closed",
            ));
            return;
        }

        // Nothing to write right now: wait for work (including bulk window freed by DELIVERED),
        // stop, or an application control frame.
        tokio::select! {
            biased;
            _ = inner.writer_stop.notified() => {
                if inner.is_closed() {
                    return;
                }
            }
            maybe = control_rx.recv() => {
                if let Some(item) = maybe {
                    let frame = inner.take_control(item);
                    HopCounters::add(&inner.counters.ctl_bytes, frame.len() as u64);
                    if write_raw(&mut w, &frame, &inner).await.is_err() {
                        inner.end_session(write_failed());
                        return;
                    }
                    if flush_stream(&mut w, &inner).await.is_err() {
                        inner.end_session(write_failed());
                        return;
                    }
                    inner.mark_frame_written(&frame);
                }
            }
            _ = inner.write_wake.notified() => {}
        }
    }
}

async fn timer_task(inner: Arc<Inner>) {
    loop {
        if inner.is_closed() {
            return;
        }
        let deadline = inner.timer_deadline();
        tokio::select! {
            biased;
            _ = inner.timer_stop.notified() => return,
            _ = inner.timer_wake.notified() => {}
            _ = tokio::time::sleep_until(deadline) => {}
        }
        if inner.is_closed() {
            return;
        }
        inner.check_timers();
    }
}

/// Periodic `tcp-hop/stats` line. It reads counters only, so a blocked writer still produces lines;
/// it exits with the session (the final line is always emitted).
fn spawn_stats_trace(inner: Arc<Inner>, meta: HopTraceMeta) {
    if !trace_enabled() {
        return;
    }
    tokio::spawn(async move {
        let mut previous = HopStats::default();
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                _ = inner.closed_notify.notified() => {}
            }
            let closed = inner.is_closed();
            let now = inner.stats_snapshot();
            let traffic = stats_has_traffic(&previous, &now);
            if traffic || closed {
                tcp_trace(
                    "tcp-hop/stats",
                    &format_hop_stats(meta.dir, meta.remote, &now, closed),
                );
            }
            previous = now;
            if closed {
                return;
            }
        }
    });
}

fn stats_has_traffic(previous: &HopStats, now: &HopStats) -> bool {
    now.media_sent != previous.media_sent
        || now.media_stale != previous.media_stale
        || now.media_overflow != previous.media_overflow
        || now.ctl_bytes != previous.ctl_bytes
        || now.bulk_bytes != previous.bulk_bytes
        || now.tx_bytes != previous.tx_bytes
        || now.rx_bytes != previous.rx_bytes
        || now.media_rx != previous.media_rx
        || now.media_q_peak > 0
        || !now.media_age_max.is_zero()
        || !now.write_block_max.is_zero()
        || !now.write_busy.is_zero()
        || !now.read_gap_max.is_zero()
}

fn format_hop_stats(dir: &str, remote: SocketAddr, s: &HopStats, final_: bool) -> String {
    let rtt = s.rtt.map_or(0, |d| d.as_millis());
    let rtt_base = s
        .rtt_base
        .map(|d| format!(" rtt_base_ms={}", d.as_millis()))
        .unwrap_or_default();
    format!(
        "dir={dir} remote={remote}{} age_s={} rtt_ms={rtt}{rtt_base} \
         media_q={}/{} media_sent={} media_stale={} media_overflow={} media_age_max_ms={} \
         ctl_bytes={} bulk_bytes={} tx_bytes={} write_block_max_ms={} write_busy_ms={} \
         rx_bytes={} media_rx={} read_gap_max_ms={} bulk_inflight={} send_credit={}",
        if final_ { " FINAL" } else { "" },
        s.age.as_secs(),
        s.media_q,
        s.media_q_peak,
        s.media_sent,
        s.media_stale,
        s.media_overflow,
        s.media_age_max.as_millis(),
        s.ctl_bytes,
        s.bulk_bytes,
        s.tx_bytes,
        s.write_block_max.as_millis(),
        s.write_busy.as_millis(),
        s.rx_bytes,
        s.media_rx,
        s.read_gap_max.as_millis(),
        s.bulk_inflight,
        s.send_credit,
    )
}

async fn reader_task<R>(
    mut r: R,
    inner: Arc<Inner>,
    control_tx: mpsc::Sender<Vec<u8>>,
    media_tx: MediaSender,
    bulk_tx: mpsc::Sender<(HopBulkWriter, HopBulkReader)>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    loop {
        let frame = tokio::select! {
            biased;
            _ = inner.reader_stop.notified() => break,
            // The owner dropped the control receiver: nobody is left to consume the hop.
            _ = control_tx.closed() => {
                inner.end_session(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "control receiver gone",
                ));
                break;
            }
            res = read_frame(&mut r) => match res {
                Ok(frame) => frame,
                Err(err) => {
                    inner.end_session(err);
                    break;
                }
            },
        };
        // Count every frame as received before any inbound backpressure or dispatch work.
        inner.note_received();
        match frame {
            InFrame::Padding => {}
            InFrame::Control(payload) => {
                // Backpressure on the TCP stream is intended, but a session end must win. The
                // send is polled first so a frame already read from the stream is still delivered
                // if the session is ending at the same time.
                let sent = tokio::select! {
                    biased;
                    res = control_tx.send(payload) => res.is_ok(),
                    _ = inner.reader_stop.notified() => false,
                };
                if !sent {
                    if !inner.is_closed() {
                        inner.end_session(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "control receiver gone",
                        ));
                    }
                    break;
                }
            }
            InFrame::Media(payload) => {
                // Media is best-effort: on overflow the OLDEST datagram is dropped, and a dropped
                // receiver just means the queue is never drained (bounded and overwritten).
                HopCounters::add(&inner.counters.media_rx, 1);
                media_tx.push(payload);
            }
            InFrame::BulkOpen(id) => {
                if let Err(err) = accept_bulk_arc(&inner, id, &bulk_tx) {
                    inner.end_session(err);
                    break;
                }
            }
            InFrame::BulkData(id, data) => {
                // Receipt ack first, for every data frame, whatever the stream's state: the
                // sender's session window is freed by arrival, not by an application read.
                inner.note_bulk_receipt(id, data.len() as u32);
                if let Err(err) = inner.on_bulk_data(id, data) {
                    inner.end_session(err);
                    break;
                }
            }
            InFrame::BulkCredit(id, add) => {
                if let Err(err) = inner.on_bulk_credit(id, add) {
                    inner.end_session(err);
                    break;
                }
            }
            InFrame::BulkDelivered(id, add) => inner.on_bulk_delivered(id, add),
            InFrame::BulkSessionCredit(add) => {
                if let Err(err) = inner.on_bulk_session_credit(add) {
                    inner.end_session(err);
                    break;
                }
            }
            InFrame::BulkFin(id) => inner.on_bulk_fin(id),
            InFrame::BulkReset(id) => inner.on_bulk_reset(id),
            InFrame::BulkStop(id) => inner.on_bulk_stop(id),
            InFrame::Ping(token) => inner.queue_pong(token),
            InFrame::Pong(token) => inner.on_pong(token),
            InFrame::Goaway => {
                inner.end_session(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "peer sent GOAWAY",
                ));
                break;
            }
        }
    }
}

async fn write_raw<W>(w: &mut W, frame: &[u8], inner: &Arc<Inner>) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let started = Instant::now();
    let res = tokio::select! {
        biased;
        _ = inner.writer_stop.notified() => Err(closed_error()),
        res = w.write_all(frame) => res,
    };
    inner.counters.note_write(started.elapsed());
    if res.is_ok() {
        HopCounters::add(&inner.counters.tx_bytes, frame.len() as u64);
    }
    res
}

async fn flush_stream<W>(w: &mut W, inner: &Arc<Inner>) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let started = Instant::now();
    let res = tokio::select! {
        biased;
        _ = inner.writer_stop.notified() => Err(closed_error()),
        res = w.flush() => res,
    };
    inner.counters.note_write(started.elapsed());
    res
}

enum InFrame {
    Padding,
    Control(Vec<u8>),
    Media(Vec<u8>),
    BulkOpen(u32),
    BulkData(u32, Vec<u8>),
    BulkCredit(u32, u32),
    BulkDelivered(u32, u32),
    BulkSessionCredit(u32),
    BulkFin(u32),
    BulkReset(u32),
    BulkStop(u32),
    Ping(u64),
    Pong(u64),
    Goaway,
}

async fn read_frame<R>(r: &mut R) -> io::Result<InFrame>
where
    R: AsyncRead + Unpin,
{
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).await?;
    match tag[0] {
        FRAME_PADDING => {
            let len = read_u16(r).await? as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await?;
            Ok(InFrame::Padding)
        }
        FRAME_CONTROL => {
            let len = read_u32(r).await? as usize;
            if len > MAX_CONTROL_PAYLOAD {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "control frame exceeds 64 KiB",
                ));
            }
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await?;
            Ok(InFrame::Control(buf))
        }
        FRAME_MEDIA => {
            let len = read_u16(r).await? as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await?;
            Ok(InFrame::Media(buf))
        }
        FRAME_BULK_OPEN => Ok(InFrame::BulkOpen(read_u32(r).await?)),
        FRAME_BULK_DATA => {
            let id = read_u32(r).await?;
            let len = read_u16(r).await? as usize;
            let mut buf = vec![0u8; len];
            r.read_exact(&mut buf).await?;
            Ok(InFrame::BulkData(id, buf))
        }
        FRAME_BULK_CREDIT => {
            let id = read_u32(r).await?;
            let add = read_u32(r).await?;
            Ok(InFrame::BulkCredit(id, add))
        }
        FRAME_BULK_DELIVERED => {
            let id = read_u32(r).await?;
            let add = read_u32(r).await?;
            Ok(InFrame::BulkDelivered(id, add))
        }
        FRAME_BULK_SESSION_CREDIT => Ok(InFrame::BulkSessionCredit(read_u32(r).await?)),
        FRAME_BULK_FIN => Ok(InFrame::BulkFin(read_u32(r).await?)),
        FRAME_BULK_RESET => Ok(InFrame::BulkReset(read_u32(r).await?)),
        FRAME_BULK_STOP => Ok(InFrame::BulkStop(read_u32(r).await?)),
        FRAME_PING => Ok(InFrame::Ping(read_u64(r).await?)),
        FRAME_PONG => Ok(InFrame::Pong(read_u64(r).await?)),
        FRAME_GOAWAY => Ok(InFrame::Goaway),
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown frame type {other:#04x}"),
        )),
    }
}

async fn read_u16<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u16> {
    let mut buf = [0u8; 2];
    r.read_exact(&mut buf).await?;
    Ok(u16::from_be_bytes(buf))
}

async fn read_u32<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf).await?;
    Ok(u32::from_be_bytes(buf))
}

async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).await?;
    Ok(u64::from_be_bytes(buf))
}

fn random_padding_len() -> u16 {
    let mut byte = [0u8; 1];
    let mut rng = OsRng;
    if rng.try_fill_bytes(&mut byte).is_ok() {
        byte[0] as u16
    } else {
        0
    }
}

fn encode_padding(len: u16) -> Vec<u8> {
    let mut frame = Vec::with_capacity(3 + len as usize);
    frame.push(FRAME_PADDING);
    frame.extend_from_slice(&len.to_be_bytes());
    let mut payload = vec![0u8; len as usize];
    let mut rng = OsRng;
    let _ = rng.try_fill_bytes(&mut payload);
    frame.extend_from_slice(&payload);
    frame
}

fn encode_control(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(FRAME_CONTROL);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn encode_media(payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(3 + payload.len());
    frame.push(FRAME_MEDIA);
    frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn encode_open(id: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5);
    frame.push(FRAME_BULK_OPEN);
    frame.extend_from_slice(&id.to_be_bytes());
    frame
}

#[cfg(test)]
fn encode_data(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(7 + payload.len());
    frame.push(FRAME_BULK_DATA);
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn encode_delivered(id: u32, add: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9);
    frame.push(FRAME_BULK_DELIVERED);
    frame.extend_from_slice(&id.to_be_bytes());
    frame.extend_from_slice(&add.to_be_bytes());
    frame
}

fn encode_fin(id: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5);
    frame.push(FRAME_BULK_FIN);
    frame.extend_from_slice(&id.to_be_bytes());
    frame
}

fn encode_stop(id: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5);
    frame.push(FRAME_BULK_STOP);
    frame.extend_from_slice(&id.to_be_bytes());
    frame
}

fn encode_reset(id: u32) -> Vec<u8> {
    let mut frame = Vec::with_capacity(5);
    frame.push(FRAME_BULK_RESET);
    frame.extend_from_slice(&id.to_be_bytes());
    frame
}

fn encode_ping(token: u64) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9);
    frame.push(FRAME_PING);
    frame.extend_from_slice(&token.to_be_bytes());
    frame
}

fn encode_pong(token: u64) -> Vec<u8> {
    let mut frame = Vec::with_capacity(9);
    frame.push(FRAME_PONG);
    frame.extend_from_slice(&token.to_be_bytes());
    frame
}

fn encode_goaway() -> Vec<u8> {
    vec![FRAME_GOAWAY]
}

fn closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "hop session closed")
}

fn write_failed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "hop write failed")
}

fn session_error(kind: Option<io::ErrorKind>) -> io::Error {
    io::Error::new(
        kind.unwrap_or(io::ErrorKind::ConnectionAborted),
        "hop session ended",
    )
}

fn reset_error() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionReset, "bulk stream reset")
}

fn stream_gone() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "bulk stream gone")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::duplex;
    use tokio::time::timeout;

    #[test]
    fn the_drop_oldest_queue_keeps_the_newest_items() {
        let (tx, mut rx) = drop_oldest_queue::<u8>(3);
        for i in 0..5 {
            tx.push(i);
        }
        assert_eq!(rx.try_recv(), Some(2));
        assert_eq!(rx.try_recv(), Some(3));
        assert_eq!(rx.try_recv(), Some(4));
        assert_eq!(rx.try_recv(), None);
        tx.close();
    }

    #[test]
    fn bulk_window_first_sample_does_not_close_a_round() {
        let mut window = BulkWindow::new();
        let t0 = Instant::now();
        window.note_inflight(window.cwnd);
        window.on_sample(t0, Duration::from_millis(50));
        assert_eq!(
            window.cwnd, BULK_INITIAL_CWND,
            "the first sample only starts the round"
        );
    }

    #[test]
    fn bulk_window_grows_by_a_quarter_per_round_when_samples_stay_at_base() {
        let base = Duration::from_millis(50);
        let mut window = BulkWindow::new();
        let t0 = Instant::now();
        window.note_inflight(window.cwnd);
        window.on_sample(t0, base);
        let mut previous = window.cwnd;
        for round in 1..=4u32 {
            window.note_inflight(window.cwnd);
            window.on_sample(t0 + base * round, base);
            let expected = previous + (previous / 4).max(MAX_BULK_DATA);
            assert_eq!(window.cwnd, expected, "round {round}");
            previous = expected;
        }
        assert!(window.cwnd > BULK_INITIAL_CWND);
    }

    #[test]
    fn bulk_window_shrinks_and_skips_a_round_when_the_queue_builds() {
        let base = Duration::from_millis(50);
        let mut window = BulkWindow::new();
        let t0 = Instant::now();
        window.note_inflight(window.cwnd);
        window.on_sample(t0, base);
        window.note_inflight(window.cwnd);
        window.on_sample(t0 + base, base);
        let before = window.cwnd;

        // A round whose minimum is base + 60 ms: extra delay above twice the 15 ms target.
        let high = base + Duration::from_millis(60);
        window.note_inflight(before);
        window.on_sample(t0 + Duration::from_millis(110), high);
        let factor = ((base + BULK_QUEUE_TARGET).as_secs_f64() / high.as_secs_f64())
            .clamp(0.5, 0.85);
        let expected = ((before as f64 * factor) as usize).max(BULK_MIN_CWND);
        assert_eq!(window.cwnd, expected);
        assert!(window.skip_round, "the next round must be skipped");

        // The skipped round must not change the window even with a clean sample.
        let shrunk = window.cwnd;
        window.note_inflight(window.cwnd);
        window.on_sample(t0 + Duration::from_millis(170), base);
        assert_eq!(window.cwnd, shrunk);
    }

    #[test]
    fn bulk_window_never_shrinks_below_the_minimum() {
        let base = Duration::from_millis(50);
        let mut window = BulkWindow::new();
        let t0 = Instant::now();
        window.note_inflight(window.cwnd);
        window.on_sample(t0, base);
        // Keep sampling base + 350 ms while the 50 ms bucket is still the path minimum, so every
        // closing round shrinks by the clamped factor until the floor stops it.
        for step in 1..=24u32 {
            window.note_inflight(window.cwnd);
            window.on_sample(t0 + Duration::from_millis(400) * step, Duration::from_millis(400));
        }
        assert_eq!(window.cwnd, BULK_MIN_CWND);
    }

    #[test]
    fn unknown_stream_data_is_not_acked() {
        let mut state = State::new();
        assert!(state.streams.insert(7, new_stream()).is_none());
        assert!(state.merge_bulk_ack(7, 100));
        assert!(state.merge_bulk_ack(7, 50));
        assert_eq!(state.bulk_acks.get(&7), Some(&150));
        // An unknown id is not recorded, so a peer cannot grow the map with distinct ids.
        assert!(!state.merge_bulk_ack(9, 100));
        assert!(!state.bulk_acks.contains_key(&9));
        assert_eq!(state.bulk_acks.len(), 1);
    }

    fn session_pair(limits: HopLimits) -> (HopSession, HopInbound, HopSession, HopInbound) {
        let (a, b) = duplex(64 * 1024);
        let (sa, ia) = HopSession::start(a, HopRole::Dialer, limits);
        let (sb, ib) = HopSession::start(b, HopRole::Listener, limits);
        (sa, ia, sb, ib)
    }

    async fn recv_control(rx: &mut mpsc::Receiver<Vec<u8>>, wait: Duration) -> Vec<u8> {
        timeout(wait, rx.recv())
            .await
            .expect("control frame within time")
            .expect("control channel open")
    }

    async fn recv_bulk(
        rx: &mut mpsc::Receiver<(HopBulkWriter, HopBulkReader)>,
        wait: Duration,
    ) -> (HopBulkWriter, HopBulkReader) {
        timeout(wait, rx.recv())
            .await
            .expect("bulk stream within time")
            .expect("bulk channel open")
    }

    async fn first_media<R: AsyncRead + Unpin>(mut r: R, wait: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + wait;
        loop {
            let frame = match tokio::time::timeout_at(deadline, read_frame(&mut r)).await {
                Ok(Ok(frame)) => frame,
                _ => return None,
            };
            if let InFrame::Media(payload) = frame {
                return Some(payload);
            }
        }
    }

    async fn collect_media<R: AsyncRead + Unpin>(mut r: R, wait: Duration) -> Vec<Vec<u8>> {
        let deadline = Instant::now() + wait;
        let mut out = Vec::new();
        loop {
            let frame = match tokio::time::timeout_at(deadline, read_frame(&mut r)).await {
                Ok(Ok(frame)) => frame,
                _ => break,
            };
            if let InFrame::Media(payload) = frame {
                out.push(payload);
            }
        }
        out
    }

    /// Throttled pipe. The pause is charged per `bytes_per_pause` actually forwarded, not per
    /// read, so small control frames are not penalised by the bulk throttle.
    async fn forward<R, W>(
        mut r: R,
        mut w: W,
        chunk: usize,
        bytes_per_pause: usize,
        pause: Duration,
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut buf = vec![0u8; chunk];
        let mut forwarded = 0usize;
        loop {
            match r.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    if w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                    forwarded += n;
                    if forwarded >= bytes_per_pause {
                        forwarded = 0;
                        tokio::time::sleep(pause).await;
                    }
                }
                Err(_) => break,
            }
        }
    }

    /// An explicit write gate: the writer stays pending on its very first frame until opened, so
    /// queued media can be aged deliberately instead of relying on a tight timing margin.
    struct Gate {
        open: AtomicBool,
        waker: Mutex<Option<Waker>>,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                open: AtomicBool::new(false),
                waker: Mutex::new(None),
            })
        }

        fn open(&self) {
            self.open.store(true, Ordering::SeqCst);
            if let Some(waker) = self.waker.lock().take() {
                waker.wake();
            }
        }

        fn close(&self) {
            self.open.store(false, Ordering::SeqCst);
        }

        fn wait(&self, cx: &Context<'_>) -> bool {
            if self.open.load(Ordering::SeqCst) {
                return true;
            }
            *self.waker.lock() = Some(cx.waker().clone());
            // Re-check so an `open()` between the load and the store cannot be lost.
            self.open.load(Ordering::SeqCst)
        }
    }

    struct GatedWrite<S> {
        inner: S,
        gate: Arc<Gate>,
    }

    impl<S: AsyncRead + Unpin> AsyncRead for GatedWrite<S> {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for GatedWrite<S> {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            if !this.gate.wait(cx) {
                return Poll::Pending;
            }
            Pin::new(&mut this.inner).poll_write(cx, buf)
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if !this.gate.wait(cx) {
                return Poll::Pending;
            }
            Pin::new(&mut this.inner).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            let this = self.get_mut();
            if !this.gate.wait(cx) {
                return Poll::Pending;
            }
            Pin::new(&mut this.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_frames_arrive_in_order() {
        let (_a, mut ia, _b, mut ib) = session_pair(HopLimits::default());

        let mut sent = Vec::new();
        for i in 0..100u32 {
            let payload = vec![(i % 251) as u8; (i as usize % 1000) + 1];
            sent.push(payload.clone());
            _a.send_control(&payload).await.expect("send control");
        }
        for expected in &sent {
            let got = recv_control(&mut ib.control, Duration::from_secs(2)).await;
            assert_eq!(&got, expected, "control frames must arrive whole and in order");
        }

        let too_big = vec![0u8; MAX_CONTROL_PAYLOAD + 1];
        assert!(
            _a.send_control(&too_big).await.is_err(),
            "oversized control frame must be refused on send"
        );
        let _ = &mut ia;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn media_datagrams_arrive() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        a.send_media(b"media-1").expect("send media");
        let got = timeout(Duration::from_secs(2), ib.media.recv())
            .await
            .expect("media within time")
            .expect("media channel open");
        assert_eq!(got, b"media-1");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stats_count_media_sent_and_received() {
        let limits = HopLimits {
            media_deadline: Duration::from_secs(10),
            ..HopLimits::default()
        };
        let (a, _ia, b, mut ib) = session_pair(limits);
        let sent = 8u8;
        for i in 0..sent {
            a.send_media(&[i; 64]).expect("send media");
        }
        for _ in 0..sent {
            timeout(Duration::from_secs(2), ib.media.recv())
                .await
                .expect("media within time")
                .expect("media channel open");
        }
        let sa = a.stats();
        let sb = b.stats();
        assert_eq!(sa.media_sent, u64::from(sent));
        assert_eq!(sb.media_rx, u64::from(sent));
        assert!(sa.tx_bytes > 0, "written frames count as tx bytes");
        assert!(sb.rx_bytes > 0, "received frames count as rx bytes");
        assert!(
            sa.media_age_max < Duration::from_secs(5),
            "a fresh datagram's queued age is small: {:?}",
            sa.media_age_max
        );
        println!(
            "{}",
            format_hop_stats("out", "127.0.0.1:9".parse().expect("addr"), &sa, false)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stats_count_a_stale_media_datagram_as_stale() {
        let limits = HopLimits {
            media_deadline: Duration::from_millis(150),
            ..HopLimits::default()
        };
        let (a, b) = duplex(64 * 1024);
        let gate = Gate::new();
        let (session, _inbound) = HopSession::start(
            GatedWrite {
                inner: a,
                gate: gate.clone(),
            },
            HopRole::Dialer,
            limits,
        );

        tokio::time::sleep(Duration::from_millis(50)).await;
        session.send_media(b"old").expect("send old media");
        tokio::time::sleep(Duration::from_millis(600)).await;
        session.send_media(b"new").expect("send new media");
        gate.open();

        let first = first_media(b, Duration::from_secs(2)).await;
        assert_eq!(first, Some(b"new".to_vec()));
        let stats = session.stats();
        assert_eq!(stats.media_sent, 1, "only the fresh datagram was written");
        assert!(stats.media_stale >= 1, "the aged datagram was dropped");
        session.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rtt_becomes_available_from_ping_pong() {
        let (a, _ia, _b, _ib) = session_pair(HopLimits::default());
        for _ in 0..100 {
            if let Some(rtt) = a.rtt() {
                assert!(rtt < Duration::from_secs(5), "rtt sample {rtt:?}");
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no RTT sample from PING/PONG");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_media_datagram_is_dropped_before_the_write() {
        let limits = HopLimits {
            media_deadline: Duration::from_millis(150),
            ..HopLimits::default()
        };
        let (a, b) = duplex(64 * 1024);
        let gate = Gate::new();
        let (session, _inbound) = HopSession::start(
            GatedWrite {
                inner: a,
                gate: gate.clone(),
            },
            HopRole::Dialer,
            limits,
        );

        // The writer is blocked on its first frame; age "old" well past the deadline, then queue
        // a fresh datagram and release the writer. There is no tight margin here.
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.send_media(b"old").expect("send old media");
        tokio::time::sleep(Duration::from_millis(600)).await;
        session.send_media(b"new").expect("send new media");
        gate.open();

        let first = first_media(b, Duration::from_secs(2)).await;
        assert_eq!(
            first,
            Some(b"new".to_vec()),
            "a media datagram older than the deadline is dropped before it reaches the write"
        );
        session.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_full_media_queue_drops_the_oldest() {
        let limits = HopLimits {
            media_queue: 4,
            media_deadline: Duration::from_secs(10),
            ..HopLimits::default()
        };
        let (a, b) = duplex(1);
        let (session, _inbound) = HopSession::start(a, HopRole::Dialer, limits);

        tokio::time::sleep(Duration::from_millis(20)).await;
        for i in 0..10u8 {
            session.send_media(&[i]).expect("send media");
        }

        let medias = collect_media(b, Duration::from_millis(500)).await;
        let payloads: Vec<u8> = medias.iter().map(|m| m[0]).collect();
        assert_eq!(
            payloads,
            vec![6, 7, 8, 9],
            "a full media queue drops the oldest datagram"
        );
        session.close();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_stream_carries_eight_mebibytes_byte_exact_and_fin_gives_eof() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        let data: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 256) as u8).collect();
        let expected = data.clone();
        let writer = tokio::spawn(async move {
            w.write_all(&data).await.expect("write bulk");
            w.shutdown().await.expect("shutdown bulk");
        });

        let mut got = Vec::new();
        pr.read_to_end(&mut got).await.expect("read bulk");
        writer.await.expect("writer task");

        assert_eq!(got.len(), expected.len());
        assert_eq!(got, expected, "bulk payload must arrive byte-exact");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_bulk_writer_delivers_buffered_bytes_then_end_of_stream() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        w.write_all(b"partial").await.expect("write partial");
        // No shutdown: a drop is a graceful finish, as quinn's SendStream drop.
        drop(w);

        let mut got = Vec::new();
        timeout(Duration::from_secs(2), pr.read_to_end(&mut got))
            .await
            .expect("end-of-stream within time")
            .expect("a clean end, not a reset");
        assert_eq!(got, b"partial", "the buffered bytes arrive before the FIN");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_bulk_writer_finishes_only_its_direction() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, mut r) = a.open_bulk().await.expect("open bulk");
        let (mut pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        w.write_all(b"partial").await.expect("write partial");
        w.flush().await.expect("flush partial");
        drop(w);

        // The peer's reader gets the buffered bytes, then end-of-stream.
        let mut buffered = Vec::new();
        timeout(Duration::from_secs(2), pr.read_to_end(&mut buffered))
            .await
            .expect("buffered data within time")
            .expect("a clean end after the buffered bytes");
        assert_eq!(buffered, b"partial");

        // The peer's WRITER is untouched: its data reaches our still-open reader.
        pw.write_all(b"reply").await.expect("peer writer unaffected");
        let mut got = [0u8; 5];
        timeout(Duration::from_secs(2), r.read_exact(&mut got))
            .await
            .expect("reply within time")
            .expect("reply delivered");
        assert_eq!(&got, b"reply");
    }

    /// Dropping both halves (send then recv, or recv then send) must not discard the bytes queued
    /// before the drop: a whole `BulkStream` is dropped send first, so the reader's drop used to
    /// remove the entry and lose them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_both_halves_delivers_buffered_bytes_then_eof_in_either_order() {
        for send_first in [true, false] {
            let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
            let (mut w, r) = a.open_bulk().await.expect("open bulk");
            let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
            w.write_all(b"payload").await.expect("write payload");
            if send_first {
                drop(w);
                drop(r);
            } else {
                drop(r);
                drop(w);
            }
            let mut got = Vec::new();
            timeout(Duration::from_secs(2), pr.read_to_end(&mut got))
                .await
                .expect("end-of-stream within time (send_first={send_first})")
                .expect("a clean end, not a reset");
            assert_eq!(got, b"payload", "queued bytes arrive (send_first={send_first})");
        }
    }

    /// Dropping our reader while the peer is still writing sends STOP, but the peer's data already
    /// on the wire keeps arriving. That is the normal race, not a protocol error: the hop session
    /// must survive it and carry the next stream.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_in_flight_after_our_stop_does_not_end_the_hop_session() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let writer = tokio::spawn(async move {
            let chunk = vec![7_u8; 16 * 1024];
            // Writes until the peer's STOP reaches us; the error itself is the expected end.
            loop {
                if w.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        // Read for a while so credit flows and the writer keeps frames on the wire, then drop the
        // reader mid-stream: whatever the writer sent before our STOP reaches it is in flight.
        let mut buf = vec![0_u8; 64 * 1024];
        let mut read = 0_usize;
        while read < 4 * 1024 * 1024 {
            let n = timeout(Duration::from_secs(2), pr.read(&mut buf))
                .await
                .expect("data keeps coming")
                .expect("read");
            assert!(n > 0, "no end before we stop reading");
            read += n;
        }
        drop(pr);
        timeout(Duration::from_secs(5), writer)
            .await
            .expect("the writer sees the STOP")
            .expect("writer task");

        let (mut w2, _r2) = a.open_bulk().await.expect("the session still opens streams");
        let (_pw2, mut pr2) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        w2.write_all(b"after").await.expect("write on the next stream");
        w2.shutdown().await.expect("finish the next stream");
        let mut got = Vec::new();
        timeout(Duration::from_secs(2), pr2.read_to_end(&mut got))
            .await
            .expect("the next stream ends within time")
            .expect("a clean end");
        assert_eq!(got, b"after");
    }

    /// A stream whose last handle went away is kept only to finish sending; it is gone once the FIN
    /// is on the wire, so it does not count against the stream limit for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stream_lingering_after_the_last_drop_is_freed_once_its_fin_goes_out() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        w.write_all(b"tail").await.expect("write tail");
        // Reader first: the writer's drop leaves the entry with no handles, kept for its FIN.
        drop(r);
        drop(w);
        let mut got = Vec::new();
        timeout(Duration::from_secs(2), pr.read_to_end(&mut got))
            .await
            .expect("end-of-stream within time")
            .expect("a clean end");
        assert_eq!(got, b"tail");
        let deadline = Instant::now() + Duration::from_secs(2);
        while !a.inner.state.lock().streams.is_empty() {
            assert!(Instant::now() < deadline, "the lingering entry is freed after the FIN");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_bulk_reader_stops_only_the_peer_writer() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, r) = a.open_bulk().await.expect("open bulk");
        let (mut pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        drop(r); // sends BULK_STOP to the peer
        tokio::time::sleep(Duration::from_millis(50)).await;

        let failed = timeout(Duration::from_secs(2), pw.write_all(b"x")).await;
        assert!(
            matches!(failed, Ok(Err(_))),
            "the peer writer must fail after BULK_STOP, got {failed:?}"
        );

        // OUR writer is untouched: its data reaches the peer's still-open reader.
        w.write_all(b"still").await.expect("our writer unaffected");
        let mut got = [0u8; 5];
        timeout(Duration::from_secs(2), pr.read_exact(&mut got))
            .await
            .expect("data within time")
            .expect("data delivered");
        assert_eq!(&got, b"still");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_bulk_stream_does_not_stop_another_stream_or_control() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w1, _r1) = a.open_bulk().await.expect("open stalled stream");
        let (mut w2, _r2) = a.open_bulk().await.expect("open live stream");
        let (_pw1, _pr1) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let (_pw2, mut pr2) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        // More than one fixed stream window: the writer must really stall (the receiver never
        // reads), while the live stream and control still get through.
        let stalled = tokio::spawn(async move {
            w1.write_all(&vec![7u8; BULK_STREAM_WINDOW + 1024 * 1024])
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !stalled.is_finished(),
            "the stalled writer must really be pending (receiver never reads)"
        );

        w2.write_all(b"hello").await.expect("write live stream");
        w2.shutdown().await.expect("finish live stream");
        let mut got = Vec::new();
        timeout(Duration::from_secs(2), pr2.read_to_end(&mut got))
            .await
            .expect("live stream within time")
            .expect("live stream read");
        assert_eq!(got, b"hello");

        a.send_control(b"control-while-stalled")
            .await
            .expect("send control");
        let control = recv_control(&mut ib.control, Duration::from_millis(500)).await;
        assert_eq!(control, b"control-while-stalled");

        stalled.abort();
        let _ = stalled.await;
    }

    /// A peer that does not read holds nobody: its frames wait up to the limit, then a new one is refused.
    #[tokio::test]
    async fn control_to_a_peer_that_does_not_read_is_refused_not_waited_for() {
        let (io, _peer_never_reads) = tokio::io::duplex(1024);
        let (session, _inbound) = HopSession::start(io, HopRole::Dialer, HopLimits::default());
        let frame = vec![1_u8; MAX_CONTROL_PAYLOAD];
        let sends = async {
            let mut taken = 0;
            loop {
                match session.send_control(&frame).await {
                    Ok(()) => taken += 1,
                    Err(error) => break (taken, error),
                }
            }
        };
        let (taken, refused) = timeout(Duration::from_secs(5), sends).await.expect("no send waits for the peer");
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        // The writer may have taken a few to its batch before it stuck.
        assert!(taken >= CONTROL_BYTES_MAX / frame.len() && taken <= CONTROL_BYTES_MAX / frame.len() + 8, "{taken}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_window_is_freed_by_receipt_not_by_reading() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        // Stream A: written, but its reader is never polled.
        let (mut w1, _r1) = a.open_bulk().await.expect("open stalled stream");
        let (_pw1, _pr1) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let stalled = tokio::spawn(async move { w1.write_all(&vec![7u8; 1024 * 1024]).await });

        // Stream B: written and read to the end on the same session.
        let (mut w2, _r2) = a.open_bulk().await.expect("open live stream");
        let (_pw2, mut pr2) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let data = vec![9u8; 512 * 1024];
        let expected_len = data.len();
        let writer = tokio::spawn(async move {
            w2.write_all(&data).await.expect("write live stream");
            w2.shutdown().await.expect("shutdown live stream");
        });

        let mut got = Vec::new();
        timeout(Duration::from_secs(5), pr2.read_to_end(&mut got))
            .await
            .expect("live stream must complete while the other is unread")
            .expect("live stream read");
        assert_eq!(got.len(), expected_len);
        writer.await.expect("writer task");

        stalled.abort();
        let _ = stalled.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_reader_with_unread_data_does_not_shrink_the_window() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let mut stalled = Vec::new();
        for _ in 0..3 {
            let (mut w, _r) = a.open_bulk().await.expect("open bulk");
            let (_pw, pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
            // Keep the writer alive so the stream is not removed while its window would leak.
            let writer = tokio::spawn(async move { w.write_all(&vec![3u8; 1024 * 1024]).await });
            // Let data reach the peer, then drop the reader with bytes still unread.
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(pr);
            stalled.push(writer);
        }

        let (mut w, _r) = a.open_bulk().await.expect("open fresh stream");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let data = vec![5u8; 4 * 1024 * 1024];
        let writer = tokio::spawn(async move {
            w.write_all(&data).await.expect("write fresh stream");
            w.shutdown().await.expect("shutdown fresh stream");
        });
        let mut got = Vec::new();
        timeout(Duration::from_secs(8), pr.read_to_end(&mut got))
            .await
            .expect("fresh stream must complete after dropped readers")
            .expect("fresh stream read");
        assert_eq!(got.len(), 4 * 1024 * 1024);
        writer.await.expect("writer task");

        for task in stalled {
            task.abort();
            let _ = task.await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocked_large_stream_is_not_starved_by_small_ones() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut large_w, _large_r) = a.open_bulk().await.expect("open large stream");
        let (_plarge_w, mut large_r) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        let done = Arc::new(AtomicBool::new(false));
        let mut small_tasks = Vec::new();
        for _ in 0..3 {
            let (mut w, _r) = a.open_bulk().await.expect("open small stream");
            let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
            let writer_done = Arc::clone(&done);
            small_tasks.push(tokio::spawn(async move {
                let chunk = [1u8; 4 * 1024];
                while !writer_done.load(Ordering::Relaxed) {
                    if w.write_all(&chunk).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }));
            let reader_done = Arc::clone(&done);
            small_tasks.push(tokio::spawn(async move {
                let mut buf = [0u8; 8 * 1024];
                while !reader_done.load(Ordering::Relaxed) {
                    match pr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            }));
        }

        let large_len = 4 * 1024 * 1024;
        let writer = tokio::spawn(async move {
            large_w
                .write_all(&vec![9u8; large_len])
                .await
                .expect("write large stream");
            large_w.shutdown().await.expect("shutdown large stream");
        });

        let mut got = Vec::new();
        timeout(Duration::from_secs(6), large_r.read_to_end(&mut got))
            .await
            .expect("large stream must not be starved by small ones")
            .expect("large stream read");
        assert_eq!(got.len(), large_len);
        writer.await.expect("large writer task");

        done.store(true, Ordering::SeqCst);
        for task in small_tasks {
            task.abort();
            let _ = task.await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn control_and_media_stay_low_latency_while_bulk_saturates_a_throttled_pipe() {
        let (ax, ay) = duplex(8 * 1024);
        let (bx, by) = duplex(8 * 1024);
        let (a, _ia) = HopSession::start(ax, HopRole::Dialer, HopLimits::default());
        let (_b, mut ib) = HopSession::start(bx, HopRole::Listener, HopLimits::default());

        let (ay_r, ay_w) = split(ay);
        let (by_r, by_w) = split(by);
        let forward_a_to_b = tokio::spawn(forward(
            ay_r,
            by_w,
            64 * 1024,
            64 * 1024,
            Duration::from_millis(10),
        ));
        let forward_b_to_a = tokio::spawn(forward(
            by_r,
            ay_w,
            64 * 1024,
            64 * 1024,
            Duration::from_millis(10),
        ));

        // Baseline over the same throttled pipe with no bulk at all.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut baseline_max = Duration::ZERO;
        for i in 0..10u8 {
            let start = Instant::now();
            a.send_control(&[i]).await.expect("send baseline control");
            let got = timeout(Duration::from_secs(2), ib.control.recv())
                .await
                .expect("baseline control within time")
                .expect("control channel open");
            assert_eq!(got, vec![i]);
            baseline_max = baseline_max.max(start.elapsed());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let reader = tokio::spawn(async move {
            let mut sink = Vec::new();
            pr.read_to_end(&mut sink).await.map(|_| sink.len())
        });
        let writer = tokio::spawn(async move {
            let data = vec![1u8; 2 * 1024 * 1024];
            w.write_all(&data).await?;
            w.shutdown().await?;
            Ok::<(), io::Error>(())
        });

        let mut bulk_max = Duration::ZERO;
        for i in 0..20u8 {
            let start = Instant::now();
            a.send_control(&[i]).await.expect("send control");
            let got = timeout(Duration::from_millis(500), ib.control.recv())
                .await
                .expect("control must not be starved by bulk")
                .expect("control channel open");
            assert_eq!(got, vec![i]);
            let elapsed = start.elapsed();
            bulk_max = bulk_max.max(elapsed);
            assert!(
                elapsed < Duration::from_millis(500),
                "control latency {elapsed:?} under bulk"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            bulk_max < baseline_max + Duration::from_millis(400),
            "bulk pushed control latency from {baseline_max:?} to {bulk_max:?}"
        );

        let written = timeout(Duration::from_secs(10), writer)
            .await
            .expect("bulk writer within time")
            .expect("bulk writer task");
        written.expect("bulk write");
        let read = timeout(Duration::from_secs(10), reader)
            .await
            .expect("bulk reader within time")
            .expect("bulk reader task");
        assert_eq!(read.expect("bulk read"), 2 * 1024 * 1024);

        forward_a_to_b.abort();
        forward_b_to_a.abort();
        let _ = forward_a_to_b.await;
        let _ = forward_b_to_a.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_frame_type_ends_the_session_with_invalid_data() {
        let (a, mut b) = duplex(64 * 1024);
        let (session, inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());

        b.write_all(&[0xEE]).await.expect("write garbage");
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("closed must fire")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(session.is_closed());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_open_over_the_stream_limit_is_reset_and_local_open_fails() {
        let limits = HopLimits {
            max_bulk_streams: 1,
            ..HopLimits::default()
        };
        let (a, mut b) = duplex(64 * 1024);
        let (_session, mut inbound) = HopSession::start(a, HopRole::Dialer, limits);

        b.write_all(&encode_open(0)).await.expect("open 0");
        let _first = recv_bulk(&mut inbound.bulk, Duration::from_secs(2)).await;
        b.write_all(&encode_open(2)).await.expect("open 2");

        let mut saw_reset = false;
        for _ in 0..50 {
            match timeout(Duration::from_secs(2), read_frame(&mut b)).await {
                Ok(Ok(InFrame::BulkReset(id))) => {
                    assert_eq!(id, 2);
                    saw_reset = true;
                    break;
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(saw_reset, "an open over the limit must be answered with RESET");

        let (a2, _b2) = duplex(64 * 1024);
        let (local, _inbound2) = HopSession::start(a2, HopRole::Dialer, limits);
        let _one = local.open_bulk().await.expect("first local stream");
        assert!(
            local.open_bulk().await.is_err(),
            "local open beyond the limit must fail"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn idle_timeout_ends_the_session() {
        let limits = HopLimits {
            keepalive: Duration::from_secs(5),
            idle_timeout: Duration::from_millis(100),
            ..HopLimits::default()
        };
        // The far end is a silent stream, not a session: two sessions would both time out and
        // the slower one would see the faster one's EOF instead.
        let (a, _silent) = duplex(64 * 1024);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, limits);
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("closed must fire")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_frame_is_padding_of_varying_length() {
        let mut lengths = HashSet::new();
        for _ in 0..20 {
            let (a, mut b) = duplex(64 * 1024);
            let (session, _inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());

            let mut header = [0u8; 3];
            timeout(Duration::from_secs(2), b.read_exact(&mut header))
                .await
                .expect("first frame header within time")
                .expect("first frame header");
            assert_eq!(header[0], FRAME_PADDING, "first frame must be PADDING");
            let len = u16::from_be_bytes([header[1], header[2]]);
            let mut payload = vec![0u8; len as usize];
            timeout(Duration::from_secs(2), b.read_exact(&mut payload))
                .await
                .expect("padding payload within time")
                .expect("padding payload");
            lengths.insert(len);
            session.close();
        }
        assert!(
            lengths.len() > 1,
            "padding length must vary between sessions: {lengths:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn peer_not_reading_still_hits_idle_timeout_and_close_deadline() {
        // Idle timeout fires while the writer is blocked on an unread stream.
        let idle = HopLimits {
            keepalive: Duration::from_secs(5),
            idle_timeout: Duration::from_millis(200),
            ..HopLimits::default()
        };
        let (a, _silent) = duplex(1);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, idle);
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("idle timeout must fire while a write is blocked")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // close() completes within its deadline even though the peer never reads.
        let (a2, _silent2) = duplex(1);
        let (session, inbound2) = HopSession::start(a2, HopRole::Dialer, HopLimits::default());
        let start = Instant::now();
        session.close();
        let _ = timeout(Duration::from_secs(5), inbound2.closed)
            .await
            .expect("close deadline must end the session")
            .expect("closed reason");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "close took {:?}",
            start.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn buffered_bulk_data_before_fin_and_goaway_is_readable_then_eof() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        w.write_all(b"hello").await.expect("write data");
        // Waits until the FIN is actually on the stream, so it is ordered after the data.
        w.shutdown().await.expect("send FIN");
        a.send_control(b"marker").await.expect("send marker");
        let marker = recv_control(&mut ib.control, Duration::from_secs(2)).await;
        assert_eq!(marker, b"marker");

        a.close();
        let _ = timeout(Duration::from_secs(2), ib.closed)
            .await
            .expect("GOAWAY within time")
            .expect("closed reason");

        // The session is closed now, but "hello" was already received and must still be readable.
        let mut got = Vec::new();
        pr.read_to_end(&mut got)
            .await
            .expect("buffered data then EOF");
        assert_eq!(got, b"hello");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_session_ends_the_peer_session() {
        let (a, _ia, b, ib) = session_pair(HopLimits::default());
        drop(a);
        let _ = timeout(Duration::from_secs(2), ib.closed)
            .await
            .expect("peer must see the session end")
            .expect("closed reason");
        assert!(b.is_closed(), "peer session must be closed");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_delivers_accepted_control_frames() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        // Establish the session first: otherwise close() can race the peer's very first write,
        // and a legitimate teardown swallows frames the peer had not read yet.
        for _ in 0..200 {
            if a.rtt().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(a.rtt().is_some(), "session did not establish");

        for i in 0..5u8 {
            a.send_control(&[i]).await.expect("send control");
        }
        a.close();
        for i in 0..5u8 {
            let got = recv_control(&mut ib.control, Duration::from_secs(2)).await;
            assert_eq!(got, vec![i]);
        }
        let _ = timeout(Duration::from_secs(2), ib.closed)
            .await
            .expect("GOAWAY within time")
            .expect("closed reason");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wrong_parity_open_ends_session_with_invalid_data() {
        let (a, mut b) = duplex(64 * 1024);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());

        // This side is the dialer, so the peer's valid ids are even; 1 is our own parity.
        b.write_all(&encode_open(1)).await.expect("wrong parity open");
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("closed must fire")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_after_fin_ends_session_with_invalid_data() {
        let (a, mut b) = duplex(64 * 1024);
        let (_session, mut inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());

        b.write_all(&encode_open(0)).await.expect("open");
        let _pair = recv_bulk(&mut inbound.bulk, Duration::from_secs(2)).await;
        b.write_all(&encode_fin(0)).await.expect("fin");
        b.write_all(&encode_data(0, b"late")).await.expect("late data");
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("closed must fire")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_control_receiver_ends_the_session() {
        let (a, _silent) = duplex(64 * 1024);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());
        drop(inbound.control);
        let err = timeout(Duration::from_secs(2), inbound.closed)
            .await
            .expect("closed must fire")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_media_receiver_only_discards_media() {
        let (a, _ia, b, mut ib) = session_pair(HopLimits::default());
        drop(ib.media);
        a.send_media(b"discarded").expect("send media");
        a.send_control(b"still-here").await.expect("send control");
        let got = recv_control(&mut ib.control, Duration::from_secs(2)).await;
        assert_eq!(got, b"still-here");
        assert!(!b.is_closed(), "dropping media must not close the hop");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_after_pending_shutdown_still_sends_all_data() {
        let (a, b) = duplex(64 * 1024);
        let gate = Gate::new();
        gate.open();
        let (session, _ia) = HopSession::start(
            GatedWrite {
                inner: a,
                gate: gate.clone(),
            },
            HopRole::Dialer,
            HopLimits::default(),
        );
        let (_peer, mut ib) = HopSession::start(b, HopRole::Listener, HopLimits::default());
        for _ in 0..200 {
            if session.rtt().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(session.rtt().is_some(), "session did not establish");

        let (mut w, _r) = session.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        // Block the writer, queue more than one frame, then ask for FIN while it is stuck.
        gate.close();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let data = vec![0x5Au8; 200 * 1024];
        let written = w.write(&data).await.expect("queue data");
        assert_eq!(written, data.len(), "one poll_write must accept the whole window");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            timeout(Duration::from_millis(50), w.shutdown()).await.is_err(),
            "shutdown must be pending while the writer is blocked"
        );
        drop(w);

        gate.open();
        let mut got = Vec::new();
        timeout(Duration::from_secs(5), pr.read_to_end(&mut got))
            .await
            .expect("read within time")
            .expect("read all data then EOF");
        assert_eq!(got, data, "dropping after a pending shutdown must not lose data");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_after_close_still_completes_the_graceful_close() {
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        for _ in 0..200 {
            if a.rtt().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(a.rtt().is_some(), "session did not establish");

        for i in 0..3u8 {
            a.send_control(&[i]).await.expect("send control");
        }
        a.close();
        // Dropping the owner must not abort the graceful close that is already in flight.
        drop(a);

        for i in 0..3u8 {
            let got = recv_control(&mut ib.control, Duration::from_secs(2)).await;
            assert_eq!(got, vec![i]);
        }
        let _ = timeout(Duration::from_secs(2), ib.closed)
            .await
            .expect("GOAWAY within time")
            .expect("closed reason");
    }

    /// Sum of buffered inbound bytes over all streams of a session.
    fn inbound_buffered(session: &HopSession) -> usize {
        session
            .inner
            .state
            .lock()
            .streams
            .values()
            .map(|s| s.inb.buffered())
            .sum()
    }

    /// Bytes queued in the sender's stream buffers but not yet sent.
    fn sender_queued(session: &HopSession) -> usize {
        session
            .inner
            .state
            .lock()
            .streams
            .values()
            .filter(|s| !s.closed)
            .map(|s| s.out.pending())
            .sum()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_reader_keeps_up_while_re_grants_refill_the_window() {
        // A reader that pauses between 1 MiB reads models writing each chunk to disk. More than one
        // stream window moves, so credit must be re-granted as the reader consumes; throughput must
        // stay near the reader's own pace.
        let (a, _ia, _b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;

        let total = 32 * 1024 * 1024;
        let writer = tokio::spawn(async move {
            w.write_all(&vec![1u8; total]).await.expect("write bulk");
            w.shutdown().await.expect("shutdown bulk");
        });

        let start = Instant::now();
        let mut read = 0usize;
        let mut chunk = vec![0u8; 1024 * 1024];
        while read < total {
            timeout(Duration::from_secs(10), pr.read_exact(&mut chunk))
                .await
                .expect("1 MiB read within time")
                .expect("read 1 MiB");
            read += chunk.len();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let elapsed = start.elapsed();
        writer.await.expect("writer task");

        assert_eq!(read, total);
        assert!(
            elapsed < Duration::from_secs(3),
            "a slow reader should still approach its own pace, took {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_session_window_bounds_memory_while_the_writers_are_blocked() {
        // Eight writers each try to queue 8 MiB. The session budget must stop them: neither the
        // sender's queued bytes nor the receiver's unread bytes may exceed the session window.
        // The readers run only afterwards, and then everyone finishes.
        let (a, _ia, b, mut ib) = session_pair(HopLimits::default());
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        for _ in 0..8 {
            let (mut w, _r) = a.open_bulk().await.expect("open bulk");
            let (_pw, pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
            writers.push(tokio::spawn(async move {
                w.write_all(&vec![7u8; BULK_STREAM_WINDOW])
                    .await
                    .expect("write 8 MiB");
                w.shutdown().await.expect("shutdown");
            }));
            readers.push(pr);
        }

        // Writers must NOT all finish: the session budget blocks them until readers run.
        let mut max_queued = 0usize;
        let mut max_buffered = 0usize;
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            max_queued = max_queued.max(sender_queued(&a));
            max_buffered = max_buffered.max(inbound_buffered(&b));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            max_queued <= BULK_SESSION_WINDOW,
            "sender queued {max_queued} bytes, above the session window"
        );
        assert!(
            max_buffered <= BULK_SESSION_WINDOW,
            "receiver buffered {max_buffered} bytes, above the session window"
        );
        assert!(
            max_queued > 0 && writers.iter().any(|t| !t.is_finished()),
            "the writers must be queued but not all finished"
        );

        // Readers now run concurrently with the still-blocked writers.
        let mut reader_tasks = Vec::new();
        for mut pr in readers {
            reader_tasks.push(tokio::spawn(async move {
                let mut v = Vec::new();
                pr.read_to_end(&mut v).await.map(|_| v.len())
            }));
        }
        for task in reader_tasks {
            let n = timeout(Duration::from_secs(30), task)
                .await
                .expect("reader within time")
                .expect("reader task")
                .expect("read");
            assert_eq!(n, BULK_STREAM_WINDOW);
        }
        for task in writers {
            timeout(Duration::from_secs(30), task)
                .await
                .expect("writer within time")
                .expect("writer task");
        }
        assert!(sender_queued(&a) <= BULK_SESSION_WINDOW);
        assert!(inbound_buffered(&b) <= BULK_SESSION_WINDOW);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn discarded_buffered_bytes_return_their_session_credit() {
        // Fill the whole session window with data nobody will read, then drop the readers. The
        // discarded bytes must return their session credit, or a fresh stream could never move
        // another window's worth of data.
        let (a, _ia, b, mut ib) = session_pair(HopLimits::default());
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        let mut peers = Vec::new();
        for _ in 0..4 {
            let (mut w, _r) = a.open_bulk().await.expect("open bulk");
            let (pw, pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
            writers.push(tokio::spawn(async move {
                w.write_all(&vec![2u8; BULK_STREAM_WINDOW])
                    .await
                    .expect("write 8 MiB");
            }));
            readers.push(pr);
            peers.push(pw);
        }
        for task in writers {
            task.await.expect("writer task");
        }

        let slack = 64 * 1024;
        let deadline = Instant::now() + Duration::from_secs(20);
        while inbound_buffered(&b) < BULK_SESSION_WINDOW - slack && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let buffered = inbound_buffered(&b);
        assert!(
            buffered >= BULK_SESSION_WINDOW - slack,
            "the session window must be full before its buffered bytes are discarded; only \
             {buffered} bytes buffered"
        );

        // Dropping the readers discards the buffered bytes; their session credit must come back.
        drop(readers);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // A fresh stream moves 40 MiB, more than the whole session window.
        let (mut w, _r) = a.open_bulk().await.expect("open fresh stream");
        let total = 40 * 1024 * 1024usize;
        let writer = tokio::spawn(async move {
            w.write_all(&vec![3u8; total])
                .await
                .expect("write 40 MiB");
            w.shutdown().await.expect("shutdown fresh stream");
        });
        let (_pw, mut pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let mut got = 0usize;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = timeout(Duration::from_secs(20), pr.read(&mut buf))
                .await
                .expect("fresh stream must keep moving after discarded bytes")
                .expect("read fresh stream");
            if n == 0 {
                break;
            }
            got += n;
        }
        writer.await.expect("writer task");
        assert_eq!(got, total);
        drop(peers);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_beyond_the_session_window_ends_the_session() {
        // A peer that keeps sending DATA without any session credit must be cut off once more than
        // 32 MiB has been received and not returned.
        let (a, mut b) = duplex(256 * 1024);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());

        let feeder = tokio::spawn(async move {
            let payload = vec![0u8; MAX_BULK_DATA];
            for id in [0u32, 2, 4, 6, 8] {
                if b.write_all(&encode_open(id)).await.is_err() {
                    return;
                }
                let mut left = BULK_STREAM_WINDOW;
                while left > 0 {
                    let n = left.min(MAX_BULK_DATA);
                    if b.write_all(&encode_data(id, &payload[..n])).await.is_err() {
                        return;
                    }
                    left -= n;
                }
            }
        });

        let err = timeout(Duration::from_secs(30), inbound.closed)
            .await
            .expect("the session must end when the session window is exceeded")
            .expect("closed reason");
        feeder.abort();
        let _ = feeder.await;
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("session window exceeded"),
            "unexpected error: {err}"
        );
    }

    async fn send_bulk_data<W: AsyncWrite + Unpin>(b: &mut W, id: u32, mut n: usize) {
        let payload = vec![0u8; MAX_BULK_DATA];
        while n > 0 {
            let k = n.min(MAX_BULK_DATA);
            b.write_all(&encode_data(id, &payload[..k]))
                .await
                .expect("write data frame");
            n -= k;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reset_with_buffered_bytes_returns_session_credit() {
        // A RESET arrives while a full stream window is still buffered and unread. The buffered
        // bytes' session credit must come back when the reader is dropped: the sender's writer is
        // gone, but the session window is shared.
        let (a, mut b) = duplex(256 * 1024);
        let (session, mut inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());
        b.write_all(&encode_open(0)).await.expect("open");
        let (_pw, reader) = recv_bulk(&mut inbound.bulk, Duration::from_secs(2)).await;
        send_bulk_data(&mut b, 0, BULK_STREAM_WINDOW).await;
        b.write_all(&encode_reset(0)).await.expect("reset");

        let deadline = Instant::now() + Duration::from_secs(5);
        while inbound_buffered(&session) < BULK_STREAM_WINDOW {
            assert!(Instant::now() < deadline, "DATA not buffered before RESET");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(reader);

        let mut credited = 0usize;
        while credited < BULK_STREAM_WINDOW {
            assert!(
                Instant::now() < deadline,
                "no session credit after RESET, got {credited}"
            );
            match tokio::time::timeout_at(deadline, read_frame(&mut b)).await {
                Ok(Ok(InFrame::BulkSessionCredit(add))) => credited += add as usize,
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(credited >= BULK_STREAM_WINDOW);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abort_stream_with_buffered_bytes_returns_session_credit() {
        // `abort_stream` clears a refused stream's buffer; the session credit it held must return.
        let (a, _ia, b, mut ib) = session_pair(HopLimits::default());
        let (mut w, _r) = a.open_bulk().await.expect("open bulk");
        let (_pw, _pr) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        let writer = tokio::spawn(async move { w.write_all(&vec![9u8; BULK_STREAM_WINDOW]).await });

        let deadline = Instant::now() + Duration::from_secs(5);
        while inbound_buffered(&b) < BULK_STREAM_WINDOW {
            assert!(Instant::now() < deadline, "DATA not buffered before abort");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            a.session_send_credit(),
            BULK_SESSION_WINDOW - BULK_STREAM_WINDOW
        );

        b.inner.abort_stream(1);

        let deadline = Instant::now() + Duration::from_secs(5);
        while a.session_send_credit() < BULK_SESSION_WINDOW {
            assert!(
                Instant::now() < deadline,
                "abort did not return session credit: {}",
                a.session_send_credit()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(a.session_send_credit(), BULK_SESSION_WINDOW);
        writer.abort();
        let _ = writer.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_beyond_the_stream_window_ends_the_session() {
        // One byte over the fixed stream window is a protocol error, like the old "bulk window
        // exceeded". The peer stays open so the error is not confused with EOF.
        let (a, mut b) = duplex(256 * 1024);
        let (_session, inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());
        b.write_all(&encode_open(0)).await.expect("open 0");
        send_bulk_data(&mut b, 0, BULK_STREAM_WINDOW).await;
        b.write_all(&encode_data(0, &[0u8; 1]))
            .await
            .expect("one byte over the window");

        let err = timeout(Duration::from_secs(30), inbound.closed)
            .await
            .expect("the session must end when the stream window is exceeded")
            .expect("closed reason");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("bulk window exceeded"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_credit_is_flushed_when_the_sender_fills_the_session_window() {
        // Read 7 MiB of stream 0 (less than a quarter of the session window, so no flush at the
        // read), then the peer fills the rest of the window on other streams. The deferred 7 MiB
        // must be returned when the window gets tight, or stream 0 can never be sent the rest.
        let (a, mut b) = duplex(256 * 1024);
        let (session, mut inbound) = HopSession::start(a, HopRole::Dialer, HopLimits::default());
        b.write_all(&encode_open(0)).await.expect("open 0");
        let (_pw0, mut reader0) = recv_bulk(&mut inbound.bulk, Duration::from_secs(2)).await;

        let seven = 7 * 1024 * 1024;
        send_bulk_data(&mut b, 0, seven).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        while inbound_buffered(&session) < seven {
            assert!(Instant::now() < deadline, "7 MiB not buffered");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut sink = vec![0u8; seven];
        reader0.read_exact(&mut sink).await.expect("read 7 MiB");

        // Fill the rest of the window on three fresh streams (8 + 8 + 8 MiB).
        for id in [2u32, 4, 6] {
            b.write_all(&encode_open(id)).await.expect("open filler");
            send_bulk_data(&mut b, id, BULK_STREAM_WINDOW).await;
        }

        // The deferred 7 MiB must now be returned as BULK_SESSION_CREDIT.
        let mut credited = 0usize;
        while credited < seven {
            assert!(
                Instant::now() < deadline,
                "deferred read credit was never flushed, got {credited}"
            );
            match tokio::time::timeout_at(deadline, read_frame(&mut b)).await {
                Ok(Ok(InFrame::BulkSessionCredit(add))) => credited += add as usize,
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert_eq!(credited, seven, "the whole deferred backlog must be returned");

        // Stream 0 keeps flowing: one more MiB goes in and comes out.
        send_bulk_data(&mut b, 0, 1024 * 1024).await;
        let mut one = vec![0u8; 1024 * 1024];
        timeout(Duration::from_secs(10), reader0.read_exact(&mut one))
            .await
            .expect("stream 0 must keep flowing")
            .expect("read one more MiB");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_credit_is_conserved_after_reads_drops_and_aborts() {
        // Mixed workload, then the quiet-session invariants: every received-not-returned byte is
        // still buffered or awaiting a return frame (so no discard path leaked credit), and the
        // sender's remaining credit plus the receiver's unreturned bytes equal the session window.
        let (a, _ia, b, mut ib) = session_pair(HopLimits::default());
        // Stream 1: 4 MiB written, 2 MiB read.
        let (mut w1, _r1) = a.open_bulk().await.expect("open 1");
        let (_pw1, mut pr1) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        w1.write_all(&vec![1u8; 4 * 1024 * 1024])
            .await
            .expect("write 4 MiB");
        // Stream 3: 8 MiB written, reader dropped (discard).
        let (mut w3, _r3) = a.open_bulk().await.expect("open 3");
        let (_pw3, pr3) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        w3.write_all(&vec![2u8; BULK_STREAM_WINDOW])
            .await
            .expect("write 8 MiB");
        // Stream 5: 2 MiB written, then aborted with the bytes buffered.
        let (mut w5, _r5) = a.open_bulk().await.expect("open 5");
        let (_pw5, _pr5) = recv_bulk(&mut ib.bulk, Duration::from_secs(2)).await;
        w5.write_all(&vec![3u8; 2 * 1024 * 1024])
            .await
            .expect("write 2 MiB");

        let deadline = Instant::now() + Duration::from_secs(10);
        while inbound_buffered(&b) < 14 * 1024 * 1024 {
            assert!(Instant::now() < deadline, "workload data not buffered");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut two = vec![0u8; 2 * 1024 * 1024];
        pr1.read_exact(&mut two).await.expect("read 2 MiB");
        drop(pr3);
        b.inner.abort_stream(5);

        // One lock, so the three numbers are a consistent snapshot. Every received byte that has
        // not been returned must still sit in a stream buffer or in the pending-return backlog; a
        // discard path that forgets to return credit breaks this at once.
        let receiver_state = || b.session_receive_state();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (unreturned, buffered, pending) = receiver_state();
            assert_eq!(
                unreturned,
                buffered + pending,
                "session credit leaked: {unreturned} unreturned vs {buffered} buffered + \
                 {pending} pending"
            );
            assert!(
                pending < BULK_SESSION_WINDOW / 4,
                "pending return {pending} must stay under a quarter window"
            );
            let sender = a.session_send_credit();
            if sender + unreturned == BULK_SESSION_WINDOW {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "session credit not conserved: {sender} + {unreturned} != {BULK_SESSION_WINDOW}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}
