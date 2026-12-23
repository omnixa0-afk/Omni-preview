//! A video of a chat (docs/decisions/media-messages.md §7): the file as it was picked, any size, shown by
//! a frame of it. What it says of itself — its size, its length, the frame — only lays the bubble out:
//! the player reads the file, whatever was claimed.

use omni_types::{AttachmentPresentationKindV1, AttachmentPresentationV1, OmniError, OmniResult};

/// A side larger than any video there is (16K is 15360).
const VIDEO_MAX_SIDE: u32 = 16_384;
const VIDEO_MAX_MS: u32 = 7 * 24 * 60 * 60 * 1000;

/// What a video is shown as, by its own word or its sender's; `None` = a plain file. A bad frame is
/// dropped, the video stays: it draws a dark tile.
pub fn accept_video_presentation(presentation: &AttachmentPresentationV1, file_size_bytes: i64) -> Option<AttachmentPresentationV1> {
    let side_ok = |side: u32| side > 0 && side <= VIDEO_MAX_SIDE;
    let duration_ms = presentation.duration_ms.filter(|ms| *ms > 0 && *ms <= VIDEO_MAX_MS)?;
    if presentation.kind != AttachmentPresentationKindV1::Video
        || !side_ok(presentation.width)
        || !side_ok(presentation.height)
        || file_size_bytes <= 0
    {
        return None;
    }
    Some(AttachmentPresentationV1 {
        kind: AttachmentPresentationKindV1::Video,
        width: presentation.width,
        height: presentation.height,
        preview_jpeg_b64: crate::photo::accepted_preview_b64(presentation.preview_jpeg_b64.as_deref()),
        duration_ms: Some(duration_ms),
        waveform_b64: None,
    })
}

/// What a picked video goes out as: the shell's word on it, the frame made a small preview. Refused
/// when it has no size or no length: the person can still send it as a file.
pub fn outgoing_video_presentation(said: &AttachmentPresentationV1, file_size_bytes: i64) -> OmniResult<AttachmentPresentationV1> {
    let preview_jpeg_b64 = said.preview_jpeg_b64.as_deref().and_then(crate::photo::preview_of_frame);
    accept_video_presentation(&AttachmentPresentationV1 { preview_jpeg_b64, ..said.clone() }, file_size_bytes)
        .ok_or_else(|| OmniError::InvalidInput("a video without a size or a length".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_is_shown_as_one_only_with_a_size_and_a_length() {
        let good = AttachmentPresentationV1 {
            kind: AttachmentPresentationKindV1::Video,
            width: 1920,
            height: 1080,
            preview_jpeg_b64: Some("bm90IGEganBlZw==".into()),
            duration_ms: Some(61_000),
            waveform_b64: Some("AA==".into()),
        };
        let shown = accept_video_presentation(&good, 5 << 30).expect("a video of any file size");
        assert_eq!((shown.width, shown.height, shown.duration_ms), (1920, 1080, Some(61_000)));
        assert!(shown.preview_jpeg_b64.is_none() && shown.waveform_b64.is_none(), "what is no small JPEG is dropped");
        for bad in [
            AttachmentPresentationV1 { width: 0, ..good.clone() },
            AttachmentPresentationV1 { height: VIDEO_MAX_SIDE + 1, ..good.clone() },
            AttachmentPresentationV1 { duration_ms: None, ..good.clone() },
            AttachmentPresentationV1 { duration_ms: Some(0), ..good.clone() },
            AttachmentPresentationV1 { kind: AttachmentPresentationKindV1::Photo, ..good.clone() },
        ] {
            assert!(accept_video_presentation(&bad, 1_000).is_none(), "{bad:?}");
        }
        assert!(accept_video_presentation(&good, 0).is_none());
    }
}
