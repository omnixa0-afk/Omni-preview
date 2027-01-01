using System;
using System.Collections.Generic;
using System.Linq;
using Microsoft.UI.Xaml.Media;

namespace Omni.Windows.App.Presentation;

/// <summary>How a mailbox or a relay is doing: the colour of the dot beside it.</summary>
internal enum LinkDot
{
    Idle,
    Good,
    Warning,
    Bad,
}

/// <summary>«Связь»: what the mailboxes are doing, in words and in one line for all of them.</summary>
internal static partial class MainWindowPresentation
{
    internal static Brush LinkDotBrush(LinkDot dot) => PresenceBrush(dot switch
    {
        LinkDot.Good => "SystemFillColorSuccessBrush",
        LinkDot.Warning => "SystemFillColorCautionBrush",
        LinkDot.Bad => "SystemFillColorCriticalBrush",
        _ => "SystemFillColorNeutralBrush",
    });

    /// <summary>The mailbox's title: the host for a web one, Mainline by name.</summary>
    internal static string CourierHost(Core.RendezvousProviderDto courier)
        => courier.Kind == "dht" ? "Mainline"
            : Uri.TryCreate(courier.Url, UriKind.Absolute, out Uri? parsed) ? parsed.Authority
            : courier.Url;

    /// <summary>What the mailbox did last.</summary>
    internal static (LinkDot Dot, string Text) DescribeCourier(Core.RendezvousProviderDto courier)
    {
        if (courier.Mode == "off")
        {
            return (LinkDot.Idle, Loc.T("Выключен"));
        }

        string ago = courier.StatusAgeSecs is long secs ? $" · {AgoText(secs)}" : string.Empty;
        return courier.Status switch
        {
            "ok" => (LinkDot.Good, Loc.F("Работает{0}", ago)),
            "quota" => (LinkDot.Warning, Loc.F("Лимит на сегодня исчерпан — публикации идут через другие ящики{0}", ago)),
            "cooling" => (LinkDot.Warning, Loc.F("Пауза после сбоя, скоро попробуем снова{0}", ago)),
            "fail" => (LinkDot.Bad, Loc.F("Не отвечает{0}", ago)),
            _ => (LinkDot.Idle, Loc.T("Ещё не использовался")),
        };
    }

    /// <summary>All of them in two lines: how many work, and which do not (or of what kinds they are).</summary>
    internal static (LinkDot Dot, string Title, string Detail) SummarizeCouriers(IReadOnlyList<Core.RendezvousProviderDto> couriers)
    {
        List<Core.RendezvousProviderDto> on = couriers.Where(courier => courier.Mode != "off").ToList();
        if (on.Count == 0)
        {
            return (LinkDot.Warning, Loc.T("Все выключены"), Loc.T("Без них друзья не найдут вас через интернет."));
        }

        List<Core.RendezvousProviderDto> troubled = on.Where(courier => courier.Status is "quota" or "cooling" or "fail").ToList();
        string kinds = string.Join(", ", on.Select(courier => courier.Kind switch { "dht" => "Mainline", "ntfy" => "ntfy", _ => "Nostr" }).Distinct());
        if (troubled.Count == 0)
        {
            return on.Any(courier => courier.Status == "ok")
                ? (LinkDot.Good, Loc.F("Работают все: {0}", on.Count), kinds)
                : (LinkDot.Idle, Loc.F("Включено: {0}", on.Count), kinds);
        }

        return (
            troubled.Count == on.Count ? LinkDot.Bad : LinkDot.Warning,
            troubled.Count == on.Count ? Loc.T("Ни один не работает") : Loc.F("Работают {0} из {1}", on.Count - troubled.Count, on.Count),
            Loc.F("Не работают: {0}", string.Join(", ", troubled.Select(CourierHost))));
    }

    private static string AgoText(long secs) => secs switch
    {
        < 60 => Loc.T("только что"),
        < 3600 => Loc.F("{0} мин назад", secs / 60),
        _ => Loc.F("{0} ч назад", secs / 3600),
    };
}
