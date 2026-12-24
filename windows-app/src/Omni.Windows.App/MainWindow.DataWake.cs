using Omni.Windows.App.Core;

namespace Omni.Windows.App;

/// <summary>
/// The core says when something the shell shows changed (<c>omni_data_wait_change</c>), so the refresh
/// loop sleeps while nothing does and reads the moment something did. What each part is read for, and
/// how often at most, is its <see cref="RefreshDeadline"/>.
/// </summary>
public sealed partial class MainWindow
{
    private const uint DataWakeTimeoutMs = 30_000;
    /// A burst of writes (a history sync) wakes the loop this often at most.
    private const int DataWakePauseMs = 100;
    private Thread? dataWakeThread;
    private long dataRevision;

    private ulong DataRevision => (ulong)Volatile.Read(ref dataRevision);

    private bool toldCoreInSight = true;

    /// The core's workers look around less often while nobody sees the window (as on Android).
    private void TellCoreWhetherInSight(bool inSight)
    {
        if (inSight == toldCoreInSight)
        {
            return;
        }

        toldCoreInSight = inSight;
        NativeMethods.omni_app_background(inSight ? 0 : 1);
        AppTrace.Write("app/background", inSight ? "window in sight" : "window out of sight: the core slows down");
    }

    private void StartDataChangeWatcher()
    {
        if (dataWakeThread is not null)
        {
            return;
        }

        dataWakeThread = new Thread(() =>
        {
            while (!shutdownStarted)
            {
                ulong next = NativeMethods.omni_data_wait_change(DataRevision, DataWakeTimeoutMs);
                if (next == DataRevision)
                {
                    continue; // timed out: nothing changed
                }

                Volatile.Write(ref dataRevision, (long)next);
                ReleaseRefreshLoopWakeSignal();
                Thread.Sleep(DataWakePauseMs);
            }
        })
        {
            IsBackground = true,
            Name = "omni-data-wake",
        };
        dataWakeThread.Start();
    }
}
