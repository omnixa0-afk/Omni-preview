//! Ported from the Windows shell's CallVideoCodecHealthTests: a codec that broke mid-call leaves
//! the passport until the call ends, and H.264 — the floor — never does.

use crate::codec_health::{
    CodecHealth, DecoderCounters, EncoderCounters, DECODE_FAILURES_WITHOUT_PROGRESS,
    ENCODER_FRAMES_WITHOUT_OUTPUT,
};
use crate::passport::CodecSupport;
use omni_types::RealtimeVideoCodec::{self, Av1, H264, H265};

fn line(
    codec: RealtimeVideoCodec,
    payload_type: u8,
    encode: Option<bool>,
    decode: Option<bool>,
) -> CodecSupport {
    CodecSupport {
        codec,
        payload_type,
        encode_hardware: encode,
        decode_hardware: decode,
        implementation: format!("{codec:?}"),
    }
}

fn codecs() -> Vec<CodecSupport> {
    vec![
        line(Av1, 45, Some(true), Some(false)),
        line(H265, 49, Some(true), Some(true)),
        line(H264, 102, Some(true), Some(true)),
    ]
}

#[test]
fn codec_health_strikes_only_the_encode_line_when_hevc_encoder_fails() {
    let mut health = CodecHealth::default();
    assert!(!health.observe_encoder(H265, 0));
    assert!(health.observe_encoder(H265, 1));
    // Said once: the next tick with the counter still up is not a new failure.
    assert!(!health.observe_encoder(H265, 5));

    let kept = health.apply(codecs());
    let hevc: Vec<_> = kept.iter().filter(|codec| codec.codec == H265).collect();
    assert_eq!(hevc.len(), 1);
    assert_eq!(hevc[0].encode_hardware, None);
    assert_eq!(
        hevc[0].decode_hardware,
        Some(true),
        "still watches HEVC from the peer"
    );
}

#[test]
fn codec_health_never_strikes_h264() {
    let mut health = CodecHealth::default();
    assert!(!health.observe_encoder(H264, 3));
    assert!(!health.observe_decoder(H264, 0, 0));
    assert!(!health.observe_decoder(H264, 0, 500));
    assert_eq!(health.apply(codecs()), codecs());
}

#[test]
fn codec_health_strikes_a_decoder_only_after_a_run_of_failures_with_nothing_decoded() {
    let mut health = CodecHealth::default();
    assert!(!health.observe_decoder(Av1, 100, 2));
    // A lost key frame: a few failures, then pictures again.
    assert!(!health.observe_decoder(Av1, 100, 20));
    assert!(!health.observe_decoder(Av1, 130, 25));
    assert!(!health.observe_decoder(Av1, 130, 25 + DECODE_FAILURES_WITHOUT_PROGRESS - 1));
    assert!(health.observe_decoder(Av1, 130, 25 + DECODE_FAILURES_WITHOUT_PROGRESS));

    // The peer may no longer send AV1 here; encoding it is untouched.
    assert!(!health
        .apply(codecs())
        .iter()
        .any(|codec| codec.codec == Av1 && codec.decode_hardware.is_some()));
}

#[test]
fn codec_health_counts_a_rebuilt_receiver_from_its_own_zero() {
    let mut health = CodecHealth::default();
    assert!(!health.observe_decoder(H265, 900, 50));
    // The receiver was rebuilt (a new selection): its counters start over.
    assert!(!health.observe_decoder(H265, 0, 0));
    assert!(!health.observe_decoder(H265, 40, 3));
    assert!(health.failed_decode().is_empty());
}

#[test]
fn codec_health_strikes_an_encoder_that_takes_frames_and_puts_none_out() {
    let mut health = CodecHealth::default();
    // Warming up: a few frames in before the first comes out is normal.
    assert!(!health.observe_encoder_progress(H265, 10, 0));
    assert!(!health.observe_encoder_progress(H265, 40, 5));
    // Then it stops putting anything out.
    assert!(!health.observe_encoder_progress(H265, 40 + ENCODER_FRAMES_WITHOUT_OUTPUT - 1, 5));
    assert!(health.observe_encoder_progress(H265, 40 + ENCODER_FRAMES_WITHOUT_OUTPUT, 5));
    assert!(health.failed_encode().contains(&H265));
    // News once.
    assert!(!health.observe_encoder_progress(H265, 1000, 5));
}

#[test]
fn codec_health_counts_a_rebuilt_sender_from_its_own_zero_and_never_strikes_h264_for_stalling() {
    let mut health = CodecHealth::default();
    assert!(!health.observe_encoder_progress(Av1, 500, 480));
    assert!(!health.observe_encoder_progress(Av1, 0, 0));
    assert!(!health.observe_encoder_progress(Av1, 60, 55));
    assert!(!health.observe_encoder_progress(H264, 1000, 55));
    assert!(health.failed_encode().is_empty());
}

#[test]
fn codec_health_gives_every_codec_its_chance_again_on_a_new_call() {
    let mut health = CodecHealth::default();
    health.observe_encoder(Av1, 1);
    health.reset();
    assert!(health.failed_encode().is_empty());
    assert_eq!(health.apply(codecs()), codecs());
}

#[test]
fn session_counters_read_the_native_diagnostics_and_fall_back_to_zero() {
    let encoder = EncoderCounters::from_diagnostics_json(
        r#"{"mft_encode_fallback_requests":2,"encoder_incoming_frames":300,"encoder_dropped_by_rate":40,"encoder_encoded_frames":250,"other":"x"}"#,
    );
    assert_eq!(
        encoder,
        EncoderCounters {
            fallback_requests: 2,
            incoming_frames: 300,
            dropped_by_rate: 40,
            encoded_frames: 250
        }
    );
    assert_eq!(encoder.frames_owed(), 260);
    // Held back by the rate more than came in: nothing owed, not an underflow.
    assert_eq!(
        EncoderCounters {
            incoming_frames: 5,
            dropped_by_rate: 9,
            ..encoder
        }
        .frames_owed(),
        0
    );

    let decoder = DecoderCounters::from_diagnostics_json(
        r#"{"frames_decoded":7,"hw_frames_decoded":30,"decode_failures":-1}"#,
    );
    assert_eq!(decoder.frames_decoded(), 37);
    assert_eq!(
        decoder.decode_failures, 0,
        "a negative counter reads as zero"
    );
    assert_eq!(
        DecoderCounters::from_diagnostics_json("not json"),
        DecoderCounters::default()
    );
    assert_eq!(
        EncoderCounters::from_diagnostics_json(r#"{"encoder_incoming_frames":1.5}"#)
            .incoming_frames,
        0
    );
}

#[test]
fn session_health_reports_a_stuck_encoder_and_a_failing_decoder_once() {
    let mut health = CodecHealth::default();
    let start = EncoderCounters {
        incoming_frames: 10,
        encoded_frames: 4,
        ..Default::default()
    };
    let decoding = DecoderCounters {
        frames_decoded_hardware: 50,
        decode_failures: 1,
        ..Default::default()
    };
    assert!(!health
        .observe_session(Some(H265), Some(&start), Some(Av1), Some(&decoding), true)
        .any_broke());

    let stuck = EncoderCounters {
        incoming_frames: 10 + ENCODER_FRAMES_WITHOUT_OUTPUT,
        encoded_frames: 4,
        ..start
    };
    let failing = DecoderCounters {
        decode_failures: 1 + DECODE_FAILURES_WITHOUT_PROGRESS,
        ..decoding
    };
    let verdict = health.observe_session(Some(H265), Some(&stuck), Some(Av1), Some(&failing), true);
    assert_eq!(verdict.encoder_broke, Some(H265));
    assert_eq!(verdict.decoder_broke, Some(Av1));
    assert_eq!(
        (verdict.frames_in, verdict.frames_out),
        (10 + ENCODER_FRAMES_WITHOUT_OUTPUT, 4)
    );

    assert!(!health
        .observe_session(Some(H265), Some(&stuck), Some(Av1), Some(&failing), true)
        .any_broke());
}

#[test]
fn session_health_reads_no_direction_that_does_not_run() {
    let mut health = CodecHealth::default();
    let verdict = health.observe_session(None, None, None, None, true);
    assert!(!verdict.any_broke());
    assert!(health.failed_encode().is_empty() && health.failed_decode().is_empty());
}

fn h264_encoder(fallback_requests: u32) -> EncoderCounters {
    EncoderCounters {
        fallback_requests,
        ..EncoderCounters::default()
    }
}

#[test]
fn a_broken_h264_encoder_is_made_anew_before_the_codec_is_struck() {
    let mut health = CodecHealth::default();
    let broken = h264_encoder(1);
    let first = health.observe_session(Some(H264), Some(&broken), None, None, true);
    assert!(first.restart_encoder && !first.any_broke());
    // The new one works for a minute: the next fault is a first one again.
    for _ in 0..60 {
        let fine = health.observe_session(Some(H264), Some(&h264_encoder(0)), None, None, true);
        assert!(!fine.restart_encoder && !fine.any_broke());
    }
    assert!(
        health
            .observe_session(Some(H264), Some(&broken), None, None, true)
            .restart_encoder
    );
    // The new one broke as well, and there is another codec.
    let second = health.observe_session(Some(H264), Some(&broken), None, None, true);
    assert_eq!(second.encoder_broke, Some(H264));
    assert!(!second.restart_encoder);
    assert!(health.failed_encode().contains(&H264));
}

#[test]
fn a_broken_h264_encoder_with_nothing_to_go_to_is_made_anew_less_and_less_often() {
    let mut health = CodecHealth::default();
    let broken = h264_encoder(1);
    let restarts: Vec<usize> = (0..200)
        .filter(|_| {
            let verdict = health.observe_session(Some(H264), Some(&broken), None, None, false);
            assert!(!verdict.any_broke());
            verdict.restart_encoder
        })
        .collect();
    assert_eq!(restarts, vec![0, 2, 6, 14, 30, 62, 126, 190]);
}
