using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;

namespace Omni.Windows.App.Features.Chats;

internal static class ChatPresentationText
{
    // Empty-state heading (the big line above the prompt). Two variants: no dialog is
    // selected vs. a dialog is open but has no messages yet. Keeps the single empty-state
    // block from showing one fixed heading that only fits one of the two situations.
    // Three cases: chats to choose from; contacts but no conversation yet (Chats lists conversations
    // only, docs/decisions/omni-app-ux.md R1); nobody at all.
    public static string BuildTranscriptSelectionHeading(bool hasChats, bool hasContacts = false)
        => hasChats ? Loc.T("Выберите чат") : hasContacts ? Loc.T("Начните разговор") : Loc.T("Здесь появятся ваши чаты");

    public static string BuildTranscriptEmptyHeading()
        => Loc.T("Пока тихо");

    public static string BuildTranscriptChatSelectionPrompt(bool hasChats, bool hasContacts = false)
        => hasChats
            ? Loc.T("Переписка откроется здесь.")
            : hasContacts
                ? Loc.T("Выберите человека в Контактах и нажмите «Написать» — разговор появится здесь.")
                : Loc.T("Добавьте первый контакт — по приглашению или Omni-ID.");

    public static string BuildTranscriptUnavailableText()
        => Loc.T("История переписки недоступна.");

    public static string BuildTranscriptAwaitingFirstConnectionHistoryText()
        => Loc.T("Контакт сохранён. Переписка начнётся, когда он появится в сети.");

    public static string BuildTranscriptEmptyText()
        => Loc.T("Сообщений пока нет. Напишите первое сообщение, чтобы начать разговор.");

    public static string BuildTranscriptAwaitingFirstConnectionEmptyText()
        => Loc.T("Контакт сохранён локально. Ждём первое подключение, после этого можно будет писать.");

    public static string BuildChatPreviewText(ChatMessageRecord? lastMessage)
    {
        if (lastMessage is null)
        {
            return Loc.T("Сообщений пока нет.");
        }

        bool outgoing = lastMessage.Direction.Equals("outgoing", StringComparison.OrdinalIgnoreCase);
        string body = lastMessage.Body.Trim();
        if (string.IsNullOrWhiteSpace(body) && lastMessage.CallHistoryEvent is not null)
        {
            // The call line names its own direction ("Исходящий звонок"); "Вы:" on top repeats it.
            return MainWindowPresentation.BuildCallHistorySummary(lastMessage.CallHistoryEvent);
        }
        if (string.IsNullOrWhiteSpace(body) && lastMessage.Attachment is not null)
        {
            body = lastMessage.Attachment.Presentation switch
            {
                { IsPhoto: true } => Loc.T("Фото"),
                { IsVideo: true } => Loc.T("Видео"),
                { IsVoice: true } => Loc.T("Голосовое сообщение"),
                { IsVideoNote: true } => Loc.T("Видеосообщение"),
                _ => Loc.F("Файл: {0}", lastMessage.Attachment.FileName),
            };
        }
        if (body.Length > 96)
        {
            body = body[..96] + "…";
        }

        // Omni is 1-on-1, so an incoming message's author is always the peer — whose name is
        // already the chat-list card title. Prefixing the preview with "{peer}: " just repeats
        // it; only tag your own messages ("Вы: …") to distinguish them.
        return outgoing ? Loc.F("Вы: {0}", body) : body;
    }
}
