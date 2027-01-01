using System;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using static Omni.Windows.App.Features.Notifications.NotificationSounds;

namespace Omni.Windows.App.Features.Notifications;

/// <summary>
/// One chat's notifications, as Telegram's menu (docs/decisions/notifications.md): mute for a while or
/// for good, turn back on, the chat's own sound. Built fresh on every opening from the core's state.
/// </summary>
internal static class ChatNotificationMenu
{
    /// <summary>Fill <paramref name="items"/> for a chat; <paramref name="changed"/> runs after a change
    /// (the list redraws its mark), <paramref name="failed"/> when it was refused.</summary>
    internal static void Fill(System.Collections.Generic.IList<MenuFlyoutItemBase> items, RustBridge bridge, string dialogKey, Action changed, Action<string> failed)
    {
        ChatNotificationRecord chat;
        try
        {
            chat = bridge.GetChatNotifications(dialogKey);
        }
        catch (Exception ex)
        {
            AppTrace.Write("notify/menu", ex.Message);
            return;
        }

        void Mute(uint? minutes)
        {
            try
            {
                bridge.MuteChat(dialogKey, minutes);
                changed();
            }
            catch (Exception ex)
            {
                AppTrace.Write("notify/menu", ex.Message);
                failed(ex.Message);
            }
        }

        if (chat.Muted)
        {
            MenuFlyoutItem on = new() { Text = UntilText(chat.MutedUntilUnixMs), Icon = new FontIcon { Glyph = "" } };
            on.Click += (_, _) => Mute(0);
            items.Add(on);
        }
        else
        {
            MenuFlyoutSubItem off = new() { Text = Loc.T("Выключить уведомления"), Icon = new FontIcon { Glyph = "" } };
            foreach ((string text, uint? minutes) in new (string, uint?)[]
            {
                (Loc.T("На 1 час"), 60), (Loc.T("На 8 часов"), 8 * 60), (Loc.T("На 2 дня"), 2 * 24 * 60), (Loc.T("Навсегда"), null),
            })
            {
                MenuFlyoutItem item = new() { Text = text };
                item.Click += (_, _) => Mute(minutes);
                off.Items.Add(item);
            }
            items.Add(off);
        }

        MenuFlyoutSubItem sound = new() { Text = Loc.T("Звук уведомлений"), Icon = new FontIcon { Glyph = "" } };
        void SetSound(string? id)
        {
            try
            {
                bridge.SetChatSound(dialogKey, id);
                NotificationSounds.Play(id);
            }
            catch (Exception ex)
            {
                AppTrace.Write("notify/menu", ex.Message);
                failed(ex.Message);
            }
        }

        string group = "chat-sound";
        RadioMenuFlyoutItem general = new() { Text = Loc.T("Как в настройках"), GroupName = group, IsChecked = chat.Sound is null };
        general.Click += (_, _) => SetSound(null);
        sound.Items.Add(general);
        RadioMenuFlyoutItem none = new() { Text = Loc.T("Без звука"), GroupName = group, IsChecked = chat.Sound == NotificationSounds.None };
        none.Click += (_, _) => SetSound(NotificationSounds.None);
        sound.Items.Add(none);
        sound.Items.Add(new MenuFlyoutSeparator());
        foreach (Sound option in NotificationSounds.For(SoundKind.Message))
        {
            RadioMenuFlyoutItem item = new()
            {
                Text = NotificationSounds.Label(option, SoundKind.Message),
                GroupName = group,
                IsChecked = chat.Sound == option.Id,
            };
            item.Click += (_, _) => SetSound(option.Id);
            sound.Items.Add(item);
        }
        items.Add(sound);
    }

    private static string UntilText(long? untilUnixMs)
    {
        if (untilUnixMs is not { } until || until == long.MaxValue)
        {
            return Loc.T("Включить уведомления");
        }
        DateTimeOffset at = DateTimeOffset.FromUnixTimeMilliseconds(until).ToLocalTime();
        string when = at.Date == DateTimeOffset.Now.Date ? at.ToString("HH:mm") : at.ToString("d MMMM, HH:mm");
        return Loc.F("Включить уведомления (выключены до {0})", when);
    }
}
