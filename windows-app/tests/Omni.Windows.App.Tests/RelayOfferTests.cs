using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class RelayOfferTests
{
    [Fact]
    public void Only_an_address_that_stays_open_counts()
    {
        int checks = 0;
        for (int i = 0; i < RelayOffer.OpenChecksNeeded - 1; i++)
        {
            checks = RelayOffer.Count(checks, open: true);
        }

        Assert.False(Offered(checks));
        Assert.True(Offered(RelayOffer.Count(checks, open: true)));
        Assert.False(Offered(RelayOffer.Count(RelayOffer.Count(checks, open: false), open: true)));
    }

    [Fact]
    public void Nobody_is_asked_who_could_not_or_would_not_be_one()
    {
        Assert.True(Offered(RelayOffer.OpenChecksNeeded));
        Assert.False(Offered(RelayOffer.OpenChecksNeeded, relay: true));
        Assert.False(Offered(RelayOffer.OpenChecksNeeded, usualPrivacy: false));
        Assert.False(Offered(RelayOffer.OpenChecksNeeded, battery: true));
        Assert.False(Offered(RelayOffer.OpenChecksNeeded, cost: LinkCostProbe.Metered));
        Assert.False(Offered(RelayOffer.OpenChecksNeeded, cost: LinkCostProbe.Unknown));
    }

    private static bool Offered(int checks, bool relay = false, bool usualPrivacy = true, bool battery = false, string cost = LinkCostProbe.Unmetered)
        => RelayOffer.IsFor(checks, relay, usualPrivacy, battery, cost);
}
