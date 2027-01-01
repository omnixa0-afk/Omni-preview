//! The passport. The first group is ported from the Windows shell's RealtimeMediaContractTests
//! (its `CallVideoPreferences` and probe cases). The machine scenarios after it have expectations
//! derived by reading the shell's `CallVideoService.BuildLocalCapabilities` /
//! `BuildNativeRealtimeCodecs` and `CallVideoPreferences.BuildCapabilities` for the same inputs.

use crate::codec_health::CodecHealth;
use crate::passport::{
    build_capabilities, build_local_capabilities, build_resolution_options, can_capture_video,
    classify_cpu_load, default_resolution, default_screen_resolution, local_codecs,
    normalize_capture_formats, parse_bitrate_level, passport_summary, restrict_to_devices,
    screen_share_start_resolution, CallIntent, CallPreferences, CaptureFormat, CodecPreference,
    CodecSupport, FrameRatePreference, PlatformFacts, Resolution,
};
use crate::probe::NativeProbe;
use omni_types::{
    RealtimeCpuLoad, RealtimeMediaCapabilitiesV1, RealtimePowerSource, RealtimeVideoBitrateLevel,
    RealtimeVideoCodec::{self, Av1, H264, H265},
    RealtimeVideoCodecCapabilityV1, RealtimeVideoCodecSideV1,
    RealtimeVideoPixelFormat::{self, Bgra, Nv12},
    RealtimeVideoProfileCapabilityV1, VideoContent,
};

const DIALOG: &str = "dialog::acct";

fn format(
    width: u32,
    height: u32,
    fps: u32,
    pixel_format: RealtimeVideoPixelFormat,
) -> CaptureFormat {
    CaptureFormat {
        width,
        height,
        fps,
        pixel_format,
    }
}

/// The shell's `TestCaptureProbe()` default camera.
fn test_camera() -> Vec<CaptureFormat> {
    normalize_capture_formats(&[
        format(854, 480, 30, Bgra),
        format(1280, 720, 30, Bgra),
        format(1920, 1080, 60, Bgra),
        format(1920, 1080, 60, Nv12),
    ])
}

fn h264_line(encode: Option<bool>, decode: Option<bool>, implementation: &str) -> CodecSupport {
    CodecSupport {
        codec: H264,
        payload_type: 102,
        encode_hardware: encode,
        decode_hardware: decode,
        implementation: implementation.to_string(),
    }
}

fn hardware_h264() -> Vec<CodecSupport> {
    vec![h264_line(Some(true), Some(true), "h264/test")]
}

fn preferences(
    codec: CodecPreference,
    width: u32,
    height: u32,
    frame_rate: FrameRatePreference,
) -> CallPreferences {
    CallPreferences {
        codec,
        resolution: Resolution::new(width, height),
        frame_rate,
        ..CallPreferences::default()
    }
}

/// The shell's `BuildCapabilities` with its defaults (no share, mains, medium load).
fn passport(
    preferences: &CallPreferences,
    camera: &[CaptureFormat],
    codecs: &[CodecSupport],
    can_share_screen: bool,
) -> RealtimeMediaCapabilitiesV1 {
    let facts = PlatformFacts {
        can_share_screen,
        ..PlatformFacts::default()
    };
    build_capabilities(
        DIALOG,
        preferences,
        &facts,
        camera,
        &CallIntent::default(),
        codecs,
        123,
    )
}

fn video(capabilities: &RealtimeMediaCapabilitiesV1) -> &RealtimeVideoProfileCapabilityV1 {
    capabilities.video.as_ref().expect("a video profile")
}

#[test]
fn passport_restricts_codecs_to_software_when_settings_send_work_to_the_processor() {
    let all = vec![
        CodecSupport {
            codec: Av1,
            payload_type: 45,
            encode_hardware: Some(true),
            decode_hardware: Some(false),
            implementation: String::new(),
        },
        CodecSupport {
            codec: H265,
            payload_type: 49,
            encode_hardware: Some(true),
            decode_hardware: Some(true),
            implementation: String::new(),
        },
        h264_line(Some(true), Some(true), ""),
    ];
    assert_eq!(restrict_to_devices(all.clone(), false, false, None), all);

    let find = |lines: &[CodecSupport], codec: RealtimeVideoCodec| {
        lines.iter().find(|line| line.codec == codec).cloned()
    };
    let decode_on_cpu = restrict_to_devices(all.clone(), false, true, None);
    assert_eq!(
        find(&decode_on_cpu, H264).map(|l| (l.encode_hardware, l.decode_hardware)),
        Some((Some(true), None))
    );
    assert_eq!(
        find(&decode_on_cpu, H265).map(|l| (l.encode_hardware, l.decode_hardware)),
        Some((Some(true), None))
    );

    let both_on_cpu = restrict_to_devices(all, true, true, None);
    assert!(find(&both_on_cpu, H265).is_none());
    assert!(find(&both_on_cpu, H264).is_none());
    assert_eq!(
        find(&both_on_cpu, Av1).map(|l| l.encode_hardware),
        Some(Some(false))
    );
}

#[test]
fn passport_carries_the_codec_setting_as_a_ceiling() {
    for (preference, ceiling) in [
        (CodecPreference::Auto, None),
        (CodecPreference::UpToH265, Some(H265)),
        (CodecPreference::H264, Some(H264)),
    ] {
        let capabilities = passport(
            &preferences(preference, 1280, 720, FrameRatePreference::Fps30),
            &test_camera(),
            &hardware_h264(),
            false,
        );
        assert_eq!(capabilities.codec_ceiling, ceiling, "{preference:?}");
    }
}

#[test]
fn screen_share_defaults_to_its_own_size_up_to_1440p() {
    for (width, height, expected) in [
        (1920, 1080, Resolution::new(1920, 1080)),
        (2560, 1440, Resolution::new(2560, 1440)),
        (3840, 2160, Resolution::new(2560, 1440)),
        (1366, 768, Resolution::new(1366, 768)),
    ] {
        assert_eq!(
            default_screen_resolution(&build_resolution_options(width, height)),
            expected
        );
    }
}

#[test]
fn screen_share_starts_at_the_asked_or_picked_size_else_its_own() {
    let monitor = build_resolution_options(1920, 1080);
    let size = Resolution::new;
    // Nothing picked: the monitor's own size.
    assert_eq!(
        screen_share_start_resolution(&monitor, None, None),
        size(1920, 1080)
    );
    // 720p picked: the monitor has that rung.
    assert_eq!(
        screen_share_start_resolution(&monitor, None, Some(size(1280, 720))),
        size(1280, 720)
    );
    // A pick this monitor cannot give: its own size.
    assert_eq!(
        screen_share_start_resolution(&monitor, None, Some(size(2560, 1440))),
        size(1920, 1080)
    );
    // Asked for at the start: wins over the pick.
    assert_eq!(
        screen_share_start_resolution(&monitor, Some(size(960, 540)), Some(size(1280, 720))),
        size(960, 540)
    );
}

#[test]
fn passport_describes_the_shared_screen_while_it_is_shared() {
    let facts = PlatformFacts {
        can_share_screen: true,
        ..PlatformFacts::default()
    };
    let intent = CallIntent {
        screen_share: true,
        screen_share_resolution: Some(Resolution::new(1920, 1080)),
        ..CallIntent::default()
    };
    let capabilities = build_capabilities(
        DIALOG,
        &preferences(CodecPreference::Auto, 1280, 720, FrameRatePreference::Fps30),
        &facts,
        &test_camera(),
        &intent,
        &hardware_h264(),
        1,
    );
    assert_eq!(capabilities.content, VideoContent::Screen);
    let video = video(&capabilities);
    assert!(video.can_send_video);
    assert_eq!(
        (
            video.preferred_width,
            video.preferred_height,
            video.preferred_fps
        ),
        (1920, 1080, 30)
    );
    assert_eq!((video.max_width, video.max_height), (1920, 1080));
}

#[test]
fn processor_load_is_classified_coarsely() {
    assert_eq!(classify_cpu_load(None), RealtimeCpuLoad::Medium);
    assert_eq!(classify_cpu_load(Some(0.10)), RealtimeCpuLoad::Low);
    assert_eq!(classify_cpu_load(Some(0.50)), RealtimeCpuLoad::Medium);
    assert_eq!(classify_cpu_load(Some(0.90)), RealtimeCpuLoad::High);
    assert_eq!(
        classify_cpu_load(Some(0.35)),
        RealtimeCpuLoad::Medium,
        "35 % is no longer low"
    );
    assert_eq!(
        classify_cpu_load(Some(0.75)),
        RealtimeCpuLoad::High,
        "75 % is already high"
    );
}

#[test]
fn bitrate_setting_parses_known_words_and_defaults_to_auto() {
    assert_eq!(
        parse_bitrate_level(Some(" Economy ")),
        RealtimeVideoBitrateLevel::Economy
    );
    assert_eq!(
        parse_bitrate_level(Some("max")),
        RealtimeVideoBitrateLevel::Max
    );
    assert_eq!(
        parse_bitrate_level(Some("turbo")),
        RealtimeVideoBitrateLevel::Auto
    );
    assert_eq!(parse_bitrate_level(None), RealtimeVideoBitrateLevel::Auto);
}

#[test]
fn probe_json_is_read_without_enabling_more_than_it_proves() {
    let probe = NativeProbe::from_json(
        r#"{
          "abi_version": 7, "available": false, "backend": "libwebrtc",
          "native_session_scaffold": true,
          "native_session_scaffold_codec": "h264",
          "native_session_scaffold_codecs": ["h264"],
          "hardware_codecs": ["h264"],
          "software_codecs": [],
          "reason": "session backend is not implemented yet"
        }"#,
    )
    .expect("valid JSON");
    assert!(probe.native_session);
    assert!(probe.supports_session_codec(H264));
    assert!(!probe.supports_session_codec(Av1));
    assert!(probe.hardware_encodes(H264));
    assert!(!probe.hardware_decodes(H264));

    // Enumerated encoders that did not prove themselves are not hardware codecs.
    let enumerated_only = NativeProbe::from_json(
        r#"{"native_session_scaffold": true, "native_session_scaffold_codec": "h264",
            "hardware_codecs": [], "software_codecs": ["h264"]}"#,
    )
    .expect("valid JSON");
    assert!(!enumerated_only.hardware_encodes(H264));
    assert_eq!(
        enumerated_only.session_codecs,
        vec!["h264".to_string()],
        "the single field stands in for the list"
    );
}

#[test]
fn probe_json_reads_cards_and_verified_encoder_vendors() {
    let probe = NativeProbe::from_json(
        r#"{"native_session_scaffold": true, "native_session_scaffold_codecs": ["av1", "h265"],
            "native_session_scaffold_codec": "h264",
            "video_devices": [
              {"description": "Card A", "vendor_id": 4318, "integrated": false, "can_encode_h264": true, "can_decode_h264": true},
              {"description": "  ", "vendor_id": 1},
              {"description": "Card B", "vendor_id": 99999999999, "integrated": true},
              "not an object"
            ],
            "hardware_encoder_vendors": {"H265": [4318, 32902], "av1": [-1]}}"#,
    )
    .expect("valid JSON");
    // The single codec field counts too, as in the shell.
    assert!(
        probe.supports_session_codec(H264)
            && probe.supports_session_codec(H265)
            && probe.supports_session_codec(Av1)
    );
    assert_eq!(probe.video_devices.len(), 2);
    assert_eq!(probe.video_devices[0].vendor_id, 0x10DE);
    assert!(probe.video_devices[0].can_encode_h264);
    assert_eq!(
        probe.video_devices[1].vendor_id,
        u32::MAX,
        "an oversized vendor id is capped"
    );
    assert_eq!(probe.hardware_encoder_vendors.get("h265"), Some(&vec![0x10DE, 0x8086]));
    assert!(!probe.hardware_encoder_vendors.contains_key("av1"));
    assert!(NativeProbe::from_json("{").is_err());
}

#[test]
fn passport_with_forced_codec_advertises_only_that_codec() {
    let capabilities = passport(
        &preferences(CodecPreference::H264, 1280, 720, FrameRatePreference::Fps30),
        &test_camera(),
        &hardware_h264(),
        false,
    );
    assert_eq!(capabilities.codecs.len(), 1);
    assert_eq!(
        (
            capabilities.codecs[0].codec,
            capabilities.codecs[0].payload_type
        ),
        (H264, 102)
    );
}

#[test]
fn passport_with_1080p_picked_advertises_exactly_1080p() {
    let capabilities = passport(
        &preferences(
            CodecPreference::Auto,
            1920,
            1080,
            FrameRatePreference::Fps30,
        ),
        &test_camera(),
        &hardware_h264(),
        false,
    );
    let video = video(&capabilities);
    assert_eq!((video.min_width, video.min_height), (1920, 1080));
    assert_eq!(
        (video.preferred_width, video.preferred_height),
        (1920, 1080)
    );
    assert_eq!((video.max_width, video.max_height), (1920, 1080));
    assert!(video.pixel_formats.contains(&Nv12) && video.pixel_formats.contains(&Bgra));
}

#[test]
fn passport_lists_nv12_first_for_the_native_capture_path() {
    let camera =
        normalize_capture_formats(&[format(1280, 720, 30, Bgra), format(1280, 720, 30, Nv12)]);
    let capabilities = passport(
        &preferences(CodecPreference::Auto, 1280, 720, FrameRatePreference::Fps30),
        &camera,
        &hardware_h264(),
        false,
    );
    assert_eq!(video(&capabilities).pixel_formats, vec![Nv12, Bgra]);
}

#[test]
fn passport_with_1080p60_picked_advertises_60_fps() {
    let capabilities = passport(
        &preferences(
            CodecPreference::Auto,
            1920,
            1080,
            FrameRatePreference::Fps60,
        ),
        &test_camera(),
        &hardware_h264(),
        false,
    );
    let video = video(&capabilities);
    assert_eq!(
        (video.preferred_width, video.preferred_height),
        (1920, 1080)
    );
    assert_eq!(
        (video.min_fps, video.preferred_fps, video.max_fps),
        (60, 60, 60)
    );
}

#[test]
fn passport_auto_frame_rate_uses_the_camera_confirmed_profile() {
    let camera = normalize_capture_formats(&[
        format(640, 480, 30, Bgra),
        format(1280, 720, 30, Nv12),
        format(1920, 1080, 60, Nv12),
    ]);
    let capabilities = passport(
        &preferences(CodecPreference::Auto, 1280, 720, FrameRatePreference::Fps30),
        &camera,
        &hardware_h264(),
        false,
    );
    // Auto takes the top camera format within 720p; its fps capped at 30.
    let video = video(&capabilities);
    assert_eq!(
        (
            video.preferred_width,
            video.preferred_height,
            video.preferred_fps
        ),
        (1280, 720, 30)
    );
    assert_eq!(
        (video.min_width, video.min_height, video.min_fps),
        (1280, 720, 30)
    );
    assert_eq!(
        (video.max_width, video.max_height, video.max_fps),
        (1280, 720, 30)
    );
    assert_eq!(video.pixel_formats, vec![Nv12]);
}

#[test]
fn passport_gives_a_slim_camera_its_own_maximum_instead_of_720p() {
    // A camera that cannot do 720p must not get 720p "by default" and turn decode-only.
    let default = default_resolution(&build_resolution_options(424, 240));
    assert_eq!(default, Resolution::new(424, 240));
    let camera =
        normalize_capture_formats(&[format(320, 180, 30, Nv12), format(424, 240, 30, Nv12)]);
    let prefs = CallPreferences {
        resolution: default,
        ..CallPreferences::default()
    };
    let capabilities = passport(&prefs, &camera, &hardware_h264(), false);
    let video = video(&capabilities);
    assert!(video.can_send_video);
    assert_eq!((video.preferred_width, video.preferred_height), (424, 240));
    assert_eq!((video.max_width, video.max_height), (424, 240));
}

#[test]
fn passport_at_60_fps_takes_what_a_slower_camera_gives_and_the_screen_still_goes_at_60() {
    let camera = normalize_capture_formats(&[format(1280, 720, 30, Nv12)]);
    let prefs = preferences(CodecPreference::Auto, 1280, 720, FrameRatePreference::Fps60);
    assert!(can_capture_video(
        prefs.resolution,
        prefs.frame_rate,
        &camera
    ));
    let capabilities = passport(&prefs, &camera, &hardware_h264(), false);
    let video = video(&capabilities);
    assert!(video.can_send_video);
    assert_eq!(
        (video.min_fps, video.preferred_fps, video.max_fps),
        (30, 30, 30)
    );
    assert_eq!(crate::passport::screen_fps_for(prefs.frame_rate), 60);
}

#[test]
fn passport_turns_decode_only_when_the_camera_cannot_serve_the_picked_profile() {
    // 1080p asked of a 720p camera: we cannot SEND it but still decode, so we publish a
    // decode-only profile rather than nothing (nothing took the call's audio down).
    let camera = normalize_capture_formats(&[format(1280, 720, 30, Bgra)]);
    let prefs = preferences(
        CodecPreference::Auto,
        1920,
        1080,
        FrameRatePreference::Fps60,
    );
    let capabilities = passport(&prefs, &camera, &hardware_h264(), false);
    assert!(!video(&capabilities).can_send_video);
    // And the camera button refuses the profile where the user can see why.
    assert!(!can_capture_video(
        prefs.resolution,
        prefs.frame_rate,
        &camera
    ));
}

#[test]
fn passport_without_a_camera_still_announces_us_as_decode_only() {
    let capabilities = passport(&CallPreferences::default(), &[], &hardware_h264(), false);
    assert!(!video(&capabilities).can_send_video);
    assert!(!capabilities.codecs.is_empty());
}

#[test]
fn passport_without_a_camera_can_send_when_the_screen_can_be_shared() {
    // Otherwise two camera-less machines negotiate audio-only and never show each other a screen.
    let capabilities = passport(&CallPreferences::default(), &[], &hardware_h264(), true);
    assert!(video(&capabilities).can_send_video);
    // The camera button still says no — it is about the camera, not the screen.
    assert!(!can_capture_video(
        Resolution::new(1280, 720),
        FrameRatePreference::Fps30,
        &[]
    ));
}

#[test]
fn passport_advertises_only_the_camera_confirmed_pixel_formats_of_the_picked_profile() {
    let camera =
        normalize_capture_formats(&[format(1280, 720, 30, Nv12), format(640, 480, 30, Bgra)]);
    let capabilities = passport(
        &preferences(CodecPreference::Auto, 1280, 720, FrameRatePreference::Fps30),
        &camera,
        &hardware_h264(),
        false,
    );
    let video = video(&capabilities);
    assert_eq!(video.pixel_formats, vec![Nv12]);
    assert_eq!(
        (video.min_width, video.min_height, video.min_fps),
        (1280, 720, 30)
    );
}

#[test]
fn passport_without_a_usable_codec_announces_no_video_at_all() {
    // Nothing to offer the video negotiation: say exactly that, rather than declining to speak.
    let camera = normalize_capture_formats(&[format(1280, 720, 30, Nv12)]);
    let capabilities = passport(
        &preferences(CodecPreference::H264, 1280, 720, FrameRatePreference::Fps30),
        &camera,
        &[],
        false,
    );
    assert!(capabilities.codecs.is_empty());
    assert!(capabilities.video.is_none());
}

#[test]
fn passport_never_advertises_software_h264() {
    let software = vec![h264_line(
        Some(false),
        Some(false),
        "native/libwebrtc h264 software",
    )];
    let capabilities = passport(
        &preferences(CodecPreference::H264, 1280, 720, FrameRatePreference::Fps30),
        &test_camera(),
        &software,
        false,
    );
    assert!(capabilities.codecs.is_empty());
    assert!(capabilities.video.is_none());
}

#[test]
fn passport_cuts_the_codec_implementation_to_the_protocol_limit() {
    let long = format!(
        "native/libwebrtc h264; loaded=C:\\very\\long\\path\\omni_webrtc_media.dll; {}",
        "x".repeat(256)
    );
    let capabilities = passport(
        &CallPreferences::default(),
        &test_camera(),
        &[h264_line(Some(true), Some(true), &long)],
        false,
    );
    let implementation = capabilities.codecs[0]
        .implementation
        .as_deref()
        .expect("kept");
    assert!((1..=128).contains(&implementation.len()));
    // A multi-byte character at the edge is not split.
    let wide = "é".repeat(100);
    let capabilities = passport(
        &CallPreferences::default(),
        &test_camera(),
        &[h264_line(Some(true), Some(true), &wide)],
        false,
    );
    assert_eq!(
        capabilities.codecs[0].implementation.as_deref(),
        Some("é".repeat(64).as_str())
    );
    let blank = passport(
        &CallPreferences::default(),
        &test_camera(),
        &[h264_line(Some(true), Some(true), "  ")],
        false,
    );
    assert_eq!(blank.codecs[0].implementation, None);
}

#[test]
fn resolution_options_come_from_the_source_and_default_to_720p() {
    let options = build_resolution_options(1920, 1080);
    assert_eq!(options[0], Resolution::new(1920, 1080));
    assert!(options.iter().all(|option| option.height <= 1080));
    assert!(options.contains(&Resolution::new(1280, 720)));
    assert_eq!(default_resolution(&options), Resolution::new(1280, 720));
}

#[test]
fn resolution_default_falls_back_to_the_source_maximum_below_720p() {
    let options = build_resolution_options(640, 480);
    assert_eq!(options[0], Resolution::new(640, 480));
    assert!(options.iter().all(|option| option.height <= 480));
    assert_eq!(default_resolution(&options), Resolution::new(640, 480));
}

#[test]
fn resolution_options_keep_both_sides_even() {
    // 1366x768: 1366*540/768 = 960.6 — an odd side fails the H.264 session's creation.
    assert!(build_resolution_options(1366, 768)
        .iter()
        .all(|option| option.width % 2 == 0 && option.height % 2 == 0));
}

#[test]
fn resolution_without_a_source_offers_no_choice_but_a_non_zero_default() {
    let options = build_resolution_options(0, 0);
    assert!(options.is_empty());
    let fallback = default_resolution(&options);
    assert!(fallback.width > 0 && fallback.height > 0);
}

#[test]
fn capture_formats_are_cleaned_merged_and_ordered_smallest_first() {
    let normalized = normalize_capture_formats(&[
        format(1920, 1080, 60, Nv12),
        format(0, 720, 30, Nv12),
        format(1280, 720, 0, Nv12),
        format(1280, 720, 30, Nv12),
        format(1280, 720, 30, Bgra),
        format(1280, 720, 30, Nv12),
    ]);
    assert_eq!(
        normalized,
        vec![
            format(1280, 720, 30, Bgra),
            format(1280, 720, 30, Nv12),
            format(1920, 1080, 60, Nv12)
        ]
    );
}

// ---- Machine scenarios: the whole local passport from platform facts. ----

const INTEGRATED_ENCODER: &str = r#"{"description": "Integrated GPU", "vendor_id": 32902, "integrated": true, "can_encode_h264": true, "can_decode_h264": true}"#;

fn probe(json_fields: &str) -> NativeProbe {
    NativeProbe::from_json(&format!(r#"{{"native_session_scaffold": true, "native_session_scaffold_codecs": ["av1", "h265", "h264"], {json_fields}}}"#))
        .expect("valid probe JSON")
}

/// A machine whose only video ability is hardware H.264 encode on one integrated card.
fn h264_encode_only_probe() -> NativeProbe {
    probe(&format!(
        r#""hardware_codecs": ["h264"], "software_codecs": [], "video_devices": [{INTEGRATED_ENCODER}]"#
    ))
}

fn local(
    preferences: &CallPreferences,
    facts: &PlatformFacts,
    intent: &CallIntent,
) -> RealtimeMediaCapabilitiesV1 {
    build_local_capabilities(
        DIALOG,
        preferences,
        facts,
        intent,
        &CodecHealth::default(),
        1_700_000_000_000,
    )
}

fn side(hardware: bool) -> RealtimeVideoCodecSideV1 {
    RealtimeVideoCodecSideV1 {
        hardware,
        max_width: 0,
        max_height: 0,
        max_fps: 0,
    }
}

#[test]
fn local_passport_of_a_camera_less_machine_is_decode_only_with_its_codec_lines() {
    let facts = PlatformFacts {
        probe: probe(&format!(
            r#""hardware_codecs": ["h264"], "hardware_decode_codecs": ["h264"], "video_devices": [{INTEGRATED_ENCODER}]"#
        )),
        ..PlatformFacts::default()
    };
    let capabilities = local(&CallPreferences::default(), &facts, &CallIntent::default());
    // Read from the shell: one H.264 line (hardware both ways), the decode-only profile, mains,
    // medium load, camera content, no ceiling, Auto bitrate, 1000-byte datagrams, feedback on.
    assert_eq!(
        capabilities,
        RealtimeMediaCapabilitiesV1 {
            dialog_key: DIALOG.to_string(),
            capabilities_id: String::new(),
            codecs: vec![RealtimeVideoCodecCapabilityV1 {
                codec: H264,
                payload_type: 102,
                encode: Some(side(true)),
                decode: Some(side(true)),
                implementation: Some("native/libwebrtc h264 enc=hw dec=hw".to_string()),
            }],
            power: RealtimePowerSource::Mains,
            cpu_load: RealtimeCpuLoad::Medium,
            codec_ceiling: None,
            bitrate_level: RealtimeVideoBitrateLevel::Auto,
            content: VideoContent::Camera,
            video: Some(RealtimeVideoProfileCapabilityV1 {
                min_width: 1,
                min_height: 1,
                min_fps: 1,
                preferred_width: 1280,
                preferred_height: 720,
                preferred_fps: 30,
                max_width: 1280,
                max_height: 720,
                max_fps: 60,
                pixel_formats: vec![Nv12, Bgra],
                can_send_video: false,
            }),
            max_datagram_bytes: 1000,
            supports_rtcp_feedback: true,
            sent_at_unix_ms: 1_700_000_000_000,
        }
    );
}

#[test]
fn local_passport_of_a_hardware_h264_encode_only_machine_offers_just_that_line() {
    let facts = PlatformFacts {
        camera_formats: normalize_capture_formats(&[format(1280, 720, 30, Nv12)]),
        probe: h264_encode_only_probe(),
        ..PlatformFacts::default()
    };
    let capabilities = local(&CallPreferences::default(), &facts, &CallIntent::default());
    // AV1 and HEVC: the session could run them, but nothing here encodes or decodes them.
    assert_eq!(
        capabilities.codecs,
        vec![RealtimeVideoCodecCapabilityV1 {
            codec: H264,
            payload_type: 102,
            encode: Some(side(true)),
            decode: None,
            implementation: Some("native/libwebrtc h264 enc=hw dec=none".to_string()),
        }]
    );
    let video = video(&capabilities);
    assert!(video.can_send_video);
    assert_eq!(
        (
            video.min_width,
            video.max_width,
            video.min_height,
            video.max_height
        ),
        (1280, 1280, 720, 720)
    );
    assert_eq!(
        (video.min_fps, video.preferred_fps, video.max_fps),
        (30, 30, 30)
    );
    assert_eq!(video.pixel_formats, vec![Nv12]);
}

#[test]
fn local_passport_drops_hardware_lines_when_the_probe_lists_no_capable_card() {
    // The shell's rule: with no card that encodes (decodes) H.264, that direction resolves to
    // software, which strips every hardware-only line. A module that reports no `video_devices`
    // therefore announces no H.264 at all, though it proved it in hardware.
    let facts = PlatformFacts {
        probe: probe(r#""hardware_codecs": ["h264"], "hardware_decode_codecs": ["h264"]"#),
        ..PlatformFacts::default()
    };
    assert!(local_codecs(
        &facts.probe,
        &CallPreferences::default(),
        &CodecHealth::default()
    )
    .is_empty());
}

#[test]
fn local_passport_on_battery_under_load_says_so() {
    let facts = PlatformFacts {
        probe: h264_encode_only_probe(),
        on_battery: true,
        cpu_load: classify_cpu_load(Some(0.9)),
        ..PlatformFacts::default()
    };
    let capabilities = local(&CallPreferences::default(), &facts, &CallIntent::default());
    assert_eq!(capabilities.power, RealtimePowerSource::Battery);
    assert_eq!(capabilities.cpu_load, RealtimeCpuLoad::High);
    assert_eq!(
        passport_summary(&capabilities),
        "content:camera cpu:high power:battery"
    );
}

#[test]
fn local_passport_with_screen_share_available_and_running_sends_the_screen() {
    let facts = PlatformFacts {
        probe: h264_encode_only_probe(),
        can_share_screen: true,
        ..PlatformFacts::default()
    };
    let prefs = CallPreferences {
        frame_rate: FrameRatePreference::Fps60,
        codec: CodecPreference::H264,
        bitrate: RealtimeVideoBitrateLevel::Economy,
        ..CallPreferences::default()
    };
    // Available but not running: a camera-less machine that can still send.
    let idle = local(&prefs, &facts, &CallIntent::default());
    assert!(video(&idle).can_send_video);
    assert_eq!(idle.content, VideoContent::Camera);

    let sharing = CallIntent {
        screen_share: true,
        screen_share_resolution: Some(Resolution::new(2560, 1440)),
        ..CallIntent::default()
    };
    let capabilities = local(&prefs, &facts, &sharing);
    assert_eq!(capabilities.content, VideoContent::Screen);
    assert_eq!(
        capabilities.video,
        Some(RealtimeVideoProfileCapabilityV1 {
            min_width: 2560,
            min_height: 1440,
            min_fps: 1,
            preferred_width: 2560,
            preferred_height: 1440,
            preferred_fps: 60,
            max_width: 2560,
            max_height: 1440,
            max_fps: 60,
            pixel_formats: vec![Nv12, Bgra],
            can_send_video: true,
        })
    );
    assert_eq!(
        passport_summary(&capabilities),
        "content:screen cpu:medium power:mains ceiling:h264 bitrate:economy"
    );
}

#[test]
fn local_passport_follows_the_resolution_the_user_picked() {
    let facts = PlatformFacts {
        camera_formats: normalize_capture_formats(&[
            format(1280, 720, 30, Nv12),
            format(1920, 1080, 30, Bgra),
            format(1920, 1080, 30, Nv12),
        ]),
        probe: h264_encode_only_probe(),
        ..PlatformFacts::default()
    };
    let prefs = preferences(
        CodecPreference::Auto,
        1920,
        1080,
        FrameRatePreference::Fps30,
    );
    let video = video(&local(&prefs, &facts, &CallIntent::default())).clone();
    assert_eq!(
        video,
        RealtimeVideoProfileCapabilityV1 {
            min_width: 1920,
            min_height: 1080,
            min_fps: 30,
            preferred_width: 1920,
            preferred_height: 1080,
            preferred_fps: 30,
            max_width: 1920,
            max_height: 1080,
            max_fps: 30,
            pixel_formats: vec![Nv12, Bgra],
            can_send_video: true,
        }
    );
}

#[test]
fn local_passport_offers_no_camera_in_a_remote_control_session() {
    let facts = PlatformFacts {
        camera_formats: normalize_capture_formats(&[format(1280, 720, 30, Nv12)]),
        probe: h264_encode_only_probe(),
        ..PlatformFacts::default()
    };
    let intent = CallIntent {
        camera_not_needed: true,
        ..CallIntent::default()
    };
    assert!(!video(&local(&CallPreferences::default(), &facts, &intent)).can_send_video);
}

#[test]
fn local_passport_leaves_out_what_broke_in_this_call() {
    let probe = probe(&format!(
        r#""hardware_codecs": ["h264", "h265"], "hardware_decode_codecs": ["h264", "h265"], "video_devices": [{INTEGRATED_ENCODER}]"#
    ));
    let mut health = CodecHealth::default();
    assert!(health.strike_decoder(H265));
    let codecs = local_codecs(&probe, &CallPreferences::default(), &health);
    let hevc = codecs
        .iter()
        .find(|line| line.codec == H265)
        .expect("HEVC still encodes");
    assert_eq!(
        (hevc.encode_hardware, hevc.decode_hardware),
        (Some(true), None)
    );
}

#[test]
fn local_passport_narrows_to_an_explicitly_chosen_cards_codecs() {
    let probe = probe(
        r#""hardware_codecs": ["h264", "h265", "av1"], "hardware_decode_codecs": ["h264", "h265"],
           "hardware_encoder_vendors": {"h264": [4318, 32902], "h265": [4318], "av1": [4318, 32902]},
           "video_devices": [
             {"description": "Discrete GPU", "vendor_id": 4318, "integrated": false, "can_encode_h264": true, "can_decode_h264": true},
             {"description": "Integrated GPU", "vendor_id": 32902, "integrated": true, "can_encode_h264": true, "can_decode_h264": true}]"#,
    );
    let auto = local_codecs(&probe, &CallPreferences::default(), &CodecHealth::default());
    assert!(auto
        .iter()
        .any(|line| line.codec == H265 && line.encode_hardware == Some(true)));

    let chosen = CallPreferences {
        encode_device_key: Some("Integrated GPU".to_string()),
        ..CallPreferences::default()
    };
    let narrowed = local_codecs(&probe, &chosen, &CodecHealth::default());
    let hevc = narrowed
        .iter()
        .find(|line| line.codec == H265)
        .expect("HEVC still decodes");
    assert_eq!(
        hevc.encode_hardware, None,
        "HEVC was proven on the other card"
    );
    assert!(
        narrowed
            .iter()
            .any(|line| line.codec == Av1 && line.encode_hardware == Some(true)),
        "AV1 was proven on this card too"
    );
}

#[test]
fn local_passport_without_a_native_session_has_no_codecs_and_no_video() {
    let facts = PlatformFacts {
        camera_formats: normalize_capture_formats(&[format(1280, 720, 30, Nv12)]),
        probe: NativeProbe::default(),
        ..PlatformFacts::default()
    };
    let capabilities = local(&CallPreferences::default(), &facts, &CallIntent::default());
    assert!(capabilities.codecs.is_empty());
    assert!(capabilities.video.is_none());
}

#[test]
fn passport_serializes_in_the_snake_case_shape_the_core_reads() {
    let capabilities = passport(
        &CallPreferences::default(),
        &test_camera(),
        &hardware_h264(),
        false,
    );
    let json = serde_json::to_string(&capabilities).expect("serializes");
    for key in [
        "\"dialog_key\"",
        "\"min_width\"",
        "\"max_datagram_bytes\":1000",
        "\"pixel_formats\":[",
        "\"supports_rtcp_feedback\":true",
    ] {
        assert!(json.contains(key), "{key} in {json}");
    }
    let back: RealtimeMediaCapabilitiesV1 = serde_json::from_str(&json).expect("reads back");
    assert_eq!(back, capabilities);
}
