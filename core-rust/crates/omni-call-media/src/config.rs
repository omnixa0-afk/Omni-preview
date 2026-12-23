//! The JSON the module's create calls take. Written byte for byte as the Windows shell wrote it
//! (`NativeWebRtcMediaEngine.TryCreate*`), so the move into the core changes nothing the module sees.

/// A video codec the module knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    H264,
    H265,
    Av1,
}

impl VideoCodec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
            Self::Av1 => "av1",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "h264" => Some(Self::H264),
            "h265" => Some(Self::H265),
            "av1" => Some(Self::Av1),
            _ => None,
        }
    }
}

/// Which half of a call a video session is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionRole {
    /// Encodes what the shell pushes and sends it.
    Sender,
    /// Decodes what the router hands it; counted as a receiver by the module's lifetime counters.
    Receiver,
}

/// One video session's settings: what is sent now and what was negotiated as the ceiling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    pub role: SessionRole,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_bps: u32,
    pub negotiated_width: u32,
    pub negotiated_height: u32,
    pub negotiated_fps: u32,
    pub negotiated_bitrate_bps: u32,
    pub encode_vendor_id: u32,
    pub decode_vendor_id: u32,
    pub decode_software: bool,
    /// Screen share: the module trades frame rate for sharpness instead of the other way round.
    pub screen_content: bool,
    /// The negotiated datagram budget; 0 — none yet, the module keeps its own default.
    pub max_datagram_bytes: u32,
}

impl SessionConfig {
    pub fn to_json(&self) -> String {
        let budget = if self.max_datagram_bytes > 0 {
            format!(",\"max_datagram_bytes\":{}", self.max_datagram_bytes)
        } else {
            String::new()
        };
        format!(
            "{{\"lifetime_receiver\":{},\"codec\":\"{}\",\"width\":{},\"height\":{},\"fps\":{},\"bitrate_bps\":{},\
\"negotiated_width\":{},\"negotiated_height\":{},\"negotiated_fps\":{},\"negotiated_bitrate_bps\":{},\
\"encode_vendor_id\":{},\"decode_vendor_id\":{},\"decode_software\":{},\"content_screen\":{}{budget}}}",
            u8::from(self.role == SessionRole::Receiver),
            self.codec.name(),
            self.width,
            self.height,
            self.fps,
            self.bitrate_bps,
            self.negotiated_width,
            self.negotiated_height,
            self.negotiated_fps,
            self.negotiated_bitrate_bps,
            self.encode_vendor_id,
            self.decode_vendor_id,
            u8::from(self.decode_software),
            u8::from(self.screen_content),
        )
    }
}

fn device_id_field(device_id: Option<&str>) -> String {
    match device_id.filter(|id| !id.is_empty()) {
        Some(id) => format!(
            ",\"device_id\":\"{}\"",
            id.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        None => String::new(),
    }
}

/// The microphone: its Opus target and, if the user picked one, the device.
pub fn capture_config(target_bitrate_bps: u32, device_id: Option<&str>) -> String {
    format!(
        "{{\"target_bitrate_bps\":{target_bitrate_bps}{}}}",
        device_id_field(device_id)
    )
}

/// What this computer plays, stereo, in place of a microphone: a remote-control session.
pub fn computer_sound_config(target_bitrate_bps: u32) -> String {
    format!("{{\"target_bitrate_bps\":{target_bitrate_bps},\"computer_sound\":1}}")
}

/// A screen share's sound: what every program but ours plays, beside the microphone.
pub fn share_sound_config(target_bitrate_bps: u32) -> String {
    format!("{{\"target_bitrate_bps\":{target_bitrate_bps},\"computer_sound\":2}}")
}

/// The speaker for the other computer's sound: stereo.
pub fn computer_sound_playback_config(device_id: Option<&str>) -> String {
    format!(
        "{{\"render\":1,\"stereo\":1{}}}",
        device_id_field(device_id)
    )
}

/// The speaker, or (`render` false) a decode-only level probe with no device — a group's per-sender
/// probe for who is speaking.
pub fn playback_config(render: bool, device_id: Option<&str>) -> String {
    if render {
        format!("{{\"render\":1{}}}", device_id_field(device_id))
    } else {
        "{\"render\":0}".to_string()
    }
}
