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
        Row(page, Loc.T("Сообщения"), Loc.T("Переписка, звонки и всё служебное."), Size(overview.DatabaseBytes));
        Row(page, Loc.T("Файлы, фото и голосовые"), Loc.T("Копии, сохранённые здесь."), Size((long)overview.AttachmentsFolderBytes));
        if (overview.DiskFreeBytes is ulong free)
        {
            Row(page, Loc.T("Свободно на диске"), overview.DiskLow ? Loc.T("Мало места. Новые фото и видео — по нажатию.") : null, Size((long)free));
        }

        Group(page, Loc.T("Срок хранения"));
        Term(page, Loc.T("Сообщения"), Loc.T("У чата может быть свой срок — в списке ниже."), "history", overview.HistoryDays);
        Term(page, Loc.T("Файлы"), Loc.T("Полученные и крупные отправленные. Закреплённые останутся."), "files", overview.FilesDays);
        void Term(PageColumns to, string header, string description, string what, int days)
        {
            ComboBox box = new() { MinWidth = 160 };
            foreach ((int value, string text, _) in ChatCleanupDialogs.Terms())
            {
                box.Items.Add(new ComboBoxItem { Content = text, Tag = value });
            }
            box.SelectedItem = box.Items.OfType<ComboBoxItem>().FirstOrDefault(item => (int)item.Tag == days);
            Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(box, header);
            box.SelectionChanged += async (_, _) =>
            {
                if (box.SelectedItem is ComboBoxItem { Tag: int chosen } && chosen != days)
                {
                    await ChatCleanupDialogs.SetTermAsync(bridge, new(what, chosen), days, chosen, null, root);
                    // Also after a refusal: the box shows the term in force again.
                    Fill(page, bridge, chatName, root);
                }
            };
            to.Children.Add(new SettingRow { Header = header, Description = description, Control = box });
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
            foreach ((int days, string text, _) in ChatCleanupDialogs.Terms())
            {
                AddTerm(text, days);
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
                : ChatCleanupDialogs.Terms().FirstOrDefault(term => term.Days == days).Asked ?? string.Empty));
        }
        return string.Join(" · ", parts);
    }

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
