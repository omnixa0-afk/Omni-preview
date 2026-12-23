//! The negotiated selection as the conductor reads it: this side's two directions, the signatures
//! that decide what must be rebuilt, and the diagnostics lines. Ported from `CallVideoService`
//! (`BuildFormatSignature`, `BuildSelectionSignature`, `FormatDirections`,
//! `BuildNegotiationDiagnostics`) and `RealtimeMediaNegotiationSnapshot.LocalSelection`.

use crate::config::VideoCodec;
use crate::passport::codec_name;
use omni_types::{
    RealtimeMediaNegotiationSnapshot, RealtimeMediaNegotiationStatus, RealtimeMediaSelectionV1,
    RealtimeVideoCodec, RealtimeVideoPixelFormat, RealtimeVideoStreamV1,
};

/// The selection with this side's two directions attached: what the conductor runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LocalSelection {
    pub selection: RealtimeMediaSelectionV1,
    /// What THIS side sends.
    pub send: Option<RealtimeVideoStreamV1>,
    /// What THIS side receives.
    pub receive: Option<RealtimeVideoStreamV1>,
}

pub(crate) fn local_selection(
    snapshot: &RealtimeMediaNegotiationSnapshot,
) -> Option<LocalSelection> {
    snapshot.selected.as_ref().map(|selection| LocalSelection {
        selection: selection.clone(),
        send: snapshot.send_video.clone(),
        receive: snapshot.receive_video.clone(),
    })
}

pub(crate) fn video_codec(codec: RealtimeVideoCodec) -> VideoCodec {
    match codec {
        RealtimeVideoCodec::H264 => VideoCodec::H264,
        RealtimeVideoCodec::H265 => VideoCodec::H265,
        RealtimeVideoCodec::Av1 => VideoCodec::Av1,
    }
}

/// NV12 unless the selection says BGRA (the shell's `NormalizeCapturePixelFormat`).
pub(crate) fn normalize_pixel_format(format: RealtimeVideoPixelFormat) -> RealtimeVideoPixelFormat {
    if format == RealtimeVideoPixelFormat::Bgra {
        RealtimeVideoPixelFormat::Bgra
    } else {
        RealtimeVideoPixelFormat::Nv12
    }
}

pub(crate) fn pixel_format_name(format: RealtimeVideoPixelFormat) -> &'static str {
    match format {
        RealtimeVideoPixelFormat::Nv12 => "nv12",
        RealtimeVideoPixelFormat::I420 => "i420",
        RealtimeVideoPixelFormat::Bgra => "bgra",
    }
}

fn format_direction(stream: Option<&RealtimeVideoStreamV1>) -> String {
    match stream {
        None => "none".to_string(),
        Some(stream) => format!(
            "{} {}x{}@{} {}kbps",
            codec_name(stream.codec),
            stream.width,
            stream.height,
            stream.fps,
            stream.target_bitrate_bps / 1000
        ),
    }
}

/// "send=av1 1920x1080@30 2400kbps recv=h265 1280x720@30 2800kbps".
pub(crate) fn format_directions(
    send: Option<&RealtimeVideoStreamV1>,
    receive: Option<&RealtimeVideoStreamV1>,
) -> String {
    format!(
        "send={} recv={}",
        format_direction(send),
        format_direction(receive)
    )
}

fn format_shape(stream: Option<&RealtimeVideoStreamV1>) -> String {
    match stream {
        None => "none".to_string(),
        Some(stream) => format!(
            "{} {}x{}@{}",
            codec_name(stream.codec),
            stream.width,
            stream.height,
            stream.fps
        ),
    }
}

/// The selection signature without the bitrates: what a decoder, or an encoder that can take a
/// new ceiling live, would have to be rebuilt for.
pub(crate) fn format_signature(selection: &LocalSelection) -> String {
    match &selection.selection.video {
        None => format!("audio_only:{}", selection.selection.max_datagram_bytes),
        Some(video) => format!(
            "{}:{}:{}:{}:{}",
            format_shape(selection.send.as_ref()),
            format_shape(selection.receive.as_ref()),
            selection.selection.max_datagram_bytes,
            pixel_format_name(video.capture_pixel_format),
            video.rtcp_feedback_enabled
        ),
    }
}

/// Everything that, when it changes, makes the running sender stale.
pub(crate) fn selection_signature(selection: &LocalSelection) -> String {
    match &selection.selection.video {
        None => format!("audio_only:{}", selection.selection.max_datagram_bytes),
        Some(video) => format!(
            "{}:{}:{}:{}",
            format_directions(selection.send.as_ref(), selection.receive.as_ref()),
            selection.selection.max_datagram_bytes,
            pixel_format_name(video.capture_pixel_format),
            video.rtcp_feedback_enabled
        ),
    }
}

fn status_name(status: RealtimeMediaNegotiationStatus) -> &'static str {
    match status {
        RealtimeMediaNegotiationStatus::Idle => "idle",
        RealtimeMediaNegotiationStatus::WaitingForRemoteCapabilities => {
            "waiting_for_remote_capabilities"
        }
        RealtimeMediaNegotiationStatus::Negotiated => "negotiated",
    }
}

pub(crate) fn negotiation_diagnostics(snapshot: &RealtimeMediaNegotiationSnapshot) -> String {
    let note = snapshot
        .diagnostic
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    match &snapshot.selected {
        Some(selected) => match &selected.video {
            // Negotiated, audio only: the note is the reason there is no video, not an error.
            None => match note {
                None => "negotiated=audio_only".to_string(),
                Some(note) => format!("negotiated=audio_only:{note}"),
            },
            Some(video) => format!(
                "negotiated={} format={} rtcp={}",
                format_directions(
                    snapshot.send_video.as_ref(),
                    snapshot.receive_video.as_ref()
                ),
                pixel_format_name(normalize_pixel_format(video.capture_pixel_format)),
                video.rtcp_feedback_enabled
            ),
        },
        None => match note {
            None => format!("negotiation={}", status_name(snapshot.status)),
            Some(note) => format!("negotiation={}:{note}", status_name(snapshot.status)),
        },
    }
}

pub(crate) fn clamp(value: u32, min: u32, max: u32) -> u32 {
    value.clamp(min, max)
}
