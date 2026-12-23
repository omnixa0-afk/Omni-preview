//! OMNI PATCH (failed paths): tests for holding back migration to an address that failed path
//! validation, and for letting it go when the current path stops delivering.
//!
//! The client sits behind a NAT. What it sends reaches the server from an address the test picks
//! per step (`from`); what the server sends reaches the client only when sent to
//! `pair.client.addr`. All addresses are IPv4 on one IP, so every migration is a port rebinding
//! that inherits the RTT estimate, as with a real NAT.

use std::collections::VecDeque;

use super::*;

/// One-way delay
const LATENCY: Duration = Duration::from_millis(10);

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn secs(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn new_port() -> SocketAddr {
    SocketAddr::new(
        Ipv4Addr::LOCALHOST.into(),
        CLIENT_PORTS.lock().unwrap().next().unwrap(),
    )
}

/// A connected pair whose client is at a fresh IPv4 address, which it returns
fn connect(client_config: ClientConfig) -> (Pair, ConnectionHandle, ConnectionHandle, SocketAddr) {
    let mut pair = Pair::default();
    let addr = new_port();
    pair.client.addr = addr;
    pair.latency = LATENCY;
    let (client_ch, server_ch) = pair.connect_with(client_config);
    let settled = pair.time + secs(1);
    run_until(&mut pair, server_ch, settled, addr);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), addr);
    (pair, client_ch, server_ch, addr)
}

/// Random loss on one client port, both ways, from a fixed seed
struct Loss {
    port: SocketAddr,
    permille: u64,
    state: u64,
}

impl Loss {
    fn new(port: SocketAddr, permille: u64) -> Self {
        Self {
            port,
            permille,
            state: 0x9E37_79B9_7F4A_7C15,
        }
    }

    /// Whether a packet through `port` is lost
    fn drops(&mut self, port: SocketAddr) -> bool {
        if port != self.port {
            return false;
        }
        // xorshift64*
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        ((self.state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) & 0x3ff)
            < self.permille * 1024 / 1000
    }
}

/// How the client's ports behave, beyond the defaults (every port carries the client's packets
/// up with `pair.latency`; only `pair.client.addr` carries replies back, with `pair.latency`)
#[derive(Default)]
struct Lines {
    loss: Option<Loss>,
    /// Further ports that carry replies back
    also_return: Vec<SocketAddr>,
    /// One-way delay of a port both ways, instead of `pair.latency`
    latency: Vec<(SocketAddr, Duration)>,
    /// The client's datagrams on their way to the server, by arrival time, with the port each
    /// left through
    up: VecDeque<(Instant, SocketAddr, Option<EcnCodepoint>, BytesMut)>,
}

impl Lines {
    fn with_loss(loss: Loss) -> Self {
        Self {
            loss: Some(loss),
            ..Self::default()
        }
    }

    fn latency(&self, pair: &Pair, port: SocketAddr) -> Duration {
        self.latency
            .iter()
            .find(|&&(p, _)| p == port)
            .map_or(pair.latency, |&(_, latency)| latency)
    }
}

/// Queues a datagram by its arrival time; datagrams on different ports may overtake each other
fn enqueue<T>(queue: &mut VecDeque<T>, datagram: T, arrival: impl Fn(&T) -> Instant) {
    let at = queue
        .iter()
        .position(|queued| arrival(queued) > arrival(&datagram))
        .unwrap_or(queue.len());
    queue.insert(at, datagram);
}

/// What `run_traced` saw
#[derive(Default)]
struct Trace {
    /// Every change of the server's remote address, with its time
    changes: Vec<(Instant, SocketAddr)>,
    /// When datagrams from the client reached the server
    arrivals: Vec<Instant>,
}

/// Lets the server handle what has arrived, as if it all came from `from`, and passes on what it
/// sends to the client's real address
fn drive_server_from(pair: &mut Pair, from: SocketAddr) {
    drive_server_on(pair, from, &mut Lines::default());
}

fn drive_server_on(pair: &mut Pair, from: SocketAddr, lines: &mut Lines) {
    pair.server.drive(pair.time, from);
    let outbound: Vec<_> = pair.server.outbound.drain(..).collect();
    for (transmit, buffer) in outbound {
        let to = transmit.destination;
        let lost = lines.loss.as_mut().is_some_and(|l| l.drops(to));
        if (to == pair.client.addr || lines.also_return.contains(&to)) && !lost {
            let arrival = pair.time + lines.latency(pair, to);
            enqueue(
                &mut pair.client.inbound,
                (arrival, transmit.ecn, buffer.as_ref().into()),
                |d| d.0,
            );
        }
    }
}

/// Runs the pair until `until`, the client's packets reaching the server from `from`. Returns
/// every change of the server's remote address, with its time.
fn run_until(
    pair: &mut Pair,
    server_ch: ConnectionHandle,
    until: Instant,
    from: SocketAddr,
) -> Vec<(Instant, SocketAddr)> {
    run_traced(pair, server_ch, until, from, &mut Lines::default()).changes
}

/// `run_until` on `lines`, also recording when the client's datagrams arrive
fn run_traced(
    pair: &mut Pair,
    server_ch: ConnectionHandle,
    until: Instant,
    from: SocketAddr,
    lines: &mut Lines,
) -> Trace {
    let mut trace = Trace::default();
    let mut remote = pair.server_conn_mut(server_ch).remote_address();
    let mut received = pair.server_conn_mut(server_ch).stats().udp_rx.datagrams;
    // Whatever an earlier run left on its way arrives as if from `from`
    for (arrival, ecn, datagram) in pair.server.inbound.drain(..) {
        enqueue(&mut lines.up, (arrival, from, ecn, datagram), |d| d.0);
    }
    for _ in 0..1_000_000 {
        pair.drive_client();
        // Judge each datagram the client just sent once, as it enters the line
        let latency = lines.latency(pair, from);
        let sent: Vec<_> = pair.server.inbound.drain(..).collect();
        for (_, ecn, datagram) in sent {
            if !lines.loss.as_mut().is_some_and(|l| l.drops(from)) {
                let arrival = pair.time + latency;
                enqueue(&mut lines.up, (arrival, from, ecn, datagram), |d| d.0);
            }
        }
        // Each datagram reaches the server from the port it left through
        while lines.up.front().is_some_and(|d| d.0 <= pair.time) {
            let (arrival, port, ecn, datagram) = lines.up.pop_front().unwrap();
            pair.server.inbound.push_back((arrival, ecn, datagram));
            pair.server.drive_incoming(pair.time, port);
        }
        drive_server_on(pair, from, lines);
        let now = pair.time;
        let server = pair.server_conn_mut(server_ch);
        let now_received = server.stats().udp_rx.datagrams;
        if now_received != received {
            trace.arrivals.push(now);
            received = now_received;
        }
        let now_remote = server.remote_address();
        if now_remote != remote {
            trace.changes.push((now, now_remote));
            remote = now_remote;
        }
        if pair.time >= until {
            let undelivered = lines.up.drain(..);
            pair.server
                .inbound
                .extend(undelivered.map(|(t, _, ecn, d)| (t, ecn, d)));
            return trace;
        }
        let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup());
        let next = min_opt(next, lines.up.front().map(|d| d.0));
        pair.time = match next {
            Some(t) if t <= until => t.max(pair.time),
            _ => until,
        };
    }
    panic!("the pair never reached {until:?}");
}

/// The client sends one ack-eliciting packet that reaches the server from `from`
fn client_ping_from(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    from: SocketAddr,
) {
    pair.client_conn_mut(client_ch).ping();
    let until = pair.time + LATENCY;
    run_until(pair, server_ch, until, from);
}

/// The server migrates to `port` on a packet from it, and returns to `back` on the client's next
/// packet, before `port` answered: `port` failed validation once
fn fail_once(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    port: SocketAddr,
    back: SocketAddr,
) {
    client_ping_from(pair, client_ch, server_ch, port);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), port);
    client_ping_from(pair, client_ch, server_ch, back);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), back);
    // The server is back on the path it had to `back`, validated before
    let settled = pair.time + ms(200);
    run_until(pair, server_ch, settled, back);
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// Both sides send every `tick`; the client's packets leave through B on odd ticks and through A
/// on even ones, for `ticks` ticks. Returns when, after `start`, the server moved to B.
fn split_nat(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    (a, b): (SocketAddr, SocketAddr),
    tick: Duration,
    ticks: u32,
    lines: &mut Lines,
) -> Vec<Duration> {
    let start = pair.time;
    let mut tries = Vec::new();
    for i in 0..ticks {
        let from = if i % 2 == 1 { b } else { a };
        pair.client_conn_mut(client_ch).ping();
        pair.server_conn_mut(server_ch).ping();
        let until = start + tick * (i + 1);
        let trace = run_traced(pair, server_ch, until, from, lines);
        tries.extend(
            trace
                .changes
                .iter()
                .filter(|&&(_, to)| to == b)
                .map(|&(t, _)| t - start),
        );
    }
    tries
}

/// Backoffs after the 1st..4th failure (`FailedPaths`)
const BACKOFFS: [u64; 4] = [1, 2, 4, 8];

/// A NAT sends the client's flow out of ports A and B in turn; only A carries replies back, and
/// both sides keep sending. The server tries B once, then only once per backoff (1, 2, 4, 8, 15 s),
/// not on every packet from B as stock Quinn does.
#[test]
fn split_nat_second_port_is_tried_once_per_backoff_while_the_first_port_delivers() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let tick = ms(50);

    // 20 s: tries at about 0, 1, 3, 7 and 15 s
    let tries = split_nat(
        &mut pair,
        client_ch,
        server_ch,
        (a, b),
        tick,
        400,
        &mut Lines::default(),
    );

    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    assert!(pair.server_conn_mut(server_ch).path_validated());
    // The first B packet (tick 1) arrives one latency into it. Each try fails at the next A
    // packet, one tick later, and the next try is the first B packet after the backoff; B packets
    // come every two ticks, so every gap is the backoff plus one to three ticks.
    assert_eq!(tries.first(), Some(&(tick + LATENCY)), "tries: {tries:?}");
    assert_eq!(tries.len(), 5, "tries: {tries:?}");
    for (gap, backoff) in tries.windows(2).map(|w| w[1] - w[0]).zip(BACKOFFS) {
        assert!(
            gap >= secs(backoff) + tick && gap <= secs(backoff) + 3 * tick,
            "tries: {tries:?}"
        );
    }
}

/// The split NAT again, with 3% random loss on A both ways. A still delivers, so lost packets and
/// their PTOs do not send the server to B between backoffs. Then A dies for good, and the server
/// reaches B within two PTOs of stall plus the ticks until B's next packet.
#[test]
fn split_nat_with_loss_on_the_first_port_still_tries_the_second_only_per_backoff() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let tick = ms(50);
    let mut lines = Lines::with_loss(Loss::new(a, 30));

    let tries = split_nat(
        &mut pair,
        client_ch,
        server_ch,
        (a, b),
        tick,
        400,
        &mut lines,
    );

    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    // A lost B packet can only delay a try; nothing else starts one
    assert!((1..=5).contains(&tries.len()), "tries: {tries:?}");
    for (gap, backoff) in tries.windows(2).map(|w| w[1] - w[0]).zip(BACKOFFS) {
        assert!(gap >= secs(backoff), "tries: {tries:?}");
    }

    // A dies; both sides keep sending, the client only through B
    pair.client.addr = b;
    let pto = pair.server_conn_mut(server_ch).data_pto();
    let died = pair.time;
    let mut changes = Vec::new();
    for i in 1..=40 {
        pair.client_conn_mut(client_ch).ping();
        pair.server_conn_mut(server_ch).ping();
        changes.extend(run_until(&mut pair, server_ch, died + tick * i, b));
    }
    assert_eq!(
        changes.first().map(|c| c.1),
        Some(b),
        "changes: {changes:?}"
    );
    // The server's first unanswered packet is sent at once; A stalls two PTOs later, and the next
    // B packet (one every tick) moves the server, one latency after it is sent
    let bound = 2 * pto + tick + LATENCY;
    assert!(
        changes[0].0 - died <= bound,
        "moved {:?} after A died, bound {bound:?}",
        changes[0].0 - died
    );
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// Port B failed once and is held back; an ACK-only packet from it is held. Returns when B failed.
fn fail_and_hold(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    (a, b): (SocketAddr, SocketAddr),
) -> Instant {
    fail_once(pair, client_ch, server_ch, b, a);
    let failed_at = pair.time;
    // The server's PING reaches the client over A; the client's ACK-only reply leaves through B
    let pings_before = pair.server_conn_mut(server_ch).stats().frame_tx.ping;
    let datagrams_before = pair.server_conn_mut(server_ch).stats().udp_rx.datagrams;
    pair.server_conn_mut(server_ch).ping();
    let replied = pair.time + 10 * LATENCY;
    assert!(run_until(pair, server_ch, replied, b).is_empty());
    let server = pair.server_conn_mut(server_ch);
    assert_eq!(server.remote_address(), a, "A delivers, B stays held");
    assert_eq!(server.stats().udp_rx.datagrams, datagrams_before + 1);
    assert_eq!(
        server.stats().frame_tx.ping,
        pings_before + 1,
        "the held ACK acknowledged a PING just sent on A, so the server does not ask again"
    );
    failed_at
}

/// B is held while A delivers. One packet the server sends on A is lost: its PTO fires, the
/// probes are acknowledged, and the server stays on A.
#[test]
fn one_lost_packet_on_the_current_path_does_not_move_the_server_to_a_held_port() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    fail_and_hold(&mut pair, client_ch, server_ch, (a, b));

    let lost_before = pair.server_conn_mut(server_ch).stats().path.lost_packets;
    pair.server_conn_mut(server_ch).ping();
    pair.server.drive(pair.time, a);
    pair.server.outbound.clear(); // lost
    let until = pair.time + secs(2);
    let changes = run_until(&mut pair, server_ch, until, b);

    assert!(changes.is_empty(), "changes: {changes:?}");
    let server = pair.server_conn_mut(server_ch);
    assert_eq!(
        server.stats().path.lost_packets,
        lost_before + 1,
        "the PTO's probes were acknowledged, which showed the packet lost"
    );
    assert_eq!(server.remote_address(), a);
    assert!(server.path_validated());
}

/// B is held while A delivers. The RTT on A jumps to 1.5 PTOs, so the ACK of the server's next
/// packet comes after its PTO fired, though before two PTOs: the server stays on A.
#[test]
fn an_ack_later_than_one_pto_does_not_move_the_server_to_a_held_port() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    fail_and_hold(&mut pair, client_ch, server_ch, (a, b));

    let pto = pair.server_conn_mut(server_ch).data_pto();
    pair.latency = pto * 3 / 4; // a round trip of 1.5 PTOs
    pair.server_conn_mut(server_ch).ping();
    let until = pair.time + secs(2);
    let changes = run_until(&mut pair, server_ch, until, b);

    assert!(changes.is_empty(), "changes: {changes:?}");
    let server = pair.server_conn_mut(server_ch);
    assert_eq!(server.remote_address(), a);
    assert!(server.path_validated());
}

/// B is held while A delivers. Then A's return path dies and the peer goes quiet. The server's
/// next packet on A is not acknowledged: two PTOs later A has stalled, and the PTO that follows
/// moves the server to B without waiting for the peer.
#[test]
fn held_port_takes_over_from_a_stalled_path_while_the_peer_is_quiet() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let failed_at = fail_and_hold(&mut pair, client_ch, server_ch, (a, b));

    // A's return path dies; the client is quiet from now on
    pair.client.addr = b;
    let pto = pair.server_conn_mut(server_ch).data_pto();
    let died = pair.time;
    pair.server_conn_mut(server_ch).ping();
    let changes = run_until(&mut pair, server_ch, died + secs(1), b);

    assert!(died - failed_at < secs(1), "B is still in its backoff");
    assert_eq!(changes.len(), 1, "changes: {changes:?}");
    let (moved_at, to) = changes[0];
    assert_eq!(to, b);
    // PTOs fire one and then two PTOs apart (backoff): at 1 PTO A has not stalled, at 3 it has
    let after = moved_at - died;
    assert!(
        after >= 2 * pto && after <= 3 * pto + LATENCY,
        "moved {after:?} after A died, PTO {pto:?}"
    );
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// B is held while A delivers, and the held ACK suppressed the server's PING. A's return path dies
/// while neither side sends: the server stays on A and sends nothing, which loses nothing. When
/// it next sends, A stalls on that packet and the server moves to B as above.
#[test]
fn held_port_takes_over_when_an_idle_server_next_sends() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    fail_and_hold(&mut pair, client_ch, server_ch, (a, b));

    pair.client.addr = b;
    let pings_before = pair.server_conn_mut(server_ch).stats().frame_tx.ping;
    let idle = pair.time + secs(5);
    assert!(run_until(&mut pair, server_ch, idle, b).is_empty());
    assert_eq!(
        pair.server_conn_mut(server_ch).stats().frame_tx.ping,
        pings_before,
        "nothing to send, nothing probed"
    );

    let pto = pair.server_conn_mut(server_ch).data_pto();
    let sent = pair.time;
    pair.server_conn_mut(server_ch).ping();
    let changes = run_until(&mut pair, server_ch, sent + secs(1), b);

    assert_eq!(changes.len(), 1, "changes: {changes:?}");
    let (moved_at, to) = changes[0];
    assert_eq!(to, b);
    let after = moved_at - sent;
    assert!(
        after >= 2 * pto && after <= 3 * pto + LATENCY,
        "moved {after:?} after the server sent, PTO {pto:?}"
    );
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// Port B failed five times, so its backoff is 15 s. A's return path then dies while the server
/// has a packet in flight on it. The client's next keep-alive, which leaves through B 10 s later,
/// moves the server to B on arrival: A has stalled, so B is not held back.
#[test]
fn packet_from_a_failed_port_migrates_at_once_when_the_current_path_has_stalled() {
    let _guard = subscribe();
    let mut client_config = client_config();
    let mut transport = TransportConfig::default();
    transport.keep_alive_interval(Some(secs(10)));
    client_config.transport_config(transport.into());
    let (mut pair, client_ch, server_ch, a) = connect(client_config);
    let b = new_port();
    for failures in 1..=5 {
        fail_once(&mut pair, client_ch, server_ch, b, a);
        if failures < 5 {
            // Past the backoff of 2^(failures - 1) s, so the next packet from B migrates
            let next = pair.time + secs(1 << (failures - 1)) + ms(50);
            run_until(&mut pair, server_ch, next, a);
        }
    }
    let failed_at = pair.time;

    pair.client.addr = b;
    let pto = pair.server_conn_mut(server_ch).data_pto();
    let died = pair.time;
    pair.server_conn_mut(server_ch).ping();
    let trace = run_traced(
        &mut pair,
        server_ch,
        died + secs(12),
        b,
        &mut Lines::default(),
    );

    let changes = &trace.changes;
    assert_eq!(changes.len(), 1, "changes: {changes:?}");
    let (moved_at, to) = changes[0];
    assert_eq!(to, b);
    let keep_alive = trace.arrivals[0];
    assert!(
        keep_alive - died >= 2 * pto,
        "A had stalled when it arrived"
    );
    assert!(
        moved_at - keep_alive < pto,
        "moved on the keep-alive, not on a timer"
    );
    assert!(
        moved_at - failed_at < secs(15),
        "B was still in its backoff"
    );
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// The client moves from A to B for good. The server's validation of B is interrupted by a
/// higher-numbered packet from A sent just before the move, which counts as a failure of B. A no
/// longer carries replies, so the server reaches B within a few PTOs, not after B's 1 s backoff.
#[test]
fn interrupted_validation_does_not_delay_failover_when_the_old_port_dies() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let pto = pair.server_conn_mut(server_ch).data_pto();

    // Packet n leaves through B, packet n + 1 through A 1 ms later; only B carries replies now
    pair.client.addr = b;
    pair.client_conn_mut(client_ch).ping();
    pair.drive_client();
    pair.time += ms(1);
    pair.client_conn_mut(client_ch).ping();
    pair.drive_client();
    pair.time += LATENCY - ms(1);
    drive_server_from(&mut pair, b);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    pair.time += ms(1);
    drive_server_from(&mut pair, a);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    let interrupted = pair.time;

    let changes = run_until(&mut pair, server_ch, interrupted + secs(1), b);

    assert_eq!(changes.len(), 1, "changes: {changes:?}");
    let (moved_at, to) = changes[0];
    assert_eq!(to, b);
    // The validation of A's new path times out (3 PTOs) and the server returns to its old path
    // to A; then a B packet held on it sends a PING, A stalls on it two PTOs later and the next PTO
    // moves the server (3 PTOs). The B packet comes with the client's own probe, within one more
    // PTO, and a round trip.
    let bound = 7 * pto + 2 * LATENCY;
    assert!(
        moved_at - interrupted <= bound,
        "moved {:?} after the interruption, bound {bound:?}",
        moved_at - interrupted
    );
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// The client moves from A to B for good, and B is much slower. B inherits A's RTT estimate, so
/// the first validation times out before B's answer arrives and the server returns to dead A. The
/// late acknowledgements teach the server B's RTT, and a later validation succeeds. The learned RTT
/// also stretches A's stall window (2 PTOs) to about B's backoff, so the bound is the backoff.
#[test]
fn port_rebinding_to_a_much_slower_path_is_validated_after_the_rtt_is_learned() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let fast_rtt = pair.server_conn_mut(server_ch).rtt();
    pair.client.addr = b;
    pair.latency = ms(300);
    let moved = pair.time;

    let mut changes = Vec::new();
    for i in 1..=20 {
        // The client sends every 200 ms
        pair.client_conn_mut(client_ch).ping();
        changes.extend(run_until(&mut pair, server_ch, moved + ms(200) * i, b));
    }

    let to: Vec<_> = changes.iter().map(|&(_, to)| to).collect();
    assert_eq!(
        to[..2],
        [b, a],
        "the first validation of B times out: {changes:?}"
    );
    assert_eq!(to.last(), Some(&b), "changes: {changes:?}");
    // At most two tries fail on a too-small RTT; after the second failure B's backoff is 2 s, and
    // then the client's next packet (every 200 ms) arrives one latency (300 ms) after it is sent
    let failures: Vec<_> = changes.iter().filter(|&&(_, to)| to == a).collect();
    assert!(failures.len() <= 2, "changes: {changes:?}");
    let reached = changes.last().unwrap().0 - failures.last().unwrap().0;
    assert!(
        reached <= secs(2) + ms(200) + ms(300),
        "changes: {changes:?}"
    );
    let server = pair.server_conn_mut(server_ch);
    assert!(server.path_validated());
    // Smoothed RTT moves 1/8 of the way per sample, so it is still well short of 600 ms
    assert!(
        server.rtt() >= 5 * fast_rtt,
        "RTT {:?}, was {fast_rtt:?}",
        server.rtt()
    );
}

/// The client moves from A to B for good, and the server's first validation of B is lost. The
/// validation times out and the server returns to dead A; the client's next packet from B is held
/// only until A stalls.
#[test]
fn new_port_whose_first_validation_is_lost_is_reached_well_before_its_backoff_ends() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    pair.client.addr = b;
    let moved = pair.time;

    pair.client_conn_mut(client_ch).ping();
    pair.drive_client();
    pair.time += LATENCY;
    pair.server.drive(pair.time, b);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    pair.server.outbound.clear(); // the PATH_CHALLENGE and everything with it is lost
    let changes = run_until(&mut pair, server_ch, moved + secs(2), b);

    let to: Vec<_> = changes.iter().map(|&(_, to)| to).collect();
    assert_eq!(to, [a, b], "changes: {changes:?}");
    let (returned_at, _) = changes[0];
    let (reached_at, _) = changes[1];
    // A stall needs two PTOs without an ACK, and a stalled path's PTO fires within three PTOs of
    // its packet; the B packet that starts it comes with the client's probe and a round trip
    let pto = pair.server_conn_mut(server_ch).data_pto();
    let bound = 4 * pto + 2 * LATENCY;
    assert!(
        reached_at - returned_at <= bound,
        "B reached {:?} after the failure, bound {bound:?}; its backoff is 1 s",
        reached_at - returned_at
    );
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// The client moves from A to B for good. While the server validates B, a packet arrives from a
/// third port C that carries nothing back. The server still ends on B, validated, in well under
/// B's 1 s backoff.
///
/// C's validation times out (3 PTOs) and the server returns to A; from there it is as in
/// `interrupted_validation_does_not_delay_failover_when_the_old_port_dies`.
#[test]
fn third_port_during_validation_does_not_strand_the_connection() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, _a) = connect(client_config());
    let b = new_port();
    let c = new_port();
    pair.client.addr = b;
    let moved = pair.time;

    client_ping_from(&mut pair, client_ch, server_ch, b);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    client_ping_from(&mut pair, client_ch, server_ch, c);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), c);
    let changes = run_until(&mut pair, server_ch, moved + secs(2), b);

    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    assert!(pair.server_conn_mut(server_ch).path_validated());
    let (reached_at, _) = *changes.last().unwrap();
    let pto = pair.server_conn_mut(server_ch).data_pto();
    let bound = 7 * pto + 2 * LATENCY;
    assert!(
        reached_at - moved <= bound,
        "changes: {changes:?}, bound {bound:?}"
    );
}

/// The server has just moved to port C and not validated it yet; port B failed and is held back.
/// What arrives from B does not raise C's anti-amplification budget: only C's own packets do.
#[test]
fn held_packets_do_not_raise_the_current_unvalidated_paths_amplification_budget() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let c = new_port();
    fail_once(&mut pair, client_ch, server_ch, b, a);

    client_ping_from(&mut pair, client_ch, server_ch, c);
    let server = pair.server_conn_mut(server_ch);
    assert_eq!(server.remote_address(), c);
    assert!(!server.path_validated());
    let budget_before = server.total_recvd();
    assert_ne!(budget_before, 0, "C's own packet counts");

    client_ping_from(&mut pair, client_ch, server_ch, b);
    let server = pair.server_conn_mut(server_ch);
    assert_eq!(
        server.remote_address(),
        c,
        "B is held back while C is fresh"
    );
    assert_eq!(server.total_recvd(), budget_before);
}

/// B is held while A delivers; then both stop answering. The server moves to B when A stalls,
/// B's validation times out, and the server returns to A and keeps probing it, without tripping
/// over the loss timer of the path it left.
#[test]
fn held_port_that_is_dead_too_sends_the_server_back_to_its_old_path() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    fail_and_hold(&mut pair, client_ch, server_ch, (a, b));

    // The client is now somewhere neither A nor B reaches
    pair.client.addr = new_port();
    let died = pair.time;
    pair.server_conn_mut(server_ch).ping();
    let changes = run_until(&mut pair, server_ch, died + secs(3), b);

    let to: Vec<_> = changes.iter().map(|&(_, to)| to).collect();
    assert_eq!(to, [b, a], "changes: {changes:?}");
    assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// B is held while A delivers. An RTT spike on A outlasts the stall window, so the server moves
/// to B, whose return is dead. The late ACK then acknowledges what A had in flight, B's validation
/// times out and the server returns to A with nothing in flight there, while the loss timer is
/// still armed for the probes sent to B. When it fires, it must find a timer that fits A.
#[test]
fn returning_to_a_path_with_nothing_in_flight_rearms_the_loss_timer() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    fail_and_hold(&mut pair, client_ch, server_ch, (a, b));
    // Datagrams from B, held, give B enough anti-amplification credit to keep probing after the
    // move, so the loss timer stays armed for it
    for _ in 0..3 {
        pair.client_datagrams(client_ch)
            .send(vec![0; 1000].into(), true)
            .unwrap();
        let until = pair.time + 2 * LATENCY;
        assert!(run_until(&mut pair, server_ch, until, b).is_empty());
    }

    let pto = pair.server_conn_mut(server_ch).data_pto();
    // A round trip of 4 PTOs: A stalls at 2 PTOs and the server moves at the PTO after, at 3
    pair.latency = 2 * pto;
    let spiked = pair.time;
    pair.server_conn_mut(server_ch).ping();
    let changes = run_until(&mut pair, server_ch, spiked + 3 * pto + LATENCY, b);
    assert_eq!(
        changes.iter().map(|c| c.1).collect::<Vec<_>>(),
        [b],
        "moved to B"
    );

    // At 4 PTOs the ACK of the PING arrives: A has nothing in flight now
    let changes = run_until(&mut pair, server_ch, spiked + 4 * pto + LATENCY, b);
    assert!(changes.is_empty(), "changes: {changes:?}");

    // Nothing more gets through. B's validation times out 3 PTOs after the move and the server
    // returns to A, before B's next PTO
    pair.client.addr = new_port();
    let mut cut = Lines::with_loss(Loss::new(b, 1000));
    let trace = run_traced(&mut pair, server_ch, spiked + secs(3), b, &mut cut);
    let to: Vec<_> = trace.changes.iter().map(|c| c.1).collect();
    assert_eq!(to, [a], "changes: {:?}", trace.changes);
    assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// The server moves to B, whose return is dead, and comes back to A on the client's next packet.
/// What it sends on A meanwhile is lost (3% loss makes this happen about once a minute at 20
/// packets a second). A delivered moments ago, so the server keeps using it until B's backoff
/// ends. Stock Quinn validated A again from scratch: its padded PATH_CHALLENGE used up the
/// anti-amplification budget, with that packet lost nothing more could be sent and acknowledged,
/// A looked stalled and the next packet from B moved the server there.
#[test]
fn return_to_the_previous_port_keeps_its_validated_path_when_the_first_packet_back_is_lost() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    client_ping_from(&mut pair, client_ch, server_ch, b);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    pair.client.inbound.clear(); // lost
    client_ping_from(&mut pair, client_ch, server_ch, a);
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    pair.client.inbound.clear(); // lost

    // The split NAT for 0.9 s, within B's first backoff (1 s)
    let tries = split_nat(
        &mut pair,
        client_ch,
        server_ch,
        (a, b),
        ms(50),
        18,
        &mut Lines::default(),
    );

    assert!(tries.is_empty(), "tries: {tries:?}");
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    assert!(pair.server_conn_mut(server_ch).path_validated());
}

/// What `split_nat_with_spike` saw, as times from its start
#[derive(Debug)]
struct SpikeRun {
    /// Every change of the server's remote address
    changes: Vec<(Duration, SocketAddr)>,
    /// When datagrams reached the client
    client_rx: Vec<Duration>,
}

impl SpikeRun {
    /// Moves to `port` within `from..to`
    fn moves_to(&self, port: SocketAddr, from: Duration, to: Duration) -> usize {
        self.changes
            .iter()
            .filter(|&&(t, p)| p == port && t >= from && t < to)
            .count()
    }

    /// The longest time within `from..to` in which nothing reached the client
    fn longest_silence(&self, from: Duration, to: Duration) -> Duration {
        let mut times: Vec<_> = self
            .client_rx
            .iter()
            .copied()
            .filter(|&t| t >= from && t < to)
            .collect();
        times.insert(0, from);
        times.push(to);
        times.windows(2).map(|w| w[1] - w[0]).max().unwrap()
    }
}

/// One-way delay of both ports outside a spike: a 50 ms round trip
const SPIKE_BASE: Duration = Duration::from_millis(25);
/// One-way delay of A during a spike: a 400 ms round trip, as on a bufferbloated link
const SPIKE_PEAK: Duration = Duration::from_millis(200);

/// A split NAT as in `split_nat`, for `total`: both sides send every 50 ms, the client's packets
/// leave through A and B in turn, A carries replies back. Within `spike`, A's one-way delay is
/// `SPIKE_PEAK` instead of `SPIKE_BASE`. From `b_alive_from` on, if given, the NAT sends the
/// client's packets only through B, and B carries replies back.
fn split_nat_with_spike(
    pair: &mut Pair,
    client_ch: ConnectionHandle,
    server_ch: ConnectionHandle,
    (a, b): (SocketAddr, SocketAddr),
    spike: (Duration, Duration),
    b_alive_from: Option<Duration>,
    total: Duration,
) -> SpikeRun {
    let tick = ms(50);
    let start = pair.time;
    let mut lines = Lines::default();
    let mut run = SpikeRun {
        changes: Vec::new(),
        client_rx: Vec::new(),
    };
    let mut client_rx = pair.client_conn_mut(client_ch).stats().udp_rx.datagrams;
    let mut i = 0;
    while pair.time < start + total {
        let now = pair.time - start;
        let a_latency = if now >= spike.0 && now < spike.1 {
            SPIKE_PEAK
        } else {
            SPIKE_BASE
        };
        lines.latency = vec![(a, a_latency), (b, SPIKE_BASE)];
        let b_alive = b_alive_from.is_some_and(|alive| now >= alive);
        if b_alive {
            lines.also_return = vec![b];
        }
        let from = if b_alive || i % 2 == 1 { b } else { a };
        pair.client_conn_mut(client_ch).ping();
        pair.server_conn_mut(server_ch).ping();
        // Finer steps than a tick, to see when the client receives
        for step in 1..=5 {
            let until = start + now + tick * step / 5;
            let trace = run_traced(pair, server_ch, until, from, &mut lines);
            run.changes
                .extend(trace.changes.iter().map(|&(t, to)| (t - start, to)));
            let received = pair.client_conn_mut(client_ch).stats().udp_rx.datagrams;
            if received != client_rx {
                run.client_rx.push(pair.time - start);
                client_rx = received;
            }
        }
        i += 1;
    }
    run
}

/// B is dead; A's round trip goes from 50 to 400 ms for 5 s, as a bufferbloated link does under
/// load. The first late ACK may move the server to B once, but what A had in flight is then
/// acknowledged while the server is on B: A must come back knowing its new round trip, so the
/// server does not move to B again each time A's ACKs take longer than the old round trip.
#[test]
fn rtt_spike_on_the_current_path_moves_to_a_dead_held_port_at_most_once_per_backoff() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let spike = (secs(4), secs(9));

    let run = split_nat_with_spike(
        &mut pair,
        client_ch,
        server_ch,
        (a, b),
        spike,
        None,
        secs(12),
    );

    // B fails at about 0, 1 and 3 s (backoffs 1, 2, 4 s), so its next try is due at about 7 s.
    // The spike may move the server there earlier, once: that fails B a 4th time and its next
    // try waits 8 s, past the end of the spike. Stock Quinn moved every 0.5 s or so.
    let moves = run.moves_to(b, spike.0, spike.1);
    assert!(moves <= 1, "changes: {:?}", run.changes);
    // A keeps delivering: a move away from A costs at most B's validation, 3 PTOs of the 50 ms
    // round trip (about 0.3 s)
    let silence = run.longest_silence(spike.0, spike.1);
    assert!(
        silence < secs(1),
        "silence {silence:?}, changes: {:?}",
        run.changes
    );
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), a);
    assert!(pair.server_conn_mut(server_ch).path_validated());
    assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// The same spike, but B carries replies from the spike on: the server moves to B and stays
/// there while A is slow.
#[test]
fn rtt_spike_on_the_current_path_moves_to_a_live_held_port_for_good() {
    let _guard = subscribe();
    let (mut pair, client_ch, server_ch, a) = connect(client_config());
    let b = new_port();
    let spike = (secs(4), secs(9));

    let run = split_nat_with_spike(
        &mut pair,
        client_ch,
        server_ch,
        (a, b),
        spike,
        Some(spike.0),
        spike.1,
    );

    // The server moves to B once and stays there
    let in_spike: Vec<_> = run
        .changes
        .iter()
        .filter(|&&(t, _)| t >= spike.0)
        .map(|&(_, to)| to)
        .collect();
    assert_eq!(in_spike, [b], "changes: {:?}", run.changes);
    let silence = run.longest_silence(spike.0, spike.1);
    assert!(
        silence < secs(1),
        "silence {silence:?}, changes: {:?}",
        run.changes
    );
    assert_eq!(pair.server_conn_mut(server_ch).remote_address(), b);
    assert!(pair.server_conn_mut(server_ch).path_validated());
    assert!(!pair.server_conn_mut(server_ch).is_closed());
}
