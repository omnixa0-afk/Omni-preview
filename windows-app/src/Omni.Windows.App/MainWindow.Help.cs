using Microsoft.UI.Xaml;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Features.Contacts;

namespace Omni.Windows.App;

// «Помощь» (docs/decisions/omni-app-ux.md, R3): a person in trouble first gets the answer in words and
// the way to what helps; the technical pages sit below it.
public sealed partial class MainWindow
{
    private void WireHelpPage() => DiagnosticsSectionHost.HelpActionRequested += OnHelpAction;

    private void RenderHelpStatus(MeshConnectionStateDto? mesh)
    {
        (string title, string detail, bool problem) = mesh?.Node.Kind switch
        {
            "online_reachable" => (Loc.T("Связь есть"), Loc.T("Контакты могут подключиться к вам напрямую."), false),
            "online_behind_nat" => (Loc.T("Связь есть"), Loc.T("Напрямую к вам не попасть, контакты дойдут через других."), false),
            "connecting" => (Loc.T("Подключаюсь к сети…"), Loc.T("Если это затянулось, проверьте интернет."), false),
            "isolated" => (Loc.T("Нет связи"), Loc.T("Нет ни локальной сети, ни внешнего адреса. Проверьте интернет. Сообщения уйдут, когда связь появится."), true),
            _ => (Loc.T("Сеть не запущена"), Loc.T("Если это не проходит, перезапустите Omni."), true),
        };
        DiagnosticsSectionHost.ShowHelpStatus(title, detail, DescribeHelpPeople(mesh), problem);
        DiagnosticsSectionHost.ShowHelpWaiting(HelpWaitingConversations());
    }

    // Who the numbers are about. Why a message waits is said in that chat's header, where the person
    // lands; the list stays short.
    private List<(string DialogKey, string Title, string Text)> HelpWaitingConversations()
    {
        const int Shown = 5;
        List<(string, string, string)> rows = [];
        foreach (DialogQueueDiagnostics dialog in lastQueueDiagnosticsSnapshot?.PendingByDialog ?? [])
        {
            int waiting = dialog.PendingCount; // retries are among them
            if (waiting + dialog.FailedCount == 0
                || chatThreadItems.FirstOrDefault(item => item.DialogKey == dialog.DialogKey) is not { } chat)
            {
                continue;
            }

            string text = dialog.FailedCount > 0 ? Loc.F("Ждут отправки: {0}. Не отправилось: {1}.", waiting, dialog.FailedCount) : Loc.F("Ждут отправки: {0}.", waiting);
            rows.Add((dialog.DialogKey, chat.Title, text));
        }

        return rows.Take(Shown).ToList();
    }

    private string DescribeHelpPeople(MeshConnectionStateDto? mesh)
    {
        List<string> lines = [];
        if (mesh is not null)
        {
            int total = mesh.Contacts.Count;
            int linked = mesh.Contacts.Count(contact => contact.Link is "online_direct" or "online_via_relay");
            bool one = total % 10 == 1 && total % 100 != 11;
            lines.Add(total == 0 ? Loc.T("Контактов пока нет.") : Loc.F("На связи {0} из {1} {2}.", linked, total, (one ? Loc.T("контакта") : Loc.T("контактов"))));
        }

        if (lastQueueDiagnosticsSnapshot is { } queue)
        {
            int waiting = queue.QueuedCount + queue.RetryingCount;
            if (waiting > 0)
            {
                lines.Add(Loc.F("Ждут отправки: {0}.", waiting));
            }

            if (queue.FailedCount > 0)
            {
                lines.Add(Loc.F("Не отправилось: {0}.", queue.FailedCount));
            }
        }

        return string.Join(' ', lines);
    }

    private void OnHelpAction(string action)
    {
        if (action.StartsWith("chat:", StringComparison.Ordinal))
        {
            string dialogKey = action["chat:".Length..];
            ChatThreadListItem? chat = chatThreadItems.FirstOrDefault(item => item.DialogKey == dialogKey);
            AuthenticatedNavigationView.SelectedItem = ChatsNavigationItem;
            if (chat is { IsGroup: true })
            {
                OpenGroupRow(chat);
            }
            else
            {
                ShowChatsSectionForDialog(dialogKey, chat?.ContactId);
            }

            return;
        }

        switch (action)
        {
            case "codes":
                AuthenticatedNavigationView.SelectedItem = ContactsNavigationItem;
                ApplyContactsWorkspaceMode(ContactsWorkspaceMode.Add);
                ContactsReachCodesExpander.IsExpanded = true;
                ContactsReachCodesExpander.StartBringIntoView();
                break;
            case "chats":
                AuthenticatedNavigationView.SelectedItem = ChatsNavigationItem;
                break;
            default:
                AuthenticatedNavigationView.SelectedItem = SettingsNavigationItem;
                SettingsSectionHost.ShowSection(action);
                break;
        }
    }
}
