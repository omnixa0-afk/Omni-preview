//! Ported from the Windows shell's CallVideoDeviceSelectionTests. Option labels are the shell's
//! (localized) business now; the tests check keys and the codecs a card is listed with.

use crate::device_selection::{
    device_options, hardware_encode_codecs, resolve, DeviceOption, MediaDirection, VideoDevice,
    AUTO_KEY, SOFTWARE_KEY,
};
use crate::passport::{restrict_to_devices, CodecSupport};
use omni_types::{default_video_payload_type, RealtimeVideoCodec};
use std::collections::HashMap;

const NVIDIA: u32 = 0x10DE;
const INTEL: u32 = 0x8086;

fn card(
    description: &str,
    vendor_id: u32,
    integrated: bool,
    encode: bool,
    decode: bool,
) -> VideoDevice {
    VideoDevice {
        description: description.to_string(),
        vendor_id,
        integrated,
        can_encode_h264: encode,
        can_decode_h264: decode,
    }
}

/// A two-card laptop: the discrete card encodes and decodes; the integrated one only decodes
/// (its encoder configures but fails to encode).
fn discrete() -> VideoDevice {
    card("Discrete GPU", NVIDIA, false, true, true)
}

fn integrated_decode_only() -> VideoDevice {
    card("Integrated GPU", INTEL, true, false, true)
}

/// The same laptop where the integrated card does encode H.264.
fn integrated_encoding() -> VideoDevice {
    VideoDevice {
        can_encode_h264: true,
        ..integrated_decode_only()
    }
}

fn two_cards() -> Vec<VideoDevice> {
    vec![discrete(), integrated_decode_only()]
}

fn keys(options: &[DeviceOption]) -> Vec<&str> {
    options.iter().map(DeviceOption::key).collect()
}

#[test]
fn decode_auto_prefers_the_integrated_capable_card() {
    let resolved = resolve(MediaDirection::Decode, Some(AUTO_KEY), &two_cards(), false);
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, INTEL, "energy-first");
}

#[test]
fn encode_auto_falls_to_the_only_capable_card_even_when_discrete() {
    let resolved = resolve(MediaDirection::Encode, Some(AUTO_KEY), &two_cards(), false);
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, NVIDIA);
}

#[test]
fn encode_auto_prefers_the_integrated_encoder_for_a_camera() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some(AUTO_KEY),
        &[discrete(), integrated_encoding()],
        false,
    );
    assert_eq!(resolved.vendor_id, INTEL);
}

#[test]
fn encode_auto_prefers_the_discrete_encoder_for_a_shared_screen() {
    // The integrated encoder could not keep up with a 1080p scroll.
    let resolved = resolve(
        MediaDirection::Encode,
        Some(AUTO_KEY),
        &[integrated_encoding(), discrete()],
        true,
    );
    assert_eq!(resolved.vendor_id, NVIDIA);
}

#[test]
fn encode_auto_takes_the_integrated_card_for_a_shared_screen_when_it_is_the_only_encoder() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some(AUTO_KEY),
        &[integrated_encoding()],
        true,
    );
    assert_eq!(resolved.vendor_id, INTEL);
}

#[test]
fn encode_explicit_integrated_card_is_honoured_for_a_shared_screen() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some("Integrated GPU"),
        &[discrete(), integrated_encoding()],
        true,
    );
    assert_eq!(resolved.vendor_id, INTEL);
}

#[test]
fn decode_software_key_forces_software() {
    let resolved = resolve(
        MediaDirection::Decode,
        Some(SOFTWARE_KEY),
        &two_cards(),
        false,
    );
    assert!(resolved.use_software);
    assert_eq!(resolved.vendor_id, 0);
}

#[test]
fn encode_software_key_falls_back_to_auto_because_software_encode_is_not_offered() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some(SOFTWARE_KEY),
        &two_cards(),
        false,
    );
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, NVIDIA);
}

#[test]
fn explicit_capable_card_is_honoured() {
    let resolved = resolve(
        MediaDirection::Decode,
        Some("Discrete GPU"),
        &two_cards(),
        false,
    );
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, NVIDIA);
    assert!(resolved.explicit);
}

#[test]
fn explicit_key_matches_whatever_the_case_and_surrounding_space() {
    let resolved = resolve(
        MediaDirection::Decode,
        Some("  discrete gpu "),
        &two_cards(),
        false,
    );
    assert_eq!(resolved.vendor_id, NVIDIA);
    assert!(resolved.explicit);
}

#[test]
fn explicit_incapable_card_falls_back_to_auto() {
    // The stored encode choice is the integrated card, which cannot encode.
    let resolved = resolve(
        MediaDirection::Encode,
        Some("Integrated GPU"),
        &two_cards(),
        false,
    );
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, NVIDIA);
    assert!(!resolved.explicit);
}

#[test]
fn explicit_missing_card_falls_back_to_auto() {
    let resolved = resolve(
        MediaDirection::Decode,
        Some("Some unplugged eGPU"),
        &two_cards(),
        false,
    );
    assert!(!resolved.use_software);
    assert_eq!(resolved.vendor_id, INTEL);
}

#[test]
fn decode_without_capable_hardware_resolves_to_software() {
    let render_only = card("Render-only display adapter", 0x1234, true, false, false);
    let resolved = resolve(
        MediaDirection::Decode,
        Some(AUTO_KEY),
        &[render_only],
        false,
    );
    assert!(resolved.use_software);
    assert_eq!(resolved.device, None);
}

#[test]
fn missing_or_blank_key_means_auto() {
    assert_eq!(
        resolve(MediaDirection::Decode, None, &two_cards(), false),
        resolve(MediaDirection::Decode, Some("   "), &two_cards(), false)
    );
}

#[test]
fn encode_options_omit_a_non_encoding_card_and_offer_no_software() {
    let options = device_options(MediaDirection::Encode, &two_cards(), None);
    assert_eq!(keys(&options), vec![AUTO_KEY, "Discrete GPU"]);
}

#[test]
fn decode_options_offer_software_and_both_capable_cards() {
    let options = device_options(MediaDirection::Decode, &two_cards(), None);
    assert_eq!(
        keys(&options),
        vec![AUTO_KEY, SOFTWARE_KEY, "Discrete GPU", "Integrated GPU"]
    );
}

#[test]
fn encode_options_without_cards_are_auto_only() {
    assert_eq!(
        keys(&device_options(MediaDirection::Encode, &[], None)),
        vec![AUTO_KEY]
    );
}

#[test]
fn decode_options_without_cards_are_auto_and_software_only() {
    assert_eq!(
        keys(&device_options(MediaDirection::Decode, &[], None)),
        vec![AUTO_KEY, SOFTWARE_KEY]
    );
}

/// Both cards encode H.264, but HEVC and AV1 were proven on the discrete card only.
fn verified_on_discrete() -> HashMap<String, Vec<u32>> {
    HashMap::from([
        ("h264".to_string(), vec![NVIDIA, INTEL]),
        ("h265".to_string(), vec![NVIDIA]),
        ("av1".to_string(), vec![NVIDIA]),
    ])
}

fn both_encoding() -> Vec<VideoDevice> {
    vec![discrete(), card("Integrated UHD", INTEL, true, true, true)]
}

#[test]
fn explicit_integrated_card_is_marked_explicit_and_encodes_only_h264() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some("Integrated UHD"),
        &both_encoding(),
        false,
    );
    assert!(resolved.explicit);
    assert_eq!(resolved.vendor_id, INTEL);
    let verified = verified_on_discrete();
    assert_eq!(
        hardware_encode_codecs(resolved.vendor_id, true, Some(&verified)),
        vec![RealtimeVideoCodec::H264]
    );
    assert_eq!(
        hardware_encode_codecs(NVIDIA, true, Some(&verified)),
        vec![
            RealtimeVideoCodec::H264,
            RealtimeVideoCodec::H265,
            RealtimeVideoCodec::Av1
        ]
    );
}

/// The owner's laptop, 2026-12-27: the Intel card encodes HEVC, and the list offered it H.264 only.
#[test]
fn a_card_that_proved_hevc_itself_encodes_it_beside_the_other_card() {
    let mut verified = verified_on_discrete();
    verified.insert("h265".to_string(), vec![NVIDIA, INTEL]);
    assert_eq!(
        hardware_encode_codecs(INTEL, true, Some(&verified)),
        vec![RealtimeVideoCodec::H264, RealtimeVideoCodec::H265]
    );
}

#[test]
fn auto_is_not_explicit_so_nothing_narrows_the_passport() {
    let resolved = resolve(
        MediaDirection::Encode,
        Some(AUTO_KEY),
        &both_encoding(),
        false,
    );
    assert!(!resolved.explicit);
    assert_eq!(resolved.vendor_id, INTEL, "energy-first for H.264");
}

#[test]
fn encode_options_name_the_codecs_each_card_encodes() {
    let verified = verified_on_discrete();
    let options = device_options(MediaDirection::Encode, &both_encoding(), Some(&verified));
    assert_eq!(
        options[1],
        DeviceOption::Card {
            description: "Discrete GPU".to_string(),
            integrated: false,
            encode_codecs: vec![
                RealtimeVideoCodec::H264,
                RealtimeVideoCodec::H265,
                RealtimeVideoCodec::Av1
            ],
        }
    );
    assert_eq!(
        options[2],
        DeviceOption::Card {
            description: "Integrated UHD".to_string(),
            integrated: true,
            encode_codecs: vec![RealtimeVideoCodec::H264],
        }
    );
}

#[test]
fn explicit_card_passport_drops_another_cards_codecs() {
    let all: Vec<CodecSupport> = [
        RealtimeVideoCodec::Av1,
        RealtimeVideoCodec::H265,
        RealtimeVideoCodec::H264,
    ]
    .into_iter()
    .map(|codec| CodecSupport {
        codec,
        payload_type: default_video_payload_type(codec),
        encode_hardware: Some(true),
        decode_hardware: Some(true),
        implementation: String::new(),
    })
    .collect();
    let on_integrated = restrict_to_devices(all, false, false, Some(&[RealtimeVideoCodec::H264]));
    let get = |codec| {
        on_integrated
            .iter()
            .find(|line| line.codec == codec)
            .expect("line kept")
    };

    // H.264 stays hardware on the chosen card; HEVC is not encoded at all (receive only); AV1
    // falls to software, which the core takes only when no hardware path exists.
    assert_eq!(get(RealtimeVideoCodec::H264).encode_hardware, Some(true));
    assert_eq!(get(RealtimeVideoCodec::H265).encode_hardware, None);
    assert_eq!(get(RealtimeVideoCodec::H265).decode_hardware, Some(true));
    assert_eq!(get(RealtimeVideoCodec::Av1).encode_hardware, Some(false));
}
