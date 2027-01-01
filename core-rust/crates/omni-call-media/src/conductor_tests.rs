//! The 1:1 conductor against a recording module and a scripted core.

use crate::conductor::share_sound::ShareSound;
use crate::conductor::{
    CallSetup, CallSound, Conductor, DegradeKey, StartOptions, Timings, VideoSourceKind, VideoWant,
};
use crate::conductor_fakes::{
    negotiated, stream, waiting, FakeEngine, FakeLink, Kind, Log, ManualClock,
};
use crate::device_selection::VideoDevice;
use crate::engine::{Bgra, BgraMut, Nv12, Nv12Mut, I420};
use crate::lease::{select_scaled_size, FramePacer, LeaseError, PushOutcome};
use crate::native::AbrTarget;
use crate::passport::PlatformFacts;
use crate::probe::NativeProbe;
use omni_types::{RealtimeMediaNegotiationSnapshot, RealtimeVideoCodec};
use std::sync::Arc;
use std::time::{Duration, Instant};

const H264: RealtimeVideoCodec = RealtimeVideoCodec::H264;
const H265: RealtimeVideoCodec = RealtimeVideoCodec::H265;

struct Call {
    log: Arc<Log>,
    engine: Arc<FakeEngine>,
    link: Arc<FakeLink>,
    clock: Arc<ManualClock>,
    conductor: Conductor,
}

fn timings() -> Timings {
    // A session still busy at a retire is waited for only briefly in tests.
    Timings {
        retire_gate_ms: 300,
        ..Timings::default()
    }
}

fn start_with(negotiation: RealtimeMediaNegotiationSnapshot, facts: PlatformFacts) -> Call {
    let log = Arc::new(Log::default());
    let engine = FakeEngine::new(log.clone());
    let link = FakeLink::new(log.clone(), negotiation);
    let clock = ManualClock::new();
    let setup = CallSetup {
        dialog_key: "dialog".to_string(),
        facts,
        ..CallSetup::default()
    };
    let conductor = Conductor::start(
        engine.clone(),
        link.clone(),
        clock.clone(),
        setup,
        StartOptions::manual(timings()),
    )
    .expect("the call's media starts");
    Call {
        log,
        engine,
        link,
        clock,
        conductor,
    }
}

fn start_custom(
    negotiation: RealtimeMediaNegotiationSnapshot,
    setup: CallSetup,
    timings: Timings,
) -> Call {
    let log = Arc::new(Log::default());
    let engine = FakeEngine::new(log.clone());
    let link = FakeLink::new(log.clone(), negotiation);
    let clock = ManualClock::new();
    let conductor = Conductor::start(
        engine.clone(),
        link.clone(),
        clock.clone(),
        setup,
        StartOptions::manual(timings),
    )
    .expect("the call's media starts");
    Call {
        log,
        engine,
        link,
        clock,
        conductor,
    }
}

fn start(negotiation: RealtimeMediaNegotiationSnapshot) -> Call {
    start_with(negotiation, PlatformFacts::default())
}

fn video_call() -> RealtimeMediaNegotiationSnapshot {
    negotiated(Some((
        Some(stream(H264, 1280, 720, 1_500_000)),
        Some(stream(H264, 1280, 720, 1_500_000)),
    )))
}

impl Call {
    /// One pass of what is due now, then wait for the work it handed off.
    fn tick(&self) {
        self.conductor.drive();
        self.conductor.settle();
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
        self.tick();
    }

    /// The router saw the peer's first video: build the receiver.
    fn receive_video(&self) -> usize {
        self.engine.want_receiver();
        self.advance(10);
        *self
            .engine
            .live(Kind::Receiver)
            .last()
            .expect("a receiver was built")
    }

    /// The camera asked for and started by the shell.
    fn camera_on(&self) -> u64 {
        self.conductor.want_video(VideoWant::Camera);
        self.conductor.settle();
        let source = self
            .conductor
            .snapshot()
            .wanted_video_source
            .expect("a camera is wanted");
        assert_eq!(source.kind, VideoSourceKind::Camera);
        self.conductor
            .video_source_started(source.generation, Some(30));
        source.generation
    }

    fn assert_clean(&self) {
        assert_eq!(
            self.engine.violations(),
            Vec::<String>::new(),
            "log: {:#?}",
            self.log.entries()
        );
    }
}

/// A machine that sends and decodes H.264 and HEVC in hardware.
fn hevc_machine() -> PlatformFacts {
    let codecs = vec!["h264".to_string(), "h265".to_string()];
    PlatformFacts {
        probe: NativeProbe {
            native_session: true,
            session_codec: "h264".to_string(),
            session_codecs: codecs.clone(),
            hardware_encode: codecs.clone(),
            hardware_decode: codecs,
            software: Vec::new(),
            video_devices: vec![VideoDevice {
                description: "Card".to_string(),
                vendor_id: 0x10de,
                integrated: false,
                can_encode_h264: true,
                can_decode_h264: true,
            }],
            hardware_encoder_vendors: Default::default(),
        },
        ..PlatformFacts::default()
    }
}

/// Auto picks its card by H.264 (the integrated one, for energy); HEVC goes to the encoder the probe
/// put first, whichever card that is. A card picked by name encodes itself.
#[test]
fn a_picked_card_encodes_hevc_itself_and_auto_leaves_it_to_the_first_proven() {
    let card = |description: &str, vendor_id, integrated| VideoDevice {
        description: description.to_string(),
        vendor_id,
        integrated,
        can_encode_h264: true,
        can_decode_h264: true,
    };
    let sender = |codec, picked: Option<&str>| {
        let mut facts = hevc_machine();
        facts.probe.video_devices = vec![card("Big", 0x10de, false), card("Small", 0x8086, true)];
        facts.probe.hardware_encoder_vendors = [("h265".to_string(), vec![0x10de, 0x8086])].into();
        let mut setup = CallSetup {
            dialog_key: "dialog".to_string(),
            facts,
            ..CallSetup::default()
        };
        setup.preferences.encode_device_key = picked.map(str::to_string);
        let call = start_custom(
            negotiated(Some((Some(stream(codec, 1280, 720, 1_500_000)), None))),
            setup,
            timings(),
        );
        call.tick();
        let at = call.log.find(0, "create sender").expect("a video sender");
        let entry = call.log.entries()[at].clone();
        entry.rsplit("encode_vendor=").next().unwrap().to_string()
    };
    assert_eq!(sender(H265, Some("Small")), 0x8086.to_string());
    assert_eq!(sender(H265, None), "0");
    assert_eq!(sender(H264, None), 0x8086.to_string());
}

fn hevc_encode(caps: &omni_types::RealtimeMediaCapabilitiesV1) -> (bool, bool) {
    let line = caps.codecs.iter().find(|line| line.codec == H265);
    (
        line.is_some_and(|line| line.encode.is_some()),
        line.is_some_and(|line| line.decode.is_some()),
    )
}

#[test]
fn sender_start_opens_the_microphone_before_the_speaker_and_the_video_sender() {
    let call = start(video_call());
    call.tick();
    let capture = call.log.find(0, "create capture").expect("a microphone");
    let playback = call.log.find(0, "create playback").expect("a speaker");
    let sender = call.log.find(0, "create sender").expect("a video sender");
    assert!(
        capture < playback && playback < sender,
        "{:#?}",
        call.log.entries()
    );
    // Wired to the router microphone first, then the sender.
    let wired_capture = call.log.find(sender, "router_set_audio_capture #").unwrap();
    let wired_sender = call.log.find(sender, "router_set_sender #").unwrap();
    assert!(wired_capture < wired_sender);
    // Audio-first: nothing asks the shell for a camera.
    let snapshot = call.conductor.snapshot();
    assert_eq!(snapshot.wanted_video_source, None);
    assert_eq!(snapshot.sender_epoch, 1);
    call.assert_clean();
}

#[test]
fn audio_only_selection_builds_no_video_sender_and_no_receiver_on_request() {
    let call = start(negotiated(None));
    call.tick();
    assert_eq!(call.engine.live(Kind::Capture).len(), 1);
    assert_eq!(call.engine.live(Kind::Playback).len(), 1);
    assert!(call.log.find(0, "create sender").is_none());
    call.engine.want_receiver();
    call.advance(10);
    assert!(call.log.find(0, "create receiver").is_none());
    call.assert_clean();
}

#[test]
fn receiver_is_built_only_when_the_router_asks_for_one() {
    let call = start(video_call());
    call.tick();
    assert!(
        call.log.find(0, "create receiver").is_none(),
        "no decoder before video arrives"
    );
    let receiver = call.receive_video();
    assert!(call
        .log
        .find(0, &format!("router_set_receiver #{receiver}"))
        .is_some());
    assert_eq!(call.conductor.snapshot().receiver_epoch, 1);
    call.assert_clean();
}

#[test]
fn format_change_drops_the_receiver_and_the_next_router_request_builds_a_new_one() {
    let call = start(video_call());
    call.tick();
    let first = call.receive_video();
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 1_500_000)),
        Some(stream(H264, 1920, 1080, 1_500_000)),
    ))));
    let mark = call.log.len();
    call.advance(1_000);
    assert!(call.log.find(mark, "router_set_receiver none").is_some());
    assert!(!call.engine.is_live(first), "the old decoder is let go");
    assert_eq!(
        call.log.count(mark, "create receiver"),
        0,
        "built only on the next request"
    );
    let second = call.receive_video();
    assert_ne!(first, second);
    let created = call.log.find(mark, "create receiver").unwrap();
    assert!(call.log.entries()[created].contains("1920x1080"));
    call.assert_clean();
}

#[test]
fn bitrate_only_change_keeps_the_receiver_and_changes_the_send_ceiling_in_place() {
    let call = start(video_call());
    call.tick();
    let receiver = call.receive_video();
    let sender = call.engine.live(Kind::Sender)[0];
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 3_000_000)),
        Some(stream(H264, 1280, 720, 1_500_000)),
    ))));
    let mark = call.log.len();
    call.advance(1_000);
    assert!(
        call.log
            .find(mark, &format!("set_max_bitrate #{sender} 3000000"))
            .is_some(),
        "{:#?}",
        call.log.since(mark)
    );
    assert_eq!(call.log.count(mark, "create "), 0, "nothing rebuilt");
    assert_eq!(call.log.count(mark, "destroy "), 0);
    assert!(call.engine.is_live(receiver) && call.engine.is_live(sender));
    // The next pass sees the selection live and leaves it.
    let mark = call.log.len();
    call.advance(1_000);
    assert_eq!(call.log.count(mark, "set_max_bitrate"), 0);
    call.assert_clean();
}

fn outage(down_for_ms: i64) -> (Call, usize) {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    call.link.set_path(Some(true));
    call.advance(50);
    let mark = call.log.len();
    call.link.set_path(Some(false));
    call.advance(50);
    assert!(call.log.find(mark, "hub_set_network_up false").is_some());
    assert!(call.conductor.snapshot().path_down);
    call.clock.advance(down_for_ms);
    call.link.set_path(Some(true));
    call.advance(50);
    assert!(call.log.find(mark, "hub_set_network_up true").is_some());
    assert!(!call.conductor.snapshot().path_down);
    (call, mark)
}

/// A path that drops out for a moment again and again does not make the words on the screen flicker;
/// one that stays down is told of, and so is its return.
#[test]
fn the_person_is_told_of_a_lost_path_only_when_it_holds() {
    let call = start(video_call());
    call.tick();
    call.link.set_path(Some(true));
    call.advance(50);
    for _ in 0..5 {
        for up in [false, true] {
            call.link.set_path(Some(up));
            call.advance(300);
            assert_eq!(call.conductor.snapshot().path_down, !up);
            assert!(!call.conductor.snapshot().path_lost);
        }
    }
    call.link.set_path(Some(false));
    call.advance(50);
    call.advance(1_000);
    assert!(call.conductor.snapshot().path_lost);
    call.link.set_path(Some(true));
    call.advance(50);
    assert!(call.conductor.snapshot().path_lost, "back for a moment is not back yet");
    call.advance(1_000);
    assert!(!call.conductor.snapshot().path_lost);
    call.assert_clean();
}

#[test]
fn path_down_sets_the_hub_down_and_a_long_outage_with_video_on_gets_a_keyframe() {
    let (call, mark) = outage(1_000);
    assert_eq!(
        call.log.count(mark, "keyframe"),
        1,
        "{:#?}",
        call.log.since(mark)
    );
    call.assert_clean();
}

#[test]
fn path_back_after_a_short_outage_gets_no_keyframe() {
    let (call, mark) = outage(500);
    assert_eq!(
        call.log.count(mark, "keyframe"),
        0,
        "{:#?}",
        call.log.since(mark)
    );
    call.assert_clean();
}

#[test]
fn path_back_after_a_long_outage_without_video_gets_no_keyframe() {
    let call = start(video_call());
    call.tick();
    call.link.set_path(Some(false));
    call.advance(50);
    let mark = call.log.len();
    call.clock.advance(5_000);
    call.link.set_path(Some(true));
    call.advance(50);
    assert!(call.log.find(mark, "hub_set_network_up true").is_some());
    assert_eq!(call.log.count(mark, "keyframe"), 0);
}

#[test]
fn codec_failure_reannounces_the_passport_without_that_codec() {
    let call = start_with(
        negotiated(Some((
            Some(stream(H265, 1280, 720, 1_500_000)),
            Some(stream(H264, 1280, 720, 1_500_000)),
        ))),
        hevc_machine(),
    );
    call.tick();
    let first = call.link.published();
    assert_eq!(
        hevc_encode(first.last().unwrap()),
        (true, true),
        "HEVC offered both ways at first"
    );
    // The hardware encoder asked to be replaced: HEVC has no software one to hand over to.
    call.engine
        .set_sender_diagnostics(r#"{"mft_encode_fallback_requests":1}"#);
    let mark = call.log.len();
    call.advance(1_000);
    let published = call.link.published();
    assert!(published.len() > first.len(), "announced again");
    assert_eq!(
        hevc_encode(published.last().unwrap()),
        (false, true),
        "HEVC no longer sent, still decoded"
    );
    // Both directions rebuilt for the answer.
    assert_eq!(call.log.count(mark, "create sender"), 1);
    call.assert_clean();
}

#[test]
fn a_broken_h264_encoder_is_made_anew_on_the_same_codec() {
    let call = start_with(video_call(), hevc_machine());
    call.tick();
    let published = call.link.published().len();
    call.engine
        .set_sender_diagnostics(r#"{"mft_encode_fallback_requests":1}"#);
    let mark = call.log.len();
    call.advance(1_000);
    assert_eq!(call.log.count(mark, "create sender"), 1);
    assert_eq!(call.link.published().len(), published, "the passport stays");

    // The new one breaks too, and the pair has HEVC to go to.
    let mut both = video_call();
    let caps = call.link.published().last().cloned();
    both.local_capabilities = caps.clone();
    both.remote_capabilities = caps;
    call.link.set_negotiation(both);
    call.advance(1_000);
    let last = call
        .link
        .published()
        .last()
        .cloned()
        .expect("announced again");
    let h264 = last
        .codecs
        .iter()
        .find(|line| line.codec == H264)
        .expect("still decoded");
    assert!(h264.encode.is_none() && h264.decode.is_some());
    assert_eq!(hevc_encode(&last), (true, true));
    call.assert_clean();
}

#[test]
fn the_receiver_lease_reads_the_size_of_the_last_frame_drawn() {
    let call = start(video_call());
    call.tick();
    call.receive_video();
    let lease = call.conductor.receiver_lease().expect("a receiver to draw");
    assert_eq!(lease.presented_size(), None, "nothing drawn yet");
    call.engine
        .set_receiver_diagnostics(r#"{"presented_width":1280,"presented_height":720}"#);
    assert_eq!(lease.presented_size(), Some((1280, 720)));
    call.engine
        .set_receiver_diagnostics(r#"{"presented_width":0,"presented_height":720}"#);
    assert_eq!(lease.presented_size(), None, "a zero side is no picture");
    drop(lease);
    call.assert_clean();
}

#[test]
fn a_hardware_fault_stays_in_the_snapshot_after_its_session_is_gone() {
    let call = start(video_call());
    call.tick();
    assert!(!call.conductor.snapshot().hardware_fault);
    call.engine
        .set_sender_diagnostics(r#"{"mft_encode_errors":1}"#);
    call.advance(1_000);
    assert!(call.conductor.snapshot().hardware_fault);
    call.engine.set_sender_diagnostics("{}");
    call.advance(1_000);
    assert!(call.conductor.snapshot().hardware_fault);
    call.assert_clean();
}

#[test]
fn the_receivers_counts_are_traced_once_a_second() {
    let call = start(video_call());
    call.tick();
    call.receive_video();
    call.engine
        .set_receiver_diagnostics(r#"{"call_frames_decoded":7,"call_decoder":"x"}"#);
    call.advance(1_000);
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/call-receive") && line.contains("frames_decoded=7")));
    call.assert_clean();
}

#[test]
fn a_receiver_a_draw_is_stuck_in_is_given_up_never_destroyed() {
    let call = start_with(
        negotiated(Some((
            Some(stream(H264, 1280, 720, 1_500_000)),
            Some(stream(H265, 1280, 720, 1_500_000)),
        ))),
        hevc_machine(),
    );
    call.tick();
    let receiver = call.receive_video();
    let lease = call.conductor.receiver_lease().expect("a receiver to draw");
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let shell = std::thread::spawn(move || {
        // The shell's draw call, stuck in the graphics driver.
        let _ = lease.with_raw(|_| {
            inside_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        lease
    });
    inside_rx.recv().unwrap();
    let mark = call.log.len();
    let published = call.link.published().len();
    call.advance(3_000);
    assert!(call.log.find(mark, "router_set_receiver none").is_some());
    assert_eq!(
        call.link.published().len(),
        published,
        "a draw says nothing about the codec"
    );
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/receiver-stuck")));
    // The next inbound video builds a fresh one.
    let fresh = call.receive_video();
    assert_ne!(fresh, receiver);
    release_tx.send(()).unwrap();
    let lease = shell.join().unwrap();
    assert!(!lease.is_current());
    drop(lease);
    call.conductor.stop("test");
    assert!(
        call.engine.is_live(receiver),
        "a session a thread was stuck in is never destroyed"
    );
    call.assert_clean();
}

#[test]
fn a_decoder_that_hung_in_the_module_costs_its_codec_and_keeps_the_receiver() {
    let call = start_with(
        negotiated(Some((
            Some(stream(H264, 1280, 720, 1_500_000)),
            Some(stream(H265, 1280, 720, 1_500_000)),
        ))),
        hevc_machine(),
    );
    call.tick();
    let receiver = call.receive_video();
    call.engine
        .set_receiver_diagnostics(r#"{"call_frames_decoded":9,"call_hw_decoder_hangs":1}"#);
    call.advance(1_000);
    assert_eq!(
        hevc_encode(call.link.published().last().unwrap()),
        (true, false),
        "HEVC no longer decoded here"
    );
    assert!(
        call.engine.is_live(receiver),
        "the module went on by itself"
    );
    call.advance(3_000);
    let hung = |line: &&String| line.starts_with("media/decoder-hung");
    assert_eq!(
        call.link.traces().iter().filter(hung).count(),
        1,
        "said once"
    );
    call.assert_clean();
}

#[test]
fn camera_failure_leaves_an_audio_only_snapshot_with_the_degrade_key() {
    let call = start(video_call());
    call.tick();
    call.conductor.want_video(VideoWant::Camera);
    call.conductor.settle();
    let source = call
        .conductor
        .snapshot()
        .wanted_video_source
        .expect("the camera is wanted");
    call.conductor
        .video_source_failed(source.generation, "busy");
    let snapshot = call.conductor.snapshot();
    assert_eq!(snapshot.degrade, Some(DegradeKey::CameraUnavailable));
    assert_eq!(snapshot.wanted_video_source, None);
    assert!(!snapshot.local_video_active && !snapshot.camera_requested);
    assert_eq!(
        call.engine.live(Kind::Capture).len(),
        1,
        "the call keeps its microphone"
    );
    // A stale answer for an older source changes nothing.
    call.conductor
        .video_source_started(source.generation, Some(30));
    assert!(!call.conductor.snapshot().local_video_active);
    call.assert_clean();
}

#[test]
fn screen_share_wants_the_screen_and_stopping_it_returns_to_the_camera() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    let source = crate::passport::Resolution::new(1920, 1080);
    call.conductor.want_video(VideoWant::Screen {
        source,
        requested: None,
    });
    call.conductor.settle();
    let wanted = call.conductor.snapshot().wanted_video_source.unwrap();
    assert_eq!(
        (wanted.kind, wanted.width, wanted.height),
        (VideoSourceKind::Screen, 1920, 1080)
    );
    assert_eq!(
        call.link.published().last().unwrap().content,
        omni_types::VideoContent::Screen
    );
    call.conductor.want_video(VideoWant::StopScreenShare);
    call.conductor.settle();
    assert_eq!(
        call.conductor.snapshot().wanted_video_source.unwrap().kind,
        VideoSourceKind::Camera
    );
    call.assert_clean();
}

#[test]
fn router_refusing_the_sender_rolls_back_and_destroys_what_was_built() {
    let call = start(video_call());
    call.engine.refuse_sender(true);
    call.tick();
    assert!(call
        .log
        .find(0, "router_set_sender #")
        .is_some_and(|i| call.log.entries()[i].ends_with("refused")));
    // The capture set a moment before is taken back off the router, and both new objects go.
    let refused = call.log.find(0, "router_set_sender #").unwrap();
    assert!(call
        .log
        .find(refused, "router_set_audio_capture none")
        .is_some());
    assert!(call.engine.live(Kind::Sender).is_empty());
    assert!(call.engine.live(Kind::Capture).is_empty());
    assert!(call
        .conductor
        .snapshot()
        .diagnostics
        .contains("router refused the sender"));
    call.assert_clean();
}

#[test]
fn muting_reaches_the_microphone_and_the_snapshot() {
    let call = start(negotiated(None));
    call.tick();
    let capture = call.engine.live(Kind::Capture)[0];
    call.conductor.set_muted(true);
    assert!(call
        .log
        .find(0, &format!("capture_set_muted #{capture} true"))
        .is_some());
    assert!(call.conductor.snapshot().muted);
}

#[test]
fn stop_tears_down_in_order_and_never_uses_a_destroyed_handle() {
    let call = start(video_call());
    call.tick();
    let receiver = call.receive_video();
    let sender = call.engine.live(Kind::Sender)[0];
    let mark = call.log.len();
    call.conductor.stop("local");
    let order = [
        "wire_inbound off".to_string(),
        "destroy router".to_string(),
        // Before whatever may wait for the graphics driver: the microphone is not left open.
        "destroy capture".to_string(),
        "destroy hub".to_string(),
        format!("destroy sender #{sender}"),
        format!("destroy receiver #{receiver}"),
        "destroy playback".to_string(),
        "clear_negotiation".to_string(),
    ];
    let mut at = mark;
    for step in &order {
        at = call
            .log
            .find(at, step)
            .unwrap_or_else(|| panic!("`{step}` in order: {:#?}", call.log.since(mark)));
    }
    for kind in [
        Kind::Router,
        Kind::Sender,
        Kind::Receiver,
        Kind::Capture,
        Kind::Playback,
    ] {
        assert!(call.engine.live(kind).is_empty(), "{kind:?} left alive");
    }
    assert!(!call.conductor.snapshot().running);
    call.assert_clean();
}

#[test]
fn stop_is_idempotent_from_several_threads_with_the_loops_running() {
    let log = Arc::new(Log::default());
    let engine = FakeEngine::new(log.clone());
    let link = FakeLink::new(log.clone(), video_call());
    let conductor = Arc::new(
        Conductor::start(
            engine.clone(),
            link,
            ManualClock::new(),
            CallSetup::default(),
            StartOptions {
                timings: timings(),
                ..StartOptions::default()
            },
        )
        .unwrap(),
    );
    log.wait_for("create sender");
    let stoppers: Vec<_> = (0..4)
        .map(|_| {
            let conductor = conductor.clone();
            std::thread::spawn(move || conductor.stop("race"))
        })
        .collect();
    for stopper in stoppers {
        stopper.join().unwrap();
    }
    // Every caller returned after the teardown, not before it.
    assert!(conductor.is_stopped());
    conductor.stop("again");
    assert_eq!(log.count(0, "destroy router"), 1);
    assert_eq!(log.count(0, "wire_inbound off"), 1);
    assert_eq!(log.count(0, "clear_negotiation"), 1);
    assert!(engine.live(Kind::Sender).is_empty() && engine.live(Kind::Capture).is_empty());
    assert_eq!(engine.violations(), Vec::<String>::new());
}

#[test]
fn stop_while_a_receiver_build_is_in_flight_destroys_the_built_receiver() {
    let call = start(video_call());
    call.tick();
    call.engine.block_receivers();
    call.engine.want_receiver();
    call.clock.advance(10);
    call.conductor.drive();
    while call.engine.receivers_waiting() == 0 {
        std::thread::yield_now();
    }
    let conductor = Arc::new(call.conductor);
    let stopper = {
        let conductor = conductor.clone();
        std::thread::spawn(move || conductor.stop("local"))
    };
    // The stop is past the router and waits on the hub the build is creating on.
    call.log.wait_for("destroy router");
    assert!(!conductor.is_stopped());
    call.engine.release_receivers();
    stopper.join().unwrap();
    let receiver = call
        .log
        .find(0, "create receiver")
        .expect("the build finished");
    assert!(
        call.log.find(receiver, "router_set_receiver #").is_none(),
        "never installed"
    );
    assert!(
        call.engine.live(Kind::Receiver).is_empty(),
        "destroyed by the build"
    );
    assert_eq!(call.engine.violations(), Vec::<String>::new());
}

#[test]
fn held_sender_lease_keeps_the_session_alive_until_released() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    let sender = call.engine.live(Kind::Sender)[0];
    let lease = call
        .conductor
        .sender_lease()
        .expect("a sender to push into");
    let (stopped_tx, stopped_rx) = std::sync::mpsc::channel::<()>();
    let shell = std::thread::spawn(move || {
        stopped_rx.recv().unwrap();
        let y = vec![0u8; 4 * 4];
        let uv = vec![0u8; 4 * 2];
        let frame = Nv12 {
            y: &y,
            y_stride: 4,
            uv: &uv,
            uv_stride: 4,
            width: 4,
            height: 4,
        };
        assert!(!lease.is_current());
        assert_eq!(lease.push_nv12(frame), Err(LeaseError::Retired));
        lease
    });
    call.conductor.stop("local");
    assert!(call.engine.is_live(sender), "the shell still holds it");
    stopped_tx.send(()).unwrap();
    let lease = shell.join().unwrap();
    assert!(call.engine.is_live(sender));
    drop(lease);
    // Gone with the last lease (on a reaper: see the next test).
    call.log.wait_for(&format!("destroy sender #{sender}"));
    call.assert_clean();
}

#[test]
fn sender_lease_scales_frames_to_the_abr_target_and_paces_to_its_rate() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    call.engine.set_abr(AbrTarget {
        changed: 1,
        target_bitrate_bps: 400_000,
        target_fps: 15,
        target_width: 640,
        target_height: 360,
        state: 4,
    });
    call.advance(50);
    let snapshot = call.conductor.snapshot();
    assert_eq!(
        (
            snapshot.send_target.width,
            snapshot.send_target.height,
            snapshot.send_target.fps
        ),
        (640, 360, 15)
    );
    let lease = call.conductor.sender_lease().unwrap();
    let y = vec![0u8; 1280 * 720];
    let uv = vec![0u8; 1280 * 360];
    let frame = Nv12 {
        y: &y,
        y_stride: 1280,
        uv: &uv,
        uv_stride: 1280,
        width: 1280,
        height: 720,
    };
    let outcomes: Vec<_> = (0..4).map(|_| lease.push_nv12(frame).unwrap()).collect();
    // 15 of a 30 fps camera: every second frame.
    assert_eq!(
        outcomes,
        vec![
            PushOutcome::Skipped,
            PushOutcome::Sent {
                width: 640,
                height: 360
            },
            PushOutcome::Skipped,
            PushOutcome::Sent {
                width: 640,
                height: 360
            },
        ]
    );
    assert_eq!(call.log.count(0, "scale_nv12 1280x720->640x360"), 2);
    assert_eq!(call.log.count(0, "push_nv12"), 2);
    call.assert_clean();
}

#[test]
fn capability_publish_backs_off_until_negotiated_and_the_start_gives_up_after_its_wait() {
    let call = start(waiting());
    call.tick();
    // The start's announcement and the publish loop's first.
    assert_eq!(call.link.published().len(), 2);
    for _ in 0..60 {
        call.advance(100);
    }
    // +2 s, then +4 s later: two more.
    assert_eq!(call.link.published().len(), 4);
    assert!(call.conductor.snapshot().diagnostics.contains("timed out"));
    // The peer arrives: the monitor brings the sender up and the publishing stops.
    call.link.set_negotiation(video_call());
    call.advance(1_000);
    assert_eq!(call.engine.live(Kind::Sender).len(), 1);
    call.advance(10_000);
    let published = call.link.published().len();
    call.advance(60_000);
    assert_eq!(call.link.published().len(), published);
    call.assert_clean();
}

#[test]
fn preference_change_republishes_and_a_profile_the_camera_cannot_serve_is_refused() {
    let call = start(video_call());
    call.tick();
    let published = call.link.published().len();
    let mut preferences = crate::passport::CallPreferences {
        bitrate: omni_types::RealtimeVideoBitrateLevel::Max,
        ..crate::passport::CallPreferences::default()
    };
    call.conductor
        .update_preferences(preferences.clone())
        .unwrap();
    call.conductor.settle();
    assert_eq!(call.link.published().len(), published + 1);
    call.conductor.update_platform_facts(PlatformFacts {
        camera_formats: vec![crate::passport::CaptureFormat {
            width: 640,
            height: 480,
            fps: 30,
            pixel_format: omni_types::RealtimeVideoPixelFormat::Nv12,
        }],
        ..PlatformFacts::default()
    });
    preferences.resolution = crate::passport::Resolution::new(1920, 1080);
    assert_eq!(
        call.conductor.update_preferences(preferences),
        Err(crate::conductor::PreferenceError::CameraCannotServe)
    );
    call.assert_clean();
}

#[test]
fn wait_change_returns_when_the_snapshot_moves() {
    let call = start(negotiated(None));
    let seen = call.conductor.snapshot().change;
    call.conductor.set_muted(true);
    assert!(call.conductor.wait_change(seen, Duration::from_secs(5)) > seen);
}

#[test]
fn scaled_size_keeps_the_aspect_and_even_sides() {
    assert_eq!(select_scaled_size(1280, 720, 640, 360), Some((640, 360)));
    assert_eq!(
        select_scaled_size(1280, 720, 1280, 720),
        None,
        "already the target"
    );
    assert_eq!(select_scaled_size(1280, 720, 1920, 1080), None, "never up");
    // Another aspect: fitted inside the target in the source's proportions, sides even.
    assert_eq!(select_scaled_size(1280, 720, 640, 480), Some((640, 360)));
    assert_eq!(select_scaled_size(1920, 1080, 991, 557), Some((990, 556)));
    // A phone held upright, and a wide picture of an upright target.
    assert_eq!(select_scaled_size(720, 1280, 1280, 720), None);
    assert_eq!(select_scaled_size(720, 1280, 640, 360), Some((360, 640)));
    assert_eq!(select_scaled_size(1280, 720, 360, 640), Some((640, 360)));
}

#[test]
fn pacer_thins_a_declared_rate_by_count_and_an_event_source_by_its_average() {
    let mut camera = FramePacer::default();
    let taken = (0..30).filter(|_| camera.select(24, 30, 0)).count();
    assert_eq!(taken, 24, "24 of 30, not the 15 a deadline gives");

    // A 30 fps video on a 60 Hz monitor: changes 17 and 50 ms apart, 30 a second. All pass at
    // target 30 (the minimum gap kept about 20 of them).
    let mut screen = FramePacer::default();
    let mut at = 1_000;
    let mut taken = 0;
    for i in 0..60 {
        at += if i % 2 == 0 { 17 } else { 50 };
        taken += usize::from(screen.select(30, 0, at));
    }
    assert_eq!(taken, 60, "a jittery 30 fps passes whole");

    // A 60 fps screen at target 30: half pass, the average holds.
    let mut screen = FramePacer::default();
    let taken = (0..120)
        .filter(|i| screen.select(30, 0, 1_000 + i * 1000 / 60))
        .count();
    assert!(
        (60..=62).contains(&taken),
        "about 30 a second of 60, got {taken} of 120 in 2 s"
    );

    // After a quiet spell a burst gets the bucket (two frames), not more.
    let mut screen = FramePacer::default();
    assert!(screen.select(30, 0, 1_000));
    assert!(screen.select(30, 0, 2_000));
    assert!(screen.select(30, 0, 2_001));
    assert!(!screen.select(30, 0, 2_002));
}

fn traced(call: &Call, prefix: &str) -> Vec<String> {
    call.link
        .traces()
        .into_iter()
        .filter(|line| line.starts_with(prefix))
        .collect()
}

/// Wait (real time) until `done` holds.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn monitor_ends_its_pass_after_posting_a_reannounce() {
    let call = start_with(
        negotiated(Some((
            Some(stream(H265, 1280, 720, 1_500_000)),
            Some(stream(H264, 1280, 720, 1_500_000)),
        ))),
        hevc_machine(),
    );
    call.tick();
    // The selection moved AND the codec broke in the same pass: the pass must not also queue a
    // rebuild onto the selection it read (the broken codec) behind the reannounce.
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H265, 1280, 720, 3_000_000)),
        Some(stream(H264, 1280, 720, 1_500_000)),
    ))));
    call.engine
        .set_sender_diagnostics(r#"{"mft_encode_fallback_requests":1}"#);
    let posted = call.conductor.posted_jobs().len();
    call.advance(1_000);
    assert_eq!(
        call.conductor.posted_jobs().split_off(posted),
        vec!["Reannounce"]
    );
    call.assert_clean();
}

#[test]
fn muting_that_fails_closes_the_microphone_and_says_so() {
    let call = start(negotiated(None));
    call.tick();
    let capture = call.engine.live(Kind::Capture)[0];
    call.engine.fail("capture_set_muted");
    let mark = call.log.len();
    call.conductor.set_muted(true);
    let snapshot = call.conductor.snapshot();
    assert!(snapshot.muted);
    assert_eq!(snapshot.degrade, Some(DegradeKey::MicrophoneClosed));
    let unrouted = call
        .log
        .find(mark, "router_set_audio_capture none")
        .expect("taken off the router");
    assert!(call
        .log
        .find(unrouted, &format!("destroy capture #{capture}"))
        .is_some());
    assert!(call.engine.live(Kind::Capture).is_empty());
    call.assert_clean();
}

#[test]
fn microphone_that_cannot_be_muted_at_start_is_never_routed() {
    let call = start_custom(
        negotiated(None),
        CallSetup {
            dialog_key: "dialog".to_string(),
            start_muted: true,
            ..CallSetup::default()
        },
        timings(),
    );
    call.engine.fail("capture_set_muted");
    call.tick();
    assert!(call.log.find(0, "router_set_audio_capture #").is_none());
    assert!(call.engine.live(Kind::Capture).is_empty());
    let snapshot = call.conductor.snapshot();
    assert!(snapshot.muted);
    assert_eq!(snapshot.degrade, Some(DegradeKey::MicrophoneClosed));
    assert_eq!(traced(&call, "media/build-failed").len(), 1);
    call.assert_clean();
}

fn session_side(sound: CallSound) -> Call {
    let call = start_custom(
        video_call(),
        CallSetup {
            dialog_key: "dialog".to_string(),
            sound,
            camera_not_needed: true,
            microphone_id: Some("mic".to_string()),
            ..CallSetup::default()
        },
        timings(),
    );
    call.tick();
    call
}

#[test]
fn remote_control_session_sends_the_computers_sound_and_never_opens_the_microphone() {
    let owner = session_side(CallSound::SendsComputerSound);
    assert!(owner
        .log
        .find(
            0,
            r#"capture_config {"target_bitrate_bps":96000,"computer_sound":1}"#
        )
        .is_some());
    assert!(owner.log.find(0, r#""device_id":"mic""#).is_none());
    // A mute that fails closes it, and the unmute opens the computer's sound again, not a microphone.
    owner.engine.fail("capture_set_muted");
    owner.conductor.set_muted(true);
    owner.engine.heal("capture_set_muted");
    owner.conductor.set_muted(false);
    owner.tick();
    assert_eq!(owner.engine.live(Kind::Capture).len(), 1);
    assert!(owner.log.find(0, r#""device_id":"mic""#).is_none());
    owner.assert_clean();

    let controller = session_side(CallSound::PlaysComputerSound);
    assert!(controller.log.find(0, "capture_config").is_none());
    assert!(controller
        .log
        .find(0, r#"playback_config {"render":1,"stereo":1}"#)
        .is_some());
    controller.assert_clean();
}

#[test]
fn playback_volume_reaches_a_speaker_that_opens_later() {
    let call = start_custom(
        video_call(),
        CallSetup {
            dialog_key: "dialog".to_string(),
            sound: CallSound::PlaysComputerSound,
            ..CallSetup::default()
        },
        timings(),
    );
    call.conductor.set_playback_volume(0.25);
    call.tick();
    let speaker = call.engine.live(Kind::Playback)[0];
    let set = call
        .log
        .find(0, &format!("playback_set_volume #{speaker} 0.25"))
        .expect("the speaker takes the volume");
    let routed = call
        .log
        .find(0, "router_set_audio_playback #")
        .expect("the speaker is routed");
    assert!(set < routed, "no moment at full volume");
    call.conductor.set_playback_volume(7.0);
    assert!(call
        .log
        .find(0, &format!("playback_set_volume #{speaker} 1"))
        .is_some());
    call.assert_clean();
}

/// A call that shares its screen; the source is wanted and has not answered yet.
fn start_sharing(sound: bool) -> Call {
    let call = start(video_call());
    call.tick();
    call.conductor.set_share_sound(sound);
    call.conductor.want_video(VideoWant::Screen {
        source: crate::passport::Resolution {
            width: 1920,
            height: 1080,
        },
        requested: None,
    });
    call.tick();
    call
}

fn answer_source(call: &Call) {
    let generation = call
        .conductor
        .snapshot()
        .wanted_video_source
        .expect("a source is wanted")
        .generation;
    call.conductor.video_source_started(generation, None);
    call.tick();
}

#[test]
fn share_sound_runs_beside_the_microphone_while_the_screen_is_shown() {
    let call = start_sharing(true);
    assert_eq!(
        call.engine.live(Kind::Capture).len(),
        1,
        "the share has not started: only the microphone"
    );
    answer_source(&call);
    let captures = call.engine.live(Kind::Capture);
    assert_eq!(captures.len(), 2, "the microphone stays");
    assert!(call
        .log
        .find(
            0,
            r#"capture_config {"target_bitrate_bps":96000,"computer_sound":2}"#
        )
        .is_some());
    assert_eq!(call.conductor.snapshot().share_sound, ShareSound::On);
    // Muting is the microphone's alone.
    let share = captures[1];
    call.conductor.set_muted(true);
    assert!(call
        .log
        .find(0, &format!("capture_set_muted #{share}"))
        .is_none());
    // Off and on again in the middle of a share.
    call.conductor.set_share_sound(false);
    call.tick();
    assert_eq!(call.engine.live(Kind::Capture).len(), 1);
    assert_eq!(call.conductor.snapshot().share_sound, ShareSound::Off);
    call.conductor.set_share_sound(true);
    call.tick();
    assert_eq!(call.engine.live(Kind::Capture).len(), 2);
    call.conductor.want_video(VideoWant::StopScreenShare);
    call.tick();
    assert_eq!(
        call.engine.live(Kind::Capture).len(),
        1,
        "the end of the share ends its sound"
    );
    call.assert_clean();
}

#[test]
fn share_sound_goes_with_the_call_that_ends_in_the_middle_of_a_share() {
    let call = start_sharing(true);
    answer_source(&call);
    assert_eq!(call.engine.live(Kind::Capture).len(), 2);
    call.assert_clean();
}

#[test]
fn a_share_without_sound_opens_no_second_capture() {
    let call = start_sharing(false);
    answer_source(&call);
    assert_eq!(call.engine.live(Kind::Capture).len(), 1);
    assert_eq!(call.conductor.snapshot().share_sound, ShareSound::Off);
    call.assert_clean();
}

#[test]
fn share_sound_that_would_not_open_leaves_the_share_and_is_not_tried_every_second() {
    let call = start_sharing(true);
    call.engine.fail("capture_create");
    answer_source(&call);
    for _ in 0..5 {
        call.advance(1_000);
        call.tick();
    }
    assert_eq!(
        call.conductor.snapshot().share_sound,
        ShareSound::Unavailable
    );
    assert!(call.conductor.snapshot().local_video_active);
    assert_eq!(traced(&call, "media/share-sound").len(), 1);
    call.engine.heal("capture_create");
    call.assert_clean();
}

#[test]
fn a_peers_share_sound_is_reported_and_turned_down_alone() {
    let call = start(video_call());
    call.tick();
    let speaker = call.engine.live(Kind::Playback)[0];
    assert!(!call.conductor.snapshot().share_sound_arrives);
    call.engine
        .share_sound_arrives
        .store(true, std::sync::atomic::Ordering::SeqCst);
    call.advance(1_000);
    call.tick();
    assert!(call.conductor.snapshot().share_sound_arrives);
    call.conductor.set_share_volume(0.25);
    assert!(call
        .log
        .find(0, &format!("playback_set_share_volume #{speaker} 0.25"))
        .is_some());
    assert!(call.log.find(0, "playback_set_volume #").is_none());
    call.assert_clean();
}

#[test]
fn sender_whose_packet_sink_fails_is_not_committed() {
    let call = start(video_call());
    call.engine.fail("session_set_packet_sink");
    call.tick();
    assert!(call.log.find(0, "router_set_sender #").is_none());
    assert!(call.engine.live(Kind::Sender).is_empty());
    assert!(call.engine.live(Kind::Capture).is_empty());
    assert!(call
        .conductor
        .snapshot()
        .diagnostics
        .contains("sender packet sink failed"));
    assert_eq!(traced(&call, "media/build-failed").len(), 1);
    call.assert_clean();
}

#[test]
fn microphone_and_speaker_whose_packet_sinks_fail_are_dropped_and_the_call_goes_on() {
    let call = start(video_call());
    call.engine.fail("capture_set_packet_sink");
    call.engine.fail("playback_set_packet_sink");
    call.tick();
    assert!(call.engine.live(Kind::Capture).is_empty());
    assert!(call.engine.live(Kind::Playback).is_empty());
    assert!(call.log.find(0, "router_set_audio_capture #").is_none());
    assert!(call.log.find(0, "router_set_audio_playback #").is_none());
    assert_eq!(call.engine.live(Kind::Sender).len(), 1, "video still goes");
    let diagnostics = call.conductor.snapshot().diagnostics;
    assert!(diagnostics.contains("audio=unavailable: microphone packet sink failed"));
    assert!(diagnostics.contains("audio_recv=unavailable: speaker packet sink failed"));
    call.assert_clean();
}

#[test]
fn receiver_whose_packet_sink_fails_is_not_installed() {
    let call = start(video_call());
    call.tick();
    call.engine.fail("session_set_packet_sink");
    call.engine.want_receiver();
    call.advance(10);
    assert!(call.log.find(0, "create receiver").is_some());
    assert!(call.log.find(0, "router_set_receiver #").is_none());
    assert!(call.engine.live(Kind::Receiver).is_empty());
    assert!(call
        .conductor
        .snapshot()
        .diagnostics
        .contains("receiver packet sink failed"));
    call.assert_clean();
}

#[test]
fn receiver_the_router_will_not_let_go_is_abandoned_not_destroyed() {
    let call = start(video_call());
    call.tick();
    let receiver = call.receive_video();
    call.engine.fail("router_set_receiver");
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 1_500_000)),
        Some(stream(H264, 1920, 1080, 1_500_000)),
    ))));
    call.advance(1_000);
    assert!(
        call.engine.is_live(receiver),
        "the router may still deliver into it"
    );
    assert_eq!(traced(&call, "media/detach-refused").len(), 1);
    call.engine.heal("router_set_receiver");
    call.conductor.stop("test");
    assert!(call.engine.is_live(receiver), "given up for good");
    call.assert_clean();
}

#[test]
fn sender_the_router_will_not_let_go_is_abandoned_not_destroyed() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    let sender = call.engine.live(Kind::Sender)[0];
    call.engine.fail("router_set_sender");
    // Camera off: the sender is taken down for a rebuild.
    call.conductor.want_video(VideoWant::None);
    call.conductor.settle();
    assert!(call.engine.is_live(sender));
    assert!(!traced(&call, "media/detach-refused").is_empty());
    call.engine.heal("router_set_sender");
    call.conductor.stop("test");
    assert!(call.engine.is_live(sender), "given up for good");
    call.assert_clean();
}

#[test]
fn ceiling_change_the_sender_refuses_falls_back_to_a_rebuild() {
    let call = start(video_call());
    call.tick();
    let sender = call.engine.live(Kind::Sender)[0];
    call.engine.fail("session_set_max_bitrate");
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 3_000_000)),
        Some(stream(H264, 1280, 720, 1_500_000)),
    ))));
    let mark = call.log.len();
    call.advance(1_000);
    assert_eq!(call.log.count(mark, "create sender"), 1, "rebuilt");
    assert!(!call.engine.is_live(sender));
    call.assert_clean();
}

#[test]
fn hub_refusing_the_network_state_keeps_the_path_state_and_asks_again() {
    let call = start(video_call());
    call.tick();
    call.link.set_path(Some(true));
    call.advance(50);
    call.engine.fail("hub_set_network_up");
    call.link.set_path(Some(false));
    call.advance(50);
    assert!(
        !call.conductor.snapshot().path_down,
        "the Call was not told"
    );
    call.engine.heal("hub_set_network_up");
    let mark = call.log.len();
    call.advance(50);
    assert!(call.log.find(mark, "hub_set_network_up false").is_some());
    assert!(call.conductor.snapshot().path_down);
    call.assert_clean();
}

#[test]
fn keyframe_after_an_outage_is_traced_with_its_result() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    call.link.set_path(Some(false));
    call.advance(50);
    call.clock.advance(2_000);
    call.engine.fail("session_request_keyframe");
    call.link.set_path(Some(true));
    call.advance(50);
    let lines = traced(&call, "media/network up");
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("key_frame=failed("), "{lines:?}");
    call.assert_clean();
}

#[test]
fn no_module_call_runs_under_the_state_lock_through_a_whole_call() {
    // The fake records any module call made while the conductor's state lock is held.
    let call = start(video_call());
    call.tick();
    call.camera_on();
    call.receive_video();
    call.conductor.set_muted(true);
    call.conductor.set_muted(false);
    call.link.set_path(Some(false));
    call.advance(50);
    call.link.set_path(Some(true));
    call.advance(50);
    call.engine.set_abr(AbrTarget {
        changed: 1,
        target_bitrate_bps: 400_000,
        target_fps: 15,
        target_width: 640,
        target_height: 360,
        state: 4,
    });
    call.advance(50);
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 1_500_000)),
        Some(stream(H264, 1920, 1080, 1_500_000)),
    ))));
    call.advance(1_000);
    call.receive_video();
    call.conductor.want_video(VideoWant::None);
    call.conductor.settle();
    call.conductor.stop("test");
    call.assert_clean();
}

#[test]
fn path_change_never_waits_for_a_create_on_the_hub() {
    let call = start(video_call());
    call.tick();
    call.link.set_path(Some(true));
    call.advance(50);
    // A receiver build holds the hub inside its create.
    call.engine.block_receivers();
    call.engine.want_receiver();
    call.clock.advance(10);
    call.conductor.drive();
    wait_until("the build in its create", || {
        call.engine.receivers_waiting() == 1
    });
    call.link.set_path(Some(false));
    call.clock.advance(50);
    let conductor = Arc::new(call.conductor);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    {
        let conductor = conductor.clone();
        std::thread::spawn(move || {
            conductor.drive();
            done_tx.send(()).unwrap();
        });
    }
    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the tick waited for the create"
    );
    assert!(!conductor.snapshot().path_down, "not applied yet");
    call.engine.release_receivers();
    // The create, letting the hub go, applies what the path said.
    call.log.wait_for("hub_set_network_up false");
    conductor.settle();
    call.clock.advance(50);
    conductor.drive();
    assert!(conductor.snapshot().path_down);
    conductor.stop("test");
    assert_eq!(call.engine.violations(), Vec::<String>::new());
}

#[test]
fn missing_speaker_is_retried_on_the_worker_with_a_growing_pause() {
    let call = start(video_call());
    call.engine.fail("playback_create");
    call.tick();
    for _ in 0..10 {
        call.advance(1_000);
    }
    // At the start, then 1 s, 2 s and 4 s later: not once a second.
    let tries = call.engine.threads_of("playback_create");
    assert_eq!(tries.len(), 4, "{tries:?}");
    assert!(
        tries
            .iter()
            .all(|thread| thread == "omni-call-media-worker"),
        "{tries:?}"
    );
    call.engine.heal("playback_create");
    call.advance(8_000);
    assert_eq!(call.engine.live(Kind::Playback).len(), 1);
    call.assert_clean();
}

#[test]
fn last_lease_dropped_on_a_shell_thread_is_destroyed_on_a_reaper_after_its_sink_is_detached() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    let sender = call.engine.live(Kind::Sender)[0];
    let lease = call.conductor.sender_lease().unwrap();
    call.conductor.stop("local");
    assert!(call.engine.is_live(sender));
    std::thread::Builder::new()
        .name("shell".to_string())
        .spawn(move || drop(lease))
        .unwrap()
        .join()
        .unwrap();
    call.log.wait_for(&format!("destroy sender #{sender}"));
    assert_eq!(
        call.engine
            .threads_of("session_destroy")
            .last()
            .map(String::as_str),
        Some("omni-call-media-reap")
    );
    // The fake flags a session destroyed with its packet sink still attached.
    call.assert_clean();
}

#[test]
fn stop_from_inside_a_lease_call_does_not_wait_for_its_own_gate() {
    let call = start_custom(
        video_call(),
        CallSetup {
            dialog_key: "dialog".to_string(),
            ..CallSetup::default()
        },
        Timings {
            retire_gate_ms: 5_000,
            ..Timings::default()
        },
    );
    call.tick();
    call.camera_on();
    let sender = call.engine.live(Kind::Sender)[0];
    let lease = call.conductor.sender_lease().unwrap();
    let took = lease
        .with_raw(|_| {
            let started = Instant::now();
            call.conductor.stop("from inside a frame push");
            started.elapsed()
        })
        .unwrap();
    assert!(took < Duration::from_secs(1), "waited {took:?} for itself");
    assert!(call.conductor.is_stopped());
    drop(lease);
    // Not abandoned: it goes with the lease.
    call.log.wait_for(&format!("destroy sender #{sender}"));
    call.assert_clean();
}

#[test]
fn frame_checks_reject_huge_sizes_without_overflow() {
    let data = [0u8; 64];
    let mut out = [0u8; 64];
    let wide = 0x4000_0001; // width * 4 does not fit u32
    assert!(!Bgra {
        data: &data,
        stride: 16,
        width: wide,
        height: 2
    }
    .is_valid());
    assert!(!BgraMut {
        data: &mut out,
        stride: u32::MAX,
        width: wide,
        height: 0x7fff_ffff
    }
    .is_valid());
    assert!(!Nv12 {
        y: &data,
        y_stride: u32::MAX,
        uv: &data,
        uv_stride: u32::MAX,
        width: 0x7fff_ffff,
        height: 0x7fff_ffff
    }
    .is_valid());
    let (mut y, mut uv) = ([0u8; 32], [0u8; 32]);
    assert!(!Nv12Mut {
        y: &mut y,
        y_stride: u32::MAX,
        uv: &mut uv,
        uv_stride: u32::MAX,
        width: 0x7fff_ffff,
        height: 3
    }
    .is_valid());
    assert!(!I420 {
        y: &data,
        y_stride: u32::MAX,
        u: &data,
        u_stride: u32::MAX,
        v: &data,
        v_stride: u32::MAX,
        width: 0x7fff_ffff,
        height: 0x7fff_ffff
    }
    .is_valid());
    // An ordinary frame still passes.
    assert!(Bgra {
        data: &data,
        stride: 16,
        width: 4,
        height: 4
    }
    .is_valid());
}

#[test]
fn finished_receiver_retirements_are_let_go_as_new_ones_come() {
    let call = start(video_call());
    call.tick();
    for height in [1080, 720, 1080, 720] {
        call.engine.want_receiver();
        call.clock.advance(10);
        call.conductor.drive();
        wait_until("a receiver", || call.engine.live(Kind::Receiver).len() == 1);
        let receiver = call.engine.live(Kind::Receiver)[0];
        call.link.set_negotiation(negotiated(Some((
            Some(stream(H264, 1280, 720, 1_500_000)),
            Some(stream(H264, height * 16 / 9, height, 1_500_000)),
        ))));
        call.clock.advance(1_000);
        call.conductor.drive();
        wait_until("the retirement", || !call.engine.is_live(receiver));
        call.conductor.wait_worker();
    }
    assert!(
        call.conductor.retiring_len() <= 1,
        "{} retirements held",
        call.conductor.retiring_len()
    );
    call.conductor.settle();
    call.assert_clean();
}

#[test]
fn stop_that_panics_still_releases_other_stoppers() {
    let call = start(video_call());
    call.tick();
    call.engine.panic_on("router_destroy");
    let conductor = Arc::new(call.conductor);
    let first = {
        let conductor = conductor.clone();
        std::thread::spawn(move || conductor.stop("first"))
    };
    assert!(first.join().is_err(), "the first stop panicked");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    {
        let conductor = conductor.clone();
        std::thread::spawn(move || {
            conductor.stop("second");
            done_tx.send(()).unwrap();
        });
    }
    assert!(
        done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the second stop waited for a stop that will never finish"
    );
    assert!(conductor.is_stopped());
}

#[test]
fn failed_rebuild_is_retried_by_the_monitor() {
    let call = start(video_call());
    call.tick();
    call.camera_on();
    call.engine.refuse_sender(true);
    call.conductor.want_video(VideoWant::None);
    call.conductor.settle();
    assert!(
        call.engine.live(Kind::Capture).is_empty(),
        "the rebuild failed"
    );
    call.engine.refuse_sender(false);
    call.advance(1_000);
    assert_eq!(
        call.engine.live(Kind::Capture).len(),
        1,
        "the monitor tried again"
    );
    assert_eq!(call.engine.live(Kind::Sender).len(), 1);
    call.assert_clean();
}

#[test]
fn stop_from_inside_a_lease_call_returns_with_the_real_loops_waiting_at_the_gate() {
    let log = Arc::new(Log::default());
    let engine = FakeEngine::new(log.clone());
    let link = FakeLink::new(log.clone(), video_call());
    let conductor = Arc::new(
        Conductor::start(
            engine.clone(),
            link,
            Arc::new(crate::link::SystemClock::new()),
            CallSetup {
                dialog_key: "dialog".to_string(),
                ..CallSetup::default()
            },
            StartOptions {
                timings: Timings {
                    retire_gate_ms: 5_000,
                    ..Timings::default()
                },
                ..StartOptions::default()
            },
        )
        .unwrap(),
    );
    wait_until("a sender", || conductor.sender_lease().is_some());
    let lease = conductor.sender_lease().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    {
        let conductor = conductor.clone();
        std::thread::spawn(move || {
            let took = lease.with_raw(|_| {
                // The loop's ABR tick reads the path's round trip from this sender: it is now
                // waiting for the gate this thread holds.
                wait_until("the loop at the gate", || lease.gate_waiters() >= 1);
                let started = Instant::now();
                conductor.stop("from inside a frame push");
                started.elapsed()
            });
            done_tx.send(took).unwrap();
        });
    }
    let took = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the stop waited for a loop that waited for it")
        .unwrap();
    assert!(took < Duration::from_secs(2), "took {took:?}");
    assert!(conductor.is_stopped());
    assert_eq!(engine.violations(), Vec::<String>::new());
}

#[test]
fn reentering_a_lease_call_on_the_same_thread_fails_instead_of_hanging() {
    let call = start(video_call());
    call.tick();
    let lease = call.conductor.sender_lease().unwrap();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let inner = lease.with_raw(|_| lease.with_raw(|_| ()));
        done_tx.send(inner).unwrap();
    });
    let inner = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the nested call waited for itself");
    assert_eq!(inner, Ok(Err(LeaseError::Reentered)));
}

#[test]
fn failed_rebuild_is_retried_with_a_growing_pause() {
    let call = start(video_call());
    call.engine.refuse_sender(true);
    call.tick();
    for _ in 0..10 {
        call.advance(1_000);
    }
    // At the start, then 1 s, 2 s and 4 s later: the microphone is not opened and closed every
    // second.
    assert_eq!(
        call.log.count(0, "create capture"),
        4,
        "{:#?}",
        call.log.entries()
    );
    // A new selection is tried at once.
    call.link.set_negotiation(negotiated(Some((
        Some(stream(H264, 1280, 720, 3_000_000)),
        Some(stream(H264, 1280, 720, 1_500_000)),
    ))));
    call.engine.refuse_sender(false);
    call.advance(1_000);
    assert_eq!(call.engine.live(Kind::Sender).len(), 1);
    call.assert_clean();
}

#[test]
fn unmuting_after_a_failed_mute_opens_a_new_microphone() {
    let call = start(negotiated(None));
    call.tick();
    let first = call.engine.live(Kind::Capture)[0];
    call.engine.fail("capture_set_muted");
    call.conductor.set_muted(true);
    assert_eq!(
        call.conductor.snapshot().degrade,
        Some(DegradeKey::MicrophoneClosed)
    );
    call.engine.heal("capture_set_muted");
    let mark = call.log.len();
    call.conductor.set_muted(false);
    call.conductor.settle();
    let second = *call
        .engine
        .live(Kind::Capture)
        .last()
        .expect("a new microphone");
    assert_ne!(first, second);
    assert!(call
        .log
        .find(mark, &format!("router_set_audio_capture #{second}"))
        .is_some());
    let snapshot = call.conductor.snapshot();
    assert!(!snapshot.muted);
    assert_eq!(snapshot.degrade, None);
    call.assert_clean();
}

#[test]
fn failed_reopen_keeps_the_call_muted_and_says_so() {
    let call = start(negotiated(None));
    call.tick();
    call.engine.fail("capture_set_muted");
    call.conductor.set_muted(true);
    call.engine.heal("capture_set_muted");
    call.engine.fail("capture_create");
    call.conductor.set_muted(false);
    call.conductor.settle();
    let snapshot = call.conductor.snapshot();
    assert!(snapshot.muted, "no microphone: it cannot say unmuted");
    assert_eq!(snapshot.degrade, Some(DegradeKey::MicrophoneClosed));
    assert!(snapshot.diagnostics.contains("microphone reopen failed"));
    call.assert_clean();
}

#[test]
fn microphone_the_router_will_not_let_go_is_kept_and_closed_at_the_end() {
    let call = start(negotiated(None));
    call.tick();
    let capture = call.engine.live(Kind::Capture)[0];
    call.engine.fail("capture_set_muted");
    call.engine.fail("router_set_audio_capture");
    call.conductor.set_muted(true);
    assert!(
        call.engine.is_live(capture),
        "never destroyed under the router"
    );
    assert!(traced(&call, "media/detach-refused")
        .iter()
        .any(|line| line.contains("microphone")));
    call.engine.heal("router_set_audio_capture");
    call.conductor.stop("test");
    let router_gone = call.log.find(0, "destroy router").unwrap();
    assert!(
        call.log
            .find(router_gone, &format!("destroy capture #{capture}"))
            .is_some(),
        "closed once the router is gone"
    );
    call.assert_clean();
}

#[test]
fn network_refusal_is_traced_once_and_retried_quietly() {
    let call = start(video_call());
    call.tick();
    call.link.set_path(Some(true));
    call.advance(50);
    call.engine.fail("hub_set_network_up");
    call.link.set_path(Some(false));
    for _ in 0..10 {
        call.advance(50);
    }
    assert!(
        call.log.count(0, "hub_set_network_up failed") >= 10,
        "retried"
    );
    assert_eq!(traced(&call, "media/network set").len(), 1);
    call.engine.heal("hub_set_network_up");
    call.advance(50);
    assert!(call.conductor.snapshot().path_down);
    call.assert_clean();
}

#[test]
fn no_slow_module_call_runs_under_the_ops_lock() {
    // The fake records a create or a destroy made while the ops lock is held.
    let call = start_custom(
        video_call(),
        CallSetup {
            dialog_key: "dialog".to_string(),
            start_muted: true,
            ..CallSetup::default()
        },
        timings(),
    );
    call.engine.fail("capture_set_muted");
    call.tick();
    call.engine.heal("capture_set_muted");
    call.conductor.want_video(VideoWant::Camera);
    call.conductor.settle();
    call.engine.fail("capture_set_muted");
    call.conductor.set_muted(true);
    call.engine.heal("capture_set_muted");
    call.receive_video();
    call.conductor.stop("test");
    call.assert_clean();
}

#[test]
fn the_running_encoder_is_named_in_the_snapshot() {
    let call = start(video_call());
    call.tick();
    assert_eq!(call.conductor.snapshot().encoder, None);
    call.engine
        .set_sender_diagnostics(r#"{"encoder_implementation":"NVENC"}"#);
    call.advance(1_000);
    assert_eq!(call.conductor.snapshot().encoder.as_deref(), Some("NVENC"));
    call.assert_clean();
}
