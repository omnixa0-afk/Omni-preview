using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;
using Omni.Windows.App.Presentation;
using Xunit;

namespace Omni.Windows.App.Tests;

/// <summary>The one line over the mailboxes on «Связь», and the stops of the storage sliders.</summary>
public sealed class CourierSummaryTests
{
    private static RendezvousProviderDto Box(string host, string status, string mode = "publish_read", string kind = "nostr")
        => new(1, $"wss://{host}", "base", false, mode, kind, true, status, string.Empty, 5);

    [Fact]
    public void All_working_is_one_green_line_with_their_kinds()
    {
        (LinkDot dot, string title, string detail) = MainWindowPresentation.SummarizeCouriers(
            [Box("a.example", "ok"), Box("b.example", "ok"), Box("", "ok", kind: "dht"), Box("c.example", "fail", mode: "off")]);
        Assert.Equal(LinkDot.Good, dot);
        Assert.Contains("3", title);
        Assert.Equal("Nostr, Mainline", detail);
    }

    [Fact]
    public void A_box_in_trouble_is_named_and_an_unused_one_is_not()
    {
        (LinkDot dot, string title, string detail) = MainWindowPresentation.SummarizeCouriers(
            [Box("a.example", "ok"), Box("b.example", "fail"), Box("c.example", "quota"), Box("d.example", "unused")]);
        Assert.Equal(LinkDot.Warning, dot);
        Assert.Contains("2", title);
        Assert.Contains("4", title);
        Assert.Contains("b.example, c.example", detail);
        Assert.DoesNotContain("d.example", detail);
    }

    [Fact]
    public void None_working_is_red_and_none_on_is_said()
    {
        Assert.Equal(LinkDot.Bad, MainWindowPresentation.SummarizeCouriers([Box("a.example", "fail")]).Dot);
        Assert.Equal(LinkDot.Warning, MainWindowPresentation.SummarizeCouriers([Box("a.example", "ok", mode: "off")]).Dot);
        Assert.Equal(LinkDot.Idle, MainWindowPresentation.SummarizeCouriers([Box("a.example", "unused")]).Dot);
    }

    [Fact]
    public void No_limit_is_the_last_stop_and_a_value_of_its_own_gets_one()
    {
        Assert.Equal([1, 3, 7, 0], StopSlider.Stops([1, 3, 7], 0));
        Assert.Equal([1, 3, 5, 7, 0], StopSlider.Stops([1, 3, 7], 5));
    }
}
