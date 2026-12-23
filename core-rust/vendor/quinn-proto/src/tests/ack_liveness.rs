use super::*;

const PERIOD: Duration = Duration::from_secs(2);

fn connect(keep_alive: Option<Duration>) -> (Pair, ConnectionHandle, ConnectionHandle) {
    connect_for(PERIOD, keep_alive)
}

fn connect_for(
    period: Duration,
    keep_alive: Option<Duration>,
) -> (Pair, ConnectionHandle, ConnectionHandle) {
    let mut client = client_config();
    let mut transport = TransportConfig::default();
    transport.ack_liveness_timeout(Some(period));
    transport.keep_alive_interval(keep_alive);
    client.transport_config(Arc::new(transport));
    let mut server = server_config();
    let mut server_transport = TransportConfig::default();
    server_transport.keep_alive_interval(Some(Duration::from_millis(250)));
    server.transport = Arc::new(server_transport);
    let mut pair = Pair::new(Default::default(), server);
    let (client, server) = pair.connect_with(client);
    (pair, client, server)
}

fn tick(pair: &mut Pair, drop_outbound: bool) {
    pair.time += Duration::from_millis(10);
    pair.drive_client();
    if drop_outbound {
        pair.server.inbound.clear();
    }
    pair.drive_server();
}

#[test]
fn idle_pair_survives_past_ack_liveness_period() {
    let (mut pair, client, server) = connect(Some(PERIOD / 2));
    let end = pair.time + PERIOD * 4;
    while pair.time < end {
        tick(&mut pair, false);
    }
    assert!(!pair.client_conn_mut(client).is_closed());
    assert!(!pair.server_conn_mut(server).is_closed());
    assert!(pair.client_conn_mut(client).stats().frame_tx.ping > 0);
}

#[test]
fn ack_liveness_supplies_its_own_idle_probes() {
    let (mut pair, client, _) = connect(None);
    let end = pair.time + PERIOD * 4;
    while pair.time < end {
        tick(&mut pair, false);
    }
    assert!(!pair.client_conn_mut(client).is_closed());
    assert!(pair.client_conn_mut(client).stats().frame_tx.ping > 0);
}

#[test]
fn one_way_loss_expires_despite_inbound_packets() {
    let (mut pair, client, _) = connect(Some(PERIOD / 2));
    let before = pair.client_conn_mut(client).stats().udp_rx.datagrams;
    let cut = pair.time;
    while pair.time - cut < PERIOD * 2 && !pair.client_conn_mut(client).is_closed() {
        tick(&mut pair, true);
    }
    let elapsed = pair.time - cut;
    assert!(pair.client_conn_mut(client).stats().udp_rx.datagrams > before);
    assert_matches!(pair.client_conn_mut(client).poll(), Some(Event::ConnectionLost { reason: ConnectionError::TimedOut }));
    assert!(elapsed.abs_diff(PERIOD) <= Duration::from_millis(100), "one-way timeout after {elapsed:?}");
}

#[test]
fn idle_hop_sends_a_second_ping_before_the_liveness_deadline() {
    let period = Duration::from_secs(17);
    let first_probe = Duration::from_secs(10);
    let (mut pair, client, _) = connect_for(period, Some(first_probe));
    let cut = pair.time;
    let mut pings = Vec::new();
    while !pair.client_conn_mut(client).is_closed() && pair.time - cut < period * 2 {
        let before = pair.client_conn_mut(client).stats().frame_tx.ping;
        tick(&mut pair, true);
        if pair.client_conn_mut(client).stats().frame_tx.ping > before {
            pings.push(pair.time - cut);
        }
    }
    let followup = first_probe + period / 3;
    println!("PINGs after cut: {pings:?}; timeout at {:?}", pair.time - cut);
    assert!(pings.iter().any(|at| at.abs_diff(first_probe) < Duration::from_millis(100)));
    assert!(
        pings.iter().any(|at| at.abs_diff(followup) < Duration::from_millis(100)),
        "no follow-up PING near {followup:?}"
    );
    assert!((pair.time - cut).abs_diff(period) < Duration::from_millis(100));
}

#[test]
fn endpoint_receive_time_excludes_connection_event_queue_delay_from_rtt() {
    let period = Duration::from_secs(17);
    let (mut pair, client, _) = connect_for(period, Some(Duration::from_secs(10)));
    pair.client_conn_mut(client).ping();
    pair.drive_client();
    pair.time += Duration::from_millis(30);
    pair.drive_server();
    pair.time += Duration::from_millis(30);
    pair.drive_server();
    assert!(!pair.client.inbound.is_empty(), "the peer sent its ACK");

    // The endpoint already read the ACK. Only its connection driver is late.
    let received = pair.time;
    pair.client.drive_incoming(received, pair.server.addr);
    pair.time += period - Duration::from_secs(1);
    pair.drive_client();
    assert!(pair.client_conn_mut(client).rtt() < Duration::from_millis(100));
    assert!(!pair.client_conn_mut(client).is_closed());
    pair.time = received + period + Duration::from_millis(10);
    pair.drive_client();
    assert_matches!(
        pair.client_conn_mut(client).poll(),
        Some(Event::ConnectionLost { reason: ConnectionError::TimedOut })
    );
}

#[test]
fn ack_liveness_allows_at_least_three_probe_timeouts() {
    let (mut pair, client, _) = connect(Some(PERIOD / 2));
    resume_with_buffered_ack(&mut pair, client);
    let resumed = pair.time;
    let conn = pair.client_conn_mut(client);
    conn.handle_timeout(resumed + PERIOD + Duration::from_millis(500));
    assert!(!conn.is_closed(), "the long RTT sample raised the PTO floor");
    conn.handle_timeout(resumed + PERIOD * 12);
    assert!(conn.is_closed());
}

#[test]
fn stream_and_datagram_acks_sustain_liveness_without_idle_probes() {
    for datagrams in [false, true] {
        let (mut pair, client, _) = connect(Some(PERIOD / 2));
        let stream = pair.client_streams(client).open(Dir::Uni).unwrap();
        let before = pair.client_conn_mut(client).stats();
        for _ in 0..40 {
            if datagrams {
                pair.client_datagrams(client).send(Bytes::from_static(b"media"), false).unwrap();
            } else {
                assert_eq!(pair.client_send(client, stream).write(&[1; 1024]).unwrap(), 1024);
            }
            for _ in 0..20 {
                tick(&mut pair, false);
            }
        }
        let conn = pair.client_conn_mut(client);
        let after = conn.stats();
        assert!(!conn.is_closed());
        assert!(after.frame_rx.acks > before.frame_rx.acks);
        assert_eq!(after.frame_tx.ping, before.frame_tx.ping);
    }
}

#[test]
fn close_stops_ack_liveness_and_keep_alive() {
    let (mut pair, client, _) = connect(Some(PERIOD / 2));
    let now = pair.time;
    let conn = pair.client_conn_mut(client);
    conn.close(now, VarInt(0), Bytes::new());
    conn.handle_timeout(now + PERIOD * 2);
    assert!(conn.poll_timeout().is_none());
    assert!(!matches!(conn.poll(), Some(Event::ConnectionLost { reason: ConnectionError::TimedOut })));
}

#[test]
fn buffered_ack_refreshes_liveness_after_driver_stall() {
    let (mut pair, client, _) = connect(Some(PERIOD / 2));
    resume_with_buffered_ack(&mut pair, client);
    let resumed = pair.time;
    let conn = pair.client_conn_mut(client);
    conn.handle_timeout(resumed);
    assert!(!conn.is_closed(), "a fresh ACK must give the resumed driver a new liveness window");
}

fn resume_with_buffered_ack(pair: &mut Pair, client: ConnectionHandle) {
    pair.client_conn_mut(client).ping();
    pair.drive_client();
    pair.time += Duration::from_millis(30);
    pair.drive_server();
    pair.time += Duration::from_millis(30);
    pair.drive_server();
    assert!(!pair.client.inbound.is_empty(), "the peer sent its ACK");

    pair.time += PERIOD * 2;
    let resumed = pair.time;
    let mut response = Vec::new();
    while let Some((_, ecn, packet)) = pair.client.inbound.pop_front() {
        let event = pair.client.endpoint.handle(resumed, pair.server.addr, None, ecn, packet, &mut response);
        if let Some(DatagramEvent::ConnectionEvent(handle, event)) = event {
            assert_eq!(handle, client);
            pair.client_conn_mut(client).handle_event(event);
        }
    }
}
