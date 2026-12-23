using System.Buffers;
using System.Buffers.Binary;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Security.Cryptography;
using System.Text.Json;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Media.Imaging;
using Omni.Windows.App.Core;
using Windows.Graphics.Imaging;
using Windows.Foundation;
using Windows.Media;
using Windows.Media.Capture;
using Windows.Media.Capture.Frames;
using Windows.Media.Devices;
using Windows.Media.MediaProperties;
using WinRT;

namespace Omni.Windows.App.Features.Calls;

// Frame render pipeline: local self-view preview and remote video presentation, including the
// GPU SwapChainPanel renderer (attach / resize / reset) and the software WriteableBitmap fallback.
// Split out of CallVideoService.cs as a partial; same class, identical IL, no behaviour change.
internal sealed partial class CallVideoService
{
    private void QueueLocalPreviewFrame(LocalPreviewFrame? frame)
    {
        if (frame is null)
        {
            return;
        }

        bool shouldStartLoop = false;
        lock (localPreviewSync)
        {
            pendingLocalPreviewFrame?.Dispose();
            pendingLocalPreviewFrame = frame;
            if (localPreviewLoopScheduled == 0)
            {
                localPreviewLoopScheduled = 1;
                shouldStartLoop = true;
            }
        }

        if (shouldStartLoop)
        {
            // Track + cancel so StopAsync awaits clean exit before disposing
            // localPreviewBitmap / Image control.
            // See docs/decisions/csharp-call-task-lifecycle.md (P0 #1).
            CancellationToken loopToken = CallToken;
            Volatile.Write(ref localPreviewLoopTask, Task.Run(() => ProcessLocalPreviewLoopAsync(loopToken)));
        }
    }

    private async Task ProcessLocalPreviewLoopAsync(CancellationToken token)
    {
        while (!token.IsCancellationRequested)
        {
            LocalPreviewFrame? frame;
            lock (localPreviewSync)
            {
                frame = pendingLocalPreviewFrame;
                pendingLocalPreviewFrame = null;
                if (frame is null)
                {
                    localPreviewLoopScheduled = 0;
                    return;
                }
            }

            BgraFrame? preview = null;
            try
            {
                if (!localCameraActive)
                {
                    continue;
                }

                preview = frame.ToBgraFrame();
                await RenderFrameAsync(localPreviewImage, true, preview);
                // Group call (T3b): the SAME preview frame also renders into our own participant
                // tile (registered under GroupSelfTileKey) — the self tile shows the local camera
                // directly, never round-tripping the network. Borrowed frame; disposed below.
                if (coreCall is { IsGroup: true })
                {
                    await RenderIntoGroupTileAsync(GroupSelfTileKey, preview);
                }
            }
            catch (Exception ex)
            {
                RecordError($"Local preview failed: {FormatExceptionForDiagnostics(ex)}");
            }
            finally
            {
                preview?.Dispose();
                frame.Dispose();
            }
        }

        // Cancellation observed — drop any remaining pending frame and clear
        // the scheduled flag so a future call can re-arm the loop.
        lock (localPreviewSync)
        {
            pendingLocalPreviewFrame?.Dispose();
            pendingLocalPreviewFrame = null;
            localPreviewLoopScheduled = 0;
        }
    }

    private void ClearPendingLocalPreviewFrame()
    {
        lock (localPreviewSync)
        {
            pendingLocalPreviewFrame?.Dispose();
            pendingLocalPreviewFrame = null;
        }
    }

    private void QueueRemoteRenderFrame(BgraFrame frame)
    {
        bool shouldStartLoop = false;
        lock (remoteRenderSync)
        {
            pendingRemoteRenderFrame?.Dispose();
            pendingRemoteRenderFrame = frame;
            if (remoteRenderLoopScheduled == 0)
            {
                remoteRenderLoopScheduled = 1;
                shouldStartLoop = true;
            }
        }

        if (shouldStartLoop)
        {
            // Track + cancel so StopAsync awaits clean exit before disposing
            // remoteVideoBitmap / native receiver.
            // See docs/decisions/csharp-call-task-lifecycle.md (P0 #1).
            CancellationToken loopToken = CallToken;
            Volatile.Write(ref remoteRenderLoopTask, Task.Run(() => ProcessRemoteRenderLoopAsync(loopToken)));
        }
    }

    private async Task ProcessRemoteRenderLoopAsync(CancellationToken token)
    {
        while (!token.IsCancellationRequested)
        {
            BgraFrame? frame;
            lock (remoteRenderSync)
            {
                frame = pendingRemoteRenderFrame;
                pendingRemoteRenderFrame = null;
                if (frame is null)
                {
                    remoteRenderLoopScheduled = 0;
                    return;
                }
            }

            try
            {
                await RenderFrameAsync(remoteVideoImage, false, frame);
                Interlocked.Increment(ref framesRendered);
                Interlocked.Exchange(ref lastRemoteFrameRenderedAtMs, Environment.TickCount64);
                PublishDiagnostics();
                PublishStateChanged();
            }
            catch (Exception ex)
            {
                Interlocked.Increment(ref renderStalls);
                RecordError(FormatExceptionForDiagnostics(ex));
            }
            finally
            {
                frame?.Dispose();
            }
        }

        // Cancellation observed — drop pending frame, clear scheduled flag.
        lock (remoteRenderSync)
        {
            pendingRemoteRenderFrame?.Dispose();
            pendingRemoteRenderFrame = null;
            remoteRenderLoopScheduled = 0;
        }
    }

    // Remote video is presented on its OWN thread, clocked by the display — not on the UI thread,
    // and not by the network. Both of those were design errors, and raising the dispatcher priority
    // only softened the first one.
    //
    // Neither Telegram nor Discord paints video from the general UI loop: the frame goes to a
    // surface the compositor owns, on the display's clock, so shell work cannot stall the picture
    // and a burst of packets cannot make it lurch. We had the opposite on both counts. The present
    // sat in the same dispatcher queue as the whole shell — measured on the receiving machine, gaps
    // between presented frames reached 578 ms while the decoder was producing 30 fps — and it was
    // driven from the inbound datagram batch, so frames reached the swapchain in bursts shaped by
    // packet arrival.
    //
    // Nothing in the native layer ever asked for the UI thread. Its D3D11 device is created
    // multithread-protected (the decoder MFT already decodes on its own thread), and the one call
    // that genuinely needs the UI thread is ISwapChainPanelNative::SetSwapChain — the attach, once
    // per receiver session. Present does not.
    //
    // What still runs on the UI thread: binding the swapchain to the panel, and unbinding it. The
    // attach, the resize and the present are the presenter's (CallVideoService.CoreCall.cs): the
    // present goes into a third-party decoder, and one that never returns (Media Foundation HEVC,
    // live 2026-10-17) must not take the window down with it — the core gives such a receiver up.
    //
    // See docs/decisions/video-presentation-thread.md, docs/bugs/hung-decoder-froze-the-app.md.

    private void WireRemoteGpuPanelHandlersOnce()
    {
        if (gpuPanelHandlersWired)
        {
            return;
        }

        gpuPanelHandlersWired = true;
        remoteVideoSwapChainPanel.SizeChanged += OnRemoteSwapChainPanelSizeChanged;
        remoteVideoSwapChainPanel.CompositionScaleChanged += OnRemoteSwapChainPanelCompositionScaleChanged;
    }

    // UI thread. The call's presenter resizes the swapchain on its next tick, so this thread never waits
    // on a receiver.
    private void NotePanelSizing()
    {
        if (coreCall is { } call)
        {
            call.PanelSizing = CurrentPanelSizing();
        }
    }

    private void OnRemoteSwapChainPanelSizeChanged(object sender, SizeChangedEventArgs e)
        => NotePanelSizing();

    private void OnRemoteSwapChainPanelCompositionScaleChanged(SwapChainPanel sender, object args)
        => NotePanelSizing();

    // UI thread. The swapchain backbuffer is sized to the panel's physical pixels, and the
    // presentation matrix is the inverse of its composition scale: the panel lays the swapchain
    // out in DIPs and applies its DPI scale on top, so backbuffer x matrix must be the panel's DIP
    // size — otherwise a 125% window draws the picture 1.25x too large and clips its right and
    // bottom edges (bug 2026-11-19: screen share at 125%, cursor off target). Falls back to
    // 1280x720 before the panel is laid out; the first SizeChanged corrects the size.
    internal static (int Width, int Height, float MatrixX, float MatrixY) ResolveRemoteSwapChainSizing(
        double logicalWidth,
        double logicalHeight,
        float scaleX,
        float scaleY)
    {
        // A compositor that reports no scale yet must not divide by zero: treat it as 100%.
        float effectiveScaleX = scaleX > 0f ? scaleX : 1f;
        float effectiveScaleY = scaleY > 0f ? scaleY : 1f;
        int pixelWidth = (int)Math.Round(logicalWidth * effectiveScaleX);
        int pixelHeight = (int)Math.Round(logicalHeight * effectiveScaleY);
        if (pixelWidth < 16 || pixelHeight < 16)
        {
            pixelWidth = 1280;
            pixelHeight = 720;
        }

        pixelWidth = Math.Clamp(pixelWidth, 16, 7680);
        pixelHeight = Math.Clamp(pixelHeight, 16, 4320);
        return (pixelWidth, pixelHeight, 1f / effectiveScaleX, 1f / effectiveScaleY);
    }

    private (int Width, int Height, float MatrixX, float MatrixY) ResolveRemoteSwapChainSizing()
        => ResolveRemoteSwapChainSizing(
            remoteVideoSwapChainPanel.ActualWidth,
            remoteVideoSwapChainPanel.ActualHeight,
            remoteVideoSwapChainPanel.CompositionScaleX,
            remoteVideoSwapChainPanel.CompositionScaleY);

    // UI thread. Unbinds the panel from the swapchain and resets the GPU path to the software
    // fallback. Called on call teardown. The native renderer's swapchain ref is released when the
    // receiver session is disposed (SessionDestroy), so the swapchain object is freed once the
    // panel drops its ref here.
    private int? ResetRemoteGpuRenderer()
    {
        int? unbindHr = null;
        try
        {
            unbindHr = remoteSwapChainPanelNative?.SetSwapChain(IntPtr.Zero);
        }
        catch (Exception ex)
        {
            unbindHr = ex.HResult;
            RecordError($"GPU renderer unbind failed: {FormatExceptionForDiagnostics(ex)}");
        }

        remoteVideoSwapChainPanel.Visibility = Visibility.Collapsed;
        remoteVideoImage.Visibility = Visibility.Visible;
        return unbindHr;
    }

    private void ClearPendingRemoteRenderFrame()
    {
        lock (remoteRenderSync)
        {
            pendingRemoteRenderFrame?.Dispose();
            pendingRemoteRenderFrame = null;
        }
    }
}
