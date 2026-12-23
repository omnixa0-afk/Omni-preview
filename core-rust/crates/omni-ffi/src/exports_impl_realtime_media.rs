use std::ffi::CStr;

#[allow(dead_code)]
fn parse_utf8_arg(value: *const c_char, name: &str) -> OmniResult<String> {
    if value.is_null() {
        return Err(OmniError::InvalidInput(format!("{name} must not be null")));
    }

    unsafe { CStr::from_ptr(value) }
        .to_str()
        .map_err(|error| OmniError::InvalidInput(format!("{name} is not valid UTF-8: {error}")))
        .map(ToOwned::to_owned)
}

/// One call's media send path from the media engine into the core.
///
/// The engine's transport (libwebrtc's pacer, the RTCP of the receive half, the audio encoder)
/// calls [`omni_realtime_media_packet_sink`] with this target's ID as its context, once per packet,
/// on whatever thread produced it. Everything the send needs from storage was resolved when the
/// target was created, so the per-packet path runs without the FFI serializer (see
/// `OmniApp::send_realtime_media_packet`).
///
/// The context is an ID into [`packet_targets`], not a pointer: an engine object that outlives its
/// call (a receiver still being built on a worker when the call stops) then calls into a missing
/// entry and is ignored, instead of into freed memory.
///
/// The send needs neither the app nor its handle (`RealtimeMediaSender`), so an engine thread may
/// still send while the shell frees the app (code audit 2026-11-09, OMNI-01).
///
/// Before 2026-09-26 the shell drained the engine's queue on a timer and sent batches; see
/// docs/bugs/media-rode-the-shells-timer.md.
pub struct RealtimeMediaPacketTarget {
    app_id: u64,
    sender: omni_app::RealtimeMediaSender,
    /// Stand knob: drop this share of outgoing packets before they reach the core
    /// (`OMNI_MEDIA_TEST_PACKET_LOSS_PERCENT`, 0..=100). Read once, at creation.
    test_loss_percent: u32,
    test_rng: std::sync::atomic::AtomicU64,
    accepted: std::sync::atomic::AtomicU64,
    refused: std::sync::atomic::AtomicU64,
    test_dropped: std::sync::atomic::AtomicU64,
}

/// Live apps: id → the handle's address. An app is in it from `omni_app_init` until `omni_app_free`.
/// A call is found by it without the core's lock.
type LiveMediaApps = parking_lot::RwLock<std::collections::HashMap<u64, usize>>;

fn live_media_apps() -> &'static LiveMediaApps {
    static APPS: std::sync::OnceLock<LiveMediaApps> = std::sync::OnceLock::new();
    APPS.get_or_init(Default::default)
}

/// A new app's id in [`live_media_apps`]: never reused, so a target of a freed app never reaches
/// another app that got the same address.
fn next_media_app_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn register_media_app(app_id: u64, handle: *mut OmniAppHandle) {
    live_media_apps().write().insert(app_id, handle as usize);
}

/// The app is about to go, and its packet targets with it.
fn release_media_app(app_id: u64) {
    live_media_apps().write().remove(&app_id);
    packet_targets().write().retain(|_, target| target.app_id != app_id);
}

impl RealtimeMediaPacketTarget {
    /// xorshift64 — a stand knob needs spread, not quality.
    fn next_percent(&self) -> u32 {
        use std::sync::atomic::Ordering;
        let mut state = self.test_rng.load(Ordering::Relaxed);
        loop {
            let mut next = state;
            next ^= next << 13;
            next ^= next >> 7;
            next ^= next << 17;
            match self
                .test_rng
                .compare_exchange_weak(state, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return (next % 100) as u32,
                Err(current) => state = current,
            }
        }
    }

    fn send(&self, packet: &[u8]) {
        use std::sync::atomic::Ordering;
        if packet.is_empty() {
            self.refused.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self.test_loss_percent > 0 && self.next_percent() < self.test_loss_percent {
            self.test_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        match self.sender.send(packet) {
            Ok(()) => self.accepted.fetch_add(1, Ordering::Relaxed),
            Err(_) => self.refused.fetch_add(1, Ordering::Relaxed),
        };
    }
}

type PacketTargets = parking_lot::RwLock<std::collections::HashMap<u64, std::sync::Arc<RealtimeMediaPacketTarget>>>;

fn packet_targets() -> &'static PacketTargets {
    static TARGETS: std::sync::OnceLock<PacketTargets> = std::sync::OnceLock::new();
    TARGETS.get_or_init(Default::default)
}

fn packet_target(id: u64) -> Option<std::sync::Arc<RealtimeMediaPacketTarget>> {
    packet_targets().read().get(&id).cloned()
}

/// A call's targets are done with. What each one carried goes to the trace: packets the core refused
/// are the first thing to look at when the peer hears or sees nothing.
fn remove_packet_targets(ids: impl IntoIterator<Item = u64>) {
    use std::sync::atomic::Ordering;
    for id in ids {
        let removed = packet_targets().write().remove(&id);
        let Some(target) = removed.filter(|_| omni_net_primitives::trace::trace_enabled()) else {
            continue;
        };
        omni_net_primitives::trace::trace_line(
            "media/packets-out",
            &format!(
                "dialog={} accepted={} refused={} test_dropped={}",
                target.sender.dialog_key(),
                target.accepted.load(Ordering::Relaxed),
                target.refused.load(Ordering::Relaxed),
                target.test_dropped.load(Ordering::Relaxed),
            ),
        );
    }
}

fn read_test_loss_percent() -> u32 {
    // Fault injection is a test-stand knob: release builds ignore it unless built with `dev-tools`.
    if !cfg!(any(debug_assertions, feature = "dev-tools")) {
        return 0;
    }
    std::env::var("OMNI_MEDIA_TEST_PACKET_LOSS_PERCENT")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .map(|value| value.min(100))
        .unwrap_or(0)
}

/// A new target in [`packet_targets`]; its id is the engine's sink context.
fn insert_packet_target(app_id: u64, sender: omni_app::RealtimeMediaSender) -> u64 {
    let seed = (current_unix_ms_for_ffi() as u64) | 1;
    let target = std::sync::Arc::new(RealtimeMediaPacketTarget {
        app_id,
        sender,
        test_loss_percent: read_test_loss_percent(),
        test_rng: std::sync::atomic::AtomicU64::new(seed),
        accepted: std::sync::atomic::AtomicU64::new(0),
        refused: std::sync::atomic::AtomicU64::new(0),
        test_dropped: std::sync::atomic::AtomicU64::new(0),
    });
    // IDs start at 1: 0 is "no target", the value the out parameter holds on failure. Never
    // reused: a late packet with a removed id reaches nothing.
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    packet_targets().write().insert(id, target);
    id
}

fn current_unix_ms_for_ffi() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(1)
}

/// The media engine's packet sink (`OmniWebRtcMediaPacketSink` in omni_webrtc_media.h): called
/// once per outgoing RTP/RTCP packet with a target ID as `context`. Never fails and never unwinds —
/// the outcome is counted on the target. An unknown ID (the target is already gone)
/// or a null packet is ignored.
// A C callback handed to the engine as a plain function pointer, so it cannot be `unsafe fn`; the
// pointer is null-checked and only read for `packet_len` bytes the engine guarantees.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub(crate) extern "C" fn omni_realtime_media_packet_sink(
    context: *mut std::ffi::c_void,
    packet: *const u8,
    packet_len: usize,
) {
    if packet.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let Some(target) = packet_target(context as usize as u64) else {
            return;
        };
        // SAFETY: the engine passes a buffer valid for the duration of this call.
        let packet = unsafe { std::slice::from_raw_parts(packet, packet_len) };
        target.send(packet);
    }));
}
