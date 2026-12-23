//! The C ABI of `native/omni-webrtc-media` (`include/omni_webrtc_media.h`), loaded at run time.
//!
//! Only what the call needs is bound; the voice-message Opus calls, the probes and the smoke tests
//! stay with their callers. A library of another ABI is refused: the header and this table change
//! together.

use std::ffi::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};

/// The ABI this table is written against (`OMNI_WEBRTC_MEDIA_ABI_VERSION`).
pub const ABI_VERSION: u32 = 39;

pub type Status = c_int;
pub const STATUS_OK: Status = 0;
pub const STATUS_INVALID_ARGUMENT: Status = 1;
pub const STATUS_BUFFER_TOO_SMALL: Status = 2;
pub const STATUS_NOT_IMPLEMENTED: Status = 3;
pub const STATUS_INTERNAL_ERROR: Status = 4;
pub const STATUS_SWAPCHAIN_LOST: Status = 5;

#[repr(C)]
pub struct RawSession {
    _private: [u8; 0],
}
#[repr(C)]
pub struct RawCallHub {
    _private: [u8; 0],
}
#[repr(C)]
pub struct RawAudioCapture {
    _private: [u8; 0],
}
#[repr(C)]
pub struct RawAudioPlayback {
    _private: [u8; 0],
}
#[repr(C)]
pub struct RawRouter {
    _private: [u8; 0],
}

/// Where a session, capture or playback sends its outgoing packets (the core's packet target).
pub type PacketSink =
    unsafe extern "C" fn(context: *mut c_void, packet: *const u8, packet_len: usize);

/// `OmniWebRtcMediaAbrTarget`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbrTarget {
    pub changed: u32,
    pub target_bitrate_bps: u32,
    pub target_fps: u32,
    pub target_width: u32,
    pub target_height: u32,
    pub state: u32,
}

/// `OmniWebRtcMediaAudioJitterStats` (ABI 33 layout).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioJitterStats {
    pub buffer_ms: u32,
    pub target_ms: u32,
    pub concealed_ms: u64,
    pub accelerated_ms: u64,
    pub decelerated_ms: u64,
    pub delay_estimate_ms: u32,
    pub pending_ms: u32,
    pub device_buffer_ms: u32,
    pub device_queued_ms: u32,
    pub device_latency_ms: u32,
    pub arrival_gap_max_ms: u32,
    pub arrival_late_max_ms: u32,
    pub device_underruns: u32,
    pub device_queued_min_us: u32,
    pub device_period_us: u32,
}

/// `OMNI_WEBRTC_MEDIA_ROUTER_MAX_WANTED_GROUP_SENDERS`.
pub const ROUTER_MAX_WANTED_GROUP_SENDERS: usize = 16;

/// `OmniWebRtcMediaRouterRequests`: what the router asks the conductor to build.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RouterRequests {
    pub video_receiver_wanted: i32,
    pub group_sender_count: u32,
    pub group_sender_tags: [[u8; 8]; ROUTER_MAX_WANTED_GROUP_SENDERS],
    /// Each wanted sender's latest video payload type (0 = no video yet).
    pub group_sender_video_pt: [u8; ROUTER_MAX_WANTED_GROUP_SENDERS],
}

macro_rules! native_table {
    ($($field:ident : $symbol:literal => fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// The loaded module: one function pointer per export the call uses.
        pub struct NativeMedia {
            $(pub $field: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
            /// Where the module was loaded from.
            pub path: PathBuf,
            /// Never unloaded: the module's own threads (libwebrtc, the audio devices) and the
            /// inbound sink handed to the core may outlive this table, as they did in the shell,
            /// which never freed the module either.
            _library: std::mem::ManuallyDrop<libloading::Library>,
        }

        impl NativeMedia {
            /// # Safety
            /// `library` must be `omni_webrtc_media` of [`ABI_VERSION`]; [`NativeMedia::load`] checks it.
            unsafe fn bind(library: libloading::Library, path: PathBuf) -> Result<Self, LoadError> {
                $(
                    let $field = *library
                        .get::<unsafe extern "C" fn($($arg),*) $(-> $ret)?>(concat!($symbol, "\0").as_bytes())
                        .map_err(|_| LoadError::MissingExport($symbol))?;
                )*
                Ok(Self { $($field,)* path, _library: std::mem::ManuallyDrop::new(library) })
            }
        }
    };
}

native_table! {
    abi_version: "omni_webrtc_media_abi_version" => fn() -> u32;
    process_objects_json: "omni_webrtc_media_process_objects_json" => fn(*mut c_char, usize, *mut usize) -> Status;
    call_hub_create: "omni_webrtc_media_call_hub_create" => fn(*mut *mut RawCallHub, *mut c_char, usize, *mut usize) -> Status;
    call_hub_destroy: "omni_webrtc_media_call_hub_destroy" => fn(*mut RawCallHub);
    call_hub_set_network_up: "omni_webrtc_media_call_hub_set_network_up" => fn(*mut RawCallHub, c_int) -> Status;
    session_create_on_call_hub: "omni_webrtc_media_session_create_on_call_hub" =>
        fn(*mut RawCallHub, *const c_char, *mut *mut RawSession, *mut c_char, usize, *mut usize) -> Status;
    session_destroy: "omni_webrtc_media_session_destroy" => fn(*mut RawSession);
    session_push_i420_frame: "omni_webrtc_media_session_push_i420_frame" =>
        fn(*mut RawSession, *const u8, i32, *const u8, i32, *const u8, i32, i32, i32, i32) -> Status;
    session_push_nv12_frame: "omni_webrtc_media_session_push_nv12_frame" =>
        fn(*mut RawSession, *const u8, i32, *const u8, i32, i32, i32, i32) -> Status;
    session_push_bgra_frame: "omni_webrtc_media_session_push_bgra_frame" =>
        fn(*mut RawSession, *const u8, i32, i32, i32, i32) -> Status;
    session_set_max_bitrate: "omni_webrtc_media_session_set_max_bitrate" => fn(*mut RawSession, i32) -> Status;
    session_request_keyframe: "omni_webrtc_media_session_request_keyframe" => fn(*mut RawSession) -> Status;
    session_set_packet_sink: "omni_webrtc_media_session_set_packet_sink" =>
        fn(*mut RawSession, Option<PacketSink>, *mut c_void) -> Status;
    session_transport_rtt_us: "omni_webrtc_media_session_transport_rtt_us" => fn(*mut RawSession, *mut i64) -> Status;
    session_update_abr: "omni_webrtc_media_session_update_abr" => fn(*mut RawSession, *mut AbrTarget) -> Status;
    session_drain_bgra_frame: "omni_webrtc_media_session_drain_bgra_frame" =>
        fn(*mut RawSession, *mut u8, usize, *mut i32, *mut i32, *mut u32, *mut i64, *mut usize) -> Status;
    session_diagnostics_json: "omni_webrtc_media_session_diagnostics_json" =>
        fn(*mut RawSession, *mut c_char, usize, *mut usize) -> Status;
    // The Windows renderer's swapchain, driven by the shell through a receiver lease (omni-ffi
    // `omni_call_media_receiver_*`). NOT_IMPLEMENTED off Windows.
    session_attach_video_renderer: "omni_webrtc_media_session_attach_video_renderer" =>
        fn(*mut RawSession, i32, i32, *mut *mut c_void) -> Status;
    // Android's counterpart: the shell's ANativeWindow, or null to let it go. NOT_IMPLEMENTED elsewhere.
    session_attach_window: "omni_webrtc_media_session_attach_window" =>
        fn(*mut RawSession, *mut c_void) -> Status;
    session_render_attached_video: "omni_webrtc_media_session_render_attached_video" =>
        fn(*mut RawSession, *mut bool) -> Status;
    session_resize_attached_video: "omni_webrtc_media_session_resize_attached_video" =>
        fn(*mut RawSession, i32, i32) -> Status;
    session_set_video_matrix: "omni_webrtc_media_session_set_video_matrix" =>
        fn(*mut RawSession, f32, f32) -> Status;
    session_detach_video_renderer: "omni_webrtc_media_session_detach_video_renderer" =>
        fn(*mut RawSession) -> Status;
    audio_capture_create_on_call_hub: "omni_webrtc_media_audio_capture_create_on_call_hub" =>
        fn(*mut RawCallHub, *const c_char, *mut *mut RawAudioCapture, *mut c_char, usize, *mut usize) -> Status;
    audio_capture_destroy: "omni_webrtc_media_audio_capture_destroy" => fn(*mut RawAudioCapture);
    audio_capture_set_packet_sink: "omni_webrtc_media_audio_capture_set_packet_sink" =>
        fn(*mut RawAudioCapture, Option<PacketSink>, *mut c_void) -> Status;
    audio_capture_set_muted: "omni_webrtc_media_audio_capture_set_muted" => fn(*mut RawAudioCapture, i32) -> Status;
    audio_capture_packets_sent: "omni_webrtc_media_audio_capture_packets_sent" => fn(*mut RawAudioCapture, *mut u64) -> Status;
    audio_capture_level: "omni_webrtc_media_audio_capture_level" => fn(*mut RawAudioCapture, *mut f32) -> Status;
    audio_capture_digital_silence_ms: "omni_webrtc_media_audio_capture_digital_silence_ms" =>
        fn(*mut RawAudioCapture, *mut i64) -> Status;
    audio_capture_echo_diagnostics: "omni_webrtc_media_audio_capture_echo_diagnostics" =>
        fn(*mut RawAudioCapture, *mut c_char, usize, *mut usize) -> Status;
    audio_playback_create: "omni_webrtc_media_audio_playback_create" =>
        fn(*const c_char, *mut *mut RawAudioPlayback, *mut c_char, usize, *mut usize) -> Status;
    audio_playback_create_on_call_hub: "omni_webrtc_media_audio_playback_create_on_call_hub" =>
        fn(*mut RawCallHub, *const c_char, *mut *mut RawAudioPlayback, *mut c_char, usize, *mut usize) -> Status;
    audio_playback_set_packet_sink: "omni_webrtc_media_audio_playback_set_packet_sink" =>
        fn(*mut RawAudioPlayback, Option<PacketSink>, *mut c_void) -> Status;
    audio_playback_destroy: "omni_webrtc_media_audio_playback_destroy" => fn(*mut RawAudioPlayback);
    audio_playback_read_counters: "omni_webrtc_media_audio_playback_read_counters" => fn(*mut RawAudioPlayback, *mut u64) -> Status;
    audio_playback_jitter_stats: "omni_webrtc_media_audio_playback_jitter_stats" =>
        fn(*mut RawAudioPlayback, *mut AudioJitterStats) -> Status;
    audio_playback_level: "omni_webrtc_media_audio_playback_level" => fn(*mut RawAudioPlayback, *mut f32) -> Status;
    audio_playback_set_volume: "omni_webrtc_media_audio_playback_set_volume" => fn(*mut RawAudioPlayback, f32) -> Status;
    audio_playback_set_share_volume: "omni_webrtc_media_audio_playback_set_share_volume" => fn(*mut RawAudioPlayback, f32) -> Status;
    audio_playback_share_sound: "omni_webrtc_media_audio_playback_share_sound" => fn(*mut RawAudioPlayback, *mut i32, *mut f32) -> Status;
    router_create: "omni_webrtc_media_router_create" => fn(*mut *mut RawRouter) -> Status;
    router_destroy: "omni_webrtc_media_router_destroy" => fn(*mut RawRouter);
    router_set_sender: "omni_webrtc_media_router_set_sender" => fn(*mut RawRouter, *mut RawSession) -> Status;
    router_set_receiver: "omni_webrtc_media_router_set_receiver" => fn(*mut RawRouter, *mut RawSession) -> Status;
    router_set_audio_playback: "omni_webrtc_media_router_set_audio_playback" => fn(*mut RawRouter, *mut RawAudioPlayback) -> Status;
    router_set_audio_capture: "omni_webrtc_media_router_set_audio_capture" => fn(*mut RawRouter, *mut RawAudioCapture) -> Status;
    router_set_group_mode: "omni_webrtc_media_router_set_group_mode" => fn(*mut RawRouter, i32) -> Status;
    router_set_call_hub: "omni_webrtc_media_router_set_call_hub" => fn(*mut RawRouter, *mut RawCallHub) -> Status;
    router_set_group_sender: "omni_webrtc_media_router_set_group_sender" =>
        fn(*mut RawRouter, *const u8, *mut RawSession, *mut RawAudioPlayback) -> Status;
    router_take_requests: "omni_webrtc_media_router_take_requests" => fn(*mut RawRouter, *mut RouterRequests) -> Status;
    router_counters: "omni_webrtc_media_router_counters" => fn(*mut RawRouter, *mut u64, *mut u64, *mut u64) -> Status;
    router_deliver: "omni_webrtc_media_router_deliver" => fn(*mut c_void, *const u8, usize);
    // libyuv, for the sender lease's adaptive downscale (the shell's CallVideoFrameScaler).
    scale_bgra: "omni_webrtc_media_scale_bgra" =>
        fn(*const u8, i32, i32, i32, *mut u8, i32, i32, i32) -> Status;
    scale_nv12: "omni_webrtc_media_scale_nv12" =>
        fn(*const u8, i32, *const u8, i32, i32, i32, *mut u8, i32, *mut u8, i32, i32, i32) -> Status;
}

/// Why the module is not there to lead a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// No library at any place it is looked for.
    NotFound(Vec<PathBuf>),
    /// It is there but would not load (a missing dependency, another architecture).
    Unloadable(PathBuf, String),
    /// A library of another ABI: the module and the core were not built together.
    AbiMismatch {
        found: u32,
        expected: u32,
    },
    MissingExport(&'static str),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(places) => write!(
                f,
                "{} not found (looked in {places:?})",
                library_file_name()
            ),
            Self::Unloadable(path, why) => write!(f, "{} would not load: {why}", path.display()),
            Self::AbiMismatch { found, expected } => {
                write!(
                    f,
                    "media module ABI {found}, the core is built for {expected}"
                )
            }
            Self::MissingExport(name) => write!(f, "media module lacks {name}"),
        }
    }
}

impl std::error::Error for LoadError {}

/// The module's file name on this platform.
pub fn library_file_name() -> &'static str {
    if cfg!(windows) {
        "omni_webrtc_media.dll"
    } else if cfg!(target_os = "macos") {
        "libomni_webrtc_media.dylib"
    } else {
        "libomni_webrtc_media.so"
    }
}

/// Where the module is looked for, in order: `OMNI_WEBRTC_MEDIA_DLL` (a file; the name the shell and the stand scripts already use), next to the
/// running program, and — on Android, where the app's libraries are found by name — the bare name.
pub fn candidate_paths() -> Vec<PathBuf> {
    let mut places = Vec::new();
    if let Some(path) = std::env::var_os("OMNI_WEBRTC_MEDIA_DLL").filter(|value| !value.is_empty())
    {
        places.push(PathBuf::from(path));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        places.push(dir.join(library_file_name()));
    }
    if cfg!(target_os = "android") {
        places.push(PathBuf::from(library_file_name()));
    }
    places
}

impl NativeMedia {
    /// Load the module from the first place that has it; a bare name (Android) is left to the
    /// system's library search.
    pub fn load() -> Result<Self, LoadError> {
        // The module the shell already loaded comes first, so the process holds one copy of it (its
        // devices, the echo canceller's reference and the counters are per module). A single-file
        // shell unpacks it to a temporary folder, where neither the variable nor the exe's folder
        // points.
        #[cfg(windows)]
        if let Ok(loaded) =
            libloading::os::windows::Library::open_already_loaded(library_file_name())
        {
            return Self::adopt(loaded.into(), PathBuf::from(library_file_name()));
        }
        let places = candidate_paths();
        for place in &places {
            let bare = place.components().count() == 1;
            if !bare && !place.is_file() {
                continue;
            }
            return Self::load_from(place);
        }
        Err(LoadError::NotFound(places))
    }

    pub fn load_from(path: &Path) -> Result<Self, LoadError> {
        // SAFETY: loading runs the module's initialisers; it is our own library, built with the core.
        let library = unsafe { libloading::Library::new(path) }
            .map_err(|error| LoadError::Unloadable(path.to_path_buf(), error.to_string()))?;
        Self::adopt(library, path.to_path_buf())
    }

    fn adopt(library: libloading::Library, path: PathBuf) -> Result<Self, LoadError> {
        // SAFETY: the symbol's type is the header's; nothing else is read before the ABI matches.
        let found = unsafe {
            let version = library
                .get::<unsafe extern "C" fn() -> u32>(b"omni_webrtc_media_abi_version\0")
                .map_err(|_| LoadError::MissingExport("omni_webrtc_media_abi_version"))?;
            version()
        };
        if found != ABI_VERSION {
            return Err(LoadError::AbiMismatch {
                found,
                expected: ABI_VERSION,
            });
        }
        // SAFETY: the ABI matched, so every type in the table is the header's.
        unsafe { Self::bind(library, path) }
    }

    /// A JSON answer of the module's buffer-and-length convention.
    pub fn read_text(
        &self,
        read: impl Fn(*mut c_char, usize, *mut usize) -> Status,
    ) -> Option<String> {
        let mut buffer = vec![0u8; 4096];
        loop {
            let mut required = 0usize;
            let status = read(buffer.as_mut_ptr().cast(), buffer.len(), &mut required);
            match status {
                STATUS_OK => {
                    let end = buffer
                        .iter()
                        .position(|&byte| byte == 0)
                        .unwrap_or(buffer.len());
                    return Some(String::from_utf8_lossy(&buffer[..end]).into_owned());
                }
                STATUS_BUFFER_TOO_SMALL if required > buffer.len() && required <= 1 << 20 => {
                    buffer = vec![0u8; required + 1];
                }
                _ => return None,
            }
        }
    }
}
