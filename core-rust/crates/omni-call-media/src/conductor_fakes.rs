//! A recording media module, a scripted core link and a manual clock, for the conductor's tests.

use crate::engine::{
    Bgra, BgraMut, CaptureId, DecodedFrame, EngineError, EngineResult, HubId, MediaEngine, Nv12,
    Nv12Mut, PlaybackId, PlaybackStats, RouterId, SessionId, Sink, I420,
};
use crate::link::{CallLink, Clock};
use crate::native::{AbrTarget, RouterRequests, STATUS_INTERNAL_ERROR, STATUS_INVALID_ARGUMENT};
use omni_types::{
    RealtimeMediaCapabilitiesV1, RealtimeMediaNegotiationSnapshot, RealtimeMediaNegotiationStatus,
    RealtimeMediaSelectionV1, RealtimeVideoCodec, RealtimeVideoPixelFormat,
    RealtimeVideoSelectionV1, RealtimeVideoStreamV1,
};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One log shared by the module and the link, so their calls can be ordered against each other.
#[derive(Default)]
pub(crate) struct Log(Mutex<Vec<String>>);

impl Log {
    pub(crate) fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// Entries from `from` on.
    pub(crate) fn since(&self, from: usize) -> Vec<String> {
        self.entries().split_off(from)
    }

    /// Index of the first entry starting with `prefix`, at or after `from`.
    pub(crate) fn find(&self, from: usize, prefix: &str) -> Option<usize> {
        self.entries()
            .iter()
            .enumerate()
            .skip(from)
            .find(|(_, entry)| entry.starts_with(prefix))
            .map(|(index, _)| index)
    }

    pub(crate) fn count(&self, from: usize, prefix: &str) -> usize {
        self.since(from)
            .iter()
            .filter(|entry| entry.starts_with(prefix))
            .count()
    }

    /// Wait (real time) until an entry starting with `prefix` shows up.
    pub(crate) fn wait_for(&self, prefix: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.find(0, prefix).is_none() {
            assert!(
                Instant::now() < deadline,
                "no `{prefix}` in {:#?}",
                self.entries()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Hub,
    Router,
    Sender,
    Receiver,
    Capture,
    Playback,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Router => "router",
            Self::Sender => "sender",
            Self::Receiver => "receiver",
            Self::Capture => "capture",
            Self::Playback => "playback",
        }
    }
}

#[derive(Default)]
struct FakeState {
    next: usize,
    objects: HashMap<usize, (Kind, bool)>,
    violations: Vec<String>,
    refuse_sender: bool,
    receiver_wanted: bool,
    abr: AbrTarget,
    sender_diagnostics: String,
    receiver_diagnostics: String,
    /// Calls that fail / panic until cleared.
    failing: HashSet<&'static str>,
    panicking: HashSet<&'static str>,
    /// Every call, with the thread it came on.
    calls: Vec<(&'static str, String)>,
    /// What each router holds, and which sessions have a packet sink.
    routed: HashMap<usize, (Option<usize>, Option<usize>)>,
    sinks: HashSet<usize>,
    /// A group call's router: what it asks for, and what it holds per sender tag.
    group: bool,
    wanted_senders: Vec<([u8; 8], u8)>,
    routed_senders: HashMap<[u8; 8], (Option<usize>, Option<usize>)>,
    levels: HashMap<usize, f32>,
}

#[derive(Default)]
struct Block {
    receivers: bool,
    waiting: usize,
}

/// The module, recording every call and asserting no handle is used after its destroy.
pub(crate) struct FakeEngine {
    log: Arc<Log>,
    /// A peer's screen share comes in with sound.
    pub(crate) share_sound_arrives: std::sync::atomic::AtomicBool,
    state: Mutex<FakeState>,
    block: Mutex<Block>,
    unblocked: Condvar,
}

unsafe extern "C" fn no_sink(_context: *mut c_void, _packet: *const u8, _len: usize) {}

pub(crate) fn test_sink(context: usize) -> Sink {
    Sink {
        sink: no_sink,
        context,
    }
}

impl FakeEngine {
    pub(crate) fn new(log: Arc<Log>) -> Arc<Self> {
        Arc::new(Self {
            log,
            share_sound_arrives: Default::default(),
            state: Mutex::new(FakeState {
                next: 1,
                sender_diagnostics: "{}".to_string(),
                receiver_diagnostics: "{}".to_string(),
                ..FakeState::default()
            }),
            block: Mutex::new(Block::default()),
            unblocked: Condvar::new(),
        })
    }

    pub(crate) fn violations(&self) -> Vec<String> {
        self.state.lock().unwrap().violations.clone()
    }

    pub(crate) fn is_live(&self, id: usize) -> bool {
        self.state
            .lock()
            .unwrap()
            .objects
            .get(&id)
            .is_some_and(|(_, live)| *live)
    }

    /// Live objects of a kind.
    pub(crate) fn live(&self, kind: Kind) -> Vec<usize> {
        let state = self.state.lock().unwrap();
        let mut live: Vec<usize> = state
            .objects
            .iter()
            .filter(|(_, (k, live))| *k == kind && *live)
            .map(|(id, _)| *id)
            .collect();
        live.sort_unstable();
        live
    }

    pub(crate) fn refuse_sender(&self, refuse: bool) {
        self.state.lock().unwrap().refuse_sender = refuse;
    }

    /// The router saw inbound video with no receiver.
    pub(crate) fn want_receiver(&self) {
        self.state.lock().unwrap().receiver_wanted = true;
    }

    /// A group sender's media arrived with nobody to take it (or its codec changed).
    pub(crate) fn want_group_sender(&self, tag: [u8; 8], payload_type: u8) {
        self.state
            .lock()
            .unwrap()
            .wanted_senders
            .push((tag, payload_type));
    }

    /// What the router holds for a sender: (receiver, audio).
    pub(crate) fn group_route(&self, tag: [u8; 8]) -> Option<(Option<usize>, Option<usize>)> {
        self.state.lock().unwrap().routed_senders.get(&tag).copied()
    }

    /// The level an audio object (microphone or a sender's sound) reads.
    pub(crate) fn set_level(&self, object: usize, level: f32) {
        self.state.lock().unwrap().levels.insert(object, level);
    }

    fn level(&self, object: usize) -> f32 {
        self.state
            .lock()
            .unwrap()
            .levels
            .get(&object)
            .copied()
            .unwrap_or(0.0)
    }

    pub(crate) fn set_abr(&self, target: AbrTarget) {
        self.state.lock().unwrap().abr = target;
    }

    pub(crate) fn set_sender_diagnostics(&self, json: &str) {
        self.state.lock().unwrap().sender_diagnostics = json.to_string();
    }

    pub(crate) fn set_receiver_diagnostics(&self, json: &str) {
        self.state.lock().unwrap().receiver_diagnostics = json.to_string();
    }

    /// Receiver session creates wait in the module until `release_receivers`.
    pub(crate) fn block_receivers(&self) {
        self.block.lock().unwrap().receivers = true;
    }

    pub(crate) fn release_receivers(&self) {
        self.block.lock().unwrap().receivers = false;
        self.unblocked.notify_all();
    }

    pub(crate) fn receivers_waiting(&self) -> usize {
        self.block.lock().unwrap().waiting
    }

    /// The next calls of `op` fail (until `heal`).
    pub(crate) fn fail(&self, op: &'static str) {
        self.state.lock().unwrap().failing.insert(op);
    }

    pub(crate) fn heal(&self, op: &'static str) {
        self.state.lock().unwrap().failing.remove(op);
    }

    /// The next call of `op` panics.
    pub(crate) fn panic_on(&self, op: &'static str) {
        self.state.lock().unwrap().panicking.insert(op);
    }

    /// The threads `op` was called on, in order.
    pub(crate) fn threads_of(&self, op: &str) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(called, _)| *called == op)
            .map(|(_, thread)| thread.clone())
            .collect()
    }

    /// Every call: never under the conductor's state lock; the test's faults applied.
    fn enter(&self, op: &'static str) -> EngineResult<()> {
        let mut state = self.state.lock().unwrap();
        if crate::lease::state_lock_held() {
            state.violations.push(format!("{op} under the state lock"));
        }
        // Creates block (~0.9 s for a session), destroys join threads: never under the ops lock.
        let slow = op.ends_with("_create") || op.ends_with("_destroy");
        if slow && crate::lease::ops_lock_held() {
            state.violations.push(format!("{op} under the ops lock"));
        }
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        state.calls.push((op, thread));
        if state.panicking.remove(op) {
            drop(state);
            panic!("{op} panicked (test)");
        }
        if state.failing.contains(op) {
            drop(state);
            self.log.push(format!("{op} failed"));
            return Err(EngineError {
                status: STATUS_INTERNAL_ERROR,
                message: format!("{op} failed (test)"),
            });
        }
        Ok(())
    }

    fn enter_void(&self, op: &'static str) {
        let _ = self.enter(op);
    }

    fn route(&self, router: usize, sender: Option<Option<usize>>, receiver: Option<Option<usize>>) {
        let mut state = self.state.lock().unwrap();
        let entry = state.routed.entry(router).or_default();
        if let Some(sender) = sender {
            entry.0 = sender;
        }
        if let Some(receiver) = receiver {
            entry.1 = receiver;
        }
    }

    fn create(&self, kind: Kind, what: String) -> usize {
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.next;
            state.next += 1;
            state.objects.insert(id, (kind, true));
            id
        };
        self.log.push(format!("create {} #{id}{what}", kind.name()));
        id
    }

    /// The object must be live and of one of these kinds.
    fn check(&self, id: usize, kinds: &[Kind], op: &str) {
        let mut state = self.state.lock().unwrap();
        let fine = state
            .objects
            .get(&id)
            .is_some_and(|(kind, live)| *live && kinds.contains(kind));
        if !fine {
            let seen = state.objects.get(&id).copied();
            state.violations.push(format!("{op} on #{id} ({seen:?})"));
        }
    }

    fn destroy(&self, id: usize, kinds: &[Kind], op: &str) {
        self.check(id, kinds, op);
        let kind = {
            let mut state = self.state.lock().unwrap();
            let entry = state.objects.get_mut(&id);
            entry.map(|(kind, live)| {
                *live = false;
                *kind
            })
        };
        self.log
            .push(format!("destroy {} #{id}", kind.map_or("?", Kind::name)));
    }

    fn session_kinds() -> &'static [Kind] {
        &[Kind::Sender, Kind::Receiver]
    }
}

fn opt(id: Option<usize>) -> String {
    id.map_or("none".to_string(), |id| format!("#{id}"))
}

impl MediaEngine for FakeEngine {
    fn hub_create(&self) -> EngineResult<HubId> {
        self.enter("hub_create")?;
        Ok(HubId(self.create(Kind::Hub, String::new())))
    }
    fn hub_destroy(&self, hub: HubId) {
        self.enter_void("hub_destroy");
        // The module keeps the Call until the last thing made on it goes; the owner's handle is
        // gone from here on.
        self.destroy(hub.0, &[Kind::Hub], "hub_destroy");
    }
    fn hub_set_network_up(&self, hub: HubId, up: bool) -> EngineResult<()> {
        self.enter("hub_set_network_up")?;
        self.check(hub.0, &[Kind::Hub], "hub_set_network_up");
        self.log.push(format!("hub_set_network_up {up}"));
        Ok(())
    }

    fn router_create(&self) -> EngineResult<RouterId> {
        self.enter("router_create")?;
        Ok(RouterId(self.create(Kind::Router, String::new())))
    }
    fn router_destroy(&self, router: RouterId) {
        self.enter_void("router_destroy");
        {
            let mut state = self.state.lock().unwrap();
            state.routed.remove(&router.0);
            state.routed_senders.clear();
        }
        self.destroy(router.0, &[Kind::Router], "router_destroy");
    }
    fn router_set_group_mode(&self, router: RouterId, group: bool) -> EngineResult<()> {
        self.enter("router_set_group_mode")?;
        self.check(router.0, &[Kind::Router], "router_set_group_mode");
        self.state.lock().unwrap().group = group;
        Ok(())
    }
    fn router_set_call_hub(&self, router: RouterId, hub: Option<HubId>) -> EngineResult<()> {
        self.enter("router_set_call_hub")?;
        self.check(router.0, &[Kind::Router], "router_set_call_hub");
        if let Some(hub) = hub {
            self.check(hub.0, &[Kind::Hub], "router_set_call_hub");
        }
        Ok(())
    }
    fn router_set_sender(&self, router: RouterId, sender: Option<SessionId>) -> EngineResult<()> {
        self.enter("router_set_sender")?;
        self.check(router.0, &[Kind::Router], "router_set_sender");
        if let Some(sender) = sender {
            self.check(sender.0, &[Kind::Sender], "router_set_sender");
            if self.state.lock().unwrap().refuse_sender {
                self.log
                    .push(format!("router_set_sender {} refused", opt(Some(sender.0))));
                return Err(EngineError {
                    status: STATUS_INVALID_ARGUMENT,
                    message: "refused".to_string(),
                });
            }
        }
        self.route(router.0, Some(sender.map(|s| s.0)), None);
        self.log
            .push(format!("router_set_sender {}", opt(sender.map(|s| s.0))));
        Ok(())
    }
    fn router_set_receiver(
        &self,
        router: RouterId,
        receiver: Option<SessionId>,
    ) -> EngineResult<()> {
        self.enter("router_set_receiver")?;
        self.check(router.0, &[Kind::Router], "router_set_receiver");
        if let Some(receiver) = receiver {
            self.check(receiver.0, &[Kind::Receiver], "router_set_receiver");
        }
        self.route(router.0, None, Some(receiver.map(|s| s.0)));
        self.log.push(format!(
            "router_set_receiver {}",
            opt(receiver.map(|s| s.0))
        ));
        Ok(())
    }
    fn router_set_audio_capture(
        &self,
        router: RouterId,
        capture: Option<CaptureId>,
    ) -> EngineResult<()> {
        self.enter("router_set_audio_capture")?;
        self.check(router.0, &[Kind::Router], "router_set_audio_capture");
        if let Some(capture) = capture {
            self.check(capture.0, &[Kind::Capture], "router_set_audio_capture");
        }
        self.log.push(format!(
            "router_set_audio_capture {}",
            opt(capture.map(|c| c.0))
        ));
        Ok(())
    }
    fn router_set_audio_playback(
        &self,
        router: RouterId,
        playback: Option<PlaybackId>,
    ) -> EngineResult<()> {
        self.enter("router_set_audio_playback")?;
        self.check(router.0, &[Kind::Router], "router_set_audio_playback");
        if let Some(playback) = playback {
            self.check(playback.0, &[Kind::Playback], "router_set_audio_playback");
        }
        self.log.push(format!(
            "router_set_audio_playback {}",
            opt(playback.map(|p| p.0))
        ));
        Ok(())
    }
    fn router_set_group_sender(
        &self,
        router: RouterId,
        tag: [u8; 8],
        receiver: Option<SessionId>,
        level_probe: Option<PlaybackId>,
    ) -> EngineResult<()> {
        self.enter("router_set_group_sender")?;
        self.check(router.0, &[Kind::Router], "router_set_group_sender");
        if let Some(receiver) = receiver {
            self.check(receiver.0, &[Kind::Receiver], "router_set_group_sender");
        }
        if let Some(audio) = level_probe {
            self.check(audio.0, &[Kind::Playback], "router_set_group_sender");
        }
        let route = (receiver.map(|r| r.0), level_probe.map(|p| p.0));
        let mut state = self.state.lock().unwrap();
        if route == (None, None) {
            state.routed_senders.remove(&tag);
        } else {
            state.routed_senders.insert(tag, route);
        }
        Ok(())
    }
    fn router_take_requests(&self, router: RouterId) -> EngineResult<RouterRequests> {
        self.enter("router_take_requests")?;
        self.check(router.0, &[Kind::Router], "router_take_requests");
        let mut state = self.state.lock().unwrap();
        let mut requests = RouterRequests {
            video_receiver_wanted: i32::from(std::mem::take(&mut state.receiver_wanted)),
            ..RouterRequests::default()
        };
        for (index, (tag, payload_type)) in state.wanted_senders.drain(..).enumerate() {
            requests.group_sender_tags[index] = tag;
            requests.group_sender_video_pt[index] = payload_type;
            requests.group_sender_count += 1;
        }
        Ok(requests)
    }
    fn router_inbound(&self, router: RouterId) -> Sink {
        self.enter_void("router_inbound");
        test_sink(router.0)
    }

    fn session_create(&self, hub: HubId, config_json: &str) -> EngineResult<SessionId> {
        self.enter("session_create")?;
        self.check(hub.0, &[Kind::Hub], "session_create");
        let config: serde_json::Value =
            serde_json::from_str(config_json).expect("session config is JSON");
        let receiver = config["lifetime_receiver"] == 1;
        if receiver {
            let mut block = self.block.lock().unwrap();
            if block.receivers {
                block.waiting += 1;
                while block.receivers {
                    block = self.unblocked.wait(block).unwrap();
                }
                block.waiting -= 1;
            }
        }
        let what = format!(
            " {} {}x{}@{} {}bps encode_vendor={}",
            config["codec"].as_str().unwrap_or("?"),
            config["width"],
            config["height"],
            config["fps"],
            config["bitrate_bps"],
            config["encode_vendor_id"]
        );
        let kind = if receiver {
            Kind::Receiver
        } else {
            Kind::Sender
        };
        Ok(SessionId(self.create(kind, what)))
    }
    fn session_destroy(&self, session: SessionId) {
        self.enter_void("session_destroy");
        {
            let mut state = self.state.lock().unwrap();
            let routed = state.routed.values().any(|(sender, receiver)| {
                *sender == Some(session.0) || *receiver == Some(session.0)
            }) || state
                .routed_senders
                .values()
                .any(|(receiver, _)| *receiver == Some(session.0));
            if routed {
                state.violations.push(format!(
                    "session_destroy #{} still on the router",
                    session.0
                ));
            }
            if state.sinks.contains(&session.0) {
                state.violations.push(format!(
                    "session_destroy #{} with its sink attached",
                    session.0
                ));
            }
        }
        self.destroy(session.0, Self::session_kinds(), "session_destroy");
    }
    fn session_set_packet_sink(&self, session: SessionId, sink: Option<Sink>) -> EngineResult<()> {
        self.enter("session_set_packet_sink")?;
        self.check(session.0, Self::session_kinds(), "session_set_packet_sink");
        let mut state = self.state.lock().unwrap();
        if sink.is_some() {
            state.sinks.insert(session.0);
        } else {
            state.sinks.remove(&session.0);
        }
        Ok(())
    }
    fn session_request_keyframe(&self, session: SessionId) -> EngineResult<()> {
        self.enter("session_request_keyframe")?;
        self.check(session.0, &[Kind::Sender], "session_request_keyframe");
        self.log.push(format!("keyframe #{}", session.0));
        Ok(())
    }
    fn session_set_max_bitrate(&self, session: SessionId, bps: i32) -> EngineResult<()> {
        self.enter("session_set_max_bitrate")?;
        self.check(session.0, &[Kind::Sender], "session_set_max_bitrate");
        self.log
            .push(format!("set_max_bitrate #{} {bps}", session.0));
        Ok(())
    }
    fn session_update_abr(&self, session: SessionId) -> EngineResult<AbrTarget> {
        self.enter("session_update_abr")?;
        self.check(session.0, &[Kind::Sender], "session_update_abr");
        Ok(std::mem::take(&mut self.state.lock().unwrap().abr))
    }
    fn session_transport_rtt_us(&self, session: SessionId) -> EngineResult<i64> {
        self.enter("session_transport_rtt_us")?;
        self.check(session.0, &[Kind::Sender], "session_transport_rtt_us");
        Ok(-1)
    }
    fn session_diagnostics_json(&self, session: SessionId) -> EngineResult<String> {
        self.enter("session_diagnostics_json")?;
        self.check(session.0, Self::session_kinds(), "session_diagnostics_json");
        let state = self.state.lock().unwrap();
        Ok(match state.objects.get(&session.0) {
            Some((Kind::Receiver, _)) => state.receiver_diagnostics.clone(),
            _ => state.sender_diagnostics.clone(),
        })
    }
    fn session_push_nv12(
        &self,
        session: SessionId,
        frame: Nv12<'_>,
        _force: bool,
    ) -> EngineResult<()> {
        self.enter("session_push_nv12")?;
        self.check(session.0, &[Kind::Sender], "session_push_nv12");
        assert!(frame.is_valid(), "a pushed frame fits its size");
        self.log.push(format!(
            "push_nv12 #{} {}x{}",
            session.0, frame.width, frame.height
        ));
        Ok(())
    }
    fn session_push_bgra(
        &self,
        session: SessionId,
        frame: Bgra<'_>,
        _force: bool,
    ) -> EngineResult<()> {
        self.enter("session_push_bgra")?;
        self.check(session.0, &[Kind::Sender], "session_push_bgra");
        self.log.push(format!(
            "push_bgra #{} {}x{}",
            session.0, frame.width, frame.height
        ));
        Ok(())
    }
    fn session_push_i420(
        &self,
        session: SessionId,
        frame: I420<'_>,
        _force: bool,
    ) -> EngineResult<()> {
        self.enter("session_push_i420")?;
        self.check(session.0, &[Kind::Sender], "session_push_i420");
        self.log.push(format!(
            "push_i420 #{} {}x{}",
            session.0, frame.width, frame.height
        ));
        Ok(())
    }
    fn session_drain_bgra(
        &self,
        session: SessionId,
        buffer: &mut Vec<u8>,
    ) -> EngineResult<Option<DecodedFrame>> {
        self.enter("session_drain_bgra")?;
        self.check(session.0, &[Kind::Receiver], "session_drain_bgra");
        buffer.resize(16, 0);
        Ok(Some(DecodedFrame {
            width: 2,
            height: 2,
            rtp_timestamp: 0,
            timestamp_us: 0,
        }))
    }

    fn capture_create(&self, hub: HubId, config_json: &str) -> EngineResult<CaptureId> {
        self.enter("capture_create")?;
        self.log.push(format!("capture_config {config_json}"));
        self.check(hub.0, &[Kind::Hub], "capture_create");
        Ok(CaptureId(self.create(Kind::Capture, String::new())))
    }
    fn capture_destroy(&self, capture: CaptureId) {
        self.enter_void("capture_destroy");
        self.destroy(capture.0, &[Kind::Capture], "capture_destroy");
    }
    fn capture_set_packet_sink(&self, capture: CaptureId, _sink: Option<Sink>) -> EngineResult<()> {
        self.enter("capture_set_packet_sink")?;
        self.check(capture.0, &[Kind::Capture], "capture_set_packet_sink");
        Ok(())
    }
    fn capture_set_muted(&self, capture: CaptureId, muted: bool) -> EngineResult<()> {
        self.enter("capture_set_muted")?;
        self.check(capture.0, &[Kind::Capture], "capture_set_muted");
        self.log
            .push(format!("capture_set_muted #{} {muted}", capture.0));
        Ok(())
    }
    fn capture_level(&self, capture: CaptureId) -> EngineResult<f32> {
        self.enter("capture_level")?;
        self.check(capture.0, &[Kind::Capture], "capture_level");
        Ok(self.level(capture.0))
    }
    fn capture_digital_silence_ms(&self, capture: CaptureId) -> EngineResult<i64> {
        self.enter("capture_digital_silence_ms")?;
        self.check(capture.0, &[Kind::Capture], "capture_digital_silence_ms");
        Ok(0)
    }

    fn capture_diagnostics(&self, capture: CaptureId) -> EngineResult<String> {
        self.enter("capture_diagnostics")?;
        self.check(capture.0, &[Kind::Capture], "capture_diagnostics");
        Ok("aec=on".to_string())
    }
    fn capture_packets_sent(&self, capture: CaptureId) -> EngineResult<u64> {
        self.enter("capture_packets_sent")?;
        self.check(capture.0, &[Kind::Capture], "capture_packets_sent");
        Ok(7)
    }

    fn playback_create(&self, hub: Option<HubId>, config_json: &str) -> EngineResult<PlaybackId> {
        self.enter("playback_create")?;
        self.log.push(format!("playback_config {config_json}"));
        match hub {
            Some(hub) => self.check(hub.0, &[Kind::Hub], "playback_create"),
            None if self.state.lock().unwrap().group => {}
            None => {
                return Err(EngineError {
                    status: STATUS_INTERNAL_ERROR,
                    message: "1:1 plays on its hub".to_string(),
                })
            }
        }
        Ok(PlaybackId(self.create(Kind::Playback, String::new())))
    }
    fn playback_destroy(&self, playback: PlaybackId) {
        self.enter_void("playback_destroy");
        {
            let mut state = self.state.lock().unwrap();
            let routed = state
                .routed_senders
                .values()
                .any(|(_, audio)| *audio == Some(playback.0));
            if routed {
                state.violations.push(format!(
                    "playback_destroy #{} still on the router",
                    playback.0
                ));
            }
        }
        self.destroy(playback.0, &[Kind::Playback], "playback_destroy");
    }
    fn playback_set_packet_sink(
        &self,
        playback: PlaybackId,
        _sink: Option<Sink>,
    ) -> EngineResult<()> {
        self.enter("playback_set_packet_sink")?;
        self.check(playback.0, &[Kind::Playback], "playback_set_packet_sink");
        Ok(())
    }
    fn playback_level(&self, playback: PlaybackId) -> EngineResult<f32> {
        self.enter("playback_level")?;
        self.check(playback.0, &[Kind::Playback], "playback_level");
        Ok(self.level(playback.0))
    }
    fn playback_set_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()> {
        self.enter("playback_set_volume")?;
        self.check(playback.0, &[Kind::Playback], "playback_set_volume");
        self.log
            .push(format!("playback_set_volume #{} {volume}", playback.0));
        Ok(())
    }
    fn playback_set_share_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()> {
        self.enter("playback_set_share_volume")?;
        self.check(playback.0, &[Kind::Playback], "playback_set_share_volume");
        self.log.push(format!(
            "playback_set_share_volume #{} {volume}",
            playback.0
        ));
        Ok(())
    }
    fn playback_share_sound(&self, playback: PlaybackId) -> EngineResult<(bool, f32)> {
        self.enter("playback_share_sound")?;
        self.check(playback.0, &[Kind::Playback], "playback_share_sound");
        Ok((
            self.share_sound_arrives
                .load(std::sync::atomic::Ordering::SeqCst),
            0.5,
        ))
    }
    fn playback_stats(&self, playback: PlaybackId) -> EngineResult<PlaybackStats> {
        self.enter("playback_stats")?;
        self.check(playback.0, &[Kind::Playback], "playback_stats");
        Ok(PlaybackStats {
            accepted: playback.0 as u64,
            ..PlaybackStats::default()
        })
    }

    fn scale_bgra(&self, source: Bgra<'_>, target: BgraMut<'_>) -> EngineResult<()> {
        self.enter("scale_bgra")?;
        assert!(source.is_valid() && target.is_valid());
        self.log.push(format!(
            "scale_bgra {}x{}->{}x{}",
            source.width, source.height, target.width, target.height
        ));
        Ok(())
    }
    fn scale_nv12(&self, source: Nv12<'_>, target: Nv12Mut<'_>) -> EngineResult<()> {
        self.enter("scale_nv12")?;
        assert!(source.is_valid() && target.is_valid());
        self.log.push(format!(
            "scale_nv12 {}x{}->{}x{}",
            source.width, source.height, target.width, target.height
        ));
        Ok(())
    }
}

struct LinkState {
    negotiation: RealtimeMediaNegotiationSnapshot,
    published: Vec<RealtimeMediaCapabilitiesV1>,
    path: Option<bool>,
    levels: Vec<f32>,
    group_senders: Option<Vec<[u8; 8]>>,
}

/// The core's side, scripted: the negotiation is whatever the test set; a publish records the
/// passport and answers with it.
pub(crate) struct FakeLink {
    log: Arc<Log>,
    state: Mutex<LinkState>,
    traces: Mutex<Vec<String>>,
}

impl FakeLink {
    pub(crate) fn new(log: Arc<Log>, negotiation: RealtimeMediaNegotiationSnapshot) -> Arc<Self> {
        Arc::new(Self {
            log,
            state: Mutex::new(LinkState {
                negotiation,
                published: Vec::new(),
                path: None,
                levels: Vec::new(),
                group_senders: None,
            }),
            traces: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn set_negotiation(&self, negotiation: RealtimeMediaNegotiationSnapshot) {
        self.state.lock().unwrap().negotiation = negotiation;
    }

    /// Who is in the group call.
    pub(crate) fn set_group_senders(&self, tags: Vec<[u8; 8]>) {
        self.state.lock().unwrap().group_senders = Some(tags);
    }

    pub(crate) fn set_path(&self, path: Option<bool>) {
        self.state.lock().unwrap().path = path;
    }

    pub(crate) fn published(&self) -> Vec<RealtimeMediaCapabilitiesV1> {
        self.state.lock().unwrap().published.clone()
    }

    /// The levels reported to the core.
    pub(crate) fn levels(&self) -> Vec<f32> {
        self.state.lock().unwrap().levels.clone()
    }

    pub(crate) fn traces(&self) -> Vec<String> {
        self.traces.lock().unwrap().clone()
    }
}

impl CallLink for FakeLink {
    fn packet_sink(&self) -> Sink {
        test_sink(7)
    }

    fn wire_inbound(&self, _sink: Sink) -> Result<(), String> {
        self.log.push("wire_inbound on".to_string());
        Ok(())
    }

    fn unwire_inbound(&self) {
        self.log.push("wire_inbound off".to_string());
    }

    fn path_answering(&self) -> Option<bool> {
        self.state.lock().unwrap().path
    }

    fn publish_capabilities(
        &self,
        capabilities: RealtimeMediaCapabilitiesV1,
    ) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        let mut state = self.state.lock().unwrap();
        state.published.push(capabilities);
        Ok(state.negotiation.clone())
    }

    fn negotiation(&self) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        Ok(self.state.lock().unwrap().negotiation.clone())
    }

    fn clear_negotiation(&self) {
        self.log.push("clear_negotiation".to_string());
    }

    fn group_feedback_sink(&self, tag: [u8; 8]) -> Result<Sink, String> {
        Ok(test_sink(100 + usize::from(tag[0])))
    }

    fn group_sender_tags(&self) -> Option<Vec<[u8; 8]>> {
        self.state.lock().unwrap().group_senders.clone()
    }

    fn report_audio_level(&self, level: f32) {
        self.state.lock().unwrap().levels.push(level);
    }

    fn trace(&self, area: &str, line: &str) {
        self.traces.lock().unwrap().push(format!("{area} {line}"));
    }
}

/// Time that moves only when the test says (a worker's sleep moves it too).
pub(crate) struct ManualClock(AtomicI64);

impl ManualClock {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(1_000)))
    }

    pub(crate) fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::AcqRel);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Acquire)
    }
    fn unix_ms(&self) -> i64 {
        1_700_000_000_000 + self.now_ms()
    }
    fn sleep_ms(&self, ms: u64) {
        self.advance(ms as i64);
        std::thread::yield_now();
    }
}

pub(crate) fn stream(
    codec: RealtimeVideoCodec,
    width: u32,
    height: u32,
    bps: u32,
) -> RealtimeVideoStreamV1 {
    RealtimeVideoStreamV1 {
        sender_capabilities_id: "caps".to_string(),
        codec,
        payload_type: 96,
        width,
        height,
        fps: 30,
        target_bitrate_bps: bps,
        reason: String::new(),
    }
}

/// A negotiated call: `None` video = audio only.
pub(crate) fn negotiated(
    video: Option<(Option<RealtimeVideoStreamV1>, Option<RealtimeVideoStreamV1>)>,
) -> RealtimeMediaNegotiationSnapshot {
    let (send, receive) = video.clone().unwrap_or((None, None));
    RealtimeMediaNegotiationSnapshot {
        dialog_key: "dialog".to_string(),
        status: RealtimeMediaNegotiationStatus::Negotiated,
        local_capabilities: None,
        remote_capabilities: None,
        selected: Some(RealtimeMediaSelectionV1 {
            dialog_key: "dialog".to_string(),
            session_id: "session".to_string(),
            max_datagram_bytes: 1000,
            video: video.map(|(send, receive)| RealtimeVideoSelectionV1 {
                streams: send.into_iter().chain(receive).collect(),
                capture_pixel_format: RealtimeVideoPixelFormat::Nv12,
                rtcp_feedback_enabled: true,
            }),
            selected_at_unix_ms: 1,
        }),
        send_video: send,
        receive_video: receive,
        diagnostic: None,
        updated_at_unix_ms: 1,
    }
}

/// The peer has not announced itself yet.
pub(crate) fn waiting() -> RealtimeMediaNegotiationSnapshot {
    RealtimeMediaNegotiationSnapshot {
        status: RealtimeMediaNegotiationStatus::WaitingForRemoteCapabilities,
        selected: None,
        send_video: None,
        receive_video: None,
        ..negotiated(None)
    }
}
