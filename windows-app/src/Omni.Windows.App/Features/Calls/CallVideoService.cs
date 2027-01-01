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

internal sealed partial class CallVideoService : IAsyncDisposable
{
    // Self-view preview cadence. Was 250 ms (4 fps), then 100 ms (10 fps) — still visibly choppy
    // because each preview frame was a FULL capture-resolution (720p) NV12->BGRA convert + 720p
    // WriteableBitmap blit on the UI thread, ~11x more pixels than the tiny PiP needs (task #86).
    // Now that the preview is downscaled to PiP size before convert+blit (see LocalPreviewFrame.
    // ToBgraFrame / Nv12ToPreviewBgra), each frame is cheap, so we run at the capture cadence
    // (~30 fps) for a smooth self-view at a fraction of the old 10 fps cost.
    private const int LocalPreviewFrameIntervalMs = 33;
    // Longest side (px) the self-view is downscaled to before color-convert + UI blit. The PiP is
    // ~190 px on screen; 384 keeps it crisp at up to ~2x DPI while cutting ~720p work ~11x.
    private const int LocalPreviewMaxDimension = 384;
    // Same bound for the camera format probe, for the same reason: it guards against a camera
    // swapped between calls, which two minutes covers.
    private const int CaptureProbeFreshnessMs = 120_000;
    private const int DiagnosticsPublishIntervalMs = 500;
    private static readonly TimeSpan CameraStartSoftDiagnosticDelay = TimeSpan.FromSeconds(5);
    private static readonly TimeSpan CameraStartTimeout = TimeSpan.FromSeconds(30);

    [ComImport]
    [Guid("5B0D3235-4DBA-4D44-865E-8F1D0E4FD04D")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private unsafe interface IMemoryBufferByteAccess
    {
        void GetBuffer(out byte* buffer, out uint capacity);
    }

    private readonly RustBridge rustBridge;
    private readonly DispatcherQueue dispatcherQueue;
    private readonly Image localPreviewImage;
    // Any thread. Minimised or in the tray, nothing drawn in the window is seen.
    private readonly Func<bool> windowInSight;
    private readonly Image remoteVideoImage;
    // #5 increment 3b (2026-06-05): GPU video path. The native D3D11 renderer presents decoded
    // frames into this panel's composition swapchain (no BGRA across FFI, no UI-thread blit).
    // remoteVideoImage stays the software fallback sink (shown when the GPU path is unavailable).
    private readonly SwapChainPanel remoteVideoSwapChainPanel;
    private readonly TextBlock diagnosticsTextBlock;
    private readonly object lifecycleSync = new();
    private readonly object remoteRenderSync = new();
    private readonly object localPreviewSync = new();
    private readonly SemaphoreSlim captureProbeSync = new(1, 1);

    private CancellationTokenSource? captureCancellation;
    // Awaited at a stop, so none draws or pushes into a call that is gone
    // (docs/decisions/csharp-call-task-lifecycle.md).
    private Task? activeFrameProcessingTask;
    private Task? localPreviewLoopTask;
    private Task? remoteRenderLoopTask;
    private MediaCapture? mediaCapture;
    private MediaFrameReader? frameReader;

    private WriteableBitmap? localPreviewBitmap;
    private WriteableBitmap? remoteVideoBitmap;
    private string? activeDialogKey;
    private string nativeObjectsAtCallStart = "null";
    private bool localCameraActive;
    // What the person asked for; what the call does is the snapshot's (IsLocalAudioMuted).
    private volatile bool localAudioMuted;
    // Audio-first call model: a call starts audio-only; the local camera is an explicit
    // opt-in toggled at runtime (StartLocalCameraAsync). Default false = no webcam on start.
    private bool localCameraRequested;
    // The core's count of call datagrams dropped as not opening or replayed, when this call's media
    // started: Diagnostics → Media shows the growth over the call, not the process's history.
    private ulong mediaUnopenedAtCallStart;
    // Screen share (Zoom/Telemost "share screen"): when requested, the video track carries the
    // captured screen INSTEAD of the camera (source swap). The native video sender already exists
    // for audio+video; StartScreenCapture just feeds it screen frames (ScreenShareCaptureSource)
    // in place of the webcam. `screenShareCameraWasRequested` remembers the pre-share camera state so
    // stopping the share returns to it. See docs/decisions/screen-share.md.
    private bool localScreenShareRequested;
    private bool screenShareCameraWasRequested;
    private global::Windows.Graphics.Capture.GraphicsCaptureItem? screenShareItem;
    /// The size the running (or the last) share goes in.
    private CallVideoResolutionOption? screenShareResolution;
    /// The size last PICKED for a share — from the screen button's menu, or asked for when the share
    /// started. Kept after the share stops, so the next share starts at it when its source has it.
    /// An automatic size is never stored here (see CallVideoPreferences.ScreenShareStartResolution).
    private CallVideoResolutionOption? pickedScreenShareResolution;

    /// The size the running (or the last) share goes in, for the menu's mark.
    internal CallVideoResolutionOption? ScreenShareResolution => screenShareResolution;
    // The running screen-share source: the real capture, or the synthetic pattern (test channel).
    private IDisposable? screenShareSource;
    // `pattern.on`: share the synthetic pattern instead of a captured screen (SyntheticPatternSource).
    private bool syntheticPatternRequested;
    private bool syntheticPatternBars;
    // Per-window camera override chosen in Settings (a MediaFrameSourceGroup.Id); null = system default.
    private volatile string? preferredCameraId;
    // Task #87: per-window encode/decode device choice from Settings (a CallVideoDeviceSelection key:
    // "auto" / "software" / a GPU description). Resolved against the live capability probe into a
    // concrete vendor id + software flag when each native session is created.
    private volatile string encodeDevicePreferenceKey = CallVideoDeviceSelection.AutoKey;
    private volatile string decodeDevicePreferenceKey = CallVideoDeviceSelection.AutoKey;
    private ISwapChainPanelNative? remoteSwapChainPanelNative;
    private bool gpuPanelHandlersWired;
    private long nextLocalPreviewAtMs;
    private int captureFrameInFlight;
    private int localPreviewLoopScheduled;
    private int remoteRenderLoopScheduled;
    private long framesSent;
    private long framesReceived;
    private long framesRendered;
    private long renderStalls;
    // The longest wait between two presented frames since the last trace line: an average rate hides it.
    private long renderGapMaxMs;
    // Swapchains made again after the receiver's D3D11 device was lost (RequestRemoteSwapChainRebind).
    private long swapChainRebinds;
    private long captureFramesArrived;
    private long captureFramesSkippedBusy;
    /// The longest a captured frame took from arrival to the sender (copy + push), since the call
    /// started: while one is processed the camera's next frames are skipped (`captureFramesSkippedBusy`).
    private long captureProcessingMaxMs;
    private int diagnosticsRefreshRequested;
    private long lastRemoteFrameRenderedAtMs;
    private long captureStartAttemptId;
    private string captureDiagnostics = "none";
    private string captureProbeDiagnostics = "camera_probe=not_run";
    private string lastError = string.Empty;
    private int targetCaptureWidth = CallVideoPreferences.DefaultPreferredCaptureWidth;
    private int targetCaptureHeight = CallVideoPreferences.DefaultPreferredCaptureHeight;
    private int targetFps = CallVideoPreferences.DefaultTargetFps;
    private int activeCaptureProfileFps;
    private string selectedCapturePixelFormat = CallVideoPreferences.CapturePixelFormatNv12;
    private CallVideoCaptureProbeResult? captureProbeResult;
    // When captureProbeResult was produced, and whether a ring-time warm-up is already running.
    // Both exist so the camera format probe stops landing on the answer path — see
    // WarmCaptureProbe.
    private long captureProbeCompletedAtMs;
    private int captureProbeWarmupRunning;
    private LocalPreviewFrame? pendingLocalPreviewFrame;
    private BgraFrame? pendingRemoteRenderFrame;
    private CallVideoCodecPreference codecPreference = CallVideoCodecPreference.Auto;
    // Разрешение, которое выбрал отправитель. Не Auto: авторазрешение снято 2026-08-17,
    // и значение здесь меняется только по явному выбору из меню камеры/экрана.
    private CallVideoResolutionOption selectedResolution = CallVideoResolutionOption.Even(
        CallVideoPreferences.DefaultPreferredCaptureWidth,
        CallVideoPreferences.DefaultPreferredCaptureHeight);
    // Пока false, разрешение следует за возможностями источника (AdoptProbeDefaultResolutionUnsafe).
    // Явный выбор из меню камеры/экрана его фиксирует, и подстройка больше не вмешивается.
    private bool resolutionChosenExplicitly;
    private CallVideoFrameRatePreference frameRatePreference = CallVideoFrameRatePreference.Fps30;
    private CallVideoBitratePreference bitratePreference = CallVideoBitratePreference.Auto;

    public CallVideoService(
        RustBridge rustBridge,
        DispatcherQueue dispatcherQueue,
        Image localPreviewImage,
        Image remoteVideoImage,
        SwapChainPanel remoteVideoSwapChainPanel,
        TextBlock diagnosticsTextBlock,
        Func<bool> windowInSight)
    {
        this.windowInSight = windowInSight;
        this.rustBridge = rustBridge;
        this.dispatcherQueue = dispatcherQueue;
        this.localPreviewImage = localPreviewImage;
        this.remoteVideoImage = remoteVideoImage;
        this.remoteVideoSwapChainPanel = remoteVideoSwapChainPanel;
        this.diagnosticsTextBlock = diagnosticsTextBlock;
        // The first call must not pay for the hardware proof either (own thread, off startup's way).
        NativeWebRtcMediaProbe.RefreshInBackground();
    }

    internal event EventHandler? StateChanged;

    /// <summary>
    /// Is the CAMERA the live local video source? Screen share also runs a local video source
    /// (it swaps the camera out), and `localCameraActive` is set for both — so the camera
    /// button used to light up and offer "Выключить камеру" the moment a share started, with
    /// the camera off. Reported live 2026-08-11.
    /// </summary>
    internal bool IsLocalCameraActive =>
        coreCall?.Snapshot is { LocalVideoActive: true, ScreenShareRequested: false };

    /// True while we are broadcasting our screen on the video track (instead of the camera).
    // In a 1:1 call both must hold: the core drops a share that cannot run, and the owner's "stop"
    /// is true here at once, before the core has answered.
    internal bool IsScreenSharing => localScreenShareRequested &&
        (coreCall is not { } call || call.Snapshot is { ScreenShareRequested: true });

    // The monitor being shared, when the share is a whole monitor (not a window, not the synthetic
    // pattern): the only thing remote screen control may drive. See ScreenControlInjector.
    private volatile SharedMonitor? sharedMonitor;

    internal SharedMonitor? SharedMonitor => IsScreenSharing ? sharedMonitor : null;

    // While the peer controls the shared monitor, the cursor goes apart from the picture
    // (docs/decisions/remote-cursor.md): set by the shell, applied to the monitor capture now and to
    // any that starts later in the share.
    private (Action<MonitorCaptureSource.CursorShape> Shape, Action<int, int, bool> Position)? cursorApart;

    /// <summary>
    /// Take the cursor out of the shared monitor's picture and hand it to these callbacks (capture
    /// thread), or with nulls draw it in again. True when a monitor capture of the engine runs now: a
    /// window share or a monitor on WGC keeps the cursor in the picture.
    /// </summary>
    internal bool SetCursorApart(Action<MonitorCaptureSource.CursorShape>? shape, Action<int, int, bool>? position)
    {
        MonitorCaptureSource? monitor;
        lock (lifecycleSync)
        {
            cursorApart = shape is not null && position is not null ? (shape, position) : null;
            monitor = screenShareSource as MonitorCaptureSource;
        }

        // Outside the lock: the engine waits for a running cursor callback before it returns.
        monitor?.SetCursorSink(shape, position);
        return monitor is not null;
    }

    /// Whether screen capture is available on this machine (Windows.Graphics.Capture support).
    internal static bool IsScreenShareSupported => ScreenShareCaptureSource.IsSupported;

    /// The dialog whose media session is live, or null. Lets the shell notice that the
    /// call behind a running media session is over and tear it down.
    internal string? ActiveDialogKey => activeDialogKey;

    // A group call's media is running. Its lifetime belongs to the group conversation (join/leave),
    // not to the 1:1 call state — the 1:1 paths must leave it alone.
    internal bool IsGroupMediaActive => coreCall is { IsGroup: true };

    /// What the call sends and plays. Set before StartAsync; a remote-control session
    /// (docs/decisions/remote-access-for-contacts.md) never opens a microphone: the controlled computer
    /// sends what it plays, the controlling side plays it.
    internal string Sound { get; set; } = VoiceSound;

    internal const string VoiceSound = "voice";
    internal const string SendsComputerSound = "computer_out";
    internal const string PlaysComputerSound = "computer_in";

    /// How loud the other computer's sound is played, 0 to 1. The voices of a call are not touched.
    internal double PlaybackVolume { get; private set; } = 1;

    internal void SetPlaybackVolume(double volume)
    {
        PlaybackVolume = Math.Clamp(volume, 0, 1);
        if (coreCall is { IsGroup: false } call && Sound == PlaysComputerSound)
        {
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetPlaybackVolume(PlaybackVolume));
        }
    }

    /// Our screen shares go with what the computer plays; remembered by the window.
    internal bool ShareSoundWanted { get; private set; } = true;

    /// How loud the others' screen shares are here, 0 to 1; remembered by the window.
    internal double ShareVolume { get; private set; } = 1;

    internal void SetShareSound(bool on)
    {
        ShareSoundWanted = on;
        if (coreCall is { } call)
        {
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetShareSound(on));
        }
    }

    internal void SetShareVolume(double volume)
    {
        ShareVolume = double.IsFinite(volume) ? Math.Clamp(volume, 0, 1) : 1;
        if (coreCall is { } call)
        {
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.SetShareVolume(ShareVolume));
        }
    }

    /// The sound of the call's screen shares, ours and the others'. A remote-control session has none
    /// of it: the computer's sound is the call's own there.
    internal ShareSoundView ReadShareSound()
    {
        RustBridge.CallMediaSnapshot? snapshot = coreCall?.Snapshot;
        bool shares = coreCall is { } call && (call.IsGroup || Sound == VoiceSound);
        return new ShareSoundView(
            Sharing: shares && IsScreenSharing,
            On: ShareSoundWanted,
            Unavailable: snapshot?.ShareSound == ShareSoundUnavailable,
            Arrives: shares && snapshot is { ShareSoundArrives: true },
            Volume: ShareVolume);
    }

    internal const string ShareSoundUnavailable = "unavailable";

    /// A remote-control session uses no camera on either side (the owner shares its screen, the
    /// controller only watches). The camera probe then is pure delay on the answer path — about a
    /// second, measured live 2026-10-06 — and lights the camera LED for nothing.
    internal bool CameraNotNeeded { get; set; }

    /// Local mic mute state (self). Toggling it gates the audio send loop.
    internal bool IsLocalAudioMuted => coreCall?.Snapshot?.Muted ?? localAudioMuted;

    /// The name of the running call's microphone when it hears nothing at all (the core's judgement: only
    /// digital zeros, a virtual device or a hardware mute switch); null otherwise and while we are muted.
    internal string? ReadSilentMicrophone()
    {
        return coreCall is { } call && call.Snapshot is { MicrophoneSilent: true, Muted: false }
            ? call.SilentMicrophoneName
            : null;
    }

    /// Off-thread and in order with the other commands; the task ends once the call's state shows it.
    internal Task SetLocalAudioMutedAsync(bool muted)
    {
        localAudioMuted = muted;
        return coreCall is { } call
            ? ReportAsync(RunCoreCallCommandAsync(call, RustBridge.CallMediaCommand.SetMuted(muted)), "set_muted")
            : Task.CompletedTask;
    }

    // Camera the local capture should prefer (Settings → "Камера", persisted per window).
    // StartCaptureAsync orders the matching MediaFrameSourceGroup first and falls back to any
    // other camera if it can't start, so a stale/unplugged id never blocks the call.
    internal string? PreferredCameraId
    {
        get => preferredCameraId;
        set => preferredCameraId = value;
    }

    // Microphone and speakers (Settings → «Звонки», persisted per window): IMMDevice ids from
    // NativeWebRtcMediaEngine.ListAudioDevices; null = Windows' default. Read when the capture /
    // playback is built, so a change applies to the next call. A gone device falls back to the
    // default natively, so a stale id never leaves a call silent.
    internal string? PreferredMicrophoneId { get; set; }

    internal string? PreferredSpeakerId { get; set; }

    // Task #87: Settings pushes the chosen encode/decode device keys here (CallVideoDeviceSelection
    // keys). Read on every session create; a change in a call goes through ApplyDevicePreferencesAsync.
    internal void SetDevicePreferences(string? encodeDeviceKey, string? decodeDeviceKey)
    {
        encodeDevicePreferenceKey = string.IsNullOrWhiteSpace(encodeDeviceKey)
            ? CallVideoDeviceSelection.AutoKey
            : encodeDeviceKey;
        decodeDevicePreferenceKey = string.IsNullOrWhiteSpace(decodeDeviceKey)
            ? CallVideoDeviceSelection.AutoKey
            : decodeDeviceKey;
    }

    /// <summary>
    /// A device picked in Settings during a call takes effect in that call: it used to wait for the
    /// next call or a renegotiation, and nothing said so. The encode card changes the passport (a
    /// card picked by name offers only its own codecs), so the passport goes out again and the
    /// sender is rebuilt on the new card; the decoder is dropped and rebuilt on the next packet.
    /// The picture skips for the length of a key frame, as with a codec change. True when a call
    /// was running and took the change.
    /// </summary>
    internal async Task<bool> ApplyDevicePreferencesAsync(string? encodeDeviceKey, string? decodeDeviceKey)
    {
        string previousEncode = encodeDevicePreferenceKey;
        string previousDecode = decodeDevicePreferenceKey;
        SetDevicePreferences(encodeDeviceKey, decodeDeviceKey);
        bool encodeChanged = !string.Equals(previousEncode, encodeDevicePreferenceKey, StringComparison.OrdinalIgnoreCase);
        bool decodeChanged = !string.Equals(previousDecode, decodeDevicePreferenceKey, StringComparison.OrdinalIgnoreCase);

        if (coreCall is { } call)
        {
            if (!encodeChanged && !decodeChanged)
            {
                return false;
            }

            await UpdateCoreCallPreferencesAsync(call);
            return true;
        }

        return false;
    }

    internal bool HasRemoteVideo => coreCall?.Snapshot is { RemoteVideoPresent: true };

    /// <summary>
    /// Does a 1:1 call's media run on this dialog? Groups: <see cref="IsGroupMediaActive"/>.
    /// </summary>
    internal bool IsActiveForDialog(string? dialogKey)
        => coreCall is { } call && string.Equals(call.DialogKey, dialogKey, StringComparison.Ordinal);

    internal bool IsPathDown => coreCall?.Snapshot is { PathDown: true };

    /// <summary>
    /// Whether this machine can be a video source right now: a live media session on
    /// this dialog AND a camera that can serve the chosen profile. The camera toggle is
    /// gated on this, so a machine with no camera shows a disabled button (with a reason)
    /// instead of one that throws when pressed.
    /// </summary>
    internal bool CanStartLocalCameraForDialog(string? dialogKey)
        => IsActiveForDialog(dialogKey) && LocalCameraIsUsable;

    /// <summary>Why the camera toggle is unavailable, or null when it is.</summary>
    internal string? LocalCameraUnavailableReason
    {
        get
        {
            CallVideoCaptureProbeResult? probe;
            lock (lifecycleSync)
            {
                probe = captureProbeResult;
            }

            if (probe is null)
            {
                return Loc.T("Камера ещё не опрошена.");
            }

            return probe.Formats.Count == 0
                ? Loc.F("Камера недоступна: {0}", probe.BuildShortDiagnostics())
                : null;
        }
    }

    private bool LocalCameraIsUsable
    {
        get
        {
            CallVideoCaptureProbeResult? probe;
            CallVideoResolutionOption quality;
            lock (lifecycleSync)
            {
                probe = captureProbeResult;
                quality = selectedResolution;
            }

            return probe is not null &&
                   CallVideoPreferences.CanCaptureVideo(quality, probe);
        }
    }

    /// <summary>
    /// A call starts audio-only and unmuted, always. Both flags say what the USER asked for in a
    /// call, and a call that has ended takes its answers with it.
    ///
    /// Neither was reset: a call where the camera was switched on left <c>localCameraRequested</c>
    /// true, so the NEXT call opened the webcam by itself the moment media came up — the user
    /// never asked, and the audio-first model says they must. Mute had the same shape (a call
    /// ended muted came back muted while the button showed "unmuted"); the group path had always
    /// reset it, the 1:1 path had not.
    /// </summary>
    private void ResetPerCallMediaIntent(bool startMuted = false)
    {
        // The one exception: a mic switched off while the call was still ringing (the core keeps it
        // in the call summary) — it opens muted, with no window in which audio already left.
        localAudioMuted = startMuted;
        lock (lifecycleSync)
        {
            localCameraRequested = false;
            localScreenShareRequested = false;
            syntheticPatternRequested = false;
            screenShareCameraWasRequested = false;
            screenShareItem = null;
        }
    }

    /// <summary>
    /// A call exists but nobody has answered it yet — do the expensive warm-ups NOW, while the
    /// user is listening to it ring, instead of after the answer where they are waiting to talk.
    ///
    /// Only the native hardware probe: it encodes and decodes synthetic frames on the GPU, opens
    /// no capture device and sends nothing, so running it before pickup costs the user nothing.
    /// The camera probe is warmed too. It opens each capture device in
    /// <c>MediaCaptureSharingMode.SharedReadOnly</c> and reads the format list WITHOUT ever
    /// starting a frame reader or a preview — nothing streams, so the capture indicator has
    /// nothing to light up for. It also already runs on every answered call; the only case this
    /// adds it to is a call nobody picks up. If that ever turns out to be visible to the user,
    /// this is the one line to drop. See docs/bugs/slow-media-start.md.
    /// </summary>
    internal void WarmMediaProbesForPendingCall(bool cameraNeeded)
    {
        // The native proof is refreshed at startup and after each call, never on the call path
        // (NativeWebRtcMediaProbe.RefreshInBackground). Only a process that never had one yet
        // gets its first here, so the ringing hides as much of it as it can.
        if (NativeWebRtcMediaProbe.ProbeAgeMs() < 0)
        {
            NativeWebRtcMediaProbe.RefreshInBackground();
        }

        if (cameraNeeded)
        {
            WarmCaptureProbe();
            NativeWebRtcMediaProbe.PrepareVideoEncode();
        }
    }

    /// <summary>
    /// Re-probe the capture devices in the background if the cached answer is stale. Same bargain
    /// as the native probe: the answer path wants a FRESH list (a camera swapped between calls
    /// must not leave us publishing a profile it cannot serve), but it does not want to pay for
    /// it with the user waiting to be heard.
    /// </summary>
    private void WarmCaptureProbe()
    {
        if (!InvalidateCaptureProbeIfStale())
        {
            return;
        }

        if (Interlocked.Exchange(ref captureProbeWarmupRunning, 1) == 1)
        {
            return;
        }

        _ = Task.Run(async () =>
        {
            try
            {
                await EnsureCaptureProbeAsync(CancellationToken.None);
            }
            catch
            {
                // Best effort: if the warm-up failed, the answer path probes for itself and
                // reports the failure there, where it can actually be shown to the user.
            }
            finally
            {
                Interlocked.Exchange(ref captureProbeWarmupRunning, 0);
            }
        });
    }

    /// <summary>
    /// Drop the cached capture probe if it is older than <see cref="CaptureProbeFreshnessMs"/>;
    /// returns whether a re-probe is now needed. Replaces an unconditional clear at every call
    /// start — that guaranteed the probe ran on the answer path every single time.
    /// </summary>
    private bool InvalidateCaptureProbeIfStale()
    {
        lock (lifecycleSync)
        {
            if (captureProbeResult is not null &&
                Environment.TickCount64 - captureProbeCompletedAtMs < CaptureProbeFreshnessMs)
            {
                return false;
            }

            captureProbeResult = null;
            return true;
        }
    }

    internal Task StartAsync(string dialogKey, bool startMuted = false)
        => StartCoreCallAsync(dialogKey, startMuted);

    internal async Task StopAsync(string origin = "service")
    {
        // A 1:1 start under way gives up, and this stop then takes down whatever it had brought up:
        // a hang-up in the middle of a start must not leave the microphone open.
        CancelCoreCallStart();
        await mediaLifecycleSync.WaitAsync();
        try
        {
            await StopMediaAsync(origin);
        }
        finally
        {
            mediaLifecycleSync.Release();
        }
    }

    // Under mediaLifecycleSync.
    private async Task StopMediaAsync(string origin)
    {
        if (coreCall is { } call)
        {
            await StopCoreCallAsync(call, origin);
        }
    }

    internal void TraceStopRequest(string origin, string stage)
    {
        if (Core.AppTrace.IsEnabled)
        {
            string session = CallEndDiagnostics.TraceSessionId(activeDialogKey ?? string.Empty);
            CallEndDiagnostics.WriteStop($"session={session} origin={origin}", stage);
        }
    }

    public async ValueTask DisposeAsync()
        => await StopAsync();

    /// <summary>
    /// Пока отправитель не выбрал разрешение сам, оно следует за КАМЕРОЙ, а не за константой.
    ///
    /// Иначе камера с максимумом 424x240 получала бы запрошенные по умолчанию 720p, не могла их
    /// отдать и публиковалась как decode-only — то есть кнопка камеры оказывалась выключена на
    /// ровном месте. Раньше от этого спасал режим Auto; Auto снят вместе с авторазрешением
    /// (2026-08-17), и подстройку под источник надо было унести сюда, а не потерять.
    /// </summary>
    private void AdoptProbeDefaultResolutionUnsafe(CallVideoCaptureProbeResult probe)
    {
        if (resolutionChosenExplicitly || probe.Formats.Count == 0)
        {
            return;
        }

        int maxWidth = 0;
        int maxHeight = 0;
        foreach (CallVideoCaptureFormat format in probe.Formats)
        {
            if ((long)format.Width * format.Height <= (long)maxWidth * maxHeight)
            {
                continue;
            }

            maxWidth = (int)format.Width;
            maxHeight = (int)format.Height;
        }

        selectedResolution = CallVideoPreferences.DefaultResolution(
            CallVideoPreferences.BuildResolutionOptions(maxWidth, maxHeight));
    }

    /// <summary>
    /// Что отправитель может выбрать для КАМЕРЫ на этой машине. Максимум берётся из пробы
    /// захвата — то есть из того, что камера реально умеет, а не из наших представлений о ней.
    /// Пустой список означает «камеры нет»: кнопка и так недоступна, меню показывать нечего.
    /// </summary>
    internal async Task<IReadOnlyList<CallVideoResolutionOption>> GetCameraResolutionOptionsAsync(
        CancellationToken token = default)
    {
        CallVideoCaptureProbeResult probe = await EnsureCaptureProbeAsync(token);
        if (probe.Formats.Count == 0)
        {
            return [];
        }

        int maxWidth = 0;
        int maxHeight = 0;
        foreach (CallVideoCaptureFormat format in probe.Formats)
        {
            // Сравниваем по площади: у камеры бывают профили и 1280x720, и 1600x1200, и «шире»
            // не значит «больше пикселей».
            if ((long)format.Width * format.Height <= (long)maxWidth * maxHeight)
            {
                continue;
            }

            maxWidth = (int)format.Width;
            maxHeight = (int)format.Height;
        }

        return CallVideoPreferences.BuildResolutionOptions(maxWidth, maxHeight);
    }

    internal CallVideoBitratePreference BitratePreference
    {
        get
        {
            lock (lifecycleSync)
            {
                return bitratePreference;
            }
        }
    }

    /// <summary>
    /// Settings → Calls → «Трафик видео». Goes out in our passport, so a running call is renegotiated
    /// and both directions take the new ceiling — the peer's sender too.
    /// </summary>
    internal async Task ApplyBitratePreferenceAsync(CallVideoBitratePreference next)
    {
        lock (lifecycleSync)
        {
            if (bitratePreference == next)
            {
                return;
            }

            bitratePreference = next;
        }

        await ApplyChangedPreferencesAsync();
    }

    private Task ApplyChangedPreferencesAsync()
        => coreCall is { } call
            ? UpdateCoreCallPreferencesAsync(call)
            : Task.CompletedTask;

    internal CallVideoPreferenceSnapshot GetPreferences()
    {
        lock (lifecycleSync)
        {
            return new CallVideoPreferenceSnapshot(codecPreference, selectedResolution, frameRatePreference);
        }
    }

    /// What Settings kept from before, put in place as the app starts: there is no call to renegotiate and
    /// no camera to ask yet.
    internal void AdoptStoredPreferences(CallVideoCodecPreference codec, CallVideoFrameRatePreference frameRate)
    {
        lock (lifecycleSync)
        {
            codecPreference = codec;
            frameRatePreference = frameRate;
        }
    }

    internal async Task ApplyPreferencesAsync(
        CallVideoCodecPreference nextCodecPreference,
        CallVideoResolutionOption nextResolution,
        CallVideoFrameRatePreference nextFrameRatePreference)
    {
        CallVideoCaptureProbeResult captureProbe = await EnsureCaptureProbeAsync(CancellationToken.None);
        // Reject a profile this camera cannot serve, HERE, where the user picked it and
        // can see the message. Building the capabilities no longer throws for it (that
        // used to take the whole call's audio down as a side effect), so the check has
        // to be explicit — otherwise picking 1080p on a 720p webcam would silently
        // degrade the call to audio with no explanation.
        // With no camera at all there is nothing to reject — the user is choosing a
        // preference for a camera they may plug in later, not asking this call for video.
        if (captureProbe.Formats.Count > 0 &&
            !CallVideoPreferences.CanCaptureVideo(nextResolution, captureProbe))
        {
            throw new InvalidOperationException(
                Loc.F("Камера не поддерживает выбранный профиль: {0}; {1}", CallVideoPreferences.FormatPreferences(new CallVideoPreferenceSnapshot(nextCodecPreference, nextResolution, nextFrameRatePreference)), captureProbe.BuildShortDiagnostics()));
        }

        lock (lifecycleSync)
        {
            if (codecPreference == nextCodecPreference &&
                selectedResolution == nextResolution &&
                frameRatePreference == nextFrameRatePreference)
            {
                return;
            }

            codecPreference = nextCodecPreference;
            selectedResolution = nextResolution;
            resolutionChosenExplicitly = true;
            frameRatePreference = nextFrameRatePreference;
        }

        await ApplyChangedPreferencesAsync();
    }

    private async Task<CallVideoCaptureProbeResult> EnsureCaptureProbeAsync(CancellationToken token)
    {
        CallVideoCaptureProbeResult? cached;
        lock (lifecycleSync)
        {
            cached = captureProbeResult;
        }

        if (cached is not null)
        {
            return cached;
        }

        await captureProbeSync.WaitAsync(token);
        try
        {
            lock (lifecycleSync)
            {
                cached = captureProbeResult;
            }

            if (cached is not null)
            {
                return cached;
            }

            long probeStartedAtMs = Environment.TickCount64;
            CallVideoCaptureProbeResult probed = await CallVideoCaptureProbe.ProbeAsync(token);
            Core.AppTrace.Write(
                "media/start-stage",
                $"capture_probe={Environment.TickCount64 - probeStartedAtMs}ms formats={probed.Formats.Count}");
            lock (lifecycleSync)
            {
                captureProbeResult = probed;
                captureProbeCompletedAtMs = Environment.TickCount64;
                captureProbeDiagnostics = probed.BuildShortDiagnostics();
                AdoptProbeDefaultResolutionUnsafe(probed);
            }

            PublishDiagnostics(force: true);
            return probed;
        }
        finally
        {
            captureProbeSync.Release();
        }
    }

    /// From a battery right now (the passport's power line: it makes software decoding expensive).
    private static bool IsOnBattery()
    {
        try
        {
            return global::Windows.System.Power.PowerManager.BatteryStatus != global::Windows.System.Power.BatteryStatus.NotPresent &&
                   global::Windows.System.Power.PowerManager.PowerSupplyStatus == global::Windows.System.Power.PowerSupplyStatus.NotPresent;
        }
        catch (Exception)
        {
            // No power information (a VM, a policy): count it as mains, the neutral default.
            return false;
        }
    }

    // Opt-in camera control during an active call. StartLocalCameraAsync flips
    // localCameraRequested and restarts the local sender so the webcam opens (and the
    // negotiated video sender starts pushing frames); StopLocalCameraAsync turns it back
    // off → audio-only. Safe to call when no call is active (no-op).
    internal Task StartLocalCameraAsync() => SetLocalCameraRequestedAsync(true);

    internal Task StopLocalCameraAsync() => SetLocalCameraRequestedAsync(false);

    private async Task SetLocalCameraRequestedAsync(bool requested)
    {
        // Turning the camera on while screen-sharing implicitly stops the share (one video source).
        if (requested && localScreenShareRequested)
        {
            localScreenShareRequested = false;
            syntheticPatternRequested = false;
            screenShareItem = null;
        }

        localCameraRequested = requested;
        if (coreCall is { } call)
        {
            if (!requested && localScreenShareRequested)
            {
                return; // the share goes on; the camera is not running
            }

            await ChangeCoreCallVideoAsync(call, requested
                ? RustBridge.CallMediaCommand.WantCamera()
                : RustBridge.CallMediaCommand.WantNoVideo());
            return;
        }
    }

    // Screen share control (Zoom/Telemost "share screen"). StartScreenShareAsync swaps the video
    // source from the camera to the picked screen/window: it remembers the current camera state,
    // drops the camera, and restarts the local sender so it pushes screen frames instead of webcam
    // frames. StopScreenShareAsync restores the pre-share camera state. Safe when no call is active.
    internal async Task StartScreenShareAsync(
        global::Windows.Graphics.Capture.GraphicsCaptureItem item,
        CallVideoResolutionOption? resolution = null)
    {
        ArgumentNullException.ThrowIfNull(item);
        // The screen's own size, not the camera's: it goes into the passport while the share runs.
        // Unpicked — the size last picked for a share if the new source has it, otherwise the
        // source's own size, up to 1440p. There is no question before the share starts (owner's
        // decision 2026-11-30): it is changed while sharing, from the screen button's menu.
        IReadOnlyList<CallVideoResolutionOption> options =
            CallVideoPreferences.BuildResolutionOptions(item.Size.Width, item.Size.Height);
        if (resolution is { } asked)
        {
            pickedScreenShareResolution = asked;
        }

        screenShareResolution = CallVideoPreferences.ScreenShareStartResolution(
            options,
            resolution,
            pickedScreenShareResolution);
        // Remember the camera state only when transitioning from not-sharing, so a re-pick mid-share
        // doesn't clobber it with "camera off".
        if (!localScreenShareRequested)
        {
            screenShareCameraWasRequested = localCameraRequested;
        }

        screenShareItem = item;
        sharedMonitor = ScreenShareCaptureSource.FindMonitorOf(item);
        localScreenShareRequested = true;
        syntheticPatternRequested = false;
        localCameraRequested = false; // screen replaces the camera as the video source
        if (coreCall is { } call)
        {
            await ChangeCoreCallVideoAsync(call, RustBridge.CallMediaCommand.WantScreen(
                new RustBridge.CallMediaSize((uint)item.Size.Width, (uint)item.Size.Height),
                screenShareResolution is { } size ? new RustBridge.CallMediaSize((uint)size.Width, (uint)size.Height) : null));
            return;
        }
    }

    /// Sizes the running share can be sent at: up to the shared monitor's or window's own size.
    /// Empty when no real source is shared (no share, or the test pattern).
    internal IReadOnlyList<CallVideoResolutionOption> ScreenShareResolutionOptions =>
        localScreenShareRequested && screenShareItem is { } item
            ? CallVideoPreferences.BuildResolutionOptions(item.Size.Width, item.Size.Height)
            : Array.Empty<CallVideoResolutionOption>();

    /// Change the size of the running share without picking the source again.
    internal async Task SetScreenShareResolutionAsync(CallVideoResolutionOption resolution)
    {
        if (!localScreenShareRequested || screenShareItem is null)
        {
            return;
        }

        // A pick is remembered even when it is the size already running: an automatic size picked
        // explicitly becomes a preference for the next share.
        pickedScreenShareResolution = resolution;
        if (screenShareResolution == resolution)
        {
            return;
        }

        screenShareResolution = resolution;
        if (coreCall is { } call)
        {
            await ChangeCoreCallVideoAsync(call, RustBridge.CallMediaCommand.SetScreenShareResolution(
                (uint)resolution.Width, (uint)resolution.Height));
            return;
        }
    }

    /// <summary>
    /// Share the synthetic pattern (see <see cref="SyntheticPatternSource"/>) as if it were a screen:
    /// same flags, same frame path, no display needed. Test channel only (`pattern.on`).
    /// </summary>
    internal async Task StartSyntheticPatternShareAsync(bool bars)
    {
        if (!localScreenShareRequested)
        {
            screenShareCameraWasRequested = localCameraRequested;
        }

        screenShareItem = null;
        sharedMonitor = null;
        screenShareResolution = CallVideoResolutionOption.Even(SyntheticPatternSource.Width, SyntheticPatternSource.Height);
        syntheticPatternRequested = true;
        syntheticPatternBars = bars;
        localScreenShareRequested = true;
        localCameraRequested = false;
        if (coreCall is { } call)
        {
            await ChangeCoreCallVideoAsync(call, RustBridge.CallMediaCommand.WantScreen(
                new RustBridge.CallMediaSize(SyntheticPatternSource.Width, SyntheticPatternSource.Height)));
            return;
        }
    }

    // Owner session ended on the UI thread. Release Windows capture immediately,
    // even if media never reached "active" or network teardown is still pending.
    internal void EndOwnerCapture()
    {
        IDisposable? source;
        lock (lifecycleSync)
        {
            localScreenShareRequested = false;
            screenShareItem = null;
            sharedMonitor = null;
            source = screenShareSource;
            screenShareSource = null;
        }
        source?.Dispose();
        if (coreCall is { } call)
        {
            QueueCoreCallCommand(call, RustBridge.CallMediaCommand.StopScreenShare());
        }
    }

    internal async Task StopScreenShareAsync()
    {
        if (!localScreenShareRequested)
        {
            return;
        }

        localScreenShareRequested = false;
        syntheticPatternRequested = false;
        screenShareItem = null;
        sharedMonitor = null;
        localCameraRequested = screenShareCameraWasRequested; // return to the pre-share camera state
        if (coreCall is { } call)
        {
            await ChangeCoreCallVideoAsync(call, RustBridge.CallMediaCommand.StopScreenShare());
            return;
        }
    }

    // Start feeding the (already-created) native video sender frames from the picked screen/window.
    // Called from the sender-start path in place of the camera reader when a share is requested.
    // Runs synchronously to first-frame setup; frames then arrive on the capture source's own thread.
    private void StartScreenCapture(string dialogKey)
    {
        // A queued sender rebuild can arrive after the owner has hung up.
        if (!localScreenShareRequested || activeDialogKey != dialogKey) return;
        if (syntheticPatternRequested)
        {
            screenShareSource?.Dispose();
            SyntheticPatternSource pattern = new(syntheticPatternBars);
            screenShareSource = pattern;
            pattern.Start((bgra, width, height, stride) => ProcessScreenFrame(bgra, width, height, stride, dialogKey));
            captureDiagnostics = "screen_share=synthetic";
            return;
        }

        global::Windows.Graphics.Capture.GraphicsCaptureItem item =
            screenShareItem ?? throw new InvalidOperationException("No screen-share target selected.");

        // A monitor goes through the engine's desktop capturer (DXGI Desktop Duplication): WGC gave
        // almost no frames on a PC whose monitor reads as off (MonitorCaptureSource). A window, or a
        // monitor the engine cannot capture, stays on WGC.
        if (sharedMonitor is { } monitor)
        {
            Interlocked.Exchange(ref screenFramesSinceShareStart, 0);
            screenShareCaptureStartedAtMs = Environment.TickCount64;
            // Clicks and the clipboard go where the picture is from: the monitor's place follows its
            // resolution. Only this capture's own monitor is replaced, never one chosen since.
            SharedMonitor captured = monitor;
            MonitorCaptureSource? monitorSource = MonitorCaptureSource.TryStart(
                monitor,
                frameCallback: (bgra, now, stride) =>
                {
                    if (now != captured &&
                        ReferenceEquals(Interlocked.CompareExchange(ref sharedMonitor, now, captured), captured))
                    {
                        captured = now;
                    }

                    ProcessScreenFrame(bgra, now.Width, now.Height, stride, dialogKey);
                },
                errorCallback: message =>
                {
                    RecordError(message);
                    _ = StopScreenShareAsync();
                },
                out string monitorDiagnostics);
            if (monitorSource is not null)
            {
                IDisposable? replaced;
                lock (lifecycleSync)
                {
                    if (!localScreenShareRequested || screenShareItem != item || activeDialogKey != dialogKey)
                    {
                        replaced = monitorSource;
                    }
                    else
                    {
                        replaced = screenShareSource;
                        screenShareSource = monitorSource;
                    }
                }
                replaced?.Dispose();
                if (replaced == monitorSource) return;
                (Action<MonitorCaptureSource.CursorShape> Shape, Action<int, int, bool> Position)? apart;
                lock (lifecycleSync)
                {
                    apart = cursorApart;
                }

                if (apart is { } sink)
                {
                    monitorSource.SetCursorSink(sink.Shape, sink.Position);
                }

                Core.AppTrace.Write("screen/capture", $"monitor {monitor.Width}x{monitor.Height} through the engine");
                captureDiagnostics = "screen_share=capturing";
                return;
            }

            Core.AppTrace.Write("screen/capture", $"monitor through WGC: {monitorDiagnostics}");
        }

        ScreenShareCaptureSource source = new();
        IDisposable? previous;
        lock (lifecycleSync)
        {
            if (!localScreenShareRequested || screenShareItem != item || activeDialogKey != dialogKey) return;
            previous = screenShareSource;
            screenShareSource = source;
        }
        previous?.Dispose();
        Interlocked.Exchange(ref screenFramesSinceShareStart, 0);
        screenShareCaptureStartedAtMs = Environment.TickCount64;
        source.Start(
            item,
            frameCallback: bitmap => ReadBgraPixels(
                bitmap, (bgra, width, height, stride) => ProcessScreenFrame(bgra, width, height, stride, dialogKey)),
            errorCallback: message =>
            {
                RecordError(message);
                // The shared window closed (or capture faulted) — stop the share back to camera state.
                _ = StopScreenShareAsync();
            });
        captureDiagnostics = "screen_share=capturing";
    }

    // Screen-frame counterpart of OnFrameArrived: the source's pixels go to the core as they are, and a
    // copy is made only for the self-view. Best-effort per frame (a fault records + drops, never
    // crashes the share).
    /// Screen frames since the current share started — zero for long means nothing to show (the
    /// owner's monitor is really off, or capture itself is broken — the 2026-10-05 "monitor off"
    /// reading was the latter, see ScreenShareCaptureSource.Start).
    private long screenFramesSinceShareStart;
    private long screenShareCaptureStartedAtMs;

    /// The share runs but has produced no picture for a while.
    internal bool ScreenShareHasNoPicture =>
        localScreenShareRequested &&
        screenShareCaptureStartedAtMs != 0 &&
        Interlocked.Read(ref screenFramesSinceShareStart) == 0 &&
        Environment.TickCount64 - screenShareCaptureStartedAtMs > 4_000;

    private void ProcessScreenFrame(ReadOnlySpan<byte> bgra, int width, int height, int stride, string dialogKey)
    {
        Interlocked.Increment(ref screenFramesSinceShareStart);
        CancellationToken token = CallToken;
        long startedAtMs = Environment.TickCount64;
        try
        {
            if (token.IsCancellationRequested ||
                !localScreenShareRequested ||
                !string.Equals(activeDialogKey, dialogKey, StringComparison.Ordinal))
            {
                return;
            }

            // A single desktop can change resolution while the share is live.
            if (sharedMonitor is { } prior &&
                (prior.Width != width || prior.Height != height))
            {
                var (bounds, count) = ScreenShareCaptureSource.VirtualDesktop();
                if (count == 1 && bounds.Width == width && bounds.Height == height)
                    Interlocked.CompareExchange(ref sharedMonitor, bounds, prior);
            }

            Interlocked.Increment(ref captureFramesArrived);
            if (coreCall is { } call)
            {
                PushBgraToCoreCall(call, bgra, stride, width, height);
            }

            if (ShouldRenderLocalPreview())
            {
                QueueLocalPreviewFrame(CopyForLocalPreview(bgra, width, height, stride));
            }
        }
        catch (Exception ex)
        {
            RecordError(FormatExceptionForDiagnostics(ex));
        }
        finally
        {
            NoteCaptureProcessing(startedAtMs);
        }
    }

    private void NoteCaptureProcessing(long startedAtMs)
    {
        long took = Environment.TickCount64 - startedAtMs;
        long max = Interlocked.Read(ref captureProcessingMaxMs);
        while (took > max)
        {
            long seen = Interlocked.CompareExchange(ref captureProcessingMaxMs, took, max);
            if (seen == max)
            {
                break;
            }
            max = seen;
        }
    }

    // The capture goes; the sender behind it is the core's. The flags and the item that say what to
    // show stay: only the source is taken down here.
    private async Task StopLocalCaptureAsync(bool clearLocalPreview)
    {
        CancellationTokenSource? captureCancel;
        Task? inflightFrameTask;
        MediaFrameReader? reader;
        MediaCapture? capture;
        IDisposable? screenSource;

        lock (lifecycleSync)
        {
            captureCancel = captureCancellation;
            inflightFrameTask = activeFrameProcessingTask;
            reader = frameReader;
            capture = mediaCapture;
            screenSource = screenShareSource;

            activeFrameProcessingTask = null;
            captureCancellation = null;
            frameReader = null;
            mediaCapture = null;
            screenShareSource = null;
            selectedCapturePixelFormat = CallVideoPreferences.CapturePixelFormatNv12;
            localCameraActive = false;
            captureDiagnostics = "none";
            activeCaptureProfileFps = 0;
            nextLocalPreviewAtMs = 0;
            Interlocked.Exchange(ref localPreviewLoopScheduled, 0);
        }

        ClearPendingLocalPreviewFrame();
        captureCancel?.Cancel();

        if (reader is not null)
        {
            reader.FrameArrived -= OnFrameArrived;
            try
            {
                await reader.StopAsync().AsTask();
            }
            catch
            {
                // Sender restart must not fail because the camera reader was already stopping.
            }

            reader.Dispose();
        }

        capture?.Dispose();
        screenSource?.Dispose();

        // A frame in the making pushes into its sender lease: let it finish before the capture is gone.
        await AwaitTrackedTaskWithGraceAsync(inflightFrameTask);
        await WaitForCaptureFrameInFlightAsync();
        captureCancel?.Dispose();

        if (clearLocalPreview)
        {
            await RunOnUiAsync(() =>
            {
                localPreviewBitmap = null;
                localPreviewImage.Source = null;
            });
        }
    }

    private static string NormalizeCapturePixelFormat(string? pixelFormat)
        => string.Equals(pixelFormat, CallVideoPreferences.CapturePixelFormatBgra, StringComparison.OrdinalIgnoreCase)
            ? CallVideoPreferences.CapturePixelFormatBgra
            : CallVideoPreferences.CapturePixelFormatNv12;

    private bool IsCurrentCaptureStartAttempt(long attemptId)
        => Interlocked.Read(ref captureStartAttemptId) == attemptId;

    internal sealed record CameraOption(string Id, string DisplayName);

    // Enumerate selectable cameras for the Settings picker. Uses MediaFrameSourceGroup (the same
    // enumeration StartCaptureAsync consumes) so each returned Id matches what the capture path
    // selects on — only groups exposing a colour video source (the ones we can actually open) are
    // returned. Best-effort: returns empty on any enumeration failure.
    internal static async Task<IReadOnlyList<CameraOption>> ListCamerasAsync()
    {
        try
        {
            IReadOnlyList<MediaFrameSourceGroup> groups = await MediaFrameSourceGroup.FindAllAsync();
            return groups
                .Where(group => group.SourceInfos.Any(info =>
                    info.SourceKind == MediaFrameSourceKind.Color &&
                    info.MediaStreamType is MediaStreamType.VideoRecord or MediaStreamType.VideoPreview))
                .Select(group => new CameraOption(
                    group.Id,
                    string.IsNullOrWhiteSpace(group.DisplayName) ? Loc.T("Камера") : group.DisplayName))
                .ToArray();
        }
        catch
        {
            return Array.Empty<CameraOption>();
        }
    }

    private async Task StartCaptureAsync(CancellationToken token)
    {
        CancellationTokenSource captureCts = CancellationTokenSource.CreateLinkedTokenSource(token);
        lock (lifecycleSync)
        {
            captureCancellation = captureCts;
        }

        try
        {
            CancellationToken captureToken = captureCts.Token;
            try
            {
                await StartWinRtCaptureWithTimeoutAsync(captureToken, captureFailurePrefix: "capture_unavailable");
                return;
            }
            catch (Exception ex) when (ex is not OperationCanceledException)
            {
                string winRtFailure = captureDiagnostics;
                if (string.IsNullOrWhiteSpace(winRtFailure))
                {
                    winRtFailure = $"capture_unavailable: {FormatExceptionForDiagnostics(ex)}";
                }

                // No fallback path — WinRT MediaCapture is the only supported
                // camera source. OpenCV fallback removed in Wave 1 (2026-05-16).
                captureDiagnostics = winRtFailure;
                throw new InvalidOperationException(winRtFailure, ex);
            }
        }
        catch
        {
            lock (lifecycleSync)
            {
                if (ReferenceEquals(captureCancellation, captureCts))
                {
                    captureCancellation = null;
                }
            }

            captureCts.Dispose();
            throw;
        }
    }

    private async Task StartWinRtCaptureWithTimeoutAsync(
        CancellationToken captureToken,
        string captureFailurePrefix)
    {
        using CancellationTokenSource timeoutCts =
            CancellationTokenSource.CreateLinkedTokenSource(captureToken);

        long attemptId = Interlocked.Increment(ref captureStartAttemptId);
        Task startTask = StartWinRtCaptureAsync(timeoutCts.Token, attemptId);
        Task timeoutTask = Task.Delay(CameraStartTimeout, captureToken);
        Task softDiagnosticTask = Task.Delay(CameraStartSoftDiagnosticDelay, captureToken);
        while (true)
        {
            Task completedTask = await Task.WhenAny(startTask, timeoutTask, softDiagnosticTask);
            if (ReferenceEquals(completedTask, startTask))
            {
                try
                {
                    await startTask;
                    return;
                }
                catch (OperationCanceledException) when (!captureToken.IsCancellationRequested)
                {
                    throw new InvalidOperationException(
                        $"{captureFailurePrefix}: Camera start was canceled before the camera became available.");
                }
            }

            if (ReferenceEquals(completedTask, softDiagnosticTask))
            {
                if (captureToken.IsCancellationRequested)
                {
                    throw new OperationCanceledException(captureToken);
                }

                if (IsCurrentCaptureStartAttempt(attemptId))
                {
                    captureDiagnostics =
                        $"camera_starting: WinRT camera is still opening after {CameraStartSoftDiagnosticDelay.TotalSeconds:0}s; if another app or window owns the camera this will become camera_contended.";
                    PublishDiagnostics();
                }

                softDiagnosticTask = Task.Delay(Timeout.InfiniteTimeSpan);
                continue;
            }

            timeoutCts.Cancel();
            if (captureToken.IsCancellationRequested)
            {
                throw new OperationCanceledException(captureToken);
            }

            Interlocked.CompareExchange(ref captureStartAttemptId, attemptId + 1, attemptId);
            _ = startTask.ContinueWith(
                static task =>
                {
                    _ = task.Exception;
                },
                TaskContinuationOptions.OnlyOnFaulted | TaskContinuationOptions.ExecuteSynchronously);
            throw new InvalidOperationException(
                $"camera_contended: Camera start timed out after {CameraStartTimeout.TotalSeconds:0}s.");
        }
    }

    private async Task StartWinRtCaptureAsync(CancellationToken captureToken, long attemptId)
    {
        MediaCapture? capture = null;
        MediaFrameReader? reader = null;
        bool ownershipTransferred = false;
        try
        {
            IReadOnlyList<MediaFrameSourceGroup> groups = await MediaFrameSourceGroup.FindAllAsync().AsTask(captureToken);
            string? preferredGroupId = preferredCameraId;
            var candidateSources = groups
                .SelectMany(group => group.SourceInfos
                    .Where(info =>
                        info.SourceKind == MediaFrameSourceKind.Color &&
                        info.MediaStreamType is MediaStreamType.VideoRecord or MediaStreamType.VideoPreview)
                    .Select(info => new { Group = group, Info = info }))
                // The user-chosen camera (Settings) wins; preview-first within each group; falls
                // through to any other camera if the preferred one can't activate the profile.
                .OrderBy(source => !string.IsNullOrEmpty(preferredGroupId) &&
                    string.Equals(source.Group.Id, preferredGroupId, StringComparison.OrdinalIgnoreCase) ? 0 : 1)
                .ThenBy(source => source.Info.MediaStreamType == MediaStreamType.VideoPreview ? 0 : 1)
                .ToArray();

            if (candidateSources.Length == 0)
            {
                throw new InvalidOperationException("Camera was not found.");
            }

            string lastSourceFailure = string.Empty;
            foreach (var candidateSource in candidateSources)
            {
                capture?.Dispose();
                capture = null;
                reader = null;

                MediaFrameSourceGroup selectedGroup = candidateSource.Group;
                MediaFrameSourceInfo selectedInfo = candidateSource.Info;
                MediaCaptureInitializationSettings settings = new()
                {
                    SourceGroup = selectedGroup,
                    StreamingCaptureMode = StreamingCaptureMode.Video,
                    SharingMode = MediaCaptureSharingMode.ExclusiveControl,
                    MemoryPreference = MediaCaptureMemoryPreference.Cpu,
                    MediaCategory = MediaCategory.Communications,
                };

                try
                {
                    capture = new();
                    await capture.InitializeAsync(settings).AsTask(captureToken);
                    ConfigureVideoDeviceForRealtime(capture);

                    if (!capture.FrameSources.TryGetValue(selectedInfo.Id, out MediaFrameSource? source))
                    {
                        throw new InvalidOperationException("Camera source is not available.");
                    }

                    await ApplyPreferredVideoFormatAsync(capture, source, captureToken);

                    string readerSubtype = ResolveSelectedReaderSubtype(source);
                    reader = await capture.CreateFrameReaderAsync(source, readerSubtype).AsTask(captureToken);
                    reader.AcquisitionMode = MediaFrameReaderAcquisitionMode.Realtime;
                    reader.FrameArrived += OnFrameArrived;
                    MediaFrameReaderStartStatus startStatus = await reader.StartAsync().AsTask(captureToken);
                    if (startStatus != MediaFrameReaderStartStatus.Success)
                    {
                        throw new InvalidOperationException($"camera_contended: Camera reader did not start: {startStatus}.");
                    }

                    if (captureToken.IsCancellationRequested ||
                        Interlocked.Read(ref captureStartAttemptId) != attemptId)
                    {
                        throw new OperationCanceledException(captureToken);
                    }

                    lock (lifecycleSync)
                    {
                        if (Interlocked.Read(ref captureStartAttemptId) != attemptId)
                        {
                            throw new OperationCanceledException(captureToken);
                        }

                        mediaCapture = capture;
                        frameReader = reader;
                        captureDiagnostics = BuildCaptureDiagnostics(
                            source.CurrentFormat,
                            readerSubtype,
                            selectedInfo.MediaStreamType,
                            settings.SharingMode);
                        activeCaptureProfileFps = checked((int)Math.Round(GetFrameRate(source.CurrentFormat)));
                        ownershipTransferred = true;
                    }

                    return;
                }
                catch (Exception ex) when (ex is not OperationCanceledException)
                {
                    lastSourceFailure =
                        $"{selectedGroup.DisplayName}/{selectedInfo.MediaStreamType}: {FormatExceptionForDiagnostics(ex)}";
                    if (reader is not null)
                    {
                        reader.FrameArrived -= OnFrameArrived;
                        reader.Dispose();
                        reader = null;
                    }

                    capture?.Dispose();
                    capture = null;
                }
            }

            throw new InvalidOperationException(
                string.IsNullOrWhiteSpace(lastSourceFailure)
                    ? "capture_unavailable: no camera source could activate the negotiated profile."
                    : $"capture_unavailable: no camera source could activate the negotiated profile. Last failure: {lastSourceFailure}");
        }
        catch (Exception ex)
        {
            captureDiagnostics = IsLikelyCameraContentionFailure(ex)
                ? BuildCameraContentionFailure(ex)
                : $"capture_unavailable: {FormatExceptionForDiagnostics(ex)}";
            if (!ownershipTransferred)
            {
                if (reader is not null)
                {
                    reader.FrameArrived -= OnFrameArrived;
                    reader.Dispose();
                }

                capture?.Dispose();
            }

            throw;
        }
    }

    private static void ConfigureVideoDeviceForRealtime(MediaCapture capture)
    {
        try
        {
            capture.VideoDeviceController.DesiredOptimization = MediaCaptureOptimization.Latency;
        }
        catch
        {
            // Some drivers reject low-latency optimization after shared initialization.
        }

        try
        {
            if (capture.VideoDeviceController.ExposurePriorityVideoControl.Supported)
            {
                capture.VideoDeviceController.ExposurePriorityVideoControl.Enabled = false;
            }
        }
        catch
        {
            // Optional camera control; failure must not prevent calls.
        }
    }

    private async Task ApplyPreferredVideoFormatAsync(
        MediaCapture capture,
        MediaFrameSource source,
        CancellationToken captureToken)
    {
        IReadOnlyList<MediaFrameFormat> candidates = SelectPreferredVideoFormats(source);
        string lastFailure = string.Empty;
        foreach (MediaFrameFormat candidate in candidates)
        {
            try
            {
                await source.SetFormatAsync(candidate).AsTask(captureToken);
                ConfigureVideoDeviceForRealtime(capture);
            }
            catch (Exception ex) when (ex is not OperationCanceledException)
            {
                lastFailure = $"{FormatMediaFrameFormat(candidate)}: {FormatExceptionForDiagnostics(ex)}";
                continue;
            }

            if (CurrentFormatMatchesActiveSelection(source.CurrentFormat, out string activeFailure))
            {
                return;
            }

            lastFailure = $"{FormatMediaFrameFormat(candidate)} activated as {FormatMediaFrameFormat(source.CurrentFormat)}; {activeFailure}";
        }

        string suffix = string.IsNullOrWhiteSpace(lastFailure) ? string.Empty : $" Last failure: {lastFailure}";
        throw new InvalidOperationException(
            $"capture_unavailable: selected camera source could not activate negotiated {targetCaptureWidth}x{targetCaptureHeight}@{targetFps} {selectedCapturePixelFormat} profile.{suffix}");
    }

    private void OnFrameArrived(MediaFrameReader sender, MediaFrameArrivedEventArgs args)
    {
        if (!localCameraActive)
        {
            return;
        }

        Interlocked.Increment(ref captureFramesArrived);
        if (Interlocked.Exchange(ref captureFrameInFlight, 1) == 1)
        {
            Interlocked.Increment(ref captureFramesSkippedBusy);
            return;
        }

        MediaFrameReference? reference = null;
        try
        {
            reference = sender.TryAcquireLatestFrame();
            VideoMediaFrame? videoFrame = reference?.VideoMediaFrame;
            if (videoFrame is null)
            {
                Interlocked.Exchange(ref captureFrameInFlight, 0);
                return;
            }

            MediaFrameReference capturedReference = reference ?? throw new InvalidOperationException("Camera reader returned no frame reference.");
            reference = null;
            // Track this Task and capture cancellation token so StopAsync can
            // await completion BEFORE disposing nativeSenderSession. Without
            // this, EncodeAndSend can push frames to a disposed handle.
            // See docs/decisions/csharp-call-task-lifecycle.md (P0 #1).
            CancellationToken processingToken = CallToken;
            Task processingTask = Task.Run(async () =>
            {
                long processingStartedAtMs = Environment.TickCount64;
                CapturedVideoFrame? capturedFrame = null;
                try
                {
                    if (processingToken.IsCancellationRequested)
                    {
                        return;
                    }

                    VideoMediaFrame capturedVideoFrame = capturedReference.VideoMediaFrame
                        ?? throw new InvalidOperationException("Camera frame lost its video payload.");
                    bool queueLocalPreview = ShouldRenderLocalPreview();
                    capturedFrame = await CopyCapturedFrameAsync(capturedVideoFrame, includePreview: false);
                    if (processingToken.IsCancellationRequested)
                    {
                        return;
                    }

                    EncodeAndSend(capturedFrame);
                    if (queueLocalPreview)
                    {
                        QueueLocalPreviewFrame(capturedFrame.DetachForLocalPreview());
                    }
                }
                catch (Exception ex)
                {
                    RecordError(FormatExceptionForDiagnostics(ex));
                }
                finally
                {
                    capturedFrame?.Dispose();
                    capturedReference.Dispose();
                    NoteCaptureProcessing(processingStartedAtMs);
                    Interlocked.Exchange(ref captureFrameInFlight, 0);
                }
            });
            // captureFrameInFlight flag guarantees at most one OnFrameArrived
            // body runs concurrently, so this assignment is not racy.
            Volatile.Write(ref activeFrameProcessingTask, processingTask);
        }
        catch (Exception ex)
        {
            reference?.Dispose();
            Interlocked.Exchange(ref captureFrameInFlight, 0);
            RecordError(FormatExceptionForDiagnostics(ex));
        }
    }

    private void EncodeAndSend(CapturedVideoFrame frame)
    {
        if (coreCall is { } call)
        {
            PushFrameToCoreCall(call, frame);
        }
    }

    private Task RenderFrameAsync(Image image, bool isLocalPreview, BgraFrame frame)
        => RunOnUiAsync(() =>
        {
            if (isLocalPreview)
            {
                RenderFrameToImage(image, ref localPreviewBitmap, frame);
            }
            else
            {
                RenderFrameToImage(image, ref remoteVideoBitmap, frame);
            }
        });

    private static void RenderFrameToImage(Image image, ref WriteableBitmap? bitmap, BgraFrame frame)
    {
        if (bitmap is null ||
            bitmap.PixelWidth != frame.Width ||
            bitmap.PixelHeight != frame.Height)
        {
            bitmap = new WriteableBitmap(frame.Width, frame.Height);
            image.Source = bitmap;
        }

        using Stream stream = bitmap.PixelBuffer.AsStream();
        stream.Seek(0, SeekOrigin.Begin);
        stream.Write(frame.Buffer, 0, frame.Length);
        bitmap.Invalidate();
    }

    /// <summary>
    /// Marshal onto the UI thread. Everything left here is genuinely UI work — binding the
    /// swapchain to the panel, resizing it, blitting a WriteableBitmap, updating the diagnostics
    /// text. Presenting remote video used to be on this queue too, at raised priority to get it
    /// past the shell's refresh work; it now runs on its own thread instead, which is what the
    /// priority was papering over. See docs/decisions/video-presentation-thread.md.
    /// </summary>
    private Task RunOnUiAsync(Action action)
    {
        TaskCompletionSource completion = new(TaskCreationOptions.RunContinuationsAsynchronously);
        if (!dispatcherQueue.TryEnqueue(() =>
        {
            try
            {
                action();
                completion.SetResult();
            }
            catch (Exception ex)
            {
                completion.SetException(ex);
            }
        }))
        {
            // The dispatcher is gone — the window is closing. There is no UI left to update, so
            // this counts as done rather than as a failure: throwing here would abort a media
            // teardown that has real native handles left to release.
            completion.TrySetResult();
        }

        return completion.Task;
    }

    // Phase A removal (2026-05-18): MaybeScheduleCaptureProfileFallback /
    // MaybeScheduleCaptureProfileRecovery + CallVideoCaptureProfileAdaptation
    // were deleted. Capture FPS is a camera-sensor signal (low light raises
    // exposure → fewer frames/sec) and is the wrong trigger for resolution
    // change. Resolution adaptation is now native-driven (Phase B: libwebrtc
    // QualityScaler + OveruseFrameDetector → OmniAbrTarget.width/height).
    // See docs/decisions/webrtc-quality-scaler-adoption.md.

    private static void RaiseMaxTo(ref long target, long candidateMs)
    {
        long observedMs = Interlocked.Read(ref target);
        while (candidateMs > observedMs)
        {
            long raced = Interlocked.CompareExchange(ref target, candidateMs, observedMs);
            if (raced == observedMs)
            {
                return;
            }

            observedMs = raced;
        }
    }

    private void ResetMediaCounters()
    {
        Interlocked.Exchange(ref framesSent, 0);
        Interlocked.Exchange(ref framesReceived, 0);
        Interlocked.Exchange(ref framesRendered, 0);
        Interlocked.Exchange(ref renderStalls, 0);
        Interlocked.Exchange(ref swapChainRebinds, 0);
        Interlocked.Exchange(ref captureFramesArrived, 0);
        Interlocked.Exchange(ref captureFramesSkippedBusy, 0);
        Interlocked.Exchange(ref captureProcessingMaxMs, 0);
        Interlocked.Exchange(ref lastRemoteFrameRenderedAtMs, 0);
        Interlocked.Exchange(ref renderGapMaxMs, 0);
        lastError = string.Empty;
    }

    private bool ShouldRenderLocalPreview()
    {
        if (!windowInSight())
        {
            return false;
        }

        long nowMs = Environment.TickCount64;
        long nextMs = Interlocked.Read(ref nextLocalPreviewAtMs);
        if (nowMs < nextMs)
        {
            return false;
        }

        Interlocked.Exchange(ref nextLocalPreviewAtMs, nowMs + LocalPreviewFrameIntervalMs);
        return true;
    }

    private void PublishStateChanged()
        => StateChanged?.Invoke(this, EventArgs.Empty);

    private void RecordError(string message)
    {
        Core.AppTrace.Write("media/shell-error", message);
        lastError = message;
        PublishDiagnostics(force: true);
    }

    private static string FormatExceptionForDiagnostics(Exception ex)
        => $"{ex.GetType().Name}: {ex.Message}";

    private static bool IsLikelyCameraContentionFailure(Exception ex)
        => ex.Message.Contains("camera_contended", StringComparison.OrdinalIgnoreCase) ||
           ex is COMException;

    private static string BuildCameraContentionFailure(Exception ex)
        => ex.Message.Contains("camera_contended", StringComparison.OrdinalIgnoreCase)
            ? ex.Message
            : $"camera_contended: {FormatExceptionForDiagnostics(ex)}";

    private async Task WaitForCaptureFrameInFlightAsync()
    {
        for (int i = 0; i < 20; i++)
        {
            if (Interlocked.CompareExchange(ref captureFrameInFlight, 0, 0) == 0)
            {
                return;
            }

            await Task.Delay(25);
        }
    }

    /// <summary>
    /// Bounded await of a tracked fire-and-forget Task. Used in teardown to
    /// ensure the Task observes cancellation and finishes BEFORE we dispose
    /// the native sender/receiver session it might still be touching.
    /// Swallows OperationCanceledException (expected on cancel) and other
    /// exceptions (best-effort cleanup, error already surfaced by the loop).
    /// 3 seconds is generous for typical encode/render iteration; cancellation
    /// is checked at well-defined points so worst-case is one in-flight frame.
    /// See docs/decisions/csharp-call-task-lifecycle.md.
    /// </summary>
    private static async Task AwaitTrackedTaskWithGraceAsync(Task? task)
    {
        if (task is null || task.IsCompleted)
        {
            return;
        }

        try
        {
            Task completed = await Task.WhenAny(task, Task.Delay(3000));
            if (completed != task)
            {
                // 3-second grace exceeded — the task either didn't observe
                // cancellation or is stuck in a non-cancellable native call.
                // We give up waiting and let StopAsync proceed; remaining
                // exception will be observed by GC when the Task is collected.
                return;
            }

            await task;
        }
        catch (OperationCanceledException)
        {
        }
        catch
        {
            // Best-effort cleanup; errors already recorded by the loop body.
        }
    }
}
