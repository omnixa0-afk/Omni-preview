using System.Buffers;
using System.Buffers.Binary;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;
using Omni.Windows.App.Core;
using Windows.Graphics.Imaging;
using Windows.Foundation;
using Windows.Media;
using Windows.Media.Capture;
using Windows.Media.Capture.Frames;
using Windows.Media.Devices;
using Windows.Media.MediaProperties;
using WinRT;

namespace Omni.Windows.App.Features.Calls;

// Diagnostics text builders: assembles the human-readable call/media diagnostics overlay from
// local capture/encode counters and the native sender/receiver session JSON. Split out of
// CallVideoService.cs as a partial; same class, identical IL, no behaviour change.
internal sealed partial class CallVideoService
{
    /// <summary>
    /// Ask for a diagnostics refresh. Costs an interlocked write — the string is built by
    /// <see cref="DiagnosticsLoopAsync"/>, on its own thread.
    ///
    /// It used to build the text right here, and the callers are the hot paths: every encoded
    /// frame, every render tick, every drained packet. Twice a second one of them paid for two
    /// FFI calls that serialize the native session state to JSON **while holding that session's
    /// mutex**, two JsonDocument parses and a three-kilobyte string — on the thread that was in
    /// the middle of encoding a frame. That is a periodic hitch on the video path, and it is
    /// exactly the kind the user feels but no counter shows. See docs/bugs/media-hitching.md.
    /// </summary>
    private void PublishDiagnostics(bool force = false)
    {
        Interlocked.Exchange(ref diagnosticsRefreshRequested, 1);
        if (force)
        {
            // A forced refresh is a state change (an error, a source switch): let the UI re-read
            // the service now rather than at the next diagnostics tick. Raising the event is
            // cheap; building the text is not, and that still waits for the loop.
            PublishStateChanged();
        }
    }

    /// <summary>
    /// The one place the diagnostics string is built. Also the place the receiver's decoded-frame
    /// counters are refreshed from — <see cref="BuildDiagnosticsText"/>
    /// does that as a side effect, at the same 500 ms cadence it always did.
    /// </summary>
    private async Task DiagnosticsLoopAsync(CoreCall call)
    {
        CancellationToken token = call.Stop.Token;
        long lastTraceMs = Environment.TickCount64;
        long lastRendered = 0;
        while (!token.IsCancellationRequested)
        {
            try
            {
                await Task.Delay(DiagnosticsPublishIntervalMs, token);
                // Sample even if video has stopped producing frames and no UI refresh was requested.
                long now = Environment.TickCount64;
                if (Core.AppTrace.IsEnabled && now - lastTraceMs >= 1000)
                {
                    string? captureTotals = screenShareSource switch
                    {
                        ScreenShareCaptureSource wgc => wgc.CaptureTotals(),
                        MonitorCaptureSource monitor => monitor.CaptureTotals(),
                        _ => null,
                    };
                    if (captureTotals is not null)
                    {
                        Core.AppTrace.Write("media/screen-capture",
                            $"start_ms={screenShareCaptureStartedAtMs} {captureTotals} " +
                            $"selected={Interlocked.Read(ref captureFramesArrived)} " +
                            $"target_fps={call.Snapshot?.SendTarget.Fps} target_bps={call.Snapshot?.SendTarget.BitrateBps}");
                    }
                    long rendered = Interlocked.Read(ref framesRendered);
                    long lastPresent = Interlocked.Read(ref lastRemoteFrameRenderedAtMs);
                    if (lastPresent > 0)
                    {
                        Core.AppTrace.Write("media/video-present",
                            $"window_ms={now - lastTraceMs} presented={Math.Max(0, rendered - lastRendered)} " +
                            $"gap_max_ms={Interlocked.Exchange(ref renderGapMaxMs, 0)} " +
                            $"since_present_ms={Math.Max(0, now - lastPresent)} live={HasRemoteVideo}");
                    }
                    lastRendered = rendered;
                    lastTraceMs = now;
                }
                if (Interlocked.Exchange(ref diagnosticsRefreshRequested, 0) == 0)
                {
                    continue;
                }

                string text = BuildCoreCallDiagnosticsText(call);
                _ = RunOnUiAsync(() => diagnosticsTextBlock.Text = text);
                PublishStateChanged();
            }
            catch (OperationCanceledException)
            {
                throw;
            }
            catch
            {
                // Diagnostics must never take the call down with them.
            }
        }
    }

    /// <summary>
    /// The codec of each direction in words, as rows of Diagnostics → Media (ADR §8): «Ваше видео:
    /// AV1», «Видео собеседника: HEVC — AV1 отключён настройкой «Кодек видео» у получателя» (a reason
    /// only when a setting decided it; the rest is in the trace, `media/codec-choice`). Empty
    /// without video. Ends with a newline so the technical line stays a row of its own.
    /// <paramref name="sendEncoder"/>: the encoder that really runs (the MFT's own name, e.g.
    /// «Intel® Quick Sync Video H.264 Encoder MFT») — which card encodes was invisible before, and
    /// a card chosen in Settings could be silently replaced by another (live 2026-10-30).
    /// <paramref name="groupCodecs"/>: only in a group call, the codecs of the pictures shown now — each
    /// member sends in their own, and the agreed incoming stream says nothing about it.
    /// </summary>
    internal static string FormatVideoDirectionsForPeople(
        RealtimeVideoStream? send,
        RealtimeVideoStream? receive,
        string? sendEncoder = null,
        IReadOnlyCollection<string>? groupCodecs = null)
    {
        if (send is null && (groupCodecs is null ? receive is null : groupCodecs.Count == 0))
        {
            return string.Empty;
        }

        static string Line(string label, RealtimeVideoStream? stream, string? encoder)
            => stream is null
                ? Loc.F("{0}: не идёт\n", label)
                : Loc.F("{0}: {1}, {2}×{3}, {4} к/с", label, CodecForPeople(stream.Codec), stream.Width, stream.Height, stream.Fps) +
                  (string.IsNullOrWhiteSpace(stream.Reason) ? string.Empty : $" — {Loc.Core(stream.Reason)}") +
                  (string.IsNullOrWhiteSpace(encoder) ? string.Empty : Loc.F("; кодирует {0}", encoder)) + "\n";

        string own = Line(Loc.T("Ваше видео"), send, sendEncoder);
        return groupCodecs is null
            ? own + Line(Loc.T("Видео собеседника"), receive, null)
            : own + (groupCodecs.Count == 0
                ? Loc.F("{0}: не идёт\n", Loc.T("Видео участников"))
                : $"{Loc.T("Видео участников")}: {string.Join(", ", groupCodecs.Select(CodecForPeople).Distinct())}\n");
    }

    /// Call media is always sealed end to end (1:1 and group); the count is what was dropped on the
    /// way in because it did not open with the sender's key or came twice — a steady count in a
    /// working call means someone on the path is sending into it.
    private static string FormatEndToEndForPeople(ulong dropped)
        => dropped == 0
            ? Loc.T("Сквозное шифрование: включено\n")
            : Loc.F("Сквозное шифрование: включено, отброшено {0} (не открылись или повтор)\n", dropped);

    private static string CodecForPeople(string codec)
        => CallVideoCodecNames.ParseCodec(codec) switch
        {
            CallVideoCodecKind.Av1 => "AV1",
            CallVideoCodecKind.H265 => "HEVC",
            CallVideoCodecKind.H264 => "H.264",
            _ => codec,
        };

    // The shape of the peer's picture on the swapchain: the renderer fits it whole into the panel
    // with bars (FitViewport in d3d11_video_renderer.h), so a remote-control viewer's pointer maps
    // through the picture's own rectangle, not the panel's.
    internal (int Width, int Height)? RemotePresentedSize =>
        coreCall?.PresentedSize is { } size ? (size.Item1, size.Item2) : null;
}
