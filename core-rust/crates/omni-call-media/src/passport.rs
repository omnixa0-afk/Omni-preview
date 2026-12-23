//! The capability passport: what this machine announces to the peer before a call's media starts
//! (`RealtimeMediaCapabilitiesV1`). Ported from the Windows shell's `CallVideoPreferences`,
//! `CallVideoCodecFactory` and `CallVideoService.BuildLocalCapabilities`; the result is field for
//! field what the shell published for the same inputs.
//!
//! Everything the shell read from the operating system is plain input here: `PlatformFacts` (what
//! the machine has), `CallPreferences` (Settings → Calls) and `CallIntent` (this call's state).

use crate::codec_health::CodecHealth;
use crate::device_selection::{self, MediaDirection};
use crate::probe::NativeProbe;
use omni_types::{
    RealtimeCpuLoad, RealtimeMediaCapabilitiesV1, RealtimePowerSource, RealtimeVideoBitrateLevel,
    RealtimeVideoCodec, RealtimeVideoCodecCapabilityV1, RealtimeVideoCodecSideV1,
    RealtimeVideoPixelFormat, RealtimeVideoProfileCapabilityV1, VideoContent,
};

/// The passport's datagram budget (the shell's `CallVideoRtpConstants.MaxDatagramBytes`).
pub const MAX_DATAGRAM_BYTES: u32 = 1000;
/// The protocol's limit on a codec line's `implementation`.
const MAX_CODEC_IMPLEMENTATION_UTF8_BYTES: usize = 128;

/// The capture pixel formats the native session takes, NV12 first.
pub const SUPPORTED_CAPTURE_PIXEL_FORMATS: [RealtimeVideoPixelFormat; 2] = [
    RealtimeVideoPixelFormat::Nv12,
    RealtimeVideoPixelFormat::Bgra,
];

pub const DEFAULT_TARGET_FPS: u32 = 30;
pub const DEFAULT_MAX_FPS: u32 = 60;
/// The default size is 720p, and it is a SUGGESTION, not a ceiling: the sender picks up to its
/// camera's or screen's maximum (`build_resolution_options`).
pub const DEFAULT_PREFERRED_CAPTURE_WIDTH: u32 = 1280;
pub const DEFAULT_PREFERRED_CAPTURE_HEIGHT: u32 = 720;
/// A shared screen goes in its own size by default, but not above this height: past 1440p text
/// stays sharp while the bits per frame double.
pub const DEFAULT_MAX_SCREEN_HEIGHT: u32 = 1440;
/// A shared screen's frame rate unless 60 is picked: text needs bits per frame, not frames. Remote
/// control wants 60 (the pointer follows the hand), and the frame-rate setting's 60 gives it.
pub const SCREEN_FPS: u32 = 30;
/// The rung offered by default when the source reaches it.
pub const DEFAULT_RESOLUTION_HEIGHT: u32 = 720;
/// The rungs shown in the menu: suggestions. Anything above the source's maximum is dropped, and
/// the maximum itself is added as the top line even when it matches no rung (odd sensors, monitors).
const OFFERED_RESOLUTION_HEIGHTS: [u32; 8] = [2160, 1440, 1080, 720, 540, 480, 360, 240];

/// Settings → Calls → codec: a CEILING, not an order — codecs above it are not used for what this
/// machine sends or receives; below it the core still picks per direction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodecPreference {
    #[default]
    Auto,
    UpToH265,
    H264,
}

/// Settings → Calls → frames per second: the most the camera and the screen are sent at. A camera that
/// cannot do as many gives what it can; it never stands in the way of the screen's rate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameRatePreference {
    #[default]
    Fps30,
    Fps60,
}

/// A picture size. A menu line keeps both sides even: H.264 requires it, and an odd side fails
/// the session's creation, not a single frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Resolution {
    pub width: u32,
    pub height: u32,
}

impl Resolution {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    pub const fn even(width: u32, height: u32) -> Self {
        Self {
            width: width - width % 2,
            height: height - height % 2,
        }
    }
}

/// One format the camera delivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pixel_format: RealtimeVideoPixelFormat,
}

/// What this machine does with one codec: `None` = cannot, `Some(true)` = in hardware,
/// `Some(false)` = in software.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodecSupport {
    pub codec: RealtimeVideoCodec,
    pub payload_type: u8,
    pub encode_hardware: Option<bool>,
    pub decode_hardware: Option<bool>,
    /// For diagnostics; travels as the line's `implementation`.
    pub implementation: String,
}

/// What the machine has. Each field says where the Windows shell gets it today.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlatformFacts {
    /// The camera's formats, normalized (`normalize_capture_formats`). Empty = no camera, a busy
    /// camera or a failed probe. Windows: `CallVideoCaptureProbe.ProbeAsync`
    /// (CallVideoCaptureProbe.cs:40-100, WinRT `MediaFrameSourceGroup` + `MediaCapture`; MJPG is
    /// listed as NV12, YUY2 is not taken), awaited in `CallVideoService.EnsureCaptureProbeAsync`.
    pub camera_formats: Vec<CaptureFormat>,
    /// The native module's hardware proof. Windows: `NativeWebRtcMediaProbe.GetProbeResult`
    /// (NativeWebRtcMediaProbe.cs:103, from `omni_webrtc_media_probe_json` or the stored proof,
    /// parsed at :353-407).
    pub probe: NativeProbe,
    /// This machine can share its screen. Windows: `GraphicsCaptureSession.IsSupported()`
    /// (ScreenShareCaptureSource.cs:82, read at CallVideoService.cs:453).
    pub can_share_screen: bool,
    /// Running from a battery now. Windows: `PowerManager.BatteryStatus != NotPresent &&
    /// PowerSupplyStatus == NotPresent`, unknown = mains (CallVideoService.cs:2142-2154).
    pub on_battery: bool,
    /// Coarse processor load (`classify_cpu_load`). Windows: `ProcessorLoad.Read`
    /// (ProcessorLoad.cs:17, kernel32 `GetSystemTimes` busy share since the previous reading).
    pub cpu_load: RealtimeCpuLoad,
}

/// Settings → Calls. Windows keeps them in `CallVideoService` fields set from Settings
/// (CallVideoService.cs:64-410: `codecPreference`, `selectedResolution`, `frameRatePreference`,
/// `bitratePreference`, `encodeDevicePreferenceKey`, `decodeDevicePreferenceKey`), persisted in
/// device-preferences.json.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallPreferences {
    pub codec: CodecPreference,
    /// The camera size picked (default: `default_resolution` of the camera's options).
    pub resolution: Resolution,
    pub frame_rate: FrameRatePreference,
    pub bitrate: RealtimeVideoBitrateLevel,
    /// The encode card key (`device_selection::AUTO_KEY`, a card's description); `None` = Auto.
    pub encode_device_key: Option<String>,
    /// The decode card key (Auto, `SOFTWARE_KEY` or a description); `None` = Auto.
    pub decode_device_key: Option<String>,
}

impl Default for CallPreferences {
    fn default() -> Self {
        Self {
            codec: CodecPreference::Auto,
            resolution: Resolution::even(
                DEFAULT_PREFERRED_CAPTURE_WIDTH,
                DEFAULT_PREFERRED_CAPTURE_HEIGHT,
            ),
            frame_rate: FrameRatePreference::default(),
            bitrate: RealtimeVideoBitrateLevel::Auto,
            encode_device_key: None,
            decode_device_key: None,
        }
    }
}

/// This call's state that shapes the passport.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallIntent {
    /// A remote-control session: the camera is not probed and not offered (Windows:
    /// `CallVideoService.CameraNotNeeded`, set at MainWindow.Calls.cs:675).
    pub camera_not_needed: bool,
    /// A screen share runs: the passport describes the screen (Windows: `localScreenShareRequested`).
    pub screen_share: bool,
    /// The shared screen's size (Windows: `screenShareResolution`, from `screen_share_start_resolution`).
    pub screen_share_resolution: Option<Resolution>,
}

/// The codec's wire name.
pub fn codec_name(codec: RealtimeVideoCodec) -> &'static str {
    match codec {
        RealtimeVideoCodec::H264 => "h264",
        RealtimeVideoCodec::H265 => "h265",
        RealtimeVideoCodec::Av1 => "av1",
    }
}

/// Under 35 % busy is low, from 75 % high; unknown counts as medium.
pub fn classify_cpu_load(busy_fraction: Option<f64>) -> RealtimeCpuLoad {
    match busy_fraction {
        Some(busy) if busy < 0.35 => RealtimeCpuLoad::Low,
        Some(busy) if busy >= 0.75 => RealtimeCpuLoad::High,
        _ => RealtimeCpuLoad::Medium,
    }
}

/// A stored bitrate setting: "economy", "max", anything else Auto.
pub fn parse_bitrate_level(value: Option<&str>) -> RealtimeVideoBitrateLevel {
    match value.map(|value| value.trim().to_lowercase()).as_deref() {
        Some("economy") => RealtimeVideoBitrateLevel::Economy,
        Some("max") => RealtimeVideoBitrateLevel::Max,
        _ => RealtimeVideoBitrateLevel::Auto,
    }
}

/// The camera formats as observed, cleaned: zero sizes dropped, duplicates merged, smallest first
/// (by area, then fps, then pixel format name).
pub fn normalize_capture_formats(formats: &[CaptureFormat]) -> Vec<CaptureFormat> {
    let mut normalized: Vec<CaptureFormat> = Vec::new();
    for format in formats
        .iter()
        .filter(|format| format.width > 0 && format.height > 0 && format.fps > 0)
    {
        if !normalized.contains(format) {
            normalized.push(*format);
        }
    }
    normalized.sort_by(|a, b| {
        area(a.width, a.height)
            .cmp(&area(b.width, b.height))
            .then(a.fps.cmp(&b.fps))
            .then(pixel_format_name(a.pixel_format).cmp(pixel_format_name(b.pixel_format)))
    });
    normalized
}

/// What the sender can pick for this source: its own size first, then the rungs below it, in the
/// source's proportions with both sides even.
pub fn build_resolution_options(source_width: u32, source_height: u32) -> Vec<Resolution> {
    if source_width == 0 || source_height == 0 {
        return Vec::new();
    }
    let mut options = vec![Resolution::even(source_width, source_height)];
    for height in OFFERED_RESOLUTION_HEIGHTS {
        if height >= source_height {
            continue;
        }
        // .NET's default rounding, half to even (`even` below makes the mode moot, kept for fidelity).
        let width = (f64::from(source_width) * f64::from(height) / f64::from(source_height))
            .round_ties_even() as u32;
        let option = Resolution::even(width, height);
        if option.width == 0 || option.height == 0 || options.contains(&option) {
            continue;
        }
        options.push(option);
    }
    options
}

/// The default pick: 720p, or the source's maximum when it does not reach 720p.
pub fn default_resolution(options: &[Resolution]) -> Resolution {
    let Some(first) = options.first() else {
        return Resolution::even(
            DEFAULT_PREFERRED_CAPTURE_WIDTH,
            DEFAULT_PREFERRED_CAPTURE_HEIGHT,
        );
    };
    let mut best: Option<Resolution> = None;
    for option in options
        .iter()
        .filter(|option| option.height <= DEFAULT_RESOLUTION_HEIGHT)
    {
        if best.is_none_or(|best| option.height > best.height) {
            best = Some(*option);
        }
    }
    // No rung fits 720p: the source is smaller than all of them, and its maximum is the best.
    best.unwrap_or(*first)
}

/// A shared screen's default size: its own size, but not above 1440p.
pub fn default_screen_resolution(options: &[Resolution]) -> Resolution {
    options
        .iter()
        .find(|option| option.height <= DEFAULT_MAX_SCREEN_HEIGHT)
        .or(options.last())
        .copied()
        .unwrap_or(Resolution::even(
            DEFAULT_PREFERRED_CAPTURE_WIDTH,
            DEFAULT_PREFERRED_CAPTURE_HEIGHT,
        ))
}

/// The size a new share starts at: the one asked for; else the size last PICKED from the menu when
/// this source has it; else the source's own size up to 1440p. `last_picked` is never a size a
/// share merely ran at: remembering those made one 720p source pin every later share of a 1080p
/// monitor at 720p, because 720p is one of that monitor's rungs.
pub fn screen_share_start_resolution(
    options: &[Resolution],
    requested: Option<Resolution>,
    last_picked: Option<Resolution>,
) -> Resolution {
    requested
        .or(last_picked.filter(|picked| options.contains(picked)))
        .unwrap_or_else(|| default_screen_resolution(options))
}

/// The shared screen's frame rate for the user's pick: 60 when chosen, else 30.
pub fn screen_fps_for(preference: FrameRatePreference) -> u32 {
    if preference == FrameRatePreference::Fps60 {
        60
    } else {
        SCREEN_FPS
    }
}

/// Whether the camera can serve the picked profile. The camera button is gated on this, so a
/// machine that cannot capture shows a disabled button with a reason instead of one that fails.
pub fn can_capture_video(
    resolution: Resolution,
    frame_rate: FrameRatePreference,
    camera_formats: &[CaptureFormat],
) -> bool {
    capture_profile(resolution, frame_rate, camera_formats).is_some()
}

/// The passport's codec lines from the proof, narrowed by Settings' device choices and by what
/// broke in this call. Windows: `CallVideoService.BuildNativeRealtimeCodecs`.
pub fn local_codecs(
    probe: &NativeProbe,
    preferences: &CallPreferences,
    health: &CodecHealth,
) -> Vec<CodecSupport> {
    if !probe.native_session {
        return Vec::new();
    }
    // The encode card is resolved for a camera even while a screen is shared, as the shell did.
    let encode = device_selection::resolve(
        MediaDirection::Encode,
        preferences.encode_device_key.as_deref(),
        &probe.video_devices,
        false,
    );
    let decode = device_selection::resolve(
        MediaDirection::Decode,
        preferences.decode_device_key.as_deref(),
        &probe.video_devices,
        false,
    );
    // A card picked by name encodes in its own codecs only — otherwise the passport offers what
    // another card proved and that card does the encoding.
    let encode_hardware_codecs = encode.explicit.then(|| {
        device_selection::hardware_encode_codecs(
            encode.vendor_id,
            true,
            Some(&probe.hardware_encoder_vendors),
        )
    });
    let codecs = restrict_to_devices(
        probe.supported_codecs(),
        encode.use_software,
        decode.use_software,
        encode_hardware_codecs.as_deref(),
    );
    health.apply(codecs)
}

/// Settings may send encoding or decoding to the processor. Then the passport must not promise
/// what only the video card does: the session skips the hardware path, and a codec without a
/// software one (HEVC both ways, hardware AV1 encode) would leave the call without a picture.
pub fn restrict_to_devices(
    codecs: Vec<CodecSupport>,
    encode_software_only: bool,
    decode_software_only: bool,
    encode_hardware_codecs: Option<&[RealtimeVideoCodec]>,
) -> Vec<CodecSupport> {
    if !encode_software_only && !decode_software_only && encode_hardware_codecs.is_none() {
        return codecs;
    }
    let mut restricted = Vec::new();
    for mut codec in codecs {
        // Software here is libwebrtc's built-in set: AV1 alone. H.264 and HEVC have no software
        // path, so on the processor they drop out and the pair falls to AV1.
        let software = (codec.codec == RealtimeVideoCodec::Av1).then_some(false);
        if encode_software_only && codec.encode_hardware == Some(true) {
            codec.encode_hardware = software;
        }
        // A card picked by name: hardware encode only in the codecs THAT card does. Another
        // card's codec is not offered, so the sender lands on one this card encodes.
        if let Some(card_codecs) = encode_hardware_codecs {
            if codec.encode_hardware == Some(true) && !card_codecs.contains(&codec.codec) {
                codec.encode_hardware = software;
            }
        }
        if decode_software_only && codec.decode_hardware == Some(true) {
            codec.decode_hardware = software;
        }
        if codec.encode_hardware.is_some() || codec.decode_hardware.is_some() {
            restricted.push(codec);
        }
    }
    restricted
}

/// This machine's passport for a call. Deliberately CANNOT fail: no camera, no hardware H.264, an
/// empty capture probe — each narrows what we offer, none stops us announcing ourselves. It used
/// to fail on each of those and the call's AUDIO went down with the video (no capabilities, no
/// negotiated session, neither side started audio). Windows: `CallVideoService.BuildLocalCapabilities`.
pub fn build_local_capabilities(
    dialog_key: &str,
    preferences: &CallPreferences,
    facts: &PlatformFacts,
    intent: &CallIntent,
    health: &CodecHealth,
    sent_at_unix_ms: i64,
) -> RealtimeMediaCapabilitiesV1 {
    let codecs = local_codecs(&facts.probe, preferences, health);
    let camera_formats: &[CaptureFormat] = if intent.camera_not_needed {
        &[]
    } else {
        &facts.camera_formats
    };
    build_capabilities(
        dialog_key,
        preferences,
        facts,
        camera_formats,
        intent,
        &codecs,
        sent_at_unix_ms,
    )
}

/// The passport from given codec lines (the shell's `CallVideoPreferences.BuildCapabilities`).
pub fn build_capabilities(
    dialog_key: &str,
    preferences: &CallPreferences,
    facts: &PlatformFacts,
    camera_formats: &[CaptureFormat],
    intent: &CallIntent,
    supported_codecs: &[CodecSupport],
    sent_at_unix_ms: i64,
) -> RealtimeMediaCapabilitiesV1 {
    let codecs = select_codecs(preferences.codec, supported_codecs);
    // The profile says what this machine SENDS now: the shared screen while a share runs, else
    // the camera.
    let video = if codecs.is_empty() {
        None
    } else if let (true, Some(screen)) = (intent.screen_share, intent.screen_share_resolution) {
        Some(screen_profile(screen, preferences.frame_rate))
    } else {
        Some(
            capture_profile(
                preferences.resolution,
                preferences.frame_rate,
                camera_formats,
            )
            .unwrap_or_else(|| decode_only_profile(facts.can_share_screen)),
        )
    };
    RealtimeMediaCapabilitiesV1 {
        dialog_key: dialog_key.to_string(),
        capabilities_id: String::new(),
        codecs: codecs
            .iter()
            .map(|codec| RealtimeVideoCodecCapabilityV1 {
                codec: codec.codec,
                payload_type: codec.payload_type,
                encode: codec.encode_hardware.map(side),
                decode: codec.decode_hardware.map(side),
                implementation: normalize_codec_implementation(&codec.implementation),
            })
            .collect(),
        power: if facts.on_battery {
            RealtimePowerSource::Battery
        } else {
            RealtimePowerSource::Mains
        },
        cpu_load: facts.cpu_load,
        codec_ceiling: match preferences.codec {
            CodecPreference::H264 => Some(RealtimeVideoCodec::H264),
            CodecPreference::UpToH265 => Some(RealtimeVideoCodec::H265),
            CodecPreference::Auto => None,
        },
        bitrate_level: preferences.bitrate,
        content: if intent.screen_share {
            VideoContent::Screen
        } else {
            VideoContent::Camera
        },
        video,
        max_datagram_bytes: MAX_DATAGRAM_BYTES,
        // The shell always announced feedback support (its probe's flag was not consulted).
        supports_rtcp_feedback: true,
        sent_at_unix_ms,
    }
}

/// One line for diagnostics: what the passport said about content, load, power, ceiling, bitrate.
pub fn passport_summary(capabilities: &RealtimeMediaCapabilitiesV1) -> String {
    let content = match capabilities.content {
        VideoContent::Camera => "camera",
        VideoContent::Screen => "screen",
    };
    let cpu = match capabilities.cpu_load {
        RealtimeCpuLoad::Low => "low",
        RealtimeCpuLoad::Medium => "medium",
        RealtimeCpuLoad::High => "high",
    };
    let power = match capabilities.power {
        RealtimePowerSource::Mains => "mains",
        RealtimePowerSource::Battery => "battery",
    };
    let mut summary = format!("content:{content} cpu:{cpu} power:{power}");
    if let Some(ceiling) = capabilities.codec_ceiling {
        summary.push_str(&format!(" ceiling:{}", codec_name(ceiling)));
    }
    match capabilities.bitrate_level {
        RealtimeVideoBitrateLevel::Auto => {}
        RealtimeVideoBitrateLevel::Economy => summary.push_str(" bitrate:economy"),
        RealtimeVideoBitrateLevel::Max => summary.push_str(" bitrate:max"),
    }
    summary
}

fn side(hardware: bool) -> RealtimeVideoCodecSideV1 {
    RealtimeVideoCodecSideV1 {
        hardware,
        max_width: 0,
        max_height: 0,
        max_fps: 0,
    }
}

/// The passport's codec lines. A ceiling of H.264 also travels as `codec_ceiling`, so the peer
/// does not send us anything above it either. Software H.264 encoding is never offered.
fn select_codecs(preference: CodecPreference, supported: &[CodecSupport]) -> Vec<CodecSupport> {
    let forced = (preference == CodecPreference::H264).then_some(RealtimeVideoCodec::H264);
    supported
        .iter()
        .filter(|codec| {
            codec.codec != RealtimeVideoCodec::H264 || codec.encode_hardware != Some(false)
        })
        .filter(|codec| forced.is_none_or(|forced| codec.codec == forced))
        .cloned()
        .collect()
}

/// No camera to send. Sendable when this machine can share its screen, so a video direction exists
/// before a share starts (two camera-less machines otherwise negotiated audio-only and could never
/// show each other a screen). The 1280x720 maximum is what that direction sends before a share; a
/// 1:1 share re-announces with its own size. A group call does not re-announce on a share, so
/// there a camera-less machine's share goes at most 1280x720. What it RECEIVES is not limited
/// here — that is its codec lines' decode side.
fn decode_only_profile(can_share_screen: bool) -> RealtimeVideoProfileCapabilityV1 {
    RealtimeVideoProfileCapabilityV1 {
        min_width: 1,
        min_height: 1,
        min_fps: 1,
        preferred_width: DEFAULT_PREFERRED_CAPTURE_WIDTH,
        preferred_height: DEFAULT_PREFERRED_CAPTURE_HEIGHT,
        preferred_fps: DEFAULT_TARGET_FPS,
        max_width: DEFAULT_PREFERRED_CAPTURE_WIDTH,
        max_height: DEFAULT_PREFERRED_CAPTURE_HEIGHT,
        max_fps: DEFAULT_MAX_FPS,
        pixel_formats: SUPPORTED_CAPTURE_PIXEL_FORMATS.to_vec(),
        can_send_video: can_share_screen,
    }
}

/// The shared screen in the size picked for it, at `screen_fps_for` at most.
pub fn screen_profile(
    screen: Resolution,
    frame_rate: FrameRatePreference,
) -> RealtimeVideoProfileCapabilityV1 {
    let fps = screen_fps_for(frame_rate);
    RealtimeVideoProfileCapabilityV1 {
        min_width: screen.width,
        min_height: screen.height,
        min_fps: 1,
        preferred_width: screen.width,
        preferred_height: screen.height,
        preferred_fps: fps,
        max_width: screen.width,
        max_height: screen.height,
        max_fps: fps,
        pixel_formats: SUPPORTED_CAPTURE_PIXEL_FORMATS.to_vec(),
        can_send_video: true,
    }
}

/// The camera's profile for the pick, or `None` when the camera cannot serve it. The pick is an
/// EXACT size, not a range: a range once let the capture silently arrive in another size.
fn capture_profile(
    resolution: Resolution,
    frame_rate: FrameRatePreference,
    formats: &[CaptureFormat],
) -> Option<RealtimeVideoProfileCapabilityV1> {
    let width = resolution.width.max(1);
    let height = resolution.height.max(1);
    let fps = formats
        .iter()
        .filter(|format| format.width >= width && format.height >= height && format.fps >= 1)
        .map(|format| format.fps.min(preferred_fps(frame_rate)))
        .max()?;
    let pixel_formats = published_pixel_formats(formats, width, height, fps);
    if pixel_formats.is_empty() {
        return None;
    }
    Some(RealtimeVideoProfileCapabilityV1 {
        min_width: width,
        min_height: height,
        min_fps: fps,
        preferred_width: width,
        preferred_height: height,
        preferred_fps: fps,
        max_width: width,
        max_height: height,
        max_fps: fps,
        pixel_formats,
        can_send_video: true,
    })
}

/// The camera's pixel formats that serve the profile, NV12 first.
fn published_pixel_formats(
    formats: &[CaptureFormat],
    width: u32,
    height: u32,
    min_fps: u32,
) -> Vec<RealtimeVideoPixelFormat> {
    let mut pixel_formats: Vec<RealtimeVideoPixelFormat> = Vec::new();
    for format in formats
        .iter()
        .filter(|format| format.width >= width && format.height >= height && format.fps >= min_fps)
    {
        if !pixel_formats.contains(&format.pixel_format) {
            pixel_formats.push(format.pixel_format);
        }
    }
    // A stable sort: NV12 first, the rest in the order seen.
    pixel_formats.sort_by_key(|format| *format != RealtimeVideoPixelFormat::Nv12);
    pixel_formats
}

fn preferred_fps(preference: FrameRatePreference) -> u32 {
    match preference {
        FrameRatePreference::Fps30 => DEFAULT_TARGET_FPS,
        FrameRatePreference::Fps60 => 60,
    }
}

fn area(width: u32, height: u32) -> u64 {
    u64::from(width) * u64::from(height)
}

fn pixel_format_name(format: RealtimeVideoPixelFormat) -> &'static str {
    match format {
        RealtimeVideoPixelFormat::Nv12 => "nv12",
        RealtimeVideoPixelFormat::I420 => "i420",
        RealtimeVideoPixelFormat::Bgra => "bgra",
    }
}

/// Trimmed and cut to the protocol's 128 UTF-8 bytes on a character boundary; blank = none.
fn normalize_codec_implementation(implementation: &str) -> Option<String> {
    let trimmed = implementation.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = 0;
    for (index, character) in trimmed.char_indices() {
        if index + character.len_utf8() > MAX_CODEC_IMPLEMENTATION_UTF8_BYTES {
            break;
        }
        end = index + character.len_utf8();
    }
    (end > 0).then(|| trimmed[..end].to_string())
}
