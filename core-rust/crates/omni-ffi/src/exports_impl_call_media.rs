// The 1:1 call's conductor behind the C ABI (docs/decisions/call-media-in-core.md, «Где живёт
// ведущий и правило замка ядра»).
//
// The conductor lives HERE, beside the core's handle, in `call_media_calls` (one per app, keyed by
// the app's media id), not inside `OmniApp`. Its link reaches the core through `require_handle`,
// i.e. under the core's lock, exactly as the shell's calls did; so the rule:
//
// - a conductor is NEVER stopped while the core's lock is held (its loops wait for that lock in a
//   publish, and the stop waits for its loops): the stop export resolves the app by its media id
//   (`live_media_apps`, no core lock) and stops on the calling thread; `omni_app_free` stops the
//   app's conductor before it takes the core's lock;
// - a start takes the core's lock only to resolve the send path and the inbound sinks, then lets
//   go and starts the conductor;
// - packets go out through a packet target (`packet_targets`, context = the target's id, never a
//   pointer): a session the conductor abandoned may still call its sink after the stop, and the id
//   then reaches nothing because the target is removed once the conductor has stopped.

use omni_call_media::engine::{
    Bgra, DecodedFrame, MediaEngine, NativeEngine, Nv12, Sink as CallMediaSink, I420,
};
use omni_call_media::native::NativeMedia;
use omni_call_media::{
    CallLink, CallSetup, CallSound, Conductor, LeaseError, MediaSnapshot, PushOutcome, ReceiverLease,
    SenderLease, StartOptions, SystemClock,
};
use omni_types::{RealtimeMediaCapabilitiesV1, RealtimeMediaNegotiationSnapshot};

/// What lease calls answer (`omni_call_media_sender_push_*`, `omni_call_media_receiver_*`).
pub const OMNI_CALL_MEDIA_OK: i32 = 0;
/// A push left out by the pacer or with no source wanted; a drain with no frame due.
pub const OMNI_CALL_MEDIA_SKIPPED: i32 = 1;
/// The conductor let this session go (replaced, or the call ended): release and take a new lease.
pub const OMNI_CALL_MEDIA_RETIRED: i32 = 2;
/// No lease of that id and kind (released already, or the core was freed).
pub const OMNI_CALL_MEDIA_UNKNOWN_LEASE: i32 = 3;
pub const OMNI_CALL_MEDIA_INVALID_ARGUMENT: i32 = 4;
/// A drain's frame does not fit: `*out_len` says how much it needs; the frame is kept for the next
/// drain.
pub const OMNI_CALL_MEDIA_BUFFER_TOO_SMALL: i32 = 5;
/// A panic was caught at the boundary.
pub const OMNI_CALL_MEDIA_INTERNAL: i32 = 6;
/// This thread is already inside a call into the same session (a lease call from within another).
pub const OMNI_CALL_MEDIA_REENTERED: i32 = 7;
/// The media module refused: `OMNI_CALL_MEDIA_MODULE_BASE + its status` (e.g. 103 not implemented,
/// 105 swapchain lost).
pub const OMNI_CALL_MEDIA_MODULE_BASE: i32 = 100;

/// The native media module, loaded once per process on the first call start and kept (it is never
/// unloaded). A failed load is not kept: the next start tries again and reports its own failure.
fn call_media_native() -> Result<std::sync::Arc<NativeMedia>, String> {
    static MEDIA: std::sync::OnceLock<std::sync::Arc<NativeMedia>> = std::sync::OnceLock::new();
    static LOADING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(media) = MEDIA.get() {
        return Ok(media.clone());
    }
    let _loading = LOADING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(media) = MEDIA.get() {
        return Ok(media.clone());
    }
    let media = std::sync::Arc::new(NativeMedia::load().map_err(|error| error.to_string())?);
    let _ = MEDIA.set(media.clone());
    Ok(media)
}

/// Test hook: the core's answers to publish / negotiation, given while the core's lock is held
/// (the lock is still taken, so the lock rules are exercised as in a real call).
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct CallMediaScript {
    pub(crate) negotiation:
        std::sync::Arc<std::sync::Mutex<RealtimeMediaNegotiationSnapshot>>,
    /// Link calls that are about to take the core's lock.
    pub(crate) entering_core: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// An unwire waits this long first (widens a stop's window for the race tests).
    pub(crate) unwire_delay_ms: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Runs right after the inbound sink is wired (inside `Conductor::start`).
    pub(crate) on_wire: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
}

#[cfg(test)]
impl CallMediaScript {
    pub(crate) fn new(negotiation: RealtimeMediaNegotiationSnapshot) -> Self {
        Self {
            negotiation: std::sync::Arc::new(std::sync::Mutex::new(negotiation)),
            entering_core: Default::default(),
            unwire_delay_ms: Default::default(),
            on_wire: None,
        }
    }
}

/// The core's side of one call, for the conductor (`CallLink`).
pub(crate) struct FfiCallLink {
    /// The handle's address: every core call goes through `require_handle`, which refuses it once
    /// the handle is freed.
    handle: usize,
    dialog_key: String,
    target_id: u64,
    /// A group call: the send target of each sender's feedback.
    feedback_targets: std::sync::Mutex<std::collections::HashMap<[u8; 8], u64>>,
    app_id: u64,
    sender: omni_app::RealtimeMediaSender,
    inbound: omni_app::RealtimeMediaInboundHandle,
    /// The sink this link wired: its unwire removes only that one, so a late unwire of this call
    /// never takes a newer call's sink of the same dialog.
    wired: std::sync::Mutex<Option<omni_app::RealtimeMediaInboundSink>>,
    #[cfg(test)]
    script: Option<CallMediaScript>,
}

fn call_media_core_gone(error: OmniError) -> String {
    format!("core gone: {error}")
}

impl FfiCallLink {
    fn core(&self) -> Result<HandleGuard, String> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            script
                .entering_core
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        require_handle(self.handle as *mut OmniAppHandle).map_err(call_media_core_gone)
    }

    #[cfg(test)]
    fn scripted(&self) -> Option<RealtimeMediaNegotiationSnapshot> {
        self.script
            .as_ref()
            .map(|script| script.negotiation.lock().unwrap().clone())
    }

    #[cfg(not(test))]
    fn scripted(&self) -> Option<RealtimeMediaNegotiationSnapshot> {
        None
    }
}

impl CallLink for FfiCallLink {
    fn packet_sink(&self) -> CallMediaSink {
        CallMediaSink {
            sink: omni_realtime_media_packet_sink,
            context: self.target_id as usize,
        }
    }

    /// Owner-checked: only the sink this link wired is ever removed, so a late unwire of an old
    /// call cannot take a newer call's sink of the same dialog.
    fn unwire_inbound(&self) {
        let mut wired = self.wired.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(test)]
        if let Some(script) = &self.script {
            let delay = script.unwire_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(delay));
        }
        if let Some(own) = wired.take() {
            self.inbound.unset_if(&self.dialog_key, &own);
        }
    }

    /// Wiring can fail (a bad dialog key).
    fn wire_inbound(&self, sink: CallMediaSink) -> Result<(), String> {
        let mut wired = self.wired.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let sink = {
            std::sync::Arc::new(move |packet: &[u8]| {
                // SAFETY: the conductor keeps the router behind the context alive until it unwires
                // this sink, and the unwire waits for the delivery in flight.
                unsafe {
                    (sink.sink)(
                        sink.context as *mut std::ffi::c_void,
                        packet.as_ptr(),
                        packet.len(),
                    )
                }
            }) as omni_app::RealtimeMediaInboundSink
        };
        self.inbound
            .set(&self.dialog_key, Some(sink.clone()))
            .map_err(|error| error.to_string())?;
        *wired = Some(sink);
        drop(wired);
        #[cfg(test)]
        if let Some(hook) = self.script.as_ref().and_then(|script| script.on_wire.clone()) {
            hook();
        }
        Ok(())
    }

    fn path_answering(&self) -> Option<bool> {
        self.sender.path_answering()
    }

    fn publish_capabilities(
        &self,
        capabilities: RealtimeMediaCapabilitiesV1,
    ) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        let core = self.core()?;
        if let Some(snapshot) = self.scripted() {
            return Ok(snapshot);
        }
        if call_media_group_id(&self.dialog_key).is_some() {
            core.inner.publish_group_media_capabilities(capabilities)
        } else {
            core.inner.publish_realtime_media_capabilities(capabilities)
        }
        .map_err(|error| error.to_string())
    }

    fn negotiation(&self) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        let core = self.core()?;
        if let Some(snapshot) = self.scripted() {
            return Ok(snapshot);
        }
        core.inner
            .get_realtime_media_negotiation(&self.dialog_key)
            .map_err(|error| error.to_string())
    }

    fn clear_negotiation(&self) {
        let cleared = self.core().and_then(|core| {
            core.inner
                .clear_realtime_media_negotiation(&self.dialog_key)
                .map_err(|error| error.to_string())
        });
        if let Err(error) = cleared {
            self.trace(
                "media/stop",
                &format!("dialog={} negotiation not cleared: {error}", self.dialog_key),
            );
        }
    }

    fn group_feedback_sink(&self, tag: [u8; 8]) -> Result<CallMediaSink, String> {
        let mut targets = call_media_lock(&self.feedback_targets);
        let target_id = match targets.get(&tag) {
            Some(target_id) => *target_id,
            None => {
                let sender = self
                    .sender
                    .for_group_sender(&tag)
                    .ok_or("not a group call")?;
                let target_id = insert_packet_target(self.app_id, sender);
                targets.insert(tag, target_id);
                target_id
            }
        };
        Ok(CallMediaSink {
            sink: omni_realtime_media_packet_sink,
            context: target_id as usize,
        })
    }

    fn group_sender_tags(&self) -> Option<Vec<[u8; 8]>> {
        let group_id = call_media_group_id(&self.dialog_key)?;
        let call = self.core().ok()?.inner.group_call_snapshot(group_id).ok()??;
        call.members
            .iter()
            .map(|member| Some(u64::from_str_radix(&member.sender_tag_hex, 16).ok()?.to_be_bytes()))
            .collect()
    }

    fn report_audio_level(&self, level: f32) {
        self.sender.report_audio_level(level);
    }

    fn trace(&self, area: &str, line: &str) {
        if omni_net_primitives::trace::trace_enabled() {
            omni_net_primitives::trace::trace_line(area, line);
        }
    }
}

/// One running call of an app.
struct CallMediaEntry {
    conductor: std::sync::Arc<Conductor>,
    link: std::sync::Arc<FfiCallLink>,
    /// The module, for the renderer calls forwarded through a receiver lease (`None`: a test's
    /// fake engine).
    native: Option<std::sync::Arc<NativeMedia>>,
}

type CallMediaCalls =
    std::sync::Mutex<std::collections::HashMap<u64, CallMediaEntry>>;

/// The running conductors: app media id → its call (one call per profile). Process-wide, beside
/// the handles. Never held while a conductor is started, stopped or waited on.
fn call_media_calls() -> std::sync::MutexGuard<'static, std::collections::HashMap<u64, CallMediaEntry>> {
    static CALLS: std::sync::OnceLock<CallMediaCalls> = std::sync::OnceLock::new();
    CALLS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One lock per app over its call's start, stop and the free (`call_media_lifecycle`): a stop and
/// a start of the same app never overlap, so an old call's teardown (unwire, negotiation cleared)
/// never lands on a newer call. Never taken by the conductor's loops or link calls, and never
/// taken while the core's lock is held.
type CallMediaLifecycles =
    std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<std::sync::Mutex<()>>>>;

fn call_media_lifecycles() -> std::sync::MutexGuard<'static, std::collections::HashMap<u64, std::sync::Arc<std::sync::Mutex<()>>>> {
    static LIFECYCLES: std::sync::OnceLock<CallMediaLifecycles> = std::sync::OnceLock::new();
    LIFECYCLES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn call_media_lifecycle(app_id: u64) -> std::sync::Arc<std::sync::Mutex<()>> {
    call_media_lifecycles().entry(app_id).or_default().clone()
}

fn call_media_lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The app's media id, without the core's lock: by the handle's address in `live_media_apps`.
fn call_media_app_id(handle: *mut OmniAppHandle) -> OmniResult<u64> {
    if handle.is_null() {
        return Err(OmniError::InvalidInput("handle must not be null".to_string()));
    }
    live_media_apps()
        .read()
        .iter()
        .find(|(_, address)| **address == handle as usize)
        .map(|(id, _)| *id)
        .ok_or_else(|| OmniError::InvalidInput(HANDLE_FREED.to_string()))
}

fn call_media_conductor(handle: *mut OmniAppHandle) -> OmniResult<Option<std::sync::Arc<Conductor>>> {
    let app_id = call_media_app_id(handle)?;
    Ok(call_media_calls()
        .get(&app_id)
        .map(|entry| entry.conductor.clone()))
}

/// Stop a call taken out of the registry: on this thread, never under the core's lock. Its packet
/// target goes after the stop (the conductor's sessions send until then).
fn call_media_stop_entry(entry: CallMediaEntry, origin: &str) {
    entry.conductor.stop(origin);
    let feedback = std::mem::take(&mut *call_media_lock(&entry.link.feedback_targets));
    remove_packet_targets(feedback.into_values().chain([entry.link.target_id]));
}

/// Stop the app's call, if any (the caller holds the app's lifecycle lock). True when there was one.
fn call_media_stop_app(app_id: u64, origin: &str) -> bool {
    let entry = call_media_calls().remove(&app_id);
    match entry {
        Some(entry) => {
            call_media_stop_entry(entry, origin);
            true
        }
        None => false,
    }
}

/// `omni_app_free`, before it takes the core's lock: the call stops, the app's leases go.
fn call_media_release_app(app_id: u64) {
    let lifecycle = call_media_lifecycle(app_id);
    let life = call_media_lock(&lifecycle);
    call_media_stop_app(app_id, "core_freed");
    let leases: Vec<std::sync::Arc<CallMediaLeaseEntry>> = {
        let mut leases = call_media_leases();
        let ids: Vec<u64> = leases
            .iter()
            .filter(|(_, entry)| entry.app_id == app_id)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter().filter_map(|id| leases.remove(&id)).collect()
    };
    // Dropped outside the table's lock: a last lease destroys its session.
    drop(leases);
    drop(life);
    call_media_lifecycles().remove(&app_id);
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct CallMediaResolutionDto {
    width: u32,
    height: u32,
}

impl From<CallMediaResolutionDto> for omni_call_media::passport::Resolution {
    fn from(value: CallMediaResolutionDto) -> Self {
        Self::new(value.width, value.height)
    }
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct CallMediaPreferencesDto {
    /// `auto` | `up_to_h265` | `h264`.
    codec: Option<String>,
    resolution: Option<CallMediaResolutionDto>,
    /// `fps30` | `fps60`.
    frame_rate: Option<String>,
    bitrate: Option<omni_types::RealtimeVideoBitrateLevel>,
    encode_device_key: Option<String>,
    decode_device_key: Option<String>,
}

impl CallMediaPreferencesDto {
    fn into_preferences(self) -> OmniResult<omni_call_media::passport::CallPreferences> {
        use omni_call_media::passport::{CallPreferences, CodecPreference, FrameRatePreference};
        let defaults = CallPreferences::default();
        let codec = match self.codec.as_deref() {
            None | Some("auto") => CodecPreference::Auto,
            Some("up_to_h265") => CodecPreference::UpToH265,
            Some("h264") => CodecPreference::H264,
            Some(other) => {
                return Err(OmniError::InvalidInput(format!(
                    "codec must be auto/up_to_h265/h264, got {other:?}"
                )))
            }
        };
        let frame_rate = match self.frame_rate.as_deref() {
            None | Some("fps30") => FrameRatePreference::Fps30,
            Some("fps60") => FrameRatePreference::Fps60,
            Some(other) => {
                return Err(OmniError::InvalidInput(format!(
                    "frame_rate must be fps30/fps60, got {other:?}"
                )))
            }
        };
        Ok(CallPreferences {
            codec,
            resolution: self.resolution.map_or(defaults.resolution, Into::into),
            frame_rate,
            bitrate: self.bitrate.unwrap_or(defaults.bitrate),
            encode_device_key: self.encode_device_key,
            decode_device_key: self.decode_device_key,
        })
    }
}

#[derive(serde::Deserialize)]
struct CallMediaCaptureFormatDto {
    width: u32,
    height: u32,
    fps: u32,
    pixel_format: omni_types::RealtimeVideoPixelFormat,
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct CallMediaFactsDto {
    camera_formats: Vec<CallMediaCaptureFormatDto>,
    /// The module's probe answer (`omni_webrtc_media_probe_json`), as an object.
    probe: Option<serde_json::Value>,
    can_share_screen: bool,
    on_battery: bool,
    cpu_load: omni_types::RealtimeCpuLoad,
}

impl CallMediaFactsDto {
    fn into_facts(self) -> OmniResult<omni_call_media::passport::PlatformFacts> {
        use omni_call_media::passport::{normalize_capture_formats, CaptureFormat, PlatformFacts};
        let formats: Vec<CaptureFormat> = self
            .camera_formats
            .into_iter()
            .map(|format| CaptureFormat {
                width: format.width,
                height: format.height,
                fps: format.fps,
                pixel_format: format.pixel_format,
            })
            .collect();
        let probe = match self.probe {
            None => omni_call_media::probe::NativeProbe::default(),
            Some(value) => omni_call_media::probe::NativeProbe::from_json(&value.to_string())
                .map_err(|error| OmniError::InvalidInput(format!("invalid probe: {error}")))?,
        };
        Ok(PlatformFacts {
            camera_formats: normalize_capture_formats(&formats),
            probe,
            can_share_screen: self.can_share_screen,
            on_battery: self.on_battery,
            cpu_load: self.cpu_load,
        })
    }
}

#[derive(serde::Deserialize)]
struct CallMediaSetupDto {
    dialog_key: String,
    #[serde(default)]
    preferences: CallMediaPreferencesDto,
    #[serde(default)]
    facts: CallMediaFactsDto,
    #[serde(default)]
    start_muted: bool,
    /// `voice` | `computer_out` | `computer_in`.
    #[serde(default)]
    sound: Option<String>,
    #[serde(default)]
    camera_not_needed: bool,
    #[serde(default)]
    microphone_id: Option<String>,
    #[serde(default)]
    speaker_id: Option<String>,
}

impl CallMediaSetupDto {
    fn into_setup(self) -> OmniResult<CallSetup> {
        if self.dialog_key.trim().is_empty() {
            return Err(OmniError::InvalidInput("dialog_key must not be empty".to_string()));
        }
        let sound = match self.sound.as_deref() {
            None | Some("voice") => CallSound::Voice,
            Some("computer_out") => CallSound::SendsComputerSound,
            Some("computer_in") => CallSound::PlaysComputerSound,
            Some(other) => {
                return Err(OmniError::InvalidInput(format!("unknown call sound: {other}")))
            }
        };
        Ok(CallSetup {
            group: call_media_group_id(&self.dialog_key).is_some(),
            dialog_key: self.dialog_key,
            preferences: self.preferences.into_preferences()?,
            facts: self.facts.into_facts()?,
            start_muted: self.start_muted,
            sound,
            camera_not_needed: self.camera_not_needed,
            microphone_id: self.microphone_id,
            speaker_id: self.speaker_id,
        })
    }
}

#[derive(serde::Serialize)]
struct CallMediaStartedDto {
    /// The same dialog's call was already running: nothing was restarted.
    already_running: bool,
    /// Another dialog's call was running and was stopped first.
    replaced: bool,
}

/// The group of a `group:<id>` dialog. A feedback key (`group:<id>#fb:<tag>`) names no call.
fn call_media_group_id(dialog_key: &str) -> Option<&str> {
    dialog_key
        .strip_prefix("group:")
        .filter(|id| !id.is_empty() && !id.contains('#'))
}

/// Start the app's call. Same dialog already running: left as it is (the shell's `WatchDialogAsync`
/// returned early for it). Another dialog: stopped first, outside the core's lock, as
/// `WatchDialogAsync` stopped whatever ran.
fn call_media_start_inner(
    handle: *mut OmniAppHandle,
    setup: CallSetup,
    engine: impl FnOnce() -> Result<(std::sync::Arc<dyn MediaEngine>, Option<std::sync::Arc<NativeMedia>>), String>,
    options: StartOptions,
    #[cfg(test)] script: Option<CallMediaScript>,
) -> OmniResult<CallMediaStartedDto> {
    if !setup.group && setup.dialog_key.trim().to_ascii_lowercase().starts_with("group:") {
        return Err(OmniError::InvalidInput("not a group call's dialog".to_string()));
    }
    let app_id = call_media_app_id(handle)?;
    // Start, stop and free of this app one at a time (never under the core's lock).
    let lifecycle = call_media_lifecycle(app_id);
    let _life = call_media_lock(&lifecycle);
    if let Some(entry) = call_media_calls().get(&app_id) {
        if entry.link.dialog_key == setup.dialog_key && !entry.conductor.is_stopped() {
            return Ok(CallMediaStartedDto {
                already_running: true,
                replaced: false,
            });
        }
    }
    // Everything that can refuse comes before the running call is touched: a start that fails
    // leaves the call that runs alone.
    let (engine, native) = engine().map_err(|error| {
        OmniError::Internal(format!("call media unavailable: {error}"))
    })?;
    // The core's lock: only to resolve the call's send path and the inbound sinks.
    let (sender, inbound) = {
        let core = require_handle(handle)?;
        (
            core.inner.realtime_media_sender(&setup.dialog_key)?,
            core.inner.realtime_media_inbound_handle(),
        )
    };
    let previous = call_media_calls().remove(&app_id);
    let replaced = previous.is_some();
    if let Some(previous) = previous {
        call_media_stop_entry(previous, "replaced");
    }
    let target_id = insert_packet_target(app_id, sender.clone());
    let link = std::sync::Arc::new(FfiCallLink {
        handle: handle as usize,
        dialog_key: setup.dialog_key.clone(),
        target_id,
        feedback_targets: Default::default(),
        app_id,
        sender,
        inbound,
        wired: std::sync::Mutex::new(None),
        #[cfg(test)]
        script,
    });
    let conductor = match Conductor::start(
        engine,
        link.clone(),
        std::sync::Arc::new(SystemClock::new()),
        setup,
        options,
    ) {
        Ok(conductor) => std::sync::Arc::new(conductor),
        Err(error) => {
            remove_packet_targets([target_id]);
            return Err(OmniError::Internal(format!("call media did not start: {error}")));
        }
    };
    let entry = CallMediaEntry {
        conductor,
        link,
        native,
    };
    // Registered only while the handle is live, checked under the registry's lock: a free that
    // retired the handle before this point finds nothing to stop, so this start stops its own.
    let (refused, raced) = {
        let mut calls = call_media_calls();
        if handle_is_live(handle) {
            (None, calls.insert(app_id, entry))
        } else {
            (Some(entry), None)
        }
    };
    if let Some(raced) = raced {
        // Cannot happen under the lifecycle lock; if it ever does, one call per profile: the
        // latest stays (the old one's unwire is owner-checked and leaves ours).
        call_media_stop_entry(raced, "replaced");
    }
    if let Some(refused) = refused {
        call_media_stop_entry(refused, "core_freed");
        return Err(OmniError::InvalidInput(HANDLE_FREED.to_string()));
    }
    Ok(CallMediaStartedDto {
        already_running: false,
        replaced,
    })
}

fn call_media_start_impl(handle: *mut OmniAppHandle, setup_json: *const c_char) -> OmniResult<CallMediaStartedDto> {
    let setup: CallMediaSetupDto = parse_json_request(setup_json, "call media setup")?;
    let setup = setup.into_setup()?;
    call_media_start_inner(
        handle,
        setup,
        || {
            let native = call_media_native()?;
            let engine: std::sync::Arc<dyn MediaEngine> =
                std::sync::Arc::new(NativeEngine::new(native.clone()));
            Ok((engine, Some(native)))
        },
        StartOptions::default(),
        #[cfg(test)]
        None,
    )
}

#[derive(serde::Serialize)]
struct CallMediaStoppedDto {
    stopped: bool,
}

fn call_media_stop_impl(handle: *mut OmniAppHandle) -> OmniResult<CallMediaStoppedDto> {
    let app_id = call_media_app_id(handle)?;
    let lifecycle = call_media_lifecycle(app_id);
    let _life = call_media_lock(&lifecycle);
    Ok(CallMediaStoppedDto {
        stopped: call_media_stop_app(app_id, "local"),
    })
}

#[derive(serde::Serialize)]
struct CallMediaVideoSourceDto {
    /// `camera` | `screen`.
    kind: &'static str,
    width: u32,
    height: u32,
    fps: u32,
    pixel_format: omni_types::RealtimeVideoPixelFormat,
    generation: u64,
}

#[derive(serde::Serialize)]
struct CallMediaSendTargetDto {
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
}

#[derive(serde::Serialize)]
struct CallMediaSnapshotDto {
    dialog_key: String,
    change: u64,
    running: bool,
    path_lost: bool,
    remote_video_present: bool,
    wanted_video_source: Option<CallMediaVideoSourceDto>,
    local_video_active: bool,
    camera_requested: bool,
    screen_share_requested: bool,
    /// Our screen share's sound: `off` | `on` | `unavailable`.
    share_sound: &'static str,
    /// Someone's screen share is coming in with sound.
    share_sound_arrives: bool,
    muted: bool,
    microphone_silent: bool,
    hardware_fault: bool,
    /// `camera_unavailable` | `screen_share_unavailable` | `microphone_closed`.
    degrade: Option<&'static str>,
    sender_epoch: u64,
    receiver_epoch: u64,
    send_target: CallMediaSendTargetDto,
    /// The encoder that runs, by its own name.
    encoder: Option<String>,
    /// A group call's senders; empty in a 1:1 call.
    group_senders: Vec<CallMediaGroupSenderDto>,
    diagnostics: String,
}

#[derive(serde::Serialize)]
struct CallMediaGroupSenderDto {
    /// The sender tag, lowercase hex.
    tag: String,
    epoch: u64,
    has_video: bool,
    /// The codec of their picture, while one is being shown.
    shown_codec: Option<String>,
}

#[derive(serde::Serialize)]
struct CallMediaGroupLevelsDto {
    /// Our microphone (0 while muted).
    own: f32,
    /// Sender tag (lowercase hex) → level.
    senders: std::collections::BTreeMap<String, f32>,
}

fn call_media_snapshot_dto(dialog_key: &str, snapshot: MediaSnapshot) -> CallMediaSnapshotDto {
    use omni_call_media::{DegradeKey, VideoSourceKind};
    CallMediaSnapshotDto {
        dialog_key: dialog_key.to_string(),
        change: snapshot.change,
        running: snapshot.running,
        path_lost: snapshot.path_lost,
        remote_video_present: snapshot.remote_video_present,
        wanted_video_source: snapshot.wanted_video_source.map(|source| CallMediaVideoSourceDto {
            kind: match source.kind {
                VideoSourceKind::Camera => "camera",
                VideoSourceKind::Screen => "screen",
            },
            width: source.width,
            height: source.height,
            fps: source.fps,
            pixel_format: source.pixel_format,
            generation: source.generation,
        }),
        local_video_active: snapshot.local_video_active,
        camera_requested: snapshot.camera_requested,
        screen_share_requested: snapshot.screen_share_requested,
        share_sound: match snapshot.share_sound {
            omni_call_media::ShareSound::Off => "off",
            omni_call_media::ShareSound::On => "on",
            omni_call_media::ShareSound::Unavailable => "unavailable",
        },
        share_sound_arrives: snapshot.share_sound_arrives,
        muted: snapshot.muted,
        microphone_silent: snapshot.microphone_silent,
        hardware_fault: snapshot.hardware_fault,
        degrade: snapshot.degrade.map(|degrade| match degrade {
            DegradeKey::CameraUnavailable => "camera_unavailable",
            DegradeKey::ScreenShareUnavailable => "screen_share_unavailable",
            DegradeKey::MicrophoneClosed => "microphone_closed",
        }),
        sender_epoch: snapshot.sender_epoch,
        receiver_epoch: snapshot.receiver_epoch,
        send_target: CallMediaSendTargetDto {
            width: snapshot.send_target.width,
            height: snapshot.send_target.height,
            fps: snapshot.send_target.fps,
            bitrate_bps: snapshot.send_target.bitrate_bps,
        },
        encoder: snapshot.encoder,
        group_senders: snapshot
            .group_senders
            .iter()
            .map(|sender| CallMediaGroupSenderDto {
                tag: omni_call_media::tag_hex(&sender.tag),
                epoch: sender.epoch,
                has_video: sender.has_video,
                shown_codec: sender
                    .shown_codec
                    .map(|codec| omni_call_media::passport::codec_name(codec).to_string()),
            })
            .collect(),
        diagnostics: snapshot.diagnostics,
    }
}

/// `None` when the app runs no call.
fn call_media_snapshot_impl(handle: *mut OmniAppHandle) -> OmniResult<Option<CallMediaSnapshotDto>> {
    let app_id = call_media_app_id(handle)?;
    let call = call_media_calls()
        .get(&app_id)
        .map(|entry| (entry.conductor.clone(), entry.link.dialog_key.clone()));
    Ok(call.map(|(conductor, dialog_key)| call_media_snapshot_dto(&dialog_key, conductor.snapshot())))
}

/// The longest one wait_change blocks.
const CALL_MEDIA_WAIT_MAX_MS: u64 = 60_000;

/// 0: no call (or the handle is gone) — returned at once.
fn call_media_wait_change_impl(handle: *mut OmniAppHandle, seen: u64, timeout_ms: u64) -> u64 {
    match call_media_conductor(handle) {
        Ok(Some(conductor)) => conductor.wait_change(
            seen,
            std::time::Duration::from_millis(timeout_ms.min(CALL_MEDIA_WAIT_MAX_MS)),
        ),
        _ => 0,
    }
}

#[derive(serde::Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum CallMediaCommandDto {
    SetMuted {
        muted: bool,
    },
    /// 0 (silent) to 1 (as it comes): what this side plays.
    SetPlaybackVolume {
        volume: f32,
    },
    /// Whether our screen share goes with what the computer plays.
    SetShareSound {
        on: bool,
    },
    /// The same as the playback's, for the others' screen shares alone.
    SetShareVolume {
        volume: f32,
    },
    WantVideo {
        /// `none` | `camera` | `screen` | `stop_screen_share`.
        want: String,
        /// `screen`: the screen's size, and a size picked for it.
        #[serde(default)]
        source: Option<CallMediaResolutionDto>,
        #[serde(default)]
        requested: Option<CallMediaResolutionDto>,
    },
    VideoSourceStarted {
        generation: u64,
        /// The camera's profile rate; absent for a screen (it delivers on change).
        #[serde(default)]
        declared_fps: Option<u32>,
    },
    VideoSourceFailed {
        generation: u64,
        #[serde(default)]
        reason: String,
    },
    UpdatePreferences {
        preferences: CallMediaPreferencesDto,
    },
    UpdatePlatformFacts {
        facts: CallMediaFactsDto,
    },
    SetScreenShareResolution {
        width: u32,
        height: u32,
    },
}

fn call_media_command_impl(handle: *mut OmniAppHandle, command_json: *const c_char) -> OmniResult<()> {
    use omni_call_media::passport::Resolution;
    use omni_call_media::{PreferenceError, VideoWant};
    let command: CallMediaCommandDto = parse_json_request(command_json, "call media command")?;
    let conductor = call_media_conductor(handle)?
        .ok_or_else(|| OmniError::InvalidInput("no call media is running".to_string()))?;
    match command {
        CallMediaCommandDto::SetMuted { muted } => conductor.set_muted(muted),
        CallMediaCommandDto::SetPlaybackVolume { volume } => conductor.set_playback_volume(volume),
        CallMediaCommandDto::SetShareSound { on } => conductor.set_share_sound(on),
        CallMediaCommandDto::SetShareVolume { volume } => conductor.set_share_volume(volume),
        CallMediaCommandDto::WantVideo {
            want,
            source,
            requested,
        } => {
            let want = match want.as_str() {
                "none" => VideoWant::None,
                "camera" => VideoWant::Camera,
                "stop_screen_share" => VideoWant::StopScreenShare,
                "screen" => VideoWant::Screen {
                    source: source.map(Resolution::from).ok_or_else(|| {
                        OmniError::InvalidInput("want screen needs the screen's source size".to_string())
                    })?,
                    requested: requested.map(Resolution::from),
                },
                other => {
                    return Err(OmniError::InvalidInput(format!(
                        "want must be none/camera/screen/stop_screen_share, got {other:?}"
                    )))
                }
            };
            conductor.want_video(want);
        }
        CallMediaCommandDto::VideoSourceStarted {
            generation,
            declared_fps,
        } => conductor.video_source_started(generation, declared_fps),
        CallMediaCommandDto::VideoSourceFailed { generation, reason } => {
            conductor.video_source_failed(generation, &reason)
        }
        CallMediaCommandDto::UpdatePreferences { preferences } => conductor
            .update_preferences(preferences.into_preferences()?)
            .map_err(|error| match error {
                PreferenceError::CameraCannotServe => OmniError::InvalidInput(
                    "camera_cannot_serve: the camera cannot serve this size and frame rate".to_string(),
                ),
            })?,
        CallMediaCommandDto::UpdatePlatformFacts { facts } => {
            conductor.update_platform_facts(facts.into_facts()?)
        }
        CallMediaCommandDto::SetScreenShareResolution { width, height } => {
            conductor.set_screen_share_resolution(Resolution::new(width, height))
        }
    }
    Ok(())
}

// ---- Leases ------------------------------------------------------------------------------------

/// A receiver's drained frame that did not fit the caller's buffer, kept for the next drain.
#[derive(Default)]
struct CallMediaDrain {
    buffer: Vec<u8>,
    frame: Option<DecodedFrame>,
}

enum CallMediaLease {
    Sender(SenderLease),
    Receiver {
        lease: ReceiverLease,
        drain: std::sync::Mutex<CallMediaDrain>,
    },
}

/// A lease the shell holds by id. The session behind it lives until the conductor let it go AND
/// this entry (and any call in flight on it) is gone — even after the call stops.
struct CallMediaLeaseEntry {
    app_id: u64,
    native: Option<std::sync::Arc<NativeMedia>>,
    lease: CallMediaLease,
}

type CallMediaLeases =
    std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<CallMediaLeaseEntry>>>;

/// Leases handed to the shell: id → lease. Process-wide; an entry goes when the shell releases it
/// or when its app is freed. Ids are never reused.
fn call_media_leases(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<u64, std::sync::Arc<CallMediaLeaseEntry>>> {
    static LEASES: std::sync::OnceLock<CallMediaLeases> = std::sync::OnceLock::new();
    LEASES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn call_media_lease(id: u64) -> Option<std::sync::Arc<CallMediaLeaseEntry>> {
    call_media_leases().get(&id).cloned()
}

/// Hand a lease out, only while the handle is live — checked under the lease table's lock, which
/// the free takes (after retiring the handle) to drop the app's leases: a lease made while the free
/// ran is dropped here instead of outliving the core. 0 when refused.
fn call_media_register_lease(
    handle: *mut OmniAppHandle,
    app_id: u64,
    native: Option<std::sync::Arc<NativeMedia>>,
    lease: CallMediaLease,
) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let entry = std::sync::Arc::new(CallMediaLeaseEntry {
        app_id,
        native,
        lease,
    });
    let refused = {
        let mut leases = call_media_leases();
        if handle_is_live(handle) {
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            leases.insert(id, entry);
            return id;
        }
        entry
    };
    // Outside the table's lock: the last reference destroys the session.
    drop(refused);
    0
}

/// Which session of the call a lease is asked for.
enum CallMediaLeaseOf {
    Sender,
    Receiver,
    GroupReceiver(omni_call_media::SenderTag),
}

/// A sender tag as the shell names it: 16 hex digits.
fn call_media_parse_tag(text: &str) -> Option<omni_call_media::SenderTag> {
    if text.len() != 16 || !text.is_ascii() {
        return None;
    }
    let mut tag = [0u8; 8];
    for (index, byte) in tag.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(tag)
}

/// `None`: no group call, or its router is being changed (the shell keeps its last reading).
fn call_media_group_levels_impl(handle: *mut OmniAppHandle) -> OmniResult<Option<CallMediaGroupLevelsDto>> {
    let levels = call_media_conductor(handle)?.and_then(|conductor| conductor.group_levels());
    Ok(levels.map(|levels| CallMediaGroupLevelsDto {
        own: levels.own,
        senders: levels
            .senders
            .iter()
            .map(|(tag, level)| (omni_call_media::tag_hex(tag), *level))
            .collect(),
    }))
}

/// 0: no call, or it has no such session now.
fn call_media_acquire_lease_impl(handle: *mut OmniAppHandle, of: &CallMediaLeaseOf) -> u64 {
    let Ok(app_id) = call_media_app_id(handle) else {
        return 0;
    };
    let Some((conductor, native)) = call_media_calls()
        .get(&app_id)
        .map(|entry| (entry.conductor.clone(), entry.native.clone()))
    else {
        return 0;
    };
    let receiver = match of {
        CallMediaLeaseOf::Sender => None,
        CallMediaLeaseOf::Receiver => conductor.receiver_lease(),
        CallMediaLeaseOf::GroupReceiver(tag) => conductor.group_receiver_lease(tag),
    };
    let lease = match of {
        CallMediaLeaseOf::Sender => conductor.sender_lease().map(CallMediaLease::Sender),
        _ => receiver.map(|lease| CallMediaLease::Receiver {
            lease,
            drain: std::sync::Mutex::new(CallMediaDrain::default()),
        }),
    };
    lease.map_or(0, |lease| call_media_register_lease(handle, app_id, native, lease))
}

fn call_media_release_lease_impl(id: u64) {
    let entry = call_media_leases().remove(&id);
    // Outside the table's lock: the last reference destroys the session (on a reaper thread).
    drop(entry);
}

fn call_media_lease_error_code(error: &LeaseError) -> i32 {
    match error {
        LeaseError::Retired => OMNI_CALL_MEDIA_RETIRED,
        LeaseError::Reentered => OMNI_CALL_MEDIA_REENTERED,
        LeaseError::Engine(error) => OMNI_CALL_MEDIA_MODULE_BASE + error.status,
    }
}

fn call_media_module_code(status: omni_call_media::native::Status) -> i32 {
    if status == omni_call_media::native::STATUS_OK {
        OMNI_CALL_MEDIA_OK
    } else {
        OMNI_CALL_MEDIA_MODULE_BASE + status
    }
}

/// Bytes a plane of `rows` rows `stride` apart, the last `row_bytes` long, spans; `None` when the
/// numbers do not make a plane.
fn call_media_plane_len(stride: i32, rows: u32, row_bytes: u64) -> Option<usize> {
    let stride = u64::try_from(stride).ok()?;
    if rows == 0 || stride < row_bytes {
        return None;
    }
    let len = stride.checked_mul(u64::from(rows) - 1)?.checked_add(row_bytes)?;
    usize::try_from(len).ok()
}

/// # Safety
/// `plane` must be readable for `len` bytes (the caller's frame, as its strides and size say).
unsafe fn call_media_plane<'a>(plane: *const u8, len: usize) -> Option<&'a [u8]> {
    (!plane.is_null()).then(|| std::slice::from_raw_parts(plane, len))
}

fn call_media_dims(width: i32, height: i32) -> Option<(u32, u32)> {
    let width = u32::try_from(width).ok().filter(|width| *width > 0)?;
    let height = u32::try_from(height).ok().filter(|height| *height > 0)?;
    Some((width, height))
}

fn call_media_push(
    id: u64,
    out_width: *mut i32,
    out_height: *mut i32,
    push: impl FnOnce(&SenderLease) -> Option<Result<PushOutcome, LeaseError>>,
) -> i32 {
    let Some(entry) = call_media_lease(id) else {
        return OMNI_CALL_MEDIA_UNKNOWN_LEASE;
    };
    let CallMediaLease::Sender(lease) = &entry.lease else {
        return OMNI_CALL_MEDIA_UNKNOWN_LEASE;
    };
    match push(lease) {
        None => OMNI_CALL_MEDIA_INVALID_ARGUMENT,
        Some(Ok(PushOutcome::Sent { width, height })) => {
            if !out_width.is_null() {
                unsafe { *out_width = width as i32 };
            }
            if !out_height.is_null() {
                unsafe { *out_height = height as i32 };
            }
            OMNI_CALL_MEDIA_OK
        }
        Some(Ok(PushOutcome::Skipped)) => OMNI_CALL_MEDIA_SKIPPED,
        Some(Err(error)) => call_media_lease_error_code(&error),
    }
}

#[allow(clippy::too_many_arguments)]
fn call_media_push_nv12_impl(
    id: u64,
    y: *const u8,
    y_stride: i32,
    uv: *const u8,
    uv_stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    call_media_push(id, out_width, out_height, |lease| {
        let (width, height) = call_media_dims(width, height)?;
        let chroma_rows = height.div_ceil(2);
        let chroma_bytes = u64::from(width.div_ceil(2)) * 2;
        let y_len = call_media_plane_len(y_stride, height, u64::from(width))?;
        let uv_len = call_media_plane_len(uv_stride, chroma_rows, chroma_bytes)?;
        // SAFETY: the caller's planes, of the size their strides and the frame's size give.
        let (y, uv) = unsafe { (call_media_plane(y, y_len)?, call_media_plane(uv, uv_len)?) };
        Some(lease.push_nv12(Nv12 {
            y,
            y_stride: y_stride as u32,
            uv,
            uv_stride: uv_stride as u32,
            width,
            height,
        }))
    })
}

fn call_media_push_bgra_impl(
    id: u64,
    data: *const u8,
    stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    call_media_push(id, out_width, out_height, |lease| {
        let (width, height) = call_media_dims(width, height)?;
        let len = call_media_plane_len(stride, height, u64::from(width) * 4)?;
        // SAFETY: as in nv12.
        let data = unsafe { call_media_plane(data, len)? };
        Some(lease.push_bgra(Bgra {
            data,
            stride: stride as u32,
            width,
            height,
        }))
    })
}

#[allow(clippy::too_many_arguments)]
fn call_media_push_i420_impl(
    id: u64,
    y: *const u8,
    y_stride: i32,
    u: *const u8,
    u_stride: i32,
    v: *const u8,
    v_stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    call_media_push(id, out_width, out_height, |lease| {
        let (width, height) = call_media_dims(width, height)?;
        let chroma_rows = height.div_ceil(2);
        let chroma_bytes = u64::from(width.div_ceil(2));
        let y_len = call_media_plane_len(y_stride, height, u64::from(width))?;
        let u_len = call_media_plane_len(u_stride, chroma_rows, chroma_bytes)?;
        let v_len = call_media_plane_len(v_stride, chroma_rows, chroma_bytes)?;
        // SAFETY: as in nv12.
        let (y, u, v) = unsafe {
            (
                call_media_plane(y, y_len)?,
                call_media_plane(u, u_len)?,
                call_media_plane(v, v_len)?,
            )
        };
        Some(lease.push_i420(I420 {
            y,
            y_stride: y_stride as u32,
            u,
            u_stride: u_stride as u32,
            v,
            v_stride: v_stride as u32,
            width,
            height,
        }))
    })
}

/// A receiver lease call: the entry, or the code to answer.
fn call_media_receiver(
    id: u64,
    call: impl FnOnce(&CallMediaLeaseEntry, &ReceiverLease, &std::sync::Mutex<CallMediaDrain>) -> i32,
) -> i32 {
    let Some(entry) = call_media_lease(id) else {
        return OMNI_CALL_MEDIA_UNKNOWN_LEASE;
    };
    let CallMediaLease::Receiver { lease, drain } = &entry.lease else {
        return OMNI_CALL_MEDIA_UNKNOWN_LEASE;
    };
    call(&entry, lease, drain)
}

fn call_media_presented_size_impl(id: u64, out_width: *mut i32, out_height: *mut i32) -> i32 {
    call_media_receiver(id, |_, lease, _| match lease.presented_size() {
        None => OMNI_CALL_MEDIA_SKIPPED,
        Some(_) if out_width.is_null() || out_height.is_null() => OMNI_CALL_MEDIA_INVALID_ARGUMENT,
        Some((width, height)) => {
            // SAFETY: both out pointers are the caller's, checked above.
            unsafe {
                *out_width = i32::try_from(width).unwrap_or(i32::MAX);
                *out_height = i32::try_from(height).unwrap_or(i32::MAX);
            }
            OMNI_CALL_MEDIA_OK
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn call_media_drain_bgra_impl(
    id: u64,
    buffer: *mut u8,
    buffer_len: usize,
    out_len: *mut usize,
    out_width: *mut i32,
    out_height: *mut i32,
    out_rtp_timestamp: *mut u32,
    out_timestamp_us: *mut i64,
) -> i32 {
    call_media_receiver(id, |_, lease, drain| {
        let mut drain = drain.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if drain.frame.is_none() {
            let CallMediaDrain { buffer, frame } = &mut *drain;
            match lease.drain_bgra(buffer) {
                Ok(Some(drained)) => *frame = Some(drained),
                Ok(None) => return OMNI_CALL_MEDIA_SKIPPED,
                Err(error) => return call_media_lease_error_code(&error),
            }
        }
        let Some(frame) = drain.frame else {
            return OMNI_CALL_MEDIA_SKIPPED;
        };
        let len = drain.buffer.len();
        // SAFETY: each out pointer is the caller's, null-checked.
        unsafe {
            if !out_len.is_null() {
                *out_len = len;
            }
            if !out_width.is_null() {
                *out_width = frame.width as i32;
            }
            if !out_height.is_null() {
                *out_height = frame.height as i32;
            }
            if !out_rtp_timestamp.is_null() {
                *out_rtp_timestamp = frame.rtp_timestamp;
            }
            if !out_timestamp_us.is_null() {
                *out_timestamp_us = frame.timestamp_us;
            }
        }
        if buffer.is_null() || buffer_len < len {
            return OMNI_CALL_MEDIA_BUFFER_TOO_SMALL;
        }
        // SAFETY: the caller's buffer holds `buffer_len >= len` bytes.
        unsafe { std::ptr::copy_nonoverlapping(drain.buffer.as_ptr(), buffer, len) };
        drain.frame = None;
        OMNI_CALL_MEDIA_OK
    })
}

/// A renderer call of the module on the receiver's session, inside the lease (serialized with the
/// other session calls and watched for one that never returns). `NOT_IMPLEMENTED` without the module.
fn call_media_render_call(
    id: u64,
    call: impl FnOnce(&NativeMedia, *mut omni_call_media::native::RawSession) -> omni_call_media::native::Status,
) -> i32 {
    call_media_receiver(id, |entry, lease, _| {
        let Some(native) = entry.native.as_deref() else {
            return OMNI_CALL_MEDIA_MODULE_BASE + omni_call_media::native::STATUS_NOT_IMPLEMENTED;
        };
        match lease.with_raw(|session| call(native, session as *mut _)) {
            Ok(status) => call_media_module_code(status),
            Err(error) => call_media_lease_error_code(&error),
        }
    })
}

fn call_media_attach_renderer_impl(
    id: u64,
    width: i32,
    height: i32,
    out_swapchain: *mut *mut std::ffi::c_void,
) -> i32 {
    if out_swapchain.is_null() {
        return OMNI_CALL_MEDIA_INVALID_ARGUMENT;
    }
    unsafe { *out_swapchain = std::ptr::null_mut() };
    // SAFETY: the session is live inside the lease's call; `out_swapchain` is the caller's.
    call_media_render_call(id, |native, session| unsafe {
        (native.session_attach_video_renderer)(session, width, height, out_swapchain)
    })
}

fn call_media_render_attached_impl(id: u64, out_presented: *mut u8) -> i32 {
    if !out_presented.is_null() {
        unsafe { *out_presented = 0 };
    }
    let mut presented = false;
    // SAFETY: the session is live inside the lease's call.
    let code = call_media_render_call(id, |native, session| unsafe {
        (native.session_render_attached_video)(session, &mut presented)
    });
    if code == OMNI_CALL_MEDIA_OK && presented {
        if let Some(entry) = call_media_lease(id) {
            if let CallMediaLease::Receiver { lease, .. } = &entry.lease {
                lease.frame_presented();
            }
        }
        if !out_presented.is_null() {
            unsafe { *out_presented = 1 };
        }
    }
    code
}
