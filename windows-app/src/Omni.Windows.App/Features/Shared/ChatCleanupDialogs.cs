using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Shared;

/// <summary>
/// «Очистить историю» and «Удалить файлы» of one chat (docs/decisions/storage-growth.md §3.2): the same
/// questions from the storage page, a chat's menu and a group's. Each says what goes before it goes.
/// </summary>
internal static class ChatCleanupDialogs
{
    private const long Megabyte = 1024 * 1024;

    /// <summary>Ask, then clear. True when the chat was cleared.</summary>
    internal static async Task<bool> ClearHistoryAsync(RustBridge bridge, string dialogKey, string name, XamlRoot root)
    {
        bool isGroup = IsGroup(dialogKey);
        ComboBox what = Choice(
            Loc.T("Что удалить"),
            (Loc.T("Всю историю"), 0),
            (Loc.T("Старше месяца"), 1),
            (Loc.T("Старше 3 месяцев"), 3),
            (Loc.T("Старше года"), 12));
        TextBlock files = Note();
        CheckBox forBoth = new() { Content = Loc.F("Попросить «{0}» тоже очистить у себя", name) };
        StackPanel body = new() { Spacing = 12 };
        body.Children.Add(what);
        body.Children.Add(Text(isGroup
            ? Loc.T("Сообщения и файлы удалятся с этого устройства. У участников и на других ваших устройствах они останутся.")
            : Loc.T("Сообщения и файлы удалятся с этого устройства. На других ваших устройствах они останутся.")));
        body.Children.Add(files);
        if (!isGroup)
        {
            // Under the box's text, and only for who ticked it.
            TextBlock asked = Note(Loc.T("Проверить, удалил ли собеседник историю, нельзя."));
            asked.Margin = new Thickness(28, 0, 0, 0);
            asked.Visibility = Visibility.Collapsed;
            forBoth.Checked += (_, _) => asked.Visibility = Visibility.Visible;
            forBoth.Unchecked += (_, _) => asked.Visibility = Visibility.Collapsed;
            body.Children.Add(new StackPanel { Children = { forBoth, asked } });
        }

        void Tell()
        {
            ChatFilesView view = bridge.GetChatFilesSummary(dialogKey, OlderThanMonths(Chosen(what)), null);
            files.Text = view.Files == 0 ? string.Empty : Describe(view);
            files.Visibility = view.Files == 0 ? Visibility.Collapsed : Visibility.Visible;
        }

        return await AskAsync(
            Loc.F("Очистить историю: {0}?", name),
            Loc.T("Очистить"),
            body,
            files,
            root,
            dialog =>
            {
                Tell();
                what.SelectionChanged += (_, _) => Guard(dialog, files, Tell);
            },
            () =>
            {
                long? upTo = OlderThanMonths(Chosen(what));
                bool both = !isGroup && forBoth.IsChecked == true;
                return Task.Run(() => bridge.ClearChat(dialogKey, upTo, both));
            });
    }

    /// <summary>Ask, then delete the chat's files; the messages stay. True when they were deleted.</summary>
    internal static async Task<bool> DeleteFilesAsync(RustBridge bridge, string dialogKey, string name, XamlRoot root)
    {
        // Months above zero, megabytes below.
        ComboBox which = Choice(
            Loc.T("Какие файлы"),
            (Loc.T("Все файлы"), 0),
            (Loc.T("Старше месяца"), 1),
            (Loc.T("Старше 6 месяцев"), 6),
            (Loc.T("Крупнее 10 МБ"), -10),
            (Loc.T("Крупнее 100 МБ"), -100));
        (long? UpTo, long? AtLeast) Filter() => Chosen(which) is var value && value < 0
            ? (null, -value * Megabyte)
            : (OlderThanMonths(value), null);

        TextBlock files = Text(string.Empty);
        StackPanel body = new() { Spacing = 12 };
        body.Children.Add(which);
        body.Children.Add(files);
        body.Children.Add(Note(Loc.T("Сообщения останутся. Файлы, которые вы сохранили в свои папки, не удаляются.")));

        void Tell(ContentDialog dialog)
        {
            (long? upTo, long? atLeast) = Filter();
            ChatFilesView view = bridge.GetChatFilesSummary(dialogKey, upTo, atLeast);
            files.Text = view.Files == 0 ? Loc.T("Таких файлов здесь нет.") : Describe(view);
            dialog.IsPrimaryButtonEnabled = view.Files > 0;
        }

        return await AskAsync(
            Loc.F("Удалить файлы: {0}?", name),
            Loc.T("Удалить файлы"),
            body,
            files,
            root,
            dialog =>
            {
                Tell(dialog);
                which.SelectionChanged += (_, _) => Guard(dialog, files, () => Tell(dialog));
            },
            () =>
            {
                (long? upTo, long? atLeast) = Filter();
                return Task.Run(() => bridge.DeleteChatFiles(dialogKey, upTo, atLeast));
            });
    }

    /// <summary>How long things may be kept: days for the core, the name in a list, and in a question.</summary>
    internal static (int Days, string Name, string Asked)[] Terms() =>
    [
        (0, Loc.T("Всегда"), string.Empty),
        (30, Loc.T("Месяц"), Loc.T("месяц")),
        (90, Loc.T("3 месяца"), Loc.T("3 месяца")),
        (180, Loc.T("6 месяцев"), Loc.T("6 месяцев")),
        (365, Loc.T("Год"), Loc.T("год")),
    ];

    /// <summary>
    /// Change how long things are kept. A shorter term deletes, so it is asked about first, with what goes
    /// now; a longer one is just taken. True when it was changed.
    /// </summary>
    /// <param name="was">The term in force, in days (0: always).</param>
    /// <param name="becomes">The one to be in force: for «as every chat», theirs.</param>
    /// <param name="chat">The chat's name when the term is its own.</param>
    internal static async Task<bool> SetTermAsync(RustBridge bridge, RetentionChange change, int was, int becomes, string? chat, XamlRoot root)
    {
        if (becomes == 0 || (was != 0 && becomes >= was))
        {
            try
            {
                await Task.Run(() => bridge.SetRetention(change));
                return true;
            }
            catch (Exception ex)
            {
                await TellFailureAsync(ex, root);
                return false;
            }
        }

        string term = Terms().FirstOrDefault(known => known.Days == becomes).Asked ?? string.Empty;
        bool files = change.What == "files";
        TextBlock now = Note();
        StackPanel body = new() { Spacing = 12 };
        body.Children.Add(Text(files
            ? Loc.T("Более старые будут сами удаляться с этого устройства. Сообщения останутся. Крупные отправленные удалятся, только если они доставлены, а оригинала уже нет.")
            : Loc.T("Более старые будут сами удаляться с этого устройства, вместе с файлами.")));
        body.Children.Add(now);
        return await AskAsync(
            files ? Loc.F("Хранить файлы {0}?", term)
                : chat is null ? Loc.F("Хранить сообщения {0}?", term)
                : Loc.F("{0}: хранить сообщения {1}?", chat, term),
            Loc.T("Включить"),
            body,
            now,
            root,
            _ =>
            {
                RetentionPreviewView takes = bridge.PreviewRetention(change);
                List<string> parts = [];
                if (takes.Lines > 0)
                {
                    parts.Add(Loc.F("Сейчас удалится сообщений: {0}.", takes.Lines));
                }
                if (takes.Files.Files > 0)
                {
                    parts.Add(Describe(takes.Files));
                }
                now.Text = parts.Count > 0 ? string.Join("\n", parts) : Loc.T("Сейчас удалять нечего.");
            },
            () => Task.Run(() => bridge.SetRetention(change)));
    }

    internal static bool IsGroup(string dialogKey) => dialogKey.StartsWith("group:", StringComparison.Ordinal);

    /// <summary>What goes, what can be had again, what the person has anyway, and what is lost.</summary>
    private static string Describe(ChatFilesView view)
    {
        string text = Loc.F("Удалится файлов: {0} ({1}).", view.Files, MainWindowPresentation.FormatFileSize(view.Bytes));
        if (view.AgainFiles > 0)
        {
            text += "\n" + Loc.F("Скачать снова можно: {0} — пока файлы есть у отправителя.", view.AgainFiles);
        }
        if (view.Files - view.AgainFiles - view.LostFiles is > 0 and var kept)
        {
            text += "\n" + Loc.F("Останутся в ваших папках: {0}.", kept);
        }
        if (view.LostFiles == view.Files)
        {
            text += " " + Loc.T("Вернуть их не получится.");
        }
        else if (view.LostFiles > 0)
        {
            text += "\n" + Loc.F("Вернуть не получится: {0} ({1}).", view.LostFiles, MainWindowPresentation.FormatFileSize(view.LostBytes));
        }
        return text;
    }

    private static long? OlderThanMonths(int months)
        => months == 0 ? null : DateTimeOffset.Now.AddMonths(-months).ToUnixTimeMilliseconds();

    private static ComboBox Choice(string header, params (string Text, int Value)[] options)
    {
        ComboBox box = new() { Header = header, HorizontalAlignment = HorizontalAlignment.Stretch };
        AutomationProperties.SetAutomationId(box, "ChatCleanupChoice");
        foreach ((string text, int value) in options)
        {
            box.Items.Add(new ComboBoxItem { Content = text, Tag = value });
        }
        box.SelectedIndex = 0;
        return box;
    }

    private static int Chosen(ComboBox box) => box.SelectedItem is ComboBoxItem { Tag: int value } ? value : 0;

    private static TextBlock Text(string text) => new() { Text = text, TextWrapping = TextWrapping.WrapWholeWords };

    private static TextBlock Note(string text = "") => new() { Text = text, TextWrapping = TextWrapping.WrapWholeWords, Opacity = 0.75 };

    /// <summary>The count failed: say so, and do not let the person delete what was not told.</summary>
    private static void Guard(ContentDialog dialog, TextBlock told, Action tell)
    {
        try
        {
            dialog.IsPrimaryButtonEnabled = true;
            tell();
        }
        catch (Exception ex)
        {
            told.Text = Loc.F("Не удалось посчитать файлы: {0}", ex.Message);
            told.Visibility = Visibility.Visible;
            dialog.IsPrimaryButtonEnabled = false;
        }
    }

    private static async Task<bool> AskAsync(string title, string primary, UIElement body, TextBlock told, XamlRoot root, Action<ContentDialog> prepare, Func<Task> act)
    {
        ContentDialog dialog = New(title, body, root);
        dialog.PrimaryButtonText = primary;
        dialog.CloseButtonText = Loc.T("Отмена");
        Guard(dialog, told, () => prepare(dialog));
        try
        {
            if (await dialog.ShowAsync() != ContentDialogResult.Primary)
            {
                return false;
            }
        }
        catch (Exception)
        {
            // Another dialog is already open (WinUI allows one at a time): do nothing rather than delete.
            return false;
        }

        try
        {
            await act();
            return true;
        }
        catch (Exception ex)
        {
            await TellFailureAsync(ex, root);
            return false;
        }
    }

    private static async Task TellFailureAsync(Exception ex, XamlRoot root)
    {
        AppTrace.Write("chat/cleanup", ex.Message);
        ContentDialog failed = New(Loc.T("Не получилось"), Text(ex.Message), root);
        failed.CloseButtonText = Loc.T("Понятно");
        await failed.ShowAsync();
    }

    private static ContentDialog New(string title, UIElement body, XamlRoot root) => new()
    {
        Title = title,
        Content = body,
        DefaultButton = ContentDialogButton.Close,
        XamlRoot = root,
        RequestedTheme = MainWindowPresentation.ActiveTheme,
    };
}
