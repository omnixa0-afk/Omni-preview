using System.Runtime.InteropServices;
using Windows.Graphics.Imaging;
using WinRT;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// A shared MONITOR, captured by the native engine with libwebrtc's desktop capturer: DXGI Desktop
/// Duplication, GDI behind it, the cursor drawn in (ABI 33, <c>omni_webrtc_media_screen_capture_*</c>)
/// — or, while the peer controls the screen, kept out of the picture and handed to
/// <see cref="SetCursorSink"/> (ABI 36, docs/decisions/remote-cursor.md).
/// A shared window stays on Windows Graphics Capture (<see cref="ScreenShareCaptureSource"/>).
///
/// Why not WGC for a monitor: on a PC whose monitor reads as off, with the desktop still composed,
/// WGC delivered 3 frames in 90 s of a window redrawing at 30 fps; Desktop Duplication on the same
/// machine at the same time, 113 in 3 s (stand 2026-12-13). Unattended remote control runs exactly
/// when nobody sits at the computer. It is also upstream's default for a screen, and RustDesk's.
///
/// Frames come on the engine's capture thread: a changed screen at once, a still one again every
/// 500 ms, as the WGC source repeats it. Each is copied into a new <see cref="SoftwareBitmap"/> that
/// the callback owns.
/// </summary>
internal sealed class MonitorCaptureSource : IDisposable
{
    private const int FramesPerSecond = 30;
    private const int MaxErrorBytes = 512;
    private const int MaxStatsBytes = 512;

    private readonly NativeWebRtcMediaEngine.NativeWebRtcLibrary library;
    private readonly Action<SoftwareBitmap> onFrame;
    private readonly Action<string> onError;
    // Held for the native side's lifetime: the engine calls through them until stop returns.
    private readonly NativeWebRtcMediaEngine.ScreenFrameCallback frameThunk;
    private readonly NativeWebRtcMediaEngine.ScreenErrorCallback errorThunk;
    private readonly NativeWebRtcMediaEngine.ScreenCursorShapeCallback cursorShapeThunk;
    private readonly NativeWebRtcMediaEngine.ScreenCursorPositionCallback cursorPositionThunk;
    private readonly object sync = new();
    private Action<CursorShape>? onCursorShape;
    private Action<int, int, bool>? onCursorPosition;
    private IntPtr handle;
    private long frames;
    private long failedFrames;

    private MonitorCaptureSource(
        NativeWebRtcMediaEngine.NativeWebRtcLibrary library,
        Action<SoftwareBitmap> onFrame,
        Action<string> onError)
    {
        this.library = library;
        this.onFrame = onFrame;
        this.onError = onError;
        frameThunk = OnNativeFrame;
        errorThunk = OnNativeError;
        cursorShapeThunk = OnNativeCursorShape;
        cursorPositionThunk = OnNativeCursorPosition;
    }

    /// One cursor shape: BGRA with alpha, rows top-down and packed, the hotspot inside.
    internal sealed record CursorShape(int Width, int Height, int HotspotX, int HotspotY, byte[] Bgra);

    /// <summary>
    /// Take the cursor out of the picture and hand it here instead, on the capture thread:
    /// <paramref name="shape"/> when it changes (and at once), <paramref name="position"/> — pixels from
    /// the monitor's corner, and whether the cursor is on this monitor — when it moves and every 500 ms.
    /// Both null: the cursor is drawn into the picture again. Neither old callback runs after this
    /// returns; a callback must not call this (the engine holds its lock while calling).
    /// </summary>
    internal void SetCursorSink(Action<CursorShape>? shape, Action<int, int, bool>? position)
    {
        lock (sync)
        {
            if (handle == IntPtr.Zero)
            {
                return;
            }

            bool apart = shape is not null || position is not null;
            onCursorShape = shape;
            onCursorPosition = position;
            NativeWebRtcMediaEngine.NativeWebRtcStatus status = library.ScreenCaptureSetCursorSink(
                handle,
                apart ? cursorShapeThunk : null,
                apart ? cursorPositionThunk : null,
                IntPtr.Zero);
            if (status != NativeWebRtcMediaEngine.NativeWebRtcStatus.Ok)
            {
                Core.AppTrace.Write("screen/capture", $"cursor sink not set: {status}");
            }
        }
    }

    /// <summary>
    /// Capture <paramref name="monitor"/> (virtual-desktop coordinates). Null, with the reason, when the
    /// engine is not loaded or could not capture that monitor: the caller falls back to WGC.
    /// </summary>
    internal static MonitorCaptureSource? TryStart(
        SharedMonitor monitor,
        Action<SoftwareBitmap> frameCallback,
        Action<string> errorCallback,
        out string diagnostics)
    {
        NativeWebRtcMediaEngine.NativeWebRtcLibrary? library = NativeWebRtcMediaEngine.LoadedLibrary(out diagnostics);
        if (library is null)
        {
            return null;
        }

        var source = new MonitorCaptureSource(library, frameCallback, errorCallback);
        IntPtr errorBuffer = Marshal.AllocHGlobal(MaxErrorBytes);
        try
        {
            NativeWebRtcMediaEngine.NativeWebRtcStatus status = library.ScreenCaptureStart(
                monitor.Left,
                monitor.Top,
                monitor.Width,
                monitor.Height,
                FramesPerSecond,
                source.frameThunk,
                source.errorThunk,
                IntPtr.Zero,
                out IntPtr capture,
                errorBuffer,
                (UIntPtr)MaxErrorBytes,
                out _);
            if (status != NativeWebRtcMediaEngine.NativeWebRtcStatus.Ok || capture == IntPtr.Zero)
            {
                string? reason = Marshal.PtrToStringUTF8(errorBuffer);
                diagnostics = $"screen_capture_start: {(string.IsNullOrEmpty(reason) ? status.ToString() : reason)}";
                return null;
            }

            source.handle = capture;
            diagnostics = string.Empty;
            return source;
        }
        finally
        {
            Marshal.FreeHGlobal(errorBuffer);
        }
    }

    /// For the call's trace: the engine's counts (which capturer, captures, changes, repeats).
    internal string CaptureTotals()
    {
        lock (sync)
        {
            if (handle == IntPtr.Zero)
            {
                return "monitor_capture=stopped";
            }

            IntPtr buffer = Marshal.AllocHGlobal(MaxStatsBytes);
            try
            {
                NativeWebRtcMediaEngine.NativeWebRtcStatus status = library.ScreenCaptureStats(handle, buffer, (UIntPtr)MaxStatsBytes, out _);
                string stats = status == NativeWebRtcMediaEngine.NativeWebRtcStatus.Ok ? Marshal.PtrToStringUTF8(buffer) ?? "{}" : status.ToString();
                return $"monitor_capture={stats} delivered={Interlocked.Read(ref frames)} failed={Interlocked.Read(ref failedFrames)}";
            }
            finally
            {
                Marshal.FreeHGlobal(buffer);
            }
        }
    }

    /// The engine's capture thread. The pixels are valid only during this call.
    private unsafe void OnNativeFrame(IntPtr context, IntPtr bgra, int width, int height, int stride, int changed)
    {
        SoftwareBitmap? bitmap = null;
        try
        {
            bitmap = new SoftwareBitmap(BitmapPixelFormat.Bgra8, width, height, BitmapAlphaMode.Ignore);
            using (BitmapBuffer buffer = bitmap.LockBuffer(BitmapBufferAccessMode.Write))
            using (var reference = buffer.CreateReference())
            {
                BitmapPlaneDescription plane = buffer.GetPlaneDescription(0);
                reference.As<IMemoryBufferByteAccess>().GetBuffer(out byte* target, out uint capacity);
                int rowBytes = width * 4;
                if (plane.Stride < rowBytes || (long)plane.Stride * (height - 1) + rowBytes > capacity)
                {
                    throw new InvalidOperationException("the bitmap buffer is smaller than the frame");
                }

                byte* source = (byte*)bgra;
                for (int row = 0; row < height; row++)
                {
                    Buffer.MemoryCopy(source + (long)row * stride, target + plane.StartIndex + (long)row * plane.Stride,
                        rowBytes, rowBytes);
                }
            }

            Interlocked.Increment(ref frames);
            SoftwareBitmap delivered = bitmap;
            bitmap = null;
            onFrame(delivered);
        }
        catch (Exception ex)
        {
            // One frame lost; the next one comes in 33 ms. Never let an exception unwind into native code.
            Interlocked.Increment(ref failedFrames);
            Core.AppTrace.Write("screen/capture", $"monitor frame dropped: {ex.Message}");
        }
        finally
        {
            bitmap?.Dispose();
        }
    }

    /// The engine's capture thread. The pixels are valid only during this call.
    private unsafe void OnNativeCursorShape(IntPtr context, IntPtr bgra, int width, int height, int stride, int hotspotX, int hotspotY)
    {
        try
        {
            if (Volatile.Read(ref onCursorShape) is not { } sink || width <= 0 || height <= 0 || stride < width * 4)
            {
                return;
            }

            int rowBytes = width * 4;
            byte[] pixels = new byte[rowBytes * height];
            fixed (byte* target = pixels)
            {
                byte* source = (byte*)bgra;
                for (int row = 0; row < height; row++)
                {
                    Buffer.MemoryCopy(source + (long)row * stride, target + (long)row * rowBytes, rowBytes, rowBytes);
                }
            }

            sink(new CursorShape(width, height, hotspotX, hotspotY, pixels));
        }
        catch (Exception ex)
        {
            // Never let an exception unwind into native code; the next shape comes with the next change.
            Core.AppTrace.Write("screen/capture", $"cursor shape dropped: {ex.Message}");
        }
    }

    /// The engine's capture thread.
    private void OnNativeCursorPosition(IntPtr context, int x, int y, int inside)
    {
        try
        {
            Volatile.Read(ref onCursorPosition)?.Invoke(x, y, inside != 0);
        }
        catch (Exception ex)
        {
            Core.AppTrace.Write("screen/capture", $"cursor position dropped: {ex.Message}");
        }
    }

    /// The capture thread, which ends right after: the handler runs on the thread pool, because it
    /// stops the share, and stopping joins this thread.
    private void OnNativeError(IntPtr context, IntPtr message)
    {
        string text = Marshal.PtrToStringUTF8(message) ?? "screen capture failed";
        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                onError(text);
            }
            catch (Exception ex)
            {
                Core.AppTrace.Write("screen/capture", $"monitor capture error handler failed: {ex.Message}");
            }
        });
    }

    public void Dispose()
    {
        IntPtr capture;
        lock (sync)
        {
            capture = handle;
            handle = IntPtr.Zero;
        }

        // Joins the capture thread: no callback runs after this returns.
        if (capture != IntPtr.Zero)
        {
            library.ScreenCaptureStop(capture);
        }

        GC.KeepAlive(frameThunk);
        GC.KeepAlive(errorThunk);
        GC.KeepAlive(cursorShapeThunk);
        GC.KeepAlive(cursorPositionThunk);
    }

    [ComImport]
    [Guid("5B0D3235-4DBA-4D44-865E-8F1D0E4FD04D")]
    [InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private unsafe interface IMemoryBufferByteAccess
    {
        void GetBuffer(out byte* buffer, out uint capacity);
    }
}
