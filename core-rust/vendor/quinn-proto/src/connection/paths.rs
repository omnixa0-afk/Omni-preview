use std::{cmp, net::SocketAddr};

use tracing::trace;

use super::{
    mtud::MtuDiscovery,
    pacing::Pacer,
    spaces::{PacketSpace, SentPacket},
};
use crate::{Duration, Instant, TIMER_GRANULARITY, TransportConfig, congestion, packet::SpaceId};

#[cfg(feature = "qlog")]
use qlog::events::quic::MetricsUpdated;

/// Description of a particular network path
pub(super) struct PathData {
    pub(super) remote: SocketAddr,
    pub(super) rtt: RttEstimator,
    /// Whether we're enabling ECN on outgoing packets
    pub(super) sending_ecn: bool,
    /// Congestion controller state
    pub(super) congestion: Box<dyn congestion::Controller>,
    /// Pacing state
    pub(super) pacing: Pacer,
    pub(super) challenge: Option<u64>,
    pub(super) challenge_pending: bool,
    /// Whether we're certain the peer can both send and receive on this address
    ///
    /// Initially equal to `use_stateless_retry` for servers, and becomes false again on every
    /// migration. Always true for clients.
    pub(super) validated: bool,
    /// Total size of all UDP datagrams sent on this path
    pub(super) total_sent: u64,
    /// Total size of all UDP datagrams received on this path
    pub(super) total_recvd: u64,
    /// The state of the MTU discovery process
    pub(super) mtud: MtuDiscovery,
    /// Packet number of the first packet sent after an RTT sample was collected on this path
    ///
    /// Used in persistent congestion determination.
    pub(super) first_packet_after_rtt_sample: Option<(SpaceId, u64)>,
    pub(super) in_flight: InFlight,
    /// Number of the first packet sent on this path
    ///
    /// Used to determine whether a packet was sent on an earlier path. Insufficient to determine if
    /// a packet was sent on a later path.
    first_packet: Option<u64>,

    /// Snapshot of the qlog recovery metrics
    #[cfg(feature = "qlog")]
    recovery_metrics: RecoveryMetrics,

    /// Tag uniquely identifying a path in a connection
    generation: u64,

    /// OMNI PATCH (failed paths): when the newest acknowledged ack-eliciting packet sent on this
    /// path was sent
    pub(super) last_acked_sent: Option<Instant>,
}

impl PathData {
    pub(super) fn new(
        remote: SocketAddr,
        allow_mtud: bool,
        peer_max_udp_payload_size: Option<u16>,
        generation: u64,
        now: Instant,
        config: &TransportConfig,
    ) -> Self {
        let congestion = config
            .congestion_controller_factory
            .clone()
            .build(now, config.get_initial_mtu());
        Self {
            remote,
            rtt: RttEstimator::new(config.initial_rtt),
            sending_ecn: true,
            pacing: Pacer::new(
                config.initial_rtt,
                congestion.initial_window(),
                config.get_initial_mtu(),
                now,
            ),
            congestion,
            challenge: None,
            challenge_pending: false,
            validated: false,
            total_sent: 0,
            total_recvd: 0,
            mtud: config
                .mtu_discovery_config
                .as_ref()
                .filter(|_| allow_mtud)
                .map_or(
                    MtuDiscovery::disabled(config.get_initial_mtu(), config.min_mtu),
                    |mtud_config| {
                        MtuDiscovery::new(
                            config.get_initial_mtu(),
                            config.min_mtu,
                            peer_max_udp_payload_size,
                            mtud_config.clone(),
                        )
                    },
                ),
            first_packet_after_rtt_sample: None,
            in_flight: InFlight::new(),
            first_packet: None,
            #[cfg(feature = "qlog")]
            recovery_metrics: RecoveryMetrics::default(),
            generation,
            last_acked_sent: None, // OMNI PATCH (failed paths)
        }
    }

    pub(super) fn from_previous(
        remote: SocketAddr,
        prev: &Self,
        generation: u64,
        now: Instant,
    ) -> Self {
        let congestion = prev.congestion.clone_box();
        let smoothed_rtt = prev.rtt.get();
        Self {
            remote,
            rtt: prev.rtt,
            pacing: Pacer::new(smoothed_rtt, congestion.window(), prev.current_mtu(), now),
            sending_ecn: true,
            congestion,
            challenge: None,
            challenge_pending: false,
            validated: false,
            total_sent: 0,
            total_recvd: 0,
            mtud: prev.mtud.clone(),
            first_packet_after_rtt_sample: prev.first_packet_after_rtt_sample,
            in_flight: InFlight::new(),
            first_packet: None,
            #[cfg(feature = "qlog")]
            recovery_metrics: prev.recovery_metrics.clone(),
            generation,
            last_acked_sent: None, // OMNI PATCH (failed paths)
        }
    }

    /// Resets RTT, congestion control, pacing and MTU states.
    ///
    /// This is useful when it is known the underlying path has changed.
    pub(super) fn reset(&mut self, now: Instant, config: &TransportConfig) {
        self.rtt = RttEstimator::new(config.initial_rtt);
        self.congestion = config
            .congestion_controller_factory
            .clone()
            .build(now, config.get_initial_mtu());
        self.mtud.reset(config.get_initial_mtu(), config.min_mtu);
        self.pacing = Pacer::new(
            self.rtt.get(),
            self.congestion.initial_window(),
            self.current_mtu(),
            now,
        );
    }

    /// Indicates whether we're a server that hasn't validated the peer's address and hasn't
    /// received enough data from the peer to permit sending `bytes_to_send` additional bytes
    pub(super) fn anti_amplification_blocked(&self, bytes_to_send: u64) -> bool {
        !self.validated && self.total_recvd * 3 < self.total_sent + bytes_to_send
    }

    /// Returns the path's current MTU
    pub(super) fn current_mtu(&self) -> u16 {
        self.mtud.current_mtu()
    }

    /// Account for transmission of `packet` with number `pn` in `space`
    pub(super) fn sent(&mut self, pn: u64, packet: SentPacket, space: &mut PacketSpace) {
        self.in_flight.insert(&packet);
        if self.first_packet.is_none() {
            self.first_packet = Some(pn);
        }
        if let Some(forgotten) = space.sent(pn, packet) {
            self.remove_in_flight(&forgotten);
        }
    }

    /// Remove `packet` with number `pn` from this path's congestion control counters, or return
    /// `false` if `pn` was sent before this path was established.
    pub(super) fn remove_in_flight(&mut self, packet: &SentPacket) -> bool {
        if packet.path_generation != self.generation {
            return false;
        }
        self.in_flight.remove(packet);
        true
    }

    #[cfg(feature = "qlog")]
    pub(super) fn qlog_recovery_metrics(&mut self, pto_count: u32) -> Option<MetricsUpdated> {
        let controller_metrics = self.congestion.metrics();

        let metrics = RecoveryMetrics {
            min_rtt: Some(self.rtt.min),
            smoothed_rtt: Some(self.rtt.get()),
            latest_rtt: Some(self.rtt.latest),
            rtt_variance: Some(self.rtt.var),
            pto_count: Some(pto_count),
            bytes_in_flight: Some(self.in_flight.bytes),
            packets_in_flight: Some(self.in_flight.ack_eliciting),

            congestion_window: Some(controller_metrics.congestion_window),
            ssthresh: controller_metrics.ssthresh,
            pacing_rate: controller_metrics.pacing_rate,
        };

        let event = metrics.to_qlog_event(&self.recovery_metrics);
        self.recovery_metrics = metrics;
        event
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation
    }
}

/// Congestion metrics as described in [`recovery_metrics_updated`].
///
/// [`recovery_metrics_updated`]: https://datatracker.ietf.org/doc/html/draft-ietf-quic-qlog-quic-events.html#name-recovery_metrics_updated
#[cfg(feature = "qlog")]
#[derive(Default, Clone, PartialEq)]
#[non_exhaustive]
struct RecoveryMetrics {
    pub min_rtt: Option<Duration>,
    pub smoothed_rtt: Option<Duration>,
    pub latest_rtt: Option<Duration>,
    pub rtt_variance: Option<Duration>,
    pub pto_count: Option<u32>,
    pub bytes_in_flight: Option<u64>,
    pub packets_in_flight: Option<u64>,
    pub congestion_window: Option<u64>,
    pub ssthresh: Option<u64>,
    pub pacing_rate: Option<u64>,
}

#[cfg(feature = "qlog")]
impl RecoveryMetrics {
    /// Retain only values that have been updated since the last snapshot.
    fn retain_updated(&self, previous: &Self) -> Self {
        macro_rules! keep_if_changed {
            ($name:ident) => {
                if previous.$name == self.$name {
                    None
                } else {
                    self.$name
                }
            };
        }

        Self {
            min_rtt: keep_if_changed!(min_rtt),
            smoothed_rtt: keep_if_changed!(smoothed_rtt),
            latest_rtt: keep_if_changed!(latest_rtt),
            rtt_variance: keep_if_changed!(rtt_variance),
            pto_count: keep_if_changed!(pto_count),
            bytes_in_flight: keep_if_changed!(bytes_in_flight),
            packets_in_flight: keep_if_changed!(packets_in_flight),
            congestion_window: keep_if_changed!(congestion_window),
            ssthresh: keep_if_changed!(ssthresh),
            pacing_rate: keep_if_changed!(pacing_rate),
        }
    }

    /// Emit a `MetricsUpdated` event containing only updated values
    fn to_qlog_event(&self, previous: &Self) -> Option<MetricsUpdated> {
        let updated = self.retain_updated(previous);

        if updated == Self::default() {
            return None;
        }

        Some(MetricsUpdated {
            min_rtt: updated.min_rtt.map(|rtt| rtt.as_secs_f32()),
            smoothed_rtt: updated.smoothed_rtt.map(|rtt| rtt.as_secs_f32()),
            latest_rtt: updated.latest_rtt.map(|rtt| rtt.as_secs_f32()),
            rtt_variance: updated.rtt_variance.map(|rtt| rtt.as_secs_f32()),
            pto_count: updated
                .pto_count
                .map(|count| count.try_into().unwrap_or(u16::MAX)),
            bytes_in_flight: updated.bytes_in_flight,
            packets_in_flight: updated.packets_in_flight,
            congestion_window: updated.congestion_window,
            ssthresh: updated.ssthresh,
            pacing_rate: updated.pacing_rate,
        })
    }
}

/// RTT estimation for a particular network path
#[derive(Copy, Clone)]
pub struct RttEstimator {
    /// The most recent RTT measurement made when receiving an ack for a previously unacked packet
    latest: Duration,
    /// The smoothed RTT of the connection, computed as described in RFC6298
    smoothed: Option<Duration>,
    /// The RTT variance, computed as described in RFC6298
    var: Duration,
    /// The minimum RTT seen in the connection, ignoring ack delay.
    min: Duration,
}

impl RttEstimator {
    pub(crate) fn new(initial_rtt: Duration) -> Self {
        Self {
            latest: initial_rtt,
            smoothed: None,
            var: initial_rtt / 2,
            min: initial_rtt,
        }
    }

    /// The current best RTT estimation.
    pub fn get(&self) -> Duration {
        self.smoothed.unwrap_or(self.latest)
    }

    /// Conservative estimate of RTT
    ///
    /// Takes the maximum of smoothed and latest RTT, as recommended
    /// in 6.1.2 of the recovery spec (draft 29).
    pub fn conservative(&self) -> Duration {
        self.get().max(self.latest)
    }

    /// OMNI PATCH (min RTT expiry): the most recent RTT sample, for BBR's expiring min RTT
    pub(crate) fn latest(&self) -> Duration {
        self.latest
    }

    /// Minimum RTT registered so far for this estimator.
    pub fn min(&self) -> Duration {
        self.min
    }

    // PTO computed as described in RFC9002#6.2.1
    pub(crate) fn pto_base(&self) -> Duration {
        self.get() + cmp::max(4 * self.var, TIMER_GRANULARITY)
    }

    pub(crate) fn update(&mut self, ack_delay: Duration, rtt: Duration) {
        self.latest = rtt;
        // min_rtt ignores ack delay.
        self.min = cmp::min(self.min, self.latest);
        // Based on RFC6298.
        if let Some(smoothed) = self.smoothed {
            let adjusted_rtt = if self.min + ack_delay <= self.latest {
                self.latest - ack_delay
            } else {
                self.latest
            };
            let var_sample = smoothed.abs_diff(adjusted_rtt);
            self.var = (3 * self.var + var_sample) / 4;
            self.smoothed = Some((7 * smoothed + adjusted_rtt) / 8);
        } else {
            self.smoothed = Some(self.latest);
            self.var = self.latest / 2;
            self.min = self.latest;
        }
    }
}

/// OMNI PATCH (failed paths): peer addresses whose path validation failed recently.
///
/// While such an address is in its backoff and the current path has not stalled (see
/// `Connection::current_path_stalled`), a packet from it is processed as usual but does not
/// migrate the connection there. Without this, a NAT that sends one flow out of two ports, only one
/// of which carries replies back, makes a server migrate to the dead port on every packet from it.
/// Once the current path stalls, the hold ends: the next packet from the address migrates as stock
/// Quinn would, and so does the probe timeout if the address was heard from recently.
#[derive(Default)]
pub(super) struct FailedPaths {
    /// Oldest failure first
    entries: Vec<FailedPath>,
    /// The latest packet whose migration was held back
    held: Option<HeldPacket>,
}

struct FailedPath {
    remote: SocketAddr,
    /// Failures in a row, at most `MAX_FAILURES`; sets the backoff
    failures: u32,
    /// Until when a packet from `remote` may be held back
    until: Instant,
}

struct HeldPacket {
    remote: SocketAddr,
    /// When the latest held packet from `remote` arrived
    at: Instant,
    /// Datagram bytes received from `remote` while it was held: its anti-amplification credit
    bytes: u64,
}

impl FailedPaths {
    const MAX_ENTRIES: usize = 8;
    const BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(15);
    /// The failure count at which the doubled backoff (1 s << 4 = 16 s) passes `MAX_BACKOFF`
    const MAX_FAILURES: u32 = 5;
    /// How long a held address stays a migration target for the probe timeout. A live peer behind
    /// that address sends at least every keep-alive interval (10 s in Omni); one quiet for longer is
    /// no evidence the address still works.
    const HELD_TTL: Duration = Duration::from_secs(15);

    /// Validation of `remote` failed: it timed out, or the connection migrated elsewhere first
    pub(super) fn failed(&mut self, remote: SocketAddr, now: Instant) {
        let earlier = match self.entries.iter().position(|e| e.remote == remote) {
            Some(i) => self.entries.remove(i).failures,
            None => 0,
        };
        if self.entries.len() == Self::MAX_ENTRIES {
            // An entry whose backoff is over holds nothing back; drop one of those first
            let evicted = self
                .entries
                .iter()
                .position(|e| now >= e.until)
                .unwrap_or(0);
            self.entries.remove(evicted);
        }
        let failures = (earlier + 1).min(Self::MAX_FAILURES);
        let backoff = Self::BACKOFF.saturating_mul(1 << (failures - 1));
        self.entries.push(FailedPath {
            remote,
            failures,
            until: now + backoff.min(Self::MAX_BACKOFF),
        });
    }

    /// Whether `remote` failed validation and its backoff is not over
    pub(super) fn in_backoff(&self, remote: SocketAddr, now: Instant) -> bool {
        self.entries
            .iter()
            .any(|e| e.remote == remote && now < e.until)
    }

    /// `remote` was validated
    pub(super) fn validated(&mut self, remote: SocketAddr) {
        self.entries.retain(|e| e.remote != remote);
    }

    /// A packet from `remote` would have migrated the connection but was held back
    pub(super) fn held(&mut self, remote: SocketAddr, now: Instant) {
        match self.held {
            Some(ref mut held) if held.remote == remote => held.at = now,
            _ => {
                self.held = Some(HeldPacket {
                    remote,
                    at: now,
                    bytes: 0,
                })
            }
        }
    }

    /// A datagram of `bytes` arrived from `remote`, which is not the current path's remote
    pub(super) fn received_from(&mut self, remote: SocketAddr, bytes: u64) {
        if let Some(ref mut held) = self.held {
            if held.remote == remote {
                held.bytes = held.bytes.saturating_add(bytes);
            }
        }
    }

    /// The address last held back and the bytes received from it, if it was heard from recently
    pub(super) fn take_held(&mut self, now: Instant) -> Option<(SocketAddr, u64)> {
        let held = self.held.take()?;
        (now.saturating_duration_since(held.at) <= Self::HELD_TTL)
            .then_some((held.remote, held.bytes))
    }

    /// The connection migrated: what was held back before is moot
    pub(super) fn forget_held(&mut self) {
        self.held = None;
    }
}

#[derive(Default)]
pub(crate) struct PathResponses {
    pending: Vec<PathResponse>,
}

impl PathResponses {
    pub(crate) fn push(&mut self, packet: u64, token: u64, remote: SocketAddr) {
        /// Arbitrary permissive limit to prevent abuse
        const MAX_PATH_RESPONSES: usize = 16;
        let response = PathResponse {
            packet,
            token,
            remote,
        };
        let existing = self.pending.iter_mut().find(|x| x.remote == remote);
        if let Some(existing) = existing {
            // Update a queued response
            if existing.packet <= packet {
                *existing = response;
            }
            return;
        }
        if self.pending.len() < MAX_PATH_RESPONSES {
            self.pending.push(response);
        } else {
            // We don't expect to ever hit this with well-behaved peers, so we don't bother dropping
            // older challenges.
            trace!("ignoring excessive PATH_CHALLENGE");
        }
    }

    pub(crate) fn pop_off_path(&mut self, remote: SocketAddr) -> Option<(u64, SocketAddr)> {
        let response = *self.pending.last()?;
        if response.remote == remote {
            // We don't bother searching further because we expect that the on-path response will
            // get drained in the immediate future by a call to `pop_on_path`
            return None;
        }
        self.pending.pop();
        Some((response.token, response.remote))
    }

    pub(crate) fn pop_on_path(&mut self, remote: SocketAddr) -> Option<u64> {
        let response = *self.pending.last()?;
        if response.remote != remote {
            // We don't bother searching further because we expect that the off-path response will
            // get drained in the immediate future by a call to `pop_off_path`
            return None;
        }
        self.pending.pop();
        Some(response.token)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

#[derive(Copy, Clone)]
struct PathResponse {
    /// The packet number the corresponding PATH_CHALLENGE was received in
    packet: u64,
    token: u64,
    /// The address the corresponding PATH_CHALLENGE was received from
    remote: SocketAddr,
}

/// Summary statistics of packets that have been sent on a particular path, but which have not yet
/// been acked or deemed lost
pub(super) struct InFlight {
    /// Sum of the sizes of all sent packets considered "in flight" by congestion control
    ///
    /// The size does not include IP or UDP overhead. Packets only containing ACK frames do not
    /// count towards this to ensure congestion control does not impede congestion feedback.
    pub(super) bytes: u64,
    /// Number of packets in flight containing frames other than ACK and PADDING
    ///
    /// This can be 0 even when bytes is not 0 because PADDING frames cause a packet to be
    /// considered "in flight" by congestion control. However, if this is nonzero, bytes will always
    /// also be nonzero.
    pub(super) ack_eliciting: u64,
}

impl InFlight {
    fn new() -> Self {
        Self {
            bytes: 0,
            ack_eliciting: 0,
        }
    }

    fn insert(&mut self, packet: &SentPacket) {
        self.bytes += u64::from(packet.size);
        self.ack_eliciting += u64::from(packet.ack_eliciting);
    }

    /// Update counters to account for a packet becoming acknowledged, lost, or abandoned
    fn remove(&mut self, packet: &SentPacket) {
        self.bytes -= u64::from(packet.size);
        self.ack_eliciting -= u64::from(packet.ack_eliciting);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_refreshes_pacer_budget() {
        let now = Instant::now();
        let config = TransportConfig::default();
        let remote = "203.0.113.1:4433".parse().unwrap();
        let mut path = PathData::new(remote, true, None, 0, now, &config);
        let mtu = path.current_mtu();
        let window = path.congestion.window();

        for _ in 0..1000 {
            if path
                .pacing
                .delay(path.rtt.get(), mtu.into(), mtu, window, false, now)
                .is_some()
            {
                break;
            }
            path.pacing.on_transmit(mtu);
        }
        assert!(
            path.pacing
                .delay(path.rtt.get(), mtu.into(), mtu, window, false, now)
                .is_some()
        );

        path.reset(now, &config);

        assert_eq!(
            path.pacing.delay(
                path.rtt.get(),
                path.current_mtu().into(),
                path.current_mtu(),
                path.congestion.window(),
                false,
                now
            ),
            None
        );
    }

    // OMNI PATCH (failed paths)
    fn addr(port: u16) -> SocketAddr {
        SocketAddr::new([203, 0, 113, 1].into(), port)
    }

    #[test]
    fn failed_path_backoff_doubles_up_to_fifteen_seconds_and_the_count_stays_capped() {
        let mut failed = FailedPaths::default();
        let now = Instant::now();
        let mut expected = Vec::new();
        for _ in 0..40 {
            failed.failed(addr(1), now);
            let entry = &failed.entries[0];
            expected.push((entry.failures, entry.until - now));
        }
        let secs = |s| Duration::from_secs(s);
        assert_eq!(
            expected[..6],
            [
                (1, secs(1)),
                (2, secs(2)),
                (3, secs(4)),
                (4, secs(8)),
                (5, secs(15)),
                (5, secs(15)),
            ]
        );
        assert!(expected.iter().all(|&(failures, _)| failures <= 5));
        assert!(failed.in_backoff(addr(1), now + secs(14)));
        assert!(!failed.in_backoff(addr(1), now + secs(15)));
    }

    #[test]
    fn failed_paths_evict_an_expired_entry_before_the_oldest_active_one() {
        let mut failed = FailedPaths::default();
        let start = Instant::now();
        // Port 1 fails twice (2 s backoff), ports 2..=8 once each, a little later
        failed.failed(addr(1), start);
        failed.failed(addr(1), start);
        for port in 2..=8 {
            failed.failed(addr(port), start + Duration::from_millis(500));
        }
        // At 1.6 s ports 2..=8 are past their 1 s backoff; port 1, the oldest entry, is not
        let now = start + Duration::from_millis(1600);
        failed.failed(addr(9), now);
        assert_eq!(failed.entries.len(), FailedPaths::MAX_ENTRIES);
        assert!(failed.in_backoff(addr(1), now));
        assert!(failed.entries.iter().all(|e| e.remote != addr(2)));
        assert!(failed.in_backoff(addr(9), now));
    }

    #[test]
    fn held_address_is_offered_once_and_only_while_recent() {
        let mut failed = FailedPaths::default();
        let now = Instant::now();
        failed.held(addr(1), now);
        failed.received_from(addr(1), 50);
        failed.received_from(addr(2), 70);
        failed.held(addr(1), now + Duration::from_secs(1));
        failed.received_from(addr(1), 30);
        assert_eq!(
            failed.take_held(now + Duration::from_secs(16)),
            Some((addr(1), 80))
        );
        assert_eq!(failed.take_held(now + Duration::from_secs(16)), None);

        failed.held(addr(2), now);
        assert_eq!(failed.take_held(now + Duration::from_secs(16)), None);
    }
}
