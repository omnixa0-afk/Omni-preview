// A pair with no direct way meets on a public relay by itself
// (docs/decisions/automatic-public-relay.md). Nobody added the relay: it comes from the directory.
//
// No record of its own is posted. Both sides already post a beacon on the pair's topic and watch the
// other's. The one called links to a relay first and only then names it in its ordinary beacon
// (`Beacon::meeting`); the caller comes there. So a device that is off costs no relay a link: its
// beacon is old, and nobody goes anywhere until a fresh one answers.
//
// The same exchange serves an invite: its topic secret stands in for the pair's, so three strangers
// (two people and the relay) meet before anyone is a contact.
//
// Nothing here is stored: a relay taken this way is not one of «Мои релеи» and is not passed on.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use omni_mesh_runtime::{MeshLinkQuality, MeshNodeAddress, MeshRuntime};
use omni_rendezvous::{Beacon, MeetingRelay, NatType};

use crate::app_relay_directory::PublicRelayV1;
use crate::omni_app_trace_log;

/// A direct dial still possible gets this head start before the relay.
const DIRECT_HEAD_START: Duration = Duration::from_millis(if cfg!(test) { 300 } else { 3000 });
/// A beacon at most this old: its device is up now, not merely up some time this half-day.
const ALIVE_WITHIN_MS: u64 = 3 * 60_000;
/// How long the one who named the relay waits for the other there.
const WAIT_FOR_PEER: Duration = Duration::from_secs(90);
/// While a pair talks through a stranger's relay, each side asks the other this often whether it
/// still hears, and takes the relay for a bad one after two questions without an answer.
const ASK_EVERY: Duration = Duration::from_secs(60);
const SILENT_FOR: Duration = Duration::from_secs(150);
/// How long the first answer through a relay may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 5 });
/// How long the way through the relay may take to be found.
const PATH_BUDGET: Duration = Duration::from_secs(10);
/// The directory is read again after this; an empty answer sooner.
const CATALOG_FOR: Duration = Duration::from_secs(15 * 60);
const EMPTY_CATALOG_FOR: Duration = Duration::from_secs(2 * 60);
const CATALOG_BUDGET: Duration = Duration::from_secs(10);
/// A relay that failed us is passed over this long, doubled at each repeat up to a day.
const BAD_FOR: Duration = Duration::from_secs(10 * 60);
const BAD_FOR_MAX: Duration = Duration::from_secs(24 * 3600);
/// Our unchanged beacon is posted again to call a silent peer no more often than this, doubled each
/// time up to an hour. The peer posts its own when it comes up, so a long pause loses nothing.
const CALL_AGAIN_AFTER: Duration = Duration::from_secs(2 * 60);
const CALL_AGAIN_MAX: Duration = Duration::from_secs(3600);
/// How long a relay may take to let us in.
const LINK_BUDGET: Duration = Duration::from_secs(4);
/// Relays asked at once, and in all for one meeting. The first to answer is the nearest to us, so each
/// one more shortens the way, and leaves fewer pairs waiting for a second round behind dead ones; but
/// the well-placed relays then get more of the pairs (docs/decisions/automatic-public-relay.md §2).
const AT_ONCE: usize = 4;
const CANDIDATES: usize = 2 * AT_ONCE;
/// A relay seen for less than this comes after the known ones.
const NEWCOMER_SECS: u64 = 13 * 3600;

struct Meeting {
    peer: MeshNodeAddress,
    relay: MeetingRelay,
    /// We named it (the peer comes to us), or came to the one the peer named.
    named_by_us: bool,
    since: Instant,
    /// When the peer last answered (or asked) through it, by the check below.
    heard: Option<Instant>,
    asked: Option<Instant>,
}

impl Meeting {
    /// Nobody there: the peer never came, or stopped answering.
    fn alone(&self, now: Instant) -> bool {
        match self.heard {
            Some(at) => now.saturating_duration_since(at) >= SILENT_FOR,
            None => now.saturating_duration_since(self.since) >= WAIT_FOR_PEER,
        }
    }
}

#[derive(Default)]
struct Profile {
    /// Topic secret → where that pair meets.
    meetings: HashMap<[u8; 32], Meeting>,
    /// Relays whose link we opened for a meeting, so closing it is ours too.
    opened: HashSet<MeshNodeAddress>,
    bad: HashMap<[u8; 20], (Instant, Duration)>,
    catalog: Option<(Instant, Vec<PublicRelayV1>)>,
    /// Topic secrets being worked on, so two dials of one pair do not take two relays.
    busy: HashSet<[u8; 32]>,
    /// The peer whose first answer through a relay is awaited: its topic secret, and whether it came.
    awaited: HashMap<MeshNodeAddress, ([u8; 32], bool)>,
    /// The freshest beacon seen of a node.
    seen_ts: HashMap<[u8; 20], u64>,
    /// Topic secret → when we last called, and the pause after it.
    called: HashMap<[u8; 32], (Instant, Duration)>,
}

fn profiles() -> MutexGuard<'static, HashMap<String, Profile>> {
    static PROFILES: OnceLock<Mutex<HashMap<String, Profile>>> = OnceLock::new();
    PROFILES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

fn with_profile<T>(db_path: &str, f: impl FnOnce(&mut Profile) -> T) -> T {
    f(profiles().entry(db_path.to_string()).or_default())
}

pub(crate) fn clear_meeting_relays_for_profile(db_path: &str) {
    profiles().remove(db_path);
}

/// Whether `node` is a relay we went to only to meet someone: it hears nothing about our account.
pub(crate) fn is_meeting_relay(db_path: &str, node: &MeshNodeAddress) -> bool {
    profiles().get(db_path).is_some_and(|profile| {
        profile.opened.contains(node) || profile.meetings.values().any(|m| &m.relay.node == node.as_bytes())
    })
}

/// Whether we named a relay to this pair and have not heard the other side there yet: its beacon is to
/// be read whatever link the network believes in.
pub(crate) fn is_waiting(db_path: &str, secret: &[u8; 32]) -> bool {
    profiles()
        .get(db_path)
        .and_then(|profile| profile.meetings.get(secret))
        .is_some_and(|meeting| meeting.named_by_us && meeting.heard.is_none())
}

/// The relay to name in our beacon on this topic: only while we are linked to it.
pub(crate) fn meeting_for(runtime: &MeshRuntime, db_path: &str, secret: &[u8; 32]) -> Option<MeetingRelay> {
    let relay = profiles().get(db_path)?.meetings.get(secret).filter(|m| m.named_by_us)?.relay.clone();
    runtime.has_link(&MeshNodeAddress::from_bytes(relay.node)).then_some(relay)
}

/// Whether nothing the peer published can be dialed at all: both NATs are symmetric and there is no
/// forward, listener or own-network address. Then there is no direct dial to wait for.
fn no_direct_way(my_nat: NatType, peer: &Beacon) -> bool {
    my_nat == NatType::Symmetric
        && peer.nat_type == NatType::Symmetric
        && peer.forwarded.is_empty()
        && peer.tcp_direct.is_empty()
        && peer.tcp_punch.is_none()
        && peer.local.is_empty()
        && peer.local_tcp.is_empty()
}

/// Whether the beacon says its device is up now. By the clock; or, for a peer whose clock is off, by
/// being newer than one we saw before.
fn alive(previous_ts: Option<u64>, ts_ms: u64, now_ms: u64) -> bool {
    now_ms.abs_diff(ts_ms) <= ALIVE_WITHIN_MS || previous_ts.is_some_and(|previous| ts_ms > previous)
}

/// What a peer may name: at least one address, public ones only (loopback in the same-host test mesh),
/// few of them.
fn acceptable(relay: &MeetingRelay, me: [u8; 20], peer: [u8; 20], loopback_ok: bool) -> Option<MeetingRelay> {
    let public = |list: &[String]| -> Vec<String> {
        list.iter()
            .filter(|text| {
                text.parse::<std::net::SocketAddr>()
                    .is_ok_and(|addr| addr.port() != 0 && (omni_rendezvous::is_public_ip(addr.ip()) || loopback_ok && addr.ip().is_loopback()))
            })
            .take(2)
            .cloned()
            .collect()
    };
    let relay = MeetingRelay { node: relay.node, udp: public(&relay.udp), tcp: public(&relay.tcp), refused: relay.refused };
    (relay.node != me && relay.node != peer && !(relay.udp.is_empty() && relay.tcp.is_empty())).then_some(relay)
}

/// The network a relay sits in: one operator's block is one choice, not three.
fn subnet(relay: &PublicRelayV1) -> Option<Vec<u8>> {
    let addr = relay.udp.iter().chain(&relay.tcp).find_map(|text| text.parse::<std::net::SocketAddr>().ok())?;
    Some(match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.octets()[..3].to_vec(),
        std::net::IpAddr::V6(ip) => ip.octets()[..6].to_vec(),
    })
}

/// The relays this pair tries, best first. Each pair has its own order — by a hash of its secret and
/// the relay — so a thousand pairs spread over the relays instead of all taking the «best» one, and a
/// relay cannot aim itself at a pair. A busy relay and a newcomer come up less often; a full one never.
fn candidates(secret: &[u8; 32], relays: &[PublicRelayV1], passed_over: impl Fn(&[u8; 20]) -> bool) -> Vec<MeetingRelay> {
    use sha2::{Digest, Sha256};
    let mut ranked: Vec<(f64, &PublicRelayV1, [u8; 20])> = relays
        .iter()
        .filter(|relay| relay.load != "full")
        .filter_map(|relay| {
            let node = <[u8; 20]>::try_from(hex::decode(&relay.node_id).ok()?).ok()?;
            if passed_over(&node) {
                return None;
            }
            let digest = Sha256::new()
                .chain_update(b"omni-meeting-relay-v1")
                .chain_update(secret)
                .chain_update(node)
                .finalize();
            let raw = u64::from_be_bytes(digest[..8].try_into().expect("8 of 32"));
            // Weighted rendezvous hashing: the chance to come first is proportional to the weight.
            let unit = (raw as f64 + 1.0) / (u64::MAX as f64 + 2.0);
            let weight = if relay.load == "busy" { 0.3 } else { 1.0 }
                * if relay.seniority_secs < NEWCOMER_SECS { 0.3 } else { 1.0 };
            Some((-unit.ln() / weight, relay, node))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    let mut subnets = HashSet::new();
    ranked
        .into_iter()
        .filter(|(_, relay, _)| subnet(relay).is_some_and(|subnet| subnets.insert(subnet)))
        .take(CANDIDATES)
        .map(|(_, relay, node)| MeetingRelay {
            node,
            udp: relay.udp.iter().take(2).cloned().collect(),
            tcp: relay.tcp.iter().take(2).cloned().collect(),
            refused: None,
        })
        .collect()
}

impl Profile {
    fn passed_over(&self, node: &[u8; 20], now: Instant) -> bool {
        self.bad.get(node).is_some_and(|(until, _)| now < *until)
    }

    fn mark_bad(&mut self, node: [u8; 20], now: Instant) {
        let pause = self.bad.get(&node).map_or(BAD_FOR, |(_, last)| (*last * 2).min(BAD_FOR_MAX));
        self.bad.insert(node, (now + pause, pause));
    }

    /// Whether to call the peer again now, and note that we did.
    fn call_due(&mut self, secret: &[u8; 32], now: Instant) -> bool {
        match self.called.get(secret) {
            Some((at, pause)) if now.saturating_duration_since(*at) < *pause => false,
            last => {
                let pause = last.map_or(CALL_AGAIN_AFTER, |(_, pause)| (*pause * 2).min(CALL_AGAIN_MAX));
                self.called.insert(*secret, (now, pause));
                true
            }
        }
    }
}

/// Holds a pair's turn; let go on every way out.
struct Turn<'a> {
    db_path: &'a str,
    secret: &'a [u8; 32],
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(profile) = profiles().get_mut(self.db_path) {
            profile.busy.remove(self.secret);
        }
    }
}

/// «Do you hear me» between the two, over the same frames the messages go in and sealed by what only
/// they know. A relay's word proves nothing: it can say it knows the way, answer the network's own
/// pings for the peer, and swallow all the rest.
const CHECK_MAGIC: &[u8; 8] = b"omnimeet";
const CHECK_LEN: usize = 8 + 1 + 16 + 16;
const ASK: u8 = 1;
const ANSWER: u8 = 2;

fn check_frame(kind: u8, secret: &[u8; 32], from: &MeshNodeAddress, to: &MeshNodeAddress, nonce: [u8; 16]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    // Every part has a fixed length and half of the digest stays back: nothing to extend.
    let seal = Sha256::new()
        .chain_update(b"omni-meeting-check-v1")
        .chain_update(secret)
        .chain_update([kind])
        .chain_update(from.as_bytes())
        .chain_update(to.as_bytes())
        .chain_update(nonce)
        .finalize();
    let mut frame = Vec::with_capacity(CHECK_LEN);
    frame.extend_from_slice(CHECK_MAGIC);
    frame.push(kind);
    frame.extend_from_slice(&nonce);
    frame.extend_from_slice(&seal[..16]);
    frame
}

/// Ask `peer` over the link we have with it now.
fn ask(runtime: &MeshRuntime, secret: &[u8; 32], peer: MeshNodeAddress) {
    // The minute in it: an answer kept back by a relay is worth nothing later.
    let mut nonce = [0u8; 16];
    nonce[..8].copy_from_slice(&(crate::current_unix_ms() as u64 / 60_000).to_be_bytes());
    let Ok(random) = omni_crypto::random_bytes(8) else {
        return;
    };
    nonce[8..].copy_from_slice(&random);
    let _ = runtime.send_wire(peer, &check_frame(ASK, secret, &runtime.node_address(), &peer, nonce));
}

/// Whether the frame's minute, by its sender's or our own clock (an answer carries ours), is now.
fn fresh(nonce: &[u8; 16], now_ms: u64) -> bool {
    let minute = u64::from_be_bytes(nonce[..8].try_into().expect("8 of 16"));
    minute.abs_diff(now_ms / 60_000) <= 1
}

/// Whether a frame is a check: those are taken by [`on_check`], anything else is the app's.
pub(crate) fn is_check(bytes: &[u8]) -> bool {
    bytes.len() == CHECK_LEN && bytes.starts_with(CHECK_MAGIC)
}

/// A check from `peer` ([`is_check`]): an answer is noted, a question answered — when it is sealed by a
/// secret we meet this peer by.
pub(crate) fn on_check(runtime: &MeshRuntime, db_path: &str, peer: MeshNodeAddress, bytes: &[u8]) {
    let me = runtime.node_address();
    let kind = bytes[8];
    let nonce: [u8; 16] = bytes[9..25].try_into().expect("16 bytes");
    let now_ms = crate::current_unix_ms() as u64;
    let sealed_by = |secret: &[u8; 32]| check_frame(kind, secret, &peer, &me, nonce) == bytes;
    let secret = with_profile(db_path, |profile| {
        // Our own clock is in an answer; a question may come from a clock that is off, and answering
        // it tells the asker nothing it did not know.
        let heard = kind == ASK || kind == ANSWER && fresh(&nonce, now_ms);
        if !heard {
            return None;
        }
        if let Some((secret, answered)) = profile.awaited.get_mut(&peer) {
            if sealed_by(secret) {
                *answered |= kind == ANSWER;
                return Some(*secret);
            }
        }
        let (secret, meeting) = profile.meetings.iter_mut().find(|(secret, m)| m.peer == peer && sealed_by(secret))?;
        meeting.heard = Some(Instant::now());
        Some(*secret)
    });
    if let (ASK, Some(secret)) = (kind, secret) {
        let _ = runtime.send_wire(peer, &check_frame(ANSWER, &secret, &me, &peer, nonce));
    }
}

/// Whether `peer` itself answers through what we just linked to.
fn answers(runtime: &MeshRuntime, db_path: &str, secret: &[u8; 32], peer: MeshNodeAddress) -> bool {
    with_profile(db_path, |profile| profile.awaited.insert(peer, (*secret, false)));
    let until = Instant::now() + ANSWER_WITHIN;
    let mut ask_at = Instant::now();
    let answered = || with_profile(db_path, |profile| profile.awaited.get(&peer).is_some_and(|(_, answered)| *answered));
    while !answered() && Instant::now() < until {
        if Instant::now() >= ask_at {
            ask(runtime, secret, peer);
            ask_at = Instant::now() + Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    with_profile(db_path, |profile| profile.awaited.remove(&peer)).is_some_and(|(_, answered)| answered)
}

/// Link to the relay, over UDP and then its TCP listener. Whether it is up.
fn link(runtime: &MeshRuntime, db_path: &str, relay: &MeetingRelay) -> bool {
    let node = MeshNodeAddress::from_bytes(relay.node);
    if runtime.has_link(&node) {
        return true;
    }
    // Before the dial: our hello maker asks who this is the moment the link is up.
    with_profile(db_path, |profile| profile.opened.insert(node));
    let parse = |list: &[String]| list.iter().filter_map(|text| text.parse().ok()).collect::<Vec<std::net::SocketAddr>>();
    let up = crate::dial_direct_within(
        runtime,
        runtime.transport_preference(),
        node,
        parse(&relay.udp),
        parse(&relay.tcp),
        Some(LINK_BUDGET),
    )
    .is_ok();
    if !up {
        with_profile(db_path, |profile| profile.opened.remove(&node));
    }
    up
}

/// What a meeting came to, for the trace and the tests.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Met {
    /// Linked, or someone else is on it, or it is not ours to do.
    Nothing,
    /// We came to the relay the peer named, and the peer is there.
    Came,
    /// We sit on a relay and named it to the peer.
    Named,
    /// The peer's device is not up: no relay was touched. `true` — we called it.
    Away(bool),
    /// No relay in the directory took us.
    NoRelay,
}

/// The peer's beacon is here. Give a possible direct dial its head start, then meet on a relay.
/// `republish` posts our beacon again now: with the relay, or as it was — the call. Blocks; runs on
/// the pair's own rendezvous thread.
pub(crate) fn meet(
    runtime: &MeshRuntime,
    db_path: &str,
    secret: &[u8; 32],
    my_nat: NatType,
    peer_beacon: &Beacon,
    catalog: &dyn Fn() -> Vec<PublicRelayV1>,
    republish: &dyn Fn(Option<MeetingRelay>),
) -> Met {
    let peer = MeshNodeAddress::from_bytes(peer_beacon.node);
    let now_ms = crate::current_unix_ms() as u64;
    let (took_turn, is_alive) = with_profile(db_path, |profile| {
        let previous = profile.seen_ts.insert(peer_beacon.node, peer_beacon.ts_ms);
        (profile.busy.insert(*secret), alive(previous, peer_beacon.ts_ms, now_ms))
    });
    if !took_turn {
        return Met::Nothing;
    }
    let _turn = Turn { db_path, secret };
    // The peer says ours does not carry it. Before asking whether we are linked: what the relay let
    // through one way still looks like a link here.
    if let Some(refused) = peer_beacon.meeting.as_ref().and_then(|named| named.refused) {
        let ours = with_profile(db_path, |profile| {
            let ours = profile.meetings.get(secret).filter(|m| m.named_by_us && m.relay.node[0] == refused)?.relay.node;
            profile.meetings.remove(secret);
            Some(ours)
        });
        if let Some(ours) = ours {
            give_up(runtime, db_path, ours, peer);
        }
    }
    let until = Instant::now() + if no_direct_way(my_nat, peer_beacon) { Duration::ZERO } else { DIRECT_HEAD_START };
    while !runtime.has_link(&peer) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    // A node of ours or a contact's that both know is nearer than a stranger's relay. A peer that has
    // named one looked for that already.
    let named_any = is_alive && peer_beacon.meeting.is_some();
    if runtime.has_link(&peer) || !named_any && runtime.dial_relay_fallback(peer, Some(PATH_BUDGET)) {
        return Met::Nothing;
    }
    let me = *runtime.node_address().as_bytes();
    let passed_over = |node: &[u8; 20]| with_profile(db_path, |profile| profile.passed_over(node, Instant::now()));
    if let Some(named) = peer_beacon.meeting.as_ref().filter(|_| is_alive).and_then(|named| acceptable(named, me, peer_beacon.node, runtime.local_loopback_allowed())) {
        // Both named one: the smaller stays, unless it does not carry the peer.
        let ours_stands = with_profile(db_path, |profile| {
            profile.meetings.get(secret).is_some_and(|m| m.named_by_us && m.relay.node < named.node)
        });
        if ours_stands && !passed_over(&named.node) {
            return Met::Named;
        }
        if !passed_over(&named.node) {
            if link(runtime, db_path, &named)
                && runtime.dial_relay_fallback(peer, Some(PATH_BUDGET))
                && answers(runtime, db_path, secret, peer)
            {
                note(db_path, secret, peer, named, true);
                return Met::Came;
            }
            // It took no link of ours, or carried nothing to the peer: name one ourselves.
            give_up(runtime, db_path, named.node, peer);
        }
    }
    if !is_alive {
        let call = with_profile(db_path, |profile| profile.call_due(secret, Instant::now()));
        if call {
            republish(None);
        }
        return Met::Away(call);
    }
    // What the peer named did not carry us (or is on our bad list still): say so with ours.
    let refused = peer_beacon.meeting.as_ref().map(|named| named.node[0]);
    let standing = with_profile(db_path, |profile| {
        profile.meetings.get(secret).filter(|m| m.named_by_us).map(|m| m.relay.clone())
    });
    if let Some(standing) = standing {
        let linked = runtime.has_link(&MeshNodeAddress::from_bytes(standing.node));
        if linked && standing.refused == refused && !passed_over(&standing.node) {
            return Met::Named; // said already; the peer is on its way
        }
    }
    // One we already sit on for someone else needs no new link.
    let held = with_profile(db_path, |profile| {
        profile.meetings.values().map(|m| m.relay.clone()).filter(|relay| relay.node != peer_beacon.node).collect::<Vec<_>>()
    });
    let held = held.into_iter().find(|relay| !passed_over(&relay.node) && runtime.has_link(&MeshNodeAddress::from_bytes(relay.node)));
    let take = |relay: MeetingRelay| {
        let relay = MeetingRelay { refused, ..relay };
        note(db_path, secret, peer, relay.clone(), false);
        republish(Some(relay));
    };
    if let Some(relay) = held {
        take(relay);
        return Met::Named;
    }
    let tried = candidates(secret, &catalog(), |node| node == &me || node == &peer_beacon.node || passed_over(node));
    // A few at once: the first to answer is the nearest, and a dead one holds nobody up. The others'
    // links are closed on the tick.
    let mut failed = Vec::new();
    for some in tried.chunks(AT_ONCE) {
        let (answers, answered) = std::sync::mpsc::channel();
        let taken = std::thread::scope(|scope| {
            for relay in some {
                let answers = answers.clone();
                scope.spawn(move || {
                    let _ = answers.send((relay, link(runtime, db_path, relay)));
                });
            }
            drop(answers);
            let mut taken = false;
            for (relay, up) in answered {
                match up {
                    true if !taken => {
                        taken = true;
                        take(relay.clone());
                    }
                    true => {}
                    false => failed.push(relay.node),
                }
            }
            taken
        });
        if taken {
            with_profile(db_path, |profile| failed.iter().for_each(|node| profile.mark_bad(*node, Instant::now())));
            return Met::Named;
        }
    }
    // None at all is more likely our own network than all of them: nobody is blamed.
    Met::NoRelay
}

/// This relay does not carry us to `peer`. Its link goes at once, unless another pair of ours is on it:
/// while it stands, the next search for a way finds the same one.
fn give_up(runtime: &MeshRuntime, db_path: &str, relay: [u8; 20], peer: MeshNodeAddress) {
    let node = MeshNodeAddress::from_bytes(relay);
    let close = with_profile(db_path, |profile| {
        profile.mark_bad(relay, Instant::now());
        !profile.meetings.values().any(|m| m.relay.node == relay) && profile.opened.remove(&node)
    });
    omni_app_trace_log("meeting-relay/give-up", &format!("peer={peer} relay={node} closed={close}"));
    if close {
        runtime.close_direct_with(node);
    }
    if runtime.peer_relay_node(&peer).is_none_or(|through| through == node) {
        runtime.forget_relayed_path(peer);
    }
}

fn note(db_path: &str, secret: &[u8; 32], peer: MeshNodeAddress, relay: MeetingRelay, there: bool) {
    let now = Instant::now();
    with_profile(db_path, |profile| {
        profile.called.remove(secret);
        profile.meetings.insert(*secret, Meeting { peer, relay, named_by_us: !there, since: now, heard: there.then_some(now), asked: None });
    });
}

/// The directory as this profile last read it, read anew when old.
pub(crate) fn catalog(runtime: &MeshRuntime, db_path: &str) -> Vec<PublicRelayV1> {
    let known = with_profile(db_path, |profile| {
        profile.catalog.as_ref().and_then(|(at, relays)| {
            let good_for = if relays.is_empty() { EMPTY_CATALOG_FOR } else { CATALOG_FOR };
            (at.elapsed() < good_for).then(|| relays.clone())
        })
    });
    if let Some(known) = known {
        return known;
    }
    let relays = crate::app_relay_directory::read_directory(runtime, db_path, Instant::now() + CATALOG_BUDGET);
    omni_app_trace_log("meeting-relay/catalog", &format!("relays={}", relays.len()));
    with_profile(db_path, |profile| profile.catalog = Some((Instant::now(), relays.clone())));
    relays
}

/// Every tick: let go of a relay nobody needs — the pair went direct, or the peer never came or fell
/// silent. A relay whose link was ours to open is closed then.
pub(crate) fn tend_meeting_relays(runtime: &MeshRuntime, db_path: &str) {
    let now = Instant::now();
    let (mut to_ask, mut swallowed) = (Vec::new(), Vec::new());
    let closing: Vec<MeshNodeAddress> = {
        let mut profiles = profiles();
        let Some(profile) = profiles.get_mut(db_path) else {
            return;
        };
        profile.meetings.retain(|secret, meeting| {
            let quality = runtime.peer_link_quality(&meeting.peer);
            if matches!(quality, Some(MeshLinkQuality::Direct)) {
                return false;
            }
            if meeting.alone(now) {
                // The network still calls the peer reachable, and the peer says nothing: swallowed. A
                // peer that merely went away has no path by now.
                if meeting.heard.is_some() && quality.is_some() {
                    swallowed.push((meeting.peer, meeting.relay.node));
                }
                return false;
            }
            if quality.is_some() && meeting.asked.is_none_or(|at| now.saturating_duration_since(at) >= ASK_EVERY) {
                meeting.asked = Some(now);
                to_ask.push((*secret, meeting.peer));
            }
            true
        });
        let (meetings, busy) = (&profile.meetings, !profile.busy.is_empty());
        let closing: Vec<MeshNodeAddress> = profile
            .opened
            .iter()
            // A pair at work may have linked to it a moment ago and not noted it yet.
            .filter(|node| !busy && !meetings.values().any(|m| &m.relay.node == node.as_bytes()))
            .copied()
            .collect();
        for node in &closing {
            profile.opened.remove(node);
        }
        closing
    };
    for (peer, relay) in swallowed {
        give_up(runtime, db_path, relay, peer);
    }
    for (secret, peer) in to_ask {
        ask(runtime, &secret, peer);
    }
    for node in closing {
        omni_app_trace_log("meeting-relay/leave", &format!("relay={node}"));
        runtime.close_direct_with(node);
    }
}

/// As if the peer had been gone from the relay for long enough.
#[cfg(test)]
pub(crate) fn peer_gone_long_ago_for_test(db_path: &str) {
    with_profile(db_path, |profile| {
        for meeting in profile.meetings.values_mut() {
            let long_ago = Instant::now().checked_sub(SILENT_FOR).expect("up for longer");
            meeting.since = long_ago;
            meeting.heard = meeting.heard.map(|_| long_ago);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(n: u16, load: &str, seniority_secs: u64) -> PublicRelayV1 {
        PublicRelayV1 {
            node_id: format!("{n:040x}"),
            name: String::new(),
            udp: vec![format!("203.{}.{}.1:443", n / 256, n % 256)],
            tcp: Vec::new(),
            load: load.into(),
            seniority_secs,
            found_on: Vec::new(),
            score: 0.0,
        }
    }

    fn secret(n: u32) -> [u8; 32] {
        let mut secret = [0u8; 32];
        secret[..4].copy_from_slice(&n.to_be_bytes());
        secret
    }

    /// A thousand relays and three thousand pairs: no honest relay carries more than three average
    /// shares, a full one gets nobody, and both devices of a pair list the same relays.
    #[test]
    fn pairs_spread_over_a_thousand_relays() {
        let relays: Vec<_> = (0..1000).map(|n| relay(n, if n < 50 { "full" } else { "free" }, 30 * 86_400)).collect();
        let mut taken: HashMap<[u8; 20], usize> = HashMap::new();
        for pair in 0..9500 {
            let first = candidates(&secret(pair), &relays, |_| false);
            assert_eq!(first.len(), CANDIDATES);
            *taken.entry(first[0].node).or_default() += 1;
        }
        let most = taken.values().max().copied().unwrap_or(0);
        assert!(most <= 30, "ten is the average share, the fullest got {most}");
        assert!(relays[..50].iter().all(|r| !taken.keys().any(|node| hex::encode(node) == r.node_id)));
        let mut other_order = relays.clone();
        other_order.reverse();
        assert_eq!(candidates(&secret(7), &relays, |_| false), candidates(&secret(7), &other_order, |_| false));
    }

    /// A third of the directory dead: in every ten thousand pairs at most a few find nobody alive among
    /// their candidates, and most need only the first few.
    #[test]
    fn a_third_of_the_directory_dead_leaves_nobody_without_a_relay() {
        let relays: Vec<_> = (0..1000).map(|n| relay(n, "free", 30 * 86_400)).collect();
        let dead = |relay: &MeetingRelay| u16::from_be_bytes([relay.node[18], relay.node[19]]) % 10 < 3;
        let (mut nobody, mut at_first) = (0, 0);
        for pair in 0..3000 {
            let tried = candidates(&secret(pair), &relays, |_| false);
            nobody += usize::from(tried.iter().all(dead));
            at_first += usize::from(!tried[..AT_ONCE].iter().all(dead));
        }
        assert!(nobody <= 1, "{nobody} pairs of 3000 without a relay");
        assert!(at_first >= 2950, "{at_first} of 3000 met on the first few");
    }

    #[test]
    fn one_subnet_is_one_choice_and_a_bad_relay_is_passed_over() {
        let mut crowd: Vec<_> = (0..200).map(|n| relay(n, "free", 30 * 86_400)).collect();
        for relay in &mut crowd {
            relay.udp = vec!["198.51.100.9:443".into()];
        }
        crowd.push(relay(900, "free", 30 * 86_400));
        assert_eq!(candidates(&secret(1), &crowd, |_| false).len(), 2, "the crowd's block once, and the other relay");
        let bad = candidates(&secret(1), &crowd, |_| false)[0].node;
        assert!(candidates(&secret(1), &crowd, |node| *node == bad).iter().all(|relay| relay.node != bad));
    }

    #[test]
    fn a_device_is_up_by_a_fresh_beacon_or_a_newer_one_than_before() {
        let now = 1_790_000_000_000;
        assert!(alive(None, now - 60_000, now));
        assert!(!alive(None, now - 3_600_000, now), "posted an hour ago: it may be off by now");
        assert!(!alive(Some(now - 3_600_000), now - 3_600_000, now), "the same one again");
        assert!(alive(Some(now - 7_200_000), now - 3_600_000, now), "its clock is an hour behind");
    }

    #[test]
    fn a_named_relay_is_dialed_at_public_addresses_only() {
        let named = |udp: &str| MeetingRelay { node: [3; 20], udp: vec![udp.into()], tcp: Vec::new(), refused: None };
        assert!(acceptable(&named("8.8.8.8:443"), [1; 20], [2; 20], false).is_some());
        for private in ["192.168.1.1:443", "127.0.0.1:443", "8.8.8.8:0", "nonsense"] {
            assert_eq!(acceptable(&named(private), [1; 20], [2; 20], false), None, "{private}");
        }
        assert_eq!(acceptable(&named("8.8.8.8:443"), [3; 20], [2; 20], false), None, "ourselves");
    }

    #[test]
    fn a_failing_relay_and_a_silent_peer_are_asked_ever_more_seldom() {
        let (mut profile, start) = (Profile::default(), Instant::now());
        profile.mark_bad([1; 20], start);
        assert!(profile.passed_over(&[1; 20], start + BAD_FOR / 2));
        assert!(!profile.passed_over(&[1; 20], start + BAD_FOR));
        profile.mark_bad([1; 20], start);
        assert!(profile.passed_over(&[1; 20], start + BAD_FOR));

        let pair = secret(1);
        assert!(profile.call_due(&pair, start));
        assert!(!profile.call_due(&pair, start + CALL_AGAIN_AFTER / 2));
        assert!(profile.call_due(&pair, start + CALL_AGAIN_AFTER));
        assert!(!profile.call_due(&pair, start + CALL_AGAIN_AFTER * 2), "the pause doubled");
    }
}
