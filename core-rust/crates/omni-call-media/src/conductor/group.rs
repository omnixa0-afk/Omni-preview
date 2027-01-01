//! A group call in the same conductor (docs/decisions/call-media-in-core.md, «Группы»). What we send
//! is one stream for everybody, as in a 1:1 call; what we receive is one set per sender, named by the
//! 8-byte tag its packets carry: its own Call, video receiver and audio stream. The shared speaker
//! plays the mix of them.
//!
//! The router asks for a sender once its media arrives with nobody to take it, and again when its
//! video changes codec. The sets are built one after another on a thread of their own: a receiver takes
//! up to ~0.9 s, and neither the loops nor the worker (our own camera) may wait for twelve of them.

use super::selection::video_codec;
use super::{HubCell, Inner, State};
use crate::codec_health::DecoderCounters;
use crate::config::{playback_config, SessionConfig};
use crate::engine::{PlaybackId, Sink};
use crate::lease::{mark_conductor_thread, CellRole, ReceiverLease, RenderShared, SessionCell};
use crate::native::RouterRequests;
use omni_types::{default_video_payload_type, RealtimeVideoCodec, RealtimeVideoStreamV1};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::thread::JoinHandle;

/// How a group's packets name their sender.
pub type SenderTag = [u8; 8];

/// Senders heard at once: as many as a call takes (`omni_protocol::GROUP_CALL_MAX`).
pub(crate) const MAX_GROUP_SENDERS: usize = 32;

/// Of them, seen at once: a hostile or huge call must not exhaust the decoders.
pub(crate) const MAX_GROUP_VIDEOS: usize = 12;

/// The longest pause between tries of a build that fails.
const RETRY_MAX_MS: i64 = 60_000;

/// How often our level goes to the core: forwarders hold a level for 600 ms, so a few reports fit.
pub(super) const LEVEL_REPORT_MS: i64 = 100;

pub(crate) struct GroupPeer {
    hub: Arc<HubCell>,
    pub(super) receiver: Option<Arc<SessionCell>>,
    /// The video payload type the receiver was built for.
    payload_type: u8,
    audio: Option<PlaybackId>,
    /// Grows with every new receiver of this sender.
    epoch: u64,
    /// The payload type its stream had last, and when to try a missing receiver or audio again: the
    /// router does not ask about a wired sender a second time.
    asked_payload_type: u8,
    retry_at_ms: i64,
    retry_delay_ms: i64,
    render: Arc<RenderShared>,
}

/// Only in a group call.
#[derive(Default)]
pub(crate) struct GroupState {
    pub(super) peers: BTreeMap<SenderTag, GroupPeer>,
    /// Senders to build for, with their latest video payload type (0 = no video yet).
    wanted: BTreeMap<SenderTag, u8>,
    /// Senders who left the call: their sets are let go by the builder too, so never while it
    /// builds for them.
    left: BTreeSet<SenderTag>,
    building: bool,
    pub(super) builder: Option<JoinHandle<()>>,
    pub(super) next_level_at_ms: i64,
}

/// One sender in the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupSender {
    pub tag: SenderTag,
    /// A new number = a new receiver: take a new lease.
    pub epoch: u64,
    pub has_video: bool,
    /// The codec of their picture, while one is being shown.
    pub shown_codec: Option<RealtimeVideoCodec>,
}

/// Who is speaking: smoothed levels, 0..1.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupLevels {
    /// Our microphone (0 while muted).
    pub own: f32,
    pub senders: Vec<(SenderTag, f32)>,
}

pub fn tag_hex(tag: &SenderTag) -> String {
    tag.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The codec a group stream carries by its payload type (H.264 when unknown).
fn codec_of(payload_type: u8) -> RealtimeVideoCodec {
    [RealtimeVideoCodec::Av1, RealtimeVideoCodec::H265]
        .into_iter()
        .find(|codec| default_video_payload_type(*codec) == payload_type)
        .unwrap_or(RealtimeVideoCodec::H264)
}

/// What one pass of the builder has to make for a sender.
struct Plan {
    hub: Option<Arc<HubCell>>,
    receiver: Option<(SessionConfig, u8)>,
    needs_audio: bool,
}

/// What it made; whatever is not installed is let go by the builder itself.
#[derive(Default)]
struct Built {
    hub: Option<Arc<HubCell>>,
    receiver: Option<(Arc<SessionCell>, u8)>,
    audio: Option<PlaybackId>,
}

impl State {
    /// `None`: nothing to do for this sender now.
    fn plan_group_sender(&self, tag: &SenderTag, payload_type: u8) -> Option<Plan> {
        let group = self.group.as_ref()?;
        // Our own format is not agreed yet (a joiner hears the others ~3 s before its media is up):
        // wired now, the sender would stay without video for the whole call, since the router does
        // not ask about a wired sender again. Left alone, its next packet asks.
        let selection = self.last_receiver_selection.as_ref()?;
        if self.stopping {
            return None;
        }
        let peer = group.peers.get(tag);
        if peer.is_none() && group.peers.len() >= MAX_GROUP_SENDERS {
            return None;
        }
        let stream = selection
            .selection
            .video
            .as_ref()
            .and(selection.receive.as_ref());
        let fits = peer.is_some_and(|peer| {
            peer.receiver.is_some() && (payload_type == 0 || peer.payload_type == payload_type)
        });
        // The rest are heard without a picture until somebody's receiver is let go.
        let has_room = peer.is_some_and(|peer| peer.receiver.is_some()) || group.has_video_room();
        let receiver = stream.filter(|_| !fits && has_room).map(|stream| {
            // No video from them yet: what the core agreed to start with, H.264 where we decode it
            // (the router takes a sender's first video for H.264 and asks again for any other).
            let payload_type = if payload_type == 0 {
                default_video_payload_type(stream.codec)
            } else {
                payload_type
            };
            // Each sender picks its own codec: the receiver is built for what its stream carries.
            let stream = RealtimeVideoStreamV1 {
                codec: codec_of(payload_type),
                payload_type,
                ..stream.clone()
            };
            (self.receiver_config(&stream), payload_type)
        });
        Some(Plan {
            hub: peer.map(|peer| peer.hub.clone()),
            receiver,
            needs_audio: peer.is_none_or(|peer| peer.audio.is_none()),
        })
    }
}

impl Inner {
    /// The senders the router asked for.
    pub(super) fn want_group_senders(self: &Arc<Self>, requests: &RouterRequests) {
        let count = (requests.group_sender_count as usize).min(requests.group_sender_tags.len());
        if count == 0 {
            return;
        }
        {
            let mut state = self.lock();
            if state.last_receiver_selection.is_none() {
                return;
            }
            let Some(group) = state.group.as_mut() else {
                return;
            };
            for index in 0..count {
                let tag = requests.group_sender_tags[index];
                let payload_type = requests.group_sender_video_pt[index];
                if let Some(peer) = group.peers.get_mut(&tag) {
                    if payload_type != 0 {
                        peer.asked_payload_type = payload_type;
                    }
                } else if group.peers.len() >= MAX_GROUP_SENDERS {
                    // The router asks with every packet of theirs: no builder for a refusal.
                    continue;
                }
                group.wanted.insert(tag, payload_type);
            }
        }
        self.start_group_builder();
    }

    /// A sender left without a receiver or its sound, or with a receiver for another codec than it
    /// sends (a build that failed), is tried again, with a growing pause. The set of one who left the
    /// call is let go.
    pub(super) fn retry_group_senders(self: &Arc<Self>, now: i64) {
        if self.lock().group.is_none() {
            return;
        }
        let in_call = self.link.group_sender_tags();
        {
            let mut state = self.lock();
            let has_video = state
                .last_receiver_selection
                .as_ref()
                .is_some_and(|selection| {
                    selection.selection.video.is_some() && selection.receive.is_some()
                });
            let Some(group) = state.group.as_mut() else {
                return;
            };
            if let Some(in_call) = in_call {
                let left = group
                    .peers
                    .keys()
                    .filter(|tag| !in_call.contains(*tag))
                    .copied();
                group.left = left.collect();
            }
            let has_video_room = group.has_video_room();
            for (tag, peer) in &mut group.peers {
                let no_picture = match peer.receiver {
                    None => has_video_room,
                    Some(_) => {
                        !matches!(peer.asked_payload_type, 0)
                            && peer.asked_payload_type != peer.payload_type
                    }
                };
                let missing = peer.audio.is_none() || (has_video && no_picture);
                if !missing {
                    peer.retry_delay_ms = self.timings.monitor_ms.max(1);
                    peer.retry_at_ms = 0;
                } else if now >= peer.retry_at_ms {
                    peer.retry_at_ms = now + peer.retry_delay_ms;
                    peer.retry_delay_ms = (peer.retry_delay_ms * 2).min(RETRY_MAX_MS);
                    group.wanted.entry(*tag).or_insert(peer.asked_payload_type);
                }
            }
        }
        self.start_group_builder();
    }

    fn start_group_builder(self: &Arc<Self>) {
        let mut state = self.lock();
        let stopping = state.stopping;
        let Some(group) = state.group.as_mut() else {
            return;
        };
        if stopping || group.building || (group.wanted.is_empty() && group.left.is_empty()) {
            return;
        }
        group.building = true;
        let inner = self.clone();
        // An earlier builder is done with its work: `building` was false.
        group.builder = Some(
            std::thread::Builder::new()
                .name("omni-call-media-group".to_string())
                .spawn(move || {
                    mark_conductor_thread();
                    inner.run_group_builder();
                })
                .expect("spawn the group builder"),
        );
    }

    fn run_group_builder(self: &Arc<Self>) {
        loop {
            let (left, next) = {
                let mut state = self.lock();
                let stopping = state.stopping;
                let Some(group) = state.group.as_mut() else {
                    return;
                };
                if stopping {
                    group.wanted.clear();
                    group.left.clear();
                }
                let left = group.left.pop_first();
                let next = if left.is_none() {
                    group.wanted.pop_first()
                } else {
                    None
                };
                group.building = left.is_some() || next.is_some();
                (left, next)
            };
            match (left, next) {
                (Some(tag), _) => self.let_group_sender_go(tag),
                (None, Some((tag, payload_type))) => self.wire_group_sender(tag, payload_type),
                (None, None) => return,
            }
        }
    }

    /// The set of a sender who left the call. If they come back, their media asks for a new one.
    fn let_group_sender_go(self: &Arc<Self>, tag: SenderTag) {
        let ops = self.ops();
        let (router, peer) = {
            let mut state = self.lock();
            if state.stopping {
                return; // the stop lets go of everything itself
            }
            let router = state.router;
            let Some(group) = state.group.as_mut() else {
                return;
            };
            group.wanted.remove(&tag);
            let Some(peer) = group.peers.remove(&tag) else {
                return;
            };
            (router, peer)
        };
        if let Some(router) = router {
            self.detach_group_sender(router, tag, peer.receiver.as_ref());
        }
        drop(ops);
        self.link.trace(
            "media/group-sender-left",
            &format!("sender={}", tag_hex(&tag)),
        );
        if let Some(audio) = peer.let_go(self.retire_timeout()) {
            self.engine.playback_destroy(audio);
        }
        self.changed();
    }

    fn wire_group_sender(self: &Arc<Self>, tag: SenderTag, payload_type: u8) {
        let Some(plan) = self.lock().plan_group_sender(&tag, payload_type) else {
            return;
        };
        let name = tag_hex(&tag);
        let mut built = Built::default();
        if let Err(error) = self.build_group_sender(tag, plan, &mut built) {
            self.record_error(format!("Group sender {name}: {error}"));
        }
        let replaced = self.install_group_sender(tag, payload_type, &mut built);
        // Not installed: ours to let go. A session goes before the Call it was made on.
        drop(built.receiver.take());
        if let Some(audio) = built.audio.take() {
            self.engine.playback_destroy(audio);
        }
        if let Some(hub) = built.hub.take() {
            hub.destroy();
        }
        if let Some(replaced) = replaced {
            self.link.trace(
                "media/group-receiver",
                &format!("sender={name} pt={payload_type}: receiver rebuilt"),
            );
            // The router let it go when it took the new one; a draw may still be inside.
            replaced.retire(self.retire_timeout(), &|| self.is_stopping());
        }
        self.changed();
    }

    /// Makes what the plan asks for. An error leaves `built` with what was made before it: sound
    /// without video is still sound.
    fn build_group_sender(
        &self,
        tag: SenderTag,
        plan: Plan,
        built: &mut Built,
    ) -> Result<(), String> {
        if plan.receiver.is_none() && !plan.needs_audio {
            return Ok(());
        }
        let sink: Sink = self.link.group_feedback_sink(tag)?;
        let hub = match plan.hub {
            Some(hub) => hub,
            None => {
                let id = self
                    .engine
                    .hub_create()
                    .map_err(|error| error.to_string())?;
                let hub = Arc::new(HubCell::new(self.engine.clone(), id));
                built.hub = Some(hub.clone());
                hub
            }
        };
        if plan.needs_audio {
            // No sound from them is no reason for no picture.
            match hub.with(|hub| {
                self.engine
                    .playback_create(Some(hub), &playback_config(false, None))
            }) {
                Ok(audio) => {
                    built.audio = Some(audio);
                    // Its reports go back to the sender; without them it still plays.
                    if let Err(error) = self.engine.playback_set_packet_sink(audio, Some(sink)) {
                        self.record_error(format!(
                            "Group sender {}: audio sink: {error}",
                            tag_hex(&tag)
                        ));
                    }
                }
                Err(error) => {
                    self.record_error(format!("Group sender {}: audio: {error}", tag_hex(&tag)));
                }
            }
        }
        if let Some((config, payload_type)) = plan.receiver {
            let id = hub
                .with(|hub| self.engine.session_create(hub, &config.to_json()))
                .map_err(|error| format!("video: {error}"))?;
            let cell = SessionCell::new(
                self.engine.clone(),
                self.clock.clone(),
                id,
                CellRole::Receiver,
            );
            // Without its RTCP the sender stays on the lowest rate and no keyframe is ever asked for
            // (docs/bugs/group-call-joiner-saw-no-video.md).
            cell.attach_sink(sink)
                .map_err(|error| format!("video sink: {error}"))?;
            built.receiver = Some((cell, payload_type));
        }
        Ok(())
    }

    /// Hands what was built to the router and the state; gives back the receiver it replaced. What
    /// stays in `built` was not taken.
    fn install_group_sender(
        &self,
        tag: SenderTag,
        asked: u8,
        built: &mut Built,
    ) -> Option<Arc<SessionCell>> {
        if built.receiver.is_none() && built.audio.is_none() {
            return None;
        }
        let _ops = self.ops();
        let (router, receiver, audio) = {
            let state = self.lock();
            let router = state.router.filter(|_| !state.stopping)?;
            let peer = state.group.as_ref()?.peers.get(&tag);
            let receiver = built
                .receiver
                .as_ref()
                .map(|(cell, _)| cell.id())
                .or_else(|| peer.and_then(|peer| peer.receiver.as_ref().map(|cell| cell.id())));
            let audio = built.audio.or_else(|| peer.and_then(|peer| peer.audio));
            (router, receiver, audio)
        };
        if let Err(error) = self
            .engine
            .router_set_group_sender(router, tag, receiver, audio)
        {
            // Refused: the router keeps what it had, and so do we.
            self.lock().diag.last_error =
                format!("Group sender {} not wired: {error}", tag_hex(&tag));
            return None;
        }
        let mut state = self.lock();
        if state.stopping {
            // A stop came in while the router took it: undo before letting go.
            drop(state);
            self.detach_group_sender(router, tag, built.receiver.as_ref().map(|(cell, _)| cell));
            return None;
        }
        // Still under the ops lock: set_share_volume either reaches this one or is already here.
        if let (Some(audio), Some(volume)) = (built.audio, state.intent.share_volume) {
            drop(state);
            self.apply_share_volume(audio, volume);
            state = self.lock();
        }
        let group = state.group.as_mut()?;
        let peer = match group.peers.entry(tag) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => entry.insert(GroupPeer {
                hub: built.hub.take()?,
                receiver: None,
                payload_type: 0,
                audio: None,
                epoch: 0,
                asked_payload_type: asked,
                retry_at_ms: 0,
                retry_delay_ms: self.timings.monitor_ms.max(1),
                render: Arc::new(RenderShared::new()),
            }),
        };
        if let Some(audio) = built.audio.take() {
            peer.audio = Some(audio);
        }
        let (cell, payload_type) = built.receiver.take()?;
        peer.payload_type = payload_type;
        peer.epoch += 1;
        peer.receiver.replace(cell)
    }

    fn detach_group_sender(
        &self,
        router: crate::engine::RouterId,
        tag: SenderTag,
        cell: Option<&Arc<SessionCell>>,
    ) {
        if let Err(error) = self.engine.router_set_group_sender(router, tag, None, None) {
            self.detach_refused("group sender", cell, &error.to_string());
        }
    }

    /// A sender's receiver with a thread stuck in it: given up like a 1:1 one, and a new one built at
    /// once (the router does not ask about a wired sender again). True when one was given up.
    pub(super) fn give_up_stuck_group_receiver(self: &Arc<Self>, now: i64) -> bool {
        self.stuck_group_receiver_given_up(now).is_some()
    }

    fn stuck_group_receiver_given_up(self: &Arc<Self>, now: i64) -> Option<()> {
        let limit = self.timings.stuck_receiver_ms;
        let stuck = {
            let state = self.lock();
            state.group.as_ref()?.peers.iter().find_map(|(tag, peer)| {
                let receiver = peer.receiver.as_ref()?;
                let started = receiver.call_started_at_ms();
                (started != 0 && now - started >= limit && !receiver.is_abandoned())
                    .then(|| (*tag, receiver.clone()))
            })
        };
        let (tag, receiver) = stuck?;
        receiver.abandon();
        let name = tag_hex(&tag);
        let ops = self.ops();
        let (cell, router, audio) = {
            let mut state = self.lock();
            let router = state.router;
            let group = state.group.as_mut()?;
            let peer = group.peers.get_mut(&tag)?;
            if !peer
                .receiver
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &receiver))
            {
                return None;
            }
            peer.epoch += 1;
            let taken = (peer.receiver.take(), router, peer.audio);
            group.wanted.insert(tag, peer.payload_type);
            taken
        };
        if let Some(router) = router {
            if let Err(error) = self
                .engine
                .router_set_group_sender(router, tag, None, audio)
            {
                self.detach_refused("group receiver", None, &error.to_string());
            }
        }
        drop(ops);
        drop((cell, receiver));
        self.link.trace(
            "media/receiver-stuck",
            &format!("dialog={} sender={name}", self.dialog_key),
        );
        self.start_group_builder();
        self.changed();
        Some(())
    }

    /// How each sender's video arrives, once a second. True when a decoder among them hung and its
    /// codec was struck.
    pub(super) fn judge_group_receivers(&self) -> bool {
        let receivers: Vec<(SenderTag, RealtimeVideoCodec, Arc<SessionCell>)> = {
            let state = self.lock();
            let Some(group) = state.group.as_ref() else {
                return false;
            };
            group
                .peers
                .iter()
                .filter_map(|(tag, peer)| {
                    Some((*tag, codec_of(peer.payload_type), peer.receiver.clone()?))
                })
                .collect()
        };
        let mut struck = false;
        for (tag, codec, receiver) in receivers {
            let Some(json) = receiver.diagnostics_json() else {
                continue;
            };
            let whose = format!("sender={} ", tag_hex(&tag));
            self.trace_receive(&whose, &json);
            let hangs = DecoderCounters::from_diagnostics_json(&json).hangs;
            // Its own statement: the note below takes the state lock again.
            let news = self.lock().codec_health.observe_decoder_hangs(codec, hangs);
            if news {
                self.note_hung_decoder(&whose, codec);
                struck = true;
            }
        }
        struck
    }

    /// Our level to the core, for active-speaker forwarding: it rides our frames and decides whether
    /// forwarders pass us once more people talk than they carry. 0 while muted.
    pub(super) fn report_group_level(&self, now: i64) {
        {
            let mut state = self.lock();
            let Some(group) = state.group.as_mut() else {
                return;
            };
            if now < group.next_level_at_ms {
                return;
            }
            group.next_level_at_ms = now + LEVEL_REPORT_MS;
        }
        if let Some(_ops) = self.try_ops() {
            self.link.report_audio_level(self.own_level());
        }
    }

    /// Under the ops lock: a microphone is destroyed only after a pass through it.
    fn own_level(&self) -> f32 {
        let capture = {
            let state = self.lock();
            state.capture.filter(|_| !state.intent.muted)
        };
        capture
            .and_then(|capture| self.engine.capture_level(capture).ok())
            .unwrap_or(0.0)
    }

    /// `None`: no group call, or the router is being changed (the caller keeps its last reading).
    pub(super) fn group_levels(&self) -> Option<GroupLevels> {
        let _ops = self.try_ops()?;
        let audio: Vec<(SenderTag, PlaybackId)> = {
            let state = self.lock();
            state.group.as_ref()?.audio().collect()
        };
        Some(GroupLevels {
            own: self.own_level(),
            senders: audio
                .into_iter()
                .map(|(tag, audio)| (tag, self.engine.playback_level(audio).unwrap_or(0.0)))
                .collect(),
        })
    }

    pub(super) fn group_receiver_lease(&self, tag: &SenderTag) -> Option<ReceiverLease> {
        let state = self.lock();
        if state.stopping {
            return None;
        }
        let peer = state.group.as_ref()?.peers.get(tag)?;
        Some(ReceiverLease::new(
            peer.receiver.clone()?,
            peer.render.clone(),
        ))
    }
}

impl GroupState {
    fn has_video_room(&self) -> bool {
        self.peers
            .values()
            .filter(|peer| peer.receiver.is_some())
            .count()
            < MAX_GROUP_VIDEOS
    }

    pub(super) fn senders(&self, now: i64, stale_ms: i64) -> Vec<GroupSender> {
        self.peers
            .iter()
            .map(|(tag, peer)| GroupSender {
                tag: *tag,
                epoch: peer.epoch,
                has_video: peer.receiver.is_some(),
                shown_codec: peer
                    .shown(now, stale_ms)
                    .then(|| codec_of(peer.payload_type)),
            })
            .collect()
    }

    /// Each sender's own audio stream.
    pub(super) fn audio(&self) -> impl Iterator<Item = (SenderTag, PlaybackId)> + '_ {
        self.peers
            .iter()
            .filter_map(|(tag, peer)| Some((*tag, peer.audio?)))
    }

    /// Did any sender's picture reach the screen within `stale_ms`?
    pub(super) fn video_seen(&self, now: i64, stale_ms: i64) -> bool {
        self.peers.values().any(|peer| peer.shown(now, stale_ms))
    }

    pub(super) fn describe(&self) -> String {
        self.peers
            .iter()
            .map(|(tag, peer)| {
                let video = match &peer.receiver {
                    Some(_) => video_codec(codec_of(peer.payload_type)).name(),
                    None => "none",
                };
                format!(
                    "\ngroup_recv[{}] video={video} audio={}",
                    tag_hex(tag),
                    peer.audio.is_some()
                )
            })
            .collect()
    }
}

impl GroupPeer {
    fn shown(&self, now: i64, stale_ms: i64) -> bool {
        self.render.seen() && now - self.render.last_frame_at_ms() < stale_ms
    }
}

/// A sender's set at the call's end or their own, once the router has let go of it.
impl GroupPeer {
    /// Before the loops are waited for: a thread at the session's gate gives up and returns.
    pub(super) fn mark_retired(&self) {
        if let Some(receiver) = &self.receiver {
            receiver.mark_retired();
        }
    }

    /// The audio streams go last, with the microphone (a level may be in the reading).
    pub(super) fn let_go(self, retire: std::time::Duration) -> Option<PlaybackId> {
        self.hub.destroy();
        if let Some(receiver) = self.receiver {
            receiver.retire(retire, &|| false);
        }
        self.audio
    }
}
