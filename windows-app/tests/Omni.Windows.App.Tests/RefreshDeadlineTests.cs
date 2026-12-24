using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class RefreshDeadlineTests
{
    private static readonly DateTimeOffset Start = new(2026, 12, 24, 0, 0, 0, TimeSpan.Zero);
    private readonly RefreshDeadline deadline = new(TimeSpan.FromMilliseconds(350), TimeSpan.FromSeconds(2));

    [Fact]
    public void NeverRead_IsDueAtOnce() => Assert.True(deadline.DueAt(0) <= Start);

    [Fact]
    public void NothingChanged_WaitsForTheBackstop()
    {
        deadline.Read(Start, 7);
        Assert.Equal(Start + TimeSpan.FromSeconds(2), deadline.DueAt(7));
    }

    [Fact]
    public void AChange_IsReadAtOnceAfterAQuietSpell_ButNoOftenerThanTheCadence()
    {
        deadline.Read(Start, 7);
        Assert.Equal(Start + TimeSpan.FromMilliseconds(350), deadline.DueAt(8));
        deadline.Read(Start + TimeSpan.FromSeconds(1), 8);
        Assert.Equal(Start + TimeSpan.FromSeconds(3), deadline.DueAt(8));
    }
}
