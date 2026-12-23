//! The sound of a screen share: what the sharer's programs play (without our own process: it plays
//! the peers' voices), on a track of its own beside the microphone. Design:
//! docs/decisions/screen-share.md.

use super::{CallSound, Inner, Job, State, VideoSourceKind};
use crate::config::share_sound_config;
use crate::engine::{CaptureId, PlaybackId};

/// Stereo music and film need about this much of Opus.
const SHARE_SOUND_BITRATE_BPS: u32 = 96_000;

/// Our share's sound, as the shell shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShareSound {
    /// No share, or it is shown without sound.
    #[default]
    Off,
    On,
    /// Wanted, but this Windows cannot leave our own process out, or it has no sound to give.
    Unavailable,
}

impl State {
    /// Our share should be heard now. A share that is only being set up is not: the source may still
    /// refuse. One already heard stays through a rebuilt sender, whose source starts again.
    fn wants_share_sound(&self) -> bool {
        let sharing = self
            .wanted_source
            .is_some_and(|source| source.kind == VideoSourceKind::Screen);
        !self.stopping
            && self.intent.sound == CallSound::Voice
            && self.intent.share_sound
            && self.intent.screen_requested
            && (self.share_capture.is_some() || (sharing && self.local_video_active))
    }

    /// Every playback a share's sound can come through: the call's, or each group sender's.
    fn share_playbacks(&self) -> Vec<PlaybackId> {
        match &self.group {
            Some(group) => group.audio().map(|(_, audio)| audio).collect(),
            None => self.playback.into_iter().collect(),
        }
    }
}

impl Inner {
    /// Ask the worker to start or end our share's sound, if it is not as wanted. Opening a capture
    /// makes a thread and a stream on the Call: not under the state lock, nor on the shell's thread.
    pub(super) fn check_share_sound(&self) {
        let wrong = {
            let mut state = self.lock();
            let wanted = state.wants_share_sound();
            if !wanted && state.share_capture.is_none() {
                state.share_sound = ShareSound::Off;
            }
            // One that would not open is tried again with the next share, not every second.
            wanted != state.share_capture.is_some()
                && !(wanted && state.share_sound == ShareSound::Unavailable)
        };
        if wrong {
            self.post(Job::ShareSound);
        }
    }

    /// The worker's job.
    pub(super) fn apply_share_sound(&self) {
        let (wanted, open, hub, router) = {
            let state = self.lock();
            (
                state.wants_share_sound(),
                state.share_capture,
                state.hub.clone(),
                state.router,
            )
        };
        match (wanted, open) {
            (true, None) => {
                let (Some(hub), Some(router)) = (hub, router) else {
                    return;
                };
                let opened = hub
                    .with(|hub| {
                        self.engine
                            .capture_create(hub, &share_sound_config(SHARE_SOUND_BITRATE_BPS))
                    })
                    .and_then(|capture| {
                        let kept = self
                            .engine
                            .capture_set_packet_sink(capture, Some(self.link.packet_sink()))
                            .and_then(|()| {
                                let _ops = self.ops();
                                let current = {
                                    let state = self.lock();
                                    state.router == Some(router)
                                        && state.share_capture.is_none()
                                        && state.wants_share_sound()
                                };
                                if !current {
                                    return Ok(false);
                                }
                                self.engine
                                    .router_set_audio_capture(router, Some(capture))?;
                                let mut state = self.lock();
                                state.share_capture = Some(capture);
                                state.share_sound = ShareSound::On;
                                Ok(true)
                            });
                        if !matches!(kept, Ok(true)) {
                            self.engine.capture_destroy(capture);
                        }
                        kept
                    });
                if let Err(error) = opened {
                    self.link.trace(
                        "media/share-sound",
                        &format!("dialog={} failed: {error}", self.dialog_key),
                    );
                    self.lock().share_sound = ShareSound::Unavailable;
                }
            }
            (false, Some(_)) => {
                let capture = {
                    let _ops = self.ops();
                    let mut state = self.lock();
                    state.share_sound = ShareSound::Off;
                    state.share_capture.take()
                };
                if let Some(capture) = capture {
                    self.engine.capture_destroy(capture);
                }
            }
            _ => return,
        }
        self.changed();
    }

    pub(super) fn set_share_sound(&self, on: bool) {
        {
            let mut state = self.lock();
            state.intent.share_sound = on;
            if state.share_capture.is_none() {
                state.share_sound = ShareSound::Off;
            }
        }
        self.check_share_sound();
        self.changed();
    }

    /// How loud the others' shares are here, 0 to 1; the voices stay as they are.
    pub(super) fn set_share_volume(&self, volume: f32) {
        let volume = if volume.is_nan() {
            1.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        // Under the ops lock, as set_playback_volume: a playback being routed now takes it.
        let _ops = self.ops();
        let playbacks = {
            let mut state = self.lock();
            state.intent.share_volume = Some(volume);
            state.share_playbacks()
        };
        for playback in playbacks {
            self.apply_share_volume(playback, volume);
        }
    }

    pub(super) fn apply_share_volume(&self, playback: PlaybackId, volume: f32) {
        if let Err(error) = self.engine.playback_set_share_volume(playback, volume) {
            self.link.trace(
                "media/share-sound",
                &format!("dialog={} volume={volume} failed: {error}", self.dialog_key),
            );
        }
    }

    /// Once a second, under the ops lock: what our share sends and whether anyone's share is heard.
    /// Returns the trace line, empty when there is neither.
    pub(super) fn read_share_sound(&self) -> String {
        let (capture, playbacks) = {
            let state = self.lock();
            (state.share_capture, state.share_playbacks())
        };
        let mut line = Vec::new();
        let sending = capture.and_then(|capture| self.read_share_capture(capture, &mut line));
        let mut arrives = false;
        for playback in playbacks {
            if let Ok((true, level)) = self.engine.playback_share_sound(playback) {
                arrives = true;
                line.push(format!("in={level:.3}"));
            }
        }
        let changed = {
            let mut state = self.lock();
            let before = (state.share_sound, state.share_sound_arrives);
            if let Some(sending) = sending.filter(|_| state.share_capture == capture) {
                state.share_sound = sending;
            }
            state.share_sound_arrives = arrives;
            before != (state.share_sound, state.share_sound_arrives)
        };
        if changed {
            self.changed();
        }
        line.join(" ")
    }

    fn read_share_capture(&self, capture: CaptureId, line: &mut Vec<String>) -> Option<ShareSound> {
        let source = self.engine.capture_diagnostics(capture).ok()?;
        let level = self.engine.capture_level(capture).unwrap_or(0.0);
        let sent = self.engine.capture_packets_sent(capture).unwrap_or(0);
        line.push(format!("out={level:.3} sent={sent}p {source}"));
        Some(if source.contains("computer_sound=no_device") {
            ShareSound::Unavailable
        } else {
            ShareSound::On
        })
    }
}
