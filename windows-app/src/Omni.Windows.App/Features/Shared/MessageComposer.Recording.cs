using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Hosting;
using Microsoft.UI.Xaml.Input;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Shared;

/// Recording a voice or a video message in the composer (docs/decisions/media-messages.md). A click on the
/// microphone or the camera records until sent or thrown away. The button held records until let go, as in
/// Telegram: to the left it is thrown away, up to the lock it goes on by itself.
public sealed partial class MessageComposer
{
    /// A press shorter than this is a click: the recording goes on with the button let go.
    private const int HoldAtLeastMs = 400;

    private const double FloatingGap = 16;
    private const double LiveCircleSide = 300;

    /// Between the live picture and the ring round it.
    private const double RingGap = 4;

    /// How far the pointer goes to the lock, and to the left to throw the recording away.
    private const double LockReach = 76;
    private const double CancelReach = 130;

    private const double LockTall = 88;
    private const double LockShut = 40;
    private const double LockGap = 26;
    private const int LockSeenShutMs = 450;

    private const string LockOpenGlyph = "\uE785";
    private const string LockShutGlyph = "\uE72E";
    private const string SendGlyph = "\uE122";
    private const string MicGlyph = "\uE720";
    private const string CameraGlyph = "\uE722";

    private VoiceRecorder? recorder;
    private VideoNoteRecorder? videoNote;
    private bool videoNoteStarting;
    private bool videoNoteCancelledWhileStarting;
    private DispatcherTimer? recordingTimer;

    private bool holding;
    private bool recordsVideo;
    private bool locking;
    private long holdStartedAtMs;
    private global::Windows.Foundation.Point holdFrom;

    /// A recording ready to go; the host stages and sends it.
    public event EventHandler<VoiceRecording>? VoiceRecorded;

    /// A video message ready to go; the host stages and sends it.
    public event EventHandler<VideoNoteRecording>? VideoNoteRecorded;

    /// Why there is no recording, in words for a person.
    public event EventHandler<string>? VoiceFailed;

    private bool Recording => recorder is not null || videoNote is not null || videoNoteStarting;

    private void WireRecording()
    {
        VideoNoteLivePart.Loaded += (_, _) =>
        {
            // The circle has no size of its own until it is placed.
            PlaceFloating();
            CutLiveCircle();
        };
        Loc.Bind(this, ShowRecording);
        foreach (Button button in new[] { MicPart, CameraPart })
        {
            // A button takes the press for itself: this sees it all the same.
            button.AddHandler(PointerPressedEvent, new PointerEventHandler(OnRecordPointerPressed), true);
        }

        PointerMoved += OnHoldPointerMoved;
        PointerReleased += OnHoldPointerReleased;
        PointerCaptureLost += (_, _) => HoldBecomesClick();
    }

    // ---- the button: a click or a hold ---------------------------------------------------------------

    private void OnRecordPointerPressed(object sender, PointerRoutedEventArgs e)
    {
        if (Recording || !e.GetCurrentPoint(this).Properties.IsLeftButtonPressed)
        {
            return;
        }

        e.Handled = true;
        // The composer holds the pointer, not the button: the button gives its place to the large one at once.
        holdFrom = e.GetCurrentPoint(this).Position;
        HoldBegin(video: ReferenceEquals(sender, CameraPart));
        if (holding && !CapturePointer(e.Pointer))
        {
            HoldBecomesClick();
        }
    }

    private void OnHoldPointerMoved(object sender, PointerRoutedEventArgs e)
    {
        if (holding)
        {
            global::Windows.Foundation.Point at = e.GetCurrentPoint(this).Position;
            HoldMoved(at.X - holdFrom.X, at.Y - holdFrom.Y);
        }
    }

    private void OnHoldPointerReleased(object sender, PointerRoutedEventArgs e)
    {
        if (holding)
        {
            HoldEnd();
            ReleasePointerCapture(e.Pointer);
        }
    }

    // The keyboard: no key is held, it records until sent.
    private void OnRecordClicked(object sender, RoutedEventArgs e)
    {
        if (!Recording)
        {
            Begin(video: ReferenceEquals(sender, CameraPart));
        }
    }

    private void Begin(bool video)
    {
        if (video)
        {
            _ = StartVideoNoteAsync();
        }
        else
        {
            StartVoice();
        }
    }

    private void HoldBegin(bool video)
    {
        holding = true;
        holdStartedAtMs = Environment.TickCount64;
        Begin(video);
        // One that could not start has ended already and said why.
        holding = holding && Recording;
        if (holding)
        {
            ShowRecording();
            OpenLock();
        }
    }

    /// One way at a time, the one the pointer went further: up to the lock or left to the bin.
    private void HoldMoved(double right, double down)
    {
        double up = Math.Max(0, -down);
        double left = Math.Max(0, -right);
        bool toLock = up >= left;
        double locked = toLock ? Math.Min(1, up / LockReach) : 0;
        double thrown = toLock ? 0 : Math.Min(1, left / CancelReach);
        PullLock(locked);
        RecordingHintPart.Translation = new System.Numerics.Vector3((float)(-CancelReach * thrown), 0, 0);
        RecordingHintPart.Opacity = 1 - 0.7 * thrown;
        if (locked >= 1)
        {
            HoldBecomesClick();
        }
        else if (thrown >= 1)
        {
            CancelVoice();
        }
    }

    private void HoldBecomesClick()
    {
        if (!holding)
        {
            return;
        }

        holding = false;
        ShutLock();
        ShowRecording();
        RecordingMotion.Pop(RecordOrbIconPart, from: 0.3f);
        VoiceSendPart.Focus(FocusState.Programmatic);
    }

    private void HoldEnd()
    {
        // Let go before the camera was even on: nothing was said yet, the recording is what is wanted.
        if (Environment.TickCount64 - holdStartedAtMs < HoldAtLeastMs || videoNoteStarting)
        {
            HoldBecomesClick();
            return;
        }

        holding = false;
        SendRecording();
    }

    // ---- the lock --------------------------------------------------------------------------------------

    private void OpenLock()
    {
        locking = false;
        LockPart.Visibility = Visibility.Visible;
        PullLock(0);
        RecordingMotion.Rise(LockPart, 24);
    }

    /// The lock is squeezed towards its top as the pointer comes; its foot follows the pointer.
    private void PullLock(double part)
    {
        LockPart.Height = LockTall - (LockTall - LockShut) * part;
        LockArrowPart.Opacity = 1 - part;
        LockIconPart.Glyph = part >= 1 ? LockShutGlyph : LockOpenGlyph;
        Canvas.SetLeft(LockPart, FloatingPart.ActualWidth - 18 - LockPart.Width / 2);
        Canvas.SetTop(LockPart, -LockTall - LockGap);
    }

    /// Reached, it is seen shut for a moment; let go before that, it just leaves.
    private void ShutLock()
    {
        if (LockIconPart.Glyph != LockShutGlyph)
        {
            LockPart.Visibility = Visibility.Collapsed;
            return;
        }

        locking = true;
        RecordingMotion.Pop(LockPart, from: 1.25f);
        DispatcherTimer seen = new() { Interval = TimeSpan.FromMilliseconds(LockSeenShutMs) };
        seen.Tick += (_, _) =>
        {
            seen.Stop();
            if (locking)
            {
                locking = false;
                LockPart.Visibility = Visibility.Collapsed;
            }
        };
        seen.Start();
    }

    // ---- what the strip shows ------------------------------------------------------------------------

    private void ShowRecording()
    {
        bool on = Recording;
        bool appears = on && RecordOrbPart.Visibility != Visibility.Visible;
        RecordingPart.Visibility = RecordOrbPart.Visibility = on ? Visibility.Visible : Visibility.Collapsed;
        AttachPart.Visibility = !on && attachWanted ? Visibility.Visible : Visibility.Collapsed;
        InputPart.Visibility = on ? Visibility.Collapsed : Visibility.Visible;
        bool stage = on && recorder is null;
        bool stageAppears = stage && VideoNoteStagePart.Visibility != Visibility.Visible;
        VideoNoteStagePart.Visibility = stage ? Visibility.Visible : Visibility.Collapsed;
        VideoNoteStartingPart.Visibility = videoNoteStarting ? Visibility.Visible : Visibility.Collapsed;
        RecordingDotPart.Visibility = holding ? Visibility.Visible : Visibility.Collapsed;
        RecordingCancelPart.Visibility = holding ? Visibility.Collapsed : Visibility.Visible;
        RecordOrbIconPart.Glyph = !holding ? SendGlyph : recordsVideo ? CameraGlyph : MicGlyph;
        VoiceSendPart.IsEnabled = holding || !videoNoteStarting;
        if (on)
        {
            RecordingPulse.Begin();
        }
        else
        {
            RecordingPulse.Stop();
            LockPart.Visibility = locking ? LockPart.Visibility : Visibility.Collapsed;
            Breathe(0);
        }

        ShowRecordingHint();
        UpdateMic();
        if (appears)
        {
            RecordingHintPart.Translation = default;
            RecordingHintPart.Opacity = 1;
            RecordingMotion.Pop(RecordOrbPart, from: 0.4f);
            RecordingMotion.SlideIn(RecordingPart, 40);
        }

        if (stageAppears)
        {
            RecordingMotion.Pop(VideoNoteStagePart, from: 0.7f);
        }
    }

    /// A warning first, then the way out of a held button; with neither, the level has the place.
    private void ShowRecordingHint()
    {
        bool deaf = recorder is { HearsNothing: true };
        string hint = deaf ? Loc.T("Микрофон ничего не слышит: проверьте его в настройках")
            : holding ? Loc.T("‹ Влево — отмена")
            : string.Empty;
        RecordingHintPart.Text = hint;
        RecordingHintPart.Visibility = hint.Length == 0 ? Visibility.Collapsed : Visibility.Visible;
        RecordingWavePart.Visibility = hint.Length == 0 && recorder is not null ? Visibility.Visible : Visibility.Collapsed;
        RecordingHintPart.Foreground = (Microsoft.UI.Xaml.Media.Brush)Application.Current.Resources[
            deaf ? "SystemFillColorCriticalBrush" : "OmniMutedTextBrush"];
    }

    private void ShowRecordingTime()
    {
        int elapsed = recorder?.ElapsedMs ?? videoNote?.ElapsedMs ?? 0;
        RecordingTimePart.Text = $"{MainWindowPresentation.FormatVoiceTime(elapsed)},{elapsed / 100 % 10}";
        ShowRing((double)elapsed / VideoNoteRecorder.MaxMs);
    }

    /// The round button swells with the voice; the far ring further and slower than the near one.
    private void Breathe(double loudness)
    {
        RecordNearHaloPart.Scale = new System.Numerics.Vector3((float)(1 + 0.35 * loudness));
        RecordFarHaloPart.Scale = new System.Numerics.Vector3((float)(1 + 0.75 * loudness));
    }

    // The dashes are counted in the stroke's own thickness.
    private void ShowRing(double part)
    {
        double round = Math.PI * (VideoNoteRingPart.Width - VideoNoteRingPart.StrokeThickness) / VideoNoteRingPart.StrokeThickness;
        VideoNoteRingPart.Visibility = part > 0 ? Visibility.Visible : Visibility.Collapsed;
        VideoNoteRingPart.StrokeDashArray = [Math.Clamp(part, 0, 1) * round, round];
    }

    private void ShowRecordingLevel(VoiceRecorder running)
    {
        RecordingLevelPart.Bars = running.RecentBars(Math.Max(1, (int)(RecordingWavePart.ActualWidth / VoiceWaveform.BarStep)));
        Breathe(running.Loudness);
    }

    private void CutLiveCircle()
    {
        Microsoft.UI.Composition.Visual visual = ElementCompositionPreview.GetElementVisual(VideoNoteLivePart);
        Microsoft.UI.Composition.Compositor compositor = visual.Compositor;
        Microsoft.UI.Composition.CompositionRoundedRectangleGeometry circle = compositor.CreateRoundedRectangleGeometry();
        float side = (float)VideoNoteLivePart.Width;
        circle.Size = new System.Numerics.Vector2(side, side);
        circle.CornerRadius = new System.Numerics.Vector2(side / 2, side / 2);
        visual.Clip = compositor.CreateGeometricClip(circle);
    }

    // Over the feed: it covers it for as long as the recording goes and does not push it up.
    private void PlaceFloating()
    {
        double side = Math.Min(LiveCircleSide, VideoNoteSizing.Instance.Limit);
        if (VideoNoteLivePart.Width != side)
        {
            VideoNoteLivePart.Width = VideoNoteLivePart.Height = side;
            CutLiveCircle();
        }

        double stage = side + 2 * (RingGap + VideoNoteRingPart.StrokeThickness);
        VideoNoteStagePart.Width = VideoNoteStagePart.Height = VideoNoteRingPart.Width = VideoNoteRingPart.Height = stage;
        Canvas.SetLeft(VideoNoteStagePart, Math.Max(0, (FloatingPart.ActualWidth - stage) / 2));
        Canvas.SetTop(VideoNoteStagePart, -stage - FloatingGap);
    }

    private void UpdateMic()
    {
        bool idle = !Recording;
        EmojiPart.Visibility = idle ? Visibility.Visible : Visibility.Collapsed;
        bool canAttach = AttachPart.IsEnabled && attachWanted;
        bool nothingToSend = string.IsNullOrEmpty(InputPart.Text) && DraftPart.Visibility != Visibility.Visible;
        bool records = idle && canAttach && nothingToSend;
        MicPart.Visibility = CameraPart.Visibility = records ? Visibility.Visible : Visibility.Collapsed;
        SendPart.Visibility = idle && !records ? Visibility.Visible : Visibility.Collapsed;
    }

    // ---- start -----------------------------------------------------------------------------------------

    private void StartVoice()
    {
        if (Recording)
        {
            return;
        }

        if (!VoiceRecorder.TryStart(out VoiceRecorder? started, out string? why))
        {
            VoiceFailed?.Invoke(this, why ?? Loc.T("Не удалось начать запись."));
            return;
        }

        recorder = started;
        recordsVideo = false;
        RecordingLevelPart.Bars = [];
        Started();
    }

    private async Task StartVideoNoteAsync()
    {
        if (Recording)
        {
            return;
        }

        if (VoiceRecorder.CallIsOn?.Invoke() == true)
        {
            VoiceFailed?.Invoke(this, Loc.T("Во время звонка видеосообщение не записать."));
            return;
        }

        videoNoteStarting = true;
        recordsVideo = true;
        videoNoteCancelledWhileStarting = false;
        PlaceFloating();
        ShowRecordingTime();
        ShowRecording();
        (VideoNoteRecorder? started, string? why) = await VideoNoteRecorder.TryStartAsync(VideoNoteSurfacePart);
        videoNoteStarting = false;
        if (started is null || videoNoteCancelledWhileStarting)
        {
            started?.Dispose();
            EndVoiceUi();
            if (started is null)
            {
                VoiceFailed?.Invoke(this, why ?? Loc.T("Не удалось начать запись."));
            }

            return;
        }

        videoNote = started;
        Started();
    }

    private void Started()
    {
        ShowRecordingTime();
        ShowRecording();
        if (!holding)
        {
            VoiceSendPart.Focus(FocusState.Programmatic);
        }

        recordingTimer = new DispatcherTimer { Interval = TimeSpan.FromMilliseconds(VoiceRecorder.LevelIntervalMs) };
        recordingTimer.Tick += OnRecordingTick;
        recordingTimer.Start();
    }

    private void OnRecordingTick(object? sender, object e)
    {
        if (recorder is null && videoNote is null)
        {
            return;
        }

        // Another section or conversation took the screen and hid this field. A microphone must not go
        // on recording behind the person's back.
        if (!IsOnScreen())
        {
            CancelVoice();
            return;
        }

        if (VoiceRecorder.CallIsOn?.Invoke() == true)
        {
            // A call took the microphone's meaning away: what follows is the call, not this message.
            CancelVoice();
            VoiceFailed?.Invoke(this, Loc.T("Запись отменена: начался звонок."));
            return;
        }

        ShowRecordingTime();
        if (recorder is { } voice)
        {
            voice.SampleLevel();
            ShowRecordingLevel(voice);
        }

        ShowRecordingHint();
        if ((recorder?.ElapsedMs ?? 0) >= VoiceRecorder.MaxMs || (videoNote?.ElapsedMs ?? 0) >= VideoNoteRecorder.MaxMs)
        {
            SendRecording();
        }
    }

    private bool IsOnScreen()
    {
        for (DependencyObject? node = this; node is not null; node = Microsoft.UI.Xaml.Media.VisualTreeHelper.GetParent(node))
        {
            if (node is UIElement { Visibility: Visibility.Collapsed })
            {
                return false;
            }
        }

        return true;
    }

    // ---- the end ---------------------------------------------------------------------------------------

    private void OnVoiceSendClicked(object sender, RoutedEventArgs e) => SendRecording();

    private void OnVoiceCancelClicked(object sender, RoutedEventArgs e) => CancelVoice();

    private void SendRecording()
    {
        if (videoNote is not null)
        {
            _ = FinishVideoNoteAsync();
        }
        else
        {
            FinishVoice();
        }
    }

    private void FinishVoice()
    {
        if (recorder is not { } running)
        {
            return;
        }

        VoiceRecording? recording = running.Finish();
        EndVoiceUi();
        if (recording is null)
        {
            VoiceFailed?.Invoke(this, Loc.T("Слишком короткая запись."));
            return;
        }

        VoiceRecorded?.Invoke(this, recording);
    }

    private async Task FinishVideoNoteAsync()
    {
        if (await TakeVideoNoteAsync() is { } recording)
        {
            VideoNoteRecorded?.Invoke(this, recording);
        }
    }

    private async Task<VideoNoteRecording?> TakeVideoNoteAsync()
    {
        if (videoNote is not { } running)
        {
            return null;
        }

        videoNote = null;
        recordingTimer?.Stop();
        VideoNoteRecording? recording = await running.FinishAsync();
        EndVoiceUi();
        if (recording is null)
        {
            VoiceFailed?.Invoke(this, Loc.T("Слишком короткая запись."));
        }

        return recording;
    }

    /// A recording under way is thrown away: the conversation changed, it was not meant for this one.
    public void CancelVoice()
    {
        if (videoNoteStarting)
        {
            videoNoteCancelledWhileStarting = true;
            holding = false;
            LockPart.Visibility = Visibility.Collapsed;
            ShowRecording();
            return;
        }

        if (videoNote is null && recorder is null)
        {
            return;
        }

        videoNote?.Dispose();
        recorder?.Dispose();
        EndVoiceUi();
    }

    private void EndVoiceUi()
    {
        recorder = null;
        videoNote = null;
        holding = false;
        recordingTimer?.Stop();
        recordingTimer = null;
        ShowRecording();
        InputPart.Focus(FocusState.Programmatic);
    }

    // ---- test channel ----------------------------------------------------------------------------------

    /// The gesture's steps, as the pointer would make them.
    internal string HoldForUiTest(string what, bool video, double part)
    {
        switch (what)
        {
            case "begin" when !Recording:
                HoldBegin(video);
                break;
            case "up":
                HoldMoved(0, -LockReach * part);
                break;
            case "left":
                HoldMoved(-CancelReach * part, 0);
                break;
            case "release":
                HoldEnd();
                break;
            default:
                return "error: hold <begin [camera]|up part|left part|release>";
        }

        return $"holding={holding} recording={Recording} hint={RecordingHintPart.Text} lock={LockPart.Visibility} bin={RecordingCancelPart.Visibility} mic={MicPart.Visibility}";
    }

    /// The strip's buttons, as a person presses them; `tone` hands the host a recording made of a tone, for
    /// machines with no microphone.
    internal string VoiceForUiTest(string what, double seconds)
    {
        switch (what)
        {
            case "start":
                if (MicPart.Visibility != Visibility.Visible)
                {
                    return "error: no microphone button here";
                }

                StartVoice();
                return Recording ? "recording" : "not recording";
            case "cancel":
                CancelVoice();
                return "ok";
            case "send":
                FinishVoice();
                return "ok";
            case "state":
                return recorder is { } running
                    ? $"recording ms={running.ElapsedMs} packets={running.PacketCount} deaf={running.HearsNothing} hint={RecordingHintPart.Text}"
                    : $"idle mic={MicPart.Visibility} send={SendPart.Visibility}";
            case "tone":
                if (VoiceRecorder.ToneRecording(seconds) is not { } tone)
                {
                    return "error: no encoder";
                }

                VoiceRecorded?.Invoke(this, tone);
                return "ok";
            default:
                return "error: voice <start|cancel|send|state|tone seconds>";
        }
    }

    /// The circle's buttons, as a person presses them. `tone` hands the host a coloured recording; `check`
    /// closes a real one and has the core check it, and nothing is sent.
    internal async Task<string> VideoNoteForUiTestAsync(string what, double seconds)
    {
        switch (what)
        {
            case "start":
                if (CameraPart.Visibility != Visibility.Visible)
                {
                    return "error: no camera button here";
                }

                await StartVideoNoteAsync();
                return videoNote is not null ? "recording" : "not recording";
            case "cancel":
                CancelVoice();
                return "ok";
            case "send":
                await FinishVideoNoteAsync();
                return "ok";
            case "state":
                return videoNote is { } running
                    ? $"recording ms={running.ElapsedMs} bytes={running.BytesSoFar} first_frame={running.HasPreview}"
                    : $"idle camera={CameraPart.Visibility} live={VideoNoteStagePart.Visibility}";
            case "tone":
                VideoNoteRecorded?.Invoke(this, await VideoNoteRecorder.ToneAsync(seconds));
                return "ok";
            case "check":
                if (videoNote is null)
                {
                    return "error: not recording";
                }

                if (await TakeVideoNoteAsync() is not { } recording)
                {
                    return "error: nothing recorded";
                }

                string staged = Core.MediaFiles.StageVideoNote(recording.Video, recording.Preview);
                File.Delete(staged);
                return $"checked bytes={recording.Video.Length} first_frame_bytes={recording.Preview.Length}";
            default:
                return "error: circle <start|cancel|send|state|tone seconds|check>";
        }
    }
}
