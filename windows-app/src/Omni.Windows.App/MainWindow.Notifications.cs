using System;
using System.Collections.Generic;
using System.Linq;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Features.Notifications;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;

namespace Omni.Windows.App;

/// <summary>
/// Notifications (docs/decisions/notifications.md). Messages: the core wakes this side when one was
/// queued, having left out muted chats and what the settings turn off; here a Windows notification when
/// the window is not in front, Omni's sound, the taskbar flash. Calls: from the call state itself — the
/// incoming call's own window over the others while Omni is not in front, the ringtone while a call
/// rings at us, the tone while ours waits for an answer.
/// </summary>
public sealed partial class MainWindow
{
    private const uint NotificationWakeTimeoutMs = 30_000;
    /// <summary>Our own group call plays the waiting tone at most this long with nobody else in it.</summary>
    private const long GroupWaitingToneMs = 45_000;

    private Thread? notificationWakeThread;
    private NotificationSettingsRecord? notificationSettings;
    private IReadOnlyList<GroupCallNotice> lastGroupCalls = Array.Empty<GroupCallNotice>();
    private readonly HashSet<string> mutedGroupDialogs = new(StringComparer.Ordinal);
    private IncomingCallWindow? incomingCallWindow;
    // The last notifications as the test channel reads them (notify.log) and the trace writes them.
    private readonly Queue<string> notificationLog = new();

    private void LogNotification(NotificationRecord note, bool popup, string? sound)
    {
        string line = $"{DateTimeOffset.Now:HH:mm:ss}	message	{note.DialogKey}	title={note.Title}	mention={note.Mention}	popup={popup}	toasts={NotificationToasts.Available}	sound={sound ?? "-"}";
        AppTrace.Write("notify/show", line);
        notificationLog.Enqueue(line);
        while (notificationLog.Count > 30)
        {
            notificationLog.Dequeue();
        }
    }

    private string NotificationLogText() => string.Join(Environment.NewLine, notificationLog);

    private void StartNotificationWatcher()
    {
        if (notificationWakeThread is not null)
        {
            return;
        }

        NotificationToasts.Invoked += OnNotificationInvoked;
        NotificationToasts.Start();
        notificationWakeThread = new Thread(() =>
        {
            ulong revision = NativeMethods.omni_notifications_wait_change(0, 0);
            while (!shutdownStarted)
            {
                ulong next = NativeMethods.omni_notifications_wait_change(revision, NotificationWakeTimeoutMs);
                if (next == revision)
                {
                    continue;
                }

                revision = next;
                _ = DispatcherQueue.TryEnqueue(() =>
                {
                    if (!shutdownStarted)
                    {
                        TakeAndShowNotifications();
                    }
                });
            }
        })
        {
            IsBackground = true,
            Name = "omni-notification-wake",
        };
        notificationWakeThread.Start();
    }

    private void StopNotifications()
    {
        NotificationSounds.StopLoop();
        NotificationToasts.Stop();
        incomingCallWindow?.Close();
        incomingCallWindow = null;
    }

    /// <summary>The general settings as last read (the ringtones need them on every call change).</summary>
    private NotificationSettingsRecord? CurrentNotificationSettings()
    {
        if (notificationSettings is null && rustBridge.IsInitialized && windowState.Onboarding.ShellMode == AppShellMode.Authenticated)
        {
            try
            {
                notificationSettings = rustBridge.GetNotificationSettings();
            }
            catch (Exception ex)
            {
                AppTrace.Write("notify/settings", ex.Message);
            }
        }
        return notificationSettings;
    }

    private void TakeAndShowNotifications()
    {
        if (!rustBridge.IsInitialized || windowState.Onboarding.ShellMode != AppShellMode.Authenticated)
        {
            return;
        }

        List<NotificationRecord> notes;
        try
        {
            notes = rustBridge.TakeNotifications();
            notificationSettings = rustBridge.GetNotificationSettings();
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/take", ex.Message);
            return;
        }

        bool inFront = IsWindowInFront();
        string? onScreen = OnScreenChatDialogKey();
        bool soundPlayed = false;
        foreach (NotificationRecord note in notes)
        {
            if (note.LowDiskFreeBytes is ulong free)
            {
                // Once a day, and nothing in the window says it: shown over the window too.
                bool shown = notificationSettings?.Popups != false;
                if (shown)
                {
                    NotificationToasts.ShowLowDisk(free);
                }
                LogNotification(note, shown, sound: "low-disk");
                continue;
            }
            if (string.Equals(note.DialogKey, onScreen, StringComparison.Ordinal))
            {
                LogNotification(note, popup: false, sound: "open-chat");
                continue; // read as it arrives
            }
            bool popup = !inFront && notificationSettings?.Popups != false;
            if (popup)
            {
                NotificationToasts.ShowMessage(note, windowState.Onboarding.ActiveProfileId ?? string.Empty);
            }
            if (!inFront)
            {
                FlashTaskbar();
            }
            string? played = null;
            if (!soundPlayed && (!inFront || notificationSettings?.SoundWhenOpen != false))
            {
                // One sound for a batch: ten lines at once are one ding, not ten.
                NotificationSounds.Play(note.Sound);
                soundPlayed = true;
                played = note.Sound;
            }
            LogNotification(note, popup, played);
        }
    }

    /// <summary>
    /// Everything a call does outside the call screen, from its state; called on every call and
    /// group-call change and when the window comes to the front or leaves it.
    /// </summary>
    private void UpdateCallSurfaces()
    {
        NotificationSettingsRecord? settings = CurrentNotificationSettings();
        CallSummary? incoming = GetIncomingBannerCall();
        if (incoming?.RemoteControl is not null)
        {
            incoming = null; // a remote-control request brings the window itself (SurfaceWindowForIncomingCall)
        }
        CallSummary? current = currentCallInboxSnapshot?.CurrentCall;
        // A group call rings unless the group is muted; while we are in a call it does not ring at all.
        GroupCallNotice? groupRinging = current is null
            ? lastGroupCalls.FirstOrDefault(call => call.Ringing && !call.Joined && !mutedGroupDialogs.Contains(GroupDialogKey(call.GroupId)))
            : null;
        long now = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        GroupCallNotice? groupWaiting = lastGroupCalls.FirstOrDefault(call =>
            call.Joined && call.ParticipantCount <= 1 && now - call.StartedAtUnixMs < GroupWaitingToneMs);
        bool outgoingWaiting = current is not null && current.RemoteControl is null
            && current.State is "calling" or "ringing"
            && current.Direction.Equals("outgoing", StringComparison.OrdinalIgnoreCase);

        UpdateIncomingCallWindow(settings, incoming, groupRinging);

        if (settings is null || !settings.Sounds)
        {
            NotificationSounds.StopLoop();
        }
        else if (incoming is not null)
        {
            NotificationSounds.PlayLoop(settings.IncomingCallSound);
        }
        else if (groupRinging is not null)
        {
            NotificationSounds.PlayLoop(settings.GroupIncomingCallSound);
        }
        else if (outgoingWaiting)
        {
            NotificationSounds.PlayLoop(settings.OutgoingCallSound);
        }
        else if (groupWaiting is not null)
        {
            NotificationSounds.PlayLoop(settings.GroupOutgoingCallSound);
        }
        else
        {
            NotificationSounds.StopLoop();
        }
    }

    /// <summary>
    /// The incoming call's own window: while a call rings at us and Omni's window is not in front (and
    /// the setting «Звонки» is on). In front, the banner inside the window is enough.
    /// </summary>
    private void UpdateIncomingCallWindow(NotificationSettingsRecord? settings, CallSummary? incoming, GroupCallNotice? groupRinging)
    {
        bool wanted = (incoming is not null || groupRinging is not null) && settings?.Calls != false && !IsWindowInFront();
        if (!wanted)
        {
            incomingCallWindow?.Hide();
            return;
        }

        if (incomingCallWindow is null)
        {
            incomingCallWindow = new IncomingCallWindow();
            incomingCallWindow.Accepted += () => _ = AnswerFromCallWindowAsync(accept: true);
            incomingCallWindow.Declined += () => _ = AnswerFromCallWindowAsync(accept: false);
            incomingCallWindow.Opened += OpenFromCallWindow;
        }

        if (!incomingCallWindow.IsShown)
        {
            NotificationToasts.RemoveAllChats();
        }

        if (incoming is not null)
        {
            string caller = MainWindowPresentation.BuildCallPartySummary(incoming.Participants);
            ChatThreadListItem? row = chatThreadItems.FirstOrDefault(item => item.DialogKey == incoming.DialogKey);
            incomingCallWindow.Show(
                incoming.CallId,
                caller,
                Loc.T("Входящий звонок"),
                Loc.T("Принять"),
                row?.AvatarText ?? MainWindowPresentation.BuildAvatarText(caller),
                row?.AvatarImage,
                row?.AvatarBrush);
        }
        else if (groupRinging is not null)
        {
            ChatThreadListItem? row = chatThreadItems.FirstOrDefault(item => item.DialogKey == GroupDialogKey(groupRinging.GroupId));
            incomingCallWindow.Show(
                "group:" + groupRinging.CallId,
                groupRinging.GroupName,
                string.IsNullOrWhiteSpace(groupRinging.StartedByName) ? Loc.T("Звонок в группе") : Loc.F("{0} звонит в группу", groupRinging.StartedByName),
                Loc.T("Присоединиться"),
                row?.AvatarText ?? MainWindowPresentation.BuildAvatarText(groupRinging.GroupName),
                row?.AvatarImage,
                row?.AvatarBrush);
        }
    }

    /// <summary>«Принять» / «Присоединиться» / «Отклонить» in the call window.</summary>
    private async Task AnswerFromCallWindowAsync(bool accept)
    {
        string? key = incomingCallWindow?.ShownKey;
        incomingCallWindow?.Hide();
        if (key is null || shutdownStarted)
        {
            return;
        }

        try
        {
            if (key.StartsWith("group:", StringComparison.Ordinal))
            {
                GroupCallNotice? call = lastGroupCalls.FirstOrDefault(c => "group:" + c.CallId == key);
                if (call is null)
                {
                    return;
                }
                ringingGroupId = call.GroupId;
                if (accept)
                {
                    ShowFromBackground();
                    OnGroupCallRingJoinClicked(this, new RoutedEventArgs());
                }
                else
                {
                    DismissRingingGroupCall();
                }
            }
            else if (GetIncomingBannerCall()?.CallId == key)
            {
                if (accept)
                {
                    ShowFromBackground();
                    await AcceptIncomingCallAsync(micMuted: false);
                }
                else
                {
                    OnDeclineIncomingCallClicked(this, new RoutedEventArgs());
                }
            }
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/call-window", ex.Message);
        }
        UpdateCallSurfaces();
    }

    /// <summary>A press on the call window's name: Omni comes up on the chat, the call still rings.</summary>
    private void OpenFromCallWindow()
    {
        string? key = incomingCallWindow?.ShownKey;
        ShowFromBackground();
        if (key is null)
        {
            return;
        }
        string? dialogKey = key.StartsWith("group:", StringComparison.Ordinal)
            ? lastGroupCalls.FirstOrDefault(c => "group:" + c.CallId == key) is { } call ? GroupDialogKey(call.GroupId) : null
            : GetIncomingBannerCall()?.DialogKey;
        if (dialogKey is not null)
        {
            OpenChatFromNotification(dialogKey);
        }
    }

    /// <summary>Right click on a chat: its notifications, as in Telegram.</summary>
    private void OnChatRowRightTapped(object sender, Microsoft.UI.Xaml.Input.RightTappedRoutedEventArgs e)
    {
        if ((e.OriginalSource as FrameworkElement)?.DataContext is not ChatThreadListItem { IsGroupInvite: false } row)
        {
            return;
        }
        e.Handled = true;
        ShowChatNotificationMenu(row.DialogKey, (FrameworkElement)e.OriginalSource, e.GetPosition((FrameworkElement)e.OriginalSource));
    }

    internal void ShowChatNotificationMenu(string dialogKey, FrameworkElement target, global::Windows.Foundation.Point? at = null)
    {
        Microsoft.UI.Xaml.Controls.MenuFlyout menu = new();
        ChatNotificationMenu.Fill(menu.Items, rustBridge, dialogKey, () => RefreshChatsList(force: true),
            why => SetActionStatus(Loc.F("Не удалось сохранить настройку: {0}", why)));
        if (menu.Items.Count == 0)
        {
            return;
        }
        if (at is { } point)
        {
            menu.ShowAt(target, new Microsoft.UI.Xaml.Controls.Primitives.FlyoutShowOptions { Position = point });
        }
        else
        {
            menu.ShowAt(target);
        }
    }

    private static string GroupDialogKey(string groupId) => "group:" + groupId;

    private void OnNotificationInvoked(IDictionary<string, string> arguments, IDictionary<string, string> input)
    {
        string action = arguments.TryGetValue("action", out string? a) ? a : "open";
        string dialogKey = arguments.TryGetValue("dialog", out string? d) ? d : string.Empty;
        string? profileId = arguments.TryGetValue("profile", out string? p) ? p : null;
        string reply = input.TryGetValue("reply", out string? r) ? r.Trim() : string.Empty;
        _ = DispatcherQueue.TryEnqueue(() =>
        {
            // Of a profile left since: its chats are not this one's, and an answer would go out under another name.
            if (profileId is not null && profileId != (windowState.Onboarding.ActiveProfileId ?? string.Empty))
            {
                ShowFromBackground();
                return;
            }
            _ = HandleNotificationActionAsync(action, dialogKey, reply);
        });
    }

    private async Task HandleNotificationActionAsync(string action, string dialogKey, string reply)
    {
        if (shutdownStarted || !rustBridge.IsInitialized)
        {
            return;
        }

        try
        {
            switch (action)
            {
                case "reply" when reply.Length > 0:
                    // Sent from the notification; the window stays where it is.
                    if (dialogKey.StartsWith("group:", StringComparison.Ordinal))
                    {
                        string groupId = dialogKey["group:".Length..];
                        await Task.Run(() => rustBridge.SendGroupText(groupId, reply));
                    }
                    else
                    {
                        await Task.Run(() => rustBridge.SendText(dialogKey, reply));
                    }
                    WakeChatRefresh();
                    break;
                case "storage":
                    ShowFromBackground();
                    AuthenticatedNavigationView.SelectedItem = SettingsNavigationItem;
                    SettingsSectionHost.ShowSection("storage");
                    break;
                default:
                    ShowFromBackground();
                    OpenChatFromNotification(dialogKey);
                    break;
            }
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/action", $"{action}: {ex.Message}");
            if (action == "reply")
            {
                ReturnUnsentReply(dialogKey, reply, NormalizeUserError(ex));
                return;
            }
            SetActionStatus(Loc.F("Не удалось: {0}", NormalizeUserError(ex)));
        }
    }

    /// <summary>An answer typed in a notification did not go. The window may be hidden and the notification is
    /// gone: a new one says so, and the text waits in the chat's field.</summary>
    private void ReturnUnsentReply(string dialogKey, string reply, string why)
    {
        if (dialogKey.StartsWith("group:", StringComparison.Ordinal))
        {
            GroupConversation.ReturnText(dialogKey["group:".Length..], reply);
        }
        else
        {
            MessageInputTextBox.Text = chatTexts.Returned(dialogKey, reply, MessageInputTextBox.Text);
        }
        if (!NotificationToasts.ShowReplyFailed(dialogKey, windowState.Onboarding.ActiveProfileId ?? string.Empty, why))
        {
            ShowFromBackground();
            OpenChatFromNotification(dialogKey);
            SetActionStatus(Loc.F("Ответ не отправлен: {0}", why));
        }
    }

    private void OpenChatFromNotification(string dialogKey)
    {
        if (string.IsNullOrEmpty(dialogKey))
        {
            return;
        }
        ShowChatsSection();
        RefreshChatsList(force: true, selectDialogKey: dialogKey);
        ChatThreadListItem? row = chatThreadItems.FirstOrDefault(item => item.DialogKey == dialogKey);
        if (row is { IsGroup: true })
        {
            OpenGroupRow(row);
        }
        else
        {
            ShowChatsSectionForDialog(dialogKey, row?.ContactId);
        }
    }

    /// <summary>The taskbar button blinks until the window comes to the front.</summary>
    private void FlashTaskbar()
    {
        if (!AppWindow.IsVisible)
        {
            return;
        }
        FlashWindowInfo info = new()
        {
            Size = (uint)Marshal.SizeOf<FlashWindowInfo>(),
            Window = WindowHandle,
            Flags = FlashTray | FlashUntilForeground,
        };
        _ = FlashWindowEx(ref info);
    }

    private const uint FlashTray = 0x2;
    private const uint FlashUntilForeground = 0xC;

    [StructLayout(LayoutKind.Sequential)]
    private struct FlashWindowInfo
    {
        public uint Size;
        public nint Window;
        public uint Flags;
        public uint Count;
        public uint Timeout;
    }

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool FlashWindowEx(ref FlashWindowInfo info);
}
