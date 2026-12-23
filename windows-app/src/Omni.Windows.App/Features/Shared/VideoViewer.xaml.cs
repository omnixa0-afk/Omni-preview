using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;
using Windows.Media.Core;
using Windows.Media.Playback;
using Windows.System;
using Windows.System.Display;

namespace Omni.Windows.App.Features.Shared;

/// <summary>What the viewer plays, and how it asks about it.</summary>
/// <param name="MessageId">The message the video is in.</param>
/// <param name="Caption">Whose it is and when it came.</param>
/// <param name="MimeType">The file's type, for the player to choose a reader by.</param>
/// <param name="OpenAsync">Starts the download if there is none and opens the file.</param>
/// <param name="Now">The file's record as it is now: how the download goes, whether it is here.</param>
internal sealed record VideoToShow(
    string MessageId,
    string Caption,
    string MimeType,
    Func<Task<ChatMediaStream>> OpenAsync,
    Func<AttachmentRecord?> Now);

/// <summary>
/// A video of the chat on the whole window (docs/decisions/media-messages.md §7). It starts as soon as
/// its first bytes are here and follows a jump while the rest downloads; closing it leaves the download
/// running.
/// </summary>
public sealed partial class VideoViewer : UserControl
{
    private static readonly TimeSpan Jump = TimeSpan.FromSeconds(5);
    private static readonly TimeSpan BarsShownFor = TimeSpan.FromSeconds(3);
    private static readonly double[] Speeds = [0.5, 1, 1.25, 1.5, 2];

    // Kept from one video to the next while the app runs.
    private static double volume = 1;
    private static bool muted;

    private readonly Microsoft.UI.Dispatching.DispatcherQueueTimer tick;
    private VideoToShow? shown;
    private ChatMediaStream? stream;
    private MediaPlayer? player;
    private DisplayRequest? awake;
    private DateTime movedAt;
    private bool fullScreen;
    private bool failed;
    private TimeSpan length;
    private TimeSpan? goingTo;
    private bool placeHeld;
    private bool playAfterHold;
    private bool placing;

    public VideoViewer()
    {
        InitializeComponent();
        tick = DispatcherQueue.CreateTimer();
        tick.Interval = TimeSpan.FromMilliseconds(500);
        tick.Tick += (_, _) => Refresh();
        foreach (double speed in Speeds)
        {
            RadioMenuFlyoutItem item = new() { Text = SpeedText(speed), IsChecked = speed == 1, GroupName = "speed" };
            item.Click += (_, _) => SetSpeed(speed);
            SpeedMenu.Items.Add(item);
        }

        // The slider handles the pointer itself: its presses are heard only this way.
        PlacePart.AddHandler(PointerPressedEvent, new PointerEventHandler((_, _) => HoldPlace()), handledEventsToo: true);
        PlacePart.AddHandler(PointerCaptureLostEvent, new PointerEventHandler((_, _) => LetPlaceGo()), handledEventsToo: true);
        VolumePart.Value = volume * 100;
        ShowVolume();
        Key(VirtualKey.Escape, () =>
        {
            if (fullScreen)
            {
                SetFullScreen(false);
            }
            else
            {
                Close();
            }
        });
        Key(VirtualKey.F11, () => SetFullScreen(!fullScreen));
        Key(VirtualKey.Space, TogglePlay);
        Key(VirtualKey.Left, () => JumpBy(-Jump));
        Key(VirtualKey.Right, () => JumpBy(Jump));
        Key(VirtualKey.Up, () => VolumePart.Value += 5);
        Key(VirtualKey.Down, () => VolumePart.Value -= 5);
        Key(VirtualKey.M, () => SetMuted(!muted));
    }

    /// <summary>«Сохранить как…» of the message's file.</summary>
    internal event Action<string, AttachmentRecord>? SaveRequested;

    /// <summary>The message's file in the program Windows opens such files with.</summary>
    internal event Action<AttachmentRecord>? OpenElsewhereRequested;

    /// <summary>The window over the whole screen, or back.</summary>
    internal event Action<bool>? FullScreenRequested;

    internal bool IsOpen => Visibility == Visibility.Visible;

    /// <summary>What it is at (the test channel asks).</summary>
    internal string Describe()
        => player is { PlaybackSession: var session }
            ? $"state={session.PlaybackState} at={session.Position.TotalSeconds:0.0} of={session.NaturalDuration.TotalSeconds:0.0} picture={session.NaturalVideoWidth}x{session.NaturalVideoHeight} failed={failed} status={StatusPart.Text}"
            : $"state=None failed={failed} status={StatusPart.Text}";

    internal void SeekTo(TimeSpan position)
    {
        if (player?.PlaybackSession is not { } session || length <= TimeSpan.Zero)
        {
            return;
        }

        TimeSpan to = position < TimeSpan.Zero ? TimeSpan.Zero : position > length ? length : position;
        // The bar stands where the person put it until the player gets there.
        goingTo = to;
        ShowPlace(to);
        session.Position = to;
    }

    internal async void Show(VideoToShow video)
    {
        Close();
        VoicePlayer.Stop();
        VideoNotePlayer.Stop();
        shown = video;
        CaptionPart.Text = video.Caption;
        SetName(FullScreenPart, Loc.T("Во весь экран"));
        ShowPlayState();
        FailedPart.Visibility = Visibility.Collapsed;
        WaitPart.IsActive = true;
        ShowBars();
        Visibility = Visibility.Visible;
        Focus(FocusState.Programmatic);
        tick.Start();
        Refresh();
        try
        {
            ChatMediaStream opened = await video.OpenAsync();
            if (!ReferenceEquals(shown, video))
            {
                opened.Close();
                return;
            }

            stream = opened;
            Play(opened, video.MimeType);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("video/open", video.MessageId, ex);
            if (ReferenceEquals(shown, video))
            {
                Fail(Loc.T("Не удалось загрузить видео."), canOpenElsewhere: false);
            }
        }
    }

    private void Play(ChatMediaStream from, string mimeType)
    {
        MediaPlayer next = new() { AudioCategory = MediaPlayerAudioCategory.Movie };
        next.Volume = volume;
        next.IsMuted = muted;
        next.MediaOpened += (_, _) => OnUi(next, () =>
        {
            length = next.PlaybackSession.NaturalDuration;
            PlacePart.Maximum = Math.Max(0.1, length.TotalSeconds);
            PlacePart.IsEnabled = length > TimeSpan.Zero;
            WaitPart.IsActive = false;
        });
        next.MediaFailed += (_, error) => OnUi(next, () =>
        {
            AppTrace.Write("video/player", $"failed: {error.Error} {error.ErrorMessage} lost={from.IsLost}");
            if (from.IsLost)
            {
                Fail(Loc.T("Не удалось загрузить видео."), canOpenElsewhere: false);
            }
            else
            {
                Fail(Loc.T("Windows не может показать это видео."), canOpenElsewhere: true);
            }
        });
        next.PlaybackSession.SeekCompleted += (_, _) => OnUi(next, () => goingTo = null);
        next.PlaybackSession.PlaybackStateChanged += (session, _) => OnUi(next, () =>
        {
            KeepAwake(session.PlaybackState == MediaPlaybackState.Playing);
            ShowPlayState();
        });
        player = next;
        PlayerPart.SetMediaPlayer(next);
        next.Source = MediaSource.CreateFromStream(from, mimeType);
        next.Play();
        Microsoft.UI.Xaml.Media.CompositionTarget.Rendering += OnFrame;
    }

    // The bar follows the video by the screen's frames, not by the player's own rare word.
    private void OnFrame(object? sender, object e)
    {
        if (!placeHeld && goingTo is null && player?.PlaybackSession is { } session)
        {
            ShowPlace(session.Position);
        }
    }

    private void ShowPlace(TimeSpan at)
    {
        placing = true;
        PlacePart.Value = at.TotalSeconds;
        placing = false;
        ShowTime(at);
    }

    private void ShowTime(TimeSpan at)
    {
        string text = $"{MainWindowPresentation.FormatVoiceTime((int)at.TotalMilliseconds)} / {MainWindowPresentation.FormatVoiceTime((int)length.TotalMilliseconds)}";
        if (TimePart.Text != text)
        {
            TimePart.Text = text;
        }
    }

    private void OnPlaceChanged(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        if (placing)
        {
            return;
        }

        TimeSpan to = TimeSpan.FromSeconds(e.NewValue);
        if (!placeHeld)
        {
            SeekTo(to); // By the keyboard.
            return;
        }

        ShowTime(to);
        // The picture follows the hand when the file is here; else only the last place is fetched.
        if (goingTo is null && Here is not null && player?.PlaybackSession is { } session)
        {
            goingTo = to;
            session.Position = to;
        }
    }

    private void HoldPlace()
    {
        placeHeld = true;
        playAfterHold = player?.PlaybackSession.PlaybackState is MediaPlaybackState.Playing or MediaPlaybackState.Buffering;
        player?.Pause();
    }

    private void LetPlaceGo()
    {
        if (!placeHeld)
        {
            return;
        }

        placeHeld = false;
        SeekTo(TimeSpan.FromSeconds(PlacePart.Value));
        if (playAfterHold)
        {
            player?.Play();
        }
    }

    private bool IsPaused => player?.PlaybackSession.PlaybackState is not { } state || state is MediaPlaybackState.Paused or MediaPlaybackState.None;

    private void ShowPlayState()
    {
        bool paused = IsPaused && !(placeHeld && playAfterHold);
        PlayIconPart.Glyph = paused ? "\uE768" : "\uE769";
        SetName(PlayPart, paused ? Loc.T("Воспроизвести") : Loc.T("Пауза"));
        if (paused)
        {
            ShowBars();
        }
    }

    private void SetSpeed(double speed)
    {
        SpeedPart.Content = SpeedText(speed);
        if (player?.PlaybackSession is { } session)
        {
            session.PlaybackRate = speed;
        }
    }

    private static string SpeedText(double speed) => $"{speed:0.##}×";

    private void SetMuted(bool on)
    {
        muted = on;
        if (player is { } active)
        {
            active.IsMuted = on;
        }

        ShowVolume();
        ShowBars();
    }

    private void OnVolumeChanged(object sender, Microsoft.UI.Xaml.Controls.Primitives.RangeBaseValueChangedEventArgs e)
    {
        volume = e.NewValue / 100;
        if (player is { } active)
        {
            active.Volume = volume;
        }

        SetMuted(volume == 0);
    }

    private void ShowVolume()
    {
        MuteIconPart.Glyph = muted ? "\uE74F" : "\uE767";
        SetName(MutePart, muted ? Loc.T("Включить звук") : Loc.T("Выключить звук"));
    }

    private static void SetName(FrameworkElement part, string name)
    {
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(part, name);
        ToolTipService.SetToolTip(part, name);
    }

    private void OnUi(MediaPlayer of, Action act)
        => DispatcherQueue.TryEnqueue(() =>
        {
            if (ReferenceEquals(player, of))
            {
                act();
            }
        });

    private void Fail(string text, bool canOpenElsewhere)
    {
        failed = true;
        WaitPart.IsActive = false;
        FailedTextPart.Text = text;
        FailedOpenPart.Visibility = canOpenElsewhere && Here is not null ? Visibility.Visible : Visibility.Collapsed;
        FailedPart.Visibility = Visibility.Visible;
        ShowBars();
    }

    internal void Close()
    {
        if (!IsOpen)
        {
            return;
        }

        tick.Stop();
        Microsoft.UI.Xaml.Media.CompositionTarget.Rendering -= OnFrame;
        placeHeld = false;
        goingTo = null;
        length = TimeSpan.Zero;
        PlacePart.IsEnabled = false;
        ShowPlace(TimeSpan.Zero);
        SpeedPart.Content = SpeedText(1);
        foreach (RadioMenuFlyoutItem item in SpeedMenu.Items.OfType<RadioMenuFlyoutItem>())
        {
            item.IsChecked = item.Text == SpeedText(1);
        }

        SetFullScreen(false);
        KeepAwake(false);
        Visibility = Visibility.Collapsed;
        shown = null;
        failed = false;
        MediaPlayer? stopping = player;
        player = null;
        PlayerPart.SetMediaPlayer(null);
        // Before the player goes: a read of it that waits for bytes ends now.
        stream?.Close();
        stream = null;
        if (stopping is not null)
        {
            stopping.Source = null;
            stopping.Dispose();
        }
    }

    private void Refresh()
    {
        if (shown is not { } video)
        {
            return;
        }

        string status = video.Now() is { } attachment ? MainWindowPresentation.BuildAttachmentStatusText(attachment, isOutgoing: false) : string.Empty;
        StatusPart.Text = status;
        StatusPart.Visibility = status.Length > 0 ? Visibility.Visible : Visibility.Collapsed;
        MediaPlaybackState? state = player?.PlaybackSession.PlaybackState;
        WaitPart.IsActive = !failed && (state is null or MediaPlaybackState.Opening or MediaPlaybackState.Buffering);
        if (state == MediaPlaybackState.Playing && !failed && !placeHeld && !SpeedMenu.IsOpen && DateTime.UtcNow - movedAt > BarsShownFor)
        {
            TopPart.Visibility = BarPart.Visibility = Visibility.Collapsed;
        }
    }

    private void ShowBars()
    {
        movedAt = DateTime.UtcNow;
        TopPart.Visibility = Visibility.Visible;
        BarPart.Visibility = failed ? Visibility.Collapsed : Visibility.Visible;
    }

    private void TogglePlay()
    {
        if (player is not { } active)
        {
            return;
        }

        if (IsPaused)
        {
            // At the end: from the start.
            if (length > TimeSpan.Zero && length - active.PlaybackSession.Position < TimeSpan.FromMilliseconds(200))
            {
                SeekTo(TimeSpan.Zero);
            }

            active.Play();
        }
        else
        {
            active.Pause();
        }
    }

    private void JumpBy(TimeSpan by)
    {
        if (player?.PlaybackSession is { } session)
        {
            SeekTo((goingTo ?? session.Position) + by);
            ShowBars();
        }
    }

    private void KeepAwake(bool on)
    {
        if (on == awake is not null)
        {
            return;
        }

        try
        {
            if (on)
            {
                DisplayRequest request = new();
                request.RequestActive();
                awake = request;
            }
            else
            {
                awake!.RequestRelease();
                awake = null;
            }
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("video/awake", on ? "keep the screen on" : "let it sleep", ex);
            awake = null;
        }
    }

    private void SetFullScreen(bool on)
    {
        if (on == fullScreen)
        {
            return;
        }

        fullScreen = on;
        FullScreenIconPart.Glyph = on ? "\uE73F" : "\uE740";
        SetName(FullScreenPart, on ? Loc.T("Выйти из полноэкранного") : Loc.T("Во весь экран"));
        FullScreenRequested?.Invoke(on);
    }

    private void Key(VirtualKey key, Action act)
    {
        KeyboardAccelerator accelerator = new() { Key = key };
        accelerator.Invoked += (_, args) =>
        {
            if (IsOpen)
            {
                act();
                args.Handled = true;
            }
        };
        KeyboardAccelerators.Add(accelerator);
    }

    /// The file's record once the whole file is on this machine.
    private AttachmentRecord? Here => shown?.Now() is { LocalCopyPath.Length: > 0 } attachment ? attachment : null;

    // Both need the whole file.
    private void OnMenuOpening(object sender, object e) => SaveItem.IsEnabled = OpenElsewhereItem.IsEnabled = Here is not null;

    private void OnPointerMoved(object sender, PointerRoutedEventArgs e) => ShowBars();

    private void OnPlayerTapped(object sender, TappedRoutedEventArgs e) => TogglePlay();

    // Its first tap has paused or played already: take that back.
    private void OnPlayerDoubleTapped(object sender, DoubleTappedRoutedEventArgs e)
    {
        TogglePlay();
        SetFullScreen(!fullScreen);
    }

    private void OnPlayClicked(object sender, RoutedEventArgs e) => TogglePlay();

    private void OnMuteClicked(object sender, RoutedEventArgs e) => SetMuted(!muted);

    private void OnFullScreenClicked(object sender, RoutedEventArgs e) => SetFullScreen(!fullScreen);

    private void OnCloseClicked(object sender, RoutedEventArgs e) => Close();

    private void OnSaveClicked(object sender, RoutedEventArgs e)
    {
        if (shown is { } video && Here is { } attachment)
        {
            SaveRequested?.Invoke(video.MessageId, attachment);
        }
    }

    private void OnOpenElsewhereClicked(object sender, RoutedEventArgs e)
    {
        if (Here is { } attachment)
        {
            player?.Pause();
            OpenElsewhereRequested?.Invoke(attachment);
        }
    }
}
