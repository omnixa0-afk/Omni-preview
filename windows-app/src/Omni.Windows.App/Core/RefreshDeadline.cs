namespace Omni.Windows.App.Core;

/// <summary>
/// When one part of the screen is read from the core again: no more often than every
/// <paramref name="cadence"/>, and only once something changed since the last read
/// (<c>omni_data_wait_change</c>) — or <paramref name="backstop"/> after it, for what no change tells of.
/// </summary>
internal sealed class RefreshDeadline(TimeSpan cadence, TimeSpan backstop)
{
    private DateTimeOffset? readAt;
    private ulong seen;

    /// <summary>When to read again, with the data at <paramref name="revision"/>.</summary>
    internal DateTimeOffset DueAt(ulong revision) => readAt is not { } at
        ? DateTimeOffset.MinValue
        : at + (revision == seen ? backstop : cadence);

    /// <summary>Read now. The revision is the one before the read: a change during it brings another.</summary>
    internal void Read(DateTimeOffset now, ulong revision)
    {
        readAt = now;
        seen = revision;
    }
}
