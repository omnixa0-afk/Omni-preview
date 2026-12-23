use crate::native::{self, LoadError, NativeMedia};
use std::path::{Path, PathBuf};

#[test]
fn a_missing_module_is_reported_with_the_places_looked_in() {
    let missing = Path::new("definitely-not-here").join(native::library_file_name());
    match NativeMedia::load_from(&missing) {
        Err(LoadError::Unloadable(path, _)) => assert_eq!(path, missing),
        Err(other) => panic!("unexpected error: {other}"),
        Ok(_) => panic!("a missing file must not load"),
    }
}

/// The module a dev build of the Windows app carries, if this checkout has one built.
fn built_module() -> Option<PathBuf> {
    std::env::var_os("OMNI_WEBRTC_MEDIA_DLL")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

#[test]
#[ignore = "needs the native module: set OMNI_WEBRTC_MEDIA_DLL to a built omni_webrtc_media library"]
fn the_built_module_loads_with_every_export_the_call_uses() {
    let path = built_module().expect("OMNI_WEBRTC_MEDIA_DLL must name the built module");
    let media = NativeMedia::load_from(&path).expect("the module loads");
    // SAFETY: a call into the loaded module of the matching ABI.
    assert_eq!(unsafe { (media.abi_version)() }, native::ABI_VERSION);
    let objects = media.read_text(|buffer, len, required| {
        // SAFETY: the buffer is ours for `len` bytes.
        unsafe { (media.process_objects_json)(buffer, len, required) }
    });
    assert!(objects.is_some_and(|json| json.starts_with('{')));
}

// A table left behind by the header refuses the module, and every call with it.
#[test]
fn the_table_is_written_against_the_headers_abi() {
    let header = include_str!("../../../../native/omni-webrtc-media/include/omni_webrtc_media.h");
    let version = header
        .lines()
        .find_map(|line| line.strip_prefix("#define OMNI_WEBRTC_MEDIA_ABI_VERSION "))
        .and_then(|value| value.trim().trim_end_matches('u').parse::<u32>().ok());
    assert_eq!(version, Some(native::ABI_VERSION));
}

#[test]
fn the_tables_match_the_header_layout() {
    // Sizes of the C structs on every target the module is built for (no padding surprises).
    assert_eq!(std::mem::size_of::<native::AbrTarget>(), 24);
    assert_eq!(
        std::mem::size_of::<native::RouterRequests>(),
        4 + 4 + 16 * 8 + 16
    );
    // Two u32, three u64, ten u32: 72 bytes, a multiple of the u64 alignment.
    assert_eq!(
        std::mem::size_of::<native::AudioJitterStats>(),
        8 + 24 + 4 * 10
    );
}

// The module sees exactly what the Windows shell sent it (NativeWebRtcMediaEngine.TryCreate*).
#[test]
fn configs_are_the_ones_the_shell_sent() {
    use crate::config::{
        capture_config, computer_sound_config, computer_sound_playback_config, playback_config,
        SessionConfig, SessionRole, VideoCodec,
    };
    let sender = SessionConfig {
        role: SessionRole::Sender,
        codec: VideoCodec::H264,
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_bps: 1_500_000,
        negotiated_width: 1920,
        negotiated_height: 1080,
        negotiated_fps: 30,
        negotiated_bitrate_bps: 4_000_000,
        encode_vendor_id: 0x10de,
        decode_vendor_id: 0,
        decode_software: false,
        screen_content: false,
        max_datagram_bytes: 1180,
    };
    assert_eq!(
        sender.to_json(),
        r#"{"lifetime_receiver":0,"codec":"h264","width":1280,"height":720,"fps":30,"bitrate_bps":1500000,"negotiated_width":1920,"negotiated_height":1080,"negotiated_fps":30,"negotiated_bitrate_bps":4000000,"encode_vendor_id":4318,"decode_vendor_id":0,"decode_software":0,"content_screen":0,"max_datagram_bytes":1180}"#
    );
    let receiver = SessionConfig {
        role: SessionRole::Receiver,
        max_datagram_bytes: 0,
        screen_content: true,
        ..sender
    };
    assert!(receiver.to_json().starts_with(r#"{"lifetime_receiver":1,"#));
    assert!(
        receiver.to_json().ends_with(r#""content_screen":1}"#),
        "no budget key before negotiation"
    );
    assert_eq!(
        capture_config(32_000, None),
        r#"{"target_bitrate_bps":32000}"#
    );
    assert_eq!(
        capture_config(32_000, Some(r#"{0.0.1}\"mic""#)),
        r#"{"target_bitrate_bps":32000,"device_id":"{0.0.1}\\\"mic\""}"#
    );
    assert_eq!(playback_config(true, Some("")), r#"{"render":1}"#);
    assert_eq!(
        computer_sound_config(96_000),
        r#"{"target_bitrate_bps":96000,"computer_sound":1}"#
    );
    assert_eq!(
        computer_sound_playback_config(Some("spk")),
        r#"{"render":1,"stereo":1,"device_id":"spk"}"#
    );
    assert_eq!(playback_config(false, Some("speaker")), r#"{"render":0}"#);
}
