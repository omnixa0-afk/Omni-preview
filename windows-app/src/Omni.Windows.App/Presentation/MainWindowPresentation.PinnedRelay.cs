using Microsoft.UI.Xaml.Controls;

namespace Omni.Windows.App.Presentation;

// The banner over «Публичные релеи» while the profile goes through a pinned relay
// (docs/decisions/public-relay-directory.md, stage 3): is it holding, and what happens while it is not.
internal static partial class MainWindowPresentation
{
    public static (InfoBarSeverity Severity, string Message) DescribePinnedRelay(
        bool linked,
        long? lostSecs,
        bool keepAddressHidden,
        bool always)
    {
        if (linked)
        {
            return (InfoBarSeverity.Success,
                Loc.T("Связь идёт только через него, напрямую — нет: собеседники не видят ваш адрес."));
        }

        if (lostSecs is not { } secs)
        {
            return (InfoBarSeverity.Informational, Loc.T("Подключаюсь к релею…"));
        }

        string since = secs < 60 ? Loc.T("меньше минуты") : secs < 3600 ? Loc.F("{0} мин", secs / 60) : Loc.F("{0} ч", secs / 3600);
        string back = always
            ? Loc.T(" Пробую снова и ищу его в каталоге — вернусь, как только он появится.")
            : Loc.T(" Пробую снова — вернусь, как только он ответит.");
        return keepAddressHidden
            ? (InfoBarSeverity.Warning,
                Loc.F("Релей не отвечает {0}. Адрес не открываю: сообщения подождут, звонков пока не будет.{1}", since, back))
            : (InfoBarSeverity.Warning,
                Loc.F("Релей не отвечает {0}. Пока его нет, связь идёт как обычно — и напрямую тоже.{1}", since, back));
    }
}
