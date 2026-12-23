//! Which video card encodes and which decodes: a user's per-direction choice (Auto / Software / a
//! card by name) resolved against what the native probe proved on this machine.
//! Ported from the Windows shell's `CallVideoDeviceSelection`.
//!
//! The choices only ever list hardware that really works in that direction (decode = a real
//! decoder profile check, encode = a test encode), so an encoder that configures but cannot encode
//! is never offered. With no capable hardware a direction offers Auto (+ Software for decode), and
//! Auto then lands on software: the honest empty state.
//!
//! Auto is energy-first: an integrated card when it can do the job (it draws far less than waking
//! a discrete card for a 720p call), else any working card, else software. A shared screen is the
//! exception: Auto takes the discrete card first. The screen is 1080p with large changes between
//! frames and an integrated encoder may not keep up (live: 51 ms a 1080p frame on average, under
//! 20 fps; the queue dropped the rest, each remaining frame carried a larger change and the rate
//! went far over the target).

use omni_types::RealtimeVideoCodec;
use std::collections::HashMap;

/// The stored key of the Auto choice.
pub const AUTO_KEY: &str = "auto";
/// The stored key of the Software choice.
pub const SOFTWARE_KEY: &str = "software";

/// Which half of the video pipeline a device choice applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaDirection {
    Encode,
    Decode,
}

/// One video card and what it can do for H.264, as the native probe's `video_devices` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoDevice {
    /// The adapter's description; also the stored key of an explicit choice.
    pub description: String,
    /// PCI vendor id (0x10DE NVIDIA, 0x8086 Intel, 0x1002 AMD).
    pub vendor_id: u32,
    pub integrated: bool,
    pub can_encode_h264: bool,
    pub can_decode_h264: bool,
}

/// What the pipeline acts on after a choice is resolved: software, or a card by PCI vendor id.
/// `explicit`: the person picked this card by name, so it must do the work even when another card
/// would do a better codec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedVideoDevice {
    pub use_software: bool,
    pub vendor_id: u32,
    pub explicit: bool,
    /// The card it landed on (`None` = software). The shell words the label from this and
    /// `explicit` (the Windows shell said "Auto · <card>", "Software (CPU)" and so on).
    pub device: Option<String>,
}

impl ResolvedVideoDevice {
    fn software() -> Self {
        Self {
            use_software: true,
            vendor_id: 0,
            explicit: false,
            device: None,
        }
    }

    fn hardware(device: &VideoDevice, explicit: bool) -> Self {
        Self {
            use_software: false,
            vendor_id: device.vendor_id,
            explicit,
            device: Some(device.description.clone()),
        }
    }
}

/// One entry of a Settings device list. The shell words it (and localizes it).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceOption {
    Auto,
    Software,
    /// A card; its key is `description`. For encode, `encode_codecs` names what it will encode
    /// when picked, because picking it limits the call to them (empty for decode).
    Card {
        description: String,
        integrated: bool,
        encode_codecs: Vec<RealtimeVideoCodec>,
    },
}

impl DeviceOption {
    /// The key stored for this choice.
    pub fn key(&self) -> &str {
        match self {
            Self::Auto => AUTO_KEY,
            Self::Software => SOFTWARE_KEY,
            Self::Card { description, .. } => description,
        }
    }
}

pub fn is_capable(device: &VideoDevice, direction: MediaDirection) -> bool {
    match direction {
        MediaDirection::Encode => device.can_encode_h264,
        MediaDirection::Decode => device.can_decode_h264,
    }
}

/// Whether Software is offered for a direction. Decode has a real software path. Encode
/// deliberately does not offer it: hardware H.264 encode is effectively everywhere on target
/// devices, and a processor encoder is a battery and quality regression nobody should pick. A
/// conscious choice, not a TODO.
pub fn software_selectable(direction: MediaDirection) -> bool {
    direction == MediaDirection::Decode
}

/// The codecs a card encodes in hardware, best compression last. H.264 comes from the card's own
/// test encode; HEVC and AV1 are tested once per machine on whichever encoder sets up first, so a
/// card is credited with them only when that verified encoder is its vendor's
/// (`verified_encoder_vendors`: codec name -> PCI vendor, the probe's `hardware_encoder_vendors`).
///
/// Why (live): one card chosen explicitly, the passport still offered AV1 proven on the other
/// card, the peer picked AV1 and the other card encoded it — the choice ignored without a word. An
/// explicit choice narrows the passport to this list instead.
pub fn hardware_encode_codecs(
    vendor_id: u32,
    can_encode_h264: bool,
    verified_encoder_vendors: Option<&HashMap<String, u32>>,
) -> Vec<RealtimeVideoCodec> {
    let mut codecs = Vec::new();
    if can_encode_h264 {
        codecs.push(RealtimeVideoCodec::H264);
    }
    for codec in [RealtimeVideoCodec::H265, RealtimeVideoCodec::Av1] {
        let verified = verified_encoder_vendors
            .and_then(|vendors| vendors.get(crate::passport::codec_name(codec)))
            .is_some_and(|vendor| *vendor == vendor_id);
        if vendor_id != 0 && verified {
            codecs.push(codec);
        }
    }
    codecs
}

/// The Settings list for one direction: Auto, Software (decode only), then every card that can
/// do that direction.
pub fn device_options(
    direction: MediaDirection,
    devices: &[VideoDevice],
    verified_encoder_vendors: Option<&HashMap<String, u32>>,
) -> Vec<DeviceOption> {
    let mut options = vec![DeviceOption::Auto];
    if software_selectable(direction) {
        options.push(DeviceOption::Software);
    }
    for device in devices
        .iter()
        .filter(|device| is_capable(device, direction))
    {
        let encode_codecs = if direction == MediaDirection::Encode {
            hardware_encode_codecs(
                device.vendor_id,
                device.can_encode_h264,
                verified_encoder_vendors,
            )
        } else {
            Vec::new()
        };
        options.push(DeviceOption::Card {
            description: device.description.clone(),
            integrated: device.integrated,
            encode_codecs,
        });
    }
    options
}

/// Resolve a stored choice against the live device list. A stale or no-longer-capable explicit
/// choice falls back to Auto (never pretends an incapable card works).
pub fn resolve(
    direction: MediaDirection,
    preference_key: Option<&str>,
    devices: &[VideoDevice],
    screen_content: bool,
) -> ResolvedVideoDevice {
    let capable: Vec<&VideoDevice> = devices
        .iter()
        .filter(|device| is_capable(device, direction))
        .collect();
    let mut key = preference_key
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .unwrap_or(AUTO_KEY);

    if equals_ignore_case(key, SOFTWARE_KEY) {
        // Software encode is not a real path: a stale software-encode choice must not break the
        // call; it falls through to Auto (a working hardware encoder, else software).
        if software_selectable(direction) {
            return ResolvedVideoDevice::software();
        }
        key = AUTO_KEY;
    }

    if !equals_ignore_case(key, AUTO_KEY) {
        if let Some(chosen) = capable
            .iter()
            .find(|device| equals_ignore_case(&device.description, key))
        {
            return ResolvedVideoDevice::hardware(chosen, true);
        }
    }

    // Auto: integrated first; for a shared screen, discrete first (see the module comment).
    capable
        .iter()
        .find(|device| device.integrated != screen_content)
        .or_else(|| capable.first())
        .map(|device| ResolvedVideoDevice::hardware(device, false))
        .unwrap_or_else(ResolvedVideoDevice::software)
}

/// Case-insensitive comparison of stored keys (the shell compared ordinal-ignore-case).
fn equals_ignore_case(left: &str, right: &str) -> bool {
    left.chars()
        .flat_map(char::to_uppercase)
        .eq(right.chars().flat_map(char::to_uppercase))
}
