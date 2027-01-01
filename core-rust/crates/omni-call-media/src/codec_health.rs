//! A codec that broke in the middle of a call. Ported from the Windows shell's
//! `CallVideoCodecHealth` and the counter half of `CallVideoService.DetectBrokenVideoCodec`.
//!
//! HEVC has no software encoder or decoder to fall back to, so a driver that drops the hardware
//! session mid-call used to leave that direction without a picture for the rest of the call. Now
//! the broken side leaves the codec out of its passport until the call ends, the passport is
//! announced again, and the pair moves to the next codec they share.
//!
//! H.264 has no software one either since 2026-10-18, but it is the floor most pairs stand on, and
//! after a driver reset the card works again: its broken encoder is first made anew, and the codec is
//! struck only when the new one breaks too and the pair has another one to go to. Its decoder is
//! never struck.

use crate::passport::CodecSupport;
use omni_types::RealtimeVideoCodec;
use serde_json::Value;
use std::collections::HashSet;

/// Decode failures in a row, with not one frame decoded in between, that mean "this codec does
/// not decode here" rather than a lost packet: about two seconds of video at 30 fps. A late join or
/// a lost key frame fails a handful of frames and then decodes again.
pub const DECODE_FAILURES_WITHOUT_PROGRESS: u32 = 60;

/// Frames handed to the encoder, with not one frame out, that mean "this encoder is stuck" rather
/// than "it is warming up": about three seconds of camera. A hardware encoder that takes frames
/// and answers nothing never fails, so the fallback counter does not see it (live: an HEVC MFT
/// took 407 frames and put out none, a call without a picture until it ended).
pub const ENCODER_FRAMES_WITHOUT_OUTPUT: u32 = 90;

/// This many seconds of H.264 without a fault, and its next one is a first one again.
const HEALTHY_AFTER_PASSES: u32 = 60;
/// The longest pause between new H.264 encoders, in seconds, when there is no other codec to go to.
const RESTART_PAUSE_MAX_PASSES: u32 = 64;

/// What broke in this call, and the counters it judges by.
#[derive(Clone, Debug, Default)]
pub struct CodecHealth {
    failed_encode: HashSet<RealtimeVideoCodec>,
    failed_decode: HashSet<RealtimeVideoCodec>,
    decoded_seen: u32,
    failures_at_last_progress: u32,
    encoded_seen: u32,
    incoming_at_last_output: u32,
    /// New H.264 encoders made because the last one broke, the passes before another may be asked
    /// for, and the passes without a fault.
    h264_restarts: u32,
    h264_restart_pause: u32,
    h264_healthy: u32,
}

impl CodecHealth {
    pub fn failed_encode(&self) -> &HashSet<RealtimeVideoCodec> {
        &self.failed_encode
    }

    pub fn failed_decode(&self) -> &HashSet<RealtimeVideoCodec> {
        &self.failed_decode
    }

    /// A new call: every codec gets its chance again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The sender's hardware encoder asked to be replaced (the native session counts it after
    /// three failures in a row). True the first time it happens to this codec in this call.
    pub fn observe_encoder(&mut self, codec: RealtimeVideoCodec, fallback_requests: u32) -> bool {
        codec != RealtimeVideoCodec::H264
            && fallback_requests > 0
            && self.failed_encode.insert(codec)
    }

    /// The sender's frame counters, sampled once a second. True the first time this codec took
    /// `ENCODER_FRAMES_WITHOUT_OUTPUT` frames without putting one out.
    pub fn observe_encoder_progress(
        &mut self,
        codec: RealtimeVideoCodec,
        frames_in: u32,
        frames_out: u32,
    ) -> bool {
        self.encoder_stalled(frames_in, frames_out)
            && codec != RealtimeVideoCodec::H264
            && self.failed_encode.insert(codec)
    }

    fn encoder_stalled(&mut self, frames_in: u32, frames_out: u32) -> bool {
        // A rebuilt sender starts its counters from zero: count from there.
        if frames_in < self.incoming_at_last_output
            || frames_out < self.encoded_seen
            || frames_out > self.encoded_seen
        {
            self.encoded_seen = frames_out;
            self.incoming_at_last_output = frames_in;
            return false;
        }
        frames_in - self.incoming_at_last_output >= ENCODER_FRAMES_WITHOUT_OUTPUT
    }

    /// A new H.264 encoder was made not long ago: the next fault may cost the codec.
    pub fn h264_restarted(&self) -> bool {
        self.h264_restarts > 0
    }

    /// The H.264 encoder, once a second: (make it anew, the codec was just struck).
    fn observe_h264_encoder(&mut self, faulty: bool, another_encoder: bool) -> (bool, bool) {
        const H264: RealtimeVideoCodec = RealtimeVideoCodec::H264;
        self.h264_restart_pause = self.h264_restart_pause.saturating_sub(1);
        if !faulty {
            self.h264_healthy += 1;
            if self.h264_healthy >= HEALTHY_AFTER_PASSES {
                self.h264_restarts = 0;
            }
            return (false, false);
        }
        self.h264_healthy = 0;
        if self.failed_encode.contains(&H264) {
            return (false, false);
        }
        if self.h264_restarts > 0 && another_encoder {
            self.failed_encode.insert(H264);
            return (false, true);
        }
        if self.h264_restart_pause > 0 {
            return (false, false);
        }
        self.h264_restarts += 1;
        self.h264_restart_pause = (1 << self.h264_restarts.min(6)).min(RESTART_PAUSE_MAX_PASSES);
        (true, false)
    }

    /// The receiver's counters, sampled once a second. True the first time this codec failed
    /// `DECODE_FAILURES_WITHOUT_PROGRESS` frames without decoding one.
    pub fn observe_decoder(
        &mut self,
        codec: RealtimeVideoCodec,
        frames_decoded: u32,
        decode_failures: u32,
    ) -> bool {
        // A rebuilt receiver starts its counters from zero: count from there.
        if frames_decoded < self.decoded_seen
            || decode_failures < self.failures_at_last_progress
            || frames_decoded > self.decoded_seen
        {
            self.decoded_seen = frames_decoded;
            self.failures_at_last_progress = decode_failures;
            return false;
        }
        decode_failures - self.failures_at_last_progress >= DECODE_FAILURES_WITHOUT_PROGRESS
            && self.strike_decoder(codec)
    }

    /// A receiver's hardware decoder that did not come back from a frame: the module left it and went
    /// on with another one, but this codec hangs here. True the first time.
    pub fn observe_decoder_hangs(&mut self, codec: RealtimeVideoCodec, hangs: u32) -> bool {
        hangs > 0 && self.strike_decoder(codec)
    }

    /// This codec no longer decodes here for the rest of the call. True when it is news. Never
    /// H.264: everyone has it, and there is nothing behind it.
    pub fn strike_decoder(&mut self, codec: RealtimeVideoCodec) -> bool {
        codec != RealtimeVideoCodec::H264 && self.failed_decode.insert(codec)
    }

    /// The passport's codec lines without what broke in this call.
    pub fn apply(&self, codecs: Vec<CodecSupport>) -> Vec<CodecSupport> {
        if self.failed_encode.is_empty() && self.failed_decode.is_empty() {
            return codecs;
        }
        codecs
            .into_iter()
            .filter_map(|mut codec| {
                if self.failed_encode.contains(&codec.codec) {
                    codec.encode_hardware = None;
                }
                if self.failed_decode.contains(&codec.codec) {
                    codec.decode_hardware = None;
                }
                (codec.encode_hardware.is_some() || codec.decode_hardware.is_some())
                    .then_some(codec)
            })
            .collect()
    }

    /// Once a second, from the negotiation monitor: did the codec of either direction break? A
    /// verdict with something broken means: announce the passport again without it. Ported from
    /// `CallVideoService.DetectBrokenVideoCodec`.
    ///
    /// `send_codec`/`receive_codec`: the codec of this side's running direction, `None` when it
    /// does not run. A direction with a codec but no session is judged on zero counters, as the
    /// shell did (that resets the progress baselines). `another_encoder`: the pair could go on with
    /// something else than H.264 from this side.
    pub fn observe_session(
        &mut self,
        send_codec: Option<RealtimeVideoCodec>,
        sender: Option<&EncoderCounters>,
        receive_codec: Option<RealtimeVideoCodec>,
        receiver: Option<&DecoderCounters>,
        another_encoder: bool,
    ) -> CodecHealthVerdict {
        let encoder = sender.copied().unwrap_or_default();
        let decoder = receiver.copied().unwrap_or_default();
        let frames_in = encoder.frames_owed();
        let mut restart_encoder = false;
        let encoder_broke = send_codec.and_then(|codec| {
            if codec == RealtimeVideoCodec::H264 {
                let stalled = self.encoder_stalled(frames_in, encoder.encoded_frames);
                let faulty = stalled || encoder.fallback_requests > 0;
                let (restart, struck) = self.observe_h264_encoder(faulty, another_encoder);
                restart_encoder = restart;
                return struck.then_some(codec);
            }
            // Both readings run: the progress baseline must move even when the fallback fired.
            let fell_back = self.observe_encoder(codec, encoder.fallback_requests);
            let stalled = self.observe_encoder_progress(codec, frames_in, encoder.encoded_frames);
            (fell_back | stalled).then_some(codec)
        });
        let decoder_broke = receive_codec.and_then(|codec| {
            let hung = self.observe_decoder_hangs(codec, decoder.hangs);
            let failing =
                self.observe_decoder(codec, decoder.frames_decoded(), decoder.decode_failures);
            (hung | failing).then_some(codec)
        });
        CodecHealthVerdict {
            encoder_broke,
            decoder_broke,
            restart_encoder,
            frames_in,
            frames_out: encoder.encoded_frames,
            fallback_requests: encoder.fallback_requests,
            decode_failures: decoder.decode_failures,
            decoder_hangs: decoder.hangs,
        }
    }
}

/// What `CodecHealth::observe_session` found, with the numbers for the error line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodecHealthVerdict {
    /// The send codec that just broke (news this call).
    pub encoder_broke: Option<RealtimeVideoCodec>,
    /// The receive codec that just broke (news this call).
    pub decoder_broke: Option<RealtimeVideoCodec>,
    /// The H.264 encoder broke and is to be made anew, on the same codec.
    pub restart_encoder: bool,
    pub frames_in: u32,
    pub frames_out: u32,
    pub fallback_requests: u32,
    pub decode_failures: u32,
    pub decoder_hangs: u32,
}

impl CodecHealthVerdict {
    pub fn any_broke(&self) -> bool {
        self.encoder_broke.is_some() || self.decoder_broke.is_some()
    }
}

/// A sender session's counters from its diagnostics JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderCounters {
    /// `mft_encode_fallback_requests`.
    pub fallback_requests: u32,
    /// `encoder_incoming_frames`.
    pub incoming_frames: u32,
    /// `encoder_dropped_by_rate`.
    pub dropped_by_rate: u32,
    /// `encoder_encoded_frames`.
    pub encoded_frames: u32,
}

impl EncoderCounters {
    /// Reads the counters; unreadable JSON (a session torn down mid-read) gives zeros.
    pub fn from_diagnostics_json(json: &str) -> Self {
        let Some(root) = parse(json) else {
            return Self::default();
        };
        Self {
            fallback_requests: counter(&root, "mft_encode_fallback_requests"),
            incoming_frames: counter(&root, "encoder_incoming_frames"),
            dropped_by_rate: counter(&root, "encoder_dropped_by_rate"),
            encoded_frames: counter(&root, "encoder_encoded_frames"),
        }
    }

    /// Frames the encoder owed us: what came in, less what the bandwidth held back (a congested
    /// network pauses video and that is not the encoder's fault). Frames dropped because the
    /// encoder was still busy DO count — a stuck encoder is exactly a busy one.
    pub fn frames_owed(&self) -> u32 {
        self.incoming_frames - self.incoming_frames.min(self.dropped_by_rate)
    }
}

/// A receiver session's counters from its diagnostics JSON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecoderCounters {
    /// `frames_decoded` (software).
    pub frames_decoded_software: u32,
    /// `hw_frames_decoded`.
    pub frames_decoded_hardware: u32,
    /// `decode_failures`.
    pub decode_failures: u32,
    /// `call_hw_decoder_hangs`.
    pub hangs: u32,
}

impl DecoderCounters {
    /// Reads the counters; unreadable JSON (a session torn down mid-read) gives zeros.
    pub fn from_diagnostics_json(json: &str) -> Self {
        let Some(root) = parse(json) else {
            return Self::default();
        };
        Self {
            frames_decoded_software: counter(&root, "frames_decoded"),
            frames_decoded_hardware: counter(&root, "hw_frames_decoded"),
            decode_failures: counter(&root, "decode_failures"),
            hangs: counter(&root, "call_hw_decoder_hangs"),
        }
    }

    pub fn frames_decoded(&self) -> u32 {
        self.frames_decoded_software
            .wrapping_add(self.frames_decoded_hardware)
    }
}

/// Did the hardware encoder fail this session: an error, or a request to fall back to the software one.
/// The shell proves the codecs again after a call that had one. (Decoders are not proved, only asked for,
/// so their faults are no reason to.)
pub fn reported_hardware_fault(json: &str) -> bool {
    parse(json).is_some_and(|root| {
        ["mft_encode_fallback_requests", "mft_encode_errors"]
            .iter()
            .any(|name| counter(&root, name) > 0)
    })
}

fn parse(json: &str) -> Option<Value> {
    serde_json::from_str(json).ok()
}

/// A whole number that fits u32, else 0 (missing, negative, fractional, too large).
fn counter(root: &Value, name: &str) -> u32 {
    root.get(name)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
}
