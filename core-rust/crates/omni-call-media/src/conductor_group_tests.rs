//! A group call in the conductor, against the recording module.

use crate::conductor::{CallSetup, Conductor, StartOptions, Timings};
use crate::conductor_fakes::{
    negotiated, stream, waiting, FakeEngine, FakeLink, Kind, Log, ManualClock,
};
use omni_types::{
    default_video_payload_type, RealtimeMediaNegotiationSnapshot, RealtimeVideoCodec,
};
use std::sync::Arc;

const ANNA: [u8; 8] = [1; 8];
const BORIS: [u8; 8] = [2; 8];
const H264: RealtimeVideoCodec = RealtimeVideoCodec::H264;

fn pt(codec: RealtimeVideoCodec) -> u8 {
    default_video_payload_type(codec)
}

struct Group {
    log: Arc<Log>,
    engine: Arc<FakeEngine>,
    link: Arc<FakeLink>,
    clock: Arc<ManualClock>,
    conductor: Conductor,
}

fn start(negotiation: RealtimeMediaNegotiationSnapshot) -> Group {
    let log = Arc::new(Log::default());
    let engine = FakeEngine::new(log.clone());
    let link = FakeLink::new(log.clone(), negotiation);
    let clock = ManualClock::new();
    let conductor = Conductor::start(
        engine.clone(),
        link.clone(),
        clock.clone(),
        CallSetup {
            dialog_key: "group:g".to_string(),
            group: true,
            ..CallSetup::default()
        },
        StartOptions::manual(Timings {
            retire_gate_ms: 300,
            ..Timings::default()
        }),
    )
    .expect("the group's media starts");
    Group {
        log,
        engine,
        link,
        clock,
        conductor,
    }
}

fn video() -> RealtimeMediaNegotiationSnapshot {
    let own = || Some(stream(H264, 1280, 720, 1_500_000));
    negotiated(Some((own(), own())))
}

impl Group {
    fn tick(&self) {
        self.conductor.drive();
        self.conductor.settle();
    }

    fn advance(&self, ms: i64) {
        self.clock.advance(ms);
        self.tick();
    }

    /// A sender's media reaches the router: (receiver, audio) it is wired with after.
    fn hear(&self, tag: [u8; 8], payload_type: u8) -> Option<(Option<usize>, Option<usize>)> {
        self.engine.want_group_sender(tag, payload_type);
        self.advance(10);
        self.engine.group_route(tag)
    }

    fn assert_clean(&self) {
        assert_eq!(
            self.engine.violations(),
            Vec::<String>::new(),
            "log: {:#?}",
            self.log.entries()
        );
    }

    /// Stopped, with nothing of the module left alive.
    fn stop_and_check(&self) {
        self.conductor.stop("test");
        for kind in [
            Kind::Hub,
            Kind::Router,
            Kind::Sender,
            Kind::Receiver,
            Kind::Capture,
            Kind::Playback,
        ] {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !self.engine.live(kind).is_empty() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "left alive: {kind:?} {:?}",
                    self.engine.live(kind)
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        self.assert_clean();
    }
}

#[test]
fn each_sender_gets_a_call_a_receiver_and_a_sound_of_its_own() {
    let call = start(video());
    call.tick();
    let shared = call.engine.live(Kind::Playback);
    assert_eq!(shared.len(), 1, "one speaker for the mix");
    let anna = call.hear(ANNA, pt(H264)).expect("wired");
    let boris = call.hear(BORIS, pt(H264)).expect("wired");
    assert!(anna.0.is_some() && anna.1.is_some() && boris.0.is_some() && boris.1.is_some());
    assert_ne!(anna, boris);
    assert_eq!(
        call.engine.live(Kind::Hub).len(),
        3,
        "ours and one per sender"
    );
    let senders = call.conductor.snapshot().group_senders;
    assert_eq!(
        senders
            .iter()
            .map(|s| (s.tag, s.has_video))
            .collect::<Vec<_>>(),
        [(ANNA, true), (BORIS, true)]
    );
    assert!(call.conductor.group_receiver_lease(&ANNA).is_some());
    assert!(call.conductor.group_receiver_lease(&[9; 8]).is_none());
    call.stop_and_check();
}

#[test]
fn a_senders_codec_is_named_only_while_their_picture_is_shown() {
    let call = start(video());
    call.tick();
    call.hear(ANNA, pt(RealtimeVideoCodec::Av1)).expect("wired");
    call.hear(BORIS, pt(H264)).expect("wired");
    let shown = || {
        let senders = call.conductor.snapshot().group_senders;
        senders
            .iter()
            .map(|sender| sender.shown_codec)
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(), [None, None], "a receiver is not a picture yet");
    call.advance(1_000);
    call.conductor
        .group_receiver_lease(&ANNA)
        .unwrap()
        .frame_presented();
    assert_eq!(shown(), [Some(RealtimeVideoCodec::Av1), None]);
    call.advance(60_000);
    assert_eq!(shown(), [None, None], "the picture stopped");
    call.stop_and_check();
}

/// A machine without an H.264 decoder: the core agrees to start with what it does decode.
#[test]
fn a_receiver_before_any_video_takes_the_agreed_codec() {
    let av1 = RealtimeVideoCodec::Av1;
    let call = start(negotiated(Some((
        Some(stream(RealtimeVideoCodec::H265, 1280, 720, 1_500_000)),
        Some(stream(av1, 1280, 720, 1_500_000)),
    ))));
    call.tick();
    let voice = call.hear(ANNA, 0).expect("wired");
    assert!(voice.0.is_some());
    assert_eq!(
        call.hear(ANNA, pt(av1)),
        Some(voice),
        "their AV1 finds its receiver ready"
    );
    assert_ne!(
        call.hear(ANNA, pt(H264)),
        Some(voice),
        "another codec gets its own"
    );
    call.stop_and_check();
}

#[test]
fn a_sender_heard_before_our_own_format_is_wired_once_it_is_agreed() {
    let call = start(waiting());
    call.tick();
    assert_eq!(
        call.hear(ANNA, pt(H264)),
        None,
        "without our format it would stay without video"
    );
    call.link.set_negotiation(video());
    call.advance(1_000);
    assert!(call
        .hear(ANNA, pt(H264))
        .is_some_and(|(receiver, _)| receiver.is_some()));
    call.stop_and_check();
}

#[test]
fn a_changed_codec_rebuilds_only_that_senders_receiver() {
    let call = start(video());
    call.tick();
    let before = call.hear(ANNA, pt(H264)).unwrap();
    let boris = call.hear(BORIS, pt(H264)).unwrap();
    let lease = call.conductor.group_receiver_lease(&ANNA).unwrap();
    let epoch = call.conductor.snapshot().group_senders[0].epoch;
    let after = call.hear(ANNA, pt(RealtimeVideoCodec::Av1)).unwrap();
    assert_ne!(after.0, before.0, "a receiver for the new codec");
    assert_eq!(after.1, before.1, "the sound goes on");
    assert!(!lease.is_current());
    assert!(call.conductor.snapshot().group_senders[0].epoch > epoch);
    assert_eq!(call.engine.group_route(BORIS), Some(boris));
    drop(lease);
    call.stop_and_check();
}

#[test]
fn past_the_twelfth_a_sender_is_heard_and_gets_a_picture_when_one_leaves() {
    let call = start(video());
    call.tick();
    for index in 1..=13u8 {
        call.hear([index; 8], pt(H264));
    }
    assert_eq!(call.conductor.snapshot().group_senders.len(), 13);
    let heard = call.engine.group_route([13; 8]).expect("wired");
    assert!(
        heard.0.is_none() && heard.1.is_some(),
        "sound without a picture: {heard:?}"
    );

    // The first one leaves: their set is let go, and the thirteenth takes the place.
    call.link
        .set_group_senders((2..=13u8).map(|index| [index; 8]).collect());
    call.advance(1_000);
    call.advance(1_000);
    assert_eq!(call.engine.group_route([1; 8]), None);
    let seen = call.engine.group_route([13; 8]).expect("still wired");
    assert!(seen.0.is_some());
    assert_eq!(seen.1, heard.1, "the sound is the same one");
    // Back again: a new set, heard at once.
    call.link
        .set_group_senders((1..=13u8).map(|index| [index; 8]).collect());
    assert!(call
        .hear([1; 8], pt(H264))
        .is_some_and(|(_, audio)| audio.is_some()));
    call.stop_and_check();
}

#[test]
fn a_failed_rebuild_for_a_new_codec_is_tried_again() {
    let call = start(video());
    call.tick();
    let (first, _) = call.hear(ANNA, pt(H264)).expect("wired");
    call.engine.fail("session_create");
    assert_eq!(
        call.hear(ANNA, pt(RealtimeVideoCodec::Av1))
            .expect("wired")
            .0,
        first,
        "the old receiver stays"
    );
    call.engine.heal("session_create");
    // The router does not ask again; the core sees the receiver is for another codec.
    call.advance(1_000);
    call.advance(1_000);
    assert_ne!(call.engine.group_route(ANNA).expect("wired").0, first);
    call.stop_and_check();
}

#[test]
fn a_receiver_that_failed_to_build_leaves_the_sound_and_is_tried_again() {
    let call = start(video());
    call.tick();
    call.engine.fail("session_create");
    let (receiver, audio) = call.hear(ANNA, pt(H264)).expect("heard at least");
    assert!(receiver.is_none() && audio.is_some());
    call.engine.heal("session_create");
    call.advance(1_000);
    assert_eq!(
        call.engine.group_route(ANNA).map(|(r, a)| (r.is_some(), a)),
        Some((true, audio))
    );
    call.stop_and_check();
}

#[test]
fn a_router_that_refuses_the_new_receiver_keeps_the_old_one() {
    let call = start(video());
    call.tick();
    let before = call.hear(ANNA, pt(H264)).unwrap();
    call.engine.fail("router_set_group_sender");
    assert_eq!(call.hear(ANNA, pt(RealtimeVideoCodec::Av1)), Some(before));
    assert!(call.engine.is_live(before.0.unwrap()));
    assert_eq!(
        call.engine.live(Kind::Receiver).len(),
        1,
        "the refused one is gone"
    );
    call.engine.heal("router_set_group_sender");
    call.stop_and_check();
}

#[test]
fn one_stuck_receiver_costs_only_that_sender_and_is_replaced() {
    let call = start(video());
    call.tick();
    let anna = call.hear(ANNA, pt(H264)).unwrap();
    let boris = call.hear(BORIS, pt(H264)).unwrap();
    let lease = call.conductor.group_receiver_lease(&ANNA).unwrap();
    let (inside_tx, inside_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let drawing = std::thread::spawn(move || {
        let _ = lease.with_raw(|_| {
            inside_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
    });
    inside_rx.recv().unwrap();
    call.advance(3_000);
    let fresh = call.engine.group_route(ANNA).unwrap();
    assert!(
        fresh.0.is_some() && fresh.0 != anna.0,
        "a new receiver without being asked"
    );
    assert_eq!(fresh.1, anna.1, "the sound went on");
    assert_eq!(call.engine.group_route(BORIS), Some(boris));
    release_tx.send(()).unwrap();
    drawing.join().unwrap();
    call.conductor.stop("test");
    assert!(
        call.engine.is_live(anna.0.unwrap()),
        "a session a thread was stuck in is never destroyed"
    );
    call.assert_clean();
}

#[test]
fn a_sender_whose_decoder_hung_costs_the_codec() {
    let call = start(video());
    call.tick();
    let anna = call.hear(ANNA, pt(RealtimeVideoCodec::Av1)).unwrap();
    let published = call.link.published().len();
    call.engine
        .set_receiver_diagnostics(r#"{"call_hw_decoder_hangs":1}"#);
    call.advance(1_000);
    assert_eq!(call.engine.group_route(ANNA), Some(anna));
    assert!(call.link.published().len() > published);
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/decoder-hung") && line.contains("sender=")));
    call.stop_and_check();
}

#[test]
fn a_stop_while_a_sender_is_being_built_leaves_nothing() {
    let call = start(video());
    call.tick();
    call.engine.block_receivers();
    call.engine.want_group_sender(ANNA, pt(H264));
    call.clock.advance(10);
    call.conductor.drive();
    while call.engine.receivers_waiting() == 0 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    std::thread::scope(|scope| {
        scope.spawn(|| call.conductor.stop("test"));
        call.log.wait_for("wire_inbound off");
        call.engine.release_receivers();
    });
    call.stop_and_check();
}

#[test]
fn levels_are_read_per_sender_and_ours_is_reported_ten_times_a_second() {
    let call = start(video());
    call.tick();
    let (_, audio) = call.hear(ANNA, pt(H264)).unwrap();
    call.engine.set_level(audio.unwrap(), 0.5);
    let microphone = call.engine.live(Kind::Capture)[0];
    call.engine.set_level(microphone, 0.25);
    let levels = call
        .conductor
        .group_levels()
        .expect("a group call has levels");
    assert_eq!((levels.own, levels.senders), (0.25, vec![(ANNA, 0.5)]));
    let reported = call.link.levels().len();
    for _ in 0..20 {
        call.advance(50);
    }
    let new = call.link.levels().split_off(reported);
    assert!((9..=11).contains(&new.len()), "{new:?}");
    assert!(new.iter().all(|level| *level == 0.25));
    call.conductor.set_muted(true);
    call.advance(100);
    assert_eq!(
        call.link.levels().last(),
        Some(&0.0),
        "muted is silent for the others"
    );
    call.stop_and_check();
}

#[test]
fn the_sound_of_every_sender_is_in_the_trace_and_the_diagnostics() {
    let call = start(video());
    call.tick();
    let (_, audio) = call.hear(ANNA, pt(H264)).unwrap();
    call.advance(1_000);
    let heard = format!("0101010101010101:in={}p", audio.unwrap());
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/group-audio-receive") && line.contains(&heard)));
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/audio-capture audio_out=7p mute=0")));
    assert!(call
        .link
        .traces()
        .iter()
        .any(|line| line.starts_with("media/audio-receive audio_in=")));
    assert!(call.conductor.snapshot().diagnostics.contains(&heard));
    call.stop_and_check();
}
