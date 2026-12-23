using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using System.Text.Json;
using System.Text.Json.Serialization;
using Microsoft.UI.Dispatching;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Microsoft.UI.Xaml.Media.Imaging;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// Sharer's half of the cursor apart from the picture (docs/decisions/remote-cursor.md): while the
/// peer controls our monitor, the engine hands the cursor's shape and position here on its capture
/// thread, and they go to the core from a worker, the newest winning — the capture thread never waits
/// on the core (a stalled send would stall the frames).
/// </summary>
internal sealed class ScreenCursorSender
{
    private readonly RustBridge bridge;
    private readonly Func<SharedMonitor?> monitor;
    private readonly object sync = new();
    private MonitorCaptureSource.CursorShape? pendingShape;
    private (int X, int Y, bool Inside)? pendingPosition;
    private bool draining;
    private bool stopped;
    private long shapesSent;
    private long positionsSent;
    private string lastError = string.Empty;

    internal ScreenCursorSender(RustBridge bridge, Func<SharedMonitor?> monitor)
    {
        this.bridge = bridge;
        this.monitor = monitor;
    }

    internal string Diagnostics
    {
        get
        {
            lock (sync)
            {
                return $"cursor_shapes_sent={shapesSent} cursor_positions_sent={positionsSent}" +
                       (lastError.Length > 0 ? $" cursor_error=\"{lastError}\"" : string.Empty);
            }
        }
    }

    /// Capture thread.
    internal void OnShape(MonitorCaptureSource.CursorShape shape)
    {
        lock (sync)
        {
            pendingShape = shape;
            KickUnsafe();
        }
    }

    /// Capture thread: pixels from the monitor's corner.
    internal void OnPosition(int x, int y, bool inside)
    {
        lock (sync)
        {
            pendingPosition = (x, y, inside);
            KickUnsafe();
        }
    }

    /// Nothing more goes out after this.
    internal void Stop()
    {
        lock (sync)
        {
            stopped = true;
            pendingShape = null;
            pendingPosition = null;
        }
    }

    private void KickUnsafe()
    {
        if (draining || stopped)
        {
            return;
        }

        draining = true;
        ThreadPool.UnsafeQueueUserWorkItem(_ => Drain(), null);
    }

    private void Drain()
    {
        while (true)
        {
            MonitorCaptureSource.CursorShape? shape;
            (int X, int Y, bool Inside)? position;
            lock (sync)
            {
                shape = pendingShape;
                position = pendingPosition;
                pendingShape = null;
                pendingPosition = null;
                if (stopped || (shape is null && position is null))
                {
                    draining = false;
                    return;
                }
            }

            try
            {
                // The shape first: the position that follows names it.
                if (shape is not null)
                {
                    bridge.SendScreenCursorShape(shape.Bgra, shape.Width, shape.Height, shape.HotspotX, shape.HotspotY);
                    Interlocked.Increment(ref shapesSent);
                }

                if (position is { } at && monitor() is { Width: > 0, Height: > 0 } shared)
                {
                    bridge.SendScreenCursorPosition(
                        ToUnit(at.X, shared.Width), ToUnit(at.Y, shared.Height), at.Inside);
                    Interlocked.Increment(ref positionsSent);
                }
            }
            catch (Exception ex)
            {
                lock (sync)
                {
                    lastError = ex.Message;
                }
            }
        }
    }

    /// A pixel across `size` → 0..65535, clamped (the cursor may sit on another monitor).
    internal static ushort ToUnit(int pixel, int size) =>
        (ushort)Math.Round(Math.Clamp(size <= 1 ? 0.0 : pixel / (double)(size - 1), 0, 1) * 65535);
}

/// <summary>
/// Controller's half (docs/decisions/remote-cursor.md): over the sharer's screen our own pointer takes
/// the sharer's cursor shape — no lag, one cursor — and when the sharer moves the mouse themselves,
/// their cursor is drawn where it is. UI thread, except <see cref="SinkPointer"/>'s callback, which
/// the core calls on its mesh thread.
///
/// WinUI 3 cannot make a cursor from a picture (<c>InputCustomCursor</c> is not implemented in 1.8),
/// so the shape becomes an <c>HCURSOR</c> (<c>CreateIconIndirect</c>) and is set on
/// <c>WM_SETCURSOR</c> of the window's input windows while the pointer is over the surface.
/// </summary>
internal sealed class RemoteCursorView : IDisposable
{
    private const uint WmSetCursor = 0x0020;
    private const int HtClient = 1;

    private readonly IntPtr window;
    private readonly DispatcherQueue dispatcher;
    private readonly FrameworkElement surface;
    private readonly Image ownerCursor;
    private readonly Func<(int Width, int Height)?> picture;
    private readonly NativeSink sink;
    private readonly SubclassProc subclass;
    private readonly List<IntPtr> subclassed = new();
    private IntPtr cursor;
    private (int Width, int Height, int HotspotX, int HotspotY)? shapeSize;
    private uint shownShapeId;
    private ScreenCursorDelivery? lastDelivery;
    private bool overSurface;
    private long deliveries;
    private long shapes;
    private long ownerShown;
    private bool disposed;

    internal RemoteCursorView(
        IntPtr window,
        DispatcherQueue dispatcher,
        FrameworkElement surface,
        Image ownerCursor,
        Func<(int Width, int Height)?> picture)
    {
        this.window = window;
        this.dispatcher = dispatcher;
        this.surface = surface;
        this.ownerCursor = ownerCursor;
        this.picture = picture;
        sink = OnDelivery;
        subclass = OnSubclass;
        surface.PointerEntered += OnPointerEntered;
        surface.PointerExited += OnPointerExited;
        surface.PointerMoved += OnPointerMoved;
        SubclassInputWindows();
    }

    /// The function pointer the core calls (`omni_screen_control_set_cursor_sink`). Valid while this lives.
    internal IntPtr SinkPointer => Marshal.GetFunctionPointerForDelegate(sink);

    internal string Diagnostics =>
        $"cursor_deliveries={Interlocked.Read(ref deliveries)} cursor_shapes={shapes} shape={shownShapeId} " +
        $"owner_cursor_shown={ownerShown} input_windows={subclassed.Count}";

    public void Dispose()
    {
        if (disposed)
        {
            return;
        }

        disposed = true;
        surface.PointerEntered -= OnPointerEntered;
        surface.PointerExited -= OnPointerExited;
        surface.PointerMoved -= OnPointerMoved;
        foreach (IntPtr hwnd in subclassed)
        {
            RemoveWindowSubclass(hwnd, subclass, UIntPtr.Zero);
        }

        subclassed.Clear();
        ownerCursor.Visibility = Visibility.Collapsed;
        ownerCursor.Source = null;
        if (cursor != IntPtr.Zero)
        {
            DestroyIcon(cursor);
            cursor = IntPtr.Zero;
        }

        GC.KeepAlive(sink);
        GC.KeepAlive(subclass);
    }

    // --- from the core (mesh thread) ------------------------------------------------------------

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void NativeSink(IntPtr context, IntPtr json, UIntPtr length);

    private void OnDelivery(IntPtr context, IntPtr json, UIntPtr length)
    {
        try
        {
            string text = Marshal.PtrToStringUTF8(json, checked((int)length)) ?? string.Empty;
            ScreenCursorDelivery? delivery = JsonSerializer.Deserialize(text, OmniJsonSerializerContext.Default.ScreenCursorDelivery);
            if (delivery is null)
            {
                return;
            }

            Interlocked.Increment(ref deliveries);
            dispatcher.TryEnqueue(() => Apply(delivery));
        }
        catch (Exception ex)
        {
            // Never let an exception unwind into the core; the next position comes within 500 ms.
            AppTrace.Write("screen-control/cursor", $"delivery dropped: {ex.Message}");
        }
    }

    // --- UI thread --------------------------------------------------------------------------------

    private void Apply(ScreenCursorDelivery delivery)
    {
        if (disposed)
        {
            return;
        }

        if (delivery.Shape is { } shape && delivery.ShapeId != shownShapeId)
        {
            shownShapeId = delivery.ShapeId;
            _ = UseShapeAsync(shape, delivery.ShapeId);
        }

        lastDelivery = delivery;
        PlaceOwnerCursor(delivery);
    }

    private async Task UseShapeAsync(ScreenCursorShapeDto shape, uint shapeId)
    {
        byte[] bgra;
        int width;
        int height;
        try
        {
            (bgra, width, height) = await DecodePngAsync(Convert.FromBase64String(shape.Png));
        }
        catch (Exception ex)
        {
            AppTrace.Write("screen-control/cursor", $"shape {shapeId} not decoded: {ex.Message}");
            return;
        }

        if (disposed || shapeId != shownShapeId)
        {
            return; // a newer shape came while this one decoded
        }

        IntPtr made = CreateCursor(bgra, width, height, shape.HotspotX, shape.HotspotY);
        if (made == IntPtr.Zero)
        {
            AppTrace.Write("screen-control/cursor", $"shape {width}x{height} not made: {Marshal.GetLastWin32Error()}");
            return;
        }

        IntPtr old = cursor;
        cursor = made;
        shapeSize = (width, height, shape.HotspotX, shape.HotspotY);
        shapes++;
        if (overSurface)
        {
            SetCursor(cursor);
        }

        if (old != IntPtr.Zero)
        {
            DestroyIcon(old);
        }

        // The same picture for the owner's cursor, premultiplied as WriteableBitmap wants it.
        var bitmap = new WriteableBitmap(width, height);
        byte[] premultiplied = new byte[bgra.Length];
        for (int i = 0; i < bgra.Length; i += 4)
        {
            int alpha = bgra[i + 3];
            premultiplied[i] = (byte)(bgra[i] * alpha / 255);
            premultiplied[i + 1] = (byte)(bgra[i + 1] * alpha / 255);
            premultiplied[i + 2] = (byte)(bgra[i + 2] * alpha / 255);
            premultiplied[i + 3] = (byte)alpha;
        }

        using (Stream pixels = bitmap.PixelBuffer.AsStream())
        {
            pixels.Write(premultiplied, 0, premultiplied.Length);
        }

        bitmap.Invalidate();
        ownerCursor.Source = bitmap;
        if (lastDelivery is { } delivery)
        {
            PlaceOwnerCursor(delivery);
        }
    }

    /// PNG → BGRA with straight alpha, rows packed.
    private static async Task<(byte[] Bgra, int Width, int Height)> DecodePngAsync(byte[] png)
    {
        using var stream = new global::Windows.Storage.Streams.InMemoryRandomAccessStream();
        await stream.WriteAsync(png.AsBuffer());
        stream.Seek(0);
        global::Windows.Graphics.Imaging.BitmapDecoder decoder = await global::Windows.Graphics.Imaging.BitmapDecoder.CreateAsync(stream);
        global::Windows.Graphics.Imaging.PixelDataProvider pixels = await decoder.GetPixelDataAsync(
            global::Windows.Graphics.Imaging.BitmapPixelFormat.Bgra8,
            global::Windows.Graphics.Imaging.BitmapAlphaMode.Straight,
            new global::Windows.Graphics.Imaging.BitmapTransform(),
            global::Windows.Graphics.Imaging.ExifOrientationMode.IgnoreExifOrientation,
            global::Windows.Graphics.Imaging.ColorManagementMode.DoNotColorManage);
        return (pixels.DetachPixelData(), (int)decoder.PixelWidth, (int)decoder.PixelHeight);
    }

    /// The owner's cursor shows where the owner put it — only when the core says the owner moved it:
    /// otherwise our own pointer, in the owner's shape, is the cursor.
    private void PlaceOwnerCursor(ScreenCursorDelivery delivery)
    {
        double x = delivery.X / 65535.0;
        double y = delivery.Y / 65535.0;
        if (!delivery.Inside || !delivery.OwnerMoved || shapeSize is not { } size || picture() is not { } shown
            || ownerCursor.Parent is not FrameworkElement area
            || UnfitPoint(area.ActualWidth, area.ActualHeight, shown.Width, shown.Height, x, y) is not { } at)
        {
            ownerCursor.Visibility = Visibility.Collapsed;
            return;
        }

        double scale = ownerCursor.XamlRoot?.RasterizationScale is > 0 and var s ? s : 1.0;
        ownerCursor.Width = size.Width / scale;
        ownerCursor.Height = size.Height / scale;
        Canvas.SetLeft(ownerCursor, at.X - size.HotspotX / scale);
        Canvas.SetTop(ownerCursor, at.Y - size.HotspotY / scale);
        if (ownerCursor.Visibility != Visibility.Visible)
        {
            ownerShown++;
            ownerCursor.Visibility = Visibility.Visible;
        }
    }

    /// 0..1 across a `pictureWidth`×`pictureHeight` picture fitted whole and centred on a
    /// `width`×`height` surface → the point on the surface. The inverse of MainWindow.FitPoint.
    internal static (double X, double Y)? UnfitPoint(double width, double height, int pictureWidth, int pictureHeight, double x, double y)
    {
        if (width <= 0 || height <= 0 || pictureWidth <= 0 || pictureHeight <= 0)
        {
            return null;
        }

        double scale = Math.Min(width / pictureWidth, height / pictureHeight);
        double shownWidth = pictureWidth * scale;
        double shownHeight = pictureHeight * scale;
        return ((width - shownWidth) / 2 + x * shownWidth, (height - shownHeight) / 2 + y * shownHeight);
    }

    private void OnPointerEntered(object sender, PointerRoutedEventArgs e)
    {
        overSurface = true;
        if (cursor != IntPtr.Zero)
        {
            SetCursor(cursor);
        }
    }

    private void OnPointerExited(object sender, PointerRoutedEventArgs e) => overSurface = false;

    // WinUI may set its own cursor as the pointer moves; ours is set again after it.
    private void OnPointerMoved(object sender, PointerRoutedEventArgs e)
    {
        overSurface = true;
        ownerCursor.Visibility = Visibility.Collapsed; // our hand: the core will say when the owner's moves again
        if (cursor != IntPtr.Zero)
        {
            SetCursor(cursor);
        }
    }

    private void SubclassInputWindows()
    {
        uint thread = GetCurrentThreadId();
        EnumChildWindows(window, (child, _unused) =>
        {
            if (GetWindowThreadProcessId(child, out _) == thread && SetWindowSubclass(child, subclass, UIntPtr.Zero, UIntPtr.Zero))
            {
                subclassed.Add(child);
            }

            return true;
        }, IntPtr.Zero);
    }

    private IntPtr OnSubclass(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam, UIntPtr id, UIntPtr data)
    {
        if (message == WmSetCursor && overSurface && cursor != IntPtr.Zero && (lParam.ToInt64() & 0xFFFF) == HtClient)
        {
            SetCursor(cursor);
            return 1;
        }

        return DefSubclassProc(hwnd, message, wParam, lParam);
    }

    // --- HCURSOR from BGRA ------------------------------------------------------------------------

    private static IntPtr CreateCursor(byte[] bgra, int width, int height, int hotspotX, int hotspotY)
    {
        var header = new BitmapV5Header
        {
            Size = (uint)Marshal.SizeOf<BitmapV5Header>(),
            Width = width,
            Height = -height, // top-down
            Planes = 1,
            BitCount = 32,
            Compression = 3, // BI_BITFIELDS
            RedMask = 0x00FF0000,
            GreenMask = 0x0000FF00,
            BlueMask = 0x000000FF,
            AlphaMask = 0xFF000000,
        };
        IntPtr color = CreateDIBSection(IntPtr.Zero, ref header, 0, out IntPtr bits, IntPtr.Zero, 0);
        if (color == IntPtr.Zero)
        {
            return IntPtr.Zero;
        }

        IntPtr mask = CreateBitmap(width, height, 1, 1, IntPtr.Zero);
        try
        {
            Marshal.Copy(bgra, 0, bits, bgra.Length);
            var info = new IconInfo
            {
                IsIcon = false,
                HotspotX = (uint)Math.Clamp(hotspotX, 0, width - 1),
                HotspotY = (uint)Math.Clamp(hotspotY, 0, height - 1),
                Mask = mask,
                Color = color,
            };
            return CreateIconIndirect(ref info);
        }
        finally
        {
            DeleteObject(color);
            if (mask != IntPtr.Zero)
            {
                DeleteObject(mask);
            }
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct BitmapV5Header
    {
        public uint Size;
        public int Width;
        public int Height;
        public ushort Planes;
        public ushort BitCount;
        public uint Compression;
        public uint SizeImage;
        public int XPelsPerMeter;
        public int YPelsPerMeter;
        public uint ClrUsed;
        public uint ClrImportant;
        public uint RedMask;
        public uint GreenMask;
        public uint BlueMask;
        public uint AlphaMask;
        public uint CsType;
        public int EndpointsRedX, EndpointsRedY, EndpointsRedZ;
        public int EndpointsGreenX, EndpointsGreenY, EndpointsGreenZ;
        public int EndpointsBlueX, EndpointsBlueY, EndpointsBlueZ;
        public uint GammaRed;
        public uint GammaGreen;
        public uint GammaBlue;
        public uint Intent;
        public uint ProfileData;
        public uint ProfileSize;
        public uint Reserved;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IconInfo
    {
        [MarshalAs(UnmanagedType.Bool)] public bool IsIcon;
        public uint HotspotX;
        public uint HotspotY;
        public IntPtr Mask;
        public IntPtr Color;
    }

    private delegate IntPtr SubclassProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam, UIntPtr id, UIntPtr data);

    private delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);

    [DllImport("comctl32.dll", SetLastError = true)]
    private static extern bool SetWindowSubclass(IntPtr hwnd, SubclassProc proc, UIntPtr id, UIntPtr data);

    [DllImport("comctl32.dll", SetLastError = true)]
    private static extern bool RemoveWindowSubclass(IntPtr hwnd, SubclassProc proc, UIntPtr id);

    [DllImport("comctl32.dll")]
    private static extern IntPtr DefSubclassProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern bool EnumChildWindows(IntPtr parent, EnumWindowsProc callback, IntPtr lParam);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint processId);

    [DllImport("kernel32.dll")]
    private static extern uint GetCurrentThreadId();

    [DllImport("user32.dll")]
    private static extern IntPtr SetCursor(IntPtr cursor);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr CreateIconIndirect(ref IconInfo info);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern bool DestroyIcon(IntPtr icon);

    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateDIBSection(IntPtr hdc, ref BitmapV5Header header, uint usage, out IntPtr bits, IntPtr section, uint offset);

    [DllImport("gdi32.dll", SetLastError = true)]
    private static extern IntPtr CreateBitmap(int width, int height, uint planes, uint bitCount, IntPtr bits);

    [DllImport("gdi32.dll")]
    private static extern bool DeleteObject(IntPtr gdiObject);
}

/// The sharer's cursor as the core hands it to the controller, the same on every platform: position
/// 0..65535 across the shared monitor, whether the sharer moved it themselves (not an echo of our
/// input — the core decides), and the shape as PNG whenever it is not the one handed last.
internal sealed record ScreenCursorDelivery(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("shape_id")] uint ShapeId,
    [property: JsonPropertyName("x")] ushort X,
    [property: JsonPropertyName("y")] ushort Y,
    [property: JsonPropertyName("inside")] bool Inside,
    [property: JsonPropertyName("owner_moved")] bool OwnerMoved,
    [property: JsonPropertyName("shape")] ScreenCursorShapeDto? Shape);

internal sealed record ScreenCursorShapeDto(
    [property: JsonPropertyName("hotspot_x")] int HotspotX,
    [property: JsonPropertyName("hotspot_y")] int HotspotY,
    [property: JsonPropertyName("png")] string Png);
