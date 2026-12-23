using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Chats;

namespace Omni.Windows.App.Presentation;

internal static partial class MainWindowPresentation
{
    public static string MapMessageStatus(string status)
        => status.ToLowerInvariant() switch
        {
            "queued" => Loc.T("В очереди"),
            "sending" => Loc.T("Отправляется"),
            "sent" => Loc.T("Отправлено, ждём подтверждения"),
            "delivered" => Loc.T("Доставлено"),
            "retrying" => Loc.T("Повторная отправка"),
            "failed" => Loc.T("Ошибка отправки"),
            "expired" => Loc.T("Срок ожидания истёк"),
            _ => Loc.T("Неизвестный статус"),
        };

    internal static MessageDeliveryVisualState MapMessageDeliveryVisualState(string status)
        => status.ToLowerInvariant() switch
        {
            "queued" or "sending" or "retrying" => MessageDeliveryVisualState.Pending,
            "sent" => MessageDeliveryVisualState.Sent,
            "delivered" => MessageDeliveryVisualState.Delivered,
            "failed" or "expired" => MessageDeliveryVisualState.Error,
            _ => MessageDeliveryVisualState.None,
        };

    internal static string BuildMessageDeliveryPrimaryGlyph(MessageDeliveryVisualState state)
        => state switch
        {
            MessageDeliveryVisualState.Pending => "\uE823",
            MessageDeliveryVisualState.Sent => "\uE8FB",
            MessageDeliveryVisualState.Delivered => "\uE8FB",
            MessageDeliveryVisualState.Error => "\uE8C9",
            MessageDeliveryVisualState.Read => "\uE8FB",
            _ => string.Empty,
        };

    internal static string BuildMessageDeliverySecondaryGlyph(MessageDeliveryVisualState state)
        => state is MessageDeliveryVisualState.Delivered or MessageDeliveryVisualState.Read
            ? "\uE8FB"
            : string.Empty;

    internal static Visibility BuildMessageDeliveryIndicatorVisibility(bool outgoing, MessageDeliveryVisualState state)
        => outgoing && state != MessageDeliveryVisualState.None
            ? Visibility.Visible
            : Visibility.Collapsed;

    internal static Visibility BuildMessageDeliveryNeutralVisibility(bool outgoing, MessageDeliveryVisualState state)
        => outgoing && state != MessageDeliveryVisualState.None && state != MessageDeliveryVisualState.Error
            ? Visibility.Visible
            : Visibility.Collapsed;

    internal static Visibility BuildMessageDeliveryErrorVisibility(bool outgoing, MessageDeliveryVisualState state)
        => outgoing && state == MessageDeliveryVisualState.Error
            ? Visibility.Visible
            : Visibility.Collapsed;

    internal static Visibility BuildMessageDeliverySecondaryGlyphVisibility(MessageDeliveryVisualState state)
        => state is MessageDeliveryVisualState.Delivered or MessageDeliveryVisualState.Read
            ? Visibility.Visible
            : Visibility.Collapsed;

    internal static Thickness BuildMessageDeliveryPrimaryGlyphMargin(MessageDeliveryVisualState state)
        => state is MessageDeliveryVisualState.Delivered or MessageDeliveryVisualState.Read
            ? new Thickness(-4, 0, 4, 0)
            : new Thickness(0);

    internal static Thickness BuildMessageDeliverySecondaryGlyphMargin(MessageDeliveryVisualState state)
        => state is MessageDeliveryVisualState.Delivered or MessageDeliveryVisualState.Read
            ? new Thickness(4, 0, -4, 0)
            : new Thickness(0);

    internal static bool IsMessageDeliveryError(MessageDeliveryVisualState state)
        => state == MessageDeliveryVisualState.Error;

    internal static string BuildMessageDeliveryToolTipText(string? semanticStatusText)
        => semanticStatusText ?? string.Empty;

    internal static string BuildMessageDeliveryAutomationName(string? semanticStatusText)
        => string.IsNullOrWhiteSpace(semanticStatusText)
            ? string.Empty
            : Loc.F("Статус сообщения: {0}", semanticStatusText);

    internal static double CalculateTranscriptBubbleMaxWidth(double hostWidth, double horizontalPadding)
    {
        if (double.IsNaN(hostWidth) || double.IsInfinity(hostWidth) || hostWidth <= 0d)
        {
            return TranscriptBubbleMaxWidthHardCap;
        }

        if (double.IsNaN(horizontalPadding) || double.IsInfinity(horizontalPadding))
        {
            horizontalPadding = 0d;
        }

        double availableWidth = hostWidth - Math.Max(0d, horizontalPadding);
        if (availableWidth <= 0d)
        {
            return TranscriptBubbleMaxWidthHardCap;
        }

        return Math.Min(TranscriptBubbleMaxWidthHardCap, availableWidth * TranscriptBubbleWidthFactor);
    }

    internal static ChatMessageListItem CreateChatItem(
        ChatMessageRecord message,
        MessageSecurityDetails? securityDetails,
        ChatSecuritySummary? chatSecuritySummary,
        ContactCardSnapshot? linkedContact)
    {
        ChatMessageListItem item = new(message.Id);
        item.ApplyFrom(message, securityDetails, chatSecuritySummary, linkedContact);
        return item;
    }

    public static string BuildChatSecuritySummary(ChatSecuritySummary? summary, ContactCardSnapshot? card)
    {
        if (summary is null)
        {
            return Loc.T("Данные безопасности для текущего диалога пока недоступны.");
        }

        List<string> lines =
        [
            Loc.F("Статус соединения: {0}", BuildChatConnectionStatus(summary, card)),
            Loc.F("Шифрование канала: {0}", (summary.UsesEncryptedTransport ? Loc.T("включено") : Loc.T("не включено"))),
            Loc.F("Сессия: {0}", (summary.HasEstablishedSession ? Loc.T("готова") : Loc.T("ещё не установлена"))),
            Loc.F("Состояние bootstrap: {0}", MapSessionState(summary.SessionState)),
            Loc.F("Последняя активность сессии: {0}", (summary.LastSessionUpdateUnixMs.HasValue ? FormatTimestamp(summary.LastSessionUpdateUnixMs.Value) : Loc.T("нет"))),
            Loc.F("Состояние доверия: {0}", MapTrustState(card?.TrustState ?? summary.TrustState ?? "unverified")),
            Loc.F("Предупреждение безопасности: {0}", MapSecurityWarning(summary.Warning)),
        ];

        if (!string.IsNullOrWhiteSpace(summary.RemoteAccountId))
        {
            lines.Add(Loc.F("Удалённый аккаунт: {0}", summary.RemoteAccountId));
        }

        if (!string.IsNullOrWhiteSpace(summary.RemoteDeviceId))
        {
            lines.Add(Loc.F("Удалённое устройство: {0}", summary.RemoteDeviceId));
        }

        return string.Join('\n', lines);
    }

    public static string BuildChatConnectionStatus(ChatSecuritySummary? summary, ContactCardSnapshot? card)
    {
        if (summary is null)
        {
            return Loc.T("Статус: диалог не выбран");
        }

        if (card is null)
        {
            return Loc.T("Статус: диалог не привязан");
        }

        if (card.Contact.RelationshipState.Equals("declined", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.T("Статус: контакт отклонён");
        }

        if (card.Contact.RelationshipState.Equals("pending", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.F("Статус: {0}", BuildPendingContactStatus(card.Contact).ToLowerInvariant());
        }

        if ((summary.Warning ?? string.Empty).ToLowerInvariant() is "blockedcontact" or "blocked_contact")
        {
            return Loc.T("Статус: контакт отклонён");
        }

        if (IsAccountDialogAwaitingFirstConnection(summary, card))
        {
            return Loc.T("Статус: ждём первое подключение");
        }

        if (summary.HasEstablishedSession)
        {
            return Loc.T("Статус: зашифровано");
        }

        if (summary.HasRemotePrekeyBundle)
        {
            return Loc.T("Статус: подключение");
        }

        return Loc.T("Статус: обмен ключами");
    }

    public static string BuildSecurityDiagnostics(ChatSecuritySummary? summary, ContactCardSnapshot? card)
    {
        if (summary is null)
        {
            return Loc.T("Для текущего диалога ещё нет сводки безопасности.");
        }

        return Loc.F("Состояние доверия: {0}\n", MapTrustState(card?.TrustState ?? summary.TrustState ?? "unverified")) +
               Loc.F("Предупреждение безопасности: {0}\n", MapSecurityWarning(summary.Warning)) +
               Loc.F("Статус соединения: {0}\n", BuildChatConnectionStatus(summary, card)) +
               Loc.F("Сессия присутствует: {0}\n", (summary.HasEstablishedSession ? Loc.T("да") : Loc.T("нет"))) +
               Loc.F("Состояние bootstrap: {0}\n", MapSessionState(summary.SessionState)) +
               Loc.F("Последняя активность сессии: {0}\n", (summary.LastSessionUpdateUnixMs.HasValue ? FormatTimestamp(summary.LastSessionUpdateUnixMs.Value) : Loc.T("нет"))) +
               Loc.F("Шифрование канала: {0}", (summary.UsesEncryptedTransport ? Loc.T("включено") : Loc.T("не включено")));
    }

    public static string BuildQueueDiagnostics(QueueDiagnosticsSnapshot? snapshot, string? currentDialogKey)
    {
        if (snapshot is null)
        {
            return Loc.T("Очередь сообщений недоступна.");
        }

        DialogQueueDiagnostics? currentDialog = string.IsNullOrWhiteSpace(currentDialogKey)
            ? null
            : snapshot.PendingByDialog.FirstOrDefault(item =>
                string.Equals(item.DialogKey, currentDialogKey, StringComparison.OrdinalIgnoreCase));

        List<string> lines =
        [
            Loc.F("Всего в очереди: {0}", snapshot.QueueLength),
            Loc.F("В очереди: {0}", snapshot.QueuedCount),
            Loc.F("Отправляется: {0}", snapshot.SendingCount),
            Loc.F("Ждут подтверждение: {0}", snapshot.SentWaitingAckCount),
            Loc.F("Повторная отправка: {0}", snapshot.RetryingCount),
            Loc.F("Ошибок: {0}", snapshot.FailedCount),
            Loc.F("Последняя ошибка доставки: {0}", FormatOptional(snapshot.LastDeliveryError)),
            Loc.F("Последняя причина сбоя: {0}", FormatFailure(snapshot.LastFailureKind, snapshot.LastFailureMessage)),
        ];

        if (currentDialog is not null)
        {
            lines.Add(string.Empty);
            lines.Add(Loc.T("Текущий диалог:"));
            lines.Add(Loc.F("Ожидают отправку: {0}", currentDialog.PendingCount));
            lines.Add(Loc.F("Ждут подтверждение: {0}", currentDialog.SentWaitingAckCount));
            lines.Add(Loc.F("Повторная отправка: {0}", currentDialog.RetryingCount));
            lines.Add(Loc.F("Ошибок: {0}", currentDialog.FailedCount));
            lines.Add(Loc.F("Причина: {0}", FormatFailure(currentDialog.LastFailureKind, currentDialog.LastFailureMessage)));
        }

        return string.Join('\n', lines);
    }

    private static string BuildMessageDetails(
        ChatMessageRecord message,
        MessageSecurityDetails? securityDetails,
        ChatSecuritySummary? chatSecuritySummary,
        ContactCardSnapshot? linkedContact)
    {
        List<string> lines =
        [
            Loc.F("ID сообщения: {0}", message.Id),
            Loc.F("Ключ диалога: {0}", message.PeerKey),
            Loc.F("Обновлено: {0}", FormatTimestamp(message.UpdatedAtUnixMs)),
            Loc.F("Статус доставки: {0}", MapMessageStatus(message.Status)),
        ];

        if (message.RemoteDeliveredAtUnixMs.HasValue)
        {
            lines.Add(Loc.F("Подтверждение доставки: {0}", FormatTimestamp(message.RemoteDeliveredAtUnixMs.Value)));
        }

        if (securityDetails is not null)
        {
            lines.Add(Loc.F("Шифрование сообщения: {0}", MapEncryptionState(securityDetails.EncryptionState)));
            lines.Add(Loc.F("Тип защищённого сообщения: {0}", MapPayloadKind(securityDetails.PayloadKind)));
            lines.Add(Loc.F("Сессия: {0}", MapSessionState(securityDetails.BootstrapState)));
            lines.Add(Loc.F("Зашифрованные данные в хранилище: {0}", (securityDetails.HasEncryptedPayload ? Loc.T("есть") : Loc.T("нет"))));
            lines.Add(Loc.F("Удалённый аккаунт: {0}", FormatOptional(securityDetails.RemoteAccountId)));
            lines.Add(Loc.F("Удалённое устройство: {0}", FormatOptional(securityDetails.RemoteDeviceLabel ?? securityDetails.RemoteDeviceId)));
            lines.Add(Loc.F("Состояние доверия: {0}", MapTrustState(linkedContact?.TrustState ?? securityDetails.TrustState ?? "unverified")));
        }

        if (chatSecuritySummary is not null)
        {
            lines.Add(Loc.F("Предупреждение безопасности: {0}", MapSecurityWarning(chatSecuritySummary.Warning)));
        }

        if (message.Attachment is not null)
        {
            bool isOutgoingAttachment = message.Direction.Equals("outgoing", StringComparison.OrdinalIgnoreCase);
            lines.Add(Loc.F("Вложение: {0}", message.Attachment.FileName));
            lines.Add(Loc.F("Размер файла: {0}", FormatFileSize(message.Attachment.FileSizeBytes)));
            lines.Add(Loc.F("Режим защиты: {0}", BuildAttachmentProtectionText(message.Attachment)));
            lines.Add(Loc.F("Статус вложения: {0}", BuildAttachmentStatusText(message.Attachment, isOutgoingAttachment)));
        }

        return string.Join('\n', lines);
    }

    public static string FormatFileSize(long bytes)
    {
        double value = bytes;
        string[] units = ["B", "KB", "MB", "GB", "TB"];
        int unitIndex = 0;

        while (value >= 1024d && unitIndex < units.Length - 1)
        {
            value /= 1024d;
            unitIndex++;
        }

        return unitIndex == 0
            ? $"{value:0} {units[unitIndex]}"
            : $"{value:0.0} {units[unitIndex]}";
    }

    // The bar stands while a download runs, waits or is paused. The saved path does not hide it: it
    // names a copy that is already there only once the download is done (the core used to fill it in
    // at the request, and «Сохранить как» lost its bar — 2026-12-05).
    internal static bool ShouldShowAttachmentProgress(AttachmentRecord attachment)
        => IsAttachmentPreparing(attachment) ||
           !attachment.LocalBlobAvailable &&
           (IsAttachmentDownloadRunning(attachment) || IsAttachmentDownloadPaused(attachment) ||
           attachment.State.Equals("verifying", StringComparison.OrdinalIgnoreCase));

    /// A download asked for and not finished: sent for, coming in, or waiting for the link.
    internal static bool IsAttachmentDownloadRunning(AttachmentRecord attachment)
        => attachment.State.Equals("requested", StringComparison.OrdinalIgnoreCase) ||
           attachment.State.Equals("downloading", StringComparison.OrdinalIgnoreCase) ||
           attachment.State.Equals("waiting_for_reconnect", StringComparison.OrdinalIgnoreCase);

    internal static bool IsAttachmentDownloadPaused(AttachmentRecord attachment)
        => attachment.State.Equals("paused", StringComparison.OrdinalIgnoreCase);

    /// Stopping a download, for now or for good: what came in stays for «Продолжить», goes on «Отменить».
    internal static bool CanCancelAttachmentDownload(AttachmentRecord attachment)
        => IsAttachmentDownloadRunning(attachment) || IsAttachmentDownloadPaused(attachment);

    internal static double BuildAttachmentProgressValue(AttachmentRecord attachment)
    {
        if (attachment.FileSizeBytes <= 0)
        {
            return 0d;
        }

        double value = attachment.BytesTransferred * 100d / attachment.FileSizeBytes;
        return Math.Max(0d, Math.Min(100d, value));
    }

    /// Our file whose tree the core is still reading (a big one, in the background): not offered
    /// yet, nothing to save or revoke — only to cancel.
    internal static bool IsAttachmentPreparing(AttachmentRecord attachment)
        => attachment.State.Equals("preparing", StringComparison.OrdinalIgnoreCase);

    internal static bool CanDownloadAttachment(AttachmentRecord attachment)
        => !IsAttachmentPreparing(attachment) &&
           (!string.IsNullOrWhiteSpace(attachment.LocalSavedPath) ||
           !string.IsNullOrWhiteSpace(attachment.LocalCopyPath) ||
           attachment.LocalBlobAvailable ||
           (attachment.RemoteHolderAvailable &&
            !attachment.State.Equals("unavailable", StringComparison.OrdinalIgnoreCase) &&
            !IsAttachmentDownloadRunning(attachment) &&
            !IsAttachmentDownloadPaused(attachment) &&
            !attachment.State.Equals("verifying", StringComparison.OrdinalIgnoreCase)));

    /// Only the one who offered a file takes it back. A copy we downloaded may be served on too (a
    /// group member hands it on, history sync hands it to our other device) — that is not ours to
    /// "revoke" from the sender.
    internal static bool CanRevokeAttachmentAccess(AttachmentRecord attachment)
        => attachment.LocalBlobAvailable &&
           attachment.LocalServingEnabled &&
           !attachment.State.Equals("downloaded", StringComparison.OrdinalIgnoreCase);

    // The pictures the core re-encodes as a photo (omni-storage photo.rs decodes these), and the
    // largest it takes (PHOTO_SOURCE_MAX_BYTES); anything else goes as a file.
    private static readonly string[] PhotoExtensions = [".jpg", ".jpeg", ".png", ".bmp", ".gif", ".webp"];
    internal const long PhotoSourceMaxBytes = 64L * 1024 * 1024;

    /// «1:07», «12:30».
    internal static string FormatVoiceTime(int milliseconds)
    {
        int seconds = Math.Max(0, milliseconds) / 1000;
        return seconds < 3600
            ? $"{seconds / 60}:{seconds % 60:00}"
            : $"{seconds / 3600}:{seconds / 60 % 60:00}:{seconds % 60:00}";
    }

    /// The outline a voice message came with; a broken one draws evenly, like a missing one.
    internal static byte[] DecodeVoiceWaveform(string? base64)
    {
        if (string.IsNullOrEmpty(base64))
        {
            return [];
        }

        try
        {
            return Convert.FromBase64String(base64);
        }
        catch (FormatException)
        {
            return [];
        }
    }

    private const float QuietestVoiceLevel = 0.02f;

    /// Levels sampled while recording into the outline's bars: the loudest of each stretch, the whole
    /// scaled so the loudest bar is full (a quiet voice still draws a shape).
    internal static byte[] BuildVoiceWaveform(IReadOnlyList<float> levels, int bars)
    {
        if (levels.Count == 0 || bars <= 0)
        {
            return [];
        }

        float[] peaks = new float[Math.Min(bars, levels.Count)];
        for (int i = 0; i < levels.Count; i++)
        {
            int bar = (int)((long)i * peaks.Length / levels.Count);
            peaks[bar] = Math.Max(peaks[bar], levels[i]);
        }

        // The floor: a recording of silence or room hum draws low, not as loud as speech.
        float scale = Math.Max(peaks.Max(), QuietestVoiceLevel);
        return peaks.Select(peak => (byte)Math.Clamp((int)(255 * Math.Sqrt(peak / scale)), 0, 255)).ToArray();
    }

    /// On a video in a bubble: its length when it is here; what is left of it, or why it does not come.
    internal static string BuildVideoBadgeText(AttachmentRecord attachment, bool isOutgoing)
    {
        string length = FormatVoiceTime(attachment.Presentation?.DurationMs ?? 0);
        if (ShownFileAwaitsTap(attachment) && attachment.State.Equals("offered", StringComparison.OrdinalIgnoreCase))
        {
            return $"{length} · {FormatFileSize(attachment.FileSizeBytes)}";
        }

        if (attachment.State.Equals("downloading", StringComparison.OrdinalIgnoreCase))
        {
            return Loc.F("{0} из {1}", FormatFileSize(attachment.BytesTransferred), FormatFileSize(attachment.FileSizeBytes));
        }

        bool here = !string.IsNullOrWhiteSpace(attachment.LocalCopyPath) && !IsAttachmentPreparing(attachment);
        return !here && BuildAttachmentStatusText(attachment, isOutgoing) is { Length: > 0 } state ? state : length;
    }

    internal static bool CanSendAsPhoto(string? fileName, long fileSizeBytes)
        => fileSizeBytes is > 0 and <= PhotoSourceMaxBytes &&
           PhotoExtensions.Contains(Path.GetExtension(fileName ?? string.Empty), StringComparer.OrdinalIgnoreCase);

    // A photo's size in a bubble: within 300 x 340, the picture's own shape, at least 120 wide.
    internal const double PhotoBubbleMaxWidth = 300d;
    internal const double PhotoBubbleMaxHeight = 340d;

    internal static (double Width, double Height) FitPhotoInBubble(int width, int height)
    {
        if (width <= 0 || height <= 0)
        {
            return (PhotoBubbleMaxWidth, PhotoBubbleMaxWidth * 0.75);
        }

        double scale = Math.Min(PhotoBubbleMaxWidth / width, PhotoBubbleMaxHeight / height);
        double shownWidth = Math.Max(120d, Math.Round(width * scale));
        // A strip is cropped, not drawn as tall as its sides claim.
        return (shownWidth, Math.Min(PhotoBubbleMaxHeight, Math.Round(shownWidth * height / width)));
    }

    internal static string BuildAttachmentProtectionText(AttachmentRecord attachment)
        => attachment.ContentEncryption switch
        {
            "chacha20_poly1305_v1" => Loc.T("Сквозное шифрование"),
            "e2ee_media" => Loc.T("Сквозное шифрование"),
            null or "" => Loc.T("Режим защиты не указан"),
            _ => Loc.F("Режим: {0}", attachment.ContentEncryption),
        };

    /// A group file: one a member downloaded is handed on to the others (core
    /// `serve_downloaded_attachment`) — say so, not the 1:1 «available at both ends».
    /// A photo, voice or video message that is not here and does not come by itself: a tap fetches it.
    internal static bool ShownFileAwaitsTap(AttachmentRecord attachment)
        => attachment.Presentation is not null &&
           string.IsNullOrWhiteSpace(attachment.LocalCopyPath) &&
           (attachment.State.Equals("offered", StringComparison.OrdinalIgnoreCase) ||
            attachment.State.Equals("failed", StringComparison.OrdinalIgnoreCase));

    internal static string BuildGroupAttachmentStatusText(AttachmentRecord attachment, bool isMine)
        => !isMine &&
           attachment.State.Equals("downloaded", StringComparison.OrdinalIgnoreCase) &&
           attachment.LocalServingEnabled
            ? string.Empty
            : BuildAttachmentStatusText(attachment, isMine);

    // The bubble speaks only when there is something to do or to wait for: «Можно скачать», the
    // download's progress, «Ждём подключения», a failure, a revoked access. A file that is simply here
    // says nothing — «Сохранено локально» stood under every file of a chat (owner, 2026-10-13: UI/UX
    // pass). Empty = the line is hidden.
    internal static string BuildAttachmentStatusText(AttachmentRecord attachment, bool isOutgoing)
    {
        bool hasSavedCopy = !string.IsNullOrWhiteSpace(attachment.LocalSavedPath);

        // The core's `ATTACHMENT_SOURCE_CHANGED`: only sending it anew helps. Before «here», for the
        // sender has the file: the changed one.
        if (attachment.LastError == "source_changed")
        {
            return isOutgoing ? Loc.T("Файл изменился, отправьте ещё раз") : Loc.T("Файл изменился у отправителя");
        }

        bool downloaded = attachment.State.Equals("downloaded", StringComparison.OrdinalIgnoreCase);
        if (hasSavedCopy && (!attachment.LocalServingEnabled || downloaded))
        {
            return attachment.State.Equals("revoked", StringComparison.OrdinalIgnoreCase)
                ? Loc.T("Отправитель закрыл доступ — ваша копия осталась")
                : string.Empty;
        }

        if (attachment.LocalBlobAvailable)
        {
            return attachment.State.Equals("revoked", StringComparison.OrdinalIgnoreCase)
                ? Loc.T("Отправитель закрыл доступ — ваша копия осталась")
                : string.Empty;
        }

        return attachment.State.ToLowerInvariant() switch
        {
            "preparing" => Loc.F("Подготовка {0:0}%", BuildAttachmentProgressValue(attachment)),
            "offered" => Loc.T("Можно скачать"),
            "available" when attachment.RemoteHolderAvailable
                => Loc.T("Можно скачать"),
            "requested" => Loc.T("Запрос отправлен"),
            "downloading" when attachment.SourceCount >= 2
                => Loc.F("Загрузка {0:0}% · источников: {1}", BuildAttachmentProgressValue(attachment), attachment.SourceCount),
            "downloading" => Loc.F("Загрузка {0:0}%", BuildAttachmentProgressValue(attachment)),
            "verifying" => Loc.T("Проверка файла"),
            "waiting_for_reconnect" => Loc.T("Ждём подключения"),
            "paused" => Loc.F("Приостановлено, {0:0}%", BuildAttachmentProgressValue(attachment)),
            "downloaded" => isOutgoing ? Loc.T("Доставлен") : string.Empty,
            "revoked" => Loc.T("Доступ закрыт"),
            // The core's reason is for the logs: the bubble showed «abandoned by sender (TM-005
            // stale-transfer GC)» verbatim (seen 2026-10-10).
            "unavailable" => Loc.T("Файл недоступен"),
            "failed" when attachment.LastError == "cancelled" => Loc.T("Отправка отменена"),
            "failed" => isOutgoing ? Loc.T("Не удалось передать") : Loc.T("Передача прервалась"),
            _ => Loc.T("Вложение доступно"),
        };
    }

    public static string MapChatSessionState(string? state)
        => (state ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "connected" => Loc.T("подключена"),
            "reconnecting" => Loc.T("переподключаемся"),
            "paused" => Loc.T("завершена пользователем"),
            "idle" => Loc.T("ожидание"),
            _ => Loc.T("ожидание"),
        };

    public static string BuildChatSessionPingText(ChatSessionSummary? summary)
        => summary?.LastRoundTripMs is long roundTripMs && roundTripMs >= 0
            ? Loc.F("Пинг: {0} мс", roundTripMs)
            : Loc.T("Пинг: —");

    public static string BuildChatSessionKeepaliveText(ChatSessionSummary? summary, long nowUnixMs)
    {
        if (summary?.LastConfirmedKeepaliveAtUnixMs is not long lastConfirmedKeepaliveAtUnixMs)
        {
            return "Keepalive: —";
        }

        return $"Keepalive: {FormatRelativeAgeFromUnixMs(lastConfirmedKeepaliveAtUnixMs, nowUnixMs)}";
    }

    public static string BuildChatSessionNetworkLabel(
        ChatSessionSummary? summary,
        IReadOnlyList<NetworkInterfaceSnapshot> inventory)
    {
        string? localEndpoint = string.IsNullOrWhiteSpace(summary?.LocalEndpoint)
            ? null
            : summary.LocalEndpoint.Trim();
        string? peerEndpoint = string.IsNullOrWhiteSpace(summary?.PeerEndpoint)
            ? null
            : summary.PeerEndpoint.Trim();

        if (localEndpoint is null && peerEndpoint is null)
        {
            return "—";
        }

        string? localHost = localEndpoint is null ? null : TryExtractEndpointHost(localEndpoint);
        string? peerHost = peerEndpoint is null ? null : TryExtractEndpointHost(peerEndpoint);

        if (IsPublicIpv4InternetHost(peerHost))
        {
            return Loc.T("Интернет");
        }

        if (TryBuildLoopbackNetworkLabel(localHost, peerHost) is string loopbackLabel)
        {
            return loopbackLabel;
        }

        if (TryFindInventoryMatch(localHost, peerHost, inventory) is NetworkInterfaceSnapshot match)
        {
            return BuildNetworkInterfaceLabel(match);
        }

        if (IsIpv6Host(peerHost))
        {
            return "IPv6";
        }

        // ЛОКАЛЬНЫЙ адрес — законный последний ответ: он говорит, ЧЕРЕЗ ЧТО мы вышли, и больше
        // его на экране нигде нет. А вот адрес ПИРА повторять сюда нельзя: он уже стоит в
        // соседнем поле «Endpoint». Здесь стояло `localEndpoint ?? peerEndpoint`, и на живом
        // экране 2026-08-31 вторая половина дала «Сеть: d43dcaae…444 • Endpoint: d43dcaae…444» —
        // одно значение в двух полях подряд, причём не сеть, а адрес УЗЛА (под mesh в
        // `PeerEndpoint` приезжал он, ни одна ветка разбора его не узнавала, и всё сваливалось
        // сюда). Адрес узла в summary чинит ядро; дублирование — вот эта строка.
        return localEndpoint ?? "—";
    }

    /// <summary>
    /// Which of the contact's devices answers, and where it is: a contact with a laptop and a PC is one
    /// chat, and «Пинг 4 мс» read as the far PC when it was the laptop on this very computer (stand,
    /// 2026-10-14). Names of a contact's devices are not known (only ids), so: how many, and where.
    /// </summary>
    public static string? BuildChatSessionPeerDeviceText(
        ChatSessionSummary? summary,
        IReadOnlyList<NetworkInterfaceSnapshot> inventory)
    {
        if (summary?.PeerDeviceCount is not int count || count == 0)
        {
            return null;
        }

        string? peerHost = string.IsNullOrWhiteSpace(summary.PeerEndpoint)
            ? null
            : TryExtractEndpointHost(summary.PeerEndpoint.Trim());
        string? where = peerHost is null
            ? null
            : TryBuildLoopbackNetworkLabel(null, peerHost) is not null ||
              inventory.Any(network => NetworkHasAddress(network, peerHost))
                ? Loc.T("на этом же компьютере")
                : IsPublicIpv4InternetHost(peerHost) || IsIpv6Host(peerHost)
                    ? Loc.T("через интернет")
                    : Loc.T("в локальной сети");
        string which = count > 1 ? Loc.F("одно из {0}", count) : Loc.T("единственное");
        return where is null ? Loc.F("Устройство собеседника: {0}", which) : Loc.F("Устройство собеседника: {0}, {1}", which, where);
    }

    public static string BuildChatSessionEndpointText(ChatSessionSummary? summary)
        => string.IsNullOrWhiteSpace(summary?.PeerEndpoint)
            ? "Endpoint: —"
            : $"Endpoint: {NormalizeEndpointForDisplay(summary.PeerEndpoint)}";

    public static string FormatRelativeAgeFromUnixMs(long? unixMs, long nowUnixMs)
    {
        if (unixMs is not long value)
        {
            return "—";
        }

        long ageMs = Math.Max(0, nowUnixMs - value);
        return FormatAge(ageMs);
    }
}


