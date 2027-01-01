//! What the conductor needs from the core, as plain calls (`omni-app` implements it), and the clock
//! it runs on. Nothing here knows about `omni-app`: the crate stays testable with a fake link.

use crate::engine::Sink;
use omni_types::{RealtimeMediaCapabilitiesV1, RealtimeMediaNegotiationSnapshot};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The core's side of one call's media. Every method may be called from the conductor's own
/// threads (never from a thread the core delivers packets on); none may call back into the
/// conductor's `stop` and wait for it.
pub trait CallLink: Send + Sync {
    /// Where the module sends this call's outgoing packets: the core's packet sink and the call's
    /// send target as context. The context must stay safe to call after the conductor stopped and
    /// after the target is removed (an id that then resolves to nothing): a session given up with
    /// a thread stuck inside keeps it (see `Sink`).
    fn packet_sink(&self) -> Sink;

    /// Hand every inbound datagram of the call to `sink` at once, on the thread that received it.
    fn wire_inbound(&self, sink: Sink) -> Result<(), String>;

    /// Stop handing inbound datagrams to the sink this link wired. Cannot fail: it returns only
    /// when no delivery is in flight, and the stop destroys the router behind that sink right
    /// after — a refused unwire would leave the core calling into a destroyed router.
    fn unwire_inbound(&self);

    /// The call's path to the peer: `Some(true)` answers, `Some(false)` every path is silent,
    /// `None` unknown (no path yet).
    fn path_answering(&self) -> Option<bool>;

    /// Announce our capabilities for the call and get the negotiation as it stands after that.
    fn publish_capabilities(
        &self,
        capabilities: RealtimeMediaCapabilitiesV1,
    ) -> Result<RealtimeMediaNegotiationSnapshot, String>;

    /// The negotiation as it stands.
    fn negotiation(&self) -> Result<RealtimeMediaNegotiationSnapshot, String>;

    /// The call is over: forget its negotiation.
    fn clear_negotiation(&self);

    /// A group call: where the RTCP of the receivers of one sender goes (back to that sender). Same
    /// contract as `packet_sink`; asked again for a sender, it answers the same sink.
    fn group_feedback_sink(&self, _tag: [u8; 8]) -> Result<Sink, String> {
        Err("not a group call".to_string())
    }

    /// A group call: the senders in the call now; `None` when that is not known. The set of one who is
    /// not among them is let go.
    fn group_sender_tags(&self) -> Option<Vec<[u8; 8]>> {
        None
    }

    /// A group call: our microphone's level now (0..1, 0 while muted), ten times a second. Must not
    /// wait for the core's lock: it comes from the loop that services the router.
    fn report_audio_level(&self, _level: f32) {}

    /// One line of the developer trace (`area` like `media/abr`).
    fn trace(&self, area: &str, line: &str);
}

/// Time as the conductor sees it. Tests drive a manual one.
pub trait Clock: Send + Sync {
    /// Monotonic milliseconds (only differences mean anything).
    fn now_ms(&self) -> i64;
    /// Wall-clock Unix milliseconds (stamps the passport).
    fn unix_ms(&self) -> i64;
    /// Wait this long (only the sender worker waits, polling the negotiation).
    fn sleep_ms(&self, ms: u64);
}

/// The real clock.
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        // Starts at 1: 0 means "never" in the conductor's stamps.
        i64::try_from(self.origin.elapsed().as_millis()).unwrap_or(i64::MAX) + 1
    }

    fn unix_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}
