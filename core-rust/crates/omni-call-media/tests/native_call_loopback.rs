//! Two real 1:1 call conductors against the REAL native media module, in one process, wired to each
//! other through a loopback link: the core's call path proven with the module before any shell is
//! switched to it.
//!
//! The test plays both shells: A answers the camera request and pushes synthetic NV12 frames
//! through its sender lease; B takes receiver leases and drains BGRA frames. Between them a
//! loopback link hands every packet one side's module emits to the other side's router on a pump
//! thread (as the core's network thread would), and a shared in-test negotiator stands in for
//! `omni-app`'s selection (that function is private to `omni-app`; this one is the smallest that
//! gives two passports a valid selection, built on the same public codec choice).
//!
//! Run: `OMNI_WEBRTC_MEDIA_DLL=<path to omni_webrtc_media.dll> cargo test -p omni-call-media
//! --test native_call_loopback -- --ignored --nocapture`.

use omni_call_media::engine::{MediaEngine, NativeEngine, Nv12, Sink};
use omni_call_media::native::NativeMedia;
use omni_call_media::passport::{CallPreferences, CaptureFormat, PlatformFacts, Resolution};
use omni_call_media::probe::NativeProbe;
use omni_call_media::{
    CallLink, CallSetup, Clock, Conductor, LeaseError, PushOutcome, StartOptions, SystemClock,
    VideoWant,
};
use omni_types::{
    choose_video_codec, default_video_payload_type, video_codec_bitrate_percent, RealtimeCpuLoad,
    RealtimeMediaCapabilitiesV1, RealtimeMediaNegotiationSnapshot, RealtimeMediaNegotiationStatus,
    RealtimeMediaSelectionV1, RealtimeVideoBitrateLevel, RealtimeVideoPixelFormat,
    RealtimeVideoProfileCapabilityV1, RealtimeVideoSelectionV1, RealtimeVideoStreamV1,
    VideoContent, VideoStreamShape,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const AUDIO_PAYLOAD_TYPE: u8 = 111;
/// Sound that also carries the packet before it.
const AUDIO_RED_PAYLOAD_TYPE: u8 = 63;
/// The module's FlexFEC payload type (`kOmniVideoFlexfecPayloadType`).
const FLEXFEC_PAYLOAD_TYPE: u8 = 104;
const FIRST: Resolution = Resolution::new(640, 360);
const SECOND: Resolution = Resolution::new(320, 180);
/// The transport's ceiling and the seal's overhead, as `omni-app` takes them off the passports'
/// datagram size (REALTIME_MEDIA_DATAGRAM_SAFE_BYTES - CALL_MEDIA_SEAL_OVERHEAD_BYTES).
const SEALED_DATAGRAM_BYTES: u32 = 1000 - (12 + 16 + 64);

/// A frame of this size as the receiver may show it: whole, or cropped to multiples of 16 (the
/// module's hardware encoders ask libwebrtc for 16-aligned sides, `requested_resolution_alignment`,
/// and the encoder crops the picture to them).
fn is_size(frame: &Decoded, size: Resolution) -> bool {
    (frame.width == size.width && frame.height == size.height)
        || (frame.width == size.width & !15 && frame.height == size.height & !15)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// What both sides share: the clock of the test, the trace, the path.

struct Shared {
    origin: Instant,
    traces: Mutex<Vec<String>>,
    /// The path between A and B: down drops every packet both ways.
    path_up: AtomicBool,
    /// The pumps end.
    done: AtomicBool,
}

impl Shared {
    fn ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    fn trace(&self, side: &str, area: &str, line: &str) {
        let entry = format!("{:>6}ms {side} [{area}] {line}", self.ms());
        lock(&self.traces).push(entry);
    }

    fn find_trace(&self, side: &str, area: &str, needle: &str, after: usize) -> Option<String> {
        let prefix = format!(" {side} [{area}] ");
        lock(&self.traces)
            .iter()
            .skip(after)
            .find(|line| line.contains(&prefix) && line.contains(needle))
            .cloned()
    }

    fn trace_len(&self) -> usize {
        lock(&self.traces).len()
    }
}

/// Prints the collected trace when the test fails (a panic on the thread that owns it).
struct TraceOnFailure(Arc<Shared>);

impl Drop for TraceOnFailure {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("---- trace (test failed) ----");
            for line in lock(&self.0.traces).iter() {
                eprintln!("{line}");
            }
            eprintln!("---- end of trace ----");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The loopback: one direction per side. The module calls `loopback_sink` on its own threads; the
// packet is queued and a pump thread delivers it to the peer's router (whatever it wired).

#[derive(Default)]
struct Counters {
    packets: AtomicU64,
    bytes: AtomicU64,
    audio_packets: AtomicU64,
    audio_bytes: AtomicU64,
    video_packets: AtomicU64,
    rtcp_packets: AtomicU64,
    delivered: AtomicU64,
    dropped_path_down: AtomicU64,
    dropped_unwired: AtomicU64,
    dropped_lossy: AtomicU64,
    fec_packets: AtomicU64,
}

impl Counters {
    fn line(&self) -> String {
        format!(
            "packets={} bytes={} audio={}({} B) video={} fec={} rtcp={} delivered={} dropped_path_down={} dropped_unwired={} dropped_lossy={}",
            self.packets.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.audio_packets.load(Ordering::Relaxed),
            self.audio_bytes.load(Ordering::Relaxed),
            self.video_packets.load(Ordering::Relaxed),
            self.fec_packets.load(Ordering::Relaxed),
            self.rtcp_packets.load(Ordering::Relaxed),
            self.delivered.load(Ordering::Relaxed),
            self.dropped_path_down.load(Ordering::Relaxed),
            self.dropped_unwired.load(Ordering::Relaxed),
            self.dropped_lossy.load(Ordering::Relaxed),
        )
    }
}

/// One direction's outlet. Leaked: the module may call a sink after the call ended (see `Sink`).
struct Outlet {
    queue: mpsc::Sender<Vec<u8>>,
    counters: Counters,
}

unsafe extern "C" fn loopback_sink(context: *mut c_void, packet: *const u8, packet_len: usize) {
    if context.is_null() || packet.is_null() || packet_len == 0 {
        return;
    }
    // SAFETY: the context is a leaked `Outlet` (lives for the process); the module hands a packet
    // of `packet_len` bytes valid for this call.
    let (outlet, bytes) = unsafe {
        (
            &*(context as *const Outlet),
            std::slice::from_raw_parts(packet, packet_len),
        )
    };
    let counters = &outlet.counters;
    counters.packets.fetch_add(1, Ordering::Relaxed);
    counters
        .bytes
        .fetch_add(packet_len as u64, Ordering::Relaxed);
    if packet_len >= 2 && bytes[0] >> 6 == 2 {
        let second = bytes[1];
        if (200..=207).contains(&second) {
            counters.rtcp_packets.fetch_add(1, Ordering::Relaxed);
        } else if matches!(second & 0x7f, AUDIO_PAYLOAD_TYPE | AUDIO_RED_PAYLOAD_TYPE) {
            counters.audio_packets.fetch_add(1, Ordering::Relaxed);
            counters
                .audio_bytes
                .fetch_add(packet_len as u64, Ordering::Relaxed);
        } else if second & 0x7f == FLEXFEC_PAYLOAD_TYPE {
            counters.fec_packets.fetch_add(1, Ordering::Relaxed);
        } else {
            counters.video_packets.fetch_add(1, Ordering::Relaxed);
        }
    }
    // After the pumps ended nobody reads: the packet is dropped.
    let _ = outlet.queue.send(bytes.to_vec());
}

/// Where a side's router takes its inbound packets. Held during a delivery, so an unwire returns
/// only when none is in flight.
#[derive(Default)]
struct Inbound {
    sink: Mutex<Option<Sink>>,
}

fn spawn_pump(
    name: &str,
    queue: mpsc::Receiver<Vec<u8>>,
    outlet: &'static Outlet,
    peer: Arc<Inbound>,
    shared: Arc<Shared>,
) -> JoinHandle<()> {
    // A lossy path for a FEC/NACK comparison: OMNI_LOOPBACK_LOSS_PERCENT drops that share of
    // packets each way, at random (a fixed seed per pump, so two runs drop alike).
    let loss_percent: u64 = std::env::var("OMNI_LOOPBACK_LOSS_PERCENT")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0)
        .min(100);
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15 ^ name.len() as u64;
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            while !shared.done.load(Ordering::Acquire) {
                let Ok(packet) = queue.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                if loss_percent > 0 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    if rng % 100 < loss_percent {
                        outlet
                            .counters
                            .dropped_lossy
                            .fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                if !shared.path_up.load(Ordering::Acquire) {
                    outlet
                        .counters
                        .dropped_path_down
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let wired = lock(&peer.sink);
                match *wired {
                    Some(sink) => {
                        // SAFETY: the peer's router entry, wired by its conductor and not unwired
                        // while we hold the slot.
                        unsafe {
                            (sink.sink)(sink.context as *mut c_void, packet.as_ptr(), packet.len())
                        };
                        outlet.counters.delivered.fetch_add(1, Ordering::Relaxed);
                    }
                    None => {
                        outlet
                            .counters
                            .dropped_unwired
                            .fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        })
        .expect("spawn a pump")
}

// ---------------------------------------------------------------------------------------------
// The negotiator both sides share (the core's role: store passports, compute the selection).

const SIDES: [&str; 2] = ["A", "B"];

#[derive(Default)]
struct NegotiationState {
    capabilities: [Option<RealtimeMediaCapabilitiesV1>; 2],
    selected: Option<RealtimeMediaSelectionV1>,
    publishes: [u32; 2],
}

struct Negotiator {
    dialog_key: String,
    state: Mutex<NegotiationState>,
}

fn unix_ms() -> i64 {
    SystemClock::new().unix_ms()
}

/// `omni-app`'s sender format: its preference inside its own range, both sides even.
fn sender_format(video: &RealtimeVideoProfileCapabilityV1) -> (u32, u32, u32) {
    let axis = |min: u32, preferred: u32, max: u32| {
        let max = max.max(1);
        preferred.clamp(min.max(1).min(max), max)
    };
    let even = |side: u32| (side & !1).max(2);
    (
        even(axis(
            video.min_width,
            video.preferred_width,
            video.max_width,
        )),
        even(axis(
            video.min_height,
            video.preferred_height,
            video.max_height,
        )),
        axis(video.min_fps, video.preferred_fps, video.max_fps).clamp(1, 60),
    )
}

/// `omni-app`'s H.264 bitrate rungs.
fn h264_bitrate(width: u32, height: u32, fps: u32, content: VideoContent) -> u32 {
    let fps = match content {
        VideoContent::Screen => fps.max(30),
        VideoContent::Camera => fps,
    };
    match width.saturating_mul(height).saturating_mul(fps) {
        value if value >= 1920 * 1080 * 45 => 15_000_000,
        value if value >= 1920 * 1080 * 24 => 12_000_000,
        value if value >= 1280 * 720 * 24 => 6_000_000,
        value if value >= 854 * 480 * 24 => 3_000_000,
        _ => 1_800_000,
    }
}

impl Negotiator {
    fn new(dialog_key: &str) -> Self {
        Self {
            dialog_key: dialog_key.to_string(),
            state: Mutex::new(NegotiationState::default()),
        }
    }

    fn publish(
        &self,
        side: usize,
        mut capabilities: RealtimeMediaCapabilitiesV1,
    ) -> RealtimeMediaNegotiationSnapshot {
        capabilities.capabilities_id = format!("caps-{}", SIDES[side]);
        let mut state = lock(&self.state);
        state.capabilities[side] = Some(capabilities);
        state.publishes[side] += 1;
        state.selected = match (&state.capabilities[0], &state.capabilities[1]) {
            (Some(a), Some(b)) => Some(self.select(a, b)),
            _ => None,
        };
        Self::snapshot_of(&self.dialog_key, &state, side)
    }

    /// A minimal `select_realtime_media_configuration`: the datagram budget, then per direction
    /// the sender's format and the codec `choose_video_codec` gives it (no shrinking to decode
    /// limits: the two passports are the same machine's).
    fn select(
        &self,
        a: &RealtimeMediaCapabilitiesV1,
        b: &RealtimeMediaCapabilitiesV1,
    ) -> RealtimeMediaSelectionV1 {
        let max_datagram_bytes = a
            .max_datagram_bytes
            .min(b.max_datagram_bytes)
            .min(1200)
            .min(SEALED_DATAGRAM_BYTES);
        let video = match (&a.video, &b.video) {
            (Some(a_video), Some(b_video)) => {
                let pixel_format = [
                    RealtimeVideoPixelFormat::Nv12,
                    RealtimeVideoPixelFormat::I420,
                    RealtimeVideoPixelFormat::Bgra,
                ]
                .into_iter()
                .find(|format| {
                    a_video.pixel_formats.contains(format) && b_video.pixel_formats.contains(format)
                });
                let mut streams = Vec::new();
                for (sender, sender_video, receiver) in [(a, a_video, b), (b, b_video, a)] {
                    if !sender_video.can_send_video {
                        continue;
                    }
                    let (width, height, fps) = sender_format(sender_video);
                    let h264 = h264_bitrate(width, height, fps, sender.content);
                    let shape = VideoStreamShape {
                        content: sender.content,
                        width,
                        height,
                        fps,
                        h264_bitrate_bps: h264,
                    };
                    let Some(choice) = choose_video_codec(sender, receiver, &shape) else {
                        continue;
                    };
                    streams.push(RealtimeVideoStreamV1 {
                        sender_capabilities_id: sender.capabilities_id.clone(),
                        codec: choice.codec,
                        payload_type: default_video_payload_type(choice.codec),
                        width,
                        height,
                        fps,
                        target_bitrate_bps: h264 / 100 * video_codec_bitrate_percent(choice.codec)
                            / 100
                            * RealtimeVideoBitrateLevel::percent_for_pair(
                                sender.bitrate_level,
                                receiver.bitrate_level,
                            ),
                        reason: choice.reason,
                    });
                }
                pixel_format
                    .filter(|_| !streams.is_empty())
                    .map(|capture_pixel_format| RealtimeVideoSelectionV1 {
                        streams,
                        capture_pixel_format,
                        rtcp_feedback_enabled: a.supports_rtcp_feedback && b.supports_rtcp_feedback,
                    })
            }
            _ => None,
        };
        RealtimeMediaSelectionV1 {
            dialog_key: self.dialog_key.clone(),
            session_id: format!("media-v2:{}", self.dialog_key),
            max_datagram_bytes,
            video,
            selected_at_unix_ms: unix_ms(),
        }
    }

    fn snapshot(&self, side: usize) -> RealtimeMediaNegotiationSnapshot {
        Self::snapshot_of(&self.dialog_key, &lock(&self.state), side)
    }

    fn snapshot_of(
        dialog_key: &str,
        state: &NegotiationState,
        side: usize,
    ) -> RealtimeMediaNegotiationSnapshot {
        let local = state.capabilities[side].clone();
        let remote = state.capabilities[1 - side].clone();
        let streams = state
            .selected
            .as_ref()
            .and_then(|selection| selection.video.as_ref())
            .map(|video| video.streams.clone())
            .unwrap_or_default();
        let by = |id: Option<&RealtimeMediaCapabilitiesV1>| {
            id.and_then(|caps| {
                streams
                    .iter()
                    .find(|stream| stream.sender_capabilities_id == caps.capabilities_id)
                    .cloned()
            })
        };
        RealtimeMediaNegotiationSnapshot {
            dialog_key: dialog_key.to_string(),
            status: if state.selected.is_some() {
                RealtimeMediaNegotiationStatus::Negotiated
            } else if local.is_some() {
                RealtimeMediaNegotiationStatus::WaitingForRemoteCapabilities
            } else {
                RealtimeMediaNegotiationStatus::Idle
            },
            send_video: by(local.as_ref()),
            receive_video: by(remote.as_ref()),
            local_capabilities: local,
            remote_capabilities: remote,
            selected: state.selected.clone(),
            diagnostic: None,
            updated_at_unix_ms: unix_ms(),
        }
    }

    fn clear(&self, side: usize) {
        let mut state = lock(&self.state);
        state.capabilities[side] = None;
        state.selected = None;
    }
}

// ---------------------------------------------------------------------------------------------
// The link each conductor gets.

struct LoopbackLink {
    side: usize,
    outlet: &'static Outlet,
    inbound: Arc<Inbound>,
    negotiator: Arc<Negotiator>,
    shared: Arc<Shared>,
    /// This side reports the shared path's state (A); the other always says "answers".
    reports_path: bool,
}

impl CallLink for LoopbackLink {
    fn packet_sink(&self) -> Sink {
        Sink {
            sink: loopback_sink,
            context: self.outlet as *const Outlet as usize,
        }
    }

    fn wire_inbound(&self, sink: Sink) -> Result<(), String> {
        *lock(&self.inbound.sink) = Some(sink);
        Ok(())
    }

    fn unwire_inbound(&self) {
        *lock(&self.inbound.sink) = None;
    }

    fn path_answering(&self) -> Option<bool> {
        Some(!self.reports_path || self.shared.path_up.load(Ordering::Acquire))
    }

    fn publish_capabilities(
        &self,
        capabilities: RealtimeMediaCapabilitiesV1,
    ) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        Ok(self.negotiator.publish(self.side, capabilities))
    }

    fn negotiation(&self) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        Ok(self.negotiator.snapshot(self.side))
    }

    fn clear_negotiation(&self) {
        self.negotiator.clear(self.side);
    }

    fn trace(&self, area: &str, line: &str) {
        self.shared.trace(SIDES[self.side], area, line);
    }
}

// ---------------------------------------------------------------------------------------------
// The module's own readings.

type ReadJson = unsafe extern "C" fn(*mut c_char, usize, *mut usize) -> c_int;

/// `omni_webrtc_media_probe_json` is not in the crate's table (the shells read it): bound here.
fn read_probe(media: &NativeMedia) -> Result<String, String> {
    // SAFETY: the very library `NativeMedia` loaded (the load only adds a reference).
    let library = unsafe { libloading::Library::new(&media.path) }.map_err(|e| e.to_string())?;
    // SAFETY: the header's signature.
    let probe: ReadJson = unsafe { library.get::<ReadJson>(b"omni_webrtc_media_probe_json\0") }
        .map(|symbol| *symbol)
        .map_err(|e| e.to_string())?;
    // Never unloaded, as `NativeMedia` itself.
    std::mem::forget(library);
    // SAFETY: buffer-and-length convention.
    media
        .read_text(|buffer, len, required| unsafe { probe(buffer, len, required) })
        .ok_or_else(|| "probe_json failed".to_string())
}

/// Live objects per kind from `omni_webrtc_media_process_objects_json`: created minus finished.
fn live_objects(media: &NativeMedia) -> Option<BTreeMap<String, i64>> {
    let read = media.process_objects_json;
    // SAFETY: buffer-and-length convention.
    let json = media.read_text(|buffer, len, required| unsafe { read(buffer, len, required) })?;
    let root: Value = serde_json::from_str(&json).ok()?;
    let mut live = BTreeMap::new();
    for (kind, done) in [
        ("video_sessions", "destroy_returned"),
        ("receivers", "destroy_returned"),
        ("calls", "destroy_returned"),
        ("encoder_mfts", "destructor_completed"),
        ("decoder_mfts", "destructor_completed"),
    ] {
        let counters = root.get(kind)?;
        let number = |key: &str| counters.get(key).and_then(Value::as_i64).unwrap_or(0);
        live.insert(kind.to_string(), number("created") - number(done));
    }
    Some(live)
}

// ---------------------------------------------------------------------------------------------
// The shells.

/// A moving NV12 pattern: bars that slide sideways, a bright band that slides down, colour that
/// changes along the row.
fn fill_nv12(y: &mut [u8], uv: &mut [u8], width: usize, height: usize, frame: usize) {
    let mut row = vec![0u8; width];
    for (x, value) in row.iter_mut().enumerate() {
        *value = 16 + (((x + frame * 6) / 8 % 2) as u8) * 180;
    }
    let band = (frame * 4) % height;
    for (index, line) in y.chunks_mut(width).take(height).enumerate() {
        if index >= band && index < band + height / 10 {
            line.fill(235);
        } else {
            line.copy_from_slice(&row);
        }
    }
    let mut chroma = vec![0u8; width];
    for (pair, value) in chroma.chunks_mut(2).enumerate() {
        value[0] = (pair * 255 / (width / 2).max(1)) as u8;
        if value.len() > 1 {
            value[1] = 255 - value[0];
        }
    }
    for line in uv.chunks_mut(width).take(height / 2) {
        line.copy_from_slice(&chroma);
    }
}

#[derive(Default)]
struct CameraStats {
    answered: Mutex<Vec<(u64, u64, u32, u32)>>,
    first_answer_ms: AtomicU64,
    first_sent_ms: AtomicU64,
    sent: AtomicU64,
    skipped: AtomicU64,
    retired: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<String>,
}

/// A's shell: answers every camera request and pushes frames of the wanted size at 30 fps.
fn spawn_camera(
    a: Arc<Conductor>,
    stats: Arc<CameraStats>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("shell-a-camera".to_string())
        .spawn(move || {
            let period = Duration::from_micros(33_333);
            let mut next = Instant::now();
            let mut answered = 0u64;
            let mut lease = None;
            let mut buffer = Vec::new();
            let mut frame = 0usize;
            while !stop.load(Ordering::Acquire) {
                let snapshot = a.snapshot();
                if let Some(request) = snapshot.wanted_video_source {
                    if request.generation != answered {
                        answered = request.generation;
                        a.video_source_started(request.generation, Some(30));
                        let now = shared.ms();
                        let _ = stats.first_answer_ms.compare_exchange(
                            0,
                            now,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        lock(&stats.answered).push((
                            now,
                            request.generation,
                            request.width,
                            request.height,
                        ));
                        lease = None;
                    }
                    if lease
                        .as_ref()
                        .is_none_or(|current: &omni_call_media::SenderLease| !current.is_current())
                    {
                        lease = a.sender_lease();
                    }
                    if let Some(current) = &lease {
                        let (width, height) = (request.width as usize, request.height as usize);
                        buffer.resize(width * height * 3 / 2, 0);
                        let (y, uv) = buffer.split_at_mut(width * height);
                        fill_nv12(y, uv, width, height, frame);
                        frame += 1;
                        let picture = Nv12 {
                            y,
                            y_stride: request.width,
                            uv,
                            uv_stride: request.width,
                            width: request.width,
                            height: request.height,
                        };
                        match current.push_nv12(picture) {
                            Ok(PushOutcome::Sent { .. }) => {
                                stats.sent.fetch_add(1, Ordering::Relaxed);
                                let _ = stats.first_sent_ms.compare_exchange(
                                    0,
                                    shared.ms(),
                                    Ordering::AcqRel,
                                    Ordering::Acquire,
                                );
                            }
                            Ok(PushOutcome::Skipped) => {
                                stats.skipped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(LeaseError::Retired) => {
                                stats.retired.fetch_add(1, Ordering::Relaxed);
                                lease = None;
                            }
                            Err(error) => {
                                stats.errors.fetch_add(1, Ordering::Relaxed);
                                *lock(&stats.last_error) = error.to_string();
                            }
                        }
                    }
                }
                next += period;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
            }
        })
        .expect("spawn the camera")
}

#[derive(Clone, Copy, Debug)]
struct Decoded {
    at_ms: u64,
    width: u32,
    height: u32,
    varied: bool,
}

#[derive(Default)]
struct DrawStats {
    frames: Mutex<Vec<Decoded>>,
    leases: AtomicUsize,
    retired: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<String>,
}

impl DrawStats {
    fn frames(&self) -> Vec<Decoded> {
        lock(&self.frames).clone()
    }
}

/// Not one colour: the blue channel spans a range across a sample of pixels.
fn varied(bgra: &[u8]) -> bool {
    let (mut low, mut high) = (u8::MAX, u8::MIN);
    for pixel in bgra.as_chunks::<4>().0.iter().step_by(97) {
        low = low.min(pixel[0]);
        high = high.max(pixel[0]);
    }
    high.saturating_sub(low) > 40
}

/// B's shell: takes the current receiver lease and drains every decoded frame as BGRA.
fn spawn_drawer(
    b: Arc<Conductor>,
    stats: Arc<DrawStats>,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("shell-b-draw".to_string())
        .spawn(move || {
            let mut lease: Option<omni_call_media::ReceiverLease> = None;
            let mut buffer = Vec::new();
            while !stop.load(Ordering::Acquire) {
                if lease.as_ref().is_none_or(|current| !current.is_current()) {
                    lease = b.receiver_lease();
                    if lease.is_some() {
                        stats.leases.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let Some(current) = &lease else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                match current.drain_bgra(&mut buffer) {
                    Ok(Some(frame)) => {
                        let decoded = Decoded {
                            at_ms: shared.ms(),
                            width: frame.width,
                            height: frame.height,
                            varied: varied(&buffer),
                        };
                        lock(&stats.frames).push(decoded);
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(3)),
                    Err(LeaseError::Retired) => {
                        stats.retired.fetch_add(1, Ordering::Relaxed);
                        lease = None;
                    }
                    Err(error) => {
                        stats.errors.fetch_add(1, Ordering::Relaxed);
                        *lock(&stats.last_error) = error.to_string();
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        })
        .expect("spawn the drawer")
}

// ---------------------------------------------------------------------------------------------

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The diagnostics' audio line split into the microphone's and the speaker's words.
fn audio_state(diagnostics: &str) -> (String, String) {
    let line = diagnostics.lines().nth(3).unwrap_or_default();
    match line.find(" audio_recv=") {
        Some(at) => (line[..at].to_string(), line[at + 1..].to_string()),
        None => (line.to_string(), String::new()),
    }
}

fn facts(probe: &NativeProbe) -> PlatformFacts {
    let format = |width, height| CaptureFormat {
        width,
        height,
        fps: 30,
        pixel_format: RealtimeVideoPixelFormat::Nv12,
    };
    PlatformFacts {
        camera_formats: vec![format(1280, 720), format(640, 360), format(320, 180)],
        probe: probe.clone(),
        can_share_screen: false,
        on_battery: false,
        cpu_load: RealtimeCpuLoad::Low,
    }
}

fn preferences(resolution: Resolution) -> CallPreferences {
    CallPreferences {
        resolution,
        ..CallPreferences::default()
    }
}

#[test]
#[ignore = "needs the native module: OMNI_WEBRTC_MEDIA_DLL"]
fn two_conductors_call_each_other_through_the_native_module() {
    let started = Instant::now();
    let shared = Arc::new(Shared {
        origin: started,
        traces: Mutex::new(Vec::new()),
        path_up: AtomicBool::new(true),
        done: AtomicBool::new(false),
    });
    let _dump = TraceOnFailure(shared.clone());
    // Every panic on any thread (the conductors' own included) is counted.
    let panics = Arc::new(AtomicUsize::new(0));
    {
        let panics = panics.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            panics.fetch_add(1, Ordering::SeqCst);
            previous(info);
        }));
    }
    let mut stages: Vec<(&str, u64)> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    // The module.
    let path = std::env::var_os("OMNI_WEBRTC_MEDIA_DLL")
        .map(PathBuf::from)
        .expect("OMNI_WEBRTC_MEDIA_DLL must name the module");
    let media = Arc::new(NativeMedia::load_from(&path).expect("load the native module"));
    let probe_json = read_probe(&media).expect("the module's probe");
    let probe = NativeProbe::from_json(&probe_json).expect("probe JSON");
    stages.push(("module loaded + probed", shared.ms()));
    let codecs: Vec<String> = probe
        .supported_codecs()
        .iter()
        .map(|codec| codec.implementation.clone())
        .collect();
    assert!(
        !codecs.is_empty(),
        "the probe offers no video codec: {probe_json}"
    );
    let objects_before = live_objects(&media);
    let engine: Arc<dyn MediaEngine> = Arc::new(NativeEngine::new(media.clone()));

    // The loopback.
    let negotiator = Arc::new(Negotiator::new("loopback-call"));
    let inbound = [Arc::new(Inbound::default()), Arc::new(Inbound::default())];
    let mut pumps = Vec::new();
    let mut outlets: Vec<&'static Outlet> = Vec::new();
    for side in 0..2 {
        let (sender, receiver) = mpsc::channel();
        let outlet: &'static Outlet = Box::leak(Box::new(Outlet {
            queue: sender,
            counters: Counters::default(),
        }));
        outlets.push(outlet);
        pumps.push(spawn_pump(
            &format!("pump-{}-to-{}", SIDES[side], SIDES[1 - side]),
            receiver,
            outlet,
            inbound[1 - side].clone(),
            shared.clone(),
        ));
    }
    let link = |side: usize| -> Arc<dyn CallLink> {
        Arc::new(LoopbackLink {
            side,
            outlet: outlets[side],
            inbound: inbound[side].clone(),
            negotiator: negotiator.clone(),
            shared: shared.clone(),
            reports_path: side == 0,
        })
    };
    let setup = |side: usize| CallSetup {
        dialog_key: format!("loopback-{}", SIDES[side]),
        preferences: preferences(FIRST),
        facts: facts(&probe),
        ..CallSetup::default()
    };
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());

    // Start both and ask A for the camera.
    let start_ms = shared.ms();
    let a = Arc::new(
        Conductor::start(
            engine.clone(),
            link(0),
            clock.clone(),
            setup(0),
            StartOptions::default(),
        )
        .expect("start A"),
    );
    let b = Arc::new(
        Conductor::start(
            engine.clone(),
            link(1),
            clock.clone(),
            setup(1),
            StartOptions::default(),
        )
        .expect("start B"),
    );
    a.want_video(VideoWant::Camera);
    stages.push(("conductors started", shared.ms()));

    let shells_stop = Arc::new(AtomicBool::new(false));
    let camera = Arc::new(CameraStats::default());
    let draw = Arc::new(DrawStats::default());
    let camera_thread = spawn_camera(
        a.clone(),
        camera.clone(),
        shared.clone(),
        shells_stop.clone(),
    );
    let draw_thread = spawn_drawer(b.clone(), draw.clone(), shared.clone(), shells_stop.clone());

    // Video: the camera is wanted and answered, frames go out, B decodes them.
    assert!(
        wait_until(Duration::from_secs(15), || camera
            .first_answer_ms
            .load(Ordering::Acquire)
            > 0),
        "A never asked for the camera; A: {}",
        a.snapshot().diagnostics
    );
    let answered_ms = camera.first_answer_ms.load(Ordering::Acquire);
    stages.push(("camera wanted + answered (A)", answered_ms));
    assert!(
        wait_until(Duration::from_secs(10), || camera
            .first_sent_ms
            .load(Ordering::Acquire)
            > 0),
        "A's sender lease took no frame; A: {}",
        a.snapshot().diagnostics
    );
    let first_sent_ms = camera.first_sent_ms.load(Ordering::Acquire);
    stages.push(("first frame encoded (A)", first_sent_ms));
    assert!(
        wait_until(Duration::from_secs(15), || !draw.frames().is_empty()),
        "B decoded nothing; A->B {}; B: {}; A: {}",
        outlets[0].counters.line(),
        b.snapshot().diagnostics,
        a.snapshot().diagnostics
    );
    let first_decoded_ms = draw.frames()[0].at_ms;
    stages.push(("first frame decoded (B)", first_decoded_ms));
    // ~5 s of real-time frames from the first one pushed.
    let video_until = first_sent_ms + 5_000;
    std::thread::sleep(Duration::from_millis(
        video_until.saturating_sub(shared.ms()),
    ));
    let frames = draw.frames();
    let right_size = frames.iter().filter(|f| is_size(f, FIRST)).count();
    let varied_frames = frames.iter().filter(|f| f.varied).count();
    let sizes: std::collections::BTreeSet<(u32, u32)> =
        frames.iter().map(|f| (f.width, f.height)).collect();
    notes.push(format!(
        "video 5 s: pushed={} skipped={} decoded={} at {}x{}={} varied={} sizes={sizes:?}",
        camera.sent.load(Ordering::Relaxed),
        camera.skipped.load(Ordering::Relaxed),
        frames.len(),
        FIRST.width,
        FIRST.height,
        right_size,
        varied_frames
    ));
    assert!(
        right_size >= 60,
        "B decoded {right_size} frames of {}x{} (or 16-aligned) in ~5 s (sizes {sizes:?}); B: {}",
        FIRST.width,
        FIRST.height,
        b.snapshot().diagnostics
    );
    assert!(
        varied_frames * 2 >= frames.len(),
        "the decoded picture is one colour in {} of {} frames",
        frames.len() - varied_frames,
        frames.len()
    );
    assert!(
        wait_until(Duration::from_secs(1), || b.snapshot().remote_video_present),
        "B's snapshot does not say remote video is present"
    );
    let a_snapshot = a.snapshot();
    assert!(a_snapshot.local_video_active && a_snapshot.camera_requested);
    notes.push(format!(
        "negotiated (A): {}",
        a_snapshot.diagnostics.lines().next().unwrap_or_default()
    ));
    notes.push(format!(
        "sender (A): {}",
        a_snapshot.diagnostics.lines().nth(2).unwrap_or_default()
    ));

    // Audio: whatever the PC's default devices allowed.
    let (a_mic, a_speaker) = audio_state(&a_snapshot.diagnostics);
    let (b_mic, b_speaker) = audio_state(&b.snapshot().diagnostics);
    notes.push(format!(
        "audio A: {a_mic} | {a_speaker}; B: {b_mic} | {b_speaker}"
    ));
    let audio_ran = a_mic.starts_with("audio=capturing");
    if audio_ran {
        let audio = outlets[0].counters.audio_packets.load(Ordering::Relaxed);
        assert!(
            audio >= 100,
            "A's microphone is capturing but sent {audio} audio packets in ~5 s"
        );
        notes.push(format!("audio ran: A->B audio packets={audio}"));
    } else {
        notes.push(format!("audio skipped: {a_mic}"));
    }
    for (side, speaker) in [("A", &a_speaker), ("B", &b_speaker)] {
        if !speaker.starts_with("audio_recv=ready") {
            notes.push(format!("playback {side} skipped: {speaker}"));
        }
    }

    // Mute A.
    let audio_bytes = || outlets[0].counters.audio_bytes.load(Ordering::Relaxed);
    let before = audio_bytes();
    std::thread::sleep(Duration::from_secs(1));
    let unmuted_rate = audio_bytes() - before;
    let mute_ms = shared.ms();
    a.set_muted(true);
    let muted = a.snapshot();
    assert!(muted.muted, "A's snapshot does not say muted");
    assert_eq!(
        muted.degrade, None,
        "muting degraded A: {}",
        muted.diagnostics
    );
    std::thread::sleep(Duration::from_millis(200));
    let before = audio_bytes();
    std::thread::sleep(Duration::from_secs(1));
    let muted_rate = audio_bytes() - before;
    notes.push(format!(
        "mute: A->B audio bytes/s unmuted={unmuted_rate} muted={muted_rate}"
    ));
    // Not asserted: a muted stream still encodes silence (RTP time and sender reports go on), and
    // in a quiet room the open microphone is near-silence too, so the byte rates barely differ. The
    // engine has no reading of the microphone's own mute state; the snapshot above is what is checked.
    if audio_ran {
        let muted_packets = outlets[0].counters.audio_packets.load(Ordering::Relaxed);
        notes.push(format!("mute: A->B audio packets so far={muted_packets} (a muted stream keeps sending silence)"));
    }
    stages.push(("mute applied (A)", mute_ms));

    // A format change: A's camera size goes to SECOND; B's receiver is rebuilt for it.
    let epoch_before = b.snapshot().receiver_epoch;
    let leases_before = draw.leases.load(Ordering::Relaxed);
    let change_ms = shared.ms();
    a.update_preferences(preferences(SECOND))
        .expect("A takes the new size");
    let second_size = |f: &Decoded| is_size(f, SECOND);
    assert!(
        wait_until(Duration::from_secs(15), || draw
            .frames()
            .iter()
            .any(|f| f.at_ms >= change_ms && second_size(f))),
        "B decoded no {}x{} frame after the change; B: {}; A: {}",
        SECOND.width,
        SECOND.height,
        b.snapshot().diagnostics,
        a.snapshot().diagnostics
    );
    let first_second = draw
        .frames()
        .into_iter()
        .find(|f| f.at_ms >= change_ms && second_size(f))
        .map_or(0, |f| f.at_ms);
    stages.push(("format change -> first new-size frame (B)", first_second));
    std::thread::sleep(Duration::from_secs(2));
    let new_size_frames = draw
        .frames()
        .iter()
        .filter(|f| f.at_ms >= first_second && second_size(f))
        .count();
    let epoch_after = b.snapshot().receiver_epoch;
    notes.push(format!(
        "format change: receiver_epoch {epoch_before}->{epoch_after} leases {leases_before}->{} \
new-size frames in 2 s={new_size_frames}",
        draw.leases.load(Ordering::Relaxed)
    ));
    assert!(
        epoch_after > epoch_before,
        "B's receiver was not rebuilt for the new format"
    );
    assert!(
        new_size_frames >= 20,
        "frames did not continue after the format change ({new_size_frames} in 2 s)"
    );

    // The path goes down for 1.5 s and comes back.
    let trace_mark = shared.trace_len();
    let down_ms = shared.ms();
    shared.path_up.store(false, Ordering::Release);
    assert!(
        wait_until(Duration::from_secs(2), || a.snapshot().path_down),
        "A's snapshot never said the path is down"
    );
    stages.push(("path down seen (A)", shared.ms()));
    assert!(
        shared
            .find_trace("A", "media/network", "down", trace_mark)
            .is_some(),
        "A's hub was not told the network is down"
    );
    std::thread::sleep(Duration::from_millis(
        (down_ms + 1_500).saturating_sub(shared.ms()),
    ));
    let up_ms = shared.ms();
    shared.path_up.store(true, Ordering::Release);
    assert!(
        wait_until(Duration::from_secs(2), || !a.snapshot().path_down),
        "A's snapshot never said the path is back"
    );
    let mut up_line = None;
    assert!(
        wait_until(Duration::from_secs(2), || {
            up_line = shared.find_trace("A", "media/network", "up after=", trace_mark);
            up_line.is_some()
        }),
        "A's hub was not told the network is up"
    );
    let up_line = up_line.unwrap_or_default();
    notes.push(format!("path: {}", up_line.trim()));
    assert!(
        up_line.contains("key_frame=yes"),
        "no keyframe after a 1.5 s path loss: {up_line}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || draw
            .frames()
            .iter()
            .any(|f| f.at_ms > up_ms)),
        "B's frames did not resume after the path came back; B: {}",
        b.snapshot().diagnostics
    );
    let resumed = draw
        .frames()
        .into_iter()
        .find(|f| f.at_ms > up_ms)
        .map_or(0, |f| f.at_ms);
    stages.push(("path up", up_ms));
    stages.push(("first frame after path up (B)", resumed));
    let gap_frames = draw
        .frames()
        .iter()
        .filter(|f| f.at_ms > down_ms + 300 && f.at_ms < up_ms)
        .count();
    notes.push(format!(
        "path: frames decoded while down (after 300 ms)={gap_frames}; dropped A->B={} B->A={}",
        outlets[0]
            .counters
            .dropped_path_down
            .load(Ordering::Relaxed),
        outlets[1]
            .counters
            .dropped_path_down
            .load(Ordering::Relaxed)
    ));

    // Stop both at once, from two threads, while the shells still push and draw.
    let barrier = Arc::new(Barrier::new(2));
    let stop_begin = shared.ms();
    let stoppers: Vec<JoinHandle<u64>> = [(a.clone(), "A"), (b.clone(), "B")]
        .into_iter()
        .map(|(conductor, name)| {
            let barrier = barrier.clone();
            let shared = shared.clone();
            std::thread::Builder::new()
                .name(format!("stop-{name}"))
                .spawn(move || {
                    barrier.wait();
                    conductor.stop("test");
                    shared.ms()
                })
                .expect("spawn a stop")
        })
        .collect();
    let stop_ends: Vec<u64> = stoppers
        .into_iter()
        .map(|stopper| stopper.join().expect("a stop panicked"))
        .collect();
    stages.push((
        "both stopped",
        stop_ends.iter().copied().max().unwrap_or_default(),
    ));
    notes.push(format!(
        "stop took A={}ms B={}ms",
        stop_ends[0] - stop_begin,
        stop_ends[1] - stop_begin
    ));
    assert!(a.is_stopped() && b.is_stopped());
    shells_stop.store(true, Ordering::Release);
    camera_thread.join().expect("the camera thread panicked");
    draw_thread.join().expect("the drawing thread panicked");
    notes.push(format!(
        "camera: retired={} errors={} last_error={:?}; draw: leases={} retired={} errors={} last_error={:?}",
        camera.retired.load(Ordering::Relaxed),
        camera.errors.load(Ordering::Relaxed),
        lock(&camera.last_error),
        draw.leases.load(Ordering::Relaxed),
        draw.retired.load(Ordering::Relaxed),
        draw.errors.load(Ordering::Relaxed),
        lock(&draw.last_error),
    ));
    notes.push(format!("A->B {}", outlets[0].counters.line()));
    notes.push(format!("B->A {}", outlets[1].counters.line()));
    notes.push(format!(
        "camera answers (ms, generation, w, h): {:?}",
        lock(&camera.answered)
    ));
    drop((a, b));

    // The module's objects are back where they were.
    match objects_before {
        None => notes.push("objects: process_objects_json unreadable, not checked".to_string()),
        Some(before) => {
            let mut after = live_objects(&media);
            wait_until(Duration::from_secs(3), || {
                after = live_objects(&media);
                after.as_ref() == Some(&before)
            });
            notes.push(format!("objects live before={before:?} after={after:?}"));
            assert_eq!(
                after.as_ref(),
                Some(&before),
                "the module kept objects after both calls stopped"
            );
        }
    }

    shared.done.store(true, Ordering::Release);
    for pump in pumps {
        pump.join().expect("a pump panicked");
    }
    let total = started.elapsed();
    stages.push(("done", shared.ms()));

    eprintln!("---- native call loopback ----");
    eprintln!("codecs offered: {codecs:?}");
    for note in &notes {
        eprintln!("{note}");
    }
    let mut previous = 0;
    for (stage, at) in &stages {
        eprintln!(
            "stage {:>6}ms (+{:>5}ms) {stage}",
            at,
            at.saturating_sub(previous)
        );
        previous = *at;
    }
    eprintln!(
        "start -> first decoded frame: {}ms; total {}ms",
        first_decoded_ms - start_ms,
        total.as_millis()
    );
    assert_eq!(panics.load(Ordering::SeqCst), 0, "a thread panicked");
    assert!(
        total < Duration::from_secs(60),
        "the test took {}ms",
        total.as_millis()
    );
}
