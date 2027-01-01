// Network orchestrator — top-level public API. См.
// docs/architecture/networking-overlay.md §«Architecture layers».
//
// Phase α-3 (2026-05-28): data plane moved onto point-to-point QUIC with
// mutual identity verification. Dispatcher task reads frames from each
// interface, routes по FrameKind:
// - Announce → verify signature, store peer (pubkey + advertised QUIC
//   addresses) in peer_book, update path_table
// - ChallengeRequest → respond (sign nonce) + challenge back once (mutual auth)
// - ChallengeResponse → verify against expected NodeAddress, mark neighbor
//   verified, wake dial() or hand an incoming Link to accept()
// - Data → deliver to the Link inbox ONLY if it arrived from a verified
//   neighbor whose identity matches the frame's `from` (anti-spoof)
//
// **Two complementary tables** (not duplication — different layers):
// - `peer_book`: NodeAddress → (pubkey, advertised addresses). Answers
//   "who is this and where do I dial them" for *direct* connection setup.
// - `path_table`: NodeAddress → (next-hop interface/neighbor, cost, TTL).
//   Soft-state reachability that feeds **Phase β multi-hop routing**; not
//   consumed by α-3 direct dial.
//
// Public API:
// - `Network::new(identity, interfaces)` — construct
// - `network.local_address()` — наш NodeAddress
// - `network.start()` — spawn'ит dispatcher background task
// - `network.announce(addrs)` — broadcast signed announce через все interfaces
// - `network.dial(destination)` — QUIC-connect + mutual-verify → Link
// - `network.accept()` — receive next *verified* incoming Link
// - `network.shutdown()` — clean teardown
//
// Phase α-3 ограничения:
// - Direct (single-hop) links only — peer must be reachable at an advertised
//   address. Multi-hop forwarding через intermediate nodes — Phase β.
// - NAT hole-punching coordination — Phase β.

use crate::address::NodeAddress;
use crate::announce::Announce;
use crate::cert::{
    fresh_challenge_nonce, respond_to_challenge, verify_challenge_response, CHALLENGE_NONCE_BYTES,
};
use crate::interface::{BulkStream, InterfaceHandle, InterfaceId, InterfaceKind, NeighborId};
use crate::media_datagram::{MediaDatagram, MEDIA_DATAGRAM_DEFAULT_HOP_LIMIT};
use crate::path_table::PathTable;
use crate::durable::{FeedId, ReconcileEngine, ReconcileState};
use crate::protocol::{
    AntiEntropyHaveFrame, AntiEntropyOfferFrame, AntiEntropyRequestFrame, ChallengeRequest,
    ChallengeResponseFrame, DataFrame, DhtBootReqFrame, DhtBootRespFrame, DhtProxyOp,
    DhtProxyRequestFrame, DhtProxyResponseFrame,
    DialBackProbeFrame, DialBackRequestFrame, DurableDataFrame, FriendRelayCarryFrame,
    NetworkFrame, NetworkFrameError, ObservedAddressFrame, PathReplyFrame, PathRequestFrame,
    PeerPingFrame, PeerPongFrame, PunchRequestFrame, PunchSyncFrame, TcpReachabilityRequestFrame,
    TcpReachabilityResultFrame, RelayCardReqFrame, RelayCardRespFrame, MAX_ANTI_ENTROPY_ENTRIES,
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use futures_util::stream::{FuturesUnordered, StreamExt};
use rand_core::{OsRng, RngCore};
use parking_lot::Mutex as SyncMutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Default TTL для announce'ов которые мы publish'им. 300 секунд = 5 минут;
/// peers refresh каждые ~5 минут чтобы entries не expired.
pub const DEFAULT_ANNOUNCE_TTL_SECONDS: u32 = 300;

/// How long `dial` waits for the responder to prove its identity before
/// giving up on a candidate address. Ed25519 verify is fast even in debug;
/// the budget is for the network round-trips of the mutual handshake.
/// Per-attempt wait for a `ChallengeResponse` before re-sending the SAME challenge. Kept short so a
/// lost request/response on a flaky link (mobile CGNAT) is retried quickly rather than stalling.
const CHALLENGE_TIMEOUT: Duration = Duration::from_millis(2500);
/// How many times the dialer re-sends the challenge over the SAME connection before giving up. A
/// single packet loss must not permanently fail a dial — re-sending (same nonce, same QUIC
/// connection) rides out transient loss WITHOUT opening a churny new connection. Worst-case dial wait
/// = `CHALLENGE_TIMEOUT × CHALLENGE_SEND_ATTEMPTS`.
const CHALLENGE_SEND_ATTEMPTS: u32 = 4;

/// Happy Eyeballs "Connection Attempt Delay" (RFC 8305 §5, recommended value): how long `dial`
/// waits on one endpoint's connect before it ALSO starts the next one. A dead endpoint therefore
/// costs this much, not the QUIC handshake timeout; a live but slower one keeps running and may
/// still win.
const DIAL_ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// At most this many connects of one `dial` in flight at once (libp2p's default dial concurrency
/// factor). The peer book holds at most `MAX_PEER_ADVERTISED_ADDRESSES` per interface anyway.
const DIAL_CONCURRENCY: usize = 8;

/// Per-candidate cap for a LOCAL (private or loopback) dial address. The rendezvous beacon now
/// carries the peer's LAN endpoints after the public ones; an address on a FOREIGN network is
/// usually silent and would otherwise hold the UDP leg for the full QUIC handshake timeout
/// (~10 s). 3 s is ample for a real LAN/hotspot handshake (sub-second) and well under the default,
/// so a dead local candidate is bounded without ever delaying a working public one.
const LOCAL_DIAL_TIMEOUT: Duration = Duration::from_secs(3);

/// How long an AutoNAT dial-back request waits for its probe before counting as a
/// verifier failure (toward the `Unreachable` verdict). Generous: covers the
/// verifier's fresh dial + round-trip.
const DIAL_BACK_TIMEOUT: Duration = Duration::from_secs(5);

/// Limit for the verifier's TCP connect and TLS handshake together.
const TCP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
/// Also allow time for the request and result to cross the existing UDP path.
const TCP_CONFIRM_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

async fn probe_tcp_listener(candidate: SocketAddr) -> bool {
    matches!(
        timeout(TCP_CONFIRM_TIMEOUT, crate::tcp_hop_interface::probe_tcp_hop(candidate)).await,
        Ok(Ok(()))
    )
}

/// Cap on Data frames buffered per neighbor while its identity is still being
/// verified (mutual handshake in flight). Bounds memory against a peer that
/// floods Data before completing the handshake; overflow is dropped.
const MAX_PENDING_DATA_FRAMES: usize = 64;

/// Caps on distinct **unsolicited** origins for which we create an incoming
/// multi-hop Link on-demand (a frame from a peer we never dialed, relayed by a
/// verified neighbor). Bound injection-spam by a malicious relay: the **per-relay**
/// cap ensures a single bad verified neighbor can't fill the whole pool (it gets
/// at most `PER_RELAY`), and the **global** cap bounds total memory. The
/// app-layer "approved-contact only" gate + E2E undecryptable-drop are the other
/// two bounds (см. ADR mesh-multihop-identity-delivery.md + external review §3.4).
/// Deferring allocation entirely until app-accept (review §3.4 item 3) is the
/// end-state follow-up; idle-eviction is intentionally NOT done here — it would
/// race a live-but-idle conversation's inbox. An origin with no path left gives its place back.
const MAX_MULTIHOP_ORIGINS_TOTAL: usize = 256;
/// Not a handful: a person whose contacts all come through the one public relay they sit on has them
/// all behind it, and the ninth contact must get in too.
const MAX_MULTIHOP_ORIGINS_PER_RELAY: usize = 64;

/// A path request we cannot answer goes on to the neighbours only while there are this many at most.
/// A relay with hundreds of strangers on it would send every one of them every search; it answers from
/// its own table — its neighbours are all there — or not at all.
const PATH_REQUEST_FORWARD_NEIGHBOURS: usize = 32;

/// Size of the recently-seen-frame dedup window (origin + msg_id). Bounds the
/// memory of the replay / fan-out guard; oldest entries evicted FIFO. A short
/// flood/replay window, NOT the durable layer's long-term reconciliation.
const SEEN_FRAMES_CAP: usize = 4096;

/// Initial TTL of a reactive PathRequest flood (R3): bounds both the flood radius and how many hops
/// a discovered route may be. Media/mesh relay is meant to be shallow, so a small cap keeps the flood
/// cheap. See docs/decisions/omni-network-model.md (D6).
const PATH_REQUEST_DEFAULT_HOP_LIMIT: u8 = 4;

/// How long `dial` waits for a PathReply to fill the route after flooding a PathRequest, before
/// giving up (and falling through to "no path"). Bounded so a dial never hangs on discovery.
const PATH_REQUEST_TIMEOUT: Duration = Duration::from_millis(2500);

/// How long a PathRequest we sent or relayed still accepts replies: the origin's wait plus the
/// time a late reply takes back over the relays.
const PATH_REPLY_WINDOW: Duration = Duration::from_secs(5);

/// Most PathRequests remembered as awaiting replies (own and relayed); the oldest goes first.
const MAX_PENDING_PATH_REQUESTS: usize = 1024;

/// Longest TTL an announce may claim for itself (route and replay window alike).
const MAX_ANNOUNCE_TTL_SECONDS: u32 = 600;

/// Most peers the address book learns from announces. Endpoints injected out-of-band (rendezvous,
/// relays the user added) are never evicted for announce-learned ones; among those, the stalest
/// announce goes first.
const MAX_PEER_BOOK_ENTRIES: usize = 4096;

/// The first pause before a path request is sent again, doubled each time.
const PATH_REQUEST_AGAIN: Duration = Duration::from_millis(400);

/// Most sought peers one new neighbour is asked for (`Network::seek`). Asked twice, they still leave
/// room in what it admits from us (`PATH_CONTROL_RATE_MAX`).
const SOUGHT_AT_ONCE: usize = 24;

/// Poll cadence while waiting for the discovered route to appear in the path table.
const PATH_REQUEST_POLL: Duration = Duration::from_millis(50);

/// Sliding window + cap for path-control frames (PathRequest + PathReply) ACCEPTED from one verified
/// neighbour (R3 anti-eclipse/DoS). A verified neighbour is only a route candidate, not trusted: a
/// malicious one could spam distinct-nonce requests (amplified by re-broadcast) or bogus replies
/// (path_table pollution). Capping per arrival neighbour bounds both without hurting honest use —
/// real discovery is a handful of frames per dial. Generous so bursts of legit traffic pass.
const PATH_CONTROL_RATE_WINDOW: Duration = Duration::from_secs(10);
const PATH_CONTROL_RATE_MAX: u32 = 64;

/// Global cap on durable frames a node holds (own + store-and-forward for others).
/// Bounds memory against the S&F amplification the durable ADR warns about.
const MAX_DURABLE_FRAMES: usize = 8192;
/// Per-`from` cap on stored durable frames, so one source can't monopolise the
/// global budget (fairness — extends TM-005/008 to the durable layer).
const MAX_DURABLE_FRAMES_PER_SOURCE: usize = 512;
/// How long a frame the store had no room for is not asked for again (`durable_refused`). Asked for at
/// every reconcile, it came whole each time only to be dropped.
const REFUSED_ASKED_AGAIN_AFTER: Duration = Duration::from_secs(30 * 60);
/// A held frame offered to a peer this many times, with nothing about it changed, is offered ever more seldom: from
/// [`SAME_OFFER_PAUSE_MIN`], twice as long each time, to [`SAME_OFFER_PAUSE_MAX`].
const SAME_OFFER_AT_ONCE: u32 = 3;
const SAME_OFFER_PAUSE_MIN: Duration = Duration::from_secs(60);
const SAME_OFFER_PAUSE_MAX: Duration = Duration::from_secs(10 * 60);
/// How many handled frames are remembered past their place in the store (`durable_done`).
const MAX_DURABLE_DONE: usize = 4 * MAX_DURABLE_FRAMES;
/// How long a feed's last frame past its time is remembered: from it our mark goes on after a restart.
const FEED_FLOOR_KEPT_SECS: u64 = 30 * 24 * 60 * 60;
/// How many durable frames may be on their way through the app at once (see `durable_in_flight`).
const DURABLE_IN_FLIGHT_MAX: usize = 4096;

/// A held frame offered to a neighbour, and how often it went while nothing about it changed.
struct SentOffer {
    /// The frame, the neighbour's mark of its feed and what the neighbour wants.
    fingerprint: u64,
    times: u32,
    at: Instant,
}

impl SentOffer {
    /// How long the frame waits before it is offered once more.
    fn pause(&self) -> Duration {
        match self.times.checked_sub(SAME_OFFER_AT_ONCE) {
            None => Duration::ZERO,
            Some(more) => (SAME_OFFER_PAUSE_MIN * 2u32.pow(more.min(8))).min(SAME_OFFER_PAUSE_MAX),
        }
    }
}

/// A durable frame handed to the app and not settled yet — handled, or given up on. Dropped, it is
/// settled: a frame cannot keep its place in [`DURABLE_IN_FLIGHT_MAX`] whatever becomes of it on the
/// way (a queue it waits in, a pause before it is offered again, an answer never given).
pub struct DurableInFlight(Arc<std::sync::atomic::AtomicUsize>, Arc<tokio::sync::Notify>);

impl Drop for DurableInFlight {
    fn drop(&mut self) {
        let before = self.0.try_update(std::sync::atomic::Ordering::Relaxed, std::sync::atomic::Ordering::Relaxed, |frames| {
            Some(frames.saturating_sub(1))
        });
        if before == Ok(DURABLE_IN_FLIGHT_MAX) {
            self.1.notify_one();
        }
    }
}
/// Longest a durable frame lives, counted from its origin's send time; a frame's own `ttl_secs` can
/// only shorten it. Before, every holder restarted the frame's `ttl_secs` on arrival, so a frame
/// lived as long as holders kept handing it on, with whatever TTL its sender wrote (V-05).
const MAX_DURABLE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// How far a sender's clock may run ahead of ours before its durable frame is refused as dated in
/// the future (it would otherwise outlive the cap above by that much).
const DURABLE_CLOCK_SKEW_SECS: u64 = 10 * 60;

/// Seconds since the unix epoch (0 if the clock is before it).
pub(crate) fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Room in the address book for an announce-learned record of `dest` (V-07): always for a peer
/// already there; otherwise, when full, the announce-learned record with the stalest announce is
/// dropped. Records injected out-of-band are never dropped for it; with only those left, false.
fn admit_peer_book_entry(book: &mut HashMap<NodeAddress, PeerRecord>, dest: &NodeAddress) -> bool {
    if book.contains_key(dest) || book.len() < MAX_PEER_BOOK_ENTRIES {
        return true;
    }
    let stalest = book
        .iter()
        .filter(|(_, record)| record.announce_timestamp > 0)
        .min_by_key(|(_, record)| record.announce_timestamp)
        .map(|(addr, _)| *addr);
    match stalest {
        Some(addr) => {
            book.remove(&addr);
            true
        }
        None => false,
    }
}

/// Blinded interest in group destination `dest`, as `from` advertises it to `to` in an
/// anti-entropy HAVE: `blake3("omni.ae.interest|" ‖ dest ‖ from ‖ to)[..20]`. Only a node that
/// knows `dest` (a member) can recognise it; it differs for every pair. See
/// `Network::own_interests_for`.
fn interest_token(dest: &NodeAddress, from: &NodeAddress, to: &NodeAddress) -> NodeAddress {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"omni.ae.interest|");
    hasher.update(dest.as_bytes());
    hasher.update(from.as_bytes());
    hasher.update(to.as_bytes());
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&hasher.finalize().as_bytes()[..20]);
    NodeAddress::from_bytes(bytes)
}

/// How long `frame` has left at `now_unix`: from its send time, at most `MAX_DURABLE_TTL_SECS`.
/// Zero for a frame dated in the future beyond the allowed skew.
fn durable_lifetime(frame: &DurableDataFrame, now_unix: u64) -> Duration {
    if frame.sent_at_unix_secs > now_unix.saturating_add(DURABLE_CLOCK_SKEW_SECS) {
        return Duration::ZERO;
    }
    let ttl = u64::from(frame.ttl_secs).min(MAX_DURABLE_TTL_SECS);
    let expires = frame.sent_at_unix_secs.saturating_add(ttl);
    Duration::from_secs(expires.saturating_sub(now_unix))
}

/// After coordinating a hole-punch, how long to let the relay's `PunchSync` reach both
/// sides + both probes open the pinholes before the direct dial. P2 auto-upgrade.
const PUNCH_PROBE_GRACE: Duration = Duration::from_millis(200);

/// Which side dials in a coordinated hole-punch. QUIC has no symmetric simultaneous-open, so
/// exactly ONE side dials; the other only probes (its pinhole is what lets the dialer's Initial
/// through). See [`decide_punch_role`] + docs/decisions/mesh-hole-punching.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PunchRole {
    Dialer,
    Listener,
}

/// How our side's NAT maps outgoing flows, as STUN classified it. The app knows it (its STUN
/// consensus, the peer's beacon) and the network asks through [`Network::set_nat_facts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NatMapping {
    #[default]
    Unknown,
    /// The same public port towards everyone (a public address, a cone NAT): the port a relay saw
    /// is the one a peer can aim at.
    Stable,
    /// A new public port per destination (a symmetric NAT): the port a relay saw is good only
    /// towards the relay. The IP is still right.
    PerDestination,
}

/// The two sides' NAT mappings for one punch: ours and the peer's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PunchNat {
    pub own: NatMapping,
    pub peer: NatMapping,
}

/// The app's answer to «what NATs are we and this peer behind».
pub type NatFacts = Arc<dyn Fn(&NodeAddress) -> PunchNat + Send + Sync>;

/// The role in a punch, from both NATs, or `None` when it cannot work.
///
/// - Our mapping is per destination and theirs is not: we dial. Our dial leaves through a fresh
///   port, but it lands on their stable one, the port the relay saw.
/// - Theirs is per destination and ours is not: we listen. Their port as the relay saw it is wrong
///   for us, so a dial there is lost; our probe towards their IP is what lets their dial in (a NAT
///   that filters by address passes it, one that filters by address and port does not).
/// - Both per destination: neither side knows a port the other will use. No punch.
/// - Otherwise both ports are right: the lower address dials.
///
/// Both sides read the same facts (each its own STUN, the other's beacon), so they agree on roles;
/// a stale beacon may make both dial or both listen once, and the next attempt reads fresher facts.
fn plan_punch(local: &NodeAddress, peer: &NodeAddress, nat: PunchNat) -> Option<PunchRole> {
    match (nat.own, nat.peer) {
        (NatMapping::PerDestination, NatMapping::PerDestination) => None,
        (NatMapping::PerDestination, _) => Some(PunchRole::Dialer),
        (_, NatMapping::PerDestination) => Some(PunchRole::Listener),
        _ => Some(decide_punch_role(local, peer)),
    }
}

/// The first pause after a punch that did not give a direct link, doubled after each next one.
const PUNCH_RETRY_FIRST: Duration = Duration::from_secs(30);
/// The longest pause between punches of one peer. A peer whose NAT will not open is asked again
/// this often, not every sweep (every announce interval, to every neighbour).
const PUNCH_RETRY_MAX: Duration = Duration::from_secs(30 * 60);

/// Punches of one peer since its last direct link: how many, and when the next may go.
struct PunchRetry {
    tries: u32,
    next: Instant,
}

impl PunchRetry {
    fn pause_after(tries: u32) -> Duration {
        PUNCH_RETRY_FIRST
            .saturating_mul(1u32 << tries.saturating_sub(1).min(16))
            .min(PUNCH_RETRY_MAX)
    }
}

/// Hole-punch attempts a `PunchSync` may have under way at once: each is a connection to an endpoint
/// another node named.
const PUNCH_ATTEMPTS_AT_ONCE: usize = 8;

/// How soon the same LAN addresses of a relayed peer are dialed again (`punch_upgrade_peer`). Two homes
/// on the same private range are common, and the peer's address in ours then belongs to nobody or to
/// another machine; without a pause every sweep spent a silent attempt on it.
const SAME_SEGMENT_RETRY: Duration = Duration::from_secs(120);

/// One hole-punch attempt under way, counted in `Network::punch_attempts` until dropped.
struct PunchAttempt(Arc<std::sync::atomic::AtomicUsize>);

impl PunchAttempt {
    fn start(count: &Arc<std::sync::atomic::AtomicUsize>) -> Option<Self> {
        use std::sync::atomic::Ordering;
        count
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |now| (now < PUNCH_ATTEMPTS_AT_ONCE).then_some(now + 1))
            .ok()
            .map(|_| PunchAttempt(Arc::clone(count)))
    }
}

impl Drop for PunchAttempt {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Elect the single hole-punch dialer deterministically: the **lower `NodeAddress` dials**, the
/// other listens. Pure + symmetric — both peers derive the same verdict from the same address pair,
/// so two sides that independently coordinate the same punch never both dial (which QUIC can't do).
fn decide_punch_role(local: &NodeAddress, peer: &NodeAddress) -> PunchRole {
    if local < peer {
        PunchRole::Dialer
    } else {
        PunchRole::Listener
    }
}

/// Friend-proxy (Axis 2) per-origin anti-abuse: even a consented friend caps how many frames it
/// carries for one origin per window — a consented peer still can't turn us into a flood amplifier.
const FRIEND_RELAY_WINDOW_MS: u64 = 60_000;
const FRIEND_RELAY_MAX_CARRIES_PER_WINDOW: usize = 600;

/// Friend-exit (Axis 2, Phase D1) per-origin anti-abuse. A proxy moves many bytes, so there is NO
/// speed cap by default (the owner may set one per exit); instead the NEW-destination rate is
/// bounded — a consented peer still can't turn our uplink into an open proxy. Repeats of a
/// destination inside the window are free. The owner's cap is a SPEED (Mbit/s): a token bucket per
/// origin at that rate, with a burst of about one second. See
/// docs/decisions/friend-proxy-by-consent.md (Phase D1).
const FRIEND_EXIT_WINDOW_MS: u64 = 60_000;
/// How many new destinations one origin may open per window (a browser's many hosts included).
const FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW: usize = 512;

/// How one friend-exit admission ended. `Wait` asks the caller to sleep that long and ask again: a
/// chunk over the owner's speed budget paces the stream instead of cutting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendExitAdmission {
    Allow,
    Wait(std::time::Duration),
    Reject,
}

/// Per-origin friend-exit accounting: which destinations were opened within the window (for the
/// new-destination rate) and a token bucket carrying the owner's speed cap. Only an OPEN (0 bytes)
/// touches the destination rate; per-chunk byte admissions use the bucket alone, so an established
/// stream that went idle is never "new" again. The bucket refills on the injected (monotonic) clock.
/// See friend-proxy-by-consent.md (Phase D1).
#[derive(Default)]
struct FriendExitWindow {
    /// (destination-key → last-seen ms) within the window; receives an entry only when it was new.
    destinations: HashMap<Vec<u8>, u64>,
    /// Bytes the owner's speed cap still allows; capped at about one second of the rate.
    tokens: u64,
    /// When the bucket was last refilled (ms, the injected monotonic clock).
    last_refill_ms: u64,
    initialized: bool,
}

impl FriendExitWindow {
    /// Forget destinations not seen in the window, so the map stays bounded by the rate.
    fn purge_destinations(&mut self, window_start: u64) {
        self.destinations.retain(|_, seen| *seen >= window_start);
    }

    /// Refill the bucket to `now_ms` at `rate` bytes per second (no-op for no cap).
    fn refill(&mut self, now_ms: u64, rate: u64) {
        if rate == 0 {
            return;
        }
        if !self.initialized {
            self.initialized = true;
            self.tokens = rate;
            self.last_refill_ms = now_ms;
            return;
        }
        if now_ms <= self.last_refill_ms {
            return;
        }
        let elapsed = now_ms - self.last_refill_ms;
        let added = (u128::from(elapsed) * u128::from(rate) / 1_000) as u64;
        self.tokens = self.tokens.saturating_add(added).min(rate);
        self.last_refill_ms = now_ms;
    }
}

/// Mesh probes for hops without transport liveness and for peers reached through a relay.
/// QUIC and TCP have their own keepalive and report connection loss to the mesh.
const LIVENESS_TICK: Duration = Duration::from_secs(4);
const LIVENESS_PING_AFTER: Duration = Duration::from_secs(5);
const LIVENESS_DEAD_AFTER: Duration = Duration::from_secs(17);
/// A peer that comes back over a NEW direct connection while an older one is still on record has
/// most likely restarted — its old connection is dead, but nothing tells us so (a crashed process
/// sends no close), and the path-ranking tie-break may keep choosing it. So the older direct paths
/// are pinged at once and pruned on the next liveness tick if they stayed silent this long after
/// the ping, instead of carrying frames into nowhere until `LIVENESS_DEAD_AFTER`. A live spare
/// (simultaneous open) answers and stays. See docs/bugs/receipt-after-restart-fails-to-decrypt.md.
const SUPERSEDED_PROBE_WINDOW: Duration = Duration::from_secs(2);
/// R1a fail-back window: how long a direct-UDP path stays demoted below the direct-TCP listener after a
/// delivery failure over it. Long enough to ride out a sustained mobile UDP cut, short enough that a
/// UDP path that recovers (network change / roam) climbs back to preferred without a restart.
const UDP_DEMOTE_DURATION: Duration = Duration::from_secs(120);

/// End-to-end liveness for a peer reached ONLY over a relay. The per-neighbour `LIVENESS_*` above
/// only proves the RELAY neighbour, so a relay-reached peer that dies is never detected — it reads as
/// "online via relay" until its route TTL (the bug in docs/bugs/relay-presence-false-online-dead-peer.md).
/// We send a ROUTED `PeerPing` to such a peer when it's been end-to-end-quiet for `LIVENESS_PING_AFTER`
/// (it answers with a routed `PeerPong`), and prune its relay paths (+ `peer_down`) once it's been
/// silent past `RELAY_PEER_DEAD_AFTER` (a few missed probes; larger than `LIVENESS_DEAD_AFTER` to absorb
/// the relay round-trip). A peer with a Direct path is covered by neighbour liveness and never probed
/// here. `PEER_PING_HOP_LIMIT` bounds how far a probe/reply is forwarded (mesh relay is shallow).
const RELAY_PEER_DEAD_AFTER: Duration = Duration::from_secs(25);
const PEER_PING_HOP_LIMIT: u8 = 6;
/// How many probes to a relay-only peer are remembered (one per `LIVENESS_TICK`: ~20 s of answers
/// may still come back — inside `RELAY_PEER_DEAD_AFTER`).
const PEER_PING_REMEMBERED: usize = 5;

/// When `frame` expires in UNIX seconds: its send time plus its ttl, capped like
/// [`durable_lifetime`]. Eviction orders by this, not by the `Instant` derived from it, so a
/// frame dated in the same second keeps its arrival order even when the clock ticks between
/// sends.
fn durable_expiry_unix(frame: &DurableDataFrame) -> u64 {
    let ttl = u64::from(frame.ttl_secs).min(MAX_DURABLE_TTL_SECS);
    frame.sent_at_unix_secs.saturating_add(ttl)
}

/// A held durable frame with what expiry and eviction need.
struct HeldFrame {
    frame: DurableDataFrame,
    /// When the frame expires as an `Instant`, for GC.
    expires_at: Instant,
    /// Expiry in UNIX seconds (`sent_at + min(ttl, MAX_DURABLE_TTL_SECS)`) — the eviction order.
    expiry_unix: u64,
    /// Monotonic insertion counter — the tie-breaker among frames expiring in the same second.
    arrival: u64,
    /// Whether this node needs the frame itself (our own, addressed to us, or of a group we are
    /// in) — the rest we only carry for others.
    needed: bool,
}

/// Bounded durable-frame store with TTL expiry + global/per-source caps. Keyed by
/// `(feed, seq)`. `now` and `now_unix` are injected (not read from the clock) so TTL is unit-
/// testable. Frames reach it verified (signed by `from`, feed owned by `from`), so the per-source
/// quota counts real senders. Holds others' frames for store-and-forward + our own for delivery +
/// dedup; bounds memory against flooding. См. mesh-durable-delivery.md §DoS.
#[derive(Default)]
struct DurableStore {
    frames: HashMap<(FeedId, u64), HeldFrame>,
    /// Those dropped at their time, with it in UNIX seconds, until `settle_expired_durable` takes them.
    expired: Vec<((FeedId, u64), u64)>,
    /// Arrival counter handed to each newly stored frame; strictly increasing within this store.
    next_arrival: u64,
}

impl DurableStore {
    fn new() -> Self {
        Self::default()
    }

    /// GC expired entries, then admit `frame` if new and within both caps.
    /// Returns true iff newly stored (false = duplicate / expired-on-arrival /
    /// over the global or per-source cap → dropped).
    ///
    /// The caps keep a source from flooding us with frames we only CARRY. A frame this node needs
    /// itself (`needed`: our own, addressed to us, or for a group we are in) is never refused for
    /// them: a full budget makes room by dropping that source's OLDEST frame instead, so the
    /// source stays bounded and its newest frame gets in. Refusing was a silent black hole —
    /// `send_durable` still said Ok — and it filled up for real: a device that once copied
    /// messages every 15 s to two unreachable own devices held ~7000 of its own 7-day frames, and
    /// the PC carrying them for it had its quota for that device full too; from then on every new
    /// group message and call invite of that device reached no one (live 2026-10-10,
    /// docs/bugs/full-durable-quota-swallowed-group-traffic.md).
    fn insert(
        &mut self,
        frame: DurableDataFrame,
        now: Instant,
        now_unix: u64,
        total_cap: usize,
        per_source_cap: usize,
        needed: bool,
    ) -> bool {
        self.gc(now);
        let key = (frame.feed_id, frame.seq);
        if self.frames.contains_key(&key) {
            return false; // dedup — already held
        }
        let expires_at = now
            .checked_add(durable_lifetime(&frame, now_unix))
            .unwrap_or(now);
        if expires_at <= now {
            return false; // ttl 0 / expired on arrival — don't hold
        }
        let from = frame.from;
        // A frame we need makes room in a full budget from its source's own first, else from what we
        // only carry: the frames of the source that holds the most of those. Only from its own source,
        // keys anyone can make filled the budget — sixteen of them, 512 frames each — and a contact's
        // frame to us found no room at all (blind audit 2026-11-11, I1).
        if self.frames.len() >= total_cap
            && !(needed && (self.evict_oldest_from(from) || self.evict_oldest_carried_of_the_largest_source()))
        {
            return false; // global budget full
        }
        let from_count = self.frames.values().filter(|held| held.frame.from == from).count();
        if from_count >= per_source_cap && !(needed && self.evict_oldest_from(from)) {
            return false; // this source's quota is full
        }
        let expiry_unix = durable_expiry_unix(&frame);
        let arrival = self.next_arrival;
        self.next_arrival += 1;
        self.frames.insert(
            key,
            HeldFrame {
                frame,
                expires_at,
                expiry_unix,
                arrival,
                needed,
            },
        );
        true
    }

    /// Drop the oldest frame we only carry of the source that holds the most of those. False when we
    /// carry nothing for anyone. Oldest = earliest expiry in UNIX seconds; ties go to the frame that
    /// arrived first.
    fn evict_oldest_carried_of_the_largest_source(&mut self) -> bool {
        let mut carried: HashMap<NodeAddress, usize> = HashMap::new();
        for held in self.frames.values() {
            if !held.needed {
                *carried.entry(held.frame.from).or_default() += 1;
            }
        }
        let Some((largest, _)) = carried.into_iter().max_by_key(|(_, count)| *count) else {
            return false;
        };
        let oldest = self
            .frames
            .iter()
            .filter(|(_, held)| !held.needed && held.frame.from == largest)
            .min_by_key(|(_, held)| (held.expiry_unix, held.arrival))
            .map(|(key, _)| *key);
        oldest.is_some_and(|key| self.frames.remove(&key).is_some())
    }

    /// Drop the frame of `from` that expires first — with one TTL for all, the oldest — among those we
    /// only carry, and only when there are none among those we need. Oldest = earliest expiry in UNIX
    /// seconds; ties go to the frame that arrived first. False when `from` holds nothing here.
    ///
    /// Carried first: oldest of all, a node's frames to us were the first to go while its frames for
    /// others filled its quota here. A frame to us was handed to the app and dropped before the app
    /// was done, so its "handled" mark found no frame, was not kept, and the holder offered the same
    /// frames again after every restart — 328 of them each time (live 2026-12-21,
    /// docs/bugs/durable-frames-to-us-pushed-out-by-carried-ones.md).
    fn evict_oldest_from(&mut self, from: NodeAddress) -> bool {
        let oldest = self
            .frames
            .iter()
            .filter(|(_, held)| held.frame.from == from)
            .min_by_key(|(_, held)| (held.needed, held.expiry_unix, held.arrival))
            .map(|(key, _)| *key);
        oldest.is_some_and(|key| self.frames.remove(&key).is_some())
    }

    /// Drop the 1:1 frames for `destination` that its own high-water covers: it has them, and has
    /// handled them (its mark stops below the first one it has not), so holding them on is only
    /// waste — the ADR's delivery-by-high-water GC. Only frames addressed to that very node: its
    /// mark says nothing for anyone else, and a group frame is for every member. A node that lies
    /// about its marks loses only its own mail. Our reconcile marks stay, so another holder's
    /// copy is not fetched back.
    fn drop_delivered_to(&mut self, destination: &NodeAddress, marks: &ReconcileState) {
        self.frames
            .retain(|(feed, seq), held| held.frame.to != *destination || *seq > marks.high_water(feed));
    }

    /// Drop entries whose TTL has elapsed at `now`; they are told of in `expired`.
    fn gc(&mut self, now: Instant) {
        let expired = &mut self.expired;
        self.frames.retain(|key, held| {
            let lives = held.expires_at > now;
            if !lives {
                expired.push((*key, held.expiry_unix));
            }
            lives
        });
    }

    #[cfg(test)]
    fn contains(&self, key: &(FeedId, u64)) -> bool {
        self.frames.contains_key(key)
    }

    fn get(&self, key: &(FeedId, u64)) -> Option<&DurableDataFrame> {
        self.frames.get(key).map(|held| &held.frame)
    }

    fn frames(&self) -> impl Iterator<Item = &DurableDataFrame> {
        self.frames.values().map(|held| &held.frame)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.frames.len()
    }
}

/// What we remember about a peer after verifying its signed announce:
/// the pubkey (for reference / future use) and where to dial it.
#[derive(Debug, Clone)]
struct PeerRecord {
    // `Some` from a verified announce; `None` for an endpoint injected out-of-band (e.g.
    // serverless rendezvous, where we know the NodeAddress + endpoint but not the raw
    // pubkey — dial verifies identity by challenge against the NodeAddress anyway).
    #[allow(dead_code)] // retained for diagnostics + future trust checks
    pubkey: Option<VerifyingKey>,
    advertised_addresses: Vec<SocketAddr>,
    /// The peer's signed announce `capabilities` bitfield (e.g. `ANNOUNCE_CAP_DHT_PROXY`); 0 for an
    /// out-of-band-injected endpoint (rendezvous) where we have no verified announce. Drives role-based
    /// proxy selection (`peer_advertises_dht_proxy`). See docs/decisions/dht-over-peer.md.
    capabilities: u8,
    /// The port of the peer's TCP listener from its signed announce (0 = none or unknown).
    tcp_listen_port: u16,
    /// The announce came straight from the peer (hop 0), not forwarded by a relay, so its advertised
    /// LAN addresses are the peer's own (`lan_tcp_listener`).
    heard_direct: bool,
    /// Signed timestamp (unix ms) of the announce this record came from; 0 for an endpoint injected
    /// out-of-band. An older announce does not overwrite a newer one (V-07: a replayed announce put
    /// back addresses the peer had left).
    announce_timestamp: i64,
}

/// Role of an in-flight challenge we are awaiting a response to, keyed by
/// the neighbor (QUIC connection) it was sent over.
enum ChallengeRole {
    /// The dialer commits the path after receiving the proven identity.
    Dialer {
        waker: Option<oneshot::Sender<Result<NodeAddress, NetworkError>>>,
    },
    /// We are the responder challenging the dialer back (mutual auth). On
    /// success we synthesize an incoming Link and hand it to `accept`.
    Responder,
}

/// Receiver halves of a freshly-verified Link's inbound channels: the
/// reliable frame plane (chat/data) and the unreliable datagram plane (media).
struct VerifiedLinkChannels {
    inbox_rx: mpsc::Receiver<Vec<u8>>,
    datagram_rx: mpsc::Receiver<Vec<u8>>,
}

/// An identity challenge we sent and are awaiting the matching response for.
struct OutboundChallenge {
    nonce: [u8; CHALLENGE_NONCE_BYTES],
    /// NodeAddress the responder must prove control of.
    expected: NodeAddress,
    role: ChallengeRole,
    observed: Option<ObservedAddressFrame>,
    have: Option<AntiEntropyHaveFrame>,
    dial_back: Option<DialBackRequestFrame>,
}

/// Owns an adopted connection until its verified path is committed.
struct AdoptedDialGuard {
    challenges: Arc<SyncMutex<HashMap<NeighborId, OutboundChallenge>>>,
    pending_data: Arc<SyncMutex<PendingDataFrames>>,
    iface: InterfaceHandle,
    neighbor: NeighborId,
    nonce: [u8; CHALLENGE_NONCE_BYTES],
    armed: bool,
}

impl Drop for AdoptedDialGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut challenges = self.challenges.lock();
        if let Some(challenge) = challenges.get(&self.neighbor) {
            if challenge.nonce != self.nonce {
                return;
            }
            challenges.remove(&self.neighbor);
            self.pending_data.lock().remove(&self.neighbor);
        }
        self.iface.close_neighbor(&self.neighbor);
    }
}

type DialWork = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
type DialSpawner = Box<dyn Fn(DialWork) + Send + Sync>;
type UdpUpgradeRequest = (NodeAddress, tokio::time::Instant, (u64, u64));

const TCP_LISTENER_HINT_LIMIT: usize = 256;
const TCP_LISTENER_HINT_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Verified discovery hints shared by mesh instances within one active profile.
#[derive(Clone, Debug, Default)]
pub struct TcpListenerHints(Arc<SyncMutex<HashMap<NodeAddress, (SocketAddr, Instant)>>>);

impl TcpListenerHints {
    fn remember(&self, peer: NodeAddress, listener: SocketAddr, now: Instant) {
        let mut hints = self.0.lock();
        hints.retain(|_, (_, seen)| now.saturating_duration_since(*seen) < TCP_LISTENER_HINT_TTL);
        if hints.len() == TCP_LISTENER_HINT_LIMIT && !hints.contains_key(&peer) {
            if let Some(oldest) = hints.iter().min_by_key(|(_, (_, seen))| *seen).map(|(peer, _)| *peer) {
                hints.remove(&oldest);
            }
        }
        hints.insert(peer, (listener, now));
    }

    fn listener(&self, peer: &NodeAddress, now: Instant) -> Option<SocketAddr> {
        let (listener, seen) = self.0.lock().get(peer).copied()?;
        (now.saturating_duration_since(seen) < TCP_LISTENER_HINT_TTL).then_some(listener)
    }
}
struct VerifiedHop {
    peer: NodeAddress,
    neighbor: NeighborId,
    iface: InterfaceHandle,
    have: Option<AntiEntropyHaveFrame>,
}

/// Per-neighbor buffer of pre-verification Data frames (origin `NodeAddress` + payload).
type PendingDataFrames = HashMap<NeighborId, Vec<(NodeAddress, Vec<u8>)>>;
/// In-flight DHT-over-peer requests: `req_id` → completion channel for the awaiting requester.
type DhtProxyPending = HashMap<u64, oneshot::Sender<(bool, Vec<u8>)>>;

/// Top-level networking orchestrator.
/// The transport of OUR hops — from this node to the next one, a relay or the contact (owner,
/// 2026-10-11). `Tcp`: the TLS-over-TCP hop ([`InterfaceKind::Tcp`]) only — no raw UDP dial, no
/// punch, no climb. `Quic`: QUIC/UDP only — no TCP hop. `Auto`: both, QUIC preferred. What the
/// next node does onwards is its own setting. See docs/decisions/connection-quality-ladder.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransportPreference {
    Auto = 0,
    Tcp = 1,
    Quic = 2,
}

/// External TCP listener reachability for the current candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum TcpListenerStatus {
    Off,
    Checking,
    Closed,
    Open { address: SocketAddr },
}

struct TcpReachabilityProbe {
    nonce: u64,
    verifier: NeighborId,
    deadline: Instant,
    valid_for: Duration,
}

enum TcpReachabilityVerdict {
    OpenUntil(Instant),
    Closed,
}

#[derive(Default)]
struct TcpReachability {
    listener_port: u16,
    mapped: Option<SocketAddr>,
    manual: Option<SocketAddr>,
    pending: Option<TcpReachabilityProbe>,
    verdict: Option<TcpReachabilityVerdict>,
}

impl TcpReachability {
    fn candidate(&self) -> Option<SocketAddr> {
        self.mapped.or(self.manual).filter(|_| self.listener_port != 0)
    }

    fn invalidate(&mut self) {
        self.pending = None;
        self.verdict = None;
    }

    fn expire(&mut self, now: Instant) {
        if self.pending.as_ref().is_some_and(|probe| now >= probe.deadline) {
            self.abandon_probe();
        }
        if matches!(self.verdict, Some(TcpReachabilityVerdict::OpenUntil(until)) if now >= until) {
            self.verdict = None;
        }
    }

    fn abandon_probe(&mut self) {
        self.pending = None;
        if matches!(self.verdict, Some(TcpReachabilityVerdict::OpenUntil(_))) {
            self.verdict = None;
        }
    }

    fn status(&mut self, now: Instant) -> TcpListenerStatus {
        self.expire(now);
        match (self.candidate(), &self.verdict) {
            (None, _) => TcpListenerStatus::Off,
            (Some(_), None) => TcpListenerStatus::Checking,
            (Some(_), Some(TcpReachabilityVerdict::Closed)) => TcpListenerStatus::Closed,
            (Some(address), Some(TcpReachabilityVerdict::OpenUntil(_))) => TcpListenerStatus::Open { address },
        }
    }

    fn record_result(&mut self, res: TcpReachabilityResultFrame, verifier: &NeighborId, now: Instant) {
        self.expire(now);
        let Some(probe) = self.pending.as_ref() else {
            return;
        };
        if probe.nonce == res.nonce && &probe.verifier == verifier {
            self.verdict = if res.reachable {
                now.checked_add(probe.valid_for).map(TcpReachabilityVerdict::OpenUntil)
            } else {
                Some(TcpReachabilityVerdict::Closed)
            };
            self.pending = None;
        }
    }
}

pub struct Network {
    identity: SigningKey,
    local_address: NodeAddress,
    interfaces: Vec<InterfaceHandle>,
    /// Soft-state reachability for **Phase β multi-hop routing** (next-hop, cost,
    /// TTL). Populated from announces; читается multi-hop форвардом
    /// (`decide_data_forward`).
    path_table: Arc<PathTable>,
    /// Phase β: пересылаем ли мы Data-кадры **не нам** дальше по next-hop
    /// (relay для mesh'а). Cheap-forwarding tier из product-vision — мелкие
    /// chat/control кадры; default ON. Bounded hop_limit'ом; per-source квоты —
    /// follow-up (durable-delivery DoS, см. ADR mesh-durable-delivery.md).
    relay_enabled: bool,
    /// Address book: verified-announce identities → where to dial them.
    peer_book: Arc<SyncMutex<HashMap<NodeAddress, PeerRecord>>>,
    /// One dial at a time per destination (see [`Network::dial`]): a second dial waits for the first
    /// and then takes the connection it made. An entry lives while someone holds or waits for it.
    dial_turns: SyncMutex<HashMap<NodeAddress, Arc<DialTurn>>>,
    /// The peers we want a way to ([`Network::seek`]): each new neighbour is asked for them at once.
    sought: SyncMutex<Vec<NodeAddress>>,
    /// A neighbour answered with a way to a sought peer that has no link (`next_found_way`).
    found_ways_tx: mpsc::UnboundedSender<NodeAddress>,
    found_ways_rx: AsyncMutex<mpsc::UnboundedReceiver<NodeAddress>>,
    /// Hole-punch attempts a `PunchSync` started that are still under way ([`PUNCH_ATTEMPTS_AT_ONCE`]).
    punch_attempts: Arc<std::sync::atomic::AtomicUsize>,
    /// The same-segment dials of relayed peers (`punch_upgrade_peer`): which addresses of each peer were
    /// tried and when. The same addresses are tried again only after `SAME_SEGMENT_RETRY`; a peer that
    /// announces others is tried at once. Entries older than that are dropped on each new attempt.
    same_segment_tried: SyncMutex<HashMap<NodeAddress, (Vec<SocketAddr>, Instant)>>,
    /// Punches asked for each relayed peer since its last direct link (`punch_upgrade_peer`).
    punch_retries: SyncMutex<HashMap<NodeAddress, PunchRetry>>,
    /// Where the punch reads both sides' NAT mappings; `None` — not known, the lower address dials.
    nat_facts: SyncMutex<Option<NatFacts>>,
    /// Inbound reliable-Data queues for active Links, keyed by the **end-peer
    /// identity** (`data.from` for inbound, `destination` for outbound) — NOT
    /// the arrival neighbor. Multi-hop: a frame from origin A relayed by
    /// neighbor B is delivered to the Link for A. Per-hop auth (the relay is a
    /// verified neighbor) gates injection; origin authenticity is the E2E
    /// layer's job (см. ADR mesh-multihop-identity-delivery.md).
    link_inboxes: Arc<SyncMutex<HashMap<NodeAddress, mpsc::Sender<Vec<u8>>>>>,
    /// Per-IDENTITY inbound datagram queues (unreliable media plane). Keyed by the peer
    /// NodeAddress like `link_inboxes` (R2): the datagram dispatcher parses the routing envelope
    /// (`MediaDatagram`) and delivers a media payload destined for us to the inbox of its logical
    /// source (`from`) — so a RELAYED media datagram reaches the right Link (the relay is not the
    /// source). Created alongside `link_inboxes` at verification; persists across path churn.
    link_datagram_inboxes: Arc<SyncMutex<HashMap<NodeAddress, mpsc::Sender<Vec<u8>>>>>,
    /// Neighbors whose identity we have verified via challenge-response, and
    /// the NodeAddress they proved. Gate for accepting their Data.
    verified_neighbors: Arc<SyncMutex<HashMap<NeighborId, NodeAddress>>>,
    /// Inbound bulk streams (attachment transfer), tagged with the peer identity that opened them.
    /// One entry per TRANSFER, not per packet — the queue only has to absorb concurrent offers.
    bulk_tx: mpsc::Sender<(NodeAddress, BulkStream)>,
    bulk_rx: Arc<AsyncMutex<mpsc::Receiver<(NodeAddress, BulkStream)>>>,
    /// Last time we received ANY frame from a verified neighbour. The liveness
    /// pump pings the quiet ones and prunes the long-silent ones (mesh
    /// ping-liveness — prompt link-DOWN). Set at verification, refreshed on every
    /// inbound frame, removed on prune. See `LIVENESS_*`.
    last_seen: Arc<SyncMutex<HashMap<NeighborId, Instant>>>,
    /// Older direct paths of a peer that just re-verified over a new connection, with the instant
    /// they were pinged. Settled by `superseded_plan`. See `SUPERSEDED_PROBE_WINDOW`.
    superseded_probes: SyncMutex<HashMap<NeighborId, Instant>>,
    /// End-to-end last-seen keyed by the PEER's own identity (NOT the path neighbour) — refreshed by a
    /// routed `PeerPong` from that peer or `Data` it originated, and seeded when a relay path to it is
    /// first registered. Drives relay-only-peer liveness: a relay-reached peer is never our path
    /// neighbour, so per-neighbour `last_seen` can't tell when it dies. "No entry" = alive by default
    /// (mirrors `liveness_plan`). See `RELAY_PEER_DEAD_AFTER` + docs/bugs/relay-presence-false-online-dead-peer.md.
    peer_last_seen: Arc<SyncMutex<HashMap<NodeAddress, Instant>>>,
    /// The nonce of the most-recent routed `PeerPing` we sent each relay-only peer. A `PeerPong`
    /// refreshes `peer_last_seen` ONLY if its nonce matches this — a stale / duplicate / relay-buffered
    /// pong (old nonce) must not re-seed liveness, which was the post-death flap. Mirrors the AutoNAT
    /// dial-back / PunchSync nonce gate. See docs/bugs/relay-presence-false-online-dead-peer.md.
    peer_ping_nonce: Arc<SyncMutex<HashMap<NodeAddress, u64>>>,
    /// The probes still in flight to each relay-only peer: (nonce, when sent), newest last, at most
    /// [`PEER_PING_REMEMBERED`]. See `note_peer_pong`.
    peer_ping_sent: Arc<SyncMutex<HashMap<NodeAddress, std::collections::VecDeque<(u64, Instant)>>>>,
    /// Challenges we have sent and are awaiting responses to, keyed by the
    /// neighbor the challenge went over.
    outbound_challenges: Arc<SyncMutex<HashMap<NeighborId, OutboundChallenge>>>,
    /// Data frames received from a neighbor before its mutual handshake
    /// completed. Drained into the Link inbox once the neighbor is verified;
    /// dropped if verification fails. See `MAX_PENDING_DATA_FRAMES`.
    pending_data: Arc<SyncMutex<PendingDataFrames>>,
    /// Origins for which we created an incoming multi-hop Link on-demand (peers
    /// we never dialed, whose Data reached us relayed by a verified neighbor),
    /// mapped to the relay that introduced each. Bounded per relay and
    /// globally (`MAX_MULTIHOP_ORIGINS_*`) to cap injection-spam — one bad relay
    /// can't exhaust the pool for everyone. An origin without a path left gives
    /// its place back.
    multihop_origins: Arc<SyncMutex<HashMap<NodeAddress, IntroducedBy>>>,
    /// Recently-seen frame identities (origin + msg_id) for mesh-level dedup —
    /// drops replays and duplicate multi-hop fan-out before deliver/forward.
    seen_frames: Arc<SyncMutex<SeenFrames>>,
    /// Recently-seen path-discovery requests, keyed by `(origin, nonce)` — process+forward each
    /// PathRequest once (the flood loop/dup guard). Separate window from `seen_frames` so a
    /// request nonce can't collide with a Data msg_id from the same origin (R3).
    seen_path_requests: Arc<SyncMutex<SeenFrames>>,
    /// PathRequests we sent or relayed, `(origin, nonce) → (target, when)`: a PathReply is taken
    /// only for one of them (V-07; before, any verified neighbour could push routes with unasked
    /// replies). Bounded by `MAX_PENDING_PATH_REQUESTS`, entries live `PATH_REPLY_WINDOW`.
    pending_path_requests: Arc<SyncMutex<HashMap<(NodeAddress, u64), (NodeAddress, Instant)>>>,
    /// Monotone source of PathRequest nonces, seeded from the wall clock so post-restart nonces
    /// don't collide with a still-cached pre-restart `(origin, nonce)` on some node (R3).
    path_request_seq: std::sync::atomic::AtomicU64,
    /// Per-neighbour sliding-window counter of accepted path-control frames (R3 anti-eclipse/DoS):
    /// `NeighborId → (window_start, count)`. Bounded by the (small) verified-neighbour count.
    path_control_quota: Arc<SyncMutex<HashMap<NeighborId, (Instant, u32)>>>,
    /// Reflexive-address reports from verified neighbours (NeighborId → the addr
    /// that neighbour saw us connect from). Aggregated by `infer_reflexive` to
    /// learn our external endpoint + NAT class without STUN. P1 / review §4.1A.
    reflexive_observations: Arc<SyncMutex<HashMap<NeighborId, SocketAddr>>>,
    /// Neighbours we are dialing back right now (`handle_dial_back_request`).
    dial_backs: Arc<SyncMutex<HashSet<NeighborId>>>,
    /// Per-peer transport path sets (PeerLink). Each peer's `Link` shares its
    /// `PathSet` so adding a better path silently upgrades the live Link's sends.
    /// P2 / docs/decisions/mesh-peer-link-multipath.md.
    peer_paths: Arc<SyncMutex<HashMap<NodeAddress, Arc<SyncMutex<PathSet>>>>>,
    /// AutoNAT reachability state (P2): are we directly dialable from outside?
    /// Confirmed when a verifier we asked dials our candidate address back and
    /// its `DialBackProbe` reaches us. Feeds the relay-vs-direct decision (no
    /// point advertising / preferring direct if nobody can dial us). Distinct
    /// from P1 reflexive (knowing the address) — this proves the address works.
    reachability: Arc<SyncMutex<ReachabilityTracker>>,
    /// Candidate, in-flight verifier, and verdict change together under one lock.
    tcp_reachability: SyncMutex<TcpReachability>,
    /// Durable-delivery store (P4): held DurableData frames keyed by `(feed, seq)`
    /// — ours to deliver-on-recv + others' to store-and-forward until the
    /// destination is reachable. In-memory for now; `omni-storage`-backed (survives
    /// restart) is a later increment. See mesh-durable-delivery.md.
    durable_store: Arc<SyncMutex<DurableStore>>,
    /// Which `(feed, seq)` we hold — drives anti-entropy high-water/offers.
    durable_reconcile: Arc<SyncMutex<ReconcileEngine>>,
    /// Frames the app has finished handling (`note_durable_handled`). For a frame addressed to us:
    /// only these are exported along with the frames held for others; re-imported, they restore our
    /// high-water so holders stop re-offering what we already have, while a frame that reached the
    /// network but not the app stays unmarked and is offered again after a restart. For a frame of
    /// a group we are in: the mark persists beside the frame (`restore_durable_handled`), so a
    /// restart hands the app only what it has not seen.
    durable_handled: SyncMutex<HashSet<(FeedId, u64)>>,
    /// Frames we only carry that the store had no room for, and when: not asked for again until
    /// [`REFUSED_ASKED_AGAIN_AFTER`]. Forgotten when what we need changes (a group joined, a contact
    /// approved): the frame may be ours to take now.
    durable_refused: SyncMutex<HashMap<(FeedId, u64), Instant>>,
    /// What each neighbour was offered, how many times and when: see [`SAME_OFFER_AT_ONCE`].
    last_offers: SyncMutex<HashMap<NeighborId, HashMap<(FeedId, u64), SentOffer>>>,
    #[cfg(test)]
    durable_turned_away: std::sync::atomic::AtomicUsize,
    /// Every frame the app has handled, with the UNIX second it expires at: remembered until then, also
    /// once the store let the frame go (a sender's quota is smaller than a busy week). Persisted, or a
    /// holder offered those frames again after every restart, and the app read them as a broken session
    /// (docs/bugs/durable-frames-to-us-pushed-out-by-carried-ones.md). No longer than the frame lives:
    /// a sender put back from an old copy uses its numbers again.
    durable_done: SyncMutex<HashMap<(FeedId, u64), u64>>,
    /// Frames of a group the app could not take yet and was no longer offered
    /// (`note_durable_given_up`): handed to it again once another frame of the same group is handled
    /// (`redeliver_given_up_to`) — its epoch may have come. Given up for the run, a group message that
    /// waited for missing commits was not handed over again when they came (blind audit 2026-11-13,
    /// pass 22). Bounded as the store is.
    durable_given_up: SyncMutex<HashSet<(FeedId, u64)>>,
    // Already stored but not yet handed to the app because all inbox slots were in use.
    durable_waiting: SyncMutex<std::collections::BTreeSet<(FeedId, u64)>>,
    /// Group subscriptions (G3): synthetic group destination → the member node
    /// addresses to gossip-push to. A durable frame addressed to a subscribed
    /// destination is delivered to OUR inbox (subscription-based delivery — no
    /// node owns the group address) and re-pushed once to linked members, so a
    /// group message reaches online members sub-second while anti-entropy stays
    /// the catch-all. См. docs/decisions/group-envelope-and-transport.md §2.
    group_subscriptions: Arc<SyncMutex<HashMap<NodeAddress, Vec<NodeAddress>>>>,
    /// The nodes the app trusts to carry its 1:1 frames — its own devices and its contacts' — once it
    /// has named them (`None` until then: every neighbour, as before). A 1:1 frame is offered only to
    /// its addressee, to a node that forwards our traffic, or to one of these: offered to every
    /// verified neighbour, it told any of them who writes to whom and when (maintainers' decision
    /// 2026-11-11, blind audit E7).
    durable_carriers: Arc<SyncMutex<Option<HashSet<NodeAddress>>>>,
    /// Each peer's last-advertised anti-entropy INTERESTS (the group destinations + own address it
    /// wants frames for). Populated from inbound HAVE frames; used to scope what we offer/advertise
    /// so we stop broadcasting our full feed inventory to route-candidates that aren't co-members and
    /// aren't forwarding for us. See docs/decisions/anti-entropy-have-scoping.md.
    peer_interests: Arc<SyncMutex<HashMap<NodeAddress, Vec<NodeAddress>>>>,
    /// Durable frames addressed to US, delivered for the app to drain (`recv_durable`). Unbounded: a
    /// frame goes in only after the reconcile engine counts it as held, so one dropped here was never
    /// asked for again — a start that replays a group's stored frames (old ones first) used to fill a
    /// 256-slot queue and lose the new ones that came while the node was off
    /// (docs/bugs/group-frames-lost-past-the-inbox.md). What it holds is bounded by the durable store.
    durable_inbox_tx: mpsc::UnboundedSender<DurableDataFrame>,
    // One consumer drains all application queues. notify_one retains a permit
    // when a producer races the end of a drain, coalescing bursts.
    app_ready: Arc<tokio::sync::Notify>,
    /// Frames handed to the inbox and not settled by the app yet: in the inbox, in the queue to the
    /// app's wire thread, or waiting to be offered again ([`DurableInFlight`]). Past
    /// [`DURABLE_IN_FLIGHT_MAX`] a new frame for the app is not taken in at all — its holder offers
    /// it again — or a peer outpacing the app grew the inbox, and the frames waiting for another
    /// offer, without end (blind audit 2026-11-11, L1).
    durable_in_flight: Arc<std::sync::atomic::AtomicUsize>,
    durable_inbox_rx: AsyncMutex<mpsc::UnboundedReceiver<DurableDataFrame>>,
    /// Peers that became fully unreachable (their last path was pruned), for the
    /// app to drain (`try_recv_peer_down`) and tear down stale session state — so a
    /// message to a just-offline peer falls through to durable instead of a dead link.
    peer_down_tx: mpsc::Sender<NodeAddress>,
    peer_down_rx: AsyncMutex<mpsc::Receiver<NodeAddress>>,
    /// DHT-proxy requests addressed to US (R7 Phase 2 mode b): delivered for the app to serve via its
    /// local `omni-dht-helper` (`try_recv_dht_proxy_request`) and answer with `send_dht_proxy_response`.
    /// omni-network only routes; the opt-in gate + the helper IPC live in omni-app (which holds the
    /// helper endpoint). See docs/decisions/dht-over-peer.md.
    dht_proxy_request_tx: mpsc::Sender<DhtProxyRequestFrame>,
    dht_proxy_request_rx: AsyncMutex<mpsc::Receiver<DhtProxyRequestFrame>>,
    /// Outstanding DHT-over-peer requests WE originated (R7 Phase 2 mode b), keyed by `req_id` → a
    /// oneshot the matching `DhtProxyResponse` completes. The requester half: `dht_get/put_over_peer`
    /// register here, `handle_dht_proxy_response` completes. See docs/decisions/dht-over-peer.md.
    dht_proxy_pending: Arc<SyncMutex<DhtProxyPending>>,
    /// DHT bootstrap seed requests addressed to US (step B): a direct neighbour asked for the
    /// in-segment DHT bootstrap addresses we know. Delivered for the app to answer with its configured
    /// list (`try_recv_dht_boot_request` → `send_dht_boot_response`), gated on DHT-rendezvous-enabled in
    /// omni-app. The tuple is `(requester identity, req_id)`. NEVER forwarded — direct-neighbour only,
    /// so there is no multi-hop harvest of DHT IPs. See docs/decisions/dht-bootstrap-mesh-propagation.md.
    dht_boot_request_tx: mpsc::Sender<(NodeAddress, u64)>,
    dht_boot_request_rx: AsyncMutex<mpsc::Receiver<(NodeAddress, u64)>>,
    /// Outstanding DHT bootstrap requests WE originated (step B), keyed by `req_id` → a oneshot the
    /// matching `DhtBootResp` completes. See docs/decisions/dht-bootstrap-mesh-propagation.md.
    dht_boot_pending: Arc<SyncMutex<HashMap<u64, oneshot::Sender<Vec<SocketAddr>>>>>,
    /// The card this node hands out as a relay (relay directory stage 2): `Some` — answer «who are
    /// you» challenges and `RelayCardReq`s; `None` — neither (an ordinary node does not tell a scanner
    /// who sits at its address).
    relay_card: SyncMutex<Option<Vec<u8>>>,
    relay_card_pending: Arc<SyncMutex<HashMap<u64, oneshot::Sender<Vec<u8>>>>>,
    /// Event-driven relay→direct upgrade signal (P2). A peer that just became reachable ONLY over a
    /// relay — whether a fresh relay link came up, or a DIRECT link dropped back to relay — is pushed
    /// here so the runtime can hole-punch it IMMEDIATELY (`punch_upgrade_peer`) instead of waiting up
    /// to a full reconcile interval. The periodic `upgrade_relay_links_via_punch` sweep stays as the
    /// backstop/retry; this only removes the up-to-one-interval latency before the FIRST punch after
    /// the relay link forms — the "почти сразу" the direct-upgrade needs. Unbounded so the sync
    /// `register_path` / `prune_path` emit sites never block; effectively bounded by peer count.
    /// См. docs/decisions/mesh-hole-punching.md.
    relay_upgrade_tx: mpsc::UnboundedSender<NodeAddress>,
    relay_upgrade_rx: AsyncMutex<mpsc::UnboundedReceiver<NodeAddress>>,
    /// Master gate for the relay→direct **upgrade** (the `ConnectionPrivacyMode::RelayOnly` privacy
    /// choice). `false` ⇒ keep every working relay path and NEVER climb to a direct P2P link, so a
    /// contact never learns our IP. The ONE source of truth, read live on every attempt: it gates the
    /// UDP hole-punch at the `punch_upgrade_peer` chokepoint (both the periodic sweep AND the
    /// event-driven signal funnel through it) and — via `allows_direct_punch`, which the runtime
    /// forwards to the rendezvous worker — the rendezvous direct-dial (UDP-direct + TCP-direct), so ONE
    /// setting gates both transports uniformly. Default `true` (Auto/DirectOnly climb); the app flips it
    /// from the persisted privacy mode on mesh-start and on change (no restart). NB: an already-direct
    /// link is untouched — this only stops NEW upgrades. См. docs/decisions/connection-quality-ladder.md
    /// + connection-privacy-modes.md + tcp-direct-peer-fallback.md (follow-up d).
    allow_direct_punch: std::sync::atomic::AtomicBool,
    /// While `Some`: hold direct connections only with these identities (the relays) — the other half
    /// of "never direct". `allow_direct_punch` stops us climbing to direct; this also closes direct
    /// links already up and refuses a contact who dials us directly (it knows an old address of ours).
    /// Without it «Только через релей» / a pinned relay left a direct link standing (stand 2026-10-14).
    direct_only_with: SyncMutex<Option<std::collections::HashSet<NodeAddress>>>,
    /// Whether our own traffic may go through other nodes (`false` — «Без посредников»): no route
    /// through a third node is kept or dialed, and a frame for us that a third node forwarded is
    /// dropped. Whether WE forward for others is `relay_enabled`, a separate matter.
    allow_routes: std::sync::atomic::AtomicBool,
    /// Identities we hold no direct connection with whatever else allows it: blocked contacts (the
    /// app's choice, `refuse_direct_with`). Their direct link is closed and their dial refused, so
    /// they neither relay for us nor we for them; traffic with them that must flow (a group both are
    /// in) goes through other nodes.
    refused_direct: SyncMutex<std::collections::HashSet<NodeAddress>>,
    /// The transport of our own hops ([`TransportPreference`]), as `TransportPreference as u8`. Set at
    /// mesh-start from the profile's transport policy.
    transport_preference: std::sync::atomic::AtomicU8,
    /// Which server-name policy the outbound TLS hops were opened under. Bumped when the user's
    /// server name changes; a direct path records the epoch at registration, so a change can close
    /// exactly the hops we opened with the old name ([`close_stale_server_name_paths`](Self::close_stale_server_name_paths)).
    server_name_epoch: std::sync::atomic::AtomicU64,
    // Serializes policy changes, shutdown, and verification commits.
    registration_stopped: SyncMutex<bool>,
    dial_spawner: SyncMutex<Option<DialSpawner>>,
    direct_path_changes: tokio::sync::watch::Sender<u64>,
    udp_upgrade_requests: SyncMutex<Option<mpsc::UnboundedSender<UdpUpgradeRequest>>>,
    udp_timeout_cooldown: Duration,
    verified_hops_tx: mpsc::Sender<VerifiedHop>,
    verified_hops_rx: AsyncMutex<mpsc::Receiver<VerifiedHop>>,
    /// Our own signed-announce `capabilities` bitfield (e.g. `ANNOUNCE_CAP_DHT_PROXY`) — what roles we
    /// advertise to the mesh. Set once at mesh-start from config (`set_capabilities`), read on every
    /// `announce`. Default 0 (a plain client advertises no roles). See docs/decisions/dht-over-peer.md.
    capabilities: std::sync::atomic::AtomicU8,
    /// Our peers' advertised TCP listeners, shared across mesh restarts for the active profile.
    /// A dial can fall back to one when the peer has no known LAN TCP listener.
    tcp_listener_hints: TcpListenerHints,
    /// Our own private IPv4 address on the LAN, from the addresses we last announced. A peer's
    /// announced private address is its LAN TCP listener only inside this /24 (`lan_tcp_listener`).
    own_lan_v4: SyncMutex<Option<std::net::Ipv4Addr>>,
    /// Per-friend consent for **friend-proxy** carriage (Axis 2): origins this node has explicitly
    /// opted in to relay/proxy for. Advertising `ANNOUNCE_CAP_FRIEND_RELAY` says "willing"; this set
    /// says "for whom". Off by default (empty) + revocable. Distinct from — and does NOT gate — the
    /// always-on mesh forwarding tier (`relay_enabled`). See docs/decisions/friend-proxy-by-consent.md.
    relay_consent: SyncMutex<std::collections::HashSet<NodeAddress>>,
    /// Friend-proxy per-origin serve log — carry timestamps per origin for the sliding-window cap
    /// ([`FRIEND_RELAY_MAX_CARRIES_PER_WINDOW`]). Node-global (not per-profile → a flooder can't reset
    /// it by switching profiles), self-bounded by the window + lazy GC. See friend-proxy-by-consent.md.
    friend_relay_serve_log: SyncMutex<HashMap<NodeAddress, Vec<u64>>>,
    /// Per-friend consent for **friend-exit** (Axis 2, Phase D): origins this node has explicitly
    /// opted in to EGRESS traffic for. Distinct from `relay_consent` — egress lends the uplink + IP,
    /// a heavier deal — so it is its own set, off by default + revocable, and advertised via the
    /// separate `ANNOUNCE_CAP_FRIEND_EXIT` bit. See docs/decisions/friend-proxy-by-consent.md.
    exit_consent: SyncMutex<std::collections::HashSet<NodeAddress>>,
    /// Friend-exit per-origin serve log — per window, the distinct destinations egressed toward and
    /// the total bytes egressed for each origin, for the distinct-destination rate and the optional
    /// owner speed cap. Node-global (a flooder can't reset by switching profiles), self-bounded by
    /// the window + lazy GC. See friend-proxy-by-consent.md (Phase D1).
    friend_exit_serve_log: SyncMutex<HashMap<NodeAddress, FriendExitWindow>>,
    /// The owner's per-exit speed cap, as bytes per second; 0 means none. Set from
    /// `exit_settings.limit_mbit` (omni-app).
    friend_exit_rate_limit: std::sync::atomic::AtomicU64,
    /// The owner's limit on what we forward for strangers; none by default.
    carry_limit: Arc<crate::carry_limit::CarryLimit>,
    /// Event-driven AutoNAT wake (Phase B). Fired when a neighbour is freshly VERIFIED — the moment a
    /// new WAN UDP verifier (the relay's UDP transport) may have appeared — so the self-reachability loop
    /// can `request_dial_back` IMMEDIATELY instead of waiting up to a full `announce_interval`. The
    /// periodic loop stays the backstop (a UPnP mapping that maps later, a NAT remap, or a
    /// responder-role verifier whose path registers after verification). `Notify` coalesces a burst to
    /// one wake and never loses a signal (a `notify_one` with no waiter stores a permit). См.
    /// omni-mesh-runtime AutoNAT loop + docs/decisions/connectivity-upgrade-via-peer-relay.md.
    autonat_trigger: tokio::sync::Notify,
    /// Queue для новых incoming Link'ов которые мы ещё не accepted.
    incoming_links: Arc<AsyncMutex<mpsc::Receiver<Link>>>,
    incoming_links_tx: mpsc::Sender<Link>,
    /// Запущен ли уже dispatcher.
    started: SyncMutex<bool>,
    /// Background task handles чтобы можно было аккуратно shutdown'нуть.
    background_tasks: SyncMutex<Vec<JoinHandle<()>>>,
}

/// Forwarding decision for an inbound Data frame. Pure → unit-testable без
/// async Network. См. `Network::handle_data`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DataDisposition {
    /// Адресован нам — отдать в локальный Link inbox.
    DeliverLocal,
    /// Не нам, но есть next-hop — relay'им дальше (Phase β multi-hop) с
    /// декрементированным hop-бюджетом.
    Forward {
        interface: InterfaceId,
        neighbor: NeighborId,
        frame: DataFrame,
    },
    /// Не нам и не пересылаем (relay off / нет пути / hop-бюджет исчерпан /
    /// был бы возврат отправителю) — drop.
    Drop,
}

/// Решить, что делать с входящим Data-кадром. Чистая: зависит только от кадра,
/// нашего адреса, соседа-источника (и прошёл ли он challenge), path-таблицы и
/// relay-флага.
///
/// Anti-open-relay: релеим (`Forward`) **только** если сосед-источник прошёл
/// взаимный challenge (`from_neighbor_verified`). Иначе любой, кто завершил QUIC
/// (а он `AcceptAny`), мог бы гонять трафик третьим лицам через наш узел
/// (open-relay / laundering / инъекция). Доставка нам (`DeliverLocal`) не
/// гейтится тут — handshake-racing буфер в `handle_data` принимает кадры от
/// ещё-не-verified соседа отдельно.
///
/// Loop safety (multi-hop): форвардим только пока `hop_limit > 0` (декремент на
/// каждом хопе, как IP TTL) И никогда обратно тому соседу, от кого кадр пришёл.
fn decide_data_forward(
    local: &NodeAddress,
    data: &DataFrame,
    from_neighbor: &NeighborId,
    from_neighbor_verified: bool,
    path_table: &PathTable,
    relay_enabled: bool,
    now: Instant,
) -> DataDisposition {
    if data.to == *local {
        return DataDisposition::DeliverLocal;
    }
    if !relay_enabled || data.hop_limit == 0 || !from_neighbor_verified {
        return DataDisposition::Drop;
    }
    match path_table.lookup(&data.to, now) {
        Some(entry) if entry.next_hop_neighbor != *from_neighbor => DataDisposition::Forward {
            interface: entry.next_hop_interface,
            neighbor: entry.next_hop_neighbor,
            frame: DataFrame {
                from: data.from,
                to: data.to,
                hop_limit: data.hop_limit - 1,
                // Preserved across hops — dedup identity of the logical frame.
                msg_id: data.msg_id,
                payload: data.payload.clone(),
            },
        },
        _ => DataDisposition::Drop,
    }
}

/// Emit an `OMNI_NET_TRACE` diagnostic line (forwarding/relay debugging). If the env var holds a file
/// PATH, append there — reliable when stderr capture is awkward (e.g. a WMI-detached Windows daemon
/// whose `2>` redirect doesn't catch the child's stderr); if it is just set (e.g. `1`), write to
/// stderr (captured by journald for the systemd relay). Unset → no-op. Diagnostic only, never on a
/// hot path beyond the cheap env read.
fn net_trace(msg: &str) {
    let Some(val) = std::env::var_os("OMNI_NET_TRACE") else {
        return;
    };
    let val = val.to_string_lossy();
    // Epoch-ms prefix (tab-separated, like `tcp_trace`) so a FILE sink isn't blind on ordering/latency —
    // journald timestamps stderr for free, but a `2>`/file sink carries none.
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if val.is_empty() || val == "1" {
        eprintln!("{ms}\t[net-trace] {msg}");
    } else {
        omni_net_primitives::trace::append_whole_line(
            std::path::Path::new(val.as_ref()),
            &format!("{ms}\t[net-trace] {msg}\n"),
        );
    }
}

/// Whether a datagram addressed to us may name `from` as its source when it came from the verified
/// neighbour `arrival`: the neighbour itself, or a node it carries for us (`carries`, asked only then).
fn media_source_admissible(from: NodeAddress, arrival: NodeAddress, carries: impl FnOnce() -> bool) -> bool {
    from == arrival || carries()
}

/// The relay an on-demand multi-hop origin came through: the connection its frames arrive on, and the
/// identity the relay proved there. The bound counts the identity: a connection is made anew for free.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IntroducedBy {
    neighbor: NeighborId,
    relay: NodeAddress,
}

/// Decide whether to admit an on-demand multi-hop origin — a peer we never dialed
/// whose Data reached us relayed by the verified neighbor `by`. Pure → unit-
/// testable. Bounded **per relay** (so one malicious verified relay is capped to
/// `per_relay_cap` and can't exhaust the pool for everyone) **and globally** (so
/// total on-demand state is memory-bounded). Only origins that `has_path` hold a
/// place. A known origin is admitted again, and moves to the relay it comes through
/// now. См. external review §3.4.
fn admit_multihop_origin(
    origins: &mut HashMap<NodeAddress, IntroducedBy>,
    origin: NodeAddress,
    by: IntroducedBy,
    has_path: impl Fn(&NodeAddress) -> bool,
    per_relay_cap: usize,
    total_cap: usize,
) -> bool {
    if let Some(known) = origins.get_mut(&origin) {
        *known = by;
        return true;
    }
    origins.retain(|known, _| has_path(known));
    if origins.len() >= total_cap || origins.values().filter(|other| other.relay == by.relay).count() >= per_relay_cap {
        return false;
    }
    origins.insert(origin, by);
    true
}

/// Bounded capacity-FIFO dedup window of recently-seen frame identities
/// (`origin` + `msg_id`). Drops replays and duplicate multi-hop fan-out (the same
/// logical frame arriving via two paths carries the same `msg_id`). Oldest
/// evicted when full — a short-window flood/replay guard, not the durable
/// layer's long-term reconciliation. См. external review §3.4.
struct SeenFrames {
    seen: HashSet<(NodeAddress, u64)>,
    order: VecDeque<(NodeAddress, u64)>,
    cap: usize,
}

impl SeenFrames {
    fn new(cap: usize) -> Self {
        Self {
            seen: HashSet::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    /// Record a frame identity. Returns `true` if newly seen (caller should
    /// process it), `false` if it's a duplicate within the window (drop it).
    fn note(&mut self, key: (NodeAddress, u64)) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        self.seen.insert(key);
        self.order.push_back(key);
        if self.order.len() > self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        true
    }
}

/// Inferred NAT mapping behaviour, from reflexive observations (review §4.1A).
#[derive(Debug, Clone, PartialEq, Eq)]
enum NatClass {
    /// Fewer than 2 independent observers — can't conclude yet.
    Unknown,
    /// ≥2 observers agree on our (ip, port): endpoint-independent mapping
    /// (full / restricted / port-restricted cone). External endpoint is stable
    /// → announceable + directly punchable.
    EndpointIndependent,
    /// Observers disagree on the port: address/port-dependent mapping (symmetric
    /// NAT). No single stable external endpoint → relay fallback (P2).
    AddressDependent,
}

/// Our inferred reflexive endpoint + NAT class.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReflexiveInference {
    class: NatClass,
    /// Stable external endpoint to announce, iff endpoint-independent.
    reflexive: Option<SocketAddr>,
}

/// Infer NAT mapping from neighbours' reports of the address each saw us connect
/// from. Pure → unit-testable. Needs ≥2 DISTINCT observers (different neighbours)
/// to conclude — one report can't distinguish cone from symmetric. All observers
/// agree ⇒ endpoint-independent (cone); they disagree ⇒ address/port-dependent
/// (symmetric). См. external review §4.1A.
fn infer_reflexive(observations: &HashMap<NeighborId, SocketAddr>) -> ReflexiveInference {
    if observations.len() < 2 {
        return ReflexiveInference {
            class: NatClass::Unknown,
            reflexive: None,
        };
    }
    let distinct: HashSet<SocketAddr> = observations.values().copied().collect();
    if distinct.len() == 1 {
        ReflexiveInference {
            class: NatClass::EndpointIndependent,
            reflexive: observations.values().next().copied(),
        }
    } else {
        ReflexiveInference {
            class: NatClass::AddressDependent,
            reflexive: None,
        }
    }
}

/// Двустековый сокет отдаёт адрес IPv4-пира в отображённом виде — `[::ffff:192.0.2.144]:63697`.
/// Это тот же самый адрес, но снаружи он неузнаваем: разборщик, ждущий IPv4, его не принимает, а
/// человеку он ничего не говорит. Живой экран 2026-08-31: поле «Сеть» из-за этого не опознало
/// публичный интернет-адрес, прошло мимо ветки «Интернет» и подписалось «Loopback» по нашему же
/// локальному адресу. Разворачиваем обратно в IPv4 у ИСТОЧНИКА — пир действительно там.
fn unmap_ipv4_mapped(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr {
        std::net::SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => std::net::SocketAddr::new(std::net::IpAddr::V4(v4), v6.port()),
            None => addr,
        },
        std::net::SocketAddr::V4(_) => addr,
    }
}

/// Что транспорт знает о живом линке с пиром: адрес соединения и измеренный им RTT.
/// См. [`Network::peer_link_facts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerLinkFacts {
    pub remote: Option<std::net::SocketAddr>,
    pub rtt: Option<Duration>,
}

impl Network {
    /// Construct a new Network. Interfaces должны быть bound уже — но
    /// dispatcher не запускается до `start()`.
    pub fn new(identity: SigningKey, interfaces: Vec<InterfaceHandle>) -> Self {
        let local_address = NodeAddress::from_pubkey(&identity.verifying_key());
        let (incoming_tx, incoming_rx) = mpsc::channel(64);
        let (durable_inbox_tx, durable_inbox_rx) = mpsc::unbounded_channel();
        let (peer_down_tx, peer_down_rx) = mpsc::channel(64);
        let (dht_proxy_request_tx, dht_proxy_request_rx) = mpsc::channel(64);
        let (dht_boot_request_tx, dht_boot_request_rx) = mpsc::channel(64);
        let (relay_upgrade_tx, relay_upgrade_rx) = mpsc::unbounded_channel();
        let (found_ways_tx, found_ways_rx) = mpsc::unbounded_channel();
        let (bulk_stream_tx, bulk_stream_rx) = mpsc::channel(32);
        let (verified_hops_tx, verified_hops_rx) = mpsc::channel(256);
        Self {
            identity,
            local_address,
            interfaces,
            path_table: Arc::new(PathTable::new()),
            relay_enabled: true,
            peer_book: Arc::new(SyncMutex::new(HashMap::new())),
            punch_attempts: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            same_segment_tried: SyncMutex::new(HashMap::new()),
            punch_retries: SyncMutex::new(HashMap::new()),
            nat_facts: SyncMutex::new(None),
            link_inboxes: Arc::new(SyncMutex::new(HashMap::new())),
            link_datagram_inboxes: Arc::new(SyncMutex::new(HashMap::new())),
            verified_neighbors: Arc::new(SyncMutex::new(HashMap::new())),
            bulk_tx: bulk_stream_tx,
            bulk_rx: Arc::new(AsyncMutex::new(bulk_stream_rx)),
            last_seen: Arc::new(SyncMutex::new(HashMap::new())),
            superseded_probes: SyncMutex::new(HashMap::new()),
            peer_last_seen: Arc::new(SyncMutex::new(HashMap::new())),
            peer_ping_nonce: Arc::new(SyncMutex::new(HashMap::new())),
            peer_ping_sent: Arc::new(SyncMutex::new(HashMap::new())),
            multihop_origins: Arc::new(SyncMutex::new(HashMap::new())),
            seen_frames: Arc::new(SyncMutex::new(SeenFrames::new(SEEN_FRAMES_CAP))),
            seen_path_requests: Arc::new(SyncMutex::new(SeenFrames::new(SEEN_FRAMES_CAP))),
            pending_path_requests: Arc::new(SyncMutex::new(HashMap::new())),
            path_request_seq: std::sync::atomic::AtomicU64::new(current_unix_ms() as u64),
            path_control_quota: Arc::new(SyncMutex::new(HashMap::new())),
            reflexive_observations: Arc::new(SyncMutex::new(HashMap::new())),
            dial_backs: Arc::new(SyncMutex::new(HashSet::new())),
            peer_paths: Arc::new(SyncMutex::new(HashMap::new())),
            reachability: Arc::new(SyncMutex::new(ReachabilityTracker::default())),
            tcp_reachability: SyncMutex::new(TcpReachability::default()),
            durable_store: Arc::new(SyncMutex::new(DurableStore::new())),
            durable_reconcile: Arc::new(SyncMutex::new(ReconcileEngine::new())),
            durable_handled: SyncMutex::new(HashSet::new()),
            durable_refused: SyncMutex::new(HashMap::new()),
            last_offers: SyncMutex::new(HashMap::new()),
            #[cfg(test)]
            durable_turned_away: std::sync::atomic::AtomicUsize::new(0),
            durable_done: SyncMutex::new(HashMap::new()),
            durable_given_up: SyncMutex::new(HashSet::new()),
            durable_waiting: SyncMutex::new(std::collections::BTreeSet::new()),
            group_subscriptions: Arc::new(SyncMutex::new(HashMap::new())),
            durable_carriers: Arc::new(SyncMutex::new(None)),
            peer_interests: Arc::new(SyncMutex::new(HashMap::new())),
            durable_inbox_tx,
            app_ready: Arc::new(tokio::sync::Notify::new()),
            durable_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            durable_inbox_rx: AsyncMutex::new(durable_inbox_rx),
            peer_down_tx,
            peer_down_rx: AsyncMutex::new(peer_down_rx),
            dht_proxy_request_tx,
            dht_proxy_request_rx: AsyncMutex::new(dht_proxy_request_rx),
            dht_proxy_pending: Arc::new(SyncMutex::new(HashMap::new())),
            dht_boot_request_tx,
            dht_boot_request_rx: AsyncMutex::new(dht_boot_request_rx),
            dht_boot_pending: Arc::new(SyncMutex::new(HashMap::new())),
            relay_card: SyncMutex::new(None),
            relay_card_pending: Arc::new(SyncMutex::new(HashMap::new())),
            relay_upgrade_tx,
            relay_upgrade_rx: AsyncMutex::new(relay_upgrade_rx),
            allow_direct_punch: std::sync::atomic::AtomicBool::new(true),
            direct_only_with: SyncMutex::new(None),
            allow_routes: std::sync::atomic::AtomicBool::new(true),
            refused_direct: SyncMutex::new(std::collections::HashSet::new()),
            transport_preference: std::sync::atomic::AtomicU8::new(TransportPreference::Auto as u8),
            server_name_epoch: std::sync::atomic::AtomicU64::new(0),
            registration_stopped: SyncMutex::new(false),
            dial_spawner: SyncMutex::new(None),
            direct_path_changes: tokio::sync::watch::channel(0).0,
            udp_upgrade_requests: SyncMutex::new(None),
            udp_timeout_cooldown: UDP_DEMOTE_DURATION,
            verified_hops_tx,
            dial_turns: SyncMutex::new(HashMap::new()),
            sought: SyncMutex::new(Vec::new()),
            found_ways_tx,
            found_ways_rx: AsyncMutex::new(found_ways_rx),
            verified_hops_rx: AsyncMutex::new(verified_hops_rx),
            capabilities: std::sync::atomic::AtomicU8::new(0),
            tcp_listener_hints: TcpListenerHints::default(),
            own_lan_v4: SyncMutex::new(None),
            relay_consent: SyncMutex::new(std::collections::HashSet::new()),
            friend_relay_serve_log: SyncMutex::new(HashMap::new()),
            exit_consent: SyncMutex::new(std::collections::HashSet::new()),
            friend_exit_serve_log: SyncMutex::new(HashMap::new()),
            friend_exit_rate_limit: std::sync::atomic::AtomicU64::new(0),
            carry_limit: Arc::default(),
            autonat_trigger: tokio::sync::Notify::new(),
            outbound_challenges: Arc::new(SyncMutex::new(HashMap::new())),
            pending_data: Arc::new(SyncMutex::new(HashMap::new())),
            incoming_links: Arc::new(AsyncMutex::new(incoming_rx)),
            incoming_links_tx: incoming_tx,
            started: SyncMutex::new(false),
            background_tasks: SyncMutex::new(Vec::new()),
        }
    }

    pub fn local_address(&self) -> NodeAddress {
        self.local_address
    }

    pub fn interface_count(&self) -> usize {
        self.interfaces.len()
    }

    pub fn path_table(&self) -> Arc<PathTable> {
        Arc::clone(&self.path_table)
    }

    /// Start dispatcher tasks для каждого interface'а. Idempotent — повторный
    /// вызов no-op.
    pub fn start(self: &Arc<Self>) {
        let mut started = self.started.lock();
        if *started {
            return;
        }
        *started = true;

        // After installing a canonical inbox, the dial returns its Link without suspending.
        let net = Arc::clone(self);
        self.background_tasks.lock().push(tokio::spawn(async move {
            let mut verified = net.verified_hops_rx.lock().await;
            while let Some(VerifiedHop { peer, neighbor, iface, have }) = verified.recv().await {
                if net.verified_neighbors.lock().contains_key(&neighbor) {
                    net.probe_superseded_direct_paths(peer, &neighbor).await;
                    net.send_anti_entropy_have(&neighbor, &iface, &peer).await;
                    if let Some(have) = have {
                        net.handle_anti_entropy_have(have, &neighbor, &iface).await;
                    }
                    net.ask_for_sought(neighbor, iface);
                }
            }
        }));

        for iface in &self.interfaces {
            let net = Arc::clone(self);
            let iface_for_frames = Arc::clone(iface);
            let handle = tokio::spawn(async move {
                net.dispatcher_loop(iface_for_frames).await;
            });
            self.background_tasks.lock().push(handle);

            // Datagram-capable interfaces get a second pump for the media plane.
            if iface.supports_datagrams() {
                let net = Arc::clone(self);
                let iface_for_datagrams = Arc::clone(iface);
                let handle = tokio::spawn(async move {
                    net.datagram_dispatcher_loop(iface_for_datagrams).await;
                });
                self.background_tasks.lock().push(handle);
            }

            // Third pump: connection-close events → prune the dead path proactively
            // (P2 cleanup-on-close). Default recv_closed never resolves, so on
            // interfaces without close detection this task just parks.
            let net = Arc::clone(self);
            let iface_for_closes = Arc::clone(iface);
            let handle = tokio::spawn(async move {
                net.close_dispatcher_loop(iface_for_closes).await;
            });
            self.background_tasks.lock().push(handle);

            // Fourth pump: inbound bulk streams (attachment transfer). Default
            // `accept_bulk_stream` never resolves, so this parks on interfaces without a bulk
            // plane, exactly like the close pump.
            let net = Arc::clone(self);
            let iface_for_bulk = Arc::clone(iface);
            let handle = tokio::spawn(async move {
                net.bulk_dispatcher_loop(iface_for_bulk).await;
            });
            self.background_tasks.lock().push(handle);
        }

        // Liveness pump (one, not per-interface): ping quiet verified neighbours and
        // prune the long-silent ones, so link-DOWN is detected fast (mesh
        // ping-liveness). See `liveness_loop` + `LIVENESS_*`.
        let net = Arc::clone(self);
        let handle = tokio::spawn(async move {
            net.liveness_loop().await;
        });
        self.background_tasks.lock().push(handle);
    }

    /// Probe hops without their own liveness and measure end-to-end reachability through relays.
    async fn liveness_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(LIVENESS_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let now = Instant::now();
            let (to_ping, to_prune) = self.liveness_plan(now);
            // Say what this tick decided, in the SAME sink the app writes to. Until now the direct-
            // neighbour half of liveness was silent (only the relay half had `net_trace`, and that
            // needs its own env var and lands in a different file), so a link that kept dropping
            // could not be told apart from three different causes: pings never sent, pings sent and
            // unanswered, or answered and pruned anyway. On a flapping mobile path that ambiguity
            // cost a whole evening of guessing. Quiet when there is nothing to report.
            if !to_ping.is_empty() || !to_prune.is_empty() {
                let describe = |entries: &[NeighborId]| -> String {
                    let seen = self.last_seen.lock();
                    entries
                        .iter()
                        .take(4)
                        .map(|neighbor| {
                            let idle_ms = seen
                                .get(neighbor)
                                .map(|last| now.saturating_duration_since(*last).as_millis())
                                .unwrap_or(0);
                            format!("{neighbor:?}@{idle_ms}ms")
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let ping_ids: Vec<NeighborId> =
                    to_ping.iter().map(|(neighbor, _)| neighbor.clone()).collect();
                crate::tcp_trace::tcp_trace(
                    "mesh/liveness",
                    &format!(
                        "ping={} prune={} dead_after={}s pinging=[{}] pruning=[{}]",
                        to_ping.len(),
                        to_prune.len(),
                        LIVENESS_DEAD_AFTER.as_secs(),
                        describe(&ping_ids),
                        describe(&to_prune),
                    ),
                );
            }
            let ping = NetworkFrame::Ping.encode_to_wire();
            for (neighbor, iface) in to_ping {
                // Fire-and-forget: we judge liveness by the absence of an inbound
                // Pong, not by whether this send succeeds (a dead conn may buffer).
                let _ = iface.send_frame(&neighbor, &ping).await;
            }
            for neighbor in to_prune {
                self.prune_path(&neighbor);
            }
            let superseded = self.superseded_plan(now);
            if !superseded.is_empty() {
                crate::tcp_trace::tcp_trace(
                    "mesh/superseded-prune",
                    &format!("silent after the probe: {superseded:?}"),
                );
            }
            for neighbor in superseded {
                self.prune_path(&neighbor);
            }
            // End-to-end relay-peer liveness: a peer reached ONLY over a relay is never our path
            // neighbour, so the neighbour pass above can't see it die. Probe end-to-end-quiet relay
            // peers with a routed `PeerPing` (they answer `PeerPong`), and prune those silent past the
            // dead window so a dead relay-reachable peer stops reading as "online via relay". See
            // docs/bugs/relay-presence-false-online-dead-peer.md.
            let (relay_to_probe, relay_to_prune) = self.relay_peer_liveness_plan(Instant::now());
            for (peer, neighbor, out) in relay_to_probe {
                // Fresh unguessable nonce per probe, remembered so only THIS probe's pong refreshes
                // liveness — a stale/duplicate/relay-buffered pong (old nonce) is ignored (the flap fix).
                let nonce = OsRng.next_u64();
                self.peer_ping_nonce.lock().insert(peer, nonce);
                self.remember_peer_ping(peer, nonce, Instant::now());
                let probe = NetworkFrame::PeerPing(PeerPingFrame {
                    from: self.local_address,
                    to: peer,
                    nonce,
                    hop_limit: PEER_PING_HOP_LIMIT,
                })
                .encode_to_wire();
                let _ = out.send_frame(&neighbor, &probe).await;
            }
            for peer in relay_to_prune {
                self.prune_relay_only_peer(peer);
            }
        }
    }

    /// The peer's direct paths other than `fresh`, recorded as superseded at `now` (an entry already
    /// under probe keeps its original instant). Returns them so the caller can ping each.
    fn mark_superseded_direct_paths(
        &self,
        peer: NodeAddress,
        fresh: &NeighborId,
        now: Instant,
    ) -> Vec<(NeighborId, InterfaceHandle)> {
        let older: Vec<(NeighborId, InterfaceHandle)> = {
            let paths = self.peer_paths.lock();
            let Some(set) = paths.get(&peer) else {
                return Vec::new();
            };
            let guard = set.lock();
            guard
                .paths
                .iter()
                .filter(|p| matches!(p.quality, PathQuality::Direct) && &p.neighbor != fresh && !p.iface.owns_liveness())
                .map(|p| (p.neighbor.clone(), p.iface.clone()))
                .collect()
        };
        let mut probes = self.superseded_probes.lock();
        for (neighbor, _) in &older {
            probes.entry(neighbor.clone()).or_insert(now);
        }
        older
    }

    /// A peer just verified over `fresh`: ping its older direct paths now, so the next liveness
    /// tick can tell a live spare from the dead leftover of a restart. See
    /// `SUPERSEDED_PROBE_WINDOW`.
    async fn probe_superseded_direct_paths(&self, peer: NodeAddress, fresh: &NeighborId) {
        let older = self.mark_superseded_direct_paths(peer, fresh, Instant::now());
        if older.is_empty() {
            return;
        }
        crate::tcp_trace::tcp_trace(
            "mesh/superseded-probe",
            &format!("peer={peer:?} fresh={fresh:?} probing={}", older.len()),
        );
        let ping = NetworkFrame::Ping.encode_to_wire();
        for (neighbor, iface) in older {
            let _ = iface.send_frame(&neighbor, &ping).await;
        }
    }

    /// Settle the superseded probes at `now`: a path heard from after its ping is alive and leaves
    /// the probe set; one still silent `SUPERSEDED_PROBE_WINDOW` after the ping is returned for
    /// pruning; one already gone is forgotten.
    fn superseded_plan(&self, now: Instant) -> Vec<NeighborId> {
        let seen = self.last_seen.lock();
        let mut probes = self.superseded_probes.lock();
        let mut dead = Vec::new();
        probes.retain(|neighbor, probed_at| {
            let Some(last) = seen.get(neighbor) else {
                return false; // already pruned
            };
            if *last > *probed_at {
                return false; // answered
            }
            if now.saturating_duration_since(*probed_at) >= SUPERSEDED_PROBE_WINDOW {
                dead.push(neighbor.clone());
                return false;
            }
            true
        });
        dead
    }

    /// Pure-ish liveness classification at instant `now`: which verified path-
    /// neighbours to ping (quiet for `LIVENESS_PING_AFTER`) and which to prune
    /// (silent past `LIVENESS_DEAD_AFTER`). Reads `peer_paths` + `last_seen` only;
    /// no async, no side effects — so the policy is unit-testable with an injected
    /// `now`. The two locks are taken in sequence (never nested), so this can't
    /// invert lock order against `prune_path`.
    fn liveness_plan(
        &self,
        now: Instant,
    ) -> (Vec<(NeighborId, InterfaceHandle)>, Vec<NeighborId>) {
        // 1. Distinct path-neighbours + an interface to reach each (a neighbour may
        //    appear in several peers' PathSets — e.g. a shared relay).
        let mut candidates: HashMap<NeighborId, InterfaceHandle> = HashMap::new();
        {
            let paths = self.peer_paths.lock();
            for set in paths.values() {
                for path in &set.lock().paths {
                    if path.iface.owns_liveness() {
                        continue;
                    }
                    candidates
                        .entry(path.neighbor.clone())
                        .or_insert_with(|| path.iface.clone());
                }
            }
        }
        // 2. Classify by idle time (last_seen lock only).
        let mut to_ping: Vec<(NeighborId, InterfaceHandle)> = Vec::new();
        let mut to_prune: Vec<NeighborId> = Vec::new();
        {
            let seen = self.last_seen.lock();
            for (neighbor, iface) in candidates {
                let Some(last) = seen.get(&neighbor).copied() else {
                    continue; // not yet tracked (just added) — alive by default
                };
                let idle = now.saturating_duration_since(last);
                // A `Tcp` hop has its OWN liveness — its session keepalive and close detection,
                // plus path removal on send-failure — so it must NOT be pruned on inbound-idle. On
                // an asymmetric mobile link the peer may answer over UDP while the TCP hop sees no
                // inbound; pruning it at DEAD_AFTER caused churn (prune → re-dial → a fresh peer per
                // reconnect). We still ping it when quiet so the session stays warm.
                let is_tcp_carrier = iface.kind().rides_tcp();
                if idle >= LIVENESS_DEAD_AFTER && !is_tcp_carrier {
                    to_prune.push(neighbor);
                } else if idle >= LIVENESS_PING_AFTER {
                    to_ping.push((neighbor, iface));
                }
            }
        }
        (to_ping, to_prune)
    }

    /// Plan end-to-end liveness for RELAY-ONLY peers — peers whose best path is `Relay` with no Direct
    /// link, so the per-neighbour `liveness_plan` above (which only sees the relay neighbour) can never
    /// tell when they die. Returns the peers to PROBE (end-to-end-quiet ≥ `LIVENESS_PING_AFTER`, with
    /// the best-path neighbour + iface to route a `PeerPing` over — i.e. toward the relay) and the
    /// peers to PRUNE (end-to-end-silent ≥ `RELAY_PEER_DEAD_AFTER`). Reads `peer_paths` +
    /// `peer_last_seen` only; `now` injected for unit-testability. A peer with no `peer_last_seen`
    /// entry is probed but never pruned (alive by default — mirrors `liveness_plan`). See
    /// docs/bugs/relay-presence-false-online-dead-peer.md.
    #[allow(clippy::type_complexity)]
    fn relay_peer_liveness_plan(
        &self,
        now: Instant,
    ) -> (Vec<(NodeAddress, NeighborId, InterfaceHandle)>, Vec<NodeAddress>) {
        // 1. relay-only peers + the best-path neighbour/iface (the relay) to route a probe over.
        let relay_only: Vec<(NodeAddress, NeighborId, InterfaceHandle)> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter(|(peer, _)| **peer != self.local_address)
                .filter_map(|(peer, set)| {
                    let guard = set.lock();
                    let best = guard.best()?;
                    // A Direct path anywhere ⇒ not relay-only ⇒ neighbour liveness already covers it.
                    if guard.paths.iter().any(|p| matches!(p.quality, PathQuality::Direct)) {
                        return None;
                    }
                    Some((*peer, best.neighbor.clone(), best.iface.clone()))
                })
                .collect()
        };
        // 2. classify by end-to-end idle time (peer_last_seen lock only).
        let mut to_probe: Vec<(NodeAddress, NeighborId, InterfaceHandle)> = Vec::new();
        let mut to_prune: Vec<NodeAddress> = Vec::new();
        {
            let seen = self.peer_last_seen.lock();
            // A probe is out and unanswered (a prune clears it, a pong answers it).
            let probed = self.peer_ping_nonce.lock().keys().copied().collect::<std::collections::HashSet<_>>();
            for (peer, neighbor, iface) in relay_only {
                match seen.get(&peer) {
                    None => {
                        net_trace(&format!("RELAY_LIVENESS peer={peer:?} idle=none -> probe"));
                        to_probe.push((peer, neighbor, iface)) // not tracked yet → probe, never prune
                    }
                    // Silent past the dead window but not asked since its path came back: ask first.
                    // Pruning at once made a peer that reaches us only through a relay — and never
                    // directly, because we keep no direct link with it (a pinned relay) — «down» again
                    // the moment its frames re-registered the path, every few seconds, for good: it was
                    // never probed, so it could never prove itself (stand 2026-10-15). A dead one stays
                    // dead: the probe goes unanswered and the next tick prunes it.
                    Some(last)
                        if now.saturating_duration_since(*last) >= RELAY_PEER_DEAD_AFTER && !probed.contains(&peer) =>
                    {
                        net_trace(&format!("RELAY_LIVENESS peer={peer:?} silent, not asked yet -> probe"));
                        to_probe.push((peer, neighbor, iface));
                    }
                    Some(last) => {
                        let idle = now.saturating_duration_since(*last);
                        if idle >= RELAY_PEER_DEAD_AFTER {
                            net_trace(&format!(
                                "RELAY_LIVENESS peer={peer:?} idle_ms={} -> PRUNE",
                                idle.as_millis()
                            ));
                            to_prune.push(peer);
                        } else if idle >= LIVENESS_PING_AFTER {
                            to_probe.push((peer, neighbor, iface));
                        }
                    }
                }
            }
        }
        (to_probe, to_prune)
    }

    /// Prune a relay-only peer that went end-to-end silent: drop its (relay) paths and surface
    /// `peer_down` so the app clears stale session state and presence drops to offline. The peer
    /// returns only when a fresh genuine link forms (it re-announces, we re-dial, and a nonce-matched
    /// `PeerPong` re-proves it). Mirrors `prune_path`'s peer_down emission, but keyed by the END-peer.
    ///
    /// We DELIBERATELY keep the (now stale) `peer_last_seen` entry: if it were removed, a re-registered
    /// relay path's `or_insert` grace would re-seed it FRESH → the peer reads online again until the
    /// next dead-window elapses → FLAP. Leaving the stale timestamp makes a re-register's `or_insert` a
    /// no-op, so the peer is immediately re-pruned and `peer_link_quality` stays None. The stale nonce
    /// IS cleared (a re-probe sets a new one). Tiny bounded leak in `peer_last_seen` (the peer rotates /
    /// GC later) — acceptable. See docs/bugs/relay-presence-false-online-dead-peer.md.
    fn prune_relay_only_peer(&self, peer: NodeAddress) {
        self.peer_paths.lock().remove(&peer);
        // The route it was silent on too, or the next dial takes it again instead of looking for one
        // through another relay.
        self.path_table.remove(&peer);
        self.peer_ping_nonce.lock().remove(&peer);
        self.peer_ping_sent.lock().remove(&peer);
        let _ = self.peer_down_tx.try_send(peer);
        self.app_ready.notify_one();
    }

    /// Broadcast our announce через все interfaces. Используется как
    /// periodic heartbeat (caller вызывает в timer'е) и одноразово после
    /// `start()` чтобы соседи нас увидели сразу.
    pub async fn announce(&self, advertised_addresses: Vec<std::net::SocketAddr>) -> io::Result<()> {
        let now_ms = current_unix_ms();
        *self.own_lan_v4.lock() = advertised_addresses.iter().find_map(|addr| match addr.ip() {
            IpAddr::V4(v4) if !is_enumerable_wan(addr) && !v4.is_loopback() => Some(v4),
            _ => None,
        });
        // Augment with our learned reflexive endpoint (external NAT-mapped addr),
        // but only once AutoNAT has CONFIRMED it is actually dialable (P2 / review
        // §4.1A & §4.1F): P1 infers the address from neighbour reports, AutoNAT
        // proves a fresh peer can reach it. Advertising an unconfirmed/undialable
        // address just wastes peers' direct-dial attempts — relay + multicast reach
        // us meanwhile, and once a dial-back confirms we begin advertising direct.
        let reflexive = infer_reflexive(&self.reflexive_observations.lock()).reflexive;
        let addresses = select_advertised_addresses(
            advertised_addresses,
            reflexive,
            self.reachability_state() == ReachabilityState::Reachable,
        );
        let announce = Announce::sign_new_with_capabilities(
            &self.identity,
            addresses,
            now_ms,
            DEFAULT_ANNOUNCE_TTL_SECONDS,
            self.capabilities.load(std::sync::atomic::Ordering::Relaxed),
            self.announced_tcp_listen_port(),
        );
        let frame = NetworkFrame::Announce(announce);
        let bytes = frame.encode_to_wire();
        for iface in &self.interfaces {
            // Best-effort: один сломавшийся interface не должен блокировать остальных.
            let _ = iface.broadcast_frame(&bytes).await;
        }
        Ok(())
    }

    /// Connection-coalescing helper (#61): if we already hold a live, verified DIRECT connection to
    /// `destination`, return a Link reusing it; else `None`. "Live" = a `Direct` path whose
    /// neighbour is still in `verified_neighbors` (liveness prunes the dead). The Link shares the
    /// existing `PathSet` (sends ride the live connection) and gets a DETACHED inbox — the canonical
    /// identity-keyed inbox stays with the app's existing pump (`register_routed_link_channels`
    /// reuses it via `or_insert`), so reception is never orphaned and no duplicate QUIC connection is
    /// opened. Locks are taken sequentially (peer_paths → PathSet → verified_neighbors, each released
    /// before the next) so this never inverts lock order against `prune_path`.
    fn reuse_live_direct_link(&self, destination: NodeAddress) -> Option<Link> {
        let set = self.peer_paths.lock().get(&destination)?.clone();
        let direct_neighbors: Vec<NeighborId> = {
            let guard = set.lock();
            guard
                .paths
                .iter()
                .filter(|p| matches!(p.quality, PathQuality::Direct))
                .map(|p| p.neighbor.clone())
                .collect()
        };
        if direct_neighbors.is_empty() {
            return None;
        }
        let live = {
            let verified = self.verified_neighbors.lock();
            direct_neighbors.iter().any(|n| verified.contains_key(n))
        };
        if !live {
            return None;
        }
        let channels = self.register_routed_link_channels(destination);
        Some(Link {
            local: self.local_address,
            destination,
            paths: set,
            inbox: AsyncMutex::new(channels.inbox_rx),
            datagram_inbox: AsyncMutex::new(channels.datagram_rx),
        })
    }

    /// Establish a verified Link to `destination`.
    ///
    /// 1. Look up the peer's advertised addresses (from a verified announce).
    /// 2. For each connection-capable interface × advertised address, try to
    ///    connect (QUIC handshake — encrypted but not yet authenticated).
    /// 3. Run the identity challenge as initiator: send a nonce, await a
    ///    signed response proving the peer controls `destination`'s key.
    ///    The peer challenges us back (mutual auth) — we answer that from the
    ///    dispatcher in parallel.
    /// 4. On success, return a Link whose data plane is this QUIC connection.
    ///
    /// Requires `start()` to have been called (the dispatcher delivers the
    /// challenge response that unblocks this call).
    pub async fn dial(&self, destination: NodeAddress) -> Result<Link, NetworkError> {
        if destination == self.local_address {
            return Err(NetworkError::DialSelf);
        }
        let direct = self
            .in_dial_turn(destination, &[], |turn| async move {
                self.dial_in_turn(destination, &turn).await
            })
            .await;
        match direct {
            Ok(link) => Ok(link),
            // After the turn: the search for a route waits seconds for an answer, and the addresses of a
            // fresh beacon stood behind it (stand 2026-12-29, 3.3 s of a cold start).
            Err(error) => self.dial_relay_fallback(destination).await.ok_or(error),
        }
    }

    /// Run a direct dial to `destination` in its turn: one at a time per destination, across every
    /// way in (`dial`, `dial_udp_direct`). Two dials started seconds apart (the dying connection's
    /// redial, the "network moved" sweep, the rendezvous beacon's addresses) both passed the
    /// live-connection check before either connected, and both kept their connection: two or three
    /// QUIC connections to one neighbour (stand 2026-12-21, after every network change; the beacon's
    /// `dial_udp_direct` still raced `dial` after the turn first went in). The next one waits and
    /// takes the first one's connection (`reuse_live_direct_link`, first thing in each body).
    ///
    /// Its `endpoints` do not wait: they join the race that is running, which may be spending a whole
    /// handshake timeout on addresses the peer has left.
    async fn in_dial_turn<T, F, Fut>(
        &self,
        destination: NodeAddress,
        endpoints: &[SocketAddr],
        body: F,
    ) -> T
    where
        F: FnOnce(Arc<DialTurn>) -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let turn = Arc::clone(self.dial_turns.lock().entry(destination).or_default());
        let held = match turn.running.try_lock() {
            Ok(held) => held,
            Err(_) => {
                turn.join(endpoints);
                turn.running.lock().await
            }
        };
        let result = body(Arc::clone(&turn)).await;
        drop(held);
        {
            let mut turns = self.dial_turns.lock();
            // Only the map and this call hold it: nobody waits, the entry goes.
            if turns.get(&destination).is_some_and(|entry| Arc::ptr_eq(entry, &turn) && Arc::strong_count(entry) == 2) {
                turns.remove(&destination);
            }
        }
        result
    }

    async fn dial_in_turn(
        &self,
        destination: NodeAddress,
        turn: &DialTurn,
    ) -> Result<Link, NetworkError> {
        // Connection coalescing (#61): if we ALREADY have a live, verified DIRECT connection to
        // `destination`, reuse it instead of opening a duplicate. A re-dial (the autoconnect /
        // maintenance sweep, or a bootstrap relay re-dial) otherwise piles up parallel QUIC
        // connections; the old ones go stale and a relay can end up forwarding over one while the peer
        // reads another — the live "first message lands, later ones don't" durability churn. When the
        // existing connection has actually died, liveness has pruned it from `verified_neighbors`, so
        // this returns `None` and we re-dial a fresh one (correct on a mobile NAT remap). The reused
        // Link shares the existing `PathSet` (sends ride the live connection) and gets a detached
        // inbox — the canonical identity-keyed inbox stays with the app's existing pump (see
        // `register_routed_link_channels`), so reception is never orphaned.
        if let Some(link) = self.reuse_live_direct_link(destination) {
            return Ok(link);
        }

        // A peer we keep no direct link with (`keep_direct_only_with`) is not dialed directly at all —
        // straight to a route through a relay below. Dialing it only to refuse our own link after the
        // handshake spun a connection a few seconds apart (stand 2026-10-14).
        let mut addresses = if self.direct_refused(&destination) {
            Vec::new()
        } else {
            let book = self.peer_book.lock();
            book.get(&destination)
                .map(|record| record.advertised_addresses.clone())
                .unwrap_or_default()
        };
        // TCP for our hops: the peer's TCP listener is dialed by the `Tcp` interface at the
        // announced/registered listener address. No mux route — the address is an ordinary TCP one.
        if self.transport_preference() == TransportPreference::Tcp && !self.direct_refused(&destination) {
            for tcp_listener in self.tcp_listeners_for_dial(&destination).into_iter().rev() {
                if !addresses.contains(&tcp_listener) {
                    addresses.insert(0, tcp_listener);
                }
            }
        }
        // Direct path: if we know advertised addresses for `destination`, connect
        // and challenge it as a directly-reachable neighbor. If we don't (empty),
        // skip straight to the multi-hop fallback below.
        //
        // R1a dual-transport: the campaign for a provider's TCP and UDP transports is pinned with
        // `dial_over_transport`, never a direct dial. A `Tcp` hop, however, can dial any endpoint, so
        // it is a direct hop governed by the transport preference like the UDP one.
        let tcp_hops = self.transport_preference() == TransportPreference::Tcp;
        // Every (interface, endpoint) pair, in preference order: interface-major, the peer-book order
        // within (fresh beacon first, forwards before the STUN address). The order is a preference,
        // not a queue — `race_connect` overlaps the attempts, so a dead endpoint costs one
        // `DIAL_ATTEMPT_DELAY` rather than a whole handshake timeout.
        let mut candidates: VecDeque<(InterfaceHandle, String, Option<Duration>)> = self
            .interfaces
            .iter()
            .filter(|iface| match iface.kind() {
                // A `Tcp` interface is a direct hop, governed by the transport preference.
                InterfaceKind::Tcp => tcp_hops,
                _ => !tcp_hops,
            })
            .flat_map(|iface| {
                addresses
                    .iter()
                    .map(move |addr| (Arc::clone(iface), addr.to_string(), None))
            })
            .collect();
        // Who joins brings UDP addresses: nothing to do for a dial over TCP, or for a peer we refuse.
        let arrivals =
            (!tcp_hops && !self.direct_refused(&destination)).then(|| self.udp_arrivals(turn));
        self.dial_direct_candidates(destination, &mut candidates, arrivals)
            .await
    }

    /// The addresses joining a race of UDP dials that holds `turn`.
    fn udp_arrivals<'a>(&self, turn: &'a DialTurn) -> Arrivals<'a> {
        let ifaces = self
            .interfaces
            .iter()
            .filter(|iface| iface.kind() == InterfaceKind::QuicOverUdp)
            .cloned()
            .collect();
        Arrivals { turn, ifaces }
    }

    /// Discover or reuse a route after the direct dial finishes.
    pub async fn dial_relay_fallback(&self, destination: NodeAddress) -> Option<Link> {
        if *self.registration_stopped.lock() || !self.allows_routes() {
            return None;
        }
        // Reactive path discovery (R3): no direct connection worked. Re-flood a PathRequest when we
        // have no known route OR the cached route's next-hop is no longer a verified neighbour — a
        // relay route that aged out (or whose relay link dropped) leaves a STALE path_table entry, and
        // the old `is_none()` gate meant `dial` would NOT re-discover it, so a relay route was never
        // re-established and chat/media stopped crossing the relay after the pairing burst. Flooding
        // when the route is unusable lets a re-dial (e.g. the autoconnect sweep) rebuild the relay
        // route so the link stays durable. Gated by `relay_enabled`. See omni-network-model.md (D6) +
        // docs/bugs/relay-pairing-approval-gap.md.
        if self.relay_enabled && !self.has_usable_route(&destination) {
            // The stale one goes first: the table keeps an unexpired route over a new one of the same
            // cost, and the search below took it for its answer — the way through another relay was
            // not found for as long as the dead one was remembered. By its next hop, not by its
            // destination: another dial of the same peer may have just found a good one.
            let stale = self.path_table.lookup(&destination, Instant::now()).map(|entry| entry.next_hop_neighbor);
            if let Some(gone) = stale.filter(|hop| !self.verified_neighbors.lock().contains_key(hop)) {
                self.path_table.remove_via_neighbor(&gone);
            }
            self.discover_path(destination).await;
        }

        // Multi-hop fallback: no direct connection worked (or none was known),
        // but the routing table may now have a next-hop toward `destination` over an
        // already-verified neighbor (seeded by announce or by the discovery above). Route over it
        // without challenging `destination` — it isn't our neighbor; its identity is E2E-verified
        // above mesh. См. ADR mesh-multihop-identity-delivery.md.
        self.dial_multihop(destination)
    }

    async fn dial_direct_candidates(
        &self,
        destination: NodeAddress,
        candidates: &mut VecDeque<(InterfaceHandle, String, Option<Duration>)>,
        arrivals: Option<Arrivals<'_>>,
    ) -> Result<Link, NetworkError> {
        let mut last_error: Option<NetworkError> = None;
        // Why each endpoint gave no connection — `NoAnswer` when nothing else fails. Without it a dial
        // whose every handshake timed out came out as `NoPathToDestination`, «no address known»,
        // while the addresses were known and tried.
        let mut unanswered: Vec<String> = Vec::new();
        while let Some((iface, neighbor)) =
            race_connect(candidates, &mut unanswered, arrivals.as_ref()).await
        {
            match self
                .challenge_and_register_direct(&iface, neighbor, destination)
                .await
            {
                Ok(link) => return Ok(link),
                // Connected, but not to `destination` (a stale endpoint someone else holds now) or the
                // challenge got lost — remember the error and race the rest.
                Err(error) => last_error = Some(error),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            if unanswered.is_empty() {
                NetworkError::NoPathToDestination(destination)
            } else {
                NetworkError::NoAnswer { destination, attempts: unanswered.join("; ") }
            }
        }))
    }

    /// Dial only the supplied UDP endpoints over direct QUIC.
    /// `Ok(None)`: a live direct QUIC path to `destination` is there already (another dial got it
    /// while this one waited its turn) — nothing to open, and no second `Link` for the caller to
    /// register over the one it holds.
    pub async fn dial_udp_direct(
        &self,
        destination: NodeAddress,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Option<Link>, NetworkError> {
        if destination == self.local_address {
            return Err(NetworkError::DialSelf);
        }
        if self.transport_preference() == TransportPreference::Tcp || self.direct_refused(&destination) {
            return Err(NetworkError::NoPathToDestination(destination));
        }
        // The beacon's local candidates are private; a local address that belongs to a FOREIGN
        // network is usually silent, so bound those attempts well under the QUIC handshake timeout.
        // Reflexive/forwarded candidates are WAN and keep `None` (the full handshake timeout):
        // address class separates the two, no extra parameter needed.
        let joined = &endpoints;
        self.in_dial_turn(destination, &endpoints, |turn| async move {
            // A dial that waited its turn behind one that connected has nothing left to open. Only
            // QUIC counts: this is also the leg that brings a peer held over TCP back to QUIC.
            if self.has_live_direct_path(&destination, InterfaceKind::QuicOverUdp) {
                return Ok(None);
            }
            let mut candidates = self.interfaces.iter()
                .filter(|iface| iface.kind() == InterfaceKind::QuicOverUdp)
                .flat_map(|iface| {
                    joined.iter().map(move |addr| {
                        let deadline =
                            is_local_dial_address(addr.ip()).then_some(LOCAL_DIAL_TIMEOUT);
                        (Arc::clone(iface), addr.to_string(), deadline)
                    })
                })
                .collect();
            let arrivals = self.udp_arrivals(&turn);
            self.dial_direct_candidates(destination, &mut candidates, Some(arrivals))
                .await
                .map(Some)
        })
        .await
    }

    /// Use the mesh owner's task tracker for the dial work started by the dispatcher.
    pub fn set_dial_spawner(&self, spawn: impl Fn(DialWork) + Send + Sync + 'static) {
        *self.dial_spawner.lock() = Some(Box::new(spawn));
    }

    fn spawn_dial_work(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        if let Some(spawn) = self.dial_spawner.lock().as_ref() {
            spawn(Box::pin(work));
            return;
        }
        let stopped = self.registration_stopped.lock();
        if !*stopped {
            let mut tasks = self.background_tasks.lock();
            tasks.retain(|task| !task.is_finished());
            tasks.push(tokio::spawn(work));
        }
    }

    /// Send an event when a peer can upgrade from TCP or gains a fresh UDP address.
    pub fn observe_direct_paths(
        &self,
        requests: mpsc::UnboundedSender<UdpUpgradeRequest>,
    ) {
        *self.udp_upgrade_requests.lock() = Some(requests);
    }

    fn request_udp_upgrade(&self, peer: NodeAddress, fresh_address: bool) {
        if self.transport_preference() != TransportPreference::Auto {
            return;
        }
        let epoch = {
            let paths = self.peer_paths.lock();
            let Some(paths) = paths.get(&peer) else { return };
            let mut paths = paths.lock();
            if !paths.udp_upgrade_needed() {
                return;
            }
            if fresh_address {
                paths.upgrade_epoch += 1;
            }
            paths.upgrade_epoch
        };
        if fresh_address {
            self.direct_path_changes.send_modify(|_| {});
        }
        if let Some(tx) = self.udp_upgrade_requests.lock().as_ref() {
            let _ = tx.send((peer, tokio::time::Instant::now(), (*self.direct_path_changes.borrow(), epoch)));
        }
    }

    /// The value changes on policy changes. Path changes also wake receivers.
    pub fn direct_path_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.direct_path_changes.subscribe()
    }

    /// Identifies the current uninterrupted period when this peer can upgrade from TCP.
    pub fn udp_upgrade_key(&self, peer: &NodeAddress) -> Option<(u64, u64)> {
        let stopped = self.registration_stopped.lock();
        if *stopped || self.transport_preference() != TransportPreference::Auto || self.direct_refused(peer) {
            return None;
        }
        let paths = self.peer_paths.lock();
        let paths = paths.get(peer)?.lock();
        paths.udp_upgrade_needed().then(|| (*self.direct_path_changes.borrow(), paths.upgrade_epoch))
    }

    /// Earliest automatic UDP upgrade while a peer has a usable direct TCP hop.
    pub fn udp_upgrade_not_before(&self, peer: &NodeAddress) -> Option<Instant> {
        let paths = self.peer_paths.lock();
        let paths = paths.get(peer)?.lock();
        let demotion = paths.udp_demotion?;
        (demotion.defer_upgrade && demotion.until > Instant::now() && paths.udp_upgrade_needed())
            .then_some(demotion.until)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_udp_timeout_cooldown_for_test(&mut self, cooldown: Duration) {
        self.udp_timeout_cooldown = cooldown;
    }

    pub fn udp_dial_hints(&self, peer: &NodeAddress) -> Vec<SocketAddr> {
        let mut endpoints = self.peer_book.lock().get(peer)
            .map(|record| record.advertised_addresses.clone())
            .unwrap_or_default();
        let verified = self.peer_paths.lock().get(peer)
            .and_then(|paths| paths.lock().last_verified_udp_endpoint);
        if let Some(verified) = verified.filter(|address| !endpoints.contains(address)) {
            endpoints.push(verified);
        }
        endpoints
    }

    /// Dial `destination` at caller-supplied `endpoints` learned out-of-band (e.g. via
    /// serverless rendezvous), not from a multicast announce. Merges the endpoints into
    /// the address book, then runs the normal [`dial`](Self::dial) — identity is still
    /// proven by the mutual challenge against `destination`, so a wrong endpoint just
    /// fails to verify. This is the cross-network entry point: announces are
    /// LAN-multicast-local, so a peer on another network is only reachable once its
    /// endpoint arrives this way. See docs/decisions/serverless-bootstrap-rendezvous.md.
    pub async fn dial_at_endpoints(
        &self,
        destination: NodeAddress,
        endpoints: Vec<SocketAddr>,
    ) -> Result<Link, NetworkError> {
        self.remember_udp_dial_hints(destination, endpoints);
        self.dial(destination).await
    }

    pub fn remember_udp_dial_hints(&self, destination: NodeAddress, endpoints: Vec<SocketAddr>) {
        if endpoints.is_empty() {
            return;
        }
        let fresh_address = {
            let mut book = self.peer_book.lock();
            if !admit_peer_book_entry(&mut book, &destination) {
                return;
            }
            let record = book.entry(destination).or_insert_with(|| PeerRecord {
                pubkey: None,
                advertised_addresses: Vec::new(),
                capabilities: 0,
                tcp_listen_port: 0,
                heard_direct: false,
                announce_timestamp: 0,
            });
            let before = record.advertised_addresses.clone();
            merge_rendezvous_endpoints(&mut record.advertised_addresses, endpoints);
            record.advertised_addresses.iter().any(|address| !before.contains(address))
        };
        if fresh_address {
            self.request_udp_upgrade(destination, true);
        }
    }

    /// Run the identity challenge against `destination` over `iface`'s freshly-connected `neighbor`
    /// and, on success, register a `Direct` path + return the verified Link. The direct-dial core
    /// shared by [`dial`](Self::dial) (first-success across every interface) and
    /// [`dial_over_transport`](Self::dial_over_transport) (one pinned transport), so the
    /// challenge → register → Link-build stay in lock-step. On failure the half-registered outbound
    /// challenge is cleaned up. Does NOT coalesce onto an existing connection — the transport-pinned
    /// caller deliberately wants a fresh per-transport link.
    async fn challenge_and_register_direct(
        &self,
        iface: &InterfaceHandle,
        neighbor: NeighborId,
        destination: NodeAddress,
    ) -> Result<Link, NetworkError> {
        let nonce = fresh_challenge_nonce();
        let mut adoption = AdoptedDialGuard {
            challenges: Arc::clone(&self.outbound_challenges),
            pending_data: Arc::clone(&self.pending_data),
            iface: Arc::clone(iface),
            neighbor: neighbor.clone(),
            nonce,
            armed: true,
        };
        let peer = self.run_dialer_challenge(iface, &neighbor, destination, nonce).await?;
        let link = self.commit_direct_link(iface, &neighbor, peer, nonce, true)?;
        adoption.armed = false;
        Ok(link)
    }

    fn commit_direct_link(
        &self,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
        peer: NodeAddress,
        nonce: [u8; CHALLENGE_NONCE_BYTES],
        initiated_locally: bool,
    ) -> Result<Link, NetworkError> {
        let stopped = self.registration_stopped.lock();
        if *stopped || self.carrier_refused(iface, neighbor) || self.direct_refused(&peer) {
            return Err(NetworkError::ChallengeRejected("direct path refused at registration".to_string()));
        }
        if peer == self.local_address {
            return Err(NetworkError::DialSelf);
        }
        let mut challenges = self.outbound_challenges.lock();
        if !challenges.get(neighbor).is_some_and(|challenge| challenge.nonce == nonce) {
            return Err(NetworkError::ChallengeFailed);
        }
        if !iface.mark_verified(neighbor) {
            return Err(NetworkError::ChallengeFailed);
        }
        let challenge = challenges.remove(neighbor).expect("the matching challenge is locked");
        let paths = self.register_path(peer, neighbor.clone(), Arc::clone(iface), PathQuality::Direct, initiated_locally);
        let channels = self.register_verified_link(neighbor, peer);
        drop(challenges);
        if let Some(observed) = challenge.observed {
            self.handle_observed_address(observed, neighbor);
        }
        if let Some(request) = challenge.dial_back {
            self.handle_dial_back_request(request, iface, neighbor);
        }
        if iface.kind() == InterfaceKind::Tcp {
            self.request_udp_upgrade(peer, false);
        }
        self.direct_path_changes.send_modify(|_| {});
        let _ = self.verified_hops_tx.try_send(VerifiedHop {
            peer,
            neighbor: neighbor.clone(),
            iface: Arc::clone(iface),
            have: challenge.have,
        });
        Ok(Link {
            local: self.local_address,
            destination: peer,
            paths,
            inbox: AsyncMutex::new(channels.inbox_rx),
            datagram_inbox: AsyncMutex::new(channels.datagram_rx),
        })
    }

    /// Establish a verified DIRECT link to `destination` over ONE SPECIFIC transport, dialing it at `endpoint`
    /// — an interface-specific string, as `connect_endpoint` takes it. Two users: the R1a
    /// connection-quality ladder (the transport's OWN address: the UDP endpoint for
    /// `QuicOverUdp`, the TCP listener for the `Tcp` hop). Unlike [`dial`](Self::dial) this
    /// (a) PINS the transport (selects the interface by `transport` kind) rather than taking the first
    /// interface that connects, and (b) does NOT coalesce onto a link over the OTHER transport — so a
    /// node can hold an A↔R-TCP (rung-0 base) AND an A↔R-UDP (rung-1) link to the SAME relay at once.
    ///
    /// The two transport links MUST land DISTINCT `NeighborId`s — which they do precisely because each
    /// is dialed at its own endpoint (`:8443` TCP vs `:443` UDP). Were they to collide (e.g. both
    /// dialed at `:443`) the relay's `PathSet` (keyed by neighbour) would collapse them into one
    /// Direct path — the climber would have nothing to add — AND pruning one transport on its death
    /// would tear the other down too (regressing the rung-0 self-heal). The climber
    /// (`upgrade_relay_transports`) then registers each relayed peer a path over both A↔R transports.
    ///
    /// Returns the verified Link. The dual-transport autoconnect keeps the TCP base as the relay's
    /// canonical link and DISCARDS the UDP one — only the Direct PATH it registered matters; the
    /// identity-keyed inbox is reused, never orphaned (same pattern as `upgrade_relay_links_via_punch`).
    /// See docs/decisions/connection-quality-ladder.md.
    pub async fn dial_over_transport(
        &self,
        destination: NodeAddress,
        endpoint: &str,
        transport: InterfaceKind,
    ) -> Result<Link, NetworkError> {
        if destination == self.local_address {
            return Err(NetworkError::DialSelf);
        }
        let iface = self
            .interfaces
            .iter()
            .find(|i| i.kind() == transport)
            .cloned()
            .ok_or(NetworkError::NoPathToDestination(destination))?;
        let neighbor = iface.connect_endpoint(endpoint).await.map_err(|error| {
            NetworkError::NoAnswer { destination, attempts: format!("{endpoint} {error}") }
        })?;
        self.challenge_and_register_direct(&iface, neighbor, destination)
            .await
    }


    /// R1a — do we already hold a DIRECT path to `peer` over an interface of `transport` kind? Lets
    /// the dual-transport autoconnect skip re-dialing a transport link it already has. Direct only: a
    /// relay reached over `Tcp` also makes RELAYED paths to third parties carry a `Tcp` interface,
    /// and those say nothing about holding the peer's own TCP listener.
    /// A direct path over `transport` whose neighbour is still verified (not one liveness pruned).
    fn has_live_direct_path(&self, peer: &NodeAddress, transport: InterfaceKind) -> bool {
        let Some(set) = self.peer_paths.lock().get(peer).cloned() else {
            return false;
        };
        let neighbors: Vec<NeighborId> = set
            .lock()
            .paths
            .iter()
            .filter(|p| matches!(p.quality, PathQuality::Direct) && p.iface.kind() == transport)
            .map(|p| p.neighbor.clone())
            .collect();
        let verified = self.verified_neighbors.lock();
        neighbors.iter().any(|neighbor| verified.contains_key(neighbor))
    }

    pub fn has_transport_path(&self, peer: &NodeAddress, transport: InterfaceKind) -> bool {
        self.peer_paths
            .lock()
            .get(peer)
            .map(|set| {
                set.lock()
                    .paths
                    .iter()
                    .any(|p| matches!(p.quality, PathQuality::Direct) && p.iface.kind() == transport)
            })
            .unwrap_or(false)
    }

    /// R1a connection-quality-ladder FAIL-BACK: flag `peer`'s direct-UDP path as degraded so `best()`
    /// prefers the reliable direct-TCP listener for [`UDP_DEMOTE_DURATION`]. Called by the app when a
    /// message stayed undelivered over the (phantom) UDP link — the asymmetric-mobile case where UDP
    /// inbound keeps the path from ever pruning while outbound is dead. Returns whether the peer had a
    /// path set to flag. See docs/decisions/connection-quality-ladder.md + tcp-direct-peer-fallback.md.
    pub fn demote_udp_direct(&self, peer: &NodeAddress) -> bool {
        if let Some(set) = self.peer_paths.lock().get(peer) {
            let mut set = set.lock();
            let now = Instant::now();
            if !set.udp_demotion.is_some_and(|demotion| {
                demotion.defer_upgrade && demotion.until > now
            }) {
                set.udp_demotion = Some(UdpDemotion {
                    until: now + UDP_DEMOTE_DURATION,
                    defer_upgrade: false,
                });
            }
            true
        } else {
            false
        }
    }

    /// Whether accepting an inbound `Tcp` hop should demote `peer`'s direct UDP: only when the peer
    /// has no DIRECT UDP path right now. A relay accepting a client's rung-0 TCP link has no such
    /// UDP path to that client, so it demotes — but when the client already holds a direct UDP link,
    /// demoting would pin the relay to TCP even though UDP is up. A direct UDP path that comes up
    /// later clears the demotion (see `register_path`).
    fn should_demote_udp_for_tcp_hop(&self, peer: &NodeAddress) -> bool {
        self.direct_udp_paths(peer).is_empty()
    }

    /// Every DIRECT path to `peer` over a native `Tcp` hop.
    fn direct_tcp_paths(&self, peer: &NodeAddress) -> Vec<PeerPath> {
        self.peer_paths
            .lock()
            .get(peer)
            .map(|set| {
                set.lock()
                    .paths
                    .iter()
                    .filter(|p| {
                        matches!(p.quality, PathQuality::Direct)
                            && p.iface.kind() == InterfaceKind::Tcp
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Every DIRECT path to `peer` over the native UDP transport (the UDP hop being replaced).
    fn direct_udp_paths(&self, peer: &NodeAddress) -> Vec<PeerPath> {
        self.peer_paths
            .lock()
            .get(peer)
            .map(|set| {
                set.lock()
                    .paths
                    .iter()
                    .filter(|p| {
                        matches!(p.quality, PathQuality::Direct)
                            && p.iface.kind() == InterfaceKind::QuicOverUdp
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn tcp_hop_iface(&self) -> Option<InterfaceHandle> {
        self.interfaces
            .iter()
            .find(|iface| iface.kind() == InterfaceKind::Tcp)
            .cloned()
    }

    /// Close every direct `Tcp` hop to `peer` (used when UDP takes over or the user switches back).
    async fn close_tcp_paths(&self, peer: &NodeAddress) -> bool {
        let paths = self.direct_tcp_paths(peer);
        if paths.is_empty() {
            return false;
        }
        for path in paths {
            path.iface.close_neighbor(&path.neighbor);
            self.prune_path(&path.neighbor);
        }
        true
    }

    /// What public STUN says about us, asked from the socket of the native-UDP QUIC transport — the
    /// socket peers dial. The first interface whose servers agree wins; without a consensus, the
    /// first probe that was asked at all (so a lone answer or the silence is still reported). `None`
    /// only when no interface can ask.
    pub async fn stun_probe(
        &self,
        servers: &[&str],
        timeout: Duration,
    ) -> Option<omni_net_primitives::stun::StunProbe> {
        let mut first = None;
        for iface in &self.interfaces {
            if let Some(probe) = iface.stun_probe(servers, timeout).await {
                if probe.consensus().is_some() {
                    return Some(probe);
                }
                first.get_or_insert(probe);
            }
        }
        first
    }

    /// Fail-over / user switch: make sure `peer` has a live TCP hop, dialing its TCP listener
    /// at `tcp_listener` if there is none. This no longer migrates a QUIC connection: a TCP hop is
    /// its own path of kind `Tcp` next to the UDP one.
    pub async fn route_peer_over_tcp(&self, peer: &NodeAddress, tcp_listener: SocketAddr) -> io::Result<bool> {
        if self.transport_preference() == TransportPreference::Quic {
            return Ok(false);
        }
        if self.has_transport_path(peer, InterfaceKind::Tcp) {
            return Ok(true);
        }
        match self.dial_over_tcp_listener(*peer, tcp_listener).await {
            Ok(_) => {
                // A change of hop, not a migration: the TCP path is up, so drop the direct UDP
                // path(s) it replaces. The peer can climb back via `upgrade_peer_to_udp`.
                for path in self.direct_udp_paths(peer) {
                    path.iface.close_neighbor(&path.neighbor);
                    self.prune_path(&path.neighbor);
                }
                Ok(true)
            }
            Err(error) => {
                crate::tcp_trace::tcp_trace(
                    "tcp-hop/route-tcp-listener",
                    &format!("peer={peer:?} tcp_listener={tcp_listener} failed: {error}"),
                );
                Ok(false)
            }
        }
    }

    /// FIRST CONTACT (or an explicit user action) over the peer's TCP listeners: race every supplied
    /// listener with a TLS hop plus the usual identity challenge, and register the first that answers
    /// as a `Direct` path of kind `Tcp`.
    ///
    /// Mirrors [`dial_udp_direct`](Self::dial_udp_direct): a peer's public `tcp_direct` (UPnP) can be
    /// unreachable from us (no hairpin) while its `local_tcp` works, and a foreign local address is
    /// usually silent. Local-class listeners get the short `LOCAL_DIAL_TIMEOUT`; public ones keep the
    /// full connect timeout, so a dead public listener cannot hide a working local one. An empty list
    /// yields `NoPathToDestination`; callers that need `Ok(false)` check emptiness themselves.
    pub async fn dial_over_tcp_listeners(
        &self,
        peer: NodeAddress,
        listeners: Vec<SocketAddr>,
    ) -> Result<Link, NetworkError> {
        if peer == self.local_address {
            return Err(NetworkError::DialSelf);
        }
        if self.transport_preference() == TransportPreference::Quic || self.direct_refused(&peer) {
            return Err(NetworkError::NoPathToDestination(peer));
        }
        let iface = self
            .tcp_hop_iface()
            .ok_or(NetworkError::NoPathToDestination(peer))?;
        let mut candidates: VecDeque<(InterfaceHandle, String, Option<Duration>)> = listeners
            .iter()
            .map(|addr| {
                let deadline = is_local_dial_address(addr.ip()).then_some(LOCAL_DIAL_TIMEOUT);
                (Arc::clone(&iface), addr.to_string(), deadline)
            })
            .collect();
        self.dial_direct_candidates(peer, &mut candidates, None)
            .await
    }

    /// FIRST CONTACT (or an explicit user action) over one TCP listener. Thin wrapper over
    /// [`dial_over_tcp_listeners`](Self::dial_over_tcp_listeners) so `route_peer_over_tcp` and the
    /// single-listener call sites keep their semantics.
    pub async fn dial_over_tcp_listener(
        &self,
        peer: NodeAddress,
        tcp_listener: SocketAddr,
    ) -> Result<Link, NetworkError> {
        self.dial_over_tcp_listeners(peer, vec![tcp_listener]).await
    }

    /// Dialing side of the TCP hole punch: `stream` is a TCP connection from our TCP listener's port to the
    /// peer's punch address. That side is the TLS CLIENT (it dialed); the listener's accepted
    /// connection goes through `TcpHopInterface::serve` as an ordinary TLS server. `punch` and
    /// `tcp_listen_port` are informational — the stream already leaves the TCP listener's port.
    pub async fn dial_over_punched(
        &self,
        peer: NodeAddress,
        punch: SocketAddr,
        stream: tokio::net::TcpStream,
        tcp_listen_port: u16,
    ) -> Result<Link, NetworkError> {
        if self.transport_preference() == TransportPreference::Quic {
            return Err(NetworkError::NoPathToDestination(peer));
        }
        let _ = (punch, tcp_listen_port);
        let iface = self
            .tcp_hop_iface()
            .ok_or(NetworkError::NoPathToDestination(peer))?;
        let neighbor = iface
            .connect_tcp_over(stream)
            .await
            .map_err(|error| NetworkError::NoAnswer {
                destination: peer,
                attempts: format!("punched stream: {error}"),
            })?;
        self.challenge_and_register_direct(&iface, neighbor, peer)
            .await
    }

    /// No mux route to forget any more: a punched stream that produced no link just closes.
    pub fn forget_punched_route(&self, _punch: SocketAddr) {}

    /// transport upgrade: try a direct UDP path to `udp`; on success close the peer's TCP hop(s).
    /// Only ADDS a path after the mutual challenge proves UDP works, so a blocked UDP path leaves
    /// the TCP hop carrying the link untouched.
    pub async fn upgrade_peer_to_udp(&self, peer: NodeAddress, udp: SocketAddr) -> bool {
        if self.transport_preference() == TransportPreference::Tcp
            || self.udp_upgrade_not_before(&peer).is_some()
        {
            return false;
        }
        if !self.peer_on_tcp_listener(&peer) {
            return false;
        }
        for iface in &self.interfaces {
            if iface.kind() != InterfaceKind::QuicOverUdp {
                continue;
            }
            let Ok(neighbor) = iface.connect_endpoint(&udp.to_string()).await else {
                continue;
            };
            if self
                .challenge_and_register_direct(iface, neighbor, peer)
                .await
                .is_ok()
            {
                self.close_tcp_paths(&peer).await;
                crate::tcp_trace::tcp_trace(
                    "tcp-hop/upgrade-udp",
                    &format!("peer={peer:?} udp={udp} UDP path up; TCP hop closed"),
                );
                return true;
            }
        }
        crate::tcp_trace::tcp_trace(
            "tcp-hop/upgrade-udp",
            &format!("peer={peer:?} udp={udp} FAILED — staying on TCP"),
        );
        false
    }

    /// Close the peer's TCP hop path(s) — switch back to UDP or a user choice.
    pub async fn route_peer_over_udp(&self, peer: &NodeAddress) -> bool {
        self.close_tcp_paths(peer).await
    }

    /// Establish an outbound Link to `destination` over a multi-hop path: resolve
    /// the next-hop from the routing table and reuse our verified connection to
    /// that neighbor. The destination is NOT challenged (it isn't our neighbor;
    /// its identity is established E2E above mesh). `Link::send` addresses
    /// `to = destination` over the next-hop neighbor, which relays it onward
    /// (см. `decide_data_forward`). Returns `None` if there is no known route or
    /// no live verified connection to the next-hop.
    fn dial_multihop(&self, destination: NodeAddress) -> Option<Link> {
        let stopped = self.registration_stopped.lock();
        if *stopped {
            return None;
        }
        let entry = self.path_table.lookup(&destination, Instant::now())?;
        // Reuse the direct link to the next-hop — it must already be verified.
        let next_hop_identity = *self.verified_neighbors.lock().get(&entry.next_hop_neighbor)?;
        let iface = self
            .interfaces
            .iter()
            .find(|i| i.id() == entry.next_hop_interface)?;
        if self.carrier_refused(iface, &entry.next_hop_neighbor) {
            return None;
        }
        // Register the reliable inbox keyed by `destination` so replies route back.
        let channels = self.register_routed_link_channels(destination);
        // `cost == 0` IS NOT A RELAY, and calling it one was a live-observed lie.
        //
        // `PathEntry::cost` documents itself: "0 = direct neighbor". An announce arrives with
        // `hop_count = 0` only from the originator, so a cost-0 entry means the destination IS the
        // next hop — the verified neighbour we just checked for above is the destination itself.
        // Reaching here with cost 0 is normal and useful: the outbound dial failed while an INBOUND
        // verified connection to that same peer exists (live 2026-08-29: the peer had no IPv6 and
        // could not dial back, so reusing the connection the other side opened was its only path).
        // Reusing it is right. Labelling it `Relay { hops: 0 }` was not, and it cost three things
        // beyond the wrong word in the UI:
        //   - `register_path` seeds the relay dead clock for relay paths only ("Direct peers are
        //     covered by per-neighbour liveness, so they need no seed here") — a direct link got a
        //     clock it must not have;
        //   - `peer_link_quality` puts the relay arm behind `relay_peer_fresh_at`, a gate the same
        //     file says a direct path does not need;
        //   - the unreachable→relay transition fires a punch-upgrade ("Direct paths never signal
        //     (already the goal)") — we chased an upgrade for a link that was already direct.
        // See docs/bugs/direct-link-reported-as-relay-with-zero-hops.md.
        //
        // The deciding fact is WHO the next hop is, not the cost number: cost 0 was the first place
        // this surfaced, but the route to a neighbour's own identity was also written as cost 1 (the
        // per-frame liveness seed, PathRequest/PathReply), and that `Relay { hops: 1 }` then
        // overwrote the Direct path over the SAME neighbour in `PathSet::add` — live 2026-09-24, a
        // two-node pair stuck at `online_via_relay relay_hops=1` with no third node anywhere.
        // Same test as `arrival_is_the_origin` for inbound frames.
        // See docs/bugs/a-direct-neighbour-was-costed-as-one-relay-hop.md.
        let quality = if next_hop_identity == destination {
            PathQuality::Direct
        } else {
            // Someone else is the next hop, so there is at least one intermediary even if a table
            // entry claims cost 0 (e.g. the neighbour's identity changed under the same ip:port).
            PathQuality::Relay { hops: entry.cost.max(1) }
        };
        let paths = self.register_path(
            destination,
            entry.next_hop_neighbor,
            Arc::clone(iface),
            quality,
            // Not a connection we opened either way: at cost 0 it is the peer's inbound connection,
            // above it, someone else's hop.
            false,
        );
        Some(Link {
            local: self.local_address,
            destination,
            paths,
            inbox: AsyncMutex::new(channels.inbox_rx),
            datagram_inbox: AsyncMutex::new(channels.datagram_rx),
        })
    }

    // ===== Reactive path discovery (R3, AODV-style) =================================================
    // announce is single-hop, so the path_table never organically learns cost≥2 routes. When a dial
    // has no direct/known path, `discover_path` floods a PathRequest; relays reply if they are (or
    // know a route to) the target, else re-broadcast; the PathReply routes back to `origin` over the
    // reverse route the request set up, filling the forward route along the way. This is what makes
    // "one connected peer → reach the whole mesh" real. See docs/decisions/omni-network-model.md (D6).

    /// Unicast `wire` to every verified path-neighbour except `exclude` (the arrival hop). Mirrors
    /// `liveness_plan`'s neighbour enumeration (peer_paths → one iface per neighbour). Best-effort.
    async fn broadcast_to_verified_neighbours(&self, wire: &[u8], exclude: Option<&NeighborId>) {
        for (neighbor, iface) in self.neighbours_on_paths() {
            if exclude != Some(&neighbor) {
                let _ = iface.send_frame(&neighbor, wire).await;
            }
        }
    }

    /// Every neighbour some path goes over, with its interface.
    fn neighbours_on_paths(&self) -> HashMap<NeighborId, InterfaceHandle> {
        let mut map: HashMap<NeighborId, InterfaceHandle> = HashMap::new();
        let paths = self.peer_paths.lock();
        for set in paths.values() {
            for path in &set.lock().paths {
                map.entry(path.neighbor.clone())
                    .or_insert_with(|| path.iface.clone());
            }
        }
        map
    }

    /// Flood a PathRequest for `target` and wait (bounded) for a PathReply to fill its route. Called
    /// by `dial` when there's no direct address and no known route. No-op-ish if we have no verified
    /// neighbours to flood to.
    async fn discover_path(&self, target: NodeAddress) {
        // Nothing to flood to → don't waste the wait (e.g. an isolated node, or a maintenance dial
        // with no verified neighbours yet). Keeps a failed/early dial fast.
        if self.verified_neighbors.lock().is_empty() {
            return;
        }
        let started = Instant::now();
        let deadline = started + PATH_REQUEST_TIMEOUT;
        // Asked again while waiting: a relay we linked to a moment ago drops a request that comes before
        // it has verified us, and one lost frame would cost the whole wait and the relay's good name.
        let mut ask_at = started;
        let mut ask_again_in = PATH_REQUEST_AGAIN;
        while Instant::now() < deadline {
            if Instant::now() >= ask_at {
                self.send_path_request(target).await;
                ask_at = Instant::now() + ask_again_in;
                ask_again_in *= 2;
            }
            if self.has_usable_route(&target) {
                net_trace(&format!("PATH_REQ target={target:?} learned in {}ms", started.elapsed().as_millis()));
                return; // route learned → dial_multihop can proceed
            }
            tokio::time::sleep(PATH_REQUEST_POLL).await;
        }
        net_trace(&format!("PATH_REQ target={target:?} TIMEOUT"));
    }

    /// Whether a route to `target` is known and its next hop is still our neighbour.
    fn has_usable_route(&self, target: &NodeAddress) -> bool {
        self.path_table
            .lookup(target, Instant::now())
            .is_some_and(|entry| self.verified_neighbors.lock().contains_key(&entry.next_hop_neighbor))
    }

    /// Ask every neighbour once for a way to `target`.
    async fn send_path_request(&self, target: NodeAddress) {
        let wire = self.path_request_wire(target);
        self.broadcast_to_verified_neighbours(&wire, None).await;
        net_trace(&format!(
            "PATH_REQ target={target:?} neighbours={}",
            self.verified_neighbors.lock().len()
        ));
    }

    /// The peers we want a way to, most wanted first — the whole list each time. Whoever becomes our
    /// neighbour is asked for the ones without a link right away: on a start in a new network the first
    /// contact to link often knows the others, and that is many seconds sooner than the couriers.
    /// A peer that was not on the list is asked for at the neighbours we already have.
    pub fn seek(self: &Arc<Self>, peers: Vec<NodeAddress>) {
        let is_new = {
            let mut sought = self.sought.lock();
            let is_new = peers.iter().any(|peer| !sought.contains(peer));
            *sought = peers;
            is_new
        };
        if is_new {
            for (neighbour, iface) in self.neighbours_on_paths() {
                self.ask_for_sought(neighbour, iface);
            }
        }
    }

    /// The next sought peer a neighbour has a way to; `None` once the network is gone.
    pub async fn next_found_way(&self) -> Option<NodeAddress> {
        self.found_ways_rx.lock().await.recv().await
    }

    fn ask_for_sought(self: &Arc<Self>, neighbor: NeighborId, iface: InterfaceHandle) {
        if !self.relay_enabled || !self.allows_routes() || self.sought.lock().is_empty() {
            return;
        }
        let net = Arc::clone(self);
        self.spawn_dial_work(async move {
            // Twice: a neighbour that has not verified us yet drops the first.
            for pause in [Duration::ZERO, PATH_REQUEST_AGAIN] {
                tokio::time::sleep(pause).await;
                let sought = net.sought.lock().clone();
                let without_way = sought
                    .into_iter()
                    .filter(|peer| {
                        net.peer_link_quality(peer).is_none() && !net.has_usable_route(peer)
                    })
                    .take(SOUGHT_AT_ONCE);
                for peer in without_way {
                    let _ = iface
                        .send_frame(&neighbor, &net.path_request_wire(peer))
                        .await;
                }
            }
        });
    }

    fn path_request_wire(&self, target: NodeAddress) -> Vec<u8> {
        let nonce = self
            .path_request_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Mark our own request seen so its echo can't loop back through us.
        self.seen_path_requests
            .lock()
            .note((self.local_address, nonce));
        self.note_pending_path_request(self.local_address, nonce, target);
        let mut request = PathRequestFrame {
            origin: self.local_address,
            target,
            nonce,
            hop_limit: PATH_REQUEST_DEFAULT_HOP_LIMIT,
            signature: Vec::new(),
        };
        request.sign(&self.identity);
        NetworkFrame::PathRequest(request).encode_to_wire()
    }

    /// Remember a PathRequest we sent or relayed, so its replies are taken (`path_reply_expected`).
    fn note_pending_path_request(&self, origin: NodeAddress, nonce: u64, target: NodeAddress) {
        let now = Instant::now();
        let mut pending = self.pending_path_requests.lock();
        pending.retain(|_, (_, at)| now.duration_since(*at) < PATH_REPLY_WINDOW);
        if pending.len() >= MAX_PENDING_PATH_REQUESTS {
            let oldest = pending.iter().min_by_key(|(_, (_, at))| *at).map(|(key, _)| *key);
            if let Some(key) = oldest {
                pending.remove(&key);
            }
        }
        pending.insert((origin, nonce), (target, now));
    }

    /// Whether `rep` answers a PathRequest we sent or relayed, for the same target, recently.
    fn path_reply_expected(&self, rep: &PathReplyFrame) -> bool {
        self.pending_path_requests
            .lock()
            .get(&(rep.origin, rep.nonce))
            .is_some_and(|(target, at)| *target == rep.target && at.elapsed() < PATH_REPLY_WINDOW)
    }

    /// Anti-eclipse/DoS admission for a path-control frame from `neighbor`: false (drop) once the
    /// neighbour exceeds `PATH_CONTROL_RATE_MAX` accepted frames in the current sliding window. A
    /// verified neighbour is only a route candidate — this caps a malicious one's request-flood
    /// amplification + reply pollution without hurting honest discovery (a few frames per dial).
    fn path_control_admit(&self, neighbor: &NeighborId) -> bool {
        let now = Instant::now();
        let mut quota = self.path_control_quota.lock();
        let entry = quota.entry(neighbor.clone()).or_insert((now, 0));
        if now.duration_since(entry.0) >= PATH_CONTROL_RATE_WINDOW {
            *entry = (now, 0); // window elapsed → reset
        }
        entry.1 += 1;
        entry.1 <= PATH_CONTROL_RATE_MAX
    }

    /// Handle an inbound PathRequest: record the reverse route to `origin`, then answer (we are /
    /// know a route to `target`) or re-broadcast. Verified-neighbour-gated (anti-open-relay),
    /// per-neighbour rate-limited (anti-eclipse/DoS), and deduped by `(origin, nonce)` (loop/flood).
    async fn handle_path_request(
        &self,
        req: PathRequestFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return; // only relay/answer requests from a verified neighbour
        }
        if !self.path_control_admit(neighbor) {
            return; // neighbour over its path-control rate budget — drop
        }
        // Only a request its origin signed leaves a route to the origin (V-07). Checked before the
        // dedup, so a forged copy cannot use up the real request's (origin, nonce).
        if !req.verify() {
            return;
        }
        if !self.seen_path_requests.lock().note((req.origin, req.nonce)) {
            return; // already processed this request — drop (loop/dup)
        }
        if req.origin == self.local_address {
            return; // our own request echoed back
        }
        let now = Instant::now();
        let ttl = Duration::from_secs(DEFAULT_ANNOUNCE_TTL_SECONDS as u64);
        // Reverse route to the requester (so the reply + future data can route back). Cost in the
        // table's own unit — intermediaries, "0 = direct neighbor": a request straight from its
        // origin still carries the full hop limit and gives 0; each relay on the way took one off.
        // (It was `+ 1`, which filed the origin — our own neighbour — as one relay hop away.)
        let reverse_cost = PATH_REQUEST_DEFAULT_HOP_LIMIT.saturating_sub(req.hop_limit);
        self.path_table
            .update(req.origin, iface.id(), neighbor.clone(), reverse_cost, ttl, now);

        // Can we answer? We ARE the target (cost 0), or we know a route to it that doesn't point
        // back toward the requester (that would be a bogus loop).
        let reply_cost = if req.target == self.local_address {
            Some(0u8)
        } else {
            self.path_table
                .lookup(&req.target, now)
                .filter(|entry| entry.next_hop_neighbor != *neighbor)
                .map(|entry| entry.cost)
        };
        if let Some(cost) = reply_cost {
            let reply = NetworkFrame::PathReply(PathReplyFrame {
                origin: req.origin,
                target: req.target,
                nonce: req.nonce,
                cost,
            })
            .encode_to_wire();
            // Back toward origin = the neighbour this request arrived from.
            let _ = iface.send_frame(neighbor, &reply).await;
            return;
        }
        // No answer — re-broadcast onward (TTL-bounded), never back to the arrival neighbour.
        if req.hop_limit > 0 && self.direct_neighbour_count() <= PATH_REQUEST_FORWARD_NEIGHBOURS {
            self.note_pending_path_request(req.origin, req.nonce, req.target);
            let fwd = NetworkFrame::PathRequest(PathRequestFrame {
                hop_limit: req.hop_limit - 1,
                ..req
            })
            .encode_to_wire();
            self.broadcast_to_verified_neighbours(&fwd, Some(neighbor)).await;
        }
    }

    /// Handle an inbound PathReply: record the forward route to `target` via the replying neighbour,
    /// then — unless we're the origin — forward it toward `origin` over the reverse route the request
    /// established. Verified-gated; cost-bounded (a reply beyond the flood radius is bogus).
    async fn handle_path_reply(
        &self,
        rep: PathReplyFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if !self.path_control_admit(neighbor) {
            net_trace(&format!("PATH_REPLY target={:?} DROP over budget", rep.target));
            return; // neighbour over its path-control rate budget — drop (anti-eclipse/DoS)
        }
        if !self.path_reply_expected(&rep) {
            net_trace(&format!("PATH_REPLY target={:?} DROP unasked", rep.target));
            return;
        }
        net_trace(&format!("PATH_REPLY target={:?} origin={:?} cost={}", rep.target, rep.origin, rep.cost));
        // `rep.cost` is the replier's own cost to the target (0 when the replier IS the target).
        // From us, the replier is one more intermediary — unless it is the target itself, in which
        // case the target is our direct neighbour and the cost is 0, not 1.
        let replier_is_target = self.verified_neighbors.lock().get(neighbor) == Some(&rep.target);
        let our_cost = if replier_is_target { 0 } else { rep.cost.saturating_add(1) };
        if our_cost > PATH_REQUEST_DEFAULT_HOP_LIMIT {
            return; // beyond the flood radius — loop/abuse guard
        }
        let now = Instant::now();
        let ttl = Duration::from_secs(DEFAULT_ANNOUNCE_TTL_SECONDS as u64);
        self.path_table
            .update(rep.target, iface.id(), neighbor.clone(), our_cost, ttl, now);
        if rep.origin == self.local_address {
            // We initiated — the route is in the table; a dial waiting in `discover_path` picks it up,
            // and one we asked for on our own goes to the runtime.
            if self.sought.lock().contains(&rep.target)
                && self.peer_link_quality(&rep.target).is_none()
            {
                let _ = self.found_ways_tx.send(rep.target);
            }
            return;
        }
        // Forward toward origin over the reverse route, never back to the arrival neighbour.
        if let Some(entry) = self.path_table.lookup(&rep.origin, now) {
            if entry.next_hop_neighbor != *neighbor {
                if let Some(out) = self
                    .interfaces
                    .iter()
                    .find(|i| i.id() == entry.next_hop_interface)
                {
                    let fwd = NetworkFrame::PathReply(PathReplyFrame {
                        origin: rep.origin,
                        target: rep.target,
                        nonce: rep.nonce,
                        cost: our_cost,
                    })
                    .encode_to_wire();
                    let _ = out.send_frame(&entry.next_hop_neighbor, &fwd).await;
                }
            }
        }
    }

    /// Refresh the end-to-end last-seen for a peer's OWN identity (a routed `PeerPong` it answered, or
    /// `Data` it originated). Drives relay-only-peer liveness — see `peer_last_seen` +
    /// `RELAY_PEER_DEAD_AFTER` + docs/bugs/relay-presence-false-online-dead-peer.md.
    fn note_peer_seen(&self, peer: NodeAddress, reason: &str) {
        if peer == self.local_address {
            return;
        }
        net_trace(&format!("PEER_SEEN {peer:?} reason={reason}"));
        self.peer_last_seen.lock().insert(peer, Instant::now());
    }

    /// Refresh end-to-end last-seen from a routed `PeerPong`, but ONLY if its nonce matches the probe
    /// we most recently sent that peer. A stale / duplicate / relay-buffered pong (old nonce) must not
    /// re-seed liveness — that post-death reseed was the relay-presence FLAP (a dead peer kept being
    /// re-marked alive by a forwarded old pong). Mirrors the AutoNAT dial-back nonce gate. See
    /// docs/bugs/relay-presence-false-online-dead-peer.md.
    ///
    /// Not only the latest probe: one goes out every `LIVENESS_TICK` (4 s), and over a slow network a
    /// pong through a relay takes longer than that — each answer then found a newer nonce, was dropped
    /// as stale, and a live peer was pruned every 25 s (stand 2026-10-15, a bad public Wi-Fi: the call
    /// invite went out and the path was gone 2 s later). An answer to an earlier probe still in flight
    /// counts — as proof the peer was alive when THAT probe left, not now, so a pong a relay held back
    /// cannot carry a dead peer past its dead window.
    fn note_peer_pong(&self, peer: NodeAddress, nonce: u64) {
        let expected = self.peer_ping_nonce.lock().get(&peer).copied();
        let sent_at = self
            .peer_ping_sent
            .lock()
            .get(&peer)
            .and_then(|sent| sent.iter().find(|(n, _)| *n == nonce).map(|(_, at)| *at));
        if expected == Some(nonce) && sent_at.is_none() {
            self.note_peer_seen(peer, "peerpong");
        } else if let Some(at) = sent_at {
            net_trace(&format!("PEER_SEEN {peer:?} reason=peerpong sent_ago_ms={}", at.elapsed().as_millis()));
            let mut seen = self.peer_last_seen.lock();
            let last = seen.entry(peer).or_insert(at);
            if *last < at {
                *last = at;
            }
        } else {
            net_trace(&format!(
                "PEER_SEEN {peer:?} reason=peerpong DROP stale-nonce got={nonce} want={expected:?}"
            ));
        }
    }

    fn remember_peer_ping(&self, peer: NodeAddress, nonce: u64, at: Instant) {
        let mut sent = self.peer_ping_sent.lock();
        let probes = sent.entry(peer).or_default();
        probes.push_back((nonce, at));
        while probes.len() > PEER_PING_REMEMBERED {
            probes.pop_front();
        }
    }

    /// Handle a routed end-to-end liveness probe. Verified-gated + rate-limited (anti-amplification,
    /// like path-control). If we ARE the probed peer, answer with a `PeerPong` over the reverse first
    /// hop (the arrival neighbour); otherwise (a relay carrying it on) forward toward `to` via the
    /// path_table, hop-limited and never back to the arrival neighbour. See
    /// docs/bugs/relay-presence-false-online-dead-peer.md.
    async fn handle_peer_ping(
        &self,
        ping: PeerPingFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if !self.path_control_admit(neighbor) {
            return;
        }
        if ping.to == self.local_address {
            let pong = NetworkFrame::PeerPong(PeerPongFrame {
                from: self.local_address,
                to: ping.from,
                nonce: ping.nonce,
                hop_limit: PEER_PING_HOP_LIMIT,
            })
            .encode_to_wire();
            let _ = iface.send_frame(neighbor, &pong).await;
            return;
        }
        if ping.hop_limit == 0 || ping.from == self.local_address {
            return;
        }
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&ping.to, now) {
            if entry.next_hop_neighbor != *neighbor {
                if let Some(out) =
                    self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface)
                {
                    let fwd = NetworkFrame::PeerPing(PeerPingFrame {
                        from: ping.from,
                        to: ping.to,
                        nonce: ping.nonce,
                        hop_limit: ping.hop_limit - 1,
                    })
                    .encode_to_wire();
                    let _ = out.send_frame(&entry.next_hop_neighbor, &fwd).await;
                }
            }
        }
    }

    /// Handle a routed `PeerPong`. If addressed to us, the probed peer is alive end-to-end → refresh
    /// its per-peer last-seen (so its relay path is not pruned). Otherwise forward toward the prober
    /// (`to`) via the path_table, hop-limited. See docs/bugs/relay-presence-false-online-dead-peer.md.
    async fn handle_peer_pong(&self, pong: PeerPongFrame, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if !self.path_control_admit(neighbor) {
            return;
        }
        if pong.to == self.local_address {
            self.note_peer_pong(pong.from, pong.nonce);
            return;
        }
        if pong.hop_limit == 0 {
            return;
        }
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&pong.to, now) {
            if entry.next_hop_neighbor != *neighbor {
                if let Some(out) =
                    self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface)
                {
                    let fwd = NetworkFrame::PeerPong(PeerPongFrame {
                        from: pong.from,
                        to: pong.to,
                        nonce: pong.nonce,
                        hop_limit: pong.hop_limit - 1,
                    })
                    .encode_to_wire();
                    let _ = out.send_frame(&entry.next_hop_neighbor, &fwd).await;
                }
            }
        }
    }

    /// Route a DHT-proxy request (R7 Phase 2 mode b, `dht-over-peer.md`). Verified-gated +
    /// path-control-rate-limited (anti-amplification, like `PeerPing`). If addressed to us, deliver it to
    /// the app (`dht_proxy_request_tx` → `try_recv_dht_proxy_request`) — the opt-in gate + the
    /// `omni-dht-helper` IPC live in omni-app, which answers via `send_dht_proxy_response`. Otherwise
    /// (we're a relay carrying it on) forward toward `to` via the path_table, hop-limited and never back
    /// to the arrival neighbour (mirrors `handle_peer_ping`).
    async fn handle_dht_proxy_request(&self, req: DhtProxyRequestFrame, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if !self.path_control_admit(neighbor) {
            return;
        }
        // The app lets our own devices and approved contacts use our DHT, by `from`: a request
        // whose `from` did not sign it is neither served nor carried on (V-20).
        if !req.verify() {
            return;
        }
        if req.to == self.local_address {
            // Deliver to the app to serve via its local omni-dht-helper (the opt-in gate + the helper
            // IPC live in omni-app, which holds the endpoint); it answers with `send_dht_proxy_response`.
            // Best-effort: a full channel (no app draining / not a proxy) just drops the request — the
            // requester times out and falls back (N-of-many). See docs/decisions/dht-over-peer.md.
            net_trace(&format!(
                "DHT_PROXY req from={:?} req_id={} op={:?} -> app",
                req.from, req.req_id, req.op
            ));
            let _ = self.dht_proxy_request_tx.try_send(req);
            self.app_ready.notify_one();
            return;
        }
        if req.hop_limit == 0 || req.from == self.local_address {
            return;
        }
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&req.to, now) {
            if entry.next_hop_neighbor != *neighbor {
                if let Some(out) =
                    self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface)
                {
                    let fwd = NetworkFrame::DhtProxyRequest(DhtProxyRequestFrame {
                        hop_limit: req.hop_limit - 1,
                        ..req
                    })
                    .encode_to_wire();
                    let _ = out.send_frame(&entry.next_hop_neighbor, &fwd).await;
                }
            }
        }
    }

    /// Route a DHT-proxy response back toward the requester (`to`). If addressed to us, complete the
    /// awaiting requester by matching `req_id` in `dht_proxy_pending` (an unknown/late id is dropped).
    /// Otherwise forward toward `to`, hop-limited.
    async fn handle_dht_proxy_response(&self, resp: DhtProxyResponseFrame, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if !self.path_control_admit(neighbor) {
            return;
        }
        if resp.to == self.local_address {
            // Complete the awaiting requester by req_id. An unknown / duplicate / late req_id (already
            // completed or timed out) finds no pending entry and is dropped. See dht-over-peer.md.
            net_trace(&format!(
                "DHT_PROXY resp from={:?} req_id={} ok={} -> requester",
                resp.from, resp.req_id, resp.ok
            ));
            if let Some(tx) = self.dht_proxy_pending.lock().remove(&resp.req_id) {
                let _ = tx.send((resp.ok, resp.value));
            }
            return;
        }
        if resp.hop_limit == 0 {
            return;
        }
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&resp.to, now) {
            if entry.next_hop_neighbor != *neighbor {
                if let Some(out) =
                    self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface)
                {
                    let fwd = NetworkFrame::DhtProxyResponse(DhtProxyResponseFrame {
                        hop_limit: resp.hop_limit - 1,
                        ..resp
                    })
                    .encode_to_wire();
                    let _ = out.send_frame(&entry.next_hop_neighbor, &fwd).await;
                }
            }
        }
    }

    /// A DIRECT neighbour asked us for the in-segment DHT bootstrap addresses we know (step B). We
    /// surface it to the app (which holds the configured bootstrap list + the DHT-rendezvous gate); it
    /// answers with `send_dht_boot_response`. NEVER forwarded — this is a single-hop exchange between
    /// linked peers, so there is no multi-hop harvest of DHT IPs from strangers. Only a verified
    /// neighbour is served (anti-spoof), under the shared path-control quota (anti-abuse). Best-effort:
    /// a full channel / no app draining just drops it (the requester retries another peer). See
    /// docs/decisions/dht-bootstrap-mesh-propagation.md.
    async fn handle_dht_boot_req(&self, req: DhtBootReqFrame, neighbor: &NeighborId) {
        let Some(requester) = self.verified_neighbors.lock().get(neighbor).copied() else {
            return;
        };
        if !self.path_control_admit(neighbor) {
            return;
        }
        let _ = self.dht_boot_request_tx.try_send((requester, req.req_id));
        self.app_ready.notify_one();
    }

    /// A neighbour answered our DHT bootstrap seed request (step B): complete the awaiting requester by
    /// matching `req_id` in `dht_boot_pending` (an unknown / late id is dropped). Not forwarded.
    async fn handle_dht_boot_resp(&self, resp: DhtBootRespFrame, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        if let Some(tx) = self.dht_boot_pending.lock().remove(&resp.req_id) {
            let _ = tx.send(resp.nodes);
        }
    }

    /// A direct neighbour asked for our relay card: answer on the same connection — the card when we
    /// are a relay, empty otherwise. Single-hop, rate-limited like the other path-control frames.
    async fn handle_relay_card_req(&self, req: RelayCardReqFrame, iface: &InterfaceHandle, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) || !self.path_control_admit(neighbor) {
            return;
        }
        let card = self.relay_card.lock().clone().unwrap_or_default();
        let wire = NetworkFrame::RelayCardResp(RelayCardRespFrame { req_id: req.req_id, card }).encode_to_wire();
        let _ = iface.send_frame(neighbor, &wire).await;
    }

    /// Hand out `card` as a relay (`Some`) or stop (`None`): while set, this node answers «whoever you
    /// are» challenges at its address and `RelayCardReq`s with it. Relay directory stage 2.
    pub fn set_relay_card(&self, card: Option<Vec<u8>>) {
        *self.relay_card.lock() = card;
    }

    /// Dial a bare address whose identity we do not know (a Mainline relay shelf gives only `ip:port`):
    /// challenge «whoever you are», take the identity from the key that answers — only a node holding a
    /// relay card answers — and register a direct link to it. The caller then asks for the card and
    /// checks it is signed by that same key.
    pub async fn dial_unknown(&self, endpoint: SocketAddr) -> Result<(NodeAddress, Link), NetworkError> {
        let iface = self
            .interfaces
            .iter()
            .find(|iface| iface.kind() == InterfaceKind::QuicOverUdp)
            .cloned()
            .ok_or(NetworkError::NoPathToDestination(NodeAddress::ANY))?;
        let neighbor = iface.connect_endpoint(&endpoint.to_string()).await.map_err(|error| {
            NetworkError::NoAnswer { destination: NodeAddress::ANY, attempts: format!("{endpoint} {error}") }
        })?;
        let link = self.challenge_and_register_direct(&iface, neighbor, NodeAddress::ANY).await?;
        Ok((link.destination(), link))
    }

    /// Ask a directly linked `peer` for its relay card; `None` — no direct link, no answer in time, or
    /// not a relay (empty card).
    pub async fn request_relay_card(&self, peer: NodeAddress, deadline: Duration) -> Option<Vec<u8>> {
        let target = self
            .verified_neighbors
            .lock()
            .iter()
            .find(|(_, identity)| **identity == peer)
            .map(|(neighbor, _)| neighbor.clone())?;
        let req_id = OsRng.next_u64();
        let (tx, rx) = oneshot::channel();
        self.relay_card_pending.lock().insert(req_id, tx);
        let wire = NetworkFrame::RelayCardReq(RelayCardReqFrame { req_id }).encode_to_wire();
        let mut sent = false;
        for iface in &self.interfaces {
            if iface.send_frame(&target, &wire).await.is_ok() {
                sent = true;
                break;
            }
        }
        let card = if sent { timeout(deadline, rx).await.ok().and_then(Result::ok) } else { None };
        self.relay_card_pending.lock().remove(&req_id);
        card.filter(|card| !card.is_empty())
    }

    /// Initiator half of the mutual challenge: register a pending challenge,
    /// send the request, await the dispatcher signalling the verified result.
    /// On success returns the proven identity.
    async fn run_dialer_challenge(
        &self,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
        destination: NodeAddress,
        nonce: [u8; CHALLENGE_NONCE_BYTES],
    ) -> Result<NodeAddress, NetworkError> {
        let (waker_tx, waker_rx) = oneshot::channel();
        self.outbound_challenges.lock().insert(
            neighbor.clone(),
            OutboundChallenge {
                nonce,
                expected: destination,
                role: ChallengeRole::Dialer { waker: Some(waker_tx) },
                observed: None,
                have: None,
                dial_back: None,
            },
        );

        let wire = NetworkFrame::ChallengeRequest(ChallengeRequest {
            nonce,
            from: self.local_address,
            to: destination,
        })
        .encode_to_wire();

        // Re-send the SAME challenge (same nonce) up to `CHALLENGE_SEND_ATTEMPTS` times over the SAME
        // connection. On a flaky link (mobile CGNAT) a single `ChallengeRequest` or its response is
        // easily lost, and a one-shot 5 s wait then failed the whole dial — which made the app open a
        // churny NEW connection. Re-sending rides out transient loss without churn; a late or resent
        // response still matches (same nonce), and success on any attempt resolves immediately.
        let mut waker_rx = waker_rx;
        let mut send_err: Option<String> = None;
        for _ in 0..CHALLENGE_SEND_ATTEMPTS {
            if let Err(e) = iface.send_frame(neighbor, &wire).await {
                // Momentarily unwritable — remember it, but still wait for a possibly in-flight
                // response before re-sending.
                send_err = Some(e.to_string());
            }
            match timeout(CHALLENGE_TIMEOUT, &mut waker_rx).await {
                Ok(Ok(result)) => return result,
                // Waker sender dropped (shutdown) — terminal.
                Ok(Err(_)) => return Err(NetworkError::ChallengeFailed),
                // This attempt timed out → re-send (unless out of attempts).
                Err(_) => {}
            }
        }
        Err(send_err
            .map(NetworkError::ChallengeSend)
            .unwrap_or(NetworkError::ChallengeTimeout))
    }

    /// Wait for next incoming Link. Returns when remote peer sent us a
    /// Data frame и we had no existing inbox для that peer.
    pub async fn accept(&self) -> Option<Link> {
        let mut incoming = self.incoming_links.lock().await;
        incoming.recv().await
    }

    /// Stop dispatcher tasks. Existing Link'и могут продолжать send'ить
    /// напрямую через interface (until next interface failure), но recv
    /// больше не будет получать frame'ы.
    /// Close the connections of every interface (see [`Interface::close`]), so peers drop their
    /// paths to us at once instead of sending into a dead connection until their liveness prune.
    pub async fn close_interfaces(&self) {
        for iface in &self.interfaces {
            iface.close().await;
        }
    }

    /// Fence registration before cancelling work or closing interfaces.
    pub fn stop_registration(&self) {
        *self.registration_stopped.lock() = true;
        self.direct_path_changes.send_modify(|_| {});
    }

    pub fn shutdown(&self) {
        self.stop_registration();
        for task in self.background_tasks.lock().drain(..) {
            task.abort();
        }
        // Drop any in-flight challenges so a `dial` awaiting a response fails
        // fast (waker sender dropped) instead of waiting out CHALLENGE_TIMEOUT.
        self.outbound_challenges.lock().clear();
        self.pending_data.lock().clear();
        *self.started.lock() = false;
    }

    /// Per-interface dispatcher: in a loop, read frames, route them.
    async fn dispatcher_loop(self: Arc<Self>, iface: InterfaceHandle) {
        loop {
            let (neighbor, bytes) = match iface.recv_frame().await {
                Ok(pair) => pair,
                Err(e) => {
                    eprintln!("[omni-network] interface {:?} recv error: {e}", iface.id());
                    // Brief pause to avoid hot-loop on persistent failure.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };

            crate::frame_tally::note_received(&bytes);
            let frame = match NetworkFrame::decode_from_wire(&bytes) {
                Ok(f) => f,
                Err(NetworkFrameError::UnknownKind(_)) => {
                    // Forward compat: unknown frame type — silent drop.
                    continue;
                }
                Err(e) => {
                    eprintln!("[omni-network] frame decode error: {e}");
                    continue;
                }
            };

            // Liveness: any frame from a verified neighbour proves it is alive, so
            // refresh its last-seen (the liveness pump only acts on verified
            // neighbours, which bounds this map). See `LIVENESS_*`.
            //
            // AND refresh a cost-0 `path_table` route to that neighbour's IDENTITY, so
            // `decide_data_forward` can always relay TO a directly-linked verified neighbour. A relay
            // forwards purely by `path_table.lookup(to)`, and otherwise only ever had the *transient*
            // PathRequest reverse-route to a neighbour — TTL-bounded, and its next-hop churned by the
            // connection-coalescing re-dial — so the relay stopped forwarding to its own directly-
            // linked peers ~after the pairing burst (the live "chat stops crossing the relay" decay,
            // not the transport: the dropped frame rides the SAME verified link as the liveness/pairing frames
            // that keep flowing). The seed is liveness-bound: a silent (pruned) neighbour's route
            // ages out by TTL. Cost 0 because that is what it is — `PathEntry::cost` says "0 = direct
            // neighbor", and the destination here IS the neighbour. It used to be 1 ("the minimum,
            // so it never shadows a better route"), but nothing is better than the neighbour itself,
            // and the 1 read back as one relay hop (docs/bugs/a-direct-neighbour-was-costed-as-one-relay-hop.md).
            let now = Instant::now();
            let neighbor_addr = self.verified_neighbors.lock().get(&neighbor).copied();
            if let Some(neighbor_addr) = neighbor_addr {
                self.last_seen.lock().insert(neighbor.clone(), now);
                // `refresh_live` (not `update`): the connection this frame arrived on IS the
                // live path to that identity, so an equal-cost route from a reconnected
                // next-hop (NAT remap → new NeighborId = new ip:port) REPLACES the stale one.
                // `update` would keep the dead incumbent until TTL, black-holing relayed
                // traffic after a remap. See docs/bugs/relay-pairing-approval-gap.md.
                self.path_table.refresh_live(
                    neighbor_addr,
                    iface.id(),
                    neighbor.clone(),
                    0,
                    Duration::from_secs(DEFAULT_ANNOUNCE_TTL_SECONDS as u64),
                    now,
                );
            }

            match frame {
                NetworkFrame::Announce(announce) => {
                    if let Err(e) = self.handle_announce(announce, &iface, &neighbor).await {
                        eprintln!("[omni-network] announce error: {e}");
                    }
                }
                NetworkFrame::Data(data) => {
                    self.handle_data(data, &neighbor, &iface).await;
                }
                NetworkFrame::ChallengeRequest(request) => {
                    self.handle_challenge_request(request, &iface, &neighbor).await;
                }
                NetworkFrame::ChallengeResponse(response) => {
                    self.handle_challenge_response(response, &iface, &neighbor)
                        .await;
                }
                NetworkFrame::ObservedAddress(observed) => {
                    if let Some(observed) = self.verified_or_buffer(&neighbor, observed, |challenge, frame| {
                        challenge.observed = Some(frame);
                    }) {
                        self.handle_observed_address(observed, &neighbor);
                    }
                }
                NetworkFrame::DialBackRequest(req) => {
                    if let Some(req) = self.verified_or_buffer(&neighbor, req, |challenge, frame| {
                        challenge.dial_back = Some(frame);
                    }) {
                        self.handle_dial_back_request(req, &iface, &neighbor);
                    }
                }
                NetworkFrame::DialBackProbe(probe) => {
                    self.reachability.lock().on_probe(probe.nonce);
                }
                NetworkFrame::TcpReachabilityRequest(req) => {
                    self.handle_tcp_reachability_request(req, &iface, &neighbor);
                }
                NetworkFrame::TcpReachabilityResult(res) => {
                    self.tcp_reachability.lock().record_result(res, &neighbor, Instant::now());
                }
                // Durable delivery (P4): store + deliver-if-ours / hold for S&F.
                // A subscribed group frame is additionally gossip-pushed once to
                // linked co-members (G3) — dedup at each hop bounds the flood.
                // Only from a verified neighbour, only signed by its origin (V-05): see
                // `admit_inbound_durable`.
                NetworkFrame::DurableData(durable) => {
                    if self.admit_inbound_durable(&durable, &neighbor) {
                        let push_targets = self.handle_durable_data(durable.clone());
                        self.push_durable_to(&durable, &push_targets).await;
                    }
                }
                // Anti-entropy reconciliation (P4-3b): have → offer → request → send. Verified
                // neighbours only — an unverified connection learns nothing of what we hold.
                NetworkFrame::AntiEntropyHave(have) => {
                    if let Some(have) = self.verified_or_buffer(&neighbor, have, |challenge, frame| {
                        challenge.have = Some(frame);
                    }) {
                        self.handle_anti_entropy_have(have, &neighbor, &iface).await;
                    }
                }
                NetworkFrame::AntiEntropyOffer(offer) => {
                    if self.verified_neighbors.lock().contains_key(&neighbor) {
                        self.handle_anti_entropy_offer(offer, &neighbor, &iface).await;
                    }
                }
                NetworkFrame::AntiEntropyRequest(request) => {
                    if self.verified_neighbors.lock().contains_key(&neighbor) {
                        self.handle_anti_entropy_request(request, &neighbor, &iface).await;
                    }
                }
                // Hole-punch coordination (P2). Both handlers are fast (only
                // send_frame) — no dial here, so no dispatcher hang; the direct
                // dial that completes the punch is the caller's (app/test), through
                // the pinholes these open. См. docs/decisions/mesh-hole-punching.md.
                NetworkFrame::PunchRequest(req) => {
                    self.handle_punch_request(req, &neighbor, &iface).await;
                }
                NetworkFrame::PunchSync(sync) => {
                    self.handle_punch_sync(sync, &neighbor).await;
                }
                // Liveness probe from a verified neighbour → answer so it keeps us
                // marked alive. Don't answer unverified neighbours (no free echo).
                NetworkFrame::Ping => {
                    if self.verified_neighbors.lock().contains_key(&neighbor) {
                        let pong = NetworkFrame::Pong.encode_to_wire();
                        let _ = iface.send_frame(&neighbor, &pong).await;
                    }
                }
                // Liveness reply — last-seen was already refreshed above.
                NetworkFrame::Pong => {}
                // Reactive path discovery (R3, AODV-style): find/relay a route to a target so a
                // dial with no direct/known path can still reach it ("one peer → reach all").
                NetworkFrame::PathRequest(req) => {
                    self.handle_path_request(req, &neighbor, &iface).await;
                }
                NetworkFrame::PathReply(rep) => {
                    self.handle_path_reply(rep, &neighbor, &iface).await;
                }
                // Routed end-to-end liveness (relay-only-peer presence honesty).
                NetworkFrame::PeerPing(ping) => {
                    self.handle_peer_ping(ping, &neighbor, &iface).await;
                }
                NetworkFrame::PeerPong(pong) => {
                    self.handle_peer_pong(pong, &neighbor).await;
                }
                // DHT-as-a-service over the mesh (R7 Phase 2 mode b). Routed like PeerPing; addressed
                // to us → delivered to the app (request) / completes the awaiting requester (response).
                // See docs/decisions/dht-over-peer.md.
                NetworkFrame::DhtProxyRequest(req) => {
                    self.handle_dht_proxy_request(req, &neighbor).await;
                }
                NetworkFrame::DhtProxyResponse(resp) => {
                    self.handle_dht_proxy_response(resp, &neighbor).await;
                }
                // DHT bootstrap seed exchange (step B): a DIRECT neighbour asks for the in-segment DHT
                // bootstrap addresses we know (request), or answers ours (response). Never forwarded —
                // single-hop by design. See docs/decisions/dht-bootstrap-mesh-propagation.md.
                NetworkFrame::DhtBootReq(req) => {
                    self.handle_dht_boot_req(req, &neighbor).await;
                }
                NetworkFrame::DhtBootResp(resp) => {
                    self.handle_dht_boot_resp(resp, &neighbor).await;
                }
                // Relay card (relay directory stage 2): single-hop, never forwarded.
                NetworkFrame::RelayCardReq(req) => {
                    self.handle_relay_card_req(req, &iface, &neighbor).await;
                }
                NetworkFrame::RelayCardResp(resp) => {
                    if self.verified_neighbors.lock().contains_key(&neighbor) {
                        if let Some(tx) = self.relay_card_pending.lock().remove(&resp.req_id) {
                            let _ = tx.send(resp.card);
                        }
                    }
                }
                // Friend-proxy carriage (Axis 2): a consenting friend carries this toward `to` on the
                // origin's behalf (gated on consent + a per-origin cap). See friend-proxy-by-consent.md.
                NetworkFrame::FriendRelayCarry(carry) => {
                    self.handle_friend_relay_carry(carry, &neighbor).await;
                }
            }
        }
    }

    /// Per-interface media pump: route inbound datagrams to the verified
    /// Link's datagram inbox. Datagrams are loss-tolerant — anything from an
    /// unverified neighbor (or with no Link inbox yet) is simply dropped, no
    /// buffering. Runs only on `supports_datagrams()` interfaces.
    /// Whether `neighbor` is how `origin` reaches us: a path to it through that neighbour (a relay's
    /// leg of the peer's path set, the routing table's next hop, an admitted multi-hop origin).
    fn neighbor_carries(&self, origin: &NodeAddress, neighbor: &NeighborId) -> bool {
        let in_path_set = self
            .peer_paths
            .lock()
            .get(origin)
            .cloned()
            .is_some_and(|set| set.lock().paths.iter().any(|path| &path.neighbor == neighbor));
        in_path_set
            || self
                .path_table
                .lookup(origin, Instant::now())
                .is_some_and(|entry| &entry.next_hop_neighbor == neighbor)
            || self.multihop_origins.lock().get(origin).is_some_and(|by| &by.neighbor == neighbor)
    }

    /// Relay a media datagram toward `to`, never back to `arrival`.
    ///
    /// When `to` is our own neighbour, the datagram goes the way our own traffic to it goes: its
    /// best answering DIRECT path, the next one if a send fails. Before 2026-12-19 it went to the
    /// routing table's next hop, whatever connection that named — with several connections to one
    /// peer (three QUIC and a TCP hop on the stand) a stale or lossy one — and a failed send was
    /// dropped without a trace: the contact behind the relay got 10–25% loss on the very leg that
    /// carried the relay's own 7 Mbit/s cleanly. A destination further away keeps the table's hop.
    /// Whether this node forwards for others (the always-on mesh tier): relayed frames, media and
    /// service streams alike.
    pub fn relay_enabled(&self) -> bool {
        self.relay_enabled
    }

    async fn forward_media_datagram(&self, to: NodeAddress, arrival: &NeighborId, wire: &[u8]) {
        use crate::media_order::{note_forward, Forward};
        let set = self.peer_paths.lock().get(&to).cloned();
        if let Some(set) = set {
            let prefer_locally_initiated = self.local_address.as_bytes() < to.as_bytes();
            let direct: Vec<PeerPath> = set
                .lock()
                .ranked_preferring(prefer_locally_initiated)
                .into_iter()
                .filter(|path| path.quality == PathQuality::Direct && &path.neighbor != arrival)
                .collect();
            let mut failed = false;
            for path in &direct {
                match path.iface.send_datagram(&path.neighbor, wire).await {
                    Ok(()) => {
                        note_forward(if failed { Forward::DirectAfterFailure } else { Forward::Direct });
                        return;
                    }
                    Err(_) => failed = true,
                }
            }
            // Every direct send failed: the table may still know a way through another node.
        }
        let Some(entry) = self.path_table.lookup(&to, Instant::now()) else {
            note_forward(Forward::NoRoute);
            return;
        };
        if &entry.next_hop_neighbor == arrival {
            note_forward(Forward::NoRoute);
            return;
        }
        let Some(out_iface) = self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface) else {
            note_forward(Forward::NoRoute);
            return;
        };
        match out_iface.send_datagram(&entry.next_hop_neighbor, wire).await {
            Ok(()) => note_forward(Forward::Table),
            Err(_) => note_forward(Forward::Failed),
        }
    }

    async fn datagram_dispatcher_loop(self: Arc<Self>, iface: InterfaceHandle) {
        loop {
            let (neighbor, bytes) = match iface.recv_datagram().await {
                Ok(pair) => pair,
                // Channel closed (interface gone) — terminal, stop the pump.
                Err(_) => break,
            };
            // Per-hop auth: only a verified neighbour may inject media (anti-spoof / anti-open-relay).
            let Some(arrival) = self.verified_neighbors.lock().get(&neighbor).copied() else {
                continue;
            };
            // Parse the routing envelope; an unparseable / wrong-version datagram is dropped (media
            // is loss-tolerant — there is no raw fallback once framing is uniform).
            let Some(datagram) = MediaDatagram::decode(&bytes) else {
                continue;
            };
            if datagram.to == self.local_address {
                // Its `from` is the neighbour itself, or someone this neighbour carries for us — our
                // path to `from` goes through it (V-02, second part). The payload is sealed end to end
                // above us anyway; this keeps a verified neighbour from posing as another source.
                if !media_source_admissible(datagram.from, arrival, || self.neighbor_carries(&datagram.from, &neighbor)) {
                    continue;
                }
                // Destined for us → deliver the payload to the Link of its logical SOURCE (`from`),
                // so a RELAYED datagram (arrival neighbour = relay, not the source) still reaches the
                // right Link's inbox (keyed by identity, like the reliable plane).
                if let Some(tx) = self.link_datagram_inboxes.lock().get(&datagram.from) {
                    // Best-effort: drop if the receiver is behind (media is realtime).
                    let _ = tx.try_send(datagram.payload);
                }
            } else if self.relay_enabled {
                // Not for us → relay it toward `datagram.to`, mirroring decide_data_forward's gates:
                // only from a verified neighbour (checked above = anti-open-relay), TTL-bounded
                // (`forwarded()` drops at hop_limit 0), and never back to the arrival neighbour (loop
                // guard). The payload stays opaque E2E media — we forward, never read it.
                let Some(forwarded) = datagram.forwarded() else {
                    crate::media_order::note_forward(crate::media_order::Forward::HopLimit);
                    continue;
                };
                let wire = forwarded.encode();
                if !self.carry_limit.admit(crate::Carried::Media, arrival, datagram.to, wire.len()) {
                    continue;
                }
                self.forward_media_datagram(datagram.to, &neighbor, &wire).await;
            }
        }
    }

    /// Per-interface close pump (P2 cleanup-on-close): when a connection ends,
    /// prune that path so `send` stops choosing it and a peer that lost its only
    /// path is correctly unreachable — proactively, not just on the next failed
    /// send. Default `recv_closed` never resolves, so this parks on interfaces
    /// without close detection.
    async fn close_dispatcher_loop(self: Arc<Self>, iface: InterfaceHandle) {
        // `recv_closed` erroring = channel closed (interface gone) → terminal, stop the pump.
        while let Ok((neighbor, timed_out)) = iface.recv_closed_with_timeout().await {
            // A dial still waiting for its challenge answer over this connection gets its answer
            // now: the far end closed it (a relay-only node refusing us). Left alone, the dialer
            // re-sent into the dead connection for 4 × 2.5 s before trying a route through a relay —
            // longer than its callers wait (stand 2026-10-14: the contact stayed «searching»).
            let registration = self.registration_stopped.lock();
            let udp_timeout = timed_out && iface.kind() == InterfaceKind::QuicOverUdp;
            let pending = self.outbound_challenges.lock().remove(&neighbor);
            self.pending_data.lock().remove(&neighbor);
            if let Some(OutboundChallenge { role: ChallengeRole::Dialer { waker: Some(waker) }, .. }) = pending {
                let _ = waker.send(Err(NetworkError::ChallengeRejected(
                    "the far end closed the connection".to_string(),
                )));
            }
            let peer = self.prune_path_after_close(&neighbor, udp_timeout);
            drop(registration);
            if let Some(peer) = peer.filter(|_| udp_timeout) {
                self.recover_timed_out_hop(peer);
            }
        }
    }

    /// The transport has declared the hop dead. Prefer a surviving direct hop, or start a TCP
    /// dial using the last advertised listener while an existing relay path carries traffic.
    fn recover_timed_out_hop(self: &Arc<Self>, peer: NodeAddress) {
        if self.transport_preference() != TransportPreference::Auto
            || self.direct_refused(&peer)
            || !self.direct_udp_paths(&peer).is_empty()
        {
            return;
        }
        if self.peer_link_quality(&peer) == Some(LinkQuality::Direct) {
            return;
        }
        let listeners = self.tcp_listeners_for_dial(&peer);
        if listeners.is_empty() {
            return;
        }
        let net = Arc::clone(self);
        self.spawn_dial_work(async move {
            match net.dial_over_tcp_listeners(peer, listeners).await {
                Ok(link) => {
                    if let Err(error) = net.incoming_links_tx.send(link).await {
                        crate::tcp_trace::tcp_trace("net/tcp-recovery", &format!("peer={peer:?} link receiver closed: {error}"));
                    }
                }
                Err(error) => crate::tcp_trace::tcp_trace("net/tcp-recovery", &format!("peer={peer:?} dial failed: {error}")),
            }
        });
    }

    /// Per-interface bulk pump: hand inbound bulk streams (attachment transfer) to the owner,
    /// tagged with the peer IDENTITY that opened them.
    ///
    /// Same per-hop auth as the media pump: only a verified neighbour may open a bulk stream, so an
    /// unverified or spoofed source cannot push a multi-gigabyte body at us. The bulk plane is
    /// direct-only (no relay leg), so the opener's identity IS the verified neighbour's — no
    /// routing envelope to parse.
    async fn bulk_dispatcher_loop(self: Arc<Self>, iface: InterfaceHandle) {
        loop {
            let (neighbor, stream) = match iface.accept_bulk_stream().await {
                Ok(pair) => pair,
                // Channel closed (interface gone) — terminal, stop the pump.
                Err(_) => break,
            };
            let Some(peer) = self.verified_neighbors.lock().get(&neighbor).copied() else {
                // Unverified neighbour: drop the stream (closes it) rather than deliver it.
                continue;
            };
            if self.bulk_tx.send((peer, stream)).await.is_err() {
                break; // owner dropped the receiver
            }
        }
    }

    /// Receive the next inbound bulk stream from any peer, with the identity that opened it.
    /// Blocks until one arrives; the owner (mesh runtime) pumps this in a dedicated task.
    pub async fn recv_bulk_stream(&self) -> io::Result<(NodeAddress, BulkStream)> {
        let mut rx = self.bulk_rx.lock().await;
        rx.recv()
            .await
            .ok_or_else(|| io::Error::other("bulk stream channel closed"))
    }

    /// Drop all routing/path state for a dead `neighbor`: it is no longer a verified inbound source
    /// or a send path. The neighbor may be the next-hop in MANY peers' PathSets — its own identity's
    /// DIRECT path AND every RELAYED path that used it as the relay next-hop (a relay neighbour fans
    /// out to lots of destinations). Remove it from **all** of them so `Link::send_failover` / `best()`
    /// never pick a path over a dead connection. Other paths to those peers survive. The per-identity
    /// reliable + datagram inboxes are NOT dropped here — keyed by peer, they persist across path
    /// churn (reused on re-verify). Any peer left with no path is surfaced as `peer_down`.
    ///
    /// Before this swept all PathSets, a relay connection that churned (e.g. the relay restarted, or a
    /// re-dial opened a new connection and the old one died) left a STALE relayed path behind in every
    /// destination's PathSet; `best()` could then keep sending into the dead connection and the chat /
    /// media silently stopped crossing the relay. См. docs/bugs/relay-pairing-approval-gap.md.
    fn prune_path(&self, neighbor: &crate::interface::NeighborId) {
        self.prune_path_after_close(neighbor, false);
    }

    fn prune_path_after_close(&self, neighbor: &NeighborId, udp_timeout: bool) -> Option<NodeAddress> {
        let own_identity = self.verified_neighbors.lock().remove(neighbor);
        self.last_offers.lock().remove(neighbor);
        self.last_seen.lock().remove(neighbor);
        self.path_control_quota.lock().remove(neighbor);
        self.reflexive_observations.lock().remove(neighbor);
        // Clear every routing-table entry that forwards over this dead neighbour, too — otherwise
        // `decide_data_forward` (which routes purely by `path_table.lookup`) keeps choosing the dead
        // next-hop and forwarding into a black hole. The liveness seed re-points to the peer's live
        // connection on its next inbound frame.
        self.path_table.remove_via_neighbor(neighbor);
        // Sweep the dead neighbour out of EVERY peer's PathSet; collect peers left with no path, and
        // (separately) peers that LOST a path but still have a relay fallback — those just dropped to
        // relay-only and should be re-punched toward direct fast, not on the next reconcile tick.
        let mut fell_to_relay: Vec<NodeAddress> = Vec::new();
        let mut upgrade = None;
        let mut newly_unreachable: Vec<NodeAddress> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter_map(|(peer, set)| {
                    let mut guard = set.lock();
                    let needed = guard.udp_upgrade_needed();
                    if !guard.remove(neighbor) {
                        return None;
                    }
                    if Some(*peer) == own_identity && udp_timeout
                        && self.transport_preference() == TransportPreference::Auto
                        && !guard.has_direct_transport(InterfaceKind::QuicOverUdp)
                    {
                        guard.udp_demotion = Some(UdpDemotion {
                            until: Instant::now() + self.udp_timeout_cooldown,
                            defer_upgrade: true,
                        });
                    }
                    if !needed && guard.udp_upgrade_needed() {
                        upgrade = Some(*peer);
                    }
                    match guard.best() {
                        None => Some(*peer),
                        Some(p) => {
                            if matches!(p.quality, PathQuality::Relay { .. }) {
                                fell_to_relay.push(*peer);
                            }
                            None
                        }
                    }
                })
                .collect()
        };
        // A dropped DIRECT link that still has a relay fallback → signal a fast re-punch so direct is
        // restored without waiting for the reconcile timer (the direct→relay→direct cycle).
        for peer in fell_to_relay {
            if peer != self.local_address {
                let _ = self.relay_upgrade_tx.send(peer);
            }
        }
        // The neighbour's own proven identity may have had no PathSet entry at all (verified but no
        // path registered) — still surface it as down so the app tears down stale session state.
        if let Some(peer) = own_identity {
            if !self.peer_paths.lock().contains_key(&peer) && !newly_unreachable.contains(&peer) {
                newly_unreachable.push(peer);
            }
        }
        // A peer still routable through a live neighbour is not down: losing a direct connection to it
        // (one a relay-only node refused, a stale one) leaves the route through the relay standing.
        // Reporting it down made the app drop the session to a contact whose frames were arriving
        // through the relay that very second, re-send its hello and lose it again, every few seconds
        // (stand 2026-10-14, a pinned relay: «will deliver later» with traffic flowing both ways).
        let now = Instant::now();
        newly_unreachable.retain(|peer| {
            // With routes off («Без посредников») such a route is not ours to use: the peer is down.
            !self.allows_routes() || !self
                .path_table
                .lookup(peer, now)
                .is_some_and(|route| self.verified_neighbors.lock().contains_key(&route.next_hop_neighbor))
        });
        // Surface fully-unreachable peers so the app clears stale session state and the next
        // message falls through to durable instead of a dead link.
        for peer in newly_unreachable {
            crate::diag_trace("net/peer-down", &format!("peer={peer:?} lost={}", neighbor.0));
            let _ = self.peer_down_tx.try_send(peer);
            self.app_ready.notify_one();
        }
        if own_identity.is_some() {
            self.direct_path_changes.send_modify(|_| {});
        }
        if let Some(peer) = upgrade {
            self.request_udp_upgrade(peer, false);
        }
        own_identity
    }

    /// Wake the single application consumer when any of its queues gains work.
    pub async fn wait_for_app_work(&self) {
        self.app_ready.notified().await;
    }

    /// Recalculate the deadline after an asynchronous application reply.
    pub fn notify_app_retry(&self) {
        self.app_ready.notify_one();
    }

    /// Drain the next peer that became fully unreachable (last path pruned). The app
    /// uses this to clear stale connection state proactively. See
    /// docs/decisions/headless-omni-node.md (proactive teardown follow-up).
    pub fn try_recv_peer_down(&self) -> Option<NodeAddress> {
        let mut rx = self.peer_down_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }

    /// Drain a DHT-proxy request addressed to us (R7 Phase 2 mode b). The app serves it via its local
    /// `omni-dht-helper` (after an opt-in gate) and answers with [`Network::send_dht_proxy_response`].
    /// `None` when nothing is queued. See docs/decisions/dht-over-peer.md.
    pub fn try_recv_dht_proxy_request(&self) -> Option<DhtProxyRequestFrame> {
        let mut rx = self.dht_proxy_request_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }

    /// Originate a DHT-proxy response toward the requester `to` (we are the proxy that ran the op on
    /// our local DHT). Fills `from` = our identity + a fresh hop budget, then routes via the path_table
    /// next hop, best-effort (dropped if we have no route back — the requester times out + falls back).
    /// See docs/decisions/dht-over-peer.md.
    pub async fn send_dht_proxy_response(&self, to: NodeAddress, req_id: u64, ok: bool, value: Vec<u8>) {
        let resp = DhtProxyResponseFrame {
            from: self.local_address,
            to,
            req_id,
            ok,
            value,
            hop_limit: PEER_PING_HOP_LIMIT,
        };
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&to, now) {
            if let Some(out) = self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface) {
                let wire = NetworkFrame::DhtProxyResponse(resp).encode_to_wire();
                let _ = out.send_frame(&entry.next_hop_neighbor, &wire).await;
            }
        }
    }

    /// Drain a DHT bootstrap seed request addressed to us (step B): `(requester identity, req_id)`. The
    /// app answers with its configured bootstrap list via `send_dht_boot_response` (gated on
    /// DHT-rendezvous-enabled). `None` when nothing is queued. See dht-bootstrap-mesh-propagation.md.
    pub fn try_recv_dht_boot_request(&self) -> Option<(NodeAddress, u64)> {
        let mut rx = self.dht_boot_request_rx.try_lock().ok()?;
        rx.try_recv().ok()
    }

    /// Answer a DHT bootstrap seed request (step B): send our configured candidates back toward the
    /// requester `to` (a direct neighbour). Routed via the path_table next hop (1 hop for a direct
    /// neighbour); best-effort (dropped if no route back — the requester times out + retries). The
    /// candidate list is capped to `DHT_BOOT_MAX_NODES` by the encoder. See
    /// docs/decisions/dht-bootstrap-mesh-propagation.md.
    pub async fn send_dht_boot_response(&self, to: NodeAddress, req_id: u64, nodes: Vec<SocketAddr>) {
        let resp = DhtBootRespFrame { req_id, nodes };
        let now = Instant::now();
        if let Some(entry) = self.path_table.lookup(&to, now) {
            if let Some(out) = self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface) {
                let wire = NetworkFrame::DhtBootResp(resp).encode_to_wire();
                let _ = out.send_frame(&entry.next_hop_neighbor, &wire).await;
            }
        }
    }

    /// Ask a linked `peer` for the in-segment DHT bootstrap addresses it knows (step B, requester side).
    /// Sends a `DhtBootReq` toward the peer's direct link and awaits the matching `DhtBootResp` (by a
    /// fresh `req_id`) bounded by `deadline`. `None` = no route / no answer in time (peer not sharing).
    /// The returned addresses are candidates to merge into our own bootstrap list — a lying peer can
    /// only return junk that never dials (fail-closed). Intended for DIRECT neighbours; a non-forwarded
    /// request to a multi-hop peer is simply answered by the first hop (still a useful seed source). See
    /// docs/decisions/dht-bootstrap-mesh-propagation.md.
    pub async fn request_dht_bootstrap(
        &self,
        peer: NodeAddress,
        deadline: Duration,
    ) -> Option<Vec<SocketAddr>> {
        let req_id = OsRng.next_u64();
        let (tx, rx) = oneshot::channel();
        self.dht_boot_pending.lock().insert(req_id, tx);

        let req = DhtBootReqFrame { req_id };
        let now = Instant::now();
        let routed = match self.path_table.lookup(&peer, now) {
            Some(entry) => match self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface) {
                Some(out) => {
                    let wire = NetworkFrame::DhtBootReq(req).encode_to_wire();
                    out.send_frame(&entry.next_hop_neighbor, &wire).await.is_ok()
                }
                None => false,
            },
            None => false,
        };
        if !routed {
            self.dht_boot_pending.lock().remove(&req_id);
            return None;
        }
        let result = timeout(deadline, rx).await;
        self.dht_boot_pending.lock().remove(&req_id);
        match result {
            Ok(Ok(nodes)) => Some(nodes),
            _ => None,
        }
    }

    /// Run a BEP44 op on a PROXY peer's DHT over the mesh (R7 Phase 2 mode b) — for when our own DHT is
    /// unreachable. Routes a `DhtProxyRequest` toward `proxy` and awaits the matching response (by a
    /// fresh `req_id`) bounded by `deadline`. `None` = no route / no answer in time (proxy down or not
    /// serving) → the caller falls back (N-of-many). See docs/decisions/dht-over-peer.md.
    async fn dht_proxy_op(
        &self,
        proxy: NodeAddress,
        op: DhtProxyOp,
        key: [u8; 32],
        salt: Vec<u8>,
        value: Vec<u8>,
        deadline: Duration,
    ) -> Option<(bool, Vec<u8>)> {
        let req_id = OsRng.next_u64();
        let (tx, rx) = oneshot::channel();
        self.dht_proxy_pending.lock().insert(req_id, tx);

        // Route the request toward the proxy via the path_table next hop.
        let mut req = DhtProxyRequestFrame {
            from: self.local_address,
            to: proxy,
            req_id,
            op,
            key,
            salt,
            value,
            hop_limit: PEER_PING_HOP_LIMIT,
            signature: Vec::new(),
        };
        req.sign(&self.identity);
        let now = Instant::now();
        let routed = match self.path_table.lookup(&proxy, now) {
            Some(entry) => match self.interfaces.iter().find(|i| i.id() == entry.next_hop_interface) {
                Some(out) => {
                    let wire = NetworkFrame::DhtProxyRequest(req).encode_to_wire();
                    out.send_frame(&entry.next_hop_neighbor, &wire).await.is_ok()
                }
                None => false,
            },
            None => false,
        };
        if !routed {
            self.dht_proxy_pending.lock().remove(&req_id);
            return None;
        }

        let result = timeout(deadline, rx).await;
        self.dht_proxy_pending.lock().remove(&req_id);
        match result {
            Ok(Ok(answer)) => Some(answer),
            _ => None, // timeout, or the oneshot was dropped
        }
    }

    /// Read a BEP44 slot via a proxy peer's DHT (mode b). `Some(value)` on a successful response (the
    /// value may be empty = empty slot); `None` on timeout / no route / proxy error.
    /// BEP 5 `get_peers` under `info_hash` via `proxy`'s DHT over the mesh: the relay directory's
    /// Mainline shelves when our own Mainline is dead. `None` — no route / no answer in time.
    pub async fn dht_peers_over_peer(
        &self,
        proxy: NodeAddress,
        info_hash: [u8; 20],
        deadline: Duration,
    ) -> Option<Vec<std::net::SocketAddrV4>> {
        let mut key = [0u8; 32];
        key[..20].copy_from_slice(&info_hash);
        match self.dht_proxy_op(proxy, DhtProxyOp::Peers, key, Vec::new(), Vec::new(), deadline).await {
            Some((true, packed)) => Some(crate::protocol::unpack_ipv4_peers(&packed)),
            _ => None,
        }
    }

    pub async fn dht_get_over_peer(
        &self,
        proxy: NodeAddress,
        key: [u8; 32],
        salt: Vec<u8>,
        deadline: Duration,
    ) -> Option<Vec<u8>> {
        match self.dht_proxy_op(proxy, DhtProxyOp::Get, key, salt, Vec::new(), deadline).await {
            Some((true, value)) => Some(value),
            _ => None,
        }
    }

    /// Write a BEP44 slot via a proxy peer's DHT (mode b). `true` if the proxy reported success.
    pub async fn dht_put_over_peer(
        &self,
        proxy: NodeAddress,
        key: [u8; 32],
        salt: Vec<u8>,
        value: Vec<u8>,
        deadline: Duration,
    ) -> bool {
        matches!(
            self.dht_proxy_op(proxy, DhtProxyOp::Put, key, salt, value, deadline).await,
            Some((true, _))
        )
    }

    /// AutoNAT (P2): ask a verified `peer` to dial us back at `candidate` and
    /// prove it by returning a probe. Records the pending nonce and sends a
    /// `DialBackRequest` over the peer's best path. A later `DialBackProbe` with
    /// this nonce flips us to `Reachable`. Returns the request nonce.
    pub async fn request_dial_back(
        &self,
        peer: &NodeAddress,
        candidate: SocketAddr,
    ) -> io::Result<u64> {
        // Send over a DIRECT QuicOverUdp path (not `best()`, which may be the TCP hop or a relay):
        // the verifier must observe our REAL public UDP source IP for its dial-back anti-amplification
        // guard to fire, and a TCP hop's observed address is its TCP source port, not our UDP mapping.
        // No such path ⇒ AutoNAT can't validate this cycle. См. `verified_wan_peer` +
        // connectivity-upgrade-via-peer-relay.md.
        let path = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| {
                set.lock()
                    .paths
                    .iter()
                    .find(|p| {
                        matches!(p.quality, PathQuality::Direct)
                            && p.iface.kind() == InterfaceKind::QuicOverUdp
                    })
                    .cloned()
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotConnected,
                    "no direct UDP path to the dial-back verifier (a TCP hop's observed address is its TCP source port)",
                )
            })?;
        let nonce = OsRng.next_u64();
        self.reachability.lock().issue(nonce, candidate);
        let frame = NetworkFrame::DialBackRequest(DialBackRequestFrame { nonce, candidate });
        path.iface
            .send_frame(&path.neighbor, &frame.encode_to_wire())
            .await?;
        // Schedule a timeout: if no probe confirms this nonce, count it as a
        // verifier failure (≥ threshold ⇒ Unreachable). on_timeout is a no-op if
        // the nonce was already resolved by a probe.
        let reachability = Arc::clone(&self.reachability);
        tokio::spawn(async move {
            tokio::time::sleep(DIAL_BACK_TIMEOUT).await;
            reachability.lock().on_timeout(nonce);
        });
        Ok(nonce)
    }

    /// Handle an inbound `DialBackRequest`: a peer wants us to verify it is
    /// reachable at `candidate`. Make a FRESH dial to that address and send back a
    /// `DialBackProbe`. **Anti-amplification:** only probe when the candidate IP
    /// matches the source IP the request arrived from — so we can never be tricked
    /// into flooding a third party (the requester must be asking about itself).
    /// One dial at a time for each neighbour: a request of 60 bytes costs us a handshake.
    fn handle_dial_back_request(
        &self,
        req: DialBackRequestFrame,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
    ) {
        match iface.remote_addr(neighbor) {
            // A dual-stack socket reports an IPv4 source as `::ffff:a.b.c.d`.
            Some(src) if unmap_ipv4_mapped(src).ip() == unmap_ipv4_mapped(req.candidate).ip() => {}
            // Mismatched or unknown source — refuse (would be an amplifier to a victim).
            _ => return,
        }
        if !self.dial_backs.lock().insert(neighbor.clone()) {
            return;
        }
        let iface = Arc::clone(iface);
        let candidate = req.candidate;
        let nonce = req.nonce;
        let (dial_backs, neighbor) = (Arc::clone(&self.dial_backs), neighbor.clone());
        tokio::spawn(async move {
            if let Ok(target) = iface.connect_endpoint(&candidate.to_string()).await {
                let probe = NetworkFrame::DialBackProbe(DialBackProbeFrame { nonce });
                let _ = iface.send_frame(&target, &probe.encode_to_wire()).await;
            }
            dial_backs.lock().remove(&neighbor);
        });
    }

    /// Current AutoNAT reachability verdict (Unknown / Reachable / Unreachable).
    pub fn reachability_state(&self) -> ReachabilityState {
        self.reachability.lock().state
    }

    /// The candidate address a verifier confirmed reachable, if any.
    pub fn reachable_address(&self) -> Option<SocketAddr> {
        self.reachability.lock().confirmed
    }

    /// Ask a verified WAN peer to complete the TCP hop handshake to the current listener candidate.
    /// The direct path lets the verifier compare the candidate IP to our WAN source IP.
    pub async fn request_tcp_reachability(
        &self,
        peer: &NodeAddress,
        candidate: SocketAddr,
        valid_for: Duration,
    ) -> io::Result<()> {
        let path = self.tcp_reachability_path(peer).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "no direct WAN path to the TCP-reachability verifier",
            )
        })?;
        let nonce = OsRng.next_u64();
        {
            let mut state = self.tcp_reachability.lock();
            let now = Instant::now();
            state.expire(now);
            if !self.tcp_listener_enabled() || state.candidate() != Some(candidate) || state.pending.is_some() {
                return Ok(());
            }
            state.pending = Some(TcpReachabilityProbe {
                nonce,
                verifier: path.neighbor.clone(),
                deadline: now + TCP_CONFIRM_REPLY_TIMEOUT,
                valid_for,
            });
        }
        let frame =
            NetworkFrame::TcpReachabilityRequest(TcpReachabilityRequestFrame { nonce, candidate });
        let wire = frame.encode_to_wire();
        let result = timeout(TCP_CONFIRM_REPLY_TIMEOUT, path.iface.send_frame(&path.neighbor, &wire))
            .await
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "TCP reachability request send timed out")));
        if result.is_err() {
            let mut state = self.tcp_reachability.lock();
            if state.pending.as_ref().is_some_and(|probe| probe.nonce == nonce) {
                state.abandon_probe();
            }
        }
        result
    }

    fn tcp_reachability_path(&self, peer: &NodeAddress) -> Option<PeerPath> {
        let verified = self.verified_neighbors.lock();
        self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| {
                set.lock()
                    .paths
                    .iter()
                    .find(|p| {
                        matches!(p.quality, PathQuality::Direct)
                            && verified.get(&p.neighbor) == Some(peer)
                            && p.can_verify_tcp_listener()
                    })
                    .cloned()
            })
    }

    /// Our external IP as observed on the path used for TCP listener checks.
    pub fn tcp_verifier_observed_ip(&self, verifier: &NodeAddress) -> Option<IpAddr> {
        let path = self.tcp_reachability_path(verifier)?;
        self.reflexive_observations.lock().get(&path.neighbor).copied()
            .filter(|addr| is_tcp_verifier_address(*addr))
            .map(|addr| unmap_ipv4_mapped(addr).ip())
    }

    /// Handle an inbound `TcpReachabilityRequest`: a peer wants us to confirm its TCP listener is
    /// reachable. **Anti-abuse:** only probe when `candidate`'s IP matches the source IP the request
    /// arrived from — so we can't be tricked into TCP-scanning a third party (mirrors the UDP
    /// dial-back guard). Complete the TLS handshake and report the result over the same path.
    fn handle_tcp_reachability_request(
        &self,
        req: TcpReachabilityRequestFrame,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
    ) {
        if !matches!(iface.kind(), InterfaceKind::QuicOverUdp | InterfaceKind::Tcp)
            || !self.verified_neighbors.lock().contains_key(neighbor)
        {
            return;
        }
        match iface.remote_addr(neighbor) {
            Some(src) if unmap_ipv4_mapped(src).ip() == req.candidate.ip() => {}
            // Mismatched / unknown source — refuse (would be a third-party TCP scanner).
            _ => return,
        }
        let iface = Arc::clone(iface);
        let neighbor = neighbor.clone();
        let candidate = req.candidate;
        let nonce = req.nonce;
        tokio::spawn(async move {
            let reachable = probe_tcp_listener(candidate).await;
            let result = NetworkFrame::TcpReachabilityResult(TcpReachabilityResultFrame {
                nonce,
                reachable,
            });
            let _ = iface.send_frame(&neighbor, &result.encode_to_wire()).await;
        });
    }

    fn tcp_listener_enabled(&self) -> bool {
        self.allows_direct_punch() && self.transport_preference() != TransportPreference::Quic
    }

    pub fn tcp_listener_status(&self) -> TcpListenerStatus {
        let mut state = self.tcp_reachability.lock();
        if self.tcp_listener_enabled() {
            state.status(Instant::now())
        } else {
            TcpListenerStatus::Off
        }
    }

    /// The current externally confirmed TCP listener for beacon publication.
    pub fn confirmed_tcp_address(&self) -> Option<SocketAddr> {
        match self.tcp_listener_status() {
            TcpListenerStatus::Open { address } => Some(address),
            _ => None,
        }
    }

    /// Pick a verified neighbour we reach over a **direct QuicOverUdp path to a routable-WAN
    /// address** — the right AutoNAT verifier for confirming our OWN WAN candidate (UPnP / reflexive).
    /// The verifier dials our candidate back (`handle_dial_back_request`), whose anti-amplification
    /// guard fires only when the candidate IP equals the source IP it observes for us. That holds
    /// **only** when the verifier reaches us over the WAN AND over **UDP**:
    /// - DIRECT, not multi-hop via a relay (a relayed path presents the relay's IP), and
    /// - a WAN address, not a LAN neighbour (which sees our private IP), and
    /// - **QuicOverUdp, not the `Tcp` hop** — a TCP hop's observed address is its TCP source port
    ///   (the peer's socket / a separate NAT mapping), not the UDP mapping the dial-back guard tests,
    ///   so a verifier reached over TCP would compare the wrong address and the guard would reject
    ///   the dial-back. См. docs/decisions/connectivity-upgrade-via-peer-relay.md.
    ///
    /// In practice this is the bootstrap relay reached over its UDP transport. `None` ⇒ AutoNAT can't
    /// run this cycle (we hold no direct UDP WAN peer — e.g. only the TCP relay base), so reachability
    /// stays honestly Unknown rather than a false Unreachable. P2 AutoNAT.
    pub fn verified_wan_peer(&self) -> Option<NodeAddress> {
        self.verified_wan_peer_for(|path| {
            path.iface.kind() == InterfaceKind::QuicOverUdp
                && path.iface.remote_addr(&path.neighbor).is_some_and(|addr| is_enumerable_wan(&addr))
        })
    }

    /// IPv4 WAN verifier for an IPv4 TCP listener, including in TCP-only mode.
    pub fn verified_tcp_wan_peer(&self) -> Option<NodeAddress> {
        self.verified_wan_peer_for(PeerPath::can_verify_tcp_listener)
    }

    fn verified_wan_peer_for(&self, eligible_path: impl Fn(&PeerPath) -> bool) -> Option<NodeAddress> {
        let verified = self.verified_neighbors.lock();
        let map = self.peer_paths.lock();
        for (peer, set) in map.iter() {
            if *peer == self.local_address {
                continue;
            }
            let set = set.lock();
            let eligible = set.paths.iter().any(|p| {
                matches!(p.quality, PathQuality::Direct)
                    && verified.get(&p.neighbor) == Some(peer)
                    && eligible_path(p)
            });
            if eligible {
                return Some(*peer);
            }
        }
        None
    }

    /// Quality of the current best path to `peer` (None if we have no path to it).
    /// `has_link`-style queries are binary; this distinguishes a `Direct` link from a
    /// `Relay { hops }` one so the UI can honestly say "online — direct" vs "online —
    /// via N hops". Read-only snapshot of the path selector; maps the crate-private
    /// `PathQuality` to the public `LinkQuality`. See docs/decisions/omni-network-model.md.
    pub fn peer_link_quality(&self, peer: &NodeAddress) -> Option<LinkQuality> {
        self.peer_link_quality_at(peer, Instant::now())
    }

    /// Let go of `link`'s inboxes unless the peer is back: the link rides the peer's current path set
    /// and that set holds a usable path. `false` — it is back, and nothing was released. For acting on
    /// a `peer_down`, which waited in a queue.
    ///
    /// The look and the release are one step for whoever registers a path (`registration_stopped`):
    /// between them a new Link would take over the inbox we are about to drop.
    pub fn release_down_link(&self, link: &Link) -> bool {
        let _registration = self.registration_stopped.lock();
        let peer = &link.destination;
        let current = self.peer_paths.lock().get(peer).is_some_and(|set| Arc::ptr_eq(set, &link.paths));
        let reachable = self.peer_link_quality(peer).is_some();
        if !reachable {
            self.release_link_channels(peer);
        }
        // Reachable over another path set: this Link is dead, but the inboxes serve the next one.
        !(current && reachable)
    }

    /// `peer_link_quality` with an injected `now` (unit-testable). A `Relay` best-path is reported as
    /// reachable ONLY with proven-fresh end-to-end liveness — `peer_last_seen` within
    /// `RELAY_PEER_DEAD_AFTER` (None = grace, just-registered/not-yet-probed). Without this gate a relay
    /// path re-added by autoconnect re-dial / `upgrade_relay_transports` between prune ticks would read
    /// "online via relay" for a dead peer (the relay-presence bug). A `Direct` best-path needs no gate —
    /// per-neighbour `liveness_plan` prunes it promptly. See docs/bugs/relay-presence-false-online-dead-peer.md.
    fn peer_link_quality_at(&self, peer: &NodeAddress, now: Instant) -> Option<LinkQuality> {
        let best = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| set.lock().best())?;
        match best.quality {
            PathQuality::Direct => Some(LinkQuality::Direct),
            PathQuality::Relay { hops } => {
                self.relay_peer_fresh_at(peer, now).then_some(LinkQuality::Relay { hops })
            }
        }
    }

    /// Whether a relay-only peer's end-to-end liveness is proven-fresh at `now`: `peer_last_seen` newer
    /// than `RELAY_PEER_DEAD_AFTER`, or no entry yet (grace — a just-registered peer not yet probed,
    /// mirrors `relay_peer_liveness_plan`'s `None => alive`). The single freshness predicate behind both
    /// `peer_link_quality` (the Relay arm) and the relay-only prune, so the readout and the prune agree.
    fn relay_peer_fresh_at(&self, peer: &NodeAddress, now: Instant) -> bool {
        match self.peer_last_seen.lock().get(peer) {
            None => true,
            Some(last) => now.saturating_duration_since(*last) < RELAY_PEER_DEAD_AFTER,
        }
    }

    /// The transport of the current best path to `peer` (R1a connection-quality ladder) — the rung
    /// distinguisher that `LinkQuality` alone cannot give: a TCP-relay (rung 0) and a UDP-relay
    /// (rung 1) are both `Relay { hops: 1 }`, but ride the `Tcp` hop vs `QuicOverUdp`. None if no
    /// path. Read-only; used by the climb-verification readout.
    pub fn peer_best_transport(&self, peer: &NodeAddress) -> Option<InterfaceKind> {
        let best = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| set.lock().best())?;
        Some(best.iface.kind())
    }

    /// Whether `peer` can be reached right now, for a call riding the paths to it:
    /// `Some(true)` — some path answers (not silent, or heard within `HEARD_RECENTLY`, or of a
    /// kind that keeps no answer state); `Some(false)` — every path is silent; `None` — no path.
    ///
    /// The «network down / up» a call tells its congestion controller
    /// (docs/decisions/media-on-a-flaky-path.md): down stops sending into a dead path and keeps
    /// the rate estimate from being talked down; up comes with the first answer, not after the
    /// path-choice hysteresis.
    pub fn peer_path_answering(&self, peer: &NodeAddress) -> Option<bool> {
        let set = self.peer_paths.lock().get(peer).cloned()?;
        let answering = set.lock().answering(Instant::now());
        answering
    }

    /// The node our best path to `peer` goes through, when it goes through one: the proven identity of
    /// the neighbour that path rides. `None` for a direct path, no path, or a neighbour not verified.
    pub fn peer_relay_node(&self, peer: &NodeAddress) -> Option<NodeAddress> {
        let best = self.peer_paths.lock().get(peer).and_then(|set| set.lock().best())?;
        if !matches!(best.quality, PathQuality::Relay { .. }) {
            return None;
        }
        self.verified_neighbors.lock().get(&best.neighbor).copied()
    }

    /// Факты ЖИВОГО линка с пиром: адрес, по которому мы с ним соединены, и измеренный
    /// транспортом проход туда-обратно. Оба берутся с лучшего пути — одна выборка, один замок,
    /// поэтому они заведомо про одно и то же соединение.
    ///
    /// Существует затем, чтобы наверх шли ИЗМЕРЕНИЯ, а не пересказ: панель связи печатала
    /// «Пинг», посчитанный по presence-обмену (322 мс медиана при 49 мс на транспорте), и
    /// «Endpoint», в котором лежал адрес УЗЛА, а не сокета. См.
    /// docs/bugs/ping-was-our-own-pipeline.md.
    ///
    /// `None` — линка нет. Внутри пары любое поле может быть `None`: не всякий интерфейс
    /// адресный и не всякий меряет RTT (multicast, будущее радио).
    /// Применить смену контроллера перегрузки на всех интерфейсах. Возвращает, сколько соединений
    /// пришлось закрыть — ноль значит «применять было не к чему», и вызывающий не должен
    /// показывать это как «применено к живому линку».
    ///
    /// Дешёвая замена перезапуску меша: тот сносит дискавери, анонсы и проброс порта и стоит
    /// больше минуты без связи, тогда как здесь переживает всё, кроме самих QUIC-соединений.
    pub fn refresh_congestion_control(&self) -> std::io::Result<usize> {
        let mut closed = 0usize;
        for iface in &self.interfaces {
            closed += iface.refresh_congestion_control()?;
        }
        Ok(closed)
    }

    pub fn peer_link_facts(&self, peer: &NodeAddress) -> Option<PeerLinkFacts> {
        let best = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| set.lock().best())?;
        Some(PeerLinkFacts {
            remote: best.iface.remote_addr(&best.neighbor).map(unmap_ipv4_mapped),
            rtt: best.iface.connection_rtt(&best.neighbor),
        })
    }

    /// Whether the best path to `peer` is a DIRECT native `Tcp` hop (today's "TCP listener"). A `Tcp` hop
    /// and a UDP path can sit side by side; the BEST path decides what traffic actually rides. Only a
    /// `Direct` path counts: a relay reached over `Tcp` gives RELAYED paths to third parties a `Tcp`
    /// interface too, and that is not the peer's own TCP listener.
    pub fn peer_on_tcp_listener(&self, peer: &NodeAddress) -> bool {
        // The BEST path decides — what traffic actually rides. A TCP hop and a UDP path can be
        // side by side; "the first direct path" would lie.
        let best = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| set.lock().best());
        best.as_ref().is_some_and(|path| {
            matches!(path.quality, PathQuality::Direct) && path.iface.kind() == InterfaceKind::Tcp
        })
    }

    /// Whether the best path to `peer` is a TCP hop. Both directions are the same kind now — the
    /// listening side accepted a TLS hop, it did not receive a QUIC connection in disguise.
    pub fn peer_through_tcp_listener(&self, peer: &NodeAddress) -> bool {
        self.peer_on_tcp_listener(peer)
    }

    /// Snapshot the DIRECT endpoints per peer — the source for the warm-rejoin cache (G3). Each
    /// Direct path contributes the socket it was reached on AND the transport it was reached over,
    /// which a restart re-dials straight away instead of re-running LAN/UPnP/rendezvous cold. Every
    /// Direct path, not just the first: a peer reached over two transports keeps both, and the kind
    /// keeps a TCP listener out of the UDP dial. Mesh-relay-only peers are skipped — the relay's
    /// address is not the peer's.
    ///
    /// A TCP row is stored only for a path WE dialed: that address is the peer's listener, a valid
    /// warm-rejoin target. An inbound TCP hop's `remote_addr` is the peer's ephemeral client port, so
    /// caching it would just redial a port that is gone. UDP keeps both directions — a NAT-assigned
    /// port is a valid hole-punch target.
    /// Read-only snapshot. See docs/decisions/omni-network-model.md (D7).
    pub fn snapshot_peer_book(&self) -> Vec<(NodeAddress, String, InterfaceKind)> {
        let paths = self.peer_paths.lock();
        let mut out = Vec::new();
        for (peer, set) in paths.iter() {
            let set = set.lock();
            for path in set.paths.iter().filter(|p| p.quality == PathQuality::Direct) {
                if path.iface.kind() == InterfaceKind::Tcp && !path.initiated_locally {
                    continue;
                }
                if let Some(endpoint) = path.iface.remote_addr(&path.neighbor) {
                    // Local-class remotes (RFC1918/loopback) are position-dependent: a path formed
                    // over one identifies the peer only on the network we are on now. Persisting it
                    // for the warm-rejoin cache would re-dial a foreign private address after a
                    // restart, wasting time and evicting public addresses (architect review piece
                    // 1-fix, priority 4). Skip them; public endpoints keep the logic above.
                    if is_local_dial_address(endpoint.ip()) {
                        continue;
                    }
                    let entry = (*peer, endpoint.to_string(), path.iface.kind());
                    if !out.contains(&entry) {
                        out.push(entry);
                    }
                }
            }
        }
        out
    }

    /// Let go of `peer`'s canonical inboxes (both planes): the Link the app no longer holds stops
    /// reading — its pump ends once the last sender is gone — and the peer's next frame starts a
    /// fresh incoming Link (and with it a hello), as for a peer that never had one. The connection
    /// itself stays: it may carry other traffic (forwarding, a group), and nothing is refused.
    ///
    /// Without it a Link the app dropped (a contact forgotten) kept its pump: the peer's frames went
    /// on landing in the old inbox, no new Link was ever made for them (the inbox was "live"), and we
    /// could not answer — a re-request deadlocked until the connection died (live 2026-12-11).
    pub fn release_link_channels(&self, peer: &NodeAddress) -> bool {
        let reliable = self.link_inboxes.lock().remove(peer).is_some();
        let datagrams = self.link_datagram_inboxes.lock().remove(peer).is_some();
        reliable || datagrams
    }

    /// Whether the peer's canonical reliable inbox still has a live receiver (its pump). A `false`
    /// here means inbound frames for that peer are being black-holed. Diagnostics/tests use it.
    pub fn canonical_inbox_is_live(&self, peer: &NodeAddress) -> bool {
        self.link_inboxes
            .lock()
            .get(peer)
            .is_some_and(|sender| !sender.is_closed())
    }

    /// Number of outbound identity challenges still awaiting a response. Diagnostics/tests use it to
    /// prove a completed or dropped direct dial left no stale entry.
    pub fn pending_outbound_challenges(&self) -> usize {
        self.outbound_challenges.lock().len()
    }

    /// Subscribe to a synthetic group destination (G3): frames addressed to it
    /// are delivered to OUR inbox (we are a member) and gossip-pushed once to
    /// `members` (the co-member node addresses) when they have live paths.
    /// Re-subscribing replaces the member push set (membership changed).
    /// Name the nodes trusted to carry our 1:1 frames (see `durable_carriers`). The whole set, each time.
    pub fn set_durable_carriers(&self, carriers: HashSet<NodeAddress>) {
        let carriers = Some(carriers);
        let mut current = self.durable_carriers.lock();
        if *current != carriers {
            *current = carriers;
            drop(current);
            // A frame turned away may be one we need now.
            self.durable_refused.lock().clear();
        }
    }

    pub fn subscribe_group_destination(&self, dest: NodeAddress, members: Vec<NodeAddress>) {
        let newly = self.group_subscriptions.lock().insert(dest, members).is_none();
        if !newly {
            return;
        }
        // One turned away while we only carried for this group is ours to take now.
        self.durable_refused.lock().clear();
        // Frames of this group that arrived BEFORE we subscribed were only held (e.g. the first
        // message after our Welcome, sent while we were still joining). Our reconcile marks say we
        // have them, so no peer will ever offer them again — hand them to the inbox now, like
        // `import_durable` does after a restart. Oldest first per feed; the app dedups.
        let mut held: Vec<DurableDataFrame> = self
            .durable_store
            .lock()
            .frames
            .values()
            .filter(|held| {
                held.frame.to == dest
                    && held.frame.from != self.local_address
                    && !self.durable_handled.lock().contains(&(held.frame.feed_id, held.frame.seq))
            })
            .map(|held| held.frame.clone())
            .collect();
        held.sort_by(|a, b| a.feed_id.cmp(&b.feed_id).then(a.seq.cmp(&b.seq)));
        for frame in held {
            self.hand_to_durable_inbox(frame);
        }
    }

    /// Withdraw a group subscription (left/removed from the group). Frames for
    /// this destination degrade to ordinary store-and-forward holding.
    pub fn unsubscribe_group_destination(&self, dest: &NodeAddress) {
        self.group_subscriptions.lock().remove(dest);
    }

    /// Whether an inbound DurableData may enter the store (V-05). It must come over a verified
    /// neighbour, carry a valid signature of the node it names as `from` (so nobody forges a frame
    /// under another address, or alters one it carries), and sit in a feed that `from` owns (so a
    /// stranger cannot take a `(feed, seq)` slot of someone else's feed and crowd the real frame
    /// out — the store keys by it). Before, a frame from any connection was stored as it came: a
    /// forged `from` drained other senders' quotas and a forged slot swallowed a real offline
    /// message until its re-send.
    fn admit_inbound_durable(&self, frame: &DurableDataFrame, neighbor: &NeighborId) -> bool {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return false;
        }
        if !frame.verify() || !crate::durable::feed_is_bound_to(&frame.feed_id, &frame.from) {
            net_trace(&format!(
                "DURABLE_REJECT from={:?} feed_bound={} seq={}",
                frame.from,
                crate::durable::feed_is_bound_to(&frame.feed_id, &frame.from),
                frame.seq
            ));
            return false;
        }
        true
    }

    /// Handle an inbound DurableData (P4): dedup by `(feed, seq)`; store it (so we
    /// can store-and-forward + answer anti-entropy); if it's addressed to us —
    /// or to a group destination we subscribe to (G3) — deliver it to the durable
    /// inbox. Holding a frame for someone else is the store-and-forward that
    /// bridges non-overlapping online windows (A→B→C). Returns the co-member
    /// nodes the (async) caller should gossip-push this frame to: only for a
    /// NEWLY stored frame of a subscribed group, only members with a live path,
    /// never back toward the original sender — dedup at every hop bounds the
    /// flood to ~one copy per link.
    fn handle_durable_data(&self, frame: DurableDataFrame) -> Vec<NodeAddress> {
        // Held once this run and let go since (a source's quota): it stays gone. Taken back, it would
        // push out the next oldest, which a co-member at its own quota hands back in turn, for ever:
        // two members and a source past its quota ran up 380 000 copies in the app's queue in minutes,
        // over a gigabyte (docs/bugs/group-frames-lost-past-the-inbox.md).
        if self.durable_reconcile.lock().contains(&frame.feed_id, frame.seq) {
            return Vec::new();
        }
        // The app has not caught up with what it was handed: a frame for it is not taken in, its
        // holder offers it again (L1). Taken in without being handed on, it would be ours by the
        // marks and lost. Our own frame going out and a frame only carried do not go to the app.
        let for_the_app = frame.to == self.local_address
            || (frame.from != self.local_address && self.group_subscriptions.lock().contains_key(&frame.to));
        if for_the_app && self.durable_in_flight.load(std::sync::atomic::Ordering::Relaxed) >= DURABLE_IN_FLIGHT_MAX {
            return Vec::new();
        }
        // Admit into the bounded store (dedup + TTL + global/per-source caps). If
        // it's a duplicate / expired / over a cap, stop — don't re-reconcile or
        // re-deliver.
        let needed = self.needs_durable_frame(&frame);
        let newly_stored = self.durable_store.lock().insert(
            frame.clone(),
            Instant::now(),
            unix_now_secs(),
            MAX_DURABLE_FRAMES,
            MAX_DURABLE_FRAMES_PER_SOURCE,
            needed,
        );
        if !newly_stored {
            self.note_durable_turned_away(&frame, needed);
            return Vec::new();
        }
        self.durable_reconcile
            .lock()
            .insert(frame.feed_id, frame.seq);
        if frame.to == self.local_address {
            self.hand_to_durable_inbox(frame);
            return Vec::new();
        }
        let members = self.group_subscriptions.lock().get(&frame.to).cloned();
        if let Some(members) = members {
            let push_targets: Vec<NodeAddress> = {
                let paths = self.peer_paths.lock();
                members
                    .into_iter()
                    .filter(|member| {
                        *member != frame.from
                            && *member != self.local_address
                            && paths.contains_key(member)
                    })
                    .collect()
            };
            // Our own outbound frame is already applied locally — deliver only
            // co-members' frames to the inbox.
            if frame.from != self.local_address {
                self.hand_to_durable_inbox(frame);
            }
            return push_targets;
        }
        Vec::new()
        // else: held for store-and-forward; anti-entropy hands it on when the
        // destination becomes reachable.
    }

    /// Remember that the store did not take this frame, so it is not asked for again soon. One we need
    /// is asked for as before, unless it is past its time.
    fn note_durable_turned_away(&self, frame: &DurableDataFrame, needed: bool) {
        let key = (frame.feed_id, frame.seq);
        if self.durable_store.lock().get(&key).is_some() {
            return; // held already
        }
        if needed && !durable_lifetime(frame, unix_now_secs()).is_zero() {
            return;
        }
        #[cfg(test)]
        self.durable_turned_away.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut refused = self.durable_refused.lock();
        if refused.len() >= MAX_DURABLE_FRAMES {
            refused.retain(|_, at| at.elapsed() < REFUSED_ASKED_AGAIN_AFTER);
        }
        if refused.len() < MAX_DURABLE_FRAMES {
            refused.insert(key, Instant::now());
        }
    }

    /// Hand a frame to the app's inbox, counted until the app has settled it. Counted before it is
    /// handed over: counted after, a frame the pump took and settled in between left the count one
    /// too high for good, and enough of those closed the intake (blind audit 2026-11-11, M2).
    fn hand_to_durable_inbox(&self, frame: DurableDataFrame) {
        if !self.reserve_durable_slot() {
            let store = self.durable_store.lock();
            let mut waiting = self.durable_waiting.lock();
            waiting.insert((frame.feed_id, frame.seq));
            if waiting.len() > MAX_DURABLE_FRAMES {
                waiting.retain(|key| store.frames.contains_key(key));
            }
            // A slot may have opened between failed reservation and insertion.
            self.app_ready.notify_one();
            return;
        }
        if self.durable_inbox_tx.send(frame).is_err() {
            self.durable_in_flight.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.app_ready.notify_one();
        }
    }

    fn reserve_durable_slot(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        self.durable_in_flight.try_update(Relaxed, Relaxed, |n| (n < DURABLE_IN_FLIGHT_MAX).then_some(n + 1)).is_ok()
    }

    fn next_waiting_durable(&self) -> Option<DurableDataFrame> {
        // Drop the queue lock before taking the store or subscription locks.
        loop {
            let key = self.durable_waiting.lock().pop_first()?;
            let frame = self.durable_store.lock().get(&key).cloned();
            if let Some(frame) = frame {
                if (frame.to == self.local_address || self.group_subscriptions.lock().contains_key(&frame.to))
                    && !self.durable_handled.lock().contains(&key)
                {
                    return Some(frame);
                }
            }
        }
    }

    /// A durable frame this node needs itself rather than only carries: ours, addressed to us, or
    /// for a group we are in. See `DurableStore::insert`.
    fn needs_durable_frame(&self, frame: &DurableDataFrame) -> bool {
        // Ours, or for us from a node we know — one of the app's carriers (our devices, our approved
        // contacts), or a member of the group it is for. Addressed to us was enough before, and keys
        // anyone can make filled the whole budget with frames "needed" so (blind audit 2026-11-11,
        // J1). From a stranger it is only carried: its room is the first to go.
        if frame.from == self.local_address {
            return true;
        }
        let known_sender = self.durable_carriers.lock().as_ref().is_none_or(|carriers| carriers.contains(&frame.from));
        if frame.to == self.local_address {
            return known_sender;
        }
        match self.group_subscriptions.lock().get(&frame.to) {
            Some(members) => known_sender || members.contains(&frame.from),
            None => false,
        }
    }

    /// Push an already-stored durable frame to specific peers over their best
    /// current paths (group gossip). Best-effort — anti-entropy is the catch-all.
    async fn push_durable_to(&self, frame: &DurableDataFrame, targets: &[NodeAddress]) {
        if targets.is_empty() {
            return;
        }
        let wire = NetworkFrame::DurableData(frame.clone()).encode_to_wire();
        for target in targets {
            let path = self
                .peer_paths
                .lock()
                .get(target)
                .and_then(|set| set.lock().best());
            if let Some(path) = path {
                let _ = path.iface.send_frame(&path.neighbor, &wire).await;
            }
        }
    }

    /// Send a DurableData frame toward `frame.to` over its best current path. It is
    /// stored locally first, so even with no path yet (or a failed send) we HOLD it
    /// and anti-entropy delivers it when a path appears — send is best-effort.
    /// For a subscribed group destination there is no single owner to route to —
    /// the frame is gossip-pushed to every linked co-member instead.
    ///
    /// The frame must be ours (`from` = this node, in a feed of ours, see `FeedId`); it is signed
    /// here, so holders can check it came from us unaltered.
    pub async fn send_durable(&self, mut frame: DurableDataFrame) -> io::Result<()> {
        if frame.from != self.local_address
            || !crate::durable::feed_is_bound_to(&frame.feed_id, &frame.from)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "durable frame must be ours, in a feed of ours",
            ));
        }
        frame.sign(&self.identity);
        // Before it is held: a frame no hop takes whole would be stored, pushed and offered by
        // anti-entropy for its whole TTL, and never arrive.
        crate::protocol::check_wire_frame_size(&NetworkFrame::DurableData(frame.clone()).encode_to_wire())?;
        let push_targets = self.handle_durable_data(frame.clone());
        if push_targets.is_empty() {
            let group_members = self.group_subscriptions.lock().get(&frame.to).cloned();
            if let Some(members) = group_members {
                // A group frame pushed to nobody is otherwise silent: the sender's thread shows
                // the message, the members never get it until anti-entropy (live 2026-10-10).
                crate::tcp_trace::tcp_trace(
                    "group/push-none",
                    &format!("seq={} members={}", frame.seq, members.len()),
                );
            }
        }
        if !push_targets.is_empty() {
            self.push_durable_to(&frame, &push_targets).await;
            return Ok(());
        }
        let path = self
            .peer_paths
            .lock()
            .get(&frame.to)
            .and_then(|set| set.lock().best());
        match path {
            Some(path) => {
                let wire = NetworkFrame::DurableData(frame).encode_to_wire();
                path.iface.send_frame(&path.neighbor, &wire).await
            }
            None => Ok(()), // no path yet — held; anti-entropy will deliver.
        }
    }

    /// Drain the next durable frame addressed to us, if one has been delivered. It counts as on its
    /// way through the app until what comes with it is dropped.
    pub fn try_recv_durable_in_flight(&self) -> Option<(DurableDataFrame, DurableInFlight)> {
        let mut rx = self.durable_inbox_rx.try_lock().ok()?;
        if let Ok(frame) = rx.try_recv() {
            return Some((frame, DurableInFlight(Arc::clone(&self.durable_in_flight), Arc::clone(&self.app_ready))));
        }
        if self.durable_waiting.lock().is_empty() || !self.reserve_durable_slot() {
            return None;
        }
        let slot = DurableInFlight(Arc::clone(&self.durable_in_flight), Arc::clone(&self.app_ready));
        self.next_waiting_durable().map(|frame| (frame, slot))
    }

    /// Drain the next durable frame addressed to us, settled as it is taken.
    pub fn try_recv_durable(&self) -> Option<DurableDataFrame> {
        self.try_recv_durable_in_flight().map(|(frame, _)| frame)
    }

    /// Whether the store still holds this frame (not gone by its TTL or a quota).
    pub fn holds_durable_frame(&self, feed: &FeedId, seq: u64) -> bool {
        self.durable_store.lock().get(&(*feed, seq)).is_some()
    }

    /// Whether a frame of this feed with exactly this content is held and has not expired: holding the
    /// same bytes again would only spend the quota of the frames that are still to be delivered.
    pub fn holds_durable_content(&self, feed: &FeedId, ciphertext: &[u8]) -> bool {
        let now = Instant::now();
        self.durable_store
            .lock()
            .frames
            .iter()
            .any(|((held_feed, _), held)| {
                held_feed == feed && held.expires_at > now && held.frame.ciphertext == ciphertext
            })
    }

    /// How many durable frames handed to the app it has not settled yet.
    pub fn durable_in_flight(&self) -> usize {
        self.durable_in_flight.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Mark a group's frame, held on for the other members, as handled.
    fn note_durable_handled(&self, feed: FeedId, seq: u64) {
        // Marks only frames still held, and no more than the store holds: a mark outlived its frame
        // (gone by TTL or quota) and was swept only by an export that ran when the store changed — a
        // peer sending short-lived frames grew the marks for good (blind audit 2026-11-11, L2).
        let store = self.durable_store.lock();
        if store.get(&(feed, seq)).is_none() {
            return;
        }
        let mut handled = self.durable_handled.lock();
        handled.insert((feed, seq));
        if handled.len() > MAX_DURABLE_FRAMES {
            handled.retain(|key| store.get(key).is_some());
        }
    }

    /// The app has finished handling a frame (the pump calls this when the app answers `Handled`,
    /// omni-mesh-runtime). It is remembered, so our high-water survives a restart. One addressed to us
    /// is not held any more: nobody else is to have it.
    pub fn note_durable_frame_handled(&self, frame: &DurableDataFrame) {
        if frame.to == self.local_address {
            self.durable_store.lock().frames.remove(&(frame.feed_id, frame.seq));
        } else {
            self.note_durable_handled(frame.feed_id, frame.seq);
        }
        self.remember_durable_done([((frame.feed_id, frame.seq), durable_expiry_unix(frame))]);
    }

    fn remember_durable_done(&self, frames: impl IntoIterator<Item = ((FeedId, u64), u64)>) {
        let mut done = self.durable_done.lock();
        done.extend(frames);
        if done.len() > MAX_DURABLE_DONE {
            // Those that would be forgotten first anyway; a tenth at once, not a sort per frame.
            let mut by_expiry: Vec<(u64, (FeedId, u64))> = done.iter().map(|(key, at)| (*at, *key)).collect();
            by_expiry.sort_unstable();
            for (_, key) in by_expiry.into_iter().take(MAX_DURABLE_DONE / 10) {
                done.remove(&key);
            }
        }
    }

    /// Our mark in a feed stops below the first frame we never got. A frame past its time comes from
    /// nobody, nor does any before it in its feed (sent earlier, all with the same term): the mark goes
    /// on from there. Without this one lost frame, or a restart that no longer knew the feed's first
    /// frames, held the mark back for good: holders kept everything delivered for its whole term and
    /// offered it again and again (docs/bugs/delivered-frames-held-for-a-week.md).
    fn settle_expired_durable(&self) {
        let expired = {
            let mut store = self.durable_store.lock();
            store.gc(Instant::now());
            std::mem::take(&mut store.expired)
        };
        self.remember_durable_done(expired);
        let now = unix_now_secs();
        let mut floors: HashMap<FeedId, u64> = HashMap::new();
        {
            let mut done = self.durable_done.lock();
            for ((feed, seq), expires_at) in done.iter() {
                if *expires_at <= now {
                    let floor = floors.entry(*feed).or_insert(*seq);
                    *floor = (*floor).max(*seq);
                }
            }
            // The floor of each feed stays, as long as the feed may still go on.
            done.retain(|(feed, seq), expires_at| {
                *expires_at > now || (floors.get(feed) == Some(seq) && expires_at.saturating_add(FEED_FLOOR_KEPT_SECS) > now)
            });
        }
        let mut reconcile = self.durable_reconcile.lock();
        for (feed, seq) in floors {
            reconcile.settle_up_to(feed, seq);
        }
    }

    /// The handled frames the store no longer holds and each feed's last one past its time, `(feed, seq,
    /// expires at)`: persisted beside `export_durable`, which speaks for the ones it holds.
    pub fn export_durable_done(&self) -> Vec<(FeedId, u64, u64)> {
        self.settle_expired_durable();
        let store = self.durable_store.lock();
        let done = self.durable_done.lock();
        done.iter()
            .filter(|(key, _)| store.get(key).is_none())
            .map(|((feed, seq), expires_at)| (*feed, *seq, *expires_at))
            .collect()
    }

    /// Put back what `export_durable_done` gave: these frames are had, and are not taken in again.
    pub fn restore_durable_done(&self, rows: impl IntoIterator<Item = (FeedId, u64, u64)>) {
        let rows: Vec<_> = rows.into_iter().take(MAX_DURABLE_DONE).collect();
        {
            let mut reconcile = self.durable_reconcile.lock();
            for (feed, seq, _) in &rows {
                reconcile.insert(*feed, *seq);
            }
        }
        self.durable_done.lock().extend(rows.into_iter().map(|(feed, seq, expires_at)| ((feed, seq), expires_at)));
        self.settle_expired_durable();
    }

    /// The app could not take this frame yet and it is no longer offered in this run: kept to be
    /// handed over again by [`Self::redeliver_given_up_to`].
    pub fn note_durable_given_up(&self, feed: FeedId, seq: u64) {
        let store = self.durable_store.lock();
        let mut given_up = self.durable_given_up.lock();
        given_up.insert((feed, seq));
        if given_up.len() > MAX_DURABLE_FRAMES {
            given_up.retain(|key| store.frames.contains_key(key));
        }
    }

    /// A frame for `dest` was handled: the frames for it given up before go to the app again (those
    /// still held and not handled, while the app has room). Returns how many.
    pub fn redeliver_given_up_to(&self, dest: &NodeAddress) -> usize {
        let frames: Vec<DurableDataFrame> = {
            let store = self.durable_store.lock();
            let mut given_up = self.durable_given_up.lock();
            if given_up.is_empty() {
                return 0;
            }
            let handled = self.durable_handled.lock();
            given_up.retain(|key| store.frames.contains_key(key) && !handled.contains(key));
            let mut frames: Vec<DurableDataFrame> = given_up
                .iter()
                .filter_map(|key| store.frames.get(key).map(|held| held.frame.clone()))
                .filter(|frame| frame.to == *dest)
                .collect();
            frames.sort_by(|a, b| a.feed_id.cmp(&b.feed_id).then(a.seq.cmp(&b.seq)));
            let room = DURABLE_IN_FLIGHT_MAX.saturating_sub(self.durable_in_flight.load(std::sync::atomic::Ordering::Relaxed));
            frames.truncate(room);
            for frame in &frames {
                given_up.remove(&(frame.feed_id, frame.seq));
            }
            frames
        };
        let count = frames.len();
        for frame in frames {
            self.hand_to_durable_inbox(frame);
        }
        count
    }

    /// Whether the app has finished handling this frame: the app persists it beside the frame.
    pub fn durable_frame_handled(&self, feed: &FeedId, seq: u64) -> bool {
        self.durable_handled.lock().contains(&(*feed, seq))
    }

    /// The marks persisted beside the frames, put back BEFORE `import_durable`: a group's stored
    /// frames the app has handled stay held for the other members, and are not handed to it again.
    /// Every start used to push them all through group decryption, which threw them away as too old
    /// while the app waited (docs/bugs/group-frames-lost-past-the-inbox.md).
    pub fn restore_durable_handled(&self, keys: impl IntoIterator<Item = (FeedId, u64)>) {
        self.durable_handled.lock().extend(keys);
    }

    /// A fingerprint of what `export_durable` would give, marks included, without copying a frame:
    /// the periodic persist looks at this and exports only when it changed.
    pub fn durable_export_marks(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let me = self.local_address;
        let store = self.durable_store.lock();
        let handled = self.durable_handled.lock();
        let mut keys: Vec<(FeedId, u64, bool)> = store
            .frames()
            .filter(|f| f.to != me)
            .map(|f| (f.feed_id, f.seq, handled.contains(&(f.feed_id, f.seq))))
            .collect();
        keys.sort_unstable();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        keys.hash(&mut hasher);
        // A frame handled after the store let it go changes nothing above.
        self.durable_done.lock().keys().filter(|key| store.get(key).is_none()).count().hash(&mut hasher);
        hasher.finish()
    }

    /// Snapshot, for the app to persist (omni-storage) so it survives a restart: the store-and-
    /// forward frames we hold **for others** (`to != us`). Those addressed to us that the app has
    /// handled are not held, only remembered (`export_durable_done`), so holders do not re-offer a week
    /// of conversation after every restart — re-offers the app can recognise as duplicates only within
    /// its replay window, and otherwise reads as a broken session
    /// (docs/bugs/receipt-after-restart-fails-to-decrypt.md). One for us that the app had not handled is
    /// left out on purpose: the holder offers it again and it is delivered then.
    /// omni-network stays storage-agnostic; the app owns where these bytes live (Android-portable).
    /// См. mesh-durable-delivery.md.
    pub fn export_durable(&self) -> Vec<DurableDataFrame> {
        let me = self.local_address;
        let store = self.durable_store.lock();
        let mut handled = self.durable_handled.lock();
        // Forget marks whose frame has left the store (TTL / caps) — bounds the set.
        handled.retain(|key| store.get(key).is_some());
        store
            .frames()
            .filter(|f| f.to != me)
            .cloned()
            .collect()
    }

    /// Restore previously-persisted store-and-forward frames at startup. Re-admits
    /// each through the bounded store (dedup + TTL + caps) and marks reconcile, so
    /// limits/dedup hold across restart and anti-entropy can offer them again.
    /// Store-only for frames held for others; a frame of a SUBSCRIBED group
    /// destination (register subscriptions BEFORE importing) that the app has not
    /// handled (`restore_durable_handled`) is re-delivered to the inbox — our
    /// reconcile marks make peers never re-offer it, so this is the only path that
    /// gets an arrived-but-undrained group message to the app after a restart.
    ///
    /// Frames are not re-verified here: each was verified on arrival or signed by us before it was
    /// stored, and the persisted copy lives in the profile's encrypted database.
    pub fn import_durable(&self, frames: Vec<DurableDataFrame>) {
        let now = Instant::now();
        let now_unix = unix_now_secs();
        // Handled in an earlier run, and remembered apart from the frame as those of this run are: newer
        // frames push it out of the store, and its holder then offered it again at the start after next.
        // Those that ran out while the app was closed are how far their feeds are settled. A frame for us
        // is here only from a version that held them on.
        let had: Vec<((FeedId, u64), u64)> = {
            let handled = self.durable_handled.lock();
            frames
                .iter()
                .filter(|frame| {
                    frame.to == self.local_address
                        || handled.contains(&(frame.feed_id, frame.seq))
                        || durable_expiry_unix(frame) <= now_unix
                })
                .map(|frame| ((frame.feed_id, frame.seq), durable_expiry_unix(frame)))
                .collect()
        };
        {
            let mut reconcile = self.durable_reconcile.lock();
            for ((feed, seq), _) in &had {
                reconcile.insert(*feed, *seq);
            }
        }
        self.remember_durable_done(had);
        self.settle_expired_durable();
        let stored: Vec<DurableDataFrame> = {
            let mut store = self.durable_store.lock();
            frames
                .into_iter()
                .filter(|frame| frame.to != self.local_address)
                .filter(|frame| {
                    store.insert(
                        frame.clone(),
                        now,
                        now_unix,
                        MAX_DURABLE_FRAMES,
                        MAX_DURABLE_FRAMES_PER_SOURCE,
                        // Restoring old frames never evicts: within the caps, as they were.
                        false,
                    )
                })
                .collect()
        };
        let mut inbox = Vec::new();
        {
            let mut reconcile = self.durable_reconcile.lock();
            let subscriptions = self.group_subscriptions.lock();
            let mut handled = self.durable_handled.lock();
            for frame in stored {
                reconcile.insert(frame.feed_id, frame.seq);
                if frame.to == self.local_address {
                    // Exported only once the app had handled it (`export_durable`): mark, don't deliver.
                    handled.insert((frame.feed_id, frame.seq));
                    continue;
                }
                if frame.from != self.local_address
                    && subscriptions.contains_key(&frame.to)
                    && !handled.contains(&(frame.feed_id, frame.seq))
                {
                    inbox.push(frame);
                }
            }
        }
        for frame in inbox {
            self.hand_to_durable_inbox(frame);
        }
    }

    // --- Anti-entropy reconciliation (P4 increment 3b) ---------------------
    // Two nodes converge by exchanging high-water vectors and sending each other
    // only what the other lacks: `have` (my high-water) → `offer` (what I hold
    // past your high-water, with msg_ids) → `request` (the msg_ids you still
    // lack) → DurableData. Kicked off on link-up; this is what actually moves a
    // store-and-forward-held frame to its destination. См. mesh-durable-delivery.md.

    /// The destinations we want anti-entropy frames for, as we advertise them to `peer`: our own
    /// address (1:1 durable frames are addressed to us; the peer knows it anyway) and, for each
    /// group destination we're subscribed to, its blinded token for this pair
    /// (`interest_token`). A holder that is in the same group recognises the token and offers us the
    /// group's frames; any other neighbour sees 20 random-looking bytes that differ from peer to
    /// peer, so it cannot tell which groups we are in or match us with other members (V-06; before,
    /// the group destinations went out in the clear to every neighbour). See
    /// docs/decisions/anti-entropy-have-scoping.md.
    fn own_interests_for(&self, peer: &NodeAddress) -> Vec<NodeAddress> {
        let mut interests: Vec<NodeAddress> = self
            .group_subscriptions
            .lock()
            .keys()
            .map(|dest| interest_token(dest, &self.local_address, peer))
            .collect();
        interests.push(self.local_address);
        interests
    }

    /// The group destinations of ours that `peer` said it wants: the tokens in its HAVE that match
    /// one of our subscriptions for this pair. A token for a group we are not in matches nothing —
    /// and only our groups' frames are scoped (`feed_relevant_to_peer`), so nothing else is needed.
    fn resolve_peer_interests(&self, peer: &NodeAddress, advertised: &[NodeAddress]) -> Vec<NodeAddress> {
        let advertised: HashSet<&NodeAddress> = advertised.iter().collect();
        self.group_subscriptions
            .lock()
            .keys()
            .filter(|dest| advertised.contains(&interest_token(dest, peer, &self.local_address)))
            .copied()
            .collect()
    }

    /// Whether `node` currently FORWARDS traffic for us — it is the next hop for some OTHER
    /// destination in the routing table. A forwarder must still be offered our held frames even when
    /// it isn't a co-member, because store-and-forward rides through it. A bare neighbour that routes
    /// nothing of ours is NOT a forwarder — declining to advertise our inventory to it is the leak we
    /// close (the project invariant: a neighbour is a route candidate, not a trusted contact).
    fn is_forwarder(&self, node: &NodeAddress) -> bool {
        let neighbor_ids: Vec<NeighborId> = {
            let verified = self.verified_neighbors.lock();
            verified
                .iter()
                .filter(|(_, n)| **n == *node)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if neighbor_ids.is_empty() {
            return false;
        }
        self.path_table
            .snapshot()
            .into_iter()
            .any(|(dest, entry)| dest != *node && neighbor_ids.contains(&entry.next_hop_neighbor))
    }

    /// Whether `peer` is the next hop of our path toward any of `dests` — it forwards our traffic to
    /// one of them. A forwarder of some route is no forwarder for a group none of whose members it
    /// leads to (blind audit 2026-11-11, K2).
    fn forwards_toward(&self, peer: &NodeAddress, dests: &[NodeAddress]) -> bool {
        let neighbor_ids: Vec<NeighborId> = self
            .verified_neighbors
            .lock()
            .iter()
            .filter(|(_, n)| **n == *peer)
            .map(|(id, _)| id.clone())
            .collect();
        if neighbor_ids.is_empty() {
            return false;
        }
        let now = Instant::now();
        dests
            .iter()
            .filter(|dest| *dest != peer)
            .any(|dest| self.path_table.lookup(dest, now).is_some_and(|entry| neighbor_ids.contains(&entry.next_hop_neighbor)))
    }

    /// Whether a held frame for `dest` is worth offering/advertising to a peer.
    ///
    /// Only frames for a GROUP WE ARE A MEMBER OF (`dest` ∈ our subscriptions) are scoped — those are
    /// the ones whose inventory reveals our membership graph. For them the peer must be a co-member
    /// (it advertised interest in `dest`, or it's in our member list), or forward for us (S&F rides
    /// through it). Everything else — 1:1 frames and frames we merely CARRY for others (dest not one
    /// of our groups) — FAILS OPEN, flooding to neighbours exactly as before, so store-and-forward to
    /// an unreachable destination still walks A→B→C. See docs/decisions/anti-entropy-have-scoping.md.
    fn feed_relevant_to_peer(
        &self,
        dest: &NodeAddress,
        peer_node: Option<&NodeAddress>,
        peer_is_forwarder: bool,
    ) -> bool {
        match self.group_subscriptions.lock().get(dest) {
            // Not one of our groups: a 1:1 frame, ours or carried. Its addressee, a node forwarding our
            // traffic, or a carrier the app trusts (see `durable_carriers`).
            None => {
                peer_is_forwarder
                    || peer_node.is_some_and(|peer| {
                        peer == dest
                            || self.durable_carriers.lock().as_ref().is_none_or(|carriers| carriers.contains(peer))
                    })
            }
            // A group frame: its members and our forwarders. An interest the peer declared is no
            // right to it — the token is computed from what a removed member still knows, and it kept
            // getting the group's frames (blind audit 2026-11-11, J5).
            // A forwarder only toward this group's members: a forwarder of some unrelated route got
            // the group's frames too (blind audit 2026-11-11, K2).
            Some(members) => peer_node.is_some_and(|p| members.contains(p) || self.forwards_toward(p, members)),
        }
    }

    /// Advertise to `peer_node` our INTERESTS (always — so it can offer us what we lack) and the
    /// high-water of the held feeds RELEVANT to it (its subscribed dests, or all if it forwards for
    /// us). Marks are scoped rather than the full inventory: a route-candidate that is neither a
    /// co-member nor a forwarder learns nothing about the feeds we carry. See
    /// docs/decisions/anti-entropy-have-scoping.md.
    async fn send_anti_entropy_have(
        &self,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
        peer_node: &NodeAddress,
    ) {
        let peer_is_forwarder = self.is_forwarder(peer_node);
        // Feed → destination for what we currently HOLD; a GC'd feed drops out (nothing to serve).
        let held_feed_dests: HashMap<FeedId, NodeAddress> = {
            let store = self.durable_store.lock();
            let mut map = HashMap::new();
            for frame in store.frames() {
                map.entry(frame.feed_id).or_insert(frame.to);
            }
            // The feeds to us, whose frames are gone from here once handled: their senders drop theirs
            // by our mark.
            for (feed, _) in self.durable_done.lock().keys() {
                if *feed == crate::durable::direct_feed_id_from_owner_of(feed, &self.local_address) {
                    map.entry(*feed).or_insert(self.local_address);
                }
            }
            map
        };
        // Filter by relevance FIRST (locks group_subscriptions), then read high-water (locks
        // reconcile) — never nested, so the lock order stays store → group_subscriptions → reconcile.
        let relevant_feeds: Vec<FeedId> = held_feed_dests
            .into_iter()
            .filter(|(_, dest)| {
                self.feed_relevant_to_peer(dest, Some(peer_node), peer_is_forwarder)
            })
            .map(|(feed, _)| feed)
            .collect();
        // For a feed addressed to us the mark stops below the first frame the app has not handled
        // yet: a holder drops what our mark covers (`DurableStore::drop_delivered_to`), and a frame still in
        // the on_wire queue would be lost with a crash or a sign-out.
        let first_unhandled: HashMap<FeedId, u64> = {
            let store = self.durable_store.lock();
            let handled = self.durable_handled.lock();
            let mut first = HashMap::new();
            for frame in store.frames() {
                if frame.to == self.local_address && !handled.contains(&(frame.feed_id, frame.seq)) {
                    let seq = first.entry(frame.feed_id).or_insert(frame.seq);
                    *seq = (*seq).min(frame.seq);
                }
            }
            first
        };
        let marks: Vec<(FeedId, u64)> = {
            let reconcile = self.durable_reconcile.lock();
            relevant_feeds
                .into_iter()
                .map(|feed| {
                    let hw = reconcile.state().high_water(&feed);
                    (feed, first_unhandled.get(&feed).map_or(hw, |first| hw.min(first.saturating_sub(1))))
                })
                .filter(|(_, hw)| *hw > 0)
                .collect()
        };
        // Both bounded so the frame fits one hop: interests first (one per group we are in, beyond
        // thousands only), then the marks, sorted so the same ones go every round.
        let mut interests = self.own_interests_for(peer_node);
        interests.truncate(crate::protocol::MAX_HAVE_INTERESTS);
        let mut marks = marks;
        marks.sort_unstable();
        marks.truncate(crate::protocol::max_have_marks(interests.len()));
        let frame = NetworkFrame::AntiEntropyHave(AntiEntropyHaveFrame { marks, interests });
        let _ = iface.send_frame(neighbor, &frame.encode_to_wire()).await;
    }

    /// Periodically re-reconcile with every peer we have a path to (the runtime
    /// drives this on a timer). Link-up reconciliation only covers frames held at
    /// connect time; this propagates frames added later and heals gaps — so a
    /// store-and-forward frame walks A→B→C across links over time, not only when
    /// a fresh link comes up. See mesh-durable-delivery.md §anti-entropy.
    pub async fn reconcile_all_peers(&self) {
        crate::frame_tally::report_if_due();
        self.settle_expired_durable();
        let targets: Vec<(NodeAddress, NeighborId, InterfaceHandle)> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter_map(|(node, set)| {
                    set.lock().best().map(|p| (*node, p.neighbor, p.iface))
                })
                .collect()
        };
        for (node, neighbor, iface) in targets {
            self.send_anti_entropy_have(&neighbor, &iface, &node).await;
        }
    }

    /// Try to upgrade relay-only peers to a DIRECT link via hole-punch (P2 — the vision's
    /// "direct without a public IP"). For every peer we currently reach ONLY over a relay
    /// (best path is `Relay` — i.e. we are actively routing to it via a next-hop but have no
    /// direct link), coordinate a punch through the common relay (`request_punch`), let the
    /// pinholes open, then dial it directly. On success `dial` registers a `Direct` path that
    /// supersedes the relay in `best()`. Best-effort + idempotent: a peer that gains a direct
    /// path leaves the relay-only set; one that can't be punched (e.g. symmetric × symmetric
    /// NAT) keeps its working relay path and is retried next tick. The runtime calls this on
    /// the reconcile timer — without it the hole-punch lived only in tests and the real path
    /// stayed relay-only. См. docs/decisions/mesh-hole-punching.md.
    /// Set the master relay→direct **upgrade** gate (the `ConnectionPrivacyMode::RelayOnly` privacy
    /// choice). `false` ⇒ never climb a relay link to direct and never direct-dial in rendezvous — the
    /// data path stays relay-mediated so a contact can't learn our IP. `true` (default) ⇒ the full
    /// ladder. Live: the app calls this on mesh-start and whenever the user changes the privacy mode,
    /// and both the punch loop and the rendezvous worker read it on every attempt (no restart). An
    /// already-direct link is untouched — this only stops NEW upgrades. См. connection-quality-ladder.md.
    pub fn set_allow_direct_punch(&self, allow: bool) {
        let mut state = self.tcp_reachability.lock();
        if self.allow_direct_punch.swap(allow, std::sync::atomic::Ordering::Relaxed) != allow {
            state.invalidate();
        }
    }

    /// Let our traffic go through other nodes, or not («Без посредников»). Turning it off drops every
    /// route through a third node now; a peer left with no direct path goes down, as a dead one does.
    pub fn set_allow_routes(&self, allow: bool) {
        // Swept on every `false`, not only on the change: a route registered while the flag was being
        // turned off is caught by the next call (the app repeats it every tick; one pass over the peers).
        self.allow_routes.store(allow, std::sync::atomic::Ordering::Relaxed);
        if allow {
            return;
        }
        let gone: Vec<NodeAddress> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter(|(peer, _)| **peer != self.local_address)
                .filter_map(|(peer, set)| {
                    let mut set = set.lock();
                    let had = set.best().is_some();
                    set.paths.retain(|path| path.quality == PathQuality::Direct);
                    (had && set.best().is_none()).then_some(*peer)
                })
                .collect()
        };
        for peer in gone {
            crate::tcp_trace::tcp_trace("net/routes-off", &format!("peer={peer:?} had only routes"));
            self.prune_relay_only_peer(peer);
        }
    }

    /// Whether our traffic may go through other nodes (see [`set_allow_routes`](Self::set_allow_routes)).
    pub fn allows_routes(&self) -> bool {
        self.allow_routes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Hold direct connections only with `allowed` (`None` — with anyone). Direct links to anyone
    /// else are closed now, and a new one is refused when it verifies: the peer goes on through a
    /// relay (the `direct_only_with` field).
    pub async fn keep_direct_only_with(&self, allowed: Option<std::collections::HashSet<NodeAddress>>) {
        *self.direct_only_with.lock() = allowed.clone();
        let Some(allowed) = allowed else {
            return;
        };
        let refused: Vec<(NeighborId, NodeAddress)> = self
            .verified_neighbors
            .lock()
            .iter()
            .filter(|(_, peer)| !allowed.contains(peer))
            .map(|(neighbor, peer)| (neighbor.clone(), *peer))
            .collect();
        for (neighbor, peer) in refused {
            crate::tcp_trace::tcp_trace("net/direct-off", &format!("closing neighbor={neighbor:?} peer={peer:?}"));
            for iface in &self.interfaces {
                iface.close_neighbor(&neighbor);
            }
            self.prune_path(&neighbor);
        }
    }

    /// Hold no direct connection with `refused` (blocked contacts), whatever else allows it. A direct
    /// link already up with one newly in the set is closed now; a new one is refused before we prove
    /// who we are (as for `keep_direct_only_with`). One taken out of the set may connect again.
    pub async fn refuse_direct_with(&self, refused: std::collections::HashSet<NodeAddress>) {
        let added: Vec<NodeAddress> = {
            let mut current = self.refused_direct.lock();
            let added = refused.difference(&current).copied().collect();
            *current = refused;
            added
        };
        if added.is_empty() {
            return;
        }
        let closing: Vec<(NeighborId, NodeAddress)> = self
            .verified_neighbors
            .lock()
            .iter()
            .filter(|(_, peer)| added.contains(peer))
            .map(|(neighbor, peer)| (neighbor.clone(), *peer))
            .collect();
        for (neighbor, peer) in closing {
            crate::tcp_trace::tcp_trace("net/direct-refused", &format!("closing neighbor={neighbor:?} peer={peer:?}"));
            for iface in &self.interfaces {
                iface.close_neighbor(&neighbor);
            }
            self.prune_path(&neighbor);
        }
    }

    /// Forget the way to `peer` through a relay that proved not to carry to it: the next dial looks for
    /// another. A peer we also reach directly keeps everything.
    pub fn forget_relayed_path(&self, peer: &NodeAddress) {
        let direct = self
            .peer_paths
            .lock()
            .get(peer)
            .is_some_and(|set| set.lock().paths.iter().any(|path| matches!(path.quality, PathQuality::Direct)));
        if !direct {
            self.prune_relay_only_peer(*peer);
        }
    }

    /// How many nodes are connected to us directly.
    pub fn direct_neighbour_count(&self) -> usize {
        self.verified_neighbors.lock().values().collect::<std::collections::HashSet<_>>().len()
    }

    /// Close our direct connections with `peer` (a relay nobody needs any more). Nothing is refused:
    /// either side may connect again.
    pub fn close_direct_with(&self, peer: &NodeAddress) {
        let closing: Vec<NeighborId> = self
            .verified_neighbors
            .lock()
            .iter()
            .filter(|(_, verified)| *verified == peer)
            .map(|(neighbor, _)| neighbor.clone())
            .collect();
        for neighbor in closing {
            for iface in &self.interfaces {
                iface.close_neighbor(&neighbor);
            }
            self.prune_path(&neighbor);
        }
    }

    /// Whether the identities refused a direct link are exactly `refused` (nothing to apply).
    pub fn refuses_direct_with_exactly(&self, refused: &std::collections::HashSet<NodeAddress>) -> bool {
        *self.refused_direct.lock() == *refused
    }

    /// A direct link to `peer` is not kept (see `keep_direct_only_with`, `refuse_direct_with`).
    fn direct_refused(&self, peer: &NodeAddress) -> bool {
        self.refused_direct.lock().contains(peer)
            || self.direct_only_with.lock().as_ref().is_some_and(|allowed| !allowed.contains(peer))
    }

    /// A connection at `neighbor` rides a transport our hops do not use (see [`TransportPreference`]).
    /// TCP: the `Tcp` hop, whether to a peer or a relay. Discovery (`Mdns`) carries no link and is
    /// never refused.
    fn carrier_refused(&self, iface: &InterfaceHandle, _neighbor: &NeighborId) -> bool {
        let rides_tcp = iface.kind().rides_tcp();
        match self.transport_preference() {
            TransportPreference::Auto => false,
            TransportPreference::Tcp => !rides_tcp,
            TransportPreference::Quic => rides_tcp,
        }
    }

    /// Carry our own hops over this transport (see [`TransportPreference`]).
    pub fn set_transport_preference(&self, preference: TransportPreference) {
        let _registration = self.registration_stopped.lock();
        let mut state = self.tcp_reachability.lock();
        let previous = self.transport_preference
            .swap(preference as u8, std::sync::atomic::Ordering::Relaxed);
        if previous != preference as u8 {
            if preference == TransportPreference::Quic || previous == TransportPreference::Quic as u8 {
                state.invalidate();
            }
            drop(state);
            self.direct_path_changes.send_modify(|epoch| *epoch += 1);
            if preference == TransportPreference::Auto {
                let peers: Vec<_> = self.peer_paths.lock().keys().copied().collect();
                for peer in peers {
                    self.request_udp_upgrade(peer, false);
                }
            }
        }
    }

    /// Change the transport of our hops on a running network, at once. New dials and inbound
    /// connections follow the new preference from here; a direct connection it refuses is closed and
    /// the autoconnect redials it on the allowed transport — over the peer's TCP listener for TCP
    /// (`tcp_listener_for_dial`: its LAN TCP listener, else its public TCP listener from `TCP listeners`), over UDP for QUIC. Returns
    /// how many connections were closed.
    ///
    /// Nothing is migrated in place, in either direction: a closed link came back over the allowed
    /// transport in seconds on the stand, and a call survived it. Both migrations had failed live —
    /// the mux moved the peer's connection too, where we are the server, which its client drops
    /// (fixed since in `route_peer_over_tcp` / `migrate_tcp_listener_connection_back_to_udp`, not yet
    /// proven live, so the switch keeps the path that is):
    /// - back from a TCP listener to UDP (`migrate_tcp_listener_connection_back_to_udp`, laptop Wi-Fi <-> PC,
    ///   2026-10-17): 0 of 4, a 6 s blackout per TCP listener path; closed, the UDP link was back in 0.7 s;
    /// - from UDP onto a LAN TCP listener (`route_peer_over_tcp`, two instances on one laptop, 2026-10-17):
    ///   the peer's quinn flipped between the bridge and the old address, never validated the new
    ///   path and reset the connection 40 s later; closed, the dial over the TCP listener linked in ~2.5 s.
    pub async fn switch_transport_preference(
        &self,
        preference: TransportPreference,
        tcp_listeners: &HashMap<NodeAddress, SocketAddr>,
    ) -> usize {
        for (&peer, &listener) in tcp_listeners {
            self.remember_tcp_listener(peer, listener);
        }
        self.set_transport_preference(preference);
        let direct: Vec<(NodeAddress, PeerPath)> = {
            let map = self.peer_paths.lock();
            map.iter()
                .flat_map(|(peer, set)| {
                    set.lock()
                        .paths
                        .iter()
                        .filter(|path| matches!(path.quality, PathQuality::Direct))
                        .map(|path| (*peer, path.clone()))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let mut closed = 0;
        for (peer, path) in direct {
            let _registration = self.registration_stopped.lock();
            if !self.carrier_refused(&path.iface, &path.neighbor) {
                continue;
            }
            crate::tcp_trace::tcp_trace(
                "net/transport-switch",
                &format!("preference={preference:?} peer={peer:?} neighbor={:?} closing", path.neighbor),
            );
            for iface in &self.interfaces {
                iface.close_neighbor(&path.neighbor);
            }
            self.prune_path(&path.neighbor);
            closed += 1;
        }
        closed
    }

    /// Record the latest authenticated discovery hint for direct TCP redial.
    pub fn remember_tcp_listener(&self, peer: NodeAddress, listener: SocketAddr) {
        self.tcp_listener_hints.remember(peer, listener, Instant::now());
    }

    /// The last advertised TCP listener for this peer.
    pub fn known_tcp_listener(&self, peer: &NodeAddress) -> Option<SocketAddr> {
        self.tcp_listener_hints.listener(peer, Instant::now())
    }

    /// Attach the active profile's cache before starting the mesh.
    pub fn with_tcp_listener_hints(mut self, hints: TcpListenerHints) -> Self {
        self.tcp_listener_hints = hints;
        self
    }

    /// Change the TLS server name on a running network, at once. Bumps the server-name epoch and
    /// closes every DIRECT path WE opened over a TLS carrier (QUIC or the TCP hop) under an older
    /// epoch; the autoconnect / warm rejoin redials them with the new name on the next dial. Inbound
    /// hops and the relay paths over them are left alone: their name was chosen by the peer.
    ///
    /// A relay hop we opened is covered through the relay's own direct path — `prune_path` sweeps it
    /// out of every peer's `PathSet`, so the relayed paths that forward through it go with it and are
    /// remade by the redial, exactly as in [`switch_transport_preference`](Self::switch_transport_preference).
    ///
    /// "Random" is compared as a POLICY, not per draw: two dials under it already get different names
    /// by design, so a change of the policy itself (Random → Standard/Custom, or back) is what makes
    /// the old hops stale — a new random draw is not a stale name.
    pub fn close_stale_server_name_paths(&self) -> usize {
        let _registration = self.registration_stopped.lock();
        let epoch = self
            .server_name_epoch
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .wrapping_add(1);
        let direct: Vec<(NodeAddress, PeerPath)> = {
            let map = self.peer_paths.lock();
            map.iter()
                .flat_map(|(peer, set)| {
                    set.lock()
                        .paths
                        .iter()
                        .filter(|path| matches!(path.quality, PathQuality::Direct))
                        .map(|path| (*peer, path.clone()))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let mut closed = std::collections::HashSet::new();
        for (peer, path) in direct {
            if !path.initiated_locally
                || !path.iface.kind().rides_tls()
                || path.server_name_epoch == epoch
                || !closed.insert(path.neighbor.clone())
            {
                continue;
            }
            crate::tcp_trace::tcp_trace(
                "net/server-name-switch",
                &format!("peer={peer:?} neighbor={:?} closing", path.neighbor),
            );
            for iface in &self.interfaces {
                iface.close_neighbor(&path.neighbor);
            }
            self.prune_path(&path.neighbor);
        }
        closed.len()
    }

    /// The TCP listeners to dial `peer` at in TCP mode, in preference order: its LAN TCP listener (a contact on the
    /// same Wi-Fi is reached without the router; its public TCP listener needs a hairpin the router may not
    /// do), then the public TCP listener its beacon advertised. The dial races them, so a LAN TCP listener that is
    /// not ours costs one attempt delay, not the link.
    fn tcp_listeners_for_dial(&self, peer: &NodeAddress) -> Vec<SocketAddr> {
        let mut tcp_listeners: Vec<SocketAddr> = self.lan_tcp_listener(peer).into_iter().collect();
        if let Some(public) = self.known_tcp_listener(peer) {
            if !tcp_listeners.contains(&public) {
                tcp_listeners.push(public);
            }
        }
        tcp_listeners
    }

    /// Whether one of our interfaces is of `kind` — e.g. the relay's TCP transport, bound only at start.
    pub fn has_interface(&self, kind: InterfaceKind) -> bool {
        self.interfaces.iter().any(|iface| iface.kind() == kind)
    }

    pub fn transport_preference(&self) -> TransportPreference {
        match self.transport_preference.load(std::sync::atomic::Ordering::Relaxed) {
            x if x == TransportPreference::Tcp as u8 => TransportPreference::Tcp,
            x if x == TransportPreference::Quic as u8 => TransportPreference::Quic,
            _ => TransportPreference::Auto,
        }
    }

    /// Set the roles we advertise in our announce (`capabilities` bitfield, e.g.
    /// `ANNOUNCE_CAP_DHT_PROXY`). Called once at mesh-start from config; read on every `announce`.
    /// See docs/decisions/dht-over-peer.md (R7 2e-4 advertised role).
    pub fn set_capabilities(&self, capabilities: u8) {
        self.capabilities
            .store(capabilities, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set the local listener port. A new binding needs its own mapping and confirmation.
    pub fn set_tcp_listen_port(&self, port: u16) {
        let mut state = self.tcp_reachability.lock();
        if state.listener_port != port {
            *state = TcpReachability { listener_port: port, ..TcpReachability::default() };
        }
    }

    pub fn set_mapped_tcp_address(&self, address: Option<SocketAddr>) {
        let mut state = self.tcp_reachability.lock();
        if state.listener_port != 0 && state.mapped != address {
            state.mapped = address;
            state.invalidate();
            self.autonat_trigger.notify_one();
        }
    }

    pub fn mapped_tcp_address(&self) -> Option<SocketAddr> {
        self.tcp_reachability.lock().mapped
    }

    pub fn set_manual_tcp_address(&self, address: Option<SocketAddr>) {
        let mut state = self.tcp_reachability.lock();
        let previous = state.candidate();
        state.manual = address;
        if state.candidate() != previous {
            state.invalidate();
        }
    }

    pub fn tcp_reachability_candidate(&self) -> Option<SocketAddr> {
        let state = self.tcp_reachability.lock();
        self.tcp_listener_enabled().then(|| state.candidate()).flatten()
    }

    /// The local TCP listener port our announce carries. It is the LAN path: a peer on our segment dials
    /// it at our private address (`lan_tcp_listener`), which needs no reachability from outside, so it
    /// is announced whenever the listener listens. Only the PUBLIC address waits for the verifier
    /// (beacon, relay directory: `confirmed_tcp_address`). Gating this on the outside check took TCP on
    /// a LAN away behind a router without UPnP.
    fn announced_tcp_listen_port(&self) -> u16 {
        self.tcp_reachability.lock().listener_port
    }

    /// `peer`'s TCP listener on our LAN: its announced TCP listener port at the address we know it by on
    /// this segment. The announce supplies the local port whenever its listener listens (no outside
    /// check needed on a LAN). TCP mode can use the LAN address for TCP dials and transport switches.
    ///
    /// The TCP listener listens on IPv4 only, so the address is the peer's private IPv4 one, from either:
    /// - its current direct UDP path, when that is a LAN address (`::ffff:`-mapped included);
    /// - else its own announce, heard straight from it (hop 0, over multicast or a direct link),
    ///   when the address is in our /24.
    ///   On the stand two instances on one machine linked over its global IPv6, and the TCP listener was
    ///   only reachable at the LAN IPv4 the announce carries.
    /// A public IPv4 path is behind a NAT, where the TCP listener port means nothing, and an announce a relay
    /// forwarded may carry another network's LAN addresses; neither gives a TCP listener. A TCP listener that does
    /// not answer costs one refused connect, never the link. `None` when the peer announced no TCP listener.
    pub fn lan_tcp_listener(&self, peer: &NodeAddress) -> Option<SocketAddr> {
        fn private_v4(addr: &SocketAddr) -> Option<std::net::Ipv4Addr> {
            let v4 = match addr.ip() {
                IpAddr::V4(v4) => v4,
                IpAddr::V6(v6) => v6.to_ipv4_mapped()?,
            };
            (!is_enumerable_wan(&SocketAddr::new(IpAddr::V4(v4), addr.port()))).then_some(v4)
        }
        let (tcp_listen_port, heard_ip) = {
            let book = self.peer_book.lock();
            let record = book.get(peer)?;
            // Its announced private address is OUR LAN only inside our /24: a peer linked straight
            // over the internet announces its own home address too (stand 2026-10-17: the laptop
            // took the PC's 192.168.77.x for a TCP listener, and a switch to TCP waited 12.9 s on it).
            let own = *self.own_lan_v4.lock();
            let heard_ip = record
                .heard_direct
                .then(|| {
                    record
                        .advertised_addresses
                        .iter()
                        .filter_map(private_v4)
                        .find(|ip| ip.is_loopback() || own.is_some_and(|own| same_slash24(own, *ip)))
                })
                .flatten();
            (record.tcp_listen_port, heard_ip)
        };
        if tcp_listen_port == 0 {
            return None;
        }
        let linked_ip = self
            .peer_link_facts(peer)
            .and_then(|facts| facts.remote)
            .as_ref()
            .and_then(private_v4);
        linked_ip.or(heard_ip).map(|ip| SocketAddr::new(IpAddr::V4(ip), tcp_listen_port))
    }

    /// Whether `peer` advertised the DHT-proxy role in its (verified) announce — the role-based
    /// selector for DHT-over-peer (mode b), so we delegate only to a peer that opted in. `false` if we
    /// have no announce-backed record for it. See docs/decisions/dht-over-peer.md.
    pub fn peer_advertises_dht_proxy(&self, peer: &NodeAddress) -> bool {
        self.peer_book
            .lock()
            .get(peer)
            .is_some_and(|r| r.capabilities & crate::announce::ANNOUNCE_CAP_DHT_PROXY != 0)
    }

    /// Friend-proxy (Axis 2): opt in to carry `peer`'s traffic through us. Per-friend, off by default,
    /// revocable ([`revoke_relay_consent`](Self::revoke_relay_consent)). Advertising
    /// `ANNOUNCE_CAP_FRIEND_RELAY` (`set_capabilities`) says we're *willing*; this records *for whom*.
    /// Gating carriage on it is Phase B — the always-on mesh forwarding tier (`relay_enabled`) is
    /// unaffected. See docs/decisions/friend-proxy-by-consent.md.
    pub fn consent_to_relay_for(&self, peer: NodeAddress) {
        self.relay_consent.lock().insert(peer);
    }

    /// Name every node we carry traffic for (see [`consent_to_relay_for`](Self::consent_to_relay_for)).
    /// The whole set, each time: whoever is not in it has no consent from the next carriage admission.
    pub fn set_relay_consents(&self, peers: std::collections::HashSet<NodeAddress>) {
        *self.relay_consent.lock() = peers;
    }

    /// Withdraw a prior [`consent_to_relay_for`](Self::consent_to_relay_for) — effective on the next
    /// carriage admission.
    pub fn revoke_relay_consent(&self, peer: &NodeAddress) {
        self.relay_consent.lock().remove(peer);
    }

    /// Whether we have consented to friend-proxy for `peer` (the Phase B carriage gate reads this).
    pub fn relay_consent_for(&self, peer: &NodeAddress) -> bool {
        self.relay_consent.lock().contains(peer)
    }

    /// Whether `peer` advertised the friend-relay role in its (verified) announce — the consumer-side
    /// selector, mirroring [`peer_advertises_dht_proxy`](Self::peer_advertises_dht_proxy). See
    /// docs/decisions/friend-proxy-by-consent.md.
    pub fn peer_advertises_friend_relay(&self, peer: &NodeAddress) -> bool {
        self.peer_book
            .lock()
            .get(peer)
            .is_some_and(|r| r.capabilities & crate::announce::ANNOUNCE_CAP_FRIEND_RELAY != 0)
    }

    /// A known peer that advertises the friend-relay capability (any advertiser — the consumer checks
    /// reachability + our own consent when it actually routes, Phase B). `None` if none is known.
    /// Mirrors the DHT-proxy candidate selector. See docs/decisions/friend-proxy-by-consent.md.
    pub fn friend_relay_candidate(&self) -> Option<NodeAddress> {
        self.peer_book
            .lock()
            .iter()
            .find(|(peer, r)| {
                **peer != self.local_address
                    && r.capabilities & crate::announce::ANNOUNCE_CAP_FRIEND_RELAY != 0
            })
            .map(|(peer, _)| *peer)
    }

    /// Admit (or reject) carrying ONE frame for `origin` as a friend-proxy (Axis 2): requires prior
    /// per-friend consent ([`relay_consent_for`](Self::relay_consent_for)) AND a per-origin
    /// sliding-window cap ([`FRIEND_RELAY_MAX_CARRIES_PER_WINDOW`]). Records the serve on admit.
    /// `now_ms` injected for testability. See docs/decisions/friend-proxy-by-consent.md.
    fn admit_friend_relay(&self, origin: &NodeAddress, now_ms: u64) -> bool {
        if !self.relay_consent_for(origin) {
            return false;
        }
        let window_start = now_ms.saturating_sub(FRIEND_RELAY_WINDOW_MS);
        let mut log = self.friend_relay_serve_log.lock();
        // Lazy global GC when the map grows large — keeps the common path O(1) on one origin's window.
        if log.len() > 4096 {
            log.retain(|_, hits| {
                hits.retain(|&t| t >= window_start);
                !hits.is_empty()
            });
        }
        let hits = log.entry(*origin).or_default();
        hits.retain(|&t| t >= window_start);
        if hits.len() >= FRIEND_RELAY_MAX_CARRIES_PER_WINDOW {
            return false;
        }
        hits.push(now_ms);
        true
    }

    /// Friend-exit (Axis 2, Phase D): opt in to EGRESS `peer`'s traffic through us. Per-friend, off by
    /// default, revocable ([`revoke_exit_consent`](Self::revoke_exit_consent)). Distinct from
    /// friend-relay consent — egress lends our uplink + IP, a heavier deal. Advertising
    /// `ANNOUNCE_CAP_FRIEND_EXIT` (`set_capabilities`) says we're *willing*; this records *for whom*.
    /// See docs/decisions/friend-proxy-by-consent.md (Phase D).
    pub fn consent_to_exit_for(&self, peer: NodeAddress) {
        self.exit_consent.lock().insert(peer);
    }

    /// Name every node we egress traffic for (see [`consent_to_exit_for`](Self::consent_to_exit_for)).
    /// The whole set, each time, like [`set_relay_consents`](Self::set_relay_consents): whoever is not
    /// in it has no consent from the next egress admission.
    pub fn set_exit_consents(&self, peers: std::collections::HashSet<NodeAddress>) {
        *self.exit_consent.lock() = peers;
    }

    /// Withdraw a prior [`consent_to_exit_for`](Self::consent_to_exit_for) — effective on the next
    /// egress admission.
    pub fn revoke_exit_consent(&self, peer: &NodeAddress) {
        self.exit_consent.lock().remove(peer);
    }

    /// Whether we have consented to friend-exit for `peer` (the Phase D egress gate reads this).
    pub fn exit_consent_for(&self, peer: &NodeAddress) -> bool {
        self.exit_consent.lock().contains(peer)
    }

    /// Whether `peer` advertised the friend-exit role in its (verified) announce — the consumer-side
    /// selector, mirroring [`peer_advertises_friend_relay`](Self::peer_advertises_friend_relay).
    pub fn peer_advertises_friend_exit(&self, peer: &NodeAddress) -> bool {
        self.peer_book
            .lock()
            .get(peer)
            .is_some_and(|r| r.capabilities & crate::announce::ANNOUNCE_CAP_FRIEND_EXIT != 0)
    }

    /// A known peer that advertises the friend-exit capability (any advertiser). `None` if none is
    /// known. Mirrors [`friend_relay_candidate`](Self::friend_relay_candidate).
    pub fn friend_exit_candidate(&self) -> Option<NodeAddress> {
        self.peer_book
            .lock()
            .iter()
            .find(|(peer, r)| {
                **peer != self.local_address
                    && r.capabilities & crate::announce::ANNOUNCE_CAP_FRIEND_EXIT != 0
            })
            .map(|(peer, _)| *peer)
    }

    /// Admit (or pace) egressing `bytes` toward `destination` for `origin` as a friend-exit (Axis 2,
    /// Phase D1): requires prior per-friend consent ([`exit_consent_for`](Self::exit_consent_for)) AND
    /// the owner's optional speed cap ([`set_friend_exit_rate_limit`](Self::set_friend_exit_rate_limit);
    /// none by default). An OPEN (`bytes == 0`) also spends one place of the new-destination rate
    /// ([`FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW`]; repeats are free); per-chunk byte admissions
    /// never touch it, so an established stream that went idle is never "new". `destination` is an
    /// opaque key; `now_ms` is injected for testability (the caller's monotonic clock). Public because
    /// it is the admission primitive the egress leg calls before it dials and for every chunk. See
    /// docs/decisions/friend-proxy-by-consent.md (Phase D1).
    pub fn admit_friend_exit(
        &self,
        origin: &NodeAddress,
        destination: &[u8],
        bytes: u64,
        now_ms: u64,
    ) -> FriendExitAdmission {
        if !self.exit_consent_for(origin) {
            return FriendExitAdmission::Reject;
        }
        let window_start = now_ms.saturating_sub(FRIEND_EXIT_WINDOW_MS);
        let rate = self.friend_exit_rate_limit.load(std::sync::atomic::Ordering::Relaxed);
        let mut log = self.friend_exit_serve_log.lock();
        // Lazy global GC when the map grows large — bound memory across many origins.
        if log.len() > 4096 {
            log.retain(|_, window| {
                window.purge_destinations(window_start);
                !window.destinations.is_empty() || window.tokens > 0
            });
        }
        let window = log.entry(*origin).or_default();

        // Only an open is a destination admission. A chunk (bytes > 0) belongs to a stream that was
        // already admitted, so it pays the speed bucket alone however long it went idle.
        if bytes == 0 {
            let seen_recently = window.destinations.get(destination).is_some_and(|seen| *seen >= window_start);
            if !seen_recently {
                if window.destinations.len() >= FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW {
                    window.purge_destinations(window_start);
                }
                if window.destinations.len() >= FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW {
                    return FriendExitAdmission::Reject;
                }
            }
            window.destinations.insert(destination.to_vec(), now_ms);
            return FriendExitAdmission::Allow;
        }

        // The speed bucket: take the chunk if the budget allows, else ask the caller to wait until
        // enough of the rate has refilled. Wait does not spend tokens; the retry after the sleep does.
        window.refill(now_ms, rate);
        if rate == 0 || bytes <= window.tokens {
            if rate != 0 {
                window.tokens -= bytes;
            }
            return FriendExitAdmission::Allow;
        }
        let needed = bytes - window.tokens;
        let wait_ms = ((u128::from(needed) * 1_000 + u128::from(rate) - 1) / u128::from(rate)) as u64;
        FriendExitAdmission::Wait(std::time::Duration::from_millis(wait_ms.max(1)))
    }

    /// The owner's per-exit speed cap as bytes per second; `None` — no cap (the default).
    pub fn set_friend_exit_rate_limit(&self, bytes_per_second: Option<u64>) {
        self.friend_exit_rate_limit
            .store(bytes_per_second.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }

    /// The limit on what we forward for strangers: set by the app, kept by every way of forwarding.
    pub fn carry_limit(&self) -> &Arc<crate::carry_limit::CarryLimit> {
        &self.carry_limit
    }

    /// Friend-proxy responder (Axis 2): a consenting friend carries `carry.payload` toward `carry.to`
    /// on the origin's behalf. The origin is the VERIFIED neighbour the frame arrived on (anti-spoof —
    /// the frame carries no `from`; carriage is one hop from the origin's friend). Gated on
    /// [`admit_friend_relay`](Self::admit_friend_relay) (per-friend consent + per-origin cap). On
    /// admit, re-emit as routed `Data` FROM the origin over our best path to `to` — content-blind: the
    /// payload is opaque (already E2E-sealed for `to`). See docs/decisions/friend-proxy-by-consent.md.
    async fn handle_friend_relay_carry(
        &self,
        carry: FriendRelayCarryFrame,
        from_neighbor: &NeighborId,
    ) {
        let Some(origin) = self.verified_neighbors.lock().get(from_neighbor).copied() else {
            return; // unverified neighbour — never carry
        };
        if !self.admit_friend_relay(&origin, current_unix_ms().max(0) as u64) {
            return; // no consent, or over the per-origin cap
        }
        let frame =
            NetworkFrame::Data(DataFrame::origin(origin, carry.to, carry.payload)).encode_to_wire();
        let path = self.peer_paths.lock().get(&carry.to).and_then(|s| s.lock().best());
        if let Some(path) = path {
            let _ = path.iface.send_frame(&path.neighbor, &frame).await;
        }
    }

    /// Friend-proxy consumer (Axis 2): ask our consenting friend `friend` to carry `payload` (opaque,
    /// already E2E-sealed for `to`) toward `to`. Sent one hop over our best path to `friend`; the
    /// friend gates on its own consent + cap. `Err` if we have no path to the friend right now. See
    /// docs/decisions/friend-proxy-by-consent.md.
    pub async fn carry_via_friend(
        &self,
        friend: NodeAddress,
        to: NodeAddress,
        payload: Vec<u8>,
    ) -> io::Result<()> {
        // The friend re-wraps the payload as a Data frame and refuses a longer one when it reads ours.
        if payload.len() > crate::protocol::MAX_DATA_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("carry payload of {} bytes is over the {}-byte limit", payload.len(), crate::protocol::MAX_DATA_PAYLOAD),
            ));
        }
        let frame =
            NetworkFrame::FriendRelayCarry(FriendRelayCarryFrame { to, payload }).encode_to_wire();
        let path = self.peer_paths.lock().get(&friend).and_then(|s| s.lock().best());
        match path {
            Some(path) => path.iface.send_frame(&path.neighbor, &frame).await,
            None => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "no path to the friend-proxy",
            )),
        }
    }

    /// Whether the relay→direct upgrade is currently permitted (see `set_allow_direct_punch`). The
    /// runtime forwards this so the rendezvous worker skips the direct-dial leg for a `RelayOnly` profile.
    pub fn allows_direct_punch(&self) -> bool {
        self.allow_direct_punch
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Where the punch learns both sides' NAT mappings (see [`plan_punch`]). The app sets it on start.
    pub fn set_nat_facts(&self, facts: Option<NatFacts>) {
        *self.nat_facts.lock() = facts;
    }

    fn punch_nat(&self, peer: &NodeAddress) -> PunchNat {
        let facts = self.nat_facts.lock().clone();
        facts.map(|facts| facts(peer)).unwrap_or_default()
    }

    /// Whether a punch of `peer` may go now; if so, it is counted and the next one waits longer.
    /// Returns the try's number.
    fn take_punch_turn(&self, peer: NodeAddress, now: Instant) -> Option<u32> {
        let mut retries = self.punch_retries.lock();
        let retry = retries.entry(peer).or_insert(PunchRetry { tries: 0, next: now });
        if now < retry.next {
            return None;
        }
        retry.tries = retry.tries.saturating_add(1);
        retry.next = now + PunchRetry::pause_after(retry.tries);
        Some(retry.tries)
    }

    /// Whether another try to take a relayed `peer` direct may go now — a hole punch or a rendezvous
    /// dial of its beacon endpoints: one budget for both, the punch's pauses (30 s, doubling, up to
    /// 30 min). A pair that cannot go direct was dialled by rendezvous every sweep, and each failed
    /// dial left a fresh relayed link and a hello exchange behind it (live 2026-12-21: every 1.5–2
    /// min). A peer reached directly starts over.
    pub fn take_direct_upgrade_turn(&self, peer: &NodeAddress) -> bool {
        let direct = self
            .peer_paths
            .lock()
            .get(peer)
            .and_then(|set| set.lock().best())
            .is_some_and(|path| matches!(path.quality, PathQuality::Direct));
        if direct {
            self.punch_retries.lock().remove(peer);
            return true;
        }
        self.take_punch_turn(*peer, Instant::now()).is_some()
    }

    pub async fn upgrade_relay_links_via_punch(self: &Arc<Self>) {
        let relay_only: Vec<NodeAddress> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter(|(peer, _)| **peer != self.local_address)
                .filter_map(|(peer, set)| {
                    let best = set.lock().best()?;
                    (!matches!(best.quality, PathQuality::Direct)).then_some(*peer)
                })
                .collect()
        };
        for peer in relay_only {
            self.punch_upgrade_peer(peer).await;
        }
    }

    /// Hole-punch a single relay-only `peer` toward a DIRECT link: coordinate a punch through the
    /// common relay (`request_punch`), let the pinholes open, then dial it directly. Idempotent +
    /// self-guarding — if the peer is already reachable directly (a prior attempt won, or another
    /// path raced in) this is a no-op. That makes it safe to call from BOTH the periodic
    /// `upgrade_relay_links_via_punch` sweep AND the event-driven `next_relay_upgrade` signal, so a
    /// relay link is upgraded within ~`PUNCH_PROBE_GRACE` of forming instead of within a reconcile
    /// interval. См. docs/decisions/mesh-hole-punching.md.
    pub async fn punch_upgrade_peer(self: &Arc<Self>, peer: NodeAddress) {
        if peer == self.local_address {
            return;
        }
        // Master privacy gate (ConnectionPrivacyMode::RelayOnly): never climb to a direct link — keep
        // the working relay path so a contact can't learn our IP. Both the periodic sweep and the
        // event-driven signal funnel through here, so this one check disables the UDP hole-punch
        // upgrade entirely. См. docs/decisions/connection-quality-ladder.md (privacy axis).
        if !self.allows_direct_punch() {
            return;
        }
        // TCP for our hops: a punched path is UDP.
        if self.transport_preference() == TransportPreference::Tcp {
            return;
        }
        // Re-check at call time: the signal may be stale (the peer went direct between the emit and
        // now), in which case there is nothing to punch.
        let still_relay_only = {
            let map = self.peer_paths.lock();
            map.get(&peer)
                .and_then(|set| set.lock().best())
                .map(|p| !matches!(p.quality, PathQuality::Direct))
                .unwrap_or(false)
        };
        if !still_relay_only {
            // Direct again: a later fall back to the relay punches at once.
            self.punch_retries.lock().remove(&peer);
            return;
        }
        self.dial_same_segment(peer);
        let Some(try_number) = self.take_punch_turn(peer, Instant::now()) else {
            return;
        };
        let nat = self.punch_nat(&peer);
        if plan_punch(&self.local_address, &peer, nat).is_none() {
            omni_net_primitives::trace_line(
                "net/punch",
                &format!("request peer={peer} try={try_number} own={:?} peer_nat={:?} -> skipped: both NATs map per destination", nat.own, nat.peer),
            );
            return;
        }
        // Ask the shared relay to coordinate: its `PunchSync` drives BOTH sides — each opens its
        // pinhole and the side `plan_punch` names dials through them (`handle_punch_sync`). No dial
        // here: that would ignore the role and double-dial when both peers auto-upgrade the same
        // pair (QUIC has no symmetric open). The relay coordinates both even if only one side
        // initiated (it `PunchSync`s both).
        let relays = self.request_punch(peer).await;
        omni_net_primitives::trace_line(
            "net/punch",
            &format!("request peer={peer} try={try_number} own={:?} peer_nat={:?} asked={relays}", nat.own, nat.peer),
        );
    }

    /// The peer may sit on our own segment. The relay's punch only knows reflexive endpoints, and two
    /// nodes behind one router share one, which most routers do not loop back. So its private addresses
    /// in our /24 (its announce carries them, a relayed one too) are dialed straight. Live 2026-12-12:
    /// laptop and desktop on one LAN talked through a third node on another network, for good.
    ///
    /// - One side dials, the one `decide_punch_role` names, as for the punch: both dialing made two
    ///   connections for one link.
    /// - In the background, under the punch cap: a silent address holds a dial for `LOCAL_DIAL_TIMEOUT`,
    ///   and the sweep and the event-driven upgrade go peer by peer.
    /// - The same addresses again only after `SAME_SEGMENT_RETRY`: two homes on one private range are
    ///   common. The identity challenge refuses anyone else found at the address.
    fn dial_same_segment(self: &Arc<Self>, peer: NodeAddress) {
        if decide_punch_role(&self.local_address, &peer) != PunchRole::Dialer {
            return;
        }
        let addresses = self.same_segment_addresses(&peer);
        if addresses.is_empty() {
            return;
        }
        let now = Instant::now();
        {
            let mut tried = self.same_segment_tried.lock();
            tried.retain(|_, (_, at)| now.saturating_duration_since(*at) < SAME_SEGMENT_RETRY);
            if tried.get(&peer).is_some_and(|(before, _)| *before == addresses) {
                return;
            }
            tried.insert(peer, (addresses.clone(), now));
        }
        let Some(attempt) = PunchAttempt::start(&self.punch_attempts) else {
            self.same_segment_tried.lock().remove(&peer);
            return;
        };
        let this = Arc::clone(self);
        self.spawn_dial_work(async move {
            let _ = this.dial_udp_direct(peer, addresses).await;
            drop(attempt);
        });
    }

    /// `peer`'s announced private IPv4 addresses inside our /24: where it can be reached straight when it
    /// shares our segment. Empty while we know no LAN address of our own.
    fn same_segment_addresses(&self, peer: &NodeAddress) -> Vec<SocketAddr> {
        let Some(own) = *self.own_lan_v4.lock() else {
            return Vec::new();
        };
        let book = self.peer_book.lock();
        let Some(record) = book.get(peer) else {
            return Vec::new();
        };
        record
            .advertised_addresses
            .iter()
            .copied()
            .filter(|address| match address.ip() {
                IpAddr::V4(v4) => v4 != own && v4.is_private() && same_slash24(own, v4),
                IpAddr::V6(_) => false,
            })
            .collect()
    }

    /// Await the next peer signalled for a fast (event-driven) relay→direct punch-upgrade. The
    /// runtime drains this in a dedicated task and calls `punch_upgrade_peer` immediately, so the
    /// upgrade fires on the relay-link-up / direct-link-loss EVENT rather than on the reconcile
    /// timer. Returns `None` only once the Network is dropped (channel closed).
    pub async fn next_relay_upgrade(&self) -> Option<NodeAddress> {
        self.relay_upgrade_rx.lock().await.recv().await
    }

    /// Resolve the moment a neighbour is freshly verified — the event-driven wake for the AutoNAT
    /// self-reachability loop. A fresh verification may mean a new WAN UDP verifier (the relay's UDP
    /// transport) just came up, so the loop can confirm our endpoint NOW rather than on the next announce
    /// tick. The periodic interval stays the backstop. Mirrors `next_relay_upgrade`; `Notify` coalesces
    /// and never drops a wake. Phase B. См. docs/decisions/connectivity-upgrade-via-peer-relay.md.
    pub async fn autonat_triggered(&self) {
        self.autonat_trigger.notified().await;
    }

    /// R1a connection-quality ladder — transport climb. For every peer we reach over a RELAY, register
    /// an additional relay path over EVERY transport link we hold to that same relay node, so
    /// `path_rank` can climb to the faster transport (UDP relay, rung 1) and fail back to the reliable
    /// one (TCP relay, rung 0). The relay is identified by IDENTITY (`verified_neighbors`), since the
    /// same relay reached over TCP vs UDP is a DIFFERENT per-transport neighbour. Best-effort +
    /// idempotent: a transport the peer already has is skipped, so this is a no-op until we actually
    /// hold two transport links to a relay (the dual-transport autoconnect — STEP 2b wiring). The runtime
    /// calls it on the reconcile timer. See docs/decisions/connection-quality-ladder.md.
    pub fn upgrade_relay_transports(&self) {
        // TCP for our hops: the relay stays on its TCP transport (there is no UDP one to climb to in
        // QUIC mode either way).
        if self.transport_preference() == TransportPreference::Tcp {
            return;
        }
        // Snapshot the relayed peers + their relay node (by identity) + the route cost.
        let relayed: Vec<(NodeAddress, NodeAddress, u8)> = {
            let verified = self.verified_neighbors.lock();
            let map = self.peer_paths.lock();
            map.iter()
                .filter(|(peer, _)| **peer != self.local_address)
                .filter_map(|(peer, set)| {
                    let best = set.lock().best()?;
                    match best.quality {
                        PathQuality::Direct => None, // already direct — nothing to climb here
                        PathQuality::Relay { hops } => {
                            let relay_node = *verified.get(&best.neighbor)?;
                            Some((*peer, relay_node, hops))
                        }
                    }
                })
                .collect()
        };

        for (peer, relay_node, hops) in relayed {
            // Every transport link we hold to this relay = its DIRECT paths in our peer_paths.
            let relay_links: Vec<(NeighborId, InterfaceHandle)> = {
                let map = self.peer_paths.lock();
                match map.get(&relay_node) {
                    Some(set) => set
                        .lock()
                        .paths
                        .iter()
                        .filter(|p| matches!(p.quality, PathQuality::Direct))
                        .map(|p| (p.neighbor.clone(), Arc::clone(&p.iface)))
                        .collect(),
                    None => Vec::new(),
                }
            };
            // transports the peer already has a path over — don't double-register.
            let have_ifaces: Vec<InterfaceId> = {
                let map = self.peer_paths.lock();
                match map.get(&peer) {
                    Some(set) => set.lock().paths.iter().map(|p| p.iface.id()).collect(),
                    None => Vec::new(),
                }
            };
            for (relay_neighbor, iface) in relay_links {
                let stopped = self.registration_stopped.lock();
                if *stopped
                    || self.carrier_refused(&iface, &relay_neighbor)
                    || have_ifaces.contains(&iface.id())
                    || !self.verified_neighbors.lock().contains_key(&relay_neighbor)
                {
                    continue;
                }
                // A 1-hop-to-the-relay transport path to `peer`: the relay forwards regardless of which
                // transport we ride to it, so this is a valid equal-cost alternative `path_rank` ranks.
                self.register_path(
                    peer,
                    relay_neighbor,
                    iface,
                    PathQuality::Relay { hops },
                    false,
                );
            }
        }
    }

    /// Ask common neighbours to coordinate a direct hole-punch to `target` (P2):
    /// send a `PunchRequest` to every peer we have a path to — whichever one also
    /// has a path to `target` relays a `PunchSync` to both sides, so both open
    /// pinholes. Best-effort. The actual direct dial is the CALLER's (it owns the
    /// resulting Link); this only opens the pinholes so that dial can pass the
    /// peer's NAT filter. См. docs/decisions/mesh-hole-punching.md.
    /// Returns how many neighbours were asked.
    pub async fn request_punch(&self, target: NodeAddress) -> usize {
        let nonce = OsRng.next_u64();
        let wire =
            NetworkFrame::PunchRequest(PunchRequestFrame { target, nonce }).encode_to_wire();
        let relays: Vec<(NeighborId, InterfaceHandle)> = {
            let map = self.peer_paths.lock();
            map.iter()
                .filter(|(peer, _)| **peer != target)
                .filter_map(|(_, set)| set.lock().best().map(|p| (p.neighbor, p.iface)))
                .collect()
        };
        let asked = relays.len();
        for (neighbor, iface) in relays {
            let _ = iface.send_frame(&neighbor, &wire).await;
        }
        asked
    }

    /// Relay role: a peer asked us to coordinate a hole-punch to `req.target`. If
    /// we have a verified path to the target, tell each side the OTHER's reflexive
    /// endpoint (the source address we observe for its connection to us) + the
    /// shared nonce, so both probe each other's endpoint. P2.
    async fn handle_punch_request(
        &self,
        req: PunchRequestFrame,
        from_neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        let requester = match self.verified_neighbors.lock().get(from_neighbor).copied() {
            Some(id) => id,
            None => return, // unverified neighbour — ignore
        };
        if requester == req.target {
            return;
        }
        // Each side's address as WE see it on its own direct UDP link to us: the punch is UDP, so a
        // TCP link's port means nothing to it, and a path through another node shows that node.
        let (Some((_, _, requester_reflexive)), Some((target_neighbor, target_iface, target_reflexive))) =
            (self.direct_udp_address_of(&requester), self.direct_udp_address_of(&req.target))
        else {
            return; // not a relay for this punch: no direct UDP link to one of them
        };
        // Tell the target about the requester …
        let to_target = NetworkFrame::PunchSync(PunchSyncFrame {
            peer: requester,
            peer_endpoint: requester_reflexive,
            nonce: req.nonce,
        })
        .encode_to_wire();
        let _ = target_iface.send_frame(&target_neighbor, &to_target).await;
        // … and the requester about the target.
        let to_requester = NetworkFrame::PunchSync(PunchSyncFrame {
            peer: req.target,
            peer_endpoint: target_reflexive,
            nonce: req.nonce,
        })
        .encode_to_wire();
        let _ = iface.send_frame(from_neighbor, &to_requester).await;
    }

    /// `node`'s public address as we see it on a direct, verified UDP link of its, with that link.
    fn direct_udp_address_of(&self, node: &NodeAddress) -> Option<(NeighborId, InterfaceHandle, SocketAddr)> {
        let set = self.peer_paths.lock().get(node).cloned()?;
        let candidates: Vec<(NeighborId, InterfaceHandle)> = set
            .lock()
            .paths
            .iter()
            .filter(|p| matches!(p.quality, PathQuality::Direct) && p.iface.kind() == InterfaceKind::QuicOverUdp)
            .map(|p| (p.neighbor.clone(), p.iface.clone()))
            .collect();
        let verified = self.verified_neighbors.lock();
        candidates.into_iter().find_map(|(neighbor, iface)| {
            if verified.get(&neighbor) != Some(node) {
                return None;
            }
            let address = iface.remote_addr(&neighbor)?;
            Some((neighbor, iface, address))
        })
    }

    /// `PunchSync` told us the peer's reflexive endpoint. Exactly ONE side dials (QUIC has no
    /// symmetric simultaneous-open); [`plan_punch`] elects it from both NATs, by address order when
    /// they do not decide it:
    /// - **Listener**: fire one outbound QUIC Initial at the peer's endpoint (over our UDP
    ///   interface, whatever link the `PunchSync` came over) to open OUR pinhole toward it. It
    ///   won't complete — the dialer's Initial forms the link — so it's spawned: the handshake
    ///   timeout can't stall the dispatcher, and the Initial packet opens the pinhole regardless.
    /// - **Dialer**: after a grace for the listener's probe to land, dial the peer AT that endpoint
    ///   → mutual challenge → verified DIRECT Link (joins the PathSet; `send` leaves the relay).
    ///
    /// Both arms spawn, so the dispatcher never blocks (a real dial would). D1 fix: the probe is a
    /// real `connect_endpoint`, not `send_frame` (which is a prod no-op for an unlinked neighbour).
    /// P2 / docs/decisions/mesh-hole-punching.md.
    async fn handle_punch_sync(
        self: &Arc<Self>,
        sync: PunchSyncFrame,
        from_neighbor: &NeighborId,
    ) {
        // The peer may climb to UDP; our hop stays TCP.
        if self.transport_preference() == TransportPreference::Tcp {
            return;
        }
        // Only from a relay we verified, as a `PunchRequest`: anyone who reached our socket had us
        // open connections to whatever endpoint it named, as many as it sent (blind audit
        // 2026-11-10). A sync may come unasked (the other side asked), so there is no nonce to hold
        // it to — the cap on attempts at once bounds what a verified node can make us do.
        if !self.verified_neighbors.lock().contains_key(from_neighbor) {
            return;
        }
        let peer = sync.peer;
        let endpoint = sync.peer_endpoint;
        let nat = self.punch_nat(&peer);
        let Some(role) = plan_punch(&self.local_address, &peer, nat) else {
            omni_net_primitives::trace_line(
                "net/punch",
                &format!("sync peer={peer} at={endpoint} own={:?} peer_nat={:?} -> skipped: both NATs map per destination", nat.own, nat.peer),
            );
            return;
        };
        let Some(attempt) = PunchAttempt::start(&self.punch_attempts) else {
            omni_net_primitives::trace_line("net/punch", &format!("sync peer={peer} at={endpoint} -> skipped: too many punches at once"));
            return;
        };
        omni_net_primitives::trace_line(
            "net/punch",
            &format!("sync peer={peer} at={endpoint} own={:?} peer_nat={:?} role={role:?}", nat.own, nat.peer),
        );
        match role {
            PunchRole::Listener => {
                // The probe opens our NAT for UDP: the sync may have come over a TCP link.
                let Some(iface) = self.interfaces.iter().find(|i| i.kind() == InterfaceKind::QuicOverUdp).cloned() else {
                    return;
                };
                let this = Arc::clone(self);
                self.spawn_dial_work(async move {
                    // It does not complete (the dialer's Initial forms the link); by the time it gives
                    // up, the peer's dial has landed or not.
                    let _ = iface.connect_endpoint(&endpoint.to_string()).await;
                    let outcome = if this.has_live_direct_path(&peer, InterfaceKind::QuicOverUdp) { "direct" } else { "still relayed" };
                    omni_net_primitives::trace_line("net/punch", &format!("probe peer={peer} at={endpoint} -> {outcome}"));
                    drop(attempt);
                });
            }
            PunchRole::Dialer => {
                let this = Arc::clone(self);
                self.spawn_dial_work(async move {
                    tokio::time::sleep(PUNCH_PROBE_GRACE).await;
                    // UDP to that endpoint only: `dial` would fall back to a route through a node
                    // and call that a success. The endpoint stays in the book for later redials.
                    this.remember_udp_dial_hints(peer, vec![endpoint]);
                    let outcome = match this.dial_udp_direct(peer, vec![endpoint]).await {
                        Ok(Some(_)) => "direct".to_string(),
                        Ok(None) => "direct already".to_string(),
                        Err(error) => format!("failed: {error}"),
                    };
                    omni_net_primitives::trace_line("net/punch", &format!("dial peer={peer} at={endpoint} -> {outcome}"));
                    drop(attempt);
                });
            }
        }
    }

    /// Peer told us its high-water → offer it every `(feed, seq, msg_id)` we hold
    /// past it (bounded). Re-offering something it has above a gap is harmless
    /// (the receiver dedups by `(feed, seq)`).
    async fn handle_anti_entropy_have(
        &self,
        have: AntiEntropyHaveFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        let mut peer = ReconcileState::new();
        for (feed, seq) in &have.marks {
            peer.set(*feed, *seq);
        }
        // Record the peer's advertised interests (its subscribed dests) + whether it forwards for us,
        // so we can scope the offer: we hand a held frame to this peer only if the frame's dest is one
        // the peer wants, or the peer carries our traffic. Everything else stays with us — closing the
        // "offer the whole inventory to any route-candidate" leak.
        let peer_node = self.verified_neighbors.lock().get(neighbor).copied();
        let peer_interests = peer_node
            .map(|node| self.resolve_peer_interests(&node, &have.interests))
            .unwrap_or_default();
        if let Some(node) = peer_node {
            self.peer_interests
                .lock()
                .insert(node, peer_interests.clone());
        }
        let peer_is_forwarder = peer_node.map(|n| self.is_forwarder(&n)).unwrap_or(false);
        if let Some(node) = peer_node {
            self.durable_store.lock().drop_delivered_to(&node, &peer);
        }

        // Snapshot (feed, seq, dest, msg_id) under the store lock, THEN filter by relevance (which
        // locks group_subscriptions) — never nested, keeping the store → group_subscriptions order.
        // What is offered is what the store holds past the peer's marks: built from the marks we
        // keep, the list first took every feed ever seen — any node can make up feeds under its own
        // prefix — and only then dropped what is no longer held (blind audit 2026-11-10).
        let candidates: Vec<(FeedId, u64, NodeAddress, u64)> = {
            let store = self.durable_store.lock();
            let mut held: Vec<(FeedId, u64, NodeAddress, u64)> = store
                .frames()
                .filter(|frame| frame.seq > peer.high_water(&frame.feed_id))
                .map(|frame| (frame.feed_id, frame.seq, frame.to, frame.msg_id))
                .collect();
            held.sort_unstable_by_key(|(feed, seq, _, _)| (*feed, *seq));
            held
        };
        if candidates.is_empty() {
            return;
        }
        let entries: Vec<(FeedId, u64, u64)> = candidates
            .into_iter()
            .filter(|(_, _, to, _)| {
                self.feed_relevant_to_peer(to, peer_node.as_ref(), peer_is_forwarder)
            })
            .map(|(feed, seq, _, msg_id)| (feed, seq, msg_id))
            .collect();
        let entries = self.entries_due(neighbor, &have, entries);
        if entries.is_empty() {
            return;
        }
        let frame = NetworkFrame::AntiEntropyOffer(AntiEntropyOfferFrame { entries });
        let _ = iface.send_frame(neighbor, &frame.encode_to_wire()).await;
    }

    /// Those of `held` that go to `neighbor` now, at most one frame of them. A peer that has no room for
    /// our frames, or that lacks an old one below them (its mark stands still), got the same list of up to
    /// 64 KB every 20 seconds for as long as the link was up — on a phone, day and night; and then again
    /// whole for every new frame in it. A frame that is new, or whose feed moved on at the peer, goes at
    /// once, and all of them when the peer wants something else or the link is new; the same frame goes a
    /// few times, in case it was lost on the way, and then seldom.
    fn entries_due(&self, neighbor: &NeighborId, have: &AntiEntropyHaveFrame, held: Vec<(FeedId, u64, u64)>) -> Vec<(FeedId, u64, u64)> {
        use std::hash::{Hash, Hasher};
        let marks: HashMap<&FeedId, u64> = have.marks.iter().map(|(feed, seq)| (feed, *seq)).collect();
        let mut wants = std::collections::hash_map::DefaultHasher::new();
        have.interests.hash(&mut wants);
        let now = Instant::now();
        let mut offers = self.last_offers.lock();
        let offered = offers.entry(neighbor.clone()).or_default();
        let still_held: HashSet<(FeedId, u64)> = held.iter().map(|(feed, seq, _)| (*feed, *seq)).collect();
        offered.retain(|frame, _| still_held.contains(frame));
        held.into_iter()
            .filter(|(feed, seq, msg_id)| {
                let mut hasher = wants.clone();
                (marks.get(feed), msg_id).hash(&mut hasher);
                let fingerprint = hasher.finish();
                match offered.get(&(*feed, *seq)) {
                    Some(last) if last.fingerprint == fingerprint => now.duration_since(last.at) >= last.pause(),
                    _ => {
                        offered.insert((*feed, *seq), SentOffer { fingerprint, times: 0, at: now });
                        true
                    }
                }
            })
            .take(crate::protocol::MAX_OFFER_ENTRIES)
            .collect::<Vec<_>>()
            .into_iter()
            .inspect(|(feed, seq, _)| {
                if let Some(sent) = offered.get_mut(&(*feed, *seq)) {
                    (sent.times, sent.at) = (sent.times + 1, now);
                }
            })
            .collect()
    }

    /// Peer offered `(feed, seq, msg_id)` entries → request the msg_ids we lack.
    async fn handle_anti_entropy_offer(
        &self,
        offer: AntiEntropyOfferFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        let want: Vec<u64> = {
            let reconcile = self.durable_reconcile.lock();
            let refused = self.durable_refused.lock();
            offer
                .entries
                .iter()
                .filter(|(feed, seq, _)| !reconcile.contains(feed, *seq))
                .filter(|(feed, seq, _)| {
                    refused.get(&(*feed, *seq)).is_none_or(|at| at.elapsed() >= REFUSED_ASKED_AGAIN_AFTER)
                })
                .map(|(_, _, msg_id)| *msg_id)
                .take(crate::protocol::MAX_REQUEST_IDS)
                .collect()
        };
        if want.is_empty() {
            return;
        }
        let frame = NetworkFrame::AntiEntropyRequest(AntiEntropyRequestFrame { msg_ids: want });
        let _ = iface.send_frame(neighbor, &frame.encode_to_wire()).await;
    }

    /// Peer requested msg_ids → send the matching durable frames it lacks, of those we would have
    /// offered it (`feed_relevant_to_peer`). A request is not a pass: msg_ids of a group's frames are
    /// guessable from feed ids seen elsewhere, and before, any neighbour that named them got the
    /// frames of a group it is not in (V-06).
    async fn handle_anti_entropy_request(
        &self,
        request: AntiEntropyRequestFrame,
        neighbor: &NeighborId,
        iface: &InterfaceHandle,
    ) {
        let Some(peer_node) = self.verified_neighbors.lock().get(neighbor).copied() else {
            return;
        };
        let peer_is_forwarder = self.is_forwarder(&peer_node);
        let wanted: HashSet<u64> = request
            .msg_ids
            .into_iter()
            .take(MAX_ANTI_ENTROPY_ENTRIES)
            .collect();
        // Snapshot under the store lock, THEN filter by relevance (locks group_subscriptions) —
        // never nested, keeping the store → group_subscriptions order.
        let frames: Vec<DurableDataFrame> = {
            let store = self.durable_store.lock();
            store
                .frames()
                .filter(|f| wanted.contains(&f.msg_id))
                .cloned()
                .collect()
        };
        let frames = frames.into_iter().filter(|f| {
            self.feed_relevant_to_peer(&f.to, Some(&peer_node), peer_is_forwarder)
        });
        for frame in frames {
            let wire = NetworkFrame::DurableData(frame).encode_to_wire();
            let _ = iface.send_frame(neighbor, &wire).await;
        }
    }

    async fn handle_announce(
        &self,
        announce: Announce,
        iface: &InterfaceHandle,
        neighbor: &crate::interface::NeighborId,
    ) -> Result<(), AnnounceHandlerError> {
        // 1. Игнорируем свои own announce'ы (loopback при multicast).
        if announce.destination == self.local_address {
            return Ok(());
        }
        // 2. Verify signature (anti-impersonation gate).
        let now_ms = current_unix_ms();
        announce
            .verify(now_ms)
            .map_err(AnnounceHandlerError::Verify)?;
        // 2a. Fresh only (V-07): an announce past its own TTL is a replay, not news of the peer. The
        // TTL a peer may claim is capped, so a replay cannot live long either.
        let ttl_secs = announce.ttl_seconds.min(MAX_ANNOUNCE_TTL_SECONDS);
        if announce.timestamp.saturating_add(i64::from(ttl_secs) * 1000) < now_ms {
            net_trace(&format!("ANNOUNCE stale dest={:?}", announce.destination));
            return Ok(());
        }
        // 3. Remember who this is and where to dial them (address book).
        let dest = announce.destination;
        // The hop count is not signed (forwarders raise it), so 0 is believed only from the peer
        // itself. A verified neighbour that is someone else and hands us X's announce at hop 0 would
        // otherwise pass for X's direct link (V-07).
        let arrival_identity = self.verified_neighbors.lock().get(neighbor).copied();
        let hop_count = match arrival_identity {
            Some(identity) if identity != dest => announce.hop_count.max(1),
            _ => announce.hop_count,
        };
        // NB: deliberately do NOT refresh `peer_last_seen` from an announce. A relay CACHES a peer's
        // announce and keeps re-forwarding it for up to its TTL (~300s) AFTER the peer dies, so an
        // announce is NOT proof of CURRENT liveness — treating it as such re-seeds the dead peer and
        // defeats the relay-only-peer prune (observed live: a killed relay peer lingered ~2.5 min,
        // re-seeded 7× by relay-forwarded announces). Relay-peer liveness is driven SOLELY by the
        // SOLICITED routed `PeerPong` — Data is excluded for the SAME reason (a relay drains a dead
        // peer's buffered Data; see the data handler), so neither cacheable announce nor buffered Data
        // re-seeds it. See docs/bugs/relay-presence-false-online-dead-peer.md.
        let fresh_address = {
            let mut book = self.peer_book.lock();
            let newer_known = book
                .get(&dest)
                .is_some_and(|known| known.announce_timestamp > announce.timestamp);
            if !newer_known && admit_peer_book_entry(&mut book, &dest) {
                let fresh = announce.advertised_addresses.iter().any(|address| {
                    book.get(&dest).is_none_or(|known| !known.advertised_addresses.contains(address))
                });
                book.insert(
                    dest,
                    PeerRecord {
                        pubkey: Some(announce.pubkey),
                        advertised_addresses: announce.advertised_addresses.clone(),
                        capabilities: announce.capabilities,
                        tcp_listen_port: announce.tcp_listen_port,
                        heard_direct: hop_count == 0,
                        announce_timestamp: announce.timestamp,
                    },
                );
                fresh
            } else {
                false
            }
        };
        if fresh_address {
            self.request_udp_upgrade(dest, true);
        }
        // 4. Update path table soft-state (feeds Phase β multi-hop routing).
        let ttl = Duration::from_secs(u64::from(ttl_secs));
        self.path_table.update(
            dest,
            iface.id(),
            neighbor.clone(),
            hop_count,
            ttl,
            Instant::now(),
        );
        Ok(())
    }

    /// Responder side of identity verification. Someone challenged us to prove
    /// we own `request.to`. If that's really us, sign the nonce and reply; then
    /// challenge *them* back (with resends — see below) so the link is mutually
    /// authenticated.
    async fn handle_challenge_request(
        &self,
        request: ChallengeRequest,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
    ) {
        // Misdirected — the challenger expects a different identity at this
        // endpoint. Don't sign (we couldn't prove their expected address anyway).
        // «Whoever you are» is answered only by a relay — its address is public in the directory
        // anyway; an ordinary node does not tell a scanner who sits at its address.
        let anonymous = request.to == NodeAddress::ANY && self.relay_card.lock().is_some();
        if request.to == NodeAddress::ANY && !anonymous {
            // Not a relay: close at once, so a searcher moves on instead of waiting out its resends.
            iface.close_neighbor(neighbor);
            return;
        }
        if request.to != self.local_address && !anonymous {
            return;
        }
        // Direct links are kept only with the relays (`keep_direct_only_with`). Refuse a dialer we
        // will not keep BEFORE proving who we are: answering first let the dialer verify us, count
        // the link as up, lose it a moment later when our own check refused it — and dial again
        // every few seconds, holding on to that dying direct path instead of the relay one (stand
        // 2026-10-14: 170 refusals in 10 min, the contact never moved onto the relay). The claim is
        // unverified, but a refusal grants nothing.
        if self.direct_refused(&request.from) {
            crate::tcp_trace::tcp_trace(
                "net/direct-off",
                &format!("refusing dialer neighbor={neighbor:?} claims={:?}", request.from),
            );
            iface.close_neighbor(neighbor);
            return;
        }
        // Our hops' transport binds a dialer too, not only our own dials: TCP takes a dialer only
        // through a TCP listener, QUIC only over raw UDP. So «tcp — auto» rides TCP, «quic — auto» QUIC,
        // and «quic — tcp» has no link at all (owner, 2026-10-16). Before: a TCP profile dialed
        // nothing over UDP but took a contact's UDP dial, and its hop rode UDP all the same.
        if self.carrier_refused(iface, neighbor) {
            crate::tcp_trace::tcp_trace(
                "net/transport-off",
                &format!(
                    "refusing dialer neighbor={neighbor:?} claims={:?} ours={:?}",
                    request.from,
                    self.transport_preference()
                ),
            );
            iface.close_neighbor(neighbor);
            return;
        }

        // The answer is bound to THIS connection's TLS session (V-03): relayed by a man in the middle
        // onto its own session with the challenger, it no longer verifies.
        let Some(binding) = iface.channel_binding(neighbor) else {
            crate::tcp_trace::tcp_trace(
                "net/challenge",
                &format!("no channel binding on neighbor={neighbor:?}: not answering"),
            );
            return;
        };
        let response = respond_to_challenge(&self.identity, &request.nonce, &binding);
        let response_frame = NetworkFrame::ChallengeResponse(ChallengeResponseFrame {
            nonce: request.nonce,
            from: self.local_address,
            to: request.from,
            response,
        });
        if let Err(e) = iface
            .send_frame(neighbor, &response_frame.encode_to_wire())
            .await
        {
            eprintln!("[omni-network] challenge response send failed: {e}");
            return;
        }

        // Challenge back for mutual auth — but only if we didn't already
        // initiate a challenge to this neighbor (we're the dialer) and haven't
        // already verified them. This breaks the otherwise-infinite ping-pong.
        let nonce = fresh_challenge_nonce();
        {
            let mut pending = self.outbound_challenges.lock();
            let verified = self.verified_neighbors.lock();
            if pending.contains_key(neighbor) || verified.contains_key(neighbor) {
                return;
            }
            pending.insert(neighbor.clone(), OutboundChallenge {
                nonce,
                expected: request.from,
                role: ChallengeRole::Responder,
                observed: None,
                have: None,
                dial_back: None,
            });
        }
        let back = NetworkFrame::ChallengeRequest(ChallengeRequest {
            nonce,
            from: self.local_address,
            to: request.from,
        });
        let wire = back.encode_to_wire();
        crate::tcp_trace::tcp_trace(
            "challenge/back",
            &format!("neighbor={neighbor:?} expect={:?}", request.from),
        );
        if let Err(e) = iface.send_frame(neighbor, &wire).await {
            eprintln!("[omni-network] challenge-back send failed: {e}");
            let mut pending = self.outbound_challenges.lock();
            if pending.get(neighbor).is_some_and(|challenge| challenge.nonce == nonce) {
                pending.remove(neighbor);
                self.pending_data.lock().remove(neighbor);
                iface.close_neighbor(neighbor);
            }
            return;
        }
        // Re-send the SAME challenge-back (same nonce) like `run_dialer_challenge` does for the
        // dialer half — and for the same reason. On an asymmetric-UDP carrier (mobile flow-throttle:
        // peer→us dies, us→peer lives) the peer's single ChallengeResponse is easily lost; without
        // resends we then stay "handshaking" FOREVER: never a verified neighbour, so every live
        // Data frame the peer sends us is buffered/dropped in `handle_data`, node-ctx never forms,
        // and only durable frames (which bypass the verify gate) cross — the observed
        // "laptop→PC delivers only via the ~40 s durable backstop" failure. A resend re-elicits the
        // response, and by the later attempts the peer's transport has typically migrated onto its
        // TCP listener, which the response then rides. A LATE response still verifies — the pending
        // entry is only removed by `handle_challenge_response` / teardown, never by this loop.
        // See docs/bugs/relay-less-mobile-transport-findings.md.
        let challenges = Arc::clone(&self.outbound_challenges);
        let iface = Arc::clone(iface);
        let neighbor = neighbor.clone();
        self.spawn_dial_work(async move {
            for _ in 1..CHALLENGE_SEND_ATTEMPTS {
                tokio::time::sleep(CHALLENGE_TIMEOUT).await;
                let still_pending = challenges
                    .lock()
                    .get(&neighbor)
                    .is_some_and(|c| c.nonce == nonce);
                if !still_pending {
                    return; // answered (verified) or torn down — stop resending
                }
                crate::tcp_trace::tcp_trace(
                    "challenge/back-resend",
                    &format!("neighbor={neighbor:?}"),
                );
                let _ = iface.send_frame(&neighbor, &wire).await;
            }
        });
    }

    /// We sent a challenge and this is the answer. Verify it proves the
    /// expected NodeAddress; on success mark the neighbor verified and either
    /// wake `dial` (we were the dialer) or hand an incoming Link to `accept`
    /// (we were the responder challenging back).
    async fn handle_challenge_response(
        &self,
        response: ChallengeResponseFrame,
        iface: &InterfaceHandle,
        neighbor: &NeighborId,
    ) {
        let (nonce, expected, waker) = {
            let mut challenges = self.outbound_challenges.lock();
            let Some(challenge) = challenges.get_mut(neighbor) else { return };
            if challenge.nonce != response.nonce {
                return;
            }
            let waker = match &mut challenge.role {
                ChallengeRole::Dialer { waker } => {
                    let Some(waker) = waker.take() else { return };
                    Some(waker)
                }
                ChallengeRole::Responder => None,
            };
            (challenge.nonce, challenge.expected, waker)
        };
        let peer = if expected == NodeAddress::ANY {
            NodeAddress::from_pubkey(&response.response.pubkey)
        } else {
            expected
        };
        let verification = iface.channel_binding(neighbor)
            .ok_or_else(|| NetworkError::ChallengeRejected("no channel binding on this connection".to_string()))
            .and_then(|binding| verify_challenge_response(&response.response, &nonce, &binding, &peer)
                .map_err(|error| NetworkError::ChallengeRejected(error.to_string())));
        if let Some(waker) = waker {
            // Publish proof without installing state owned by the dial future.
            let _ = waker.send(verification.map(|_| peer));
            return;
        }

        match verification.and_then(|_| self.commit_direct_link(iface, neighbor, peer, nonce, false)) {
            Ok(link) => {
                if iface.kind() == InterfaceKind::Tcp && self.should_demote_udp_for_tcp_hop(&peer) {
                    self.demote_udp_direct(&peer);
                }
                let _ = self.incoming_links_tx.try_send(link);
                if let Some(observed) = iface.remote_addr(neighbor) {
                    let hint = NetworkFrame::ObservedAddress(ObservedAddressFrame { observed });
                    let _ = iface.send_frame(neighbor, &hint.encode_to_wire()).await;
                }
            }
            Err(error) => {
                let mut challenges = self.outbound_challenges.lock();
                if challenges.get(neighbor).is_some_and(|challenge| challenge.nonce == nonce) {
                    challenges.remove(neighbor);
                    self.pending_data.lock().remove(neighbor);
                }
                iface.close_neighbor(neighbor);
                eprintln!("[omni-network] dialer failed our challenge: {error}");
            }
        }
    }

    /// Mark a neighbor verified and create its Link channels (reliable frame
    /// inbox + unreliable datagram inbox), draining any Data that arrived (and
    /// was buffered) before the handshake completed. Returns the receiver
    /// halves for the Link.
    fn register_verified_link(
        &self,
        neighbor: &NeighborId,
        peer: NodeAddress,
    ) -> VerifiedLinkChannels {
        // P2 PeerLink uncorking — was a latest-wins coalescing STUB that evicted any
        // other connection verified for the same identity. Now ADDITIVE: a
        // re-verified identity (reconnect / NAT remap / simultaneous dial / a second
        // relay vs direct) registers ANOTHER path; it no longer supersedes the
        // existing one. Every verified neighbour keeps mapping to `peer`, so each
        // connection stays both a live INBOUND source (its frames route to this
        // peer's canonical inbox below) and a SEND / failover path in the peer's
        // PathSet (Link::send_failover picks the best one per send). This removes the
        // stub's "frame lost on the old path during the switch" residual. A
        // connection that actually dies is pruned on the first failed send, and will
        // be pruned proactively by cleanup-on-close (next P2 increment). The reliable
        // inbox is still keyed by identity (overwritten below), so the latest
        // verified Link is the canonical receive handle — a single stable Link object
        // across reconnects is the remaining PeerLink step.
        // A freshly verified neighbour may be a new WAN UDP AutoNAT verifier (e.g. the relay's UDP
        // transport just came up) — wake the self-reachability loop so it confirms our WAN endpoint NOW
        // instead of on the next announce tick. Over-signalling is harmless: the loop re-checks
        // `verified_wan_peer()` and no-ops without a real direct-UDP-WAN verifier. Phase B.
        self.autonat_trigger.notify_one();
        // Start the liveness clock now — a freshly verified neighbour is alive.
        self.last_seen.lock().insert(neighbor.clone(), Instant::now());
        let (inbox_tx, inbox_rx) = mpsc::channel(64);
        // Keyed by the proven peer identity (for a direct link the neighbor maps 1:1 to this peer);
        // multi-hop inbound frames route here by `data.from`. REUSE an existing canonical inbox if
        // the peer already has a live one — a reconnect or the relay→direct upgrade must not orphan
        // the app's inbound pump (same hazard as register_routed_link_channels). Only the first link
        // wires the channel; the handshake-buffered frames + future inbound flush into whichever
        // sender is canonical, and a re-dial's returned rx detaches with its throwaway Link.
        Self::install_canonical_inbox(&self.link_inboxes, peer, inbox_tx);
        let canonical_inbox = self
            .link_inboxes
            .lock()
            .get(&peer)
            .cloned()
            .expect("canonical inbox was just installed");
        // Flush anything buffered during the handshake, keeping only frames
        // whose `from` matches the identity the neighbor just proved.
        if let Some(buffered) = self.pending_data.lock().remove(neighbor) {
            for (from, payload) in buffered {
                if from == peer {
                    let _ = canonical_inbox.try_send(payload);
                }
            }
        }

        // Datagram inbox (media). No pre-verification buffering — media is
        // loss-tolerant, so anything that arrived early was already dropped. Keyed by the proven
        // peer IDENTITY (like the reliable inbox above), so the dispatcher can deliver a media
        // datagram to it by the envelope's `from` — including a relayed one whose arrival neighbour
        // is the relay, not the source. Reused across re-dials for the same reason.
        let (datagram_tx, datagram_rx) = mpsc::channel(256);
        Self::install_canonical_inbox(&self.link_datagram_inboxes, peer, datagram_tx);

        self.verified_neighbors.lock().insert(neighbor.clone(), peer);
        VerifiedLinkChannels {
            inbox_rx,
            datagram_rx,
        }
    }

    /// Install `candidate` as the peer's canonical inbox sender, KEEPING the existing one while it
    /// is still live. Returns `true` when the existing entry was kept — i.e. the caller's paired
    /// receiver is detached and must not have a pump spawned on it.
    ///
    /// `or_insert` on its own was the bug, and it cost reception entirely. A sender whose RECEIVER
    /// has been dropped (the previous Link's pump exited) stayed in the map forever: every inbound
    /// frame for that peer was `try_send`-ed into a dead channel and discarded, and no re-dial could
    /// ever attach a working pump because `or_insert` never replaces. Live trace on a mobile path
    /// (2026-08-12): a re-dial logs `net/inbox … reused=true`, the pump spawned on its detached
    /// receiver logs `pump/exit` in the SAME millisecond, and nothing is delivered for minutes —
    /// while the shell still shows the contact online. See docs/bugs/mesh-link-flaps-on-mobile.md.
    ///
    /// `is_closed()` separates the two cases exactly: the receiver is gone iff the pump that owned
    /// it is gone. So a LIVE pump is still never orphaned (the hazard `or_insert` was protecting
    /// against — see `register_routed_link_channels`), and a DEAD one no longer black-holes the peer.
    fn install_canonical_inbox(
        map: &SyncMutex<HashMap<NodeAddress, mpsc::Sender<Vec<u8>>>>,
        peer: NodeAddress,
        candidate: mpsc::Sender<Vec<u8>>,
    ) -> bool {
        let mut guard = map.lock();
        match guard.get(&peer) {
            Some(existing) if !existing.is_closed() => true,
            _ => {
                guard.insert(peer, candidate);
                false
            }
        }
    }

    /// Create Link channels for a peer reached over a multi-hop path — used both for an outbound
    /// multi-hop `dial` and for an inbound on-demand incoming Link. Unlike `register_verified_link`
    /// this does NOT mark a verified neighbor (the peer isn't our neighbor; its identity is
    /// E2E-verified above mesh). Both planes are keyed by the peer identity: reliable frames route
    /// here by `data.from`, and (R2) media datagrams destined for us route here by the envelope's
    /// `from` too — so a relayed Link's `recv_datagram` works (the relay forwards the datagram, the
    /// destination delivers it here by identity).
    fn register_routed_link_channels(&self, peer: NodeAddress) -> VerifiedLinkChannels {
        let (inbox_tx, inbox_rx) = mpsc::channel(64);
        let (datagram_tx, datagram_rx) = mpsc::channel(256);
        // Keep the canonical inbox keyed by peer IDENTITY while a pump is still reading it: a
        // re-dial (e.g. the periodic relay→direct punch-upgrade in `upgrade_relay_links_via_punch`,
        // which DISCARDS the Link it produces) must NOT overwrite the inbox the app's inbound pump
        // is already reading — that silently black-holes every inbound frame for this peer after the
        // first maintenance tick (the live relay-chat decay: pairing works, then chat sent ~20 s
        // later never lands, docs/bugs/relay-pairing-approval-gap.md). When the previous pump is
        // GONE the entry is replaced instead of kept — see `install_canonical_inbox` for why
        // "keep unconditionally" black-holed the peer just as thoroughly, from the other side.
        let reused = Self::install_canonical_inbox(&self.link_inboxes, peer, inbox_tx);
        crate::tcp_trace::tcp_trace(
            "net/inbox",
            &format!("routed peer={peer:?} reused={reused}"),
        );
        Self::install_canonical_inbox(&self.link_datagram_inboxes, peer, datagram_tx);
        VerifiedLinkChannels {
            inbox_rx,
            datagram_rx,
        }
    }

    /// Record a transport path to `peer` and return the shared `PathSet` (created
    /// on first use). The peer's `Link` holds the same `Arc`, so a later, better
    /// path added here silently upgrades the Link's sends. P2 / PeerLink.
    fn register_path(
        &self,
        peer: NodeAddress,
        neighbor: NeighborId,
        iface: InterfaceHandle,
        quality: PathQuality,
        initiated_locally: bool,
    ) -> Arc<SyncMutex<PathSet>> {
        // «Без посредников»: a route through a third node is not ours to keep. The one place every
        // route enters, so a dial, an inbound frame and the transport climb all stop here. A route that
        // slips past this check while routes are being turned off is swept by the next
        // `set_allow_routes(false)` (the app repeats it every tick).
        if matches!(quality, PathQuality::Relay { .. }) && !self.allows_routes() {
            return self.peer_paths.lock().get(&peer).cloned()
                .unwrap_or_else(|| Arc::new(SyncMutex::new(PathSet::new())));
        }
        let set = {
            let mut map = self.peer_paths.lock();
            map.entry(peer)
                .or_insert_with(|| Arc::new(SyncMutex::new(PathSet::new())))
                .clone()
        };
        // Snapshot reachability BEFORE adding the path so we can detect the unreachable→relay
        // transition (a relay link just came up for a peer we couldn't reach) and fire the
        // event-driven punch-upgrade. Re-learns of an already-reachable peer don't re-signal — the
        // reconcile sweep handles ongoing retries. Direct paths never signal (already the goal).
        let was_reachable = { set.lock().best().is_some() };
        // Seed end-to-end last-seen when a RELAY path is first registered, so the relay-peer dead
        // clock starts at link time (a relay-reached peer that never answers a probe still ages out).
        // `or_insert` only — a routed PeerPong / Data refreshes it; re-registration (e.g. the transport
        // climber) must NOT reset it, else a dead peer would never be pruned. Direct peers are covered
        // by per-neighbour liveness, so they need no seed here.
        if matches!(quality, PathQuality::Relay { .. }) && peer != self.local_address {
            self.peer_last_seen.lock().entry(peer).or_insert_with(Instant::now);
        }
        // A direct UDP path that comes up clears an earlier TCP fail-back demotion: the demotion only
        // exists while UDP is not actually available to the peer.
        let clears_udp_demotion = matches!(quality, PathQuality::Direct)
            && iface.kind() == InterfaceKind::QuicOverUdp
            && peer != self.local_address;
        let mut paths = set.lock();
        if clears_udp_demotion {
            paths.udp_demotion = None;
            // Only a WAN endpoint: a local-class one is position-dependent (goes stale when either
            // side changes networks) and LAN peers are found again by announce, not by this hint.
            paths.last_verified_udp_endpoint =
                iface.remote_addr(&neighbor).filter(|address| !is_local_dial_address(address.ip()));
        }
        paths.add(PeerPath {
            neighbor,
            iface,
            quality,
            initiated_locally,
            server_name_epoch: self.server_name_epoch.load(std::sync::atomic::Ordering::Relaxed),
        });
        drop(paths);
        if !was_reachable && peer != self.local_address {
            let now_relay_only = {
                set.lock()
                    .best()
                    .map(|p| matches!(p.quality, PathQuality::Relay { .. }))
                    .unwrap_or(false)
            };
            if now_relay_only {
                let _ = self.relay_upgrade_tx.send(peer);
            }
        }
        set
    }

    /// These one-shot handshake frames can arrive after the proof but before the dialer
    /// commits the hop. Keep one of each on the same challenge and discard them on failure.
    fn verified_or_buffer<T>(
        &self,
        neighbor: &NeighborId,
        frame: T,
        buffer: impl FnOnce(&mut OutboundChallenge, T),
    ) -> Option<T> {
        let mut challenges = self.outbound_challenges.lock();
        if self.verified_neighbors.lock().contains_key(neighbor) {
            return Some(frame);
        }
        if let Some(challenge) = challenges.get_mut(neighbor) {
            buffer(challenge, frame);
        }
        None
    }

    /// Record a neighbour's report of the address it saw us connect from. Only
    /// verified neighbours count (a route candidate vouching for what it saw;
    /// aggregated across ≥2 by `infer_reflexive`). P1 / external review §4.1A.
    fn handle_observed_address(&self, frame: ObservedAddressFrame, neighbor: &NeighborId) {
        if !self.verified_neighbors.lock().contains_key(neighbor) {
            return;
        }
        self.reflexive_observations
            .lock()
            .insert(neighbor.clone(), frame.observed);
    }

    /// Deliver inbound Data to the matching Link inbox, relay it to a next-hop
    /// (multi-hop), or drop it.
    ///
    /// Delivery (`to == self`): accepted only if it arrived over a **verified
    /// neighbor link** (the relay is authenticated — no injection from
    /// strangers), then routed to the Link inbox for `data.from` (the END-peer
    /// identity), which on a multi-hop path differs from the arrival neighbor.
    /// Origin authenticity + confidentiality are the E2E layer's job (the mesh
    /// only attests the frame traversed authenticated hops). An unsolicited
    /// origin with no Link yet gets an on-demand incoming Link, bounded by
    /// `MAX_MULTIHOP_ORIGINS`. См. ADR mesh-multihop-identity-delivery.md.
    async fn handle_data(
        &self,
        data: DataFrame,
        neighbor: &NeighborId,
        arrival_iface: &InterfaceHandle,
    ) {
        // «Без посредников»: a frame for us that a third node forwarded is not taken — no route back is
        // kept either (`register_path`), so its sender waits for a direct link, as with no link at all.
        // Before the dedup, so the copy that comes later over a direct link is not taken for a repeat.
        // A neighbour still in its handshake is left to the buffering below.
        if data.to == self.local_address
            && !self.allows_routes()
            && self.verified_neighbors.lock().get(neighbor).is_some_and(|verified| *verified != data.from)
        {
            net_trace(&format!("DATA from={:?} routed, routes off -> DROP", data.from));
            return;
        }
        // Mesh-level dedup: drop replays and duplicate multi-hop fan-out — the
        // same logical frame arriving via two paths carries the same
        // (origin, msg_id). Bounded FIFO window; orthogonal to the verified-relay
        // gate below. См. external review §3.4.
        if !self.seen_frames.lock().note((data.from, data.msg_id)) {
            return;
        }
        let arrival_verified = self.verified_neighbors.lock().contains_key(neighbor);
        let disposition = decide_data_forward(
            &self.local_address,
            &data,
            neighbor,
            arrival_verified,
            &self.path_table,
            self.relay_enabled,
            Instant::now(),
        );
        // Env-gated forwarding trace (relay diagnosis): a logged line for `to=<peer>` proves the
        // frame REACHED this node over the wire — so a non-arriving relayed chat is a routing DROP
        // here, NOT an ISP wire drop (the frame rides the same verified link as the liveness /
        // pairing frames that keep flowing). `-> FORWARD` vs `-> DROP` shows the forwarding decision.
        {
            let what = match &disposition {
                DataDisposition::DeliverLocal => "deliver-local",
                DataDisposition::Forward { .. } => "FORWARD",
                DataDisposition::Drop => "DROP",
            };
            net_trace(&format!(
                "DATA to={:?} from={:?} via={neighbor:?} verified={arrival_verified} -> {what}",
                data.to, data.from
            ));
        }
        match disposition {
            DataDisposition::DeliverLocal => {
                if !arrival_verified {
                    // Neighbor handshake not yet complete. If one is in flight,
                    // buffer briefly so Data that raced ahead of the final
                    // handshake frame isn't lost; otherwise drop (unsolicited).
                    let challenges = self.outbound_challenges.lock();
                    if !self.verified_neighbors.lock().contains_key(neighbor) {
                        if challenges.contains_key(neighbor) {
                            let mut pending = self.pending_data.lock();
                            let queue = pending.entry(neighbor.clone()).or_default();
                            if queue.len() < MAX_PENDING_DATA_FRAMES {
                                queue.push((data.from, data.payload));
                            }
                        }
                        return;
                    }
                }

                // NB: deliberately do NOT refresh `peer_last_seen` from delivered Data. A relay
                // store-and-forwards a dead peer's BUFFERED frames and re-drains them for a while AFTER
                // it dies, so Data is NOT proof of CURRENT liveness — counting it re-seeds the dead peer
                // and defeats the relay-only-peer prune (live trace: a killed relay peer was re-seeded
                // 33× by drained Data — pruned at ~26 s then refreshed every ~3 s, forever). Relay-peer
                // liveness is driven ONLY by the SOLICITED routed `PeerPong` (a live peer answers our
                // `PeerPing`; the relay forwards both). См. docs/bugs/relay-presence-false-online-dead-peer.md.
                // Route by origin identity. Existing Link inbox → deliver — while the origin still
                // has a path. A pruned one (a relay-only peer silent for a dead window) keeps its inbox,
                // and its frames kept arriving there while it stayed «unreachable» for good: nothing
                // re-registered the path, so it was never probed again (stand 2026-10-15: the laptop's
                // Alice got the caller's frames and could not answer the call — «no live path»).
                // Such a frame goes on below and re-registers the path like a first one; a dead peer
                // whose relay drains old frames is probed and pruned again (`relay_peer_liveness_plan`).
                let has_path = self
                    .peer_paths
                    .lock()
                    .get(&data.from)
                    .is_some_and(|set| set.lock().best().is_some());
                let inbox = if has_path { self.link_inboxes.lock().get(&data.from).cloned() } else { None };
                if let Some(tx) = inbox {
                    // Best-effort: drop if the receiver is too slow.
                    let result = tx.try_send(data.payload);
                    // Diagnostic: a `full`/`closed` here means the canonical inbox has NO live
                    // consumer — frames reach the mesh but never the app (the exact failure the
                    // relay-less TCP listener workstream chased). Low-volume: chat/hello/receipt frames.
                    crate::tcp_trace::tcp_trace(
                        "net/deliver-local",
                        &format!(
                            "from={:?} result={}",
                            data.from,
                            match &result {
                                Ok(()) => "ok",
                                Err(mpsc::error::TrySendError::Full(_)) => "full",
                                Err(mpsc::error::TrySendError::Closed(_)) => "closed",
                            }
                        ),
                    );
                    return;
                }

                // No Link yet for this origin — it reached us over a multi-hop
                // path without us dialing it (an inbound multi-hop conversation).
                // Admit a bounded number of distinct unsolicited origins, capped
                // per-relay so one bad verified neighbor can't exhaust the pool.
                let Some(relay) = self.verified_neighbors.lock().get(neighbor).copied() else {
                    return;
                };
                let admit = admit_multihop_origin(
                    &mut self.multihop_origins.lock(),
                    data.from,
                    IntroducedBy { neighbor: neighbor.clone(), relay },
                    |origin| self.peer_paths.lock().get(origin).is_some_and(|set| set.lock().best().is_some()),
                    MAX_MULTIHOP_ORIGINS_PER_RELAY,
                    MAX_MULTIHOP_ORIGINS_TOTAL,
                );
                if !admit {
                    crate::tcp_trace::tcp_trace(
                        "net/multihop-origin-refused",
                        &format!("from={:?} relay={relay:?}", data.from),
                    );
                    return;
                }
                let stopped = self.registration_stopped.lock();
                if *stopped || self.carrier_refused(arrival_iface, neighbor)
                    || !self.verified_neighbors.lock().contains_key(neighbor)
                {
                    return;
                }
                // Create the incoming Link over the arrival neighbor (the reply
                // path back toward the origin) and deliver this first frame.
                let channels = self.register_routed_link_channels(data.from);
                if let Some(tx) = self.link_inboxes.lock().get(&data.from).cloned() {
                    let _ = tx.try_send(data.payload);
                }
                // «МЫ ЭТОГО НЕ НАБИРАЛИ» — НЕ ТО ЖЕ САМОЕ, ЧТО «ПРИШЛО ЧЕРЕЗ ПОСРЕДНИКА».
                //
                // Здесь стоял безусловный `Relay { hops: 1 }` с признанием прямо в комментарии:
                // «exact hop count unknown here». Единица была не измерением, а заглушкой. В сети
                // из двух узлов пир набирает НАС, его кадры приходят прямо по его входящему
                // соединению, своего пути у нас ещё нет — и связь получала ярлык «через релей,
                // 1 прыжок» при том, что релея в топологии нет вовсе.
                //
                // Живой прогон 2026-08-31: `link=online_via_relay relay_hops=1`, при этом
                // `rendezvous/dial outcome: Dialed { …, relay_bundle: None }`, один-единственный
                // удалённый адрес за весь звонок и ни одного третьего узла. Пользователь оспорил
                // ярлык раньше, чем это заметил я.
                //
                // Спрашиваем проверенную личность соседа, по которому кадр приехал: если она И
                // ЕСТЬ отправитель — посредника между нами нет, путь прямой. Это та же правка,
                // что и для `cost == 0` в `dial_multihop`, и та же ошибка вывода: путь, который
                // не набирали мы, объявлялся релейным.
                let arrival_is_the_origin = self
                    .verified_neighbors
                    .lock()
                    .get(neighbor)
                    .is_some_and(|verified| *verified == data.from);
                let quality = if arrival_is_the_origin {
                    PathQuality::Direct
                } else {
                    // Отправитель — не тот, с кем мы соединены: между нами действительно кто-то
                    // есть. Точное число прыжков отсюда не видно, единица — нижняя граница.
                    PathQuality::Relay { hops: 1 }
                };
                let paths = self.register_path(
                    data.from,
                    neighbor.clone(),
                    Arc::clone(arrival_iface),
                    quality,
                    false, // не наш дозвон в обоих случаях
                );
                let link = Link {
                    local: self.local_address,
                    destination: data.from,
                    paths,
                    inbox: AsyncMutex::new(channels.inbox_rx),
                    datagram_inbox: AsyncMutex::new(channels.datagram_rx),
                };
                let _ = self.incoming_links_tx.try_send(link);
            }
            // Phase β multi-hop: relay to the resolved next-hop interface/neighbor.
            DataDisposition::Forward {
                interface,
                neighbor: next_hop,
                frame,
            } => {
                let to = frame.to;
                let wire = NetworkFrame::Data(frame).encode_to_wire();
                // The pair is counted by who really sent it here, not by the frame's own `from`.
                let Some(arrival) = self.verified_neighbors.lock().get(neighbor).copied() else {
                    return;
                };
                if !self.carry_limit.admit(crate::Carried::Messages, arrival, to, wire.len()) {
                    net_trace(&format!("forward to {to:?} over the owner's limit -> DROP"));
                    return;
                }
                if let Some(iface) = self.interfaces.iter().find(|i| i.id() == interface) {
                    let send_result = iface.send_frame(&next_hop, &wire).await;
                    // The forwarding DECISION was logged FORWARD above, but the actual wire send can
                    // still fail when the next-hop connection is dead (peer churn: a re-dial opened a
                    // new connection and the old one — which a stale route still points at — closed,
                    // or the NAT pinhole lapsed). Best-effort delivery, BUT prune the dead next-hop so
                    // we don't keep forwarding into a black hole: clearing the stale route lets the
                    // liveness seed re-point to the peer's LIVE connection on its next inbound frame
                    // (its liveness Pong arrives within a tick). Without this the relay logged FORWARD
                    // yet the relayed chat/media silently never arrived. См. relay-pairing-approval-gap.md.
                    if let Err(error) = send_result {
                        net_trace(&format!(
                            "forward send_frame to {next_hop:?} FAILED: {error} — pruning dead next-hop"
                        ));
                        self.prune_path(&next_hop);
                    } else {
                        net_trace(&format!("forward send_frame to {next_hop:?} ok"));
                    }
                }
            }
            DataDisposition::Drop => {}
        }
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        for task in self.background_tasks.lock().drain(..) {
            task.abort();
        }
    }
}

/// Quality of a transport path to a peer (its hop topology). The path selector minimises
/// [`effective_path_rank`], which combines this with the path's transport (its `iface.kind()`): `Direct` always
/// beats relay; among relays a UDP transport beats the TCP-relay base (rung 1 > rung 0), then fewer
/// hops. transport is NOT stored here — the interface is the single source of truth. See the PeerLink
/// model in docs/decisions/mesh-peer-link-multipath.md + docs/decisions/connection-quality-ladder.md.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathQuality {
    /// A direct link to the peer (it is our verified neighbour).
    Direct,
    /// A relayed path: the peer is reached via a next-hop neighbour, `hops` away.
    Relay { hops: u8 },
}

/// Public, FFI-safe view of how a peer is currently reached — the crate's public
/// surface for the internal (private) `PathQuality`. `Direct` = a verified-neighbour
/// single hop; `Relay { hops }` = reached via a next-hop neighbour `hops` away. Lets the
/// shell render an honest per-contact link state (direct vs via-relay). See
/// docs/decisions/omni-network-model.md (honest connection-state surface).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkQuality {
    Direct,
    Relay { hops: u8 },
}

/// The transport axis, independent of topology: QUIC-over-UDP is always preferred; TCP is only worth
/// riding where UDP is throttled or cut (it pays TLS + TCP head-of-line blocking). A relay is a ROLE
/// a node volunteers for and implies nothing about a transport — every hop picks its transport from what
/// the network actually allows, on a peer hop and a relay hop alike.
fn transport_rank(kind: InterfaceKind) -> u8 {
    match kind {
        kind if kind.rides_tcp() => 1,
        // QuicOverUdp / Mdns / future kinds are UDP-class.
        _ => 0,
    }
}

/// Path rank for the connection-quality ladder (lower = better) — two INDEPENDENT axes compared
/// lexicographically: **topology** (Direct beats Relay) then **transport** (QUIC beats TCP) then hop
/// count. transport is the path's interface `kind()` (single source of truth; no transport state
/// duplicated into `PathQuality`).
///
/// The tuple is what lets transport apply to DIRECT paths too — the fix for R1a #3. It used to be a
/// flat `u16` with `Direct => 0`, which ignored the transport: two direct links to one peer (e.g. a
/// relay's A↔R over TCP :8443 and over UDP :443) tied, so our own traffic could ride TCP with UDP
/// healthy, against "QUIC on every hop unless it is blocked". A flat encoding could not fix it —
/// making Direct-TCP nonzero would collide it with Relay-UDP{hops:1}=1 — but a lexicographic tuple
/// keeps every order intact: topology 0 (Direct) sorts below topology 1 (Relay) whatever the transport,
/// so Direct-TCP still beats Relay-UDP, and within each topology QUIC beats TCP then fewer hops.
///
/// This composes with the simultaneous-open tie-break in `best_preferring`: transport is a higher key,
/// so two direct paths of DIFFERENT transports no longer tie (both ends pick the globally-preferred
/// QUIC one → same physical connection); two of the SAME transport still tie and fall to
/// `initiated_locally`, exactly as before. See docs/decisions/connection-quality-ladder.md.
/// [`path_rank_parts`] with the connection-quality-ladder FAIL-BACK applied: when `udp_demoted` is
/// active for the peer, a direct-UDP path is ranked BELOW direct-TCP (transport axis forced to 2, worse
/// than TCP's 1) so `best()` sends over the reliable TCP listener. Only direct-UDP is affected;
/// direct-TCP, relay, and every other transport keep their normal rank. `udp_demoted = false` →
/// identical to the plain ranking (no behaviour change on healthy links).
/// See docs/decisions/connection-quality-ladder.md.
fn effective_path_rank(path: &PeerPath, udp_demoted: bool) -> (u8, u8, u8) {
    // A TCP hop is its own interface kind now; `transport_rank` already ranks it below UDP.
    effective_path_rank_parts(path.quality, path.iface.kind(), udp_demoted)
}

/// Pure two-axis ranking with the UDP fail-back demotion — no `PeerPath`/`InterfaceHandle`, so it is
/// unit-testable without standing up interfaces. A demoted direct-UDP path gets transport axis 2 (below
/// TCP's 1); everything else is `path_rank_parts` unchanged.
fn effective_path_rank_parts(
    quality: PathQuality,
    transport: InterfaceKind,
    udp_demoted: bool,
) -> (u8, u8, u8) {
    let rank = path_rank_parts(quality, transport);
    if udp_demoted
        && matches!(quality, PathQuality::Direct)
        && transport == InterfaceKind::QuicOverUdp
    {
        (rank.0, 2, rank.2)
    } else {
        rank
    }
}

/// A path whose connection stopped answering sorts after every answering one, whatever its rank: a
/// direct path that swallows media is worse than any relay that delivers it. It stays in the set —
/// when every path is silent the best of them is still used, and the first packet back restores
/// its place. See `crate::path_liveness` and docs/decisions/silent-path-failover.md.
fn answering_first(a: &PeerPath, b: &PeerPath) -> std::cmp::Ordering {
    a.iface.path_silent(&a.neighbor).cmp(&b.iface.path_silent(&b.neighbor))
}

impl PathSet {
    /// See [`Network::peer_path_answering`].
    fn answering(&self, now: Instant) -> Option<bool> {
        if self.paths.is_empty() {
            return None;
        }
        Some(self.paths.iter().any(|path| path_answering(path, now)))
    }
}

/// One path, for [`Network::peer_path_answering`]: answering unless its interface says it is
/// silent and has heard nothing within `HEARD_RECENTLY`.
fn path_answering(path: &PeerPath, now: Instant) -> bool {
    if !path.iface.path_silent(&path.neighbor) {
        return true;
    }
    path.iface
        .path_last_heard(&path.neighbor)
        .is_some_and(|heard| now.saturating_duration_since(heard) < crate::path_liveness::HEARD_RECENTLY)
}

/// The ranking over the two axes alone — no `PeerPath`/`InterfaceHandle`, so the order is
/// unit-testable without standing up interfaces.
fn path_rank_parts(quality: PathQuality, transport: InterfaceKind) -> (u8, u8, u8) {
    let transport = transport_rank(transport);
    match quality {
        PathQuality::Direct => (0, transport, 0),
        PathQuality::Relay { hops } => (1, transport, hops),
    }
}

/// One way to reach a peer: send over `neighbor` on `iface`, with `quality`.
/// `initiated_locally` records whether WE dialed this connection (vs accepted the
/// peer's dial) — the deterministic tie-break for simultaneous-open (P2): among
/// equal-quality paths both endpoints converge on the connection dialed by the
/// peer with the smaller NodeAddress, so the redundant connection goes idle.
#[derive(Clone, Debug)]
struct PeerPath {
    neighbor: NeighborId,
    iface: InterfaceHandle,
    quality: PathQuality,
    initiated_locally: bool,
    /// The server-name epoch this path's outbound TLS hop was opened under (see
    /// [`Network::close_stale_server_name_paths`]). Ignored for inbound paths and non-TLS carriers.
    server_name_epoch: u64,
}

impl PeerPath {
    fn can_verify_tcp_listener(&self) -> bool {
        matches!(self.iface.kind(), InterfaceKind::QuicOverUdp | InterfaceKind::Tcp)
            && self.iface.remote_addr(&self.neighbor).is_some_and(is_tcp_verifier_address)
    }
}

/// The set of currently-known transport paths to a single peer. Shared (`Arc`)
/// between the owning `Network` (which adds/updates/removes paths) and the
/// peer's `Link` (which selects the best one to send over). This is the heart of
/// PeerLink multi-path: relay-first + silent upgrade-to-direct + failover.
#[derive(Debug)]
struct PathSet {
    paths: Vec<PeerPath>,
    upgrade_epoch: u64,
    last_verified_udp_endpoint: Option<SocketAddr>,
    /// Connection-quality ladder FAIL-BACK (R1a): when set-and-fresh, a direct-UDP path to this peer
    /// is ranked BELOW direct-TCP, so `best()` sends over the reliable TCP listener instead. Flagged when
    /// delivery over the UDP path fails (the app's phantom-drop signal): an asymmetric mobile link
    /// keeps UDP *inbound* alive (so per-neighbour `last_seen` never prunes it) while UDP *outbound* is
    /// dead — the ladder must fall back to TCP without waiting for a liveness prune that never comes.
    /// Time-boxed so a UDP path that recovers (network change) climbs back to preferred. `None` =
    /// normal (UDP preferred, "QUIC on every hop unless blocked"). See connection-quality-ladder.md.
    udp_demotion: Option<UdpDemotion>,
}

#[derive(Clone, Copy, Debug)]
struct UdpDemotion {
    until: Instant,
    /// A transport timeout defers new UDP upgrades while TCP is available.
    defer_upgrade: bool,
}

impl PathSet {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            upgrade_epoch: 0,
            last_verified_udp_endpoint: None,
            udp_demotion: None,
        }
    }

    /// Whether direct-UDP is currently demoted below direct-TCP for this peer (fail-back active).
    fn udp_demoted(&self, now: Instant) -> bool {
        self.udp_demotion.is_some_and(|demotion| now < demotion.until)
    }

    fn udp_upgrade_needed(&self) -> bool {
        self.has_direct_transport(InterfaceKind::Tcp)
            && !self.has_direct_transport(InterfaceKind::QuicOverUdp)
    }

    fn has_direct_transport(&self, transport: InterfaceKind) -> bool {
        self.paths.iter()
            .any(|path| path.quality == PathQuality::Direct && path.iface.kind() == transport)
    }

    /// Add a path, or refresh it if one over the same neighbour already exists.
    fn add(&mut self, path: PeerPath) {
        let needed = self.udp_upgrade_needed();
        if let Some(existing) = self.paths.iter_mut().find(|p| p.neighbor == path.neighbor) {
            *existing = path;
        } else {
            self.paths.push(path);
        }
        if needed != self.udp_upgrade_needed() {
            self.upgrade_epoch += 1;
        }
    }

    /// The best current path (lowest effective rank), if any. Applies the UDP fail-back demotion.
    fn best(&self) -> Option<PeerPath> {
        let udp_demoted = self.udp_demoted(Instant::now());
        self.paths
            .iter()
            .min_by_key(|p| effective_path_rank(p, udp_demoted))
            .cloned()
    }

    /// Best path with a deterministic simultaneous-open tie-break: lowest quality
    /// rank first, then — among equal-quality paths — the one whose initiation
    /// side matches `prefer_locally_initiated`. The caller sets that to
    /// `local_addr < peer_addr`, so both endpoints pick the SAME physical
    /// connection (the one dialed by the smaller-addressed peer) and the
    /// redundant simultaneous-open connection is left to idle out. P2.
    fn best_preferring(&self, prefer_locally_initiated: bool, skip: &[NeighborId]) -> Option<PeerPath> {
        let udp_demoted = self.udp_demoted(Instant::now());
        self.paths
            .iter()
            .filter(|path| !skip.contains(&path.neighbor))
            .min_by(|a, b| {
                answering_first(a, b)
                    .then_with(|| effective_path_rank(a, udp_demoted).cmp(&effective_path_rank(b, udp_demoted)))
                    .then_with(|| {
                        let a_match = a.initiated_locally == prefer_locally_initiated;
                        let b_match = b.initiated_locally == prefer_locally_initiated;
                        // A matching path sorts first (becomes the min/best).
                        b_match.cmp(&a_match)
                    })
            })
            .cloned()
    }

    /// Every path with what `best_preferring` sorts it by, for the `media/path` trace.
    fn describe(&self, now: Instant) -> String {
        let udp_demoted = self.udp_demoted(now);
        self.paths
            .iter()
            .map(|path| {
                format!(
                    "{:?}/{} silent={} rank={:?} local={}",
                    path.iface.kind(),
                    path.neighbor.0,
                    path.iface.path_silent(&path.neighbor),
                    effective_path_rank(path, udp_demoted),
                    path.initiated_locally,
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// All paths in the same order `best_preferring` would pick them, best first.
    ///
    /// For callers that want to TRY candidates without touching routing state — notably the bulk
    /// plane, where a path being unable to open a stream says nothing about its health for frames
    /// (it may simply have no bulk plane), so removing it would sabotage chat.
    /// The paths a bulk stream may open on: DIRECT ones only, best first. A relay path's neighbour
    /// is the relay — a stream opened there lands at the relay, not the destination: live
    /// 2026-10-16, a group member reaching the author through the PC's relay asked the PC instead,
    /// and every ask ended «closed before its note».
    fn bulk_candidates(&self, prefer_locally_initiated: bool) -> Vec<PeerPath> {
        self.ranked_preferring(prefer_locally_initiated)
            .into_iter()
            .filter(|path| path.quality == PathQuality::Direct)
            .collect()
    }

    /// The relayed paths, best first: their neighbour is the relay a service stream can be asked of
    /// (docs/decisions/bulk-services-through-relay.md).
    fn relay_candidates(&self, prefer_locally_initiated: bool) -> Vec<PeerPath> {
        self.ranked_preferring(prefer_locally_initiated)
            .into_iter()
            .filter(|path| matches!(path.quality, PathQuality::Relay { .. }))
            .collect()
    }

    fn ranked_preferring(&self, prefer_locally_initiated: bool) -> Vec<PeerPath> {
        let udp_demoted = self.udp_demoted(Instant::now());
        let mut ranked: Vec<PeerPath> = self.paths.clone();
        ranked.sort_by(|a, b| {
            answering_first(a, b)
                .then_with(|| effective_path_rank(a, udp_demoted).cmp(&effective_path_rank(b, udp_demoted)))
                .then_with(|| {
                    let a_match = a.initiated_locally == prefer_locally_initiated;
                    let b_match = b.initiated_locally == prefer_locally_initiated;
                    b_match.cmp(&a_match)
                })
        });
        ranked
    }

    /// Remove the path over `neighbor` — its connection died or a send failed.
    /// The failover primitive: drop the dead path so `best()` returns the next.
    /// Returns whether a path was actually removed.
    fn remove(&mut self, neighbor: &NeighborId) -> bool {
        let before = self.paths.len();
        let needed = self.udp_upgrade_needed();
        self.paths.retain(|p| &p.neighbor != neighbor);
        if needed != self.udp_upgrade_needed() {
            self.upgrade_epoch += 1;
        }
        self.paths.len() != before
    }
}

/// Whether we are directly dialable from outside (AutoNAT, P2). Feeds the
/// relay-vs-direct decision: `Reachable` ⇒ advertise + try direct; `Unreachable`
/// ⇒ rely on relay / hole-punch; `Unknown` ⇒ keep probing. Distinct from P1
/// reflexive (knowing the address) — this proves a fresh peer can use it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReachabilityState {
    #[default]
    Unknown,
    Reachable,
    Unreachable,
}

/// At least this many independent verifier failures before concluding we are not
/// directly reachable (one verifier failing could be that verifier's own fault).
const REACHABILITY_FAILURE_THRESHOLD: u32 = 2;

/// AutoNAT dial-back bookkeeping: which candidate addresses we asked verifiers to
/// reach us at, and the resulting verdict. One successful probe proves dialability
/// (`Reachable`); enough independent failures conclude `Unreachable`. Pure state —
/// the Network drives it from frame handlers + (future) request timeouts.
#[derive(Debug, Default)]
struct ReachabilityTracker {
    /// Outstanding dial-back requests: nonce → candidate we asked about.
    pending: HashMap<u64, SocketAddr>,
    /// Count of verifiers that could not reach us (timed-out requests).
    failures: u32,
    state: ReachabilityState,
    /// The candidate a verifier successfully dialed back, if confirmed.
    confirmed: Option<SocketAddr>,
}

impl ReachabilityTracker {
    /// Record a dial-back request we just sent for `candidate`.
    fn issue(&mut self, nonce: u64, candidate: SocketAddr) {
        self.pending.insert(nonce, candidate);
    }

    /// A `DialBackProbe` arrived. If it matches a pending request, we are proven
    /// directly reachable. Returns whether the nonce matched.
    fn on_probe(&mut self, nonce: u64) -> bool {
        if let Some(candidate) = self.pending.remove(&nonce) {
            self.state = ReachabilityState::Reachable;
            self.confirmed = Some(candidate);
            true
        } else {
            false
        }
    }

    /// A dial-back request timed out (no probe). Counts toward `Unreachable`,
    /// unless we are already proven reachable.
    fn on_timeout(&mut self, nonce: u64) {
        if self.pending.remove(&nonce).is_none() {
            return;
        }
        if self.state == ReachabilityState::Reachable {
            return;
        }
        self.failures += 1;
        if self.failures >= REACHABILITY_FAILURE_THRESHOLD {
            self.state = ReachabilityState::Unreachable;
        }
    }
}

/// True for a globally-routable ("enumerable") address — one a stranger could collect from the open gossip plane.
/// False for addresses that are useless to an enumerator: loopback, RFC1918 private, link-local,
/// CGNAT (100.64.0.0/10), unspecified, and the IPv6 equivalents (loopback / unspecified / unique-
/// local fc00::/7 / link-local fe80::/10). LAN/private addresses stay advertisable (same-LAN
/// multicast discovery); only routable WAN endpoints are withheld from the open gossip plane.
/// Two IPv4 addresses in one /24 — the home-LAN test for an announced private address.
fn same_slash24(a: std::net::Ipv4Addr, b: std::net::Ipv4Addr) -> bool {
    a.octets()[..3] == b.octets()[..3]
}

fn is_tcp_verifier_address(addr: SocketAddr) -> bool {
    let addr = unmap_ipv4_mapped(addr);
    addr.is_ipv4() && is_enumerable_wan(&addr)
}

fn is_enumerable_wan(addr: &SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let is_cgnat = o[0] == 100 && (o[1] & 0xC0) == 0x40; // 100.64.0.0/10
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || is_cgnat)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let is_unique_local = (s[0] & 0xfe00) == 0xfc00; // fc00::/7
            let is_link_local = (s[0] & 0xffc0) == 0xfe80; // fe80::/10
            !(v6.is_loopback() || v6.is_unspecified() || is_unique_local || is_link_local)
        }
    }
}

/// True for a LOCAL (LAN-only) dial address: RFC1918 private, loopback, IPv6 loopback or unique-local
/// (`fc00::/7`). The rendezvous beacon's local candidates are private; reflexive/forwarded endpoints
/// are WAN. Address class separates them, so `dial_udp_direct` needs no extra parameter to choose the
/// short per-candidate timeout. Public because it is the canonical local-class classifier other
/// crates (omni-app) use to keep position-dependent addresses out of persisted state.
pub fn is_local_dial_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00, // fc00::/7
    }
}

/// Сколько адресов пира держим в книге. `dial` гоняет их параллельно (`race_connect`), но каждый
/// следующий стартует через `DIAL_ATTEMPT_DELAY` и не больше `DIAL_CONCURRENCY` сразу — длина
/// списка всё ещё стоит времени до соединения, а не только памяти.
const MAX_PEER_ADVERTISED_ADDRESSES: usize = 8;

type DialCandidate = (InterfaceHandle, String, Option<Duration>);

/// The turn to dial one peer directly, and the addresses of those who wait for it.
#[derive(Default)]
struct DialTurn {
    running: AsyncMutex<()>,
    waiting: SyncMutex<Vec<SocketAddr>>,
    joined: tokio::sync::Notify,
}

impl DialTurn {
    fn join(&self, endpoints: &[SocketAddr]) {
        if endpoints.is_empty() {
            return;
        }
        self.waiting.lock().extend_from_slice(endpoints);
        self.joined.notify_one();
    }
}

/// What a race takes from the ones waiting for its turn: their UDP addresses, over `ifaces`.
struct Arrivals<'a> {
    turn: &'a DialTurn,
    ifaces: Vec<InterfaceHandle>,
}

impl Arrivals<'_> {
    /// Puts the addresses that came at the front of `candidates`, in their order: they are fresher than
    /// what the race began with. How many the race did not know.
    fn take_into(
        &self,
        candidates: &mut VecDeque<DialCandidate>,
        started: &[(usize, DialCandidate)],
    ) -> usize {
        let came = std::mem::take(&mut *self.turn.waiting.lock());
        let mut added = 0;
        for addr in came.into_iter().rev() {
            let endpoint = addr.to_string();
            if started
                .iter()
                .any(|(_, (_, running, _))| *running == endpoint)
            {
                continue;
            }
            let known = candidates.len();
            candidates.retain(|(_, queued, _)| *queued != endpoint);
            if candidates.len() == known {
                added += self.ifaces.len();
            }
            let deadline = is_local_dial_address(addr.ip()).then_some(LOCAL_DIAL_TIMEOUT);
            for iface in &self.ifaces {
                candidates.push_front((Arc::clone(iface), endpoint.clone(), deadline));
            }
        }
        added
    }
}

/// Happy Eyeballs (RFC 8305) over a dial's `candidates`: start the first connect, start the next
/// one every `DIAL_ATTEMPT_DELAY` (or at once when an attempt fails), and return the FIRST endpoint
/// that connects. The same race as libp2p's concurrent dial, iroh's probing of every path and
/// Syncthing's `dialParallel`.
///
/// All attempts are polled by this one task, so at most one completes per poll: the losers are
/// still mid-handshake when dropped, and dropping a quinn `Connecting` abandons it (implicit
/// close) — nothing is left adopted behind the winner. The losers go back to the FRONT of
/// `candidates` in their order, so if the winner then fails the identity challenge the caller races
/// them again. `None` once every candidate failed to connect.
///
/// Every endpoint that failed to connect is added to `failures` as `"<endpoint> <error>"`.
async fn race_connect(
    candidates: &mut VecDeque<(InterfaceHandle, String, Option<Duration>)>,
    failures: &mut Vec<String>,
    arrivals: Option<&Arrivals<'_>>,
) -> Option<(InterfaceHandle, NeighborId)> {
    async fn attempt(
        id: usize,
        iface: InterfaceHandle,
        endpoint: String,
        limit: Option<Duration>,
    ) -> (usize, io::Result<NeighborId>) {
        let connect = iface.connect_endpoint(&endpoint);
        let result = match limit {
            Some(limit) => timeout(limit, connect).await.unwrap_or_else(|_| {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "local candidate timed out",
                ))
            }),
            None => connect.await,
        };
        (id, result)
    }

    let race_started = Instant::now();
    let mut total = candidates.len();
    let mut in_flight = FuturesUnordered::new();
    // The candidates behind `in_flight`, in start order — the futures own their copies.
    let mut started: Vec<(usize, (InterfaceHandle, String, Option<Duration>))> = Vec::new();
    let mut next_id = 0usize;
    let mut start_next = |in_flight: &mut FuturesUnordered<_>,
                          started: &mut Vec<(usize, (InterfaceHandle, String, Option<Duration>))>,
                          candidates: &mut VecDeque<(InterfaceHandle, String, Option<Duration>)>| {
        if let Some((iface, endpoint, limit)) = candidates.pop_front() {
            in_flight.push(attempt(next_id, Arc::clone(&iface), endpoint.clone(), limit));
            started.push((next_id, (iface, endpoint, limit)));
            next_id += 1;
        }
    };

    loop {
        total += arrivals.map_or(0, |arrivals| arrivals.take_into(candidates, &started));
        if in_flight.is_empty() {
            if candidates.is_empty() {
                return None;
            }
            start_next(&mut in_flight, &mut started, candidates);
        }
        tokio::select! {
            // A finished attempt is looked at before the timer: an endpoint that connects at once
            // (an already-live connection, the net-sim) wins before anything else is started, which
            // keeps the old in-order behaviour wherever connecting is instant.
            biased;
            Some((id, result)) = in_flight.next() => {
                let index = started
                    .iter()
                    .position(|(started_id, _)| *started_id == id)
                    .expect("every attempt in flight was recorded when started");
                let (_, (iface, endpoint, _)) = started.remove(index);
                match result {
                    Ok(neighbor) => {
                        // Which endpoint won and how many had been started by then: the live
                        // evidence that a dead one ahead no longer holds the dial.
                        crate::tcp_trace::tcp_trace(
                            "dial/race",
                            &format!(
                                "won={endpoint} started={} of {total} abandoned={} elapsed_ms={}",
                                total - candidates.len(),
                                started.len(),
                                race_started.elapsed().as_millis()
                            ),
                        );
                        for (_, candidate) in started.drain(..).rev() {
                            candidates.push_front(candidate);
                        }
                        return Some((iface, neighbor));
                    }
                    // This interface can't reach this endpoint (connectionless, or the connect
                    // failed) — don't wait out the delay for the next one.
                    Err(error) => {
                        failures.push(format!("{endpoint} {error}"));
                        if in_flight.len() < DIAL_CONCURRENCY {
                            start_next(&mut in_flight, &mut started, candidates);
                        }
                    }
                }
            }
            // Addresses newer than the ones being tried: the first of them starts now, whatever is in flight.
            _ = async { arrivals.expect("guarded").turn.joined.notified().await }, if arrivals.is_some() => {
                let added = arrivals.map_or(0, |arrivals| arrivals.take_into(candidates, &started));
                total += added;
                if added > 0 {
                    start_next(&mut in_flight, &mut started, candidates);
                }
            }
            _ = tokio::time::sleep(DIAL_ATTEMPT_DELAY),
                if !candidates.is_empty() && in_flight.len() < DIAL_CONCURRENCY =>
            {
                start_next(&mut in_flight, &mut started, candidates);
            }
            else => return None,
        }
    }
}

/// Влить адреса из СВЕЖЕГО маячка рандеву в книгу пира: новые — в начало, список — ограничен.
///
/// Раньше здесь был `push` без вытеснения, и это стоило минут до соединения. У пира за NAT порт
/// меняется при каждом перезапуске: книга копила КАЖДОЕ отображение, которое он когда-либо
/// объявлял, а `dial` честно перебирал их по очереди, ожидая таймаут на каждом мёртвом, прежде чем
/// дойти до живого — который лежал в конце, потому что был добавлен последним. Живой замер
/// 2026-08-29: одна попытка дозвона горела 130 с, а восстановление пары после перезапуска гуляло
/// от 25 с до одиннадцати минут — тем хуже, чем больше перезапусков накопилось за сессию.
///
/// С 2026-10-03 `dial` перекрывает попытки (`race_connect`, RFC 8305): мёртвый адрес стоит
/// `DIAL_ATTEMPT_DELAY`, а не таймаута рукопожатия. Порядок и лимит от этого не стали лишними:
/// порядок решает, кто стартует первым и выигрывает среди живых, лимит — сколько попыток вообще.
///
/// Свежий маячок авторитетен о том, где пир СЕЙЧАС: его адреса идут первыми. Прежние не
/// выбрасываются совсем (LAN-адрес из объявления остаётся полезным), но уходят вниз и вытесняются
/// по лимиту. Путь объявлений так себя и вёл всегда — `handle_announce` заменяет список целиком.
fn merge_rendezvous_endpoints(known: &mut Vec<SocketAddr>, fresh: Vec<SocketAddr>) {
    for addr in fresh.into_iter().rev() {
        known.retain(|existing| existing != &addr);
        known.insert(0, addr);
    }
    known.truncate(MAX_PEER_ADVERTISED_ADDRESSES);
}

/// Pick the addresses to advertise in an open (signed, hop-forwarded) announce. Explicit LAN /
/// configured addresses are kept; the reflexive (NAT-mapped) address is added only when AutoNAT has
/// confirmed it is directly dialable. **Address privacy:** routable WAN endpoints are
/// then STRIPPED — a relay's or peer's globally-blockable IP must NOT ride the open gossip plane
/// (a hostile mesh member would harvest it via forwarded announces / FoF). WAN reachability is
/// distributed only on the pinned registry + invite bundle + sealed per-pair rendezvous beacon, not
/// here; relay/multicast still reach us regardless (see `is_enumerable_wan`,
/// the relay-address privacy rule). The CI invariant
/// `announce_never_gossips_a_wan_endpoint` enforces it. Pure → unit-testable. P2 / review §4.1F.
fn select_advertised_addresses(
    mut explicit: Vec<SocketAddr>,
    reflexive: Option<SocketAddr>,
    directly_reachable: bool,
) -> Vec<SocketAddr> {
    if directly_reachable {
        if let Some(reflexive) = reflexive {
            if !explicit.contains(&reflexive) {
                explicit.push(reflexive);
            }
        }
    }
    // Address privacy: never let a routable WAN endpoint onto the open gossip plane.
    explicit.retain(|addr| !is_enumerable_wan(addr));
    explicit
}

#[derive(Debug)]
pub struct Link {
    local: NodeAddress,
    destination: NodeAddress,
    /// Candidate transport paths to `destination` (direct / relay), shared with
    /// the owning `Network`. `send` picks the best current one, so adding a
    /// better path (e.g. direct after relay) silently upgrades and removing the
    /// live one fails over. PeerLink model (mesh-peer-link-multipath.md).
    paths: Arc<SyncMutex<PathSet>>,
    /// Reliable, ordered frame plane (chat / control / file transfer).
    inbox: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
    /// Unreliable datagram plane (realtime media — opus / RTP).
    datagram_inbox: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
}

impl Link {
    pub fn local(&self) -> NodeAddress {
        self.local
    }

    pub fn destination(&self) -> NodeAddress {
        self.destination
    }

    /// Send byte payload to destination. Frame wrapped как Data variant and
    /// transmitted over the best current path, failing over to the next-best.
    pub async fn send(&self, payload: &[u8]) -> io::Result<()> {
        let frame = NetworkFrame::Data(DataFrame::origin(
            self.local,
            self.destination,
            payload.to_vec(),
        ))
        .encode_to_wire();
        crate::protocol::check_wire_frame_size(&frame)?;
        self.send_failover(&frame, false).await
    }

    /// Send `bytes` over the best current path, failing over to the next-best
    /// (and dropping the dead path) when a send errors. `datagram` selects the
    /// unreliable plane. Errors only when no path succeeds — the silent-failover
    /// half of relay-first (PeerLink, mesh-peer-link-multipath.md). Because
    /// Datagram size and capability errors skip the path for this send, leaving it
    /// available for smaller datagrams or the tunnel's reliable frame fallback.
    async fn send_failover(&self, bytes: &[u8], datagram: bool) -> io::Result<()> {
        // Simultaneous-open tie-break: prefer the connection dialed by the smaller-
        // addressed peer, so both endpoints converge on one (P2). Cheap byte compare.
        let prefer_locally_initiated = self.local.as_bytes() < self.destination.as_bytes();
        let mut last_err: Option<io::Error> = None;
        let mut skipped = Vec::new();
        loop {
            let path = match self.paths.lock().best_preferring(prefer_locally_initiated, &skipped) {
                Some(path) => path,
                None => {
                    return Err(last_err.unwrap_or_else(|| {
                        io::Error::new(io::ErrorKind::NotConnected, "no path to destination")
                    }));
                }
            };
            let result = if datagram {
                let label = format!("{:?}/{}", path.iface.kind(), path.neighbor.0);
                if let Some(switch) = crate::media_order::note_datagram_path(self.destination.as_bytes(), &label) {
                    // Which of the peer's paths media goes on, and why that one: each path's
                    // standing in the order `best_preferring` sorts by.
                    let paths = self.paths.lock().describe(Instant::now());
                    crate::tcp_trace::tcp_trace(
                        "media/path",
                        &format!(
                            "dest={} from={} to={label} untraced_switches={} prefer_local={prefer_locally_initiated} skipped={} paths=[{paths}]",
                            self.destination,
                            if switch.from.is_empty() { "-" } else { switch.from.as_str() },
                            switch.untraced,
                            skipped.len(),
                        ),
                    );
                }
                path.iface.send_datagram(&path.neighbor, bytes).await
            } else {
                path.iface.send_frame(&path.neighbor, bytes).await
            };
            match result {
                Ok(()) => return Ok(()),
                Err(err) => {
                    // A frame or datagram this path cannot take (too large, no datagram plane) says
                    // nothing about the path: skip it for this send, keep it for the next.
                    if matches!(err.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported) {
                        skipped.push(path.neighbor);
                    } else {
                        self.paths.lock().remove(&path.neighbor);
                    }
                    last_err = Some(err);
                }
            }
        }
    }

    /// Receive next byte payload from destination. Block'ает пока frame
    /// не придёт.
    pub async fn recv(&self) -> io::Result<Vec<u8>> {
        let mut inbox = self.inbox.lock().await;
        inbox
            .recv()
            .await
            .ok_or_else(|| io::Error::other("link inbox closed"))
    }

    /// Send an unreliable datagram (realtime media). No retransmit / ordering;
    /// dropped under loss. Rides the QUIC DATAGRAM extension over the verified
    /// connection — the transport for opus/RTP.
    pub async fn send_datagram(&self, payload: &[u8]) -> io::Result<()> {
        // Wrap media in the routing envelope so a relay can forward it toward `destination` and the
        // destination delivers it by source identity (R2). On a direct path the destination IS the
        // neighbour and consumes it immediately (`to == self`); the hop limit only bounds relay.
        let wire = MediaDatagram {
            from: self.local,
            to: self.destination,
            hop_limit: MEDIA_DATAGRAM_DEFAULT_HOP_LIMIT,
            payload: payload.to_vec(),
        }
        .encode();
        self.send_failover(&wire, true).await
    }

    /// Send one small datagram on the two best paths that take it (on one, if the peer has one).
    /// For input that must not wait out one path's hole: a connection that goes silent or drops a
    /// burst under the first copy does not stop the second (live 2026-12-19: one of a peer's two
    /// connections lost a burst every ~20 s and the remote pointer froze). The receiver drops the
    /// later copy (screen-control batches carry a counter). Not for media: two copies of a stream
    /// double its rate. A failed send removes no path here: `send_failover` judges paths for the
    /// call's own traffic.
    pub async fn send_datagram_on_two_paths(&self, payload: &[u8]) -> io::Result<()> {
        let wire = MediaDatagram {
            from: self.local,
            to: self.destination,
            hop_limit: MEDIA_DATAGRAM_DEFAULT_HOP_LIMIT,
            payload: payload.to_vec(),
        }
        .encode();
        let prefer_locally_initiated = self.local.as_bytes() < self.destination.as_bytes();
        let ranked = self.paths.lock().ranked_preferring(prefer_locally_initiated);
        let mut sent = 0;
        let mut last_err = None;
        for path in ranked {
            match path.iface.send_datagram(&path.neighbor, &wire).await {
                Ok(()) => {
                    sent += 1;
                    if sent == 2 {
                        break;
                    }
                }
                Err(err) => last_err = Some(err),
            }
        }
        if sent > 0 {
            return Ok(());
        }
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no path to destination")))
    }

    /// Receive the next inbound datagram from destination. Blocks until one
    /// arrives.
    pub async fn recv_datagram(&self) -> io::Result<Vec<u8>> {
        let mut inbox = self.datagram_inbox.lock().await;
        inbox
            .recv()
            .await
            .ok_or_else(|| io::Error::other("link datagram inbox closed"))
    }

    /// Open a [`BulkStream`] to the destination for a bulk payload (attachment transfer).
    ///
    /// Unlike `send`/`send_datagram` this is a DIRECT-path facility: the stream lives on the
    /// neighbour's own connection, so it is offered only while a direct bulk-capable path exists
    /// (no store-and-forward through a relay hop). Path selection matches `send_failover`, and a
    /// path that cannot open a stream is dropped and the next-best tried — the same silent-failover
    /// behaviour. Callers treat `Err` as "no bulk lane right now" and fall back.
    pub async fn open_bulk_stream(&self) -> io::Result<BulkStream> {
        let prefer_locally_initiated = self.local.as_bytes() < self.destination.as_bytes();
        // Snapshot the candidates instead of consuming the live PathSet: a path that cannot open a
        // bulk stream is NOT thereby a dead path (it may just have no bulk plane), and pruning it
        // here would take chat's route down with it.
        let candidates = self.paths.lock().bulk_candidates(prefer_locally_initiated);
        let mut last_err: Option<io::Error> = None;
        for path in candidates {
            if !path.iface.supports_bulk_streams() {
                continue;
            }
            match path.iface.open_bulk_stream(&path.neighbor).await {
                Ok(stream) => return Ok(stream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "no bulk path to destination")
        }))
    }

    /// Open a [`BulkStream`] to the RELAY of a relayed path to the destination — the first hop of a
    /// service stream through a relay; the caller writes the relay request on it
    /// (docs/decisions/bulk-services-through-relay.md). Tried in path order; `Err` when no relayed
    /// path offers one.
    pub async fn open_relay_bulk_stream(&self) -> io::Result<BulkStream> {
        let prefer_locally_initiated = self.local.as_bytes() < self.destination.as_bytes();
        let candidates = self.paths.lock().relay_candidates(prefer_locally_initiated);
        let mut last_err: Option<io::Error> = None;
        for path in candidates {
            if !path.iface.supports_bulk_streams() {
                continue;
            }
            match path.iface.open_bulk_stream(&path.neighbor).await {
                Ok(stream) => return Ok(stream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no relayed path to destination")))
    }
}

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("cannot dial own address (would loop)")]
    DialSelf,
    /// Neither an address nor a route is known for the destination: nothing was tried.
    #[error("no address or route known for destination {0:?}")]
    NoPathToDestination(NodeAddress),
    /// Addresses were known and dialed, and none connected — on a real network nearly always
    /// «connect: timed out»: not one packet of the handshake came back. `attempts` lists every
    /// endpoint with its error. See docs/bugs/contact-request-said-sent-without-a-link.md.
    #[error("no answer from {destination:?} at any known address: {attempts}")]
    NoAnswer { destination: NodeAddress, attempts: String },
    #[error("interface {0} no longer in network's interface list")]
    InterfaceMissing(String),
    #[error("failed to send identity challenge: {0}")]
    ChallengeSend(String),
    #[error("identity challenge timed out")]
    ChallengeTimeout,
    #[error("identity challenge failed before a response arrived")]
    ChallengeFailed,
    #[error("peer failed identity verification: {0}")]
    ChallengeRejected(String),
}

#[derive(Debug, Error)]
pub enum AnnounceHandlerError {
    #[error("announce verify failed: {0}")]
    Verify(#[from] crate::announce::AnnounceError),
}

fn current_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::durable::direct_feed_id;
    use crate::protocol::DATA_DEFAULT_HOP_LIMIT;

    // --- Phase β: pure multi-hop Data forwarding decision ---
    fn node() -> NodeAddress {
        NodeAddress::from_pubkey(&fresh_signing().verifying_key())
    }

    #[test]
    fn forward_decision_delivers_when_addressed_to_self() {
        let me = node();
        let data = DataFrame::origin(node(), me, b"hi".to_vec());
        let d = decide_data_forward(
            &me, &data, &NeighborId("n".into()), true, &PathTable::new(), true, Instant::now(),
        );
        assert_eq!(d, DataDisposition::DeliverLocal);
    }

    #[test]
    fn forward_decision_drops_when_relay_disabled() {
        let (me, dest) = (node(), node());
        let pt = PathTable::new();
        pt.update(dest, InterfaceId("if".into()), NeighborId("nh".into()), 1, Duration::from_secs(300), Instant::now());
        let data = DataFrame::origin(node(), dest, b"x".to_vec());
        let d = decide_data_forward(&me, &data, &NeighborId("src".into()), true, &pt, false, Instant::now());
        assert_eq!(d, DataDisposition::Drop);
    }

    #[test]
    fn forward_decision_drops_when_hop_budget_spent() {
        let (me, dest) = (node(), node());
        let pt = PathTable::new();
        pt.update(dest, InterfaceId("if".into()), NeighborId("nh".into()), 1, Duration::from_secs(300), Instant::now());
        let mut data = DataFrame::origin(node(), dest, b"x".to_vec());
        data.hop_limit = 0;
        let d = decide_data_forward(&me, &data, &NeighborId("src".into()), true, &pt, true, Instant::now());
        assert_eq!(d, DataDisposition::Drop);
    }

    #[test]
    fn forward_decision_drops_when_no_path() {
        let (me, dest) = (node(), node());
        let data = DataFrame::origin(node(), dest, b"x".to_vec());
        let d = decide_data_forward(&me, &data, &NeighborId("src".into()), true, &PathTable::new(), true, Instant::now());
        assert_eq!(d, DataDisposition::Drop);
    }

    #[test]
    fn forward_decision_drops_when_source_neighbor_unverified() {
        // Anti-open-relay: a frame to relay arriving from a neighbor that has NOT
        // passed the mutual challenge is dropped, never forwarded — otherwise
        // anyone who completed the AcceptAny QUIC handshake could relay arbitrary
        // traffic to third parties through us. Same inputs as the successful-
        // forward case, only the source neighbor is unverified.
        let (me, dest) = (node(), node());
        let now = Instant::now();
        let pt = PathTable::new();
        pt.update(dest, InterfaceId("eth".into()), NeighborId("nh".into()), 1, Duration::from_secs(300), now);
        let data = DataFrame::origin(node(), dest, b"x".to_vec());
        let d = decide_data_forward(&me, &data, &NeighborId("src".into()), false, &pt, true, now);
        assert_eq!(d, DataDisposition::Drop);
    }

    #[test]
    fn forward_decision_forwards_with_decremented_hop_limit() {
        let (me, dest) = (node(), node());
        let now = Instant::now();
        let pt = PathTable::new();
        pt.update(dest, InterfaceId("eth".into()), NeighborId("nh".into()), 1, Duration::from_secs(300), now);
        let data = DataFrame::origin(node(), dest, b"payload".to_vec());
        match decide_data_forward(&me, &data, &NeighborId("src".into()), true, &pt, true, now) {
            DataDisposition::Forward { interface, neighbor, frame } => {
                assert_eq!(interface, InterfaceId("eth".into()));
                assert_eq!(neighbor, NeighborId("nh".into()));
                assert_eq!(frame.hop_limit, DATA_DEFAULT_HOP_LIMIT - 1);
                assert_eq!(frame.to, dest);
                assert_eq!(frame.payload, b"payload".to_vec());
            }
            other => panic!("expected Forward, got {other:?}"),
        }
    }

    #[test]
    fn forward_decision_drops_when_next_hop_is_source_neighbor() {
        // Loop guard: не возвращаем кадр тому соседу, от кого он пришёл.
        let (me, dest) = (node(), node());
        let now = Instant::now();
        let pt = PathTable::new();
        pt.update(dest, InterfaceId("eth".into()), NeighborId("src".into()), 1, Duration::from_secs(300), now);
        let data = DataFrame::origin(node(), dest, b"x".to_vec());
        let d = decide_data_forward(&me, &data, &NeighborId("src".into()), true, &pt, true, now);
        assert_eq!(d, DataDisposition::Drop);
    }

    // --- on-demand multi-hop origin admission (per-relay + global cap) ---
    /// V-02, second part: a datagram for us names as its source its own neighbour, or a node that
    /// neighbour carries for us — never anyone else (the carry check is not asked for the neighbour).
    #[test]
    fn a_media_datagram_names_its_neighbour_or_someone_it_carries() {
        let (neighbour, other) = (NodeAddress::from_bytes([1; 20]), NodeAddress::from_bytes([2; 20]));
        assert!(media_source_admissible(neighbour, neighbour, || panic!("not asked for the neighbour itself")));
        assert!(media_source_admissible(other, neighbour, || true), "relayed for a node it carries");
        assert!(!media_source_admissible(other, neighbour, || false), "posing as another source");
    }

    fn by(relay: u8, connection: &str) -> IntroducedBy {
        IntroducedBy { neighbor: NeighborId(connection.into()), relay: NodeAddress::from_bytes([relay; 20]) }
    }

    #[test]
    fn admit_origin_caps_a_relay_over_all_its_connections() {
        let mut origins = HashMap::new();
        for connection in 0..8 {
            assert!(admit_multihop_origin(&mut origins, node(), by(1, &connection.to_string()), |_| true, 8, 256));
        }
        // The 9th is refused on a new connection too; another relay has places of its own.
        assert!(!admit_multihop_origin(&mut origins, node(), by(1, "new"), |_| true, 8, 256));
        assert_eq!(origins.len(), 8);
        assert!(admit_multihop_origin(&mut origins, node(), by(2, "other"), |_| true, 8, 256));
    }

    #[test]
    fn admit_origin_global_cap_rejects_even_with_relay_budget() {
        let mut origins = HashMap::new();
        for relay in 0..3 {
            assert!(admit_multihop_origin(&mut origins, node(), by(relay, "c"), |_| true, 100, 3));
        }
        assert!(!admit_multihop_origin(&mut origins, node(), by(9, "c"), |_| true, 100, 3));
    }

    #[test]
    fn an_origin_without_a_path_gives_its_place_back() {
        let mut origins = HashMap::new();
        let (gone, live, new) = (node(), node(), node());
        assert!(admit_multihop_origin(&mut origins, gone, by(1, "c"), |_| true, 2, 2));
        assert!(admit_multihop_origin(&mut origins, live, by(1, "c"), |_| true, 2, 2));
        assert!(!admit_multihop_origin(&mut origins, new, by(1, "c"), |_| true, 2, 2));
        assert!(admit_multihop_origin(&mut origins, new, by(1, "c"), |origin| *origin != gone, 2, 2));
        assert!(!origins.contains_key(&gone) && origins.contains_key(&live));
    }

    #[test]
    fn admit_origin_known_origin_moves_to_its_relay_of_now() {
        let mut origins = HashMap::new();
        let origin = node();
        assert!(admit_multihop_origin(&mut origins, origin, by(1, "old"), |_| true, 1, 1));
        assert!(admit_multihop_origin(&mut origins, origin, by(1, "new"), |_| true, 1, 1));
        assert_eq!(origins.get(&origin), Some(&by(1, "new")));
        assert_eq!(origins.len(), 1);
    }

    // --- durable delivery: store-and-forward + deliver-if-ours (P4) ---
    /// V-05: a durable frame enters the store only over a verified neighbour, signed by the node it
    /// names, unaltered, and in a feed of that node.
    #[test]
    fn inbound_durable_needs_verified_neighbour_signature_and_own_feed() {
        let net = Network::new(fresh_signing(), vec![]);
        let neighbor = NeighborId("n1".into());
        let neighbor_key = fresh_signing();
        let neighbor_node = NodeAddress::from_pubkey(&neighbor_key.verifying_key());
        let sender_key = fresh_signing();
        let sender = NodeAddress::from_pubkey(&sender_key.verifying_key());
        let to = node();
        let signed = |key: &SigningKey, from: NodeAddress, feed_id: FeedId| {
            let mut frame = DurableDataFrame {
                to,
                from,
                feed_id,
                seq: 1,
                msg_id: 1,
                ttl_secs: 3600,
                sent_at_unix_secs: unix_now_secs(),
                ciphertext: vec![1, 2, 3],
                signature: vec![],
            };
            frame.sign(key);
            frame
        };
        let honest = signed(&sender_key, sender, direct_feed_id(&sender, &to));

        assert!(!net.admit_inbound_durable(&honest, &neighbor), "unverified neighbour");
        net.verified_neighbors.lock().insert(neighbor.clone(), neighbor_node);
        assert!(net.admit_inbound_durable(&honest, &neighbor), "carried by a verified neighbour");

        let unsigned = DurableDataFrame { signature: vec![], ..honest.clone() };
        assert!(!net.admit_inbound_durable(&unsigned, &neighbor), "unsigned");
        let altered = DurableDataFrame { ciphertext: vec![9], ..honest.clone() };
        assert!(!net.admit_inbound_durable(&altered, &neighbor), "altered on the way");
        // The neighbour signs a frame of its own into the sender's feed: valid signature, wrong feed.
        let squat = signed(&neighbor_key, neighbor_node, direct_feed_id(&sender, &to));
        assert!(!net.admit_inbound_durable(&squat, &neighbor), "someone else's feed");
        // ...or claims to be the sender outright.
        let forged = signed(&neighbor_key, sender, direct_feed_id(&sender, &to));
        assert!(!net.admit_inbound_durable(&forged, &neighbor), "forged origin");
    }

    /// V-05: a durable frame lives from its send time, at most `MAX_DURABLE_TTL_SECS`, whatever TTL
    /// it carries and however late a holder gets it; one dated in the future is not held.
    #[test]
    fn durable_lifetime_counts_from_send_and_is_capped() {
        let mk = |ttl_secs: u32, sent_at_unix_secs: u64| DurableDataFrame {
            to: node(),
            from: node(),
            feed_id: [1u8; 16],
            seq: 1,
            msg_id: 1,
            ttl_secs,
            sent_at_unix_secs,
            ciphertext: vec![],
            signature: vec![],
        };
        let now = 10_000_000;
        assert_eq!(durable_lifetime(&mk(3600, now), now), Duration::from_secs(3600));
        assert_eq!(durable_lifetime(&mk(3600, now - 600), now), Duration::from_secs(3000), "aged on the way");
        assert_eq!(durable_lifetime(&mk(3600, now - 3600), now), Duration::ZERO, "expired before it got here");
        assert_eq!(
            durable_lifetime(&mk(u32::MAX, now), now),
            Duration::from_secs(MAX_DURABLE_TTL_SECS),
            "capped"
        );
        assert_eq!(
            durable_lifetime(&mk(3600, now + DURABLE_CLOCK_SKEW_SECS + 1), now),
            Duration::ZERO,
            "dated in the future"
        );
        assert_eq!(
            durable_lifetime(&mk(3600, now + 60), now),
            Duration::from_secs(3660),
            "a sender clock slightly ahead is tolerated"
        );

        let mut store = DurableStore::new();
        assert!(!store.insert(mk(3600, now - 3600), Instant::now(), now, 100, 100, true), "not held");
    }

    #[test]
    fn durable_data_delivered_if_ours_stored_if_relayed() {
        let net = Network::new(fresh_signing(), vec![]);
        let me = net.local_address();
        let other = node();
        let mk = |to: NodeAddress, seq: u64| DurableDataFrame {
            to,
            from: node(),
            feed_id: [7u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1, 2, 3],
            signature: vec![],
        };

        // Addressed to us → delivered to the durable inbox.
        net.handle_durable_data(mk(me, 1));
        let got = net
            .try_recv_durable()
            .expect("a durable frame addressed to us is delivered");
        assert_eq!((got.seq, got.to), (1, me));
        assert!(net.try_recv_durable().is_none());

        // Dedup by (feed, seq): the same frame again is ignored (not re-delivered).
        net.handle_durable_data(mk(me, 1));
        assert!(net.try_recv_durable().is_none());

        // Addressed to someone else → HELD for store-and-forward, not delivered.
        net.handle_durable_data(mk(other, 2));
        assert!(net.try_recv_durable().is_none());
        assert!(
            net.durable_store.lock().contains(&([7u8; 16], 2)),
            "relayed durable frame must be stored so anti-entropy can hand it on"
        );
    }

    // --- group destination subscription + gossip push (G3) ---
    #[test]
    fn subscribed_group_destination_delivers_and_names_push_targets() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-test");
        let member_b = node();
        let member_c = node();
        let sender = node();
        let mk = |seq: u64, from: NodeAddress| DurableDataFrame {
            to: group_dest,
            from,
            feed_id: [9u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![4, 5, 6],
            signature: vec![],
        };

        // Not subscribed → held for others, NOT delivered, no push.
        let targets = net.handle_durable_data(mk(1, sender));
        assert!(targets.is_empty());
        assert!(net.try_recv_durable().is_none());
        assert!(net.durable_store.lock().contains(&([9u8; 16], 1)));

        // Subscribing hands over the frame held before the subscription (it is already in
        // our store, so no peer would ever offer it again).
        net.subscribe_group_destination(group_dest, vec![member_b, member_c, sender]);
        let held = net.try_recv_durable().expect("held frame delivered on subscribe");
        assert_eq!(held.seq, 1);
        assert!(net.try_recv_durable().is_none());
        // Re-subscribing (membership change) does not deliver it a second time.
        net.subscribe_group_destination(group_dest, vec![member_b, member_c, sender]);
        assert!(net.try_recv_durable().is_none());

        // Subscribed → delivered to the inbox; push targets = members with live
        // paths, excluding the original sender.
        // Give member_b a live path so it becomes a push target; member_c none.
        let iface = Arc::new(FailingInterface {
            id: crate::interface::InterfaceId("group-if".into()),
        }) as InterfaceHandle;
        net.register_path(
            member_b,
            NeighborId("group-conn".into()),
            iface,
            PathQuality::Direct,
            false,
        );
        let targets = net.handle_durable_data(mk(2, sender));
        assert_eq!(targets, vec![member_b]);
        let got = net.try_recv_durable().expect("subscribed frame delivered");
        assert_eq!((got.seq, got.to), (2, group_dest));

        // Our OWN outbound frame is not self-delivered (already applied locally).
        let own = net.handle_durable_data(mk(3, net.local_address()));
        assert_eq!(own, vec![member_b]);
        assert!(net.try_recv_durable().is_none());

        // Dedup still holds for subscribed frames.
        assert!(net.handle_durable_data(mk(2, sender)).is_empty());
        assert!(net.try_recv_durable().is_none());

        // Unsubscribe → back to plain store-and-forward holding.
        net.unsubscribe_group_destination(&group_dest);
        assert!(net.handle_durable_data(mk(4, sender)).is_empty());
        assert!(net.try_recv_durable().is_none());
    }

    #[test]
    fn import_durable_redelivers_only_subscribed_foreign_frames() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-import");
        let sender = node();
        net.subscribe_group_destination(group_dest, vec![]);
        let mk = |seq: u64, to: NodeAddress, from: NodeAddress| DurableDataFrame {
            to,
            from,
            feed_id: [8u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1],
            signature: vec![],
        };
        net.import_durable(vec![
            mk(1, group_dest, sender),              // subscribed + foreign → redelivered
            mk(2, group_dest, net.local_address()), // our own → not redelivered
            mk(3, node(), sender),                  // unsubscribed → store-only
        ]);
        let got = net.try_recv_durable().expect("subscribed import redelivered");
        assert_eq!(got.seq, 1);
        assert!(net.try_recv_durable().is_none());
    }

    /// A restart hands the app every stored frame of a group, old ones first — and the new ones after
    /// them that came while the node was off. A 256-slot inbox kept the first 256 and dropped the rest,
    /// which the reconcile marks then never asked for again.
    #[test]
    fn a_restart_hands_every_stored_group_frame_to_the_app_new_ones_after_hundreds_of_old() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-many");
        let sender = node();
        net.subscribe_group_destination(group_dest, vec![]);
        let frames: Vec<DurableDataFrame> = (1..=300)
            .map(|seq| DurableDataFrame {
                to: group_dest,
                from: sender,
                feed_id: [7u8; 16],
                seq,
                msg_id: seq,
                ttl_secs: 3600,
                sent_at_unix_secs: unix_now_secs(),
                ciphertext: vec![1],
                signature: vec![],
            })
            .collect();
        net.import_durable(frames);
        let got: Vec<u64> = std::iter::from_fn(|| net.try_recv_durable()).map(|f| f.seq).collect();
        assert_eq!(got.len(), 300, "every stored frame reaches the app");
        assert_eq!(got.last(), Some(&300), "the newest too");
    }

    /// Blind audit 2026-11-11, L1: what is on its way through the app is bounded — past it a new
    /// frame for the app is not taken in (its holder offers it again), and a frame the app has
    /// settled makes room. Our own frame going out and a frame only carried are taken as before.
    #[test]
    fn a_frame_for_the_app_is_not_taken_in_while_the_app_is_behind() {
        let net = Network::new(fresh_signing(), vec![]);
        let frame = |from: NodeAddress, to: NodeAddress, seq: u64| DurableDataFrame {
            to,
            from,
            feed_id: [3u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![],
            signature: vec![],
        };
        let (me, peer, elsewhere) = (net.local_address(), node(), node());
        net.durable_in_flight.store(DURABLE_IN_FLIGHT_MAX, std::sync::atomic::Ordering::Relaxed);
        net.handle_durable_data(frame(peer, me, 1));
        assert!(!net.durable_store.lock().contains(&([3u8; 16], 1)), "for the app: not taken in");
        net.handle_durable_data(frame(me, peer, 2));
        assert!(net.durable_store.lock().contains(&([3u8; 16], 2)), "ours going out: held");
        net.handle_durable_data(frame(peer, elsewhere, 3));
        assert!(net.durable_store.lock().contains(&([3u8; 16], 3)), "only carried: held");

        net.durable_in_flight.store(0, std::sync::atomic::Ordering::Relaxed);
        net.handle_durable_data(frame(peer, me, 4));
        assert_eq!(net.durable_in_flight(), 1, "handed over, counted");
        let (_, in_flight) = net.try_recv_durable_in_flight().expect("in the inbox");
        assert_eq!(net.durable_in_flight(), 1, "out of the inbox, not settled: still counted");
        drop(in_flight);
        assert_eq!(net.durable_in_flight(), 0, "settled, uncounted");
    }

    #[tokio::test]
    async fn app_work_survives_a_notification_before_wait_and_a_full_inbox() {
        let net = Network::new(fresh_signing(), vec![]);
        let wait = || tokio::time::timeout(Duration::from_secs(1), net.wait_for_app_work());
        net.notify_app_retry();
        net.notify_app_retry();
        wait().await.expect("retained permit");
        assert!(tokio::time::timeout(Duration::from_millis(10), net.wait_for_app_work()).await.is_err());
        let frame = DurableDataFrame {
            to: net.local_address(), from: node(), feed_id: [4; 16], seq: 1, msg_id: 1,
            ttl_secs: 600, sent_at_unix_secs: unix_now_secs(), ciphertext: vec![], signature: vec![],
        };
        net.handle_durable_data(frame);
        wait().await.expect("incoming durable frame");
        let (_, slot) = net.try_recv_durable_in_flight().unwrap();
        net.durable_in_flight.store(DURABLE_IN_FLIGHT_MAX, std::sync::atomic::Ordering::Relaxed);
        drop(slot);
        wait().await.expect("room for queued work");
    }

    /// Blind audit 2026-11-11, L2: a handled mark outlived its frame and was swept only by an export
    /// that ran when the store changed. Only frames still held are marked.
    #[test]
    fn a_handled_mark_is_kept_only_for_a_frame_still_held() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-held");
        net.subscribe_group_destination(group_dest, vec![]);
        net.note_durable_handled([4u8; 16], 1);
        assert!(!net.durable_frame_handled(&[4u8; 16], 1), "no frame held: no mark");
        net.handle_durable_data(DurableDataFrame {
            to: group_dest,
            from: node(),
            feed_id: [4u8; 16],
            seq: 2,
            msg_id: 2,
            ttl_secs: 600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![],
            signature: vec![],
        });
        net.note_durable_handled([4u8; 16], 2);
        assert!(net.durable_frame_handled(&[4u8; 16], 2), "a held frame is marked");
    }

    /// Blind audit 2026-11-11, J1: a frame addressed to us was "needed" whoever sent it, and keys anyone
    /// can make filled the whole budget with such frames — none of it could be pushed out. Needed now
    /// only from a sender we know: one of the app's carriers, or a member of the group it is for.
    #[test]
    fn a_frame_for_us_is_needed_only_from_a_sender_we_know() {
        let net = Network::new(fresh_signing(), vec![]);
        let (alice, stranger, member) = (node(), node(), node());
        let group = crate::durable::group_destination_address("needed-gid");
        net.subscribe_group_destination(group, vec![member]);
        net.set_durable_carriers([alice].into_iter().collect());
        let frame = |from: NodeAddress, to: NodeAddress| DurableDataFrame {
            to,
            from,
            feed_id: [9u8; 16],
            seq: 1,
            msg_id: 1,
            ttl_secs: 600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![],
            signature: vec![],
        };
        let me = net.local_address();
        assert!(net.needs_durable_frame(&frame(alice, me)), "from a carrier we know");
        assert!(!net.needs_durable_frame(&frame(stranger, me)), "not from a stranger");
        assert!(net.needs_durable_frame(&frame(member, group)), "a member's group frame");
        assert!(!net.needs_durable_frame(&frame(stranger, group)), "not a stranger's under the group");
        assert!(net.needs_durable_frame(&frame(me, alice)), "our own");
    }

    /// A 1:1 frame is offered to its addressee, to a node forwarding our traffic, or to a transport the
    /// app trusts — not to every verified neighbour, once the app has named its carriers (owner's
    /// decision 2026-11-11, blind audit E7). Before it has, as before: every neighbour.
    #[test]
    fn a_one_to_one_frame_is_offered_to_its_addressee_and_trusted_carriers_only() {
        let net = Network::new(fresh_signing(), vec![]);
        let (addressee, carrier, stranger) = (node(), node(), node());
        assert!(net.feed_relevant_to_peer(&addressee, Some(&stranger), false), "no carriers named yet: as before");
        net.set_durable_carriers([carrier].into_iter().collect());
        assert!(net.feed_relevant_to_peer(&addressee, Some(&addressee), false), "its addressee");
        assert!(net.feed_relevant_to_peer(&addressee, Some(&carrier), false), "a trusted carrier");
        assert!(net.feed_relevant_to_peer(&addressee, Some(&stranger), true), "a node forwarding our traffic");
        assert!(!net.feed_relevant_to_peer(&addressee, Some(&stranger), false), "not a stranger");
    }

    /// Blind audit 2026-11-11, I1: keys are anyone's to make. Sixteen of them, 512 frames each, filled
    /// the budget with frames we only carry, and a frame we need from a source holding nothing here
    /// found no room — it could push out only its own source's. It makes room from what we carry now;
    /// a frame we would only carry still finds none.
    #[test]
    fn a_frame_we_need_gets_in_when_sources_we_only_carry_for_fill_the_budget() {
        let mut store = DurableStore::new();
        let (now, now_unix) = (Instant::now(), unix_now_secs());
        let mk = |from: NodeAddress, feed: u8, seq: u64| DurableDataFrame {
            to: node(),
            from,
            feed_id: [feed; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: now_unix,
            ciphertext: vec![1],
            signature: vec![],
        };
        let sources = MAX_DURABLE_FRAMES / MAX_DURABLE_FRAMES_PER_SOURCE;
        for n in 0..sources {
            let from = node();
            for seq in 1..=MAX_DURABLE_FRAMES_PER_SOURCE as u64 {
                assert!(store.insert(mk(from, n as u8, seq), now, now_unix, MAX_DURABLE_FRAMES, MAX_DURABLE_FRAMES_PER_SOURCE, false));
            }
        }
        assert_eq!(store.len(), MAX_DURABLE_FRAMES, "the budget is full");
        assert!(
            !store.insert(mk(node(), 200, 1), now, now_unix, MAX_DURABLE_FRAMES, MAX_DURABLE_FRAMES_PER_SOURCE, false),
            "a frame we would only carry finds no room"
        );
        assert!(
            store.insert(mk(node(), 201, 1), now, now_unix, MAX_DURABLE_FRAMES, MAX_DURABLE_FRAMES_PER_SOURCE, true),
            "a frame we need gets in"
        );
        assert_eq!(store.len(), MAX_DURABLE_FRAMES);
    }

    /// A frame pushed out by its source's quota does not come back: two members at the quota handing
    /// each other what the other just let go would never stop.
    #[test]
    fn a_frame_let_go_for_the_quota_is_not_taken_back_or_passed_on() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-quota");
        let sender = node();
        let co_member = node();
        net.subscribe_group_destination(group_dest, vec![co_member]);
        let feed = [4u8; 16];
        let mk = |seq: u64| DurableDataFrame {
            to: group_dest,
            from: sender,
            feed_id: feed,
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1],
            signature: vec![],
        };
        let past_the_quota = MAX_DURABLE_FRAMES_PER_SOURCE as u64 + 20;
        for seq in 1..=past_the_quota {
            net.handle_durable_data(mk(seq));
        }
        let delivered = std::iter::from_fn(|| net.try_recv_durable()).count() as u64;
        assert_eq!(delivered, past_the_quota, "each reaches the app once");
        let held_before = net.export_durable().len();
        assert_eq!(held_before, MAX_DURABLE_FRAMES_PER_SOURCE, "the quota holds");

        // Every one of them handed to us again, as a co-member at its own quota would.
        for _ in 0..3 {
            for seq in 1..=past_the_quota {
                assert!(net.handle_durable_data(mk(seq)).is_empty(), "not passed on");
            }
        }
        assert!(net.try_recv_durable().is_none(), "not delivered a second time");
        let held: Vec<u64> = net.export_durable().iter().map(|f| f.seq).collect();
        assert_eq!(held.len(), held_before);
        assert!(held.iter().all(|seq| *seq > 20), "the newest stay held, not the oldest back: {held:?}");
    }

    /// Blind audit 2026-11-13, pass 23: subscribing to a group handed the app every frame held for it
    /// at once, past DURABLE_IN_FLIGHT_MAX. Those over go in as the group's frames are handled.
    #[test]
    fn group_subscribe_respects_durable_inflight_limit_with_preexisting_frames() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-held");
        let sender = node();
        let mk = |seq: u64| DurableDataFrame {
            to: group_dest,
            from: sender,
            feed_id: [9u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![seq as u8],
            signature: vec![],
        };
        // Held before we are in the group: carried, not for the app.
        for seq in 1..=3 {
            net.handle_durable_data(mk(seq));
        }
        assert!(net.try_recv_durable().is_none());
        net.durable_in_flight.store(DURABLE_IN_FLIGHT_MAX - 1, std::sync::atomic::Ordering::Relaxed);
        net.subscribe_group_destination(group_dest, vec![]);
        assert_eq!(net.durable_in_flight(), DURABLE_IN_FLIGHT_MAX, "only as many as there was room for");
        assert_eq!(net.try_recv_durable().map(|f| f.seq), Some(1));
        assert_eq!(net.try_recv_durable().map(|f| f.seq), Some(2));
        assert_eq!(net.try_recv_durable().map(|f| f.seq), Some(3));
        assert!(net.try_recv_durable().is_none());
    }

    /// Blind audit 2026-11-13, pass 22: a group frame the app could not take yet (an epoch still to
    /// come) was given up after its pauses and never handed over again in the run, though the network
    /// still held it. Another frame of the group handled — its epoch may have come — it goes in again.
    #[test]
    fn durable_future_mls_is_redelivered_after_epochs_catch_up() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-later");
        let other_group = crate::durable::group_destination_address("gid-other");
        let sender = node();
        let mk = |to: NodeAddress, feed: u8, seq: u64| DurableDataFrame {
            to,
            from: sender,
            feed_id: [feed; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![seq as u8],
            signature: vec![],
        };
        net.subscribe_group_destination(group_dest, vec![]);
        net.subscribe_group_destination(other_group, vec![]);
        net.handle_durable_data(mk(group_dest, 7, 1));
        let later = net.try_recv_durable().expect("handed to the app");
        net.note_durable_given_up(later.feed_id, later.seq);

        assert_eq!(net.redeliver_given_up_to(&other_group), 0, "another group's progress says nothing of it");
        assert!(net.try_recv_durable().is_none());
        assert_eq!(net.redeliver_given_up_to(&group_dest), 1);
        assert_eq!(net.try_recv_durable().map(|f| f.seq), Some(1), "handed over again");
        assert_eq!(net.redeliver_given_up_to(&group_dest), 0, "once");
    }

    /// A restart hands the app only the group frames it has not handled; the handled ones stay held,
    /// so the other members can still get them and nobody re-offers them to us.
    /// Live 2026-12-21: a node's frames for others filled its quota here, its older frames to us
    /// went first to make room for one another, their "handled" marks found no frame, and the same
    /// 328 frames came to the app again after every restart.
    #[test]
    fn frames_to_us_outlast_a_quota_full_of_frames_we_only_carry_and_are_not_replayed_after_a_restart() {
        let signing = fresh_signing();
        let net = Network::new(signing.clone(), vec![]);
        let me = net.local_address();
        let sender = node();
        let someone_else = node();
        let now = unix_now_secs();
        let carried = |seq: u64| DurableDataFrame {
            to: someone_else,
            from: sender,
            feed_id: [1u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 7 * 24 * 3600,
            sent_at_unix_secs: now,
            ciphertext: vec![1],
            signature: vec![],
        };
        // Ours were sent days ago: older than everything the sender's quota holds.
        let to_us = |seq: u64| DurableDataFrame {
            to: me,
            from: sender,
            feed_id: [2u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 7 * 24 * 3600,
            sent_at_unix_secs: now - 3 * 24 * 3600,
            ciphertext: vec![2],
            signature: vec![],
        };
        for seq in 1..=MAX_DURABLE_FRAMES_PER_SOURCE as u64 {
            net.handle_durable_data(carried(seq));
        }
        let ours = 300u64;
        for seq in 3..3 + ours {
            net.handle_durable_data(to_us(seq));
        }
        // The app handles them after they have all come in.
        let got: Vec<DurableDataFrame> = std::iter::from_fn(|| net.try_recv_durable()).collect();
        assert_eq!(got.len() as u64, ours);
        for frame in &got {
            net.note_durable_frame_handled(frame);
        }

        let (exported, done) = (net.export_durable(), net.export_durable_done());
        assert_eq!(done.len() as u64, ours, "every frame to us keeps its mark");

        let restarted = Network::new(signing, vec![]);
        restarted.restore_durable_done(done);
        restarted.import_durable(exported);
        for seq in 3..3 + ours {
            restarted.handle_durable_data(to_us(seq));
        }
        assert!(restarted.try_recv_durable().is_none(), "none handed to the app again");
    }

    /// More handled frames than a sender's quota: the oldest leave the store, and after a restart the
    /// holder's offer of them is not handed to the app again.
    #[test]
    fn handled_frames_the_store_let_go_are_not_replayed_after_a_restart() {
        let signing = fresh_signing();
        let net = Network::new(signing.clone(), vec![]);
        let (me, sender, now) = (net.local_address(), node(), unix_now_secs());
        let to_us = |seq: u64, sent: u64| DurableDataFrame {
            to: me,
            from: sender,
            feed_id: [2u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: sent,
            ciphertext: vec![2],
            signature: vec![],
        };
        let sent = MAX_DURABLE_FRAMES_PER_SOURCE as u64 + 95;
        for seq in 1..=sent {
            net.handle_durable_data(to_us(seq, now));
            let frame = net.try_recv_durable().expect("handed to the app");
            net.note_durable_frame_handled(&frame);
        }
        let (exported, done) = (net.export_durable(), net.export_durable_done());
        assert_eq!((exported.len(), done.len() as u64), (0, sent), "remembered, not held");

        let restarted = Network::new(signing, vec![]);
        restarted.restore_durable_done(done);
        restarted.import_durable(exported);
        for seq in 1..=sent {
            restarted.handle_durable_data(to_us(seq, now));
        }
        assert!(restarted.try_recv_durable().is_none(), "none handed to the app again");
        assert_eq!(restarted.durable_reconcile.lock().state().high_water(&[2u8; 16]), sent, "the holder may drop them");
        assert_eq!(restarted.export_durable_done().len() as u64, sent, "remembered over the next restart too");

        // The frames that came from the disk are pushed out by newer ones: still remembered.
        for seq in sent + 1..=sent + MAX_DURABLE_FRAMES_PER_SOURCE as u64 {
            restarted.handle_durable_data(to_us(seq, now));
            let frame = restarted.try_recv_durable().expect("a new one is handed to the app");
            restarted.note_durable_frame_handled(&frame);
        }
        let third = Network::new(fresh_signing(), vec![]);
        third.restore_durable_done(restarted.export_durable_done());
        let seen = third.durable_reconcile.lock().state().high_water(&[2u8; 16]);
        assert_eq!(seen, sent + MAX_DURABLE_FRAMES_PER_SOURCE as u64, "every one of the first two runs");
    }

    /// Live 2026-12-29: a feed older than a frame's term started past its first numbers after a restart, so
    /// our mark in it read nothing, and its sender kept and offered a week of what we had. What has run
    /// out comes from nobody: the mark goes on from the last such frame, over a lost one too, and over
    /// restarts — also of a profile from a version that held the frames on.
    #[test]
    fn the_mark_goes_on_past_frames_that_ran_out() {
        let signing = fresh_signing();
        let net = Network::new(signing.clone(), vec![]);
        let (me, now) = (net.local_address(), unix_now_secs());
        let feed = [2u8; 16];
        let high_water = |net: &Network| net.durable_reconcile.lock().state().high_water(&feed);
        let frame = |to: NodeAddress, seq: u64, age: u64| DurableDataFrame {
            to,
            from: node(),
            feed_id: feed,
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: now - age,
            ciphertext: vec![2],
            signature: vec![],
        };
        // 891 frames ran out before; 893 was lost and is not past its time yet.
        net.restore_durable_done([(feed, 890, now - 5), (feed, 891, now - 5), (feed, 892, now + 60), (feed, 894, now + 60)]);
        assert_eq!(high_water(&net), 892, "a frame that may still come is waited for");
        net.handle_durable_data(frame(me, 893, 10));
        net.note_durable_frame_handled(&net.try_recv_durable().expect("the late one is taken"));
        assert_eq!(high_water(&net), 894);
        assert!(net.durable_store.lock().frames.is_empty(), "handled, not held");
        let done = net.export_durable_done();
        assert_eq!(done.iter().filter(|(_, _, at)| *at <= now).count(), 1, "one floor to a feed");

        let later = Network::new(signing.clone(), vec![]);
        later.restore_durable_done(done);
        assert_eq!(high_water(&later), 894);
        // A floor of a feed long silent goes.
        later.restore_durable_done([([3u8; 16], 5, now - FEED_FLOOR_KEPT_SECS - 1)]);
        assert!(!later.export_durable_done().iter().any(|(feed, _, _)| *feed == [3u8; 16]));

        let updated = Network::new(signing, vec![]);
        updated.import_durable(vec![frame(me, 700, 7200), frame(me, 701, 10), frame(me, 702, 10)]);
        assert_eq!(high_water(&updated), 702);
        assert!(updated.export_durable().is_empty(), "nor held on any more");
        assert!(updated.try_recv_durable().is_none());
    }

    #[test]
    fn a_restart_does_not_replay_group_frames_the_app_has_handled() {
        let signing = fresh_signing();
        let net = Network::new(signing.clone(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-handled");
        let sender = node();
        let feed = [5u8; 16];
        let mk = |seq: u64| DurableDataFrame {
            to: group_dest,
            from: sender,
            feed_id: feed,
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![seq as u8],
            signature: vec![],
        };
        net.subscribe_group_destination(group_dest, vec![]);
        for seq in 1..=3 {
            net.handle_durable_data(mk(seq));
        }
        for _ in 0..2 {
            let frame = net.try_recv_durable().expect("delivered");
            net.note_durable_handled(frame.feed_id, frame.seq);
        }
        let exported = net.export_durable();
        assert_eq!(exported.len(), 3, "all stay held for the other members");
        let marks: Vec<(FeedId, u64)> = exported
            .iter()
            .filter(|f| net.durable_frame_handled(&f.feed_id, f.seq))
            .map(|f| (f.feed_id, f.seq))
            .collect();
        assert_eq!(marks.len(), 2);

        let restarted = Network::new(signing, vec![]);
        restarted.subscribe_group_destination(group_dest, vec![]);
        restarted.restore_durable_handled(marks);
        restarted.import_durable(exported);
        let got: Vec<u64> = std::iter::from_fn(|| restarted.try_recv_durable()).map(|f| f.seq).collect();
        assert_eq!(got, vec![3], "only the one the app never handled");
        assert_eq!(restarted.durable_reconcile.lock().state().high_water(&feed), 3);
        assert_eq!(restarted.export_durable().len(), 3, "still held to pass on");
    }

    /// The periodic persist looks at these marks: a new frame and a new handled mark change them,
    /// nothing else does.
    #[test]
    fn durable_export_marks_change_with_a_frame_and_with_a_handled_mark() {
        let net = Network::new(fresh_signing(), vec![]);
        let group_dest = crate::durable::group_destination_address("gid-marks");
        net.subscribe_group_destination(group_dest, vec![]);
        let sender = node();
        let mk = |seq: u64| DurableDataFrame {
            to: group_dest,
            from: sender,
            feed_id: [6u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1],
            signature: vec![],
        };
        let empty = net.durable_export_marks();
        assert_eq!(empty, net.durable_export_marks());
        net.handle_durable_data(mk(1));
        let one = net.durable_export_marks();
        assert_ne!(one, empty);
        assert_eq!(one, net.durable_export_marks(), "nothing changed, same marks");
        net.note_durable_handled([6u8; 16], 1);
        assert_ne!(net.durable_export_marks(), one);
    }

    /// A frame for us that the app has handled survives a restart as a high-water mark, so holders
    /// stop re-offering it; it is not delivered to the app a second time. Negative half: a frame
    /// that reached the network but was never handed to the app is not kept — after the restart our
    /// high-water does not cover it, so the holder offers it again.
    #[test]
    fn handled_frames_for_us_keep_our_high_water_across_a_restart() {
        let signing = fresh_signing();
        let net = Network::new(signing.clone(), vec![]);
        let me = net.local_address();
        let sender = node();
        let feed = [9u8; 16];
        let mk = |seq: u64| DurableDataFrame {
            to: me,
            from: sender,
            feed_id: feed,
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![seq as u8],
            signature: vec![],
        };
        net.handle_durable_data(mk(1));
        net.handle_durable_data(mk(2));
        let first = net.try_recv_durable().expect("seq 1 reaches the app");
        net.note_durable_frame_handled(&first);
        // seq 2 is still waiting in the inbox when the node stops.

        assert!(net.export_durable().is_empty());
        let done = net.export_durable_done();
        assert_eq!(done.iter().map(|(_, seq, _)| *seq).collect::<Vec<_>>(), vec![1], "only the handled one");

        let restarted = Network::new(signing, vec![]);
        restarted.restore_durable_done(done);
        assert!(restarted.try_recv_durable().is_none(), "a handled frame is not delivered again");
        let state = restarted.durable_reconcile.lock().state();
        assert_eq!(state.high_water(&feed), 1, "our high-water covers seq 1");

        // The holder still has both; it offers exactly the one we never handled.
        let mut holder = ReconcileEngine::new();
        holder.insert(feed, 1);
        holder.insert(feed, 2);
        assert_eq!(holder.offers_for(&state), vec![(feed, 2)]);
        assert_eq!(
            restarted.export_durable_done().len(),
            1,
            "the mark is carried into the next export"
        );
    }

    #[test]
    fn redial_reuses_canonical_inbox_and_never_orphans_the_app_pump() {
        // Regression for the live relay-chat decay: the periodic relay→direct upgrade
        // (`upgrade_relay_links_via_punch`) re-dials a peer and DISCARDS the resulting Link. Before
        // the fix, the re-dial's `register_routed_link_channels` overwrote `link_inboxes[peer]`,
        // orphaning the inbox the app's inbound pump was already reading → every inbound frame for
        // that peer black-holed after the first maintenance tick (chat worked at pairing, died
        // ~20 s later). The inbox must stay the SAME channel, canonical by peer identity, across
        // re-dials.
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();

        // First link: the app holds this rx (its inbound pump reads it).
        let mut app_link = net.register_routed_link_channels(peer);
        // A re-dial (maintenance upgrade) — its Link/rx is thrown away.
        let mut throwaway = net.register_routed_link_channels(peer);

        // The dispatcher delivers inbound frames to the canonical inbox keyed by identity.
        let canonical = net
            .link_inboxes
            .lock()
            .get(&peer)
            .cloned()
            .expect("canonical inbox registered");
        canonical
            .try_send(b"hello".to_vec())
            .expect("send to canonical inbox");

        // The APP's original rx receives it — not orphaned by the re-dial.
        assert_eq!(
            app_link.inbox_rx.try_recv().ok(),
            Some(b"hello".to_vec()),
            "the app's original inbox must keep receiving after a re-dial"
        );
        // The discarded re-dial Link's rx is detached (its tx was dropped) — it must NOT have
        // captured the peer's inbound frames.
        assert!(
            throwaway.inbox_rx.try_recv().is_err(),
            "a discarded re-dial Link must not steal the peer's inbound frames"
        );
    }

    #[test]
    fn durable_store_enforces_ttl_dedup_and_caps() {
        let t0 = Instant::now();
        let mk = |from: NodeAddress, seq: u64, ttl: u32| DurableDataFrame {
            to: node(),
            from,
            feed_id: [1u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: ttl,
            sent_at_unix_secs: 1_000,
            ciphertext: vec![],
            signature: vec![],
        };

        // TTL: a frame is GC'd once its ttl elapses (now is injected).
        let mut store = DurableStore::new();
        let src = node();
        assert!(store.insert(mk(src, 1, 10), t0, 1_000, 100, 100, false));
        assert!(store.contains(&([1u8; 16], 1)));
        store.gc(t0 + Duration::from_secs(11));
        assert!(!store.contains(&([1u8; 16], 1)), "expired frame must be GC'd");
        // ttl 0 is never stored.
        assert!(!store.insert(mk(src, 2, 0), t0, 1_000, 100, 100, false));

        // Dedup by (feed, seq).
        let mut store = DurableStore::new();
        assert!(store.insert(mk(src, 5, 10), t0, 1_000, 100, 100, false));
        assert!(!store.insert(mk(src, 5, 10), t0, 1_000, 100, 100, false));
        assert_eq!(store.len(), 1);

        // Global cap rejects past total_cap.
        let mut store = DurableStore::new();
        for s in 1..=3 {
            assert!(store.insert(mk(node(), s, 10), t0, 1_000, 3, 100, false));
        }
        assert!(
            !store.insert(mk(node(), 99, 10), t0, 1_000, 3, 100, false),
            "over global cap"
        );

        // Per-source cap: one `from` is bounded even with global headroom; a
        // different source still has budget.
        let mut store = DurableStore::new();
        let heavy = node();
        for s in 1..=2 {
            assert!(store.insert(mk(heavy, s, 10), t0, 1_000, 100, 2, false));
        }
        assert!(
            !store.insert(mk(heavy, 3, 10), t0, 1_000, 100, 2, false),
            "over per-source cap"
        );
        assert!(store.insert(mk(node(), 7, 10), t0, 1_000, 100, 2, false));
    }

    /// Eviction follows arrival/expiry order, not an `Instant` shortened by the unix clock ticking
    /// between a frame's send and its insertion. All frames here share one `sent_at`; a later one is
    /// inserted after the second ticked, which used to make it look oldest and evict it out of turn.
    /// The earliest arrival goes instead.
    #[test]
    fn store_evicts_the_earliest_arrival_when_a_later_frame_sees_a_later_second() {
        let mut store = DurableStore::new();
        let now = Instant::now();
        let source = node();
        let mk = |seq: u64| DurableDataFrame {
            to: node(),
            from: source,
            feed_id: [3u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 600,
            sent_at_unix_secs: 1_000,
            ciphertext: vec![],
            signature: vec![],
        };

        assert!(store.insert(mk(1), now, 1_000, 100, 2, true), "the first frame");
        assert!(
            store.insert(mk(2), now, 1_001, 100, 2, true),
            "a later frame inserted after the second ticked"
        );
        assert!(store.insert(mk(3), now, 1_001, 100, 2, true), "the quota makes room");

        assert!(!store.contains(&([3u8; 16], 1)), "the earliest arrival is evicted");
        assert!(
            store.contains(&([3u8; 16], 2)) && store.contains(&([3u8; 16], 3)),
            "the frame that only looked older to a skewed clock stays"
        );
    }

    /// A frame this node needs is never refused for a full budget: it goes in, the source's oldest
    /// frame goes out. Refused, it vanished while `send_durable` said Ok — a node whose quota had
    /// filled with week-long holds for unreachable devices reached its groups not at all, and a
    /// node carrying those holds for it refused that node's group frames too (live 2026-10-10).
    #[test]
    fn a_needed_frame_drops_the_sources_oldest_instead_of_itself() {
        let t0 = Instant::now();
        let source = node();
        let mk = |from: NodeAddress, seq: u64| DurableDataFrame {
            to: node(),
            from,
            feed_id: [2u8; 16],
            seq,
            msg_id: seq,
            ttl_secs: 600,
            sent_at_unix_secs: 1_000,
            ciphertext: vec![],
            signature: vec![],
        };

        // The source's quota is full of frames we only carry; its next frame is one we need.
        let mut store = DurableStore::new();
        for s in 1..=2 {
            assert!(store.insert(mk(source, s), t0 + Duration::from_secs(s), 1_000, 100, 2, false));
        }
        assert!(!store.insert(mk(source, 3), t0, 1_000, 100, 2, false), "a carried frame stays refused");
        assert!(
            store.insert(mk(source, 4), t0 + Duration::from_secs(4), 1_000, 100, 2, true),
            "a needed frame must be stored"
        );
        assert!(!store.contains(&([2u8; 16], 1)), "the source's oldest frame makes room");
        assert!(store.contains(&([2u8; 16], 2)) && store.contains(&([2u8; 16], 4)));

        // Global budget full: the needed frame rotates out its own source's oldest, never another's.
        let mut store = DurableStore::new();
        let other = node();
        assert!(store.insert(mk(other, 10), t0, 1_000, 3, 100, false));
        assert!(store.insert(mk(other, 11), t0, 1_000, 3, 100, false));
        assert!(store.insert(mk(source, 12), t0, 1_000, 3, 100, false));
        assert!(store.insert(mk(source, 13), t0, 1_000, 3, 100, true));
        assert!(store.contains(&([2u8; 16], 10)) && store.contains(&([2u8; 16], 11)));
        assert!(!store.contains(&([2u8; 16], 12)));
        // With nothing of that source to drop, it takes the room of what we only carry: the oldest
        // carried frame of the source holding the most. Refused, a budget full of frames under keys
        // anyone can make kept every frame we need out (blind audit 2026-11-11, I1).
        let mut store = DurableStore::new();
        for s in 20..=22 {
            assert!(store.insert(mk(other, s), t0 + Duration::from_secs(s), 1_000, 3, 100, false));
        }
        assert!(store.insert(mk(source, 23), t0, 1_000, 3, 100, true), "a needed frame gets in");
        assert!(!store.contains(&([2u8; 16], 20)), "the carried source's oldest makes room");
        assert!(store.contains(&([2u8; 16], 21)) && store.contains(&([2u8; 16], 22)));
    }

    #[test]
    fn durable_export_import_round_trips_held_frames() {
        let net = Network::new(fresh_signing(), vec![]);
        let me = net.local_address();
        let other = node();
        let mk = |to: NodeAddress, feed: u8, msg_id: u64| DurableDataFrame {
            to,
            from: node(),
            feed_id: [feed; 16],
            seq: 1,
            msg_id,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![feed],
            signature: vec![],
        };
        // Hold one frame for someone else (S&F) and one for ourselves.
        net.handle_durable_data(mk(other, 3, 1));
        net.handle_durable_data(mk(me, 4, 2));
        let _ = net.try_recv_durable(); // drain ours

        // Export persists only the S&F frame (not the one addressed to us).
        let exported = net.export_durable();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].to, other);

        // A fresh node restores it store-only; reconcile is marked so it can offer.
        let restored = Network::new(fresh_signing(), vec![]);
        restored.import_durable(exported);
        assert!(restored.durable_store.lock().contains(&([3u8; 16], 1)));
        assert!(restored.durable_reconcile.lock().contains(&[3u8; 16], 1));
        // Nothing is delivered as "ours" on the fresh node.
        assert!(restored.try_recv_durable().is_none());
    }

    /// P4 convergence: A holds a durable frame for B but has no path to B yet.
    /// On link-up, anti-entropy (have → offer → request → DurableData) reconciles
    /// the held frame to its destination. This is the store-and-forward core that
    /// bridges non-overlapping online windows. См. mesh-durable-delivery.md.
    #[tokio::test]
    async fn durable_frame_reconciled_to_destination_on_link_up() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let a_pub = a_key.verifying_key();
        let b_pub = b_key.verifying_key();

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let b_node = b.local_address();

        // A stores a durable frame for B; no path yet, so it is just held.
        a.send_durable(DurableDataFrame {
            to: b_node,
            from: a.local_address(),
            feed_id: direct_feed_id(&a.local_address(), &b_node),
            seq: 1,
            msg_id: 777,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1, 2, 3],
            signature: vec![],
        })
        .await
        .unwrap();

        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        a.start();
        b.start();
        a.dial(b.local_address()).await.expect("dial + challenge");

        let got = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(f) = b.try_recv_durable() {
                    break f;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("B receives the durable frame via reconciliation within 5s");
        assert_eq!((got.msg_id, got.to), (777, b_node));

        // Delivered by high-water (ADR mesh-durable-delivery, decision 4): while B's app has not
        // handled the frame, B's mark stops below it and A keeps its copy; once handled, the next
        // reconcile tells A, and A drops it.
        let key = (got.feed_id, got.seq);
        b.reconcile_all_peers().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(a.durable_store.lock().get(&key).is_some(), "not handled yet: the holder keeps it");
        b.note_durable_frame_handled(&got);
        b.reconcile_all_peers().await;
        timeout(Duration::from_secs(5), async {
            while a.durable_store.lock().get(&key).is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("A drops the frame B's high-water covers");
        assert!(a.durable_reconcile.lock().contains(&got.feed_id, got.seq), "A's mark stays");

        a.shutdown();
        b.shutdown();
    }

    /// Mutual-challenge robustness on an asymmetric-lossy carrier (the live mobile flow-throttle
    /// failure): the handshake's THIRD message — the dialer's answer to the responder's
    /// challenge-back — is a single frame, and when the transport eats it the responder used to stay
    /// "handshaking" forever: never a verified neighbour, every live Data frame from the (already
    /// verified-on-its-side) dialer buffered/dropped, node-ctx never formed, only durable frames
    /// crossing. The responder must RESEND the challenge-back (same nonce, like the dialer half
    /// resends its request) to re-elicit the answer. See
    /// docs/bugs/relay-less-mobile-transport-findings.md.
    #[tokio::test(start_paused = true)]
    async fn responder_resends_challenge_back_until_answered() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let a_pub = a_key.verifying_key();
        let b_pub = b_key.verifying_key();

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        a.start();
        b.start();

        // The transport eats A's FIRST ChallengeResponse toward B — B's challenge-back
        // goes unanswered once (the throttle clamping right after the dial's packets).
        fabric.drop_next_challenge_responses(a_addr, b_addr, 1);

        // A's own dial still verifies (B's request/response toward A are intact).
        let link = a
            .dial(b.local_address())
            .await
            .expect("dial must verify on A's side");
        // A immediately sends live Data — exactly what the app does after pairing.
        link.send(b"hello-after-throttle").await.expect("send");

        // B must eventually verify A (via a challenge-back RESEND re-eliciting the
        // response) and deliver the buffered live frame. Without the resend this
        // never resolves.
        let b_link = timeout(Duration::from_secs(30), b.accept())
            .await
            .expect("B must verify A via challenge-back resend and hand out the incoming Link")
            .expect("accept yields a link");
        assert_eq!(b_link.destination(), a.local_address());
        let payload = timeout(Duration::from_secs(10), b_link.recv())
            .await
            .expect("the live Data frame buffered during the handshake must be delivered")
            .expect("recv ok");
        assert_eq!(payload, b"hello-after-throttle");

        a.shutdown();
        b.shutdown();
    }

    /// P4 multi-hop store-and-forward: A holds a frame for C; A↔B and B↔C are
    /// Scope decision (pure): a GROUP feed we're a member of is offered only to co-members,
    /// interested peers, or forwarders — never a bare route-candidate (the membership-graph leak we
    /// close). A dest that is NOT one of our groups (1:1 / carried S&F) fails open, so store-and-
    /// forward is untouched. See docs/decisions/anti-entropy-have-scoping.md.
    #[test]
    fn anti_entropy_scopes_group_feeds_and_floods_everything_else() {
        let net = Network::new(fresh_signing(), vec![]);
        let g = crate::durable::group_destination_address("scoped-gid");
        let co_member = node();
        let bare = node();
        let one_to_one = node(); // a dest that is not one of our groups

        // We're a member of G; `co_member` is a co-member. (Members list omits `bare`.)
        net.subscribe_group_destination(g, vec![co_member]);

        // Not one of our groups → flood to anyone, so 1:1 + carried S&F walk as before.
        assert!(net.feed_relevant_to_peer(&one_to_one, Some(&bare), false));

        // A group frame reaches a co-member (in our member list)…
        assert!(net.feed_relevant_to_peer(&g, Some(&co_member), false));
        // …not to a peer that only declared interest in it: a removed member can (blind audit
        // 2026-11-11, J5)…
        assert!(!net.feed_relevant_to_peer(&g, Some(&bare), false));
        // …nor to a forwarder of some route that leads to none of its members (K2)…
        assert!(!net.feed_relevant_to_peer(&g, Some(&bare), true));
        // …but NOT a bare neighbour that is none of those.
        assert!(!net.feed_relevant_to_peer(&g, Some(&bare), false));
    }

    /// End-to-end: a member holding a group frame reconciles it to a co-member, but withholds it from a
    /// bare neighbour — the frame's inventory never reaches a node with no stake in the group. Declared
    /// interest alone is no stake (blind audit 2026-11-11, J5): the co-member is in the member list.
    #[tokio::test]
    async fn anti_entropy_delivers_group_frame_to_subscriber_not_to_bare_neighbour() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let mk_node = |addr: &str| {
            let key = fresh_signing();
            let pubk = key.verifying_key();
            let net = Arc::new(Network::new(
                key,
                vec![fabric.interface(addr.parse().unwrap(), NatModel::Public)
                    as Arc<dyn Interface>],
            ));
            (net, pubk)
        };
        let g = crate::durable::group_destination_address("live-scope-gid");

        // Case 1: A ↔ SUBSCRIBER. A holds a group frame; the peer subscribes to G → gets it.
        let (a, a_pub) = mk_node("10.1.0.1:1");
        let (sub, sub_pub) = mk_node("10.1.0.2:1");
        seed_peer(&a, sub_pub, vec!["10.1.0.2:1".parse().unwrap()]);
        seed_peer(&sub, a_pub, vec!["10.1.0.1:1".parse().unwrap()]);
        a.start();
        sub.start();
        a.dial(sub.local_address()).await.expect("A dials subscriber");
        a.subscribe_group_destination(g, vec![sub.local_address()]); // A is a member; the peer is a co-member
        sub.subscribe_group_destination(g, vec![a.local_address()]);
        a.send_durable(DurableDataFrame {
            to: g,
            from: a.local_address(),
            feed_id: direct_feed_id(&a.local_address(), &g),
            seq: 1,
            msg_id: 777,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1],
            signature: vec![],
        })
        .await
        .unwrap();
        let got = timeout(Duration::from_secs(5), async {
            loop {
                sub.reconcile_all_peers().await; // subscriber's HAVE carries its interest in G
                a.reconcile_all_peers().await; // A offers, scoped to the interested subscriber
                if let Some(f) = sub.try_recv_durable() {
                    break f;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("subscriber receives the group frame");
        assert_eq!(got.msg_id, 777);

        // Case 2: A2 ↔ BARE neighbour (never subscribes). The frame must NOT reach it.
        let (a2, a2_pub) = mk_node("10.2.0.1:1");
        let (bare, bare_pub) = mk_node("10.2.0.2:1");
        seed_peer(&a2, bare_pub, vec!["10.2.0.2:1".parse().unwrap()]);
        seed_peer(&bare, a2_pub, vec!["10.2.0.1:1".parse().unwrap()]);
        a2.start();
        bare.start();
        a2.dial(bare.local_address()).await.expect("A2 dials bare");
        a2.subscribe_group_destination(g, vec![]); // A2 member; bare is NOT listed and never subscribes
        a2.send_durable(DurableDataFrame {
            to: g,
            from: a2.local_address(),
            feed_id: direct_feed_id(&a2.local_address(), &g),
            seq: 1,
            msg_id: 888,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1],
            signature: vec![],
        })
        .await
        .unwrap();
        // Drive many reconcile rounds; the bare neighbour must never receive/hold the group frame.
        for _ in 0..25 {
            bare.reconcile_all_peers().await;
            a2.reconcile_all_peers().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !bare.durable_store.lock().contains(&(direct_feed_id(&a2.local_address(), &g), 1)),
            "a bare neighbour must not receive a group frame it has no stake in"
        );
        assert!(bare.try_recv_durable().is_none());

        // V-06: naming the frame's msg_id in a request is not a pass — A2 still keeps it.
        let path = bare
            .peer_paths
            .lock()
            .get(&a2.local_address())
            .and_then(|set| set.lock().best())
            .expect("bare has a path to A2");
        let request = NetworkFrame::AntiEntropyRequest(AntiEntropyRequestFrame { msg_ids: vec![888] });
        path.iface.send_frame(&path.neighbor, &request.encode_to_wire()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !bare.durable_store.lock().contains(&(direct_feed_id(&a2.local_address(), &g), 1)),
            "a request from outside the group gets nothing"
        );
    }

    /// V-06: a HAVE names our groups only as tokens blinded for the pair. A co-member resolves the
    /// token to the group; a neighbour outside it resolves nothing; the token differs per peer, and
    /// the group's destination never appears in the clear.
    #[test]
    fn anti_entropy_interests_are_blinded_per_peer() {
        let g = crate::durable::group_destination_address("blind-gid");
        let me = Network::new(fresh_signing(), vec![]);
        let member = Network::new(fresh_signing(), vec![]);
        let outsider = Network::new(fresh_signing(), vec![]);
        me.subscribe_group_destination(g, vec![]);
        member.subscribe_group_destination(g, vec![]);

        let to_member = me.own_interests_for(&member.local_address());
        let to_outsider = me.own_interests_for(&outsider.local_address());
        assert!(!to_member.contains(&g) && !to_outsider.contains(&g), "never in the clear");
        assert!(to_member.contains(&me.local_address()), "our own address stays (1:1 frames)");
        assert_ne!(to_member, to_outsider, "tokens differ per peer");

        assert_eq!(member.resolve_peer_interests(&me.local_address(), &to_member), vec![g]);
        assert!(outsider.resolve_peer_interests(&me.local_address(), &to_outsider).is_empty());
        // A token meant for someone else does not resolve either.
        assert!(member.resolve_peer_interests(&me.local_address(), &to_outsider).is_empty());
    }

    /// linked but A and C never link directly. Periodic reconcile walks the held
    /// frame A→B→C (pull at each link), bridging two nodes that are never online
    /// together — the headline durable promise. См. mesh-durable-delivery.md.
    #[tokio::test]
    async fn durable_frame_walks_a_to_c_via_periodic_reconcile() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let c_addr: SocketAddr = "10.0.0.3:1".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (a_pub, b_pub, c_pub) = (
            a_key.verifying_key(),
            b_key.verifying_key(),
            c_key.verifying_key(),
        );

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c_node = c.local_address();

        // Link A↔B and B↔C only (A and C never link directly).
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        a.start();
        b.start();
        c.start();
        a.dial(b.local_address()).await.expect("A dials B");
        b.dial(c.local_address()).await.expect("B dials C");

        // A holds a frame for C — no path to C, so it is just held.
        a.send_durable(DurableDataFrame {
            to: c_node,
            from: a.local_address(),
            feed_id: direct_feed_id(&a.local_address(), &c_node),
            seq: 1,
            msg_id: 555,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![1, 2, 3],
            signature: vec![],
        })
        .await
        .unwrap();

        // Periodic reconcile pulls A→B then B→C, walking the frame to C.
        let got = timeout(Duration::from_secs(5), async {
            loop {
                b.reconcile_all_peers().await;
                c.reconcile_all_peers().await;
                if let Some(f) = c.try_recv_durable() {
                    break f;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .expect("C receives the held frame via periodic reconcile within 5s");
        assert_eq!((got.msg_id, got.to), (555, c_node));

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// A node keeps writing to one that is gone for good; its neighbour carries those frames until the
    /// writer's quota there is full. What the neighbour then turned away it asked for again at every
    /// reconcile, whole: a phone spent its battery on the same few hundred frames every 20 seconds
    /// (docs/bugs/refused-held-frames-came-every-20-seconds.md).
    #[tokio::test]
    async fn a_carried_frame_turned_away_by_a_full_quota_is_not_asked_for_at_every_reconcile() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let (a_addr, b_addr): (SocketAddr, SocketAddr) = ("10.0.1.1:1".parse().unwrap(), "10.0.1.2:1".parse().unwrap());
        let (a_key, b_key) = (fresh_signing(), fresh_signing());
        let (a_pub, b_pub) = (a_key.verifying_key(), b_key.verifying_key());
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        a.start();
        b.start();
        a.dial(b.local_address()).await.expect("A dials B");
        let gone = node();
        let write = |seq: u64| DurableDataFrame {
            to: gone,
            from: a.local_address(),
            feed_id: direct_feed_id(&a.local_address(), &gone),
            seq,
            msg_id: seq,
            ttl_secs: 3600,
            sent_at_unix_secs: unix_now_secs(),
            ciphertext: vec![7; 64],
            signature: vec![],
        };
        let quota = MAX_DURABLE_FRAMES_PER_SOURCE as u64;
        for seq in 1..=quota {
            a.send_durable(write(seq)).await.unwrap();
        }
        timeout(Duration::from_secs(20), async {
            while b.durable_store.lock().len() < quota as usize {
                b.reconcile_all_peers().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("B carries a full quota");
        for seq in quota + 1..=quota + 50 {
            a.send_durable(write(seq)).await.unwrap();
        }
        let turned_away = || b.durable_turned_away.load(std::sync::atomic::Ordering::Relaxed);
        for _ in 0..10 {
            b.reconcile_all_peers().await;
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert_eq!(turned_away(), 50, "each came once, in ten reconciles");

        // In a group of ours now: what was turned away is needed, and is asked for at once.
        b.subscribe_group_destination(gone, vec![a.local_address()]);
        timeout(Duration::from_secs(10), async {
            while !b.durable_store.lock().contains(&(write(1).feed_id, quota + 50)) {
                b.reconcile_all_peers().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("needed now, the frame is taken");
        a.shutdown();
        b.shutdown();
    }

    /// Held frames the peer does not take are not offered every 20 seconds for good; a change on either
    /// side offers at once what it concerns, and not the rest of the list.
    #[test]
    fn an_unchanged_offer_is_repeated_ever_more_seldom() {
        let net = Network::new(fresh_signing(), vec![]);
        let peer = NeighborId("peer".into());
        let have = |mark: u64, interest: u8| AntiEntropyHaveFrame {
            marks: vec![([1; 16], mark), ([2; 16], u64::from(interest))],
            interests: vec![NodeAddress::from_bytes([interest; 20])],
        };
        let held = vec![([1u8; 16], 5u64, 50u64), ([1; 16], 6, 60), ([3; 16], 1, 70)];
        let due = |have: &AntiEntropyHaveFrame, held: &[(FeedId, u64, u64)]| net.entries_due(&peer, have, held.to_vec());
        for _ in 0..SAME_OFFER_AT_ONCE {
            assert_eq!(due(&have(3, 1), &held), held);
        }
        assert!(due(&have(3, 1), &held).is_empty(), "the same for the fourth time in a row waits");
        // An hour of rounds, one every 20 s: a handful of offers, not 180.
        let mut sent = 0;
        for _ in 0..180 {
            for offer in net.last_offers.lock().get_mut(&peer).unwrap().values_mut() {
                offer.at -= Duration::from_secs(20);
            }
            sent += u32::from(!due(&have(3, 1), &held).is_empty());
        }
        assert!((5..=10).contains(&sent), "{sent} in an hour");
        let mut more = held.clone();
        more.push(([4; 16], 1, 80));
        assert_eq!(due(&have(3, 1), &more), more[3..], "a new frame goes alone");
        assert_eq!(due(&have(4, 1), &more), [&held[..2], &more[3..]].concat(), "the peer took a frame of one feed");
        assert_eq!(due(&have(4, 2), &more), more, "it wants something else now");
        assert_eq!(net.entries_due(&NeighborId("another".into()), &have(4, 2), held.clone()), held, "another link");
    }

    /// More held than one frame carries: the rest goes in the next rounds, not never.
    #[test]
    fn a_list_longer_than_one_frame_is_offered_to_its_end() {
        let net = Network::new(fresh_signing(), vec![]);
        let peer = NeighborId("peer".into());
        let have = AntiEntropyHaveFrame { marks: vec![], interests: vec![] };
        let held: Vec<(FeedId, u64, u64)> =
            (0..crate::protocol::MAX_OFFER_ENTRIES as u64 + 10).map(|n| ([1; 16], n + 1, n)).collect();
        let mut offered = HashSet::new();
        for _ in 0..=SAME_OFFER_AT_ONCE {
            let due = net.entries_due(&peer, &have, held.clone());
            assert!(due.len() <= crate::protocol::MAX_OFFER_ENTRIES);
            offered.extend(due);
        }
        assert_eq!(offered.len(), held.len());
    }

    // --- mesh-level frame dedup window ---
    #[test]
    fn seen_frames_dedups_repeats_and_evicts_oldest() {
        let mut s = SeenFrames::new(2);
        let (a, b, c) = (node(), node(), node());
        assert!(s.note((a, 1))); // first sight
        assert!(!s.note((a, 1))); // exact replay → duplicate
        assert!(s.note((a, 2))); // same origin, different msg_id → new identity
        // window now holds {(a,1),(a,2)} at cap 2; noting (b,1) evicts (a,1).
        assert!(s.note((b, 1)));
        assert!(s.note((a, 1))); // (a,1) was evicted → seen as new again
        assert!(s.note((c, 99))); // distinct origin+id → new
    }

    // --- P2 PeerLink: re-verified identity adds a path (additive, not latest-wins) ---
    #[test]
    fn register_verified_link_retains_alternate_path_additively() {
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();
        let n1 = NeighborId("conn-1".into());
        let n2 = NeighborId("conn-2".into());

        let ch1 = net.register_verified_link(&n1, peer);
        // A second connection verifying the SAME identity ADDS a path — it no longer
        // evicts the first (relay-first / reconnect needs ≥2 live paths to a peer).
        let ch2 = net.register_verified_link(&n2, peer);

        // BOTH connections stay verified for the peer: each is a live inbound source
        // and a send/failover path. (Was: the first got dropped.)
        {
            let verified = net.verified_neighbors.lock();
            assert_eq!(verified.get(&n1), Some(&peer), "alternate path retained");
            assert_eq!(verified.get(&n2), Some(&peer));
        }
        // The reliable inbox is keyed by identity and STABLE across re-verifications: the FIRST
        // link's inbox stays canonical, so the app's original inbound pump is never orphaned. A
        // re-verify (reconnect, or the discarded relay→direct upgrade Link) reuses it — its own
        // returned rx detaches. Inbound from EITHER connection routes to the one canonical inbox
        // (frames carry the peer identity). This is the "single stable Link" the overwrite stopgap
        // was missing — overwriting silently black-holed inbound after a maintenance re-dial (live
        // relay-chat decay). См. docs/bugs/relay-pairing-approval-gap.md.
        let mut rx1 = ch1.inbox_rx;
        assert!(
            matches!(
                rx1.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "the first link's inbox stays canonical (live), not orphaned by the re-verify"
        );
        let mut rx2 = ch2.inbox_rx;
        assert!(
            matches!(
                rx2.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "the re-verify's returned rx detaches — its sender was never wired in"
        );
    }

    // --- reflexive endpoint / NAT-class inference (P1) ---
    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn infer_reflexive_unknown_below_two_observers() {
        let mut obs = HashMap::new();
        assert_eq!(infer_reflexive(&obs).class, NatClass::Unknown);
        obs.insert(NeighborId("m1".into()), sa("203.0.113.7:5000"));
        // One observer can't distinguish cone from symmetric.
        assert_eq!(infer_reflexive(&obs).class, NatClass::Unknown);
    }

    #[test]
    fn infer_reflexive_endpoint_independent_when_observers_agree() {
        let mut obs = HashMap::new();
        obs.insert(NeighborId("m1".into()), sa("203.0.113.7:5000"));
        obs.insert(NeighborId("m2".into()), sa("203.0.113.7:5000"));
        let r = infer_reflexive(&obs);
        assert_eq!(r.class, NatClass::EndpointIndependent);
        assert_eq!(r.reflexive, Some(sa("203.0.113.7:5000")));
    }

    #[test]
    fn infer_reflexive_symmetric_when_ports_differ() {
        let mut obs = HashMap::new();
        obs.insert(NeighborId("m1".into()), sa("203.0.113.7:5000"));
        obs.insert(NeighborId("m2".into()), sa("203.0.113.7:6001"));
        let r = infer_reflexive(&obs);
        assert_eq!(r.class, NatClass::AddressDependent);
        assert_eq!(r.reflexive, None);
    }

    // --- PeerLink path selection (P2) ---
    #[test]
    fn path_set_selects_best_quality_and_dedups_by_neighbor() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let mk = |addr: &str, quality: PathQuality| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface(addr.parse().unwrap(), NatModel::Public) as InterfaceHandle,
            quality,
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(mk("10.0.0.1:1", PathQuality::Relay { hops: 2 }));
        set.add(mk("10.0.0.2:1", PathQuality::Direct));
        set.add(mk("10.0.0.3:1", PathQuality::Relay { hops: 1 }));
        // Direct beats every relay.
        assert_eq!(set.best().unwrap().quality, PathQuality::Direct);

        // Re-adding the same neighbour updates its quality (no duplicate entry).
        set.add(mk("10.0.0.2:1", PathQuality::Relay { hops: 5 }));
        assert_eq!(set.paths.len(), 3);
        // With no Direct left, the 1-hop relay wins over the 2- and 5-hop ones.
        assert_eq!(set.best().unwrap().quality, PathQuality::Relay { hops: 1 });
    }

    #[test]
    fn a_bulk_stream_opens_on_a_direct_path_only() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let mk = |addr: &str, quality: PathQuality| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface(addr.parse().unwrap(), NatModel::Public) as InterfaceHandle,
            quality,
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(mk("10.0.0.1:1", PathQuality::Relay { hops: 1 }));
        // Reached through a relay only: no bulk lane (the stream would land at the relay).
        assert!(set.bulk_candidates(false).is_empty());
        set.add(mk("10.0.0.2:1", PathQuality::Direct));
        let candidates = set.bulk_candidates(false);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].neighbor, NeighborId("10.0.0.2:1".into()));
    }

    #[test]
    fn path_set_prefers_udp_relay_over_tcp_relay_then_direct() {
        // Connection-quality ladder: transport ranks within relays — a UDP relay (rung 1) beats the
        // TCP-relay base (rung 0); direct (rung 2) beats both. transport comes from the iface kind.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let path = |addr: &str, quality: PathQuality, kind: InterfaceKind| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface_with_kind(addr.parse().unwrap(), NatModel::Public, kind)
                as InterfaceHandle,
            quality,
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        // Rung 0 base: a 1-hop relay over the TCP transport — the only path so far.
        set.add(path("10.0.0.1:1", PathQuality::Relay { hops: 1 }, InterfaceKind::Tcp));
        assert_eq!(set.best().unwrap().neighbor.0, "10.0.0.1:1");
        // Rung 1: an equal-hop relay over UDP must win (UDP transport beats the TCP-relay base).
        set.add(path("10.0.0.2:1", PathQuality::Relay { hops: 1 }, InterfaceKind::QuicOverUdp));
        assert_eq!(
            set.best().unwrap().neighbor.0,
            "10.0.0.2:1",
            "UDP relay (rung 1) beats the equal-hop TCP relay (rung 0)"
        );
        // transport dominates within relays: even a 5-hop UDP relay outranks the 1-hop TCP one — but
        // among UDP relays fewer hops still wins, so the 1-hop UDP stays best.
        set.add(path("10.0.0.3:1", PathQuality::Relay { hops: 5 }, InterfaceKind::QuicOverUdp));
        assert_eq!(set.best().unwrap().neighbor.0, "10.0.0.2:1");
        // Rung 2: direct beats every relay regardless of transport.
        set.add(path("10.0.0.4:1", PathQuality::Direct, InterfaceKind::QuicOverUdp));
        assert_eq!(set.best().unwrap().quality, PathQuality::Direct);
    }

    /// R1a #3: transport is an axis independent of topology, and QUIC wins on EVERY hop — including a
    /// DIRECT one, which the old flat `Direct => 0` rank ignored. Pure order check, no interfaces.
    #[test]
    fn path_rank_prefers_quic_on_every_hop_including_direct() {
        use InterfaceKind::{QuicOverUdp, Tcp};
        let direct_udp = path_rank_parts(PathQuality::Direct, QuicOverUdp);
        let direct_tcp = path_rank_parts(PathQuality::Direct, Tcp);
        let relay_udp_1 = path_rank_parts(PathQuality::Relay { hops: 1 }, QuicOverUdp);
        let relay_udp_5 = path_rank_parts(PathQuality::Relay { hops: 5 }, QuicOverUdp);
        let relay_tcp_1 = path_rank_parts(PathQuality::Relay { hops: 1 }, Tcp);

        // The fix: QUIC beats TCP on a direct hop (used to tie at 0).
        assert!(direct_udp < direct_tcp);
        // Preserved: a direct hop beats borrowing a relay, whatever the transport — so Direct-TCP must
        // stay strictly below Relay-UDP{1hop}, the exact collision a flat u16 could not express.
        assert!(direct_tcp < relay_udp_1);
        // Preserved: among relays the transport dominates the hop count, and fewer hops break the tie.
        assert!(relay_udp_5 < relay_tcp_1);
        assert!(relay_udp_1 < relay_udp_5);
    }

    #[test]
    fn udp_demotion_fails_back_to_direct_tcp() {
        use InterfaceKind::{QuicOverUdp, Tcp};
        // Healthy (not demoted): direct-UDP is preferred over direct-TCP (unchanged behaviour).
        let udp_ok = effective_path_rank_parts(PathQuality::Direct, QuicOverUdp, false);
        let tcp = effective_path_rank_parts(PathQuality::Direct, Tcp, false);
        assert!(udp_ok < tcp, "healthy: QUIC/UDP still wins on a direct hop");
        assert_eq!(udp_ok, path_rank_parts(PathQuality::Direct, QuicOverUdp), "no demotion = identical");

        // Demoted: direct-UDP falls BELOW direct-TCP so best() sends over the reliable TCP listener.
        let udp_demoted = effective_path_rank_parts(PathQuality::Direct, QuicOverUdp, true);
        assert!(tcp < udp_demoted, "demoted: direct-TCP listener now beats the phantom UDP path");
        // Demotion touches ONLY direct-UDP — direct-TCP and relay paths keep their normal rank.
        assert_eq!(tcp, effective_path_rank_parts(PathQuality::Direct, Tcp, true));
        assert_eq!(
            effective_path_rank_parts(PathQuality::Relay { hops: 1 }, QuicOverUdp, true),
            path_rank_parts(PathQuality::Relay { hops: 1 }, QuicOverUdp),
            "relay-UDP is not a direct hop → unaffected by the direct-UDP demotion"
        );
    }

    /// Accepting an inbound `Tcp` hop demotes the peer's UDP only when it has no DIRECT UDP path at
    /// that moment: a relay accepting a client's rung-0 TCP link has none, but a peer already reachable
    /// over direct UDP must not be pinned to TCP.
    #[test]
    fn an_inbound_tcp_hop_demotes_udp_only_without_a_direct_udp_path() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let udp = fabric.interface_with_kind(
            "10.0.0.2:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::QuicOverUdp,
        );
        let net = Network::new(fresh_signing(), vec![udp.clone() as InterfaceHandle]);
        let peer = node();

        assert!(net.should_demote_udp_for_tcp_hop(&peer), "no UDP path at all → demote");
        // A RELAYED UDP path is not the peer's own direct UDP: still demote.
        net.register_path(
            peer,
            NeighborId("10.0.0.3:1".into()),
            udp.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert!(
            net.should_demote_udp_for_tcp_hop(&peer),
            "a relayed UDP path is not a direct UDP path → still demote"
        );
        // A DIRECT UDP path means UDP is up: do not demote.
        net.register_path(
            peer,
            NeighborId("10.0.0.4:1".into()),
            udp as InterfaceHandle,
            PathQuality::Direct,
            false,
        );
        assert!(
            !net.should_demote_udp_for_tcp_hop(&peer),
            "a direct UDP path means the peer is reachable over UDP → no demotion"
        );
    }

    /// A direct UDP path that comes up after a TCP fail-back demotion clears it, so the peer climbs
    /// back onto UDP instead of staying pinned to TCP for the whole window.
    #[test]
    fn registering_a_direct_udp_path_clears_the_udp_demotion() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let udp = fabric.interface_with_kind(
            "10.0.0.2:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::QuicOverUdp,
        );
        let net = Network::new(fresh_signing(), vec![udp.clone() as InterfaceHandle]);
        let peer = node();
        net.register_path(
            peer,
            NeighborId("10.0.0.5:1".into()),
            udp.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert!(net.demote_udp_direct(&peer), "the peer had a path set to demote");
        let set = net
            .peer_paths
            .lock()
            .get(&peer)
            .cloned()
            .expect("the peer's path set");
        assert!(set.lock().udp_demoted(Instant::now()), "demoted before the direct UDP path");

        net.register_path(
            peer,
            NeighborId("10.0.0.6:1".into()),
            udp as InterfaceHandle,
            PathQuality::Direct,
            false,
        );
        assert!(
            !set.lock().udp_demoted(Instant::now()),
            "a direct UDP path clears the demotion"
        );
    }

    #[test]
    fn a_new_udp_hint_restarts_the_upgrade_until_inbound_quic_registers() {
        use crate::sim::{NatModel, SimFabric};
        use std::net::Ipv4Addr;
        let fabric = SimFabric::new();
        let tcp = fabric.interface_with_kind(
            (Ipv4Addr::LOCALHOST, 1).into(), NatModel::Public, InterfaceKind::Tcp,
        );
        let udp = fabric.interface_with_kind(
            (Ipv4Addr::LOCALHOST, 2).into(), NatModel::Public, InterfaceKind::QuicOverUdp,
        );
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();
        net.register_path(peer, NeighborId("tcp".into()), tcp, PathQuality::Direct, true);
        let before = net.udp_upgrade_key(&peer).unwrap();
        let (requests, mut receive) = mpsc::unbounded_channel();
        net.observe_direct_paths(requests);

        let endpoint = (Ipv4Addr::LOCALHOST, 3).into();
        net.remember_udp_dial_hints(peer, vec![endpoint]);
        let (notified, _, key) = receive.try_recv().expect("new address schedules an upgrade");
        assert_eq!(notified, peer);
        assert_ne!(key, before);
        assert_eq!(net.udp_upgrade_key(&peer), Some(key));
        net.remember_udp_dial_hints(peer, vec![endpoint]);
        assert_eq!(net.udp_upgrade_key(&peer), Some(key));
        assert!(matches!(receive.try_recv(), Err(mpsc::error::TryRecvError::Empty)));

        net.register_path(peer, NeighborId("quic".into()), udp, PathQuality::Direct, false);
        assert_eq!(net.udp_upgrade_key(&peer), None);
    }

    /// transport-awareness must compose with the simultaneous-open convergence tie-break, not replace
    /// it. Two direct paths of DIFFERENT transports no longer tie, so both ends pick the globally
    /// preferred QUIC one (same physical connection); two of the SAME transport still tie and fall to
    /// `initiated_locally`, exactly as before.
    #[test]
    fn transport_preference_and_simultaneous_open_tiebreak_both_converge() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let path = |addr: &str, kind: InterfaceKind, initiated_locally: bool| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface_with_kind(addr.parse().unwrap(), NatModel::Public, kind)
                as InterfaceHandle,
            quality: PathQuality::Direct,
            initiated_locally,
            server_name_epoch: 0,
        };

        // Different transports: one end dialed TCP-direct, the peer's link is UDP.
        let mut mixed = PathSet::new();
        mixed.add(path("10.0.0.2:1", InterfaceKind::QuicOverUdp, false));
        mixed.add(path("10.0.0.1:1", InterfaceKind::Tcp, true));
        // BOTH ends (prefer-true and prefer-false) pick UDP → the same physical connection, so the
        // transport preference converges them even though their `initiated_locally` sides differ.
        assert_eq!(
            mixed.best_preferring(true, &[]).unwrap().iface.kind(),
            InterfaceKind::QuicOverUdp
        );
        assert_eq!(
            mixed.best_preferring(false, &[]).unwrap().iface.kind(),
            InterfaceKind::QuicOverUdp
        );

        // Same transport: the transport no longer discriminates, so convergence falls back to the
        // initiation-side tie-break (unchanged from before the fix).
        let mut same = PathSet::new();
        same.add(path("10.0.0.3:1", InterfaceKind::QuicOverUdp, true));
        same.add(path("10.0.0.4:1", InterfaceKind::QuicOverUdp, false));
        assert!(same.best_preferring(true, &[]).unwrap().initiated_locally);
        assert!(!same.best_preferring(false, &[]).unwrap().initiated_locally);
    }

    #[test]
    fn path_set_best_preferring_picks_initiation_side_for_convergence() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let mk = |addr: &str, initiated_locally: bool| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface(addr.parse().unwrap(), NatModel::Public) as InterfaceHandle,
            quality: PathQuality::Direct,
            initiated_locally,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(mk("10.0.0.1:1", true)); // the connection we dialed
        set.add(mk("10.0.0.2:1", false)); // the connection the peer dialed (we accepted)

        // Smaller-addressed endpoint prefers its own dial; the larger prefers the
        // peer's dial → both converge on the SAME physical connection.
        assert!(set.best_preferring(true, &[]).unwrap().initiated_locally);
        assert!(!set.best_preferring(false, &[]).unwrap().initiated_locally);

        // Quality still dominates: a direct path beats a relay regardless of side.
        set.add(PeerPath {
            neighbor: NeighborId("10.0.0.3:1".into()),
            iface: fabric.interface("10.0.0.3:1".parse().unwrap(), NatModel::Public) as InterfaceHandle,
            quality: PathQuality::Relay { hops: 1 },
            initiated_locally: false,
            server_name_epoch: 0,
        });
        assert_eq!(
            set.best_preferring(false, &[]).unwrap().quality,
            PathQuality::Direct
        );
    }

    #[test]
    fn path_set_remove_drops_path_and_reveals_next_best() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let mk = |addr: &str, quality: PathQuality| PeerPath {
            neighbor: NeighborId(addr.into()),
            iface: fabric.interface(addr.parse().unwrap(), NatModel::Public) as InterfaceHandle,
            quality,
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(mk("10.0.0.1:1", PathQuality::Direct));
        set.add(mk("10.0.0.2:1", PathQuality::Relay { hops: 1 }));
        // Drop the Direct path → the relay becomes best.
        assert!(set.remove(&NeighborId("10.0.0.1:1".into())));
        assert_eq!(set.best().unwrap().quality, PathQuality::Relay { hops: 1 });
        // Removing an unknown neighbour is a no-op.
        assert!(!set.remove(&NeighborId("nope:0".into())));
        assert_eq!(set.paths.len(), 1);
    }

    /// A stub whose connection silence the test switches — the one fact path choice reads from it.
    #[derive(Debug)]
    struct SilenceInterface {
        id: crate::interface::InterfaceId,
        silent: std::sync::atomic::AtomicBool,
        heard: parking_lot::Mutex<Option<Instant>>,
    }

    #[async_trait::async_trait]
    impl Interface for SilenceInterface {
        fn id(&self) -> crate::interface::InterfaceId {
            self.id.clone()
        }
        fn kind(&self) -> crate::interface::InterfaceKind {
            crate::interface::InterfaceKind::QuicOverUdp
        }
        fn mtu(&self) -> usize {
            1200
        }
        fn bandwidth_estimate(&self) -> u64 {
            1
        }
        fn latency_estimate(&self) -> Duration {
            Duration::from_millis(1)
        }
        fn reliable(&self) -> bool {
            true
        }
        fn broadcast_capable(&self) -> bool {
            false
        }
        async fn send_frame(&self, _n: &NeighborId, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
            std::future::pending().await
        }
        async fn broadcast_frame(&self, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn path_silent(&self, _neighbor: &NeighborId) -> bool {
            self.silent.load(std::sync::atomic::Ordering::Relaxed)
        }
        fn path_last_heard(&self, _neighbor: &NeighborId) -> Option<Instant> {
            *self.heard.lock()
        }
    }

    /// The call's «path down / up» (docs/decisions/media-on-a-flaky-path.md): down only when every
    /// path is silent; up with the first packet heard, before the path-choice hysteresis ends.
    #[test]
    fn a_peer_is_down_only_when_every_path_is_silent_and_up_with_the_first_answer() {
        use std::sync::atomic::Ordering::Relaxed;
        let iface = |name: &str| {
            Arc::new(SilenceInterface {
                id: crate::interface::InterfaceId(name.into()),
                silent: false.into(),
                heard: parking_lot::Mutex::new(None),
            })
        };
        let (direct, relay) = (iface("direct"), iface("relay"));
        let path = |iface: &Arc<SilenceInterface>, neighbor: &str, quality| PeerPath {
            neighbor: NeighborId(neighbor.into()),
            iface: Arc::clone(iface) as InterfaceHandle,
            quality,
            initiated_locally: true,
            server_name_epoch: 0,
        };
        let now = Instant::now();
        let mut set = PathSet::new();
        assert_eq!(set.answering(now), None, "no path, no answer either way");

        set.add(path(&direct, "203.0.113.1:1", PathQuality::Direct));
        set.add(path(&relay, "203.0.113.2:1", PathQuality::Relay { hops: 1 }));
        assert_eq!(set.answering(now), Some(true));

        let long_ago = now - Duration::from_secs(2);
        direct.silent.store(true, Relaxed);
        *direct.heard.lock() = Some(long_ago);
        assert_eq!(set.answering(now), Some(true), "one path still answers");

        relay.silent.store(true, Relaxed);
        *relay.heard.lock() = Some(long_ago);
        assert_eq!(set.answering(now), Some(false), "every path silent, nothing heard lately");

        *direct.heard.lock() = Some(now);
        assert_eq!(
            set.answering(now),
            Some(true),
            "heard just now: up, though path choice still counts it silent"
        );
    }

    /// Live 2026-12-14: the direct path went silent for seconds while the relay delivered, and media
    /// kept going into the direct one until its idle timeout. A silent path yields to an answering
    /// relay, stays in the set, and takes its place back with the first packet that comes in.
    #[test]
    fn a_silent_direct_path_yields_to_an_answering_relay_until_it_answers_again() {
        use std::sync::atomic::Ordering::Relaxed;
        let direct = Arc::new(SilenceInterface {
            id: crate::interface::InterfaceId("direct".into()),
            silent: false.into(),
            heard: parking_lot::Mutex::new(None),
        });
        let relay = Arc::new(SilenceInterface {
            id: crate::interface::InterfaceId("relay".into()),
            silent: false.into(),
            heard: parking_lot::Mutex::new(None),
        });
        let path = |iface: &Arc<SilenceInterface>, neighbor: &str, quality| PeerPath {
            neighbor: NeighborId(neighbor.into()),
            iface: Arc::clone(iface) as InterfaceHandle,
            quality,
            initiated_locally: true,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(path(&direct, "203.0.113.1:1", PathQuality::Direct));
        set.add(path(&relay, "203.0.113.2:1", PathQuality::Relay { hops: 1 }));
        let best = |set: &PathSet| set.best_preferring(true, &[]).unwrap().neighbor.0;

        assert_eq!(best(&set), "203.0.113.1:1", "an answering direct path wins");
        direct.silent.store(true, Relaxed);
        assert_eq!(best(&set), "203.0.113.2:1", "a silent one yields to the relay");
        assert_eq!(set.paths.len(), 2, "it is not removed: its connection may come back");
        assert_eq!(set.ranked_preferring(true)[0].neighbor.0, "203.0.113.2:1");

        relay.silent.store(true, Relaxed);
        assert_eq!(best(&set), "203.0.113.1:1", "all silent: the plain ranking decides");

        relay.silent.store(false, Relaxed);
        direct.silent.store(false, Relaxed);
        assert_eq!(best(&set), "203.0.113.1:1", "answering again, the direct path is back");
    }

    /// Интерфейс, который умеет отвечать на два необязательных вопроса: адрес соединения и
    /// измеренный RTT. Отдельный от `FailingInterface` намеренно — тот отвечает `None` на оба
    /// (значения по умолчанию из трейта), и на нём нельзя отличить «проводка есть» от «её нет».
    #[derive(Debug)]
    struct FactsInterface {
        id: crate::interface::InterfaceId,
        neighbor: NeighborId,
        remote: SocketAddr,
        rtt: Duration,
    }

    #[async_trait::async_trait]
    impl Interface for FactsInterface {
        fn id(&self) -> crate::interface::InterfaceId {
            self.id.clone()
        }
        fn kind(&self) -> crate::interface::InterfaceKind {
            crate::interface::InterfaceKind::QuicOverUdp
        }
        fn mtu(&self) -> usize {
            1200
        }
        fn bandwidth_estimate(&self) -> u64 {
            1
        }
        fn latency_estimate(&self) -> Duration {
            Duration::from_millis(1)
        }
        fn reliable(&self) -> bool {
            true
        }
        fn broadcast_capable(&self) -> bool {
            false
        }
        async fn send_frame(&self, _n: &NeighborId, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
            std::future::pending().await
        }
        async fn broadcast_frame(&self, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn remote_addr(&self, neighbor: &NeighborId) -> Option<SocketAddr> {
            (neighbor == &self.neighbor).then_some(self.remote)
        }
        fn connection_rtt(&self, neighbor: &NeighborId) -> Option<Duration> {
            (neighbor == &self.neighbor).then_some(self.rtt)
        }
    }

    /// ФАКТЫ ЖИВОГО ЛИНКА БЕРУТСЯ С ЛУЧШЕГО ПУТИ, А НЕ ОТКУДА ПРИДЁТСЯ.
    ///
    /// Ради этого метод и появился: панель связи печатала «Пинг», посчитанный по
    /// presence-обмену (медиана 322 мс при 49 мс на транспорте), и «Endpoint», в котором лежал
    /// адрес УЗЛА. Теперь наверх идёт то, что измерил транспорт.
    #[test]
    fn peer_link_facts_come_from_the_best_paths_connection() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let neighbor = NeighborId("203.0.113.108:27406".into());
        // Двустековый сокет отдаёт IPv4-пира отображённым — ровно так это и приходит живьём.
        let remote: SocketAddr = "[::ffff:203.0.113.108]:27406".parse().unwrap();
        let iface = Arc::new(FactsInterface {
            id: iface_id.clone(),
            neighbor: neighbor.clone(),
            remote,
            rtt: Duration::from_millis(49),
        }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![Arc::clone(&iface)]);
        let peer = node();

        assert!(
            net.peer_link_facts(&peer).is_none(),
            "пути нет — фактов тоже нет, а не нули"
        );

        net.register_path(peer, neighbor, Arc::clone(&iface), PathQuality::Direct, true);

        let facts = net.peer_link_facts(&peer).expect("путь есть — факты обязаны быть");
        assert_eq!(
            facts.remote,
            Some("203.0.113.108:27406".parse::<SocketAddr>().unwrap()),
            "адрес соединения, развёрнутый из отображённого вида: снаружи `[::ffff:…]`              неузнаваем — разборщик IPv4 его не берёт, и поле «Сеть» уезжало в Loopback"
        );
        assert_eq!(facts.rtt, Some(Duration::from_millis(49)));

        // Отрицательная половина: интерфейс, который этих вопросов не понимает (значения по
        // умолчанию из трейта), обязан отдавать `None`, а не выдумывать ноль. Ноль миллисекунд и
        // «не мерили» — разные утверждения, и подмена одного другим уже стоила этому проекту
        // разбора.
        let silent_peer = node();
        let silent_neighbor = NeighborId("silent".into());
        let silent = Arc::new(FailingInterface { id: iface_id }) as InterfaceHandle;
        net.register_path(
            silent_peer,
            silent_neighbor,
            silent,
            PathQuality::Direct,
            true,
        );
        let silent_facts = net
            .peer_link_facts(&silent_peer)
            .expect("путь есть, просто интерфейс молчит");
        assert_eq!(silent_facts.remote, None);
        assert_eq!(silent_facts.rtt, None);
    }

    /// A path whose sends always fail — models a dead connection for failover.
    #[derive(Debug)]
    struct FailingInterface {
        id: crate::interface::InterfaceId,
    }

    #[async_trait::async_trait]
    impl Interface for FailingInterface {
        fn id(&self) -> crate::interface::InterfaceId {
            self.id.clone()
        }
        fn kind(&self) -> crate::interface::InterfaceKind {
            crate::interface::InterfaceKind::QuicOverUdp
        }
        fn mtu(&self) -> usize {
            1200
        }
        fn bandwidth_estimate(&self) -> u64 {
            1
        }
        fn latency_estimate(&self) -> std::time::Duration {
            std::time::Duration::from_millis(1)
        }
        fn reliable(&self) -> bool {
            true
        }
        fn broadcast_capable(&self) -> bool {
            false
        }
        /// What quinn reports when not one handshake packet comes back.
        async fn connect_endpoint(&self, _endpoint: &str) -> io::Result<NeighborId> {
            Err(io::Error::new(io::ErrorKind::TimedOut, "connect: timed out"))
        }
        async fn send_frame(&self, _n: &NeighborId, _f: &[u8]) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "path down"))
        }
        async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
            std::future::pending().await
        }
        async fn broadcast_frame(&self, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        async fn send_datagram(&self, _n: &NeighborId, _p: &[u8]) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "path down"))
        }
    }

    /// Stand 2026-11-08: both peers dialed each other's known address for 25 minutes, every
    /// handshake timed out, and the log said «no reachable address … (no verified announce?)» —
    /// pointing at a missing announce while the address was known and tried.
    #[tokio::test]
    async fn a_dial_whose_every_handshake_times_out_names_the_addresses_it_tried() {
        let net = Network::new(
            fresh_signing(),
            vec![Arc::new(FailingInterface { id: crate::interface::InterfaceId("silent".into()) })
                as InterfaceHandle],
        );
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let endpoint: SocketAddr = "203.0.113.7:51820".parse().unwrap();

        let error = net
            .dial_at_endpoints(peer, vec![endpoint])
            .await
            .expect_err("nothing answers");

        match &error {
            NetworkError::NoAnswer { destination, attempts } => {
                assert_eq!(*destination, peer);
                assert_eq!(attempts, "203.0.113.7:51820 connect: timed out");
            }
            other => panic!("expected NoAnswer, got {other:?}"),
        }
        assert!(!error.to_string().contains("announce"), "{error}");
    }

    /// A direct QUIC mock whose `connect_endpoint` is scripted by the endpoint string: an endpoint
    /// containing `live` connects at once, one containing `slow` or the WAN documentation address
    /// `203.0.113.7` connects after 5 s, anything else after 30 s. Only a per-attempt timeout can cut
    /// the slow/dead attempts; a real LAN handshake is sub-second, so these delays stand for an
    /// unreachable foreign-network address.
    #[derive(Debug)]
    struct ScriptedConnectInterface {
        id: crate::interface::InterfaceId,
        kind: InterfaceKind,
    }

    #[async_trait::async_trait]
    impl Interface for ScriptedConnectInterface {
        fn id(&self) -> crate::interface::InterfaceId {
            self.id.clone()
        }
        fn kind(&self) -> crate::interface::InterfaceKind {
            self.kind
        }
        fn mtu(&self) -> usize {
            1200
        }
        fn bandwidth_estimate(&self) -> u64 {
            1
        }
        fn latency_estimate(&self) -> Duration {
            Duration::from_millis(1)
        }
        fn reliable(&self) -> bool {
            true
        }
        fn broadcast_capable(&self) -> bool {
            false
        }
        async fn connect_endpoint(&self, endpoint: &str) -> io::Result<NeighborId> {
            if endpoint.contains("live") {
                return Ok(NeighborId(endpoint.to_string()));
            }
            let delay = if endpoint.contains("slow") || endpoint.contains("203.0.113.7") {
                Duration::from_secs(5)
            } else {
                Duration::from_secs(30)
            };
            tokio::time::sleep(delay).await;
            Ok(NeighborId(endpoint.to_string()))
        }
        async fn send_frame(&self, _n: &NeighborId, _f: &[u8]) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "path down"))
        }
        async fn recv_frame(&self) -> io::Result<(NeighborId, Vec<u8>)> {
            std::future::pending().await
        }
        async fn broadcast_frame(&self, _f: &[u8]) -> io::Result<()> {
            Ok(())
        }
        async fn send_datagram(&self, _n: &NeighborId, _p: &[u8]) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "path down"))
        }
    }

    fn scripted_interface() -> InterfaceHandle {
        Arc::new(ScriptedConnectInterface {
            id: crate::interface::InterfaceId("scripted".into()),
            kind: InterfaceKind::QuicOverUdp,
        }) as InterfaceHandle
    }

    fn scripted_tcp_interface() -> InterfaceHandle {
        Arc::new(ScriptedConnectInterface {
            id: crate::interface::InterfaceId("scripted-tcp".into()),
            kind: InterfaceKind::Tcp,
        }) as InterfaceHandle
    }

    /// The local candidate is placed FIRST so it is actually started and in flight: a working public
    /// candidate started one `DIAL_ATTEMPT_DELAY` later must win without waiting for the dead local
    /// one (which would hold the leg for ~10 s without its short bound).
    #[tokio::test(start_paused = true)]
    async fn a_dead_local_candidate_does_not_delay_a_working_public_one() {
        let iface = scripted_interface();
        let mut candidates: VecDeque<(InterfaceHandle, String, Option<Duration>)> = VecDeque::from([
            (
                Arc::clone(&iface),
                "10.0.0.9:51820 dead-private".to_string(),
                Some(LOCAL_DIAL_TIMEOUT),
            ),
            (
                Arc::clone(&iface),
                "203.0.113.7:51820 live-public".to_string(),
                None,
            ),
        ]);
        let mut failures = Vec::new();
        let start = tokio::time::Instant::now();

        let won = race_connect(&mut candidates, &mut failures, None).await;
        let elapsed = start.elapsed();

        let (_, neighbor) = won.expect("the working public candidate wins");
        assert_eq!(neighbor, NeighborId("203.0.113.7:51820 live-public".into()));
        assert!(
            elapsed < Duration::from_secs(1),
            "the dead local candidate did not hold the race: {elapsed:?}"
        );
        assert!(failures.is_empty(), "the winner returned before any failure was recorded");
    }

    /// A private "dead" candidate ALONE under `dial_udp_direct` is bounded by
    /// `LOCAL_DIAL_TIMEOUT` (the address class picks the short deadline), not by its 30 s connect.
    #[tokio::test(start_paused = true)]
    async fn a_local_candidate_is_bounded_by_the_short_timeout() {
        let net = Network::new(fresh_signing(), vec![scripted_interface()]);
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let endpoint: SocketAddr = "10.0.0.9:51820".parse().unwrap();
        let start = tokio::time::Instant::now();

        let error = net
            .dial_udp_direct(peer, vec![endpoint])
            .await
            .expect_err("a silent private candidate cannot connect");
        let elapsed = start.elapsed();

        match &error {
            NetworkError::NoAnswer { destination, attempts } => {
                assert_eq!(*destination, peer);
                assert!(
                    attempts.contains("local candidate timed out"),
                    "the short deadline fired, not the 30 s connect: {attempts}"
                );
            }
            other => panic!("expected NoAnswer, got {other:?}"),
        }
        assert!(
            elapsed >= LOCAL_DIAL_TIMEOUT,
            "the short deadline is what cut the attempt: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the 30 s connect was cut at the short deadline, not waited out: {elapsed:?}"
        );
    }

    /// A private "dead" candidate ALONE through the TCP leg is bounded by `LOCAL_DIAL_TIMEOUT` (the
    /// address class picks the short deadline), not by its 30 s connect — the same cap the UDP leg
    /// gets. Proves `dial_over_tcp_listeners` applies the local deadline.
    #[tokio::test(start_paused = true)]
    async fn a_dead_local_tcp_listener_is_bounded_by_the_short_timeout() {
        let net = Network::new(fresh_signing(), vec![scripted_tcp_interface()]);
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let listener: SocketAddr = "10.0.0.5:8443".parse().unwrap();
        let start = tokio::time::Instant::now();

        let error = net
            .dial_over_tcp_listeners(peer, vec![listener])
            .await
            .expect_err("a silent private listener cannot connect");
        let elapsed = start.elapsed();

        match &error {
            NetworkError::NoAnswer { destination, attempts } => {
                assert_eq!(*destination, peer);
                assert!(
                    attempts.contains("local candidate timed out"),
                    "the short deadline fired, not the 30 s connect: {attempts}"
                );
            }
            other => panic!("expected NoAnswer, got {other:?}"),
        }
        assert!(
            elapsed >= LOCAL_DIAL_TIMEOUT,
            "the short deadline is what cut the attempt: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "the 30 s connect was cut at the short deadline, not waited out: {elapsed:?}"
        );
    }

    /// A dead public TCP listener listed BEFORE a working local one does not hide the local: the race
    /// starts the local after one `DIAL_ATTEMPT_DELAY` and its connect wins immediately. Tested at the
    /// `race_connect` level (the same level as the UDP race test) because the identity challenge that
    /// `dial_over_tcp_listeners` runs after a connect cannot be completed by the mock; the two
    /// candidates carry the exact deadlines the plural method builds (public `None`, local capped).
    #[tokio::test(start_paused = true)]
    async fn tcp_dial_races_a_working_local_past_a_dead_public_listener() {
        let iface = scripted_tcp_interface();
        let mut candidates: VecDeque<(InterfaceHandle, String, Option<Duration>)> = VecDeque::from([
            (
                Arc::clone(&iface),
                "198.51.100.9:8443".to_string(),
                None,
            ),
            (
                Arc::clone(&iface),
                "10.0.0.5:8443 live".to_string(),
                Some(LOCAL_DIAL_TIMEOUT),
            ),
        ]);
        let mut failures = Vec::new();
        let start = tokio::time::Instant::now();

        let won = race_connect(&mut candidates, &mut failures, None).await;
        let elapsed = start.elapsed();

        let (_, neighbor) = won.expect("the working local listener wins");
        assert_eq!(neighbor, NeighborId("10.0.0.5:8443 live".into()));
        assert!(
            elapsed < Duration::from_secs(1),
            "the dead public listener (30 s) did not hold the race: {elapsed:?}"
        );
        assert!(failures.is_empty(), "the winner returned before the dead public failed");
    }

    /// A direct path whose remote is local-class is never written to the warm-rejoin snapshot; a
    /// public remote on the same peer still is.
    #[test]
    fn snapshot_peer_book_omits_local_class_remotes() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim_iface = fabric.interface("203.0.113.7:1".parse().unwrap(), NatModel::Public);
        let net = Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]);
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());

        let local_remote = NeighborId("10.0.0.2:7".into());
        net.verified_neighbors.lock().insert(local_remote.clone(), peer);
        let _ = net.register_path(
            peer,
            local_remote,
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        assert!(
            net.snapshot_peer_book().is_empty(),
            "a path formed over a local endpoint is not persisted"
        );

        let public_remote = NeighborId("203.0.113.9:7".into());
        net.verified_neighbors.lock().insert(public_remote.clone(), peer);
        let _ = net.register_path(
            peer,
            public_remote,
            sim_iface as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        assert_eq!(
            net.snapshot_peer_book(),
            vec![(peer, "203.0.113.9:7".to_string(), InterfaceKind::QuicOverUdp)],
            "the public endpoint is still cached"
        );
    }

    /// A WAN/public candidate carries `None`: it is not cut at the local timeout, so a slow-but-live
    /// handshake (here 5 s) still succeeds.
    #[tokio::test(start_paused = true)]
    async fn a_public_candidate_keeps_the_full_timeout() {
        let iface = scripted_interface();
        let mut candidates: VecDeque<(InterfaceHandle, String, Option<Duration>)> =
            VecDeque::from([(
                iface,
                "203.0.113.7:51820 slow-public".to_string(),
                None,
            )]);
        let mut failures = Vec::new();
        let start = tokio::time::Instant::now();

        let won = race_connect(&mut candidates, &mut failures, None).await;
        let elapsed = start.elapsed();

        assert!(won.is_some(), "a public candidate has no short deadline and is not cut at 3 s");
        assert!(
            elapsed >= Duration::from_secs(5),
            "the full handshake completed rather than being cut at the local timeout: {elapsed:?}"
        );
    }

    /// A WAN/public endpoint handed straight to `dial_udp_direct` (its string carries no `slow`
    /// marker — only the real address) must carry `None`, so its 5 s connect runs in full instead of
    /// being cut at `LOCAL_DIAL_TIMEOUT`. This exercises the address-class rule end-to-end. The
    /// call still returns `Err` because the mock cannot answer the identity challenge; the assertion
    /// is about the deadline class, not the dial outcome.
    #[tokio::test(start_paused = true)]
    async fn a_wan_candidate_via_dial_udp_direct_is_not_cut_at_the_local_timeout() {
        let net = Network::new(fresh_signing(), vec![scripted_interface()]);
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let wan_endpoint: SocketAddr = "203.0.113.7:51820".parse().unwrap();
        let start = tokio::time::Instant::now();

        // The connect completes, then the identity challenge fails — `Err` is expected here.
        net.dial_udp_direct(peer, vec![wan_endpoint])
            .await
            .expect_err("the mock cannot complete the identity challenge");
        let elapsed = start.elapsed();

        assert!(
            elapsed >= Duration::from_secs(5),
            "a WAN candidate keeps the full timeout and is not cut at LOCAL_DIAL_TIMEOUT: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn link_send_fails_over_from_dead_path_to_working_path() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        // Best path (Direct) is dead; the lower-ranked Relay path works. send must
        // fail over to it and drop the dead one — relay-first silent failover.
        let dead = PeerPath {
            neighbor: NeighborId("dead:1".into()),
            iface: Arc::new(FailingInterface {
                id: crate::interface::InterfaceId("dead".into()),
            }) as InterfaceHandle,
            quality: PathQuality::Direct,
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let live_addr: SocketAddr = "10.0.0.9:1".parse().unwrap();
        let working = PeerPath {
            neighbor: NeighborId(live_addr.to_string()),
            iface: fabric.interface(live_addr, NatModel::Public) as InterfaceHandle,
            quality: PathQuality::Relay { hops: 1 },
            initiated_locally: false,
            server_name_epoch: 0,
        };
        let mut set = PathSet::new();
        set.add(dead);
        set.add(working);
        let paths = Arc::new(SyncMutex::new(set));

        let (_tx, rx) = mpsc::channel::<Vec<u8>>(1);
        let (_dtx, drx) = mpsc::channel::<Vec<u8>>(1);
        let link = Link {
            local: NodeAddress::from_pubkey(&fresh_signing().verifying_key()),
            destination: NodeAddress::from_pubkey(&fresh_signing().verifying_key()),
            paths: Arc::clone(&paths),
            inbox: AsyncMutex::new(rx),
            datagram_inbox: AsyncMutex::new(drx),
        };

        link.send(b"hello").await.expect("failover to working path");
        let guard = paths.lock();
        assert_eq!(guard.paths.len(), 1, "dead path dropped");
        assert_eq!(guard.best().unwrap().quality, PathQuality::Relay { hops: 1 });
    }

    /// Losing a DIRECT connection to a peer still routable through a live relay neighbour is not
    /// «peer down»: the app would drop the session while the peer's frames arrive through the relay
    /// (stand 2026-10-14, a pinned relay refusing the contact's direct dials every few seconds).
    #[test]
    fn a_peer_still_routed_through_a_live_neighbour_is_not_reported_down() {
        let net = Network::new(fresh_signing(), vec![]);
        let (relay, peer) = (node(), node());
        let (relay_neighbor, direct_neighbor) = (NeighborId("relay-conn".into()), NeighborId("direct-conn".into()));
        let iface = Arc::new(FailingInterface { id: crate::interface::InterfaceId("if".into()) }) as InterfaceHandle;
        net.verified_neighbors.lock().insert(relay_neighbor.clone(), relay);
        net.register_path(peer, direct_neighbor.clone(), iface.clone(), PathQuality::Direct, false);
        net.path_table.update(
            peer,
            crate::interface::InterfaceId("if".into()),
            relay_neighbor,
            1,
            Duration::from_secs(300),
            Instant::now(),
        );

        net.prune_path(&direct_neighbor);
        assert_eq!(net.try_recv_peer_down(), None, "routed through the relay — not down");

        // With no route left it is down, as before.
        let lonely = node();
        let lonely_neighbor = NeighborId("lonely-conn".into());
        net.register_path(lonely, lonely_neighbor.clone(), iface, PathQuality::Direct, false);
        net.prune_path(&lonely_neighbor);
        assert_eq!(net.try_recv_peer_down(), Some(lonely));
    }

    #[test]
    fn prune_path_sweeps_a_dead_relay_neighbour_out_of_every_relayed_pathset() {
        // Regression: a relay neighbour is the next-hop for MANY destinations. When it dies,
        // prune_path must remove it from EVERY peer's PathSet — not only its own identity's —
        // otherwise a stale relayed path lingers and best()/send_failover keep sending into the dead
        // connection (the post-churn "chat silently stops crossing the relay" bug). See
        // docs/bugs/relay-pairing-approval-gap.md.
        let net = Network::new(fresh_signing(), vec![]);
        let relay_addr = node();
        let b = node();
        let relay_neighbor = NeighborId("relay-conn".into());
        let iface = Arc::new(FailingInterface {
            id: crate::interface::InterfaceId("relay-if".into()),
        }) as InterfaceHandle;
        // The relay is a verified neighbour: a DIRECT path to its own identity AND a RELAY path that
        // routes B over it (the fan-out a real relay has).
        net.verified_neighbors
            .lock()
            .insert(relay_neighbor.clone(), relay_addr);
        net.register_path(
            relay_addr,
            relay_neighbor.clone(),
            iface.clone(),
            PathQuality::Direct,
            false,
        );
        net.register_path(
            b,
            relay_neighbor.clone(),
            iface.clone(),
            PathQuality::Relay { hops: 1 },
            false,
        );
        // The relay also holds a cost-1 routing-table entry for B via this neighbour (one intermediary) — the
        // thing decide_data_forward actually routes by. It too must be cleared on prune.
        net.path_table.update(
            b,
            crate::interface::InterfaceId("relay-if".into()),
            relay_neighbor.clone(),
            1,
            Duration::from_secs(300),
            Instant::now(),
        );

        net.prune_path(&relay_neighbor);

        // The routing-table route to B over the dead neighbour is gone (else decide_data_forward
        // keeps forwarding into the dead connection).
        assert!(
            net.path_table.lookup(&b, Instant::now()).is_none(),
            "stale path_table route via the dead neighbour must be cleared"
        );

        // B's only path was over the dead relay neighbour → it must be swept (pre-fix it lingered,
        // because prune only touched the neighbour's OWN identity's PathSet).
        let b_reachable = net
            .peer_paths
            .lock()
            .get(&b)
            .map(|s| s.lock().best().is_some())
            .unwrap_or(false);
        assert!(
            !b_reachable,
            "stale relayed path via the dead relay neighbour must be swept from B's PathSet"
        );
        // And B is surfaced as fully unreachable so the app tears down stale session state.
        let mut downed = std::collections::HashSet::new();
        while let Some(p) = net.try_recv_peer_down() {
            downed.insert(p);
        }
        assert!(
            downed.contains(&b),
            "B lost its last path → must be surfaced as peer_down"
        );
    }

    #[tokio::test]
    async fn relay_path_up_signals_event_driven_upgrade() {
        // A peer that becomes reachable ONLY over a relay must be signalled for an IMMEDIATE
        // punch-upgrade (event-driven), so direct comes up without waiting for the reconcile timer.
        // A DIRECT link is already the goal and must NOT signal. См. mesh-hole-punching.md.
        let net = Network::new(fresh_signing(), vec![]);
        let relay_peer = node();
        let direct_peer = node();
        let iface = Arc::new(FailingInterface {
            id: crate::interface::InterfaceId("if".into()),
        }) as InterfaceHandle;

        net.register_path(
            relay_peer,
            NeighborId("relay-conn".into()),
            iface.clone(),
            PathQuality::Relay { hops: 1 },
            false,
        );
        net.register_path(
            direct_peer,
            NeighborId("direct-conn".into()),
            iface.clone(),
            PathQuality::Direct,
            true,
        );

        assert_eq!(
            net.next_relay_upgrade().await,
            Some(relay_peer),
            "a relay-only peer must be signalled for a fast punch-upgrade"
        );
        // The direct peer never enqueues — the next recv must block (time out), not yield it.
        let next = tokio::time::timeout(Duration::from_millis(50), net.next_relay_upgrade()).await;
        assert!(next.is_err(), "a direct link must not enqueue an upgrade signal");
    }

    #[test]
    fn a_fresh_beacon_is_dialled_before_the_ports_the_peer_has_already_lost() {
        // `dial` стартует адреса ПО ПОРЯДКУ. Пока сюда писали `push`, свежий адрес пира оказывался
        // ПОСЛЕДНИМ — за очередью отображений, которые пир потерял при прошлых перезапусках, и тогда
        // каждое из них надо было дождаться по таймауту. Живой замер 2026-08-29: 130 с на попытку,
        // восстановление пары от 25 с до 11 минут. Теперь попытки перекрываются (`race_connect`), и
        // мёртвый адрес стоит 250 мс, но старт первым по-прежнему решает, кто выиграет.
        //
        // Без правки падает: свежий адрес стоит в хвосте.
        let a: SocketAddr = "203.0.113.10:1000".parse().unwrap();
        let b: SocketAddr = "203.0.113.10:2000".parse().unwrap();
        let fresh: SocketAddr = "203.0.113.10:3000".parse().unwrap();

        let mut known = vec![a, b];
        merge_rendezvous_endpoints(&mut known, vec![fresh]);
        assert_eq!(
            known.first(),
            Some(&fresh),
            "адрес из свежего маячка обязан пробоваться первым, а не после мёртвых"
        );
        assert!(known.contains(&a) && known.contains(&b), "прежние адреса не выбрасываются совсем");

        // Порядок внутри свежего набора сохраняется.
        let x: SocketAddr = "203.0.113.10:4000".parse().unwrap();
        let y: SocketAddr = "203.0.113.10:5000".parse().unwrap();
        merge_rendezvous_endpoints(&mut known, vec![x, y]);
        assert_eq!(&known[..2], &[x, y][..], "набор ложится в начало в своём порядке");

        // Уже известный адрес не задваивается, а поднимается наверх.
        merge_rendezvous_endpoints(&mut known, vec![a]);
        assert_eq!(known.first(), Some(&a));
        assert_eq!(known.iter().filter(|addr| **addr == a).count(), 1, "без дублей");

        // И список не растёт без предела: у пира за NAT порт меняется КАЖДЫЙ перезапуск.
        for port in 6000..6100u16 {
            let addr: SocketAddr = format!("203.0.113.10:{port}").parse().unwrap();
            merge_rendezvous_endpoints(&mut known, vec![addr]);
        }
        assert_eq!(
            known.len(),
            MAX_PEER_ADVERTISED_ADDRESSES,
            "длина списка — это время до соединения, и она обязана быть ограничена"
        );
    }

    /// ВХОДЯЩЕЕ СОЕДИНЕНИЕ ОТ САМОГО ПИРА — НЕ РЕЛЕЙ.
    ///
    /// Живой прогон 2026-08-31 показывал `link=online_via_relay relay_hops=1` в сети, где релея
    /// нет вовсе: `rendezvous/dial outcome: Dialed { …, relay_bundle: None }`, один удалённый
    /// адрес на весь звонок, третьего узла не существует. Единица приезжала из заглушки —
    /// `PathQuality::Relay { hops: 1 }` ставился всякий раз, когда кадр приходил от отправителя,
    /// для которого у нас ещё нет своего пути. То есть «мы этого не набирали» читалось как
    /// «пришло через посредника».
    ///
    /// Проверка падает без правки: получается `Relay { hops: 1 }`.
    #[tokio::test]
    async fn an_inbound_connection_from_the_peer_itself_is_direct_not_a_one_hop_relay() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let peer = node();
        let neighbor = NeighborId("peer-inbound-conn".into());

        // Сосед проверен, и его личность — ЭТО и есть отправитель.
        net.verified_neighbors.lock().insert(neighbor.clone(), peer);

        net.handle_data(
            DataFrame::origin(peer, net.local_address, b"hello".to_vec()),
            &neighbor,
            &iface,
        )
        .await;

        assert_eq!(
            net.peer_link_quality(&peer),
            Some(LinkQuality::Direct),
            "кадр пришёл прямо от пира по его же соединению — посредника между нами нет"
        );
        // Вторая половина цены ярлыка: релейный путь заводит сторож живости, прямому не нужный.
        assert!(
            net.peer_last_seen.lock().get(&peer).is_none(),
            "прямому пути не положен релейный отсчёт смерти"
        );
    }

    /// Отрицательная половина: если отправитель — НЕ тот, с кем мы соединены, между нами
    /// действительно кто-то есть, и ветка обязана продолжать называть это релеем.
    #[tokio::test]
    async fn an_origin_behind_the_neighbour_is_still_a_relay() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let relay = node();
        let origin = node();
        let neighbor = NeighborId("relay-conn".into());

        // Сосед проверен, но его личность — релей, а кадр пришёл ОТ ДРУГОГО узла.
        net.verified_neighbors.lock().insert(neighbor.clone(), relay);

        net.handle_data(
            DataFrame::origin(origin, net.local_address, b"hello".to_vec()),
            &neighbor,
            &iface,
        )
        .await;

        assert_eq!(
            net.peer_link_quality(&origin),
            Some(LinkQuality::Relay { hops: 1 }),
            "отправитель за соседом — это и есть релейный путь"
        );
    }

    #[tokio::test]
    async fn cost_zero_route_is_direct_not_a_zero_hop_relay() {
        // Живой прогон 2026-08-29 показывал `link=online_via_relay relay_hops=0` — вердикт,
        // противоречащий себе: связь через релей, в которой нет ни одного релейного прыжка.
        //
        // Источник — запись таблицы путей с `cost = 0`. По её собственному определению это ПРЯМОЙ
        // сосед (объявление приходит с hop_count = 0 только от самого отправителя), и
        // `dial_multihop` попадает на неё штатно: исходящий дозвон не прошёл, а ВХОДЯЩЕЕ
        // проверенное соединение с тем же узлом есть. Переиспользовать его правильно — назвать
        // релеем нет.
        //
        // Проверка падает без правки: получается `Relay { hops: 0 }`.
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface]);
        let peer = node();
        let neighbor = NeighborId("peer-inbound-conn".into());

        // Объявление, услышанное НАПРЯМУЮ от назначения.
        net.path_table.update(
            peer,
            iface_id,
            neighbor.clone(),
            0,
            Duration::from_secs(300),
            Instant::now(),
        );
        net.verified_neighbors.lock().insert(neighbor, peer);

        let link = net.dial_multihop(peer).expect("маршрут по проверенному соседу должен строиться");
        drop(link);

        assert_eq!(
            net.peer_link_quality(&peer),
            Some(LinkQuality::Direct),
            "cost = 0 — прямой сосед; Relay {{ hops: 0 }} обещает посредника, которого нет"
        );
        // И вторая половина цены ярлыка: релейный путь заводит сторож живости, который прямому
        // не нужен (register_path сеет peer_last_seen только для релея).
        assert!(
            net.peer_last_seen.lock().get(&peer).is_none(),
            "прямому пути не положен релейный отсчёт смерти"
        );
    }

    /// Live 2026-09-24: a two-node pair (no third node anywhere) sat at `online_via_relay
    /// relay_hops=1`. The route to the neighbour's own identity was in the table at cost 1 (the
    /// per-frame liveness seed), `dial_multihop` turned that into `Relay { hops: 1 }`, and
    /// `PathSet::add` let it overwrite the Direct path over the SAME neighbour. The next hop being
    /// the destination is what makes a path direct — whatever number the table carries.
    #[tokio::test]
    async fn the_route_to_a_neighbours_own_identity_stays_direct_whatever_its_cost() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let peer = node();
        let neighbor = NeighborId("peer-conn".into());
        net.verified_neighbors.lock().insert(neighbor.clone(), peer);
        net.register_path(peer, neighbor.clone(), iface, PathQuality::Direct, true);
        net.path_table.update(
            peer,
            iface_id,
            neighbor,
            1,
            Duration::from_secs(300),
            Instant::now(),
        );

        drop(net.dial_multihop(peer).expect("route over a verified neighbour"));

        assert_eq!(
            net.peer_link_quality(&peer),
            Some(LinkQuality::Direct),
            "the next hop IS the peer: there is no relay to count"
        );
    }

    /// Negative half: when the next hop is someone else, the same call must still say relay —
    /// otherwise the test above could pass by calling everything direct.
    #[tokio::test]
    async fn a_destination_behind_another_neighbour_is_still_a_relay() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface]);
        let (peer, relay) = (node(), node());
        let relay_neighbor = NeighborId("relay-conn".into());
        net.verified_neighbors.lock().insert(relay_neighbor.clone(), relay);
        // Even a cost-0 claim cannot make a path through someone else direct.
        net.path_table.update(
            peer,
            iface_id,
            relay_neighbor,
            0,
            Duration::from_secs(300),
            Instant::now(),
        );

        drop(net.dial_multihop(peer).expect("route over a verified neighbour"));

        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Relay { hops: 1 }));
    }

    /// V-07: a PathReply is taken only for a request we sent or relayed, for the same target. An
    /// unasked one (or one naming another target) writes no route.
    #[tokio::test]
    async fn an_unasked_path_reply_writes_no_route() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let neighbor_conn = NeighborId("n-conn".into());
        net.verified_neighbors.lock().insert(neighbor_conn.clone(), node());
        let origin = net.local_address;
        let (asked, other) = (node(), node());

        net.handle_path_reply(PathReplyFrame { origin, target: asked, nonce: 7, cost: 1 }, &neighbor_conn, &iface)
            .await;
        assert!(net.path_table.lookup(&asked, Instant::now()).is_none(), "no request behind it");

        net.note_pending_path_request(origin, 7, asked);
        net.handle_path_reply(PathReplyFrame { origin, target: other, nonce: 7, cost: 1 }, &neighbor_conn, &iface)
            .await;
        assert!(net.path_table.lookup(&other, Instant::now()).is_none(), "another target under our nonce");

        net.handle_path_reply(PathReplyFrame { origin, target: asked, nonce: 7, cost: 1 }, &neighbor_conn, &iface)
            .await;
        assert!(net.path_table.lookup(&asked, Instant::now()).is_some(), "the asked one is taken");
    }

    /// V-07: an announce past its own (capped) TTL is not taken; an older one does not overwrite a
    /// newer record; a verified neighbour that is someone else cannot hand over an announce at hop 0
    /// (that would pass for the peer's direct link).
    #[tokio::test]
    async fn announces_must_be_fresh_ordered_and_hop_zero_only_from_the_peer() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let peer_key = fresh_signing();
        let peer = NodeAddress::from_pubkey(&peer_key.verifying_key());
        let other_conn = NeighborId("other-conn".into());
        net.verified_neighbors.lock().insert(other_conn.clone(), node());
        let now = current_unix_ms();
        let a1: SocketAddr = "198.51.100.1:1".parse().unwrap();
        let a2: SocketAddr = "198.51.100.2:1".parse().unwrap();

        let stale = Announce::sign_new(&peer_key, vec![a1], now - 400_000, 300);
        net.handle_announce(stale, &iface, &other_conn).await.unwrap();
        assert!(net.peer_book.lock().get(&peer).is_none(), "past its TTL");
        let long_claim = Announce::sign_new(&peer_key, vec![a1], now - 700_000, u32::MAX);
        net.handle_announce(long_claim, &iface, &other_conn).await.unwrap();
        assert!(net.peer_book.lock().get(&peer).is_none(), "its TTL is capped");

        let newer = Announce::sign_new(&peer_key, vec![a2], now, 300);
        net.handle_announce(newer, &iface, &other_conn).await.unwrap();
        let older = Announce::sign_new(&peer_key, vec![a1], now - 10_000, 300);
        net.handle_announce(older, &iface, &other_conn).await.unwrap();
        let record = net.peer_book.lock().get(&peer).cloned().unwrap();
        assert_eq!(record.advertised_addresses, vec![a2], "an older announce does not overwrite");
        assert!(!record.heard_direct, "handed over by someone else");
        assert_eq!(net.path_table.lookup(&peer, Instant::now()).unwrap().cost, 1, "not a direct route");
    }

    /// Path discovery files routes in the table's own unit, "0 = direct neighbor": a reply from the
    /// target itself is cost 0; a reply from an intermediary adds that intermediary. It used to add
    /// one unconditionally, filing every neighbour-target as one relay hop away and every
    /// discovered route one hop longer than it is.
    #[tokio::test]
    async fn a_path_reply_from_the_target_itself_is_a_direct_route() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let (target, relay) = (node(), node());
        let target_conn = NeighborId("target-conn".into());
        let relay_conn = NeighborId("relay-conn".into());
        net.verified_neighbors.lock().insert(target_conn.clone(), target);
        net.verified_neighbors.lock().insert(relay_conn.clone(), relay);
        let origin = net.local_address;
        let far = node();
        net.note_pending_path_request(origin, 1, target);
        net.note_pending_path_request(origin, 2, far);

        net.handle_path_reply(
            PathReplyFrame { origin, target, nonce: 1, cost: 0 },
            &target_conn,
            &iface,
        )
        .await;
        assert_eq!(net.path_table.lookup(&target, Instant::now()).unwrap().cost, 0);

        // Negative half: the same cost-0 reply from an intermediary is one hop further.
        net.handle_path_reply(
            PathReplyFrame { origin, target: far, nonce: 2, cost: 0 },
            &relay_conn,
            &iface,
        )
        .await;
        assert_eq!(net.path_table.lookup(&far, Instant::now()).unwrap().cost, 1);
    }

    /// The reverse route a PathRequest leaves behind, same unit: straight from its origin → 0,
    /// relayed once on the way (one hop_limit spent) → 1.
    #[tokio::test]
    async fn a_path_request_straight_from_its_origin_leaves_a_direct_reverse_route() {
        let iface_id = crate::interface::InterfaceId("if".into());
        let iface = Arc::new(FailingInterface { id: iface_id.clone() }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let (near_key, far_key) = (fresh_signing(), fresh_signing());
        let near = NodeAddress::from_pubkey(&near_key.verifying_key());
        let far = NodeAddress::from_pubkey(&far_key.verifying_key());
        let conn = NeighborId("near-conn".into());
        net.verified_neighbors.lock().insert(conn.clone(), near);
        let target = node(); // unknown to us — no reply, just the reverse route

        net.handle_path_request(signed_path_request(&near_key, target, 1, PATH_REQUEST_DEFAULT_HOP_LIMIT), &conn, &iface)
            .await;
        assert_eq!(net.path_table.lookup(&near, Instant::now()).unwrap().cost, 0);

        net.handle_path_request(signed_path_request(&far_key, target, 2, PATH_REQUEST_DEFAULT_HOP_LIMIT - 1), &conn, &iface)
            .await;
        assert_eq!(net.path_table.lookup(&far, Instant::now()).unwrap().cost, 1);
    }

    fn signed_path_request(origin_key: &SigningKey, target: NodeAddress, nonce: u64, hop_limit: u8) -> PathRequestFrame {
        let mut request = PathRequestFrame {
            origin: NodeAddress::from_pubkey(&origin_key.verifying_key()),
            target,
            nonce,
            hop_limit,
            signature: Vec::new(),
        };
        request.sign(origin_key);
        request
    }

    /// V-07: a verified neighbour cannot make itself the way to a node by naming it the origin of a
    /// request that node never sent — no reverse route, no re-broadcast; nor by re-signing it.
    #[tokio::test]
    async fn a_path_request_its_origin_did_not_sign_leaves_no_route() {
        let iface = Arc::new(FailingInterface { id: crate::interface::InterfaceId("if".into()) }) as InterfaceHandle;
        let net = Network::new(fresh_signing(), vec![iface.clone()]);
        let liar_key = fresh_signing();
        let conn = NeighborId("liar-conn".into());
        net.verified_neighbors.lock().insert(conn.clone(), NodeAddress::from_pubkey(&liar_key.verifying_key()));
        let victim = node();
        let target = node();

        let unsigned = PathRequestFrame { origin: victim, target, nonce: 1, hop_limit: 2, signature: Vec::new() };
        net.handle_path_request(unsigned, &conn, &iface).await;
        let mut resigned = PathRequestFrame { origin: victim, target, nonce: 2, hop_limit: 2, signature: Vec::new() };
        resigned.sign(&liar_key);
        net.handle_path_request(resigned, &conn, &iface).await;
        assert!(net.path_table.lookup(&victim, Instant::now()).is_none(), "no route to a node that did not ask");
        assert!(net.pending_path_requests.lock().is_empty(), "and nothing relayed on its behalf");
    }

    #[tokio::test]
    async fn losing_direct_with_relay_fallback_resignals_upgrade() {
        // When a DIRECT link drops but the peer still has a relay path, prune_path must signal a fast
        // re-punch (the direct→relay→direct cycle) — not leave the re-upgrade to the reconcile timer.
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();
        let relay_neighbor = NeighborId("relay-conn".into());
        let direct_neighbor = NeighborId("direct-conn".into());
        let iface = Arc::new(FailingInterface {
            id: crate::interface::InterfaceId("if".into()),
        }) as InterfaceHandle;

        // Reachable both over a relay and directly.
        net.register_path(
            peer,
            relay_neighbor,
            iface.clone(),
            PathQuality::Relay { hops: 1 },
            false,
        );
        // Drain the unreachable→relay signal from that first registration …
        assert_eq!(net.next_relay_upgrade().await, Some(peer));
        net.register_path(peer, direct_neighbor.clone(), iface.clone(), PathQuality::Direct, true);
        net.verified_neighbors.lock().insert(direct_neighbor.clone(), peer);

        // The direct connection dies → still relay-reachable, and re-signalled for a fast re-punch.
        net.prune_path(&direct_neighbor);
        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Relay { hops: 1 }));
        let resignalled =
            tokio::time::timeout(Duration::from_millis(50), net.next_relay_upgrade()).await;
        assert_eq!(
            resignalled.ok().flatten(),
            Some(peer),
            "dropping direct while a relay remains must re-signal a punch-upgrade"
        );
    }

    #[tokio::test]
    async fn verifying_a_neighbour_wakes_the_autonat_loop() {
        // Event-driven AutoNAT (Phase B): a freshly verified neighbour wakes the self-reachability
        // loop so it confirms our WAN endpoint immediately, instead of waiting up to a full announce
        // interval (the ~36 s first-confirm latency the live run showed). The periodic loop stays the
        // backstop. Mirrors the event-driven relay→direct punch signal.
        let net = Network::new(fresh_signing(), vec![]);
        // Nothing verified yet → no wake pending.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), net.autonat_triggered())
                .await
                .is_err(),
            "no wake before any neighbour is verified"
        );
        // A neighbour gets verified → the loop is woken.
        let _ = net.register_verified_link(&NeighborId("verifier-conn".into()), node());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), net.autonat_triggered())
                .await
                .is_ok(),
            "verifying a neighbour must wake the AutoNAT loop"
        );
    }

    /// Two dials to one peer started together end in ONE direct connection: the second waits for the
    /// first and takes its connection (stand 2026-12-21: after every network change the dying
    /// connection's redial and the network-moved sweep each opened one).
    #[tokio::test]
    async fn two_dials_at_once_open_one_connection() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let (a_pub, b_pub) = (a_key.verifying_key(), b_key.verifying_key());
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        a.start();
        b.start();
        let b_node = b.local_address();
        let (first, second) = tokio::join!(a.dial(b_node), a.dial(b_node));
        first.expect("the first dial");
        second.expect("the second dial");
        let direct = a
            .peer_paths
            .lock()
            .get(&b_node)
            .map(|set| set.lock().paths.iter().filter(|path| path.quality == PathQuality::Direct).count())
            .unwrap_or(0);
        assert_eq!(direct, 1, "two dials at once kept one direct connection");
        assert!(a.dial_turns.lock().is_empty(), "the turn goes once nobody holds it");
    }

    /// The rendezvous beacon's addresses are dialed by `dial_udp_direct`, and that went past the turn
    /// `dial` takes: the PC still opened three connections to the laptop at once after the turn went
    /// in (stand 2026-12-21, each race ~7 s, each kept). Both ways in now share one turn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_beacon_dial_and_a_dial_at_once_open_one_connection() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let (a_pub, b_pub) = (a_key.verifying_key(), b_key.verifying_key());
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        a.start();
        b.start();
        let b_node = b.local_address();
        let (dialed, beacon, again) =
            tokio::join!(a.dial(b_node), a.dial_udp_direct(b_node, vec![b_addr]), a.dial_udp_direct(b_node, vec![b_addr]));
        dialed.expect("the dial");
        beacon.expect("the beacon's dial");
        again.expect("the beacon's dial again");
        let direct = a
            .peer_paths
            .lock()
            .get(&b_node)
            .map(|set| set.lock().paths.iter().filter(|path| path.quality == PathQuality::Direct).count())
            .unwrap_or(0);
        assert_eq!(direct, 1, "three dials at once kept one direct connection");
        assert!(a.dial_turns.lock().is_empty(), "the turn goes once nobody holds it");
    }

    #[test]
    fn dial_coalesces_onto_a_live_verified_direct_connection() {
        // Connection coalescing (#61): a re-dial to a peer we already hold a LIVE verified DIRECT
        // connection to reuses it (no duplicate connection). Once that connection dies (pruned from
        // verified_neighbors) or only a relay path remains, reuse declines so a fresh dial proceeds.
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();
        let neighbor = NeighborId("direct-conn".into());
        let iface = Arc::new(FailingInterface {
            id: crate::interface::InterfaceId("if".into()),
        }) as InterfaceHandle;

        // No path at all → nothing to reuse.
        assert!(net.reuse_live_direct_link(peer).is_none());

        // A DIRECT path whose neighbour is verified → reuse it.
        net.register_path(peer, neighbor.clone(), iface.clone(), PathQuality::Direct, true);
        net.verified_neighbors.lock().insert(neighbor.clone(), peer);
        let reused = net.reuse_live_direct_link(peer);
        assert!(
            reused.is_some(),
            "a live verified direct connection must be reused (coalesced)"
        );
        assert_eq!(reused.unwrap().destination, peer);

        // Neighbour pruned from verified (connection died) → don't reuse; a fresh dial proceeds.
        net.verified_neighbors.lock().remove(&neighbor);
        assert!(
            net.reuse_live_direct_link(peer).is_none(),
            "a dead (unverified) connection must not be reused"
        );

        // Only a RELAY path (no direct) → don't reuse (relay-only peers dial via multi-hop).
        net.verified_neighbors.lock().insert(neighbor.clone(), peer);
        net.peer_paths.lock().get(&peer).unwrap().lock().paths.clear();
        net.register_path(
            peer,
            neighbor.clone(),
            iface.clone(),
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert!(
            net.reuse_live_direct_link(peer).is_none(),
            "a relay-only path is not a direct connection to coalesce onto"
        );
    }

    #[test]
    fn peer_link_quality_reports_none_then_relay_then_direct() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim_iface = fabric.interface("10.0.0.1:1".parse().unwrap(), NatModel::Public);
        let net = Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]);
        let peer = node();
        // No path yet → None (honest "cannot reach" vs binary has_link).
        assert_eq!(net.peer_link_quality(&peer), None);
        // A relay path → Relay { hops }.
        let n1 = NeighborId("10.0.0.2:1".into());
        net.verified_neighbors.lock().insert(n1.clone(), peer);
        let _ = net.register_path(
            peer,
            n1,
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 2 },
            false,
        );
        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Relay { hops: 2 }));
        // A direct path is better → Direct wins (mirrors PathSet::best ranking).
        let n2 = NeighborId("10.0.0.3:1".into());
        net.verified_neighbors.lock().insert(n2.clone(), peer);
        let _ = net.register_path(
            peer,
            n2,
            sim_iface as InterfaceHandle,
            PathQuality::Direct,
            false,
        );
        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Direct));
    }

    #[test]
    fn peer_best_transport_climbs_tcp_to_udp_at_equal_quality() {
        // R1a connection-quality ladder: the transport climb's target state. A peer reached over a
        // 1-hop TCP relay (rung 0) and an equal-hop UDP relay (rung 1) keeps the SAME LinkQuality
        // (`Relay { hops: 1 }`) — so only `peer_best_transport` can see the climb (TCP→UDP). This pins
        // the behaviour the climber must produce. See docs/decisions/connection-quality-ladder.md.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let tcp_iface = fabric.interface_with_kind(
            "10.0.0.2:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::Tcp,
        );
        let udp_iface = fabric.interface_with_kind(
            "10.0.0.3:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::QuicOverUdp,
        );
        let net = Network::new(
            fresh_signing(),
            vec![
                tcp_iface.clone() as InterfaceHandle,
                udp_iface.clone() as InterfaceHandle,
            ],
        );
        let peer = node();
        assert_eq!(net.peer_best_transport(&peer), None, "no path → no transport");

        // Rung 0 base: the reliable TCP hop.
        let n_tcp = NeighborId("10.0.0.2:1".into());
        net.verified_neighbors.lock().insert(n_tcp.clone(), peer);
        let _ = net.register_path(
            peer,
            n_tcp,
            tcp_iface as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert_eq!(net.peer_best_transport(&peer), Some(InterfaceKind::Tcp));
        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Relay { hops: 1 }));

        // Rung 1: the equal-hop UDP relay the climber adds — `best()` flips to UDP…
        let n_udp = NeighborId("10.0.0.3:1".into());
        net.verified_neighbors.lock().insert(n_udp.clone(), peer);
        let _ = net.register_path(
            peer,
            n_udp,
            udp_iface as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert_eq!(
            net.peer_best_transport(&peer),
            Some(InterfaceKind::QuicOverUdp),
            "UDP relay (rung 1) wins the transport climb"
        );
        // …while LinkQuality is unchanged — exactly why the transport readout was needed.
        assert_eq!(net.peer_link_quality(&peer), Some(LinkQuality::Relay { hops: 1 }));
    }

    #[test]
    fn upgrade_relay_transports_climbs_a_relayed_peer_to_the_udp_carrier() {
        // R1a transport climb: once we hold BOTH a TCP and a UDP link to relay R, a peer B reached
        // only over the TCP relay gains an equal-cost UDP relay path and best() climbs to UDP. This
        // is exactly what the dual-transport autoconnect (STEP 2b wiring) activates; until then the
        // method is a no-op (one transport link → nothing to add). See connection-quality-ladder.md.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let tcp = fabric.interface_with_kind(
            "10.0.0.9:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::Tcp,
        );
        let udp = fabric.interface_with_kind(
            "10.0.0.9:2".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::QuicOverUdp,
        );
        let net = Network::new(
            fresh_signing(),
            vec![tcp.clone() as InterfaceHandle, udp.clone() as InterfaceHandle],
        );
        let relay = node();
        let peer = node();

        // Two transport links to relay R (its Direct paths) over distinct per-transport neighbours.
        let r_tcp = NeighborId("10.0.0.5:1".into());
        let r_udp = NeighborId("10.0.0.5:2".into());
        net.verified_neighbors.lock().insert(r_tcp.clone(), relay);
        net.verified_neighbors.lock().insert(r_udp.clone(), relay);
        let _ = net.register_path(
            relay,
            r_tcp.clone(),
            tcp.clone() as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        let _ = net.register_path(relay, r_udp, udp as InterfaceHandle, PathQuality::Direct, true);

        // B is reached ONLY over the TCP relay so far (rung 0).
        let _ = net.register_path(
            peer,
            r_tcp,
            tcp as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert_eq!(net.peer_best_transport(&peer), Some(InterfaceKind::Tcp));

        // The transport climb registers the equal-cost UDP relay path → best() flips to UDP.
        net.upgrade_relay_transports();
        assert_eq!(
            net.peer_best_transport(&peer),
            Some(InterfaceKind::QuicOverUdp),
            "climbed to the UDP relay transport"
        );
        assert_eq!(
            net.peer_link_quality(&peer),
            Some(LinkQuality::Relay { hops: 1 }),
            "still a 1-hop relay — only the transport improved"
        );
    }

    #[tokio::test]
    async fn dual_carrier_autoconnect_holds_two_distinct_relay_links_and_prune_keeps_rung0() {
        // STEP 2b-2 ACTIVATION regression guard (the indivisible piece). The dual-transport autoconnect
        // dials the relay over EACH transport at its OWN endpoint via `dial_over_transport`, so the
        // two A↔R links land DISTINCT NeighborIds. Guards BOTH ways it could regress:
        //  (a) the links must NOT collapse into one Direct path (the NeighborId-collision footgun that
        //      would silently leave the climber nothing to add — both transports dialed at `:443`); and
        //  (b) pruning the UDP transport on its death must leave the TCP rung-0 base intact (the
        //      "never regress rung-0 self-heal" invariant). Builds on
        //      `upgrade_relay_transports_climbs_a_relayed_peer_to_the_udp_carrier`, but drives the REAL
        //      pinned-transport dial end-to-end. See docs/decisions/connection-quality-ladder.md.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        // Relay R answers on BOTH a TCP hop listener endpoint (`:8443`) and a native UDP endpoint
        // (`:443`) — the very split that makes the two transport links distinguishable.
        let r_tcp_addr: SocketAddr = "10.0.0.5:8443".parse().unwrap();
        let r_udp_addr: SocketAddr = "10.0.0.5:443".parse().unwrap();
        let relay = Arc::new(Network::new(
            fresh_signing(),
            vec![
                fabric.interface_with_kind(r_tcp_addr, NatModel::Public, InterfaceKind::Tcp)
                    as InterfaceHandle,
                fabric.interface_with_kind(r_udp_addr, NatModel::Public, InterfaceKind::QuicOverUdp)
                    as InterfaceHandle,
            ],
        ));
        // Client A holds both transports (dual-transport Auto), [TCP, UDP].
        let a_tcp = fabric.interface_with_kind(
            "10.0.0.1:8443".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::Tcp,
        );
        let a_udp = fabric.interface_with_kind(
            "10.0.0.1:443".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::QuicOverUdp,
        );
        let a = Arc::new(Network::new(
            fresh_signing(),
            vec![a_tcp.clone() as InterfaceHandle, a_udp.clone() as InterfaceHandle],
        ));
        relay.start();
        a.start();
        let relay_id = relay.local_address();

        // Establish BOTH A↔R links via the pinned primitive — each dialed at its OWN endpoint.
        a.dial_over_transport(relay_id, &r_tcp_addr.to_string(), InterfaceKind::Tcp)
            .await
            .expect("TCP rung-0 base link");
        a.dial_over_transport(relay_id, &r_udp_addr.to_string(), InterfaceKind::QuicOverUdp)
            .await
            .expect("UDP rung-1 additive link");

        // (a) Two DISTINCT Direct paths to the relay — NOT collapsed by a NeighborId collision.
        let relay_links: Vec<(NeighborId, InterfaceKind)> = {
            let map = a.peer_paths.lock();
            let set = map.get(&relay_id).expect("relay has paths");
            let g = set.lock();
            g.paths
                .iter()
                .map(|p| (p.neighbor.clone(), p.iface.kind()))
                .collect()
        };
        assert_eq!(
            relay_links.len(),
            2,
            "two transport links to the relay must NOT collapse (distinct NeighborIds)"
        );
        let n_tcp = relay_links
            .iter()
            .find(|(_, k)| *k == InterfaceKind::Tcp)
            .map(|(n, _)| n.clone())
            .expect("a TCP A↔R link");
        let n_udp = relay_links
            .iter()
            .find(|(_, k)| *k == InterfaceKind::QuicOverUdp)
            .map(|(n, _)| n.clone())
            .expect("a UDP A↔R link");
        assert_ne!(n_tcp, n_udp, "the two A↔R links carry distinct neighbours");

        // Peer B is reached over the TCP relay (rung 0); the climber adds the equal-cost UDP path.
        let peer = node();
        let _ = a.register_path(
            peer,
            n_tcp.clone(),
            a_tcp as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        assert_eq!(a.peer_best_transport(&peer), Some(InterfaceKind::Tcp));
        a.upgrade_relay_transports();
        assert_eq!(
            a.peer_best_transport(&peer),
            Some(InterfaceKind::QuicOverUdp),
            "climbed onto the UDP rung-1 transport"
        );

        // (b) The UDP transport dies → fail back to the TCP rung-0 base, which SURVIVES the prune.
        a.prune_path(&n_udp);
        assert_eq!(
            a.peer_best_transport(&peer),
            Some(InterfaceKind::Tcp),
            "fell back to the TCP rung-0 transport"
        );
        assert_eq!(
            a.peer_link_quality(&relay_id),
            Some(LinkQuality::Direct),
            "the relay keeps its TCP rung-0 Direct base after the UDP prune (no self-heal regression)"
        );
        assert!(
            a.verified_neighbors.lock().contains_key(&n_tcp),
            "the TCP rung-0 neighbour survives the UDP transport prune"
        );
    }

    #[test]
    fn snapshot_peer_book_keeps_direct_endpoints_skips_relay_only() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim_iface = fabric.interface("10.0.0.1:1".parse().unwrap(), NatModel::Public);
        let net = Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]);

        let direct_peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let relay_peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        // A Direct path → its neighbour's remote_addr is the dialable endpoint (SimInterface parses
        // the NeighborId as a SocketAddr). A public (documentation) address: local-class remotes are
        // intentionally omitted from the snapshot, covered by
        // `snapshot_peer_book_omits_local_class_remotes`.
        let dn = NeighborId("203.0.113.2:7".into());
        net.verified_neighbors.lock().insert(dn.clone(), direct_peer);
        let _ = net.register_path(
            direct_peer,
            dn,
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            false,
        );
        // A relay-only peer → skipped (a relay's remote_addr isn't the peer's dialable endpoint).
        let rn = NeighborId("10.0.0.3:9".into());
        net.verified_neighbors.lock().insert(rn.clone(), relay_peer);
        let _ = net.register_path(
            relay_peer,
            rn,
            sim_iface as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );

        // Only the direct peer's endpoint is captured for the warm-rejoin cache, with its transport.
        assert_eq!(
            net.snapshot_peer_book(),
            vec![(direct_peer, "203.0.113.2:7".to_string(), InterfaceKind::QuicOverUdp)]
        );
    }

    #[test]
    fn snapshot_peer_book_keeps_only_dialed_tcp_listeners() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim_iface = fabric.interface_with_kind(
            "10.0.0.1:1".parse().unwrap(),
            NatModel::Public,
            InterfaceKind::Tcp,
        );
        let net = Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]);
        let peer = NodeAddress::from_pubkey(&fresh_signing().verifying_key());

        // The peer dialed us: the observed remote address is its ephemeral client port, not its
        // listener — caching it would redial a port that is gone. Public addresses throughout:
        // local-class remotes are intentionally omitted from the snapshot, covered by
        // `snapshot_peer_book_omits_local_class_remotes`.
        let inbound = NeighborId("203.0.113.2:5555".into());
        let _ = net.register_path(
            peer,
            inbound,
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            false,
        );
        assert!(
            net.snapshot_peer_book().is_empty(),
            "an inbound TCP hop is not a warm-rejoin target"
        );

        // We dialed the peer's listener: this is the address a restart can redial.
        let outbound = NeighborId("203.0.113.3:8443".into());
        let _ = net.register_path(
            peer,
            outbound,
            sim_iface as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        assert_eq!(
            net.snapshot_peer_book(),
            vec![(peer, "203.0.113.3:8443".to_string(), InterfaceKind::Tcp)],
            "the locally dialed TCP listener is cached"
        );
    }

    #[test]
    fn path_control_rate_limit_caps_a_neighbour_within_the_window() {
        let net = Network::new(fresh_signing(), vec![]);
        let spammer = NeighborId("10.0.0.2:1".into());
        // The first MAX path-control frames are admitted; the next is dropped (same window).
        for _ in 0..PATH_CONTROL_RATE_MAX {
            assert!(net.path_control_admit(&spammer));
        }
        assert!(!net.path_control_admit(&spammer), "over budget ⇒ dropped");
        // A different neighbour has its own independent budget.
        assert!(net.path_control_admit(&NeighborId("10.0.0.3:1".into())));
    }

    #[tokio::test]
    async fn close_event_prunes_dead_path_keeps_alternate() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(
            fresh_signing(),
            vec![sim_iface.clone() as InterfaceHandle],
        ));
        let peer = node();
        let n1 = NeighborId("10.0.0.2:1".into());
        let n2 = NeighborId("10.0.0.3:1".into());
        // Two verified paths to the same peer (P2 multi-path).
        net.verified_neighbors.lock().insert(n1.clone(), peer);
        net.verified_neighbors.lock().insert(n2.clone(), peer);
        let _ = net.register_path(peer, n1.clone(), sim_iface.clone() as InterfaceHandle, PathQuality::Relay { hops: 1 }, false);
        let _ = net.register_path(peer, n2.clone(), sim_iface.clone() as InterfaceHandle, PathQuality::Relay { hops: 2 }, false);
        net.start();

        // n1's connection closes → the close pump must prune that path.
        sim_iface.inject_close(n1.clone());

        let mut pruned = false;
        for _ in 0..100 {
            if !net.verified_neighbors.lock().contains_key(&n1) {
                pruned = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(pruned, "dead path pruned on close");
        assert_eq!(
            net.verified_neighbors.lock().get(&n2),
            Some(&peer),
            "the alternate path survives"
        );
        let set = net.peer_paths.lock().get(&peer).cloned().unwrap();
        assert_eq!(set.lock().paths.len(), 1, "only the live path remains in the PathSet");
    }

    #[test]
    fn canonical_inbox_is_kept_while_read_and_replaced_once_its_pump_is_gone() {
        // Guards docs/bugs/mesh-link-flaps-on-mobile.md. Two failure modes, one map:
        //   * replacing a LIVE inbox orphans the pump that is reading it (the relay-chat decay);
        //   * keeping a DEAD one black-holes the peer forever — `or_insert` can never replace it,
        //     so every inbound frame is dropped and each re-dial hands its pump a detached
        //     receiver that exits immediately (`reused=true` + `pump/exit` in the same ms).
        let map: SyncMutex<HashMap<NodeAddress, mpsc::Sender<Vec<u8>>>> =
            SyncMutex::new(HashMap::new());
        let peer = node();

        let (first_tx, first_rx) = mpsc::channel::<Vec<u8>>(4);
        assert!(
            !Network::install_canonical_inbox(&map, peer, first_tx),
            "the first link wires the channel"
        );

        // A re-dial while the first pump is still reading: keep the live inbox, detach the new rx.
        let (second_tx, _second_rx) = mpsc::channel::<Vec<u8>>(4);
        assert!(
            Network::install_canonical_inbox(&map, peer, second_tx),
            "a live inbox must not be orphaned by a re-dial"
        );
        assert!(
            !map.lock().get(&peer).unwrap().is_closed(),
            "the kept sender still reaches the first pump"
        );

        // The first pump exits (its receiver drops) — now the stored sender is dead.
        drop(first_rx);
        let (third_tx, third_rx) = mpsc::channel::<Vec<u8>>(4);
        assert!(
            !Network::install_canonical_inbox(&map, peer, third_tx),
            "a dead inbox must be replaced, not kept"
        );
        map.lock()
            .get(&peer)
            .unwrap()
            .try_send(b"frame".to_vec())
            .expect("inbound frames reach the new pump");
        drop(third_rx);
    }

    // --- mesh ping-liveness (prompt link-DOWN) ---
    #[tokio::test]
    async fn liveness_pings_quiet_neighbour_then_prunes_when_silent() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(
            fresh_signing(),
            vec![sim_iface.clone() as InterfaceHandle],
        ));
        let peer = node();
        let n = NeighborId("10.0.0.2:1".into());
        net.verified_neighbors.lock().insert(n.clone(), peer);
        let _ = net.register_path(
            peer,
            n.clone(),
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        // Anchor last-seen to a base instant; drive `now` forward synthetically so
        // the policy is deterministic (no real 4-17s waits).
        let t0 = Instant::now();
        net.last_seen.lock().insert(n.clone(), t0);

        // Fresh: leave it alone.
        let (ping, prune) = net.liveness_plan(t0 + Duration::from_secs(1));
        assert!(ping.is_empty() && prune.is_empty(), "fresh neighbour untouched");

        // Quiet past PING_AFTER (but not DEAD): ping it.
        let (ping, prune) = net.liveness_plan(t0 + LIVENESS_PING_AFTER + Duration::from_secs(1));
        assert_eq!(ping.len(), 1, "quiet neighbour pinged");
        assert_eq!(ping[0].0, n, "the right neighbour");
        assert!(prune.is_empty(), "not dead yet");

        // Silent past DEAD_AFTER: prune (and don't bother pinging).
        let (ping, prune) = net.liveness_plan(t0 + LIVENESS_DEAD_AFTER + Duration::from_secs(1));
        assert!(ping.is_empty(), "dead neighbour not pinged");
        assert_eq!(prune, vec![n.clone()], "silent neighbour scheduled for prune");

        // Acting on the plan prunes the last path → surfaces peer_down for the app,
        // so the next message falls through to durable without a process restart.
        net.prune_path(&n);
        assert_eq!(net.try_recv_peer_down(), Some(peer), "peer_down emitted");
        assert!(
            !net.verified_neighbors.lock().contains_key(&n),
            "neighbour dropped"
        );
        assert!(net.last_seen.lock().get(&n).is_none(), "last_seen cleared");
    }

    #[tokio::test]
    async fn mesh_probes_skip_hops_with_transport_liveness() {
        let transport = bind_quic(&fresh_signing());
        let fabric = crate::sim::SimFabric::new();
        let mesh_only = fabric.interface("127.0.0.1:1".parse().unwrap(), crate::sim::NatModel::Public);
        let net = Network::new(fresh_signing(), vec![transport.clone(), mesh_only.clone()]);
        let peer = node();
        let bulk = NeighborId("bulk".into());
        let silent = NeighborId("silent".into());
        let fresh = NeighborId("fresh".into());
        let now = Instant::now();
        for (neighbor, iface) in [
            (bulk.clone(), transport.clone() as InterfaceHandle),
            (silent.clone(), mesh_only as InterfaceHandle),
            (fresh.clone(), transport as InterfaceHandle),
        ] {
            net.register_path(peer, neighbor.clone(), iface, PathQuality::Direct, true);
            net.last_seen.lock().insert(neighbor, now);
        }

        // Bulk and datagram ACKs do not enter the mesh frame dispatcher. Even an old last_seen
        // entry must leave the decision to QUIC.
        let (ping, _) = net.liveness_plan(now + LIVENESS_PING_AFTER);
        assert_eq!(ping.into_iter().map(|(neighbor, _)| neighbor).collect::<Vec<_>>().as_slice(), std::slice::from_ref(&silent));
        let (_, prune) = net.liveness_plan(now + LIVENESS_DEAD_AFTER);
        assert_eq!(prune.as_slice(), std::slice::from_ref(&silent));
        let probed = net.mark_superseded_direct_paths(peer, &fresh, now);
        assert_eq!(probed.into_iter().map(|(neighbor, _)| neighbor).collect::<Vec<_>>().as_slice(), std::slice::from_ref(&silent));
        assert_eq!(net.superseded_plan(now + SUPERSEDED_PROBE_WINDOW), [silent]);
        assert!(!net.superseded_probes.lock().contains_key(&bulk));
    }

    #[test]
    fn tcp_listener_hints_expire_and_evict_the_oldest_entry() {
        let hints = TcpListenerHints::default();
        let listener = "127.0.0.1:12345".parse().unwrap();
        let now = Instant::now();
        let peer = |index: usize| {
            let mut bytes = [0; 20];
            bytes[..4].copy_from_slice(&(index as u32).to_be_bytes());
            NodeAddress::from_bytes(bytes)
        };
        for index in 0..=TCP_LISTENER_HINT_LIMIT {
            hints.remember(peer(index), listener, now + Duration::from_secs(index as u64));
        }
        let newest = now + Duration::from_secs(TCP_LISTENER_HINT_LIMIT as u64);
        assert_eq!(hints.listener(&peer(0), newest), None);
        assert_eq!(hints.listener(&peer(TCP_LISTENER_HINT_LIMIT), newest), Some(listener));
        assert_eq!(hints.listener(&peer(TCP_LISTENER_HINT_LIMIT), newest + TCP_LISTENER_HINT_TTL), None);
        assert_eq!(hints.0.lock().len(), TCP_LISTENER_HINT_LIMIT);
    }

    /// A peer that re-verifies over a new direct connection (it restarted) leaves its old one dead
    /// and silent: that one is pruned shortly after the probe instead of at `LIVENESS_DEAD_AFTER`,
    /// while the new path stays. Negative half: an older path that answers the probe (a live spare
    /// from a simultaneous open) is kept.
    #[tokio::test]
    async fn a_reconnect_prunes_the_silent_old_path_but_keeps_a_live_spare() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim_iface = fabric.interface("10.0.0.1:1".parse().unwrap(), NatModel::Public);
        let net = Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]);
        let peer = node();
        let (old, spare, fresh) = (
            NeighborId("10.0.0.2:1#old".into()),
            NeighborId("10.0.0.2:1#spare".into()),
            NeighborId("10.0.0.2:1#fresh".into()),
        );
        let t0 = Instant::now();
        for n in [&old, &spare, &fresh] {
            net.verified_neighbors.lock().insert(n.clone(), peer);
            net.last_seen.lock().insert(n.clone(), t0);
            let _ = net.register_path(
                peer,
                n.clone(),
                sim_iface.clone() as InterfaceHandle,
                PathQuality::Direct,
                true,
            );
        }

        let probed = net.mark_superseded_direct_paths(peer, &fresh, t0);
        let mut probed: Vec<NeighborId> = probed.into_iter().map(|(n, _)| n).collect();
        probed.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(probed, vec![old.clone(), spare.clone()], "only the older paths are probed");

        // The spare answers the ping; the old one stays silent.
        net.last_seen.lock().insert(spare.clone(), t0 + Duration::from_millis(50));
        assert!(
            net.superseded_plan(t0 + Duration::from_secs(1)).is_empty(),
            "nothing is judged before the window ends"
        );
        let dead = net.superseded_plan(t0 + SUPERSEDED_PROBE_WINDOW);
        assert_eq!(dead, vec![old.clone()], "the silent old path, and only it");
        assert!(
            SUPERSEDED_PROBE_WINDOW < LIVENESS_DEAD_AFTER,
            "a restart is noticed well before plain liveness would"
        );
        for n in dead {
            net.prune_path(&n);
        }
        let remaining: Vec<NeighborId> = net.peer_paths.lock()[&peer]
            .lock()
            .paths
            .iter()
            .map(|p| p.neighbor.clone())
            .collect();
        assert!(remaining.contains(&fresh) && remaining.contains(&spare), "{remaining:?}");
        assert!(!remaining.contains(&old), "{remaining:?}");
        assert!(net.superseded_probes.lock().is_empty(), "every probe settled");
    }

    // --- end-to-end relay-peer liveness (relay-only-peer presence honesty) ---
    #[tokio::test]
    async fn relay_only_peer_probed_then_pruned_when_silent_but_kept_while_heard() {
        // The fix for "online via relay to a dead peer" (docs/bugs/relay-presence-false-online-dead-peer.md):
        // a peer reached ONLY over a relay is never our path neighbour, so per-neighbour liveness can't
        // see it die. `relay_peer_liveness_plan` probes it end-to-end (routed PeerPing), keeps it while
        // it answers (PeerPong refreshes `peer_last_seen`), and prunes it once silent past the dead
        // window — and a peer with a DIRECT path is left entirely to neighbour liveness.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]));

        // Relay-only peer: a Relay path whose neighbour is the relay LINK, not the peer itself.
        let peer = node();
        let relay_n = NeighborId("20.0.0.1:1".into());
        let t0 = Instant::now();
        net.peer_last_seen.lock().insert(peer, t0); // anchor (register_path's or_insert won't override)
        let _ = net.register_path(
            peer,
            relay_n.clone(),
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );

        // Fresh: neither probe nor prune.
        let (probe, prune) = net.relay_peer_liveness_plan(t0 + Duration::from_secs(1));
        assert!(probe.is_empty() && prune.is_empty(), "fresh relay peer untouched");

        // End-to-end-quiet past PING_AFTER (not dead): probe it, routed over the relay neighbour.
        let (probe, prune) =
            net.relay_peer_liveness_plan(t0 + LIVENESS_PING_AFTER + Duration::from_secs(1));
        assert_eq!(probe.len(), 1, "quiet relay peer probed end-to-end");
        assert_eq!(probe[0].0, peer);
        assert_eq!(probe[0].1, relay_n, "probe routes over the relay neighbour");
        assert!(prune.is_empty(), "not dead yet");
        // The caller sends that probe and remembers its nonce.
        net.peer_ping_nonce.lock().insert(peer, 1);

        // Silent past RELAY_PEER_DEAD_AFTER with the probe unanswered: scheduled for prune.
        let (_probe, prune) =
            net.relay_peer_liveness_plan(t0 + RELAY_PEER_DEAD_AFTER + Duration::from_secs(1));
        assert_eq!(prune, vec![peer], "silent relay peer scheduled for prune");

        // Pruned; its frames come back through the relay and re-register the path. It is asked
        // first, not pruned on sight (that kept a peer reachable only through a relay «down» for good).
        net.path_table.update(peer, sim_iface.id(), relay_n.clone(), 1, Duration::from_secs(300), Instant::now());
        net.prune_relay_only_peer(peer);
        assert!(net.path_table.lookup(&peer, Instant::now()).is_none(), "the next dial looks for another relay");
        let _ = net.register_path(peer, relay_n.clone(), sim_iface.clone() as InterfaceHandle, PathQuality::Relay { hops: 1 }, false);
        let (probe, prune) = net.relay_peer_liveness_plan(t0 + RELAY_PEER_DEAD_AFTER + Duration::from_secs(2));
        assert!(prune.is_empty(), "a re-registered silent peer is probed before any prune");
        assert_eq!(probe.iter().map(|(p, _, _)| *p).collect::<Vec<_>>(), vec![peer]);

        // A PeerPong refreshes peer_last_seen → NOT pruned past the dead window (no flapping of a
        // healthy relay link). Simulate the refresh by re-anchoring (handle_peer_pong → note_peer_seen).
        let t1 = t0 + RELAY_PEER_DEAD_AFTER + Duration::from_secs(2);
        net.peer_last_seen.lock().insert(peer, t1);
        let (_probe, prune) = net.relay_peer_liveness_plan(t1 + Duration::from_secs(1));
        assert!(prune.is_empty(), "a peer still answering probes is kept");

        // A peer with a DIRECT path is never relay-probed/pruned here (neighbour liveness owns it),
        // even with an ancient incidental peer_last_seen.
        let direct_peer = node();
        net.peer_last_seen.lock().insert(direct_peer, t0);
        let _ = net.register_path(
            direct_peer,
            NeighborId("30.0.0.1:1".into()),
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            true,
        );
        let (probe, prune) =
            net.relay_peer_liveness_plan(t0 + RELAY_PEER_DEAD_AFTER + Duration::from_secs(5));
        assert!(!prune.contains(&direct_peer), "a direct peer is never relay-pruned");
        assert!(
            !probe.iter().any(|(p, _, _)| *p == direct_peer),
            "a direct peer is never relay-probed"
        );

        // Acting on a prune drops the peer's paths + surfaces peer_down so presence goes offline.
        net.prune_relay_only_peer(peer);
        assert!(net.peer_paths.lock().get(&peer).is_none(), "peer paths removed");
        assert!(net.peer_link_quality(&peer).is_none(), "pruned relay peer has no link quality");
        assert_eq!(net.try_recv_peer_down(), Some(peer), "peer_down emitted for the app");

        // Fix 2 — NO re-grace: the prune KEEPS the (now stale) peer_last_seen, so a re-registered relay
        // path (autoconnect re-dial between ticks) does NOT read back online — `peer_link_quality` stays
        // None for a peer whose last proven liveness is older than the dead window. Without keeping it,
        // register_path's `or_insert` would re-seed FRESH and the peer would FLAP back to relay:1.
        assert!(
            net.peer_last_seen.lock().get(&peer).is_some(),
            "prune keeps the stale peer_last_seen so a re-register can't re-grace"
        );
        let _ = net.register_path(
            peer,
            relay_n.clone(),
            sim_iface.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        let stale_now = t1 + RELAY_PEER_DEAD_AFTER + Duration::from_secs(1);
        assert!(
            net.peer_link_quality_at(&peer, stale_now).is_none(),
            "a re-registered relay path with stale liveness stays offline (no flap-back)"
        );
    }

    /// A slow network: the answer to an earlier probe comes back after the next probe went out. It
    /// counts — as alive at the moment THAT probe left — while an unknown nonce and one pushed out of
    /// memory do not (stand 2026-10-15: a live contact behind a relay pruned every 25 s on bad Wi-Fi).
    #[tokio::test]
    async fn a_late_pong_to_an_earlier_probe_still_counts_as_of_its_probe() {
        let net = Network::new(fresh_signing(), vec![]);
        let peer = node();
        let t0 = Instant::now();
        net.peer_last_seen.lock().insert(peer, t0);
        let first_at = t0 + Duration::from_secs(5);
        net.remember_peer_ping(peer, 1, first_at);
        net.peer_ping_nonce.lock().insert(peer, 2);
        net.remember_peer_ping(peer, 2, t0 + Duration::from_secs(9));

        net.note_peer_pong(peer, 1);
        assert_eq!(net.peer_last_seen.lock().get(&peer), Some(&first_at), "alive as of the first probe");
        net.note_peer_pong(peer, 77);
        assert_eq!(net.peer_last_seen.lock().get(&peer), Some(&first_at), "an unknown nonce changes nothing");

        for n in 3..3 + PEER_PING_REMEMBERED as u64 {
            net.peer_ping_nonce.lock().insert(peer, n);
            net.remember_peer_ping(peer, n, t0 + Duration::from_secs(10 + n));
        }
        net.note_peer_pong(peer, 2);
        assert_eq!(net.peer_last_seen.lock().get(&peer), Some(&first_at), "a forgotten probe's answer is stale");
    }

    #[tokio::test]
    async fn relay_peer_pong_refreshes_only_on_matching_nonce() {
        // The flap fix (docs/bugs/relay-presence-false-online-dead-peer.md): a routed PeerPong refreshes
        // end-to-end liveness ONLY if its nonce matches the probe we last sent that peer — a stale /
        // duplicate / relay-buffered pong (old nonce) for a dead peer must NOT re-seed it alive.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface as InterfaceHandle]));
        let peer = node();

        // liveness_loop recorded that we sent a probe with this nonce.
        net.peer_ping_nonce.lock().insert(peer, 0xABCD);
        assert!(net.peer_last_seen.lock().get(&peer).is_none(), "no liveness yet");

        // A pong with the WRONG nonce is ignored (the post-death reseed we must reject).
        net.note_peer_pong(peer, 0x1234);
        assert!(
            net.peer_last_seen.lock().get(&peer).is_none(),
            "stale-nonce pong does not refresh liveness"
        );

        // A pong with the matching nonce proves the peer answered THIS probe → refresh.
        net.note_peer_pong(peer, 0xABCD);
        assert!(
            net.peer_last_seen.lock().get(&peer).is_some(),
            "matching-nonce pong refreshes liveness"
        );
    }

    // --- DHT-over-peer: a request addressed to us is delivered to the app to serve (2e-1b) ---
    #[tokio::test]
    async fn dht_proxy_request_to_us_is_delivered_to_the_app() {
        use crate::protocol::{DhtProxyOp, DhtProxyRequestFrame};
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface as InterfaceHandle]));
        let me = net.local_address();
        let requester_key = fresh_signing();
        let requester = NodeAddress::from_pubkey(&requester_key.verifying_key());
        // The arrival neighbour must be verified or the handler drops the frame (anti-spoof gate).
        let neighbor = NeighborId("20.0.0.1:1".into());
        net.verified_neighbors.lock().insert(neighbor.clone(), requester);

        // A request addressed to US is delivered for the app to serve via its local omni-dht-helper.
        let mut req = DhtProxyRequestFrame {
            from: requester,
            to: me,
            req_id: 42,
            op: DhtProxyOp::Get,
            key: [7u8; 32],
            salt: b"0".to_vec(),
            value: Vec::new(),
            hop_limit: 6,
            signature: Vec::new(),
        };
        req.sign(&requester_key);
        net.handle_dht_proxy_request(req.clone(), &neighbor).await;
        assert_eq!(
            net.try_recv_dht_proxy_request(),
            Some(req.clone()),
            "a DhtProxyRequest addressed to us is delivered to the app"
        );

        // V-20: the gate in the app is by `from` — a request that names someone it is not (signed
        // by the neighbour's own key, or by nobody), or that a relay altered, is never delivered.
        let impostor = fresh_signing();
        let mut forged = DhtProxyRequestFrame { req_id: 44, ..req.clone() };
        forged.sign(&impostor);
        let unsigned = DhtProxyRequestFrame { req_id: 45, signature: Vec::new(), ..req.clone() };
        let altered = DhtProxyRequestFrame { salt: b"1".to_vec(), ..req.clone() };
        for bad in [forged, unsigned, altered] {
            net.handle_dht_proxy_request(bad, &neighbor).await;
            assert!(net.try_recv_dht_proxy_request().is_none(), "an unproven `from` is not served");
        }
        // Each hop lowers `hop_limit`: that alone does not break the signature.
        net.handle_dht_proxy_request(DhtProxyRequestFrame { hop_limit: 2, ..req.clone() }, &neighbor).await;
        assert!(net.try_recv_dht_proxy_request().is_some(), "a request a few hops away is served");

        // A request for ANOTHER peer we have no route to is forwarded/dropped — NOT served locally.
        let other = node();
        let mut req2 = DhtProxyRequestFrame {
            from: requester,
            to: other,
            req_id: 43,
            op: DhtProxyOp::Get,
            key: [7u8; 32],
            salt: b"0".to_vec(),
            value: Vec::new(),
            hop_limit: 6,
            signature: Vec::new(),
        };
        req2.sign(&requester_key);
        net.handle_dht_proxy_request(req2, &neighbor).await;
        assert!(
            net.try_recv_dht_proxy_request().is_none(),
            "a request for another peer is not served locally"
        );
    }

    #[tokio::test]
    async fn dht_proxy_response_completes_the_pending_requester() {
        use crate::protocol::DhtProxyResponseFrame;
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface as InterfaceHandle]));
        let me = net.local_address();
        let proxy = node();
        let neighbor = NeighborId("20.0.0.1:1".into());
        net.verified_neighbors.lock().insert(neighbor.clone(), proxy);

        // Register a pending requester (as `dht_proxy_op` does) and deliver the matching response.
        let (tx, rx) = oneshot::channel();
        net.dht_proxy_pending.lock().insert(77, tx);
        let resp = DhtProxyResponseFrame {
            from: proxy,
            to: me,
            req_id: 77,
            ok: true,
            value: b"slot-value".to_vec(),
            hop_limit: 6,
        };
        net.handle_dht_proxy_response(resp, &neighbor).await;
        assert_eq!(
            rx.await.unwrap(),
            (true, b"slot-value".to_vec()),
            "the matching response completes the awaiting requester"
        );
        assert!(net.dht_proxy_pending.lock().is_empty(), "pending entry consumed");

        // A stray / late req_id finds no pending entry and is dropped (no panic).
        let stray = DhtProxyResponseFrame {
            from: proxy,
            to: me,
            req_id: 999,
            ok: true,
            value: Vec::new(),
            hop_limit: 6,
        };
        net.handle_dht_proxy_response(stray, &neighbor).await;
    }

    #[tokio::test]
    async fn dht_get_over_peer_returns_none_without_a_route() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface as InterfaceHandle]));
        // No path to this proxy → the request can't be routed → prompt `None` (no hang), and the
        // pending entry is cleaned up rather than leaked.
        let got = net
            .dht_get_over_peer(node(), [9u8; 32], b"0".to_vec(), Duration::from_millis(200))
            .await;
        assert!(got.is_none(), "no route to the proxy → None");
        assert!(net.dht_proxy_pending.lock().is_empty(), "pending entry cleaned up on no-route");
    }

    #[tokio::test]
    async fn peer_advertises_dht_proxy_only_from_a_capability_announce() {
        // Role-based proxy selection (R7 2e-4): we learn a peer's DHT-proxy role from its SIGNED
        // announce capabilities — not from a plain announce, and not for unknown peers. See
        // docs/decisions/dht-over-peer.md.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]));
        let iface = sim_iface as InterfaceHandle;
        let neighbor = NeighborId("20.0.0.1:1".into());

        // A peer whose verified announce declares the DHT-proxy role → advertises it.
        let proxy_key = fresh_signing();
        let proxy = NodeAddress::from_pubkey(&proxy_key.verifying_key());
        net.verified_neighbors.lock().insert(neighbor.clone(), proxy);
        let proxy_announce = Announce::sign_new_with_capabilities(
            &proxy_key,
            vec![],
            current_unix_ms(),
            300,
            crate::announce::ANNOUNCE_CAP_DHT_PROXY,
            0,
        );
        net.handle_announce(proxy_announce, &iface, &neighbor).await.expect("handle proxy announce");
        assert!(net.peer_advertises_dht_proxy(&proxy), "DHT_PROXY announce → role advertised");

        // A peer whose announce declares no capabilities → not a proxy.
        let plain_key = fresh_signing();
        let plain = NodeAddress::from_pubkey(&plain_key.verifying_key());
        let plain_announce = Announce::sign_new(&plain_key, vec![], current_unix_ms(), 300);
        net.handle_announce(plain_announce, &iface, &neighbor).await.expect("handle plain announce");
        assert!(!net.peer_advertises_dht_proxy(&plain), "plain announce → no role");

        // An unknown peer (no record) → not a proxy.
        assert!(!net.peer_advertises_dht_proxy(&node()), "unknown peer → no role");
    }

    #[tokio::test]
    async fn friend_relay_capability_and_per_friend_consent() {
        // Friend-proxy Phase A (Axis 2): the friend-relay role is learned from a peer's SIGNED announce
        // capabilities (consumer selector), and per-friend carriage consent is a SEPARATE,
        // off-by-default local opt-in — advertising the role ≠ consenting to carry everyone. See
        // docs/decisions/friend-proxy-by-consent.md.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let sim_iface = fabric.interface(addr, NatModel::Public);
        let net = Arc::new(Network::new(fresh_signing(), vec![sim_iface.clone() as InterfaceHandle]));
        let iface = sim_iface as InterfaceHandle;
        let neighbor = NeighborId("20.0.0.1:1".into());

        // A peer whose verified announce declares the friend-relay role → advertises it + is the candidate.
        let relay_key = fresh_signing();
        let relay = NodeAddress::from_pubkey(&relay_key.verifying_key());
        net.verified_neighbors.lock().insert(neighbor.clone(), relay);
        let relay_announce = Announce::sign_new_with_capabilities(
            &relay_key,
            vec![],
            current_unix_ms(),
            300,
            crate::announce::ANNOUNCE_CAP_FRIEND_RELAY,
            0,
        );
        net.handle_announce(relay_announce, &iface, &neighbor).await.expect("handle relay announce");
        assert!(net.peer_advertises_friend_relay(&relay), "FRIEND_RELAY announce → role advertised");
        assert_eq!(net.friend_relay_candidate(), Some(relay), "the advertiser is the candidate");

        // A plain announce → no role; still not a candidate; unknown peer → no role.
        let plain_key = fresh_signing();
        let plain = NodeAddress::from_pubkey(&plain_key.verifying_key());
        let plain_announce = Announce::sign_new(&plain_key, vec![], current_unix_ms(), 300);
        net.handle_announce(plain_announce, &iface, &neighbor).await.expect("handle plain announce");
        assert!(!net.peer_advertises_friend_relay(&plain), "plain announce → no role");
        assert!(!net.peer_advertises_friend_relay(&node()), "unknown peer → no role");
        assert_eq!(net.friend_relay_candidate(), Some(relay), "plain peer is not a candidate");

        // Per-friend carriage consent: off by default, set + revocable, independent of the advertised bit.
        let friend = node();
        assert!(!net.relay_consent_for(&friend), "consent is OFF by default");
        net.consent_to_relay_for(friend);
        assert!(net.relay_consent_for(&friend), "consent recorded after opt-in");
        net.revoke_relay_consent(&friend);
        assert!(!net.relay_consent_for(&friend), "consent cleared after revoke");
    }

    /// Friend-proxy Phase B end-to-end (Axis 2): A reaches C ONLY through friend B. B carries A's
    /// opaque payload to C **iff** B has consented to relay for A — without consent it drops; with
    /// consent, C receives it as `Data` FROM A. Gated entirely via the net-sim. See
    /// docs/decisions/friend-proxy-by-consent.md.
    #[tokio::test]
    async fn friend_relay_carries_only_for_a_consented_origin() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let c_addr: SocketAddr = "10.0.0.3:1".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (a_pub, b_pub, c_pub) =
            (a_key.verifying_key(), b_key.verifying_key(), c_key.verifying_key());

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let (a_node, b_node, c_node) = (a.local_address(), b.local_address(), c.local_address());

        // Adjacent links only: A↔B and B↔C. A never links C directly — B is A's only path to C.
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        a.start();
        b.start();
        c.start();
        let _a_b = a.dial(b_node).await.expect("A links B");
        let _b_from_a = timeout(Duration::from_secs(5), b.accept())
            .await
            .expect("B accepts A")
            .expect("link");
        let _b_c = b.dial(c_node).await.expect("B links C");
        let _c_from_b = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts B")
            .expect("link");

        // WITHOUT consent: B drops A's carriage → C gets nothing.
        a.carry_via_friend(b_node, c_node, b"no-consent".to_vec())
            .await
            .expect("A sends the carriage frame to B");
        assert!(
            timeout(Duration::from_secs(1), c.accept()).await.is_err(),
            "no consent → B must NOT carry → C receives nothing"
        );

        // WITH consent: B carries → C receives it as Data FROM A.
        b.consent_to_relay_for(a_node);
        a.carry_via_friend(b_node, c_node, b"routed-via-friend-B".to_vec())
            .await
            .expect("A sends the carriage frame to B");
        let c_from_a = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts the on-demand link from A within 5s")
            .expect("link");
        assert_eq!(c_from_a.destination(), a_node, "carried payload appears to C as FROM A");
        let got = timeout(Duration::from_secs(5), c_from_a.recv())
            .await
            .expect("recv within 5s")
            .expect("recv ok");
        assert_eq!(got, b"routed-via-friend-B", "C receives exactly what A sent via B");

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    #[tokio::test]
    async fn admit_friend_relay_gates_on_consent_and_caps_per_origin() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let net = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let origin = node();
        let now = 1_000u64;

        // No consent → rejected regardless of the cap.
        assert!(!net.admit_friend_relay(&origin, now), "no consent → reject");

        // Consented → admitted up to the per-origin cap within the window, then rejected.
        net.consent_to_relay_for(origin);
        for i in 0..FRIEND_RELAY_MAX_CARRIES_PER_WINDOW {
            assert!(net.admit_friend_relay(&origin, now), "under cap must admit (i={i})");
        }
        assert!(!net.admit_friend_relay(&origin, now), "over the per-origin cap → reject in-window");

        // A later window resets the budget.
        assert!(
            net.admit_friend_relay(&origin, now + FRIEND_RELAY_WINDOW_MS + 1),
            "next window admits again"
        );
    }

    #[tokio::test]
    async fn admit_friend_exit_gates_on_consent_new_destinations_and_paces_by_the_rate() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let net = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let origin = node();
        let now = 1_000u64;
        let dest = |i: usize| i.to_le_bytes().to_vec();

        // No consent → rejected regardless of caps.
        assert_eq!(
            net.admit_friend_exit(&origin, &dest(0), 0, now),
            FriendExitAdmission::Reject,
            "no exit consent → reject"
        );

        // Consented → new destinations admitted up to the rate, then a new open is rejected while an
        // already-seen one still flows. Repeats are free even at the rate.
        net.consent_to_exit_for(origin);
        for i in 0..FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW {
            assert_eq!(
                net.admit_friend_exit(&origin, &dest(i), 0, now),
                FriendExitAdmission::Allow,
                "new dest under the rate (i={i})"
            );
        }
        assert_eq!(
            net.admit_friend_exit(&origin, &dest(FRIEND_EXIT_MAX_NEW_DESTINATIONS_PER_WINDOW), 0, now),
            FriendExitAdmission::Reject,
            "a new destination over the new-destination rate → reject"
        );
        assert_eq!(
            net.admit_friend_exit(&origin, &dest(0), 0, now),
            FriendExitAdmission::Allow,
            "an already-seen destination in-window still admits"
        );

        // A per-chunk admission does not spend the new-destination rate, and an established stream
        // that went idle for longer than the window is not "new" again.
        assert_eq!(
            net.admit_friend_exit(&origin, &dest(0), 32 * 1024 * 1024, now + FRIEND_EXIT_WINDOW_MS + 1),
            FriendExitAdmission::Allow,
            "an idle stream's next chunk is admitted, not counted as a new destination"
        );

        // The owner's speed cap: a fresh origin, a burst of about a second of the rate, then wait.
        let rate = 1_000u64; // bytes per second
        net.set_friend_exit_rate_limit(Some(rate));
        let heavy = node();
        net.consent_to_exit_for(heavy);
        let base = now + FRIEND_EXIT_WINDOW_MS * 10;
        assert_eq!(net.admit_friend_exit(&heavy, &dest(0), 0, base), FriendExitAdmission::Allow, "open");
        assert_eq!(
            net.admit_friend_exit(&heavy, &dest(0), rate, base),
            FriendExitAdmission::Allow,
            "a chunk within the burst admits"
        );
        match net.admit_friend_exit(&heavy, &dest(0), 1, base) {
            FriendExitAdmission::Wait(wait) => {
                assert_eq!(wait, std::time::Duration::from_millis(1), "the wait is the deficit divided by the rate")
            }
            other => panic!("one byte over the budget waits, got {other:?}"),
        }
        match net.admit_friend_exit(&heavy, &dest(0), rate, base) {
            FriendExitAdmission::Wait(wait) => {
                assert_eq!(wait, std::time::Duration::from_secs(1), "a full burst waits one second at this rate")
            }
            other => panic!("a full burst over an empty bucket waits, got {other:?}"),
        }
        assert_eq!(
            net.admit_friend_exit(&heavy, &dest(0), rate, base + 1_000),
            FriendExitAdmission::Allow,
            "after a second the rate refills"
        );
        net.set_friend_exit_rate_limit(None);

        // Revocation is effective immediately.
        net.revoke_exit_consent(&origin);
        assert_eq!(
            net.admit_friend_exit(&origin, &dest(0), 1, now),
            FriendExitAdmission::Reject,
            "revoked consent → reject"
        );
    }

    // --- rendezvous dial path: dial at an out-of-band endpoint (no announce) ---
    #[tokio::test]
    async fn dial_at_endpoints_connects_without_an_announce() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(a_addr, NatModel::Public) as InterfaceHandle],
        ));
        let b = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(b_addr, NatModel::Public) as InterfaceHandle],
        ));
        a.start();
        b.start();
        // No seed_peer / no announce — A only knows B's endpoint out-of-band (rendezvous).
        let link = a
            .dial_at_endpoints(b.local_address(), vec![b_addr])
            .await
            .expect("dial via the injected endpoint + mutual challenge");
        assert_eq!(link.destination(), b.local_address());
        assert!(
            a.verified_neighbors.lock().values().any(|p| *p == b.local_address()),
            "B is a verified neighbour after dialing its rendezvous endpoint"
        );
    }

    /// Our hop's transport: TCP never dials a peer's raw UDP address (only one routed over its TCP listener),
    /// QUIC never takes a TCP listener, and a punch request is ignored in TCP. Auto dials as before.
    #[tokio::test]
    async fn the_carrier_of_our_hops_gates_udp_dials_and_tcp_listeners() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(a_addr, NatModel::Public) as InterfaceHandle],
        ));
        let b = Arc::new(Network::new(
            fresh_signing(),
            vec![fabric.interface(b_addr, NatModel::Public) as InterfaceHandle],
        ));
        a.start();
        b.start();

        a.set_transport_preference(TransportPreference::Tcp);
        assert_eq!(a.transport_preference(), TransportPreference::Tcp);
        let tcp = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            a.dial_at_endpoints(b.local_address(), vec![b_addr]),
        )
        .await
        .expect("a refused dial does not hang");
        assert!(tcp.is_err(), "TCP: no dial to a raw UDP address");
        assert!(
            !a.verified_neighbors.lock().values().any(|p| *p == b.local_address()),
            "and nothing came up"
        );

        a.set_transport_preference(TransportPreference::Quic);
        assert!(a.dial_over_tcp_listener(b.local_address(), b_addr).await.is_err(), "QUIC: no TCP listener");
        assert!(!a.route_peer_over_tcp(&b.local_address(), b_addr).await.unwrap(), "nor a move onto one");

        a.set_transport_preference(TransportPreference::Auto);
        a.dial_at_endpoints(b.local_address(), vec![b_addr])
            .await
            .expect("Auto dials the UDP address");
    }

    /// The transport of our hops binds a dialer too: a TCP node refuses a raw-UDP dial, a QUIC node a
    /// TCP one — «tcp — auto» rides TCP, «quic — auto» QUIC, «quic — tcp» nothing (owner, 2026-10-16).
    #[tokio::test]
    async fn the_carrier_of_our_hops_refuses_a_dialer_on_the_other_carrier() {
        use crate::sim::{NatModel, SimFabric};
        async fn dial(kind: InterfaceKind, theirs: TransportPreference) -> bool {
            let fabric = SimFabric::new();
            let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
            let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
            let a = Arc::new(Network::new(
                fresh_signing(),
                vec![fabric.interface_with_kind(a_addr, NatModel::Public, kind) as InterfaceHandle],
            ));
            let b = Arc::new(Network::new(
                fresh_signing(),
                vec![fabric.interface_with_kind(b_addr, NatModel::Public, kind) as InterfaceHandle],
            ));
            a.start();
            b.start();
            // A `Tcp` hop is only a generic dial candidate under the TCP transport preference (its
            // endpoint is a TCP listener, not a peer's advertised UDP address); UDP links under Auto.
            a.set_transport_preference(match kind {
                InterfaceKind::Tcp => TransportPreference::Tcp,
                _ => TransportPreference::Auto,
            });
            b.set_transport_preference(theirs);
            let dialed = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                a.dial_at_endpoints(b.local_address(), vec![b_addr]),
            )
            .await
            .expect("a refused dial does not hang");
            let linked = b.verified_neighbors.lock().values().any(|p| *p == a.local_address());
            assert_eq!(dialed.is_ok(), linked, "the dialer and the dialed agree");
            linked
        }
        assert!(!dial(InterfaceKind::QuicOverUdp, TransportPreference::Tcp).await, "TCP refuses raw UDP");
        assert!(dial(InterfaceKind::QuicOverUdp, TransportPreference::Auto).await, "Auto takes UDP");
        assert!(dial(InterfaceKind::QuicOverUdp, TransportPreference::Quic).await, "QUIC takes UDP");
        assert!(!dial(InterfaceKind::Tcp, TransportPreference::Quic).await, "QUIC refuses TCP");
        assert!(dial(InterfaceKind::Tcp, TransportPreference::Tcp).await, "TCP takes TCP");
    }

    /// A transport change on a running network applies at once: a link on the transport it refuses, with
    /// nowhere to move (no TCP listener known, nothing to migrate back), is closed; Auto refuses nothing; and
    /// the link comes back once the transport allows it again.
    #[tokio::test]
    async fn a_carrier_change_closes_at_once_the_links_it_refuses() {
        use crate::sim::{NatModel, SimFabric};
        async fn linked_pair(kind: InterfaceKind) -> (Arc<Network>, Arc<Network>, SocketAddr) {
            let fabric = SimFabric::new();
            let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
            let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
            let a = Arc::new(Network::new(
                fresh_signing(),
                vec![fabric.interface_with_kind(a_addr, NatModel::Public, kind) as InterfaceHandle],
            ));
            let b = Arc::new(Network::new(
                fresh_signing(),
                vec![fabric.interface_with_kind(b_addr, NatModel::Public, kind) as InterfaceHandle],
            ));
            a.start();
            b.start();
            // A `Tcp` hop is dialed as a generic candidate only under the TCP transport preference.
            if kind == InterfaceKind::Tcp {
                a.set_transport_preference(TransportPreference::Tcp);
            }
            a.dial_at_endpoints(b.local_address(), vec![b_addr]).await.expect("the pair links");
            (a, b, b_addr)
        }
        let linked = |net: &Network, peer: NodeAddress| net.verified_neighbors.lock().values().any(|p| *p == peer);

        let (a, b, b_addr) = linked_pair(InterfaceKind::QuicOverUdp).await;
        let closed_neighbor = a.verified_neighbors.lock().keys().next().unwrap().clone();
        let kept = a.switch_transport_preference(TransportPreference::Auto, &HashMap::new()).await;
        assert_eq!(kept, 0, "Auto refuses nothing");
        assert!(linked(&a, b.local_address()));

        let to_tcp = a.switch_transport_preference(TransportPreference::Tcp, &HashMap::new()).await;
        assert_eq!(to_tcp, 1, "the raw UDP link is closed");
        assert!(!linked(&a, b.local_address()), "the UDP link is gone at once, not at the next start");

        a.switch_transport_preference(TransportPreference::Auto, &HashMap::new()).await;
        let back = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            a.dial_at_endpoints(b.local_address(), vec![b_addr]),
        )
        .await
        .expect("the dial does not hang");
        assert!(back.is_ok(), "back on Auto, UDP links again");
        assert!(linked(&a, b.local_address()));
        assert!(!a.verified_neighbors.lock().contains_key(&closed_neighbor));

        let (a, b, _) = linked_pair(InterfaceKind::Tcp).await;
        let to_quic = a.switch_transport_preference(TransportPreference::Quic, &HashMap::new()).await;
        assert_eq!(to_quic, 1, "a TCP-carried link under QUIC — closed");
        assert!(!linked(&a, b.local_address()));
    }

    /// A server-name change closes the DIRECT TLS paths WE opened (a peer hop and a relay hop through
    /// its own direct path) and leaves an inbound hop — its name was the peer's — and a non-TLS
    /// carrier alone. A second change has nothing stale to close.
    #[tokio::test]
    async fn a_server_name_change_closes_our_outbound_tls_paths_and_keeps_inbound_and_non_tls() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let quic = fabric.interface_with_kind(a_addr, NatModel::Public, InterfaceKind::QuicOverUdp)
            as InterfaceHandle;
        let net = Arc::new(Network::new(fresh_signing(), vec![quic.clone()]));

        let outbound_peer = node();
        let inbound_peer = node();
        let relay = node();
        let relayed_peer = node();
        let mdns_peer = node();
        let outbound = NeighborId("10.0.0.9:1".into());
        let inbound = NeighborId("10.0.0.8:1".into());
        let relay_neighbor = NeighborId("10.0.0.6:1".into());
        let mdns_neighbor = NeighborId("10.0.0.7:1".into());
        for (neighbor, peer) in [
            (outbound.clone(), outbound_peer),
            (inbound.clone(), inbound_peer),
            (relay_neighbor.clone(), relay),
        ] {
            net.verified_neighbors.lock().insert(neighbor, peer);
        }
        net.register_path(outbound_peer, outbound.clone(), quic.clone(), PathQuality::Direct, true);
        net.register_path(inbound_peer, inbound.clone(), quic.clone(), PathQuality::Direct, false);
        // A relay WE dialed: its own direct path, plus a relayed path that forwards through it.
        net.register_path(relay, relay_neighbor.clone(), quic.clone(), PathQuality::Direct, true);
        net.register_path(
            relayed_peer,
            relay_neighbor.clone(),
            quic.clone(),
            PathQuality::Relay { hops: 1 },
            false,
        );
        // Discovery carries no TLS session: an outbound path over it is not stale.
        let mdns_iface = fabric.interface_with_kind(
            mdns_neighbor.0.parse().unwrap(),
            NatModel::Public,
            InterfaceKind::Mdns,
        ) as InterfaceHandle;
        net.register_path(mdns_peer, mdns_neighbor.clone(), mdns_iface, PathQuality::Direct, true);

        let closed = net.close_stale_server_name_paths();
        assert_eq!(closed, 2, "the peer hop and the relay hop we opened are closed");
        assert!(!net.verified_neighbors.lock().contains_key(&outbound));
        assert!(!net.verified_neighbors.lock().contains_key(&relay_neighbor));
        assert!(
            net.verified_neighbors.lock().contains_key(&inbound),
            "an inbound hop keeps the name the peer chose"
        );
        let has_path = |peer: NodeAddress, neighbor: &NeighborId| {
            net.peer_paths
                .lock()
                .get(&peer)
                .is_some_and(|set| set.lock().paths.iter().any(|path| &path.neighbor == neighbor))
        };
        assert!(!has_path(outbound_peer, &outbound));
        assert!(has_path(inbound_peer, &inbound), "the inbound direct path stays");
        assert!(
            !has_path(relayed_peer, &relay_neighbor),
            "pruning the relay's hop drops the relayed path through it"
        );
        assert!(has_path(mdns_peer, &mdns_neighbor), "a non-TLS carrier is not stale");

        assert_eq!(net.close_stale_server_name_paths(), 0, "nothing stale remains");
    }

    // --- AutoNAT reachability dial-back (P2) ---
    #[tokio::test]
    async fn autonat_dial_back_confirms_reachable_over_sim() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let n_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let v_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let n_iface = fabric.interface(n_addr, NatModel::Public);
        let v_iface = fabric.interface(v_addr, NatModel::Public);
        let n = Arc::new(Network::new(
            fresh_signing(),
            vec![n_iface.clone() as InterfaceHandle],
        ));
        let v = Arc::new(Network::new(fresh_signing(), vec![v_iface as InterfaceHandle]));
        n.start();
        v.start();

        // N knows a path to verifier V (pairing is covered by other tests).
        let v_node = node();
        let _ = n.register_path(
            v_node,
            NeighborId(v_addr.to_string()),
            n_iface.clone() as InterfaceHandle,
            PathQuality::Direct,
            true,
        );

        assert_eq!(n.reachability_state(), ReachabilityState::Unknown);

        // V does not dial for a neighbour that has not proven who it is.
        n.request_dial_back(&v_node, n_addr).await.expect("send dial-back request");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(n.reachability_state(), ReachabilityState::Unknown);
        v.verified_neighbors.lock().insert(NeighborId(n_addr.to_string()), n.local_address());

        // N asks V to dial it back at its own public address.
        n.request_dial_back(&v_node, n_addr)
            .await
            .expect("send dial-back request");

        let mut reachable = false;
        for _ in 0..100 {
            if n.reachability_state() == ReachabilityState::Reachable {
                reachable = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(reachable, "dial-back probe confirmed direct reachability");
        assert_eq!(n.reachable_address(), Some(n_addr));
    }

    #[test]
    fn verified_wan_peer_picks_a_direct_wan_neighbour_not_lan_or_relayed() {
        // The AutoNAT verifier must be a peer we reach DIRECTLY over a routable-WAN address (so it
        // observes our public source IP — the precondition for its dial-back anti-amplification
        // guard to fire). A LAN neighbour (sees our private IP) and a relayed peer (presents the
        // relay's IP) are both ineligible. In practice the eligible one is the bootstrap relay.
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let sim = fabric.interface("10.0.0.9:1".parse().unwrap(), NatModel::Public);
        let net = Network::new(fresh_signing(), vec![sim.clone() as InterfaceHandle]);
        let relay = node();
        let lan_peer = node();
        let relayed = node();

        // DIRECT + verified + WAN addr → the eligible verifier.
        let relay_n = NeighborId("203.0.113.7:443".into());
        net.verified_neighbors.lock().insert(relay_n.clone(), relay);
        net.register_path(relay, relay_n, sim.clone() as InterfaceHandle, PathQuality::Direct, true);
        // DIRECT + verified but a PRIVATE (LAN) addr → sees our private IP, not a WAN verifier.
        let lan_n = NeighborId("192.168.1.5:7920".into());
        net.verified_neighbors.lock().insert(lan_n.clone(), lan_peer);
        net.register_path(lan_peer, lan_n, sim.clone() as InterfaceHandle, PathQuality::Direct, true);
        // RELAYED (non-direct) WAN path → a relayed verifier presents the relay's IP, not ours.
        let relayed_n = NeighborId("198.51.100.9:443".into());
        net.verified_neighbors.lock().insert(relayed_n.clone(), relayed);
        net.register_path(
            relayed,
            relayed_n,
            sim.clone() as InterfaceHandle,
            PathQuality::Relay { hops: 1 },
            false,
        );
        // DIRECT + verified + WAN but over the `Tcp` hop → the observed address is the TCP source
        // port, not our UDP mapping, so the dial-back guard would compare the wrong address →
        // ineligible (AutoNAT must use UDP).
        let tcp_iface =
            fabric.interface_with_kind("10.0.0.8:1".parse().unwrap(), NatModel::Public, InterfaceKind::Tcp);
        let tcp_peer = node();
        let tcp_n = NeighborId("198.51.100.50:8443".into());
        net.verified_neighbors.lock().insert(tcp_n.clone(), tcp_peer);
        net.register_path(tcp_peer, tcp_n, tcp_iface as InterfaceHandle, PathQuality::Direct, true);

        assert_eq!(
            net.verified_wan_peer(),
            Some(relay),
            "only a DIRECT + QuicOverUdp + verified + WAN neighbour is a valid AutoNAT verifier (LAN, \
             relayed, and TCP-hop paths are all excluded)"
        );
    }

    #[test]
    fn reachability_tracker_concludes_unreachable_after_failures() {
        let mut t = ReachabilityTracker::default();
        let cand: SocketAddr = "10.0.0.1:1".parse().unwrap();
        t.issue(1, cand);
        t.issue(2, cand);
        assert_eq!(t.state, ReachabilityState::Unknown);
        t.on_timeout(1);
        assert_eq!(t.state, ReachabilityState::Unknown, "one failure is not enough");
        t.on_timeout(2);
        assert_eq!(t.state, ReachabilityState::Unreachable, "threshold reached");
    }

    #[test]
    fn reachability_probe_beats_later_failures() {
        let mut t = ReachabilityTracker::default();
        let cand: SocketAddr = "10.0.0.1:1".parse().unwrap();
        t.issue(1, cand);
        t.issue(2, cand);
        assert!(t.on_probe(1), "matching nonce confirms reachable");
        assert_eq!(t.state, ReachabilityState::Reachable);
        t.on_timeout(2); // a later failure must NOT downgrade a proven-reachable node
        assert_eq!(t.state, ReachabilityState::Reachable);
        assert!(!t.on_probe(999), "unknown nonce does not match");
    }

    #[test]
    fn advertised_addresses_gate_reflexive_and_strip_wan() {
        let lan: SocketAddr = "192.168.1.5:8443".parse().unwrap();
        let wan_reflexive: SocketAddr = "203.0.113.7:51820".parse().unwrap();

        // Not confirmed reachable → reflexive withheld; the private LAN addr is kept.
        assert_eq!(
            select_advertised_addresses(vec![lan], Some(wan_reflexive), false),
            vec![lan]
        );
        // Confirmed reachable → the reflexive would be added, but address privacy strips it (routable WAN);
        // only the private LAN addr is gossiped.
        assert_eq!(
            select_advertised_addresses(vec![lan], Some(wan_reflexive), true),
            vec![lan]
        );
        // A WAN explicit address (e.g. a relay's public bind addr) is stripped too → empty.
        assert_eq!(
            select_advertised_addresses(vec![wan_reflexive], Some(wan_reflexive), true),
            Vec::<SocketAddr>::new()
        );
        // No reflexive inferred → just the private explicit.
        assert_eq!(
            select_advertised_addresses(vec![lan], None, true),
            vec![lan]
        );
    }

    /// Address-privacy CI invariant: the open gossip plane must NEVER carry a routable
    /// WAN endpoint a hostile mesh member could harvest (via forwarded announces / FoF) and
    /// IP-block. `select_advertised_addresses` builds every signed, hop-forwarded announce, so it is
    /// the choke point — across reachability states and a spread of WAN/CGNAT/private inputs its
    /// output must contain no enumerable address.
    #[test]
    fn announce_never_gossips_a_wan_endpoint() {
        let private: Vec<SocketAddr> = vec![
            "192.168.1.5:8443".parse().unwrap(),
            "10.0.0.9:443".parse().unwrap(),
            "172.16.4.4:443".parse().unwrap(),
            "100.64.1.1:443".parse().unwrap(), // CGNAT — also not enumerable
        ];
        let wan: Vec<SocketAddr> = vec![
            "203.0.113.7:51820".parse().unwrap(),
            "198.51.100.213:443".parse().unwrap(), // a public WAN address
            "[2001:db8::42]:8443".parse().unwrap(),
        ];
        for reachable in [false, true] {
            for w in &wan {
                let mut explicit = private.clone();
                explicit.push(*w);
                let advertised = select_advertised_addresses(explicit, Some(*w), reachable);
                for a in &advertised {
                    assert!(
                        !is_enumerable_wan(a),
                        "gossip announce leaked WAN {a} (reachable={reachable})"
                    );
                }
                assert!(!advertised.contains(w), "WAN {w} must be stripped from the announce");
            }
        }
        // Classifier sanity (the gate the invariant rests on).
        for w in ["203.0.113.7:1", "198.51.100.213:443", "[2001:db8::42]:1"] {
            assert!(is_enumerable_wan(&w.parse().unwrap()), "{w} is WAN");
        }
        for p in ["192.168.1.5:1", "10.0.0.1:1", "172.16.0.1:1", "100.64.0.1:1", "127.0.0.1:1", "[::1]:1", "[fc00::1]:1", "[fe80::1]:1"] {
            assert!(!is_enumerable_wan(&p.parse().unwrap()), "{p} is NOT WAN");
        }
    }

    use crate::cert::respond_to_challenge;
    use crate::interface::Interface;
    use crate::quic_interface::QuicOverUdpInterface;
    use rand_core::OsRng;
    use tokio::time::timeout;

    fn fresh_signing() -> SigningKey {
        SigningKey::generate(&mut OsRng)
    }

    /// Seed the address book as if we'd received and verified `pubkey`'s
    /// announce. Lets QUIC-path tests run hermetically without a live
    /// multicast adapter (discovery is covered by its own tests).
    fn seed_peer(net: &Network, pubkey: VerifyingKey, addresses: Vec<SocketAddr>) {
        let dest = NodeAddress::from_pubkey(&pubkey);
        net.peer_book.lock().insert(
            dest,
            PeerRecord {
                pubkey: Some(pubkey),
                advertised_addresses: addresses,
                capabilities: 0,
                tcp_listen_port: 0,
                heard_direct: false,
                announce_timestamp: 0,
            },
        );
    }

    fn bind_quic(key: &SigningKey) -> Arc<QuicOverUdpInterface> {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        QuicOverUdpInterface::bind(addr, key).expect("quic bind on loopback")
    }

    /// The NeighborId of `net`'s verified connection to `peer` (the connection
    /// over which `peer` proved its identity). Used to seed routing tables in
    /// multi-hop tests with the real per-connection neighbor ids.
    fn neighbor_for(net: &Network, peer: NodeAddress) -> NeighborId {
        net.verified_neighbors
            .lock()
            .iter()
            .find(|(_, addr)| **addr == peer)
            .map(|(n, _)| n.clone())
            .expect("a verified neighbor connection for peer")
    }

    #[test]
    fn network_constructs_with_no_interfaces() {
        let identity = fresh_signing();
        let net = Network::new(identity, vec![]);
        assert_eq!(net.interface_count(), 0);
    }

    #[test]
    fn local_address_derives_from_identity() {
        let identity = fresh_signing();
        let expected = NodeAddress::from_pubkey(&identity.verifying_key());
        let net = Network::new(identity, vec![]);
        assert_eq!(net.local_address(), expected);
    }

    fn pending_tcp_probe(net: &Network, nonce: u64, verifier: &NeighborId, now: Instant) {
        net.tcp_reachability.lock().pending = Some(TcpReachabilityProbe {
            nonce,
            verifier: verifier.clone(),
            deadline: now + TCP_CONFIRM_REPLY_TIMEOUT,
            valid_for: Duration::from_secs(120),
        });
    }

    fn tcp_probe_result(net: &Network, nonce: u64, verifier: &NeighborId, reachable: bool, now: Instant) {
        net.tcp_reachability.lock().record_result(
            TcpReachabilityResultFrame { nonce, reachable },
            verifier,
            now,
        );
    }

    async fn check_tcp_listener_over_verified_path(candidate: SocketAddr, kind: InterfaceKind) -> TcpListenerStatus {
        use crate::sim::{NatModel, SimFabric};

        let fabric = SimFabric::new();
        let requester_addr = "[::ffff:127.0.0.1]:8000".parse::<SocketAddr>().unwrap();
        let verifier_addr = "203.0.113.7:8000".parse::<SocketAddr>().unwrap();
        let requester_iface: InterfaceHandle = fabric.interface_with_kind(requester_addr, NatModel::Public, kind);
        let verifier_iface: InterfaceHandle = fabric.interface_with_kind(verifier_addr, NatModel::Public, kind);
        let requester = Network::new(fresh_signing(), vec![]);
        let verifier = Network::new(fresh_signing(), vec![]);
        if kind == InterfaceKind::Tcp {
            requester.set_transport_preference(TransportPreference::Tcp);
        }
        let requester_neighbor = NeighborId(requester_addr.to_string());
        let verifier_neighbor = NeighborId(verifier_addr.to_string());
        verifier.verified_neighbors.lock().insert(requester_neighbor, requester.local_address());
        requester.verified_neighbors.lock().insert(verifier_neighbor.clone(), verifier.local_address());
        requester.register_path(
            verifier.local_address(),
            verifier_neighbor,
            Arc::clone(&requester_iface),
            PathQuality::Direct,
            true,
        );
        requester.set_tcp_listen_port(candidate.port());
        requester.set_mapped_tcp_address(Some(candidate));
        assert_eq!(requester.verified_tcp_wan_peer(), Some(verifier.local_address()));

        requester.request_tcp_reachability(&verifier.local_address(), candidate, Duration::from_secs(120))
            .await.unwrap();
        let get_frame = async |iface: &InterfaceHandle| {
            let (neighbor, bytes) = timeout(TCP_CONFIRM_REPLY_TIMEOUT, iface.recv_frame()).await.unwrap().unwrap();
            (neighbor, NetworkFrame::decode_from_wire(&bytes).unwrap())
        };
        let (neighbor, NetworkFrame::TcpReachabilityRequest(request)) = get_frame(&verifier_iface).await else {
            panic!("expected a TCP reachability request");
        };
        verifier.handle_tcp_reachability_request(request, &verifier_iface, &neighbor);
        let (neighbor, NetworkFrame::TcpReachabilityResult(result)) = get_frame(&requester_iface).await else {
            panic!("expected a TCP reachability result");
        };
        requester.tcp_reachability.lock().record_result(result, &neighbor, Instant::now());
        requester.tcp_listener_status()
    }

    #[tokio::test]
    async fn tcp_listener_probe_rejects_a_bare_tcp_accept() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let candidate = listener.local_addr().unwrap();
        let (status, ()) = tokio::join!(check_tcp_listener_over_verified_path(candidate, InterfaceKind::QuicOverUdp), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut record_type = [0];
            stream.read_exact(&mut record_type).await.unwrap();
            assert_eq!(record_type, [22], "the verifier sent a TLS handshake record");
        });
        assert_eq!(status, TcpListenerStatus::Closed);
    }

    #[tokio::test]
    async fn tcp_listener_probe_accepts_a_completed_hop_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let candidate = listener.local_addr().unwrap();
        let hop = crate::TcpHopInterface::new(&fresh_signing(), "probe-test").unwrap();
        let (status, accepted) = tokio::join!(check_tcp_listener_over_verified_path(candidate, InterfaceKind::Tcp), async {
            let (stream, _) = listener.accept().await.unwrap();
            hop.accept_over(stream).await
        });
        assert_eq!(status, TcpListenerStatus::Open { address: candidate });
        assert!(accepted.is_ok(), "{accepted:?}");
    }

    #[test]
    fn tcp_listener_negative_recheck_clears_confirmation_and_keeps_the_lan_port() {
        let net = Network::new(fresh_signing(), vec![]);
        let candidate = "203.0.113.7:8443".parse().unwrap();
        let verifier = NeighborId("verifier".into());
        let now = Instant::now();

        net.set_tcp_listen_port(4443);
        net.set_mapped_tcp_address(Some(candidate));
        assert_eq!(net.tcp_listener_status(), TcpListenerStatus::Checking);
        // The local port is the LAN path: announced before any verdict from outside.
        assert_eq!(net.announced_tcp_listen_port(), 4443);

        pending_tcp_probe(&net, 42, &verifier, now);
        tcp_probe_result(&net, 7, &verifier, true, now);
        tcp_probe_result(&net, 42, &NeighborId("another peer".into()), true, now);
        assert_eq!(net.confirmed_tcp_address(), None);

        tcp_probe_result(&net, 42, &verifier, true, now);
        assert_eq!(net.tcp_listener_status(), TcpListenerStatus::Open { address: candidate });
        assert_eq!(net.announced_tcp_listen_port(), 4443);

        pending_tcp_probe(&net, 43, &verifier, now);
        tcp_probe_result(&net, 43, &verifier, false, now);
        assert_eq!(net.tcp_listener_status(), TcpListenerStatus::Closed);
        assert_eq!(net.confirmed_tcp_address(), None);
        assert_eq!(net.announced_tcp_listen_port(), 4443, "closed from outside, still open on the LAN");
    }

    #[test]
    fn tcp_listener_candidate_changes_discard_confirmation_and_late_results() {
        let net = Network::new(fresh_signing(), vec![]);
        let first = "203.0.113.7:8443".parse().unwrap();
        let remapped = "203.0.113.7:8444".parse().unwrap();
        let new_ip = "203.0.113.8:8444".parse().unwrap();
        let verifier = NeighborId("verifier".into());
        let now = Instant::now();
        net.set_tcp_listen_port(8443);
        net.set_mapped_tcp_address(Some(first));

        for (nonce, current, next) in [(42, first, Some(remapped)), (44, remapped, Some(new_ip)), (46, new_ip, None)] {
            pending_tcp_probe(&net, nonce, &verifier, now);
            tcp_probe_result(&net, nonce, &verifier, true, now);
            net.set_mapped_tcp_address(Some(current));
            assert_eq!(net.confirmed_tcp_address(), Some(current), "same mapping renewal");
            pending_tcp_probe(&net, nonce + 1, &verifier, now);

            net.set_mapped_tcp_address(next);
            tcp_probe_result(&net, nonce + 1, &verifier, true, now);
            assert_eq!(net.confirmed_tcp_address(), None);
            assert_eq!(net.tcp_listener_status(), if next.is_some() { TcpListenerStatus::Checking } else { TcpListenerStatus::Off });
        }

        net.set_manual_tcp_address(Some(first));
        pending_tcp_probe(&net, 48, &verifier, now);
        tcp_probe_result(&net, 48, &verifier, true, now);
        assert_eq!(net.confirmed_tcp_address(), Some(first));
        net.set_tcp_listen_port(8444);
        assert_eq!(net.tcp_listener_status(), TcpListenerStatus::Off);
        net.set_mapped_tcp_address(Some(first));
        assert_eq!(net.tcp_listener_status(), TcpListenerStatus::Checking);
    }

    #[test]
    fn tcp_listener_confirmation_expires_without_a_fresh_result() {
        let net = Network::new(fresh_signing(), vec![]);
        let candidate = "203.0.113.7:8443".parse().unwrap();
        let verifier = NeighborId("verifier".into());
        let now = Instant::now();

        net.set_tcp_listen_port(8443);
        net.set_mapped_tcp_address(Some(candidate));
        pending_tcp_probe(&net, 42, &verifier, now);
        tcp_probe_result(&net, 42, &verifier, true, now);
        assert_eq!(net.confirmed_tcp_address(), Some(candidate));
        assert_eq!(
            net.tcp_reachability.lock().status(now + Duration::from_secs(120)),
            TcpListenerStatus::Checking,
        );

        pending_tcp_probe(&net, 43, &verifier, now);
        tcp_probe_result(&net, 43, &verifier, true, now);
        pending_tcp_probe(&net, 44, &verifier, now);
        let deadline = now + TCP_CONFIRM_REPLY_TIMEOUT;
        tcp_probe_result(&net, 44, &verifier, true, deadline);
        assert_eq!(net.tcp_reachability.lock().status(deadline), TcpListenerStatus::Checking);
    }

    #[test]
    fn dial_self_returns_error() {
        let identity = fresh_signing();
        let local_addr = NodeAddress::from_pubkey(&identity.verifying_key());
        let net = Network::new(identity, vec![]);
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(net.dial(local_addr));
        assert!(matches!(result, Err(NetworkError::DialSelf)));
    }

    #[test]
    fn dial_with_no_known_address_returns_error() {
        let identity = fresh_signing();
        let target = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        let net = Network::new(identity, vec![]);
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(net.dial(target));
        assert!(matches!(result, Err(NetworkError::NoPathToDestination(_))));
    }

    /// End-to-end Phase α-3 test: two Networks each with a QUIC interface.
    /// peer_book seeded directly (hermetic — no multicast adapter needed, so
    /// this runs everywhere including hostless CI). Alice dials Bob → QUIC
    /// connect + **mutual** identity challenge → verified Link. Bytes flow
    /// both ways over the point-to-point QUIC connection, never broadcast.
    #[tokio::test]
    async fn verified_quic_link_exchanges_bytes_both_ways() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let alice_addr = alice_quic.local_addr().unwrap();
        let bob_addr = bob_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(
            alice_key,
            vec![alice_quic as Arc<dyn Interface>],
        ));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));

        // Simulate discovery: each side learned the other's signed announce.
        seed_peer(&alice, bob_pub, vec![bob_addr]);
        seed_peer(&bob, alice_pub, vec![alice_addr]);

        alice.start();
        bob.start();

        let alice_to_bob = alice
            .dial(bob.local_address())
            .await
            .expect("dial + mutual challenge должны пройти");
        assert_eq!(alice_to_bob.destination(), bob.local_address());

        alice_to_bob.send(b"hello bob").await.unwrap();

        let bob_link = timeout(Duration::from_secs(5), bob.accept())
            .await
            .expect("bob должен получить verified incoming link")
            .expect("accept не должен вернуть None");
        assert_eq!(bob_link.destination(), alice.local_address());

        let received = timeout(Duration::from_secs(5), bob_link.recv())
            .await
            .expect("recv в течение 5с")
            .expect("recv ok");
        assert_eq!(received, b"hello bob");

        bob_link.send(b"hello alice").await.unwrap();
        let reply = timeout(Duration::from_secs(5), alice_to_bob.recv())
            .await
            .expect("alice получает reply")
            .expect("recv ok");
        assert_eq!(reply, b"hello alice");

        alice.shutdown();
        bob.shutdown();
    }

    /// Input sent «on two paths» reaches a peer that has only one, once.
    #[tokio::test]
    async fn input_on_two_paths_arrives_once_over_the_one_path_there_is() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let bob_addr = bob_quic.local_addr().unwrap();
        let alice = Arc::new(Network::new(alice_key, vec![alice_quic]));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic]));
        alice.start();
        bob.start();
        let link = alice.dial_at_endpoints(bob.local_address(), vec![bob_addr]).await.expect("alice dials bob");
        let bob_link = timeout(Duration::from_secs(5), bob.accept()).await.expect("accepted").expect("verified link");

        link.send_datagram_on_two_paths(b"input").await.expect("sent on the one path");
        let got = timeout(Duration::from_secs(5), bob_link.recv_datagram()).await.expect("arrives").expect("datagram");
        assert_eq!(got, b"input");
        // Negative: no second copy follows.
        assert!(timeout(Duration::from_millis(300), bob_link.recv_datagram()).await.is_err(), "one copy only");

        alice.shutdown();
        bob.shutdown();
    }

    #[tokio::test]
    async fn an_oversized_quic_datagram_leaves_the_link_usable_for_a_frame() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let bob_addr = bob_quic.local_addr().unwrap();
        let alice = Arc::new(Network::new(alice_key, vec![alice_quic]));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic]));
        alice.start();
        bob.start();

        let link = alice
            .dial_at_endpoints(bob.local_address(), vec![bob_addr])
            .await
            .expect("alice dials bob");
        let bob_link = timeout(Duration::from_secs(5), bob.accept())
            .await
            .expect("bob accepts the QUIC hop")
            .expect("verified link");

        // The outer QUIC packet needs headers too, so this is too large at any discovered MTU.
        let payload = vec![7; usize::from(omni_net_primitives::quic::QUIC_MAX_UDP_PAYLOAD_BYTES)];
        let error = link.send_datagram(&payload).await.expect_err("the datagram cannot fit");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(alice.has_transport_path(&bob.local_address(), InterfaceKind::QuicOverUdp));

        // This is the tunnel's fallback when the outer path cannot carry an inner packet as media.
        link.send(&payload).await.expect("the same link carries a reliable frame");
        let received = timeout(Duration::from_secs(5), bob_link.recv())
            .await
            .expect("bob receives the fallback frame")
            .expect("receive frame");
        assert_eq!(received, payload);
        alice.shutdown();
        bob.shutdown();
    }

    /// МЁРТВЫЙ АДРЕС ВПЕРЕДИ ЖИВОГО НЕ ДЕРЖИТ ДОЗВОН (RFC 8305, Happy Eyeballs).
    ///
    /// `dial` раньше ждал QUIC-рукопожатие на каждом адресе по очереди, и мёртвый адрес стоил
    /// полного таймаута рукопожатия, прежде чем пробовался следующий. Живые замеры: 30.1 с на
    /// мёртвом STUN-адресе при поиске по Omni-ID, 130 с на попытку при восстановлении пары
    /// (`a_fresh_beacon_is_dialled_before_the_ports_the_peer_has_already_lost`).
    #[tokio::test]
    async fn a_dead_endpoint_ahead_of_the_live_one_does_not_stall_the_dial() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let alice_addr = alice_quic.local_addr().unwrap();
        let bob_addr = bob_quic.local_addr().unwrap();
        // Сокет, который глотает всё и не отвечает никогда: QUIC Initial туда пропадает так же, как в
        // порт, который NAT пира уже закрыл.
        let black_hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let dead = black_hole.local_addr().unwrap();

        let alice = Arc::new(Network::new(alice_key, vec![alice_quic as Arc<dyn Interface>]));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));
        seed_peer(&bob, alice_pub, vec![alice_addr]);
        alice.start();
        bob.start();

        // Отрицательная половина: на одном мёртвом адресе дозвон через 3 с всё ещё висит. Значит,
        // яма действительно съедает рукопожатие, и положительная половина проходит не потому, что
        // мёртвый адрес отказывает быстро.
        seed_peer(&alice, bob_pub, vec![dead]);
        assert!(
            timeout(Duration::from_secs(3), alice.dial(bob.local_address()))
                .await
                .is_err(),
            "дозвон на один мёртвый адрес обязан висеть, пока QUIC не сдастся"
        );

        // Мёртвый адрес первым, живой вторым — порядок, в котором их и кладёт свежий маячок.
        seed_peer(&alice, bob_pub, vec![dead, bob_addr]);
        let started = Instant::now();
        let link = timeout(Duration::from_secs(5), alice.dial(bob.local_address()))
            .await
            .expect("живой адрес не обязан ждать таймаута мёртвого")
            .expect("dial + mutual challenge через живой адрес");
        assert_eq!(link.destination(), bob.local_address());
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "мёртвый адрес стоит одной задержки попытки, а не рукопожатия: {:?}",
            started.elapsed()
        );
        drop(black_hole);

        alice.shutdown();
        bob.shutdown();
    }

    /// A beacon's address does not wait for a dial that is busy with an address the peer has left: it
    /// joins that dial's race (stand 2026-12-29: 3.3 s of a cold start).
    #[tokio::test]
    async fn a_fresh_address_joins_the_dial_that_is_running() {
        let (alice_key, bob_key) = (fresh_signing(), fresh_signing());
        let bob_pub = bob_key.verifying_key();
        let (alice_quic, bob_quic) = (bind_quic(&alice_key), bind_quic(&bob_key));
        let bob_addr = bob_quic.local_addr().unwrap();
        let black_hole = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let alice = Arc::new(Network::new(
            alice_key,
            vec![alice_quic as Arc<dyn Interface>],
        ));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));
        seed_peer(&alice, bob_pub, vec![black_hole.local_addr().unwrap()]);
        alice.start();
        bob.start();
        let bob_node = bob.local_address();
        let stale = {
            let alice = Arc::clone(&alice);
            tokio::spawn(async move { alice.dial(bob_node).await })
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !stale.is_finished(),
            "the dead address holds the first dial"
        );
        let fresh = timeout(
            Duration::from_secs(2),
            alice.dial_udp_direct(bob_node, vec![bob_addr]),
        )
        .await
        .expect("the fresh address does not wait out the dead one")
        .expect("dialed");
        assert!(
            fresh.is_none(),
            "the running dial took it and holds the link"
        );
        assert_eq!(
            stale
                .await
                .unwrap()
                .expect("the running dial won with it")
                .destination(),
            bob_node
        );
        assert!(alice.dial_turns.lock().is_empty());
        alice.shutdown();
        bob.shutdown();
    }

    /// Who becomes a neighbour is asked for the contacts we have no link to, with no dial of ours: on a
    /// cold start the first to link knows the way to the rest. One put on the list later is asked for at
    /// the neighbours already there; one with a link is not asked for.
    #[tokio::test]
    async fn a_new_neighbour_is_asked_for_the_sought_peers() {
        let (a_key, b_key, c_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let (b_pub, c_pub) = (b_key.verifying_key(), c_key.verifying_key());
        let (a_quic, b_quic, c_quic) = (bind_quic(&a_key), bind_quic(&b_key), bind_quic(&c_key));
        let (b_addr, c_addr) = (b_quic.local_addr().unwrap(), c_quic.local_addr().unwrap());
        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![b_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        for net in [&a, &b, &c] {
            net.start();
        }
        let (b_node, c_node) = (b.local_address(), c.local_address());
        let _b_to_c = b.dial(c_node).await.expect("B dials C");
        a.seek(vec![b_node, c_node]);
        let _a_to_b = a.dial(b_node).await.expect("A dials B");
        let found = timeout(Duration::from_secs(3), a.next_found_way())
            .await
            .expect("B told the way");
        assert_eq!(found, Some(c_node));
        let through = a
            .dial_relay_fallback(c_node)
            .await
            .expect("a link over that way");
        assert_eq!(through.destination(), c_node);
        assert_eq!(
            a.peer_link_quality(&c_node),
            Some(LinkQuality::Relay { hops: 1 })
        );

        let asked = || b.seen_path_requests.lock().seen.len();
        let before = asked();
        a.seek(vec![node(), c_node]);
        timeout(Duration::from_secs(3), async {
            while asked() == before {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("asked at the neighbour already there");
        for net in [&a, &b, &c] {
            net.shutdown();
        }
    }

    /// Relay directory stage 2: a searcher holding only `ip:port` (Mainline shelf) dials «whoever you
    /// are», learns the relay's identity from its key and gets its card; a node that is not a relay
    /// tells it nothing and closes at once.
    #[tokio::test]
    async fn a_bare_address_reveals_a_relay_and_its_card_but_not_an_ordinary_node() {
        let (relay_key, plain_key, seeker_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let relay_node = NodeAddress::from_pubkey(&relay_key.verifying_key());
        let (relay_quic, plain_quic, seeker_quic) =
            (bind_quic(&relay_key), bind_quic(&plain_key), bind_quic(&seeker_key));
        let (relay_addr, plain_addr) = (relay_quic.local_addr().unwrap(), plain_quic.local_addr().unwrap());
        let relay = Arc::new(Network::new(relay_key, vec![relay_quic as Arc<dyn Interface>]));
        let plain = Arc::new(Network::new(plain_key, vec![plain_quic as Arc<dyn Interface>]));
        let seeker = Arc::new(Network::new(seeker_key, vec![seeker_quic as Arc<dyn Interface>]));
        relay.set_relay_card(Some(b"signed-entry".to_vec()));
        relay.start();
        plain.start();
        seeker.start();

        let (who, _link) = seeker.dial_unknown(relay_addr).await.expect("the relay answers «who are you»");
        assert_eq!(who, relay_node, "the identity comes from the key that answered");
        assert_eq!(
            seeker.request_relay_card(who, Duration::from_secs(3)).await.as_deref(),
            Some(b"signed-entry".as_slice())
        );

        let started = Instant::now();
        assert!(seeker.dial_unknown(plain_addr).await.is_err(), "an ordinary node does not answer");
        assert!(started.elapsed() < Duration::from_secs(3), "and says so at once: {:?}", started.elapsed());

        relay.shutdown();
        plain.shutdown();
        seeker.shutdown();
    }

    /// A goes only through its relay R (direct links only with R): a contact C that knows A's
    /// address and is linked to R must still reach A — refused directly, then routed through R by
    /// path discovery, no route seeded by hand (stand 2026-10-14: the contact stayed «searching»).
    #[tokio::test]
    async fn a_contact_reaches_a_relay_only_node_through_its_relay() {
        let (a_key, r_key, c_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let (a_pub, r_pub, c_pub) = (a_key.verifying_key(), r_key.verifying_key(), c_key.verifying_key());
        let (a_quic, r_quic, c_quic) = (bind_quic(&a_key), bind_quic(&r_key), bind_quic(&c_key));
        let (a_addr, r_addr, c_addr) =
            (a_quic.local_addr().unwrap(), r_quic.local_addr().unwrap(), c_quic.local_addr().unwrap());
        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let r = Arc::new(Network::new(r_key, vec![r_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));
        seed_peer(&a, r_pub, vec![r_addr]);
        seed_peer(&r, a_pub, vec![a_addr]);
        seed_peer(&r, c_pub, vec![c_addr]);
        seed_peer(&c, r_pub, vec![r_addr]);
        seed_peer(&c, a_pub, vec![a_addr]); // C knows A's address from an old beacon
        a.start();
        r.start();
        c.start();
        let (a_node, r_node) = (a.local_address(), r.local_address());
        a.keep_direct_only_with(Some(std::collections::HashSet::from([r_node]))).await;
        a.dial(r_node).await.expect("A links to its relay");
        c.dial(r_node).await.expect("C links to the relay");

        let link = timeout(Duration::from_secs(10), c.dial(a_node))
            .await
            .expect("C's dial to A settles within 10 s")
            .expect("C reaches A");
        drop(link);
        assert!(
            matches!(c.peer_link_quality(&a_node), Some(LinkQuality::Relay { .. })),
            "through the relay, not direct: {:?}",
            c.peer_link_quality(&a_node)
        );
        a.shutdown();
        r.shutdown();
        c.shutdown();
    }

    /// A public relay with a crowd of strangers on it: two of them, both behind symmetric NATs, still
    /// find each other through it, and none of the others hears whom they were looking for. Leaving the
    /// relay closes the connection on its side too.
    #[tokio::test]
    async fn a_crowded_relay_joins_two_strangers_and_tells_the_others_nothing() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let node = |addr: String, nat: NatModel| {
            let key = fresh_signing();
            let public = key.verifying_key();
            let iface = fabric.interface(addr.parse().unwrap(), nat) as Arc<dyn Interface>;
            let network = Arc::new(Network::new(key, vec![iface]));
            network.start();
            (network, public)
        };
        let relay_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let (relay, relay_pub) = node(relay_addr.to_string(), NatModel::Public);
        let relay_node = relay.local_address();
        let mut crowd = Vec::new();
        for n in 0..=PATH_REQUEST_FORWARD_NEIGHBOURS {
            let (stranger, _) = node(format!("30.0.0.{}:1", n + 1), NatModel::Public);
            seed_peer(&stranger, relay_pub, vec![relay_addr]);
            stranger.dial(relay_node).await.expect("a stranger sits on the relay");
            crowd.push(stranger);
        }
        let symmetric = |ip: &str| NatModel::Symmetric { external_ip: ip.parse().unwrap(), base_port: 40_000 };
        let (a, _) = node("10.0.0.1:1".into(), symmetric("203.0.113.1"));
        let (b, _) = node("10.0.0.2:1".into(), symmetric("203.0.113.2"));
        for side in [&a, &b] {
            seed_peer(side, relay_pub, vec![relay_addr]);
            side.dial(relay_node).await.expect("links to the relay");
        }
        timeout(Duration::from_secs(5), async {
            while relay.direct_neighbour_count() < crowd.len() + 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the relay sees them all");

        let nobody = NodeAddress::from_bytes([0xEE; 20]);
        a.discover_path(nobody).await;
        assert!(
            crowd.iter().all(|stranger| stranger.seen_path_requests.lock().seen.is_empty()),
            "a search the relay cannot answer is not sent round the crowd"
        );
        a.discover_path(b.local_address()).await;
        let hop = a.path_table.lookup(&b.local_address(), Instant::now()).expect("the relay knew the way");
        assert_eq!(hop.cost, 1, "through one relay");

        // A remembered route through a relay that is gone neither stands for the answer nor keeps the
        // new one out.
        let gone = NeighborId("20.0.0.9:1".into());
        a.path_table.remove(&b.local_address());
        a.path_table.update(b.local_address(), a.interfaces[0].id(), gone, 1, Duration::from_secs(300), Instant::now());
        assert!(a.dial_relay_fallback(b.local_address()).await.is_some(), "through the relay that is there");

        a.close_direct_with(&relay_node);
        timeout(Duration::from_secs(5), async {
            while relay.direct_neighbour_count() > crowd.len() + 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the relay's side is closed too");
        for network in crowd.iter().chain([&a, &b, &relay]) {
            network.shutdown();
        }
    }

    /// The owner's limit holds back the messages of two strangers who meet on this node,
    /// and not those of a pair the owner knows one of.
    #[tokio::test]
    async fn a_limited_relay_holds_strangers_back_and_not_a_contact() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let relay_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let relay_key = fresh_signing();
        let relay_pub = relay_key.verifying_key();
        let node = |key: SigningKey, addr: SocketAddr| {
            let network = Arc::new(Network::new(key, vec![fabric.interface(addr, NatModel::Public) as Arc<dyn Interface>]));
            network.start();
            network
        };
        let relay = node(relay_key, relay_addr);
        let a = node(fresh_signing(), "30.0.0.1:1".parse().unwrap());
        let b = node(fresh_signing(), "30.0.0.2:1".parse().unwrap());
        for side in [&a, &b] {
            seed_peer(side, relay_pub, vec![relay_addr]);
            side.dial(relay.local_address()).await.expect("links to the relay");
        }
        timeout(Duration::from_secs(5), async {
            while relay.direct_neighbour_count() < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the relay sees both");
        let to_b = a.dial_relay_fallback(b.local_address()).await.expect("a way through the relay");
        to_b.send(b"first").await.unwrap();
        let from_a = timeout(Duration::from_secs(5), b.accept()).await.expect("b hears a").expect("a link");
        assert_eq!(timeout(Duration::from_secs(5), from_a.recv()).await.unwrap().unwrap(), b"first");

        // A byte a second, and the budget is spent.
        let spend = |known: std::collections::HashSet<NodeAddress>| {
            relay.carry_limit().set(Some(1), known);
            let nobody = |n: u8| NodeAddress::from_bytes([n; 20]);
            while relay.carry_limit().admit(crate::Carried::Messages, nobody(0xE1), nobody(0xE2), 100_000) {}
        };
        spend(Default::default());
        to_b.send(b"held back").await.unwrap();
        assert!(timeout(Duration::from_millis(500), from_a.recv()).await.is_err(), "a message over the limit");

        spend([b.local_address()].into_iter().collect());
        to_b.send(b"to a contact").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(5), from_a.recv()).await.unwrap().unwrap(), b"to a contact");
        for network in [&a, &b, &relay] {
            network.shutdown();
        }
    }

    /// The other way round: A, going only through its relay R, dials a contact C linked to R — by
    /// path discovery through R, no route seeded (stand 2026-10-15: the pinned laptop had «no live
    /// path» to a contact device and could not ring it).
    #[tokio::test]
    async fn a_relay_only_node_reaches_a_contact_through_its_relay() {
        let (a_key, r_key, c_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let (a_pub, r_pub, c_pub) = (a_key.verifying_key(), r_key.verifying_key(), c_key.verifying_key());
        let (a_quic, r_quic, c_quic) = (bind_quic(&a_key), bind_quic(&r_key), bind_quic(&c_key));
        let (a_addr, r_addr, c_addr) =
            (a_quic.local_addr().unwrap(), r_quic.local_addr().unwrap(), c_quic.local_addr().unwrap());
        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let r = Arc::new(Network::new(r_key, vec![r_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));
        seed_peer(&a, r_pub, vec![r_addr]);
        seed_peer(&a, c_pub, vec![c_addr]); // A knows C's address — but keeps no direct link with it
        seed_peer(&r, a_pub, vec![a_addr]);
        seed_peer(&r, c_pub, vec![c_addr]);
        seed_peer(&c, r_pub, vec![r_addr]);
        a.start();
        r.start();
        c.start();
        let (r_node, c_node) = (r.local_address(), c.local_address());
        a.keep_direct_only_with(Some(std::collections::HashSet::from([r_node]))).await;
        a.dial(r_node).await.expect("A links to its relay");
        c.dial(r_node).await.expect("C links to the relay");

        let link = timeout(Duration::from_secs(10), a.dial(c_node))
            .await
            .expect("A's dial to C settles within 10 s")
            .expect("A reaches C");
        drop(link);
        assert!(matches!(a.peer_link_quality(&c_node), Some(LinkQuality::Relay { .. })));
        a.shutdown();
        r.shutdown();
        c.shutdown();
    }

    /// A relay-only peer pruned after a silent stretch keeps its inbox; its next routed frame must
    /// bring the path back (it used to land in the inbox while the peer stayed unreachable for good —
    /// never probed again: «no live path» to a contact whose frames were arriving, stand 2026-10-15).
    #[tokio::test]
    async fn a_pruned_relay_only_peer_comes_back_with_its_next_frame() {
        let (a_key, r_key, c_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let (a_pub, r_pub, c_pub) = (a_key.verifying_key(), r_key.verifying_key(), c_key.verifying_key());
        let (a_quic, r_quic, c_quic) = (bind_quic(&a_key), bind_quic(&r_key), bind_quic(&c_key));
        let (a_addr, r_addr, c_addr) =
            (a_quic.local_addr().unwrap(), r_quic.local_addr().unwrap(), c_quic.local_addr().unwrap());
        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let r = Arc::new(Network::new(r_key, vec![r_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));
        seed_peer(&a, r_pub, vec![r_addr]);
        seed_peer(&r, a_pub, vec![a_addr]);
        seed_peer(&r, c_pub, vec![c_addr]);
        seed_peer(&c, r_pub, vec![r_addr]);
        a.start();
        r.start();
        c.start();
        let (r_node, c_node, a_node) = (r.local_address(), c.local_address(), a.local_address());
        a.dial(r_node).await.expect("A links to the relay");
        c.dial(r_node).await.expect("C links to the relay");
        let a_to_c = timeout(Duration::from_secs(10), a.dial(c_node)).await.unwrap().expect("A reaches C via R");
        a_to_c.send(b"first").await.expect("first frame");
        let _ = timeout(Duration::from_secs(5), c.accept()).await.expect("C gets A's link");
        assert!(c.peer_link_quality(&a_node).is_some());

        c.prune_relay_only_peer(a_node);
        assert!(c.peer_link_quality(&a_node).is_none(), "pruned");
        a_to_c.send(b"still here").await.expect("next frame");
        timeout(Duration::from_secs(5), async {
            while c.peer_link_quality(&a_node).is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the next routed frame brings A's path back");
        a.shutdown();
        r.shutdown();
        c.shutdown();
    }

    // --- friend-exit stage 1: an inner QUIC tunnel inside a Link (docs/architecture/friend-exit-proxy.md)

    /// Three nodes on loopback. `relayed` — A and C know only B, and A's link to C is routed through B
    /// (no direct path A–C); else A dials C straight. Returns the nodes (to shut down) and both ends of
    /// A's link to C.
    async fn tunnel_trio(relayed: bool) -> (Vec<Arc<Network>>, Arc<Link>, Arc<Link>) {
        let keys = [fresh_signing(), fresh_signing(), fresh_signing()];
        let pubs: Vec<_> = keys.iter().map(|k| k.verifying_key()).collect();
        let quics: Vec<_> = keys.iter().map(bind_quic).collect();
        let addrs: Vec<_> = quics.iter().map(|q| q.local_addr().unwrap()).collect();
        let ids: Vec<_> = quics.iter().map(|q| q.id()).collect();
        let nets: Vec<Arc<Network>> = keys
            .into_iter()
            .zip(quics)
            .map(|(key, quic)| Arc::new(Network::new(key, vec![quic as Arc<dyn Interface>])))
            .collect();
        let (a, b, c) = (&nets[0], &nets[1], &nets[2]);
        seed_peer(a, pubs[1], vec![addrs[1]]);
        seed_peer(b, pubs[0], vec![addrs[0]]);
        seed_peer(b, pubs[2], vec![addrs[2]]);
        seed_peer(c, pubs[1], vec![addrs[1]]);
        if !relayed {
            seed_peer(a, pubs[2], vec![addrs[2]]);
            seed_peer(c, pubs[0], vec![addrs[0]]);
        }
        for net in &nets {
            net.start();
        }
        let _a_b = a.dial(b.local_address()).await.expect("A dials B");
        let _ = timeout(Duration::from_secs(5), b.accept()).await.expect("B accepts A");
        let _b_c = b.dial(c.local_address()).await.expect("B dials C");
        let _ = timeout(Duration::from_secs(5), c.accept()).await.expect("C accepts B");
        if relayed {
            let now = Instant::now();
            let ttl = Duration::from_secs(300);
            a.path_table().update(c.local_address(), ids[0].clone(), neighbor_for(a, b.local_address()), 2, ttl, now);
            b.path_table().update(c.local_address(), ids[1].clone(), neighbor_for(b, c.local_address()), 1, ttl, now);
            b.path_table().update(a.local_address(), ids[1].clone(), neighbor_for(b, a.local_address()), 1, ttl, now);
        }
        let a_to_c = timeout(Duration::from_secs(10), a.dial(c.local_address())).await.expect("dial in time").expect("A dials C");
        // The far end comes up with the first payload; it is the tunnel's own (C's inbox is the tunnel's).
        a_to_c.send(b"open").await.unwrap();
        let c_from_a = timeout(Duration::from_secs(5), c.accept()).await.expect("C accepts A").expect("a link");
        assert_eq!(timeout(Duration::from_secs(5), c_from_a.recv()).await.unwrap().unwrap(), b"open");
        if relayed {
            assert_ne!(a.peer_link_quality(&c.local_address()), Some(LinkQuality::Direct), "A–C is relayed");
        }
        (nets, Arc::new(a_to_c), Arc::new(c_from_a))
    }

    /// Both ends of an inner QUIC connection over A's link to C.
    async fn tunnel_pair(
        a_to_c: &Arc<Link>,
        c_from_a: &Arc<Link>,
        plane: crate::link_tunnel::TunnelPlane,
        impairment: crate::link_tunnel::TunnelImpairment,
        idle: Duration,
    ) -> (quinn::Endpoint, quinn::Connection, quinn::Connection, [Arc<crate::link_tunnel::TunnelCounters>; 2]) {
        use crate::link_tunnel::{own_link_inboxes, tunnel_endpoint, LinkTunnelSocket, TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME};
        let a_in = own_link_inboxes(Arc::clone(a_to_c), plane);
        let c_in = own_link_inboxes(Arc::clone(c_from_a), plane);
        let client_socket = LinkTunnelSocket::start(Arc::clone(a_to_c), Vec::new(), a_in, plane, true, impairment);
        let server_socket = LinkTunnelSocket::start(Arc::clone(c_from_a), Vec::new(), c_in, plane, false, impairment);
        let counters = [client_socket.counters(), server_socket.counters()];
        let (a_id, c_id) = (crate::link_tunnel::TunnelIdentity::generate().unwrap(), crate::link_tunnel::TunnelIdentity::generate().unwrap());
        let client = tunnel_endpoint(client_socket, &a_id, c_id.fingerprint(), false, idle).unwrap();
        let server = tunnel_endpoint(server_socket, &c_id, a_id.fingerprint(), true, idle).unwrap();
        let accepting = tokio::spawn(async move {
            let incoming = server.accept().await.expect("an incoming tunnel");
            let connection = incoming.await.expect("the tunnel handshake on C");
            (server, connection)
        });
        let connection = timeout(Duration::from_secs(10), client.connect(TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME).unwrap())
            .await
            .expect("handshake in time")
            .expect("the tunnel handshake on A");
        let (server, accepted) = accepting.await.unwrap();
        // Keep C's endpoint alive with its connection.
        std::mem::forget(server);
        (client, connection, accepted, counters)
    }

    /// Deterministic bytes for stream `n`, so either end can check what it got.
    fn stream_bytes(n: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i as u32).wrapping_mul(2654435761).wrapping_add(u32::from(n)).to_le_bytes()[1]).collect()
    }

    /// Stage 1's correctness half, through a relay with loss and reordering injected: several streams
    /// at once carry distinct bytes both ways intact; a stream half-closed by A still gets C's whole
    /// answer; and when the relay goes away mid-transfer, the open streams end with an error instead
    /// of hanging. On both planes of the link.
    #[tokio::test]
    async fn an_inner_quic_tunnel_through_a_relay_carries_parallel_streams_intact_and_fails_cleanly() {
        use crate::link_tunnel::{TunnelImpairment, TunnelPlane};
        for plane in [TunnelPlane::Frames, TunnelPlane::Datagrams] {
            let (nets, a_to_c, c_from_a) = tunnel_trio(true).await;
            let impairment = TunnelImpairment { drop_one_in: 40, reorder_one_in: 7, datagram_limit: 0 };
            let (_client, a_conn, c_conn, _) = tunnel_pair(&a_to_c, &c_from_a, plane, impairment, Duration::from_secs(3)).await;

            // C: for every stream, read A's bytes to the end, check them, answer with its own.
            let serving = tokio::spawn(async move {
                let mut served = 0;
                while let Ok((mut send, mut recv)) = c_conn.accept_bi().await {
                    tokio::spawn(async move {
                        let mut head = [0_u8; 1];
                        recv.read_exact(&mut head).await.unwrap();
                        let got = recv.read_to_end(1 << 22).await.unwrap();
                        assert_eq!(got, stream_bytes(head[0], got.len()), "A's bytes on stream {}", head[0]);
                        send.write_all(&stream_bytes(head[0].wrapping_add(100), 200_000)).await.unwrap();
                        send.finish().unwrap();
                        let _ = send.stopped().await;
                    });
                    served += 1;
                }
                served
            });

            let mut streams = Vec::new();
            for n in 0..4_u8 {
                let a_conn = a_conn.clone();
                streams.push(tokio::spawn(async move {
                    let (mut send, mut recv) = a_conn.open_bi().await.unwrap();
                    send.write_all(&[n]).await.unwrap();
                    send.write_all(&stream_bytes(n, 300_000)).await.unwrap();
                    // Half-close: A is done writing; C's answer still comes in full.
                    send.finish().unwrap();
                    let answer = recv.read_to_end(1 << 22).await.unwrap();
                    assert_eq!(answer, stream_bytes(n.wrapping_add(100), 200_000), "C's answer on stream {n}");
                }));
            }
            for stream in streams {
                timeout(Duration::from_secs(30), stream).await.expect("stream in time").unwrap();
            }

            // The relay goes away mid-transfer: an open stream ends with an error, within the idle limit.
            let (mut send, _recv) = a_conn.open_bi().await.unwrap();
            send.write_all(&[9]).await.unwrap();
            nets[1].shutdown();
            let writing = async {
                loop {
                    if send.write_all(&[0_u8; 16 * 1024]).await.is_err() {
                        return;
                    }
                }
            };
            timeout(Duration::from_secs(10), writing).await.expect("the broken path ends the stream, not a hang");
            drop(serving);
            for net in nets {
                net.shutdown();
            }
            eprintln!("tunnel {plane:?}: ok");
        }
    }

    /// A hop whose datagrams cannot hold a full inner packet (a small MTU) slows the tunnel but does
    /// not break it: what does not fit goes as a frame, and the stream still arrives intact.
    #[tokio::test]
    async fn a_tunnel_over_a_path_with_small_datagrams_falls_back_to_frames() {
        use crate::link_tunnel::{TunnelImpairment, TunnelPlane};
        let (nets, a_to_c, c_from_a) = tunnel_trio(true).await;
        let small = TunnelImpairment { datagram_limit: 1000, ..TunnelImpairment::default() };
        let (_client, a_conn, c_conn, counters) =
            tunnel_pair(&a_to_c, &c_from_a, TunnelPlane::Datagrams, small, Duration::from_secs(3)).await;
        let echo = tokio::spawn(async move {
            let (mut send, mut recv) = c_conn.accept_bi().await.unwrap();
            let got = recv.read_to_end(1 << 22).await.unwrap();
            send.write_all(&got).await.unwrap();
            send.finish().unwrap();
            let _ = send.stopped().await;
        });
        let (mut send, mut recv) = a_conn.open_bi().await.unwrap();
        send.write_all(&stream_bytes(3, 500_000)).await.unwrap();
        send.finish().unwrap();
        let back = timeout(Duration::from_secs(20), recv.read_to_end(1 << 22)).await.unwrap().unwrap();
        assert_eq!(back, stream_bytes(3, 500_000));
        let fallbacks = counters[0].frame_fallbacks.load(std::sync::atomic::Ordering::Relaxed);
        assert!(fallbacks > 100, "full packets went as frames: {fallbacks}");
        echo.await.unwrap();
        for net in nets {
            net.shutdown();
        }
    }

    /// The inner TLS takes only the certificates whose fingerprints the two ends exchanged: a client
    /// that pinned another certificate, or a server that expects another client, gets no connection —
    /// so a relay on the path, or an old session's certificate, cannot stand in for either end.
    #[tokio::test]
    async fn a_tunnel_handshake_with_a_certificate_other_than_the_pinned_one_fails() {
        use crate::link_tunnel::{own_link_inboxes, tunnel_endpoint, LinkTunnelSocket, TunnelIdentity, TunnelPlane, TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME};
        let (a_id, c_id, stranger) = (TunnelIdentity::generate().unwrap(), TunnelIdentity::generate().unwrap(), TunnelIdentity::generate().unwrap());
        // Wrong pin on each side in turn (A expects the stranger; C expects the stranger), each on a
        // fresh link so nothing of one attempt reads the other's packets.
        // The last case is the control: the right pins in the same harness connect.
        for (a_pins, c_pins, works) in [
            (stranger.fingerprint(), a_id.fingerprint(), false),
            (c_id.fingerprint(), stranger.fingerprint(), false),
            (c_id.fingerprint(), a_id.fingerprint(), true),
        ] {
            let (nets, a_to_c, c_from_a) = tunnel_trio(false).await;
            let a_in = own_link_inboxes(Arc::clone(&a_to_c), TunnelPlane::Datagrams);
            let c_in = own_link_inboxes(Arc::clone(&c_from_a), TunnelPlane::Datagrams);
            let a_sock = LinkTunnelSocket::start(Arc::clone(&a_to_c), Vec::new(), a_in, TunnelPlane::Datagrams, true, Default::default());
            let c_sock = LinkTunnelSocket::start(Arc::clone(&c_from_a), Vec::new(), c_in, TunnelPlane::Datagrams, false, Default::default());
            let client = tunnel_endpoint(a_sock, &a_id, a_pins, false, Duration::from_secs(3)).unwrap();
            let server = tunnel_endpoint(c_sock, &c_id, c_pins, true, Duration::from_secs(3)).unwrap();
            let accepting = tokio::spawn(async move {
                match server.accept().await {
                    Some(incoming) => incoming.await.is_ok(),
                    None => false,
                }
            });
            let dialed = timeout(Duration::from_secs(8), client.connect(TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME).unwrap()).await;
            let client_up = matches!(dialed, Ok(Ok(_)));
            let server_up = timeout(Duration::from_secs(8), accepting).await.unwrap().unwrap();
            assert_eq!(client_up && server_up, works, "pins a={a_pins:?} c={c_pins:?}");
            for net in nets {
                net.shutdown();
            }
        }
    }

    /// Stage 1's measurement half (`cargo test -p omni-network tunnel_throughput -- --ignored --nocapture`):
    /// one stream of 32 MiB A → C, and 20 stream opens, for each plane, direct and through a relay;
    /// next to it, the same bytes over the link's own bulk stream (direct only — it does not pass a
    /// relay). Loopback: the numbers compare the planes and the cost of a hop, not a real line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "measurement, prints numbers"]
    async fn tunnel_throughput_by_plane_and_path() {
        use crate::link_tunnel::{TunnelImpairment, TunnelPlane};
        const BYTES: usize = 32 << 20;
        for relayed in [false, true] {
            for plane in [TunnelPlane::Frames, TunnelPlane::Datagrams] {
                let (nets, a_to_c, c_from_a) = tunnel_trio(relayed).await;
                let (_client, a_conn, c_conn, counters) =
                    tunnel_pair(&a_to_c, &c_from_a, plane, TunnelImpairment::default(), Duration::from_secs(10)).await;
                let sink = tokio::spawn(async move {
                    let mut total = 0_usize;
                    while let Ok((mut send, mut recv)) = c_conn.accept_bi().await {
                        let mut buffer = vec![0_u8; 64 * 1024];
                        while let Ok(Some(n)) = recv.read(&mut buffer).await {
                            total += n;
                        }
                        let _ = send.write_all(b"k").await;
                        let _ = send.finish();
                    }
                    total
                });
                let mut opens = Vec::new();
                for _ in 0..20 {
                    let started = Instant::now();
                    let (mut send, mut recv) = a_conn.open_bi().await.unwrap();
                    send.write_all(b"x").await.unwrap();
                    send.finish().unwrap();
                    let _ = recv.read_to_end(16).await;
                    opens.push(started.elapsed());
                }
                opens.sort();
                let started = Instant::now();
                let (mut send, mut recv) = a_conn.open_bi().await.unwrap();
                let chunk = vec![7_u8; 64 * 1024];
                for _ in 0..BYTES / chunk.len() {
                    send.write_all(&chunk).await.unwrap();
                }
                send.finish().unwrap();
                let _ = recv.read_to_end(16).await;
                let elapsed = started.elapsed();
                let mbit = (BYTES as f64 * 8.0) / elapsed.as_secs_f64() / 1e6;
                eprintln!(
                    "tunnel path={} plane={plane:?}: {mbit:.0} Mbit/s, stream open p50={:?} p95={:?}, rtt={:?}, lost={}",
                    if relayed { "A-B-C" } else { "A-C" },
                    opens[10],
                    opens[19],
                    a_conn.rtt(),
                    a_conn.stats().path.lost_packets,
                );
                let [out, inn] = &counters;
                eprintln!(
                    "    A out={} send_failures={} frame_fallbacks={} | C in={} dropped_at_queue={}",
                    out.packets_out.load(std::sync::atomic::Ordering::Relaxed),
                    out.send_failures.load(std::sync::atomic::Ordering::Relaxed),
                    out.frame_fallbacks.load(std::sync::atomic::Ordering::Relaxed),
                    inn.packets_in.load(std::sync::atomic::Ordering::Relaxed),
                    inn.dropped_in.load(std::sync::atomic::Ordering::Relaxed),
                );
                drop(sink);
                for net in nets {
                    net.shutdown();
                }
            }
        }
        // Reference: the direct link's own bulk stream (the plane files ride).
        let (nets, a_to_c, c_from_a) = tunnel_trio(false).await;
        let receiving = tokio::spawn({
            let c = Arc::clone(&nets[2]);
            async move {
                let (_peer, mut bulk) = c.recv_bulk_stream().await.unwrap();
                let mut sink = tokio::io::sink();
                tokio::io::copy(&mut bulk.recv, &mut sink).await.unwrap()
            }
        });
        let _ = c_from_a;
        let started = Instant::now();
        let mut bulk = a_to_c.open_bulk_stream().await.unwrap();
        let chunk = vec![7_u8; 64 * 1024];
        for _ in 0..BYTES / chunk.len() {
            tokio::io::AsyncWriteExt::write_all(&mut bulk.send, &chunk).await.unwrap();
        }
        tokio::io::AsyncWriteExt::shutdown(&mut bulk.send).await.unwrap();
        let received = timeout(Duration::from_secs(60), receiving).await.unwrap().unwrap();
        let mbit = (received as f64 * 8.0) / started.elapsed().as_secs_f64() / 1e6;
        eprintln!("reference path=A-C bulk stream: {mbit:.0} Mbit/s");
        for net in nets {
            net.shutdown();
        }
    }

    /// Phase β multi-hop, end-to-end: A — B — C where A has **no** direct link
    /// to C. A dials C (routed via its verified link to B), sends a frame; B
    /// relays it to C; C accepts an **on-demand** incoming Link and receives the
    /// bytes; then C replies back along the reverse path C → B → A. Exercises the
    /// originating half (`dial_multihop`), the relay (`decide_data_forward`), and
    /// the relaxed delivery gate (route by origin identity + on-demand incoming
    /// Link). См. ADR mesh-multihop-identity-delivery.md.
    #[tokio::test]
    async fn multi_hop_data_delivered_a_via_b_to_c() {
        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (a_pub, b_pub, c_pub) = (
            a_key.verifying_key(),
            b_key.verifying_key(),
            c_key.verifying_key(),
        );

        let a_quic = bind_quic(&a_key);
        let b_quic = bind_quic(&b_key);
        let c_quic = bind_quic(&c_key);
        let a_addr = a_quic.local_addr().unwrap();
        let b_addr = b_quic.local_addr().unwrap();
        let c_addr = c_quic.local_addr().unwrap();
        let a_iface_id = a_quic.id();
        let b_iface_id = b_quic.id();

        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![b_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));

        // Discovery seeded for the *adjacent* hops only: A↔B and B↔C. A never
        // learns C's address — it can only reach C multi-hop.
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);

        a.start();
        b.start();
        c.start();

        // Bring up the two direct links; accept on the responder side so both
        // ends are mutually verified before we read their neighbor ids.
        let _a_to_b = a.dial(b.local_address()).await.expect("A dials B");
        let _b_from_a = timeout(Duration::from_secs(5), b.accept())
            .await
            .expect("B accepts A within 5s")
            .expect("accept not None");
        let _b_to_c = b.dial(c.local_address()).await.expect("B dials C");
        let _c_from_b = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts B within 5s")
            .expect("accept not None");

        let a_node = a.local_address();
        let c_node = c.local_address();

        // Seed routing as multi-hop announce propagation eventually would:
        // A→C (cost 2) via its B-neighbor; B→C (cost 1) direct; B→A (cost 1)
        // direct (the reverse path so C's reply can route back).
        let now = Instant::now();
        let ttl = Duration::from_secs(300);
        a.path_table().update(
            c_node,
            a_iface_id.clone(),
            neighbor_for(&a, b.local_address()),
            2,
            ttl,
            now,
        );
        b.path_table().update(
            c_node,
            b_iface_id.clone(),
            neighbor_for(&b, c.local_address()),
            1,
            ttl,
            now,
        );
        b.path_table().update(
            a_node,
            b_iface_id.clone(),
            neighbor_for(&b, a.local_address()),
            1,
            ttl,
            now,
        );

        // A dials C — no direct address, so this resolves the multi-hop route
        // over the verified B-neighbor without challenging C.
        let a_to_c = a
            .dial(c.local_address())
            .await
            .expect("A dials C over multi-hop route");
        assert_eq!(a_to_c.destination(), c.local_address());

        a_to_c.send(b"hi C, from A via B").await.unwrap();

        // C accepts an on-demand incoming Link for origin A and receives bytes.
        let c_from_a = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts on-demand multi-hop link within 5s")
            .expect("accept not None");
        assert_eq!(c_from_a.destination(), a_node);
        let got = timeout(Duration::from_secs(5), c_from_a.recv())
            .await
            .expect("recv within 5s")
            .expect("recv ok");
        assert_eq!(got, b"hi C, from A via B");

        // Reply along the reverse path C → B → A.
        c_from_a.send(b"ack from C").await.unwrap();
        let reply = timeout(Duration::from_secs(5), a_to_c.recv())
            .await
            .expect("A receives reply within 5s")
            .expect("recv ok");
        assert_eq!(reply, b"ack from C");

        // R2: the same multi-hop path carries MEDIA too. A sends a datagram to C; B relays it (the
        // datagram Forward branch, mirroring decide_data_forward); C delivers it to the routed Link
        // by the envelope's `from` (its datagram inbox is now wired in register_routed_link_channels,
        // which dropped the sender before R2.3). Loopback QUIC datagram loss is ~nil, so one send.
        let media = vec![0x5Au8; 160];
        a_to_c.send_datagram(&media).await.unwrap();
        let got_media = timeout(Duration::from_secs(5), c_from_a.recv_datagram())
            .await
            .expect("C receives relayed media datagram within 5s")
            .expect("recv_datagram ok");
        assert_eq!(got_media, media, "relayed media bytes preserved over A→B→C");

        // With B's owner's limit spent, a call between strangers is held back; with one of them known to
        // the owner it goes on.
        for (known, passes) in [(None, false), (Some(c.local_address()), true)] {
            b.carry_limit().set(Some(1), known.into_iter().collect());
            let nobody = |n: u8| NodeAddress::from_bytes([n; 20]);
            while b.carry_limit().admit(crate::Carried::Messages, nobody(0xE1), nobody(0xE2), 100_000) {}
            a_to_c.send_datagram(&media).await.unwrap();
            assert_eq!(timeout(Duration::from_secs(1), c_from_a.recv_datagram()).await.is_ok(), passes);
        }

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// R3 reactive discovery, end-to-end: A — B — C where A has **no** seeded route to C (unlike
    /// `multi_hop_data_delivered_a_via_b_to_c`, which hand-seeds the path_tables). A dials C →
    /// `discover_path` floods a PathRequest → B relays it → C (the target) replies → the reply routes
    /// back, filling A's route → `dial_multihop` reaches C and a frame is delivered. This is the proof
    /// that "one connected peer → reach the whole mesh" works ORGANICALLY (announce is single-hop, so
    /// the path_table never learns cost≥2 routes on its own). See docs/decisions/omni-network-model.md.
    #[tokio::test]
    async fn reactive_path_discovery_reaches_c_with_no_seeded_route() {
        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (a_pub, b_pub, c_pub) = (
            a_key.verifying_key(),
            b_key.verifying_key(),
            c_key.verifying_key(),
        );

        let a_quic = bind_quic(&a_key);
        let b_quic = bind_quic(&b_key);
        let c_quic = bind_quic(&c_key);
        let a_addr = a_quic.local_addr().unwrap();
        let b_addr = b_quic.local_addr().unwrap();
        let c_addr = c_quic.local_addr().unwrap();

        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![b_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));

        // Adjacent hops only: A↔B and B↔C. A never learns C's address.
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);

        a.start();
        b.start();
        c.start();

        // Bring up the two direct links (mutually verified).
        let _a_to_b = a.dial(b.local_address()).await.expect("A dials B");
        let _b_from_a = timeout(Duration::from_secs(5), b.accept())
            .await
            .expect("B accepts A within 5s")
            .expect("accept not None");
        let _b_to_c = b.dial(c.local_address()).await.expect("B dials C");
        let _c_from_b = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts B within 5s")
            .expect("accept not None");

        // NO path_table seeding — A must DISCOVER the route to C reactively.
        assert!(
            a.path_table().lookup(&c.local_address(), Instant::now()).is_none(),
            "precondition: A has no seeded route to C"
        );

        // A dials C: no direct address + no known route → flood PathRequest → discover via B →
        // dial_multihop over the learned route.
        let a_to_c = timeout(Duration::from_secs(8), a.dial(c.local_address()))
            .await
            .expect("dial completes within 8s")
            .expect("A reaches C purely via reactive path discovery");
        assert_eq!(a_to_c.destination(), c.local_address());

        a_to_c.send(b"hi C, discovered via B").await.unwrap();
        let c_from_a = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts the on-demand multi-hop link within 5s")
            .expect("accept not None");
        let got = timeout(Duration::from_secs(5), c_from_a.recv())
            .await
            .expect("recv within 5s")
            .expect("recv ok");
        assert_eq!(got, b"hi C, discovered via B");

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// R2 durable relay session: a relay must carry the WHOLE omni-session like a
    /// direct link — reliable chat AND the media-datagram (audio/video) plane — and
    /// keep carrying BOTH long after the pairing burst, not just while the R3 route is
    /// fresh. Topology A—B(relay)—C (A and C never link directly). After establishing
    /// the relayed Link we let real time pass beyond the liveness dead-window
    /// (`LIVENESS_DEAD_AFTER`), so the "one-shot path, not a maintained link" decay
    /// (docs/bugs/relay-pairing-approval-gap.md) would surface as a dropped second
    /// frame / datagram. Guards the invariant "relay carries the whole session like a
    /// direct link" (CONTRIBUTING.md). ~22 s real-time (liveness ticks are wall-clock).
    #[tokio::test]
    async fn relay_carries_whole_session_durably_past_liveness_window() {
        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (a_pub, b_pub, c_pub) = (
            a_key.verifying_key(),
            b_key.verifying_key(),
            c_key.verifying_key(),
        );

        let a_quic = bind_quic(&a_key);
        let b_quic = bind_quic(&b_key);
        let c_quic = bind_quic(&c_key);
        let a_addr = a_quic.local_addr().unwrap();
        let b_addr = b_quic.local_addr().unwrap();
        let c_addr = c_quic.local_addr().unwrap();

        let a = Arc::new(Network::new(a_key, vec![a_quic as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![b_quic as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![c_quic as Arc<dyn Interface>]));

        // Adjacent hops only: A↔B and B↔C. A never learns C's address directly.
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&b, a_pub, vec![a_addr]);
        seed_peer(&b, c_pub, vec![c_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);

        a.start();
        b.start();
        c.start();

        // Bring up the two direct links (mutually verified), then reactively discover
        // the route A→C through B and open the relayed Link.
        let _a_to_b = a.dial(b.local_address()).await.expect("A dials B");
        let _b_from_a = timeout(Duration::from_secs(5), b.accept())
            .await
            .expect("B accepts A within 5s")
            .expect("accept not None");
        let _b_to_c = b.dial(c.local_address()).await.expect("B dials C");
        let _c_from_b = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts B within 5s")
            .expect("accept not None");

        let a_to_c = timeout(Duration::from_secs(8), a.dial(c.local_address()))
            .await
            .expect("dial completes within 8s")
            .expect("A reaches C via reactive path discovery");

        // Sanity: the relay carries the first reliable frame.
        a_to_c.send(b"chat #1 (fresh route)").await.unwrap();
        let c_from_a = timeout(Duration::from_secs(5), c.accept())
            .await
            .expect("C accepts the relayed link within 5s")
            .expect("accept not None");
        let got1 = timeout(Duration::from_secs(5), c_from_a.recv())
            .await
            .expect("recv #1 within 5s")
            .expect("recv ok");
        assert_eq!(got1, b"chat #1 (fresh route)");

        // Let real time pass beyond the liveness dead-window. A self-maintaining relay
        // link keeps A↔B and B↔C alive (ping/pong) and B's route to C fresh, so the
        // session must still flow. A "one-shot path" would have decayed by now.
        tokio::time::sleep(LIVENESS_DEAD_AFTER + Duration::from_secs(5)).await;

        // The relay still believes it can reach C (route maintained, not expired).
        assert!(
            b.path_table()
                .lookup(&c.local_address(), Instant::now())
                .is_some(),
            "relay B must still hold a route to C past the liveness window"
        );

        // Reliable chat STILL rides the relay.
        a_to_c.send(b"chat #2 (after idle)").await.unwrap();
        let got2 = timeout(Duration::from_secs(5), c_from_a.recv())
            .await
            .expect("recv #2 within 5s — chat must still ride the relay after the idle window")
            .expect("recv ok");
        assert_eq!(got2, b"chat #2 (after idle)");

        // The media-datagram plane (audio/video) ALSO still rides the relay.
        a_to_c
            .send_datagram(b"media after idle")
            .await
            .unwrap();
        let dg = timeout(Duration::from_secs(5), c_from_a.recv_datagram())
            .await
            .expect("recv datagram within 5s — media must ride the relay like a direct link")
            .expect("recv_datagram ok");
        assert_eq!(dg, b"media after idle");

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// P1 reflexive discovery over real QUIC: Alice dials Bob; Bob (the acceptor)
    /// reports back the source address it saw Alice connect from; Alice records
    /// it as a reflexive observation. (Two nodes give one observer each, so NAT
    /// class stays Unknown — cone-vs-symmetric needs the multi-node net-sim; here
    /// we prove the observe→report→record wire mechanism.) Review §4.1A.
    #[tokio::test]
    async fn acceptor_reports_reflexive_address_to_dialer() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let alice_addr = alice_quic.local_addr().unwrap();
        let bob_addr = bob_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(alice_key, vec![alice_quic as Arc<dyn Interface>]));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));

        seed_peer(&alice, bob_pub, vec![bob_addr]);
        seed_peer(&bob, alice_pub, vec![alice_addr]);

        alice.start();
        bob.start();

        let _link = alice
            .dial(bob.local_address())
            .await
            .expect("dial + mutual challenge");

        // Bob reports its observation after it verifies Alice (just after Alice's
        // dial returns) — poll until Alice has recorded it.
        let observed = timeout(Duration::from_secs(5), async {
            loop {
                let got = { alice.reflexive_observations.lock().values().next().copied() };
                if let Some(addr) = got {
                    break addr;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("alice should receive an ObservedAddress within 5s");

        // It's Alice's own source address as Bob saw it — loopback in this test.
        assert!(
            observed.ip().is_loopback(),
            "expected loopback observed addr, got {observed}"
        );

        alice.shutdown();
        bob.shutdown();
    }

    /// Net-sim harness smoke: two real Networks pair + exchange bytes over the
    /// in-process `SimFabric` (no sockets). Proves the sim is a valid Interface
    /// for the full dial + mutual-challenge + accept + data path — the foundation
    /// for deterministic NAT/relay/partition gates (P1/P2). См. external review §5.
    #[tokio::test]
    async fn pairs_and_exchanges_bytes_over_sim_fabric() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let alice_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let bob_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();

        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice = Arc::new(Network::new(
            alice_key,
            vec![fabric.interface(alice_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let bob = Arc::new(Network::new(
            bob_key,
            vec![fabric.interface(bob_addr, NatModel::Public) as Arc<dyn Interface>],
        ));

        seed_peer(&alice, bob_pub, vec![bob_addr]);
        seed_peer(&bob, alice_pub, vec![alice_addr]);

        alice.start();
        bob.start();

        let a2b = alice
            .dial(bob.local_address())
            .await
            .expect("dial + mutual challenge over sim fabric");
        a2b.send(b"hi over sim").await.unwrap();

        let blink = timeout(Duration::from_secs(5), bob.accept())
            .await
            .expect("bob accepts within 5s")
            .expect("link");
        let got = timeout(Duration::from_secs(5), blink.recv())
            .await
            .expect("recv within 5s")
            .expect("recv ok");
        assert_eq!(got, b"hi over sim");

        alice.shutdown();
        bob.shutdown();
    }

    /// Drive a node behind `nat` dialing two public observers over the sim
    /// fabric; return the NAT class it infers from their reflexive reports. This
    /// is the P1 gate: end-to-end cone-vs-symmetric detection (review §4.1A).
    async fn observed_nat_class(nat: crate::sim::NatModel) -> NatClass {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let n_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let m1_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let m2_addr: SocketAddr = "20.0.0.2:1".parse().unwrap();

        let n_key = fresh_signing();
        let m1_key = fresh_signing();
        let m2_key = fresh_signing();
        let m1_pub = m1_key.verifying_key();
        let m2_pub = m2_key.verifying_key();

        let n = Arc::new(Network::new(
            n_key,
            vec![fabric.interface(n_addr, nat) as Arc<dyn Interface>],
        ));
        let m1 = Arc::new(Network::new(
            m1_key,
            vec![fabric.interface(m1_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let m2 = Arc::new(Network::new(
            m2_key,
            vec![fabric.interface(m2_addr, NatModel::Public) as Arc<dyn Interface>],
        ));

        // N knows the two public observers; it dials each (it's the NAT'd party,
        // so each acceptor sees N's mapped source and reports it back).
        seed_peer(&n, m1_pub, vec![m1_addr]);
        seed_peer(&n, m2_pub, vec![m2_addr]);

        n.start();
        m1.start();
        m2.start();

        n.dial(m1.local_address()).await.expect("dial m1");
        n.dial(m2.local_address()).await.expect("dial m2");

        timeout(Duration::from_secs(5), async {
            loop {
                if n.reflexive_observations.lock().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("two reflexive observations within 5s");

        let class = infer_reflexive(&n.reflexive_observations.lock()).class;
        n.shutdown();
        m1.shutdown();
        m2.shutdown();
        class
    }

    #[tokio::test]
    async fn net_sim_detects_cone_as_endpoint_independent() {
        let external: SocketAddr = "203.0.113.9:40000".parse().unwrap();
        let class = observed_nat_class(crate::sim::NatModel::Cone { external }).await;
        assert_eq!(class, NatClass::EndpointIndependent);
    }

    #[tokio::test]
    async fn net_sim_detects_symmetric_as_address_dependent() {
        let class = observed_nat_class(crate::sim::NatModel::Symmetric {
            external_ip: "203.0.113.9".parse().unwrap(),
            base_port: 40000,
        })
        .await;
        assert_eq!(class, NatClass::AddressDependent);
    }

    /// Net-sim NAT filtering (groundwork for hole-punching): a filtering NAT
    /// drops UNSOLICITED inbound, but accepts a source once it has sent to it
    /// (the pinhole) — exactly the property hole-punching arranges. Review §4.1.
    #[tokio::test]
    async fn sim_nat_filtering_drops_unsolicited_then_allows_after_pinhole() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let p_addr: SocketAddr = "1.1.1.1:1".parse().unwrap();
        let n_addr: SocketAddr = "2.2.2.2:1".parse().unwrap();
        let p = fabric.interface(p_addr, NatModel::Public);
        let n = fabric.interface(
            n_addr,
            NatModel::Cone {
                external: "9.9.9.9:5".parse().unwrap(),
            },
        );
        let p_nb = NeighborId(p_addr.to_string());
        let n_nb = NeighborId(n_addr.to_string());

        // Unsolicited: P → N is filtered (N has never sent to P).
        p.send_frame(&n_nb, b"unsolicited").await.unwrap();
        assert!(
            timeout(Duration::from_millis(200), n.recv_frame())
                .await
                .is_err(),
            "unsolicited inbound to a filtering NAT must be dropped"
        );

        // N sends to P — opens N's pinhole toward P (public P receives it).
        n.send_frame(&p_nb, b"open").await.unwrap();
        let _ = timeout(Duration::from_secs(1), p.recv_frame())
            .await
            .expect("public P receives N's frame");

        // Now P → N is solicited and gets through.
        p.send_frame(&n_nb, b"now allowed").await.unwrap();
        let (_, got) = timeout(Duration::from_secs(1), n.recv_frame())
            .await
            .expect("N now accepts P (pinhole open)")
            .unwrap();
        assert_eq!(got, b"now allowed");
    }

    /// D2: the hole-punch dialer is elected deterministically by address order — lower dials,
    /// higher listens — and both sides agree, so a symmetric coordination never double-dials.
    #[test]
    fn decide_punch_role_lower_address_dials() {
        let low = NodeAddress::from_bytes([1u8; 20]);
        let high = NodeAddress::from_bytes([2u8; 20]);
        assert_eq!(decide_punch_role(&low, &high), PunchRole::Dialer);
        assert_eq!(decide_punch_role(&high, &low), PunchRole::Listener);
        // Both peers derive complementary roles from the SAME pair — never both dialers.
        assert_ne!(decide_punch_role(&low, &high), decide_punch_role(&high, &low));
        // A tie defaults to Listener — never a self-dial.
        assert_eq!(decide_punch_role(&low, &low), PunchRole::Listener);
        // Ordering is over the full 20 bytes (a mid-array difference still decides).
        let (mut a, mut b) = ([5u8; 20], [5u8; 20]);
        a[10] = 3;
        b[10] = 4;
        assert_eq!(
            decide_punch_role(&NodeAddress::from_bytes(a), &NodeAddress::from_bytes(b)),
            PunchRole::Dialer
        );
    }

    /// P2 hole-punch end-to-end (the vision's direct-without-public-IP): A and C are
    /// both behind a filtering Cone NAT, both linked to a public relay B but never
    /// to each other. `a.request_punch(C)` makes B coordinate; both sides probe each
    /// other's reflexive endpoint, opening pinholes; the direct dial A→C then passes
    /// C's NAT filter and yields a direct verified Link. (Without the punch the same
    /// dial is filtered — see sim_nat_filtering_*.) Gated entirely on one machine via
    /// the net-sim. См. docs/decisions/mesh-hole-punching.md.
    /// Blind audit 2026-11-10: a `PunchSync` was taken from any neighbour, verified or not, and had
    /// us dial whatever endpoint it named. Only a verified relay's is taken now.
    #[tokio::test]
    async fn a_punch_sync_from_a_neighbour_we_did_not_verify_dials_nothing() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let iface = fabric.interface("10.0.0.1:1".parse().unwrap(), NatModel::Public) as Arc<dyn Interface>;
        let net = Arc::new(Network::new(fresh_signing(), vec![Arc::clone(&iface)]));
        // Above any address: we are the side that dials, and a dial leaves its endpoint in the book.
        let peer = NodeAddress::from_bytes([0xFF; 20]);
        let sync = PunchSyncFrame { peer, peer_endpoint: "192.168.1.10:4433".parse().unwrap(), nonce: 1 };
        net.handle_punch_sync(sync, &NeighborId("stranger".into())).await;
        tokio::time::sleep(PUNCH_PROBE_GRACE + Duration::from_millis(300)).await;
        assert!(!net.peer_book.lock().contains_key(&peer), "nothing was dialed");
    }

    #[tokio::test]
    async fn punch_opens_pinholes_enabling_direct_dial_between_nats() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_int: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let c_int: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a_ext: SocketAddr = "1.1.1.1:7".parse().unwrap();
        let c_ext: SocketAddr = "2.2.2.2:9".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (b_pub, c_pub) = (b_key.verifying_key(), c_key.verifying_key());

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_int, NatModel::Cone { external: a_ext }) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_int, NatModel::Cone { external: c_ext }) as Arc<dyn Interface>],
        ));
        let c_node = c.local_address();

        // A and C both link to the public relay B.
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        // A knows C's reflexive endpoint (as it would from C's relayed announce); the
        // point under test is that the dial only succeeds once punch opens the pinhole.
        seed_peer(&a, c_pub, vec![c_ext]);

        a.start();
        b.start();
        c.start();
        a.dial(b.local_address()).await.expect("A dials relay B");
        c.dial(b.local_address()).await.expect("C dials relay B");

        // Coordinate punch (opens pinholes) then dial direct; retry to absorb the
        // async ordering of the probe vs the dial.
        let linked = timeout(Duration::from_secs(8), async {
            loop {
                a.request_punch(c_node).await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                if let Ok(Ok(link)) = timeout(Duration::from_millis(400), a.dial(c_node)).await {
                    break link;
                }
            }
        })
        .await
        .expect("direct A→C dial should succeed once punch opens the pinholes");
        assert_eq!(linked.destination(), c_node);

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// The RUNTIME auto-upgrade (not a hand-placed `request_punch`): A reaches C only over a
    /// relay (a `Relay` path via B). `upgrade_relay_links_via_punch()` — what the mesh-runtime
    /// calls on the reconcile timer — must coordinate the punch + direct-dial on its own and
    /// leave A with a DIRECT path to C. This is the wiring that takes hole-punch out of
    /// tests-only and into the real cross-NAT path. См. docs/decisions/mesh-hole-punching.md.
    #[tokio::test]
    async fn auto_punch_upgrades_relay_only_peer_to_direct() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_int: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let c_int: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a_ext: SocketAddr = "1.1.1.1:7".parse().unwrap();
        let c_ext: SocketAddr = "2.2.2.2:9".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (b_pub, c_pub) = (b_key.verifying_key(), c_key.verifying_key());

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_int, NatModel::Cone { external: a_ext }) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_int, NatModel::Cone { external: c_ext }) as Arc<dyn Interface>],
        ));
        let b_node = b.local_address();
        let c_node = c.local_address();

        // A and C both link the public relay B; A knows C's reflexive endpoint (relayed announce).
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        seed_peer(&a, c_pub, vec![c_ext]);
        a.start();
        b.start();
        c.start();
        a.dial(b_node).await.expect("A dials relay B");
        c.dial(b_node).await.expect("C dials relay B");

        // Give A a RELAY-ONLY path to C via B (what routing-to-C-via-B produces), so C is in
        // the relay-only set the auto-upgrade scans. (Path registration is tested elsewhere;
        // here we isolate the upgrade.)
        let (b_neighbor, b_iface) = {
            let map = a.peer_paths.lock();
            let best = map.get(&b_node).unwrap().lock().best().unwrap();
            (best.neighbor, best.iface)
        };
        a.register_path(c_node, b_neighbor, b_iface, PathQuality::Relay { hops: 1 }, false);

        // The auto-upgrade (runtime calls this on a timer) must punch + dial C to direct.
        let upgraded = timeout(Duration::from_secs(8), async {
            loop {
                // Each sweep a fresh try: the pause between punches is not under test here.
                a.punch_retries.lock().clear();
                a.upgrade_relay_links_via_punch().await;
                let direct = a
                    .peer_paths
                    .lock()
                    .get(&c_node)
                    .and_then(|set| set.lock().best())
                    .map(|p| matches!(p.quality, PathQuality::Direct))
                    .unwrap_or(false);
                if direct {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await;
        assert!(
            upgraded.is_ok(),
            "auto-punch should upgrade the relay-only peer C to a DIRECT path"
        );

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    #[test]
    fn the_punch_role_follows_both_nats_and_address_order_breaks_a_tie() {
        use NatMapping::{PerDestination, Stable, Unknown};
        let low = NodeAddress::from_bytes([0x01; 20]);
        let high = NodeAddress::from_bytes([0xFE; 20]);
        let nat = |own, peer| PunchNat { own, peer };
        // A symmetric side dials whatever its address; the other one listens.
        assert_eq!(plan_punch(&high, &low, nat(PerDestination, Stable)), Some(PunchRole::Dialer));
        assert_eq!(plan_punch(&low, &high, nat(Stable, PerDestination)), Some(PunchRole::Listener));
        assert_eq!(plan_punch(&high, &low, nat(PerDestination, Unknown)), Some(PunchRole::Dialer));
        assert_eq!(plan_punch(&low, &high, nat(Unknown, PerDestination)), Some(PunchRole::Listener));
        // Two symmetric sides: no punch.
        assert_eq!(plan_punch(&low, &high, nat(PerDestination, PerDestination)), None);
        // Otherwise the lower address dials, as before.
        for (own, peer) in [(Stable, Stable), (Unknown, Unknown), (Stable, Unknown)] {
            assert_eq!(plan_punch(&low, &high, nat(own, peer)), Some(PunchRole::Dialer));
            assert_eq!(plan_punch(&high, &low, nat(peer, own)), Some(PunchRole::Listener));
        }
    }

    #[test]
    fn punches_of_one_peer_wait_longer_each_time_and_a_direct_link_starts_over() {
        let net = Network::new(fresh_signing(), Vec::new());
        let peer = NodeAddress::from_bytes([0x42; 20]);
        let start = Instant::now();
        assert_eq!(net.take_punch_turn(peer, start), Some(1));
        assert_eq!(net.take_punch_turn(peer, start + Duration::from_secs(29)), None);
        assert_eq!(net.take_punch_turn(peer, start + Duration::from_secs(30)), Some(2));
        // The second pause is twice the first.
        let second = start + Duration::from_secs(30);
        assert_eq!(net.take_punch_turn(peer, second + Duration::from_secs(59)), None);
        assert_eq!(net.take_punch_turn(peer, second + Duration::from_secs(60)), Some(3));
        // Never longer than the cap.
        assert_eq!(PunchRetry::pause_after(30), PUNCH_RETRY_MAX);
        // Another peer has its own count.
        assert_eq!(net.take_punch_turn(NodeAddress::from_bytes([0x43; 20]), second), Some(1));
        // What `punch_upgrade_peer` does on a direct link: the next fall back punches at once.
        net.punch_retries.lock().remove(&peer);
        assert_eq!(net.take_punch_turn(peer, second + Duration::from_secs(61)), Some(1));
    }

    /// Live 2026-12-21: rendezvous dialled a relayed peer that cannot go direct every 1.5–2 min. A
    /// rendezvous dial and a punch now share the peer's turns.
    #[test]
    fn a_rendezvous_dial_and_a_punch_share_one_budget_to_take_a_relayed_peer_direct() {
        let net = Network::new(fresh_signing(), Vec::new());
        let peer = NodeAddress::from_bytes([0x44; 20]);
        assert!(net.take_direct_upgrade_turn(&peer), "the first try goes");
        assert!(!net.take_direct_upgrade_turn(&peer), "the next waits for the pause");
        assert_eq!(net.take_punch_turn(peer, Instant::now()), None, "a punch waits with it");
        assert!(net.take_direct_upgrade_turn(&NodeAddress::from_bytes([0x45; 20])), "another peer has its own");
    }

    /// A symmetric node and one behind a cone that filters by address only, linked through a public
    /// relay. The relay sees the symmetric side on a port that is good towards the relay alone, so
    /// only the symmetric side can dial: at the cone's stable port, which the cone's probe towards
    /// the symmetric side's IP has opened. The address order is set against it, so the rule by
    /// address would have the cone dial a port that leads nowhere (live: a laptop and a symmetric
    /// remote machine stayed on the relay).
    #[tokio::test]
    async fn a_symmetric_peer_dials_and_the_cone_listens_whatever_the_address_order() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_int: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let c_int: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let c_ext: SocketAddr = "2.2.2.2:9".parse().unwrap();

        // The cone side C has the LOWER address: by address order it would dial.
        let (a_key, c_key) = loop {
            let (a_key, c_key) = (fresh_signing(), fresh_signing());
            if NodeAddress::from_pubkey(&c_key.verifying_key()) < NodeAddress::from_pubkey(&a_key.verifying_key()) {
                break (a_key, c_key);
            }
        };
        let b_key = fresh_signing();
        let (a_pub, b_pub, c_pub) = (a_key.verifying_key(), b_key.verifying_key(), c_key.verifying_key());

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(
                a_int,
                NatModel::Symmetric { external_ip: "1.1.1.1".parse().unwrap(), base_port: 40000 },
            ) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_int, NatModel::AddressRestrictedCone { external: c_ext }) as Arc<dyn Interface>],
        ));
        let (b_node, c_node) = (b.local_address(), c.local_address());
        let a_node = a.local_address();
        // What each side's STUN and the other's beacon say.
        a.set_nat_facts(Some(Arc::new(|_: &NodeAddress| PunchNat {
            own: NatMapping::PerDestination,
            peer: NatMapping::Stable,
        })));
        c.set_nat_facts(Some(Arc::new(|_: &NodeAddress| PunchNat {
            own: NatMapping::Stable,
            peer: NatMapping::PerDestination,
        })));

        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        seed_peer(&a, c_pub, Vec::new());
        seed_peer(&c, a_pub, Vec::new());
        a.start();
        b.start();
        c.start();
        a.dial(b_node).await.expect("A dials relay B");
        c.dial(b_node).await.expect("C dials relay B");
        let (b_neighbor, b_iface) = {
            let map = c.peer_paths.lock();
            let best = map.get(&b_node).unwrap().lock().best().unwrap();
            (best.neighbor, best.iface)
        };
        c.register_path(a_node, b_neighbor, b_iface, PathQuality::Relay { hops: 1 }, false);

        // The cone side asks; the relay syncs both; A dials.
        let upgraded = timeout(Duration::from_secs(8), async {
            loop {
                c.punch_retries.lock().clear();
                c.upgrade_relay_links_via_punch().await;
                if a.has_live_direct_path(&c_node, InterfaceKind::QuicOverUdp) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(upgraded.is_ok(), "the symmetric side should dial the cone's stable port and get a direct link");

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// Two nodes on one segment that reach each other through a third node get a direct link by their
    /// LAN addresses: the relay's punch cannot help them (here the relay does not even know C), and
    /// before the fix the link stayed on the relay for good. An address outside our /24 is not dialed.
    /// Live 2026-12-12: laptop and desktop on one LAN talked through a node on another network.
    #[tokio::test]
    async fn a_relayed_peer_on_our_segment_is_dialed_by_its_lan_address() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "192.168.1.10:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let c_addr: SocketAddr = "192.168.1.20:1".parse().unwrap();
        // A is the side that dials the LAN (the lower address, as for the punch).
        let (mut a_key, b_key, mut c_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        if NodeAddress::from_pubkey(&a_key.verifying_key()) > NodeAddress::from_pubkey(&c_key.verifying_key()) {
            std::mem::swap(&mut a_key, &mut c_key);
        }
        let (b_pub, c_pub) = (b_key.verifying_key(), c_key.verifying_key());
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        let c = Arc::new(Network::new(c_key, vec![fabric.interface(c_addr, NatModel::Public) as Arc<dyn Interface>]));
        let (b_node, c_node) = (b.local_address(), c.local_address());
        seed_peer(&a, b_pub, vec![b_addr]);
        a.start();
        b.start();
        c.start();
        a.dial(b_node).await.expect("A dials B");
        let (b_neighbor, b_iface) = {
            let map = a.peer_paths.lock();
            let best = map.get(&b_node).unwrap().lock().best().unwrap();
            (best.neighbor, best.iface)
        };
        a.register_path(c_node, b_neighbor, b_iface, PathQuality::Relay { hops: 1 }, false);
        let c_is_direct = || {
            a.peer_paths
                .lock()
                .get(&c_node)
                .and_then(|set| set.lock().best())
                .is_some_and(|p| matches!(p.quality, PathQuality::Direct))
        };

        // While A thinks its segment is another /24, C's private address is not A's to dial (reachable
        // as it is here, a dial would have linked them).
        seed_peer(&a, c_pub, vec![c_addr]);
        *a.own_lan_v4.lock() = Some("192.168.7.10".parse().unwrap());
        a.upgrade_relay_links_via_punch().await;
        assert!(!c_is_direct(), "an address outside our /24 is not ours to dial");

        // On C's segment the sweep dials it and C goes direct.
        *a.own_lan_v4.lock() = Some("192.168.1.10".parse().unwrap());
        let upgraded = timeout(Duration::from_secs(8), async {
            while !c_is_direct() {
                a.upgrade_relay_links_via_punch().await;
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await;
        assert!(upgraded.is_ok(), "a relayed peer on our segment must go direct");

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// «Без посредников»: no route through a third node is kept. Turning it off drops the routes already
    /// there (the peer goes down unless it has a direct path), a new one is not registered, and the
    /// relay fallback of a dial does not run. Before, the mode only stopped couriers, and a contact still
    /// carried our traffic (2026-12-12).
    #[tokio::test]
    async fn routes_off_keeps_no_path_through_a_third_node() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.2:1".parse().unwrap();
        let (a_key, b_key) = (fresh_signing(), fresh_signing());
        let b_pub = b_key.verifying_key();
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b_node = b.local_address();
        let c_node = NodeAddress::from_pubkey(&fresh_signing().verifying_key());
        seed_peer(&a, b_pub, vec![b_addr]);
        a.start();
        b.start();
        a.dial(b_node).await.expect("A dials B");
        let (b_neighbor, b_iface) = {
            let map = a.peer_paths.lock();
            let best = map.get(&b_node).unwrap().lock().best().unwrap();
            (best.neighbor, best.iface)
        };
        let route_to_c = || a.register_path(c_node, b_neighbor.clone(), Arc::clone(&b_iface), PathQuality::Relay { hops: 1 }, false);
        let c_reachable = || a.peer_paths.lock().get(&c_node).is_some_and(|set| set.lock().best().is_some());

        route_to_c();
        assert!(c_reachable(), "with routes allowed C is reached through B");
        assert_eq!(a.peer_relay_node(&c_node), Some(b_node), "the route names B as the node it goes through");
        assert_eq!(a.peer_relay_node(&b_node), None, "a direct link goes through no one");
        a.set_allow_routes(false);
        assert!(!c_reachable(), "turning routes off drops the route through B");
        assert_eq!(a.peer_link_quality(&b_node), Some(LinkQuality::Direct), "the direct link to B stays");
        route_to_c();
        assert!(!c_reachable(), "a new route through B is not kept");
        assert!(a.dial_relay_fallback(c_node).await.is_none(), "no relay fallback with routes off");

        a.set_allow_routes(true);
        route_to_c();
        assert!(c_reachable(), "routes allowed again");

        a.shutdown();
        b.shutdown();
    }

    /// «Только через релей» / a pinned relay: direct links are kept only with the relays. The direct
    /// link already up goes at once, a new direct dial is refused when it verifies, and lifting the
    /// rule lets it through again (stand 2026-10-14: a pinned laptop kept its direct link to a contact).
    #[tokio::test]
    async fn direct_links_are_kept_only_with_the_relays() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.2:1".parse().unwrap();
        let (a_key, b_key) = (fresh_signing(), fresh_signing());
        let b_pub = b_key.verifying_key();
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b_node = b.local_address();
        seed_peer(&a, b_pub, vec![b_addr]);
        a.start();
        b.start();
        a.dial(b_node).await.expect("A dials B directly");
        let a_holds_b = |a: &Network| a.verified_neighbors.lock().values().any(|peer| *peer == b_node);
        assert!(a_holds_b(&a));

        a.keep_direct_only_with(Some(std::collections::HashSet::new())).await;
        assert!(!a_holds_b(&a), "the direct link to a non-relay goes at once");
        assert!(a.dial(b_node).await.is_err(), "a new direct link is refused");
        assert!(!a_holds_b(&a));
        // A dialer is refused before A proves itself: it never sees the link up, even for a moment
        // (it used to, and kept redialing every few seconds instead of moving onto the relay).
        // (A fresh C: the sim does not really close B's old connection to A.)
        let c_addr: SocketAddr = "20.0.0.3:1".parse().unwrap();
        let c = Arc::new(Network::new(fresh_signing(), vec![fabric.interface(c_addr, NatModel::Public) as Arc<dyn Interface>]));
        c.start();
        let a_node = a.local_address();
        seed_peer(&c, a.identity.verifying_key(), vec![a_addr]);
        assert!(
            timeout(Duration::from_secs(3), c.dial(a_node)).await.map_or(true, |dial| dial.is_err()),
            "the dialer is refused"
        );
        assert!(!c.verified_neighbors.lock().values().any(|peer| *peer == a_node), "C never verified A");
        c.shutdown();

        a.keep_direct_only_with(Some(std::collections::HashSet::from([b_node]))).await;
        a.dial(b_node).await.expect("a relay keeps its direct link");
        assert!(a_holds_b(&a));

        a.shutdown();
        b.shutdown();
    }

    /// A blocked contact: no direct link with it, whatever else allows one. The link up goes at once,
    /// its dial is refused before we prove ourselves, ours to it is not made; out of the set, it
    /// connects again. Another peer is not touched.
    #[tokio::test]
    async fn a_refused_identity_holds_no_direct_link_with_us() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_addr: SocketAddr = "20.0.1.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.1.2:1".parse().unwrap();
        let d_addr: SocketAddr = "20.0.1.4:1".parse().unwrap();
        let (a_key, b_key, d_key) = (fresh_signing(), fresh_signing(), fresh_signing());
        let (b_pub, d_pub) = (b_key.verifying_key(), d_key.verifying_key());
        let a = Arc::new(Network::new(a_key, vec![fabric.interface(a_addr, NatModel::Public) as Arc<dyn Interface>]));
        let b = Arc::new(Network::new(b_key, vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>]));
        let d = Arc::new(Network::new(d_key, vec![fabric.interface(d_addr, NatModel::Public) as Arc<dyn Interface>]));
        let (b_node, d_node) = (b.local_address(), d.local_address());
        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&a, d_pub, vec![d_addr]);
        a.start();
        b.start();
        d.start();
        a.dial(b_node).await.expect("A dials B directly");
        a.dial(d_node).await.expect("A dials D directly");
        let a_holds = |a: &Network, node: NodeAddress| a.verified_neighbors.lock().values().any(|peer| *peer == node);

        let refused = std::collections::HashSet::from([b_node]);
        a.refuse_direct_with(refused.clone()).await;
        assert!(a.refuses_direct_with_exactly(&refused));
        assert!(!a_holds(&a, b_node), "the link with the refused peer goes at once");
        assert!(a_holds(&a, d_node), "another peer keeps its link");
        assert!(a.dial(b_node).await.is_err(), "no new direct link to it");
        // Its dial is refused before A proves itself (a fresh C stands in for it: the sim does not
        // really close B's old connection to A).
        let c_addr: SocketAddr = "20.0.1.3:1".parse().unwrap();
        let c = Arc::new(Network::new(fresh_signing(), vec![fabric.interface(c_addr, NatModel::Public) as Arc<dyn Interface>]));
        c.start();
        let (a_node, c_node) = (a.local_address(), c.local_address());
        a.refuse_direct_with(std::collections::HashSet::from([b_node, c_node])).await;
        seed_peer(&c, a.identity.verifying_key(), vec![a_addr]);
        assert!(
            timeout(Duration::from_secs(3), c.dial(a_node)).await.map_or(true, |dial| dial.is_err()),
            "the refused dialer is turned away"
        );
        assert!(!c.verified_neighbors.lock().values().any(|peer| *peer == a_node), "C never verified A");
        c.shutdown();

        // Even «direct with anyone» does not let it in.
        a.keep_direct_only_with(None).await;
        assert!(a.dial(b_node).await.is_err());

        a.refuse_direct_with(std::collections::HashSet::new()).await;
        a.dial(b_node).await.expect("out of the set, it connects again");
        assert!(a_holds(&a, b_node));

        a.shutdown();
        b.shutdown();
        d.shutdown();
    }

    /// RelayOnly privacy (follow-up d): with the master direct-upgrade gate OFF
    /// (`set_allow_direct_punch(false)`), the runtime auto-upgrade must NOT climb a relay-only peer to
    /// direct — the data path stays relay-mediated so the peer never learns our IP. Same topology as
    /// `auto_punch_upgrades_relay_only_peer_to_direct` (which DOES upgrade), inverted by the gate: C
    /// must REMAIN relay-only across repeated sweeps. См. docs/decisions/connection-quality-ladder.md.
    #[tokio::test]
    async fn relay_only_gate_suppresses_the_relay_to_direct_punch_upgrade() {
        use crate::sim::{NatModel, SimFabric};
        let fabric = SimFabric::new();
        let a_int: SocketAddr = "10.0.0.1:1".parse().unwrap();
        let b_addr: SocketAddr = "20.0.0.1:1".parse().unwrap();
        let c_int: SocketAddr = "10.0.0.2:1".parse().unwrap();
        let a_ext: SocketAddr = "1.1.1.1:7".parse().unwrap();
        let c_ext: SocketAddr = "2.2.2.2:9".parse().unwrap();

        let a_key = fresh_signing();
        let b_key = fresh_signing();
        let c_key = fresh_signing();
        let (b_pub, c_pub) = (b_key.verifying_key(), c_key.verifying_key());

        let a = Arc::new(Network::new(
            a_key,
            vec![fabric.interface(a_int, NatModel::Cone { external: a_ext }) as Arc<dyn Interface>],
        ));
        let b = Arc::new(Network::new(
            b_key,
            vec![fabric.interface(b_addr, NatModel::Public) as Arc<dyn Interface>],
        ));
        let c = Arc::new(Network::new(
            c_key,
            vec![fabric.interface(c_int, NatModel::Cone { external: c_ext }) as Arc<dyn Interface>],
        ));
        let b_node = b.local_address();
        let c_node = c.local_address();

        seed_peer(&a, b_pub, vec![b_addr]);
        seed_peer(&c, b_pub, vec![b_addr]);
        seed_peer(&a, c_pub, vec![c_ext]);
        a.start();
        b.start();
        c.start();
        a.dial(b_node).await.expect("A dials relay B");
        c.dial(b_node).await.expect("C dials relay B");

        let (b_neighbor, b_iface) = {
            let map = a.peer_paths.lock();
            let best = map.get(&b_node).unwrap().lock().best().unwrap();
            (best.neighbor, best.iface)
        };
        a.register_path(c_node, b_neighbor, b_iface, PathQuality::Relay { hops: 1 }, false);

        // RelayOnly: forbid the direct upgrade. The sweep that upgraded C above must now be a no-op.
        a.set_allow_direct_punch(false);
        assert!(!a.allows_direct_punch(), "gate reads back off");
        for _ in 0..5 {
            a.upgrade_relay_links_via_punch().await;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let still_relay_only = a
            .peer_paths
            .lock()
            .get(&c_node)
            .and_then(|set| set.lock().best())
            .map(|p| !matches!(p.quality, PathQuality::Direct))
            .unwrap_or(false);
        assert!(
            still_relay_only,
            "RelayOnly (allow_direct_punch=false) must keep C relay-only — no direct-upgrade"
        );

        a.shutdown();
        b.shutdown();
        c.shutdown();
    }

    /// Media plane over a verified mesh Link: after the mutual handshake,
    /// unreliable datagrams (opus/RTP-sized) flow both directions over the
    /// same QUIC connection. This is what the audio path will ride.
    #[tokio::test]
    async fn verified_quic_link_carries_media_datagrams() {
        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let alice_addr = alice_quic.local_addr().unwrap();
        let bob_addr = bob_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(
            alice_key,
            vec![alice_quic as Arc<dyn Interface>],
        ));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));
        seed_peer(&alice, bob_pub, vec![bob_addr]);
        seed_peer(&bob, alice_pub, vec![alice_addr]);
        alice.start();
        bob.start();

        let alice_to_bob = alice
            .dial(bob.local_address())
            .await
            .expect("dial должен пройти");
        let bob_link = timeout(Duration::from_secs(5), bob.accept())
            .await
            .expect("bob incoming link")
            .expect("accept not None");

        // Alice → Bob: an opus-sized media datagram.
        let frame = vec![0x5Au8; 160];
        alice_to_bob.send_datagram(&frame).await.unwrap();
        let got = timeout(Duration::from_secs(5), bob_link.recv_datagram())
            .await
            .expect("bob receives media datagram within 5s")
            .expect("recv_datagram ok");
        assert_eq!(got, frame);

        // Bob → Alice reply on the same connection.
        bob_link.send_datagram(b"media-pong").await.unwrap();
        let reply = timeout(Duration::from_secs(5), alice_to_bob.recv_datagram())
            .await
            .expect("alice receives media reply within 5s")
            .expect("recv_datagram ok");
        assert_eq!(reply, b"media-pong");

        alice.shutdown();
        bob.shutdown();
    }

    #[path = "../../tcp_hop_baseline_tests.rs"]
    mod tcp_hop_baseline;

    /// The bulk plane (attachment transfer): a verified link carries a dedicated ORDERED stream on
    /// the peer's existing connection, and the receiver learns WHO opened it. Ordering is the whole
    /// point — it is what lets a receiver write a multi-gigabyte file straight through instead of
    /// holding out-of-order gaps in RAM — so this asserts the bytes arrive in the order written,
    /// across more than one write.
    #[tokio::test]
    async fn verified_quic_link_carries_a_bulk_stream() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let alice_key = fresh_signing();
        let bob_key = fresh_signing();
        let alice_pub = alice_key.verifying_key();
        let bob_pub = bob_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let bob_quic = bind_quic(&bob_key);
        let alice_addr = alice_quic.local_addr().unwrap();
        let bob_addr = bob_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(
            alice_key,
            vec![alice_quic as Arc<dyn Interface>],
        ));
        let bob = Arc::new(Network::new(bob_key, vec![bob_quic as Arc<dyn Interface>]));
        seed_peer(&alice, bob_pub, vec![bob_addr]);
        seed_peer(&bob, alice_pub, vec![alice_addr]);
        alice.start();
        bob.start();

        let alice_to_bob = alice
            .dial(bob.local_address())
            .await
            .expect("dial должен пройти");
        let _bob_link = timeout(Duration::from_secs(5), bob.accept())
            .await
            .expect("bob incoming link")
            .expect("accept not None");

        let mut out = alice_to_bob
            .open_bulk_stream()
            .await
            .expect("alice opens a bulk stream over the verified link");
        // Two separate writes: the reader must see one continuous, correctly ordered byte run.
        out.send.write_all(b"chunk-one").await.unwrap();
        out.send.write_all(b"chunk-two").await.unwrap();
        out.send.flush().await.unwrap();

        let (peer, mut incoming) = timeout(Duration::from_secs(5), bob.recv_bulk_stream())
            .await
            .expect("bob receives the bulk stream within 5s")
            .expect("recv_bulk_stream ok");
        assert_eq!(
            peer,
            alice.local_address(),
            "the stream is attributed to the identity that opened it"
        );

        let mut got = [0_u8; 18];
        timeout(Duration::from_secs(5), incoming.recv.read_exact(&mut got))
            .await
            .expect("bob reads the bulk payload within 5s")
            .expect("read_exact ok");
        assert_eq!(&got, b"chunk-onechunk-two");

        alice.shutdown();
        bob.shutdown();
    }

    /// Anti-impersonation: Alice was told (falsely) that `victim` lives at an
    /// address actually served by an impostor. The impostor *answers* the
    /// challenge, but signs with its own key — which doesn't hash to `victim`.
    /// `verify_challenge_response` catches the mismatch and dial is rejected.
    #[tokio::test]
    async fn dial_rejects_responder_with_mismatched_identity() {
        let alice_key = fresh_signing();
        let victim_key = fresh_signing();
        let impostor_key = fresh_signing();
        let victim_pub = victim_key.verifying_key();
        let impostor_pub = impostor_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let impostor_quic = bind_quic(&impostor_key);
        let impostor_addr = impostor_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(
            alice_key,
            vec![alice_quic as Arc<dyn Interface>],
        ));
        alice.start();

        // Alice believes victim is reachable at the impostor's address.
        seed_peer(&alice, victim_pub, vec![impostor_addr]);

        // Dishonest raw responder: accept the connection, read Alice's
        // ChallengeRequest, reply signing with impostor_key (≠ victim).
        let responder = Arc::clone(&impostor_quic);
        tokio::spawn(async move {
            if let Ok((neighbor, bytes)) = responder.recv_frame().await {
                if let Ok(NetworkFrame::ChallengeRequest(req)) =
                    NetworkFrame::decode_from_wire(&bytes)
                {
                    let binding = responder.channel_binding(&neighbor).expect("QUIC binding");
                    let response = respond_to_challenge(&impostor_key, &req.nonce, &binding);
                    let frame = NetworkFrame::ChallengeResponse(ChallengeResponseFrame {
                        nonce: req.nonce,
                        from: NodeAddress::from_pubkey(&impostor_pub),
                        to: req.from,
                        response,
                    });
                    let _ = responder.send_frame(&neighbor, &frame.encode_to_wire()).await;
                }
            }
        });

        let result = alice.dial(NodeAddress::from_pubkey(&victim_pub)).await;
        assert!(
            matches!(result, Err(NetworkError::ChallengeRejected(_))),
            "responder с mismatched identity должен быть отвергнут, got {result:?}"
        );

        alice.shutdown();
    }

    /// V-03: a man in the middle relays the real peer's answer. The signature is the victim's own
    /// and matches the address Alice dialed, but it is bound to the victim's TLS session with the
    /// middle, not to Alice's session with it — the dial must still fail.
    #[tokio::test]
    async fn dial_rejects_a_relayed_answer_bound_to_another_tls_session() {
        let alice_key = fresh_signing();
        let victim_key = fresh_signing();
        let middle_key = fresh_signing();
        let victim_pub = victim_key.verifying_key();

        let alice_quic = bind_quic(&alice_key);
        let middle_quic = bind_quic(&middle_key);
        let middle_addr = middle_quic.local_addr().unwrap();

        let alice = Arc::new(Network::new(alice_key, vec![alice_quic as Arc<dyn Interface>]));
        alice.start();
        seed_peer(&alice, victim_pub, vec![middle_addr]);

        let responder = Arc::clone(&middle_quic);
        tokio::spawn(async move {
            if let Ok((neighbor, bytes)) = responder.recv_frame().await {
                if let Ok(NetworkFrame::ChallengeRequest(req)) = NetworkFrame::decode_from_wire(&bytes) {
                    // What the victim signed on ITS session with the middle.
                    let victims_session = [0xA5u8; crate::cert::CHANNEL_BINDING_BYTES];
                    let response = respond_to_challenge(&victim_key, &req.nonce, &victims_session);
                    let frame = NetworkFrame::ChallengeResponse(ChallengeResponseFrame {
                        nonce: req.nonce,
                        from: NodeAddress::from_pubkey(&victim_pub),
                        to: req.from,
                        response,
                    });
                    let _ = responder.send_frame(&neighbor, &frame.encode_to_wire()).await;
                }
            }
        });

        let result = alice.dial(NodeAddress::from_pubkey(&victim_pub)).await;
        assert!(
            matches!(result, Err(NetworkError::ChallengeRejected(_))),
            "an answer bound to another TLS session must be rejected, got {result:?}"
        );

        alice.shutdown();
    }

    /// The new `Tcp` hop semantics: a TCP hop is its own path, added next to UDP, and switching
    /// transport is a change of path — no QUIC migration.
    mod tcp_hop_tests {
        use super::*;
        use crate::sim::{NatModel, SimFabric};
        use crate::TcpHopInterface;
        use tokio::net::{TcpListener, TcpStream};

        async fn tcp_iface(key: &SigningKey) -> (Arc<TcpHopInterface>, SocketAddr) {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("tcp listener");
            let addr = listener.local_addr().expect("listener addr");
            let iface = TcpHopInterface::new(key, format!("test-{addr}")).expect("tcp hop");
            let serve = Arc::clone(&iface);
            tokio::spawn(async move {
                let _ = serve.serve(listener).await;
            });
            (iface, addr)
        }

        fn tcp_path_neighbor(net: &Network, peer: NodeAddress) -> Option<NeighborId> {
            net.peer_paths.lock().get(&peer).and_then(|set| {
                set.lock()
                    .paths
                    .iter()
                    .find(|p| matches!(p.quality, PathQuality::Direct) && p.iface.kind() == InterfaceKind::Tcp)
                    .map(|p| p.neighbor.clone())
            })
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn first_contact_over_the_tcp_listener_carries_frames() {
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(alice_key, vec![alice_tcp as InterfaceHandle]));
            let bob = Arc::new(Network::new(bob_key, vec![bob_tcp as InterfaceHandle]));
            seed_peer(&alice, bob_pub, Vec::new());
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let link = timeout(
                Duration::from_secs(15),
                alice.dial_over_tcp_listener(bob.local_address(), tcp_listener),
            )
            .await
            .expect("dial within time")
            .expect("first contact over TCP");
            assert!(alice.peer_on_tcp_listener(&bob.local_address()));
            let bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");
            link.send(b"first-over-tcp").await.expect("send");
            let got = timeout(Duration::from_secs(10), bob_link.recv())
                .await
                .expect("recv within time")
                .expect("recv");
            assert_eq!(got, b"first-over-tcp");
            alice.shutdown();
            bob.shutdown();
        }

        async fn dial_waiting_for_a_tcp_challenge() -> (
            Arc<Network>, Arc<TcpHopInterface>, NeighborId, ChallengeRequest,
            tokio::task::JoinHandle<Result<Link, NetworkError>>, SigningKey,
        ) {
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let peer = NodeAddress::from_pubkey(&bob_key.verifying_key());
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, listener) = tcp_iface(&bob_key).await;
            let alice = Arc::new(Network::new(alice_key, vec![alice_tcp]));
            alice.start();
            let dialer = Arc::clone(&alice);
            let dial = tokio::spawn(async move { dialer.dial_over_tcp_listener(peer, listener).await });
            let (neighbor, wire) = timeout(Duration::from_secs(5), bob_tcp.recv_frame()).await
                .expect("the dial sends its challenge").expect("receive challenge");
            let NetworkFrame::ChallengeRequest(request) = NetworkFrame::decode_from_wire(&wire).unwrap() else {
                panic!("first frame is the identity challenge");
            };
            assert_eq!(alice.pending_outbound_challenges(), 1);
            (alice, bob_tcp, neighbor, request, dial, bob_key)
        }

        async fn respond_to_tcp_dial(
            tcp: &TcpHopInterface, neighbor: &NeighborId, request: ChallengeRequest, key: &SigningKey,
        ) {
            let binding = tcp.channel_binding(neighbor).unwrap();
            let from = NodeAddress::from_pubkey(&key.verifying_key());
            let response = NetworkFrame::ChallengeResponse(ChallengeResponseFrame {
                nonce: request.nonce,
                from,
                to: request.from,
                response: respond_to_challenge(key, &request.nonce, &binding),
            });
            tcp.send_frame(neighbor, &response.encode_to_wire()).await.unwrap();
        }

        async fn assert_dial_hop_closed(
            net: &Network, tcp: &TcpHopInterface, neighbor: NeighborId, peer: NodeAddress,
        ) {
            let closed = timeout(Duration::from_secs(5), tcp.recv_closed()).await
                .expect("the dial closes the socket before the TCP auth watchdog").expect("close event");
            assert_eq!(closed, neighbor);
            assert_eq!(net.pending_outbound_challenges(), 0);
            assert!(net.pending_data.lock().is_empty());
            assert!(!net.has_transport_path(&peer, InterfaceKind::Tcp));
            assert!(!net.canonical_inbox_is_live(&peer));
        }

        #[tokio::test]
        async fn dropping_a_direct_dial_closes_the_hop_and_clears_its_challenge() {
            let (alice, tcp, neighbor, request, dial, _) = dial_waiting_for_a_tcp_challenge().await;
            dial.abort();
            assert!(matches!(dial.await, Err(error) if error.is_cancelled()));
            assert_dial_hop_closed(&alice, &tcp, neighbor, request.to).await;
            alice.shutdown();
        }

        #[tokio::test]
        async fn a_rejected_challenge_closes_the_hop_and_clears_buffered_data() {
            let (alice, tcp, neighbor, request, dial, _) = dial_waiting_for_a_tcp_challenge().await;
            let local_neighbor = alice.outbound_challenges.lock().keys().next().unwrap().clone();
            alice.pending_data.lock().insert(local_neighbor, vec![(request.to, b"before proof".to_vec())]);
            let peer = request.to;
            respond_to_tcp_dial(&tcp, &neighbor, request, &fresh_signing()).await;
            assert!(matches!(dial.await.unwrap(), Err(NetworkError::ChallengeRejected(_))));
            assert_dial_hop_closed(&alice, &tcp, neighbor, peer).await;
            alice.shutdown();
        }

        #[tokio::test]
        async fn a_late_verified_dial_is_closed_by_the_shutdown_or_policy_fence() {
            for stop in [true, false] {
                let (alice, tcp, neighbor, request, dial, key) = dial_waiting_for_a_tcp_challenge().await;
                let peer = request.to;
                if stop {
                    // This is the shutdown fence; leave the dispatcher live to deliver the
                    // verified response before shutdown drains and clears challenge state.
                    alice.stop_registration();
                } else {
                    assert_eq!(alice.switch_transport_preference(TransportPreference::Quic, &HashMap::new()).await, 0);
                }
                respond_to_tcp_dial(&tcp, &neighbor, request, &key).await;
                assert!(matches!(dial.await.unwrap(), Err(NetworkError::ChallengeRejected(_))));
                assert_dial_hop_closed(&alice, &tcp, neighbor, peer).await;
                alice.shutdown();
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_bulk_stream_over_a_tcp_hop_carries_bytes() {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(alice_key, vec![alice_tcp as InterfaceHandle]));
            let bob = Arc::new(Network::new(bob_key, vec![bob_tcp as InterfaceHandle]));
            seed_peer(&alice, bob_pub, Vec::new());
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let link = timeout(
                Duration::from_secs(15),
                alice.dial_over_tcp_listener(bob.local_address(), tcp_listener),
            )
            .await
            .expect("dial within time")
            .expect("TCP link");
            let _bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");

            let stream = timeout(Duration::from_secs(10), link.open_bulk_stream())
                .await
                .expect("open within time")
                .expect("open bulk");
            let (_peer, peer) = timeout(Duration::from_secs(10), bob.recv_bulk_stream())
                .await
                .expect("accept within time")
                .expect("recv bulk");
            let BulkStream {
                send,
                recv: _keep_local_reader,
            } = stream;
            let BulkStream {
                send: _keep_peer_writer,
                mut recv,
            } = peer;
            let data: Vec<u8> = (0..1024 * 1024).map(|i| (i % 256) as u8).collect();
            let expected = data.clone();
            let writer = tokio::spawn(async move {
                let mut send = send;
                send.write_all(&data).await.expect("write bulk");
                send.shutdown().await.expect("shutdown bulk");
            });
            let mut got = Vec::new();
            timeout(Duration::from_secs(30), recv.read_to_end(&mut got))
                .await
                .expect("bulk within time")
                .expect("read bulk");
            writer.await.expect("writer task");
            assert_eq!(got, expected, "bulk over the Tcp hop must be byte-exact");
            alice.shutdown();
            bob.shutdown();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_tcp_hop_added_by_route_keeps_the_link_carrying_after_udp_is_pruned() {
            let fabric = SimFabric::new();
            let a_udp: SocketAddr = "10.0.0.1:1".parse().unwrap();
            let b_udp: SocketAddr = "10.0.0.2:1".parse().unwrap();
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(
                alice_key,
                vec![
                    fabric.interface_with_kind(a_udp, NatModel::Public, InterfaceKind::QuicOverUdp),
                    alice_tcp as InterfaceHandle,
                ],
            ));
            let bob = Arc::new(Network::new(
                bob_key,
                vec![
                    fabric.interface_with_kind(b_udp, NatModel::Public, InterfaceKind::QuicOverUdp),
                    bob_tcp as InterfaceHandle,
                ],
            ));
            seed_peer(&alice, bob_pub, vec![b_udp]);
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let link = timeout(
                Duration::from_secs(15),
                alice.dial_at_endpoints(bob.local_address(), vec![b_udp]),
            )
            .await
            .expect("UDP dial within time")
            .expect("UDP link");
            let bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");
            assert!(!alice.peer_on_tcp_listener(&bob.local_address()), "starts on UDP");

            assert!(alice
                .route_peer_over_tcp(&bob.local_address(), tcp_listener)
                .await
                .expect("route over TCP"));
            // `route_peer_over_tcp` is a change of hop: the replaced direct UDP path is gone.
            assert!(
                alice.peer_paths.lock().get(&bob.local_address()).is_some_and(|set| {
                    !set.lock()
                        .paths
                        .iter()
                        .any(|p| p.iface.kind() == InterfaceKind::QuicOverUdp)
                }),
                "the UDP hop must be removed"
            );
            assert!(alice.peer_on_tcp_listener(&bob.local_address()), "the TCP hop is now best");

            link.send(b"same-link-over-tcp").await.expect("send");
            let got = timeout(Duration::from_secs(10), bob_link.recv())
                .await
                .expect("recv within time")
                .expect("recv");
            assert_eq!(got, b"same-link-over-tcp");
            assert!(tcp_path_neighbor(&alice, bob.local_address()).is_some());
            alice.shutdown();
            bob.shutdown();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn change_of_hop_keeps_frames_flowing_both_ways() {
            let fabric = SimFabric::new();
            let a_udp: SocketAddr = "10.0.0.1:3".parse().unwrap();
            let b_udp: SocketAddr = "10.0.0.2:3".parse().unwrap();
            let bob_udp = fabric.interface(b_udp, NatModel::Public);
            let udp_closes = bob_udp.pause_close_events().await;
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(
                alice_key,
                vec![
                    fabric.interface_with_kind(a_udp, NatModel::Public, InterfaceKind::QuicOverUdp),
                    alice_tcp as InterfaceHandle,
                ],
            ));
            let bob = Arc::new(Network::new(
                bob_key,
                vec![bob_udp.clone() as InterfaceHandle, bob_tcp as InterfaceHandle],
            ));
            seed_peer(&alice, bob_pub, vec![b_udp]);
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let link = timeout(
                Duration::from_secs(15),
                alice.dial_at_endpoints(bob.local_address(), vec![b_udp]),
            )
            .await
            .expect("UDP dial within time")
            .expect("UDP link");
            let bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");
            assert!(alice
                .route_peer_over_tcp(&bob.local_address(), tcp_listener)
                .await
                .expect("route over TCP"));
            let accepted_tcp = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts the TCP hop")
                .expect("TCP link");
            assert_eq!(accepted_tcp.destination(), alice.local_address());
            // Verify the accepting side's decision while the old UDP path is still registered.
            assert!(bob.has_transport_path(&alice.local_address(), InterfaceKind::QuicOverUdp));
            {
                let set = bob
                    .peer_paths
                    .lock()
                    .get(&alice.local_address())
                    .cloned()
                    .expect("bob has paths to alice");
                assert!(
                    !set.lock().udp_demoted(Instant::now()),
                    "a live direct UDP path must not be demoted by the inbound Tcp hop"
                );
            }
            // Let the queued UDP close reach Bob and wait for the resulting path change.
            let mut path_changes = bob.direct_path_changes();
            drop(udp_closes);
            timeout(
                Duration::from_secs(3),
                path_changes.wait_for(|_| !bob.has_transport_path(&alice.local_address(), InterfaceKind::QuicOverUdp)),
            )
            .await
            .expect("the accepting side drops the closed UDP path")
            .expect("path changes stay open");
            assert!(
                bob.peer_on_tcp_listener(&alice.local_address()),
                "the TCP hop is now the accepting side's best path"
            );

            for i in 0..40u8 {
                link.send(&[i]).await.expect("alice send");
                let got = timeout(Duration::from_secs(1), bob_link.recv())
                    .await
                    .expect("alice frame within 1s")
                    .expect("alice frame");
                assert_eq!(got, vec![i]);
                bob_link.send(&[200 + i]).await.expect("bob send");
                let got = timeout(Duration::from_secs(1), link.recv())
                    .await
                    .expect("bob frame within 1s")
                    .expect("bob frame");
                assert_eq!(got, vec![200 + i]);
            }
            alice.shutdown();
            bob.shutdown();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn upgrade_peer_to_udp_closes_the_tcp_hop_once_udp_verifies() {
            let fabric = SimFabric::new();
            let a_udp: SocketAddr = "10.0.0.1:2".parse().unwrap();
            let b_udp: SocketAddr = "10.0.0.2:2".parse().unwrap();
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(
                alice_key,
                vec![
                    fabric.interface_with_kind(a_udp, NatModel::Public, InterfaceKind::QuicOverUdp),
                    alice_tcp as InterfaceHandle,
                ],
            ));
            let bob = Arc::new(Network::new(
                bob_key,
                vec![
                    fabric.interface_with_kind(b_udp, NatModel::Public, InterfaceKind::QuicOverUdp),
                    bob_tcp as InterfaceHandle,
                ],
            ));
            seed_peer(&alice, bob_pub, Vec::new());
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let _link = timeout(
                Duration::from_secs(15),
                alice.dial_over_tcp_listener(bob.local_address(), tcp_listener),
            )
            .await
            .expect("TCP dial within time")
            .expect("TCP-first link");
            let _bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");
            assert!(alice.peer_on_tcp_listener(&bob.local_address()));

            assert!(
                alice
                    .upgrade_peer_to_udp(bob.local_address(), b_udp)
                    .await,
                "UDP verifies, so the TCP hop goes away"
            );
            assert!(!alice.peer_on_tcp_listener(&bob.local_address()));
            assert!(alice.has_transport_path(&bob.local_address(), InterfaceKind::QuicOverUdp));
            assert!(tcp_path_neighbor(&alice, bob.local_address()).is_none());
            alice.shutdown();
            bob.shutdown();
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn quic_mode_refuses_a_tcp_hop() {
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (_bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice = Arc::new(Network::new(alice_key, vec![alice_tcp as InterfaceHandle]));
            alice.set_transport_preference(TransportPreference::Quic);
            let bob = NodeAddress::from_pubkey(&bob_key.verifying_key());
            assert!(alice.dial_over_tcp_listener(bob, tcp_listener).await.is_err(), "Quic: no TCP hop");
            assert!(!alice
                .route_peer_over_tcp(&bob, tcp_listener)
                .await
                .expect("route returns false, not an error"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_punched_tcp_stream_carries_first_contact() {
            let alice_key = fresh_signing();
            let bob_key = fresh_signing();
            let (alice_tcp, _) = tcp_iface(&alice_key).await;
            let (bob_tcp, tcp_listener) = tcp_iface(&bob_key).await;
            let alice_pub = alice_key.verifying_key();
            let bob_pub = bob_key.verifying_key();
            let alice = Arc::new(Network::new(alice_key, vec![alice_tcp as InterfaceHandle]));
            let bob = Arc::new(Network::new(bob_key, vec![bob_tcp as InterfaceHandle]));
            seed_peer(&alice, bob_pub, Vec::new());
            seed_peer(&bob, alice_pub, Vec::new());
            alice.start();
            bob.start();

            let stream = timeout(Duration::from_secs(5), TcpStream::connect(tcp_listener))
                .await
                .expect("punch connect within time")
                .expect("punch connect");
            let link = timeout(
                Duration::from_secs(15),
                alice.dial_over_punched(bob.local_address(), tcp_listener, stream, tcp_listener.port()),
            )
            .await
            .expect("punched dial within time")
            .expect("punched link");
            let bob_link = timeout(Duration::from_secs(10), bob.accept())
                .await
                .expect("bob accepts")
                .expect("link");
            link.send(b"over-the-punch").await.expect("send");
            let got = timeout(Duration::from_secs(10), bob_link.recv())
                .await
                .expect("recv within time")
                .expect("recv");
            assert_eq!(got, b"over-the-punch");
            alice.shutdown();
            bob.shutdown();
        }

        /// The dual-transport design needs the `Tcp` hop and the UDP QUIC link to the SAME relay to
        /// land DISTINCT neighbours, and a message sent over the TCP neighbour to reach the relay.
        /// Drives both transports through the real pinned `dial_over_transport` primitive.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn dial_over_transport_tcp_and_udp_land_distinct_neighbours_and_tcp_carries_a_message() {
            let relay_key = fresh_signing();
            let alice_key = fresh_signing();
            let relay_pub = relay_key.verifying_key();
            let alice_pub = alice_key.verifying_key();

            let (relay_tcp, tcp_endpoint) = tcp_iface(&relay_key).await;
            let relay_udp = bind_quic(&relay_key);
            let udp_endpoint = relay_udp.local_addr().expect("relay udp addr");
            let alice_tcp = TcpHopInterface::new(&alice_key, "alice-tcp").expect("alice tcp");
            let alice_udp = bind_quic(&alice_key);

            let relay = Arc::new(Network::new(
                relay_key,
                vec![relay_tcp as InterfaceHandle, relay_udp as InterfaceHandle],
            ));
            let alice = Arc::new(Network::new(
                alice_key,
                vec![
                    alice_tcp.clone() as InterfaceHandle,
                    alice_udp as InterfaceHandle,
                ],
            ));
            seed_peer(&alice, relay_pub, Vec::new());
            seed_peer(&relay, alice_pub, Vec::new());
            relay.start();
            alice.start();
            let relay_id = relay.local_address();

            alice
                .dial_over_transport(relay_id, &tcp_endpoint.to_string(), InterfaceKind::Tcp)
                .await
                .expect("TCP transport link");
            alice
                .dial_over_transport(relay_id, &udp_endpoint.to_string(), InterfaceKind::QuicOverUdp)
                .await
                .expect("UDP transport link");

            let (n_tcp, n_udp) = {
                let map = alice.peer_paths.lock();
                let set = map.get(&relay_id).expect("relay has paths");
                let g = set.lock();
                assert_eq!(g.paths.len(), 2, "both transports registered a path");
                let n_tcp = g
                    .paths
                    .iter()
                    .find(|p| p.iface.kind() == InterfaceKind::Tcp)
                    .map(|p| p.neighbor.clone())
                    .expect("a TCP path to the relay");
                let n_udp = g
                    .paths
                    .iter()
                    .find(|p| p.iface.kind() == InterfaceKind::QuicOverUdp)
                    .map(|p| p.neighbor.clone())
                    .expect("a UDP path to the relay");
                (n_tcp, n_udp)
            };
            assert_ne!(n_tcp, n_udp, "the two transports land distinct neighbours");

            let relay_link = timeout(Duration::from_secs(10), relay.accept())
                .await
                .expect("relay accepts")
                .expect("link");

            // Hand-send over the TCP neighbour, so the message provably rides that transport.
            let frame = NetworkFrame::Data(DataFrame::origin(
                alice.local_address(),
                relay_id,
                b"over-the-tcp-transport".to_vec(),
            ));
            alice_tcp
                .send_frame(&n_tcp, &frame.encode_to_wire())
                .await
                .expect("send over the TCP neighbour");
            let got = timeout(Duration::from_secs(10), relay_link.recv())
                .await
                .expect("recv within time")
                .expect("recv");
            assert_eq!(got, b"over-the-tcp-transport");

            alice.shutdown();
            relay.shutdown();
        }

        /// A peer reached only via a relay over `Tcp` has a RELAYED `Tcp` path, not its own TCP listener:
        /// `peer_on_tcp_listener`/`has_transport_path` must ignore it, and `route_peer_over_tcp` must still
        /// dial the peer's own TCP listener.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_relayed_tcp_path_is_not_the_peers_tcp_listener_and_route_still_dials() {
            let fabric = SimFabric::new();
            let a_addr: SocketAddr = "10.0.0.1:1".parse().unwrap();
            let b_addr: SocketAddr = "10.0.0.2:1".parse().unwrap();
            let a_iface =
                fabric.interface_with_kind(a_addr, NatModel::Public, InterfaceKind::Tcp);
            let b_iface =
                fabric.interface_with_kind(b_addr, NatModel::Public, InterfaceKind::Tcp);
            let a = Arc::new(Network::new(
                fresh_signing(),
                vec![a_iface.clone() as InterfaceHandle],
            ));
            let b = Arc::new(Network::new(fresh_signing(), vec![b_iface as InterfaceHandle]));
            let b_id = b.local_address();
            a.start();
            b.start();

            // B reachable ONLY via a relay over Tcp: a RELAYED path carrying a `Tcp` interface.
            let relay_neighbor = NeighborId("10.0.0.9:1".into());
            a.register_path(
                b_id,
                relay_neighbor,
                a_iface as InterfaceHandle,
                PathQuality::Relay { hops: 1 },
                false,
            );
            assert!(!a.peer_on_tcp_listener(&b_id), "a relayed Tcp path is not the peer's TCP listener");
            assert!(
                !a.has_transport_path(&b_id, InterfaceKind::Tcp),
                "Direct-only: a relayed path is not a transport path"
            );

            // `route_peer_over_tcp` must still dial B's own listener instead of short-circuiting.
            let dialed = a
                .route_peer_over_tcp(&b_id, b_addr)
                .await
                .expect("route returns a verdict");
            assert!(dialed, "it dialed the peer's TCP listener");
            assert!(a.peer_on_tcp_listener(&b_id), "the direct Tcp path is now the best");

            a.shutdown();
            b.shutdown();
        }

    }
}
