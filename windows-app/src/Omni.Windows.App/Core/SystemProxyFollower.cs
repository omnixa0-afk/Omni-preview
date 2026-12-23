using System;
using System.Threading.Tasks;

namespace Omni.Windows.App.Core;

/// What the follower drives: the Windows system proxy (<see cref="WindowsSystemProxy"/>), or a fake in
/// tests.
internal interface ISystemProxyTarget
{
    SystemProxyStatus Apply(string host, int port);
    void RestoreIfOurs();
}

/// Keeps the Windows system proxy in step with what the app wants — "point at host:port" or "not
/// ours" — with registry and file work on one background worker at a time. The latest wish wins: a wish
/// that arrives while the worker is busy replaces any older one not yet carried out, so a stale
/// "connected" can never be applied after a newer "not connected". Once <see cref="CloseAndRestore"/>
/// is called, the worker restores as its last act and nothing applies again.
internal sealed class SystemProxyFollower
{
    private readonly ISystemProxyTarget target;
    private readonly Action<string, Exception> traceFailure;
    private readonly object sync = new();
    private (string Host, int Port)? wanted;
    private long generation;
    private bool closed;
    private bool running;
    private Task worker = Task.CompletedTask;
    // The server the worker applied, or null. Touched only by the worker.
    private string? applied;

    internal SystemProxyFollower(ISystemProxyTarget target, Action<string, Exception> traceFailure)
    {
        this.target = target;
        this.traceFailure = traceFailure;
    }

    /// The last Apply's result (null before any, and after a restore), as data for the shell.
    internal SystemProxyStatus? LastStatus { get; private set; }

    /// Want the system proxy at `host:port`, or not ours when `host` is null. Returns at once.
    internal void Want(string? host, int port)
    {
        lock (sync)
        {
            if (closed)
            {
                return;
            }
            wanted = host is null ? null : (host, port);
            generation++;
            StartIfIdle();
        }
    }

    /// The app is closing: stop following and restore, after whatever the worker is doing now. Waits
    /// up to `wait` for that; if it takes longer the worker still restores when its current step ends,
    /// and nothing can apply after it.
    internal bool CloseAndRestore(TimeSpan wait)
    {
        Task running;
        lock (sync)
        {
            closed = true;
            generation++;
            StartIfIdle();
            running = worker;
        }
        return running.Wait(wait);
    }

    private void StartIfIdle()
    {
        if (!running)
        {
            running = true;
            worker = Task.Run(Run);
        }
    }

    private void Run()
    {
        try
        {
            Loop();
        }
        catch (Exception ex)
        {
            // The loop clears `running` itself when it ends normally (atomically with its last check);
            // after a failure it is cleared here so the next wish starts a worker again.
            Trace("worker", ex);
            lock (sync)
            {
                running = false;
            }
        }
    }

    /// A failing trace never takes the worker down.
    private void Trace(string step, Exception ex)
    {
        try
        {
            traceFailure(step, ex);
        }
        catch (Exception)
        {
        }
    }

    private void Loop()
    {
        while (true)
        {
            long seen;
            (string Host, int Port)? want;
            bool closing;
            lock (sync)
            {
                seen = generation;
                want = wanted;
                closing = closed;
            }
            if (closing)
            {
                Restore();
                lock (sync)
                {
                    running = false;
                }
                return;
            }
            if (want is { } server)
            {
                string text = $"{server.Host}:{server.Port}";
                if (text != applied)
                {
                    try
                    {
                        SystemProxyStatus status = target.Apply(server.Host, server.Port);
                        LastStatus = status;
                        applied = status.Outcome == SystemProxyOutcome.Applied ? text : null;
                    }
                    catch (Exception ex)
                    {
                        // Retried on the next wish (the marker, written first, holds the originals).
                        applied = null;
                        Trace("apply", ex);
                    }
                }
            }
            else
            {
                Restore();
            }
            lock (sync)
            {
                if (generation == seen)
                {
                    running = false;
                    return;
                }
            }
        }
    }

    private void Restore()
    {
        try
        {
            target.RestoreIfOurs();
            applied = null;
            LastStatus = null;
        }
        catch (Exception ex)
        {
            // The marker stays; the next wish (or the next start) restores.
            Trace("restore", ex);
        }
    }
}
