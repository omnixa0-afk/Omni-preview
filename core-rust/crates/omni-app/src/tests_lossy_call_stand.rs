/// The lossy call stand: a 1:1 call over the REAL media path between two cores in this process,
/// carried by a QUIC link through an impaired UDP forwarder on loopback — and the numbers that say
/// where the video bitrate goes on a long lossy path.
///
/// What runs, per side: the native media library (`omni_webrtc_media.dll`, loaded at run time)
/// with the sessions the shell builds for a call — a video sender (real GoogCC, pacer, NACK/RTX,
/// the machine's real encoder), a video receiver, an Opus playback in decode-only mode and the
/// inbound router. Outgoing packets go from the engine's packet sink straight into
/// `OmniApp::send_realtime_media_packet` (seal → mesh link → quinn DATAGRAM), as the FFI packet
/// target does; inbound datagrams go from the core's inbound sink to the router, as
/// the call's conductor wires it. Every packet both ways, RTCP feedback included,
/// crosses the forwarder: Alice dials Bob only at the forwarder's address.
///
/// What is synthetic: the picture (a camera-like moving texture or a screen-like still page with
/// small edits), the sound (a pre-encoded tone sent every 20 ms with the capture's RTP shape), and
/// the shell's 50 ms ABR tick, which the stand runs itself.
///
/// Not a pass/fail test: it is `#[ignore]`d and run by `scripts/lossy-call-stand.ps1`, which picks
/// the profile and knobs through the environment and keeps the output:
/// - `OMNI_LOSSY_PROFILE`: clean | vpn | transatlantic | village | bad-village | policer2 | policer5
///   | vpn-policer12 (default clean). The policer profiles drop above the rate instead of queueing, as a mobile
///   operator's policer does.
/// - `OMNI_LOSSY_SECONDS`: call length (default 60)
/// - `OMNI_LOSSY_CONTENT`: camera | screen | busy (default camera); busy jumps the camera window
///   every frame, so the encoder has more to spend than any target and fills it
/// - `OMNI_LOSSY_REORDER`: 1 enables the realistic reordering model (default 0); a small fraction
///   of packets is held back and later packets may overtake them
/// - `OMNI_LOSSY_REORDER_PCT`: held-back fraction in percent (default 2 when reordering)
/// - `OMNI_LOSSY_REORDER_MS`: longest extra hold-back in ms (default 10)
/// - `OMNI_LOSSY_WORKLOAD`: call | bulk (default call); bulk transfers one 1:1 attachment of
///   `OMNI_LOSSY_BULK_MIB` MiB instead of running the call
/// - `OMNI_LOSSY_BULK_MIB`: size of that attachment in MiB (default 8)
/// - `OMNI_LOSSY_START_BPS`: GoogCC's start rate, bit/s (default min(negotiated, 1.5 Mbit/s))
/// - `OMNI_LOSSY_OUT`: directory for the per-second and burst CSVs, summary and QUIC lines
/// - `OMNI_LOSSY_LABEL`: name of the run inside that directory (default the profile)
/// - `OMNI_WEBRTC_MEDIA_DLL`: the media library (default: the repository's Release-libwebrtc build)
#[cfg(windows)]
mod lossy_call_stand {
    use super::*;
    use omni_net_primitives::impaired_udp::{
        DirectionCounters, ImpairedUdpForwarder, LossModel, PathImpairment, Reorder,
    };
    use std::ffi::c_void;
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    // ---- The media library, bound by name at run time (no import library, no new crate). ----

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    #[link(name = "winmm")]
    extern "system" {
        fn timeBeginPeriod(period_ms: u32) -> u32;
        fn timeEndPeriod(period_ms: u32) -> u32;
    }

    /// 1 ms timers for the stand, restored on drop so a panic does not leave the process's timer
    /// resolution lowered.
    struct HighResolutionTimers;

    impl HighResolutionTimers {
        fn raise() -> Self {
            // SAFETY: a plain winmm call, paired with the timeEndPeriod in Drop.
            unsafe { timeBeginPeriod(1) };
            Self
        }
    }

    impl Drop for HighResolutionTimers {
        fn drop(&mut self) {
            // SAFETY: paired with the timeBeginPeriod in raise().
            unsafe { timeEndPeriod(1) };
        }
    }

    /// The stand's trace file, cleared on drop so a panic does not leave the process tracing.
    struct TraceFileGuard;

    impl TraceFileGuard {
        fn set(path: &Path) -> Self {
            omni_net_primitives::trace::set_trace_file(Some(path.to_path_buf()));
            Self
        }

        /// Stop tracing now and wait until every line is in the file (idempotent; Drop calls this
        /// again). The sink writes from its own thread, so the file is read only after the flush.
        fn stop(&self) {
            omni_net_primitives::trace::set_trace_file(None);
            omni_net_primitives::trace::flush_trace(std::time::Duration::from_secs(10));
        }
    }

    impl Drop for TraceFileGuard {
        fn drop(&mut self) {
            omni_net_primitives::trace::set_trace_file(None);
        }
    }

    type Status = i32;
    const STATUS_OK: Status = 0;
    const STATUS_BUFFER_TOO_SMALL: Status = 2;

    type PacketSink = unsafe extern "C" fn(*mut c_void, *const u8, usize);

    #[repr(C)]
    #[derive(Default)]
    struct AbrTarget {
        changed: u32,
        target_bitrate_bps: u32,
        target_fps: u32,
        target_width: u32,
        target_height: u32,
        state: u32,
    }

    #[repr(C)]
    #[allow(dead_code)] // filled by the native side; the stand reads only some fields
    #[derive(Default, Clone, Copy)]
    struct AudioJitterStats {
        buffer_ms: u32,
        target_ms: u32,
        concealed_ms: u64,
        accelerated_ms: u64,
        decelerated_ms: u64,
        // ABI 33: the rest of the way to the speaker (the native struct grew; read, not used here).
        delay_estimate_ms: u32,
        pending_ms: u32,
        device_buffer_ms: u32,
        device_queued_ms: u32,
        device_latency_ms: u32,
        arrival_gap_max_ms: u32,
        arrival_late_max_ms: u32,
        device_underruns: u32,
        device_queued_min_us: u32,
        device_period_us: u32,
    }

    struct MediaLibrary {
        abi_version: unsafe extern "C" fn() -> u32,
        session_create: unsafe extern "C" fn(*const u8, *mut *mut c_void, *mut u8, usize, *mut usize) -> Status,
        session_destroy: unsafe extern "C" fn(*mut c_void),
        push_i420: unsafe extern "C" fn(*mut c_void, *const u8, i32, *const u8, i32, *const u8, i32, i32, i32, i32) -> Status,
        request_keyframe: unsafe extern "C" fn(*mut c_void) -> Status,
        set_packet_sink: unsafe extern "C" fn(*mut c_void, Option<PacketSink>, *mut c_void) -> Status,
        update_abr: unsafe extern "C" fn(*mut c_void, *mut AbrTarget) -> Status,
        drain_i420: unsafe extern "C" fn(*mut c_void, *mut u8, usize, *mut i32, *mut i32, *mut u32, *mut i64, *mut usize) -> Status,
        diagnostics_json: unsafe extern "C" fn(*mut c_void, *mut u8, usize, *mut usize) -> Status,
        playback_create: unsafe extern "C" fn(*const u8, *mut *mut c_void, *mut u8, usize, *mut usize) -> Status,
        playback_destroy: unsafe extern "C" fn(*mut c_void),
        playback_counters: unsafe extern "C" fn(*mut c_void, *mut u64, *mut u64) -> Status,
        playback_jitter: unsafe extern "C" fn(*mut c_void, *mut AudioJitterStats) -> Status,
        router_create: unsafe extern "C" fn(*mut *mut c_void) -> Status,
        router_destroy: unsafe extern "C" fn(*mut c_void),
        router_set_sender: unsafe extern "C" fn(*mut c_void, *mut c_void) -> Status,
        router_set_receiver: unsafe extern "C" fn(*mut c_void, *mut c_void) -> Status,
        router_set_playback: unsafe extern "C" fn(*mut c_void, *mut c_void) -> Status,
        router_deliver: unsafe extern "C" fn(*mut c_void, *const u8, usize),
        opus_encode_pcm: unsafe extern "C" fn(*const i16, usize, i32, *mut u8, usize, *mut usize) -> Status,
    }

    /// A looked-up export as the function pointer type of its field.
    ///
    /// # Safety
    /// `F` must be the export's exact `extern "C"` signature.
    unsafe fn cast<F: Copy>(address: *mut c_void) -> F {
        assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*mut c_void>());
        // SAFETY: F is a function pointer of the same size; the caller vouches for its signature.
        unsafe { std::mem::transmute_copy(&address) }
    }

    impl MediaLibrary {
        fn load(path: &Path) -> MediaLibrary {
            let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain([0]).collect();
            // SAFETY: a NUL-terminated wide path; the module stays loaded for the process.
            let module = unsafe { LoadLibraryW(wide.as_ptr()) };
            assert!(!module.is_null(), "media library did not load from {}", path.display());
            let symbol = |name: &str| {
                let c_name: Vec<u8> = name.bytes().chain([0]).collect();
                // SAFETY: a NUL-terminated export name on a loaded module.
                let address = unsafe { GetProcAddress(module, c_name.as_ptr()) };
                assert!(!address.is_null(), "media library has no export {name}");
                address
            };
            // SAFETY: each export is declared in omni_webrtc_media.h with exactly this signature.
            unsafe {
                MediaLibrary {
                    abi_version: cast(symbol("omni_webrtc_media_abi_version")),
                    session_create: cast(symbol("omni_webrtc_media_session_create")),
                    session_destroy: cast(symbol("omni_webrtc_media_session_destroy")),
                    push_i420: cast(symbol("omni_webrtc_media_session_push_i420_frame")),
                    request_keyframe: cast(symbol("omni_webrtc_media_session_request_keyframe")),
                    set_packet_sink: cast(symbol("omni_webrtc_media_session_set_packet_sink")),
                    update_abr: cast(symbol("omni_webrtc_media_session_update_abr")),
                    drain_i420: cast(symbol("omni_webrtc_media_session_drain_i420_frame")),
                    diagnostics_json: cast(symbol("omni_webrtc_media_session_diagnostics_json")),
                    playback_create: cast(symbol("omni_webrtc_media_audio_playback_create")),
                    playback_destroy: cast(symbol("omni_webrtc_media_audio_playback_destroy")),
                    playback_counters: cast(symbol("omni_webrtc_media_audio_playback_read_counters")),
                    playback_jitter: cast(symbol("omni_webrtc_media_audio_playback_jitter_stats")),
                    router_create: cast(symbol("omni_webrtc_media_router_create")),
                    router_destroy: cast(symbol("omni_webrtc_media_router_destroy")),
                    router_set_sender: cast(symbol("omni_webrtc_media_router_set_sender")),
                    router_set_receiver: cast(symbol("omni_webrtc_media_router_set_receiver")),
                    router_set_playback: cast(symbol("omni_webrtc_media_router_set_audio_playback")),
                    router_deliver: cast(symbol("omni_webrtc_media_router_deliver")),
                    opus_encode_pcm: cast(symbol("omni_webrtc_media_opus_encode_pcm")),
                }
            }
        }

        fn create_session(&self, config: &str) -> *mut c_void {
            let config: Vec<u8> = config.bytes().chain([0]).collect();
            let mut session = std::ptr::null_mut();
            let mut error = vec![0u8; 2048];
            let mut required = 0usize;
            // SAFETY: valid buffers for the declared lengths.
            let status = unsafe {
                (self.session_create)(config.as_ptr(), &mut session, error.as_mut_ptr(), error.len(), &mut required)
            };
            assert!(
                status == STATUS_OK && !session.is_null(),
                "session_create failed ({status}): {}",
                String::from_utf8_lossy(&error).trim_end_matches('\0')
            );
            session
        }

        fn diagnostics(&self, session: *mut c_void) -> serde_json::Value {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let mut required = 0usize;
                // SAFETY: valid buffer for the declared length.
                let status = unsafe { (self.diagnostics_json)(session, buffer.as_mut_ptr(), buffer.len(), &mut required) };
                if status == STATUS_BUFFER_TOO_SMALL {
                    buffer.resize(required + 1, 0);
                    continue;
                }
                assert_eq!(status, STATUS_OK, "diagnostics_json failed");
                let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
                return serde_json::from_slice(&buffer[..end]).expect("diagnostics are JSON");
            }
        }
    }

    // ---- Profiles ----

    struct Profile {
        name: &'static str,
        rtt: Duration,
        rtt_jitter: Duration,
        loss: LossModel,
        rate_bytes_per_sec: u64,
        queue: Duration,
        /// Nonzero: the rate is policed with a token bucket of this many bytes instead of queued.
        policer_burst: u64,
    }

    fn profile(name: &str) -> Profile {
        let ms = Duration::from_millis;
        match name {
            "clean" => Profile { name: "clean", rtt: ms(2), rtt_jitter: ms(0), loss: LossModel::None, rate_bytes_per_sec: 0, queue: ms(0), policer_burst: 0 },
            "vpn" => Profile { name: "vpn", rtt: ms(65), rtt_jitter: ms(8), loss: LossModel::Random(0.025), rate_bytes_per_sec: 0, queue: ms(0), policer_burst: 0 },
            "vpn-policer12" => Profile {
                name: "vpn-policer12",
                rate_bytes_per_sec: 12_000_000 / 8,
                policer_burst: 30_000,
                ..profile("vpn")
            },
            "transatlantic" => Profile { name: "transatlantic", rtt: ms(120), rtt_jitter: ms(15), loss: LossModel::Random(0.01), rate_bytes_per_sec: 0, queue: ms(0), policer_burst: 0 },
            // Bursts: bad periods of ~4 packets losing half of what passes, mean 3 %.
            "village" => Profile { name: "village", rtt: ms(250), rtt_jitter: ms(40), loss: LossModel::bursty(0.03, 4.0, 0.5), rate_bytes_per_sec: 2_000_000 / 8, queue: ms(150), policer_burst: 0 },
            "bad-village" => Profile { name: "bad-village", rtt: ms(300), rtt_jitter: ms(60), loss: LossModel::bursty(0.05, 4.0, 0.5), rate_bytes_per_sec: 1_000_000 / 8, queue: ms(150), policer_burst: 0 },
            // A mobile operator's policer (docs/bugs/uplink-goodput-retransmit.md §P1): above the rate
            // datagrams are dropped, not queued, so the RTT stays flat while loss climbs.
            "policer2" => Profile { name: "policer2", rtt: ms(60), rtt_jitter: ms(2), loss: LossModel::Random(0.005), rate_bytes_per_sec: 2_000_000 / 8, queue: ms(0), policer_burst: 15_000 },
            "policer5" => Profile { name: "policer5", rtt: ms(60), rtt_jitter: ms(2), loss: LossModel::Random(0.005), rate_bytes_per_sec: 5_000_000 / 8, queue: ms(0), policer_burst: 30_000 },
            other => panic!("unknown OMNI_LOSSY_PROFILE {other}"),
        }
    }

    /// One direction of the profile: half the RTT each way, the RTT's spread split between two
    /// independent directions (sigma_one_way = sigma_rtt / sqrt 2).
    fn direction(profile: &Profile, reorder: Option<Reorder>) -> PathImpairment {
        PathImpairment {
            delay: profile.rtt / 2,
            jitter: Duration::from_secs_f64(profile.rtt_jitter.as_secs_f64() / std::f64::consts::SQRT_2),
            reorder,
            loss: profile.loss,
            rate_bytes_per_sec: profile.rate_bytes_per_sec,
            queue_limit_bytes: PathImpairment::queue_of(profile.rate_bytes_per_sec, profile.queue),
            rate_burst_bytes: 0,
            policer_burst_bytes: profile.policer_burst,
            max_datagram_bytes: PathImpairment::ETHERNET_UDP_PAYLOAD,
        }
    }

    /// The link starts with the profile's delay capped at `SETUP_ONE_WAY_CAP`, the same MTU,
    /// and no jitter, loss or rate limit. Keeping the setup RTT close to the measured profile
    /// matters because the BDP cap keeps the connection's smallest RTT sample for life.
    fn setup_line(profile: &Profile) -> PathImpairment {
        PathImpairment {
            delay: (profile.rtt / 2).min(SETUP_ONE_WAY_CAP),
            max_datagram_bytes: PathImpairment::ETHERNET_UDP_PAYLOAD,
            ..PathImpairment::CLEAN
        }
    }

    const SETUP_ONE_WAY_CAP: Duration = Duration::from_millis(110);

    fn env_or(name: &str, default: &str) -> String {
        std::env::var(name).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.to_string())
    }

    // ---- The engine's packet sink: the core's send, as the FFI packet target calls it. ----

    struct SinkContext {
        app: *const OmniApp,
        route: crate::RealtimeMediaRoute,
        accepted: AtomicU64,
        accepted_bytes: [AtomicU64; 6],
        refused: AtomicU64,
    }

    // The stand uses the native one-to-one RTP SSRCs and multiplexes RTCP on the same sink.
    // Its RTP payload types are all dynamic (96..=127). With the RTP marker set the
    // second byte is 224..=255, leaving 192..=223 for RTCP.
    // The order matches the native byte columns in BURST_HEADER.
    const OTHER_MEDIA_BYTE_COLUMN: usize = 5;

    fn media_byte_column(packet: &[u8]) -> usize {
        match packet {
            [_, 192..=223, ..] => 4,
            [0xa0..=0xbf, _, _, _, _, _, _, _, b'O', b'M', b'N', b'I' | b'J', ..] => 3,
            [_, _, _, _, _, _, _, _, b'O', b'M', b'N', b'I', ..] => 0,
            [_, _, _, _, _, _, _, _, b'O', b'M', b'N', b'J', ..] => 1,
            [_, _, _, _, _, _, _, _, b'O', b'M', b'N', b'A', ..] => 2,
            _ => OTHER_MEDIA_BYTE_COLUMN,
        }
    }

    unsafe extern "C" fn stand_packet_sink(context: *mut c_void, packet: *const u8, len: usize) {
        if context.is_null() || packet.is_null() || len == 0 {
            return;
        }
        // SAFETY: the context outlives every sink registration (unset before it is dropped), and
        // the engine's buffer is valid for this call.
        let context = unsafe { &*(context as *const SinkContext) };
        let packet = unsafe { std::slice::from_raw_parts(packet, len) };
        let app = unsafe { &*context.app };
        match app.send_realtime_media_packet(&context.route, packet) {
            Ok(()) => {
                context.accepted_bytes[media_byte_column(packet)].fetch_add(len as u64, Ordering::Relaxed);
                context.accepted.fetch_add(1, Ordering::Relaxed)
            }
            Err(_) => context.refused.fetch_add(1, Ordering::Relaxed),
        };
    }

    // ---- Synthetic sources ----

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Content {
        Camera,
        Screen,
        Busy,
    }

    const TEXTURE_W: usize = 2560;
    const TEXTURE_H: usize = 1440;

    /// An I420 texture larger than any frame; frames are windows into it.
    struct Texture {
        y: Vec<u8>,
        u: Vec<u8>,
        v: Vec<u8>,
    }

    fn rng_step(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Camera-like: smooth blobs (coarse noise, bilinear) with fine grain, so motion costs bits the
    /// way a real scene does; screen-like: a light page of dark "text" strokes.
    fn texture(screen: bool, seed: u64) -> Texture {
        let mut state = seed | 1;
        let (cw, ch) = (TEXTURE_W / 32 + 2, TEXTURE_H / 32 + 2);
        let coarse: Vec<u8> = (0..cw * ch).map(|_| (rng_step(&mut state) % 200) as u8 + 28).collect();
        let mut y = vec![0u8; TEXTURE_W * TEXTURE_H];
        for row in 0..TEXTURE_H {
            for col in 0..TEXTURE_W {
                let value = if screen {
                    let line = (row / 18) % 3 != 2 && (row % 18) > 4 && (row % 18) < 14;
                    let word = !(col / 7 + row / 18 * 3).is_multiple_of(11) && !rng_step(&mut state).is_multiple_of(4);
                    if line && word && col % 640 > 40 { 30 } else { 235 }
                } else {
                    let (cx, cy) = (col / 32, row / 32);
                    let (fx, fy) = ((col % 32) as u32, (row % 32) as u32);
                    let at = |x: usize, y: usize| u32::from(coarse[y * cw + x]);
                    let top = at(cx, cy) * (32 - fx) + at(cx + 1, cy) * fx;
                    let bottom = at(cx, cy + 1) * (32 - fx) + at(cx + 1, cy + 1) * fx;
                    let smooth = (top * (32 - fy) + bottom * fy) / 1024;
                    (smooth + (rng_step(&mut state) % 33) as u32).min(255) as u8
                };
                y[row * TEXTURE_W + col] = value;
            }
        }
        let chroma = |offset: u64| -> Vec<u8> {
            let mut s = seed ^ offset;
            (0..(TEXTURE_W / 2) * (TEXTURE_H / 2))
                .map(|i| if screen { 128 } else { 96 + ((i / 37 + (rng_step(&mut s) % 3) as usize) % 64) as u8 })
                .collect()
        };
        Texture { y, u: chroma(0xA5A5), v: chroma(0x5A5A) }
    }

    /// The frame at `index`, `w` x `h`: a camera window drifts across the texture; a screen page
    /// stands still and gets a small edit every second.
    fn frame(texture: &mut Texture, content: Content, index: u64, w: usize, h: usize, out: &mut [Vec<u8>; 3]) {
        let (x, y) = if content == Content::Screen {
            if index.is_multiple_of(30) {
                let row = 100 + (index as usize / 30 * 18) % 600;
                for r in row..row + 12 {
                    for c in 200..520 {
                        texture.y[r * TEXTURE_W + c] ^= 0xC0;
                    }
                }
            }
            (0, 0)
        } else if content == Content::Busy {
            let mut state = index.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let x = rng_step(&mut state) as usize % (TEXTURE_W - w);
            let y = rng_step(&mut state) as usize % (TEXTURE_H - h);
            (x & !1, y & !1)
        } else {
            let t = index as f64 / 30.0;
            let x = ((t * 0.9).sin() * 0.5 + 0.5) * (TEXTURE_W - w) as f64;
            let y = ((t * 0.6).cos() * 0.5 + 0.5) * (TEXTURE_H - h) as f64;
            (x as usize & !1, y as usize & !1)
        };
        out[0].resize(w * h, 0);
        out[1].resize(w * h / 4, 0);
        out[2].resize(w * h / 4, 0);
        for r in 0..h {
            out[0][r * w..(r + 1) * w].copy_from_slice(&texture.y[(y + r) * TEXTURE_W + x..(y + r) * TEXTURE_W + x + w]);
        }
        let (cw, cx, cy) = (TEXTURE_W / 2, x / 2, y / 2);
        for r in 0..h / 2 {
            out[1][r * w / 2..(r + 1) * w / 2].copy_from_slice(&texture.u[(cy + r) * cw + cx..(cy + r) * cw + cx + w / 2]);
            out[2][r * w / 2..(r + 1) * w / 2].copy_from_slice(&texture.v[(cy + r) * cw + cx..(cy + r) * cw + cx + w / 2]);
        }
    }

    /// 60 s of a 440 Hz tone with a slow tremolo, Opus at 32 kbit/s, as RTP packets with the
    /// capture's shape (PT 111, SSRC "OMNA").
    fn audio_packets(lib: &MediaLibrary, seconds: u64) -> Vec<Vec<u8>> {
        let samples = (48_000 * seconds) as usize;
        let pcm: Vec<i16> = (0..samples)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                let level = 0.25 + 0.2 * (t * 1.3).sin();
                (level * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32_000.0) as i16
            })
            .collect();
        let mut encoded = vec![0u8; samples];
        let mut len = 0usize;
        // SAFETY: valid buffers for the declared lengths.
        let status = unsafe { (lib.opus_encode_pcm)(pcm.as_ptr(), pcm.len(), 32_000, encoded.as_mut_ptr(), encoded.len(), &mut len) };
        assert_eq!(status, STATUS_OK, "opus_encode_pcm failed");
        let mut packets = Vec::new();
        let mut offset = 0usize;
        let mut seq: u16 = 1;
        let mut timestamp: u32 = 960;
        while offset + 2 <= len {
            let n = usize::from(u16::from_le_bytes([encoded[offset], encoded[offset + 1]]));
            offset += 2;
            let mut rtp = vec![0x80, 111];
            rtp.extend_from_slice(&seq.to_be_bytes());
            rtp.extend_from_slice(&timestamp.to_be_bytes());
            rtp.extend_from_slice(&0x4F4D_4E41u32.to_be_bytes());
            rtp.extend_from_slice(&encoded[offset..offset + n]);
            offset += n;
            packets.push(rtp);
            seq = seq.wrapping_add(1);
            timestamp = timestamp.wrapping_add(960);
        }
        packets
    }

    // ---- One side of the call ----

    struct NativeSide {
        sender: *mut c_void,
        receiver: *mut c_void,
        playback: *mut c_void,
        router: *mut c_void,
        sink: Box<SinkContext>,
    }

    /// Per-second samples one side's loop takes; the main thread turns them into rows.
    #[derive(Default, Clone)]
    struct Sample {
        second: u64,
        sender: serde_json::Value,
        receiver: serde_json::Value,
        frames_shown: u64,
        freezes: u64,
        freeze_ms: u64,
        audio: AudioJitterStats,
        audio_accepted: u64,
        abr: String,
        sent_size: (usize, usize, u32),
    }

    struct Shared {
        stop: AtomicBool,
        samples: Mutex<Vec<Sample>>,
    }

    struct Handles(*mut c_void, *mut c_void, *mut c_void);
    // SAFETY: the native sessions and playback are thread-safe for the calls the side loop makes;
    // only this loop calls them while the run lasts (the shell's Gate is per-side, too).
    unsafe impl Send for Handles {}

    #[allow(clippy::too_many_arguments)]
    fn run_side(
        lib: &'static MediaLibrary,
        handles: Handles,
        shared: Arc<Shared>,
        content: Content,
        size: (usize, usize, u32),
        seed: u64,
        started: Instant,
        seconds: u64,
    ) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("lossy-stand-side".to_string())
            .spawn(move || {
                // Moved whole (not field by field), so the closure is Send through `Handles`.
                let handles = handles;
                let Handles(sender, receiver, playback) = handles;
                let mut tex = texture(content == Content::Screen, seed);
                let mut planes: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
                let (max_w, max_h, max_fps) = size;
                let (mut w, mut h, mut fps) = (max_w, max_h, max_fps);
                let mut next_frame = Instant::now();
                let mut next_abr = Instant::now();
                let mut next_sample = started + Duration::from_secs(1);
                let mut index = 0u64;
                let mut drained = vec![0u8; 1920 * 1088 * 3 / 2];
                let mut frames_shown = 0u64;
                let mut last_shown: Option<Instant> = None;
                let (mut freezes, mut freeze_ms) = (0u64, 0u64);
                let mut abr_text = String::new();
                while !shared.stop.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(seconds) {
                    let now = Instant::now();
                    if now >= next_frame {
                        frame(&mut tex, content, index, w, h, &mut planes);
                        // SAFETY: planes sized for w x h I420.
                        let status = unsafe {
                            (lib.push_i420)(sender, planes[0].as_ptr(), w as i32, planes[1].as_ptr(), (w / 2) as i32,
                                planes[2].as_ptr(), (w / 2) as i32, w as i32, h as i32, 0)
                        };
                        assert_eq!(status, STATUS_OK, "push_i420_frame failed");
                        index += 1;
                        next_frame += Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
                        if next_frame < now {
                            next_frame = now;
                        }
                    }
                    if now >= next_abr {
                        // The shell's ABR tick (CallVideoService.Control.cs, AbrTickMs = 50).
                        let mut target = AbrTarget::default();
                        // SAFETY: a valid out struct.
                        assert_eq!(unsafe { (lib.update_abr)(sender, &mut target) }, STATUS_OK, "update_abr failed");
                        if target.changed != 0 {
                            let downshift = target.target_bitrate_bps > 0 && (target.target_width as usize) < w;
                            if target.target_fps > 0 {
                                fps = target.target_fps.min(max_fps);
                            }
                            if target.target_width > 0 && target.target_height > 0 {
                                w = (target.target_width as usize).min(max_w) & !1;
                                h = (target.target_height as usize).min(max_h) & !1;
                            }
                            if downshift {
                                // SAFETY: a live session.
                                unsafe { (lib.request_keyframe)(sender) };
                            }
                            abr_text = format!("{}kbps {}x{}@{} state={}", target.target_bitrate_bps / 1000, w, h, fps, target.state);
                        }
                        next_abr += Duration::from_millis(50);
                    }
                    // The receiver is drained like a display clock would pull it.
                    loop {
                        let (mut fw, mut fh, mut rtp_ts, mut ts_us, mut required) = (0i32, 0i32, 0u32, 0i64, 0usize);
                        // SAFETY: valid out pointers and buffer.
                        let status = unsafe {
                            (lib.drain_i420)(receiver, drained.as_mut_ptr(), drained.len(), &mut fw, &mut fh, &mut rtp_ts, &mut ts_us, &mut required)
                        };
                        if status == STATUS_BUFFER_TOO_SMALL {
                            drained.resize(required, 0);
                            continue;
                        }
                        if status != STATUS_OK || required == 0 {
                            break;
                        }
                        let shown = Instant::now();
                        if let Some(previous) = last_shown {
                            let gap = shown - previous;
                            if gap > Duration::from_millis(500) {
                                freezes += 1;
                                freeze_ms += gap.as_millis() as u64;
                            }
                        }
                        last_shown = Some(shown);
                        frames_shown += 1;
                    }
                    if now >= next_sample {
                        let mut audio = AudioJitterStats::default();
                        let (mut accepted, mut dropped) = (0u64, 0u64);
                        // SAFETY: valid out pointers on a live playback.
                        unsafe {
                            (lib.playback_jitter)(playback, &mut audio);
                            (lib.playback_counters)(playback, &mut accepted, &mut dropped);
                        }
                        let sample = Sample {
                            second: (now - started).as_secs(),
                            sender: lib.diagnostics(sender),
                            receiver: lib.diagnostics(receiver),
                            frames_shown,
                            freezes,
                            freeze_ms,
                            audio,
                            audio_accepted: accepted,
                            abr: abr_text.clone(),
                            sent_size: (w, h, fps),
                        };
                        shared.samples.lock().unwrap().push(sample);
                        next_sample += Duration::from_secs(1);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })
            .expect("side thread starts")
    }

    fn audio_pump(packets: Arc<Vec<Vec<u8>>>, sink: usize, shared: Arc<Shared>, seconds: u64) -> thread::JoinHandle<()> {
        thread::Builder::new()
            .name("lossy-stand-audio".to_string())
            .spawn(move || {
                let start = Instant::now();
                for (i, packet) in packets.iter().enumerate() {
                    let due = start + Duration::from_millis(20 * i as u64);
                    if shared.stop.load(Ordering::Relaxed) || due > start + Duration::from_secs(seconds) {
                        break;
                    }
                    let now = Instant::now();
                    if due > now {
                        thread::sleep(due - now);
                    }
                    // SAFETY: the sink context outlives this pump (joined before teardown).
                    unsafe { stand_packet_sink(sink as *mut c_void, packet.as_ptr(), packet.len()) };
                }
            })
            .expect("audio thread starts")
    }

    // ---- Reading the samples ----

    const BURST_INTERVAL: Duration = Duration::from_millis(10);
    const BURST_HEADER: &str = "dir,end_us,span_us,video_rtp_bytes,rtx_rtp_bytes,audio_rtp_bytes,\
padding_rtp_bytes,rtcp_bytes,other_bytes,native_packets,udp_in_packets,wire_in_ip_bytes,policer_drop_packets\n";

    #[derive(Default)]
    struct BurstSnapshot {
        native_bytes: [u64; 6],
        native_packets: u64,
        wire: DirectionCounters,
    }

    fn burst_row(
        csv: &mut String,
        dir: &str,
        end: Duration,
        span: Duration,
        sink: &SinkContext,
        wire: DirectionCounters,
        prev: &mut BurstSnapshot,
    ) {
        write!(csv, "{dir},{},{}", end.as_micros(), span.as_micros()).expect("format burst clock");
        for (counter, previous) in sink.accepted_bytes.iter().zip(&mut prev.native_bytes) {
            let value = counter.load(Ordering::Relaxed);
            write!(csv, ",{}", value - *previous).expect("format media bytes");
            *previous = value;
        }
        let accepted = sink.accepted.load(Ordering::Relaxed);
        let native_packets = accepted - prev.native_packets;
        let packets = wire.received - prev.wire.received;
        let wire_bytes = wire.received_bytes - prev.wire.received_bytes + packets * 28; // IPv4 + UDP
        let drops = wire.dropped_by_policer - prev.wire.dropped_by_policer;
        writeln!(csv, ",{native_packets},{packets},{wire_bytes},{drops}").expect("format packet counters");
        prev.native_packets = accepted;
        prev.wire = wire;
    }

    fn num(value: &serde_json::Value, key: &str) -> f64 {
        value.get(key).and_then(serde_json::Value::as_f64).unwrap_or(0.0)
    }

    fn text(value: &serde_json::Value, key: &str) -> String {
        match value.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        }
    }

    fn limiter(sender: &serde_json::Value) -> &str {
        sender.get("googcc_limiter").and_then(serde_json::Value::as_str).unwrap_or("unavailable")
    }

    struct Direction {
        name: &'static str,
        samples_tx: Vec<Sample>,
        samples_rx: Vec<Sample>,
        wire: Vec<DirectionCounters>,
    }

    const CSV_HEADER: &str = "dir,t,target_kbps,delay_kbps,delay_state,loss_kbps,loss_frac_pct,limiter,abr,sent_WxH@fps,\
enc_kbps,rtp_sent,rtx_sent,nack_rx_seqs,pli_rx,wire_in,wire_lost,wire_qdrop,wire_out,rtp_recv,rtp_lost_cum,rtx_recovered,\
nack_tx_seqs,pli_tx,keyframe_req,fps_shown,freezes,freeze_ms,path_rtt_ms,audio_accepted,audio_concealed_ms,audio_buffer_ms,\
wire_in_bytes,wire_out_bytes,wire_policer_drop,wire_cumulative_max_queue_us,encoder_keyframes";

    const CONTROLLER_COLUMNS: &str = "googcc_sample_ms,googcc_delay_bps,googcc_delay_state,\
googcc_loss_v2_bps,googcc_loss_v2_state,googcc_loss_v2_ready,googcc_inherent_loss,googcc_reported_loss,googcc_ack_bps,\
googcc_pre_pushback_bps,googcc_target_bps,googcc_cwnd_reduce_ratio,googcc_cwnd_bytes,googcc_pacer_queue_bytes,googcc_pacer_queue_ms,\
googcc_pacing_bps,googcc_feedback_age_ms,googcc_propagation_rtt_ms,googcc_alr";

    const ENCODER_COLUMNS: &str = "encoder_target_kbps,encoder_implementation,encoder_qp,\
mft_target_kbps,mft_mean_kbps,mft_reported_mean_bps,mft_reported_vbv_bits,mft_type_fps,mft_input_fps,mft_delta_gain,mft_mean_modifiable,\
mft_rate_failures,encoder_delta_kbps,encoder_keyframe_kbps,encoder_frames,encoder_rate_drops,encoder_rtp_packet_bytes";

    fn rows(direction: &Direction, out: &mut String) {
        let pairs = direction.samples_tx.len().min(direction.samples_rx.len()).min(direction.wire.len());
        for i in 0..pairs {
            let (tx, rx, wire) = (&direction.samples_tx[i], &direction.samples_rx[i], direction.wire[i]);
            let delta = |pick: &dyn Fn(&Sample) -> f64, samples: &[Sample]| {
                pick(&samples[i]) - if i == 0 { 0.0 } else { pick(&samples[i - 1]) }
            };
            let prev_wire = if i == 0 { DirectionCounters::default() } else { direction.wire[i - 1] };
            let s = &tx.sender;
            let r = &rx.receiver;
            out.push_str(&format!(
                "{},{},{:.0},{:.0},{},{:.0},{:.1},{},{},{}x{}@{},{:.0},{:.0},{:.0},{:.0},{:.0},{},{},{},{},{:.0},{:.0},{:.0},{:.0},{:.0},{:.0},{:.0},{},{},{:.0},{:.0},{:.0},{},{},{},{},{},{:.0}",
                direction.name,
                tx.second,
                num(s, "controller_target_bps") / 1000.0,
                num(s, "bwe_delay_bps") / 1000.0,
                num(s, "bwe_delay_state") as i64,
                num(s, "bwe_loss_bps") / 1000.0,
                num(s, "bwe_loss_fraction") * 100.0 / 255.0,
                limiter(s),
                tx.abr.replace(',', ";"),
                tx.sent_size.0, tx.sent_size.1, tx.sent_size.2,
                num(s, "encoded_window_bps") / 1000.0,
                delta(&|x: &Sample| num(&x.sender, "rtp_packets_sent"), &direction.samples_tx),
                delta(&|x: &Sample| num(&x.sender, "module_retransmissions_sent"), &direction.samples_tx),
                delta(&|x: &Sample| num(&x.sender, "rtcp_nack_seq_received"), &direction.samples_tx),
                delta(&|x: &Sample| num(&x.sender, "rtcp_pli_received"), &direction.samples_tx),
                wire.received - prev_wire.received,
                wire.lost_on_line - prev_wire.lost_on_line,
                wire.dropped_by_queue + wire.dropped_by_policer - prev_wire.dropped_by_queue - prev_wire.dropped_by_policer,
                wire.delivered - prev_wire.delivered,
                delta(&|x: &Sample| num(&x.receiver, "rtp_packets_received"), &direction.samples_rx),
                num(r, "receiver_cumulative_lost"),
                delta(&|x: &Sample| num(&x.receiver, "rtx_packets_recovered"), &direction.samples_rx),
                delta(&|x: &Sample| num(&x.receiver, "rtcp_nack_seq_sent"), &direction.samples_rx),
                delta(&|x: &Sample| num(&x.receiver, "rtcp_pli_sent"), &direction.samples_rx),
                delta(&|x: &Sample| num(&x.receiver, "keyframe_requests"), &direction.samples_rx),
                delta(&|x: &Sample| x.frames_shown as f64, &direction.samples_rx),
                rx.freezes,
                rx.freeze_ms,
                num(s, "transport_rtt_us") / 1000.0,
                delta(&|x: &Sample| x.audio_accepted as f64, &direction.samples_rx),
                delta(&|x: &Sample| x.audio.concealed_ms as f64, &direction.samples_rx),
                rx.audio.buffer_ms,
                wire.received_bytes - prev_wire.received_bytes,
                wire.delivered_bytes - prev_wire.delivered_bytes,
                wire.dropped_by_policer - prev_wire.dropped_by_policer,
                wire.max_queue_delay_us,
                delta(&|x: &Sample| num(&x.sender, "encoder_encoded_keyframes"), &direction.samples_tx),
            ));
            for key in CONTROLLER_COLUMNS.split(',') {
                out.push(',');
                out.push_str(&text(s, key));
            }
            writeln!(
                out,
                ",{:.0},\"{}\",{},{:.0},{:.0},{},{},{:.1},{:.1},{:.2},{},{},{:.0},{:.0},{:.0},{:.0},{}",
                num(s, "encoder_last_target_bps") / 1000.0,
                text(s, "encoder_implementation").replace('"', "\"\""),
                text(s, "encoded_frame_qp"),
                num(s, "mft_target_bps") / 1000.0,
                num(s, "mft_mean_bps") / 1000.0,
                text(s, "mft_reported_mean_bps"),
                text(s, "mft_reported_vbv_bits"),
                num(s, "mft_type_fps"),
                num(s, "mft_input_fps"),
                num(s, "mft_delta_gain"),
                text(s, "mft_mean_bitrate_modifiable"),
                text(s, "mft_rate_update_failures"),
                delta(&|x| num(&x.sender, "encoder_delta_bytes"), &direction.samples_tx) * 0.008,
                delta(&|x| num(&x.sender, "encoder_keyframe_bytes"), &direction.samples_tx) * 0.008,
                delta(&|x| num(&x.sender, "encoder_encoded_frames"), &direction.samples_tx),
                delta(&|x| num(&x.sender, "encoder_dropped_by_rate"), &direction.samples_tx),
                text(s, "encoder_rtp_packet_bytes"),
            )
            .expect("format encoder sample");
        }
    }

    /// Steady state over the second half of the call.
    fn summary(direction: &Direction, sink: &SinkContext) -> String {
        let n = direction.samples_tx.len().min(direction.samples_rx.len()).min(direction.wire.len());
        if n < 4 {
            return format!("{}: too few samples ({n})\n", direction.name);
        }
        let from = n / 2;
        let span = (n - 1 - from) as f64;
        let (tx0, tx1) = (&direction.samples_tx[from], &direction.samples_tx[n - 1]);
        let (rx0, rx1) = (&direction.samples_rx[from], &direction.samples_rx[n - 1]);
        let (w0, w1) = (direction.wire[from], direction.wire[n - 1]);
        let mean = |pick: &dyn Fn(&Sample) -> f64| {
            direction.samples_tx[from..n].iter().map(pick).sum::<f64>() / (n - from) as f64
        };
        let mut limiters: std::collections::BTreeMap<&str, u32> = Default::default();
        for sample in &direction.samples_tx[from..n] {
            *limiters.entry(limiter(&sample.sender)).or_default() += 1;
        }
        let d = |a: &serde_json::Value, b: &serde_json::Value, key: &str| num(b, key) - num(a, key);
        let rtp_sent = d(&tx0.sender, &tx1.sender, "rtp_packets_sent");
        let rtp_recv = d(&rx0.receiver, &rx1.receiver, "rtp_packets_received");
        let lost = d(&rx0.receiver, &rx1.receiver, "receiver_cumulative_lost");
        let wire_in = (w1.received - w0.received) as f64;
        let wire_lost = (w1.lost_on_line - w0.lost_on_line + w1.dropped_by_queue + w1.dropped_by_policer - w0.dropped_by_queue - w0.dropped_by_policer) as f64;
        let shown = (rx1.frames_shown - rx0.frames_shown) as f64;
        let concealed = (rx1.audio.concealed_ms - rx0.audio.concealed_ms) as f64;
        format!(
            "{name}: steady (t {t0}..{t1} s): target {target:.0} kbit/s (delay est {delay:.0}, loss est {loss:.0}), \
limiter {limiters:?}; enc {enc:.0} kbit/s; sent {sw}x{sh}@{sf}; \
rtp sent {rs:.0}/s recv {rr:.0}/s, rtp loss seen by receiver {rl:.2} % (cumulative lost {lost:.0}); \
wire {wi:.0} pkt/s in, wire loss {wl:.2} % (line {line}, queue {queue}); \
rtx sent {rtx:.0}, nack seqs rx {nack:.0}, pli rx {pli:.0}, keyframe req {kf:.0}; \
fps shown {fps:.1}, freezes>500ms total {fr} ({frms} ms); path rtt {rtt:.0} ms; \
audio concealed {conc:.1} % ; sink refused total {refused}\n",
            name = direction.name,
            t0 = tx0.second,
            t1 = tx1.second,
            target = mean(&|s| num(&s.sender, "controller_target_bps")) / 1000.0,
            delay = mean(&|s| num(&s.sender, "bwe_delay_bps")) / 1000.0,
            loss = mean(&|s| num(&s.sender, "bwe_loss_bps")) / 1000.0,
            enc = mean(&|s| num(&s.sender, "encoded_window_bps")) / 1000.0,
            sw = tx1.sent_size.0,
            sh = tx1.sent_size.1,
            sf = tx1.sent_size.2,
            rs = rtp_sent / span,
            rr = rtp_recv / span,
            rl = if rtp_recv + lost > 0.0 { lost * 100.0 / (rtp_recv + lost) } else { 0.0 },
            wi = wire_in / span,
            wl = if wire_in > 0.0 { wire_lost * 100.0 / wire_in } else { 0.0 },
            line = w1.lost_on_line - w0.lost_on_line,
            queue = w1.dropped_by_queue + w1.dropped_by_policer - w0.dropped_by_queue - w0.dropped_by_policer,
            rtx = d(&tx0.sender, &tx1.sender, "module_retransmissions_sent"),
            nack = d(&tx0.sender, &tx1.sender, "rtcp_nack_seq_received"),
            pli = d(&tx0.sender, &tx1.sender, "rtcp_pli_received"),
            kf = d(&rx0.receiver, &rx1.receiver, "keyframe_requests"),
            fps = shown / span,
            fr = rx1.freezes,
            frms = rx1.freeze_ms,
            rtt = mean(&|s| num(&s.sender, "transport_rtt_us")) / 1000.0,
            conc = concealed * 100.0 / (span * 1000.0),
            refused = sink.refused.load(Ordering::Relaxed),
        )
    }

    /// The `quic/stats` lines of the trace: rtt, cwnd, loss and the DATAGRAM queue per connection.
    fn quic_summary(trace: &Path) -> (String, String) {
        let body = fs::read_to_string(trace).unwrap_or_default();
        let lines: Vec<&str> = body.lines().filter(|line| line.contains("quic/stats")).collect();
        let field = |line: &str, key: &str| -> Option<f64> {
            let start = line.find(&format!(" {key}="))? + key.len() + 2;
            let rest = &line[start..];
            let end = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
            rest[..end].parse().ok()
        };
        let word = |line: &str, key: &str| -> String {
            line.split_whitespace()
                .find_map(|token| token.strip_prefix(&format!("{key}=")).map(str::to_owned))
                .unwrap_or_else(|| "-".to_owned())
        };
        let mut out = String::new();
        for dir in ["dir=out", "dir=in"] {
            let mine: Vec<&&str> = lines.iter().filter(|line| line.contains(dir)).collect();
            if mine.is_empty() {
                continue;
            }
            let last = mine[mine.len() - 1];
            let q_peak = mine.iter().filter_map(|l| field(l, "dgram_q_peak")).fold(0.0, f64::max);
            let overflow: f64 = mine.iter().filter_map(|l| field(l, "dgram_overflow")).sum();
            let rtts: Vec<f64> = mine.iter().filter_map(|l| field(l, "rtt_ms")).collect();
            let cwnds: Vec<f64> = mine.iter().filter_map(|l| field(l, "cwnd")).collect();
            out.push_str(&format!(
                "quic {dir}: lines {n}, last rtt {rtt:?} ms cwnd {cwnd:?} sent_pkts {sp:?} lost_pkts {lp:?} loss {loss:?} %, \
rtt median {rm:.0} ms, cwnd median {cm:.0} B, dgram_q_peak max {q_peak:.0} B, dgram_overflow sum {overflow:.0} (both counters are per process), \
last mtu {mtu:?} bdp_cap {cap} cap_min_rtt_us {cap_rtt:?}\n",
                n = mine.len(),
                mtu = field(last, "mtu"),
                cap = word(last, "bdp_cap"),
                cap_rtt = field(last, "cap_min_rtt_us"),
                rtt = field(last, "rtt_ms"),
                cwnd = field(last, "cwnd"),
                sp = field(last, "sent_pkts"),
                lp = field(last, "lost_pkts"),
                loss = field(last, "loss_pct"),
                rm = median(rtts),
                cm = median(cwnds),
            ));
        }
        (out, lines.join("\n"))
    }

    fn median(mut values: Vec<f64>) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    }

    /// The `net/congestion` lines of the run: which controller each connection ran.
    fn congestion_lines(trace: &Path) -> String {
        fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.contains("net/congestion"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The bulk workload: one 1:1 attachment from Alice to Bob through the real attachment path
    /// (the same steps as `measure_bulk_attachment` in tests.rs), so the file crosses the forwarder
    /// Alice → Bob. Reports goodput and what the file cost on the wire.
    fn bulk_transfer(
        alice: &Stage5Peer,
        bob: &Stage5Peer,
        forwarder: &ImpairedUdpForwarder,
        profile: &Profile,
        out_dir: &Path,
        label: &str,
    ) -> String {
        let mib: usize = env_or("OMNI_LOSSY_BULK_MIB", "8").parse().expect("OMNI_LOSSY_BULK_MIB is a number");
        let size = mib * 1024 * 1024;
        let source_path = out_dir.join(format!("{label}.bulk-source.bin"));
        let save_path = out_dir.join(format!("{label}.bulk-saved.bin"));
        let _ = fs::remove_file(&save_path);
        // Incompressible, so nothing on the way can make the file cheaper than it is.
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let body: Vec<u8> = (0..size)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        fs::write(&source_path, body).expect("source file written");
        alice
            .app
            .send_attachment(
                bob.dialog_key.as_str(),
                label,
                source_path.to_string_lossy().as_ref(),
                None,
                omni_types::AttachmentMediaProtectionMode::E2eeMedia,
            )
            .expect("alice offers the file");
        let offered = |app: &OmniApp| {
            app.list_messages(alice.dialog_key.as_str()).ok().and_then(|history| {
                history.messages.into_iter().find(|message| message.body == label).and_then(|message| message.attachment)
            })
        };
        wait_for_condition(Duration::from_secs(120), || offered(&bob.app).is_some());
        let offered_id = offered(&bob.app).expect("the offer carries its attachment").message_id;
        let (up_before, down_before) = (forwarder.up_counters(), forwarder.down_counters());
        let started = Instant::now();
        bob.app
            .request_attachment_download(offered_id.as_str(), save_path.to_string_lossy().as_ref())
            .expect("bob asks for the file");
        let limit = Duration::from_secs(env_or("OMNI_LOSSY_BULK_LIMIT_S", "300").parse().expect("seconds"));
        let mut done = false;
        while started.elapsed() < limit {
            if save_path.exists()
                && offered(&bob.app).is_some_and(|a| a.state == omni_types::AttachmentTransferState::Downloaded)
            {
                done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let seconds = started.elapsed().as_secs_f64();
        let (up, down) = (forwarder.up_counters(), forwarder.down_counters());
        let up_bytes = up.received_bytes - up_before.received_bytes;
        let up_pkts = up.received - up_before.received;
        let line_drops = (up.lost_on_line - up_before.lost_on_line)
            + (up.dropped_by_queue - up_before.dropped_by_queue)
            + (up.dropped_by_policer - up_before.dropped_by_policer);
        let arrived = fs::metadata(&save_path).map(|m| m.len() as usize).unwrap_or(0);
        let _ = fs::remove_file(&source_path);
        let _ = fs::remove_file(&save_path);
        format!(
            "bulk {label}: profile {} rate {} B/s policer_burst {} B; file {mib} MiB {} in {seconds:.1} s; \
             goodput {:.2} Mbit/s; wire up {up_bytes} B = {:.3} x file, {up_pkts} pkts, dropped on the line {line_drops} ({:.2} %: \
             loss {}, queue {}, policer {}); wire down {} B; max queue delay {} us\n",
            profile.name,
            profile.rate_bytes_per_sec,
            profile.policer_burst,
            if done { "done" } else { "NOT DONE" },
            if done { size as f64 * 8.0 / seconds / 1e6 } else { arrived as f64 * 8.0 / seconds / 1e6 },
            up_bytes as f64 / size as f64,
            line_drops as f64 * 100.0 / up_pkts.max(1) as f64,
            up.lost_on_line - up_before.lost_on_line,
            up.dropped_by_queue - up_before.dropped_by_queue,
            up.dropped_by_policer - up_before.dropped_by_policer,
            down.received_bytes - down_before.received_bytes,
            up.max_queue_delay_us,
        )
    }

    // ---- The run ----

    #[test]
    #[ignore = "a measuring stand, not a check: needs the media DLL and runs a minute; scripts/lossy-call-stand.ps1"]
    fn lossy_call_stand_measures_a_call_over_an_impaired_path() {
        let _guard = network_test_guard();
        let profile = profile(&env_or("OMNI_LOSSY_PROFILE", "clean"));
        let seconds: u64 = env_or("OMNI_LOSSY_SECONDS", "60").parse().expect("OMNI_LOSSY_SECONDS is a number");
        let content = match env_or("OMNI_LOSSY_CONTENT", "camera").as_str() {
            "camera" => Content::Camera,
            "screen" => Content::Screen,
            "busy" => Content::Busy,
            other => panic!("unknown OMNI_LOSSY_CONTENT {other}"),
        };
        let screen = content == Content::Screen;
        let reorder = if env_or("OMNI_LOSSY_REORDER", "0") == "1" {
            let pct: f64 = env_or("OMNI_LOSSY_REORDER_PCT", "2").parse().expect("OMNI_LOSSY_REORDER_PCT is a number");
            assert!(
                (0.0..=100.0).contains(&pct),
                "OMNI_LOSSY_REORDER_PCT must be between 0 and 100, got {pct}"
            );
            let ms: f64 = env_or("OMNI_LOSSY_REORDER_MS", "10").parse().expect("OMNI_LOSSY_REORDER_MS is a number");
            assert!(
                ms.is_finite() && (0.0..=1000.0).contains(&ms),
                "OMNI_LOSSY_REORDER_MS must be finite and between 0 and 1000, got {ms}"
            );
            Some(Reorder { fraction: pct / 100.0, max_extra: Duration::from_secs_f64(ms / 1000.0) })
        } else {
            None
        };
        let out_dir = PathBuf::from(env_or("OMNI_LOSSY_OUT", &std::env::temp_dir().join("omni-lossy-stand").to_string_lossy()));
        let label = env_or("OMNI_LOSSY_LABEL", profile.name);
        fs::create_dir_all(&out_dir).expect("output directory");
        let default_dll = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../native/omni-webrtc-media/build/Release-libwebrtc/omni_webrtc_media.dll");
        let dll = PathBuf::from(env_or("OMNI_WEBRTC_MEDIA_DLL", &default_dll.to_string_lossy()));

        // 1 ms timers: the forwarder's release times and the pacer both need them. Both the timer
        // resolution and the trace file are RAII-guarded, so a panic mid-run restores them.
        let _timers = HighResolutionTimers::raise();
        let trace = out_dir.join(format!("{label}.trace.log"));
        let _ = fs::remove_file(&trace);
        let trace_file = TraceFileGuard::set(&trace);

        let lib: &'static MediaLibrary = Box::leak(Box::new(MediaLibrary::load(&dll)));
        // SAFETY: an argument-less export.
        let abi = unsafe { (lib.abi_version)() };

        let alice = create_stage5_peer("lossy-alice", "Alice", "Alice PC");
        let bob = create_stage5_peer("lossy-bob", "Bob", "Bob PC");
        link_stage5_contact(&alice.app, &bob, "Bob");
        // Only the stand should start a dial. Multicast can still discover the direct addresses.
        alice.app.start_mesh_no_autoconnect().expect("alice mesh starts");
        bob.app.start_mesh_no_autoconnect().expect("bob mesh starts");

        // Alice reaches Bob ONLY through the forwarder: up = Alice → Bob, down = Bob → Alice.
        let bob_addr = bob.app.mesh.lock().unwrap().as_ref().expect("bob mesh is up").quic_addr();
        let bob_udp = SocketAddr::from(([127, 0, 0, 1], bob_addr.port()));
        // The link is made over `setup_line` and gets the full profile right after (see there why).
        let line = direction(&profile, reorder);
        let setup = setup_line(&profile);
        let forwarder = ImpairedUdpForwarder::start(bob_udp, setup, setup, 0x5EED_0001).expect("forwarder starts");
        let a_hex = alice.app.mesh_node_address_hex().unwrap().expect("alice mesh is up");
        let b_hex = bob.app.mesh_node_address_hex().unwrap().expect("bob mesh is up");
        let bob_node = omni_mesh_runtime::MeshNodeAddress::from_bytes(hex::decode(&b_hex).unwrap().try_into().unwrap());
        // dial_at_within merges the supplied address with the peer book. Pin the UDP leg
        // to the forwarder so the announced loopback addresses cannot join the race.
        alice.app.mesh_runtime().expect("alice mesh runtime")
            .dial_direct_race(bob_node, Some(vec![forwarder.addr()]), None, Some(Duration::from_secs(15)))
            .udp.expect("the UDP leg was requested").expect("alice dials bob through the forwarder");
        wait_for_condition(Duration::from_secs(60), || {
            alice.app.mesh_has_link(&b_hex).unwrap_or(false) && bob.app.mesh_has_link(&a_hex).unwrap_or(false)
        });

        forwarder.set_impairment(line, line);
        alice.app.send_text(&bob.dialog_key, "prime the session").expect("alice sends priming chat");
        wait_for_condition(Duration::from_secs(60), || {
            bob.app.list_messages(alice.dialog_key.as_str()).ok().is_some_and(|history| {
                history.messages.iter().any(|message| message.body == "prime the session")
            })
        });
        if env_or("OMNI_LOSSY_WORKLOAD", "call") == "bulk" {
            let report = bulk_transfer(&alice, &bob, &forwarder, &profile, &out_dir, &label);
            trace_file.stop();
            alice.app.stop_mesh();
            bob.app.stop_mesh();
            let forwarder_addr = forwarder.addr();
            drop(forwarder);
            let (quic, quic_lines) = quic_summary(&trace);
            fs::write(out_dir.join(format!("{label}.quic.log")), &quic_lines).expect("quic lines written");
            assert!(
                !quic_lines.is_empty() && quic_lines.lines().all(|line| line.contains(&format!(" remote={forwarder_addr} "))),
                "the file went around the forwarder {forwarder_addr}"
            );
            let report = format!("{report}{quic}{}\n", congestion_lines(&trace));
            fs::write(out_dir.join(format!("{label}.summary.txt")), &report).expect("summary written");
            print!("{report}");
            return;
        }
        // At 10 ms per sample, ten minutes bounds the in-memory burst CSV.
        assert!((1..=600).contains(&seconds), "call sampling requires 1..=600 seconds");
        let caps = |dialog: &str| {
            let preferred = if profile.name == "vpn-policer12" {
                (1920, 1080, 30)
            } else {
                (1280, 720, 30)
            };
            let mut caps = test_realtime_media_capabilities(
                dialog,
                vec![test_realtime_video_codec(RealtimeVideoCodec::H264, 102, true)],
                preferred,
                (1920, 1080, 30),
            );
            if profile.name == "vpn-policer12" {
                caps.bitrate_level = omni_types::RealtimeVideoBitrateLevel::Max;
            }
            // max_datagram_bytes stays at 1000, what the passport announces (omni-call-media).
            caps.supports_rtcp_feedback = true;
            caps
        };
        alice.app.publish_realtime_media_capabilities(caps(bob.dialog_key.as_str())).expect("alice caps");
        bob.app.publish_realtime_media_capabilities(caps(alice.dialog_key.as_str())).expect("bob caps");
        let negotiated = |app: &OmniApp, dialog: &str| {
            app.get_realtime_media_negotiation(dialog)
                .ok()
                .filter(|snapshot| snapshot.status == RealtimeMediaNegotiationStatus::Negotiated)
        };
        wait_for_condition(Duration::from_secs(60), || {
            negotiated(&alice.app, bob.dialog_key.as_str()).is_some() && negotiated(&bob.app, alice.dialog_key.as_str()).is_some()
        });
        let placed = alice.app.place_call(bob.dialog_key.as_str()).expect("alice calls bob");
        wait_for_condition(Duration::from_secs(60), || {
            current_call(&bob.app).is_some_and(|call| call.state == CallState::Ringing)
        });
        let ringing = current_call(&bob.app).unwrap();
        bob.app.accept_call(&ringing.call_id).expect("bob answers");
        wait_for_condition(Duration::from_secs(60), || {
            current_call(&alice.app).is_some_and(|call| call.call_id == placed.call_id && call.state == CallState::Active)
        });

        // GoogCC's start rate is the session's `bitrate_bps` (omni_webrtc_media.cpp, the transport
        // controller's start_bitrate_bps); the ceiling stays the negotiated rate. A fresh sender
        // starts at min(negotiated, 1.5 Mbit/s), as the shell does
        // (windows-app/src/Omni.Windows.App/Features/Calls/CallVideoService.cs FreshSenderStartBitrateBps).
        let start_bps: Option<u32> = std::env::var("OMNI_LOSSY_START_BPS").ok().and_then(|v| v.trim().parse().ok());
        // Both sides' native call, built as the shell builds it from the selection.
        let build = |app: &OmniApp, dialog: &str| -> NativeSide {
            let snapshot = negotiated(app, dialog).expect("negotiated");
            let selection = snapshot.selected.clone().expect("a selection");
            let video = snapshot.send_video.clone().expect("this side sends video");
            let config = |receiver: bool| {
                format!(
                    r#"{{"lifetime_receiver":{},"codec":"h264","width":{w},"height":{h},"fps":{f},"bitrate_bps":{b},"negotiated_width":{w},"negotiated_height":{h},"negotiated_fps":{f},"negotiated_bitrate_bps":{nb},"encode_vendor_id":0,"decode_vendor_id":0,"decode_software":0,"content_screen":{s},"max_datagram_bytes":{d},"transport_ip_version":4}}"#,
                    u8::from(receiver),
                    w = video.width,
                    h = video.height,
                    f = video.fps,
                    b = start_bps.unwrap_or(video.target_bitrate_bps.min(1_500_000)),
                    nb = video.target_bitrate_bps,
                    s = u8::from(screen),
                    d = selection.max_datagram_bytes,
                )
            };
            let sender = lib.create_session(&config(false));
            let receiver = lib.create_session(&config(true));
            let mut playback = std::ptr::null_mut();
            let mut router = std::ptr::null_mut();
            let mut error = vec![0u8; 1024];
            let mut required = 0usize;
            // SAFETY: valid buffers and out pointers.
            unsafe {
                assert_eq!((lib.playback_create)(c"{\"render\":0}".as_ptr().cast(), &mut playback, error.as_mut_ptr(), error.len(), &mut required), STATUS_OK, "playback_create");
                assert_eq!((lib.router_create)(&mut router), STATUS_OK, "router_create");
                assert_eq!((lib.router_set_sender)(router, sender), STATUS_OK);
                assert_eq!((lib.router_set_receiver)(router, receiver), STATUS_OK);
                assert_eq!((lib.router_set_playback)(router, playback), STATUS_OK);
            }
            let sink = Box::new(SinkContext {
                app: app as *const OmniApp,
                route: app.realtime_media_route(dialog).expect("media route"),
                accepted: AtomicU64::new(0),
                accepted_bytes: Default::default(),
                refused: AtomicU64::new(0),
            });
            let context = &*sink as *const SinkContext as *mut c_void;
            // SAFETY: the context lives in `sink` until the sinks are unset in teardown.
            unsafe {
                assert_eq!((lib.set_packet_sink)(sender, Some(stand_packet_sink), context), STATUS_OK);
                assert_eq!((lib.set_packet_sink)(receiver, Some(stand_packet_sink), context), STATUS_OK);
            }
            let router_address = router as usize;
            app.set_realtime_media_inbound_sink(
                dialog,
                Some(Arc::new(move |packet: &[u8]| {
                    // SAFETY: the router lives until the inbound sink is unwired in teardown.
                    unsafe { (lib.router_deliver)(router_address as *mut c_void, packet.as_ptr(), packet.len()) }
                })),
            )
            .expect("inbound sink wired");
            NativeSide { sender, receiver, playback, router, sink }
        };
        let a_side = build(&alice.app, bob.dialog_key.as_str());
        let b_side = build(&bob.app, alice.dialog_key.as_str());
        let a_video = negotiated(&alice.app, bob.dialog_key.as_str()).unwrap().send_video.unwrap();
        let b_video = negotiated(&bob.app, alice.dialog_key.as_str()).unwrap().send_video.unwrap();

        let audio = Arc::new(audio_packets(lib, seconds));
        let a_shared = Arc::new(Shared { stop: AtomicBool::new(false), samples: Mutex::new(Vec::new()) });
        let b_shared = Arc::new(Shared { stop: AtomicBool::new(false), samples: Mutex::new(Vec::new()) });
        let mut prev_a = BurstSnapshot { wire: forwarder.up_counters(), ..Default::default() };
        let mut prev_b = BurstSnapshot { wire: forwarder.down_counters(), ..Default::default() };
        let started = Instant::now();
        let threads = vec![
            run_side(lib, Handles(a_side.sender, a_side.receiver, a_side.playback), Arc::clone(&a_shared), content,
                (a_video.width as usize, a_video.height as usize, a_video.fps), 11, started, seconds),
            run_side(lib, Handles(b_side.sender, b_side.receiver, b_side.playback), Arc::clone(&b_shared), content,
                (b_video.width as usize, b_video.height as usize, b_video.fps), 22, started, seconds),
            audio_pump(Arc::clone(&audio), &*a_side.sink as *const SinkContext as usize, Arc::clone(&a_shared), seconds),
            audio_pump(Arc::clone(&audio), &*b_side.sink as *const SinkContext as usize, Arc::clone(&b_shared), seconds),
        ];
        // Sample the boundaries before QUIC and at the forwarder on the same clock.
        // Report the actual interval so a delayed wake is visible in the burst CSV.
        let mut burst_csv = String::from(BURST_HEADER);
        let mut previous = Duration::ZERO;
        let mut next_sample = BURST_INTERVAL;
        let mut next_second = Duration::from_secs(1);
        let mut up = Vec::new();
        let mut down = Vec::new();
        let end = Duration::from_secs(seconds);
        while previous < end {
            let due = started + next_sample.min(next_second).min(end);
            thread::sleep(due.saturating_duration_since(Instant::now()));
            let elapsed = started.elapsed();
            let wire_a = forwarder.up_counters();
            let wire_b = forwarder.down_counters();
            burst_row(&mut burst_csv, "A->B", elapsed, elapsed - previous, &a_side.sink, wire_a, &mut prev_a);
            burst_row(&mut burst_csv, "B->A", elapsed, elapsed - previous, &b_side.sink, wire_b, &mut prev_b);
            previous = elapsed;
            next_sample += BURST_INTERVAL;
            if next_sample <= elapsed {
                next_sample = elapsed + BURST_INTERVAL;
            }
            if elapsed >= next_second {
                up.push(wire_a);
                down.push(wire_b);
                next_second += Duration::from_secs(1);
            }
        }
        for thread in threads {
            thread.join().expect("stand thread");
        }

        // Teardown: unwire the core, unset the sinks, then destroy (the router before the sessions).
        alice.app.set_realtime_media_inbound_sink(bob.dialog_key.as_str(), None).expect("unwire alice");
        bob.app.set_realtime_media_inbound_sink(alice.dialog_key.as_str(), None).expect("unwire bob");
        for side in [&a_side, &b_side] {
            // SAFETY: live handles, destroyed once, after nothing can call into them.
            unsafe {
                (lib.set_packet_sink)(side.sender, None, std::ptr::null_mut());
                (lib.set_packet_sink)(side.receiver, None, std::ptr::null_mut());
                (lib.router_destroy)(side.router);
                (lib.session_destroy)(side.sender);
                (lib.session_destroy)(side.receiver);
                (lib.playback_destroy)(side.playback);
            }
        }
        let _ = alice.app.hang_up_call(&placed.call_id);
        trace_file.stop();
        alice.app.stop_mesh();
        bob.app.stop_mesh();
        let (up_total, down_total) = (forwarder.up_counters(), forwarder.down_counters());
        let forwarder_addr = forwarder.addr();
        drop(forwarder);

        let a_samples = a_shared.samples.lock().unwrap().clone();
        let b_samples = b_shared.samples.lock().unwrap().clone();
        let a_to_b = Direction { name: "A->B", samples_tx: a_samples.clone(), samples_rx: b_samples.clone(), wire: up };
        let b_to_a = Direction { name: "B->A", samples_tx: b_samples, samples_rx: a_samples, wire: down };
        let mut csv = format!("{CSV_HEADER},{CONTROLLER_COLUMNS},{ENCODER_COLUMNS}\n");
        rows(&a_to_b, &mut csv);
        rows(&b_to_a, &mut csv);
        fs::write(out_dir.join(format!("{label}.csv")), &csv).expect("csv written");
        fs::write(out_dir.join(format!("{label}.burst.csv")), &burst_csv).expect("burst csv written");
        let (quic, quic_lines) = quic_summary(&trace);
        fs::write(out_dir.join(format!("{label}.quic.log")), &quic_lines).expect("quic lines written");
        let knobs: Vec<String> = ["OMNI_QUIC_CC", "OMNI_QUIC_QUEUE_BUDGET_MS", "OMNI_QUIC_DATAGRAM_SEND_BUFFER_BYTES"]
            .iter()
            .map(|name| format!("{name}={}", std::env::var(name).unwrap_or_else(|_| "default".to_string())))
            .collect();
        let a_other = a_side.sink.accepted_bytes[OTHER_MEDIA_BYTE_COLUMN].load(Ordering::Relaxed);
        let b_other = b_side.sink.accepted_bytes[OTHER_MEDIA_BYTE_COLUMN].load(Ordering::Relaxed);
        let reorder_text = match reorder {
            Some(reorder) => format!("{:.2} % max {:?}", reorder.fraction * 100.0, reorder.max_extra),
            None => "off".to_string(),
        };
        let mut report = format!(
            "run {label}: profile {} rtt {:?} +-{:?} loss {:?} rate {} B/s queue {:?} reorder {reorder_text} content {} abi {abi} knobs [{}]\n\
             video A {}x{}@{} {} bps, B {}x{}@{} {} bps\n\
             wire total up {up_total:?}\nwire total down {down_total:?}\n\
             sink A accepted {} refused {} other {a_other} B; sink B accepted {} refused {} other {b_other} B\n",
            profile.name, profile.rtt, profile.rtt_jitter, profile.loss, profile.rate_bytes_per_sec, profile.queue,
            format!("{content:?}").to_lowercase(), knobs.join(" "),
            a_video.width, a_video.height, a_video.fps, a_video.target_bitrate_bps,
            b_video.width, b_video.height, b_video.fps, b_video.target_bitrate_bps,
            a_side.sink.accepted.load(Ordering::Relaxed), a_side.sink.refused.load(Ordering::Relaxed),
            b_side.sink.accepted.load(Ordering::Relaxed), b_side.sink.refused.load(Ordering::Relaxed),
        );
        report.push_str(&summary(&a_to_b, &a_side.sink));
        report.push_str(&summary(&b_to_a, &b_side.sink));
        report.push_str(&quic);
        report.push_str(&congestion_lines(&trace));
        report.push('\n');
        if let Some(last) = a_to_b.samples_tx.last() {
            report.push_str(&format!("A sender abr_reason_history: {}\n", text(&last.sender, "abr_reason_history")));
        }
        fs::write(out_dir.join(format!("{label}.summary.txt")), &report).expect("summary written");
        std::io::stdout().write_all(report.as_bytes()).expect("print summary");
        assert_eq!((a_other, b_other), (0, 0), "unclassified native media bytes; see {label}.burst.csv");

        // The only checks: the call ran and every byte of it crossed the forwarder. Both ends'
        // QUIC stats name the forwarder as the remote, and its final counters cover both senders.
        // A datagram can still be in loopback/receive-thread transit at shutdown. Allow one
        // Ethernet-sized UDP payload per direction for that race.
        let mut stats_lines = 0;
        for line in quic_lines.lines() {
            stats_lines += 1;
            assert!(
                line.contains(&format!(" remote={forwarder_addr} ")),
                "the call went around the forwarder {forwarder_addr}: {line}"
            );
        }
        assert!(stats_lines > 0, "no quic/stats lines in {}", trace.display());
        let udp_tx = |dir: &str| -> u64 {
            quic_lines
                .lines()
                .rev()
                .find(|line| line.contains(dir))
                .and_then(|line| line.split_whitespace().find_map(|t| t.strip_prefix("udp_tx=")))
                .and_then(|value| value.trim_end_matches('B').parse().ok())
                .unwrap_or_else(|| panic!("missing udp_tx for {dir} in {}", trace.display()))
        };
        let (a_tx, b_tx) = (udp_tx("dir=out"), udp_tx("dir=in"));
        let shutdown_slack = PathImpairment::ETHERNET_UDP_PAYLOAD as u64;
        assert!(
            a_tx.saturating_sub(up_total.received_bytes) <= shutdown_slack &&
            b_tx.saturating_sub(down_total.received_bytes) <= shutdown_slack,
            "the call went around the forwarder: wire up {} B / A's QUIC sent {a_tx} B, wire down {} B / B's QUIC sent {b_tx} B",
            up_total.received_bytes,
            down_total.received_bytes
        );
        assert!(a_to_b.samples_rx.last().is_some_and(|s| s.frames_shown > 0), "B never showed a frame");
    }
}
