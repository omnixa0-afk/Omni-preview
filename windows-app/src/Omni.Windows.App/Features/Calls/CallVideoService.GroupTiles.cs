using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

// A group call's tiles: each sender's picture into the Image its tile registered, and who is speaking.
// Tiles are small, so they are drawn in software (a WriteableBitmap), not through a swapchain.
internal sealed partial class CallVideoService
{
    /// Our own tile: the local preview, never round-tripped through the network. Other tiles are named
    /// by the sender tag (lowercase hex).
    internal const string GroupSelfTileKey = "self";

    private sealed class GroupTileTarget
    {
        public Image? Image;
        public WriteableBitmap? Bitmap;
    }

    private readonly object groupTileSync = new();
    private readonly Dictionary<string, GroupTileTarget> groupTiles = new(StringComparer.OrdinalIgnoreCase);

    // UI thread only: one reading serves every tile of a pass.
    private RustBridge.CallMediaGroupLevels? groupLevels;
    private long groupLevelsReadAtMs;

    /// Start media for a group call. `groupDialogKey` is `group:<id>`: the core routes it through the
    /// group's peer-SFU path and picks the format itself (docs/decisions/call-media-in-core.md, «Группы»).
    internal Task StartGroupMediaAsync(string groupDialogKey)
        => StartCoreCallAsync(groupDialogKey, startMuted: false);

    /// Register (or replace) the Image a participant tile renders into. Called from the tile's
    /// Loaded handler on every tiles rebuild — replacing drops the stale bitmap so a fresh one
    /// binds to the new Image on the next frame.
    internal void RegisterGroupTileImage(string tileKey, Image image)
    {
        if (string.IsNullOrEmpty(tileKey))
        {
            return;
        }

        lock (groupTileSync)
        {
            groupTiles[tileKey] = new GroupTileTarget { Image = image };
        }
    }

    /// The smoothed loudness (0..1) behind a tile: our microphone (0 while muted) or that sender's
    /// sound. 0 for an unknown key. Never throws — polled by the UI.
    internal float ReadGroupTileSpeakingLevel(string tileKey)
    {
        if (coreCall is not { IsGroup: true })
        {
            groupLevels = null;
            return 0f;
        }

        long now = Environment.TickCount64;
        if (now - groupLevelsReadAtMs >= GroupLevelsReadMs)
        {
            groupLevelsReadAtMs = now;
            try
            {
                groupLevels = rustBridge.GetCallMediaGroupLevels() ?? groupLevels;
            }
            catch (Exception ex)
            {
                RecordError($"group levels failed: {FormatExceptionForDiagnostics(ex)}");
            }
        }

        return groupLevels is not { } levels
            ? 0f
            : string.Equals(tileKey, GroupSelfTileKey, StringComparison.OrdinalIgnoreCase)
                ? levels.Own
                : levels.Senders.GetValueOrDefault(tileKey.ToLowerInvariant());
    }

    // Under SnapshotSync. A thread for every receiver that has none yet; the one that drew the sender's
    // previous receiver ends by itself, or never, when it is stuck in that decoder.
    private void StartGroupPresenters(CoreCall call, RustBridge.CallMediaSnapshot snapshot)
    {
        foreach (RustBridge.CallMediaGroupSender sender in snapshot.GroupSenders)
        {
            if (!sender.HasVideo || call.Stop.IsCancellationRequested ||
                (call.GroupPresenterEpochs.TryGetValue(sender.Tag, out ulong drawn) && drawn == sender.Epoch))
            {
                continue;
            }

            call.GroupPresenterEpochs[sender.Tag] = sender.Epoch;
            call.GroupPresenters.RemoveAll(thread => !thread.IsAlive);
            call.GroupPresenters.Add(StartCoreCallThread(
                "omni-group-present",
                () => RunGroupPresenter(call, sender.Tag, sender.Epoch),
                ThreadPriority.Normal));
        }
    }

    // One sender's newest decoded frame into its tile. The thread waits for the UI thread to draw it:
    // a busy UI then skips frames instead of queueing them.
    private void RunGroupPresenter(CoreCall call, string senderTag, ulong epoch)
    {
        CancellationToken token = call.Stop.Token;
        CallMediaLease? lease = null;
        byte[] bgra = [];
        try
        {
            using VideoPresentClock clock = new(token);
            while (clock.WaitForNextTick() &&
                   call.GroupPresenterEpochs.TryGetValue(senderTag, out ulong current) && current == epoch)
            {
                lease ??= rustBridge.AcquireCallMediaGroupReceiverLease(senderTag);
                if (lease is null)
                {
                    continue;
                }

                BgraFrame? newest = null;
                CallMediaCode code;
                while ((code = DrainInto(lease, ref bgra, out int length, out int width, out int height)) == CallMediaCode.Ok)
                {
                    Interlocked.Increment(ref framesReceived);
                    newest = new BgraFrame(width, height, bgra, length, returnToPool: false);
                }

                if (code is CallMediaCode.Retired or CallMediaCode.UnknownLease)
                {
                    lease.Dispose();
                    lease = null;
                }
                else if (code != CallMediaCode.Skipped)
                {
                    Interlocked.Increment(ref renderStalls);
                }

                if (newest is not null)
                {
                    DrawGroupFrame(senderTag, newest, token);
                }
            }
        }
        catch (OperationCanceledException)
        {
            // The call stops.
        }
        catch (Exception ex)
        {
            RecordError($"group presenter stopped: {FormatExceptionForDiagnostics(ex)}");
        }
        finally
        {
            lease?.Dispose();
        }
    }

    private void DrawGroupFrame(string senderTag, BgraFrame frame, CancellationToken token)
    {
        try
        {
            RenderIntoGroupTileAsync(senderTag, frame).Wait(token);
            Interlocked.Increment(ref framesRendered);
            Interlocked.Exchange(ref lastRemoteFrameRenderedAtMs, Environment.TickCount64);
        }
        catch (AggregateException ex)
        {
            RecordError($"group tile failed: {FormatExceptionForDiagnostics(ex.InnerException ?? ex)}");
        }
    }

    /// Blit a frame into a registered tile on the UI thread (the caller keeps the frame). Nothing when
    /// the tile is not there (the call screen is closed, or the member left) or nobody sees the window.
    private Task RenderIntoGroupTileAsync(string tileKey, BgraFrame frame)
        => !windowInSight()
            ? Task.CompletedTask
            : RunOnUiAsync(() =>
            {
                GroupTileTarget? target;
                lock (groupTileSync)
                {
                    groupTiles.TryGetValue(tileKey, out target);
                }

                if (target?.Image is { } image)
                {
                    RenderFrameToImage(image, ref target.Bitmap, frame);
                }
            });
}
