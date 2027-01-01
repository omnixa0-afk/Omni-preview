//! The conductor's clocks, run in one pass by `drive`: router service, ABR and path state, the
//! start's negotiation wait, capability publish and the negotiation monitor with codec health.
//! Ported from `CallVideoService.ReceiveLoopAsync`/`ServiceMediaRouter`, `CallVideoService.Control`
//! (ABR + path), `MaintainPublishedLocalCapabilitiesAsync`, `EnsureNegotiatedMediaAsync`,
//! `MonitorNegotiatedMediaAsync` and `DetectBrokenVideoCodec`.

use super::selection::{
    local_selection, negotiation_diagnostics, selection_signature, LocalSelection,
};
use super::{CallSound, Inner, Job, Startup};
use crate::codec_health::{reported_hardware_fault, DecoderCounters, EncoderCounters};
use crate::passport::codec_name;
use omni_types::{RealtimeMediaNegotiationStatus, RealtimeVideoCodec};
use std::sync::Arc;

/// What a pass of the codec health asks for.
enum Judged {
    Fine,
    /// A codec was struck: the passport goes out without it.
    Reannounce,
    /// The H.264 encoder broke: a new sender for the same selection.
    RestartSender(LocalSelection),
}

/// The ABR's state as the shell printed it.
fn abr_state_text(state: u32) -> &'static str {
    match state {
        1 => "hold:congested_probe",
        2 => "hold:moderate_probe",
        3 => "down:local_processing",
        4 => "down:congested",
        5 => "down:moderate",
        6 => "up:stable",
        _ => "stable",
    }
}

/// The receiver's counts worth a line a second (the module's diagnostics keys).
const RECEIVE_TRACE_KEYS: [&str; 28] = [
    "call_packets_received",
    "call_packets_lost",
    "call_frames_decoded",
    "call_frames_dropped",
    "call_frames_to_sink",
    "call_frames_presented",
    // Shown frames lost before the 60 Hz tick: replaced by a newer one, or arrived right behind one.
    "call_frames_replaced",
    "call_frames_close",
    "call_render_failures",
    "call_freezes",
    "call_nacks_sent",
    "call_plis_sent",
    "call_rtt_ms",
    "call_video_delay_ms",
    "call_jitter_buffer_ms",
    "call_decode_ms",
    "call_packet_to_sink_us",
    "call_packet_to_sink_frames",
    "call_sync_offset_ms",
    // From capture on the other computer to this one's screen and speaker; their difference is how
    // far the sound is from the picture.
    "call_picture_age_ms",
    "call_sound_age_ms",
    "call_share_sound_age_ms",
    "call_decoder",
    // The hardware decoder: how often it did not come back; inputs kept for a later output, pictures of
    // an earlier input, async MFT.
    "call_hw_decoder_hangs",
    "call_hw_buffered",
    "call_hw_late_outputs",
    "call_hw_superseded",
    "call_hw_async",
];

impl Inner {
    /// One pass of whatever is due on the conductor's clock.
    pub(super) fn drive(self: &Arc<Self>) {
        if self.is_stopping() {
            return;
        }
        let now = self.clock.now_ms();
        let (router_due, abr_due, publish_due, monitor_due) = {
            let mut state = self.lock();
            let schedule = &mut state.schedule;
            let router_due = now >= schedule.next_router;
            if router_due {
                schedule.next_router = now + self.timings.router_ms;
            }
            let abr_due = now >= schedule.next_abr;
            if abr_due {
                schedule.next_abr = now + self.timings.abr_ms;
            }
            let publish_due = schedule.next_publish.is_some_and(|at| now >= at);
            let monitor_due = now >= schedule.next_monitor;
            if monitor_due {
                schedule.next_monitor = now + self.timings.monitor_ms;
            }
            (router_due, abr_due, publish_due, monitor_due)
        };
        if router_due {
            self.service_router();
        }
        if abr_due {
            self.abr_tick(now);
        }
        self.startup_step(now);
        if publish_due {
            self.publish_tick(now);
        }
        if monitor_due {
            self.monitor_tick(now);
        }
    }

    /// Build what the router asked for: the video receiver once the peer's first video arrives.
    fn service_router(self: &Arc<Self>) {
        let Some(router) = self.lock().router else {
            return;
        };
        match self.engine.router_take_requests(router) {
            Ok(requests) => {
                if requests.video_receiver_wanted != 0 {
                    self.ensure_video_receiver_for_inbound();
                }
                self.want_group_senders(&requests);
            }
            Err(error) => self.record_error(format!("router requests failed: {error}")),
        }
    }

    /// The ABR tick. Feedback no longer rides this clock (it is real RTCP inside the module):
    /// the session decides, the conductor applies the decision to the frame size and records it.
    fn abr_tick(&self, now: i64) {
        self.follow_path_state(now);
        self.settle_path_state(now);
        let (feedback, sending) = {
            let state = self.lock();
            (
                state.rtcp_feedback,
                state.local_video_active || state.intent.screen_requested,
            )
        };
        if feedback {
            self.read_measured_path_rtt();
            // Nothing sent, no bitrate to give back.
            if sending {
                self.run_adaptive_bitrate();
            }
        }
        self.refresh_derived(now);
        self.report_group_level(now);
    }

    /// Tell the Call when the path goes down and comes back: down pauses sending and keeps the
    /// rate estimate through the gap, up resumes it (upstream's SignalChannelNetworkState).
    /// Unknown changes nothing (docs/decisions/media-on-a-flaky-path.md).
    fn follow_path_state(&self, now: i64) {
        let (hub, path_down) = {
            let state = self.lock();
            (state.hub.clone(), state.path_down)
        };
        let Some(hub) = hub else {
            return;
        };
        let Some(up) = self.link.path_answering() else {
            return;
        };
        // Recorded, not waited for: a create may hold the hub for ~0.9 s. A refusal is retried
        // every tick, and traced only when the outcome changes.
        let refused = hub.want_network(up).err();
        let was_refused = std::mem::replace(&mut self.lock().network_refused, refused.is_some());
        match refused {
            Some(error) if !was_refused => self
                .link
                .trace("media/network", &format!("set up={up} failed: {error}")),
            None if was_refused => self
                .link
                .trace("media/network", &format!("set up={up} no longer refused")),
            _ => {}
        }
        // Until the Call has it (hub busy, or it refused) the path state stays as it was, and the
        // next tick asks again.
        if hub.network_applied() != Some(up) || !up == path_down {
            return;
        }
        let (keyframe_sender, lasted) = {
            let mut state = self.lock();
            state.path_down = !up;
            let lasted = now - std::mem::replace(&mut state.path_changed_ms, now);
            if !up {
                (None, 0)
            } else {
                let video_on = state.local_video_active || state.intent.screen_requested;
                let keyframe = lasted >= self.timings.keyframe_after_path_down_ms && video_on;
                (keyframe.then(|| state.sender.clone()).flatten(), lasted)
            }
        };
        let keyframe = match keyframe_sender {
            None => "no".to_string(),
            Some(sender) => match sender.call(|engine, id| engine.session_request_keyframe(id)) {
                Ok(Ok(())) => "yes".to_string(),
                Ok(Err(error)) => format!("failed({error})"),
                Err(error) => format!("failed({error})"),
            },
        };
        if up {
            self.link.trace(
                "media/network",
                &format!("up after={lasted}ms key_frame={keyframe}"),
            );
        } else {
            self.link.trace("media/network", "down");
        }
        self.changed();
    }

    /// What the person is told of the path follows it once it has held still.
    fn settle_path_state(&self, now: i64) {
        {
            let mut state = self.lock();
            if state.path_lost == state.path_down
                || now - state.path_changed_ms < self.timings.path_lost_after_ms
            {
                return;
            }
            state.path_lost = state.path_down;
        }
        self.changed();
    }

    /// The round trip the sending half measured from delivery reports: diagnostics only.
    fn read_measured_path_rtt(&self) {
        let Some(sender) = self.lock().sender.clone() else {
            return;
        };
        if let Ok(Ok(rtt)) = sender.call(|engine, id| engine.session_transport_rtt_us(id)) {
            if rtt >= 0 {
                self.lock().measured_rtt_us = rtt;
            }
        }
    }

    /// ABR on a clock, not only when feedback arrives: silence is exactly when holding the target
    /// is wrong (our own bytes keep a drowned path full).
    fn run_adaptive_bitrate(&self) {
        let Some(sender) = self.lock().sender.clone() else {
            return;
        };
        let Ok(Ok(target)) = sender.call(|engine, id| engine.session_update_abr(id)) else {
            return;
        };
        drop(sender);
        let state_text = abr_state_text(target.state);
        let applied = {
            let mut state = self.lock();
            state.diag.adaptive = state_text.to_string();
            if target.changed == 0 {
                None
            } else {
                let video = &mut state.video;
                let line = format!(
                    "{}fps/{}kbps -> {}fps/{}kbps {}x{} state={state_text} downshift={}",
                    video.fps,
                    video.bitrate_bps / 1000,
                    target.target_fps,
                    target.target_bitrate_bps / 1000,
                    target.target_width,
                    target.target_height,
                    matches!(target.state, 3..=5)
                );
                video.adaptive_bitrate_bps = target.target_bitrate_bps;
                video.adaptive_fps = target.target_fps;
                video.bitrate_bps = target.target_bitrate_bps;
                video.last_abr_bitrate_bps = target.target_bitrate_bps;
                video.fps = target.target_fps.max(1);
                // No keyframe on a step down: a lower rate needs none and a new size gets one from
                // the encoder's own reinit. The size is applied by SCALING the frame on its way to
                // the encoder (the sender lease), never by reopening the capture; the selection
                // stays the ceiling.
                if target.target_width > 0 && target.target_height > 0 {
                    video.capture_width = video.negotiated_width.min(target.target_width);
                    video.capture_height = video.negotiated_height.min(target.target_height);
                }
                Some((line, video.capture_width, video.capture_height, video.fps))
            }
        };
        if let Some((line, width, height, fps)) = applied {
            self.send_control.set_target(width, height, fps);
            self.link.trace("media/abr", &line);
            self.changed();
        }
    }

    /// The snapshot's readings that move with time: remote video's age and a silent microphone.
    fn refresh_derived(&self, now: i64) {
        // A real microphone always has a noise floor: only zeros is a device that hears nothing
        // (a virtual one, a hardware switch). Read outside the state lock, under the ops lock (a
        // microphone is destroyed only after it leaves the state, which takes that lock); when
        // someone has it, this pass keeps the last reading.
        let silent = match self.try_ops() {
            None => None,
            Some(ops) => {
                let capture = {
                    let state = self.lock();
                    // A computer that plays nothing gives zeros too: only a microphone is broken by it.
                    state
                        .capture
                        .filter(|_| !state.intent.muted && state.intent.sound == CallSound::Voice)
                };
                let silent = capture.is_some_and(|capture| {
                    self.engine
                        .capture_digital_silence_ms(capture)
                        .is_ok_and(|ms| ms >= self.timings.silent_microphone_ms)
                });
                drop(ops);
                Some(silent)
            }
        };
        let changed = {
            let mut state = self.lock();
            // Not while the path is down: then the picture stopped because the network did, and
            // the last frame stays (aging it out took the controller out of full screen, live).
            let stale_ms = self.timings.remote_video_stale_ms;
            let remote = match state.group.as_ref() {
                Some(group) => group.video_seen(now, stale_ms),
                None => {
                    self.render.seen()
                        && (state.path_down || now - self.render.last_frame_at_ms() < stale_ms)
                }
            };
            let silent = silent.unwrap_or(state.microphone_silent);
            let changed = remote != state.remote_video_present || silent != state.microphone_silent;
            state.remote_video_present = remote;
            state.microphone_silent = silent;
            changed
        };
        if changed {
            self.changed();
        }
    }

    /// The encoder that really runs: a card chosen in Settings can be replaced by another.
    fn note_encoder(&self, json: &str) {
        let name = serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|value| Some(value.get("encoder_implementation")?.as_str()?.to_string()))
            .filter(|name| !name.is_empty());
        let changed = {
            let mut state = self.lock();
            let changed = state.encoder != name;
            state.encoder = name;
            changed
        };
        if changed {
            self.changed();
        }
    }

    /// Kept for the rest of the call, whichever session it was: its counters go with it.
    pub(super) fn note_hardware_fault(&self, json: &str) {
        if !reported_hardware_fault(json) {
            return;
        }
        let first = !std::mem::replace(&mut self.lock().hardware_fault, true);
        if first {
            self.changed();
        }
    }

    /// How the peer's video arrives, once a second from the read the codec judge makes anyway: where
    /// a late or broken picture was held (docs/bugs, the stand's scripts read it).
    pub(super) fn trace_receive(&self, whose: &str, json: &str) {
        let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(json) else {
            return;
        };
        let line: Vec<String> = RECEIVE_TRACE_KEYS
            .iter()
            .filter_map(|key| {
                let value = fields.get(*key)?;
                Some(format!(
                    "{}={value}",
                    key.strip_prefix("call_").unwrap_or(key)
                ))
            })
            .collect();
        if !line.is_empty() {
            self.link
                .trace("media/call-receive", &format!("{whose}{}", line.join(" ")));
        }
    }

    /// The start: announce ourselves, then wait up to the negotiation limit for the peer. Media
    /// starts on "answered", so the peer's capabilities are normally there at once; the monitor
    /// stays the backstop for a selection that lands later.
    fn startup_step(&self, now: i64) {
        let startup = self.lock().schedule.startup;
        let next = match startup {
            Startup::Done => return,
            Startup::Publish => match self.publish() {
                Err(error) => {
                    self.record_error(format!("Media start failed: {error}"));
                    Startup::Done
                }
                Ok(snapshot) => {
                    self.link.trace(
                        "media/start-stage",
                        &format!(
                            "publish_capabilities selected={}",
                            snapshot.selected.is_some()
                        ),
                    );
                    match local_selection(&snapshot) {
                        Some(selection) => {
                            self.post(Job::StartSender(selection));
                            Startup::Done
                        }
                        None => Startup::Waiting {
                            deadline: now + self.timings.negotiation_wait_ms,
                            next_poll: now + self.timings.negotiation_poll_ms,
                        },
                    }
                }
            },
            Startup::Waiting { next_poll, .. } if now < next_poll => return,
            Startup::Waiting { deadline, .. } => match self.link.negotiation() {
                Err(error) => {
                    self.record_error(format!("Media start failed: {error}"));
                    Startup::Done
                }
                Ok(snapshot) => match local_selection(&snapshot) {
                    Some(selection) => {
                        self.link
                            .trace("media/start-stage", "await_peer_capabilities done");
                        self.post(Job::StartSender(selection));
                        Startup::Done
                    }
                    None if now >= deadline => {
                        self.record_error(
                            "Media negotiation timed out while waiting for remote capabilities."
                                .to_string(),
                        );
                        Startup::Done
                    }
                    None => Startup::Waiting {
                        deadline,
                        next_poll: now + self.timings.negotiation_poll_ms,
                    },
                },
            },
        };
        self.lock().schedule.startup = next;
    }

    /// Re-announce until negotiated, backing off (retry quickly first: the common case is "the
    /// other side is a second behind").
    fn publish_tick(&self, now: i64) {
        let snapshot = self.publish_or_idle();
        let negotiated = snapshot.selected.is_some()
            || snapshot.status == RealtimeMediaNegotiationStatus::Negotiated;
        let mut state = self.lock();
        if negotiated {
            state.schedule.next_publish = None;
        } else {
            let delay = state.schedule.publish_delay_ms;
            state.schedule.next_publish = Some(now + delay);
            state.schedule.publish_delay_ms = (delay * 2).min(self.timings.publish_max_ms);
        }
    }

    /// Once a second: codec health, then follow the negotiated selection — the receiver for its
    /// format, the sender for its signature. Audio-first: the sender follows ANY selection of the
    /// call, not only one with the camera on (that gate left audio-only calls half-duplex).
    fn monitor_tick(self: &Arc<Self>, now: i64) {
        self.read_sound();
        self.check_share_sound();
        self.retry_group_senders(now);
        // The shell's monitor awaited its own work before its next pass.
        if self.lock().monitor_jobs > 0 {
            return;
        }
        let judged = self.detect_broken_codec(now);
        if let Judged::RestartSender(selection) = judged {
            self.lock().monitor_jobs += 1;
            self.post(Job::Reconfigure {
                selection,
                skip_if_live: false,
                from_monitor: true,
            });
            self.changed();
            return;
        }
        if matches!(judged, Judged::Reannounce) {
            // The pass ends here: the reannounce is the only one to adopt what comes back. Going on
            // with this pass's selection (still the broken codec) queued a rebuild onto it behind
            // the reannounce and pointed the receiver back at it.
            self.lock().monitor_jobs += 1;
            if !self.post(Job::Reannounce { from_monitor: true }) {
                self.monitor_job_done();
            }
            self.changed();
            return;
        }
        let snapshot = match self.link.negotiation() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.record_error(format!("Video negotiation monitor failed: {error}"));
                return;
            }
        };
        self.lock().diag.negotiation = negotiation_diagnostics(&snapshot);
        let Some(selection) = local_selection(&snapshot) else {
            self.changed();
            return;
        };
        let signature = selection_signature(&selection);
        let reconfigure = {
            let state = self.lock();
            let pausing = state.rebuild_failed_signature.as_deref() == Some(signature.as_str())
                && now < state.rebuild_retry_at_ms;
            state.active_selection_signature.as_deref() != Some(signature.as_str()) && !pausing
        };
        if self.ensure_receiver_for_selection(&selection) {
            self.request_playback(now);
        }
        if reconfigure {
            self.lock().monitor_jobs += 1;
            self.post(Job::Reconfigure {
                selection,
                skip_if_live: true,
                from_monitor: true,
            });
        }
        self.changed();
    }

    /// Could this side send the pair something else than H.264? A group: whatever we encode.
    fn has_another_encoder(&self) -> bool {
        let Ok(snapshot) = self.link.negotiation() else {
            return false;
        };
        let peer = snapshot.remote_capabilities;
        snapshot.local_capabilities.is_some_and(|own| {
            own.codecs.iter().any(|line| {
                line.codec != RealtimeVideoCodec::H264
                    && line.encode.is_some()
                    && peer.as_ref().is_none_or(|peer| {
                        peer.codecs
                            .iter()
                            .any(|theirs| theirs.codec == line.codec && theirs.decode.is_some())
                    })
            })
        })
    }

    /// Did the codec of either direction break, and what follows from it
    /// (docs/decisions/per-pair-video-codec-selection.md §6)?
    fn detect_broken_codec(self: &Arc<Self>, now: i64) -> Judged {
        if self.give_up_stuck_receiver(now) || self.give_up_stuck_group_receiver(now) {
            return Judged::Fine;
        }
        let group_broke = self.judge_group_receivers();
        let (sender, receiver, send_codec, receive_codec) = {
            let state = self.lock();
            (
                state.sender.clone(),
                state.receiver.clone(),
                state.active_send.as_ref().map(|stream| stream.codec),
                state.active_receive.as_ref().map(|stream| stream.codec),
            )
        };
        // A direction with a codec but no session is judged on zeros, as the shell did.
        let encoder = sender
            .as_ref()
            .filter(|_| send_codec.is_some())
            .map(|sender| {
                sender
                    .diagnostics_json()
                    .map(|json| {
                        self.note_hardware_fault(&json);
                        self.note_encoder(&json);
                        EncoderCounters::from_diagnostics_json(&json)
                    })
                    .unwrap_or_default()
            });
        let decoder = receiver
            .as_ref()
            .filter(|_| receive_codec.is_some())
            .map(|receiver| {
                receiver
                    .diagnostics_json()
                    .map(|json| {
                        self.trace_receive("", &json);
                        self.note_hardware_fault(&json);
                        DecoderCounters::from_diagnostics_json(&json)
                    })
                    .unwrap_or_default()
            });
        drop((sender, receiver));
        // Asked only when it matters, and not under the state lock: the answer is the core's.
        let restarted = self.lock().codec_health.h264_restarted();
        let another_encoder =
            restarted && send_codec == Some(RealtimeVideoCodec::H264) && self.has_another_encoder();
        let verdict = self.lock().codec_health.observe_session(
            send_codec,
            encoder.as_ref(),
            receive_codec,
            decoder.as_ref(),
            another_encoder,
        );
        if let Some(codec) = verdict.encoder_broke {
            self.record_error(format!(
                "Video encoder for {} failed mid-call ({} frames in, {} out, {} fallback requests); \
announcing the passport without it.",
                codec_name(codec),
                verdict.frames_in,
                verdict.frames_out,
                verdict.fallback_requests
            ));
        }
        if let Some(codec) = verdict.decoder_broke.filter(|_| verdict.decoder_hangs > 0) {
            self.note_hung_decoder("", codec);
        } else if let Some(codec) = verdict.decoder_broke {
            self.record_error(format!(
                "Video decoder for {} failed {} frames without one decoded; announcing the passport \
without it.",
                codec_name(codec),
                verdict.decode_failures
            ));
        }
        if verdict.any_broke() || group_broke {
            return Judged::Reannounce;
        }
        if verdict.restart_encoder {
            // Its own statement: the note below takes the state lock again.
            let selection = self.lock().active_local_selection.clone();
            if let Some(selection) = selection {
                self.record_error(format!(
                    "Video encoder for H.264 failed mid-call ({} frames in, {} out, {} fallback requests); making a new one.",
                    verdict.frames_in, verdict.frames_out, verdict.fallback_requests
                ));
                return Judged::RestartSender(selection);
            }
        }
        Judged::Fine
    }

    /// The module left a decoder that did not come back; its codec was just struck.
    pub(super) fn note_hung_decoder(&self, whose: &str, codec: RealtimeVideoCodec) {
        let name = codec_name(codec);
        self.link.trace(
            "media/decoder-hung",
            &format!("dialog={} {whose}codec={name}", self.dialog_key),
        );
        self.record_error(format!(
            "Video decoder for {name} did not return; the passport is announced without it."
        ));
    }

    /// Is a thread stuck in a call into the receiver (a draw in the graphics driver)? A call that has
    /// not come back for the limit never will. The receiver is given up — abandoned, not destroyed —
    /// and the next inbound video packet builds a new one, which asks the peer for a keyframe. The
    /// codec has no part in it: its decoder runs elsewhere and is watched by the module itself
    /// (`DecoderCounters::hangs`). True when one was given up.
    fn give_up_stuck_receiver(&self, now: i64) -> bool {
        let Some(receiver) = self.lock().receiver.clone() else {
            return false;
        };
        let started = receiver.call_started_at_ms();
        let stuck = now - started;
        if started == 0 || stuck < self.timings.stuck_receiver_ms || receiver.is_abandoned() {
            return false;
        }
        receiver.abandon();
        let ops = self.ops();
        let (taken, router) = {
            let mut state = self.lock();
            let current = state
                .receiver
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &receiver));
            let taken = if current {
                // The agreed format stays: the next packet builds a receiver for it.
                state.receiver_epoch += 1;
                state.diag.native =
                    "native_receiver=awaiting_video(previous one stuck)".to_string();
                state.receiver.take()
            } else {
                None
            };
            (taken, state.router.filter(|_| current))
        };
        if let Some(router) = router {
            // Already given up: a refusal only needs the trace.
            self.detach_receiver(router, None);
        }
        drop(ops);
        drop((taken, receiver));
        self.link.trace(
            "media/receiver-stuck",
            &format!("dialog={} stuck_ms={stuck}", self.dialog_key),
        );
        self.record_error(format!(
            "A call into the video receiver did not return for {stuck} ms; it was given up and a new one is built."
        ));
        true
    }
}
