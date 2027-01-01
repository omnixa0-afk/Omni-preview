namespace Omni.Windows.App.Presentation;

/// <summary>
/// What a refused workspace action means, in the user's words. The core says why in a stable English
/// phrase (rights, a folder, a version that has not arrived); the shell used to show all of them as
/// «Некорректные входные данные». Unknown phrases are shown as they are, like <see cref="GroupErrorText"/>.
/// </summary>
internal static class WorkspaceErrorText
{
    private static readonly (string Core, string User)[] Known =
    {
        ("wait for the file tree before accepting custody", Loc.N("Дерево файлов проекта ещё не пришло, и его размер неизвестен. Подождите, пока оно придёт от участников, и согласитесь снова.")),
        ("file tree has not arrived yet", Loc.N("Дерево файлов ещё не пришло от участников — попробуйте чуть позже.")),
        ("repository has not arrived yet", Loc.N("Проект ещё не пришёл от участников — попробуйте чуть позже.")),
        ("the proposed version has not arrived yet", Loc.N("Эта версия ещё не пришла — попробуйте чуть позже.")),
        ("this nomination is no longer active", Loc.N("Это предложение стать хранителем уже отменено.")),
        ("no custodian nomination", Loc.N("Вас не предлагали в хранители.")),
        ("choose a folder before accepting custody", Loc.N("Выберите папку для хранения проекта.")),
        ("choose an absolute custody folder", Loc.N("Выберите папку для хранения целиком, с диском (например, D:\\Omni).")),
        ("choose an absolute workspace root folder", Loc.N("Выберите папку целиком, с диском (например, D:\\Omni).")),
        ("choose an absolute project folder", Loc.N("Выберите папку проекта целиком, с диском.")),
        ("choose a project folder", Loc.N("Выберите папку проекта.")),
        ("choose a destination file", Loc.N("Выберите, куда сохранить файл.")),
        ("destination changed", Loc.N("Файл в выбранном месте изменился — выберите место заново.")),
        ("download was cancelled", Loc.N("Загрузка отменена.")),
        ("file content has not been accepted", Loc.N("Содержимое этой версии ещё не принято — скачать его могут автор и хранители.")),
        ("file is not in the version", Loc.N("Этого файла нет в версии.")),
        ("this version is not available for review", Loc.N("Эта версия недоступна для принятия.")),
        ("only an admin appoints custodians", Loc.N("Назначать хранителей может только админ.")),
        ("only an admin dismisses custodians", Loc.N("Снимать хранителей может только админ.")),
        ("only an admin changes file policy", Loc.N("Правила проекта меняет только админ.")),
        ("workspace role does not permit this action", Loc.N("Ваша роль в workspace этого не позволяет.")),
        ("the repository has no folder here", Loc.N("У этого проекта здесь нет папки — сначала «Забрать сюда».")),
        ("the repository holds code", Loc.N("Это проект с кодом: версии сохраняются в git.")),
        ("a version of your own waits for review", Loc.N("Ваша версия этого проекта ещё ждёт принятия. Сначала примите её или нажмите «Вернуть к общей…».")),
        ("the folder was updated meanwhile", Loc.N("Папка проекта обновлялась в это время — повторите.")),
        ("our line holds nothing the shared version does not", Loc.N("Возвращать нечего: в папке уже общая версия.")),
        ("our line is accepted; it joins the shared version", Loc.N("Твою версию уже приняли — она становится общей.")),
        ("the folder is being updated",Loc.N("Папка проекта сейчас обновляется — повторите через минуту.")),
        ("this device keeps the project's history", Loc.N("Этот компьютер хранит историю проекта — сначала откажитесь от хранения в «Хранителях и правилах».")),
        ("only a files project folder can be removed", Loc.N("Убрать так можно только папку проекта с файлами.")),
        ("only an admin or a custodian releases a revision", Loc.N("Выпускать ревизии могут админ и хранители проекта.")),
        ("only an admin or a custodian approves a revision", Loc.N("Одобрять ревизии могут админ и хранители проекта.")),
        ("a revision is approved by someone other than who released it", Loc.N("Ревизию одобряет не тот, кто её выпустил: другой хранитель или админ.")),
        ("this version is not a revision", Loc.N("Эта версия — не ревизия.")),
        ("only an admin turns tasks on", Loc.N("Включает задачи админ workspace.")),
        ("tasks are not turned on in this workspace", Loc.N("Задачи в этом workspace ещё не включены.")),
        ("a task needs a title", Loc.N("У задачи должно быть название — до 200 знаков.")),
        ("no such task", Loc.N("Такой задачи нет — возможно, её ещё не получили отсюда.")),
        ("a task is given to a member of the workspace", Loc.N("Задачу можно дать только участнику workspace.")),
        ("several members have the name", Loc.N("Участников с таким именем несколько. Наберите @ и выберите нужного из списка.")),
        ("a comment is some text", Loc.N("Комментарий — непустой текст до 16 КБ.")),
        ("the task's description is too long", Loc.N("Описание задачи слишком длинное (до 64 КБ).")),
        ("only an admin or a custodian keeps a version for good", Loc.N("Хранить версию навсегда могут отметить админ и хранители проекта.")),
        ("this revision designation is taken", Loc.N("Такое обозначение уже есть у другой ревизии — выберите другое.")),
        ("the version is not an accepted one", Loc.N("Эта версия не принята в проект.")),
        ("the current version already has these files", Loc.N("В текущей версии уже такие же файлы — восстанавливать нечего.")),
        ("invalid revision", Loc.N("Обозначение ревизии — до 16 символов, комментарий — до 1000.")),
        ("only an admin sets how long versions are kept", Loc.N("Правило хранения версий задаёт админ.")),
        ("the version's content was thinned out", Loc.N("Содержимое этой версии не сохранено (прорежено) — восстановить её нельзя.")),
        ("invalid retention rule", Loc.N("Хранить нужно хотя бы последнюю версию; не больше 100 000 версий или дней. Маска — имя файла без папки (*.stl), до 64 символов, не больше 32 масок.")),
        ("choose a folder outside Omni's own data", Loc.N("Выберите папку вне данных Omni.")),
        ("not an active workspace member", Loc.N("Вы больше не участник этого workspace.")),
        ("not an active member of the group", Loc.N("Вы больше не участник этого workspace.")),
        ("unknown workspace", Loc.N("Workspace не найден — возможно, вы из него вышли.")),
        ("no such repository in the workspace", Loc.N("Такого проекта в workspace нет.")),
        ("take the project into a folder first", Loc.N("Сначала заберите проект в папку: в работу берут файл из своей папки.")),
        ("choose the files to take", Loc.N("Выберите файлы, которые берёте в работу.")),
        ("only an admin gives back someone else's file", Loc.N("Снять чужой замок может только админ.")),
        ("the folder holds no version yet", Loc.N("В папке ещё нет версии проекта.")),
        ("invalid file lock", Loc.N("Файл берут в работу не больше чем на неделю.")),
    };

    // «<path>: <why>» — the file first, then what about it.
    private static readonly (string Core, string User)[] AboutFile =
    {
        (": the folder does not hold its latest version yet", Loc.N("В папке ещё не последняя версия {0} — дождитесь обновления папки (закройте файл, если он открыт) и возьмите снова.")),
        (": not in the shared version", Loc.N("{0} нет в общей версии — сначала сохраните версию.")),
        (": not in the folder's version", Loc.N("{0} нет в версии папки.")),
        (": not taken", Loc.N("{0} сейчас не в работе.")),
        (": nothing changed here", Loc.N("{0} у вас не изменён — откладывать нечего.")),
    };

    internal static string ForCoreMessage(string? coreMessage)
    {
        string message = coreMessage?.Trim() ?? string.Empty;
        const string kind = "invalid input: ";
        if (message.StartsWith(kind, StringComparison.OrdinalIgnoreCase)) message = message[kind.Length..];
        int badName = message.IndexOf(": the file name cannot be written on every system", StringComparison.Ordinal);
        if (badName > 0)
        {
            return Loc.F("Имя файла {0} нельзя записать на всех компьютерах — переименуйте его и сохраните снова.", message[..badName]);
        }

        int taken = message.IndexOf(": taken by ", StringComparison.Ordinal);
        int until = message.LastIndexOf(" until ", StringComparison.Ordinal);
        if (taken > 0 && until > taken && long.TryParse(message[(until + 7)..], out long untilMs))
        {
            string holder = message[(taken + 11)..until];
            return Loc.F("{0} в работе у {1} до {2}. Попросите отдать или дождитесь срока.", message[..taken], holder, MainWindowPresentation.FormatMessageTime(untilMs));
        }

        foreach ((string core, string user) in AboutFile)
        {
            int at = message.IndexOf(core, StringComparison.Ordinal);
            if (at > 0)
            {
                return Loc.F(user, message[..at]);
            }
        }

        int open = message.IndexOf(": the file is open in a program", StringComparison.Ordinal);
        if (open > 0)
        {
            return Loc.F("Файл {0} открыт в программе — закройте его и сохраните снова.", message[..open]);
        }

        foreach ((string core, string user) in Known)
        {
            if (message.Contains(core, StringComparison.OrdinalIgnoreCase))
            {
                return Loc.T(user);
            }
        }

        return message.Length == 0 ? Loc.T("Не удалось выполнить действие с проектом.") : $"Workspace: {Loc.Core(message)}";
    }
}
