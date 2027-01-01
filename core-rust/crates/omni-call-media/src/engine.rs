//! What the conductor asks of the media module, as a trait: the real module ([`NativeEngine`]) and a
//! recording fake for tests share it, so the call's logic is tested without a device or the library.
//!
//! Objects are named by opaque handles. The conductor owns each one from create to destroy and never
//! uses a handle after destroying it.

use crate::native::{self, AbrTarget, AudioJitterStats, NativeMedia, PacketSink, RouterRequests};
use std::ffi::{c_void, CString};
use std::sync::Arc;

macro_rules! handle {
    ($($name:ident),*) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name(pub usize);
    )*};
}
handle!(HubId, RouterId, SessionId, CaptureId, PlaybackId);

/// Where an object sends its outgoing packets: a C callback and its context.
///
/// Contract: the callback must stay safe to call with this context for as long as the process
/// lives, also after the conductor has stopped and after the call's send target is gone (then it
/// drops the packet). A session given up because a thread was stuck in it (a draw that never came back, or a
/// stop from inside a lease call) is never destroyed and may keep its sink attached: it cannot be
/// detached without its gate. The core's sink resolves the context as an id, never a pointer.
#[derive(Clone, Copy, Debug)]
pub struct Sink {
    pub sink: PacketSink,
    pub context: usize,
}

/// A failed engine call: the module's status and, where it gives one, its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError {
    pub status: native::Status,
    pub message: String,
}

impl EngineError {
    fn status(status: native::Status) -> Self {
        Self {
            status,
            message: String::new(),
        }
    }
    pub fn not_implemented(&self) -> bool {
        self.status == native::STATUS_NOT_IMPLEMENTED
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.message.is_empty() {
            write!(f, "media module status {}", self.status)
        } else {
            write!(f, "media module status {}: {}", self.status, self.message)
        }
    }
}

impl std::error::Error for EngineError {}

pub type EngineResult<T> = Result<T, EngineError>;

/// The media module as the conductor uses it. Every method is safe to call from any thread; the
/// conductor keeps calls into one session apart itself (the module's sessions are not thread-safe).
pub trait MediaEngine: Send + Sync {
    fn hub_create(&self) -> EngineResult<HubId>;
    fn hub_destroy(&self, hub: HubId);
    fn hub_set_network_up(&self, hub: HubId, up: bool) -> EngineResult<()>;

    fn router_create(&self) -> EngineResult<RouterId>;
    fn router_destroy(&self, router: RouterId);
    fn router_set_group_mode(&self, router: RouterId, group: bool) -> EngineResult<()>;
    fn router_set_call_hub(&self, router: RouterId, hub: Option<HubId>) -> EngineResult<()>;
    fn router_set_sender(&self, router: RouterId, sender: Option<SessionId>) -> EngineResult<()>;
    fn router_set_receiver(
        &self,
        router: RouterId,
        receiver: Option<SessionId>,
    ) -> EngineResult<()>;
    fn router_set_audio_capture(
        &self,
        router: RouterId,
        capture: Option<CaptureId>,
    ) -> EngineResult<()>;
    fn router_set_audio_playback(
        &self,
        router: RouterId,
        playback: Option<PlaybackId>,
    ) -> EngineResult<()>;
    fn router_set_group_sender(
        &self,
        router: RouterId,
        tag: [u8; 8],
        receiver: Option<SessionId>,
        level_probe: Option<PlaybackId>,
    ) -> EngineResult<()>;
    fn router_take_requests(&self, router: RouterId) -> EngineResult<RouterRequests>;
    /// The router's inbound entry for the core: `(router_deliver, router)`.
    fn router_inbound(&self, router: RouterId) -> Sink;

    fn session_create(&self, hub: HubId, config_json: &str) -> EngineResult<SessionId>;
    fn session_destroy(&self, session: SessionId);
    fn session_set_packet_sink(&self, session: SessionId, sink: Option<Sink>) -> EngineResult<()>;
    fn session_request_keyframe(&self, session: SessionId) -> EngineResult<()>;
    fn session_set_max_bitrate(&self, session: SessionId, bps: i32) -> EngineResult<()>;
    fn session_update_abr(&self, session: SessionId) -> EngineResult<AbrTarget>;
    fn session_transport_rtt_us(&self, session: SessionId) -> EngineResult<i64>;
    fn session_diagnostics_json(&self, session: SessionId) -> EngineResult<String>;
    /// A camera or screen frame into a sender (NV12: the Y plane, then the interleaved UV plane).
    fn session_push_nv12(
        &self,
        session: SessionId,
        frame: Nv12<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()>;
    fn session_push_bgra(
        &self,
        session: SessionId,
        frame: Bgra<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()>;
    fn session_push_i420(
        &self,
        session: SessionId,
        frame: I420<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()>;
    /// The receiver's next decoded frame as BGRA into `buffer` (resized to fit); `None` = none due.
    fn session_drain_bgra(
        &self,
        session: SessionId,
        buffer: &mut Vec<u8>,
    ) -> EngineResult<Option<DecodedFrame>>;

    fn capture_create(&self, hub: HubId, config_json: &str) -> EngineResult<CaptureId>;
    fn capture_destroy(&self, capture: CaptureId);
    fn capture_set_packet_sink(&self, capture: CaptureId, sink: Option<Sink>) -> EngineResult<()>;
    fn capture_set_muted(&self, capture: CaptureId, muted: bool) -> EngineResult<()>;
    fn capture_level(&self, capture: CaptureId) -> EngineResult<f32>;
    fn capture_digital_silence_ms(&self, capture: CaptureId) -> EngineResult<i64>;
    /// One line: the microphone and the echo canceller.
    fn capture_diagnostics(&self, capture: CaptureId) -> EngineResult<String>;
    fn capture_packets_sent(&self, capture: CaptureId) -> EngineResult<u64>;

    /// On a hub (1:1, a group's per-sender level probe) or without one (a group's shared playback).
    fn playback_create(&self, hub: Option<HubId>, config_json: &str) -> EngineResult<PlaybackId>;
    fn playback_destroy(&self, playback: PlaybackId);
    fn playback_set_packet_sink(
        &self,
        playback: PlaybackId,
        sink: Option<Sink>,
    ) -> EngineResult<()>;
    fn playback_level(&self, playback: PlaybackId) -> EngineResult<f32>;
    /// 0 (silent) to 1 (as it comes).
    fn playback_set_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()>;
    /// The same for the sound of the peer's screen share alone.
    fn playback_set_share_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()>;
    /// Whether the sound of the peer's screen share is coming in, and its level before the volume.
    fn playback_share_sound(&self, playback: PlaybackId) -> EngineResult<(bool, f32)>;
    /// Some of it counts since the last read: one reader.
    fn playback_stats(&self, playback: PlaybackId) -> EngineResult<PlaybackStats>;

    /// libyuv scaling (stateless; any thread).
    fn scale_bgra(&self, source: Bgra<'_>, target: BgraMut<'_>) -> EngineResult<()>;
    fn scale_nv12(&self, source: Nv12<'_>, target: Nv12Mut<'_>) -> EngineResult<()>;
}

/// What a playback took in and where it holds it.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlaybackStats {
    /// Audio packets taken.
    pub accepted: u64,
    pub jitter: AudioJitterStats,
}

/// An NV12 picture: `y` holds `height` rows of `y_stride` bytes, `uv` holds `height / 2` rows of
/// `uv_stride` bytes.
#[derive(Clone, Copy, Debug)]
pub struct Nv12<'a> {
    pub y: &'a [u8],
    pub y_stride: u32,
    pub uv: &'a [u8],
    pub uv_stride: u32,
    pub width: u32,
    pub height: u32,
}

/// A writable NV12 picture (a scale target).
#[derive(Debug)]
pub struct Nv12Mut<'a> {
    pub y: &'a mut [u8],
    pub y_stride: u32,
    pub uv: &'a mut [u8],
    pub uv_stride: u32,
    pub width: u32,
    pub height: u32,
}

/// A BGRA picture: `height` rows of `stride` bytes.
#[derive(Clone, Copy, Debug)]
pub struct Bgra<'a> {
    pub data: &'a [u8],
    pub stride: u32,
    pub width: u32,
    pub height: u32,
}

/// A writable BGRA picture (a scale target).
#[derive(Debug)]
pub struct BgraMut<'a> {
    pub data: &'a mut [u8],
    pub stride: u32,
    pub width: u32,
    pub height: u32,
}

/// An I420 picture (Android's Camera2 hands this out): three planes, chroma at half size.
#[derive(Clone, Copy, Debug)]
pub struct I420<'a> {
    pub y: &'a [u8],
    pub y_stride: u32,
    pub u: &'a [u8],
    pub u_stride: u32,
    pub v: &'a [u8],
    pub v_stride: u32,
    pub width: u32,
    pub height: u32,
}

/// What `session_drain_bgra` put in the buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub rtp_timestamp: u32,
    pub timestamp_us: i64,
}

/// A plane of `rows` rows of `stride` bytes, the last row at least `row_bytes` long, fits `len`.
/// All in u64 with checked arithmetic: sizes come from the shell and may be anything.
fn plane_fits(len: usize, stride: u32, rows: u64, row_bytes: Option<u64>) -> bool {
    let Some(row_bytes) = row_bytes else {
        return false;
    };
    if rows == 0 {
        return true;
    }
    if u64::from(stride) < row_bytes {
        return false;
    }
    u64::from(stride)
        .checked_mul(rows - 1)
        .and_then(|before_last| before_last.checked_add(row_bytes))
        .is_some_and(|needed| needed <= len as u64)
}

fn dims_ok(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width <= i32::MAX as u32 && height <= i32::MAX as u32
}

/// Bytes in a row of `width` pixels of `bytes` each.
fn row(width: u32, bytes: u64) -> Option<u64> {
    u64::from(width).checked_mul(bytes)
}

/// Half a side, rounded up (the chroma planes).
fn half(side: u32) -> u64 {
    u64::from(side).div_ceil(2)
}

impl Nv12<'_> {
    pub fn is_valid(&self) -> bool {
        dims_ok(self.width, self.height)
            && plane_fits(
                self.y.len(),
                self.y_stride,
                u64::from(self.height),
                row(self.width, 1),
            )
            && plane_fits(
                self.uv.len(),
                self.uv_stride,
                half(self.height),
                half(self.width).checked_mul(2),
            )
    }
}

impl Nv12Mut<'_> {
    pub fn is_valid(&self) -> bool {
        dims_ok(self.width, self.height)
            && plane_fits(
                self.y.len(),
                self.y_stride,
                u64::from(self.height),
                row(self.width, 1),
            )
            && plane_fits(
                self.uv.len(),
                self.uv_stride,
                half(self.height),
                half(self.width).checked_mul(2),
            )
    }
}

impl Bgra<'_> {
    pub fn is_valid(&self) -> bool {
        dims_ok(self.width, self.height)
            && plane_fits(
                self.data.len(),
                self.stride,
                u64::from(self.height),
                row(self.width, 4),
            )
    }
}

impl BgraMut<'_> {
    pub fn is_valid(&self) -> bool {
        dims_ok(self.width, self.height)
            && plane_fits(
                self.data.len(),
                self.stride,
                u64::from(self.height),
                row(self.width, 4),
            )
    }
}

impl I420<'_> {
    pub fn is_valid(&self) -> bool {
        let (chroma_width, chroma_height) = (Some(half(self.width)), half(self.height));
        dims_ok(self.width, self.height)
            && plane_fits(
                self.y.len(),
                self.y_stride,
                u64::from(self.height),
                row(self.width, 1),
            )
            && plane_fits(self.u.len(), self.u_stride, chroma_height, chroma_width)
            && plane_fits(self.v.len(), self.v_stride, chroma_height, chroma_width)
    }
}

pub(crate) fn invalid_frame() -> EngineError {
    EngineError {
        status: native::STATUS_INVALID_ARGUMENT,
        message: "frame planes do not fit its size".to_string(),
    }
}

/// The real module.
pub struct NativeEngine {
    media: Arc<NativeMedia>,
}

impl NativeEngine {
    pub fn new(media: Arc<NativeMedia>) -> Self {
        Self { media }
    }
}

fn check(status: native::Status) -> EngineResult<()> {
    if status == native::STATUS_OK {
        Ok(())
    } else {
        Err(EngineError::status(status))
    }
}

fn config(json: &str) -> EngineResult<CString> {
    CString::new(json).map_err(|_| EngineError {
        status: native::STATUS_INVALID_ARGUMENT,
        message: "config has a NUL byte".to_string(),
    })
}

/// A create call of the module's `(…, out, error_buffer, len, required)` shape.
fn create<T>(
    make: impl Fn(*mut *mut T, *mut std::ffi::c_char, usize, *mut usize) -> native::Status,
) -> EngineResult<usize> {
    // As large as the shell's: a session create's diagnostics name module paths and run long.
    let mut error = vec![0u8; 64 * 1024];
    let mut out: *mut T = std::ptr::null_mut();
    let mut required = 0usize;
    let status = make(
        &mut out,
        error.as_mut_ptr().cast(),
        error.len(),
        &mut required,
    );
    if status == native::STATUS_OK && !out.is_null() {
        return Ok(out as usize);
    }
    let end = error
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(error.len());
    Err(EngineError {
        status: if status == native::STATUS_OK {
            native::STATUS_INTERNAL_ERROR
        } else {
            status
        },
        message: String::from_utf8_lossy(&error[..end]).into_owned(),
    })
}

fn sink_parts(sink: Option<Sink>) -> (Option<PacketSink>, *mut c_void) {
    match sink {
        Some(sink) => (Some(sink.sink), sink.context as *mut c_void),
        None => (None, std::ptr::null_mut()),
    }
}

// SAFETY (whole impl): every handle came from this module's create call and is destroyed only by
// its owner, the conductor, after its last use; pointers to locals live for the call.
impl MediaEngine for NativeEngine {
    fn hub_create(&self) -> EngineResult<HubId> {
        create(|out, error, len, required| unsafe {
            (self.media.call_hub_create)(out, error, len, required)
        })
        .map(HubId)
    }
    fn hub_destroy(&self, hub: HubId) {
        unsafe { (self.media.call_hub_destroy)(hub.0 as *mut _) }
    }
    fn hub_set_network_up(&self, hub: HubId, up: bool) -> EngineResult<()> {
        check(unsafe { (self.media.call_hub_set_network_up)(hub.0 as *mut _, up as i32) })
    }

    fn router_create(&self) -> EngineResult<RouterId> {
        let mut out = std::ptr::null_mut();
        check(unsafe { (self.media.router_create)(&mut out) })?;
        if out.is_null() {
            return Err(EngineError::status(native::STATUS_INTERNAL_ERROR));
        }
        Ok(RouterId(out as usize))
    }
    fn router_destroy(&self, router: RouterId) {
        unsafe { (self.media.router_destroy)(router.0 as *mut _) }
    }
    fn router_set_group_mode(&self, router: RouterId, group: bool) -> EngineResult<()> {
        check(unsafe { (self.media.router_set_group_mode)(router.0 as *mut _, group as i32) })
    }
    fn router_set_call_hub(&self, router: RouterId, hub: Option<HubId>) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_call_hub)(router.0 as *mut _, hub.map_or(0, |h| h.0) as *mut _)
        })
    }
    fn router_set_sender(&self, router: RouterId, sender: Option<SessionId>) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_sender)(router.0 as *mut _, sender.map_or(0, |s| s.0) as *mut _)
        })
    }
    fn router_set_receiver(
        &self,
        router: RouterId,
        receiver: Option<SessionId>,
    ) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_receiver)(
                router.0 as *mut _,
                receiver.map_or(0, |s| s.0) as *mut _,
            )
        })
    }
    fn router_set_audio_capture(
        &self,
        router: RouterId,
        capture: Option<CaptureId>,
    ) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_audio_capture)(
                router.0 as *mut _,
                capture.map_or(0, |c| c.0) as *mut _,
            )
        })
    }
    fn router_set_audio_playback(
        &self,
        router: RouterId,
        playback: Option<PlaybackId>,
    ) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_audio_playback)(
                router.0 as *mut _,
                playback.map_or(0, |p| p.0) as *mut _,
            )
        })
    }
    fn router_set_group_sender(
        &self,
        router: RouterId,
        tag: [u8; 8],
        receiver: Option<SessionId>,
        level_probe: Option<PlaybackId>,
    ) -> EngineResult<()> {
        check(unsafe {
            (self.media.router_set_group_sender)(
                router.0 as *mut _,
                tag.as_ptr(),
                receiver.map_or(0, |s| s.0) as *mut _,
                level_probe.map_or(0, |p| p.0) as *mut _,
            )
        })
    }
    fn router_take_requests(&self, router: RouterId) -> EngineResult<RouterRequests> {
        let mut requests = RouterRequests::default();
        check(unsafe { (self.media.router_take_requests)(router.0 as *mut _, &mut requests) })?;
        Ok(requests)
    }
    fn router_inbound(&self, router: RouterId) -> Sink {
        Sink {
            sink: self.media.router_deliver,
            context: router.0,
        }
    }

    fn session_create(&self, hub: HubId, config_json: &str) -> EngineResult<SessionId> {
        let config = config(config_json)?;
        create(|out, error, len, required| unsafe {
            (self.media.session_create_on_call_hub)(
                hub.0 as *mut _,
                config.as_ptr(),
                out,
                error,
                len,
                required,
            )
        })
        .map(SessionId)
    }
    fn session_destroy(&self, session: SessionId) {
        unsafe { (self.media.session_destroy)(session.0 as *mut _) }
    }
    fn session_set_packet_sink(&self, session: SessionId, sink: Option<Sink>) -> EngineResult<()> {
        let (sink, context) = sink_parts(sink);
        check(unsafe { (self.media.session_set_packet_sink)(session.0 as *mut _, sink, context) })
    }
    fn session_request_keyframe(&self, session: SessionId) -> EngineResult<()> {
        check(unsafe { (self.media.session_request_keyframe)(session.0 as *mut _) })
    }
    fn session_set_max_bitrate(&self, session: SessionId, bps: i32) -> EngineResult<()> {
        check(unsafe { (self.media.session_set_max_bitrate)(session.0 as *mut _, bps) })
    }
    fn session_update_abr(&self, session: SessionId) -> EngineResult<AbrTarget> {
        let mut target = AbrTarget::default();
        check(unsafe { (self.media.session_update_abr)(session.0 as *mut _, &mut target) })?;
        Ok(target)
    }
    fn session_transport_rtt_us(&self, session: SessionId) -> EngineResult<i64> {
        let mut rtt = 0i64;
        check(unsafe { (self.media.session_transport_rtt_us)(session.0 as *mut _, &mut rtt) })?;
        Ok(rtt)
    }
    fn session_diagnostics_json(&self, session: SessionId) -> EngineResult<String> {
        self.media
            .read_text(|buffer, len, required| unsafe {
                (self.media.session_diagnostics_json)(session.0 as *mut _, buffer, len, required)
            })
            .ok_or_else(|| EngineError::status(native::STATUS_INTERNAL_ERROR))
    }

    fn session_push_nv12(
        &self,
        session: SessionId,
        frame: Nv12<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()> {
        if !frame.is_valid() {
            return Err(invalid_frame());
        }
        check(unsafe {
            (self.media.session_push_nv12_frame)(
                session.0 as *mut _,
                frame.y.as_ptr(),
                frame.y_stride as i32,
                frame.uv.as_ptr(),
                frame.uv_stride as i32,
                frame.width as i32,
                frame.height as i32,
                i32::from(force_keyframe),
            )
        })
    }
    fn session_push_bgra(
        &self,
        session: SessionId,
        frame: Bgra<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()> {
        if !frame.is_valid() {
            return Err(invalid_frame());
        }
        check(unsafe {
            (self.media.session_push_bgra_frame)(
                session.0 as *mut _,
                frame.data.as_ptr(),
                frame.stride as i32,
                frame.width as i32,
                frame.height as i32,
                i32::from(force_keyframe),
            )
        })
    }
    fn session_push_i420(
        &self,
        session: SessionId,
        frame: I420<'_>,
        force_keyframe: bool,
    ) -> EngineResult<()> {
        if !frame.is_valid() {
            return Err(invalid_frame());
        }
        check(unsafe {
            (self.media.session_push_i420_frame)(
                session.0 as *mut _,
                frame.y.as_ptr(),
                frame.y_stride as i32,
                frame.u.as_ptr(),
                frame.u_stride as i32,
                frame.v.as_ptr(),
                frame.v_stride as i32,
                frame.width as i32,
                frame.height as i32,
                i32::from(force_keyframe),
            )
        })
    }
    fn session_drain_bgra(
        &self,
        session: SessionId,
        buffer: &mut Vec<u8>,
    ) -> EngineResult<Option<DecodedFrame>> {
        let (mut width, mut height, mut rtp, mut timestamp, mut required) =
            (0i32, 0i32, 0u32, 0i64, 0usize);
        // Sizing call first, as the shell did: OK with nothing required = no frame due.
        let status = unsafe {
            (self.media.session_drain_bgra_frame)(
                session.0 as *mut _,
                std::ptr::null_mut(),
                0,
                &mut width,
                &mut height,
                &mut rtp,
                &mut timestamp,
                &mut required,
            )
        };
        if status == native::STATUS_OK && required == 0 {
            return Ok(None);
        }
        if status != native::STATUS_BUFFER_TOO_SMALL {
            check(status)?;
        }
        if required == 0 {
            return Ok(None);
        }
        buffer.resize(required, 0);
        check(unsafe {
            (self.media.session_drain_bgra_frame)(
                session.0 as *mut _,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut width,
                &mut height,
                &mut rtp,
                &mut timestamp,
                &mut required,
            )
        })?;
        Ok(Some(DecodedFrame {
            width: width.max(0) as u32,
            height: height.max(0) as u32,
            rtp_timestamp: rtp,
            timestamp_us: timestamp,
        }))
    }

    fn capture_create(&self, hub: HubId, config_json: &str) -> EngineResult<CaptureId> {
        let config = config(config_json)?;
        create(|out, error, len, required| unsafe {
            (self.media.audio_capture_create_on_call_hub)(
                hub.0 as *mut _,
                config.as_ptr(),
                out,
                error,
                len,
                required,
            )
        })
        .map(CaptureId)
    }
    fn capture_destroy(&self, capture: CaptureId) {
        unsafe { (self.media.audio_capture_destroy)(capture.0 as *mut _) }
    }
    fn capture_set_packet_sink(&self, capture: CaptureId, sink: Option<Sink>) -> EngineResult<()> {
        let (sink, context) = sink_parts(sink);
        check(unsafe {
            (self.media.audio_capture_set_packet_sink)(capture.0 as *mut _, sink, context)
        })
    }
    fn capture_set_muted(&self, capture: CaptureId, muted: bool) -> EngineResult<()> {
        check(unsafe { (self.media.audio_capture_set_muted)(capture.0 as *mut _, muted as i32) })
    }
    fn capture_level(&self, capture: CaptureId) -> EngineResult<f32> {
        let mut level = 0f32;
        check(unsafe { (self.media.audio_capture_level)(capture.0 as *mut _, &mut level) })?;
        Ok(level)
    }
    fn capture_digital_silence_ms(&self, capture: CaptureId) -> EngineResult<i64> {
        let mut ms = 0i64;
        check(unsafe {
            (self.media.audio_capture_digital_silence_ms)(capture.0 as *mut _, &mut ms)
        })?;
        Ok(ms)
    }
    fn capture_diagnostics(&self, capture: CaptureId) -> EngineResult<String> {
        self.media
            .read_text(|buffer, len, required| unsafe {
                (self.media.audio_capture_echo_diagnostics)(
                    capture.0 as *mut _,
                    buffer,
                    len,
                    required,
                )
            })
            .ok_or_else(|| EngineError::status(native::STATUS_INTERNAL_ERROR))
    }
    fn capture_packets_sent(&self, capture: CaptureId) -> EngineResult<u64> {
        let mut sent = 0u64;
        check(unsafe { (self.media.audio_capture_packets_sent)(capture.0 as *mut _, &mut sent) })?;
        Ok(sent)
    }

    fn playback_create(&self, hub: Option<HubId>, config_json: &str) -> EngineResult<PlaybackId> {
        let config = config(config_json)?;
        match hub {
            Some(hub) => create(|out, error, len, required| unsafe {
                (self.media.audio_playback_create_on_call_hub)(
                    hub.0 as *mut _,
                    config.as_ptr(),
                    out,
                    error,
                    len,
                    required,
                )
            }),
            None => create(|out, error, len, required| unsafe {
                (self.media.audio_playback_create)(config.as_ptr(), out, error, len, required)
            }),
        }
        .map(PlaybackId)
    }
    fn playback_destroy(&self, playback: PlaybackId) {
        unsafe { (self.media.audio_playback_destroy)(playback.0 as *mut _) }
    }
    fn playback_set_packet_sink(
        &self,
        playback: PlaybackId,
        sink: Option<Sink>,
    ) -> EngineResult<()> {
        let (sink, context) = sink_parts(sink);
        check(unsafe {
            (self.media.audio_playback_set_packet_sink)(playback.0 as *mut _, sink, context)
        })
    }
    fn playback_level(&self, playback: PlaybackId) -> EngineResult<f32> {
        let mut level = 0f32;
        check(unsafe { (self.media.audio_playback_level)(playback.0 as *mut _, &mut level) })?;
        Ok(level)
    }
    fn playback_set_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()> {
        check(unsafe { (self.media.audio_playback_set_volume)(playback.0 as *mut _, volume) })
    }
    fn playback_set_share_volume(&self, playback: PlaybackId, volume: f32) -> EngineResult<()> {
        check(unsafe { (self.media.audio_playback_set_share_volume)(playback.0 as *mut _, volume) })
    }
    fn playback_share_sound(&self, playback: PlaybackId) -> EngineResult<(bool, f32)> {
        let (mut arrives, mut level) = (0i32, 0f32);
        check(unsafe {
            (self.media.audio_playback_share_sound)(playback.0 as *mut _, &mut arrives, &mut level)
        })?;
        Ok((arrives != 0, level))
    }
    fn playback_stats(&self, playback: PlaybackId) -> EngineResult<PlaybackStats> {
        let mut stats = PlaybackStats::default();
        check(unsafe {
            (self.media.audio_playback_read_counters)(playback.0 as *mut _, &mut stats.accepted)
        })?;
        check(unsafe {
            (self.media.audio_playback_jitter_stats)(playback.0 as *mut _, &mut stats.jitter)
        })?;
        Ok(stats)
    }

    fn scale_bgra(&self, source: Bgra<'_>, target: BgraMut<'_>) -> EngineResult<()> {
        if !source.is_valid() || !target.is_valid() {
            return Err(invalid_frame());
        }
        check(unsafe {
            (self.media.scale_bgra)(
                source.data.as_ptr(),
                source.stride as i32,
                source.width as i32,
                source.height as i32,
                target.data.as_mut_ptr(),
                target.stride as i32,
                target.width as i32,
                target.height as i32,
            )
        })
    }
    fn scale_nv12(&self, source: Nv12<'_>, target: Nv12Mut<'_>) -> EngineResult<()> {
        if !source.is_valid() || !target.is_valid() {
            return Err(invalid_frame());
        }
        check(unsafe {
            (self.media.scale_nv12)(
                source.y.as_ptr(),
                source.y_stride as i32,
                source.uv.as_ptr(),
                source.uv_stride as i32,
                source.width as i32,
                source.height as i32,
                target.y.as_mut_ptr(),
                target.y_stride as i32,
                target.uv.as_mut_ptr(),
                target.uv_stride as i32,
                target.width as i32,
                target.height as i32,
            )
        })
    }
}
