using Omni.Windows.App.Core;

namespace Omni.Windows.App.Presentation;

internal static partial class MainWindowPresentation
{
    public static string MapCallState(string state, string direction)
        => (state ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "calling" => Loc.T("Звоним"),
            "ringing" when string.Equals(direction, "incoming", StringComparison.OrdinalIgnoreCase) => Loc.T("Входящий звонок"),
            "ringing" => Loc.T("Ждём ответа"),
            "connecting" => Loc.T("Подключаем медиа"),
            "active" => Loc.T("Разговор идёт"),
            "reconnecting" => Loc.T("Соединение восстанавливается"),
            "ended" => Loc.T("Звонок завершён"),
            _ => Loc.T("Состояние звонка неизвестно"),
        };

    public static string MapCallOutcome(string? outcome)
        => (outcome ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "completed" => Loc.T("Завершён"),
            "declined" => Loc.T("Отклонён"),
            "busy" => Loc.T("Занято"),
            "missed" => Loc.T("Пропущен"),
            "cancelled" => Loc.T("Отменён"),
            "connection_lost" => Loc.T("Соединение потеряно"),
            "failed" => Loc.T("Ошибка звонка"),
            _ => Loc.T("Без итога"),
        };

    public static string MapCallDeclineReason(string? reason)
        => (reason ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "declined" => Loc.T("Отклонён"),
            "busy" => Loc.T("Занято"),
            "not_available" => Loc.T("Недоступен"),
            "security_blocked" => Loc.T("Заблокирован защитой"),
            "already_in_call" => Loc.T("Уже в другом звонке"),
            _ => string.Empty,
        };

    public static string MapCallNetworkQuality(string? quality)
        => (quality ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "good" => Loc.T("Сеть: хорошая"),
            "fair" => Loc.T("Сеть: средняя"),
            "poor" => Loc.T("Сеть: слабая"),
            "recovering" => Loc.T("Сеть: восстанавливается"),
            _ => Loc.T("Сеть: —"),
        };

    public static string BuildCallPartySummary(IReadOnlyList<CallParticipantSummary> participants)
    {
        List<string> remoteLabels = participants
            .Where(participant => !participant.IsLocal)
            .Select(participant =>
                !string.IsNullOrWhiteSpace(participant.DisplayName)
                    ? participant.DisplayName!
                    : Loc.F("Без имени · {0}", ShortAccountId(participant.AccountId)))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToList();
        return remoteLabels.Count == 0
            ? Loc.T("Собеседник")
            : string.Join(", ", remoteLabels);
    }

    public static string BuildCallDurationText(long startedAtUnixMs, long? connectedAtUnixMs, long? endedAtUnixMs)
    {
        long baselineUnixMs = connectedAtUnixMs ?? startedAtUnixMs;
        long finishUnixMs = endedAtUnixMs ?? DateTimeOffset.UtcNow.ToUnixTimeMilliseconds();
        if (finishUnixMs < baselineUnixMs)
        {
            finishUnixMs = baselineUnixMs;
        }

        return FormatDuration(TimeSpan.FromMilliseconds(finishUnixMs - baselineUnixMs));
    }

    public static string BuildCallHistorySummary(CallHistoryEvent history)
    {
        if (history.RemoteControl)
        {
            return BuildRemoteControlHistorySummary(history);
        }

        // A 1:1 chat line: the chat is already WITH the peer, so the line says what kind of call it was,
        // not who — "PC • Завершён • 00:38" read, under the "Вы:" of the preview, as "Вы PC Завершён"
        // (seen live 2026-10-10).
        bool outgoing = string.Equals(history.Direction, "outgoing", StringComparison.OrdinalIgnoreCase);
        string stateText = (history.Outcome ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "missed" => Loc.T("Пропущенный звонок"),
            "cancelled" => Loc.T("Отменённый звонок"),
            "declined" => Loc.T("Отклонённый звонок"),
            "busy" => outgoing ? Loc.T("Исходящий звонок • Занято") : Loc.T("Входящий звонок • Занято"),
            "connection_lost" => (outgoing ? Loc.T("Исходящий звонок") : Loc.T("Входящий звонок")) + Loc.T(" • связь прервалась"),
            "failed" => Loc.T("Звонок не удался"),
            _ => outgoing ? Loc.T("Исходящий звонок") : Loc.T("Входящий звонок"),
        };
        string declineText = MapCallDeclineReason(history.DeclineReason);
        string durationText = history.DurationSeconds.HasValue && history.ConnectedAtUnixMs.HasValue
            ? FormatDuration(TimeSpan.FromSeconds(history.DurationSeconds.Value))
            : string.Empty;
        List<string> parts = [stateText];
        if (!string.IsNullOrWhiteSpace(declineText) &&
            !stateText.Contains(declineText, StringComparison.OrdinalIgnoreCase) &&
            !string.Equals(history.Outcome, "declined", StringComparison.OrdinalIgnoreCase))
        {
            parts.Add(declineText);
        }
        if (!string.IsNullOrWhiteSpace(durationText))
        {
            parts.Add(durationText);
        }

        return string.Join(" • ", parts);
    }

    /// The chat line of a remote-control session (docs/decisions/remote-access-for-contacts.md):
    /// "Сеанс управления 14:02–14:20" when it ran, otherwise how it ended. The bubble's side says who
    /// controlled whom (outgoing — we controlled the peer).
    public static string BuildRemoteControlHistorySummary(CallHistoryEvent history)
    {
        if (history.ConnectedAtUnixMs is long connected && history.EndedAtUnixMs is long ended)
        {
            string from = DateTimeOffset.FromUnixTimeMilliseconds(connected).ToLocalTime().ToString("HH:mm");
            string to = DateTimeOffset.FromUnixTimeMilliseconds(ended).ToLocalTime().ToString("HH:mm");
            return Loc.F("Сеанс управления {0}–{1}", from, to);
        }

        bool weAsked = string.Equals(history.Direction, "outgoing", StringComparison.OrdinalIgnoreCase);
        string outcome = history.DeclineReason == "security_blocked"
            ? Loc.T("доступ не выдан")
            : history.Outcome switch
            {
                // Who asked reads it differently: the asker got no answer; the owner missed a request.
                "missed" or "timeout" => weAsked ? Loc.T("нет ответа") : Loc.T("запрос пропущен"),
                "declined" => weAsked ? Loc.T("отклонён") : Loc.T("вы отклонили"),
                "cancelled" => weAsked ? Loc.T("отменён") : Loc.T("отменён собеседником"),
                _ => MapCallOutcome(history.Outcome).ToLowerInvariant(),
            };
        return Loc.F("Сеанс управления: {0}", outcome);
    }
}


