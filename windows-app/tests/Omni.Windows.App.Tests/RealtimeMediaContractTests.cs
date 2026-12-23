using System.Buffers.Binary;
using System.Runtime.InteropServices;
using System.Text.Json;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class RealtimeMediaContractTests
{
    // Each direction its own codec (docs/decisions/per-pair-video-codec-selection.md): the media
    // service runs the selection with THIS side's two directions attached from the snapshot.
    [Fact]
    public void NegotiationSnapshot_AttachesThisSidesDirectionsToTheSelection()
    {
        const string json = """
            {"dialog_key":"d","status":"negotiated","updated_at_unix_ms":1,
             "selected":{"dialog_key":"d","session_id":"s","max_datagram_bytes":1000,"selected_at_unix_ms":1,
               "video":{"streams":[
                 {"sender_capabilities_id":"me","codec":"av1","payload_type":45,"width":1920,"height":1080,"fps":30,"target_bitrate_bps":2400000,"reason":"x"},
                 {"sender_capabilities_id":"peer","codec":"h265","payload_type":49,"width":1280,"height":720,"fps":30,"target_bitrate_bps":2800000,"reason":"y"}],
                 "capture_pixel_format":"nv12","rtcp_feedback_enabled":true}},
             "send_video":{"sender_capabilities_id":"me","codec":"av1","payload_type":45,"width":1920,"height":1080,"fps":30,"target_bitrate_bps":2400000,"reason":"x"},
             "receive_video":{"sender_capabilities_id":"peer","codec":"h265","payload_type":49,"width":1280,"height":720,"fps":30,"target_bitrate_bps":2800000,"reason":"y"}}
            """;
        RealtimeMediaNegotiationSnapshot snapshot = JsonSerializer.Deserialize<RealtimeMediaNegotiationSnapshot>(json)!;
        RealtimeMediaSelection selection = snapshot.LocalSelection!;
        Assert.Equal("av1", selection.SendStream!.Codec);
        Assert.Equal("h265", selection.ReceiveStream!.Codec);
        Assert.Equal(CallVideoCodecKind.Av1, CallVideoCodecNames.ParseCodec(selection.SendStream.Codec));
    }

    [Fact]
    public void MediaDiagnostics_SayEachDirectionsCodecInWords()
    {
        string text = CallVideoService.FormatVideoDirectionsForPeople(
            new RealtimeVideoStream("me", "av1", 45, 1920, 1080, 30, 2_400_000, ""),
            new RealtimeVideoStream("peer", "h265", 49, 1280, 720, 30, 2_800_000, "AV1 отключён настройкой «Кодек видео» у получателя"));
        // The core sends a reason only when a setting decided the codec; otherwise the line is the fact.
        Assert.Equal(
            "Ваше видео: AV1, 1920×1080, 30 к/с\nВидео собеседника: HEVC, 1280×720, 30 к/с — AV1 отключён настройкой «Кодек видео» у получателя\n",
            text);
        Assert.StartsWith(
            "Ваше видео: H.264, 1280×720, 30 к/с; кодирует Intel® Quick Sync Video H.264 Encoder MFT\n",
            CallVideoService.FormatVideoDirectionsForPeople(
                new RealtimeVideoStream("me", "h264", 102, 1280, 720, 30, 2_000_000, null),
                null,
                "Intel® Quick Sync Video H.264 Encoder MFT"));
        Assert.Equal(string.Empty, CallVideoService.FormatVideoDirectionsForPeople(null, null));
        Assert.StartsWith("Ваше видео: не идёт", CallVideoService.FormatVideoDirectionsForPeople(null,
            new RealtimeVideoStream("peer", "h264", 102, 1280, 720, 30, 4_000_000, null)));
    }

    [Fact]
    public void VideoDirections_InAGroupNameTheCodecsShownNotTheAgreedStream()
    {
        RealtimeVideoStream agreed = new("peer", "h264", 102, 1280, 720, 30, 4_000_000, "отправитель не кодирует AV1");
        Assert.Equal(
            "Ваше видео: не идёт\nВидео участников: AV1, H.264\n",
            CallVideoService.FormatVideoDirectionsForPeople(null, agreed, groupCodecs: ["av1", "h264", "av1"]));
        Assert.Equal(string.Empty, CallVideoService.FormatVideoDirectionsForPeople(null, agreed, groupCodecs: []));
    }

    // A shared screen goes in its own size, up to 1440p (docs/decisions/per-direction-video-format.md).
    [Theory]
    [InlineData(1920, 1080, 1920, 1080)]
    [InlineData(2560, 1440, 2560, 1440)]
    [InlineData(3840, 2160, 2560, 1440)]
    [InlineData(1366, 768, 1366, 768)]
    public void ScreenShare_DefaultsToItsOwnSizeUpTo1440p(int width, int height, int expectedWidth, int expectedHeight)
    {
        CallVideoResolutionOption picked = CallVideoPreferences.DefaultScreenResolution(
            CallVideoPreferences.BuildResolutionOptions(width, height));
        Assert.Equal(new CallVideoResolutionOption(expectedWidth, expectedHeight), picked);
    }

    // A new share starts at the size asked for, else at the size last PICKED from the menu when
    // the source has it, else at its own size. With nothing picked, a 1080p monitor goes at 1080p
    // even after shares that ran at 1280x720 (a 720p window, the test pattern): those sizes were
    // not picked and are not passed as `lastPicked`.
    [Theory]
    [InlineData(0, 0, 0, 0, 1920, 1080)]          // nothing picked: the monitor's own size
    [InlineData(0, 0, 1280, 720, 1280, 720)]      // 720p picked: the monitor has that rung
    [InlineData(0, 0, 2560, 1440, 1920, 1080)]    // a pick this monitor cannot give: its own size
    [InlineData(960, 540, 1280, 720, 960, 540)]   // asked for at the start: wins over the pick
    public void ScreenShare_StartsAtTheAskedOrPickedSizeElseItsOwn(
        int askedWidth,
        int askedHeight,
        int pickedWidth,
        int pickedHeight,
        int expectedWidth,
        int expectedHeight)
    {
        IReadOnlyList<CallVideoResolutionOption> monitor = CallVideoPreferences.BuildResolutionOptions(1920, 1080);
        CallVideoResolutionOption? asked = askedWidth > 0 ? new CallVideoResolutionOption(askedWidth, askedHeight) : null;
        CallVideoResolutionOption? picked = pickedWidth > 0 ? new CallVideoResolutionOption(pickedWidth, pickedHeight) : null;

        CallVideoResolutionOption start = CallVideoPreferences.ScreenShareStartResolution(monitor, asked, picked);

        Assert.Equal(new CallVideoResolutionOption(expectedWidth, expectedHeight), start);
    }

    [Theory]
    [InlineData(null, "medium")]
    [InlineData(0.10, "low")]
    [InlineData(0.50, "medium")]
    [InlineData(0.90, "high")]
    public void ProcessorLoad_ClassifiesCoarsely(double? busy, string expected)
        => Assert.Equal(expected, ProcessorLoad.Classify(busy));

    [Fact]
    public void ProcessorLoad_ReadsSomething()
        => Assert.Contains(ProcessorLoad.Read(), new[] { "low", "medium", "high" });

    [Fact]
    public void NativeWebRtcMediaProbe_ParsesCapabilityJsonWithoutEnablingBackend()
    {
        const string json = """
            {
              "abi_version": 7,
              "available": false,
              "backend": "libwebrtc",
              "transport": "omni_quic_datagram_control",
              "supports_peer_connection": false,
              "supports_rtp_over_omni_quic": false,
              "supports_rtcp_feedback": false,
              "native_session_scaffold": true,
              "native_session_scaffold_codec": "h264",
              "native_session_scaffold_codecs": ["h264"],
              "native_session_nv12_input": true,
              "native_session_bgra_input": true,
              "native_session_bgra_output": true,
              "codec_roundtrip_smoke": true,
              "codec_roundtrip_encoded_bytes": 1234,
              "codec_roundtrip_diagnostics": "h264 encode/decode color-bars ok",
              "hardware_codecs": ["h264"],
              "hardware_h264_probe": {
                "media_foundation_available": true,
                "encoder_count": 1,
                "decoder_count": 1,
                "encoder_names": ["Test HW Encoder"],
                "decoder_names": ["Test HW Decoder"],
                "production_session": true,
                "reason": "test proof"
              },
              "software_codecs": [],
              "reason": "session backend is not implemented yet"
            }
            """;

        NativeWebRtcMediaProbeResult result = NativeWebRtcMediaProbe.ParseProbeJsonForTests(json);

        Assert.True(result.DllLoaded);
        Assert.False(result.Available);
        Assert.Equal("libwebrtc", result.Backend);
        Assert.False(result.SupportsRtpOverOmniQuic);
        Assert.False(result.SupportsRtcpFeedback);
        Assert.True(result.NativeSessionScaffold);
        Assert.Equal("h264", result.NativeSessionScaffoldCodec);
        Assert.Contains("h264", result.NativeSessionScaffoldCodecs);
        Assert.True(result.NativeSessionNv12Input);
        Assert.True(result.NativeSessionBgraInput);
        Assert.True(result.NativeSessionBgraOutput);
        Assert.True(result.CodecRoundtripSmoke);
        Assert.Equal(1234ul, result.CodecRoundtripEncodedBytes);
        Assert.Contains("h264", result.HardwareCodecs);
        Assert.True(result.HardwareH264Probe.MediaFoundationAvailable);
        Assert.Equal(1u, result.HardwareH264Probe.EncoderCount);
        Assert.Equal(1u, result.HardwareH264Probe.DecoderCount);
        Assert.True(result.HardwareH264Probe.ProductionSession);
        Assert.Contains("Test HW Encoder", result.HardwareH264Probe.EncoderNames);
        Assert.Contains("not implemented", result.Diagnostics, StringComparison.OrdinalIgnoreCase);
        Assert.Contains("mf_h264_hw", result.Summary, StringComparison.Ordinal);
        Assert.Contains("color-bars ok", result.Diagnostics, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public void NativeWebRtcMediaProbe_MediaFoundationEnumerationDoesNotClaimProductionHardware()
    {
        const string json = """
            {
              "abi_version": 7,
              "available": true,
              "backend": "libwebrtc",
              "transport": "omni_quic_datagram_control",
              "supports_peer_connection": false,
              "supports_rtp_over_omni_quic": true,
              "supports_rtcp_feedback": true,
              "native_session_scaffold": true,
              "native_session_scaffold_codec": "h264",
              "native_session_scaffold_codecs": ["h264"],
              "native_session_nv12_input": true,
              "native_session_bgra_input": true,
              "native_session_bgra_output": true,
              "codec_roundtrip_smoke": true,
              "codec_roundtrip_encoded_bytes": 1234,
              "codec_roundtrip_diagnostics": "h264 ok",
              "hardware_codecs": [],
              "hardware_h264_probe": {
                "media_foundation_available": true,
                "encoder_count": 1,
                "decoder_count": 1,
                "encoder_names": ["Installed HW Encoder"],
                "decoder_names": ["Installed HW Decoder"],
                "production_session": false,
                "reason": "MF MFT exists, production session is still libwebrtc"
              },
              "software_codecs": ["h264"],
              "reason": "ok"
            }
            """;

        NativeWebRtcMediaProbeResult result = NativeWebRtcMediaProbe.ParseProbeJsonForTests(json);

        Assert.Empty(result.HardwareCodecs);
        Assert.True(result.HardwareH264Probe.MediaFoundationAvailable);
        Assert.False(result.HardwareH264Probe.ProductionSession);
        Assert.DoesNotContain("h264", result.HardwareCodecs);
        Assert.Contains("prod:false", result.Summary, StringComparison.Ordinal);
    }

    [Fact]
    public void NativeWebRtcMediaProbe_RuntimeProbeIsNonFatal()
    {
        NativeWebRtcMediaProbeResult result = NativeWebRtcMediaProbe.GetProbeResult();

        Assert.False(string.IsNullOrWhiteSpace(result.Backend));
        Assert.False(string.IsNullOrWhiteSpace(result.Diagnostics));
    }

    [Fact]
    public void RealtimeMediaSelection_AudioOnlySessionOmitsTheVideoHalf()
    {
        // The camera-less shape. The Rust side sends no `video` key at all, and the
        // shell has to read that as a working call rather than a malformed selection.
        RealtimeMediaSelection selection = new(
            DialogKey: "dialog::acct",
            SessionId: "media-v2:dialog::acct",
            MaxDatagramBytes: 1000,
            Video: null,
            SelectedAtUnixMs: 123);

        string json = JsonSerializer.Serialize(
            selection,
            OmniJsonSerializerContext.Default.RealtimeMediaSelection);
        RealtimeMediaSelection? roundTripped = JsonSerializer.Deserialize(
            "{\"dialog_key\":\"dialog::acct\",\"session_id\":\"media-v2:dialog::acct\",\"max_datagram_bytes\":1000,\"selected_at_unix_ms\":123}",
            OmniJsonSerializerContext.Default.RealtimeMediaSelection);

        Assert.DoesNotContain("\"capture_pixel_format\"", json, StringComparison.Ordinal);
        Assert.NotNull(roundTripped);
        Assert.Null(roundTripped!.Video);
        Assert.Equal("media-v2:dialog::acct", roundTripped.SessionId);
    }

    // The camera button is offered only when the camera serves the picked size, at whatever rate it has.
    [Theory]
    [InlineData(1280, 720, true)]
    [InlineData(1920, 1080, true)]
    [InlineData(2560, 1440, false)]
    [InlineData(3840, 2160, false)]
    public void Camera_ServesOnlyTheSizesItsFormatsCover(int width, int height, bool served)
    {
        CallVideoCaptureProbeResult camera = CallVideoCaptureProbe.FromObservedFormats(
        [
            new CallVideoCaptureFormat(1280, 720, 30, CallVideoPreferences.CapturePixelFormatBgra, "test"),
            new CallVideoCaptureFormat(1920, 1080, 30, CallVideoPreferences.CapturePixelFormatNv12, "test"),
        ]);
        CallVideoResolutionOption size = new(width, height);

        Assert.Equal(served, CallVideoPreferences.CanCaptureVideo(size, camera));
        Assert.False(CallVideoPreferences.CanCaptureVideo(size, CallVideoCaptureProbe.FromObservedFormats([])));
    }

    [Fact]
    public void CallVideoPreferences_FrameRateAndCodecComeBackAsTheyWereKept()
    {
        foreach (CallVideoFrameRatePreference rate in Enum.GetValues<CallVideoFrameRatePreference>())
        {
            Assert.Equal(rate, CallVideoPreferences.ParseFrameRatePreference(CallVideoPreferences.FormatFrameRatePreference(rate)));
        }

        foreach (CallVideoCodecPreference codec in Enum.GetValues<CallVideoCodecPreference>())
        {
            Assert.Equal(codec, CallVideoPreferences.ParseCodecPreference(CallVideoPreferences.FormatCodecPreference(codec)));
        }
    }

    [Fact]
    public void CallVideoPreferences_ResolutionOptionsComeFromTheSourceAndDefaultTo720p()
    {
        IReadOnlyList<CallVideoResolutionOption> options =
            CallVideoPreferences.BuildResolutionOptions(1920, 1080);

        // Верхняя строка — максимум источника, ничего выше него не предлагаем.
        Assert.Equal(new CallVideoResolutionOption(1920, 1080), options[0]);
        Assert.All(options, option => Assert.True(option.Height <= 1080));
        Assert.Contains(new CallVideoResolutionOption(1280, 720), options);

        Assert.Equal(
            new CallVideoResolutionOption(1280, 720),
            CallVideoPreferences.DefaultResolution(options));
    }

    [Fact]
    public void CallVideoPreferences_DefaultFallsBackToTheSourceMaxWhenItIsBelow720p()
    {
        // Камера отдаёт максимум 640x480 — «базово 720p» тут неисполнимо, и по умолчанию
        // предлагаем её собственный максимум, а не ступень, которой у неё нет.
        IReadOnlyList<CallVideoResolutionOption> options =
            CallVideoPreferences.BuildResolutionOptions(640, 480);

        Assert.Equal(new CallVideoResolutionOption(640, 480), options[0]);
        Assert.DoesNotContain(options, option => option.Height > 480);
        Assert.Equal(
            new CallVideoResolutionOption(640, 480),
            CallVideoPreferences.DefaultResolution(options));
    }

    [Fact]
    public void CallVideoPreferences_ResolutionOptionsKeepBothSidesEven()
    {
        // 1366x768 — обычная матрица ноутбука, и 1366*540/768 = 960.6. Нечётная сторона роняет
        // создание сессии H.264, поэтому округление обязано быть до чётного.
        IReadOnlyList<CallVideoResolutionOption> options =
            CallVideoPreferences.BuildResolutionOptions(1366, 768);

        Assert.All(options, option =>
        {
            Assert.Equal(0, option.Width % 2);
            Assert.Equal(0, option.Height % 2);
        });
    }

    [Fact]
    public void CallVideoPreferences_NoSourceMeansNoChoiceButStillANonZeroDefault()
    {
        IReadOnlyList<CallVideoResolutionOption> options =
            CallVideoPreferences.BuildResolutionOptions(0, 0);

        Assert.Empty(options);
        CallVideoResolutionOption fallback = CallVideoPreferences.DefaultResolution(options);
        Assert.True(fallback.Width > 0);
        Assert.True(fallback.Height > 0);
    }
}
