using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Automation;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Chats;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App;

// Deleting, pinning, forwarding and picking messages of the open 1:1 chat.
public sealed partial class MainWindow
{
    private MessageSelection? chatSelection;
    private string messageActionsSeen = string.Empty;
    private (string DialogKey, long UpTo) chatClearedSeen = (string.Empty, 0);

    private MessageSelection ChatSelection => chatSelection ??= new MessageSelection(() => messageItems, ChatSelectionBar);

    private void HookChatMessageActions()
    {
        ChatSelectionBar.CancelRequested += (_, _) => ChatSelection.Stop();
        ChatSelectionBar.CopyRequested += (_, _) =>
        {
            MessageActions.Copy(ChatSelection.Picked);
            ChatSelection.Stop();
        };
        ChatSelectionBar.ForwardRequested += async (_, _) => await ForwardChatMessagesAsync(ChatSelection.Picked);
        ChatSelectionBar.DeleteRequested += async (_, _) => await DeleteChatMessagesAsync(ChatSelection.Picked);
        ChatSelectionBar.DownloadRequested += async (_, _) =>
        {
            List<MessageRow> files = ChatSelection.PickedFiles;
            ChatSelection.Stop();
            await DownloadFilesAsync(files);
        };
        ChatsSectionHost.AlbumDownloadRequested += async (_, head) => await DownloadFilesAsync(head.AlbumRows);
        ChatPinnedBar.Opened += (_, id) => GoToChatMessage(id);
        ChatPinnedBar.UnpinRequested += (_, id) => PinChatMessage(id, false);
    }

    private void OnMessagePinRequested(object? sender, MessageRow row) => PinChatMessage(row.MessageId, !row.IsPinned);

    private void OnMessageSelectRequested(object? sender, MessageRow row) => ChatSelection.Start(row);

    private void OnMessageSelectionToggled(object? sender, MessageRow row) => ChatSelection.Toggle(row);

    // On an album, forwarding and deleting take all of its files.
    private async void OnMessageForwardRequested(object? sender, MessageRow row) => await ForwardChatMessagesAsync(MessageRow.WithAlbum(row).ToList());

    private async void OnMessageDeleteRequested(object? sender, MessageRow row) => await DeleteChatMessagesAsync(MessageRow.WithAlbum(row).ToList());

    private void PinChatMessage(string messageId, bool pinned)
    {
        try
        {
            rustBridge.PinMessage(messageId, pinned);
            RefreshMessageActions(force: true);
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось закрепить: {0}", ex.Message));
        }
    }

    private async Task ForwardChatMessagesAsync(List<MessageRow> rows)
    {
        if (rows.Count == 0 || Content.XamlRoot is not { } root)
        {
            return;
        }

        string? problem = await MessageActions.ForwardAsync(root, rustBridge, rows);
        SetActionStatus(problem ?? string.Empty);
        ChatSelection.Stop();
        RefreshMessages();
        WakeChatRefresh();
    }

    private async Task DeleteChatMessagesAsync(List<MessageRow> rows)
    {
        if (rows.Count == 0 || Content.XamlRoot is not { } root)
        {
            return;
        }

        // Only one's own can go from the other side.
        string? everyone = rows.All(r => r.IsOutgoing) ? Loc.T("Удалить и у собеседника") : null;
        if (await MessageActions.AskDeleteAsync(root, rows.Count, everyone) is not { } forEveryone)
        {
            return;
        }

        try
        {
            foreach (MessageRow row in rows)
            {
                rustBridge.DeleteMessage(row.MessageId, forEveryone);
            }
        }
        catch (Exception ex)
        {
            SetActionStatus(Loc.F("Не удалось удалить: {0}", ex.Message));
        }

        ChatSelection.Stop();
        RefreshMessageActions(force: true);
        WakeChatRefresh();
    }

    private void AddChatCleanupMenuItems()
    {
        Add(Loc.N("Удалить файлы…"), "DeleteChatFilesMenuItem", ChatCleanupDialogs.DeleteFilesAsync);
        Add(Loc.N("Очистить историю…"), "ClearChatHistoryMenuItem", ChatCleanupDialogs.ClearHistoryAsync);

        void Add(string text, string id, Func<RustBridge, string, string, XamlRoot, Task<bool>> ask)
        {
            MenuFlyoutItem item = new();
            Loc.Put(item, "Text", text);
            AutomationProperties.SetAutomationId(item, id);
            item.Click += (_, _) => CleanUpCurrentChat(ask);
            chatHeaderMenuFlyout.Items.Add(item);
        }
    }

    /// Ask about the open chat, do it, and show the chat as it is now.
    private async void CleanUpCurrentChat(Func<RustBridge, string, string, XamlRoot, Task<bool>> ask)
    {
        string? dialogKey = GetResolvedCurrentDialogKey();
        if (string.IsNullOrWhiteSpace(dialogKey) || currentChatHeaderSummary?.ContactCard?.Contact is not { } contact)
        {
            SetActionStatus(Loc.T("Сначала откройте чат, привязанный к контакту."));
            return;
        }

        if (await ask(rustBridge, dialogKey, MainWindowPresentation.ContactTitle(contact), Content.XamlRoot) && GetResolvedCurrentDialogKey() == dialogKey)
        {
            RefreshMessageActions(force: true);
            RefreshMessages(force: true);
            RefreshChatsList(true);
        }
    }

    /// A deletion or a pin, ours or from the other side: they change no line's time, so a feed reading
    /// by cursor never sees them. The core's mark says when to look.
    private void RefreshMessageActions(bool force = false)
    {
        string? dialogKey = GetResolvedCurrentDialogKey();
        if (string.IsNullOrWhiteSpace(dialogKey) || !rustBridge.IsInitialized)
        {
            ChatPinnedBar.Show([]);
            return;
        }

        MessageActionsView view = rustBridge.GetMessageActions(dialogKey);
        string seen = $"{dialogKey}|{view.Mark}";
        if (!force && seen == messageActionsSeen)
        {
            return;
        }

        messageActionsSeen = seen;
        // Cleared here, or by the other side's request: a cleared line leaves no mark of its own, so the
        // chat is read anew. A chat just opened was read after its clearing.
        bool cleared = chatClearedSeen.DialogKey == dialogKey && chatClearedSeen.UpTo != view.ClearedUpToUnixMs;
        chatClearedSeen = (dialogKey, view.ClearedUpToUnixMs);
        if (cleared)
        {
            ClearMessagesView(dialogKey);
            RefreshMessages(force: true);
        }
        ChatPinnedBar.Show(view.Pinned);
        HashSet<string> pinned = view.Pinned.Select(p => p.MessageId).ToHashSet(StringComparer.Ordinal);
        bool removed = false;
        foreach (string id in view.Deleted)
        {
            if (currentChatMessageItemsById.TryGetValue(id, out ChatMessageListItem? gone))
            {
                messageItems.Remove(gone);
                currentChatMessageItemsById.Remove(id);
                currentChatMessagesById.Remove(id);
                currentChatSecurityDetailsByMessageId.Remove(id);
                removed = true;
            }
        }

        foreach (ChatMessageListItem item in messageItems)
        {
            item.IsPinned = pinned.Contains(item.MessageId);
        }

        if (removed)
        {
            UpdateTranscriptEmptyState();
            TranscriptLayout.Apply(messageItems, DateTime.Today, transcriptPeer);
        }
    }

    private void GoToChatMessage(string messageId)
    {
        if (messageItems.FirstOrDefault(item => item.MessageId == messageId) is { } target)
        {
            MessagesListView.ScrollIntoView(target, ScrollIntoViewAlignment.Leading);
        }
        else
        {
            SetActionStatus(Loc.T("Это сообщение выше в истории: прокрутите к нему."));
        }
    }
}
