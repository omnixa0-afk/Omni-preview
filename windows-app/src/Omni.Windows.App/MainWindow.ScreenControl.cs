using System;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Input;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;

namespace Omni.Windows.App;

// Remote screen control (docs/decisions/remote-screen-control.md) — the shell's wiring. Sharer: the
// hand button grants the peer control of the monitor we share, and the injector applies what the
// core verified. Viewer: the "Управлять" toggle turns the peer's video into an input surface;
// pointer, buttons, wheel and keys go to the core, which signs and sends them.
public sealed partial class MainWindow
{
    private ScreenControlInjector? screenControlInjector;
    private ScreenControlViewer? screenControlViewer;
    private SessionClipboard? sessionClipboard;
    // The cursor apart from the picture while control is granted 1:1 (docs/decisions/remote-cursor.md):
    // the sharer's sender, the controller's view.
    private ScreenCursorSender? screenCursorSender;
    private RemoteCursorView? remoteCursorView;

    /// The shared clipboard of a 1:1 session with control granted either way (remote-control-v2.md §3).
    private SessionClipboard SessionClipboard
    {
        get
        {
            if (sessionClipboard is null)
            {
                sessionClipboard = new SessionClipboard(rustBridge, DispatcherQueue, () => callVideoService.SharedMonitor);
                sessionClipboard.Notice += ShowSessionClipboardNotice;
            }

            return sessionClipboard;
        }
    }

    private DispatcherQueueTimer? sessionFilesNoticeTimer;

    /// A word of the session's clipboard: in the status line, and over the peer's screen — while
    /// we control, the status line is not on screen (stand 2026-12-10: the progress of a folder
    /// going out was never seen). The pill goes 6 s after the last word; progress keeps it up.
    private void ShowSessionClipboardNotice(string text)
    {
        SetActionStatus(text);
        SessionFilesNoticeText.Text = text;
        SessionFilesNoticeBorder.Visibility = Visibility.Visible;
        if (sessionFilesNoticeTimer is null)
        {
            sessionFilesNoticeTimer = DispatcherQueue.CreateTimer();
            sessionFilesNoticeTimer.Interval = TimeSpan.FromSeconds(6);
            sessionFilesNoticeTimer.IsRepeating = false;
            sessionFilesNoticeTimer.Tick += (_, _) => SessionFilesNoticeBorder.Visibility = Visibility.Collapsed;
        }

        sessionFilesNoticeTimer.Stop();
        sessionFilesNoticeTimer.Start();
    }

    /// The element whose area IS the sharer's screen while we control (pointer → 0..1 across it).
    private FrameworkElement? screenControlSurface;
    private bool screenControlKeyboardHooked;
    private ControlKeyboardCapture? screenControlKeyboard;
    private CallScreenControlState callScreenControlState = new(false, false);

    private ScreenControlInjector ScreenControlInjector =>
        screenControlInjector ??= new ScreenControlInjector(() => callVideoService.SharedMonitor, RemoteInputIsLimited);

    /// Remote input here is limited unless this is a session the owner raised to full: control
    /// granted in a call, 1:1 or group, is always limited (docs/decisions/remote-control-v2.md §1).
    /// Read on the core's mesh thread: the call snapshot is a plain reference.
    private bool RemoteInputIsLimited() =>
        currentCallInboxSnapshot?.CurrentCall?.RemoteControl is not { IsOwner: true, IsFull: true };

    /// The core hands verified input to our injector; installed before anything is granted.
    private void InstallScreenControlSink() =>
        rustBridge.SetScreenControlSink(ScreenControlInjector.SinkPointer, IntPtr.Zero);

    // --- 1:1, sharer ---------------------------------------------------------------------------

    private void OnToggleCurrentCallScreenControlClicked(object sender, RoutedEventArgs e) =>
        SetActionStatus(SetCallScreenControlGrant(!callScreenControlState.IGrant));

    /// Grant or withdraw control of the screen we share in the current 1:1 call. Returns the status
    /// line for the user (or the test channel).
    private string SetCallScreenControlGrant(bool grant, CallSummary? forCall = null)
    {
        // A remote-control session grants for ITS call, whichever chat is open on the owner's side.
        CallSummary? call = forCall ?? currentChatCallSummary;
        if (call is null || call.State != "active")
        {
            return Loc.T("Управление экраном доступно только во время звонка.");
        }

        if (grant && callVideoService.SharedMonitor is null)
        {
            return Loc.T("Управлять можно только всем экраном: покажите экран целиком, а не окно.");
        }

        try
        {
            if (grant)
            {
                InstallScreenControlSink();
            }

            rustBridge.SetCallScreenControl(call.CallId, grant);
            if (!grant)
            {
                screenControlInjector?.ReleaseAll();
            }

            RefreshCallScreenControlState();
            return grant ? Loc.T("Собеседник может управлять вашим экраном.") : Loc.T("Управление экраном отключено.");
        }
        catch (Exception ex)
        {
            return Loc.F("Не удалось изменить управление экраном: {0}", NormalizeUserError(ex));
        }
    }

    /// Read the 1:1 grant state and bring the buttons in line with it. A grant outlives nothing: if we
    /// stopped sharing the monitor (or switched to a window), it is withdrawn here.
    private void RefreshCallScreenControlState()
    {
        // The grant belongs to the profile's one live call, not to the chat that happens to be open:
        // an unattended session runs with no chat open on the owner's side, and reading the open
        // chat's call there turned the shared clipboard and file drops off while input still worked.
        // Only the buttons below live in the call's own chat.
        CallSummary? call = currentCallInboxSnapshot?.CurrentCall;
        bool live = call is not null && call.State == "active" && callVideoService.IsActiveForDialog(call.DialogKey);
        bool shownHere = live && string.Equals(currentChatCallSummary?.CallId, call!.CallId, StringComparison.Ordinal);
        try
        {
            callScreenControlState = live ? rustBridge.GetCallScreenControlState() : new(false, false);
        }
        catch (Exception)
        {
            callScreenControlState = new(false, false);
        }

        if (callScreenControlState.IGrant && callVideoService.SharedMonitor is null && call is not null)
        {
            try
            {
                rustBridge.SetCallScreenControl(call.CallId, false);
            }
            catch (Exception)
            {
                // The call is going away; the core drops the grant with it.
            }

            screenControlInjector?.ReleaseAll();
            callScreenControlState = callScreenControlState with { IGrant = false };
        }

        ToggleCurrentCallScreenControlButton.Visibility =
            shownHere && callVideoService.SharedMonitor is not null ? Visibility.Visible : Visibility.Collapsed;
        ToggleCurrentCallScreenControlButton.IsOn = callScreenControlState.IGrant;
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(
            ToggleCurrentCallScreenControlButton,
            callScreenControlState.IGrant ? Loc.T("Запретить управление экраном") : Loc.T("Разрешить управление экраном"));

        bool mayControl = shownHere && callScreenControlState.PeerGrantsMe && callVideoService.HasRemoteVideo;
        ToggleRemoteScreenControlButton.Visibility = mayControl ? Visibility.Visible : Visibility.Collapsed;
        if (!mayControl && screenControlViewer is { Sharer: null })
        {
            StopRemoteScreenControl();
        }

        AutoStartRemoteControl(mayControl);
        RenderRemoteControlNotice(currentChatCallSummary);
        bool controlling1to1 = screenControlViewer is { Sharer: null };
        bool inSession = currentChatCallSummary?.RemoteControl is { IsController: true };
        ToggleRemoteScreenControlText.Text = controlling1to1
            ? (inSession ? Loc.T("Только смотреть") : Loc.T("Перестать управлять"))
            : Loc.T("Управлять");
        RemoteSessionControlText.Text = controlling1to1 ? Loc.T("Только смотреть") : Loc.T("Управлять");
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(RemoteSessionControlButton, RemoteSessionControlText.Text);
        RemoteSessionControlButton.Visibility = ToggleRemoteScreenControlButton.Visibility;
        RemoteScreenControlSurface.Visibility = controlling1to1 ? Visibility.Visible : Visibility.Collapsed;
        // The peer's grant alone is its word: ours is letting it in, controlling, or a session we asked for.
        SessionClipboard.SetActive(live && (callScreenControlState.IGrant ||
            (callScreenControlState.IControl && (controlling1to1 || inSession))));
        SyncScreenCursor(live && callScreenControlState.IGrant && callVideoService.SharedMonitor is not null,
            live && callScreenControlState.PeerGrantsMe);
    }

    /// Sharer: while we let the peer control our monitor, the cursor leaves the picture and goes to the
    /// core apart. Controller: while the peer lets us, its cursor comes from the core and is drawn here.
    private void SyncScreenCursor(bool sharing, bool controlled)
    {
        if (sharing && screenCursorSender is null)
        {
            var sender = new ScreenCursorSender(rustBridge, () => callVideoService.SharedMonitor);
            screenCursorSender = sender;
            bool apart = callVideoService.SetCursorApart(sender.OnShape, sender.OnPosition);
            AppTrace.Write("screen-control/cursor", $"sharer: cursor apart={apart}");
        }
        else if (!sharing && screenCursorSender is { } sender)
        {
            screenCursorSender = null;
            callVideoService.SetCursorApart(null, null); // the cursor is drawn into the picture again
            sender.Stop();
        }

        if (controlled && remoteCursorView is null)
        {
            try
            {
                var view = new RemoteCursorView(
                    WinRT.Interop.WindowNative.GetWindowHandle(this),
                    DispatcherQueue,
                    RemoteScreenControlSurface,
                    RemoteOwnerCursorImage,
                    RemotePictureSize);
                rustBridge.SetScreenCursorSink(view.SinkPointer, IntPtr.Zero);
                remoteCursorView = view;
            }
            catch (Exception ex)
            {
                AppTrace.Write("screen-control/cursor", $"controller: cursor view not started: {ex.Message}");
            }
        }
        else if (!controlled && remoteCursorView is { } view)
        {
            remoteCursorView = null;
            try
            {
                rustBridge.SetScreenCursorSink(IntPtr.Zero, IntPtr.Zero);
            }
            catch (Exception ex)
            {
                AppTrace.Write("screen-control/cursor", $"controller: cursor sink not removed: {ex.Message}");
            }

            view.Dispose();
        }
    }

    /// The size of the peer's picture as shown: what the GPU renderer last presented, or the Image's bitmap.
    private (int Width, int Height)? RemotePictureSize() =>
        callVideoService.RemotePresentedSize
        ?? (RemoteCallVideoImage.Source is Microsoft.UI.Xaml.Media.Imaging.BitmapSource { PixelWidth: > 0, PixelHeight: > 0 } bitmap
            ? (bitmap.PixelWidth, bitmap.PixelHeight)
            : null);

    // --- viewer ----------------------------------------------------------------------------------

    private void OnToggleRemoteScreenControlClicked(object sender, RoutedEventArgs e)
    {
        if (screenControlViewer is not null)
        {
            StopRemoteScreenControl();
            remoteControlViewOnly = true; // in a session: stay watching until asked to control again
        }
        else if (currentChatCallSummary is { } call && callScreenControlState.PeerGrantsMe)
        {
            StartRemoteScreenControl(call.DialogKey, sharer: null, RemoteScreenControlSurface);
            remoteControlViewOnly = false;
        }

        RefreshCallScreenControlState();
    }

    private void StartRemoteScreenControl(string dialogKey, string? sharer, FrameworkElement surface)
    {
        StopRemoteScreenControl();
        screenControlViewer = new ScreenControlViewer(rustBridge, dialogKey, sharer);
        if (sharer is null)
        {
            screenControlViewer.PasteMustWait = SessionClipboard.PasteMustWait;
        }
        screenControlSurface = surface;
        HookScreenControlKeyboard();
        screenControlKeyboard = ControlKeyboardCapture.Start(WinRT.Interop.WindowNative.GetWindowHandle(this), screenControlViewer);
        SetActionStatus(Loc.T("Вы управляете экраном собеседника. Клавиатура и мышь над видео уходят ему."));
    }

    private void StopRemoteScreenControl()
    {
        screenControlKeyboard?.Dispose(); // first: its held keys' releases go through the viewer
        screenControlKeyboard = null;
        screenControlViewer?.Dispose();
        screenControlViewer = null;
        screenControlSurface = null;
    }

    private readonly System.Runtime.CompilerServices.ConditionalWeakTable<FrameworkElement, object> wiredScreenControlSurfaces = new();

    private void WireRemoteScreenControlSurface(FrameworkElement surface)
    {
        if (wiredScreenControlSurfaces.TryGetValue(surface, out _))
        {
            return; // a tile Image comes back here on every start; one set of handlers is enough
        }

        wiredScreenControlSurfaces.Add(surface, new object());
        surface.PointerMoved += OnScreenControlPointer;
        surface.PointerPressed += OnScreenControlPointer;
        surface.PointerReleased += OnScreenControlPointer;
        surface.PointerWheelChanged += OnScreenControlWheel;
    }

    /// Files dragged over the peer's screen while we control it 1:1: they go to the folder under the
    /// drop point on the peer's side (docs/decisions/session-files.md).
    private void WireRemoteScreenDrop(FrameworkElement surface)
    {
        surface.AllowDrop = true;
        string? lastRefusal = null; // DragOver fires many times a second: trace a refusal once
        surface.DragOver += (_, e) =>
        {
            bool controlling = screenControlViewer is { Sharer: null };
            bool clipboardOn = SessionClipboard.Active;
            bool files = e.DataView.Contains(global::Windows.ApplicationModel.DataTransfer.StandardDataFormats.StorageItems);
            bool takes = controlling && clipboardOn && files;
            string? refusal = takes ? null : $"controlling={controlling} clipboard={clipboardOn} files={files}";
            if (refusal is not null && refusal != lastRefusal)
            {
                Core.AppTrace.Write("session-clipboard", $"drop/refused {refusal}");
            }
            lastRefusal = refusal;
            e.AcceptedOperation = takes
                ? global::Windows.ApplicationModel.DataTransfer.DataPackageOperation.Copy
                : global::Windows.ApplicationModel.DataTransfer.DataPackageOperation.None;
            if (takes)
            {
                // Only the copy glyph and the caption: the file's own thumbnail, which Windows draws
                // at its full size, covered the peer's screen exactly where the file is aimed.
                e.DragUIOverride.IsContentVisible = false;
                e.DragUIOverride.Caption = Loc.T("Положить собеседнику");
            }
        };
        surface.Drop += async (_, e) =>
        {
            if (screenControlViewer is not { Sharer: null }
                || !e.DataView.Contains(global::Windows.ApplicationModel.DataTransfer.StandardDataFormats.StorageItems))
            {
                return;
            }

            global::Windows.Foundation.Point position = e.GetPosition(surface);
            (int Width, int Height)? picture = callVideoService.RemotePresentedSize;
            if (MapToSharedScreen(surface, position, picture) is not { } at)
            {
                return;
            }

            var deferral = e.GetDeferral();
            try
            {
                IReadOnlyList<global::Windows.Storage.IStorageItem> items = await e.DataView.GetStorageItemsAsync();
                string[] paths = [.. items.Select(item => item.Path).Where(path => !string.IsNullOrEmpty(path))];
                ushort[] point = [ToUnit(at.X), ToUnit(at.Y)];
                SessionClipboard.SendDrop(paths, point);
            }
            finally
            {
                deferral.Complete();
            }
        };
    }

    /// 0..1 across the shared screen → 0..65535, clamped.
    internal static ushort ToUnit(double value) => (ushort)Math.Round(Math.Clamp(value, 0, 1) * 65535);

    private void OnScreenControlPointer(object sender, PointerRoutedEventArgs e)
    {
        if (screenControlViewer is not { } viewer || !ReferenceEquals(sender, screenControlSurface) || sender is not FrameworkElement surface)
        {
            return;
        }

        PointerPoint point = e.GetCurrentPoint(surface);
        // 1:1: what the GPU renderer last presented, or — on the software fallback — the Image's bitmap.
        (int Width, int Height)? picture = RemotePictureSize();
        if (MapToSharedScreen(surface, point.Position, picture) is { } at)
        {
            viewer.PointerAt(at.X, at.Y);
        }

        if (ButtonOf(point.Properties.PointerUpdateKind) is { } change)
        {
            if (change.Down)
            {
                surface.CapturePointer(e.Pointer);
            }

            viewer.Button(change.Button, change.Down);
        }

        e.Handled = true;
    }

    private void OnScreenControlWheel(object sender, PointerRoutedEventArgs e)
    {
        if (screenControlViewer is not { } viewer || !ReferenceEquals(sender, screenControlSurface) || sender is not FrameworkElement surface)
        {
            return;
        }

        PointerPointProperties properties = e.GetCurrentPoint(surface).Properties;
        short delta = (short)Math.Clamp(properties.MouseWheelDelta, short.MinValue, short.MaxValue);
        if (properties.IsHorizontalMouseWheel)
        {
            viewer.Wheel(delta, 0);
        }
        else
        {
            viewer.Wheel(0, delta);
        }

        e.Handled = true;
    }

    /// Where `position` falls on the sharer's screen, 0..1 on each axis. Both the 1:1 swapchain and a
    /// group screen tile show the picture whole, centred, with bars (FitViewport in
    /// d3d11_video_renderer.h; `Stretch.Uniform` on the tile), so it is the picture's own rectangle
    /// inside the surface that maps. The picture's size: the tile's bitmap, or for 1:1 what the
    /// native renderer last presented (`swapchainPicture`). Unknown — no mapping.
    private static (double X, double Y)? MapToSharedScreen(
        FrameworkElement surface,
        global::Windows.Foundation.Point position,
        (int Width, int Height)? swapchainPicture)
    {
        (int Width, int Height)? picture = surface is Image { Source: Microsoft.UI.Xaml.Media.Imaging.BitmapSource { PixelWidth: > 0, PixelHeight: > 0 } source }
            ? (source.PixelWidth, source.PixelHeight)
            : swapchainPicture;
        return picture is { } size ? FitPoint(surface.ActualWidth, surface.ActualHeight, size.Width, size.Height, position.X, position.Y) : null;
    }

    /// `(x, y)` on a `width`×`height` surface showing a `pictureWidth`×`pictureHeight` picture fitted
    /// whole and centred → 0..1 across the picture (outside it, beyond 0..1; the viewer clamps).
    internal static (double X, double Y)? FitPoint(double width, double height, int pictureWidth, int pictureHeight, double x, double y)
    {
        if (width <= 0 || height <= 0 || pictureWidth <= 0 || pictureHeight <= 0)
        {
            return null;
        }

        double scale = Math.Min(width / pictureWidth, height / pictureHeight);
        double shownWidth = pictureWidth * scale;
        double shownHeight = pictureHeight * scale;
        return ((x - (width - shownWidth) / 2) / shownWidth, (y - (height - shownHeight) / 2) / shownHeight);
    }

    private static (string Button, bool Down)? ButtonOf(PointerUpdateKind kind) => kind switch
    {
        PointerUpdateKind.LeftButtonPressed => ("left", true),
        PointerUpdateKind.LeftButtonReleased => ("left", false),
        PointerUpdateKind.RightButtonPressed => ("right", true),
        PointerUpdateKind.RightButtonReleased => ("right", false),
        PointerUpdateKind.MiddleButtonPressed => ("middle", true),
        PointerUpdateKind.MiddleButtonReleased => ("middle", false),
        PointerUpdateKind.XButton1Pressed => ("x1", true),
        PointerUpdateKind.XButton1Released => ("x1", false),
        PointerUpdateKind.XButton2Pressed => ("x2", true),
        PointerUpdateKind.XButton2Released => ("x2", false),
        _ => null,
    };

    /// While we control, every key goes to the sharer: through ControlKeyboardCapture, which takes the
    /// system's own keys too (Win, Alt+Tab). Only if the system refused its hook do keys come here
    /// (tunnelling handler on the window root, so no focused control eats them first) — then without
    /// Win and Alt+Tab, which never reach an app.
    private void HookScreenControlKeyboard()
    {
        if (screenControlKeyboardHooked || Content is not UIElement root)
        {
            return;
        }

        root.PreviewKeyDown += (_, e) => ForwardScreenControlKey(e, down: true);
        root.PreviewKeyUp += (_, e) => ForwardScreenControlKey(e, down: false);
        screenControlKeyboardHooked = true;
    }

    private void ForwardScreenControlKey(KeyRoutedEventArgs e, bool down)
    {
        if (screenControlViewer is not { } viewer || screenControlKeyboard is not null)
        {
            return;
        }

        viewer.Key((ushort)e.OriginalKey, (ushort)e.KeyStatus.ScanCode, e.KeyStatus.IsExtendedKey, down);
        e.Handled = true;
    }
}
