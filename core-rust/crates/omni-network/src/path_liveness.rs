//! Whether a connection still answers: a path that swallows what we send without a word back.
//!
//! A send over QUIC succeeds the moment the packet is queued, so a path that has gone quiet — the
//! NAT mapping on the other side changed, the radio dropped, a router stopped forwarding — keeps
//! taking media until the connection's idle timeout ends it, 30 seconds later. Live 2026-12-14:
//! during remote control the direct path between two machines went silent in both directions for
//! 3–7 seconds at a time while the relay path to the same peer kept working; the picture froze for
//! the whole gap, because path choice only moved on a send error or a closed connection.
//!
//! QUIC answers every ack-eliciting packet within the peer's ack delay (25 ms by default), so
//! "we sent something ack-eliciting and nothing at all has come back for [`silent_after`] the
//! round trip" means the path is not delivering. Such a path sorts after every answering one; it is not removed — its
//! connection may come back (QUIC's own loss probes keep asking). It gets its place back only after
//! it has answered and then gone [`RECOVER_AFTER`] without a fresh unanswered wait: a path that
//! answers one packet and drops again must not pull the picture back and forth.
//! See docs/decisions/silent-path-failover.md.

use std::time::{Duration, Instant};

/// How long a sent ack-eliciting packet may go without anything coming back before the path counts
/// as silent, for a connection whose smoothed round trip is `rtt`. QUIC's own probe timeout
/// (RFC 9002 §6.2: srtt + 4·rttvar + max_ack_delay) with the variance taken as half the round trip,
/// as RFC 9002 starts it: 3·rtt + 25 ms. Held between [`SILENT_AFTER_MIN`] and [`SILENT_AFTER_MAX`].
///
/// Why not a fixed second: everything a call sends before it is told the path is down is lost, and
/// the congestion controller later counts it as loss. On the stand (8 s gap, 800 kbit/s) the
/// estimate a second after the path came back was 460–530 kbit/s with the signal at 1 s and
/// 650–800 kbit/s with it at 0.3 s (docs/decisions/media-on-a-flaky-path.md).
pub fn silent_after(rtt: Duration) -> Duration {
    (rtt * 3 + Duration::from_millis(25)).clamp(SILENT_AFTER_MIN, SILENT_AFTER_MAX)
}

/// Below this a short hiccup on a fast path (a Wi-Fi scan, a busy radio) would call it down.
pub const SILENT_AFTER_MIN: Duration = Duration::from_millis(300);

/// Above this a frozen picture waits too long; a slow mobile link (300–400 ms round trips seen
/// live) reaches it.
pub const SILENT_AFTER_MAX: Duration = Duration::from_millis(1000);

/// How long a silent path must stay answered — a packet came back, and nothing sent since has waited
/// past [`SETTLED_WAIT`] — before it counts as answering again.
pub const RECOVER_AFTER: Duration = Duration::from_millis(2000);

/// While a silent path recovers: an unanswered wait this long restarts its recovery. Longer than a
/// slow round trip, shorter than [`SILENT_AFTER_MAX`].
pub const SETTLED_WAIT: Duration = Duration::from_millis(500);

/// How often a connection's counters are read for [`PathLiveness`]: fine enough for a 300 ms
/// [`silent_after`]. A read copies the connection's counters — microseconds; Windows timers step
/// by about 15 ms, so finer than this buys nothing.
pub const LIVENESS_SAMPLE: Duration = Duration::from_millis(50);

static IDLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How often the counters of a connection nothing goes over are read: what goes out next is seen
/// within this, and from there every [`LIVENESS_SAMPLE`]. Twenty reads a second of every link, day and
/// night, kept a phone and a laptop from sleeping between them.
pub const QUIET_SAMPLE: Duration = Duration::from_millis(250);

/// The same while the app is out of sight with nothing under way.
pub const HIDDEN_QUIET_SAMPLE: Duration = Duration::from_millis(1000);

/// A connection is quiet once nothing went over it for this long.
pub const QUIET_AFTER: Duration = Duration::from_millis(1000);

/// The host's shared maintenance policy: out of sight with nothing under way.
pub fn set_idle_sampling(value: bool) {
    IDLE.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// While a path is silent it is probed this often (a packet that asks for an answer), so a path
/// that comes back is seen within this, even when nothing else is being sent on it — a call that
/// was told the path is down sends nothing.
pub const PROBE_EVERY: Duration = Duration::from_millis(100);

/// A path that has received something this recently is reachable now, whatever its hysteresis
/// says: the «path is back» signal for a call must not wait out [`RECOVER_AFTER`]. Two probes'
/// worth; shorter than [`SILENT_AFTER_MIN`], so a path called silent is down for the call at once.
pub const HEARD_RECENTLY: Duration = Duration::from_millis(200);

/// One connection's answer state, fed with its cumulative counters.
#[derive(Debug, Default)]
pub struct PathLiveness {
    rx: u64,
    eliciting_tx: u64,
    /// Since when something ack-eliciting has been out with nothing received after it.
    waiting_since: Option<Instant>,
    /// While silent: since when the path has been answering without a long wait.
    answering_since: Option<Instant>,
    silent: bool,
    /// When the last packet came in (the first sample counts as one).
    last_heard: Option<Instant>,
    /// When a counter last moved.
    last_moved: Option<Instant>,
}

impl PathLiveness {
    /// Take one sample: `rx` — packets received on the connection so far, `eliciting_tx` —
    /// ack-eliciting frames sent so far, `silent_after` — this connection's [`silent_after`].
    /// Returns the new state when it changed.
    pub fn observe(&mut self, now: Instant, rx: u64, eliciting_tx: u64, silent_after: Duration) -> Option<bool> {
        let rx_moved = rx != self.rx;
        if rx_moved || eliciting_tx != self.eliciting_tx {
            self.last_moved = Some(now);
        }
        if rx_moved {
            self.last_heard = Some(now);
            self.rx = rx;
            self.eliciting_tx = eliciting_tx;
            self.waiting_since = None;
        } else if eliciting_tx != self.eliciting_tx {
            self.eliciting_tx = eliciting_tx;
            self.waiting_since.get_or_insert(now);
        }
        let waited = |limit| self.waiting_since.is_some_and(|since| now.duration_since(since) >= limit);
        let silent = if self.silent {
            if rx_moved {
                self.answering_since.get_or_insert(now);
            }
            if waited(SETTLED_WAIT) {
                self.answering_since = None;
            }
            !self
                .answering_since
                .is_some_and(|since| now.duration_since(since) >= RECOVER_AFTER)
        } else {
            waited(silent_after)
        };
        if !silent {
            self.answering_since = None;
        }
        (silent != self.silent).then(|| {
            self.silent = silent;
            silent
        })
    }

    pub fn is_silent(&self) -> bool {
        self.silent
    }

    pub(crate) fn sample_interval(&self, now: Instant) -> Duration {
        self.interval(now, IDLE.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn interval(&self, now: Instant, hidden: bool) -> Duration {
        // Only passive counter reads get coarser. Traffic, an unanswered send, recovery or a
        // silent path keep the fast pace and all probe deadlines.
        let busy = self.last_moved.is_some_and(|at| now.duration_since(at) < QUIET_AFTER);
        if busy || self.silent || self.waiting_since.is_some() {
            LIVENESS_SAMPLE
        } else if hidden {
            HIDDEN_QUIET_SAMPLE
        } else {
            QUIET_SAMPLE
        }
    }

    pub fn last_heard(&self) -> Option<Instant> {
        self.last_heard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn a_quiet_connection_is_read_seldom_and_one_that_waits_often() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        assert_eq!(live.interval(start, false), QUIET_SAMPLE);
        assert_eq!(live.interval(start, true), HIDDEN_QUIET_SAMPLE);
        live.observe(start, 0, 1, SILENT_AFTER_MAX);
        assert_eq!(live.interval(start, true), LIVENESS_SAMPLE);
        assert_eq!(live.interval(start + QUIET_AFTER * 2, true), LIVENESS_SAMPLE, "an answer is still owed");
        live.observe(start + SILENT_AFTER_MAX, 0, 1, SILENT_AFTER_MAX);
        assert!(live.is_silent());
        let back = start + SILENT_AFTER_MAX + LIVENESS_SAMPLE;
        live.observe(back, 1, 1, SILENT_AFTER_MAX);
        assert_eq!(live.interval(back, true), LIVENESS_SAMPLE);
        live.observe(back + RECOVER_AFTER, 2, 2, SILENT_AFTER_MAX);
        assert!(!live.is_silent());
        assert_eq!(live.interval(back + RECOVER_AFTER, false), LIVENESS_SAMPLE, "something just went over it");
        assert_eq!(live.interval(back + RECOVER_AFTER + QUIET_AFTER, false), QUIET_SAMPLE);
    }

    #[test]
    fn a_path_that_answers_is_never_silent() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        for step in 0..20u64 {
            assert_eq!(live.observe(at(start, step * 250), step * 3, step * 5, SILENT_AFTER_MAX), None);
        }
        assert!(!live.is_silent());
    }

    #[test]
    fn sending_without_an_answer_turns_silent_after_the_limit() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        assert_eq!(live.observe(at(start, 0), 10, 10, SILENT_AFTER_MAX), None);
        assert_eq!(live.observe(at(start, 250), 10, 20, SILENT_AFTER_MAX), None, "the wait starts here");
        assert_eq!(live.observe(at(start, 1000), 10, 40, SILENT_AFTER_MAX), None);
        assert_eq!(live.observe(at(start, 1250), 10, 60, SILENT_AFTER_MAX), Some(true));
        assert!(live.is_silent());
    }

    #[test]
    fn the_first_packet_back_clears_silence() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        live.observe(at(start, 0), 10, 10, SILENT_AFTER_MAX);
        live.observe(at(start, 250), 10, 20, SILENT_AFTER_MAX);
        assert_eq!(live.observe(at(start, 1500), 10, 30, SILENT_AFTER_MAX), Some(true));
        assert_eq!(live.observe(at(start, 1750), 11, 30, SILENT_AFTER_MAX), None, "one answer is not enough");
        assert_eq!(live.observe(at(start, 3500), 12, 31, SILENT_AFTER_MAX), None);
        assert_eq!(live.observe(at(start, 3750), 13, 32, SILENT_AFTER_MAX), Some(false), "answered for 2 s");
        assert!(!live.is_silent());
    }

    #[test]
    fn a_path_that_answers_once_and_drops_again_stays_silent() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        live.observe(at(start, 0), 10, 10, SILENT_AFTER_MAX);
        live.observe(at(start, 250), 10, 20, SILENT_AFTER_MAX);
        assert_eq!(live.observe(at(start, 1250), 10, 30, SILENT_AFTER_MAX), Some(true));
        live.observe(at(start, 1500), 11, 30, SILENT_AFTER_MAX); // one packet back
        live.observe(at(start, 1750), 11, 31, SILENT_AFTER_MAX); // sent again, no answer…
        live.observe(at(start, 2250), 11, 32, SILENT_AFTER_MAX); // …past SETTLED_WAIT: recovery restarts
        for step in 10..20u64 {
            assert_eq!(live.observe(at(start, step * 250), 11, 32 + step, SILENT_AFTER_MAX), None);
        }
        assert!(live.is_silent());
    }

    #[test]
    fn the_limit_follows_the_round_trip_within_its_bounds() {
        assert_eq!(silent_after(Duration::from_millis(20)), SILENT_AFTER_MIN);
        assert_eq!(silent_after(Duration::from_millis(150)), Duration::from_millis(475));
        assert_eq!(silent_after(Duration::from_millis(400)), SILENT_AFTER_MAX);
    }

    #[test]
    fn a_fast_path_turns_silent_at_its_own_limit() {
        let start = Instant::now();
        let mut live = PathLiveness::default();
        let limit = silent_after(Duration::from_millis(40));
        live.observe(at(start, 0), 10, 10, limit);
        assert_eq!(live.observe(at(start, 50), 10, 20, limit), None, "the wait starts here");
        assert_eq!(live.observe(at(start, 300), 10, 30, limit), None);
        assert_eq!(live.observe(at(start, 350), 10, 40, limit), Some(true), "300 ms, not a second");
    }

    #[test]
    fn an_idle_connection_is_not_silent() {
        // Nothing sent, nothing received: there is nothing to answer, whatever the time.
        let start = Instant::now();
        let mut live = PathLiveness::default();
        live.observe(at(start, 0), 10, 10, SILENT_AFTER_MAX);
        assert_eq!(live.observe(at(start, 60_000), 10, 10, SILENT_AFTER_MAX), None);
        assert!(!live.is_silent());
    }

    #[test]
    fn the_wait_counts_from_the_first_unanswered_send() {
        // Sends keep going out; the limit runs from the first one after the last packet in.
        let start = Instant::now();
        let mut live = PathLiveness::default();
        live.observe(at(start, 0), 5, 5, SILENT_AFTER_MAX);
        live.observe(at(start, 500), 5, 6, SILENT_AFTER_MAX);
        live.observe(at(start, 750), 6, 7, SILENT_AFTER_MAX); // answered: the wait restarts
        assert_eq!(live.observe(at(start, 1250), 6, 8, SILENT_AFTER_MAX), None);
        assert_eq!(live.observe(at(start, 2000), 6, 9, SILENT_AFTER_MAX), None);
        assert_eq!(live.observe(at(start, 2250), 6, 10, SILENT_AFTER_MAX), Some(true));
    }
}
