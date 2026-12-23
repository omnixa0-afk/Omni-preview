//! A quiet media flow, then a burst (docs/bugs/quic-throttles-media-after-a-quiet-screen.md).
//!
//! Live, a still shared screen sent ~1 Mbit/s over a path that carried 100; when the screen
//! changed, the large frame left QUIC at 1–2 Mbit/s and waited inside quinn, and GoogCC took the
//! wait for congestion. The stand sends the same shape as DATAGRAMs on loopback through the
//! impaired forwarder: ~1 Mbit/s of frames for 10 s, after a 3 s file on the same connection;
//! then one 300 KB burst, on a 50 Mbit/s path
//! with a 40 ms RTT and 2 % random loss, and times the burst at the receiver.
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::PrivateKeyDer;

use crate::impaired_udp::{ImpairedUdpForwarder, LossModel, PathImpairment};
use crate::policer_bulk_tests::{endpoint, transport, FineTimer};
use crate::quic::{omni_client_config_for, omni_server_config_for, CongestionChoice, TransportKind};

const ALPN: &[u8] = b"omni-quiet-burst-test";
const ONE_WAY: Duration = Duration::from_millis(20);
const RATE_BYTES_PER_SEC: u64 = 50_000_000 / 8;
const DATAGRAM_BYTES: usize = 1_100;
/// A still screen at 30 fps: 3 datagrams a frame, and once a second a 30-datagram frame (a
/// cursor, a clock, a small change): ~1.05 Mbit/s.
fn quiet_frame_datagrams(frame: u64) -> usize {
    if frame.is_multiple_of(30) { 30 } else { 3 }
}
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const BURST_BYTES: usize = 300 * 1024;
const QUIET: u8 = 0;
const BULK_FOR: Duration = Duration::from_secs(3);
const BURST: u8 = 1;

struct BurstRun {
    /// Pacing once the file was through: the precondition (BBR measured the path)
    pacing_mbit_after_bulk: u64,
    /// Controller state the moment the burst was handed to quinn
    window_before: u64,
    pacing_mbit_before: Option<u64>,
    /// From handing the burst to quinn to the receiver holding 95 % of its datagrams
    burst_to_95: Option<Duration>,
    burst_sent: usize,
    burst_received: usize,
}

fn quiet_then_burst(choice: CongestionChoice, quiet_for: Duration) -> BurstRun {
    let _timer = FineTimer::raise();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    rt.block_on(async move {
        let certified = rcgen::generate_simple_self_signed(vec!["omni".to_string()]).expect("cert");
        let key = PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
        let mut server_config =
            omni_server_config_for(certified.cert.der().clone(), key, ALPN, TransportKind::Udp).expect("server config");
        server_config.transport_config(Arc::new(transport(choice)));
        let server = endpoint(Some(server_config));
        let server_addr: SocketAddr = server.local_addr().expect("server addr");

        let down = PathImpairment {
            delay: ONE_WAY,
            loss: LossModel::None,
            max_datagram_bytes: PathImpairment::ETHERNET_UDP_PAYLOAD,
            ..PathImpairment::CLEAN
        };
        let up = PathImpairment {
            loss: LossModel::Random(0.02),
            rate_bytes_per_sec: RATE_BYTES_PER_SEC,
            queue_limit_bytes: PathImpairment::queue_of(RATE_BYTES_PER_SEC, Duration::from_millis(100)),
            ..down
        };
        let forwarder = ImpairedUdpForwarder::start(server_addr, up, down, 11).expect("forwarder");

        let burst_arrivals: Arc<Mutex<Vec<Instant>>> = Arc::default();
        let arrivals = burst_arrivals.clone();
        let accept = tokio::spawn(async move {
            let connection = server.accept().await.expect("incoming").await.expect("server handshake");
            // The receiver's RTCP: small ack-eliciting datagrams back every 20 ms, so the sender
            // has ACKs of its own to send while its media is quiet.
            let feedback = connection.clone();
            tokio::spawn(async move {
                let mut every = tokio::time::interval(Duration::from_millis(20));
                loop {
                    every.tick().await;
                    if feedback.send_datagram(vec![QUIET; 80].into()).is_err() {
                        break;
                    }
                }
            });
            // The bulk phase: a file on the same connection before the call goes quiet.
            let bulk = connection.clone();
            tokio::spawn(async move {
                if let Ok(mut recv) = bulk.accept_uni().await {
                    let mut buf = vec![0u8; 256 * 1024];
                    while let Ok(Some(_)) = recv.read(&mut buf).await {}
                }
            });
            while let Ok(datagram) = connection.read_datagram().await {
                if datagram.first() == Some(&BURST) {
                    arrivals.lock().unwrap().push(Instant::now());
                }
            }
            server
        });

        let mut client = endpoint(None);
        let mut client_config = omni_client_config_for(ALPN, TransportKind::Udp).expect("client config");
        client_config.transport_config(Arc::new(transport(choice)));
        client.set_default_client_config(client_config);
        let connection = client.connect(forwarder.addr(), "omni").expect("connect").await.expect("client handshake");

        // A file first, as live (the same link carried one at the path's rate): BBR leaves
        // startup, so its window and pacing follow its bandwidth estimate from here on.
        let mut send = connection.open_uni().await.expect("open uni");
        let chunk = vec![0x5Au8; 64 * 1024];
        let bulk_started = Instant::now();
        while bulk_started.elapsed() < BULK_FOR {
            send.write_all(&chunk).await.expect("write");
        }
        send.finish().expect("finish");
        // The whole file is read before the quiet stretch starts, so no tail of it rides along.
        let _ = send.stopped().await;
        let after_bulk = connection.congestion_state();
        let pacing_mbit_after_bulk = after_bulk.pacing_rate().map_or(0, |rate| rate * 8 / 1_000_000);
        println!("after bulk: window {} B, pacing {pacing_mbit_after_bulk} Mbit/s", after_bulk.window());

        let quiet: Vec<u8> = {
            let mut payload = vec![0x5Au8; DATAGRAM_BYTES];
            payload[0] = QUIET;
            payload
        };
        let started = Instant::now();
        let mut frames = tokio::time::interval(FRAME_INTERVAL);
        let mut frame = 0u64;
        while started.elapsed() < quiet_for {
            frames.tick().await;
            frame += 1;
            for _ in 0..quiet_frame_datagrams(frame) {
                connection.send_datagram(quiet.clone().into()).expect("quiet datagram");
            }
        }

        let state = connection.congestion_state();
        let window_before = state.window();
        let pacing_mbit_before = state.pacing_rate().map(|rate| rate * 8 / 1_000_000);
        let burst: Vec<u8> = {
            let mut payload = vec![0xA5u8; DATAGRAM_BYTES];
            payload[0] = BURST;
            payload
        };
        let burst_sent = BURST_BYTES.div_ceil(DATAGRAM_BYTES);
        let burst_at = Instant::now();
        for _ in 0..burst_sent {
            connection.send_datagram(burst.clone().into()).expect("burst datagram");
        }
        // Keep the quiet frames going, as a call does, while the burst drains.
        while burst_at.elapsed() < Duration::from_secs(3) {
            frames.tick().await;
            frame += 1;
            for _ in 0..quiet_frame_datagrams(frame) {
                connection.send_datagram(quiet.clone().into()).expect("quiet datagram");
            }
        }

        let arrivals = burst_arrivals.lock().unwrap().clone();
        let needed = burst_sent * 95 / 100;
        let burst_to_95 = arrivals.get(needed.saturating_sub(1)).map(|at| at.saturating_duration_since(burst_at));
        connection.close(0u32.into(), b"done");
        let server = accept.await.expect("server task");
        client.wait_idle().await;
        drop(server);
        drop(forwarder);
        BurstRun { pacing_mbit_after_bulk, window_before, pacing_mbit_before, burst_to_95, burst_sent, burst_received: arrivals.len() }
    })
}

/// After 10 s of a quiet flow, a 300 KB burst leaves at the path's rate (50 Mbit/s: ~50 ms on the
/// wire plus the 20 ms one-way delay), not at the quiet flow's ~1 Mbit/s (over 2 s): the time the
/// sender had nothing to send must not shrink what the controller lets out.
#[test]
#[ignore = "stand, ~15 s, loopback with a 1 ms timer: cargo test -p omni-net-primitives quiet_flow_then_burst -- --ignored --nocapture"]
fn quiet_flow_then_burst_leaves_at_the_paths_rate() {
    let run = quiet_then_burst(CongestionChoice::Bbr, Duration::from_secs(10));
    println!(
        "quiet-then-burst: window before {} B, pacing before {:?} Mbit/s, burst {}/{} datagrams, 95 % after {:?}",
        run.window_before, run.pacing_mbit_before, run.burst_received, run.burst_sent, run.burst_to_95
    );
    // Precondition: the file took BBR out of startup at about the path's rate. Without it the quiet
    // flow stays in startup, where BBR never lowers its window, and the stand proves nothing.
    // Startup paces at 2.89x its estimate (~145 Mbit/s here), ProbeBW at up to 1.25x (~63).
    let after_bulk = run.pacing_mbit_after_bulk;
    assert!((25..=100).contains(&after_bulk), "BBR is not pacing at the path's rate after the file: {after_bulk} Mbit/s");
    // What the quiet stretch left behind: pacing still about the path, not the quiet flow's
    // ~1 Mbit/s. Pacing, not the window: recovery's first round after a loss legitimately holds the
    // window to a few packets for a quiet flow, whatever the estimate.
    assert!(run.pacing_mbit_before.unwrap_or(0) >= 25, "pacing fell to {:?} Mbit/s", run.pacing_mbit_before);
    let took = run.burst_to_95.expect("95 % of the burst arrived");
    assert!(took < Duration::from_millis(300), "the burst took {took:?}: QUIC let it out at the quiet flow's rate");
}
