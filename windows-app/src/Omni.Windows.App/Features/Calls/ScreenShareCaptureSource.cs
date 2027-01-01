using System.Runtime.InteropServices;
using Windows.Graphics.Capture;
using Windows.Graphics.DirectX;
using Windows.Graphics.DirectX.Direct3D11;
using Windows.Graphics.Imaging;
using WinRT;
using WinRT.Interop;

namespace Omni.Windows.App.Features.Calls;

// Screen-share capture source (Zoom/Telemost "share screen"): captures a monitor or window the user
// picks and delivers each frame as a BGRA SoftwareBitmap, which CallVideoService feeds into the SAME
// encode+send path as camera frames. Screen sharing broadcasts the screen on the video track INSTEAD
// of the camera (a source swap; see docs/decisions/screen-share.md).
//
// Windows.Graphics.Capture is the modern, consent-based API: GraphicsCapturePicker shows the system
// window/monitor chooser (matching Zoom's picker), and no special app manifest capability is required
// because the user explicitly picks the target. Capture needs an IDirect3DDevice, so this owns a small
// D3D11 device created via the documented DXGI interop (D3D11CreateDevice +
// CreateDirect3D11DeviceFromDXGIDevice). Frames arrive as Direct3D surfaces; we copy each to a BGRA
// SoftwareBitmap (SoftwareBitmap.CreateCopyFromSurfaceAsync) so the rest of the pipeline is unchanged.
internal sealed class ScreenShareCaptureSource : IDisposable
{
    private readonly object sync = new();
    private IDirect3DDevice? device;
    // Read without the lock by the frame handler, which must never wait on `sync`.
    private volatile Direct3D11CaptureFramePool? framePool;
    private GraphicsCaptureSession? session;
    private GraphicsCaptureItem? item;
    private Action<SoftwareBitmap>? onFrame;
    private Action<string>? onError;
    private int frameInFlight;
    // The newest frame that arrived while the previous one was being copied; the copy takes it
    // when it ends. On a still desktop it can be the last change for a long time. It is taken
    // out of the pool at once, so the pool never fills: Windows drops a change that finds no
    // free buffer and raises nothing for it.
    private sealed record PendingFrame(Direct3D11CaptureFrame Frame, Direct3D11CaptureFramePool Pool);
    private PendingFrame? pendingFrame;
    // Taking the newest frame from the pool and setting it aside is one step: handlers may run on
    // several threads at once, and without it an older frame could replace a newer one. Short, and
    // never held together with `sync`.
    private readonly object pendingSync = new();
    // One being copied, one pending, one free for the next change.
    private const int FramePoolBuffers = 3;
    private volatile bool disposed;

    // Frame-rate floor for a STILL screen.
    //
    // Windows.Graphics.Capture delivers a frame only when the captured content CHANGES, which
    // is right for a compositor and wrong for a video call: share a static desktop and the
    // peer gets roughly one frame every couple of seconds — measured 2026-08-11, four small
    // batches in nine seconds against the camera's twelve packets every 400 ms — so the far
    // side sits on a blank placeholder (or, before the staleness fix, on the previous camera
    // picture) and the share looks broken. Re-deliver the last frame at this cadence so the
    // receiver always gets a picture promptly and recovers from loss.
    private const int RepeatIntervalMs = 500;
    private System.Threading.Timer? repeatTimer;
    private SoftwareBitmap? lastFrame;
    // Cumulative for this source. WGC events need not represent distinct images.
    private long arrivals, superseded, resizes, deliveredFrames, repeats;

    internal string CaptureTotals() =>
        $"wgc_events={Interlocked.Read(ref arrivals)} superseded={Interlocked.Read(ref superseded)} " +
        $"resizes={Interlocked.Read(ref resizes)} fresh_callbacks={Interlocked.Read(ref deliveredFrames)} " +
        $"repeats={Interlocked.Read(ref repeats)}";
    private long lastDeliveryAtMs;

    // Show the system picker (monitor/window chooser). `hwnd` is the app window handle the picker
    // anchors to. Returns null if the user cancelled. Must be called on the UI thread.
    internal static async Task<GraphicsCaptureItem?> PickAsync(IntPtr hwnd)
    {
        if (!GraphicsCaptureSession.IsSupported())
        {
            throw new NotSupportedException("Windows.Graphics.Capture is not supported on this system.");
        }

        GraphicsCapturePicker picker = new();
        InitializeWithWindow.Initialize(picker, hwnd);
        return await picker.PickSingleItemAsync();
    }

    internal static bool IsSupported => GraphicsCaptureSession.IsSupported();

    /// <summary>
    /// The primary monitor as a capture target, WITHOUT the system picker.
    ///
    /// Used by approved owner sessions and the UI test channel.
    /// Interactive screen sharing keeps going through <see cref="PickAsync"/>.
    /// See docs/decisions/ui-test-channel.md.
    /// </summary>
    internal static GraphicsCaptureItem CreateForPrimaryMonitor()
    {
        if (!GraphicsCaptureSession.IsSupported())
        {
            throw new NotSupportedException("Windows.Graphics.Capture is not supported on this system.");
        }

        IntPtr monitor = MonitorFromWindow(IntPtr.Zero, MonitorDefaultToPrimary);
        if (monitor == IntPtr.Zero)
        {
            throw new InvalidOperationException("No primary monitor to capture.");
        }

        // IGraphicsCaptureItemInterop lives on the ACTIVATION FACTORY, not on an instance.
        // Called straight through the vtable: this app runs with the CsWinRT projection and
        // built-in COM interop off, so both `GraphicsCaptureItem.As<T>()` and
        // `Marshal.GetObjectForIUnknown` + [ComImport] fail with InvalidCastException here
        // (both were tried). Slot 4 is CreateForMonitor — IUnknown takes 0..2,
        // CreateForWindow is 3.
        return CreateFromHandle(monitor, 4);
    }

    /// <summary>One window by its title, for the UI test channel: a live check that shows a picture of
    /// its own and not what is on the person's screen.</summary>
    internal static GraphicsCaptureItem CreateForWindowTitled(string title)
    {
        IntPtr window = FindWindow(null, title);
        return window != IntPtr.Zero
            ? CreateFromHandle(window, 3)
            : throw new InvalidOperationException($"No window titled '{title}'.");
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode, EntryPoint = "FindWindowW")]
    private static extern IntPtr FindWindow(string? className, string title);

    private static unsafe GraphicsCaptureItem CreateFromHandle(IntPtr handle, int slot)
    {
        const string runtimeClass = "Windows.Graphics.Capture.GraphicsCaptureItem";
        Guid interopIid = new("3628E81B-3CAC-4C60-B7F4-23CE0E0C3356");
        Marshal.ThrowExceptionForHR(
            WindowsCreateString(runtimeClass, runtimeClass.Length, out IntPtr classId));
        try
        {
            Marshal.ThrowExceptionForHR(
                RoGetActivationFactory(classId, ref interopIid, out IntPtr factory));
            if (factory == IntPtr.Zero)
            {
                throw new InvalidOperationException("No GraphicsCaptureItem interop factory.");
            }

            try
            {
                IntPtr* vtable = *(IntPtr**)factory;
                var create =
                    (delegate* unmanaged[Stdcall]<IntPtr, IntPtr, Guid*, IntPtr*, int>)vtable[slot];
                // The ABI IID of IGraphicsCaptureItem. NOT typeof(GraphicsCaptureItem).GUID —
                // that is the managed projection's type guid, and passing it makes
                // the call answer E_NOINTERFACE.
                Guid itemIid = new("79C3F95B-31F7-4EC2-A464-632EF5D30760");
                IntPtr itemPtr;
                Marshal.ThrowExceptionForHR(
                    create(factory, handle, &itemIid, &itemPtr));
                if (itemPtr == IntPtr.Zero)
                {
                    throw new InvalidOperationException("The capture factory returned no item.");
                }

                try
                {
                    return GraphicsCaptureItem.FromAbi(itemPtr);
                }
                finally
                {
                    Marshal.Release(itemPtr);
                }
            }
            finally
            {
                Marshal.Release(factory);
            }
        }
        finally
        {
            WindowsDeleteString(classId);
        }
    }

    /// <summary>
    /// The monitor <paramref name="item"/> is, if it is a whole monitor rather than a window: its
    /// rectangle on the virtual desktop (where remote screen control maps the viewer's pointer).
    ///
    /// The picker does not say what was picked. A capture item made for each monitor is compared with
    /// the picked one by display name and size — a window does not share both with a monitor. See
    /// docs/decisions/remote-screen-control.md («Весь экран или окно»).
    /// </summary>
    internal static SharedMonitor? FindMonitorOf(GraphicsCaptureItem item)
    {
        var monitors = new List<(IntPtr Handle, NativeRect Rect)>();
        EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, (IntPtr monitor, IntPtr _, ref NativeRect rect, IntPtr _) =>
        {
            monitors.Add((monitor, rect));
            return true;
        }, IntPtr.Zero);
        // Two monitors of one model and size look the same to this match: the first wins, and the
        // pointer would land on the other screen. Counted, so the call diagnostics say so.
        SharedMonitor? found = null;
        LastMatches = 0;
        foreach ((IntPtr handle, NativeRect rect) in monitors)
        {
            GraphicsCaptureItem candidate;
            try
            {
                candidate = CreateFromHandle(handle, 4);
            }
            catch (Exception)
            {
                continue; // a monitor that cannot be captured cannot be the picked one either
            }

            if (candidate.DisplayName == item.DisplayName &&
                candidate.Size.Width == item.Size.Width &&
                candidate.Size.Height == item.Size.Height)
            {
                LastMatches++;
                found ??= new SharedMonitor(rect.Left, rect.Top, rect.Right - rect.Left, rect.Bottom - rect.Top);
            }
        }

        return found;
    }

    /// How many monitors looked like the picked one at the last <see cref="FindMonitorOf"/> (1 is sure).
    internal static int LastMatches { get; private set; }

    /// The whole desktop the monitors make, and how many there are: the union of the same rectangles
    /// <see cref="FindMonitorOf"/> gives the shared one, so the two are in one coordinate space whatever
    /// the monitors' scaling (GetSystemMetrics was the second source the pointer was mapped with).
    internal static (SharedMonitor Desktop, int Monitors) VirtualDesktop()
    {
        int left = int.MaxValue, top = int.MaxValue, right = int.MinValue, bottom = int.MinValue, count = 0;
        EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, (IntPtr _, IntPtr _, ref NativeRect rect, IntPtr _) =>
        {
            left = Math.Min(left, rect.Left);
            top = Math.Min(top, rect.Top);
            right = Math.Max(right, rect.Right);
            bottom = Math.Max(bottom, rect.Bottom);
            count++;
            return true;
        }, IntPtr.Zero);
        return count == 0 ? (new SharedMonitor(0, 0, 0, 0), 0) : (new SharedMonitor(left, top, right - left, bottom - top), count);
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct NativeRect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    private delegate bool MonitorEnumProc(IntPtr monitor, IntPtr hdc, ref NativeRect rect, IntPtr data);

    [DllImport("user32.dll")]
    private static extern bool EnumDisplayMonitors(IntPtr hdc, IntPtr clip, MonitorEnumProc callback, IntPtr data);

    private const uint MonitorDefaultToPrimary = 1;

    [DllImport("user32.dll")]
    private static extern IntPtr MonitorFromWindow(IntPtr hwnd, uint dwFlags);

    [DllImport("combase.dll", CharSet = CharSet.Unicode)]
    private static extern int WindowsCreateString(string sourceString, int length, out IntPtr hstring);

    [DllImport("combase.dll")]
    private static extern int WindowsDeleteString(IntPtr hstring);

    [DllImport("combase.dll")]
    private static extern int RoGetActivationFactory(IntPtr activatableClassId, ref Guid iid, out IntPtr factory);

    // Begin capturing `captureItem`. `frameCallback` is invoked (off the UI thread) with a BGRA
    // SoftwareBitmap per frame, which stays OURS: the callback reads it and returns. `errorCallback` reports capture
    // faults (e.g. the shared window closed). Idempotent-safe: call Stop()/Dispose() before re-Start().
    internal void Start(
        GraphicsCaptureItem captureItem,
        Action<SoftwareBitmap> frameCallback,
        Action<string> errorCallback)
    {
        ArgumentNullException.ThrowIfNull(captureItem);
        ArgumentNullException.ThrowIfNull(frameCallback);

        lock (sync)
        {
            if (disposed)
            {
                throw new ObjectDisposedException(nameof(ScreenShareCaptureSource));
            }

            StopLocked();

            item = captureItem;
            onFrame = frameCallback;
            onError = errorCallback;
            device = Direct3D11Interop.CreateDevice();

            // Pool of FramePoolBuffers at the item's current size; BGRA8 matches the encode path's fast copy.
            // FREE-THREADED: `Create` raises FrameArrived through the DispatcherQueue of the thread that
            // made the pool, and a thread-pool thread has none — so a share started off the UI thread
            // (the remote-control owner starts it from Task.Run) got the yellow capture border and
            // never a single frame. Live 2026-10-06: `screen_share=capturing loop=0fps` on a PC whose
            // screen was on and in use; the earlier night reading "monitor is off" was this bug.
            // The handler is already thread-safe (frameInFlight + sync).
            framePool = Direct3D11CaptureFramePool.CreateFreeThreaded(
                device,
                DirectXPixelFormat.B8G8R8A8UIntNormalized,
                numberOfBuffers: FramePoolBuffers,
                captureItem.Size);
            framePool.FrameArrived += OnFrameArrived;

            // If the target closes (window shared then closed), surface it as an error so the caller
            // can stop the share cleanly instead of silently freezing on the last frame.
            captureItem.Closed += OnItemClosed;

            session = framePool.CreateCaptureSession(captureItem);
            session.StartCapture();
            Core.AppTrace.Write("screen/capture", $"session started {captureItem.Size.Width}x{captureItem.Size.Height}");

            lastDeliveryAtMs = Environment.TickCount64;
            repeatTimer = new System.Threading.Timer(
                _ => RepeatLastFrame(),
                null,
                RepeatIntervalMs,
                RepeatIntervalMs);
        }
    }

    private void OnItemClosed(GraphicsCaptureItem sender, object args)
    {
        onError?.Invoke(Loc.T("Источник демонстрации закрыт."));
    }

    /// Re-deliver the most recent frame when the screen has been still. Skips whenever a real
    /// frame arrived within the interval, so a moving screen never pays for this.
    private void RepeatLastFrame()
    {
        SoftwareBitmap? still = null;
        Action<SoftwareBitmap>? callback;
        try
        {
            lock (sync)
            {
                if (disposed ||
                    lastFrame is null ||
                    Environment.TickCount64 - lastDeliveryAtMs < RepeatIntervalMs)
                {
                    return;
                }

                callback = onFrame;
                if (callback is null)
                {
                    return;
                }

                still = lastFrame;
                lastFrame = null;
                lastDeliveryAtMs = Environment.TickCount64;
            }

            Interlocked.Increment(ref repeats);
            callback(still);
        }
        catch (Exception)
        {
            // A repeat is best-effort: the next real frame or the next tick will do. Never let
            // it fault the capture session.
        }
        finally
        {
            KeepForRepeat(still, null);
        }
    }

    /// Whoever delivers a frame has it alone; this puts it back for the repeats, unless a newer one is
    /// there or the capture has moved on. A new frame (with its pool) takes the older one's place.
    private void KeepForRepeat(SoftwareBitmap? frame, Direct3D11CaptureFramePool? newFrom)
    {
        if (frame is null) return;
        SoftwareBitmap? unused = frame;
        lock (sync)
        {
            bool current = !disposed && framePool is not null && (newFrom is null || newFrom == framePool);
            if (current && (newFrom is not null || lastFrame is null))
            {
                unused = lastFrame;
                lastFrame = frame;
            }
        }
        unused?.Dispose();
    }

    private void OnFrameArrived(Direct3D11CaptureFramePool sender, object args)
    {
        if (sender != framePool) return;
        Interlocked.Increment(ref arrivals);
        if (Interlocked.Exchange(ref frameInFlight, 1) == 0)
        {
            _ = ProcessNextFrameAsync(sender);
            return;
        }

        // Busy: hold the newest frame aside and keep a buffer free for the next change.
        PendingFrame? replaced = null;
        lock (pendingSync)
        {
            Direct3D11CaptureFrame? newest;
            try
            {
                newest = TakeNewestFrame(sender);
            }
            catch (Exception)
            {
                return; // the pool is being closed
            }
            if (newest is not null)
            {
                replaced = Interlocked.Exchange(ref pendingFrame, new PendingFrame(newest, sender));
            }
        }
        if (replaced is not null)
        {
            Release(replaced);
            Interlocked.Increment(ref superseded);
        }
        ProcessWaitingFrame();
    }

    private static void Release(PendingFrame? pending)
    {
        try { pending?.Frame.Dispose(); } catch { /* the pool is already closed */ }
    }

    /// The newest frame in the pool; older ones are released unread (realtime: latest wins).
    private Direct3D11CaptureFrame? TakeNewestFrame(Direct3D11CaptureFramePool pool)
    {
        Direct3D11CaptureFrame? frame = pool.TryGetNextFrame();
        try
        {
            while (frame is not null && pool.TryGetNextFrame() is { } newer)
            {
                frame.Dispose();
                frame = newer;
                Interlocked.Increment(ref superseded);
            }
            return frame;
        }
        catch
        {
            frame?.Dispose();
            throw;
        }
    }

    /// Start a copy if a frame is pending and none runs. Both sides publish their own state before
    /// reading the other's (an arrival: pending, then in-flight; a finished copy: in-flight, then
    /// pending), so a frame set aside as a copy ends is never left behind.
    private void ProcessWaitingFrame()
    {
        if (Volatile.Read(ref pendingFrame) is null) return;
        if (Interlocked.Exchange(ref frameInFlight, 1) == 1) return; // the running copy looks again when it ends
        // No lock: this runs on the capture callback, and `sync` is held while sessions are disposed.
        Direct3D11CaptureFramePool? pool = disposed ? null : framePool;
        if (pool is null)
        {
            Release(Interlocked.Exchange(ref pendingFrame, null));
            Interlocked.Exchange(ref frameInFlight, 0);
            return;
        }
        _ = ProcessNextFrameAsync(pool);
    }

    private async Task ProcessNextFrameAsync(Direct3D11CaptureFramePool sender)
    {
        SoftwareBitmap? bitmap = null;
        try
        {
            // Release the WGC frame before recreating the pool or handing the
            // CPU copy to the encoder. Neither should hold a checked-out surface.
            global::Windows.Graphics.SizeInt32 size;
            Direct3D11CaptureFrame? taken = null;
            lock (pendingSync)
            {
                if (Interlocked.Exchange(ref pendingFrame, null) is { } pending)
                {
                    // A frame of a pool replaced by a resize is no use with this one.
                    if (pending.Pool == sender) taken = pending.Frame;
                    else Release(pending);
                }
                try
                {
                    if (TakeNewestFrame(sender) is { } newer)
                    {
                        if (taken is not null)
                        {
                            taken.Dispose();
                            Interlocked.Increment(ref superseded);
                        }
                        taken = newer;
                    }
                }
                catch
                {
                    taken?.Dispose();
                    throw;
                }
            }

            using (var frame = taken)
            {
                if (frame is null) return;
                size = frame.ContentSize;
                if (size.Width <= 0 || size.Height <= 0) return;
                var surface = frame.Surface;
                var texture = surface.Description;
                if (size.Width == texture.Width && size.Height == texture.Height)
                {
                    bitmap = await SoftwareBitmap.CreateCopyFromSurfaceAsync(
                        surface, BitmapAlphaMode.Premultiplied);
                }
            }

            // WGC textures keep the original size until the pool changes. A larger desktop
            // would be clipped and a smaller one would expose undefined pixels.
            if (bitmap is null)
            {
                lock (sync)
                {
                    if (disposed || device is null || item is null || sender != framePool) return;
                    Interlocked.Increment(ref resizes);
                    lastFrame?.Dispose();
                    lastFrame = null;
                    // Recreate alone may deliver nothing on a still desktop until
                    // the next change. A fresh session requests an initial frame.
                    session?.Dispose();
                    sender.FrameArrived -= OnFrameArrived;
                    Release(Interlocked.Exchange(ref pendingFrame, null));
                    sender.Dispose();
                    framePool = Direct3D11CaptureFramePool.CreateFreeThreaded(
                        device, DirectXPixelFormat.B8G8R8A8UIntNormalized, FramePoolBuffers, size);
                    framePool.FrameArrived += OnFrameArrived;
                    session = framePool.CreateCaptureSession(item);
                    session.StartCapture();
                }
                return;
            }

            Action<SoftwareBitmap>? callback;
            lock (sync)
            {
                callback = disposed || sender != framePool ? null : onFrame;
                if (callback is not null) lastDeliveryAtMs = Environment.TickCount64;
            }

            if (callback is null)
            {
                bitmap.Dispose();
                return;
            }

            SoftwareBitmap delivered = bitmap;
            bitmap = null;
            Interlocked.Increment(ref deliveredFrames);
            try
            {
                callback(delivered);
            }
            finally
            {
                // The repeat pump re-delivers it while the screen is still.
                KeepForRepeat(delivered, sender);
            }
        }
        catch (Exception ex)
        {
            bitmap?.Dispose();
            onError?.Invoke(Loc.F("Кадр экрана не захвачен: {0}", ex.Message));
        }
        finally
        {
            Interlocked.Exchange(ref frameInFlight, 0);
            ProcessWaitingFrame();
        }
    }

    internal void Stop()
    {
        lock (sync)
        {
            StopLocked();
        }
    }

    private void StopLocked()
    {
        if (repeatTimer is not null)
        {
            try { repeatTimer.Dispose(); } catch { /* teardown best-effort */ }
            repeatTimer = null;
        }

        if (lastFrame is not null)
        {
            try { lastFrame.Dispose(); } catch { /* teardown best-effort */ }
            lastFrame = null;
        }

        if (framePool is not null) framePool.FrameArrived -= OnFrameArrived;
        if (session is not null)
        {
            try
            {
                session.Dispose();
                Core.AppTrace.Write("screen/capture", "session closed");
            }
            catch (Exception ex)
            {
                Core.AppTrace.WriteFailure("screen/capture", "close session", ex);
            }
            session = null;
        }

        Release(Interlocked.Exchange(ref pendingFrame, null));
        if (framePool is not null)
        {
            try { framePool.Dispose(); } catch { /* teardown best-effort */ }
            framePool = null;
        }

        if (item is not null)
        {
            item.Closed -= OnItemClosed;
            item = null;
        }

        if (device is not null)
        {
            try { (device as IDisposable)?.Dispose(); } catch { /* teardown best-effort */ }
            device = null;
        }

        onFrame = null;
        onError = null;
        Interlocked.Exchange(ref frameInFlight, 0);
    }

    public void Dispose()
    {
        lock (sync)
        {
            if (disposed)
            {
                return;
            }

            disposed = true;
            StopLocked();
        }
    }
}

// Minimal DXGI interop to create the IDirect3DDevice that Direct3D11CaptureFramePool requires. This is
// the documented path (there is no pure-WinRT device factory): create a D3D11 device, then wrap its
// DXGI device as a WinRT IDirect3DDevice via CreateDirect3D11DeviceFromDXGIDevice.
internal static class Direct3D11Interop
{
    internal static IDirect3DDevice CreateDevice()
    {
        // BGRA_SUPPORT so the capture surfaces match the B8G8R8A8 frame pool format.
        const uint D3D11_CREATE_DEVICE_BGRA_SUPPORT = 0x20;
        const uint D3D_DRIVER_TYPE_HARDWARE = 1;
        const uint D3D_DRIVER_TYPE_WARP = 5;
        const uint D3D11_SDK_VERSION = 7;

        int hr = D3D11CreateDevice(
            IntPtr.Zero,
            D3D_DRIVER_TYPE_HARDWARE,
            IntPtr.Zero,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            IntPtr.Zero,
            0,
            D3D11_SDK_VERSION,
            out IntPtr d3dDevice,
            out _,
            out IntPtr immediateContext);

        if (hr != 0)
        {
            // Fall back to the WARP software renderer (e.g. no GPU / RDP session).
            hr = D3D11CreateDevice(
                IntPtr.Zero,
                D3D_DRIVER_TYPE_WARP,
                IntPtr.Zero,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                IntPtr.Zero,
                0,
                D3D11_SDK_VERSION,
                out d3dDevice,
                out _,
                out immediateContext);
        }

        // The immediate context comes back with its own reference, and it holds the device: a context
        // left unreleased kept every share's device alive — with its driver threads (~27 on NVIDIA) and
        // its memory (~100 MB) — for the life of the process. Nothing here uses it.
        if (immediateContext != IntPtr.Zero)
        {
            Marshal.Release(immediateContext);
        }

        if (hr != 0 || d3dDevice == IntPtr.Zero)
        {
            throw new InvalidOperationException($"D3D11CreateDevice failed (hr=0x{hr:X8}).");
        }

        try
        {
            IntPtr dxgiDevice = QueryDxgiDevice(d3dDevice);
            try
            {
                int wrapHr = CreateDirect3D11DeviceFromDXGIDevice(dxgiDevice, out IntPtr graphicsDevice);
                if (wrapHr != 0 || graphicsDevice == IntPtr.Zero)
                {
                    throw new InvalidOperationException(
                        $"CreateDirect3D11DeviceFromDXGIDevice failed (hr=0x{wrapHr:X8}).");
                }

                try
                {
                    return MarshalInspectable<IDirect3DDevice>.FromAbi(graphicsDevice);
                }
                finally
                {
                    Marshal.Release(graphicsDevice);
                }
            }
            finally
            {
                Marshal.Release(dxgiDevice);
            }
        }
        finally
        {
            Marshal.Release(d3dDevice);
        }
    }

    private static IntPtr QueryDxgiDevice(IntPtr d3dDevice)
    {
        Guid iidDxgiDevice = new("54ec77fa-1377-44e6-8c32-88fd5f44c84c"); // IDXGIDevice
        int hr = Marshal.QueryInterface(d3dDevice, in iidDxgiDevice, out IntPtr dxgiDevice);
        if (hr != 0 || dxgiDevice == IntPtr.Zero)
        {
            throw new InvalidOperationException($"QueryInterface(IDXGIDevice) failed (hr=0x{hr:X8}).");
        }

        return dxgiDevice;
    }

    [DllImport("d3d11.dll", ExactSpelling = true)]
    private static extern int D3D11CreateDevice(
        IntPtr pAdapter,
        uint driverType,
        IntPtr software,
        uint flags,
        IntPtr pFeatureLevels,
        uint featureLevels,
        uint sdkVersion,
        out IntPtr ppDevice,
        out uint pFeatureLevel,
        out IntPtr ppImmediateContext);

    [DllImport("d3d11.dll", ExactSpelling = true)]
    private static extern int CreateDirect3D11DeviceFromDXGIDevice(
        IntPtr dxgiDevice,
        out IntPtr graphicsDevice);
}

/// A whole monitor being shared: its rectangle on the virtual desktop, in physical pixels.
internal sealed record SharedMonitor(int Left, int Top, int Width, int Height);
