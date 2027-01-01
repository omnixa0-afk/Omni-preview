#pragma once

#include <stddef.h>
#include <stdint.h>

#if defined(_WIN32)
#if defined(OMNI_WEBRTC_MEDIA_BUILDING_DLL)
#define OMNI_WEBRTC_MEDIA_API __declspec(dllexport)
#else
#define OMNI_WEBRTC_MEDIA_API __declspec(dllimport)
#endif
#else
#define OMNI_WEBRTC_MEDIA_API __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* Also written into the probe JSON literals in omni_webrtc_media.cpp (the no-backend and the
 * factory-failure answers) — bump those together with this. */
/* ABI 35 (stage 5b): webrtc::Call is the only media path; audio_playback_push_rtp_packet and
 * audio_playback_set_target_playout_delay_ms are gone with the old audio receive. */
/* ABI 37: a computer's sound — capture key "computer_sound", playback key "stereo",
 * audio_playback_set_volume. */
/* ABI 38: a screen share's sound, a second audio track of the call — capture key "computer_sound" = 2,
 * audio_playback_set_share_volume, audio_playback_share_sound. */
/* ABI 40: a screen frame says where its monitor is. */
#define OMNI_WEBRTC_MEDIA_ABI_VERSION 40u

typedef enum OmniWebRtcMediaStatus {
    OMNI_WEBRTC_MEDIA_STATUS_OK = 0,
    OMNI_WEBRTC_MEDIA_STATUS_INVALID_ARGUMENT = 1,
    OMNI_WEBRTC_MEDIA_STATUS_BUFFER_TOO_SMALL = 2,
    OMNI_WEBRTC_MEDIA_STATUS_NOT_IMPLEMENTED = 3,
    OMNI_WEBRTC_MEDIA_STATUS_INTERNAL_ERROR = 4,
    /* render_attached_video only (ABI 28): the video moved to a new D3D11 device (the old one was
     * lost) and has no swapchain there. The caller attaches again — attach_video_renderer makes the
     * swapchain on the new device — and binds the returned one to its panel. Returned on every tick
     * until it does. */
    OMNI_WEBRTC_MEDIA_STATUS_SWAPCHAIN_LOST = 5
} OmniWebRtcMediaStatus;

typedef struct OmniWebRtcMediaSession OmniWebRtcMediaSession;

/*
 * ИСХОДЯЩИЕ ПАКЕТЫ (ABI 13, 2026-09-26). Каждый пакет, который выпускает сессия или захват звука
 * (RTP отправителя, RTCP приёмника, Opus), отдаётся сюда СРАЗУ, на том потоке, который его
 * выпустил, — как `Transport::SendRtp` у апстрима отдаёт пакет в сокет. Получатель — функция ядра
 * `omni_realtime_media_packet_sink` со своим контекстом; оболочка только связывает их при старте
 * звонка. Очереди, которую оболочка выгребала таймером, больше нет — см.
 * docs/bugs/media-rode-the-shells-timer.md.
 *
 * Функция зовётся под замком получателя: после `set_packet_sink(…, NULL, NULL)` вызовов в полёте
 * нет, и контекст можно освобождать. Пакеты, выпущенные без получателя, теряются и считаются
 * (`packets_unrouted` в диагностике).
 */
typedef void (*OmniWebRtcMediaPacketSink)(void* context, const uint8_t* packet, size_t packet_len);

/*
 * Структурных событий управления больше нет (ABI 19, 2026-10-03): NACK, PLI, RR, SR и XR — настоящий
 * RTCP модулей сессии, уходит тем же получателем пакетов, что и медиа. Оболочка в обратной связи
 * не участвует. См. docs/bugs/media-rode-the-shells-timer.md, шаги 3–5.
 */

typedef enum OmniWebRtcMediaAbrState {
    OMNI_WEBRTC_MEDIA_ABR_STATE_STABLE = 0,
    OMNI_WEBRTC_MEDIA_ABR_STATE_HOLD_CONGESTED_PROBE = 1,
    OMNI_WEBRTC_MEDIA_ABR_STATE_HOLD_MODERATE_PROBE = 2,
    OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_LOCAL_PROCESSING = 3,
    OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_CONGESTED = 4,
    OMNI_WEBRTC_MEDIA_ABR_STATE_DOWN_MODERATE = 5,
    OMNI_WEBRTC_MEDIA_ABR_STATE_UP_STABLE = 6
} OmniWebRtcMediaAbrState;

typedef struct OmniWebRtcMediaAbrTarget {
    uint32_t changed;
    uint32_t target_bitrate_bps;
    uint32_t target_fps;
    uint32_t target_width;
    uint32_t target_height;
    uint32_t state;
} OmniWebRtcMediaAbrTarget;

OMNI_WEBRTC_MEDIA_API uint32_t omni_webrtc_media_abi_version(void);

/* Process-wide lifecycle counters. Reading them does not open a session or probe hardware.
 * Session config "lifetime_receiver":1 includes that session in the receiver subset.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_process_objects_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_probe_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len);

/*
 * ABI 25: what the probe's answer depends on, as JSON, read without opening a codec (~0.25 s cold,
 * against the probe's seconds): every display adapter with its user-mode driver version, every
 * registered hardware video encoder and every video decoder MFT, and this library's ABI. The shell keeps
 * the last probe result together with this fingerprint and re-runs the probe only when it differs
 * or a call's hardware failed. On non-Windows builds: {"abi":N}.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_probe_fingerprint_json(
    char* buffer,
    size_t buffer_len,
    size_t* required_len);

/*
 * ABI 25: tell this process which hardware encoder MFT a probe verified for `codec` ("h264",
 * "h265", "av1") — the probe JSON's `verified_encoders`. One call per name, in the JSON's order: every
 * card has its own proven encoder, the first is the one a call takes when no card is asked for. A
 * probe taken from the shell's stored proof did not run in this process, so the shell hands the
 * names back with this. INVALID_ARGUMENT for an unknown codec, NOT_IMPLEMENTED without the
 * Windows hardware path.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_remember_verified_encoder(
    const char* codec,
    const char* encoder_name);

/*
 * ABI 32: a video call is coming (ringing, camera starting). When a verified encoder is NVIDIA NVENC,
 * wakes the NVIDIA card in the background and keeps it awake for a while, so the call's encoder does
 * not wait seconds for a sleeping hybrid-laptop card. Returns at once. NOT_IMPLEMENTED without the
 * Windows hardware path.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_prepare_video_encode(void);

/* Optional config "transport_ip_version": 4 or 6 for QUIC, 0 for in-process RTP.
 * Omit it when the QUIC path's address family is unknown; the session budgets for IPv6.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_create(
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);

OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_session_destroy(
    OmniWebRtcMediaSession* session);

/* ABI 29: one webrtc::Call for a 1:1 call. A session created on a call hub is in call mode, and its
 * stream (send, or receive for "lifetime_receiver":1) is made in the hub's Call when it is set on a
 * router that has the hub (router_set_call_hub, then router_set_sender / router_set_receiver). A
 * session set in a role takes it over from the previous one, which keeps running without a stream
 * until destroyed; RTP numbering and the rate estimate carry over. With a hub the router hands the
 * call's video and RTCP to the hub, not to the sessions. With a hub, router_set_sender / _receiver
 * refuse (INVALID_ARGUMENT) a session not made on it or not in that role, and answer INTERNAL_ERROR
 * when the session could not take its stream (being destroyed, or the Call refused it). Sessions
 * and routers hold the hub; destroy only drops the caller's reference and invalidates the handle.
 * Not for group mode. */
typedef struct OmniWebRtcMediaCallHub OmniWebRtcMediaCallHub;
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_call_hub_create(
    OmniWebRtcMediaCallHub** out_hub,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_call_hub_destroy(OmniWebRtcMediaCallHub* hub);
/* ABI 34. Whether the call's path to the peer is up (non-zero) or down (zero): the transport's word,
 * passed to Call::SignalChannelNetworkState for audio and video. Down pauses the pacer and the
 * encoders and keeps the rate estimate from decaying through a gap; up resumes them and probes.
 * A Call starts up. Repeating the current state does nothing. Returns when the Call has it. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_call_hub_set_network_up(
    OmniWebRtcMediaCallHub* hub,
    int up);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaSession** out_session,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);

/* ABI 26: a pushed frame carries no time. The session stamps its capture time itself, on the clock
 * libwebrtc inside it reads, at the moment of the push — strictly after the previous frame. The
 * shell used to pass Unix wall-clock microseconds, which the encoder clamped to its own clock on
 * every frame. update_abr lost its sample for the same reason: its only field was the shell's
 * clock for the ABR tick; the session now ticks on its own clock. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_push_i420_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* y_plane,
    int32_t y_stride,
    const uint8_t* u_plane,
    int32_t u_stride,
    const uint8_t* v_plane,
    int32_t v_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_push_nv12_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* y_plane,
    int32_t y_stride,
    const uint8_t* uv_plane,
    int32_t uv_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_push_bgra_frame(
    OmniWebRtcMediaSession* session,
    const uint8_t* bgra,
    int32_t bgra_stride,
    int32_t width,
    int32_t height,
    int32_t force_keyframe);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_set_rates(
    OmniWebRtcMediaSession* session,
    int32_t bitrate_bps,
    int32_t fps);
/* ABI 23: a new bitrate ceiling on a live sender session (the negotiated target changed, e.g.
 * Settings -> Calls -> bitrate level). The congestion controller keeps its estimate; a target above
 * the new ceiling drops to it at once. No new encoder, no keyframe. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_set_max_bitrate(
    OmniWebRtcMediaSession* session,
    int32_t max_bitrate_bps);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_request_keyframe(
    OmniWebRtcMediaSession* session);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_set_packet_sink(
    OmniWebRtcMediaSession* session,
    OmniWebRtcMediaPacketSink sink,
    void* context);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_push_rtp_packets(
    OmniWebRtcMediaSession* session,
    const uint8_t* buffer,
    size_t buffer_len,
    uint32_t packet_count);

/*
 * Оценка канала по фактической доставке (RFC 8888). Приёмник копит времена прибытия и отдаёт
 * готовый отчёт тем же путём, что и остальной RTCP приёмника (OmniWebRtcMediaPacketSink). Раньше
 * он ехал управляющим каналом, который оболочка опрашивала раз в 50 мс с обеих сторон, и эти два
 * периода целиком входили в измеренный медиа-RTT (замер на loopback: 87–164 мс при пути 0.1 мс).
 *
 * На принимающей стороне отчёт узнаётся по RTCP-заголовку (тип 205, формат 11) и отдаётся
 * ОТПРАВЛЯЮЩЕЙ сессии через apply_transport_feedback — приёмной он не адресован. Отдельный вход
 * нужен и после переезда: помимо байтов сборщику он меряет проход туда-обратно, чего обычный
 * push_rtp_packets не делает.
 *
 * Без этого GoogCC строит оценку по потерям и RTT, то есть узнаёт о заторе по его последствиям.
 */

/*
 * Проход туда-обратно, измеренный ОТПРАВЛЯЮЩЕЙ половиной по отчётам о доставке, — для диагностики
 * (`pathRtt`). Приёмной половине RTT больше не переносят (до ABI 17 это делала оболочка через
 * apply_measured_rtt_us): её модуль меряет его сам по XR RRTR/DLRR, как апстрим для потока без
 * отправки (`receiver_rtt_ms` в диагностике).
 * transport_rtt_us отдаёт -1, пока не измерено ни разу (ноль означал бы «меньше микросекунды»).
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_transport_rtt_us(
    OmniWebRtcMediaSession* session,
    int64_t* out_rtt_us);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_apply_transport_feedback(
    OmniWebRtcMediaSession* session,
    const uint8_t* data,
    size_t data_len);

/*
 * #5 increment 3a (2026-06-01): GPU video renderer (SwapChainPanel) session FFI. Additive
 * (no ABI bump). attach creates a composition swapchain sized width x height and returns its
 * IDXGISwapChain1* via out_swapchain (the C# layer binds it to a WinUI SwapChainPanel through
 * ISwapChainPanelNative::SetSwapChain on the UI thread, then Releases the returned pointer).
 * render_attached_video renders the most recent decoded frame to the swapchain + Presents;
 * resize matches the panel size; detach releases the swapchain. These calls must be SERIALISED
 * against each other by the caller, but not pinned to one thread: the D3D11 device is
 * multithread-protected (the decoder MFT already decodes on its own thread) and only
 * ISwapChainPanelNative::SetSwapChain — on the caller's side of the attach — needs the UI thread.
 * render_attached_video in particular should NOT run on a UI thread; present it on the display's
 * clock from a thread of its own (docs/decisions/video-presentation-thread.md).
 * NOT_IMPLEMENTED on non-Windows / no-libwebrtc builds.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_attach_video_renderer(
    OmniWebRtcMediaSession* session,
    int32_t width,
    int32_t height,
    void** out_swapchain);

/*
 * Android only: the window the received pictures are drawn into (an ANativeWindow*), NULL to let it go.
 * Returns once nothing is drawn into the previous one, so the shell calls it before a surface goes.
 * render_attached_video and detach_video_renderer then work as above; a resize needs no call.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_attach_window(
    OmniWebRtcMediaSession* session,
    void* window);

/*
 * `out_presented` (may be NULL) reports whether a NEW decoded frame actually reached the
 * swapchain this tick. "Nothing to draw" and "drew a frame" both return OK, so a caller that
 * needs to know whether remote video is still LIVE must read this rather than infer it from
 * the tick happening: the tick is a display-paced clock, so it keeps firing long after video
 * stopped.
 *
 * OMNI_WEBRTC_MEDIA_STATUS_SWAPCHAIN_LOST: see the status. Only a "media_engine":"call" session
 * returns it (its decoder replaces a lost device on its own); nothing was drawn.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_render_attached_video(
    OmniWebRtcMediaSession* session,
    bool* out_presented);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_resize_attached_video(
    OmniWebRtcMediaSession* session,
    int32_t width,
    int32_t height);

/*
 * ABI 25: composition-scale compensation for the attached swapchain (2026-11-21). scale_x/scale_y is the
 * INVERSE of the WinUI SwapChainPanel's CompositionScaleX/Y (identity 1.0 at 100%, 0.8 at 125%).
 * The panel lays the swapchain out in DIPs and applies its DPI scale on top, so a backbuffer sized
 * in physical pixels is otherwise drawn `scale` times too large and the right/bottom of the picture
 * is clipped. Call it right after attach_video_renderer and again on every composition-scale
 * change. resize_attached_video only resizes the buffers (it does not touch the matrix); the shell
 * sets the matrix again after every resize, so a DPI change that came with the resize is covered.
 * NOT_IMPLEMENTED on non-Windows / no-libwebrtc builds.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_set_video_matrix(
    OmniWebRtcMediaSession* session,
    float scale_x,
    float scale_y);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_detach_video_renderer(
    OmniWebRtcMediaSession* session);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_update_abr(
    OmniWebRtcMediaSession* session,
    OmniWebRtcMediaAbrTarget* target);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_drain_i420_frame(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    int32_t* width,
    int32_t* height,
    uint32_t* rtp_timestamp,
    int64_t* timestamp_us,
    size_t* required_len);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_drain_bgra_frame(
    OmniWebRtcMediaSession* session,
    uint8_t* buffer,
    size_t buffer_len,
    int32_t* width,
    int32_t* height,
    uint32_t* rtp_timestamp,
    int64_t* timestamp_us,
    size_t* required_len);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_session_diagnostics_json(
    OmniWebRtcMediaSession* session,
    char* buffer,
    size_t buffer_len,
    size_t* required_len);

/*
 * Wave 3 (2026-05-16): libyuv-backed pixel ops. These replace the managed
 * bilinear in windows-app/Features/Calls/CallVideoFrameScaler.cs — moves
 * ~225 MB/s of pointer-arithmetic off the C# hot path onto native SSE2/AVX2
 * paths inside libyuv.
 *
 * All three exports return INVALID_ARGUMENT for null pointers / non-positive
 * dimensions, INTERNAL_ERROR on libyuv failure, NOT_IMPLEMENTED in builds
 * compiled without libwebrtc/libyuv linkage.
 *
 * Bilinear filter is used throughout (libyuv::kFilterBilinear); same quality
 * as the previous managed implementation.
 *
 * BGRA layout: byte order B, G, R, A (matches WriteableBitmap.PixelFormat
 * == Bgra8 and libyuv's "ARGB" naming on little-endian).
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_scale_bgra(
    const uint8_t* src_bgra,
    int32_t src_stride,
    int32_t src_width,
    int32_t src_height,
    uint8_t* dst_bgra,
    int32_t dst_stride,
    int32_t dst_width,
    int32_t dst_height);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_scale_nv12(
    const uint8_t* src_y,
    int32_t src_y_stride,
    const uint8_t* src_uv,
    int32_t src_uv_stride,
    int32_t src_width,
    int32_t src_height,
    uint8_t* dst_y,
    int32_t dst_y_stride,
    uint8_t* dst_uv,
    int32_t dst_uv_stride,
    int32_t dst_width,
    int32_t dst_height);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_nv12_to_bgra(
    const uint8_t* src_y,
    int32_t src_y_stride,
    const uint8_t* src_uv,
    int32_t src_uv_stride,
    uint8_t* dst_bgra,
    int32_t dst_stride,
    int32_t width,
    int32_t height);

/*
 * Audio Phase 2a-step3 (2026-05-21): in-process smoke shim exposed for
 * the CMake smoke target. Returns OK iff a freshly-created OmniAudioSender
 * encodes 20 ms of silence into at least one RTP packet whose header
 * carries version=2, payload type 111 (opus), and SSRC 0x4F4D4E41 ("OMNA").
 * Returns NOT_IMPLEMENTED on non-Windows / no-libwebrtc builds where the
 * sender + opus dependencies are not linked. Not part of the production
 * C# surface — the real send path lands in Phase 2a-step4.
 * See docs/decisions/audio-phase-1-adoption.md.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_roundtrip(void);

/*
 * Audio Phase 2a-step3 (2026-05-21): WASAPI capture → OmniAudioSender
 * wiring smoke. Constructs both, binds the capture callback to PushPcm,
 * Start/Sleep/Stop, then drains the sender. Returns OK on no crash and
 * — if any RTP packets were emitted — their headers carry the expected
 * audio version/PT/SSRC. Headless-safe: zero packets from a missing or
 * format-diverging capture endpoint is an accepted outcome. Returns
 * NOT_IMPLEMENTED on non-Windows / no-libwebrtc builds.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_capture_to_sender(void);

/*
 * Audio Phase 2b-step1 (2026-05-23): WASAPI render lifecycle smoke.
 * Start the render endpoint, write 20 ms of silent PCM, sleep, Stop.
 * Headless-safe: if no render endpoint exists Start fails and we
 * report the underlying HRESULT via stderr without flagging the smoke.
 * Returns NOT_IMPLEMENTED on non-Windows builds.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_render_lifecycle(void);

/*
 * The voice-message Opus encoder (OmniAudioSender): 200 ms of a tone into RTP packets of our audio
 * payload type, decoded back with libopus. OK when the tone comes out.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_audio_sender_roundtrip(void);

/*
 * #5 increment 1a (2026-06-01): D3D11 offscreen render + readback smoke. Proves the GPU
 * render-target + staging readback path headlessly (no display). Returns OK on success,
 * INTERNAL_ERROR if the D3D device/readback fails, NOT_IMPLEMENTED off-Windows.
 * See docs/decisions/video-render-architecture.md.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_solid_readback(void);

/*
 * #5 increment 1b (2026-06-01): GPU I420->RGB matches libyuv (golden, headless). Renders
 * uniform-color I420 frames through the BT.601 pixel shader and asserts each pixel is within
 * tolerance of libyuv::I420ToARGB. Validates the conversion math without a display. Needs
 * libyuv (libwebrtc build); returns NOT_IMPLEMENTED otherwise.
 */
/*
 * detail (optional, may be NULL) — то же, что у NV12-варианта, и по той же причине. Здесь тоже три
 * разных отказа — сбой рисования, сбой libyuv и настоящее расхождение пикселей — возвращались одним
 * INTERNAL_ERROR без единого слова. Флейк 2026-08-23 сработал именно в I420 и не сказал ничего,
 * тогда как NV12-вариант к тому моменту уже умел объяснять себя.
 */
/* ВИРТУАЛЬНЫЕ ЧАСЫ — ТОЛЬКО ДЛЯ СТЕНДОВ (#59).
 *
 * Пока они включены, всё внутри библиотеки живёт на времени, которое двигает вызывающий:
 * задачи очередей, таймеры пейсера и RTCP срабатывают внутри advance, а не сами по себе.
 * Прогон становится детерминированным и перестаёт зависеть от загрузки машины — ровно та
 * проблема, из-за которой замеры 2026-08-24 оказались несравнимыми между собой.
 *
 * Включать ДО создания сессий и выключать ПОСЛЕ их разрушения: подмена часов действует на
 * окружение, которое сессия берёт при создании.
 *
 * В продукте не используется. Аппаратный кодировщик и D3D11 живут на настоящем времени и под
 * виртуальными часами не меряются — эти стенды остаются на реальных. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_begin(void);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_advance_ms(
    int64_t duration_ms);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_test_simulated_time_end(void);

/* SKEWED ENVIRONMENT CLOCK — STANDS ONLY, never called by the product.
 *
 * Sessions created after this call get a libwebrtc environment clock that runs offset_ms ahead of
 * (negative: behind) the real clock. It models a machine where libwebrtc's clock (timeGetTime on
 * Windows) and QueryPerformanceCounter disagree, as they did by 8.5 s on a laptop after sleep.
 * 0 removes the skew. A session built on a skew sees a change at once (its clock jumps), so stands
 * change it between sessions. |offset_ms| <= 60000;
 * refused while virtual time is on. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_test_environment_clock_offset_ms(
    int64_t offset_ms);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_i420_matches_libyuv(
    char* detail,
    size_t detail_len);

/*
 * #5 increment 2 (2026-06-01): composition-swapchain render path. Creates a
 * CreateSwapChainForComposition swapchain, renders an I420 frame to its backbuffer and (without
 * Present) reads it back, asserting it matches libyuv. Proves the swapchain render path
 * headlessly; SetSwapChain-to-panel + the visible Present are validated live. Swapchain-create
 * failure is tolerated (headless/locked GPUs). NOT_IMPLEMENTED without libwebrtc/libyuv.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_swapchain_i420(void);

/*
 * 2026-11-29: the probe's parallel waves degrade to one thread instead of losing a capability — a
 * stage that fails only beside others is retried alone and counts as working; one that fails alone
 * stays failed; one worker retries nothing. Also checks the stored-proof exports (fingerprint
 * shape, refused arguments). NOT_IMPLEMENTED without libwebrtc.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_probe_wave(void);

/*
 * Task #84 (2026-06-06): HW H.264 decode (Media Foundation / DXVA, D3D11 mode) golden smoke.
 * MF-HW-encodes NV12 color-bars, HW-decodes them into an NV12 D3D11 texture, reads back the Y
 * plane and asserts the color-bar pattern survived. NOT_IMPLEMENTED (skip) when the machine has
 * no HW H.264 encoder/decoder MFT — HW decode is optional; SW OpenH264 is the mandatory fallback.
 * See docs/decisions/media-hw-efficiency-and-device-codec-selection.md.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_mf_h264_hw_decode(void);

/*
 * Stage 1a of the move to webrtc::Call (docs/decisions/webrtc-call-migration.md): the hardware decoder
 * as a webrtc::VideoDecoder, its frames as D3D11 textures, presented by a sink — driven WITHOUT Call.
 * One scenario per call. Input is H.264 (AV1 for the software scenario) encoded up front from the
 * caller's source frames, then fed at `fps` on a decode queue; a presenter thread ticks at 60 Hz.
 * NOT_IMPLEMENTED (skip) when the machine has no hardware H.264 encoder/decoder. Stands only.
 */
typedef enum OmniWebRtcMediaCallHwDecodeScenario {
    /* Swapchain attached: native frames drawn from their textures, no CPU readback. */
    OMNI_CALL_HW_DECODE_NATIVE_PRESENT = 1,
    /* No swapchain: every frame read back through ToI420(); `decoded` gets each picture. */
    OMNI_CALL_HW_DECODE_READBACK = 2,
    /* Frames held downstream until the pool is empty: drops are counted, decoding resumes on release. */
    OMNI_CALL_HW_DECODE_POOL_EXHAUSTION = 3,
    /* The device is declared lost twice (3 and 40 frames after a key frame). */
    OMNI_CALL_HW_DECODE_DEVICE_LOSS = 4,
    /* No hardware allowed: the factory gives dav1d for AV1 and nothing for H.264/HEVC. */
    OMNI_CALL_HW_DECODE_AV1_SOFTWARE = 5,
    /* The legacy receive sequence on the same input (decode on the shell tick, one render texture). */
    OMNI_CALL_HW_DECODE_LEGACY_SHAPE = 6,
    /* AV1 with a hardware decoder that refuses after 30 frames: dav1d takes over. Skipped (NOT_IMPLEMENTED)
       where no hardware AV1 decoder exists. */
    OMNI_CALL_HW_DECODE_AV1_HARDWARE_FALLBACK = 7,
    /* AV1 in software with the size limit one pixel under the picture: every frame is refused. */
    OMNI_CALL_HW_DECODE_AV1_TOO_LARGE = 8
} OmniWebRtcMediaCallHwDecodeScenario;

/* Fill NV12 frame `index` (Y plane then UV plane, both with stride `width`). */
typedef void (*OmniWebRtcMediaCallHwSourceFn)(
    void* user, uint32_t index, int32_t width, int32_t height, uint8_t* y_plane, uint8_t* uv_plane);
/* A decoded picture of the READBACK scenario (Y plane, I420 layout), on the decode queue. */
typedef void (*OmniWebRtcMediaCallHwDecodedFn)(
    void* user, uint32_t index, const uint8_t* y_plane, int32_t y_stride, int32_t width, int32_t height);

typedef struct OmniWebRtcMediaCallHwDecodeRequest {
    int32_t scenario;
    int32_t width;
    int32_t height;
    int32_t fps;
    int32_t duration_ms;
    OmniWebRtcMediaCallHwSourceFn source;
    OmniWebRtcMediaCallHwDecodedFn decoded; /* may be NULL */
    void* user;
    int32_t hevc; /* 1: in HEVC instead of H.264 (the H.264 scenarios but the legacy one; sides that are multiples of 16) */
} OmniWebRtcMediaCallHwDecodeRequest;

typedef struct OmniWebRtcMediaCallHwDecodeReport {
    int64_t frames_fed;
    int64_t frames_decoded;          /* pictures the decoder delivered */
    int64_t frames_presented;
    int64_t replaced_before_present;
    int64_t native_presented;
    int64_t i420_presented;
    int64_t native_readbacks;
    int64_t pool_exhausted_drops;
    int64_t decode_errors;           /* Decode calls that returned an error */
    int64_t frames_skipped_awaiting_key;
    int64_t device_losses;
    int64_t real_device_losses;      /* of the devices replaced, the ones the driver removed (not the stand) */
    int64_t device_rebuilds;         /* losses survived by replay, no new key frame */
    int64_t swapchain_recreations;
    int64_t stale_device_frames;
    int64_t render_failures;
    int64_t held_when_exhausted;     /* POOL_EXHAUSTION: frames delivered while every one was held */
    int64_t delivered_after_release; /* POOL_EXHAUSTION: frames delivered after the release */
    int64_t replayed_frame_delivered;/* DEVICE_LOSS: 1 when the frame of the replay came out */
    int64_t delivered_after_resume;  /* DEVICE_LOSS: frames from the key frame after the second loss */
    int64_t presented_after_second_loss; /* DEVICE_LOSS */
    int64_t i420_frames;             /* AV1_SOFTWARE: delivered frames that were plain I420 */
    int64_t factory_ok;              /* AV1_SOFTWARE: 1 when formats and Create answers are as expected */
    int32_t picture_width;
    int32_t picture_height;
    double cpu_ms;                   /* process user+kernel time over the feeding window */
    double wall_ms;
    double system_cpu_busy_pct;      /* whole machine, over the same window: the load the numbers were taken under */
    char detail[256];
} OmniWebRtcMediaCallHwDecodeReport;

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_call_hw_decode(
    const OmniWebRtcMediaCallHwDecodeRequest* request,
    OmniWebRtcMediaCallHwDecodeReport* report);

/*
 * Task #84 increment 2 (2026-06-06): GPU NV12->RGB matches libyuv (golden, headless). Validates
 * the BT.601 NV12 pixel shader + Y/UV plane SRVs against libyuv::NV12ToARGB — the HW decoder
 * outputs NV12 textures, this proves the renderer presents them correctly. NOT_IMPLEMENTED
 * without libwebrtc/libyuv.
 *
 * detail (optional, may be NULL) receives a short reason on failure: which stage broke and
 * on which colour case. Without it device-init failure, texture creation failure and an
 * actual pixel mismatch all came back as one INTERNAL_ERROR, and a flake could not be told
 * apart from a real conversion bug (2026-08-18: it flaked, and that is exactly what happened).
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_smoke_d3d11_nv12_matches_libyuv(
    char* detail,
    size_t detail_len);

/*
 * Audio Phase 2a-step4 (2026-05-23): opaque handle that owns a WASAPI
 * capture + opus sender pair. The C# layer creates one of these per
 * call; each encoded RTP packet (PT 111) goes to the packet sink set
 * with omni_webrtc_media_audio_capture_set_packet_sink. Lifecycle is independent from
 * OmniWebRtcMediaSession — audio doesn't need libwebrtc decoder /
 * pacing / NACK state, just the encoder + RTP packetizer + capture
 * worker. See docs/decisions/audio-phase-1-adoption.md.
 */
typedef struct OmniWebRtcMediaAudioCapture OmniWebRtcMediaAudioCapture;

/*
 * Audio endpoints a person can pick for calls (ABI 20, 2026-10-12), NUL-terminated JSON:
 *   {"capture":[{"id":"...","name":"...","default":true},...],"render":[...]}
 * Only active endpoints. `id` is the IMMDevice id that capture_create / playback_create take as
 * "device_id"; `default` marks Windows' default device (eConsole) — the one opened without a choice.
 * Returns BUFFER_TOO_SMALL with the needed size in `out_written` when the buffer is short.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_list_devices(
    char* buffer,
    size_t buffer_len,
    size_t* out_written);

/*
 * Creates an audio capture+send pipeline. Config JSON keys:
 *   "target_bitrate_bps" (int, default 32000, clamped to [6000, 510000]).
 *   "device_id" (string, optional) — microphone from omni_webrtc_media_audio_list_devices. A gone
 *     or inactive device falls back to the default one: a stale choice never leaves a call mute-less.
 *
 *   "computer_sound" (int, default 0, on a hub only) — 1 = what this computer plays, stereo and
 *     unprocessed, instead of a microphone. Follows the default output device; none = silence.
 *
 * On success, *out_handle is set to a non-null pointer that the caller
 * must dispose via omni_webrtc_media_audio_capture_destroy.
 *
 * On failure, writes a diagnostic to error_buffer (with the standard
 * required_error_len sizing protocol) and returns INTERNAL_ERROR. The
 * most common failure mode is WASAPI Start returning a COM HRESULT
 * (no audio session subsystem, denied access, etc.).
 *
 * Returns NOT_IMPLEMENTED on non-Windows builds.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_create(
    const char* config_json,
    OmniWebRtcMediaAudioCapture** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);

/*
 * Stops capture, joins the worker, releases the opus encoder. Idempotent
 * on null. After this call the handle is invalid.
 */
/* ABI 30: the call's audio on its hub's Call (see omni_webrtc_media_call_hub_create). The hub has one
 * audio send stream for the whole call; a capture feeds it once router_set_audio_capture sets it,
 * and the previous capture's audio stops there (RTP numbering and time run on); the playback pulls from the Call's audio receive stream once
 * router_set_audio_playback sets it, and its RTCP leaves through audio_playback_set_packet_sink. The
 * receive stream is in step with the call's video receive stream (one sync group). Muted, a
 * capture on a hub sends encoded silence. Config key "computer_sound": 1 = what the computer plays in
 * place of the microphone; 2 = what every program but ours plays, on a track of its own beside the
 * microphone (router_set_audio_capture starts it and leaves the microphone; destroying it ends it).
 * Config key "test_tone_hz" (stands only): a tone instead of
 * the microphone, no device opened. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioCapture** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_audio_capture_destroy(
    OmniWebRtcMediaAudioCapture* handle);

/* Where the encoded audio RTP packets go (see OmniWebRtcMediaPacketSink). */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_set_packet_sink(
    OmniWebRtcMediaAudioCapture* handle,
    OmniWebRtcMediaPacketSink sink,
    void* context);

/*
 * Muted: capture, echo cancellation and the speaking level keep running, nothing is sent.
 * Non-zero = muted.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_set_muted(
    OmniWebRtcMediaAudioCapture* handle,
    int32_t muted);

/* Audio RTP packets handed to the packet sink so far (muted packets are not counted). */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_packets_sent(
    OmniWebRtcMediaAudioCapture* handle,
    uint64_t* out_sent);

/*
 * Group-call speaking indicator: smoothed RMS (0..1) of the mic audio
 * currently being sent (0 when muted / no signal). The self tile polls
 * this to light its speaking ring. Cheap atomic read.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_level(
    OmniWebRtcMediaAudioCapture* handle,
    float* out_level);

/* How long the microphone's raw input (before noise suppression) has been pure digital zero, in
 * ms: since the last non-zero sample, or since capture started (ABI 21). */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_digital_silence_ms(
    OmniWebRtcMediaAudioCapture* handle,
    int64_t* out_ms);

/*
 * One line of echo-canceller state for the call diagnostics, NUL-terminated:
 *   `aec=off(apm_unavailable)`                — no cancellation at all
 *   `aec=on reverse_blocks=N erl=.. erle=.. delay=..ms residual=..`
 *
 * `reverse_blocks` is the number of 10 ms far-end blocks handed to the canceller since this
 * capture session started; zero means nothing is feeding it the speaker signal, so it cannot
 * cancel anything. `erle` is how much echo it is actually removing, in dB.
 *
 * Exists because an echo complaint is otherwise undiagnosable: a canceller that is never fed
 * looks exactly like one that is fed and failing. Returns BUFFER_TOO_SMALL with the needed
 * size in `out_written` when the buffer is short.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_capture_echo_diagnostics(
    OmniWebRtcMediaAudioCapture* handle,
    char* buffer,
    size_t buffer_len,
    size_t* out_written);

/*
 * Audio Phase 2b-step3 (2026-05-23): opaque handle that owns an opus
 * decoder + WASAPI render endpoint. The C# layer creates one per call
 * (alongside the AudioCapture for the send side) and pushes inbound
 * RTP packets via push_rtp_packet. The handle internally drops
 * mismatched-PT/SSRC packets silently so the caller can fire-and-
 * forget every inbound datagram, regardless of whether it's audio or
 * video — the video receiver gets the same packets and decodes them
 * separately.
 */
typedef struct OmniWebRtcMediaAudioPlayback OmniWebRtcMediaAudioPlayback;

/*
 * Config JSON keys:
 *   "render" (int, default 1) — 0 = decode-only level probe, no device opened.
 *   "device_id" (string, optional) — speakers from omni_webrtc_media_audio_list_devices; a gone or
 *     inactive device falls back to the default one.
 *   "stereo" (int, default 0, on a hub only) — 1 = a remote-control session: the voice's track carries a
 *     computer's sound in two channels, and there is no second track.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_create(
    const char* config_json,
    OmniWebRtcMediaAudioPlayback** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_create_on_call_hub(
    OmniWebRtcMediaCallHub* hub,
    const char* config_json,
    OmniWebRtcMediaAudioPlayback** out_handle,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_packet_sink(
    OmniWebRtcMediaAudioPlayback* handle,
    OmniWebRtcMediaPacketSink sink,
    void* context);
/* 0 (silent) to 1 (as sent, the default); INVALID_ARGUMENT outside it. Any thread. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_volume(
    OmniWebRtcMediaAudioPlayback* handle,
    float volume);
/* The same for the sound of the peer's screen share alone (its own track, mixed into this playback). */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_set_share_volume(
    OmniWebRtcMediaAudioPlayback* handle,
    float volume);
/* Whether the sound of the peer's screen share is coming in (its packets go on through quiet), and its
 * level, 0..1, before the volume. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_share_sound(
    OmniWebRtcMediaAudioPlayback* handle,
    int32_t* out_arrives,
    float* out_level);
/* The loudest sample (0..32768) of each side since the last call. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_side_peaks(
    OmniWebRtcMediaAudioPlayback* handle,
    int32_t* out_left,
    int32_t* out_right);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_audio_playback_destroy(
    OmniWebRtcMediaAudioPlayback* handle);

/*
 * Audio packets the playback's Call audio receive stream took (0 for a playback without a hub: it
 * plays a group call's mix, or silence).
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_read_counters(
    OmniWebRtcMediaAudioPlayback* handle,
    uint64_t* packets_accepted);

/*
 * Group-call active-speaker: smoothed RMS (0..1) of this sender's
 * decoded audio. The per-sender remote tile polls this to light its
 * speaking ring and to auto-focus the loudest participant. Cheap
 * atomic read.
 */
/*
 * The jitter buffer (NetEq, ABI 15, 2026-09-27): what it holds now and aims at, and what it has
 * done to keep that — concealed (no audio to play), accelerated away (catching up after a burst),
 * decelerated in (stretching to build headroom). Cumulative ms since the playback was created.
 */
typedef struct OmniWebRtcMediaAudioJitterStats {
    uint32_t buffer_ms;
    uint32_t target_ms;
    uint64_t concealed_ms;
    uint64_t accelerated_ms;
    uint64_t decelerated_ms;
    /* ABI 33: the rest of the way to the speaker. The jitter buffer's delay estimate (a call on a
     * Call; 0 otherwise), what the playback pulled and the device has not taken yet, the device
     * buffer, what was still queued in it when the render worker last woke, and the engine's own
     * stream latency (0 without a device). */
    uint32_t delay_estimate_ms;
    uint32_t pending_ms;
    uint32_t device_buffer_ms;
    uint32_t device_queued_ms;
    uint32_t device_latency_ms;
    /* Since the last read, on a Call: the longest gap between two audio packets reaching it, and the
     * most one came later than its RTP timestamp, past the earliest. */
    uint32_t arrival_gap_max_ms;
    uint32_t arrival_late_max_ms;
    /* The playback device: times its buffer was found empty after it had been fed (a click or a
     * gap; cumulative), the least it held when the render worker woke since the last read (us), and
     * the audio engine's default period (us). */
    uint32_t device_underruns;
    uint32_t device_queued_min_us;
    uint32_t device_period_us;
} OmniWebRtcMediaAudioJitterStats;

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_jitter_stats(
    OmniWebRtcMediaAudioPlayback* handle,
    OmniWebRtcMediaAudioJitterStats* out_stats);

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_audio_playback_level(
    OmniWebRtcMediaAudioPlayback* handle,
    float* out_level);

/*
 * INBOUND MEDIA ROUTER (ABI 14, 2026-09-27). The core hands every inbound datagram of a call to
 * omni_webrtc_media_router_deliver (same shape as OmniWebRtcMediaPacketSink) with the router as
 * context, at once, on its own thread — wired by the call's conductor. The router
 * routes as the shell used to: 1:1 — the delivery report (RTCP 205/11) to the sender session, the
 * rest to the video receiver and the audio playback; group — the 8-byte sender tag picks that
 * sender's receiver and level probe, audio also goes to the shared playback.
 *
 * Sessions are built by the shell; the router only records that one is wanted (take_requests).
 * Every set_* returns only when no delivery is in flight, so the detached object may be destroyed
 * right after. Detach from the core (unwire the inbound sink) before destroying the router.
 */
#define OMNI_WEBRTC_MEDIA_ROUTER_MAX_WANTED_GROUP_SENDERS 16u

typedef struct OmniWebRtcMediaRouter OmniWebRtcMediaRouter;

typedef struct OmniWebRtcMediaRouterRequests {
    int32_t video_receiver_wanted;
    uint32_t group_sender_count;
    uint8_t group_sender_tags[OMNI_WEBRTC_MEDIA_ROUTER_MAX_WANTED_GROUP_SENDERS][8];
    /* ABI 22: each wanted sender's latest video payload type (0 = no video yet). A sender already
     * wired is asked for again when its video arrives in a codec its receiver was not built for. */
    uint8_t group_sender_video_pt[OMNI_WEBRTC_MEDIA_ROUTER_MAX_WANTED_GROUP_SENDERS];
} OmniWebRtcMediaRouterRequests;

OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_create(
    OmniWebRtcMediaRouter** out_router);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_router_destroy(OmniWebRtcMediaRouter* router);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_sender(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaSession* sender);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_receiver(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaSession* receiver);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_audio_playback(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaAudioPlayback* playback);
/* ABI 30: the call's audio capture, only to attach it to the router's hub (its packets do not pass
 * the router). INVALID_ARGUMENT for a capture not made on the router's hub (or made on one when the
 * router has none); INTERNAL_ERROR when it could not take its stream. The same rule holds for
 * router_set_audio_playback. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_audio_capture(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaAudioCapture* capture);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_group_mode(
    OmniWebRtcMediaRouter* router,
    int32_t group_mode);
/* ABI 29: the call's hub (NULL: none). Set it before the sessions: INVALID_ARGUMENT once a sender or
 * receiver is set. ABI 31: in group mode too — there it is the Call we send through (sender,
 * capture) and takes the reports on our stream (tag 0xFF...); each participant we receive has a
 * Call of its own (router_set_group_sender), and the playback set on the router is made on none. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_call_hub(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaCallHub* hub);
/* Both NULL removes the sender. ABI 31, a router with a hub: the receiver and the probe are made on
 * the participant's own hub (one hub for both, not the router's; INVALID_ARGUMENT otherwise) and
 * take their streams there (INTERNAL_ERROR when they could not); all of the participant's media and
 * RTCP go to that hub, and the probe's sound is played mixed through the router's playback (its
 * level is taken as the mix pulls it). */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_set_group_sender(
    OmniWebRtcMediaRouter* router,
    const uint8_t* sender_tag,
    OmniWebRtcMediaSession* receiver,
    OmniWebRtcMediaAudioPlayback* level_probe);
/* What arrived with nobody to take it since the last call; clears the record. */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_take_requests(
    OmniWebRtcMediaRouter* router,
    OmniWebRtcMediaRouterRequests* out_requests);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_router_counters(
    OmniWebRtcMediaRouter* router,
    uint64_t* out_delivered,
    uint64_t* out_feedback,
    uint64_t* out_dropped);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_router_deliver(
    void* context,
    const uint8_t* packet,
    size_t packet_len);

/*
 * Voice messages (ABI 24). Packets are each preceded by their length, 2 bytes, little-endian.
 * decode: the whole sound, mono, into out_pcm at sample_rate_hz (8, 12, 16, 24 or 48 kHz). A broken
 *   packet is concealed; BUFFER_TOO_SMALL keeps what fitted, with out_samples saying how much.
 * encode: 48 kHz mono PCM, whole 20 ms frames, into packets.
 */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_opus_decode_packets(
    const uint8_t* packets,
    size_t packets_len,
    int32_t sample_rate_hz,
    int16_t* out_pcm,
    size_t out_capacity_samples,
    size_t* out_samples);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_opus_encode_pcm(
    const int16_t* pcm,
    size_t sample_count,
    int32_t bitrate_bps,
    uint8_t* out_packets,
    size_t out_capacity,
    size_t* out_len);


/* ABI 33. Screen capture of one monitor (Windows): libwebrtc's desktop capturer, DXGI Desktop Duplication with
 * GDI behind it, the cursor drawn in. The monitor is given by its rectangle in virtual-desktop
 * coordinates. Frames come on the capture's own thread at `fps` (1-60): a changed screen at once, a
 * still one again every 500 ms (`changed` = 0). `bgra`: rows top-down, `stride` bytes apart, valid
 * only during the call. `left`, `top` and the size are where the monitor is now: they change with its
 * resolution. Only that monitor is shown, never another that took its place. `on_error` (may be null)
 * is called once if capture fails for good or the monitor is gone for some seconds; temporary failures
 * (the lock screen, a mode change) are counted in the stats, not reported. stop joins the
 * thread: no callback runs after it returns. Elsewhere start answers NOT_IMPLEMENTED. */
typedef struct OmniWebRtcMediaScreenCapture OmniWebRtcMediaScreenCapture;
typedef void (*OmniWebRtcMediaScreenFrameFn)(
    void* context, const uint8_t* bgra, int32_t left, int32_t top, int32_t width, int32_t height, int32_t stride,
    int32_t changed);
typedef void (*OmniWebRtcMediaScreenErrorFn)(void* context, const char* message);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_start(
    int32_t left,
    int32_t top,
    int32_t width,
    int32_t height,
    int32_t fps,
    OmniWebRtcMediaScreenFrameFn on_frame,
    OmniWebRtcMediaScreenErrorFn on_error,
    void* context,
    OmniWebRtcMediaScreenCapture** out_capture,
    char* error_buffer,
    size_t error_buffer_len,
    size_t* required_error_len);
OMNI_WEBRTC_MEDIA_API void omni_webrtc_media_screen_capture_stop(OmniWebRtcMediaScreenCapture* capture);
/* ABI 36. The cursor apart from the picture (docs/decisions/remote-cursor.md). With a sink set, the cursor is no
 * longer drawn into the frames; its shape and position go to the sink instead, on the capture thread:
 * `on_shape` when the shape changes (and once right after the sink is set) — BGRA with alpha, rows
 * top-down, `stride` bytes apart, valid only during the call, the hotspot inside the image;
 * `on_position` when the position changes and again every 500 ms — pixels from the monitor's top-left
 * corner, `inside` = 0 while the cursor is on another monitor. Null callbacks: the cursor is drawn
 * into the frames again. No callback of the previous sink runs after this returns. */
typedef void (*OmniWebRtcMediaScreenCursorShapeFn)(
    void* context, const uint8_t* bgra, int32_t width, int32_t height, int32_t stride, int32_t hotspot_x,
    int32_t hotspot_y);
typedef void (*OmniWebRtcMediaScreenCursorPositionFn)(void* context, int32_t x, int32_t y, int32_t inside);
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_set_cursor_sink(
    OmniWebRtcMediaScreenCapture* capture,
    OmniWebRtcMediaScreenCursorShapeFn on_shape,
    OmniWebRtcMediaScreenCursorPositionFn on_position,
    void* context);
/* {"capturer":"dxgi|gdi|other|none","captures":N,"changed":N,"repeats":N,"temporary_errors":N,"capture_us_max":N,
 *  "capture_us_total":N,"deliver_us_max":N,"deliver_us_total":N (in the frame callback, apart from the capture),
 *  "cursor_apart":0|1,"cursor_shapes":N,"cursor_positions":N} */
OMNI_WEBRTC_MEDIA_API OmniWebRtcMediaStatus omni_webrtc_media_screen_capture_stats(
    OmniWebRtcMediaScreenCapture* capture,
    char* json_buffer,
    size_t json_buffer_len,
    size_t* required_len);

#ifdef __cplusplus
}
#endif
