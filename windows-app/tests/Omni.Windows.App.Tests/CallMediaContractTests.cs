using System.Text.Json;
using System.Text.Json.Nodes;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The JSON the shell and the core exchange for call media led by the core — the mirror of
/// `ffi_call_media_json_contract_holds_both_ways` in omni-ffi (tests_call_media.rs): the texts below
/// are the same there. See docs/decisions/call-media-in-core.md.
public sealed class CallMediaContractTests
{
    // Left behind by the header, the shell refuses the module: no codec probe, so no picture in a call.
    // The core has the same test for its own number (omni-call-media, tests.rs).
    [Fact]
    public void TheShellExpectsTheHeadersAbi()
    {
        using StreamReader header = new(
            typeof(CallMediaContractTests).Assembly.GetManifestResourceStream("omni_webrtc_media.h")!);
        const string define = "#define OMNI_WEBRTC_MEDIA_ABI_VERSION ";
        string line = header.ReadToEnd().Split('\n').Single(l => l.StartsWith(define, StringComparison.Ordinal));
        Assert.Equal($"{NativeWebRtcMediaEngine.ExpectedAbiVersion}u", line[define.Length..].Trim());
    }

    private const string ShellSetup =
        """{"dialog_key":"dialog:x","preferences":{"codec":"up_to_h265","resolution":{"width":1280,"height":720},"frame_rate":"fps60","bitrate":"max","encode_device_key":"enc","decode_device_key":"dec"},"facts":{"camera_formats":[{"width":1280,"height":720,"fps":30,"pixel_format":"nv12"}],"probe":{"native_session_scaffold":true,"hardware_codecs":["H264"]},"can_share_screen":true,"on_battery":false,"cpu_load":"medium"},"start_muted":true,"sound":"computer_in","camera_not_needed":true,"microphone_id":"mic","speaker_id":"spk"}""";

    private static readonly string[] ShellCommands =
    {
        """{"command":"set_muted","muted":true}""",
        """{"command":"want_video","want":"none"}""",
        """{"command":"want_video","want":"camera"}""",
        """{"command":"want_video","want":"screen","source":{"width":1920,"height":1080},"requested":{"width":1280,"height":720}}""",
        """{"command":"want_video","want":"stop_screen_share"}""",
        """{"command":"video_source_started","generation":3,"declared_fps":30}""",
        """{"command":"video_source_started","generation":4}""",
        """{"command":"video_source_failed","generation":5,"reason":"busy"}""",
        """{"command":"update_preferences","preferences":{"codec":"h264"}}""",
        """{"command":"update_platform_facts","facts":{"camera_formats":[],"can_share_screen":false,"on_battery":true,"cpu_load":"high"}}""",
        """{"command":"set_screen_share_resolution","width":1280,"height":720}""",
        """{"command":"set_playback_volume","volume":0.5}""",
        """{"command":"set_share_sound","on":true}""",
        """{"command":"set_share_volume","volume":0.5}""",
    };

    private const string CoreSnapshot =
        """{"dialog_key":"dialog:x","change":7,"running":true,"path_lost":false,"remote_video_present":true,"wanted_video_source":{"kind":"camera","width":1280,"height":720,"fps":30,"pixel_format":"nv12","generation":2},"local_video_active":true,"camera_requested":true,"screen_share_requested":false,"share_sound":"on","share_sound_arrives":true,"muted":false,"microphone_silent":true,"hardware_fault":true,"degrade":"microphone_closed","sender_epoch":3,"receiver_epoch":4,"send_target":{"width":960,"height":540,"fps":30,"bitrate_bps":1200000},"encoder":"NVENC","group_senders":[{"tag":"0102030405060708","epoch":2,"has_video":true,"shown_codec":"av1"}],"diagnostics":"d"}""";

    private static void AssertSameJson(string expected, string actual)
        // Compared as JSON, not as text: the serializer context indents.
        => Assert.True(JsonNode.DeepEquals(JsonNode.Parse(expected), JsonNode.Parse(actual)), actual);

    [Fact]
    public void The_setup_the_shell_builds_is_the_one_the_core_parses()
    {
        using JsonDocument probe = JsonDocument.Parse("""{"native_session_scaffold":true,"hardware_codecs":["H264"]}""");
        RustBridge.CallMediaSetup setup = new(
            "dialog:x",
            new RustBridge.CallMediaPreferences("up_to_h265", new RustBridge.CallMediaSize(1280, 720), "fps60", "max", "enc", "dec"),
            new RustBridge.CallMediaPlatformFacts(
                new[] { new RustBridge.CallMediaCaptureFormat(1280, 720, 30, "nv12") },
                probe.RootElement.Clone(),
                CanShareScreen: true,
                OnBattery: false,
                CpuLoad: "medium"),
            StartMuted: true,
            Sound: "computer_in",
            CameraNotNeeded: true,
            MicrophoneId: "mic",
            SpeakerId: "spk");

        AssertSameJson(ShellSetup, JsonSerializer.Serialize(setup, OmniJsonSerializerContext.Default.CallMediaSetup));

        // Negative half: what the shell leaves out is left out, not sent as null (the core would
        // refuse a null preferences or facts object).
        string bare = JsonSerializer.Serialize(
            new RustBridge.CallMediaSetup("dialog:y", null, null, false, "voice", false, null, null),
            OmniJsonSerializerContext.Default.CallMediaSetup);
        AssertSameJson(
            """{"dialog_key":"dialog:y","start_muted":false,"sound":"voice","camera_not_needed":false}""",
            bare);
    }

    [Fact]
    public void Each_command_carries_only_its_own_fields()
    {
        RustBridge.CallMediaCommand[] built =
        {
            RustBridge.CallMediaCommand.SetMuted(true),
            RustBridge.CallMediaCommand.WantNoVideo(),
            RustBridge.CallMediaCommand.WantCamera(),
            RustBridge.CallMediaCommand.WantScreen(new RustBridge.CallMediaSize(1920, 1080), new RustBridge.CallMediaSize(1280, 720)),
            RustBridge.CallMediaCommand.StopScreenShare(),
            RustBridge.CallMediaCommand.VideoSourceStarted(3, 30),
            RustBridge.CallMediaCommand.VideoSourceStarted(4, null),
            RustBridge.CallMediaCommand.VideoSourceFailed(5, "busy"),
            RustBridge.CallMediaCommand.UpdatePreferences(new RustBridge.CallMediaPreferences(Codec: "h264")),
            RustBridge.CallMediaCommand.UpdatePlatformFacts(
                new RustBridge.CallMediaPlatformFacts(System.Array.Empty<RustBridge.CallMediaCaptureFormat>(), null, false, true, "high")),
            RustBridge.CallMediaCommand.SetScreenShareResolution(1280, 720),
            RustBridge.CallMediaCommand.SetPlaybackVolume(0.5),
            RustBridge.CallMediaCommand.SetShareSound(true),
            RustBridge.CallMediaCommand.SetShareVolume(0.5),
        };

        Assert.Equal(ShellCommands.Length, built.Length);
        for (int i = 0; i < built.Length; i++)
        {
            AssertSameJson(ShellCommands[i], JsonSerializer.Serialize(built[i], OmniJsonSerializerContext.Default.CallMediaCommand));
        }
    }

    [Fact]
    public void The_cores_snapshot_reads_into_the_call_screens_shape()
    {
        RustBridge.CallMediaSnapshot? snapshot = JsonSerializer.Deserialize(CoreSnapshot, OmniJsonSerializerContext.Default.CallMediaSnapshot);

        Assert.NotNull(snapshot);
        Assert.Equal(("dialog:x", 7UL, true, false, true), (snapshot!.DialogKey, snapshot.Change, snapshot.Running, snapshot.PathDown, snapshot.RemoteVideoPresent));
        Assert.Equal(new RustBridge.CallMediaVideoSource("camera", 1280, 720, 30, "nv12", 2), snapshot.WantedVideoSource);
        Assert.True(snapshot.LocalVideoActive && snapshot.CameraRequested && snapshot.MicrophoneSilent);
        Assert.False(snapshot.ScreenShareRequested || snapshot.Muted);
        Assert.Equal(("on", true), (snapshot.ShareSound, snapshot.ShareSoundArrives));
        Assert.Equal("microphone_closed", snapshot.Degrade);
        Assert.Equal((3UL, 4UL), (snapshot.SenderEpoch, snapshot.ReceiverEpoch));
        Assert.Equal(new RustBridge.CallMediaSendTarget(960, 540, 30, 1_200_000), snapshot.SendTarget);
        Assert.Equal("NVENC", snapshot.Encoder);
        Assert.Equal(new RustBridge.CallMediaGroupSender("0102030405060708", 2, true, "av1"), Assert.Single(snapshot.GroupSenders!));
        Assert.Equal("d", snapshot.Diagnostics);

        // Negative half: no source wanted and nothing degraded read as null, not as empty values.
        RustBridge.CallMediaSnapshot? idle = JsonSerializer.Deserialize(
            CoreSnapshot
                .Replace("""{"kind":"camera","width":1280,"height":720,"fps":30,"pixel_format":"nv12","generation":2}""", "null")
                .Replace("\"microphone_closed\"", "null"),
            OmniJsonSerializerContext.Default.CallMediaSnapshot);
        Assert.Null(idle!.WantedVideoSource);
        Assert.Null(idle.Degrade);
    }

    [Fact]
    public void Start_and_stop_answers_and_lease_codes_match_the_core()
    {
        RustBridge.CallMediaStarted? started = JsonSerializer.Deserialize(
            """{"already_running":false,"replaced":true}""", OmniJsonSerializerContext.Default.CallMediaStarted);
        Assert.Equal(new RustBridge.CallMediaStarted(false, true), started);
        Assert.True(JsonSerializer.Deserialize("""{"stopped":true}""", OmniJsonSerializerContext.Default.CallMediaStopped)!.Stopped);

        // omni-ffi OMNI_CALL_MEDIA_*.
        Assert.Equal(
            new[] { 0, 1, 2, 3, 4, 5, 6, 7, 100 },
            new[]
            {
                (int)CallMediaCode.Ok, (int)CallMediaCode.Skipped, (int)CallMediaCode.Retired,
                (int)CallMediaCode.UnknownLease, (int)CallMediaCode.InvalidArgument, (int)CallMediaCode.BufferTooSmall,
                (int)CallMediaCode.Internal, (int)CallMediaCode.Reentered, (int)CallMediaCode.ModuleBase,
            });
    }
}
