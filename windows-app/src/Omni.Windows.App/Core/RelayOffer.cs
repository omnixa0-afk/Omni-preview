using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

/// <summary>
/// When to offer «Быть релеем для всех» (docs/decisions/automatic-public-relay.md §8): once, and only to a
/// computer that would be of use — reached from outside, left plugged in, on a link nobody pays by the byte.
/// </summary>
internal static class RelayOffer
{
    /// <summary>Checks in a row that found the address open: a mapping that comes and goes is no relay.</summary>
    internal const int OpenChecksNeeded = 12;

    /// <summary>The count after one more check.</summary>
    internal static int Count(int openChecks, bool open) => open ? Math.Min(openChecks + 1, OpenChecksNeeded) : 0;

    /// <param name="linkCost">What <see cref="LinkCostProbe.Read"/> said.</param>
    /// <param name="usualPrivacy">«Авто»: whoever chose to hide their address does not want it in an open list.</param>
    internal static bool IsFor(int openChecks, bool alreadyRelay, bool usualPrivacy, bool hasBattery, string linkCost)
        => openChecks >= OpenChecksNeeded
            && !alreadyRelay
            && usualPrivacy
            && !hasBattery
            && linkCost == LinkCostProbe.Unmetered;

    /// <summary>A laptop: it sleeps and moves. Unanswered counts as one.</summary>
    internal static bool HasBattery()
    {
        const byte NoSystemBattery = 128;
        return !GetSystemPowerStatus(out PowerStatus status) || status.BatteryFlag != NoSystemBattery;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct PowerStatus
    {
        public byte AcLineStatus;
        public byte BatteryFlag;
        public byte BatteryLifePercent;
        public byte SystemStatusFlag;
        public uint BatteryLifeTime;
        public uint BatteryFullLifeTime;
    }

    [DllImport("kernel32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetSystemPowerStatus(out PowerStatus status);
}
