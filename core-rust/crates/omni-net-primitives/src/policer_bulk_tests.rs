//! Bulk upload over QUIC through a rate POLICER (docs/bugs/quic-sender-twice-the-receiver.md).
//!
//! Live, a 100 Mbit/s ISP tariff on the receiving side: BBR sent ~2x what arrived (the policer
//! dropped the rest, quinn resent it), Cubic sent no excess but crawled at ~6.6 Mbit/s where
//! Windows TCP did 82. This stand puts a client and a server on loopback with the shared impaired
//! forwarder between them, a policer on the upload direction, and prints sent vs delivered bytes.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::{Endpoint, EndpointConfig, TransportConfig};
use rustls::pki_types::PrivateKeyDer;

use crate::impaired_udp::{ImpairedUdpForwarder, LossModel, PathImpairment};
use crate::quic::{
    bind_quic_udp_socket, controller_factory_for, omni_client_config_for, omni_server_config_for,
    omni_transport_config_for, CongestionChoice, TransportKind, UDP_QUEUE_BUDGET,
};

const ALPN: &[u8] = b"omni-policer-test";
/// The live path: ~43 ms RTT, a 100 Mbit/s tariff.
const ONE_WAY: Duration = Duration::from_millis(21);
const RATE_BYTES_PER_SEC: u64 = 100_000_000 / 8;
const POLICER_BURST: u64 = 64 * 1024;

/// The bottleneck on the upload direction.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Bottleneck {
    /// 100 Mbit/s policed: drops above the rate, never queues (the live ISP tariff)
    Policer,
    /// 100 Mbit/s with a 100 ms drop-tail queue (a home router)
    Queue,
    /// No rate limit, only the delay
    Clean,
}

pub(crate) struct PolicedRun {
    pub srtt_ms: f64,
    pub sent_wire_bytes: u64,
    pub delivered_wire_bytes: u64,
    pub policer_drops: u64,
    pub goodput_mbit: f64,
    pub seconds: f64,
    /// MTU black holes the sender's QUIC declared over the whole run, and the MTU at its end
    pub black_holes: u64,
    pub mtu: u16,
}

impl PolicedRun {
    pub fn overhead(&self) -> f64 {
        self.sent_wire_bytes as f64 / self.delivered_wire_bytes.max(1) as f64
    }
}

pub(crate) fn transport(choice: CongestionChoice) -> TransportConfig {
    let mut transport = omni_transport_config_for(TransportKind::Udp);
    // The product's plan for a UDP path, with the controller fixed instead of read from the
    // machine's link cost: the chosen controller under the rate-cap wrapper.
    transport.congestion_controller_factory(Arc::new(crate::bdp_cap::BdpCappedControllerFactory::new(
        controller_factory_for(choice),
        UDP_QUEUE_BUDGET,
    )));
    transport
}

pub(crate) fn endpoint(server: Option<quinn::ServerConfig>) -> Endpoint {
    let socket = bind_quic_udp_socket(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind");
    Endpoint::new(EndpointConfig::default(), server, socket, Arc::new(quinn::TokioRuntime)).expect("endpoint")
}

/// 1 ms system timer for the test's lifetime: at Windows' default 15.6 ms tick the forwarder's
/// delay line and quinn's pacer both sleep in 15 ms steps and the stand, not the policer, becomes
/// the bottleneck (~10 Mbit/s measured).
pub(crate) struct FineTimer;

impl FineTimer {
    pub(crate) fn raise() -> Self {
        #[cfg(windows)]
        {
            #[link(name = "winmm")]
            extern "system" {
                fn timeBeginPeriod(period_ms: u32) -> u32;
            }
            // SAFETY: plain Win32 call with a constant argument.
            unsafe { timeBeginPeriod(1) };
        }
        FineTimer
    }
}

impl Drop for FineTimer {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            #[link(name = "winmm")]
            extern "system" {
                fn timeEndPeriod(period_ms: u32) -> u32;
            }
            // SAFETY: pairs the timeBeginPeriod in `raise`.
            unsafe { timeEndPeriod(1) };
        }
    }
}

/// Upload for `run` and return what the policer saw. Warm-up (first second) is excluded.
pub(crate) fn policed_upload(choice: CongestionChoice, bottleneck: Bottleneck, run: Duration) -> PolicedRun {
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
        let server_addr = server.local_addr().expect("server addr");

        let down = PathImpairment {
            delay: ONE_WAY,
            loss: LossModel::None,
            max_datagram_bytes: PathImpairment::ETHERNET_UDP_PAYLOAD,
            ..PathImpairment::CLEAN
        };
        // OMNI_POLICER_LOSS=<fraction>: random loss on the upload line on top of the bottleneck
        // (radio, VPN), to see how each controller reacts to loss that is not congestion.
        let random_loss = std::env::var("OMNI_POLICER_LOSS").ok().and_then(|v| v.parse::<f64>().ok());
        let down_with_loss = PathImpairment {
            loss: random_loss.map_or(LossModel::None, LossModel::Random),
            ..down
        };
        let up = match bottleneck {
            Bottleneck::Policer => PathImpairment {
                rate_bytes_per_sec: RATE_BYTES_PER_SEC,
                policer_burst_bytes: POLICER_BURST,
                ..down_with_loss
            },
            Bottleneck::Queue => PathImpairment {
                rate_bytes_per_sec: RATE_BYTES_PER_SEC,
                queue_limit_bytes: PathImpairment::queue_of(RATE_BYTES_PER_SEC, Duration::from_millis(100)),
                ..down_with_loss
            },
            Bottleneck::Clean => down_with_loss,
        };
        let forwarder = ImpairedUdpForwarder::start(server_addr, up, down, 7).expect("forwarder");

        let mut client = endpoint(None);
        let mut client_config = omni_client_config_for(ALPN, TransportKind::Udp).expect("client config");
        client_config.transport_config(Arc::new(transport(choice)));
        client.set_default_client_config(client_config);

        let accept = tokio::spawn(async move {
            let connection = server.accept().await.expect("incoming").await.expect("server handshake");
            let mut recv = connection.accept_uni().await.expect("uni stream");
            let mut buf = vec![0u8; 256 * 1024];
            let mut total = 0u64;
            while let Some(n) = recv.read(&mut buf).await.expect("read") {
                total += n as u64;
            }
            (total, server)
        });

        let connection = client.connect(forwarder.addr(), "omni").expect("connect").await.expect("client handshake");
        let mut send = connection.open_uni().await.expect("open uni");
        let chunk = vec![0x5Au8; 64 * 1024];
        let warmup = Duration::from_secs(1);
        let started = Instant::now();
        let mut measured_from = None;
        let mut next_sample = started;
        let mut rtt_samples = Vec::new();
        while started.elapsed() < warmup + run {
            if std::env::var_os("OMNI_POLICER_TRACE").is_some() && Instant::now() >= next_sample {
                next_sample += Duration::from_millis(500);
                let state = connection.congestion_state();
                let stats = connection.stats();
                println!(
                    "  t={:.1}s cwnd={} pacing_rate={:?} srtt={:?} lost={} sent={}",
                    started.elapsed().as_secs_f64(),
                    state.window(),
                    state.pacing_rate().map(|r| r * 8 / 1_000_000),
                    stats.path.rtt,
                    stats.path.lost_packets,
                    stats.path.sent_packets,
                );
            }
            send.write_all(&chunk).await.expect("write");
            if measured_from.is_some() {
                rtt_samples.push(connection.rtt().as_secs_f64() * 1000.0);
            }
            if measured_from.is_none() && started.elapsed() >= warmup {
                measured_from = Some((Instant::now(), forwarder.up_counters()));
            }
        }
        let (t0, before) = measured_from.expect("ran past warm-up");
        let after = forwarder.up_counters();
        let seconds = t0.elapsed().as_secs_f64();
        let delivered = after.delivered_bytes - before.delivered_bytes;
        let run = PolicedRun {
            srtt_ms: rtt_samples.iter().sum::<f64>() / rtt_samples.len().max(1) as f64,
            sent_wire_bytes: after.received_bytes - before.received_bytes,
            delivered_wire_bytes: delivered,
            policer_drops: after.dropped_by_policer - before.dropped_by_policer,
            goodput_mbit: delivered as f64 * 8.0 / seconds / 1e6,
            seconds,
            black_holes: connection.stats().path.black_holes_detected,
            mtu: connection.stats().path.current_mtu,
        };
        send.finish().expect("finish");
        let _ = send.stopped().await;
        connection.close(0u32.into(), b"done");
        let _ = accept.await;
        client.wait_idle().await;
        drop(forwarder);
        run
    })
}

fn report(label: &str, run: &PolicedRun) {
    println!(
        "policed-upload {label}: sent {:.1} Mbit/s, delivered {:.1} Mbit/s, sent/delivered {:.2}, policer drops {}, mean srtt {:.0} ms over {:.1} s, black holes {}, mtu {}",
        run.sent_wire_bytes as f64 * 8.0 / run.seconds / 1e6,
        run.goodput_mbit,
        run.overhead(),
        run.policer_drops,
        run.srtt_ms,
        run.seconds,
        run.black_holes,
        run.mtu,
    );
}

/// Policer drops are congestion, not a path that lost its large packets: the sender keeps its MTU.
/// A guard for the MTU flapping seen live (one black hole every ~65 s, MTU 1200 <-> 1442, on the
/// relayed path): policing does not cause it. Cubic is left out: under the
/// queue budget it does not reach the policer in a short run.
#[test]
fn a_policed_path_is_not_read_as_an_mtu_black_hole() {
    let run = policed_upload(CongestionChoice::Bbr, Bottleneck::Policer, Duration::from_secs(3));
    report("Policer/Bbr", &run);
    assert!(run.policer_drops > 0, "the policer dropped packets: the run tested something");
    assert_eq!(run.black_holes, 0, "policer drops read as an MTU black hole");
    assert!(run.mtu > 1200, "the MTU stayed above the floor");
}

/// Sent vs delivered, goodput and RTT under load for each bottleneck and controller.
/// Measurement, not a pass/fail gate.
#[test]
#[ignore = "measurement stand, ~1 min: cargo test --release -p omni-net-primitives policed_upload_measure -- --ignored --nocapture"]
fn policed_upload_measure() {
    for bottleneck in [Bottleneck::Policer, Bottleneck::Queue, Bottleneck::Clean] {
        for choice in [CongestionChoice::Bbr, CongestionChoice::Cubic] {
            let run = policed_upload(choice, bottleneck, Duration::from_secs(8));
            report(&format!("{bottleneck:?}/{choice:?}"), &run);
        }
    }
}
