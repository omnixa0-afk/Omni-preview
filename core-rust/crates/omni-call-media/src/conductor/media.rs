//! Building and replacing the call's media objects: the sender (microphone first), the receiver
//! and the speaker. Ported from `CallVideoService.StartLocalSenderForSelectionAsync`,
//! `EnsureNativeReceiverForSelection`, `EnsureNativeVideoReceiverForInboundVideo`,
//! `ReconfigureLocalSenderForSelectionAsync`, `TryChangeSendCeilingInPlace`,
//! `StopLocalSenderAsync` and `ApplyNegotiatedSelection`.
//!
//! The shape everywhere: decide under the lock, BUILD outside it, swap back under it, destroy
//! after. Creating a session measures ~0.9 s and the speaker is not free either, while the state
//! lock is what every loop needs — building inside it froze the whole media path at each
//! renegotiation, right on the answer path (docs/bugs/slow-media-start.md).

use super::selection::{
    clamp, format_directions, format_signature, local_selection, negotiation_diagnostics,
    normalize_pixel_format, pixel_format_name, selection_signature, video_codec, LocalSelection,
};
use super::{
    CallSound, DegradeKey, Inner, Intent, Job, ReceiverBuild, State, VideoSourceKind,
    VideoSourceRequest, VideoTargets,
};
use crate::config::{
    capture_config, computer_sound_config, computer_sound_playback_config, playback_config,
    SessionConfig, SessionRole,
};
use crate::device_selection::{self, MediaDirection};
use crate::engine::{CaptureId, PlaybackId, RouterId, SessionId};
use crate::lease::{mark_conductor_thread, CellRole, SessionCell};
use crate::passport::{build_local_capabilities, passport_summary, CallIntent};
use omni_types::{
    RealtimeMediaNegotiationSnapshot, RealtimeMediaNegotiationStatus, RealtimeVideoStreamV1,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The microphone's Opus target.
const CAPTURE_BITRATE_BPS: u32 = 32_000;
/// The computer's sound: stereo music and film need about this much of Opus.
const COMPUTER_SOUND_BITRATE_BPS: u32 = 96_000;

impl Intent {
    /// What to open for the sound this side sends, and its line for the diagnostics; `None` = this
    /// side sends no sound.
    fn capture_source(&self) -> Option<(String, String)> {
        match self.sound {
            CallSound::Voice => Some((
                capture_config(CAPTURE_BITRATE_BPS, self.microphone_id.as_deref()),
                format!("audio=capturing:{}kbps", CAPTURE_BITRATE_BPS / 1000),
            )),
            CallSound::SendsComputerSound => Some((
                computer_sound_config(COMPUTER_SOUND_BITRATE_BPS),
                format!("audio=computer:{}kbps", COMPUTER_SOUND_BITRATE_BPS / 1000),
            )),
            CallSound::PlaysComputerSound => None,
        }
    }
}
/// Where a call's first sender starts below its ceiling. The congestion controller probes up from
/// here within seconds; starting AT the ceiling overshot a thinner path on the very first tick
/// (live: `6300 -> 5153 down:congested`).
const FRESH_SENDER_START_BITRATE_BPS: u32 = 1_500_000;
/// The longest pause between tries at a sender rebuild that keeps failing.
const REBUILD_RETRY_MAX_MS: i64 = 30_000;
/// The longest pause between tries at a speaker.
const PLAYBACK_RETRY_MAX_MS: i64 = 30_000;
/// The protocol's limit on a picture side.
const MAX_VIDEO_SIDE: u32 = 4096;

/// Why a sender (re)build did not finish.
#[derive(Debug)]
pub(super) enum SenderError {
    /// The call ended or moved on while it was being built: nothing to report.
    Cancelled,
    Failed(String),
}

impl State {
    /// The negotiated format and targets for our direction. The selection's bitrate is the
    /// CEILING: the sender starts below it, where this call's previous sender was, else at a
    /// modest start, and the congestion controller goes up.
    fn apply_negotiated_selection(&mut self, selection: &LocalSelection, inner: &Inner) {
        self.session_id = selection.selection.session_id.clone();
        self.active_send = selection.send.clone();
        self.active_receive = selection.receive.clone();
        // The datagram budget belongs to the SESSION, not the video: agreed for a call without a
        // camera too, so it is taken before the audio-only branch.
        self.negotiated_max_datagram = match selection.selection.max_datagram_bytes {
            0 => 0,
            bytes => clamp(bytes, 300, 1200),
        };
        let Some(video) = &selection.selection.video else {
            // Audio-only: the video targets stay at their defaults, nothing reads them.
            self.set_rtcp_feedback(false, "audio_only", inner);
            self.diag.negotiation = "negotiated=audio_only".to_string();
            return;
        };
        // Our direction's format; a receive-only side keeps the receive direction's numbers for
        // its diagnostics.
        let own = selection.send.as_ref().or(selection.receive.as_ref());
        let width = clamp(own.map_or(1280, |s| s.width), 2, MAX_VIDEO_SIDE);
        let height = clamp(own.map_or(720, |s| s.height), 2, MAX_VIDEO_SIDE);
        let fps = clamp(own.map_or(30, |s| s.fps), 1, 60);
        let ceiling = clamp(
            own.map_or(1_200_000, |s| s.target_bitrate_bps),
            256_000,
            20_000_000,
        );
        let previous = self.video.last_abr_bitrate_bps;
        let start = ceiling.min(if previous > 0 {
            previous
        } else {
            FRESH_SENDER_START_BITRATE_BPS
        });
        self.video = VideoTargets {
            capture_width: width,
            capture_height: height,
            fps,
            bitrate_bps: start,
            negotiated_width: width,
            negotiated_height: height,
            negotiated_fps: fps,
            negotiated_bitrate_bps: ceiling,
            last_abr_bitrate_bps: previous,
            adaptive_bitrate_bps: start,
            adaptive_fps: fps,
        };
        self.diag.adaptive = "stable".to_string();
        self.set_rtcp_feedback(video.rtcp_feedback_enabled, "selection", inner);
        self.pixel_format = normalize_pixel_format(video.capture_pixel_format);
        self.diag.negotiation = format!(
            "negotiated={} format={} rtcp={}",
            format_directions(selection.send.as_ref(), selection.receive.as_ref()),
            pixel_format_name(self.pixel_format),
            video.rtcp_feedback_enabled
        );
    }

    /// RTCP feedback is turned on by the selection; every change is traced (a call once ran
    /// whole with no reports and the log could not tell "none sent" from "none taken").
    fn set_rtcp_feedback(&mut self, enabled: bool, reason: &str, inner: &Inner) {
        if self.rtcp_feedback == enabled {
            return;
        }
        self.rtcp_feedback = enabled;
        inner.link.trace(
            "media/rtcp-feedback",
            &format!(
                "dialog={} enabled={enabled} reason={reason}",
                inner.dialog_key
            ),
        );
    }

    fn sender_config(&self, stream: &RealtimeVideoStreamV1) -> SessionConfig {
        let screen = self.intent.screen_requested;
        let encode = device_selection::resolve(
            MediaDirection::Encode,
            self.preferences.encode_device_key.as_deref(),
            &self.facts.probe.video_devices,
            screen,
        );
        SessionConfig {
            role: SessionRole::Sender,
            codec: video_codec(stream.codec),
            width: self.video.capture_width,
            height: self.video.capture_height,
            fps: self.video.fps,
            bitrate_bps: self.video.bitrate_bps,
            negotiated_width: self.video.negotiated_width,
            negotiated_height: self.video.negotiated_height,
            negotiated_fps: self.video.negotiated_fps,
            negotiated_bitrate_bps: self.video.negotiated_bitrate_bps,
            // Auto picks its card by H.264; another codec goes to the encoder the probe put first,
            // whichever card that is. A card picked by name does the work itself.
            encode_vendor_id: if encode.explicit || stream.codec == omni_types::RealtimeVideoCodec::H264 {
                encode.vendor_id
            } else {
                0
            },
            decode_vendor_id: 0,
            decode_software: false,
            screen_content: screen,
            max_datagram_bytes: self.negotiated_max_datagram,
        }
    }

    /// The decoder takes the format of the direction it decodes, which is the sender's.
    pub(super) fn receiver_config(&self, stream: &RealtimeVideoStreamV1) -> SessionConfig {
        let decode = device_selection::resolve(
            MediaDirection::Decode,
            self.preferences.decode_device_key.as_deref(),
            &self.facts.probe.video_devices,
            false,
        );
        let width = clamp(stream.width, 2, MAX_VIDEO_SIDE);
        let height = clamp(stream.height, 2, MAX_VIDEO_SIDE);
        let fps = clamp(stream.fps, 1, 60);
        let bitrate = clamp(stream.target_bitrate_bps, 256_000, 20_000_000);
        SessionConfig {
            role: SessionRole::Receiver,
            codec: video_codec(stream.codec),
            width,
            height,
            fps,
            bitrate_bps: bitrate,
            negotiated_width: width,
            negotiated_height: height,
            negotiated_fps: fps,
            negotiated_bitrate_bps: bitrate,
            encode_vendor_id: 0,
            decode_vendor_id: decode.vendor_id,
            decode_software: decode.use_software,
            screen_content: false,
            max_datagram_bytes: self.negotiated_max_datagram,
        }
    }
}

fn session_label(config: &SessionConfig, role: &str) -> String {
    format!(
        "native/libwebrtc {} {role} {}x{}@{} {}kbps negotiated={}x{}@{} {}kbps",
        config.codec.name(),
        config.width,
        config.height,
        config.fps,
        config.bitrate_bps / 1000,
        config.negotiated_width,
        config.negotiated_height,
        config.negotiated_fps,
        config.negotiated_bitrate_bps / 1000
    )
}

impl Inner {
    pub(super) fn retire_timeout(&self) -> Duration {
        Duration::from_millis(self.timings.retire_gate_ms)
    }

    /// Let a sender go: no new pushes, wait for one in flight, then drop our reference (the
    /// session goes with the last lease). Never under the state lock.
    fn retire_sender(&self, sender: Option<Arc<SessionCell>>) {
        if let Some(sender) = sender {
            // A wait the call's end cuts short: stop joins this thread.
            sender.retire(self.retire_timeout(), &|| self.is_stopping());
        }
    }

    fn destroy_capture(&self, capture: Option<CaptureId>) {
        if let Some(capture) = capture {
            self.engine.capture_destroy(capture);
        }
    }

    /// Our passport out; the negotiation as it stands after it.
    pub(super) fn publish(&self) -> Result<RealtimeMediaNegotiationSnapshot, String> {
        let capabilities = {
            let state = self.lock();
            let intent = CallIntent {
                camera_not_needed: state.intent.camera_not_needed,
                screen_share: state.intent.screen_requested,
                screen_share_resolution: state.intent.screen_resolution,
            };
            build_local_capabilities(
                &self.dialog_key,
                &state.preferences,
                &state.facts,
                &intent,
                &state.codec_health,
                self.clock.unix_ms(),
            )
        };
        let summary = passport_summary(&capabilities);
        let codecs = capabilities.codecs.len();
        let snapshot = self.link.publish_capabilities(capabilities)?;
        {
            let mut state = self.lock();
            state.diag.passport = summary;
            state.diag.negotiation = negotiation_diagnostics(&snapshot);
        }
        self.link.trace(
            "media/capabilities",
            &format!(
                "dialog={} published codecs={codecs} -> status={:?} selected={} remote_caps={} note={}",
                self.dialog_key,
                snapshot.status,
                if snapshot.selected.is_some() { "yes" } else { "none" },
                if snapshot.remote_capabilities.is_some() { "yes" } else { "none" },
                snapshot.diagnostic.as_deref().unwrap_or_default()
            ),
        );
        self.changed();
        Ok(snapshot)
    }

    /// A publish whose failure reads as "not published" instead of an error (the passive paths).
    pub(super) fn publish_or_idle(&self) -> RealtimeMediaNegotiationSnapshot {
        self.publish().unwrap_or_else(|error| {
            self.link.trace(
                "media/capabilities",
                &format!("dialog={} publish failed: {error}", self.dialog_key),
            );
            RealtimeMediaNegotiationSnapshot {
                dialog_key: self.dialog_key.clone(),
                status: RealtimeMediaNegotiationStatus::Idle,
                local_capabilities: None,
                remote_capabilities: None,
                selected: None,
                send_video: None,
                receive_video: None,
                diagnostic: Some("local capabilities were not published".to_string()),
                updated_at_unix_ms: self.clock.unix_ms(),
            }
        })
    }

    /// Publish, then wait for the peer's capabilities (worker only: it sleeps).
    fn ensure_negotiated_blocking(&self) -> Option<LocalSelection> {
        let snapshot = match self.publish() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.record_error(format!("Publishing capabilities failed: {error}"));
                return None;
            }
        };
        if let Some(selection) = local_selection(&snapshot) {
            return Some(selection);
        }
        let deadline = self.clock.now_ms() + self.timings.negotiation_wait_ms;
        while self.clock.now_ms() < deadline {
            if self.is_stopping() {
                return None;
            }
            self.clock
                .sleep_ms(self.timings.negotiation_poll_ms.max(1) as u64);
            match self.link.negotiation() {
                Ok(snapshot) => {
                    if let Some(selection) = local_selection(&snapshot) {
                        return Some(selection);
                    }
                }
                Err(error) => {
                    self.record_error(format!("Video negotiation failed: {error}"));
                    return None;
                }
            }
        }
        // Once the peer's capabilities arrive there is always a session (audio-only at worst):
        // the only way here is a peer that never announced itself.
        self.record_error(
            "Media negotiation timed out while waiting for remote capabilities.".to_string(),
        );
        None
    }

    pub(super) fn run_job(self: &Arc<Self>, job: Job) {
        match job {
            Job::StartSender(selection) => {
                // The monitor sees the very selection the start just committed and may queue a
                // reconfigure for it: the loser does nothing instead of rebuilding the winner's.
                if !self.is_sender_up_for(&selection) {
                    self.start_sender_reporting(&selection, "Media start failed");
                }
            }
            Job::Reconfigure {
                selection,
                skip_if_live,
                from_monitor,
            } => {
                self.reconfigure(&selection, skip_if_live);
                if from_monitor {
                    self.monitor_job_done();
                }
            }
            Job::Reannounce { from_monitor } => {
                self.reannounce();
                if from_monitor {
                    self.monitor_job_done();
                }
            }
            Job::SourceChanged => self.reconfigure_after_source_change(),
            Job::Republish => self.republish(),
            Job::ReopenMicrophone => self.reopen_microphone(),
            Job::ShareSound => self.apply_share_sound(),
            Job::EnsurePlayback => {
                self.ensure_playback();
                self.lock().playback_job_posted = false;
            }
        }
    }

    pub(super) fn monitor_job_done(&self) {
        let mut state = self.lock();
        state.monitor_jobs = state.monitor_jobs.saturating_sub(1);
    }

    fn start_sender_reporting(self: &Arc<Self>, selection: &LocalSelection, what: &str) {
        match self.start_sender(selection) {
            Ok(()) | Err(SenderError::Cancelled) => {}
            Err(SenderError::Failed(error)) => {
                // Deliberately unlike the shell: a failed (re)build forgets the selection it was
                // for, so the monitor tries again instead of leaving the call without a
                // microphone for good — after a pause that doubles up to REBUILD_RETRY_MAX_MS,
                // since each try opens and closes the microphone.
                let signature = selection_signature(selection);
                let now = self.clock.now_ms();
                {
                    let mut state = self.lock();
                    state.active_selection_signature = None;
                    if state.rebuild_failed_signature.as_deref() != Some(signature.as_str()) {
                        state.rebuild_retry_delay_ms = self.timings.monitor_ms.max(1);
                    }
                    let delay = state.rebuild_retry_delay_ms;
                    state.rebuild_retry_at_ms = now + delay;
                    state.rebuild_retry_delay_ms = (delay * 2).min(REBUILD_RETRY_MAX_MS);
                    state.rebuild_failed_signature = Some(signature);
                }
                self.record_error(format!("{what}: {error}"));
            }
        }
    }

    /// Is the sender already running exactly this selection? The capture is part of the answer:
    /// the signature alone is set at the very end of a start, and a torn-down sender leaves it.
    pub(super) fn is_sender_up_for(&self, selection: &LocalSelection) -> bool {
        let signature = selection_signature(selection);
        let state = self.lock();
        state.capture.is_some() && state.active_selection_signature.as_deref() == Some(&signature)
    }

    /// Bring the sender up for a selection: microphone FIRST (on an audio-first call it is the
    /// whole call; building it after the decoder made "we can be heard" wait on ~0.7 s of setup
    /// that only matters for seeing the peer), then the speaker and the receiver's format, then
    /// the video sender.
    pub(super) fn start_sender(
        self: &Arc<Self>,
        selection: &LocalSelection,
    ) -> Result<(), SenderError> {
        let started_at = self.clock.now_ms();
        let (hub, router, capture_source, sender_config) = {
            let mut state = self.lock();
            if state.stopping {
                return Err(SenderError::Cancelled);
            }
            state.apply_negotiated_selection(selection, self);
            let capture_source = state.intent.capture_source();
            // No video in the session, or no direction from us: nothing to encode; the receive
            // side and audio come up all the same.
            let sender_config = selection
                .selection
                .video
                .as_ref()
                .and(selection.send.as_ref())
                .map(|stream| state.sender_config(stream));
            (
                state.hub.clone(),
                state.router,
                capture_source,
                sender_config,
            )
        };
        let (Some(hub), Some(router)) = (hub, router) else {
            return Err(SenderError::Cancelled);
        };

        // The microphone or the computer's sound. Failure is soft: the call goes on and the diagnostic says why.
        let (capture, audio_diag) = match capture_source {
            None => (None, "audio=off: remote-control session".to_string()),
            Some((json, opened)) => match hub.with(|hub| self.engine.capture_create(hub, &json)) {
                Ok(capture) => (Some(capture), opened),
                Err(error) => (None, format!("audio=unavailable: {error}")),
            },
        };
        let audio_up_at = self.clock.now_ms();
        if self.ensure_receiver_for_selection(selection) {
            self.ensure_playback();
        }
        let receiver_up_at = self.clock.now_ms();

        let (sender, codec_diag) = match &sender_config {
            None => (None, "video=none (audio-only session)".to_string()),
            Some(config) => {
                match hub.with(|hub| self.engine.session_create(hub, &config.to_json())) {
                    Ok(id) => {
                        let cell = SessionCell::new(
                            self.engine.clone(),
                            self.clock.clone(),
                            id,
                            CellRole::Sender,
                        );
                        let _ = cell.call(|engine, id| engine.session_request_keyframe(id));
                        (Some(cell), session_label(config, "sender"))
                    }
                    Err(error) => {
                        self.destroy_capture(capture);
                        return Err(SenderError::Failed(format!(
                            "Native WebRTC {} sender session is unavailable: {error}",
                            config.codec.name()
                        )));
                    }
                }
            }
        };
        let (source_label, profile) = {
            let state = self.lock();
            let source = if selection.selection.video.is_none() {
                "none"
            } else if state.intent.screen_requested {
                "screen"
            } else if state.intent.camera_requested {
                "camera"
            } else {
                "off"
            };
            (
                source,
                format!(
                    "{}x{}@{}",
                    state.video.capture_width, state.video.capture_height, state.video.fps
                ),
            )
        };
        self.link.trace(
            "media/start-stage",
            &format!(
                "audio_capture={}ms receiver={}ms encoder={}ms",
                audio_up_at - started_at,
                receiver_up_at - audio_up_at,
                self.clock.now_ms() - receiver_up_at
            ),
        );
        // The microphone opening must be provable after the fact: inside a call and nowhere else.
        self.link.trace(
            "media/sender-up",
            &format!(
                "dialog={} video={} source={source_label} profile={profile} {audio_diag}",
                self.dialog_key,
                if selection.selection.video.is_some() {
                    "yes"
                } else {
                    "none"
                }
            ),
        );

        // Packets out. A sink that would not attach is a build that failed: the object is not
        // committed and goes right here.
        let sink = self.link.packet_sink();
        if let Some(cell) = &sender {
            if let Err(error) = cell.attach_sink(sink) {
                drop(sender);
                self.destroy_capture(capture);
                return Err(SenderError::Failed(
                    self.build_failed("sender packet sink", &error.to_string()),
                ));
            }
        }
        let mut capture = capture;
        let mut audio_diag = audio_diag;
        if let Some(id) = capture {
            if let Err(error) = self.engine.capture_set_packet_sink(id, Some(sink)) {
                // Soft, as a microphone that would not open: the call goes on without it.
                let reason = self.build_failed("microphone packet sink", &error.to_string());
                self.destroy_capture(capture.take());
                audio_diag = format!("audio=unavailable: {reason}");
            }
        }

        // The swap, under the ops lock (the router's calls) but not the state lock. The previous
        // objects are destroyed AFTER it: the capture joins its worker thread and the encoder
        // tears down its codec, and doing that under a lock stalled every other media path for
        // seconds on the answer path.
        let mut microphone_closed = false;
        let mut closed_capture = None;
        let swapped = {
            let _ops = self.ops();
            let current = {
                let state = self.lock();
                (!state.stopping && state.router == Some(router))
                    .then_some((state.intent.muted, state.capture))
            };
            match current {
                None => Err((SenderError::Cancelled, capture.take(), None)),
                Some((muted, previous_capture)) => {
                    // Muted before it is routed. A microphone that cannot be muted while the
                    // person asked for "muted" is never routed at all (fail closed).
                    if let Some(id) = capture {
                        if let Err(error) = self.engine.capture_set_muted(id, muted) {
                            if muted {
                                let reason =
                                    self.build_failed("microphone mute", &error.to_string());
                                // Destroyed below, off the ops lock (it joins a thread).
                                closed_capture = capture.take();
                                audio_diag = format!("audio=closed: {reason}");
                                microphone_closed = true;
                            }
                        }
                    }
                    self.swap_sender(router, &sender, capture, previous_capture, selection)
                        .map(|previous| (previous, codec_diag, audio_diag))
                }
            }
        };
        self.destroy_capture(closed_capture);
        let (previous_sender, previous_captures) = match swapped {
            Ok(((previous_sender, previous_captures), codec_diag, audio_diag)) => {
                let mut state = self.lock();
                // A stop that came in after the swap took what we built; it tears it down.
                if !state.stopping {
                    state.diag.codec = codec_diag;
                    state.diag.audio_capture = audio_diag;
                    // The video source, then the commit. Audio-first: the camera is an explicit
                    // opt-in.
                    self.commit_sender(&mut state, selection, sender.is_some());
                    if microphone_closed {
                        state.degrade = Some(DegradeKey::MicrophoneClosed);
                        state.microphone_closed = true;
                    }
                }
                (previous_sender, previous_captures)
            }
            Err((error, destroy, displaced)) => {
                drop(sender);
                self.destroy_capture(destroy);
                self.destroy_capture(displaced);
                return Err(error);
            }
        };
        drop(sender);
        self.retire_sender(previous_sender);
        for capture in previous_captures {
            self.engine.capture_destroy(capture);
        }
        if self.is_stopping() {
            return Err(SenderError::Cancelled);
        }
        self.changed();
        Ok(())
    }

    /// The router first, then the state. Under the ops lock, outside the state lock. On success
    /// the previous sender and microphone, to let go; on failure the error, what to destroy, and a
    /// microphone the call no longer holds.
    #[allow(clippy::type_complexity)]
    fn swap_sender(
        &self,
        router: RouterId,
        sender: &Option<Arc<SessionCell>>,
        capture: Option<CaptureId>,
        previous_capture: Option<CaptureId>,
        selection: &LocalSelection,
    ) -> Result<
        (Option<Arc<SessionCell>>, Vec<CaptureId>),
        (SenderError, Option<CaptureId>, Option<CaptureId>),
    > {
        // Either can refuse its handle (a Call that could not make its stream); a refusal leaves
        // the router as it was.
        if let Err(error) = self.engine.router_set_audio_capture(router, capture) {
            return Err((
                SenderError::Failed(format!("router took no microphone: {error}")),
                capture,
                None,
            ));
        }
        if let Err(error) = self
            .engine
            .router_set_sender(router, sender.as_ref().map(|cell| cell.id()))
        {
            let failed = SenderError::Failed(format!("router refused the sender: {error}"));
            // Back to the microphone that stays; this must not hide the sender's error.
            return match self
                .engine
                .router_set_audio_capture(router, previous_capture)
            {
                Ok(()) => Err((failed, capture, None)),
                Err(restore) => {
                    // The router kept the new microphone: it is the call's now, and the old one
                    // (no longer routed) goes.
                    let mut state = self.lock();
                    let displaced = std::mem::replace(&mut state.capture, capture);
                    state.diag.last_error = format!("Audio capture restore failed: {restore}");
                    Err((failed, None, displaced))
                }
            };
        }
        let mut state = self.lock();
        let previous_sender = std::mem::replace(&mut state.sender, sender.clone());
        let previous_capture = std::mem::replace(&mut state.capture, capture);
        if capture.is_some() {
            state.microphone_closed = false;
        }
        // The router's microphone was just replaced: those it would not let go of before are off
        // it now; the caller closes them with the previous one.
        let stranded = std::mem::take(&mut state.stranded_captures);
        state.sender_epoch += 1;
        if let Some(stream) = &selection.send {
            state.send_codec = Some(stream.codec);
        }
        state.diag.native = "native_sender=starting".to_string();
        let mut previous_captures = stranded;
        previous_captures.extend(previous_capture);
        Ok((previous_sender, previous_captures))
    }

    /// A build that failed after its object was made: traced, and the reason returned.
    fn build_failed(&self, what: &str, error: &str) -> String {
        let reason = format!("{what} failed: {error}");
        self.link.trace(
            "media/build-failed",
            &format!("dialog={} {reason}", self.dialog_key),
        );
        reason
    }

    /// The router would not let a session go: it may still deliver into it, so the session is
    /// given up (never destroyed), as a stuck one is.
    pub(super) fn detach_refused(&self, what: &str, cell: Option<&Arc<SessionCell>>, error: &str) {
        if let Some(cell) = cell {
            cell.abandon();
        }
        self.link.trace(
            "media/detach-refused",
            &format!(
                "dialog={} {what} abandoned={} error={error}",
                self.dialog_key,
                cell.is_some()
            ),
        );
    }

    fn detach_sender(&self, router: RouterId, cell: Option<&Arc<SessionCell>>) {
        if let Err(error) = self.engine.router_set_sender(router, None) {
            self.detach_refused("sender", cell, &error.to_string());
        }
    }

    pub(super) fn detach_receiver(&self, router: RouterId, cell: Option<&Arc<SessionCell>>) {
        if let Err(error) = self.engine.router_set_receiver(router, None) {
            self.detach_refused("receiver", cell, &error.to_string());
        }
    }

    pub(super) fn set_playback_volume(&self, volume: f32) {
        let volume = if volume.is_nan() {
            1.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        // Under the ops lock with ensure_playback: a speaker being routed now takes this volume or
        // is already in the state.
        let _ops = self.ops();
        let playback = {
            let mut state = self.lock();
            state.intent.playback_volume = Some(volume);
            state.playback
        };
        if let Some(playback) = playback {
            self.apply_playback_volume(playback, volume);
        }
    }

    fn apply_playback_volume(&self, playback: PlaybackId, volume: f32) {
        if let Err(error) = self.engine.playback_set_volume(playback, volume) {
            self.link.trace(
                "media/volume",
                &format!("dialog={} volume={volume} failed: {error}", self.dialog_key),
            );
        }
    }

    /// Mute or unmute; the state follows only what the microphone did.
    pub(super) fn set_muted(&self, muted: bool) {
        let mut reopen = false;
        let closed = {
            let _ops = self.ops();
            let (router, capture) = {
                let mut state = self.lock();
                // Any later choice overrides an unmute still waiting for its microphone.
                state.microphone_reopen_wanted = false;
                if !muted && state.capture.is_none() && state.microphone_closed {
                    // The microphone was closed by a mute that failed: unmuting opens a new one
                    // (on the worker). The snapshot says "muted" until it is open.
                    state.microphone_reopen_wanted = true;
                    reopen = true;
                }
                (state.router, state.capture)
            };
            let result = match capture {
                Some(capture) => self.engine.capture_set_muted(capture, muted),
                None => Ok(()),
            };
            match result {
                Ok(()) => {
                    if !reopen {
                        self.lock().intent.muted = muted;
                    }
                    None
                }
                // Unmuting failed: it stays muted, which the snapshot already says.
                Err(error) if !muted => {
                    self.link.trace(
                        "media/mute",
                        &format!("dialog={} unmute failed: {error}", self.dialog_key),
                    );
                    None
                }
                Err(error) => {
                    // Muting failed: close the microphone rather than leave it sending.
                    let reason = self.build_failed("microphone mute", &error.to_string());
                    let routed_off = match router {
                        Some(router) => self.engine.router_set_audio_capture(router, None),
                        None => Ok(()),
                    };
                    let mut state = self.lock();
                    state.intent.muted = true;
                    state.capture = None;
                    state.microphone_closed = true;
                    state.degrade = Some(DegradeKey::MicrophoneClosed);
                    state.diag.audio_capture = format!("audio=closed: {reason}");
                    match routed_off {
                        Ok(()) => capture,
                        Err(error) => {
                            // Still routed: it cannot be destroyed under the router. Its packets
                            // are cut off and it is kept, to be closed once the router lets go
                            // (the next microphone routed, or the call's end).
                            state.stranded_captures.extend(capture);
                            drop(state);
                            if let Some(capture) = capture {
                                let _ = self.engine.capture_set_packet_sink(capture, None);
                            }
                            self.link.trace(
                                "media/detach-refused",
                                &format!(
                                    "dialog={} microphone kept until the router lets go error={error}",
                                    self.dialog_key
                                ),
                            );
                            None
                        }
                    }
                }
            }
        };
        // Destroying a microphone joins its thread: never under the ops lock.
        self.destroy_capture(closed);
        if reopen {
            self.post(Job::ReopenMicrophone);
        }
        self.changed();
    }

    /// Open a new microphone after one closed by a failed mute, for the unmute that asked for it.
    /// On any failure the call stays muted, with `MicrophoneClosed` and the reason in the
    /// diagnostics.
    pub(super) fn reopen_microphone(&self) {
        let prepared = {
            let state = self.lock();
            if state.stopping || !state.microphone_reopen_wanted || state.capture.is_some() {
                None
            } else {
                state
                    .router
                    .zip(state.hub.clone())
                    .zip(state.intent.capture_source())
            }
        };
        let Some(((router, hub), (json, opened))) = prepared else {
            return;
        };
        let capture = match hub.with(|hub| self.engine.capture_create(hub, &json)) {
            Ok(capture) => capture,
            Err(error) => return self.reopen_failed(&error.to_string()),
        };
        if let Err(error) = self
            .engine
            .capture_set_packet_sink(capture, Some(self.link.packet_sink()))
        {
            self.engine.capture_destroy(capture);
            return self.reopen_failed(&format!("packet sink: {error}"));
        }
        let (discard, failure, stranded) = {
            let _ops = self.ops();
            let current = {
                let state = self.lock();
                !state.stopping
                    && state.router == Some(router)
                    && state.microphone_reopen_wanted
                    && state.capture.is_none()
            };
            if !current {
                (Some(capture), None, Vec::new())
            } else if let Err(error) = self.engine.capture_set_muted(capture, false) {
                (Some(capture), Some(format!("unmute: {error}")), Vec::new())
            } else if let Err(error) = self.engine.router_set_audio_capture(router, Some(capture)) {
                (Some(capture), Some(format!("router: {error}")), Vec::new())
            } else {
                let mut state = self.lock();
                state.capture = Some(capture);
                state.intent.muted = false;
                state.microphone_closed = false;
                state.microphone_reopen_wanted = false;
                if state.degrade == Some(DegradeKey::MicrophoneClosed) {
                    state.degrade = None;
                }
                state.diag.audio_capture = opened;
                // The router took the new one: the old ones are no longer on it.
                (None, None, std::mem::take(&mut state.stranded_captures))
            }
        };
        self.destroy_capture(discard);
        for capture in stranded {
            self.engine.capture_destroy(capture);
        }
        match failure {
            Some(reason) => self.reopen_failed(&reason),
            None => self.changed(),
        }
    }

    fn reopen_failed(&self, error: &str) {
        let reason = self.build_failed("microphone reopen", error);
        {
            let mut state = self.lock();
            state.microphone_reopen_wanted = false;
            state.diag.audio_capture = format!("audio=closed: {reason}");
            state.diag.last_error = reason;
        }
        self.changed();
    }

    /// Which source the shell should run for the new sender, and the selection it now runs.
    fn commit_sender(&self, state: &mut State, selection: &LocalSelection, has_sender: bool) {
        let kind = if !has_sender {
            // Audio-only session: nothing to feed frames into. Opening the camera would light the
            // privacy LED for a stream nobody can receive.
            state.intent.screen_requested = false;
            None
        } else if state.intent.screen_requested {
            Some(VideoSourceKind::Screen)
        } else if state.intent.camera_requested {
            Some(VideoSourceKind::Camera)
        } else {
            None
        };
        state.source_generation += 1;
        state.wanted_source = kind.map(|kind| {
            let (width, height) = match (kind, state.intent.screen_resolution) {
                (VideoSourceKind::Screen, Some(screen)) => (screen.width, screen.height),
                _ => (state.video.capture_width, state.video.capture_height),
            };
            VideoSourceRequest {
                kind,
                width,
                height,
                fps: state.video.fps,
                pixel_format: state.pixel_format,
                generation: state.source_generation,
            }
        });
        state.local_video_active = false;
        state.degrade = None;
        state.diag.last_error.clear();
        state.diag.native = if kind.is_some() {
            "native_sender=awaiting_source".to_string()
        } else {
            "native_sender=audio_only".to_string()
        };
        state.active_selection_signature = Some(selection_signature(selection));
        state.active_local_selection = Some(selection.clone());
        state.rebuild_failed_signature = None;
        state.rebuild_retry_delay_ms = self.timings.monitor_ms.max(1);
        self.send_control.set_target(
            state.video.capture_width,
            state.video.capture_height,
            state.video.fps,
        );
        self.send_control.set_source(kind.is_some(), 0);
    }

    pub(super) fn video_source_started(&self, generation: u64, declared_fps: Option<u32>) {
        {
            let mut state = self.lock();
            if state.wanted_source.map(|source| source.generation) != Some(generation) {
                return;
            }
            state.local_video_active = true;
            state.diag.native = "native_sender=ready".to_string();
            state.diag.capture = "running".to_string();
        }
        self.send_control
            .set_source(true, declared_fps.unwrap_or(0));
        self.check_share_sound();
        self.changed();
    }

    /// The camera (busy, unplugged, denied) or the share would not open: the call goes on with
    /// sound instead of dropping. With no microphone either, the shell's start failed outright and
    /// took the sender with it; that is kept.
    pub(super) fn video_source_failed(&self, generation: u64, reason: &str) {
        let ops = self.ops();
        let (torn_down, router) = {
            let mut state = self.lock();
            let Some(source) = state
                .wanted_source
                .filter(|source| source.generation == generation)
            else {
                return;
            };
            state.wanted_source = None;
            state.local_video_active = false;
            if state.capture.is_some() {
                let (key, label) = match source.kind {
                    VideoSourceKind::Screen => {
                        state.intent.screen_requested = false;
                        (
                            DegradeKey::ScreenShareUnavailable,
                            "screen_share_unavailable",
                        )
                    }
                    VideoSourceKind::Camera => {
                        state.intent.camera_requested = false;
                        (DegradeKey::CameraUnavailable, "camera_unavailable")
                    }
                };
                state.degrade = Some(key);
                state.diag.capture = format!("{label}: {reason}");
                state.diag.native = "native_sender=audio_only(camera_unavailable)".to_string();
                state.diag.last_error = format!("{label}: {reason}");
                (None, None)
            } else {
                let sender = state.sender.take();
                state.sender_epoch += 1;
                state.diag.native = "none".to_string();
                state.diag.last_error = format!("video source failed: {reason}");
                let router = sender.as_ref().and(state.router);
                (sender, router)
            }
        };
        if let Some(router) = router {
            self.detach_sender(router, torn_down.as_ref());
        }
        drop(ops);
        self.send_control.set_source(false, 0);
        self.retire_sender(torn_down);
        self.check_share_sound();
        self.changed();
    }

    /// The format, not the bitrates, decides the decoder: a decoder decodes whatever rate arrives,
    /// and rebuilding it for a new ceiling cost ~0.9 s plus a keyframe (live). A changed format
    /// drops the receiver; the next inbound video packet builds a matching one. True when the call
    /// has no speaker yet: the caller builds it (the worker) or asks the worker to (the loop).
    pub(super) fn ensure_receiver_for_selection(
        self: &Arc<Self>,
        selection: &LocalSelection,
    ) -> bool {
        let signature = format_signature(selection);
        let ops = self.ops();
        let (router, stale, format_changed, needs_playback) = {
            let mut state = self.lock();
            let Some(router) = state.router.filter(|_| !state.stopping) else {
                return false;
            };
            // Remembered on every path: the receiver is built from it when video first arrives.
            state.last_receiver_selection = Some(selection.clone());
            if state.group.is_some() {
                // Each sender's receiver follows that sender's stream, not our own format.
                return state.playback.is_none();
            }
            let mut stale = None;
            let format_changed = state.active_receiver_signature.as_deref() != Some(&signature);
            if format_changed {
                stale = state.receiver.take();
                if stale.is_some() {
                    state.receiver_epoch += 1;
                }
                state.active_receiver_signature = Some(signature);
            }
            if selection.selection.video.is_none() {
                state.diag.native = "native_receiver=audio_only".to_string();
            } else if state.receiver.is_none() {
                state.diag.native = "native_receiver=awaiting_video".to_string();
            }
            (router, stale, format_changed, state.playback.is_none())
        };
        if format_changed {
            self.detach_receiver(router, stale.as_ref());
        }
        drop(ops);
        // Not here and not now: a draw may still be inside it.
        self.retire_receiver_off_thread(stale);
        needs_playback
    }

    /// The loop's half: the speaker is built on the worker, with a growing pause between tries.
    pub(super) fn request_playback(&self, now: i64) {
        {
            let mut state = self.lock();
            if state.stopping
                || state.playback.is_some()
                || state.playback_job_posted
                || now < state.playback_retry_at_ms
            {
                return;
            }
            state.playback_job_posted = true;
        }
        if !self.post(Job::EnsurePlayback) {
            self.lock().playback_job_posted = false;
        }
    }

    /// The speaker, EAGERLY: it is what makes the call audible, and the peer talks the moment they
    /// answer. Soft failure: a call without a usable speaker still proceeds, and the monitor asks
    /// again after a pause that grows (the create blocks; once a second was a create per second
    /// on a machine with no speaker).
    pub(super) fn ensure_playback(&self) {
        let now = self.clock.now_ms();
        let prepared = {
            let state = self.lock();
            if state.stopping || state.playback.is_some() || now < state.playback_retry_at_ms {
                None
            } else {
                state.router.zip(state.hub.clone()).map(|(router, hub)| {
                    (
                        router,
                        hub,
                        match state.intent.sound {
                            CallSound::PlaysComputerSound => {
                                computer_sound_playback_config(state.intent.speaker_id.as_deref())
                            }
                            _ => playback_config(true, state.intent.speaker_id.as_deref()),
                        },
                        state.group.is_some(),
                    )
                })
            }
        };
        let Some((router, hub, config, group)) = prepared else {
            return;
        };
        // A group's speaker is on no Call: it plays the mix of the senders' own, and reports nothing.
        let created = if group {
            self.engine.playback_create(None, &config)
        } else {
            hub.with(|hub| self.engine.playback_create(Some(hub), &config))
        };
        let playback = match created {
            Ok(playback) => playback,
            Err(error) => {
                self.playback_failed(format!("audio_recv=unavailable: {error}"));
                return;
            }
        };
        // Its receiver reports go out the way the microphone's audio does.
        let sink = (!group).then(|| self.link.packet_sink());
        if let Err(error) = sink.map_or(Ok(()), |sink| {
            self.engine.playback_set_packet_sink(playback, Some(sink))
        }) {
            let reason = self.build_failed("speaker packet sink", &error.to_string());
            self.engine.playback_destroy(playback);
            self.playback_failed(format!("audio_recv=unavailable: {reason}"));
            return;
        }
        let discarded = {
            let _ops = self.ops();
            let (current, (volume, share_volume)) = {
                let state = self.lock();
                (
                    !state.stopping && state.router == Some(router) && state.playback.is_none(),
                    (state.intent.playback_volume, state.intent.share_volume),
                )
            };
            if !current {
                Some(playback)
            } else {
                if let Some(volume) = volume {
                    self.apply_playback_volume(playback, volume);
                }
                if let Some(volume) = share_volume.filter(|_| !group) {
                    self.apply_share_volume(playback, volume);
                }
                match self
                    .engine
                    .router_set_audio_playback(router, Some(playback))
                {
                    Ok(()) => {
                        let mut state = self.lock();
                        state.playback = Some(playback);
                        state.diag.audio_playback = "audio_recv=ready".to_string();
                        state.playback_retry_delay_ms = self.timings.monitor_ms.max(1);
                        None
                    }
                    Err(error) => {
                        // The Call could not make its receive stream: no sound in.
                        self.playback_failed(format!("audio_recv=unavailable: {error}"));
                        Some(playback)
                    }
                }
            }
        };
        if let Some(playback) = discarded {
            self.engine.playback_destroy(playback);
        }
        self.changed();
    }

    fn playback_failed(&self, diagnostic: String) {
        let now = self.clock.now_ms();
        {
            let mut state = self.lock();
            state.diag.audio_playback = diagnostic;
            let delay = state.playback_retry_delay_ms;
            state.playback_retry_at_ms = now + delay;
            state.playback_retry_delay_ms = (delay * 2).min(PLAYBACK_RETRY_MAX_MS);
        }
        self.changed();
    }

    fn retire_receiver_off_thread(self: &Arc<Self>, receiver: Option<Arc<SessionCell>>) {
        let Some(receiver) = receiver else {
            return;
        };
        let timeout = self.retire_timeout();
        let inner = self.clone();
        let handle = std::thread::Builder::new()
            .name("omni-call-media-retire".to_string())
            .spawn(move || {
                mark_conductor_thread();
                // Stop joins this thread: the call's end cuts the wait short.
                receiver.retire(timeout, &|| inner.is_stopping());
            })
            .expect("spawn a receiver retirement");
        let mut state = self.lock();
        // Those done are let go as new ones come: a long call changes format many times.
        state.retiring.retain(|handle| !handle.is_finished());
        state.retiring.push(handle);
    }

    /// The peer just sent video and there is no decoder: build one, off the loop thread. Building
    /// it at call start put ~0.75 s between "answered" and "heard" for a decoder that, on an
    /// audio-first call, has nothing to decode. The packets that arrive meanwhile are dropped; the
    /// new decoder asks the peer for a keyframe as it starts (docs/decisions/keyframes-on-demand.md).
    pub(super) fn ensure_video_receiver_for_inbound(self: &Arc<Self>) {
        let mut state = self.lock();
        if state.stopping
            || state.receiver.is_some()
            || state
                .receiver_build
                .as_ref()
                .is_some_and(|build| !build.finished.load(Ordering::Acquire))
        {
            return;
        }
        let Some(selection) = state.last_receiver_selection.clone() else {
            return;
        };
        let (Some(_video), Some(stream)) = (&selection.selection.video, &selection.receive) else {
            return;
        };
        let (Some(router), Some(hub)) = (state.router, state.hub.clone()) else {
            return;
        };
        let signature = state.active_receiver_signature.clone();
        let config = state.receiver_config(stream);
        let stopped = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let inner = self.clone();
        let (build_stopped, build_finished) = (stopped.clone(), finished.clone());
        let handle = std::thread::Builder::new()
            .name("omni-call-media-receiver".to_string())
            .spawn(move || {
                mark_conductor_thread();
                inner.build_receiver(&hub, router, signature, &config, &build_stopped);
                build_finished.store(true, Ordering::Release);
            })
            .expect("spawn a receiver build");
        // A finished earlier build is simply replaced (its thread is done).
        state.receiver_build = Some(ReceiverBuild {
            stopped,
            finished,
            handle: Some(handle),
        });
    }

    fn build_receiver(
        &self,
        hub: &super::HubCell,
        router: crate::engine::RouterId,
        signature: Option<String>,
        config: &SessionConfig,
        stopped: &AtomicBool,
    ) {
        let id: SessionId = match hub.with(|hub| self.engine.session_create(hub, &config.to_json()))
        {
            Ok(id) => id,
            Err(error) => {
                self.record_error(format!("Native video receiver setup failed: {error}"));
                return;
            }
        };
        let cell = SessionCell::new(
            self.engine.clone(),
            self.clock.clone(),
            id,
            CellRole::Receiver,
        );
        // Its RTCP goes out the way the sender's RTP does; without it the receiver is no use.
        if let Err(error) = cell.attach_sink(self.link.packet_sink()) {
            drop(cell);
            let reason = self.build_failed("receiver packet sink", &error.to_string());
            self.record_error(format!("Native video receiver setup failed: {reason}"));
            return;
        }
        let still_wanted = |state: &State| {
            !stopped.load(Ordering::Acquire)
                && !state.stopping
                && state.receiver.is_none()
                && state.router == Some(router)
                && state.active_receiver_signature == signature
        };
        let (discarded, error) = {
            let _ops = self.ops();
            if !still_wanted(&self.lock()) {
                (Some(cell), None)
            } else {
                match self.engine.router_set_receiver(router, Some(id)) {
                    Err(error) => (
                        Some(cell),
                        Some(format!("Native video receiver setup failed: {error}")),
                    ),
                    Ok(()) => {
                        let mut state = self.lock();
                        if still_wanted(&state) {
                            state.receiver = Some(cell);
                            state.receiver_epoch += 1;
                            state.diag.native = format!(
                                "native_receiver=ready; {}",
                                session_label(config, "receiver")
                            );
                            (None, None)
                        } else {
                            // A stop came in while the router took it: undo before letting go.
                            drop(state);
                            self.detach_receiver(router, Some(&cell));
                            (Some(cell), None)
                        }
                    }
                }
            }
        };
        drop(discarded);
        match error {
            Some(error) => self.record_error(error),
            None => self.changed(),
        }
    }

    /// Only our direction's bitrate CEILING changed (Settings → bitrate on either side): the live
    /// sender takes it as it is — no new capture, encoder or audio, so no gap and no keyframe.
    /// Rebuilding for it cost ~1 s without frames on both sides (live).
    fn try_change_ceiling_in_place(&self, selection: &LocalSelection) -> bool {
        let (sender, live) = {
            let state = self.lock();
            (state.sender.clone(), state.active_local_selection.clone())
        };
        let (Some(sender), Some(live)) = (sender, live) else {
            return false;
        };
        let (Some(current), Some(next)) = (&live.send, &selection.send) else {
            return false;
        };
        if next.target_bitrate_bps == current.target_bitrate_bps
            || format_signature(&live) != format_signature(selection)
        {
            return false;
        }
        let ceiling = clamp(next.target_bitrate_bps, 256_000, 20_000_000);
        // The shell threw on a refusal; here the caller rebuilds instead, as for any change the
        // live sender cannot take.
        let refused =
            match sender.call(|engine, id| engine.session_set_max_bitrate(id, ceiling as i32)) {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(error.to_string()),
            };
        if let Some(error) = refused {
            self.link.trace(
                "media/ceiling",
                &format!("in place refused ({error}); rebuilding"),
            );
            return false;
        }
        let abr = {
            let mut state = self.lock();
            state.video.negotiated_bitrate_bps = ceiling;
            // The native target dropped under a lowered ceiling at once; ours follows, or it reads
            // the old rate until ABR next changes (12 s in the live pass).
            state.video.bitrate_bps = state.video.bitrate_bps.min(ceiling);
            state.video.adaptive_bitrate_bps = state.video.adaptive_bitrate_bps.min(ceiling);
            state.active_send = selection.send.clone();
            state.active_receive = selection.receive.clone();
            state.active_selection_signature = Some(selection_signature(selection));
            state.active_local_selection = Some(selection.clone());
            state.video.bitrate_bps
        };
        drop(sender);
        self.link.trace(
            "media/ceiling",
            &format!(
                "in place {} -> {}kbps abr={}kbps",
                current.target_bitrate_bps / 1000,
                next.target_bitrate_bps / 1000,
                abr / 1000
            ),
        );
        self.changed();
        true
    }

    /// The sender and the microphone down (a rebuild follows). The capture stays set on the
    /// router until the next one replaces it, as in the shell. Destroying it while it is still set
    /// there is safe: the native router only checks the capture for null, it never calls into it.
    fn stop_local_sender(&self) {
        let ops = self.ops();
        let (sender, capture, router) = {
            let mut state = self.lock();
            let sender = state.sender.take();
            if sender.is_some() {
                state.sender_epoch += 1;
            }
            let router = state.router;
            let capture = state.capture.take();
            state.diag.audio_capture = "none".to_string();
            state.diag.native = if state.receiver.is_some() {
                "native_receiver=ready".to_string()
            } else {
                "none".to_string()
            };
            state.diag.capture = "none".to_string();
            state.local_video_active = false;
            state.wanted_source = None;
            (sender, capture, router)
        };
        if let Some(router) = router {
            self.detach_sender(router, sender.as_ref());
        }
        drop(ops);
        self.send_control.set_source(false, 0);
        self.retire_sender(sender);
        self.destroy_capture(capture);
    }

    /// A request queues behind the running one (the worker is serial). Each carries a different
    /// intent — which source to run — so dropping one lost an instruction: "share screen" pressed
    /// while the camera was opening left the flags saying "sharing" on a camera picture (live).
    fn reconfigure(self: &Arc<Self>, selection: &LocalSelection, skip_if_live: bool) {
        // Only the monitor skips a live selection: it decided from a snapshot read before it
        // queued, and the start may have stood this selection up meanwhile. Every other caller
        // keeps the selection and changes the SOURCE, so "already live" is when work is needed.
        if skip_if_live && self.is_sender_up_for(selection) {
            return;
        }
        if self.try_change_ceiling_in_place(selection) {
            return;
        }
        self.stop_local_sender();
        if self.is_stopping() {
            return;
        }
        self.start_sender_reporting(selection, "Video reconfiguration failed");
    }

    /// Our own new passport mid-call can change what we RECEIVE too: both directions follow it.
    /// Without this the receiver stayed on the old codec and dropped every packet of the new one
    /// (live: 942 packets in, 0 frames).
    fn adopt_republished(self: &Arc<Self>, selection: &LocalSelection) {
        {
            let mut state = self.lock();
            state.active_send = selection.send.clone();
            state.active_receive = selection.receive.clone();
        }
        if self.ensure_receiver_for_selection(selection) {
            self.ensure_playback();
        }
    }

    /// A new passport after a codec broke, as for a changed ceiling: both sides recompute the
    /// selection from it, and both directions are rebuilt for what comes back.
    fn reannounce(self: &Arc<Self>) {
        self.lock().active_selection_signature = None;
        let snapshot = self.publish_or_idle();
        // No selection: the monitor picks the peer's answer up when it lands.
        let Some(selection) = local_selection(&snapshot) else {
            return;
        };
        self.adopt_republished(&selection);
        self.reconfigure(&selection, false);
    }

    /// What we show changed (camera <-> screen), so may the best codec for our direction (AV1's
    /// screen tools): announce again; the peer rebuilds its decoder on the new signature.
    fn reconfigure_after_source_change(self: &Arc<Self>) {
        let Some(current) = self.lock().active_local_selection.clone() else {
            self.changed();
            return;
        };
        let snapshot = self.publish_or_idle();
        let selection = local_selection(&snapshot).unwrap_or(current);
        self.adopt_republished(&selection);
        self.reconfigure(&selection, false);
        self.changed();
    }

    /// Settings changed: our passport out, the selection rebuilt from it, receiver and sender
    /// moved onto it. The negotiation is NOT cleared first: that erased the peer's capabilities
    /// too and the media gate then dropped everything the peer sent (live: 1500+ datagrams).
    fn republish(self: &Arc<Self>) {
        let snapshot = match self.publish() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.record_error(format!("Publishing capabilities failed: {error}"));
                return;
            }
        };
        let selection = match local_selection(&snapshot) {
            Some(selection) => selection,
            None => match self.ensure_negotiated_blocking() {
                Some(selection) => selection,
                None => return,
            },
        };
        self.adopt_republished(&selection);
        self.reconfigure(&selection, false);
    }
}
