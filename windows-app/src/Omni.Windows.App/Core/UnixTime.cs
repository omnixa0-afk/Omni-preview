namespace Omni.Windows.App.Core;

/// <summary>Times the core hands over. Many were named by the other side: one no calendar holds threw out
/// of the drawing of a chat and closed the app, so it is taken to the nearest day there is.</summary>
internal static class UnixTime
{
    private static readonly long Latest = new DateTimeOffset(9998, 12, 31, 0, 0, 0, TimeSpan.Zero).ToUnixTimeMilliseconds();

    internal static DateTimeOffset Local(long unixMs)
        => DateTimeOffset.FromUnixTimeMilliseconds(Math.Clamp(unixMs, 0, Latest)).ToLocalTime();
}
