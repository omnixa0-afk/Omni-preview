using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media;

namespace Omni.Windows.App.Features.Calls;

// Full-window call surface. Hosted in MainWindow's root grid (on top of the
// authenticated shell) and toggled via CallOverlayRoot.Visibility from
// MainWindow.Calls.cs. Element x:Names are resolved by MainWindow through
// ResolveSectionElement, and button Click handlers are wired in
// MainWindow.SectionEvents.cs. The only logic here is the view's own: over live
// video the top bar and the control bar step aside while the mouse rests, and the
// self-preview can be dragged anywhere inside the call surface.
public sealed partial class CallOverlayControl : UserControl
{
    // How long the bars stay with the mouse at rest over the picture, and once it has left the window.
    private static readonly TimeSpan ChromeIdle = TimeSpan.FromSeconds(2.5);
    private static readonly TimeSpan ChromeLeft = TimeSpan.FromSeconds(0.6);
    // Windows reports "moves" of a mouse nobody touches (a layout change under it, a shaking desk).
    private const double RealMove = 3;
    // After a press that sent the bars away, the hand on the mouse must not bring them straight back.
    private const double MoveAfterDismiss = 24;
    private static readonly SolidColorBrush PlateBrush = new(global::Windows.UI.Color.FromArgb(0xC4, 0x14, 0x18, 0x20));
    private readonly DispatcherTimer chromeIdleTimer = new();
    private bool chromeAutoHide;
    private bool pointerOverControls;
    private global::Windows.Foundation.Point? chromePointer;
    private bool chromeDismissed;
    private readonly TranslateTransform pipOffset = new();
    private global::Windows.Foundation.Point? pipDragStart;
    private (double X, double Y) pipOffsetAtDragStart;
    // The session handle's place along the top edge, kept for the next session of this run.
    private static double remoteSessionDockX;
    private double? dockDragStartX;
    private double dockOffsetAtDragStart;

    public CallOverlayControl()
    {
        InitializeComponent();
        chromeIdleTimer.Tick += (_, _) =>
        {
            chromeIdleTimer.Stop();
            if (chromeAutoHide && !pointerOverControls)
            {
                HideChrome();
            }
        };
        CallOverlayRoot.PointerMoved += OnChromePointerMoved;
        CallOverlayRoot.PointerPressed += OnPicturePressed;
        CallOverlayRoot.PointerExited += (_, _) => HideChromeIn(ChromeLeft);
        CallOverlayRoot.PreviewKeyDown += (_, _) => ShowChrome();
        foreach (Border plate in new[] { CallTopPlate, CallControlPlate })
        {
            plate.PointerEntered += (_, _) =>
            {
                pointerOverControls = true;
                ShowChrome();
            };
            plate.PointerExited += (_, _) =>
            {
                pointerOverControls = false;
                HideChromeIn(ChromeIdle);
            };
            // A press beside a button is not a press on the picture.
            plate.PointerPressed += (_, e) => e.Handled = true;
        }

        // Remote-control session handle: opens the panel, slides along the top edge by its grip; a
        // press anywhere else on the call surface folds the panel back.
        RemoteSessionExpandButton.Click += (_, _) => SetRemoteSessionPanelOpen(RemoteSessionPanel.Visibility != Visibility.Visible);
        RemoteSessionGrip.PointerPressed += OnDockGripPressed;
        RemoteSessionGrip.PointerMoved += OnDockGripMoved;
        RemoteSessionGrip.PointerReleased += OnDockGripReleased;
        RemoteSessionGrip.PointerCaptureLost += (_, _) => dockDragStartX = null;
        CallOverlayRoot.AddHandler(PointerPressedEvent, new PointerEventHandler(OnSurfacePressedForDock), handledEventsToo: true);
        CallOverlayRoot.SizeChanged += (_, _) => KeepDockInside();
        RemoteSessionDockOffset.X = remoteSessionDockX;

        // The other computer's sound: one press on the handle switches it off and on, the wheel over it
        // or the panel's slider sets how loud it is.
        RemoteSessionSoundButton.Click += (_, _) => ToggleRemoteSound();
        RemoteSessionPanelSoundButton.Click += (_, _) => ToggleRemoteSound();
        RemoteSessionSoundButton.PointerWheelChanged += OnSoundWheel;
        RemoteSessionVolumeSlider.PointerWheelChanged += OnSoundWheel;
        RemoteSessionVolumeSlider.ValueChanged += (_, e) =>
        {
            if (!renderingRemoteSound)
            {
                ChangeRemoteSound(e.NewValue / 100, muted: e.NewValue <= 0);
            }
        };
        RenderRemoteSound();

        // The self-preview is dragged with the mouse (or a finger) and stays where it is dropped,
        // kept inside the call surface when the window shrinks.
        LocalCallVideoPip.RenderTransform = pipOffset;
        LocalCallVideoPip.PointerPressed += OnPipPointerPressed;
        LocalCallVideoPip.PointerMoved += OnPipPointerMoved;
        LocalCallVideoPip.PointerReleased += OnPipPointerReleased;
        LocalCallVideoPip.PointerCaptureLost += (_, _) => pipDragStart = null;
        LocalCallVideoPip.SizeChanged += (_, _) => KeepPipInside();
        if (LocalCallVideoPip.Parent is FrameworkElement surface)
        {
            surface.SizeChanged += (_, _) => KeepPipInside();
        }
    }

    private void OnPipPointerPressed(object sender, PointerRoutedEventArgs e)
    {
        if (LocalCallVideoPip.Parent is not UIElement surface)
        {
            return;
        }

        pipDragStart = e.GetCurrentPoint(surface).Position;
        pipOffsetAtDragStart = (pipOffset.X, pipOffset.Y);
        LocalCallVideoPip.CapturePointer(e.Pointer);
        e.Handled = true;
    }

    private void OnPipPointerMoved(object sender, PointerRoutedEventArgs e)
    {
        if (pipDragStart is not { } start || LocalCallVideoPip.Parent is not UIElement surface)
        {
            return;
        }

        global::Windows.Foundation.Point now = e.GetCurrentPoint(surface).Position;
        pipOffset.X = pipOffsetAtDragStart.X + now.X - start.X;
        pipOffset.Y = pipOffsetAtDragStart.Y + now.Y - start.Y;
        KeepPipInside();
        e.Handled = true;
    }

    private void OnPipPointerReleased(object sender, PointerRoutedEventArgs e)
    {
        pipDragStart = null;
        LocalCallVideoPip.ReleasePointerCapture(e.Pointer);
        e.Handled = true;
    }

    /// Clamp the dragged offset so the whole preview stays on the call surface.
    private void KeepPipInside()
    {
        if (LocalCallVideoPip.Parent is not FrameworkElement surface ||
            surface.ActualWidth <= 0 || LocalCallVideoPip.ActualWidth <= 0)
        {
            return;
        }

        // Where the preview sits with no offset (its docked corner).
        global::Windows.Foundation.Point placed = LocalCallVideoPip
            .TransformToVisual(surface)
            .TransformPoint(new global::Windows.Foundation.Point(-pipOffset.X, -pipOffset.Y));
        double maxLeft = Math.Max(0, surface.ActualWidth - LocalCallVideoPip.ActualWidth);
        double maxTop = Math.Max(0, surface.ActualHeight - LocalCallVideoPip.ActualHeight);
        pipOffset.X = Math.Clamp(placed.X + pipOffset.X, 0, maxLeft) - placed.X;
        pipOffset.Y = Math.Clamp(placed.Y + pipOffset.Y, 0, maxTop) - placed.Y;
    }

    /// <summary>
    /// The controller of a remote-control session watches the other computer's screen: the bars
    /// that cover its top and bottom give way to the handle at the top (docs/decisions/remote-control-v2.md §2).
    /// </summary>
    internal void SetRemoteSessionMode(bool compact)
    {
        CallChrome.Visibility = compact ? Visibility.Collapsed : Visibility.Visible;
        if (compact == (RemoteSessionDock.Visibility == Visibility.Visible))
        {
            return;
        }

        RemoteSessionDock.Visibility = compact ? Visibility.Visible : Visibility.Collapsed;
        SetRemoteSessionPanelOpen(false);
    }

    internal bool RemoteSessionHandleShown => RemoteSessionDock.Visibility == Visibility.Visible;

    internal bool RemoteSessionPanelOpen => RemoteSessionPanel.Visibility == Visibility.Visible;

    internal void SetRemoteSessionPanelOpen(bool open)
    {
        RemoteSessionPanel.Visibility = open ? Visibility.Visible : Visibility.Collapsed;
        // The notice stands where the panel opens and would show through it.
        RemoteControlNoticeBorder.Opacity = open ? 0 : 1;
        RemoteSessionExpandIcon.Glyph = open ? "\uE70E" : "\uE70D";
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(
            RemoteSessionExpandButton, open ? Loc.T("Скрыть панель сеанса") : Loc.T("Панель сеанса"));
    }

    internal ShareSoundButtons ShareSound => CallShareSoundButtons;

    private double remoteVolume = 1;
    private bool remoteSoundMuted;
    private bool renderingRemoteSound;

    /// The volume to play the other computer at now (0 while switched off), and the volume to keep.
    internal event Action<double, double>? RemoteSoundChanged;

    internal void InitializeRemoteVolume(double volume)
    {
        remoteVolume = double.IsFinite(volume) ? Math.Clamp(volume, 0.01, 1) : 1;
        RenderRemoteSound();
    }

    private void ToggleRemoteSound() => ChangeRemoteSound(remoteVolume, !remoteSoundMuted);

    private void OnSoundWheel(object sender, PointerRoutedEventArgs e)
    {
        double step = e.GetCurrentPoint(this).Properties.MouseWheelDelta / 120.0 * 0.05;
        double volume = (remoteSoundMuted ? 0 : remoteVolume) + step;
        ChangeRemoteSound(volume, muted: volume < 0.01);
        e.Handled = true; // not to the other computer
    }

    private void ChangeRemoteSound(double volume, bool muted)
    {
        // Turned down to nothing is "off": switching it on again brings back what was heard before.
        if (!muted)
        {
            remoteVolume = Math.Clamp(volume, 0.01, 1);
        }

        remoteSoundMuted = muted;
        RenderRemoteSound();
        RemoteSoundChanged?.Invoke(muted ? 0 : remoteVolume, remoteVolume);
    }

    private void RenderRemoteSound()
    {
        renderingRemoteSound = true;
        int percent = remoteSoundMuted ? 0 : (int)Math.Round(remoteVolume * 100);
        RemoteSessionVolumeSlider.Value = percent;
        renderingRemoteSound = false;
        RemoteSessionVolumeText.Text = $"{percent} %";
        string glyph = percent == 0 ? "\uE74F" : percent < 34 ? "\uE993" : percent < 67 ? "\uE994" : "\uE995";
        RemoteSessionSoundIcon.Glyph = glyph;
        RemoteSessionPanelSoundIcon.Glyph = glyph;
        string name = remoteSoundMuted ? Loc.T("Включить звук компьютера") : Loc.T("Выключить звук компьютера");
        foreach (Button button in new[] { RemoteSessionSoundButton, RemoteSessionPanelSoundButton })
        {
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(button, name);
            ToolTipService.SetToolTip(button, name);
        }
    }

    private void OnSurfacePressedForDock(object sender, PointerRoutedEventArgs e)
    {
        if (RemoteSessionPanel.Visibility != Visibility.Visible || e.OriginalSource is not DependencyObject source)
        {
            return;
        }

        for (DependencyObject? node = source; node is not null; node = VisualTreeHelper.GetParent(node))
        {
            if (ReferenceEquals(node, RemoteSessionDock))
            {
                return;
            }
        }

        SetRemoteSessionPanelOpen(false);
    }

    private void OnDockGripPressed(object sender, PointerRoutedEventArgs e)
    {
        dockDragStartX = e.GetCurrentPoint(CallOverlayRoot).Position.X;
        dockOffsetAtDragStart = RemoteSessionDockOffset.X;
        RemoteSessionGrip.CapturePointer(e.Pointer);
        e.Handled = true;
    }

    private void OnDockGripMoved(object sender, PointerRoutedEventArgs e)
    {
        if (dockDragStartX is not { } start)
        {
            return;
        }

        RemoteSessionDockOffset.X = dockOffsetAtDragStart + e.GetCurrentPoint(CallOverlayRoot).Position.X - start;
        KeepDockInside();
        e.Handled = true;
    }

    private void OnDockGripReleased(object sender, PointerRoutedEventArgs e)
    {
        dockDragStartX = null;
        RemoteSessionGrip.ReleasePointerCapture(e.Pointer);
        e.Handled = true;
    }

    /// The handle stays on the top edge, whole, however narrow the window gets.
    private void KeepDockInside()
    {
        double room = Math.Max(0, (CallOverlayRoot.ActualWidth - RemoteSessionHandle.ActualWidth) / 2);
        RemoteSessionDockOffset.X = Math.Clamp(RemoteSessionDockOffset.X, -room, room);
        remoteSessionDockX = RemoteSessionDockOffset.X;
    }

    /// <summary>
    /// Over a live picture the bars get plates, dark in both themes, and step aside; on the face card
    /// (audio, ringing) they simply stay.
    /// </summary>
    internal void SetChromeAutoHide(bool autoHide)
    {
        if (autoHide == chromeAutoHide)
        {
            return;
        }

        chromeAutoHide = autoHide;
        CallChrome.RequestedTheme = autoHide ? ElementTheme.Dark : ElementTheme.Default;
        CallTopPlate.Background = autoHide ? PlateBrush : null;
        CallTopPlate.Padding = autoHide ? new Thickness(6, 6, 20, 6) : default;
        CallControlPlate.Background = autoHide ? PlateBrush : null;
        ShowChrome();
    }

    private void OnChromePointerMoved(object sender, PointerRoutedEventArgs e)
    {
        global::Windows.Foundation.Point now = e.GetCurrentPoint(CallOverlayRoot).Position;
        double needed = chromeDismissed ? MoveAfterDismiss : RealMove;
        if (chromePointer is { } before && Math.Abs(now.X - before.X) < needed && Math.Abs(now.Y - before.Y) < needed)
        {
            return;
        }

        chromePointer = now;
        ShowChrome();
    }

    /// A press on the picture puts the bars away at once, or brings them back.
    private void OnPicturePressed(object sender, PointerRoutedEventArgs e)
    {
        chromePointer = e.GetCurrentPoint(CallOverlayRoot).Position;
        if (chromeAutoHide && CallChrome.IsHitTestVisible)
        {
            HideChrome();
            chromeDismissed = true;
        }
        else
        {
            ShowChrome();
        }
    }

    private void ShowChrome()
    {
        chromeDismissed = false;
        CallChrome.Opacity = 1;
        CallChrome.IsHitTestVisible = true;
        HideChromeIn(ChromeIdle);
    }

    /// Out of sight is out of reach: a press where a button was must not hang up.
    private void HideChrome()
    {
        chromeIdleTimer.Stop();
        CallChrome.Opacity = 0;
        CallChrome.IsHitTestVisible = false;
    }

    private void HideChromeIn(TimeSpan rest)
    {
        chromeIdleTimer.Stop();
        if (chromeAutoHide && !pointerOverControls && CallChrome.IsHitTestVisible)
        {
            chromeIdleTimer.Interval = rest;
            chromeIdleTimer.Start();
        }
    }
}
