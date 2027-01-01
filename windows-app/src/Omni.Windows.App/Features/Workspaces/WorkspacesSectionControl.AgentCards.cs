using System;
using System.Linq;
using System.Threading.Tasks;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Workspaces;

/// What waits for a person — an agent's question to its owner, a branch asked to be checked — as one
/// card wherever it shows: on the agents' page and in the discussion of the work. The buttons send the same
/// core commands from both.
public sealed partial class WorkspacesSectionControl
{
    /// What a card needs from its page: the core, the workspace, the page's way to run a command (it
    /// says what happened and redraws), and the page's one-dialog-at-a-time gate.
    private sealed class CardHost(RustBridge core, string groupId, Func<WorkspaceAgentsRequest, string, Task<string?>> write, Action<string> refused)
    {
        public RustBridge Core { get; } = core;
        public string GroupId { get; } = groupId;
        public bool DialogOpen { get; set; }
        // For a dialog: why it was refused, to be said there; null — done.
        public Task<string?> Write(WorkspaceAgentsRequest request, string done) => write(request, done);
        // For a button: the page says why it was refused.
        public async Task Run(WorkspaceAgentsRequest request, string done)
        {
            if (await write(request, done) is { } why) refused(why);
        }
    }

    // An agent's question: into the shared version (what it brings, who checked it) or a yes/no.
    // On the agents' page: the way to the discussion of the work the card is about.
    private FrameworkElement WithTalkLink(FrameworkElement card, string? thread)
    {
        if (thread is null) return card;
        StackPanel both = new() { Spacing = 4 };
        both.Children.Add(card);
        HyperlinkButton open = new() { Content = Loc.T("Открыть обсуждение работы"), Padding = new Thickness(0) };
        open.Click += (_, _) => _ = ShowTalkAsync(thread);
        both.Children.Add(open);
        return both;
    }

    private FrameworkElement AskCard(CardHost host, WorkspaceAgentAsk ask)
    {
        StackPanel card = new() { Spacing = 8 };
        if (ask.Action != "main")
        {
            card.Children.Add(new TextBlock { Text = Loc.F("{0} спрашивает", ask.AgentName), Style = CardTitle, TextWrapping = TextWrapping.Wrap });
            card.Children.Add(Body(ask.Text));
            StackPanel yesNo = new() { Orientation = Orientation.Horizontal, Spacing = 8, Margin = new Thickness(0, 4, 0, 0) };
            yesNo.Children.Add(PlainButton(Loc.T("Да"), true, () => _ = host.Run(new("answer", host.GroupId, Id: ask.Id, Allow: true), Loc.F("{0} получил ответ «да».", ask.AgentName))));
            yesNo.Children.Add(PlainButton(Loc.T("Нет…"), false, () => _ = SendBackAsync(host, ask, Loc.T("Ответить «нет»"), Loc.T("Почему нет (необязательно)"), Loc.T("Ответить «нет»"), Loc.F("{0} получил ответ «нет».", ask.AgentName))));
            card.Children.Add(yesNo);
            return card;
        }
        card.Children.Add(new TextBlock { Text = Loc.F("{0} предлагает обновить общую версию «{1}»", ask.AgentName, ask.Repo), Style = CardTitle, TextWrapping = TextWrapping.Wrap });
        card.Children.Add(Caption(Loc.T("После «Применить» эти изменения станут общей версией проекта у всех участников.")));
        if (ask.Text.Length > 0) card.Children.Add(Body(ask.Text));
        card.Children.Add(ask.AcceptedBy.Count > 0
            ? StateLine(Loc.T("Проверено"), "Success", Loc.F("Проверил(а) {0} — тесты прошли.", string.Join(", ", ask.AcceptedBy)))
            : StateLine(Loc.T("Не проверено"), "Caution", Loc.T("Никто ещё не принял эти изменения.")));
        if (ask.Commits is { Count: > 0 } commits)
        {
            card.Children.Add(SectionLabel(Loc.T("Что меняется")));
            foreach (string subject in commits) card.Children.Add(Body($"• {subject}"));
        }
        if (ask.Files is { Count: > 0 } files)
            card.Children.Add(Caption(string.Join(" · ", files.Select(FileChange))));
        if (ask.Commits is not { Count: > 0 })
            card.Children.Add(Caption(Loc.T("Изменения агента ещё идут сюда — «Применить» сработает, когда они придут.")));
        StackPanel buttons = new() { Orientation = Orientation.Horizontal, Spacing = 8, Margin = new Thickness(0, 4, 0, 0) };
        buttons.Children.Add(PlainButton(Loc.T("Применить в общую версию"), true, () => _ = host.Run(new("answer", host.GroupId, Id: ask.Id, Allow: true), Loc.F("Изменения {0} — общая версия «{1}».", ask.AgentName, ask.Repo))));
        buttons.Children.Add(PlainButton(Loc.T("Вернуть на доработку…"), false, () => _ = SendBackAsync(host, ask, Loc.T("Вернуть на доработку"), Loc.T("Что изменить"), Loc.T("Вернуть"), Loc.F("{0} получил изменения обратно с вашим комментарием.", ask.AgentName))));
        buttons.Children.Add(PlainButton(Loc.T("Изменения…"), false, () => _ = DiffAsync(host, Loc.F("Изменения {0} · {1}", ask.AgentName, ask.Repo), new("diff", host.GroupId, Id: ask.Id))));
        card.Children.Add(buttons);
        card.Children.Add(Caption(Loc.F("ветка {0} · {1}", ask.Branch, Short(ask.Oid ?? ""))));
        return card;
    }

    // «Проверь изменения»: what the branch brings over our main, and the verdict on exactly its commit.
    private FrameworkElement ReviewCard(CardHost host, WorkspaceReviewAsk ask)
    {
        StackPanel card = new() { Spacing = 8 };
        card.Children.Add(new TextBlock { Text = Loc.F("{0} просит проверить изменения в «{1}»", ask.AuthorName, ask.Repo), Style = CardTitle, TextWrapping = TextWrapping.Wrap });
        card.Children.Add(Caption(Loc.T("«Принять» — вы посмотрели изменения и они годятся: после этого их можно предложить в общую версию. Вердикт относится к этому коммиту — после новых правок проверка нужна снова.")));
        if (ask.Commits.Count > 0)
        {
            card.Children.Add(SectionLabel(Loc.T("Что меняется")));
            foreach (string subject in ask.Commits) card.Children.Add(Body($"• {subject}"));
        }
        if (ask.Files.Count > 0) card.Children.Add(Caption(string.Join(" · ", ask.Files.Select(FileChange))));
        if (!ask.Here) card.Children.Add(Caption(Loc.T("Изменения ещё идут сюда — принять можно, когда они придут.")));
        StackPanel buttons = new() { Orientation = Orientation.Horizontal, Spacing = 8, Margin = new Thickness(0, 4, 0, 0) };
        Button accept = PlainButton(Loc.T("Принять"), true, () => _ = host.Run(new("review", host.GroupId, Repo: ask.Repo, Branch: ask.Branch, Oid: ask.Oid, Accepted: true, TestsPassed: true), Loc.F("Изменения {0} в «{1}» приняты — {2} узнает об этом.", ask.AuthorName, ask.Repo, ask.AuthorName)));
        accept.IsEnabled = ask.Here;
        buttons.Children.Add(accept);
        buttons.Children.Add(PlainButton(Loc.T("Вернуть на доработку…"), false, () => _ = ReviewBackAsync(host, ask)));
        Button changes = PlainButton(Loc.T("Изменения…"), false, () => _ = DiffAsync(host, Loc.F("Изменения {0} · {1}", ask.AuthorName, ask.Repo), new("diff", host.GroupId, Repo: ask.Repo, Oid: ask.Oid)));
        changes.IsEnabled = ask.Here;
        buttons.Children.Add(changes);
        card.Children.Add(buttons);
        card.Children.Add(Caption(Loc.F("ветка {0} · {1} · {2}", ask.Branch, Short(ask.Oid), MainWindowPresentation.FormatMessageTime(ask.AtUnixMs))));
        return card;
    }

    // What is typed in a dialog is lost with it: it closes on its main button only once `write` took it (null),
    // and otherwise stays open and says why not.
    private static void KeepOpenUntilWritten(ContentDialog dialog, FrameworkElement body, Func<Task<string?>> write)
    {
        InfoBar refused = new() { IsOpen = false, IsClosable = true, Severity = InfoBarSeverity.Error };
        StackPanel content = new() { Spacing = 10 };
        content.Children.Add(refused);
        content.Children.Add(body);
        dialog.Content = content;
        dialog.PrimaryButtonClick += async (_, args) =>
        {
            args.Cancel = true;
            ContentDialogButtonClickDeferral wait = args.GetDeferral();
            dialog.IsPrimaryButtonEnabled = false;
            try
            {
                string? why = await write();
                args.Cancel = why is not null;
                refused.Message = why ?? string.Empty;
                refused.IsOpen = why is not null;
            }
            finally
            {
                dialog.IsPrimaryButtonEnabled = true;
                wait.Complete();
            }
        };
    }

    private async Task ReviewBackAsync(CardHost host, WorkspaceReviewAsk ask)
    {
        if (host.DialogOpen) return;
        host.DialogOpen = true;
        try
        {
            TextBox reason = new() { Header = Loc.T("Что изменить"), AcceptsReturn = true, TextWrapping = TextWrapping.Wrap, MinHeight = 80, MaxLength = 4000 };
            ContentDialog dialog = new()
            {
                XamlRoot = XamlRoot, RequestedTheme = MainWindowPresentation.ActiveTheme,
                Title = Loc.T("Вернуть на доработку"),
                PrimaryButtonText = Loc.T("Вернуть"), CloseButtonText = Loc.T("Отмена"), DefaultButton = ContentDialogButton.Primary,
            };
            KeepOpenUntilWritten(dialog, reason, () => host.Write(new("review", host.GroupId, Repo: ask.Repo, Branch: ask.Branch, Oid: ask.Oid, Accepted: false, Notes: reason.Text.Trim()), Loc.F("{0} получил изменения обратно с вашим комментарием.", ask.AuthorName)));
            await dialog.ShowAsync();
        }
        finally { host.DialogOpen = false; }
    }

    private async Task SendBackAsync(CardHost host, WorkspaceAgentAsk ask, string title, string header, string primary, string done)
    {
        if (host.DialogOpen) return;
        host.DialogOpen = true;
        try
        {
            TextBox reason = new() { Header = header, AcceptsReturn = true, TextWrapping = TextWrapping.Wrap, MinHeight = 80, MaxLength = 4000 };
            ContentDialog dialog = new()
            {
                XamlRoot = XamlRoot, RequestedTheme = MainWindowPresentation.ActiveTheme,
                Title = title,
                PrimaryButtonText = primary, CloseButtonText = Loc.T("Отмена"), DefaultButton = ContentDialogButton.Primary,
            };
            KeepOpenUntilWritten(dialog, reason, () => host.Write(new("answer", host.GroupId, Id: ask.Id, Allow: false, Reason: reason.Text.Trim()), done));
            await dialog.ShowAsync();
        }
        finally { host.DialogOpen = false; }
    }

    private async Task DiffAsync(CardHost host, string title, WorkspaceAgentsRequest request)
    {
        if (host.DialogOpen) return;
        host.DialogOpen = true;
        try
        {
            string text;
            try { text = (await Task.Run(() => host.Core.WorkspaceAgents(request))).Diff ?? ""; }
            catch (Exception ex) { text = WorkspaceErrorText.ForCoreMessage(ex.Message); }
            ScrollViewer view = new()
            {
                MaxHeight = 520, HorizontalScrollBarVisibility = ScrollBarVisibility.Auto, VerticalScrollBarVisibility = ScrollBarVisibility.Auto,
                Content = new TextBlock { Text = text, FontFamily = new Microsoft.UI.Xaml.Media.FontFamily("Consolas"), FontSize = 12, IsTextSelectionEnabled = true },
            };
            ContentDialog dialog = new()
            {
                XamlRoot = XamlRoot, RequestedTheme = MainWindowPresentation.ActiveTheme,
                Title = title, Content = view, CloseButtonText = Loc.T("Закрыть"),
            };
            dialog.Resources["ContentDialogMaxWidth"] = 900.0;
            await dialog.ShowAsync();
        }
        finally { host.DialogOpen = false; }
    }
}
