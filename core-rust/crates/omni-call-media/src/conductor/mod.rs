//! The conductor of one call's media, 1:1 or group (docs/decisions/call-media-in-core.md). Ported from
//! the Windows shell's `CallVideoService`. What a group adds is in `group.rs`.
//!
//! It owns the router, the call's hub, the microphone, the speaker and the video sessions; it runs
//! the loops the shell ran (router service 10 ms, ABR and path state 50 ms, negotiation monitor
//! 1 s, capability publish 2 s doubling to 60 s until negotiated) on one thread of its own, and
//! does the blocking work (session builds of up to ~0.9 s, sender reconfiguration) on a worker
//! and on per-build threads. None of it runs on a thread the core delivers packets on, and no
//! blocking module call runs under the state lock the loops and the frame path need.
//!
//! The shell is never called. It reads [`MediaSnapshot`] (what video source is wanted, whether
//! the path is down, …), answers with commands, pushes frames through a [`SenderLease`] and draws
//! through a [`ReceiverLease`].

pub mod group;
mod loops;
mod media;
pub(crate) mod selection;
pub(crate) mod share_sound;
mod sound;

use crate::codec_health::CodecHealth;
use crate::engine::{CaptureId, EngineError, HubId, MediaEngine, PlaybackId, RouterId};
use crate::lease::{
    enter_state_lock, leave_state_lock, mark_conductor_thread, InlineDestroy, ReceiverLease,
    RenderShared, SendControl, SenderLease, SessionCell,
};
use crate::link::{CallLink, Clock};
use crate::passport::{
    build_resolution_options, can_capture_video, screen_share_start_resolution, CallPreferences,
    PlatformFacts, Resolution, DEFAULT_PREFERRED_CAPTURE_HEIGHT, DEFAULT_PREFERRED_CAPTURE_WIDTH,
    DEFAULT_TARGET_FPS,
};
use omni_types::{RealtimeVideoCodec, RealtimeVideoPixelFormat, RealtimeVideoStreamV1};
use selection::LocalSelection;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{JoinHandle, ThreadId};
use std::time::Duration;

/// The shell's `DefaultTargetBitrateBps`: the video targets before a selection.
const DEFAULT_TARGET_BITRATE_BPS: u32 = 4_000_000;

/// The conductor's clocks. Defaults are the Windows shell's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timings {
    /// Router service: build what the router asked for.
    pub router_ms: i64,
    /// ABR and path state.
    pub abr_ms: i64,
    /// Negotiation monitor and codec health.
    pub monitor_ms: i64,
    /// First capability re-publish; doubles up to `publish_max_ms` until negotiated.
    pub publish_first_ms: i64,
    pub publish_max_ms: i64,
    /// How long a start waits for the peer's capabilities, polling every `negotiation_poll_ms`.
    pub negotiation_wait_ms: i64,
    pub negotiation_poll_ms: i64,
    /// A call into a receiver this long never comes back: the receiver is given up.
    pub stuck_receiver_ms: i64,
    /// How long a session being let go may stay busy before it is abandoned.
    pub retire_gate_ms: u64,
    /// A path down at least this long gets a keyframe when it is back.
    pub keyframe_after_path_down_ms: i64,
    /// The person is told the path is lost, and that it is back, once it has held this long: a path
    /// that drops out for a moment several times a second would only make the words flicker.
    pub path_lost_after_ms: i64,
    /// Remote video counts as present this long after its last frame (unless the path is down).
    pub remote_video_stale_ms: i64,
    /// A microphone that delivered only digital zeros this long is reported silent.
    pub silent_microphone_ms: i64,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            router_ms: 10,
            abr_ms: 50,
            monitor_ms: 1_000,
            // Backs off: the peer's capabilities arrive when the peer is ready, and hammering the
            // publish neither hurries that nor reports anything new (a pair that could not
            // negotiate once produced 344 publishes in a few minutes).
            publish_first_ms: 2_000,
            publish_max_ms: 60_000,
            negotiation_wait_ms: 5_000,
            negotiation_poll_ms: 100,
            // A draw takes milliseconds; one stuck this long never returns.
            stuck_receiver_ms: 3_000,
            retire_gate_ms: 3_000,
            // What the receiver lost before the call was told (up to a second) is older than NACK
            // can bring back; shorter gaps are left to NACK and the receiver's own PLI.
            keyframe_after_path_down_ms: 1_000,
            path_lost_after_ms: 1_000,
            remote_video_stale_ms: 2_000,
            silent_microphone_ms: 6_000,
        }
    }
}

/// How the conductor runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct StartOptions {
    pub timings: Timings,
    /// No loop thread: the owner calls `drive` (tests drive it on a manual clock).
    pub(crate) manual_drive: bool,
}

impl StartOptions {
    #[cfg(test)]
    pub(crate) fn manual(timings: Timings) -> Self {
        Self {
            timings,
            manual_drive: true,
        }
    }
}

/// What this side sends and plays. In a remote-control session no microphone is ever opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CallSound {
    /// The microphone, and the peer's voice.
    #[default]
    Voice,
    /// The controlled computer: what it plays goes out.
    SendsComputerSound,
    /// The controlling side: nothing goes out, the other computer's sound is played.
    PlaysComputerSound,
}

/// What the call starts with.
#[derive(Clone, Debug, Default)]
pub struct CallSetup {
    pub dialog_key: String,
    /// A group call: one stream out for everybody, one set of receivers per sender.
    pub group: bool,
    pub preferences: CallPreferences,
    pub facts: PlatformFacts,
    /// A mic switched off while the call was still ringing: it opens muted.
    pub start_muted: bool,
    pub sound: CallSound,
    /// A remote-control session: the camera is not offered.
    pub camera_not_needed: bool,
    /// The devices picked in Settings (`None` = the system's default). Read when the capture or
    /// the playback is built, so a change applies to the next one.
    pub microphone_id: Option<String>,
    pub speaker_id: Option<String>,
}

/// What the person asked to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoWant {
    /// Nothing: camera off and no share.
    None,
    /// The camera (stops a running share: one video source).
    Camera,
    /// The screen of this size; `requested` = a size picked for it (else the last picked one if
    /// this screen has it, else its own size up to 1440p).
    Screen {
        source: Resolution,
        requested: Option<Resolution>,
    },
    /// End the share and go back to the camera state from before it.
    StopScreenShare,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoSourceKind {
    Camera,
    Screen,
}

/// The source the shell should run now, and in what format. Answer with
/// `video_source_started(generation, …)` or `video_source_failed(generation, …)`; every new
/// generation wants an answer again (a rebuilt sender), even with the same format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSourceRequest {
    pub kind: VideoSourceKind,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pixel_format: RealtimeVideoPixelFormat,
    pub generation: u64,
}

/// Why the call went on without something the person asked for; the shell words it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DegradeKey {
    /// "The camera is unavailable — the call goes on with sound."
    CameraUnavailable,
    /// "Screen sharing is unavailable — the call goes on with sound."
    ScreenShareUnavailable,
    /// "The microphone could not be muted, so it was closed." Muting failed in the module: the
    /// microphone is shut instead of left sending while the snapshot says "muted".
    MicrophoneClosed,
}

/// The ABR's current target for what we send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SendTarget {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
}

/// What the call screen shows, read whenever `change` moves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub change: u64,
    pub running: bool,
    /// Every path to the peer is silent: the picture is frozen by the network, not the sender.
    pub path_down: bool,
    /// The same for the person's eyes: `path_down` that has held for `path_lost_after_ms`.
    pub path_lost: bool,
    /// A remote frame was shown lately (or the path is down and the last one stays).
    pub remote_video_present: bool,
    pub wanted_video_source: Option<VideoSourceRequest>,
    /// The wanted source answered "started".
    pub local_video_active: bool,
    pub camera_requested: bool,
    pub screen_share_requested: bool,
    pub share_sound: share_sound::ShareSound,
    /// Someone's screen share is coming in with sound: there is something to turn down.
    pub share_sound_arrives: bool,
    pub muted: bool,
    /// The microphone hears only digital zeros (a virtual or hardware-muted device).
    pub microphone_silent: bool,
    /// The codec hardware failed in this call: prove it again after the call.
    pub hardware_fault: bool,
    pub degrade: Option<DegradeKey>,
    /// Move when the sender / receiver is replaced: the shell takes a new lease.
    pub sender_epoch: u64,
    pub receiver_epoch: u64,
    pub send_target: SendTarget,
    /// The encoder that runs, by its own name; `None` before the first reading.
    pub encoder: Option<String>,
    /// A group call's senders we have a set for; empty in a 1:1 call.
    pub group_senders: Vec<group::GroupSender>,
    pub diagnostics: String,
}

/// Why the call's media could not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartError {
    Module(EngineError),
    Link(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Module(error) => write!(f, "native media router unavailable: {error}"),
            Self::Link(error) => write!(f, "inbound media could not be wired: {error}"),
        }
    }
}

impl std::error::Error for StartError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreferenceError {
    /// The camera cannot serve the picked size and frame rate.
    CameraCannotServe,
}

/// The call's hub, guarded: a session may be in the making on it while the call ends, and the
/// hub's destroy waits for that (the shell's `CallHub.With`). The module keeps the Call itself
/// alive until the last thing made on it is gone.
///
/// The network state is a wish, not a call: the loop records it and goes on, and it is applied by
/// whoever has the hub — at once when it is free, else by the create holding it as it lets go. A
/// create takes ~0.9 s, and the ABR and router service must never wait for one.
pub(crate) struct HubCell {
    engine: Arc<dyn MediaEngine>,
    id: Mutex<Option<HubId>>,
    /// What the path says (NETWORK_*).
    wanted_network: AtomicU8,
    /// What the Call was last told. A Call starts with its network up.
    applied_network: AtomicU8,
}

const NETWORK_UNKNOWN: u8 = 0;
const NETWORK_UP: u8 = 1;
const NETWORK_DOWN: u8 = 2;

fn network_code(up: bool) -> u8 {
    if up {
        NETWORK_UP
    } else {
        NETWORK_DOWN
    }
}

impl HubCell {
    fn new(engine: Arc<dyn MediaEngine>, id: HubId) -> Self {
        Self {
            engine,
            id: Mutex::new(Some(id)),
            wanted_network: AtomicU8::new(NETWORK_UNKNOWN),
            applied_network: AtomicU8::new(NETWORK_UP),
        }
    }

    fn with<R>(
        &self,
        use_hub: impl FnOnce(HubId) -> crate::engine::EngineResult<R>,
    ) -> crate::engine::EngineResult<R> {
        let hub = self.id.lock().unwrap_or_else(PoisonError::into_inner);
        let result = match *hub {
            Some(id) => use_hub(id),
            None => Err(EngineError {
                status: crate::native::STATUS_INVALID_ARGUMENT,
                message: "the call's hub is gone".to_string(),
            }),
        };
        let _ = self.apply_network(&hub);
        drop(hub);
        // A wish recorded between our apply and the unlock found the hub busy: ours to apply.
        if self.network_pending() {
            let _ = self.try_apply_network();
        }
        result
    }

    /// Record the path's state and apply it if the hub is free. Never waits.
    fn want_network(&self, up: bool) -> Result<(), EngineError> {
        self.wanted_network
            .store(network_code(up), Ordering::SeqCst);
        self.try_apply_network()
    }

    /// The state the Call has, as far as we told it.
    fn network_applied(&self) -> Option<bool> {
        match self.applied_network.load(Ordering::SeqCst) {
            NETWORK_UP => Some(true),
            NETWORK_DOWN => Some(false),
            _ => None,
        }
    }

    fn network_pending(&self) -> bool {
        let wanted = self.wanted_network.load(Ordering::SeqCst);
        wanted != NETWORK_UNKNOWN && wanted != self.applied_network.load(Ordering::SeqCst)
    }

    fn try_apply_network(&self) -> Result<(), EngineError> {
        let hub = match self.id.try_lock() {
            Ok(hub) => hub,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            // Busy: the holder applies it as it lets go.
            Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
        };
        self.apply_network(&hub)
    }

    fn apply_network(&self, hub: &Option<HubId>) -> Result<(), EngineError> {
        let wanted = self.wanted_network.load(Ordering::SeqCst);
        if wanted == NETWORK_UNKNOWN || wanted == self.applied_network.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(id) = *hub else {
            return Ok(());
        };
        // A refusal leaves the applied state as it was: the next tick asks again.
        self.engine.hub_set_network_up(id, wanted == NETWORK_UP)?;
        self.applied_network.store(wanted, Ordering::SeqCst);
        Ok(())
    }

    fn destroy(&self) {
        let mut hub = self.id.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(id) = hub.take() {
            self.engine.hub_destroy(id);
        }
    }
}

/// A receiver being built off the loop thread. Until it is installed the build owns the session
/// and destroys it if the stop or a renegotiation wins.
pub(crate) struct ReceiverBuild {
    stopped: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// The shell's ABR and format targets for our direction.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VideoTargets {
    capture_width: u32,
    capture_height: u32,
    fps: u32,
    bitrate_bps: u32,
    negotiated_width: u32,
    negotiated_height: u32,
    negotiated_fps: u32,
    negotiated_bitrate_bps: u32,
    last_abr_bitrate_bps: u32,
    adaptive_bitrate_bps: u32,
    adaptive_fps: u32,
}

impl Default for VideoTargets {
    fn default() -> Self {
        Self {
            capture_width: DEFAULT_PREFERRED_CAPTURE_WIDTH,
            capture_height: DEFAULT_PREFERRED_CAPTURE_HEIGHT,
            fps: DEFAULT_TARGET_FPS,
            bitrate_bps: DEFAULT_TARGET_BITRATE_BPS,
            negotiated_width: DEFAULT_PREFERRED_CAPTURE_WIDTH,
            negotiated_height: DEFAULT_PREFERRED_CAPTURE_HEIGHT,
            negotiated_fps: DEFAULT_TARGET_FPS,
            negotiated_bitrate_bps: DEFAULT_TARGET_BITRATE_BPS,
            last_abr_bitrate_bps: 0,
            adaptive_bitrate_bps: DEFAULT_TARGET_BITRATE_BPS,
            adaptive_fps: DEFAULT_TARGET_FPS,
        }
    }
}

/// What the person asked for in this call. A call starts audio-only: a camera switched on in the
/// last call must not open by itself in this one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Intent {
    muted: bool,
    camera_requested: bool,
    screen_requested: bool,
    screen_camera_was_requested: bool,
    screen_resolution: Option<Resolution>,
    picked_screen_resolution: Option<Resolution>,
    sound: CallSound,
    camera_not_needed: bool,
    microphone_id: Option<String>,
    speaker_id: Option<String>,
    /// How loud this side plays the call: 0 to 1; `None` = as it comes.
    playback_volume: Option<f32>,
    /// Our screen share goes with the computer's sound.
    share_sound: bool,
    /// How loud the others' shares are here, as `playback_volume`.
    share_volume: Option<f32>,
}

#[derive(Clone, Debug)]
pub(crate) struct Diagnostics {
    negotiation: String,
    native: String,
    codec: String,
    capture: String,
    audio_capture: String,
    audio_playback: String,
    adaptive: String,
    passport: String,
    last_error: String,
}

impl Default for Diagnostics {
    fn default() -> Self {
        let none = || "none".to_string();
        Self {
            negotiation: none(),
            native: none(),
            codec: none(),
            capture: none(),
            audio_capture: none(),
            audio_playback: none(),
            adaptive: "stable".to_string(),
            passport: none(),
            last_error: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Startup {
    /// Announce ourselves and take the selection if the peer is already there.
    Publish,
    /// Poll for the peer's capabilities until the deadline.
    Waiting {
        deadline: i64,
        next_poll: i64,
    },
    Done,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Schedule {
    next_router: i64,
    next_abr: i64,
    next_monitor: i64,
    next_publish: Option<i64>,
    publish_delay_ms: i64,
    startup: Startup,
}

pub(crate) struct State {
    stopping: bool,
    wired: bool,
    router: Option<RouterId>,
    hub: Option<Arc<HubCell>>,
    sender: Option<Arc<SessionCell>>,
    receiver: Option<Arc<SessionCell>>,
    capture: Option<CaptureId>,
    /// Our screen share's sound, beside the microphone.
    share_capture: Option<CaptureId>,
    share_sound: share_sound::ShareSound,
    /// Someone's screen share is coming in with sound.
    share_sound_arrives: bool,
    playback: Option<PlaybackId>,
    receiver_build: Option<ReceiverBuild>,
    /// Stale receivers being let go off the caller's thread.
    retiring: Vec<JoinHandle<()>>,
    /// `Some` in a group call.
    group: Option<group::GroupState>,
    sound: sound::SoundReading,
    encoder: Option<String>,
    sender_epoch: u64,
    receiver_epoch: u64,

    session_id: String,
    active_selection_signature: Option<String>,
    active_local_selection: Option<LocalSelection>,
    last_receiver_selection: Option<LocalSelection>,
    active_receiver_signature: Option<String>,
    active_send: Option<RealtimeVideoStreamV1>,
    active_receive: Option<RealtimeVideoStreamV1>,
    send_codec: Option<RealtimeVideoCodec>,
    negotiated_max_datagram: u32,
    codec_health: CodecHealth,
    rtcp_feedback: bool,
    pixel_format: RealtimeVideoPixelFormat,
    video: VideoTargets,

    path_down: bool,
    path_changed_ms: i64,
    path_lost: bool,
    measured_rtt_us: i64,

    intent: Intent,
    preferences: CallPreferences,
    facts: PlatformFacts,

    wanted_source: Option<VideoSourceRequest>,
    source_generation: u64,
    local_video_active: bool,
    degrade: Option<DegradeKey>,
    diag: Diagnostics,
    remote_video_present: bool,
    microphone_silent: bool,
    hardware_fault: bool,

    schedule: Schedule,
    /// The speaker: built on the worker, retried with a growing pause while there is none.
    playback_job_posted: bool,
    playback_retry_at_ms: i64,
    playback_retry_delay_ms: i64,
    /// A sender (re)build that failed: the monitor tries that selection again only after a pause
    /// that grows (each try opens and closes the microphone). A new selection is tried at once.
    rebuild_failed_signature: Option<String>,
    rebuild_retry_at_ms: i64,
    rebuild_retry_delay_ms: i64,
    /// The hub refused the path's state: traced once per change, retried quietly.
    network_refused: bool,
    /// The microphone was closed because it could not be muted; unmuting opens a new one.
    microphone_closed: bool,
    /// An unmute waits for a new microphone (`Job::ReopenMicrophone`).
    microphone_reopen_wanted: bool,
    /// Microphones the router would not let go of: never destroyed under it, closed after it.
    stranded_captures: Vec<CaptureId>,
    /// Jobs the monitor posted and the worker has not finished: the shell's monitor awaited its
    /// own reconfiguration before its next pass.
    monitor_jobs: usize,
}

/// The state lock, counted per thread so a session destroy under it is caught in tests.
pub(crate) struct StateGuard<'a> {
    guard: MutexGuard<'a, State>,
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        leave_state_lock();
    }
}

impl Deref for StateGuard<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        &self.guard
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        &mut self.guard
    }
}

/// The ops lock, counted per thread so a slow module call under it is caught in tests.
pub(crate) struct OpsGuard<'a> {
    _guard: MutexGuard<'a, ()>,
}

impl<'a> OpsGuard<'a> {
    fn new(guard: MutexGuard<'a, ()>) -> Self {
        crate::lease::enter_ops_lock();
        Self { _guard: guard }
    }
}

impl Drop for OpsGuard<'_> {
    fn drop(&mut self) {
        crate::lease::leave_ops_lock();
    }
}

/// Blocking work, done one at a time on the worker (the shell's `localSenderReconfigureSync`:
/// a later request queues behind the running one instead of being dropped).
#[derive(Clone, Debug)]
pub(crate) enum Job {
    /// The start's selection: bring the sender up unless it already runs it.
    StartSender(LocalSelection),
    Reconfigure {
        selection: LocalSelection,
        skip_if_live: bool,
        from_monitor: bool,
    },
    /// A codec broke: announce the passport without it and rebuild for the answer.
    Reannounce { from_monitor: bool },
    /// Camera or screen asked for or ended.
    SourceChanged,
    /// Settings changed: announce again and rebuild.
    Republish,
    /// The call has no speaker yet: try to build one.
    EnsurePlayback,
    /// Our screen share's sound is not as wanted: start or end it.
    ShareSound,
    /// An unmute after a failed mute closed the microphone: open a new one.
    ReopenMicrophone,
}

#[derive(Default)]
struct JobQueue {
    queue: VecDeque<Job>,
    running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopPhase {
    Running,
    Stopping,
    Stopped,
}

#[derive(Default)]
struct Threads {
    loops: Option<JoinHandle<()>>,
    worker: Option<JoinHandle<()>>,
    ids: Vec<ThreadId>,
}

pub(crate) struct Inner {
    engine: Arc<dyn MediaEngine>,
    link: Arc<dyn CallLink>,
    clock: Arc<dyn Clock>,
    dialog_key: String,
    timings: Timings,
    state: Mutex<State>,
    /// Serializes every change to what the router holds (and to the microphone's mute), so the
    /// router can be called OUTSIDE the state lock: a router set waits for the delivery in flight
    /// on the core's inbound thread, and nothing on the frame path or the loops may wait for that.
    /// Taken before the state lock, never under it. Nothing slow runs under it: no create, no
    /// retire, no join.
    router_ops: Mutex<()>,
    stopping: AtomicBool,
    changes: AtomicU64,
    change_lock: Mutex<()>,
    change_signal: Condvar,
    wake_lock: Mutex<()>,
    wake: Condvar,
    jobs: Mutex<JobQueue>,
    jobs_signal: Condvar,
    send_control: Arc<SendControl>,
    render: Arc<RenderShared>,
    threads: Mutex<Threads>,
    stop_phase: Mutex<StopPhase>,
    stop_done: Condvar,
    /// Jobs posted, by kind (tests read the order).
    #[cfg(test)]
    posted: Mutex<Vec<&'static str>>,
}

/// One call's media. Dropping it stops the call's media.
pub struct Conductor {
    inner: Arc<Inner>,
}

impl Conductor {
    /// The call was answered: build the router and the call's hub, wire the core's inbound
    /// datagrams to the router, and start the loops. Announcing our capabilities and bringing the
    /// microphone up happen on the conductor's threads right after.
    pub fn start(
        engine: Arc<dyn MediaEngine>,
        link: Arc<dyn CallLink>,
        clock: Arc<dyn Clock>,
        setup: CallSetup,
        options: StartOptions,
    ) -> Result<Self, StartError> {
        let router = engine.router_create().map_err(StartError::Module)?;
        let hub = match engine
            .router_set_group_mode(router, setup.group)
            .and_then(|()| engine.hub_create())
        {
            Ok(hub) => hub,
            Err(error) => {
                engine.router_destroy(router);
                return Err(StartError::Module(error));
            }
        };
        if let Err(error) = engine.router_set_call_hub(router, Some(hub)) {
            engine.router_destroy(router);
            engine.hub_destroy(hub);
            return Err(StartError::Module(error));
        }
        // From here on every datagram of the call goes to the router at once, on the core's thread.
        if let Err(error) = link.wire_inbound(engine.router_inbound(router)) {
            engine.router_destroy(router);
            engine.hub_destroy(hub);
            return Err(StartError::Link(error));
        }

        let now = clock.now_ms();
        let timings = options.timings;
        let state = State {
            stopping: false,
            wired: true,
            router: Some(router),
            hub: Some(Arc::new(HubCell::new(engine.clone(), hub))),
            sender: None,
            receiver: None,
            capture: None,
            share_capture: None,
            share_sound: share_sound::ShareSound::Off,
            share_sound_arrives: false,
            playback: None,
            receiver_build: None,
            retiring: Vec::new(),
            group: setup.group.then(group::GroupState::default),
            sound: sound::SoundReading::default(),
            encoder: None,
            sender_epoch: 0,
            receiver_epoch: 0,
            session_id: String::new(),
            active_selection_signature: None,
            active_local_selection: None,
            last_receiver_selection: None,
            active_receiver_signature: None,
            active_send: None,
            active_receive: None,
            send_codec: None,
            negotiated_max_datagram: 0,
            codec_health: CodecHealth::default(),
            rtcp_feedback: false,
            pixel_format: RealtimeVideoPixelFormat::Nv12,
            video: VideoTargets::default(),
            path_down: false,
            path_changed_ms: 0,
            path_lost: false,
            measured_rtt_us: -1,
            intent: Intent {
                muted: setup.start_muted,
                sound: setup.sound,
                camera_not_needed: setup.camera_not_needed,
                microphone_id: setup.microphone_id,
                speaker_id: setup.speaker_id,
                ..Intent::default()
            },
            preferences: setup.preferences,
            facts: setup.facts,
            wanted_source: None,
            source_generation: 0,
            local_video_active: false,
            degrade: None,
            diag: Diagnostics::default(),
            remote_video_present: false,
            microphone_silent: false,
            hardware_fault: false,
            schedule: Schedule {
                next_router: now,
                next_abr: now,
                // The monitor waits its interval first, the publish loop goes at once.
                next_monitor: now + timings.monitor_ms,
                next_publish: Some(now),
                publish_delay_ms: timings.publish_first_ms,
                startup: Startup::Publish,
            },
            playback_job_posted: false,
            playback_retry_at_ms: 0,
            playback_retry_delay_ms: timings.monitor_ms.max(1),
            rebuild_failed_signature: None,
            rebuild_retry_at_ms: 0,
            rebuild_retry_delay_ms: timings.monitor_ms.max(1),
            network_refused: false,
            microphone_closed: false,
            microphone_reopen_wanted: false,
            stranded_captures: Vec::new(),
            monitor_jobs: 0,
        };
        let inner = Arc::new(Inner {
            engine,
            link,
            clock,
            dialog_key: setup.dialog_key,
            timings,
            state: Mutex::new(state),
            router_ops: Mutex::new(()),
            stopping: AtomicBool::new(false),
            changes: AtomicU64::new(1),
            change_lock: Mutex::new(()),
            change_signal: Condvar::new(),
            wake_lock: Mutex::new(()),
            wake: Condvar::new(),
            jobs: Mutex::new(JobQueue::default()),
            jobs_signal: Condvar::new(),
            send_control: Arc::new(SendControl::new()),
            render: Arc::new(RenderShared::new()),
            threads: Mutex::new(Threads::default()),
            stop_phase: Mutex::new(StopPhase::Running),
            stop_done: Condvar::new(),
            #[cfg(test)]
            posted: Mutex::new(Vec::new()),
        });

        let worker = {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("omni-call-media-worker".to_string())
                .spawn(move || inner.run_worker())
                .expect("spawn the call media worker")
        };
        let mut threads = Threads {
            ids: vec![worker.thread().id()],
            ..Threads::default()
        };
        threads.worker = Some(worker);
        if !options.manual_drive {
            let inner = inner.clone();
            let loops = std::thread::Builder::new()
                .name("omni-call-media-loops".to_string())
                .spawn(move || inner.run_loops())
                .expect("spawn the call media loops");
            threads.ids.push(loops.thread().id());
            threads.loops = Some(loops);
        }
        *inner.threads.lock().unwrap_or_else(PoisonError::into_inner) = threads;
        inner
            .link
            .trace("media/start", &format!("dialog={}", inner.dialog_key));
        Ok(Self { inner })
    }

    /// Tear the call's media down (any thread; later calls wait for the first to finish).
    pub fn stop(&self, origin: &str) {
        self.inner.stop(origin);
    }

    pub fn is_stopped(&self) -> bool {
        *self
            .inner
            .stop_phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            == StopPhase::Stopped
    }

    pub fn snapshot(&self) -> MediaSnapshot {
        self.inner.snapshot()
    }

    /// Wait until the snapshot's `change` is past `seen` or `timeout` passes; returns the current
    /// change number.
    pub fn wait_change(&self, seen: u64, timeout: Duration) -> u64 {
        let inner = &self.inner;
        let guard = inner
            .change_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _unused = inner
            .change_signal
            .wait_timeout_while(guard, timeout, |_| {
                inner.changes.load(Ordering::Acquire) <= seen
            })
            .unwrap_or_else(PoisonError::into_inner);
        inner.changes.load(Ordering::Acquire)
    }

    /// The current sender, for the shell's frames.
    pub fn sender_lease(&self) -> Option<SenderLease> {
        let cell = {
            let state = self.inner.lock();
            if state.stopping {
                return None;
            }
            state.sender.clone()?
        };
        Some(SenderLease::new(cell, self.inner.send_control.clone()))
    }

    /// The current receiver, for the shell's drawing.
    pub fn receiver_lease(&self) -> Option<ReceiverLease> {
        let cell = {
            let state = self.inner.lock();
            if state.stopping {
                return None;
            }
            state.receiver.clone()?
        };
        Some(ReceiverLease::new(cell, self.inner.render.clone()))
    }

    /// A group sender's receiver, for drawing.
    pub fn group_receiver_lease(&self, tag: &group::SenderTag) -> Option<ReceiverLease> {
        self.inner.group_receiver_lease(tag)
    }

    /// Who is speaking in a group call; `None` keeps the caller's last reading.
    pub fn group_levels(&self) -> Option<group::GroupLevels> {
        self.inner.group_levels()
    }

    /// Mute or unmute the microphone. The snapshot says "muted" only once the microphone is: when
    /// muting fails in the module, the microphone is closed instead (fail closed) and the snapshot
    /// carries `DegradeKey::MicrophoneClosed`.
    pub fn set_muted(&self, muted: bool) {
        self.inner.set_muted(muted);
    }

    /// How loud this side plays the call, 0 (silent) to 1 (as it comes); kept for the next speaker
    /// of this call.
    pub fn set_playback_volume(&self, volume: f32) {
        self.inner.set_playback_volume(volume);
    }

    /// Camera on / screen share / nothing: the sender is rebuilt for it, and the snapshot then says
    /// which source to run.
    pub fn want_video(&self, want: VideoWant) {
        {
            let mut state = self.inner.lock();
            let intent = &mut state.intent;
            match want {
                VideoWant::None => {
                    intent.camera_requested = false;
                    intent.screen_requested = false;
                }
                VideoWant::Camera => {
                    // One video source: the camera ends a share.
                    intent.screen_requested = false;
                    intent.camera_requested = true;
                }
                VideoWant::Screen { source, requested } => {
                    let options = build_resolution_options(source.width, source.height);
                    if requested.is_some() {
                        intent.picked_screen_resolution = requested;
                    }
                    intent.screen_resolution = Some(screen_share_start_resolution(
                        &options,
                        requested,
                        intent.picked_screen_resolution,
                    ));
                    // Only from not-sharing: a re-pick mid-share must not overwrite it with "off".
                    if !intent.screen_requested {
                        intent.screen_camera_was_requested = intent.camera_requested;
                    }
                    intent.screen_requested = true;
                    intent.camera_requested = false;
                }
                VideoWant::StopScreenShare => {
                    if !intent.screen_requested {
                        return;
                    }
                    intent.screen_requested = false;
                    intent.camera_requested = intent.screen_camera_was_requested;
                }
            }
        }
        self.inner.check_share_sound();
        self.inner.post(Job::SourceChanged);
    }

    /// Whether our screen share goes with what the computer plays; now and for the next share of
    /// this call. A new call shares without it until told.
    pub fn set_share_sound(&self, on: bool) {
        self.inner.set_share_sound(on);
    }

    /// How loud the others' screen shares are here, 0 to 1; kept for later ones of this call.
    pub fn set_share_volume(&self, volume: f32) {
        self.inner.set_share_volume(volume);
    }

    /// Another size for the running share, without picking the screen again.
    pub fn set_screen_share_resolution(&self, resolution: Resolution) {
        {
            let mut state = self.inner.lock();
            if !state.intent.screen_requested {
                return;
            }
            // Remembered even when it is the size already running: it becomes the next share's.
            state.intent.picked_screen_resolution = Some(resolution);
            if state.intent.screen_resolution == Some(resolution) {
                return;
            }
            state.intent.screen_resolution = Some(resolution);
        }
        self.inner.post(Job::SourceChanged);
    }

    /// The wanted source runs. `declared_fps`: the camera's profile rate; `None` for a source that
    /// delivers on change (a screen).
    pub fn video_source_started(&self, generation: u64, declared_fps: Option<u32>) {
        self.inner.video_source_started(generation, declared_fps);
    }

    /// The wanted source would not open: the call goes on with sound.
    pub fn video_source_failed(&self, generation: u64, reason: &str) {
        self.inner.video_source_failed(generation, reason);
    }

    /// Settings → Calls changed (codec, size, frame rate, bitrate, cards). A running call
    /// announces again and both directions take it.
    pub fn update_preferences(&self, preferences: CallPreferences) -> Result<(), PreferenceError> {
        {
            let mut state = self.inner.lock();
            let old = state.preferences.clone();
            if old == preferences {
                return Ok(());
            }
            let profile_changed = old.codec != preferences.codec
                || old.resolution != preferences.resolution
                || old.frame_rate != preferences.frame_rate;
            // Reject a profile this camera cannot serve HERE, where it was picked: building the
            // passport no longer fails for it (that took the call's audio down). With no camera
            // there is nothing to reject.
            if profile_changed
                && !state.facts.camera_formats.is_empty()
                && !can_capture_video(
                    preferences.resolution,
                    preferences.frame_rate,
                    &state.facts.camera_formats,
                )
            {
                return Err(PreferenceError::CameraCannotServe);
            }
            let decode_changed = !same_device_key(
                old.decode_device_key.as_deref(),
                preferences.decode_device_key.as_deref(),
            );
            state.preferences = preferences;
            state.active_selection_signature = None;
            state.diag.native = "pending_renegotiation".to_string();
            if decode_changed {
                // The decoder's card is fixed when it is built: forget the format it was built
                // for, and the republished selection retires it.
                state.active_receiver_signature = None;
            }
        }
        self.inner.post(Job::Republish);
        Ok(())
    }

    /// New facts about the machine (camera formats, power, load, cards): the next announcement
    /// carries them.
    pub fn update_platform_facts(&self, facts: PlatformFacts) {
        self.inner.lock().facts = facts;
    }

    /// One pass of whatever loop is due (manual drive only).
    #[cfg(test)]
    pub(crate) fn drive(&self) {
        // The test's thread is the loop thread here.
        let _inline = crate::lease::InlineDestroy::enter();
        self.inner.drive();
    }

    /// Wait until the worker's queue is empty and every build or retirement thread has finished.
    #[cfg(test)]
    pub(crate) fn settle(&self) {
        self.inner.settle();
    }

    /// Wait until the worker's queue is empty (threads it started are not waited for).
    #[cfg(test)]
    pub(crate) fn wait_worker(&self) {
        self.inner.wait_worker();
    }

    /// The jobs posted so far, by kind.
    #[cfg(test)]
    pub(crate) fn posted_jobs(&self) -> Vec<&'static str> {
        self.inner.posted.lock().unwrap().clone()
    }

    /// Receiver retirements still held.
    #[cfg(test)]
    pub(crate) fn retiring_len(&self) -> usize {
        self.inner.lock().retiring.len()
    }
}

impl Drop for Conductor {
    fn drop(&mut self) {
        self.inner.stop("drop");
    }
}

fn same_device_key(left: Option<&str>, right: Option<&str>) -> bool {
    let key = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(crate::device_selection::AUTO_KEY)
            .to_lowercase()
    };
    key(left) == key(right)
}

/// Join a conductor thread, unless stop runs on it (it ends when stop returns into it).
fn join_unless_current(handle: JoinHandle<()>) {
    if handle.thread().id() != std::thread::current().id() {
        let _ = handle.join();
    }
}

/// What stop takes out of the state, to tear down outside the lock.
struct Grabbed {
    wired: bool,
    router: Option<RouterId>,
    hub: Option<Arc<HubCell>>,
    sender: Option<Arc<SessionCell>>,
    receiver: Option<Arc<SessionCell>>,
    build: Option<ReceiverBuild>,
    capture: Option<CaptureId>,
    /// Microphones the router would not let go of; safe to close once the router is gone.
    stranded: Vec<CaptureId>,
    playback: Option<PlaybackId>,
    peers: Vec<group::GroupPeer>,
    group_builder: Option<JoinHandle<()>>,
}

impl Inner {
    /// See `router_ops`. Take it before the state lock.
    pub(crate) fn ops(&self) -> OpsGuard<'_> {
        debug_assert!(
            !crate::lease::state_lock_held(),
            "router ops taken under the state lock"
        );
        OpsGuard::new(
            self.router_ops
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// `ops` if no one has it (the loop's readings skip a pass rather than wait).
    pub(crate) fn try_ops(&self) -> Option<OpsGuard<'_>> {
        match self.router_ops.try_lock() {
            Ok(guard) => Some(OpsGuard::new(guard)),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                Some(OpsGuard::new(poisoned.into_inner()))
            }
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    pub(crate) fn lock(&self) -> StateGuard<'_> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        enter_state_lock();
        StateGuard { guard }
    }

    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Acquire)
    }

    /// Something the snapshot shows changed.
    pub(crate) fn changed(&self) {
        self.changes.fetch_add(1, Ordering::AcqRel);
        let _guard = self
            .change_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.change_signal.notify_all();
    }

    pub(crate) fn record_error(&self, message: String) {
        self.lock().diag.last_error = message;
        self.changed();
    }

    pub(crate) fn post(&self, job: Job) -> bool {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if self.is_stopping() {
            return false;
        }
        #[cfg(test)]
        self.posted.lock().unwrap().push(match &job {
            Job::StartSender(_) => "StartSender",
            Job::Reconfigure { .. } => "Reconfigure",
            Job::Reannounce { .. } => "Reannounce",
            Job::SourceChanged => "SourceChanged",
            Job::Republish => "Republish",
            Job::EnsurePlayback => "EnsurePlayback",
            Job::ShareSound => "ShareSound",
            Job::ReopenMicrophone => "ReopenMicrophone",
        });
        jobs.queue.push_back(job);
        self.jobs_signal.notify_all();
        true
    }

    fn is_own_thread(&self) -> bool {
        let current = std::thread::current().id();
        self.threads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ids
            .contains(&current)
    }

    fn run_worker(self: Arc<Self>) {
        mark_conductor_thread();
        loop {
            let job = {
                let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.is_stopping() {
                        jobs.queue.clear();
                        jobs.running = false;
                        self.jobs_signal.notify_all();
                        return;
                    }
                    if let Some(job) = jobs.queue.pop_front() {
                        jobs.running = true;
                        break job;
                    }
                    jobs = self
                        .jobs_signal
                        .wait(jobs)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            self.run_job(job);
            let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.running = false;
            self.jobs_signal.notify_all();
        }
    }

    fn run_loops(self: Arc<Self>) {
        mark_conductor_thread();
        while !self.is_stopping() {
            self.drive();
            let guard = self
                .wake_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.is_stopping() {
                break;
            }
            let wait = Duration::from_millis(self.timings.router_ms.max(1) as u64);
            let _unused = self
                .wake
                .wait_timeout(guard, wait)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    fn wait_worker(&self) {
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        let _idle = self
            .jobs_signal
            .wait_while(jobs, |jobs| {
                !self.is_stopping() && (jobs.running || !jobs.queue.is_empty())
            })
            .unwrap_or_else(PoisonError::into_inner);
    }

    #[cfg(test)]
    fn settle(&self) {
        for _ in 0..4 {
            self.wait_worker();
            let handles: Vec<JoinHandle<()>> = {
                let mut state = self.lock();
                let mut handles = std::mem::take(&mut state.retiring);
                if let Some(handle) = state.receiver_build.as_mut().and_then(|b| b.handle.take()) {
                    handles.push(handle);
                }
                handles.extend(state.group.as_mut().and_then(|group| group.builder.take()));
                handles
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn snapshot(&self) -> MediaSnapshot {
        let change = self.changes.load(Ordering::Acquire);
        let state = self.lock();
        let diag = &state.diag;
        let video = &state.video;
        let wanted = match state.wanted_source {
            None => "none".to_string(),
            Some(source) => format!(
                "{:?} {}x{}@{} #{}",
                source.kind, source.width, source.height, source.fps, source.generation
            ),
        };
        let rtt = if state.measured_rtt_us >= 0 {
            format!("{}ms", state.measured_rtt_us / 1000)
        } else {
            "unmeasured".to_string()
        };
        let diagnostics = format!(
            "{}\n{}\n{}\n{} {}\nsource={} active={} capture={} sent={} paced_out={}\nabr={} target={}x{}@{} {}kbps \
negotiated={}x{}@{} {}kbps rtcp={} pathRtt={}\npath={}\npassport={}\nerror={}{}{}",
            diag.negotiation,
            diag.native,
            diag.codec,
            diag.audio_capture,
            diag.audio_playback,
            wanted,
            state.local_video_active,
            diag.capture,
            self.send_control.frames_sent(),
            self.send_control.frames_paced_out(),
            diag.adaptive,
            video.capture_width,
            video.capture_height,
            video.fps,
            video.bitrate_bps / 1000,
            video.negotiated_width,
            video.negotiated_height,
            video.negotiated_fps,
            video.negotiated_bitrate_bps / 1000,
            state.rtcp_feedback,
            rtt,
            if state.path_down { "down" } else { "up" },
            diag.passport,
            if diag.last_error.is_empty() { "none" } else { &diag.last_error },
            state.sound.describe(),
            state.group.as_ref().map(group::GroupState::describe).unwrap_or_default(),
        );
        MediaSnapshot {
            change,
            running: !state.stopping,
            path_down: state.path_down,
            path_lost: state.path_lost,
            remote_video_present: state.remote_video_present,
            wanted_video_source: state.wanted_source,
            local_video_active: state.local_video_active,
            camera_requested: state.intent.camera_requested,
            screen_share_requested: state.intent.screen_requested,
            share_sound: state.share_sound,
            share_sound_arrives: state.share_sound_arrives,
            muted: state.intent.muted,
            microphone_silent: state.microphone_silent,
            hardware_fault: state.hardware_fault,
            degrade: state.degrade,
            sender_epoch: state.sender_epoch,
            receiver_epoch: state.receiver_epoch,
            send_target: SendTarget {
                width: video.capture_width,
                height: video.capture_height,
                fps: video.fps,
                bitrate_bps: video.bitrate_bps,
            },
            encoder: state.encoder.clone(),
            group_senders: state
                .group
                .as_ref()
                .map(|group| group.senders(self.clock.now_ms(), self.timings.remote_video_stale_ms))
                .unwrap_or_default(),
            diagnostics,
        }
    }

    /// The call's media down, in the shell's load-bearing order (docs/decisions/
    /// csharp-call-task-lifecycle.md): inbound unwired first, then the loops stopped and waited
    /// for, then router and hub, sender, receiver (abandoned if still busy after the retire
    /// limit), the pending receiver build, capture, playback, and the negotiation forgotten.
    fn stop(&self, origin: &str) {
        let own_thread = self.is_own_thread();
        {
            let mut phase = self
                .stop_phase
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match *phase {
                StopPhase::Stopped => return,
                StopPhase::Stopping => {
                    // Our own thread must not wait for a stop that is joining it.
                    if !own_thread {
                        let _done = self
                            .stop_done
                            .wait_while(phase, |phase| *phase != StopPhase::Stopped)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    return;
                }
                StopPhase::Running => *phase = StopPhase::Stopping,
            }
        }
        // Whatever happens below, even a panic, the stop is over when this goes: a second stop
        // waiting for it must not wait forever.
        let _done = StopDone(self);
        // The stop's teardown is ordered: what it lets go is destroyed here, not on a reaper.
        let _inline = InlineDestroy::enter();

        // Whatever else this teardown does, the call is over: drop the claim first so a monitor
        // still finishing its pass cannot open the microphone again.
        self.stopping.store(true, Ordering::Release);
        self.link.trace(
            "media/sender-down",
            &format!("dialog={} origin={origin}", self.dialog_key),
        );
        let grabbed = {
            let mut state = self.lock();
            state.stopping = true;
            // Receiver install and stop take the same lock: once marked, a pending build can
            // only destroy what it built, even if a new call negotiates the same format.
            let build = state.receiver_build.take();
            if let Some(build) = &build {
                build.stopped.store(true, Ordering::Release);
            }
            state.wanted_source = None;
            state.local_video_active = false;
            state.path_down = false;
            state.path_lost = false;
            state.intent.screen_requested = false;
            state.active_selection_signature = None;
            state.active_receiver_signature = None;
            state.last_receiver_selection = None;
            state.sender_epoch += 1;
            state.receiver_epoch += 1;
            let (peers, group_builder) = match state.group.as_mut() {
                Some(group) => (
                    std::mem::take(&mut group.peers).into_values().collect(),
                    group.builder.take(),
                ),
                None => (Vec::new(), None),
            };
            Grabbed {
                peers,
                group_builder,
                wired: std::mem::replace(&mut state.wired, false),
                router: state.router.take(),
                hub: state.hub.take(),
                sender: state.sender.take(),
                receiver: state.receiver.take(),
                build,
                capture: state.capture.take(),
                stranded: std::mem::take(&mut state.stranded_captures)
                    .into_iter()
                    .chain(state.share_capture.take())
                    .collect(),
                playback: state.playback.take(),
            }
        };
        self.send_control.set_source(false, 0);
        // Let both sessions go BEFORE waiting for the loops and the worker: one of them may be
        // waiting at a session's gate while the thread holding that gate is this one (a stop
        // from inside a frame push or a draw). Marked, the waiter gives up and returns.
        for cell in [&grabbed.sender, &grabbed.receiver].into_iter().flatten() {
            cell.mark_retired();
        }
        for peer in &grabbed.peers {
            peer.mark_retired();
        }

        // Inbound media stops FIRST: the unwire returns only when no delivery is in flight, so
        // nothing reaches the router — or a session behind it — while the rest is torn down.
        if grabbed.wired {
            self.link.unwire_inbound();
        }

        // The loops and the worker: woken, then waited for (they are the router's other callers).
        {
            let _wake = self
                .wake_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.wake.notify_all();
        }
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.queue.clear();
            self.jobs_signal.notify_all();
        }
        let (loops, worker) = {
            let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);
            (threads.loops.take(), threads.worker.take())
        };
        for handle in [loops, worker].into_iter().flatten() {
            join_unless_current(handle);
        }

        // The loops are gone; a receiver build or a shell call may still be inside a router
        // change, and the router outlives it.
        // Every router change re-reads the router from the state under the ops lock, and the
        // stop took it from there: taking that lock once waits out the last one in flight. A mute
        // on the shell's thread, still calling into the microphone it read before the grab, too.
        drop(self.ops());
        if let Some(router) = grabbed.router {
            self.engine.router_destroy(router);
        }
        // The microphone before everything that waits for the graphics driver (the sessions below):
        // whatever holds those up, it is not left open after the hang-up. A capture joins its thread,
        // so this is outside the ops lock.
        for capture in grabbed.capture.into_iter().chain(grabbed.stranded) {
            self.engine.capture_destroy(capture);
        }
        if let Some(hub) = &grabbed.hub {
            hub.destroy();
        }
        let retire = Duration::from_millis(self.timings.retire_gate_ms);
        if let Some(sender) = grabbed.sender {
            sender.retire(retire, &|| false);
        }
        if let Some(receiver) = grabbed.receiver {
            receiver.retire(retire, &|| false);
        }
        if let Some(handle) = grabbed.build.and_then(|build| build.handle) {
            join_unless_current(handle);
        }
        // A sender's set still in the making is let go by its builder.
        if let Some(handle) = grabbed.group_builder {
            join_unless_current(handle);
        }
        let group_audio: Vec<PlaybackId> = grabbed
            .peers
            .into_iter()
            .filter_map(|peer| peer.let_go(retire))
            .collect();
        let retiring = std::mem::take(&mut self.lock().retiring);
        for handle in retiring {
            join_unless_current(handle);
        }
        for audio in group_audio {
            self.engine.playback_destroy(audio);
        }
        if let Some(playback) = grabbed.playback {
            self.engine.playback_destroy(playback);
        }
        self.link.clear_negotiation();
        self.render.reset();
    }
}

/// Marks the stop finished when dropped.
struct StopDone<'a>(&'a Inner);

impl Drop for StopDone<'_> {
    fn drop(&mut self) {
        *self
            .0
            .stop_phase
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = StopPhase::Stopped;
        self.0.stop_done.notify_all();
        self.0.changed();
    }
}
