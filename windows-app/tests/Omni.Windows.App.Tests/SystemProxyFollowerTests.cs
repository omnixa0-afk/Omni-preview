using System.Collections.Generic;
using System.Threading;
using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The follower that keeps the Windows system proxy in step with the app: the latest wish wins, and
/// nothing applies after the final restore.
public sealed class SystemProxyFollowerTests
{
    /// Records every call; an Apply can be held until the test lets it go.
    private sealed class FakeTarget : ISystemProxyTarget
    {
        private readonly object sync = new();
        internal List<string> Calls { get; } = new();
        internal ManualResetEventSlim ApplyEntered { get; } = new(false);
        internal ManualResetEventSlim ReleaseApply { get; } = new(true);
        internal bool ThrowOnNextApply { get; set; }

        public SystemProxyStatus Apply(string host, int port)
        {
            ApplyEntered.Set();
            ReleaseApply.Wait(TimeSpan.FromSeconds(10));
            if (ThrowOnNextApply)
            {
                ThrowOnNextApply = false;
                throw new System.IO.IOException("registry write failed");
            }
            lock (sync)
            {
                Calls.Add($"apply {host}:{port}");
            }
            return new SystemProxyStatus(SystemProxyOutcome.Applied, false);
        }

        public void RestoreIfOurs()
        {
            lock (sync)
            {
                Calls.Add("restore");
            }
        }

        internal string[] Snapshot()
        {
            lock (sync)
            {
                return Calls.ToArray();
            }
        }
    }

    private static SystemProxyFollower Follower(FakeTarget target) => new(target, (_, ex) => throw ex);

    /// While an Apply is in progress, "connected on 2081" then "not connected" arrive: the stale
    /// "connected" is skipped, the last wish (restore) is what happens, and nothing applies after it.
    [Fact]
    public void the_latest_wish_wins_over_older_ones_queued_behind_a_running_step()
    {
        FakeTarget target = new();
        target.ReleaseApply.Reset();
        SystemProxyFollower follower = Follower(target);

        follower.Want("127.0.0.1", 2080);
        Assert.True(target.ApplyEntered.Wait(TimeSpan.FromSeconds(5)));
        follower.Want("127.0.0.1", 2081);
        follower.Want(null, 0);
        target.ReleaseApply.Set();

        Assert.True(follower.CloseAndRestore(TimeSpan.FromSeconds(5)));
        string[] calls = target.Snapshot();
        Assert.Equal("apply 127.0.0.1:2080", calls[0]);
        // The stale 2081 is never applied; only restores follow (one or two, depending on whether the
        // worker reached the "not connected" wish before the close).
        Assert.All(calls[1..], call => Assert.Equal("restore", call));
        Assert.True(calls.Length >= 2);
    }

    /// The final restore waits for a step in progress and comes after it; a wish after closing does
    /// nothing.
    [Fact]
    public void close_restores_after_the_running_step_and_nothing_applies_after_it()
    {
        FakeTarget target = new();
        target.ReleaseApply.Reset();
        SystemProxyFollower follower = Follower(target);

        follower.Want("127.0.0.1", 2080);
        Assert.True(target.ApplyEntered.Wait(TimeSpan.FromSeconds(5)));
        Assert.False(follower.CloseAndRestore(TimeSpan.FromMilliseconds(100)), "the running step holds the close");
        follower.Want("127.0.0.1", 2082);
        target.ReleaseApply.Set();

        SpinWait.SpinUntil(() => target.Snapshot().Length == 2, TimeSpan.FromSeconds(5));
        Thread.Sleep(200);
        Assert.Equal(new[] { "apply 127.0.0.1:2080", "restore" }, target.Snapshot());
    }

    /// The same server twice is applied once.
    [Fact]
    public void the_same_server_is_applied_once()
    {
        FakeTarget target = new();
        SystemProxyFollower follower = Follower(target);

        follower.Want("127.0.0.1", 2080);
        SpinWait.SpinUntil(() => target.Snapshot().Length == 1, TimeSpan.FromSeconds(5));
        follower.Want("127.0.0.1", 2080);
        Assert.True(follower.CloseAndRestore(TimeSpan.FromSeconds(5)));

        Assert.Equal(new[] { "apply 127.0.0.1:2080", "restore" }, target.Snapshot());
    }

    /// A failing step (and a trace that throws) does not stop the follower: the next wish is carried out.
    [Fact]
    public void a_failure_does_not_stop_the_follower()
    {
        FakeTarget target = new() { ThrowOnNextApply = true };
        SystemProxyFollower follower = Follower(target);

        follower.Want("127.0.0.1", 2080);
        SpinWait.SpinUntil(() => target.ApplyEntered.IsSet, TimeSpan.FromSeconds(5));
        follower.Want("127.0.0.1", 2081);
        // Closing is the latest wish and wins over one not carried out yet (by design: a closing app
        // restores rather than applies). So wait for the second wish to land first — with a fixed
        // sleep instead, a loaded full run closed before the worker got to it and the test failed.
        Assert.True(SpinWait.SpinUntil(() => target.Snapshot().Contains("apply 127.0.0.1:2081"), TimeSpan.FromSeconds(5)));
        Assert.True(follower.CloseAndRestore(TimeSpan.FromSeconds(5)));

        Assert.Equal(new[] { "apply 127.0.0.1:2081", "restore" }, target.Snapshot());
    }
}
