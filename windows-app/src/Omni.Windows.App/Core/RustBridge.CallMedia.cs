using System;
using System.Collections.Generic;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

// A call's media, 1:1 or group, led by the core (docs/decisions/call-media-in-core.md). The shell starts and
// stops the call, sends commands, watches the snapshot, and feeds frames / draws through leases.
//
// None of these calls take syncRoot: a stop runs up to ~3 s and a wait blocks, and the rest of the
// shell must not queue behind them. They hold only the core's lifetime (shared), like the long
// workspace calls, so freeing the core waits for them — which is why a wait is cut into short slices.
internal sealed partial class RustBridge
{
    /// The longest one <see cref="WaitCallMediaChange"/> blocks: freeing the core waits for it.
    internal const ulong CallMediaWaitSliceMs = 1000;

    /// Start the dialog's call media. The same dialog already running is left as it is; another
    /// dialog's call is stopped first (<see cref="CallMediaStarted.Replaced"/>).
    public CallMediaStarted StartCallMedia(CallMediaSetup setup)
        => CallJsonLong(
            () => NativeMethods.omni_call_media_start(
                handle,
                JsonSerializer.Serialize(setup, OmniJsonSerializerContext.Default.CallMediaSetup)),
            OmniJsonSerializerContext.Default.CallMediaStarted,
            "call_media_start");

    /// Stop the call on this thread, up to ~3 s: never on the UI thread. False when none ran.
    public bool StopCallMedia()
        => CallJsonLong(
            () => NativeMethods.omni_call_media_stop(handle),
            OmniJsonSerializerContext.Default.CallMediaStopped,
            "call_media_stop").Stopped;

    /// What the call screen shows; null when no call runs.
    public CallMediaSnapshot? GetCallMediaSnapshot()
        => CallOptionalJsonLong(
            () => NativeMethods.omni_call_media_snapshot(handle),
            OmniJsonSerializerContext.Default.CallMediaSnapshot,
            "call_media_snapshot");

    /// Block until the snapshot's change passes <paramref name="seen"/> or the slice ends, and return
    /// the current change. 0 at once when no call runs (or the core is gone): the caller must not spin
    /// on it.
    public ulong WaitCallMediaChange(ulong seen, ulong timeoutMs)
    {
        ulong change = 0;
        TryWithCoreHandle(core =>
            change = NativeMethods.omni_call_media_wait_change(core, seen, Math.Min(timeoutMs, CallMediaWaitSliceMs)));
        return change;
    }

    /// One command to the running call. No call, or a refusal (<c>camera_cannot_serve</c>), throws.
    public void SendCallMediaCommand(CallMediaCommand command)
    {
        const string operation = "call_media_command";
        string payload = CallRawLong(
            () => NativeMethods.omni_call_media_command(
                handle,
                JsonSerializer.Serialize(command, OmniJsonSerializerContext.Default.CallMediaCommand)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// A lease on the current sender for the shell's frames; null when there is none now.
    public CallMediaLease? AcquireCallMediaSenderLease()
    {
        ulong id = 0;
        TryWithCoreHandle(core => id = NativeMethods.omni_call_media_sender_lease_acquire(core));
        return id == 0 ? null : new CallMediaLease(id);
    }

    /// A lease on the current receiver for drawing; null when there is none now.
    public CallMediaLease? AcquireCallMediaReceiverLease()
    {
        ulong id = 0;
        TryWithCoreHandle(core => id = NativeMethods.omni_call_media_receiver_lease_acquire(core));
        return id == 0 ? null : new CallMediaLease(id);
    }

    /// The same for one group sender (<see cref="CallMediaGroupSender.Tag"/>).
    public CallMediaLease? AcquireCallMediaGroupReceiverLease(string senderTag)
    {
        ulong id = 0;
        TryWithCoreHandle(core => id = NativeMethods.omni_call_media_group_receiver_lease_acquire(core, senderTag));
        return id == 0 ? null : new CallMediaLease(id);
    }

    /// Who is speaking; null when no group call runs or this reading was skipped (keep the last one).
    public CallMediaGroupLevels? GetCallMediaGroupLevels()
        => CallOptionalJsonLong(
            () => NativeMethods.omni_call_media_group_levels(handle),
            OmniJsonSerializerContext.Default.CallMediaGroupLevels,
            "call_media_group_levels");

    // ---- JSON (the mirror of the DTOs in omni-ffi exports_impl_call_media.rs) ----------------------

    internal sealed record CallMediaSize(
        [property: JsonPropertyName("width")] uint Width,
        [property: JsonPropertyName("height")] uint Height);

    /// Settings → Calls. Every field may be left out (the core's default).
    internal sealed record CallMediaPreferences(
        // `auto` | `up_to_h265` | `h264`.
        [property: JsonPropertyName("codec")] string? Codec = null,
        [property: JsonPropertyName("resolution")] CallMediaSize? Resolution = null,
        // `fps30` | `fps60`.
        [property: JsonPropertyName("frame_rate")] string? FrameRate = null,
        // `economy` | `auto` | `max`.
        [property: JsonPropertyName("bitrate")] string? Bitrate = null,
        [property: JsonPropertyName("encode_device_key")] string? EncodeDeviceKey = null,
        [property: JsonPropertyName("decode_device_key")] string? DecodeDeviceKey = null);

    internal sealed record CallMediaCaptureFormat(
        [property: JsonPropertyName("width")] uint Width,
        [property: JsonPropertyName("height")] uint Height,
        [property: JsonPropertyName("fps")] uint Fps,
        // `nv12` | `i420` | `bgra`.
        [property: JsonPropertyName("pixel_format")] string PixelFormat);

    /// What only the platform knows; the core builds the capability passport from it.
    internal sealed record CallMediaPlatformFacts(
        [property: JsonPropertyName("camera_formats")] IReadOnlyList<CallMediaCaptureFormat> CameraFormats,
        // The module's probe answer (`omni_webrtc_media_probe_json`) as an object.
        [property: JsonPropertyName("probe")] JsonElement? Probe,
        [property: JsonPropertyName("can_share_screen")] bool CanShareScreen,
        [property: JsonPropertyName("on_battery")] bool OnBattery,
        // `low` | `medium` | `high`.
        [property: JsonPropertyName("cpu_load")] string CpuLoad);

    internal sealed record CallMediaSetup(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("preferences")] CallMediaPreferences? Preferences,
        [property: JsonPropertyName("facts")] CallMediaPlatformFacts? Facts,
        [property: JsonPropertyName("start_muted")] bool StartMuted,
        // `voice` | `computer_out` | `computer_in` (a remote-control session: see CallVideoService.Sound).
        [property: JsonPropertyName("sound")] string Sound,
        [property: JsonPropertyName("camera_not_needed")] bool CameraNotNeeded,
        [property: JsonPropertyName("microphone_id")] string? MicrophoneId,
        [property: JsonPropertyName("speaker_id")] string? SpeakerId);

    internal sealed record CallMediaStarted(
        [property: JsonPropertyName("already_running")] bool AlreadyRunning,
        [property: JsonPropertyName("replaced")] bool Replaced);

    internal sealed record CallMediaStopped([property: JsonPropertyName("stopped")] bool Stopped);

    /// One command; build it with the factories — each carries only its own fields.
    internal sealed record CallMediaCommand(
        [property: JsonPropertyName("command")] string Command,
        [property: JsonPropertyName("muted")] bool? Muted = null,
        [property: JsonPropertyName("want")] string? Want = null,
        [property: JsonPropertyName("source")] CallMediaSize? Source = null,
        [property: JsonPropertyName("requested")] CallMediaSize? Requested = null,
        [property: JsonPropertyName("generation")] ulong? Generation = null,
        [property: JsonPropertyName("declared_fps")] uint? DeclaredFps = null,
        [property: JsonPropertyName("reason")] string? Reason = null,
        [property: JsonPropertyName("preferences")] CallMediaPreferences? Preferences = null,
        [property: JsonPropertyName("facts")] CallMediaPlatformFacts? Facts = null,
        [property: JsonPropertyName("width")] uint? Width = null,
        [property: JsonPropertyName("height")] uint? Height = null,
        [property: JsonPropertyName("volume")] double? Volume = null,
        [property: JsonPropertyName("on")] bool? On = null)
    {
        /// <paramref name="volume"/>: 0 (silent) to 1 (as it comes), what this side plays.
        internal static CallMediaCommand SetPlaybackVolume(double volume) => new("set_playback_volume", Volume: volume);

        /// Whether our screen share goes with what the computer plays (never with Omni's own sound).
        internal static CallMediaCommand SetShareSound(bool on) => new("set_share_sound", On: on);

        /// <paramref name="volume"/>: 0 to 1, the others' screen shares alone; the voices stay as they are.
        internal static CallMediaCommand SetShareVolume(double volume) => new("set_share_volume", Volume: volume);

        internal static CallMediaCommand SetMuted(bool muted) => new("set_muted", Muted: muted);

        internal static CallMediaCommand WantNoVideo() => new("want_video", Want: "none");

        internal static CallMediaCommand WantCamera() => new("want_video", Want: "camera");

        /// <paramref name="source"/>: the screen's size; <paramref name="requested"/>: a size picked for it.
        internal static CallMediaCommand WantScreen(CallMediaSize source, CallMediaSize? requested = null)
            => new("want_video", Want: "screen", Source: source, Requested: requested);

        internal static CallMediaCommand StopScreenShare() => new("want_video", Want: "stop_screen_share");

        /// <paramref name="declaredFps"/>: the camera's profile rate; null for a screen (it delivers on change).
        internal static CallMediaCommand VideoSourceStarted(ulong generation, uint? declaredFps)
            => new("video_source_started", Generation: generation, DeclaredFps: declaredFps);

        internal static CallMediaCommand VideoSourceFailed(ulong generation, string reason)
            => new("video_source_failed", Generation: generation, Reason: reason);

        internal static CallMediaCommand UpdatePreferences(CallMediaPreferences preferences)
            => new("update_preferences", Preferences: preferences);

        internal static CallMediaCommand UpdatePlatformFacts(CallMediaPlatformFacts facts)
            => new("update_platform_facts", Facts: facts);

        internal static CallMediaCommand SetScreenShareResolution(uint width, uint height)
            => new("set_screen_share_resolution", Width: width, Height: height);
    }

    internal sealed record CallMediaVideoSource(
        // `camera` | `screen`.
        [property: JsonPropertyName("kind")] string Kind,
        [property: JsonPropertyName("width")] uint Width,
        [property: JsonPropertyName("height")] uint Height,
        [property: JsonPropertyName("fps")] uint Fps,
        [property: JsonPropertyName("pixel_format")] string PixelFormat,
        [property: JsonPropertyName("generation")] ulong Generation);

    internal sealed record CallMediaSendTarget(
        [property: JsonPropertyName("width")] uint Width,
        [property: JsonPropertyName("height")] uint Height,
        [property: JsonPropertyName("fps")] uint Fps,
        [property: JsonPropertyName("bitrate_bps")] uint BitrateBps);

    internal sealed record CallMediaSnapshot(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("change")] ulong Change,
        [property: JsonPropertyName("running")] bool Running,
        [property: JsonPropertyName("path_lost")] bool PathDown,
        [property: JsonPropertyName("remote_video_present")] bool RemoteVideoPresent,
        // The source the call wants now; null — none (stop the camera / the screen).
        [property: JsonPropertyName("wanted_video_source")] CallMediaVideoSource? WantedVideoSource,
        [property: JsonPropertyName("local_video_active")] bool LocalVideoActive,
        [property: JsonPropertyName("camera_requested")] bool CameraRequested,
        [property: JsonPropertyName("screen_share_requested")] bool ScreenShareRequested,
        // Our screen share's sound: `off` | `on` | `unavailable`.
        [property: JsonPropertyName("share_sound")] string ShareSound,
        // Someone's screen share is coming in with sound.
        [property: JsonPropertyName("share_sound_arrives")] bool ShareSoundArrives,
        [property: JsonPropertyName("muted")] bool Muted,
        [property: JsonPropertyName("microphone_silent")] bool MicrophoneSilent,
        // The codec hardware failed in this call: prove it again after the call.
        [property: JsonPropertyName("hardware_fault")] bool HardwareFault,
        // `camera_unavailable` | `screen_share_unavailable` | `microphone_closed`; null — none.
        [property: JsonPropertyName("degrade")] string? Degrade,
        [property: JsonPropertyName("sender_epoch")] ulong SenderEpoch,
        [property: JsonPropertyName("receiver_epoch")] ulong ReceiverEpoch,
        [property: JsonPropertyName("send_target")] CallMediaSendTarget SendTarget,
        // The encoder that runs, by its own name; null before the first reading.
        [property: JsonPropertyName("encoder")] string? Encoder,
        // A group call's senders; empty in a 1:1 call.
        [property: JsonPropertyName("group_senders")] IReadOnlyList<CallMediaGroupSender> GroupSenders,
        [property: JsonPropertyName("diagnostics")] string Diagnostics);

    internal sealed record CallMediaGroupSender(
        // The sender tag, lowercase hex: the key of their tile.
        [property: JsonPropertyName("tag")] string Tag,
        // A new number — a new receiver: take a new lease.
        [property: JsonPropertyName("epoch")] ulong Epoch,
        [property: JsonPropertyName("has_video")] bool HasVideo,
        // The codec of their picture, while one is being shown.
        [property: JsonPropertyName("shown_codec")] string? ShownCodec);

    internal sealed record CallMediaGroupLevels(
        // Our microphone, 0 while muted.
        [property: JsonPropertyName("own")] float Own,
        // Sender tag → level.
        [property: JsonPropertyName("senders")] IReadOnlyDictionary<string, float> Senders);
}

/// What lease calls answer (omni-ffi <c>OMNI_CALL_MEDIA_*</c>). A module status comes as
/// <see cref="ModuleBase"/> + status.
internal enum CallMediaCode
{
    Ok = 0,
    /// A push left out by the pacer or with no source wanted; a drain with no frame due.
    Skipped = 1,
    /// The lease's session was let go: release it and take a new lease.
    Retired = 2,
    UnknownLease = 3,
    InvalidArgument = 4,
    /// A drain into a buffer too small: the needed size is in the out length, the frame waits.
    BufferTooSmall = 5,
    Internal = 6,
    /// A call into the same session from inside one of its own calls.
    Reentered = 7,
    ModuleBase = 100,
    ModuleNotImplemented = 103,
    SwapChainLost = 105,
}

/// A lease on one session of the call, held by the shell's capture or render thread. The core keeps
/// the session alive while the lease is held; after the call stops, calls answer
/// <see cref="CallMediaCode.Retired"/>. Disposing lets it go (once).
internal sealed class CallMediaLease : IDisposable
{
    private long released;

    internal CallMediaLease(ulong id) => Id = id;

    internal ulong Id { get; }

    /// True while the lease's session is still the call's current one.
    internal bool IsCurrent => NativeMethods.omni_call_media_lease_is_current(Id) == 1;

    /// Y plane, then interleaved UV; strides in bytes. The lease paces the frame and scales it to the
    /// ABR's size; <see cref="CallMediaCode.Ok"/> gives the encoded size.
    internal unsafe CallMediaCode PushNv12(
        ReadOnlySpan<byte> y, int yStride, ReadOnlySpan<byte> uv, int uvStride, int width, int height,
        out int encodedWidth, out int encodedHeight)
    {
        fixed (byte* yPlane = y)
        fixed (byte* uvPlane = uv)
        {
            return (CallMediaCode)NativeMethods.omni_call_media_sender_push_nv12(
                Id, (IntPtr)yPlane, yStride, (IntPtr)uvPlane, uvStride, width, height, out encodedWidth, out encodedHeight);
        }
    }

    /// Rows top-down, <paramref name="stride"/> bytes apart. As <see cref="PushNv12"/>.
    internal unsafe CallMediaCode PushBgra(
        ReadOnlySpan<byte> data, int stride, int width, int height, out int encodedWidth, out int encodedHeight)
    {
        fixed (byte* pixels = data)
        {
            return (CallMediaCode)NativeMethods.omni_call_media_sender_push_bgra(
                Id, (IntPtr)pixels, stride, width, height, out encodedWidth, out encodedHeight);
        }
    }

    /// The next decoded frame as BGRA (width*4 bytes a row). <see cref="CallMediaCode.BufferTooSmall"/>:
    /// <paramref name="length"/> is the size needed and the frame waits for the next call.
    internal unsafe CallMediaCode DrainBgra(
        Span<byte> buffer, out int length, out int width, out int height, out uint rtpTimestamp, out long timestampUs)
    {
        fixed (byte* target = buffer)
        {
            CallMediaCode code = (CallMediaCode)NativeMethods.omni_call_media_receiver_drain_bgra(
                Id, (IntPtr)target, (nuint)buffer.Length, out nuint needed, out width, out height, out rtpTimestamp, out timestampUs);
            length = checked((int)needed);
            return code;
        }
    }

    /// The size of the last remote frame drawn; null before the first. The renderer fits the picture
    /// whole into the panel with bars: a remote-control viewer's pointer maps through it.
    internal (int Width, int Height)? PresentedSize
        => NativeMethods.omni_call_media_receiver_presented_size(Id, out int width, out int height) == (int)CallMediaCode.Ok
            ? (width, height)
            : null;

    /// <paramref name="swapChain"/>: an AddRef'd <c>IDXGISwapChain1*</c> to bind and release.
    internal CallMediaCode AttachVideoRenderer(int width, int height, out IntPtr swapChain)
        => (CallMediaCode)NativeMethods.omni_call_media_receiver_attach_video_renderer(Id, width, height, out swapChain);

    /// One render tick; <paramref name="presented"/>: a new frame reached the swapchain.
    internal CallMediaCode RenderAttachedVideo(out bool presented)
    {
        CallMediaCode code = (CallMediaCode)NativeMethods.omni_call_media_receiver_render_attached_video(Id, out byte shown);
        presented = shown != 0;
        return code;
    }

    internal CallMediaCode ResizeAttachedVideo(int width, int height)
        => (CallMediaCode)NativeMethods.omni_call_media_receiver_resize_attached_video(Id, width, height);

    /// The inverse composition scale of the panel.
    internal CallMediaCode SetVideoMatrix(float scaleX, float scaleY)
        => (CallMediaCode)NativeMethods.omni_call_media_receiver_set_video_matrix(Id, scaleX, scaleY);

    internal CallMediaCode DetachVideoRenderer()
        => (CallMediaCode)NativeMethods.omni_call_media_receiver_detach_video_renderer(Id);

    public void Dispose()
    {
        if (System.Threading.Interlocked.Exchange(ref released, 1) == 0)
        {
            NativeMethods.omni_call_media_lease_release(Id);
        }
    }
}
