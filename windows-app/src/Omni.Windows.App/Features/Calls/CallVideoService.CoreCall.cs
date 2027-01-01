using System.Collections.Concurrent;
using System.Runtime.InteropServices;
using System.Text.Json;
using Microsoft.UI.Xaml;
using Omni.Windows.App.Core;
using WinRT;

namespace Omni.Windows.App.Features.Calls;

// A call's media, 1:1 or group, led by the core (docs/decisions/call-media-in-core.md, «Перевод оболочки»). The core
// negotiates, builds the sessions, runs the sound, the ABR, the path watch and the watch
// over broken codecs and stuck receivers. The shell opens the video source the snapshot asks for, hands its frames to the sender
// lease and draws through the receiver lease — in a group, one lease per sender, each into its tile.
//
// Threads: the watcher waits on the snapshot; the presenter is the only thread that calls into the
// receiver lease (attach, resize, render, drain), so the UI thread never waits on a decoder (a group has
// one presenter per sender, so a decoder stuck in a driver costs one tile); capture
// threads push into the sender lease. The UI thread only binds the swapchain to the panel.
internal sealed partial class CallVideoService
{
    private const int CoreCallThreadJoinMs = 3_000;
    private const int CoreCallPresentedSizeReadMs = 500;

    // A video change is waited for this long past the camera's own timeout, and this long when the call
    // has no video to send (then no source is ever asked for).
    private const int CoreCallVideoGraceMs = 5_000;
    private const int CoreCallNoVideoMs = 3_000;
    // A change the running sender takes in place asks for no new source.
    private const int CoreCallInPlaceMs = 1_500;

    private volatile CoreCall? coreCall;

    // A presenter inside one native call this long is stuck in the decoder: the core gives such a
    // receiver up after 3 s, and the one it builds next gets a presenter of its own.
    private const int PresenterStuckMs = 2_500;

    private const int GroupLevelsReadMs = 50;

    // One start or stop at a time.
    private readonly SemaphoreSlim mediaLifecycleSync = new(1, 1);
    private volatile CancellationTokenSource? coreCallStart;

    /// Ends with the call; already over when none runs.
    private CancellationToken CallToken => coreCall?.Stop.Token ?? new CancellationToken(canceled: true);

    private sealed class CoreCall(string dialogKey, CallVideoCaptureProbeResult captureProbe, bool cameraNotNeeded)
    {
        // What the camera offered when the call began.
        internal CallVideoCaptureProbeResult CaptureProbe { get; } = captureProbe;
        internal bool CameraNotNeeded { get; } = cameraNotNeeded;
        internal string DialogKey { get; } = dialogKey;
        internal bool IsGroup { get; } = dialogKey.StartsWith("group:", StringComparison.Ordinal);
        internal CancellationTokenSource Stop { get; } = new();

        // Written under SnapshotSync (the watcher and the command thread both read the core); read anywhere.
        internal readonly object SnapshotSync = new();
        internal volatile RustBridge.CallMediaSnapshot? Snapshot;
        internal volatile string? SilentMicrophoneName;

        // Commands go one after another, in the order they were given: a fast mute-unmute must not swap.
        internal readonly object CommandSync = new();
        internal Task Commands = Task.CompletedTask;

        internal Thread? Watcher;
        internal volatile Thread? Presenter;
        // The presenter in charge (a stuck one is replaced and must touch nothing when it returns), and
        // since when it has been in its tick (0 — waiting for the next). Interlocked.
        internal long PresenterGeneration;
        internal long PresenterBusySinceMs;

        // A group's presenters: the receiver (epoch) each sender's thread draws. Threads under SnapshotSync.
        internal readonly ConcurrentDictionary<string, ulong> GroupPresenterEpochs = new(StringComparer.Ordinal);
        internal readonly List<Thread> GroupPresenters = [];

        // The source the shell runs for the call and the generation it answered; changed only under
        // SourceSync, one source change at a time.
        internal readonly SemaphoreSlim SourceSync = new(1, 1);
        internal string? SourceKind;
        internal ulong SourceGeneration;
        internal ulong LastSourceGeneration; // the newest the core asked for; Interlocked

        internal readonly object SenderSync = new();
        internal CallMediaLease? Sender; // under SenderSync

        // Panel pixels and the inverse composition scale, written on the UI thread, applied by the
        // presenter on its next tick.
        internal volatile Tuple<int, int, float, float>? PanelSizing;
        internal volatile Tuple<int, int>? PresentedSize;

        // A degrade the call screen has not said yet (TakeCallNotice).
        internal string? PendingNotice;
    }

    // ---- start / stop -----------------------------------------------------------------------------

    private void CancelCoreCallStart() => coreCallStart?.Cancel();

    private async Task StartCoreCallAsync(string dialogKey, bool startMuted)
    {
        CancellationTokenSource start = new();
        coreCallStart = start;
        await mediaLifecycleSync.WaitAsync();
        try
        {
            if (coreCall is { } running && string.Equals(running.DialogKey, dialogKey, StringComparison.Ordinal))
            {
                return;
            }

            await StartCoreCallLockedAsync(dialogKey, startMuted, start.Token);
        }
        catch (OperationCanceledException) when (start.IsCancellationRequested)
        {
            // Hung up before the media came up: nothing to report.
            Core.AppTrace.Write("media/start-stage", $"core start cancelled dialog={dialogKey}");
        }
        finally
        {
            Interlocked.CompareExchange(ref coreCallStart, null, start);
            mediaLifecycleSync.Release();
        }
    }

    private async Task StartCoreCallLockedAsync(string dialogKey, bool startMuted, CancellationToken token)
    {
        long startedAtMs = Environment.TickCount64;
        // Whatever ran before (a group call, another dialog's call) goes first: one call per profile.
        await StopMediaAsync("call_start");
        ResetPerCallMediaIntent(startMuted);
        InvalidateCaptureProbeIfStale();
        token.ThrowIfCancellationRequested();

        // A remote-control session's limits (Sound, CameraNotNeeded) are the 1:1 call's.
        bool isGroup = dialogKey.StartsWith("group:", StringComparison.Ordinal);
        bool cameraNotNeeded = CameraNotNeeded && !isGroup;
        CallVideoCaptureProbeResult captureProbe = cameraNotNeeded
            ? CallVideoCaptureProbeResult.Unavailable("not_needed")
            : await EnsureCaptureProbeAsync(token);
        long probedAtMs = Environment.TickCount64;

        CoreCall call = new(dialogKey, captureProbe, cameraNotNeeded);
        await RunOnUiAsync(() =>
        {
            call.PanelSizing = CurrentPanelSizing();
            WireRemoteGpuPanelHandlersOnce();
        });
        token.ThrowIfCancellationRequested();

        if (Core.AppTrace.IsEnabled)
        {
            nativeObjectsAtCallStart = CallEndDiagnostics.ReadNativeObjects("stage=call_start");
        }

        mediaUnopenedAtCallStart = Core.NativeMethods.omni_calls_media_unopened_total();
        ResetMediaCounters();
        // Off the caller: the first call of the process also waits for the codec proof here.
        await Task.Run(() => rustBridge.StartCallMedia(new RustBridge.CallMediaSetup(
            dialogKey,
            BuildCoreCallPreferences(),
            BuildCoreCallPlatformFacts(captureProbe),
            startMuted,
            isGroup ? VoiceSound : Sound,
            cameraNotNeeded,
            PreferredMicrophoneId,
            PreferredSpeakerId)));
        lock (lifecycleSync)
        {
            activeDialogKey = dialogKey;
            coreCall = call;
        }

        if (localAudioMuted != startMuted)
        {
            // Pressed while the media was coming up.
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetMuted(localAudioMuted));
        }

        QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetShareSound(ShareSoundWanted));
        QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetShareVolume(ShareVolume));
        if (!isGroup && Sound == PlaysComputerSound)
        {
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetPlaybackVolume(PlaybackVolume));
        }

        call.Watcher = StartCoreCallThread("omni-call-media-watch", () => RunCoreCallWatcher(call), ThreadPriority.Normal);
        if (!isGroup)
        {
            StartCoreCallPresenter(call);
        }

        _ = Task.Run(() => DiagnosticsLoopAsync(call));
        Core.AppTrace.Write(
            "media/start-stage",
            $"core TOTAL={Environment.TickCount64 - startedAtMs}ms probe={probedAtMs - startedAtMs}ms " +
            $"start={Environment.TickCount64 - probedAtMs}ms");
        PublishStateChanged();
    }

    private static Thread StartCoreCallThread(string name, Action body, ThreadPriority priority)
    {
        Thread thread = new(() => body()) { IsBackground = true, Name = name, Priority = priority };
        thread.Start();
        return thread;
    }

    // Above the thread pool, below the audio: a late frame is visible, and this thread does nothing but
    // wait and present.
    private void StartCoreCallPresenter(CoreCall call)
    {
        long generation = Interlocked.Increment(ref call.PresenterGeneration);
        Interlocked.Exchange(ref call.PresenterBusySinceMs, 0);
        call.Presenter = StartCoreCallThread(
            "omni-video-present", () => RunCoreCallPresenter(call, generation), ThreadPriority.AboveNormal);
    }

    // Under mediaLifecycleSync. Each step is guarded: whatever fails, the core's call is stopped — it
    // holds the microphone.
    private async Task StopCoreCallAsync(CoreCall call, string origin)
    {
        bool traceEnd = Core.AppTrace.IsEnabled;
        string stopContext = traceEnd
            ? CallEndDiagnostics.StopContext(CallEndDiagnostics.TraceSessionId(call.DialogKey), origin)
            : string.Empty;
        Core.AppTrace.Write("media/sender-down", $"dialog={call.DialogKey}");
        call.Stop.Cancel();

        // A source change under way finishes (or gives up on the token) before the capture goes.
        await call.SourceSync.WaitAsync();
        try
        {
            await StopLocalCaptureAsync(clearLocalPreview: true);
        }
        catch (Exception ex)
        {
            RecordError($"capture stop failed: {FormatExceptionForDiagnostics(ex)}");
        }
        finally
        {
            call.SourceKind = null;
            call.SourceGeneration = 0;
            call.SourceSync.Release();
        }

        await AwaitTrackedTaskWithGraceAsync(Volatile.Read(ref localPreviewLoopTask));
        await AwaitTrackedTaskWithGraceAsync(Volatile.Read(ref remoteRenderLoopTask));
        Task commands;
        lock (call.CommandSync)
        {
            commands = call.Commands;
        }

        await commands.ContinueWith(static _ => { }, TaskScheduler.Default);
        // The presenter's longest wait is one tick.
        Thread[] presenters;
        lock (call.SnapshotSync)
        {
            presenters = [.. call.GroupPresenters];
        }

        if (call.Presenter is { } presenter)
        {
            presenters = [.. presenters, presenter];
        }

        bool joined = await Task.Run(() =>
        {
            long until = Environment.TickCount64 + CoreCallThreadJoinMs;
            return presenters.Count(thread => !thread.Join((int)Math.Max(0, until - Environment.TickCount64))) == 0;
        });
        DropCoreSender(call, null);
        try
        {
            // Off the UI thread: the conductor joins its own threads (up to ~3 s). Its end also wakes
            // the watcher.
            await Task.Run(() => rustBridge.StopCallMedia());
        }
        catch (Exception ex)
        {
            RecordError($"call media stop failed: {FormatExceptionForDiagnostics(ex)}");
        }

        joined &= await Task.Run(() => call.Watcher?.Join(CoreCallThreadJoinMs) ?? true);
        if (traceEnd)
        {
            CallEndDiagnostics.WriteStop(stopContext, $"threads_stopped joined={joined}");
        }

        ResetPerCallMediaIntent();
        string nativeObjectsAtStart = nativeObjectsAtCallStart;
        nativeObjectsAtCallStart = "null";
        lock (lifecycleSync)
        {
            coreCall = null;
            activeDialogKey = null;
            sharedMonitor = null;
        }

        ClearPendingRemoteRenderFrame();
        lock (groupTileSync)
        {
            groupTiles.Clear();
        }

        await RunOnUiAsync(() =>
        {
            int? unbindHr = ResetRemoteGpuRenderer();
            if (traceEnd)
            {
                string hr = unbindHr is int value ? $"0x{value:X8}" : "none";
                CallEndDiagnostics.WriteStop(stopContext, $"swapchain_unbind hr={hr}");
            }

            localPreviewBitmap = null;
            localPreviewImage.Source = null;
            remoteVideoBitmap = null;
            remoteVideoImage.Source = null;
            diagnosticsTextBlock.Text = Loc.T("Медиа: выкл.");
        });
        if (traceEnd)
        {
            CallEndDiagnostics.Write("media/call-end-objects", stopContext, nativeObjectsAtStart);
            _ = CallEndDiagnostics.WriteLateAsync(stopContext, nativeObjectsAtStart);
        }

        _ = GiveBackCallMemoryAsync();

        if (call.Snapshot is { HardwareFault: true })
        {
            NativeWebRtcMediaProbe.NoteHardwareFault();
        }

        if (NativeWebRtcMediaProbe.RefreshAfterCallIfHardwareFaulted() && traceEnd)
        {
            CallEndDiagnostics.WriteStop(stopContext, "reprobe_requested");
        }

        PublishStateChanged();
    }

    // At rest nothing allocates enough for the collector to run, so what a call took stays taken
    // (docs/bugs/idle-cost-2026-12.md).
    private async Task GiveBackCallMemoryAsync()
    {
        await Task.Delay(TimeSpan.FromSeconds(5)).ConfigureAwait(false);
        if (coreCall is null)
        {
            FrameBuffers.Forget();
            GC.Collect(GC.MaxGeneration, GCCollectionMode.Aggressive, blocking: true, compacting: true);
        }
    }

    // ---- what the core is told ---------------------------------------------------------------------

    private RustBridge.CallMediaPreferences BuildCoreCallPreferences()
    {
        lock (lifecycleSync)
        {
            return new RustBridge.CallMediaPreferences(
                Codec: codecPreference switch
                {
                    CallVideoCodecPreference.UpToH265 => "up_to_h265",
                    CallVideoCodecPreference.H264 => "h264",
                    _ => "auto",
                },
                Resolution: new RustBridge.CallMediaSize((uint)selectedResolution.Width, (uint)selectedResolution.Height),
                FrameRate: frameRatePreference switch
                {
                    CallVideoFrameRatePreference.Fps60 => "fps60",
                    _ => "fps30",
                },
                Bitrate: bitratePreference switch
                {
                    CallVideoBitratePreference.Economy => "economy",
                    CallVideoBitratePreference.Max => "max",
                    _ => "auto",
                },
                EncodeDeviceKey: encodeDevicePreferenceKey,
                DecodeDeviceKey: decodeDevicePreferenceKey);
        }
    }

    private static RustBridge.CallMediaPlatformFacts BuildCoreCallPlatformFacts(CallVideoCaptureProbeResult captureProbe)
    {
        JsonElement? probe = null;
        if (NativeWebRtcMediaProbe.GetProbeResult().Json is { Length: > 0 } json)
        {
            using JsonDocument document = JsonDocument.Parse(json);
            probe = document.RootElement.Clone();
        }

        return new RustBridge.CallMediaPlatformFacts(
            captureProbe.Formats
                .Select(format => new RustBridge.CallMediaCaptureFormat(format.Width, format.Height, format.Fps, format.PixelFormat))
                .ToArray(),
            probe,
            IsScreenShareSupported,
            IsOnBattery(),
            ProcessorLoad.Read());
    }

    // Before a change that makes the core announce us anew: the load and the power may have changed
    // since the call began, and so may what the camera offers.
    private void RefreshCoreCallPlatformFacts(CoreCall call)
    {
        CallVideoCaptureProbeResult? probe;
        lock (lifecycleSync)
        {
            probe = captureProbeResult;
        }

        QueueCoreCallCommand(call, RustBridge.CallMediaCommand.UpdatePlatformFacts(
            BuildCoreCallPlatformFacts(call.CameraNotNeeded ? call.CaptureProbe : probe ?? call.CaptureProbe)));
    }

    private Task UpdateCoreCallPreferencesAsync(CoreCall call)
    {
        RefreshCoreCallPlatformFacts(call);
        return RunCoreCallCommandAsync(call, RustBridge.CallMediaCommand.UpdatePreferences(BuildCoreCallPreferences()));
    }

    // In the order given; the task carries a refusal to the caller.
    private Task RunCoreCallCommandAsync(CoreCall call, RustBridge.CallMediaCommand command)
    {
        lock (call.CommandSync)
        {
            return call.Commands = RunAfterAsync(call.Commands);
        }

        async Task RunAfterAsync(Task previous)
        {
            // The one before told its own caller how it went.
            await previous.ContinueWith(static _ => { }, TaskScheduler.Default);
            if (call.Stop.IsCancellationRequested)
            {
                return;
            }

            rustBridge.SendCallMediaCommand(command);
            RefreshCoreCallSnapshot(call);
        }
    }

    // The same with nobody waiting: a failure goes to the diagnostics.
    private void QueueCoreCallCommand(CoreCall call, RustBridge.CallMediaCommand command)
        => _ = ReportAsync(RunCoreCallCommandAsync(call, command), command.Command);

    private async Task ReportAsync(Task command, string name)
    {
        try
        {
            await command;
        }
        catch (Exception ex)
        {
            RecordError($"call media {name} failed: {FormatExceptionForDiagnostics(ex)}");
        }
    }

    // A change of what we show, returned from once the source runs, or was given up, so the caller can
    // say which. The core rebuilds the sender and only then asks for the source.
    private async Task ChangeCoreCallVideoAsync(CoreCall call, RustBridge.CallMediaCommand command)
    {
        ulong before = Interlocked.Read(ref call.LastSourceGeneration);
        RefreshCoreCallPlatformFacts(call);
        await RunCoreCallCommandAsync(call, command);
        long startedAtMs = Environment.TickCount64;
        long sourceWantedAtMs = startedAtMs;
        while (!call.Stop.IsCancellationRequested)
        {
            long now = Environment.TickCount64;
            RustBridge.CallMediaSnapshot? snapshot = call.Snapshot;
            if (snapshot is { CameraRequested: false, ScreenShareRequested: false } ||
                now - startedAtMs > (long)CameraStartTimeout.TotalMilliseconds + CoreCallVideoGraceMs)
            {
                break;
            }

            if (snapshot?.WantedVideoSource is { } wanted)
            {
                sourceWantedAtMs = now;
                if (snapshot.LocalVideoActive &&
                    (wanted.Generation > before || now - startedAtMs > CoreCallInPlaceMs))
                {
                    break;
                }
            }
            else if (now - sourceWantedAtMs > CoreCallNoVideoMs)
            {
                break;
            }

            await Task.Delay(50);
        }

        PublishStateChanged();
    }

    // ---- the snapshot ------------------------------------------------------------------------------

    private void RunCoreCallWatcher(CoreCall call)
    {
        CancellationToken token = call.Stop.Token;
        ulong seen = 0;
        while (!token.IsCancellationRequested)
        {
            ulong change;
            try
            {
                change = rustBridge.WaitCallMediaChange(seen, RustBridge.CallMediaWaitSliceMs);
            }
            catch (Exception ex)
            {
                RecordError($"call media wait failed: {FormatExceptionForDiagnostics(ex)}");
                token.WaitHandle.WaitOne(500);
                continue;
            }

            if (token.IsCancellationRequested)
            {
                return;
            }

            if (change == 0)
            {
                // No call runs in the core (it answers at once then): do not spin on it.
                token.WaitHandle.WaitOne(250);
                continue;
            }

            if (change == seen)
            {
                continue;
            }

            seen = change;
            try
            {
                RefreshCoreCallSnapshot(call);
            }
            catch (Exception ex)
            {
                RecordError($"call media snapshot failed: {FormatExceptionForDiagnostics(ex)}");
            }
        }
    }

    private void RefreshCoreCallSnapshot(CoreCall call)
    {
        bool sourceChanged;
        lock (call.SnapshotSync)
        {
            // Read inside: two readers must not store theirs in the wrong order.
            if (rustBridge.GetCallMediaSnapshot() is not { } snapshot ||
                !string.Equals(snapshot.DialogKey, call.DialogKey, StringComparison.Ordinal))
            {
                return;
            }

            RustBridge.CallMediaSnapshot? previous = call.Snapshot;
            if (snapshot.MicrophoneSilent && previous is not { MicrophoneSilent: true })
            {
                call.SilentMicrophoneName = ReadMicrophoneName();
            }

            if (previous is not null && previous.SenderEpoch != snapshot.SenderEpoch)
            {
                // A new sender: the next frame takes a lease on it.
                DropCoreSender(call, null);
            }

            if (snapshot.Degrade is { } degrade && degrade != previous?.Degrade)
            {
                Volatile.Write(ref call.PendingNotice, CoreCallDegradeText(degrade));
            }

            if (snapshot.ShareSound == ShareSoundUnavailable && previous?.ShareSound != ShareSoundUnavailable)
            {
                Volatile.Write(ref call.PendingNotice, Loc.T("Показ идёт без звука: звук этого компьютера передать не удалось."));
            }

            if (previous is not null && previous.ReceiverEpoch != snapshot.ReceiverEpoch &&
                Interlocked.Read(ref call.PresenterBusySinceMs) is > 0 and var busySince &&
                Environment.TickCount64 - busySince >= PresenterStuckMs)
            {
                StartCoreCallPresenter(call);
            }

            StartGroupPresenters(call, snapshot);
            if (snapshot.WantedVideoSource is { } wanted)
            {
                Interlocked.Exchange(ref call.LastSourceGeneration, wanted.Generation);
            }

            sourceChanged = !SameVideoSource(previous?.WantedVideoSource, snapshot.WantedVideoSource);
            call.Snapshot = snapshot;
        }

        if (sourceChanged)
        {
            _ = SyncCoreVideoSourceAsync(call);
        }

        PublishDiagnostics();
        PublishStateChanged();
    }

    // The microphone the call opened: the picked one, or Windows' default.
    private string ReadMicrophoneName()
    {
        IReadOnlyList<NativeWebRtcMediaEngine.AudioDeviceOption> microphones =
            NativeWebRtcMediaEngine.ListAudioDevices().Microphones;
        string? picked = PreferredMicrophoneId;
        string? name = (microphones.FirstOrDefault(device => device.Id == picked) ??
                        microphones.FirstOrDefault(device => device.IsDefault))?.Name;
        return string.IsNullOrEmpty(name) ? Loc.T("Микрофон") : name;
    }

    // Diagnostics → Media: the agreed streams in words, as for a group, then the core's technical lines.
    private string BuildCoreCallDiagnosticsText(CoreCall call)
    {
        RealtimeMediaSelection? selection = rustBridge.GetRealtimeMediaNegotiation(call.DialogKey).LocalSelection;
        RustBridge.CallMediaSnapshot? snapshot = call.Snapshot;
        // The agreed streams exist from the answer on: a direction is named only while its video runs.
        string directions = FormatVideoDirectionsForPeople(
            snapshot is { LocalVideoActive: true } ? selection?.SendStream : null,
            snapshot is { RemoteVideoPresent: true } ? selection?.ReceiveStream : null,
            snapshot?.Encoder,
            call.IsGroup ? [.. snapshot?.GroupSenders.Select(s => s.ShownCodec).OfType<string>() ?? []] : null);
        return (directions.Length == 0 ? Loc.T("Видео не идёт: звонок со звуком\n") : directions) +
               FormatEndToEndForPeople(
                   Core.NativeMethods.omni_calls_media_unopened_total() - mediaUnopenedAtCallStart) +
               $"shell: capture={captureDiagnostics} {captureProbeDiagnostics} frames_sent={Interlocked.Read(ref framesSent)} " +
               $"frames_arrived={Interlocked.Read(ref captureFramesArrived)} skipped_busy={Interlocked.Read(ref captureFramesSkippedBusy)} " +
               $"processing_max_ms={Interlocked.Read(ref captureProcessingMaxMs)} " +
               $"frames_drawn={Interlocked.Read(ref framesRendered)} draw_errors={Interlocked.Read(ref renderStalls)} " +
               $"swapchain_rebinds={Interlocked.Read(ref swapChainRebinds)} error={(lastError.Length == 0 ? "none" : lastError)}\n" +
               (snapshot?.Diagnostics ?? string.Empty);
    }

    private static bool SameVideoSource(RustBridge.CallMediaVideoSource? a, RustBridge.CallMediaVideoSource? b)
        => a is null ? b is null : b is not null && a.Generation == b.Generation && a.Kind == b.Kind;

    private static string CoreCallDegradeText(string degrade) => degrade switch
    {
        "camera_unavailable" => Loc.T("Камера недоступна — звонок продолжается со звуком."),
        "screen_share_unavailable" => Loc.T("Демонстрация экрана недоступна — звонок продолжается со звуком."),
        "microphone_closed" => Loc.T("Микрофон не выключился, поэтому его закрыли."),
        _ => degrade,
    };

    /// <summary>
    /// A line the call screen should say once (the call went on without something the person asked
    /// for); null when there is none. Taking it clears it.
    /// </summary>
    internal string? TakeCallNotice()
        => coreCall is { } call ? Interlocked.Exchange(ref call.PendingNotice, null) : null;

    // ---- the video source ----------------------------------------------------------------------------

    // Bring the running source to what the latest snapshot wants, and answer the core for the
    // generation. One change at a time: a change that lands meanwhile is picked up by the next pass,
    // which reads the newest snapshot.
    private async Task SyncCoreVideoSourceAsync(CoreCall call)
    {
        CancellationToken token = call.Stop.Token;
        try
        {
            await call.SourceSync.WaitAsync(token);
        }
        catch (OperationCanceledException)
        {
            return;
        }

        try
        {
            RustBridge.CallMediaVideoSource? wanted = call.Snapshot?.WantedVideoSource;
            if (wanted is not null && call.SourceKind == wanted.Kind && call.SourceGeneration == wanted.Generation)
            {
                return;
            }

            if (call.SourceKind is not null)
            {
                // Between two senders the source is wanted by nobody for a moment: keep the preview.
                await StopLocalCaptureAsync(clearLocalPreview:
                    call.Snapshot is not ({ CameraRequested: true } or { ScreenShareRequested: true }));
                call.SourceKind = null;
                call.SourceGeneration = 0;
            }

            if (wanted is null || token.IsCancellationRequested)
            {
                PublishStateChanged();
                return;
            }

            // Wake the hardware encoder's device while the camera or the screen starts: the encoder is
            // made on the first frame, and a device made then held that frame for ~0.3 s, seconds on a
            // sleeping hybrid-laptop card (docs/bugs/call-first-key-frame-not-decoded.md). The ringing
            // warms it only for a call with a camera; this covers video turned on during the call.
            NativeWebRtcMediaProbe.PrepareVideoEncode();
            try
            {
                uint? declaredFps = await StartCoreVideoSourceAsync(call, wanted, token);
                call.SourceKind = wanted.Kind;
                call.SourceGeneration = wanted.Generation;
                rustBridge.SendCallMediaCommand(
                    RustBridge.CallMediaCommand.VideoSourceStarted(wanted.Generation, declaredFps));
            }
            catch (OperationCanceledException)
            {
                // The call is stopping; its stop takes the capture down.
            }
            catch (Exception ex)
            {
                captureDiagnostics = $"{wanted.Kind}_unavailable: {FormatExceptionForDiagnostics(ex)}";
                RecordError($"video source failed: {FormatExceptionForDiagnostics(ex)}");
                call.SourceKind = null;
                call.SourceGeneration = 0;
                await StopLocalCaptureAsync(clearLocalPreview: true);
                rustBridge.SendCallMediaCommand(
                    RustBridge.CallMediaCommand.VideoSourceFailed(wanted.Generation, ex.Message));
            }

            PublishStateChanged();
        }
        catch (Exception ex)
        {
            // Nobody awaits this task; the core still waits for an answer and shows no video.
            RecordError($"video source change failed: {FormatExceptionForDiagnostics(ex)}");
        }
        finally
        {
            call.SourceSync.Release();
        }
    }

    // The declared frame rate of the source (the camera's profile; null for a screen, which delivers
    // on change).
    private async Task<uint?> StartCoreVideoSourceAsync(
        CoreCall call, RustBridge.CallMediaVideoSource wanted, CancellationToken token)
    {
        if (wanted.Kind == "screen")
        {
            await RunOnUiAsync(() => StartScreenCapture(call.DialogKey));
            lock (lifecycleSync)
            {
                if (screenShareSource is null)
                {
                    throw new InvalidOperationException("no screen chosen to share");
                }

                localCameraActive = true;
            }

            return null;
        }

        lock (lifecycleSync)
        {
            ApplyWantedCameraFormat(wanted);
            localCameraActive = true;
        }

        try
        {
            await StartCaptureAsync(token);
        }
        catch
        {
            lock (lifecycleSync)
            {
                localCameraActive = false;
            }

            throw;
        }

        int profileFps = activeCaptureProfileFps;
        return (uint)(profileFps > 0 ? profileFps : (int)wanted.Fps);
    }

    // The camera format the core picked from the probe: the capture opens exactly that (the format
    // matching in CallVideoService.CaptureFormats.cs reads these fields).
    private void ApplyWantedCameraFormat(RustBridge.CallMediaVideoSource wanted)
    {
        targetCaptureWidth = Math.Clamp((int)wanted.Width, 2, CallVideoPreferences.MaxVideoSide);
        targetCaptureHeight = Math.Clamp((int)wanted.Height, 2, CallVideoPreferences.MaxVideoSide);
        targetFps = Math.Clamp((int)wanted.Fps, 1, 60);
        activeCaptureProfileFps = 0;
        selectedCapturePixelFormat = NormalizeCapturePixelFormat(wanted.PixelFormat);
    }

    // ---- frames ------------------------------------------------------------------------------------

    private CallMediaLease? CoreSender(CoreCall call)
    {
        lock (call.SenderSync)
        {
            return call.Sender ??= rustBridge.AcquireCallMediaSenderLease();
        }
    }

    // Capture thread. The frame goes as it is: the lease paces it and scales it to the ABR's size.
    private void PushBgraToCoreCall(CoreCall call, ReadOnlySpan<byte> bgra, int stride, int width, int height)
    {
        if (CoreSender(call) is { } lease)
        {
            SettlePush(call, lease, lease.PushBgra(bgra, stride, width, height, out _, out _), width, height);
        }
    }

    // The same for a camera's frame.
    private void PushFrameToCoreCall(CoreCall call, CapturedVideoFrame frame)
    {
        CallMediaLease? lease = CoreSender(call);
        if (lease is null)
        {
            return; // no sender now (audio only, or between senders)
        }

        ReadOnlySpan<byte> buffer = frame.EncodeBuffer.AsSpan(0, frame.EncodeLength);
        CallMediaCode code;
        if (frame.EncodePixelFormat == CallVideoPixelFormat.NV12)
        {
            int yLength = checked(frame.Width * frame.Height);
            if (buffer.Length < yLength)
            {
                throw new InvalidOperationException("NV12 frame is shorter than its Y plane.");
            }

            code = lease.PushNv12(
                buffer[..yLength], frame.Width, buffer[yLength..], frame.Width, frame.Width, frame.Height,
                out _, out _);
        }
        else if (frame.EncodePixelFormat == CallVideoPixelFormat.Bgra)
        {
            code = lease.PushBgra(buffer, checked(frame.Width * 4), frame.Width, frame.Height, out _, out _);
        }
        else
        {
            throw new InvalidOperationException($"The call's sender does not take {frame.EncodePixelFormat}.");
        }

        SettlePush(call, lease, code, frame.Width, frame.Height);
    }

    private void SettlePush(CoreCall call, CallMediaLease lease, CallMediaCode code, int width, int height)
    {
        switch (code)
        {
            case CallMediaCode.Ok:
                Interlocked.Increment(ref framesSent);
                break;
            case CallMediaCode.Skipped:
                break;
            case CallMediaCode.Retired:
            case CallMediaCode.UnknownLease:
                DropCoreSender(call, lease);
                break;
            default:
                throw new InvalidOperationException($"the call's sender refused a {width}x{height} frame: {code}");
        }
    }

    // Let the sender lease go (only `expected`, when given: a newer lease stays).
    private static void DropCoreSender(CoreCall call, CallMediaLease? expected)
    {
        CallMediaLease? dropped;
        lock (call.SenderSync)
        {
            if (expected is not null && !ReferenceEquals(call.Sender, expected))
            {
                return;
            }

            dropped = call.Sender;
            call.Sender = null;
        }

        dropped?.Dispose();
    }

    // ---- drawing -----------------------------------------------------------------------------------

    private Tuple<int, int, float, float> CurrentPanelSizing()
    {
        (int width, int height, float matrixX, float matrixY) = ResolveRemoteSwapChainSizing();
        return Tuple.Create(width, height, matrixX, matrixY);
    }

    // The presenter thread: the only caller of the receiver lease. A receiver the core let go (a new
    // decoder, one given up as hung) answers Retired, and the next tick takes a lease on the new one.
    private void RunCoreCallPresenter(CoreCall call, long generation)
    {
        CancellationToken token = call.Stop.Token;
        CallMediaLease? lease = null;
        bool attached = false;
        bool gpu = true;
        Tuple<int, int, float, float>? appliedSizing = null;
        long nextSizeReadMs = 0;
        byte[] bgra = [];
        try
        {
            using VideoPresentClock clock = new(token);
            while (NextPresenterTick(call, generation, clock))
            {
                if (lease is not null && !lease.IsCurrent)
                {
                    ReleasePresenterLease(call, generation, ref lease, attached);
                    attached = false;
                }

                if (lease is null)
                {
                    lease = rustBridge.AcquireCallMediaReceiverLease();
                    if (lease is null)
                    {
                        continue;
                    }
                }

                if (gpu && !attached)
                {
                    appliedSizing = call.PanelSizing;
                    attached = TryAttachCoreRenderer(lease, appliedSizing, token, out bool unavailable);
                    if (unavailable)
                    {
                        // The rest of the call draws through the software path, as the old path did.
                        gpu = false;
                        _ = RunOnUiAsync(() => ResetRemoteGpuRenderer());
                    }
                    else if (!attached)
                    {
                        continue;
                    }
                }

                CallMediaCode code;
                bool presented;
                if (attached)
                {
                    Tuple<int, int, float, float>? sizing = call.PanelSizing;
                    if (sizing is not null && !Equals(sizing, appliedSizing))
                    {
                        lease.ResizeAttachedVideo(sizing.Item1, sizing.Item2);
                        lease.SetVideoMatrix(sizing.Item3, sizing.Item4);
                        appliedSizing = sizing;
                    }

                    code = lease.RenderAttachedVideo(out presented);
                }
                else
                {
                    code = DrainCoreCallFrame(lease, ref bgra, out presented);
                }

                switch (code)
                {
                    case CallMediaCode.Ok:
                    case CallMediaCode.Skipped:
                        break;
                    case CallMediaCode.Retired:
                    case CallMediaCode.UnknownLease:
                        ReleasePresenterLease(call, generation, ref lease, attached);
                        attached = false;
                        continue;
                    case CallMediaCode.SwapChainLost:
                        // The decoder moved to a new device: a new swapchain on it, bound again.
                        Interlocked.Increment(ref swapChainRebinds);
                        attached = false;
                        continue;
                    default:
                        Interlocked.Increment(ref renderStalls);
                        continue;
                }

                if (presented)
                {
                    NoteRemoteFramePresented();
                }
                else if (!RemoteVideoIsMoving(call))
                {
                    // A voice call: look for a first picture, not for the next frame of one.
                    token.WaitHandle.WaitOne(NoRemoteVideoPauseMs);
                }

                long now = Environment.TickCount64;
                if (now >= nextSizeReadMs)
                {
                    call.PresentedSize = lease.PresentedSize is { } size ? Tuple.Create(size.Width, size.Height) : null;
                    nextSizeReadMs = now + CoreCallPresentedSizeReadMs;
                }
            }
        }
        catch (Exception ex)
        {
            RecordError($"call presenter stopped: {FormatExceptionForDiagnostics(ex)}");
        }
        finally
        {
            ReleasePresenterLease(call, generation, ref lease, attached);
        }
    }

    // False: the call stops, or another presenter took over while this one was stuck.
    private static bool NextPresenterTick(CoreCall call, long generation, VideoPresentClock clock)
    {
        if (Interlocked.Read(ref call.PresenterGeneration) != generation)
        {
            return false;
        }

        Interlocked.Exchange(ref call.PresenterBusySinceMs, 0);
        bool tick = clock.WaitForNextTick();
        if (tick)
        {
            Interlocked.Exchange(ref call.PresenterBusySinceMs, Environment.TickCount64);
        }

        return tick;
    }

    private const int NoRemoteVideoPauseMs = 50;
    private const int RemoteVideoStillMs = 2_000;

    private bool RemoteVideoIsMoving(CoreCall call)
        => call.Snapshot is { RemoteVideoPresent: true } ||
           Environment.TickCount64 - Interlocked.Read(ref lastRemoteFrameRenderedAtMs) < RemoteVideoStillMs;

    private void NoteRemoteFramePresented()
    {
        Interlocked.Increment(ref framesRendered);
        long presentedAtMs = Environment.TickCount64;
        long previousMs = Interlocked.Exchange(ref lastRemoteFrameRenderedAtMs, presentedAtMs);
        if (previousMs > 0)
        {
            RaiseMaxTo(ref renderGapMaxMs, presentedAtMs - previousMs);
        }
    }

    // Presenter thread. A swapchain on the receiver's device, bound to the panel on the UI thread.
    // `unavailable`: this machine cannot draw this way (the software path takes over for the call).
    private bool TryAttachCoreRenderer(
        CallMediaLease lease, Tuple<int, int, float, float>? sizing, CancellationToken token, out bool unavailable)
    {
        unavailable = false;
        (int width, int height, float matrixX, float matrixY) = sizing is null
            ? (1280, 720, 1f, 1f)
            : (sizing.Item1, sizing.Item2, sizing.Item3, sizing.Item4);
        CallMediaCode code = lease.AttachVideoRenderer(width, height, out IntPtr swapChain);
        if (code is CallMediaCode.Retired or CallMediaCode.UnknownLease)
        {
            return false;
        }

        if (code != CallMediaCode.Ok || swapChain == IntPtr.Zero)
        {
            RecordError($"GPU renderer attach failed: {code}");
            unavailable = true;
            return false;
        }

        lease.SetVideoMatrix(matrixX, matrixY);
        bool bound = false;
        // The UI thread binds the swapchain and drops our reference (SetSwapChain took its own). If
        // the dispatcher is gone the window is closing and the reference goes with the process.
        Task bind = RunOnUiAsync(() =>
        {
            try
            {
                ISwapChainPanelNative panelNative =
                    remoteSwapChainPanelNative ??= remoteVideoSwapChainPanel.As<ISwapChainPanelNative>();
                int hr = panelNative.SetSwapChain(swapChain);
                if (hr < 0)
                {
                    Marshal.ThrowExceptionForHR(hr);
                }

                WireRemoteGpuPanelHandlersOnce();
                remoteVideoSwapChainPanel.Visibility = Visibility.Visible;
                remoteVideoImage.Visibility = Visibility.Collapsed;
                bound = true;
            }
            finally
            {
                Marshal.Release(swapChain);
            }
        });
        try
        {
            bind.Wait(token);
        }
        catch (OperationCanceledException)
        {
            return false;
        }
        catch (AggregateException ex)
        {
            RecordError($"GPU renderer bind failed: {FormatExceptionForDiagnostics(ex.InnerException ?? ex)}");
        }

        if (!bound)
        {
            lease.DetachVideoRenderer();
            unavailable = true;
        }

        return bound;
    }

    // The next decoded frame into `buffer`, grown to fit. Anything but Ok: no frame.
    private static CallMediaCode DrainInto(
        CallMediaLease lease, ref byte[] buffer, out int length, out int width, out int height)
    {
        CallMediaCode code = lease.DrainBgra(buffer, out length, out width, out height, out _, out _);
        if (code == CallMediaCode.BufferTooSmall)
        {
            buffer = new byte[length];
            code = lease.DrainBgra(buffer, out length, out width, out height, out _, out _);
        }

        return code == CallMediaCode.BufferTooSmall || (code == CallMediaCode.Ok && length == 0)
            ? CallMediaCode.Skipped
            : code;
    }

    // Presenter thread, the software path: the next decoded frame as BGRA, drawn by the UI thread.
    private CallMediaCode DrainCoreCallFrame(CallMediaLease lease, ref byte[] buffer, out bool presented)
    {
        presented = false;
        CallMediaCode code = DrainInto(lease, ref buffer, out int length, out int width, out int height);
        if (code != CallMediaCode.Ok)
        {
            return code;
        }

        // From the pool: a fresh array of this size for every frame keeps the garbage collector running.
        byte[] frame = FrameBuffers.Pool.Rent(length);
        Buffer.BlockCopy(buffer, 0, frame, 0, length);
        Interlocked.Increment(ref framesReceived);
        // The software queue counts the frame as rendered once the UI thread has blitted it.
        QueueRemoteRenderFrame(new BgraFrame(width, height, frame, length));
        return CallMediaCode.Ok;
    }

    private void ReleasePresenterLease(CoreCall call, long generation, ref CallMediaLease? lease, bool attached)
    {
        if (lease is null)
        {
            return;
        }

        if (attached)
        {
            lease.DetachVideoRenderer();
            if (Interlocked.Read(ref call.PresenterGeneration) == generation)
            {
                _ = RunOnUiAsync(() => ResetRemoteGpuRenderer());
            }
        }

        lease.Dispose();
        lease = null;
    }
}
