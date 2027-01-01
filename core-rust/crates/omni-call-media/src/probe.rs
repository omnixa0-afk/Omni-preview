//! The native module's hardware proof (`omni_webrtc_media_probe_json`), the part of it the
//! passport reads. Ported from the Windows shell's `NativeWebRtcMediaProbe.ParseProbeJson` and
//! `CallVideoCodecFactory.GetSupportedCodecs`.

use crate::device_selection::VideoDevice;
use crate::passport::{codec_name, CodecSupport};
use omni_types::{default_video_payload_type, RealtimeVideoCodec};
use serde_json::Value;
use std::collections::HashMap;

/// What the passport needs from the native proof. Encode in hardware is what the proof calls
/// "hw" (it really opened the encoder and ran frames); hardware decode is its own list; software
/// encode and decode are libwebrtc's built-in set ("sw": libaom/dav1d for AV1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeProbe {
    /// `native_session_scaffold`: the module can run a video session at all.
    pub native_session: bool,
    /// `native_session_scaffold_codec` ("none" when absent).
    pub session_codec: String,
    /// `native_session_scaffold_codecs` (else the single `session_codec` unless it is "none").
    pub session_codecs: Vec<String>,
    /// `hardware_codecs`: encoded in hardware.
    pub hardware_encode: Vec<String>,
    /// `hardware_decode_codecs`.
    pub hardware_decode: Vec<String>,
    /// `software_codecs`: encoded and decoded in software.
    pub software: Vec<String>,
    /// `video_devices`: the cards and what each does for H.264.
    pub video_devices: Vec<VideoDevice>,
    /// `hardware_encoder_vendors`: codec name (lowercase) -> PCI vendors of the cards whose
    /// encoder passed that codec's test, the one a call takes unasked first. Absent from an older module: an explicitly chosen card is then trusted
    /// with H.264 only.
    pub hardware_encoder_vendors: HashMap<String, Vec<u32>>,
}

impl NativeProbe {
    /// Reads the probe JSON. Missing or mistyped fields read as "no"/empty, as in the shell.
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        let root: Value = serde_json::from_str(json)?;
        let single = root
            .get("native_session_scaffold_codec")
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string();
        let mut session_codecs = string_array(&root, "native_session_scaffold_codecs");
        if session_codecs.is_empty()
            && !single.trim().is_empty()
            && !single.eq_ignore_ascii_case("none")
        {
            session_codecs.push(single.clone());
        }
        Ok(Self {
            native_session: root.get("native_session_scaffold").and_then(Value::as_bool)
                == Some(true),
            session_codec: single,
            session_codecs,
            hardware_encode: string_array(&root, "hardware_codecs"),
            hardware_decode: string_array(&root, "hardware_decode_codecs"),
            software: string_array(&root, "software_codecs"),
            video_devices: video_devices(&root),
            hardware_encoder_vendors: encoder_vendors(&root),
        })
    }

    pub fn supports_session_codec(&self, codec: RealtimeVideoCodec) -> bool {
        // Either list counts, as in the shell (the single field is an older module's).
        self.native_session
            && (contains(&self.session_codecs, codec_name(codec))
                || self.session_codec.eq_ignore_ascii_case(codec_name(codec)))
    }

    pub fn hardware_encodes(&self, codec: RealtimeVideoCodec) -> bool {
        contains(&self.hardware_encode, codec_name(codec))
    }

    pub fn software_encodes(&self, codec: RealtimeVideoCodec) -> bool {
        contains(&self.software, codec_name(codec))
    }

    pub fn hardware_decodes(&self, codec: RealtimeVideoCodec) -> bool {
        contains(&self.hardware_decode, codec_name(codec))
    }

    pub fn software_decodes(&self, codec: RealtimeVideoCodec) -> bool {
        contains(&self.software, codec_name(codec))
    }

    /// The passport's codec lines from the proof: per codec whether the session can run it at
    /// all, then encode/decode in hardware or software. H.264 and HEVC are hardware-only (no
    /// software H.264 in the build); a machine without them sends and watches AV1 in software.
    pub fn supported_codecs(&self) -> Vec<CodecSupport> {
        if !self.native_session {
            return Vec::new();
        }
        let mut codecs = Vec::new();
        for codec in [
            RealtimeVideoCodec::Av1,
            RealtimeVideoCodec::H265,
            RealtimeVideoCodec::H264,
        ] {
            if !self.supports_session_codec(codec) {
                continue;
            }
            let encode = side(self.hardware_encodes(codec), self.software_encodes(codec));
            let decode = side(self.hardware_decodes(codec), self.software_decodes(codec));
            if encode.is_none() && decode.is_none() {
                continue;
            }
            codecs.push(CodecSupport {
                codec,
                payload_type: default_video_payload_type(codec),
                encode_hardware: encode,
                decode_hardware: decode,
                implementation: format!(
                    "native/libwebrtc {} enc={} dec={}",
                    codec_name(codec),
                    side_name(encode),
                    side_name(decode)
                ),
            });
        }
        codecs
    }
}

fn side(hardware: bool, software: bool) -> Option<bool> {
    if hardware {
        Some(true)
    } else if software {
        Some(false)
    } else {
        None
    }
}

fn side_name(side: Option<bool>) -> &'static str {
    match side {
        Some(true) => "hw",
        Some(false) => "sw",
        None => "none",
    }
}

fn contains(list: &[String], codec: &str) -> bool {
    list.iter().any(|entry| entry.eq_ignore_ascii_case(codec))
}

fn string_array(root: &Value, name: &str) -> Vec<String> {
    root.get(name)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn encoder_vendors(root: &Value) -> HashMap<String, Vec<u32>> {
    root.get("hardware_encoder_vendors")
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(codec, vendor)| {
                    let vendors: Vec<u32> = vendor
                        .as_array()?
                        .iter()
                        .filter_map(|vendor| u32::try_from(vendor.as_u64()?).ok())
                        .collect();
                    (!vendors.is_empty()).then(|| (codec.to_ascii_lowercase(), vendors))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn video_devices(root: &Value) -> Vec<VideoDevice> {
    let Some(items) = root.get("video_devices").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|item| item.is_object())
        .filter_map(|item| {
            let description = item
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if description.trim().is_empty() {
                return None;
            }
            let flag = |name: &str| item.get(name).and_then(Value::as_bool) == Some(true);
            let vendor = item.get("vendor_id").and_then(Value::as_u64).unwrap_or(0);
            Some(VideoDevice {
                description: description.to_string(),
                vendor_id: u32::try_from(vendor).unwrap_or(u32::MAX),
                integrated: flag("integrated"),
                can_encode_h264: flag("can_encode_h264"),
                can_decode_h264: flag("can_decode_h264"),
            })
        })
        .collect()
}
