using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Windowing;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// Remote-control sessions over standing remote access (docs/decisions/remote-access-for-contacts.md).
// A session is a call of its own kind — no microphone, no camera — and reuses the in-call screen
// control (docs/decisions/remote-screen-control.md) for the picture and the signed input.
//
// Controller: "Управлять компьютером" in the chat header and the contact card → the call panel shows
// the owner's screen; control starts by itself once the owner grants it, "Только смотреть" pauses it,
// "Во весь экран" takes the whole display.
// Owner: the core answers (unattended) or the banner asks; once approved, the primary monitor is
// shared without the system picker (consent was given with the grant) and input is allowed to this
// call; an always-on-top bar says who controls the computer, with "Остановить", for the whole session.
public sealed partial class MainWindow
{
    /// The controller chose "Только смотреть" in this session; control does not restart by itself.
    private bool remoteControlViewOnly;
    private string? remoteControlSessionCallId;
    private string? ownerShareStartedForCallId;
    private string? surfacedIncomingCallId;
    private RemoteControlBar? remoteControlBar;
    private bool callFullScreen;
    /// Owner: the session holds the display on; released when it ends.
    private OwnerDisplayMode? ownerDisplayMode;
    private bool ownerKeepsDisplayOn;
    private string? lastReportedSharerState;

    // --- controller: where a session starts -------------------------------------------------------

    private void OnStartCurrentChatRemoteControlClicked(object sender, RoutedEventArgs e)
    {
        ChooseRemoteComputer((Button)sender, currentChatHeaderSummary?.ContactCard?.Contact);
    }

    private void OnStartSelectedContactRemoteControlClicked(object sender, RoutedEventArgs e) =>
        ChooseRemoteComputer((Button)sender, selectedContactCard?.Contact);

    /// One computer lets us in: straight to it. Several: the button asks which.
    private void ChooseRemoteComputer(Button button, ContactSnapshot? contact)
    {
        if (contact is null)
        {
            return;
        }

        List<RemoteComputer> computers;
        try
        {
            computers = rustBridge.GetContactRemoteAccess(contact.ContactId).Received ?? [];
        }
        catch (Exception ex)
        {
            SetActionStatus(DescribeRemoteControlFailure(NormalizeUserError(ex), MainWindowPresentation.ContactTitle(contact)));
            return;
        }

        if (computers.Count < 2)
        {
            StartRemoteControlWith(contact, computers.FirstOrDefault()?.DeviceId);
            return;
        }

        var menu = new MenuFlyout();
        foreach (RemoteComputer computer in computers)
        {
            var item = new MenuFlyoutItem
            {
                Text = computer.Reachable ? computer.Name : Loc.F("{0} — не в сети", computer.Name),
                IsEnabled = computer.Reachable,
                Icon = new FontIcon { Glyph = "\uE7F4" },
            };
            item.Click += (_, _) => StartRemoteControlWith(contact, computer.DeviceId);
            menu.Items.Add(item);
        }

        menu.ShowAt(button);
    }

    private void StartRemoteControlWith(ContactSnapshot? contact, string? deviceId = null)
    {
        if (contact is null)
        {
            return;
        }

        string name = MainWindowPresentation.ContactTitle(contact);
        try
        {
            CallSummary call = rustBridge.RequestRemoteControl(contact.ContactId, deviceId);
            remoteControlViewOnly = false;
            ShowChatsSectionForDialog(call.DialogKey, contact.ContactId);
            RefreshCallInbox();
            SetActionStatus(Loc.F("Подключаемся к компьютеру «{0}»…", name));
        }
        catch (Exception ex)
        {
            SetActionStatus(DescribeRemoteControlFailure(NormalizeUserError(ex), name));
        }
    }

    /// What went wrong, in the user's terms — the core's reasons are for logs.
    internal static string DescribeRemoteControlFailure(string error, string name)
    {
        string text = error ?? string.Empty;
        if (text.Contains("no live path", StringComparison.OrdinalIgnoreCase) ||
            text.Contains("stopped answering", StringComparison.OrdinalIgnoreCase) ||
            text.Contains("no established session", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.F("Компьютер «{0}» сейчас не в сети. Попробуйте, когда он появится.", name);
        }

        if (text.Contains("already running", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.F("С «{0}» уже идёт звонок: попросите показать экран и разрешить управление прямо в звонке.", name);
        }

        if (text.Contains("has not allowed", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.F("«{0}» не разрешал управлять своим компьютером.", name);
        }

        if (text.Contains("another call", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Сначала завершите текущий звонок.");
        }

        return Loc.F("Не удалось подключиться к компьютеру «{0}»: {1}", name, text);
    }

    private readonly Dictionary<Button, int> remoteControlAffordanceRenders = [];

    /// The header / card button: shown only when this contact lets us control its computer, greyed
    /// with the reason while it is offline.
    private async void RenderRemoteControlAffordance(Button button, ContactSnapshot? contact)
    {
        // Off the UI thread: the chat header draws this on every refresh tick. The newest render of a
        // button wins, whichever read comes back first.
        int render = remoteControlAffordanceRenders.GetValueOrDefault(button) + 1;
        remoteControlAffordanceRenders[button] = render;

        List<RemoteComputer>? received = null;
        if (contact is not null)
        {
            try
            {
                received = await Task.Run(() => rustBridge.GetContactRemoteAccess(contact.ContactId).Received);
            }
            catch (Exception)
            {
                received = null; // profile not ready: hide; the next render retries
            }
        }

        if (remoteControlAffordanceRenders[button] != render)
        {
            return;
        }

        if (contact is null || received is not { Count: > 0 })
        {
            button.Visibility = Visibility.Collapsed;
            return;
        }

        bool online = received.Any(computer => computer.Reachable);
        string name = MainWindowPresentation.ContactTitle(contact);
        button.Visibility = Visibility.Visible;
        button.IsEnabled = online;
        ToolTipService.SetToolTip(button, online
            ? Loc.F("Управлять компьютером «{0}»", name)
            : Loc.F("Компьютер «{0}» не в сети", name));
    }

    private void RenderChatRemoteControlAffordance() =>
        RenderRemoteControlAffordance(StartCurrentChatRemoteControlButton, currentChatHeaderSummary?.ContactCard?.Contact);

    // --- both sides: follow the session state -------------------------------------------------------

    /// Called with every call-inbox refresh (next to the media sync): the owner's share and bar, the
    /// controller's automatic control, full screen leaving with the session.
    private void SyncRemoteControlSession()
    {
        CallSummary? call = currentCallInboxSnapshot?.CurrentCall;
        RemoteControlSession? session = call is not null && CallOverlayPresenter.IsLiveCallState(call) ? call.RemoteControl : null;

        if (session is null || call is null || call.CallId == hungUpCallId)
        {
            EndRemoteControlSessionUi();
            return;
        }

        if (!string.Equals(remoteControlSessionCallId, call.CallId, StringComparison.Ordinal))
        {
            StopOwnerCapture();
            remoteControlSessionCallId = call.CallId;
            remoteControlViewOnly = false;
        }

        if (session.IsOwner && session.IsApproved && CallOverlayPresenter.IsAnsweredCallState(call))
        {
            if (!ownerKeepsDisplayOn)
            {
                // Before the share: a sleeping display gives capture no frames at all.
                OwnerSessionPower.WakeDisplay();
                OwnerSessionPower.KeepDisplayOn(true);
                ownerKeepsDisplayOn = true;
            }

            EnsureOwnerSharesScreen(call);
            ShowRemoteControlBar(call);
            ReportOwnerSideState(call);
        }
        else
        {
            HideRemoteControlBar();
        }
    }

    private void StopOwnerCapture()
    {
        if (ownerShareStartedForCallId is null) return;
        ownerShareStartedForCallId = null;
        callVideoService.EndOwnerCapture();
        ReleaseOwnerDisplayMode();
    }

    private void EndRemoteControlSessionUi()
    {
        remoteControlSessionCallId = null;
        StopOwnerCapture();
        lastReportedSharerState = null;
        HideRemoteControlBar();
        if (ownerKeepsDisplayOn)
        {
            OwnerSessionPower.KeepDisplayOn(false);
            ownerKeepsDisplayOn = false;
        }
        if (callFullScreen)
        {
            SetCallFullScreen(false);
        }
    }

    // --- owner ---------------------------------------------------------------------------------------

    /// Approved session: share the primary monitor (no system picker — the grant was the consent) and
    /// let this call's peer control it. Once per session; media must be up first.
    private void EnsureOwnerSharesScreen(CallSummary call)
    {
        if (string.Equals(ownerShareStartedForCallId, call.CallId, StringComparison.Ordinal) ||
            !callVideoService.IsActiveForDialog(call.DialogKey))
        {
            return;
        }

        ownerShareStartedForCallId = call.CallId;
        _ = StartOwnerScreenShareAsync(call);
    }

    /// On the UI thread, as every other screen share starts: the capture item and the video service
    /// belong to it. It used to run on the thread pool — the owner's share then failed with
    /// RPC_E_WRONG_THREAD every time, while this side showed «вами управляют» and the controller
    /// waited for a screen that never came (stand 2026-10-15).
    private async Task StartOwnerScreenShareAsync(CallSummary call)
    {
        string? failure = null;
        try
        {
            if (!callVideoService.IsScreenSharing)
            {
                ownerDisplayMode ??= OwnerDisplayMode.TryAcquire(appDirectory);
                await callVideoService.StartScreenShareAsync(ScreenShareCaptureSource.CreateForPrimaryMonitor());
            }
        }
        catch (Exception ex)
        {
            failure = NormalizeUserError(ex);
        }

        if (ownerShareStartedForCallId != call.CallId) return;
        if (failure is not null || callVideoService.SharedMonitor is null)
        {
            callVideoService.EndOwnerCapture();
            ReleaseOwnerDisplayMode();
            AppTrace.Write("remote-control/owner", $"screen share failed: {failure ?? "no monitor"}");
            SetActionStatus(Loc.F("Не удалось показать экран для удалённого управления: {0}", failure ?? Loc.T("монитор недоступен")));
            return;
        }

        SetActionStatus(SetCallScreenControlGrant(true, call));
        RenderCurrentChatCallSummary();
    }

    private void ReleaseOwnerDisplayMode()
    {
        var mode = ownerDisplayMode;
        ownerDisplayMode = null;
        mode?.Dispose();
    }

    /// Tell the controller, on change only, what stands in the way of its input on this side.
    private void ReportOwnerSideState(CallSummary call)
    {
        // Only once input is actually granted — a report before that is dropped by the core, and a
        // dropped "locked" would never be repeated.
        bool granting;
        try
        {
            granting = rustBridge.GetCallScreenControlState().IGrant;
        }
        catch (Exception)
        {
            granting = false;
        }

        if (!granting)
        {
            return;
        }

        OwnerSessionPower.InputDesktopHolder desktop = OwnerSessionPower.InputDesktop();
        string state = desktop == OwnerSessionPower.InputDesktopHolder.LockScreen
            ? "locked"
            : desktop == OwnerSessionPower.InputDesktopHolder.SecurePrompt ? "secure_prompt"
            : callVideoService.ScreenShareHasNoPicture ? "no_picture"
            : OwnerSessionPower.ForegroundIsAboveUs() ? "admin_window"
            : screenControlInjector?.OwnerHandActive == true ? "owner_active"
            : screenControlInjector?.RecentlyKeptFromOmni == true ? "omni_protected" : "ready";
        if (string.Equals(state, lastReportedSharerState, StringComparison.Ordinal) ||
            callVideoService.SharedMonitor is null)
        {
            return;
        }

        try
        {
            rustBridge.ReportCallScreenControlState(call.CallId, state);
            lastReportedSharerState = state;
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("remote-control/owner", "report state", ex);
        }
    }

    /// Controller: the owner's side said why input may not land — say it over the screen.
    private void RenderRemoteControlNotice(CallSummary? call)
    {
        string? text = call?.RemoteControl is { IsController: true }
            ? DescribeSharerState(callScreenControlState.PeerState, MainWindowPresentation.BuildCallPartySummary(call.Participants))
            : null;
        // No picture yet: the identity card is what the user looks at, so the reason goes there in
        // place of "waiting for the screen" (the two used to contradict each other). Over a live
        // picture it is a pill on top.
        bool cardShown = CallIdentityPanel.Visibility == Visibility.Visible;
        if (text is not null && cardShown)
        {
            ChatCallStateTextBlock.Text = callScreenControlState.PeerState switch
            {
                "no_picture" => Loc.T("Нет картинки"),
                "locked" => Loc.T("Компьютер заблокирован"),
                "secure_prompt" => Loc.T("Ждёт подтверждения"),
                _ => ChatCallStateTextBlock.Text,
            };
            ChatCallDetailsTextBlock.Text = text;
            RemoteControlNoticeBorder.Visibility = Visibility.Collapsed;
            return;
        }

        RemoteControlNoticeText.Text = text ?? string.Empty;
        RemoteControlNoticeBorder.Visibility = text is null ? Visibility.Collapsed : Visibility.Visible;
    }

    internal static string? DescribeSharerState(string? sharerState, string name) => sharerState switch
    {
        "locked" => Loc.F("Компьютер «{0}» заблокирован — управлять можно после разблокировки.", name),
        "secure_prompt" => Loc.F("На компьютере «{0}» Windows спрашивает разрешение администратора — это окно видно и доступно только тому, кто рядом. Чтобы не застревать, запускайте нужное из Omni, открытого там от администратора.", name),
        "owner_active" => Loc.F("«{0}» сам пользуется мышью — ваш ввод подождёт, пока он не остановится.", name),
        "no_picture" => Loc.F("Экран компьютера «{0}» не отдаёт картинку — похоже, монитор выключен. Управлять вслепую нельзя.", name),
        "omni_protected" => Loc.F("Omni на компьютере «{0}» недоступен: у вас ограниченный доступ.", name),
        "admin_window" => Loc.F("На компьютере «{0}» впереди окно администратора — Windows не пропускает к нему ваш ввод. Закрыть его может только тот, кто рядом; чтобы не застревать, запускайте там Omni от администратора.", name),
        _ => null,
    };

    private void ShowRemoteControlBar(CallSummary call)
    {
        string name = MainWindowPresentation.BuildCallPartySummary(call.Participants);
        if (remoteControlBar is null)
        {
            remoteControlBar = new RemoteControlBar();
            remoteControlBar.StopRequested += OnRemoteControlBarStop;
        }

        remoteControlBar.Show(
            Loc.F("{0} управляет этим компьютером", name),
            Loc.T("Видит экран, слышит звук, буфер обмена общий"),
            call.CallId);
    }

    private void HideRemoteControlBar()
    {
        remoteControlBar?.Hide();
    }

    private void OnRemoteControlBarStop(string callId)
    {
        try
        {
            rustBridge.HangUpCall(callId);
            hungUpCallId = callId;
            if (ownerShareStartedForCallId == callId) StopOwnerCapture();
            SetActionStatus(Loc.T("Удалённое управление остановлено."));
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось остановить управление: {0}", NormalizeUserError(ex)));
        }

        RefreshCallInbox();
    }

    private void DisposeRemoteControlBar()
    {
        remoteControlBar?.Close();
        remoteControlBar = null;
    }

    /// A call (or a remote-control request) rings while the window is hidden in the background: bring
    /// it up once, so the owner can answer. Not on every refresh — that would steal focus forever.
    /// A remote-control request brings Omni's window itself: what is asked needs the whole banner. A
    /// ringing call has its own small window instead (MainWindow.Notifications.cs, UpdateCallSurfaces).
    private void SurfaceWindowForIncomingCall(CallSummary? incoming)
    {
        if (incoming?.RemoteControl is null)
        {
            surfacedIncomingCallId = null;
            return;
        }

        if (string.Equals(surfacedIncomingCallId, incoming.CallId, StringComparison.Ordinal))
        {
            return;
        }

        surfacedIncomingCallId = incoming.CallId;
        if (!AppWindow.IsVisible)
        {
            ShowFromBackground();
        }
    }

    // --- controller: in the session -----------------------------------------------------------------

    /// Approved and the owner's input grant has arrived: control starts by itself — the user asked
    /// for it by pressing "Управлять компьютером". "Только смотреть" stops it until pressed again.
    private void AutoStartRemoteControl(bool mayControl)
    {
        if (currentChatCallSummary?.RemoteControl is not { IsController: true, IsApproved: true } ||
            !mayControl || remoteControlViewOnly || screenControlViewer is not null)
        {
            return;
        }

        StartRemoteScreenControl(currentChatCallSummary.DialogKey, sharer: null, RemoteScreenControlSurface);
        SetActionStatus(Loc.T("Вы управляете компьютером. Мышь и клавиатура над экраном уходят ему; «Только смотреть» — пауза."));
    }

    private void OnToggleCallFullScreenClicked(object sender, RoutedEventArgs e) => SetCallFullScreen(!callFullScreen);

    private void SetCallFullScreen(bool on)
    {
        try
        {
            AppWindow.SetPresenter(on ? AppWindowPresenterKind.FullScreen : AppWindowPresenterKind.Default);
            callFullScreen = on;
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("remote-control/fullscreen", "set presenter", ex);
            callFullScreen = false;
        }

        ToggleCallFullScreenIcon.Glyph = ((char)(callFullScreen ? 0xE73F : 0xE740)).ToString();
        ToggleCallFullScreenText.Text = callFullScreen ? Loc.T("Выйти из полноэкранного") : Loc.T("Во весь экран");
        RemoteSessionFullScreenIcon.Glyph = ToggleCallFullScreenIcon.Glyph;
        string fullScreenName = callFullScreen ? Loc.T("Выйти из полноэкранного") : Loc.T("Во весь экран");
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(RemoteSessionFullScreenButton, fullScreenName);
        ToolTipService.SetToolTip(RemoteSessionFullScreenButton, fullScreenName);
    }
}
