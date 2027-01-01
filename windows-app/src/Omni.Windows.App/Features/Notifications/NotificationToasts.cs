using System;
using System.Collections.Generic;
using Microsoft.Windows.AppNotifications;
using Microsoft.Windows.AppNotifications.Builder;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Notifications;

/// <summary>
/// Windows notifications of messages in the corner of the screen (docs/decisions/notifications.md).
/// Silent: the shell plays Omni's own sound. A chat's newer message replaces its older one (one tag per
/// chat). Calls are not here: a ringing call has its own window (IncomingCallWindow). Unavailable —
/// sounds and the taskbar flash still work.
/// </summary>
internal static class NotificationToasts
{
    internal static bool Available { get; private set; }

    /// <summary>At most this many chats' notifications at once; the oldest goes (Telegram keeps three).</summary>
    private const int MaxChatsShown = 3;
    /// <summary>A message notification leaves the notification centre after this long, so they don't pile up.</summary>
    private static readonly TimeSpan MessageLifetime = TimeSpan.FromHours(1);

    // The chats with a notification up, oldest first. UI thread.
    private static readonly List<string> shownChats = new();

    /// <summary>A notification or one of its buttons was pressed: its arguments and what was typed.
    /// Raised on a Windows thread.</summary>
    internal static event Action<IDictionary<string, string>, IDictionary<string, string>>? Invoked;

    internal static void Start()
    {
        if (Available)
        {
            return;
        }
        try
        {
            AppNotificationManager.Default.NotificationInvoked += (_, args) => Invoked?.Invoke(args.Arguments, args.UserInput);
            AppNotificationManager.Default.Register();
            Available = true;
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/toast", $"unavailable: {ex.GetType().Name} {ex.Message}");
        }
    }

    /// <summary>On exit: take ours down, so a click after it does not start Omni.</summary>
    internal static void Stop()
    {
        if (!Available)
        {
            return;
        }
        Available = false;
        try
        {
            _ = AppNotificationManager.Default.RemoveAllAsync();
            AppNotificationManager.Default.Unregister();
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/toast", $"unregister failed: {ex.Message}");
        }
    }

    /// <summary>`profileId`: whose message it is; an answer from it goes out only as that profile.</summary>
    internal static void ShowMessage(NotificationRecord note, string profileId)
    {
        string body = note.Text is null ? Loc.T("Новое сообщение") : Loc.Core(note.Text);
        if (note.Sender is { Length: > 0 } sender)
        {
            body = $"{sender}: {body}";
        }
        if (note.Mention)
        {
            body = Loc.F("Вас упомянули. {0}", body);
        }
        AppNotificationBuilder builder = new AppNotificationBuilder()
            .AddArgument("action", "open")
            .AddArgument("dialog", note.DialogKey)
            .AddArgument("profile", profileId)
            .AddText(Loc.Core(note.Title))
            .AddText(body)
            .AddTextBox("reply", Loc.T("Ответить…"), string.Empty)
            .AddButton(new AppNotificationButton(Loc.T("Отправить"))
                .AddArgument("action", "reply")
                .AddArgument("dialog", note.DialogKey)
                .AddArgument("profile", profileId)
                .SetInputId("reply"))
            .SetTag(ChatTag(note.DialogKey))
            .SetGroup("chat")
            .MuteAudio();
        ShowOfChat(note.DialogKey, builder);
    }

    /// <summary>An answer typed in a notification did not go; a press opens the chat, where its text waits.
    /// The text is not repeated: the preview may be off. False — nothing is shown.</summary>
    internal static bool ShowReplyFailed(string dialogKey, string profileId, string why)
        => ShowOfChat(dialogKey, new AppNotificationBuilder()
            .AddArgument("action", "open")
            .AddArgument("dialog", dialogKey)
            .AddArgument("profile", profileId)
            .AddText(Loc.F("Ответ не отправлен: {0}", why))
            .AddText(Loc.T("Текст остался в поле ввода этого чата."))
            .SetTag(ChatTag(dialogKey))
            .SetGroup("chat")
            .MuteAudio());

    private static bool ShowOfChat(string dialogKey, AppNotificationBuilder builder)
    {
        if (!Show(builder, DateTimeOffset.Now + MessageLifetime))
        {
            return false;
        }
        shownChats.Remove(dialogKey);
        shownChats.Add(dialogKey);
        while (shownChats.Count > MaxChatsShown)
        {
            RemoveChat(shownChats[0]);
        }
        return true;
    }

    /// <summary>
    /// A call rings: the corner is the call window's. A notification with a reply box can stay on
    /// screen for minutes and covers it (Windows draws its notifications over every window; live,
    /// 2026-12-13). The chats stay unread in the list.
    /// </summary>
    internal static void RemoveAllChats()
    {
        foreach (string dialogKey in shownChats.ToArray())
        {
            RemoveChat(dialogKey);
        }
    }

    /// <summary>The chat was read on screen: its notification goes.</summary>
    internal static void RemoveChat(string dialogKey)
    {
        if (shownChats.Remove(dialogKey))
        {
            Remove(ChatTag(dialogKey), "chat");
        }
    }

    private static void Remove(string tag, string group)
    {
        if (!Available)
        {
            return;
        }
        try
        {
            _ = AppNotificationManager.Default.RemoveByTagAndGroupAsync(tag, group);
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/toast", $"remove failed: {ex.Message}");
        }
    }

    /// <summary>Little room on the disk; a press opens «Хранилище».</summary>
    internal static void ShowLowDisk(ulong freeBytes)
        => Show(
            new AppNotificationBuilder()
                .AddArgument("action", "storage")
                .AddText(Loc.T("Мало места на диске"))
                .AddText(Loc.F("Свободно {0}. Новые фото и видео — по нажатию.", MainWindowPresentation.FormatFileSize((long)freeBytes)))
                .AddButton(new AppNotificationButton(Loc.T("Хранилище")).AddArgument("action", "storage"))
                .SetTag("low-disk")
                .SetGroup("storage")
                .MuteAudio(),
            expires: null);

    private static bool Show(AppNotificationBuilder builder, DateTimeOffset? expires)
    {
        if (!Available)
        {
            return false;
        }
        try
        {
            AppNotification notification = builder.BuildNotification();
            if (expires is { } at)
            {
                notification.Expiration = at;
            }
            notification.ExpiresOnReboot = true;
            AppNotificationManager.Default.Show(notification);
            return true;
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/toast", $"show failed: {ex.Message}");
            return false;
        }
    }

    // A tag is at most 64 characters: a short stable hash of the chat.
    private static string ChatTag(string dialogKey) => "c" + Hash(dialogKey);

    private static string Hash(string text)
    {
        byte[] digest = System.Security.Cryptography.SHA256.HashData(System.Text.Encoding.UTF8.GetBytes(text));
        return Convert.ToHexString(digest, 0, 12);
    }
}
