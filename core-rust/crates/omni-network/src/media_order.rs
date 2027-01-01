//! Where media packets fall out of order (live pair 2026-12-10; kept as call diagnostics).
//!
//! The receiver of a live call saw about one RTP packet in eight out of order, and every layer
//! above (quinn's loss detection, GoogCC's loss estimate, NACK) reads a late packet as a lost one.
//! These counters tell where the reordering starts: in the media engine's own send order (`tx`),
//! in our send path (`deferred`: a send handed to a task; `path_switch`: the next datagram of a
//! link took another path), or between the sender's core and the receiver's (`rx`). Read and
//! reset with each periodic `quic/stats` line as one `media/order` line. Process-wide: one call.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use parking_lot::Mutex;

/// Streams watched at once. A call has a handful; the other side names the SSRC, so there is a limit,
/// and at the limit the watch starts over.
const MAX_STREAMS: usize = 64;

/// Room in `streams` for one more SSRC.
fn make_room<T>(streams: &mut HashMap<u32, T>, ssrc: u32) {
    if streams.len() >= MAX_STREAMS && !streams.contains_key(&ssrc) {
        streams.clear();
    }
}

/// Order of one direction: per RTP SSRC, the highest sequence number seen so far.
#[derive(Default)]
struct Order {
    highest: HashMap<u32, u16>,
    packets: u64,
    regressions: u64,
    duplicates: u64,
    /// A sequence far behind the highest one: a new stream on a reused SSRC (the next call's RTP
    /// starts its own numbering), not reordering. Counting it as reordering made every packet of
    /// the next call «out of order» (live 2026-12-19: rx ooo_pct=100 for whole calls).
    restarts: u64,
    max_depth: u16,
}

/// Deeper than any reordering a link produces (a few hundred packets at most even on a jittery
/// relay path): a jump back this far is a stream that started over.
const RESTART_DEPTH: u16 = 3_000;

impl Order {
    fn note(&mut self, ssrc: u32, seq: u16) {
        self.packets += 1;
        make_room(&mut self.highest, ssrc);
        let Some(highest) = self.highest.get_mut(&ssrc) else {
            self.highest.insert(ssrc, seq);
            return;
        };
        let ahead = seq.wrapping_sub(*highest) as i16;
        if ahead > 0 {
            *highest = seq;
        } else if ahead == 0 {
            self.duplicates += 1;
        } else if ahead.unsigned_abs() > RESTART_DEPTH {
            *highest = seq;
            self.restarts += 1;
        } else {
            self.regressions += 1;
            self.max_depth = self.max_depth.max(ahead.unsigned_abs());
        }
    }

    fn take(&mut self) -> String {
        let line = format!(
            "pkts={} ooo={} ooo_pct={:.2} depth_max={} dup={} restart={}",
            self.packets,
            self.regressions,
            if self.packets == 0 { 0.0 } else { self.regressions as f64 * 100.0 / self.packets as f64 },
            self.max_depth,
            self.duplicates,
            self.restarts
        );
        self.packets = 0;
        self.regressions = 0;
        self.duplicates = 0;
        self.restarts = 0;
        self.max_depth = 0;
        line
    }
}

/// The video clock: RTP timestamps of video run at 90 kHz.
const VIDEO_CLOCK_PER_MS: i64 = 90;
/// A gap between frames worth counting as a stall: about two frames at 30 fps.
const STALL_MS: i64 = 50;

/// One video stream's frame cadence: how evenly the sender took its frames (RTP timestamps) and
/// how evenly they reached us (the first packet of each). The two side by side tell a sender that
/// skips frames from a path that bunches them (live 2026-12-21: 100–190 ms between frames of a
/// played video, the receiver presenting all it decoded).
#[derive(Default)]
struct StreamCadence {
    /// The newest frame: its RTP timestamp and when its first packet came.
    last: Option<(u32, std::time::Instant)>,
    /// A second packet carried the same timestamp: a video stream (audio sends one per timestamp).
    is_video: bool,
    /// `arrival − capture` of the window's frames, in ms against an arbitrary origin.
    origin: Option<(u32, std::time::Instant)>,
    window: CadenceWindow,
}

/// One stream's numbers over one diagnostics window.
#[derive(Default, Clone, Copy)]
struct CadenceWindow {
    frames: u64,
    capture_gap_max: i64,
    arrival_gap_max: i64,
    capture_stalls: u64,
    arrival_stalls: u64,
    delay_min: Option<i64>,
    delay_max: Option<i64>,
}

/// Per stream, and the line shows the stream with the most frames: the picture itself. The others
/// that pass for video (retransmissions on their own SSRC, padding) carry a "frame" every few seconds
/// and, mixed in, read as stalls of 4–5 s that never were (live 2026-12-21).
#[derive(Default)]
struct Cadence {
    streams: HashMap<u32, StreamCadence>,
}

impl Cadence {
    fn note(&mut self, ssrc: u32, timestamp: u32, now: std::time::Instant) {
        make_room(&mut self.streams, ssrc);
        let stream = self.streams.entry(ssrc).or_default();
        let Some((last_ts, last_at)) = stream.last else {
            stream.last = Some((timestamp, now));
            return;
        };
        let ahead = timestamp.wrapping_sub(last_ts) as i32 as i64;
        if ahead == 0 {
            stream.is_video = true;
            return;
        }
        // A late packet of an older frame, or a stream that started over (more than 10 s back).
        if ahead < 0 && ahead > -(10_000 * VIDEO_CLOCK_PER_MS) {
            return;
        }
        stream.last = Some((timestamp, now));
        if !(0..=10_000 * VIDEO_CLOCK_PER_MS).contains(&ahead) {
            stream.origin = None;
            return;
        }
        if !stream.is_video {
            return;
        }
        let capture_gap = ahead / VIDEO_CLOCK_PER_MS;
        let arrival_gap = now.saturating_duration_since(last_at).as_millis() as i64;
        let (origin_ts, origin_at) = *stream.origin.get_or_insert((timestamp, now));
        let delay = now.saturating_duration_since(origin_at).as_millis() as i64
            - (timestamp.wrapping_sub(origin_ts) as i32 as i64) / VIDEO_CLOCK_PER_MS;
        let w = &mut stream.window;
        w.frames += 1;
        w.capture_gap_max = w.capture_gap_max.max(capture_gap);
        w.arrival_gap_max = w.arrival_gap_max.max(arrival_gap);
        w.capture_stalls += u64::from(capture_gap >= STALL_MS);
        w.arrival_stalls += u64::from(arrival_gap >= STALL_MS);
        w.delay_min = Some(w.delay_min.map_or(delay, |min| min.min(delay)));
        w.delay_max = Some(w.delay_max.map_or(delay, |max| max.max(delay)));
    }

    /// For the stream with the most frames: `frames`, the longest gap between frames as taken and as
    /// come, how many such gaps were a stall, and how far the frames' delay spread (0 for a path that
    /// keeps the sender's rhythm).
    fn take(&mut self) -> String {
        let w = self
            .streams
            .values()
            .map(|stream| stream.window)
            .max_by_key(|window| window.frames)
            .unwrap_or_default();
        let spread = match (w.delay_min, w.delay_max) {
            (Some(min), Some(max)) => max - min,
            _ => 0,
        };
        // The window starts over, and so does the spread: each measures from its own first frame.
        for stream in self.streams.values_mut() {
            stream.window = CadenceWindow::default();
            stream.origin = None;
        }
        format!(
            "frames={} capture_gap_max_ms={} arrival_gap_max_ms={} capture_stalls={} arrival_stalls={} delay_spread_ms={spread}",
            w.frames, w.capture_gap_max, w.arrival_gap_max, w.capture_stalls, w.arrival_stalls
        )
    }
}

static CADENCE: Mutex<Option<Cadence>> = Mutex::new(None);

fn rtp_timestamp(packet: &[u8]) -> u32 {
    u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]])
}

static TX: Mutex<Option<Order>> = Mutex::new(None);
static RX: Mutex<Option<Order>> = Mutex::new(None);
static DEFERRED: AtomicU64 = AtomicU64::new(0);
static PATH_SWITCHES: AtomicU64 = AtomicU64::new(0);
static LAST_PATH: Mutex<Option<HashMap<NodeKey, LinkPath>>> = Mutex::new(None);

type NodeKey = [u8; 32];

/// SSRC and sequence number of an RTP packet; `None` for RTCP (RFC 5761 payload types 192–223)
/// and for anything that is not RTP version 2.
fn rtp_order_key(packet: &[u8]) -> Option<(u32, u16)> {
    if packet.len() < 12 || packet[0] >> 6 != 2 || (192..=223).contains(&packet[1]) {
        return None;
    }
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let ssrc = u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]);
    Some((ssrc, seq))
}

/// A plain (not yet sealed) media packet as the media engine hands it to the core.
pub fn note_tx(packet: &[u8]) {
    if let Some((ssrc, seq)) = rtp_order_key(packet) {
        TX.lock().get_or_insert_with(Order::default).note(ssrc, seq);
    }
}

/// A plain (opened) media packet as the receiver's core gets it off the link.
pub fn note_rx(packet: &[u8]) {
    if let Some((ssrc, seq)) = rtp_order_key(packet) {
        RX.lock().get_or_insert_with(Order::default).note(ssrc, seq);
        CADENCE
            .lock()
            .get_or_insert_with(Cadence::default)
            .note(ssrc, rtp_timestamp(packet), std::time::Instant::now());
    }
}

/// A media send that did not complete on its first poll and was handed to a task.
pub fn note_deferred() {
    DEFERRED.fetch_add(1, Relaxed);
}

/// How often a link's path switches reach the trace at most: a link that flaps between two paths
/// on every datagram would otherwise write a line per packet.
const SWITCH_TRACE_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// The last path one link's datagrams took, and when a switch was last traced.
struct LinkPath {
    path: String,
    /// The path the last line named: a switch inside the rate limit is traced once the limit
    /// passes, so the trace never keeps showing a path the link has left.
    traced_path: String,
    traced_at: std::time::Instant,
    /// Switches since the last traced one.
    untraced: u64,
}

/// A path choice due for the trace: the path before (empty for a link's first datagram), and how
/// many switches went untraced since the last line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PathSwitch {
    pub(crate) from: String,
    pub(crate) untraced: u64,
}

/// The path a link's datagram took; counts a switch when it differs from the link's last one, and
/// returns it when it is due for the trace (at most one per [`SWITCH_TRACE_EVERY`]). A link's first
/// path is returned too: which of a peer's connections the call's media starts on is the first
/// thing a bad call is read for.
pub(crate) fn note_datagram_path(destination: &[u8], path: &str) -> Option<PathSwitch> {
    note_path_at(destination, path, std::time::Instant::now())
}

fn note_path_at(destination: &[u8], path: &str, now: std::time::Instant) -> Option<PathSwitch> {
    let mut key = [0u8; 32];
    let n = destination.len().min(32);
    key[..n].copy_from_slice(&destination[..n]);
    let mut last = LAST_PATH.lock();
    let map = last.get_or_insert_with(HashMap::new);
    let Some(link) = map.get_mut(&key) else {
        map.insert(key, LinkPath { path: path.to_string(), traced_path: path.to_string(), traced_at: now, untraced: 0 });
        return Some(PathSwitch { from: String::new(), untraced: 0 });
    };
    if link.path != path {
        PATH_SWITCHES.fetch_add(1, Relaxed);
        link.path = path.to_string();
        link.untraced += 1;
    }
    if link.traced_path == path || now.duration_since(link.traced_at) < SWITCH_TRACE_EVERY {
        return None;
    }
    link.traced_at = now;
    let from = std::mem::replace(&mut link.traced_path, path.to_string());
    // The traced switch itself is not «untraced».
    Some(PathSwitch { from, untraced: std::mem::take(&mut link.untraced).saturating_sub(1) })
}

/// What became of a media datagram this node relayed for others.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Forward {
    /// On the destination's best direct path.
    Direct,
    /// On a later direct path, after a send on a better one failed.
    DirectAfterFailure,
    /// On the routing table's next hop (the destination is not our neighbour).
    Table,
    /// Every send failed.
    Failed,
    /// No way on that is not back where it came from.
    NoRoute,
    /// Its hop limit ran out.
    HopLimit,
}

static FORWARDS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn note_forward(outcome: Forward) {
    FORWARDS[outcome as usize].fetch_add(1, Relaxed);
}

/// The `media/order` line since the last one; `relay[...]` is what this node forwarded for others.
pub fn take_line() -> String {
    let forwards: Vec<u64> = FORWARDS.iter().map(|count| count.swap(0, Relaxed)).collect();
    format!(
        "tx[{}] rx[{}] rx_video[{}] deferred={} path_switch={} relay[direct={} after_failure={} table={} failed={} no_route={} hop_limit={}]",
        TX.lock().get_or_insert_with(Order::default).take(),
        RX.lock().get_or_insert_with(Order::default).take(),
        CADENCE.lock().get_or_insert_with(Cadence::default).take(),
        DEFERRED.swap(0, Relaxed),
        PATH_SWITCHES.swap(0, Relaxed),
        forwards[0],
        forwards[1],
        forwards[2],
        forwards[3],
        forwards[4],
        forwards[5],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(ssrc: u32, seq: u16) -> Vec<u8> {
        let mut p = vec![0u8; 20];
        p[0] = 0x80;
        p[1] = 96;
        p[2..4].copy_from_slice(&seq.to_be_bytes());
        p[8..12].copy_from_slice(&ssrc.to_be_bytes());
        p
    }

    #[test]
    fn invented_streams_do_not_pile_up() {
        let (mut order, mut cadence) = (Order::default(), Cadence::default());
        for ssrc in 0..10_000 {
            order.note(ssrc, 1);
            cadence.note(ssrc, 1, std::time::Instant::now());
        }
        assert!(order.highest.len() <= MAX_STREAMS && cadence.streams.len() <= MAX_STREAMS);
    }

    #[test]
    fn the_cadence_tells_frames_taken_late_from_frames_come_late() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut cadence = Cadence::default();
        // Audio: one packet per timestamp, never counted.
        for i in 0..10u32 {
            cadence.note(1, i * 960, at(u64::from(i) * 20));
        }
        // Video at 30 fps, two packets a frame. Frames 0–4 come on time; frame 5 was taken on time
        // but comes 120 ms late, with frame 6 right behind it; frame 8 was taken 100 ms after 7.
        let frames: [(u32, u64); 9] = [(0, 0), (1, 33), (2, 66), (3, 100), (4, 133), (5, 286), (6, 290), (7, 300), (8, 400)];
        for (frame, arrival) in frames {
            let ts = if frame == 8 { 7 * 3000 + 100 * 90 } else { frame * 3000 };
            cadence.note(2, ts, at(arrival));
            cadence.note(2, ts, at(arrival + 1));
        }
        assert_eq!(
            cadence.take(),
            "frames=8 capture_gap_max_ms=100 arrival_gap_max_ms=153 capture_stalls=1 arrival_stalls=2 delay_spread_ms=120"
        );
        // A late packet of an older frame changes nothing; the next window starts afresh.
        cadence.note(2, 7 * 3000, at(401));
        assert_eq!(
            cadence.take(),
            "frames=0 capture_gap_max_ms=0 arrival_gap_max_ms=0 capture_stalls=0 arrival_stalls=0 delay_spread_ms=0"
        );
    }

    #[test]
    fn a_sparse_second_stream_does_not_read_as_stalls_of_the_picture() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut cadence = Cadence::default();
        // The picture: a frame every 33 ms (2970 ticks of 90 kHz), two packets a frame.
        for frame in 0..60u32 {
            let ms = u64::from(frame) * 33;
            cadence.note(2, frame * 2970, at(ms));
            cadence.note(2, frame * 2970, at(ms + 1));
        }
        // Retransmissions on their own SSRC: two "frames" 4.5 s of timestamps apart.
        for (ts, ms) in [(0u32, 100u64), (405_000, 1_500)] {
            cadence.note(3, ts, at(ms));
            cadence.note(3, ts, at(ms + 1));
        }
        assert_eq!(
            cadence.take(),
            "frames=59 capture_gap_max_ms=33 arrival_gap_max_ms=33 capture_stalls=0 arrival_stalls=0 delay_spread_ms=0"
        );
    }

    #[test]
    fn order_counts_late_packets_per_ssrc_across_the_wrap() {
        let mut order = Order::default();
        for seq in [65_534u16, 65_535, 1, 0, 2, 2] {
            let (ssrc, seq) = rtp_order_key(&rtp(7, seq)).unwrap();
            order.note(ssrc, seq);
        }
        // Another SSRC has its own sequence.
        order.note(9, 100);
        order.note(9, 50);
        assert_eq!(order.take(), "pkts=8 ooo=2 ooo_pct=25.00 depth_max=50 dup=1 restart=0");
    }

    #[test]
    fn a_stream_that_starts_over_on_the_same_ssrc_is_not_reordering() {
        let mut order = Order::default();
        // The last call ended near 40 000; the next one, same SSRC, starts at 20 000 and counts up.
        order.note(7, 40_000);
        for seq in 20_000u16..20_100 {
            order.note(7, seq);
        }
        order.note(7, 20_050);
        assert_eq!(order.take(), "pkts=102 ooo=1 ooo_pct=0.98 depth_max=49 dup=0 restart=1");
    }

    #[test]
    fn path_switches_reach_the_trace_at_most_once_a_second() {
        let link = [42u8; 32];
        let start = std::time::Instant::now();
        let at = |ms| start + std::time::Duration::from_millis(ms);
        assert_eq!(note_path_at(&link, "a", at(0)), Some(PathSwitch { from: String::new(), untraced: 0 }));
        assert_eq!(note_path_at(&link, "a", at(10)), None, "same path");
        assert_eq!(note_path_at(&link, "b", at(20)), None, "within a second of the last line");
        assert_eq!(note_path_at(&link, "a", at(30)), None);
        assert_eq!(
            note_path_at(&link, "b", at(1_100)),
            Some(PathSwitch { from: "a".to_string(), untraced: 2 })
        );
        // A switch inside the limit that then stays: traced with the next datagram past the limit.
        assert_eq!(note_path_at(&link, "c", at(1_200)), None);
        assert_eq!(note_path_at(&link, "c", at(2_200)), Some(PathSwitch { from: "b".to_string(), untraced: 0 }));
        assert_eq!(note_path_at(&link, "c", at(4_000)), None, "nothing new");
    }

    #[test]
    fn rtcp_and_non_rtp_are_not_counted() {
        let mut rtcp = rtp(7, 1);
        rtcp[1] = 200;
        assert!(rtp_order_key(&rtcp).is_none());
        assert!(rtp_order_key(b"OMNI-screen-control").is_none());
    }
}
