//! How the call's sound goes, once a second: what the microphone sends and the echo canceller does,
//! and where the sound we play waits on its way to the speaker. Read here, not guessed: to the trace
//! and to Diagnostics → Media.

use super::group::tag_hex;
use super::Inner;
use crate::engine::{PlaybackId, PlaybackStats};

/// The last reading, as Diagnostics → Media shows it (one line each; empty — nothing to say).
#[derive(Default)]
pub(super) struct SoundReading {
    capture: String,
    playback: String,
    group: String,
    share: String,
}

impl SoundReading {
    pub(super) fn describe(&self) -> String {
        [&self.capture, &self.playback, &self.group, &self.share]
            .into_iter()
            .filter(|line| !line.is_empty())
            .map(|line| format!("\n{line}"))
            .collect()
    }
}

/// `level`: the sound received, before our volume, 0..1 — packets alone do not say there is any.
fn playback_line(stats: &PlaybackStats, level: f32) -> String {
    let jitter = &stats.jitter;
    format!(
        "audio_in={}p spk={level:.3} arrival_gap={}ms late={}ms jb={}/{}ms estimate={}ms pending={}ms device={}/{}ms \
min={:.1}ms period={:.1}ms underruns={} engine={}ms concealed={}ms accel={}ms decel={}ms",
        stats.accepted,
        jitter.arrival_gap_max_ms,
        jitter.arrival_late_max_ms,
        jitter.buffer_ms,
        jitter.target_ms,
        jitter.delay_estimate_ms,
        jitter.pending_ms,
        jitter.device_queued_ms,
        jitter.device_buffer_ms,
        f64::from(jitter.device_queued_min_us) / 1000.0,
        f64::from(jitter.device_period_us) / 1000.0,
        jitter.device_underruns,
        jitter.device_latency_ms,
        jitter.concealed_ms,
        jitter.accelerated_ms,
        jitter.decelerated_ms,
    )
}

impl Inner {
    /// The only reader of these counters: some of them count since the last read.
    pub(super) fn read_sound(&self) {
        // An audio object is destroyed only after a pass through the ops lock.
        let Some(ops) = self.try_ops() else {
            return;
        };
        let (capture, muted, playback, group) = {
            let state = self.lock();
            let group: Vec<(String, PlaybackId)> = state
                .group
                .iter()
                .flat_map(|group| group.audio())
                .map(|(tag, audio)| (tag_hex(&tag), audio))
                .collect();
            (state.capture, state.intent.muted, state.playback, group)
        };
        let reading = SoundReading {
            capture: capture
                .and_then(|capture| {
                    let echo = self.engine.capture_diagnostics(capture).ok()?;
                    let sent = self.engine.capture_packets_sent(capture).ok()?;
                    let level = self.engine.capture_level(capture).unwrap_or(0.0);
                    Some(format!(
                        "audio_out={sent}p mute={} spk={level:.3} {echo}",
                        u8::from(muted)
                    ))
                })
                .unwrap_or_default(),
            playback: playback
                .and_then(|playback| {
                    let stats = self.engine.playback_stats(playback).ok()?;
                    let level = self.engine.playback_level(playback).unwrap_or(0.0);
                    Some(playback_line(&stats, level))
                })
                .unwrap_or_default(),
            // Each member is heard through their own stream, mixed into the shared playback, whose
            // own jitter buffer then stays empty: «is X heard» is in these.
            group: group
                .iter()
                .filter_map(|(tag, audio)| {
                    let stats = self.engine.playback_stats(*audio).ok()?;
                    Some(format!(
                        "{tag}:in={}p jb={}/{}ms concealed={}ms",
                        stats.accepted,
                        stats.jitter.buffer_ms,
                        stats.jitter.target_ms,
                        stats.jitter.concealed_ms
                    ))
                })
                .collect::<Vec<_>>()
                .join(", "),
            share: self.read_share_sound(),
        };
        drop(ops);
        for (area, line) in [
            ("media/audio-capture", &reading.capture),
            ("media/audio-receive", &reading.playback),
            ("media/group-audio-receive", &reading.group),
            ("media/share-sound", &reading.share),
        ] {
            if !line.is_empty() {
                self.link.trace(area, line);
            }
        }
        self.lock().sound = reading;
    }
}
