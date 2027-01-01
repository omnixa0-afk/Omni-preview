using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Settings;

/// <summary>
/// Settings → «Хранилище» (docs/decisions/storage-growth.md §3.2): what the profile takes, the chats by
/// size, and what to remove from each ([`ChatCleanupDialogs`]). Read from the core on each opening.
/// </summary>
internal static class StoragePage
{
    /// <summary>How many chats are listed, the largest first.</summary>
    private const int ChatsShown = 30;

    /// <summary>How much files may take, in gigabytes: finer where a gigabyte matters.</summary>
    private static readonly long[] RoomStops = [1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 20, 25, 30, 40, 50, 75, 100, 150, 200, 300, 500];

    /// <summary>How long things may be kept, in days.</summary>
    private static readonly long[] TermStops = [1, 3, 7, 14, 21, 30, 60, 90, 120, 150, 180, 270, 365, 730, 1095];

    /// <summary>The same for one chat, in its menu; 0: always.</summary>
    private static readonly int[] ChatTerms = [0, 7, 30, 90, 180, 365];

    /// <param name="chatName">A chat's name by its dialog key; null when the chat list does not know it.</param>
    internal static void Fill(PageColumns page, RustBridge bridge, Func<string, string?> chatName, XamlRoot root)
    {
        while (page.Children.Count > 1)
        {
            page.Children.RemoveAt(page.Children.Count - 1);
        }

        StorageOverviewView overview;
        try
        {
            overview = bridge.GetStorageOverview();
        }
        catch (Exception ex)
        {
            page.Children.Add(new TextBlock { Text = Loc.F("Не удалось прочитать хранилище: {0}", ex.Message), TextWrapping = TextWrapping.Wrap });
            return;
        }

        Group(page, Loc.T("На этом устройстве"));
        long messageText = overview.Chats.Sum(chat => chat.TextBytes);
        Row(page, Loc.T("Фото и видео"), null, Size(overview.Chats.Sum(chat => chat.MediaBytes)));
        Row(page, Loc.T("Файлы"), null, Size(overview.Chats.Sum(chat => chat.FileBytes)));
        Row(page, Loc.T("Голосовые"), null, Size(overview.Chats.Sum(chat => chat.VoiceBytes)));
        Row(page, Loc.T("Сообщения"), null, Size(messageText));
        Row(page, Loc.T("Служебные данные"), Loc.T("Ключи, история звонков, сообщения в доставке."), Size(Math.Max(0, overview.DatabaseBytes - messageText)));
        if (overview.DiskFreeBytes is ulong free)
        {
            Row(page, Loc.T("Свободно на диске"), overview.DiskLow ? Loc.T("Мало места. Новые фото и видео — по нажатию.") : null, Size((long)free));
        }

        if (overview.Largest is { Count: > 0 } largest)
        {
            Group(page, Loc.T("Самые большие файлы"));
            foreach (KeptFileView file in largest)
            {
                Button delete = new() { Content = Loc.T("Удалить…") };
                Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(delete, Loc.F("Удалить: {0}", file.Name));
                delete.Click += async (_, _) =>
                {
                    if (await ChatCleanupDialogs.DeleteFileAsync(bridge, file, root))
                    {
                        Fill(page, bridge, chatName, root);
                    }
                };
                string date = DateTimeOffset.FromUnixTimeMilliseconds(file.MessageAtUnixMs).ToLocalTime().ToString("d");
                page.Children.Add(new SettingRow
                {
                    Header = file.Name,
                    Description = string.Join(" · ", Size(file.SizeBytes), chatName(file.DialogKey) ?? Loc.T("Чат без имени"), date),
                    Control = delete,
                });
            }
        }

        Group(page, Loc.T("Место для файлов"));
        page.Children.Add(StopSlider.Row(
            Loc.T("Занимать не больше"),
            Loc.T("Сверх этого удаляются старые полученные файлы."),
            RoomStops.Select(gigabytes => gigabytes << 30),
            overview.MaxFileBytes,
            RoomWords,
            async chosen =>
            {
                bool harmless = chosen == 0 || (overview.MaxFileBytes != 0 && chosen > overview.MaxFileBytes);
                await ChatCleanupDialogs.SetRoomAsync(
                    bridge, new("room", null, MaxBytes: chosen), harmless, Loc.F("Занимать не больше {0}?", RoomWords(chosen)), root);
                // Also after a refusal: the slider goes back to the limit in force.
                Fill(page, bridge, chatName, root);
            }));
        ToggleSwitch lowDisk = new() { IsOn = overview.FilesOnLowDisk, OnContent = string.Empty, OffContent = string.Empty, MinWidth = 0 };
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(lowDisk, Loc.T("Освобождать место, когда его мало"));
        lowDisk.Toggled += async (_, _) =>
        {
            if (lowDisk.IsOn != overview.FilesOnLowDisk)
            {
                await ChatCleanupDialogs.SetRoomAsync(
                    bridge, new("low_disk", null, On: lowDisk.IsOn), !lowDisk.IsOn, Loc.T("Освобождать место автоматически?"), root);
                Fill(page, bridge, chatName, root);
            }
        };
        page.Children.Add(new SettingRow
        {
            Header = Loc.T("Освобождать место, когда его мало"),
            Description = Loc.T("Удалять старые полученные файлы, если диск заполняется."),
            Control = lowDisk,
        });

        Group(page, Loc.T("Срок хранения"));
        Term(page, Loc.T("Сообщения"), Loc.T("У чата может быть свой срок — в списке ниже."), "history", overview.HistoryDays);
        Term(page, Loc.T("Файлы"), Loc.T("Полученные и крупные отправленные. Закреплённые останутся."), "files", overview.FilesDays);
        void Term(PageColumns to, string header, string description, string what, int days)
        {
            to.Children.Add(StopSlider.Row(
                header,
                description,
                TermStops,
                days,
                chosen => ChatCleanupDialogs.TermName((int)chosen),
                async chosen =>
                {
                    await ChatCleanupDialogs.SetTermAsync(bridge, new(what, (int)chosen), days, (int)chosen, null, root);
                    Fill(page, bridge, chatName, root);
                }));
        }

        Group(page, Loc.T("Чаты"));
        List<ChatStorageView> chats = overview.Chats
            .Where(chat => chat.Lines > 0 || (chat.HistoryDays is not null && chatName(chat.DialogKey) is not null))
            .Take(ChatsShown)
            .ToList();
        if (chats.Count == 0)
        {
            page.Children.Add(new TextBlock { Text = Loc.T("Переписки пока нет."), Opacity = 0.7 });
            return;
        }

        foreach (ChatStorageView chat in chats)
        {
            string name = chatName(chat.DialogKey) ?? Loc.T("Чат без имени");
            DropDownButton clear = new() { Content = Loc.T("Очистить…") };
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(clear, Loc.F("Очистить: {0}", name));
            MenuFlyout menu = new() { Placement = Microsoft.UI.Xaml.Controls.Primitives.FlyoutPlacementMode.BottomEdgeAlignedRight };
            void Add(string text, Func<Task<bool>> ask)
            {
                MenuFlyoutItem item = new() { Text = text };
                item.Click += async (_, _) =>
                {
                    if (await ask())
                    {
                        Fill(page, bridge, chatName, root);
                    }
                };
                menu.Items.Add(item);
            }
            if (chat.Attachments > 0)
            {
                Add(Loc.T("Удалить файлы…"), () => ChatCleanupDialogs.DeleteFilesAsync(bridge, chat.DialogKey, name, root));
            }
            Add(Loc.T("Очистить историю…"), () => ChatCleanupDialogs.ClearHistoryAsync(bridge, chat.DialogKey, name, root));
            MenuFlyoutSubItem term = new() { Text = Loc.T("Хранить сообщения") };
            void AddTerm(string text, int? days)
            {
                RadioMenuFlyoutItem item = new() { Text = text, GroupName = "term:" + chat.DialogKey, IsChecked = chat.HistoryDays == days };
                item.Click += async (_, _) =>
                {
                    if (days != chat.HistoryDays)
                    {
                        await ChatCleanupDialogs.SetTermAsync(
                            bridge, new("chat", days, chat.DialogKey), chat.HistoryDays ?? overview.HistoryDays, days ?? overview.HistoryDays, name, root);
                        Fill(page, bridge, chatName, root);
                    }
                };
                term.Items.Add(item);
            }
            AddTerm(Loc.T("Как у всех"), null);
            term.Items.Add(new MenuFlyoutSeparator());
            foreach (int days in ChatTerms)
            {
                AddTerm(ChatCleanupDialogs.TermName(days), days);
            }
            menu.Items.Add(term);
            clear.Flyout = menu;
            page.Children.Add(new SettingRow { Header = name, Description = Describe(chat), Control = clear });
        }
    }

    /// <summary>«N сообщений · фото и видео X · голосовые Y · файлы Z», only the parts there are.</summary>
    private static string Describe(ChatStorageView chat)
    {
        List<string> parts = [Loc.F("сообщений: {0}", chat.Lines)];
        if (chat.MediaBytes > 0)
        {
            parts.Add(Loc.F("фото и видео {0}", Size(chat.MediaBytes)));
        }
        if (chat.VoiceBytes > 0)
        {
            parts.Add(Loc.F("голосовые {0}", Size(chat.VoiceBytes)));
        }
        if (chat.FileBytes > 0)
        {
            parts.Add(Loc.F("файлы {0}", Size(chat.FileBytes)));
        }
        if (chat.HistoryDays is int days)
        {
            parts.Add(Loc.F("хранить: {0}", days == 0
                ? Loc.T("всегда")
                : ChatCleanupDialogs.TermAsked(days)));
        }
        return string.Join(" · ", parts);
    }

    /// <summary>A whole number of gigabytes without its «.0».</summary>
    private static string RoomWords(long bytes)
        => bytes == 0 ? Loc.T("Без ограничения") : bytes % (1L << 30) == 0 ? $"{bytes >> 30} GB" : Size(bytes);

    private static string Size(long bytes) => MainWindowPresentation.FormatFileSize(bytes);

    private static void Group(PageColumns page, string title)
        => page.Children.Add(new TextBlock { Text = title, Style = (Style)Application.Current.Resources["SettingGroupTitleTextStyle"] });

    private static void Row(PageColumns page, string header, string? description, string value)
        => page.Children.Add(new SettingRow
        {
            Header = header,
            Description = description ?? string.Empty,
            Control = new TextBlock { Text = value, VerticalAlignment = VerticalAlignment.Center },
        });
}
