using System.Threading.Channels;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class ScreenControlViewerTests
{
    private static readonly TimeSpan TimeoutLimit = TimeSpan.FromSeconds(5);

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public async Task Last_move_keeps_the_first_deadline_even_during_a_send(bool duringSend)
    {
        var clock = new ManualClock();
        var batches = Channel.CreateUnbounded<ushort>();
        using var release = new ManualResetEventSlim();
        using var viewer = new ScreenControlViewer("dialog", null, clock, (point, _) =>
        {
            batches.Writer.TryWrite(point!.Value.X);
            if (duringSend && point.Value.X == 0)
            {
                release.Wait(TimeoutLimit);
            }
        });

        viewer.PointerAt(0, 0);
        Assert.Equal((ushort)0, await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit));
        clock.Now = 6;
        viewer.PointerAt(0.5, 0);
        release.Set();
        var wake = await clock.Wakes.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        Assert.Equal(TimeSpan.FromMilliseconds(10), wake.Delay);
        clock.Now = 12;
        viewer.PointerAt(1, 0);
        Assert.False(clock.Wakes.Reader.TryRead(out _));
        Assert.False(batches.Reader.TryRead(out _));

        clock.Now = 16;
        wake.Fire();
        Assert.Equal(ushort.MaxValue, await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit));
    }

    [Fact]
    public async Task Button_includes_pending_position_and_stopping_releases_it_once()
    {
        var clock = new ManualClock();
        var batches = Channel.CreateUnbounded<(ushort X, IReadOnlyList<ScreenInputEventDto> Events)>();
        using var viewer = new ScreenControlViewer("dialog", null, clock,
            (point, events) => batches.Writer.TryWrite((point!.Value.X, events)));
        viewer.PointerAt(0, 0);
        await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        clock.Now = 6;
        viewer.PointerAt(1, 0);
        var wake = await clock.Wakes.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        viewer.Button("left", true);
        var down = await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        Assert.Equal(ushort.MaxValue, down.X);
        Assert.Equal(ScreenInputEventDto.ButtonEvent("left", true), Assert.Single(down.Events));
        viewer.Dispose();
        var up = await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        Assert.Equal(ScreenInputEventDto.ButtonEvent("left", false), Assert.Single(up.Events));
        Assert.True(SpinWait.SpinUntil(() => viewer.Diagnostics == "sent=3 failed=0", TimeoutLimit));
        clock.Now = 16;
        wake.Fire(); // A callback already queued when the viewer stopped.
        clock.Now = 100;
        clock.KeepAlive!();
        Assert.Equal("sent=3 failed=0", viewer.Diagnostics);
    }

    [Fact]
    public async Task Stop_during_send_flushes_release_and_last_position_once()
    {
        var clock = new ManualClock();
        using var unblock = new ManualResetEventSlim();
        var batches = Channel.CreateUnbounded<(ushort? X, IReadOnlyList<ScreenInputEventDto> Events)>();
        using var viewer = new ScreenControlViewer("dialog", null, clock, (point, events) =>
        {
            batches.Writer.TryWrite((point?.X, events));
            if (point is null) unblock.Wait(TimeoutLimit);
        });
        viewer.Button("left", true);
        var press = await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        Assert.Equal(ScreenInputEventDto.ButtonEvent("left", true), Assert.Single(press.Events));
        viewer.PointerAt(1, 0);
        viewer.Dispose();
        clock.KeepAlive!();
        unblock.Set();
        var release = await batches.Reader.ReadAsync().AsTask().WaitAsync(TimeoutLimit);
        Assert.Equal(ushort.MaxValue, release.X);
        Assert.Equal(ScreenInputEventDto.ButtonEvent("left", false), Assert.Single(release.Events));
        Assert.True(SpinWait.SpinUntil(() => viewer.Diagnostics == "sent=2 failed=0", TimeoutLimit));
        Assert.False(clock.Wakes.Reader.TryRead(out _));
    }

    private sealed class ManualClock : TimeProvider
    {
        public long Now;
        public override long TimestampFrequency => 1000;
        public override long GetTimestamp() => Now;
        public readonly Channel<(TimeSpan Delay, Action Fire)> Wakes = Channel.CreateUnbounded<(TimeSpan, Action)>();
        public Action? KeepAlive;

        public override ITimer CreateTimer(TimerCallback callback, object? state, TimeSpan dueTime, TimeSpan period)
        {
            void Fire() => callback(state);
            if (period != Timeout.InfiniteTimeSpan)
            {
                KeepAlive = Fire;
            }
            return new ManualTimer((delay, _) => Wakes.Writer.TryWrite((delay, Fire)));
        }

        private sealed class ManualTimer(Func<TimeSpan, TimeSpan, bool> change) : ITimer
        {
            public bool Change(TimeSpan dueTime, TimeSpan period) => change(dueTime, period);
            public void Dispose() { }
            public ValueTask DisposeAsync() => ValueTask.CompletedTask;
        }
    }
}
