use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter};

use super::min_max::MinMax;
use crate::{Duration, Instant};

/// OMNI PATCH (delivery rate): what was delivered when a packet left, so its ACK can tell the
/// delivery rate over the packet's own flight (draft-cheng-iccrg-delivery-rate-estimation).
#[derive(Clone, Copy, Debug)]
struct SendSnapshot {
    sent_time: Instant,
    /// Bytes acknowledged when this packet was sent
    delivered: u64,
    /// When the most recent of those bytes was acknowledged
    delivered_time: Instant,
    /// Send time of the packet whose ACK set `delivered_time`
    first_sent_time: Instant,
    /// Whether that packet was sent app-limited: the sample's interval then starts inside a quiet
    /// stretch, and its rate shows what we had to send, not what the path carries
    start_app_limited: bool,
}

/// Bound on remembered sends; at 1 Gbit/s and 1200-byte packets this is half a second in flight.
const MAX_SNAPSHOTS: usize = 1 << 16;

/// OMNI PATCH (delivery rate): stock Quinn took a rate from the gap between two consecutive
/// sends or two consecutive ACKs. One packet over an ACK-compression gap reads as gigabits per
/// second, and the max filter kept it, because it was only ever offered larger values, so the
/// stale peak never left the window: on a 100 Mbit/s path the estimate read ~1.7 Gbit/s
/// (docs/bugs/quic-sender-twice-the-receiver.md). Now each sample is bytes delivered over the
/// acknowledged packet's own flight, `max(send interval, ACK interval)`, never shorter than
/// min RTT, and every sample that is not app-limited goes to the windowed max filter, so an old
/// peak ages out after the filter's window of rounds.
#[derive(Clone, Debug, Default)]
pub(crate) struct BandwidthEstimation {
    total_acked: u64,
    delivered_time: Option<Instant>,
    first_sent_time: Option<Instant>,
    /// Whether the packet whose ACK set `delivered_time` was sent app-limited
    delivered_app_limited: bool,
    snapshots: VecDeque<SendSnapshot>,
    max_filter: MinMax,
    acked_at_last_window: u64,
}

impl BandwidthEstimation {
    pub(crate) fn on_sent(&mut self, now: Instant, _bytes: u64) {
        if self.snapshots.is_empty() {
            // Nothing of ours in flight: the next flight starts here, not at the last ACK of an
            // earlier one (which would stretch the interval over the idle gap).
            self.delivered_time = Some(now);
            self.first_sent_time = Some(now);
        }
        if self.snapshots.back().is_some_and(|last| last.sent_time == now) {
            // Same instant, same snapshot: nothing was acknowledged in between.
            return;
        }
        if self.snapshots.len() == MAX_SNAPSHOTS {
            self.snapshots.pop_front();
        }
        self.snapshots.push_back(SendSnapshot {
            sent_time: now,
            delivered: self.total_acked,
            delivered_time: self.delivered_time.unwrap_or(now),
            first_sent_time: self.first_sent_time.unwrap_or(now),
            start_app_limited: self.delivered_app_limited,
        });
    }

    pub(crate) fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        round: u64,
        app_limited: bool,
        min_rtt: Duration,
    ) {
        self.total_acked += bytes;
        self.delivered_time = Some(now);

        // Packets sent before this one were acknowledged already or are lost: their snapshots
        // are of no further use. One acknowledged out of order later just yields no sample.
        while self.snapshots.front().is_some_and(|front| front.sent_time < sent) {
            self.snapshots.pop_front();
        }
        let Some(snapshot) = self.snapshots.front().copied().filter(|front| front.sent_time == sent) else {
            self.delivered_app_limited = app_limited;
            return;
        };
        self.first_sent_time = Some(sent);
        self.delivered_app_limited = app_limited;
        // OMNI PATCH (app-limited at send): `app_limited` is the acknowledged packet's state when
        // it left. A packet sent just after an app-limited phase ended is not app-limited itself,
        // but its interval starts inside the quiet stretch, so its rate is still the quiet flow's.
        // On the stand: a loss put BBR into recovery, whose first round holds the window to bytes
        // in flight plus acked, 4-5 packets for a quiet flow; the next large frame was held by that
        // window, so the sender was window-limited, not app-limited, and the phase ended. One
        // ~1 Mbit/s sample of that frame, once the filter's best was older than its window,
        // replaced the path's 50 Mbit/s (`quiet_flow_then_burst_leaves_at_the_paths_rate`).
        let app_limited = app_limited || snapshot.start_app_limited;

        let send_elapsed = sent.saturating_duration_since(snapshot.first_sent_time);
        let ack_elapsed = now.saturating_duration_since(snapshot.delivered_time);
        let interval = send_elapsed.max(ack_elapsed);
        // An interval shorter than the path's round trip is ACK compression, not the path's rate.
        if interval.is_zero() || interval < min_rtt {
            return;
        }
        let Some(rate) = Self::bw_from_delta(self.total_acked - snapshot.delivered, interval) else {
            return;
        };
        // An app-limited sample can only show the path is at least this fast.
        if !app_limited || rate > self.max_filter.get() {
            self.max_filter.update_max(round, rate);
        }
    }

    pub(crate) fn bytes_acked_this_window(&self) -> u64 {
        self.total_acked - self.acked_at_last_window
    }

    pub(crate) fn end_acks(&mut self, _current_round: u64, _app_limited: bool) {
        self.acked_at_last_window = self.total_acked;
    }

    pub(crate) fn get_estimate(&self) -> u64 {
        self.max_filter.get()
    }

    pub(crate) const fn bw_from_delta(bytes: u64, delta: Duration) -> Option<u64> {
        let window_duration_ns = delta.as_nanos();
        if window_duration_ns == 0 {
            return None;
        }
        let b_ns = bytes * 1_000_000_000;
        let bytes_per_second = b_ns / (window_duration_ns as u64);
        Some(bytes_per_second)
    }
}

impl Display for BandwidthEstimation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:.3} MB/s",
            self.get_estimate() as f32 / (1024 * 1024) as f32
        )
    }
}

#[cfg(test)]
mod tests {
    //! OMNI PATCH (app-limited at send): a quiet flow after a bulk one must not pull the
    //! estimate down to its own rate (docs/bugs/quic-throttles-media-after-a-quiet-screen.md).
    use std::collections::VecDeque;

    use super::*;

    const PACKET: u64 = 1200;
    const RTT: Duration = Duration::from_millis(40);
    /// One packet every 0.2 ms: 48 Mbit/s, 6 MB/s.
    const BULK_GAP: Duration = Duration::from_micros(200);
    const FRAME: Duration = Duration::from_millis(33);

    /// Sends and ACKs on a fixed-RTT path; a round is one RTT.
    struct Path {
        estimator: BandwidthEstimation,
        start: Instant,
        now: Instant,
        in_flight: VecDeque<(Instant, bool)>,
    }

    impl Path {
        fn new() -> Self {
            let start = Instant::now();
            Self { estimator: BandwidthEstimation::default(), start, now: start, in_flight: VecDeque::new() }
        }

        fn round(&self) -> u64 {
            (self.now - self.start).as_nanos() as u64 / RTT.as_nanos() as u64
        }

        fn send(&mut self, app_limited: bool) {
            self.estimator.on_sent(self.now, PACKET);
            self.in_flight.push_back((self.now, app_limited));
        }

        /// Moves time on by `by`, acknowledging every packet whose RTT has passed.
        fn advance(&mut self, by: Duration) {
            let until = self.now + by;
            while let Some(&(sent, app_limited)) = self.in_flight.front() {
                if sent + RTT > until {
                    break;
                }
                self.in_flight.pop_front();
                self.now = self.now.max(sent + RTT);
                let round = self.round();
                self.estimator.on_ack(self.now, sent, PACKET, round, app_limited, RTT);
            }
            self.now = until;
        }

        fn bulk(&mut self, for_: Duration) {
            let end = self.now + for_;
            while self.now < end {
                self.send(false);
                self.advance(BULK_GAP);
            }
        }

        /// 30 frames a second of `per_frame` packets; `flag(frame)` is the app-limited state of
        /// that frame's packets.
        fn quiet(&mut self, for_: Duration, per_frame: usize, flag: impl Fn(u64) -> bool) {
            let end = self.now + for_;
            let mut frame = 0;
            while self.now < end {
                for _ in 0..per_frame {
                    self.send(flag(frame));
                }
                frame += 1;
                self.advance(FRAME);
            }
        }

        fn estimate_mbit(&self) -> u64 {
            self.estimator.get_estimate() * 8 / 1_000_000
        }
    }

    #[test]
    fn a_quiet_app_limited_flow_keeps_the_bulk_estimate() {
        let mut path = Path::new();
        path.bulk(Duration::from_secs(1));
        let bulk = path.estimate_mbit();
        assert!(bulk >= 40, "bulk estimate {bulk} Mbit/s");
        path.quiet(Duration::from_secs(3), 3, |_| true);
        assert_eq!(path.estimate_mbit(), bulk, "the quiet flow only showed what it had to send");
    }

    #[test]
    fn a_frame_sent_as_a_quiet_stretch_ends_keeps_the_bulk_estimate() {
        let mut path = Path::new();
        path.bulk(Duration::from_secs(1));
        let bulk = path.estimate_mbit();
        // Now and then the app-limited phase ends inside the quiet flow (on the stand: after a
        // loss, recovery's first round holds the window to the few packets in flight, a large
        // frame is window-limited), and a whole frame leaves not app-limited. Its packets'
        // intervals still start at the ACK of a quiet packet.
        path.quiet(Duration::from_secs(3), 3, |frame| frame % 10 != 9);
        assert_eq!(path.estimate_mbit(), bulk, "samples that start in a quiet stretch are app-limited");
    }

    #[test]
    fn a_flow_that_is_not_app_limited_does_move_the_estimate_down() {
        // The control: the same quiet flow, marked as using the whole path, ages the bulk peak
        // out of the filter, so the two tests above could see the fault.
        let mut path = Path::new();
        path.bulk(Duration::from_secs(1));
        path.quiet(Duration::from_secs(3), 3, |_| false);
        assert!(path.estimate_mbit() < 5, "estimate {} Mbit/s", path.estimate_mbit());
    }
}
