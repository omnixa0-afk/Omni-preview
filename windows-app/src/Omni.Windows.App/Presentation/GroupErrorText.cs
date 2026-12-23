namespace Omni.Windows.App.Presentation;

/// <summary>
/// What a refused group action means, in the user's words. The core decides (rights are checked
/// before a Commit is merged) and says why in a stable English phrase; the shell used to drop that
/// phrase and show a generic "invalid input". Unknown phrases are shown as they are — an honest
/// reason beats a vague one.
/// </summary>
internal static class GroupErrorText
{
    /// An over-long message or caption (16 KB, `CHAT_BODY_MAX_BYTES` / `GROUP_TEXT_MAX_BYTES`).
    internal static string TooLongMessage =>
        Loc.T("Сообщение слишком длинное — больше 16 КБ (около 8 тысяч букв кириллицей). Отправьте текст файлом.");

    // Russian keys (Loc.N), translated when shown: a table built once would keep the language of the start.
    private static readonly (string Core, string User)[] Known =
    {
        ("only an admin may do this", Loc.N("Это может только админ группы.")),
        ("a group keeps at least one admin", Loc.N("В группе должен остаться хотя бы один админ.")),
        ("the last admin must name another admin before leaving", Loc.N("Вы последний админ — назначьте другого админа, прежде чем выйти.")),
        ("not an active member of the group", Loc.N("Вы больше не участник этой группы.")),
        ("unknown group", Loc.N("Группа не найдена — возможно, вы из неё вышли.")),
        ("no such member", Loc.N("Этого участника уже нет в группе.")),
        ("no such invitation", Loc.N("Приглашение больше не действует.")),
        ("no call is going on in this group", Loc.N("В группе сейчас нет звонка.")),
        // Before the empty-body line: both say "message body".
        ("byte limit", Loc.N("Сообщение слишком длинное — больше 16 КБ (около 8 тысяч букв кириллицей). Отправьте текст файлом.")),
        ("caption is too long", Loc.N("Сообщение слишком длинное — больше 16 КБ (около 8 тысяч букв кириллицей). Отправьте текст файлом.")),
        ("message body must not be empty", Loc.N("Введите сообщение.")),
        ("group name must be 1..128 bytes", Loc.N("Название группы пустое или слишком длинное — до 64 букв, эмодзи занимают больше места.")),
        ("group control needs a known contact", Loc.N("Пригласить можно только контакт из вашего списка.")),
        ("contact has no remote account for group control", Loc.N("Этот контакт ещё не подтверждён — пригласить его пока нельзя.")),
    };

    internal static string ForCoreMessage(string? coreMessage)
    {
        string message = coreMessage?.Trim() ?? string.Empty;
        foreach ((string core, string user) in Known)
        {
            if (message.Contains(core, StringComparison.OrdinalIgnoreCase))
            {
                return Loc.T(user);
            }
        }

        return message.Length == 0 ? Loc.T("Не удалось выполнить действие с группой.") : Loc.F("Группа: {0}", Loc.Core(message));
    }
}
