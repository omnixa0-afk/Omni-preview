using System.Runtime.InteropServices;
using System.Runtime.InteropServices.WindowsRuntime;
using Microsoft.UI.Dispatching;
using Omni.Windows.App.Core;
using Windows.ApplicationModel.DataTransfer;
using Windows.Graphics.Imaging;
using Windows.Storage;
using Windows.Storage.Streams;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The shared clipboard of a session with screen control, either way, and files dropped on the shared
/// screen (docs/decisions/remote-control-v2.md §3, docs/decisions/session-files.md). Watches this
/// computer's clipboard only while the session runs — what lay there before never travels. Text, a
/// picture (as PNG) or copied files go to the core, which sends a short text whole and offers the rest;
/// the peer reads offered bytes over the session-file stream when it pastes. The peer's changes come
/// into this clipboard: text and pictures as they are, files as virtual files Explorer reads only when
/// pasted. Our own writes are not sent back: the clipboard's change number after our write is
/// remembered. UI thread, except <see cref="PasteMustWait"/>.
/// </summary>
internal sealed partial class SessionClipboard
{
    private const string TraceCategory = "session-clipboard";
    private const int ReadPieceBytes = 256 * 1024;

    private readonly RustBridge bridge;
    private readonly DispatcherQueue ui;
    private readonly Func<SharedMonitor?> sharedMonitor;
    private readonly object ownWriteLock = new();
    private readonly HashSet<ulong> openReaders = [];
    private ClipboardOwnerThread? owner;
    private IntPtr ourDataObject;
    private volatile bool active;
    private uint ownWriteSequence;
    private ulong appliedSeq;
    private int sendsInFlight;

    internal SessionClipboard(RustBridge bridge, DispatcherQueue ui, Func<SharedMonitor?> sharedMonitor)
    {
        this.bridge = bridge;
        this.ui = ui;
        this.sharedMonitor = sharedMonitor;
    }

    internal bool Active => active;

    /// How many changes went each way in this session (diagnostics and the test channel).
    internal int Sent { get; private set; }

    internal int Received { get; private set; }

    internal string LastError { get; private set; } = string.Empty;

    /// A line for the user about files that came or went (UI thread).
    internal event Action<string>? Notice;

    private ClipboardOwnerThread Owner => owner ??= new ClipboardOwnerThread();

    /// The running display of how far our dropped files were read (UI thread).
    private DispatcherQueueTimer? sendingWatch;

    /// Watch the clipboard while our person lets the peer control, or controls it.
    internal void SetActive(bool on)
    {
        if (on == active)
        {
            return;
        }

        active = on;
        if (on)
        {
            appliedSeq = 0;
            ownWriteSequence = 0;
            Sent = 0;
            Received = 0;
            LastError = string.Empty;
            Clipboard.ContentChanged += OnClipboardChanged;
            return;
        }

        Clipboard.ContentChanged -= OnClipboardChanged;
        ulong[] readers;
        lock (openReaders)
        {
            readers = [.. openReaders];
            openReaders.Clear();
        }

        foreach (ulong reader in readers)
        {
            bridge.CloseCallClipboardItem(reader);
        }

        // The peer's virtual files can no longer be read: they leave the clipboard with the session.
        if (owner is { } thread)
        {
            thread.Post(() =>
            {
                if (ourDataObject != IntPtr.Zero)
                {
                    if (Ole.OleIsCurrentClipboard(ourDataObject) == Ole.S_OK)
                    {
                        Ole.OleSetClipboard(IntPtr.Zero);
                    }

                    Marshal.Release(ourDataObject);
                    ourDataObject = IntPtr.Zero;
                }
            });
        }
    }

    /// The controller's Ctrl+V waits while our newest change is not yet in the peer's clipboard.
    /// Any thread (the viewer's): asks the core, which holds the receipt.
    internal bool PasteMustWait()
    {
        if (!active)
        {
            return false;
        }

        if (Volatile.Read(ref sendsInFlight) > 0)
        {
            return true;
        }

        try
        {
            CallClipboardState state = bridge.GetCallClipboardState();
            return state.SentSeq > state.AckedSeq;
        }
        catch (Exception)
        {
            return false; // the session is going away: nothing to wait for
        }
    }

    /// Files dropped on the peer's shared screen at `at` (0..65535 each way): offered, to land in the
    /// folder under that point on the peer's side.
    internal void SendDrop(IReadOnlyList<string> paths, ushort[] at)
    {
        AppTrace.Write(TraceCategory, $"drop/send active={active} files={paths.Count} at={at[0]},{at[1]}");
        if (!active || paths.Count == 0)
        {
            return;
        }

        Send(() => bridge.SendCallClipboardFiles(paths, at));
        string what = paths.Count == 1 ? $"«{Path.GetFileName(paths[0])}»" : Loc.F("Файлы ({0})", paths.Count);
        Notice?.Invoke(Loc.F("{0} уходит собеседнику.", what));
        WatchSending(what);
    }

    /// Show how far the peer has read what we dropped, until it confirms the files are in place.
    private void WatchSending(string what)
    {
        sendingWatch?.Stop();
        DispatcherQueueTimer watch = ui.CreateTimer();
        sendingWatch = watch;
        watch.Interval = TimeSpan.FromMilliseconds(500);
        bool seen = false;
        watch.Tick += (_, _) =>
        {
            CallClipboardState state;
            try
            {
                state = bridge.GetCallClipboardState();
            }
            catch (Exception)
            {
                state = new CallClipboardState(0, 0, 0);
            }

            if (!active || (seen && state.Sending is null))
            {
                watch.Stop();
                if (active && state.SentSeq > 0 && state.AckedSeq >= state.SentSeq)
                {
                    Notice?.Invoke(Loc.F("{0}: собеседник получил.", what));
                }

                return;
            }

            if (state.Sending is not { } sending)
            {
                return; // the offer is not out yet
            }

            seen = true;
            string bytes = Loc.F("{0} из {1} МБ", Megabytes(sending.BytesDone), Megabytes(sending.BytesTotal));
            Notice?.Invoke(sending.FilesTotal > 1
                ? Loc.F("{0} уходит собеседнику: {1} из {2} файлов, {3}.", what, sending.FilesDone, sending.FilesTotal, bytes)
                : Loc.F("{0} уходит собеседнику: {1}.", what, bytes));
        };
        watch.Start();
    }

    private static string Megabytes(ulong bytes) => (bytes / 1048576.0).ToString(bytes < 10 * 1048576UL ? "0.0" : "0");

    /// The core said a call changed: take a new change of the peer's.
    internal void PullFromCore()
    {
        if (!active)
        {
            return;
        }

        try
        {
            ulong ready = bridge.GetCallClipboardState().ReadySeq;
            if (ready == 0 || ready == appliedSeq || bridge.TakeCallClipboard() is not { } change || change.Seq == appliedSeq)
            {
                return;
            }

            appliedSeq = change.Seq;
            AppTrace.Write(TraceCategory, $"change seq={change.Seq} content={change.Content ?? "text"} offer={(change.OfferId is null ? "none" : "yes")} drop_at={(change.DropAt is { Length: 2 } ? "yes" : "no")}");
            if (change is { Content: "files", OfferId: { } drop, DropAt: [ushort x, ushort y] })
            {
                TakeDrop(drop, x, y, change.Seq); // once: made again, it could write the files twice
                return;
            }

            Put(change.Seq, tried: 0, change switch
            {
                { Text: { } text } => again => SetText(text, change.Seq, again),
                { Content: "files", OfferId: { } offer } => again => OfferFiles(offer, change.Seq, again),
                { OfferId: { } offer, Content: { } content } => again => FetchWhole(offer, content, change.Size, change.Seq, again),
                _ => _ => { },
            });
        }
        catch (Exception ex)
        {
            Fail("take the peer's clipboard change", ex);
        }
    }

    /// How many more times a clipboard held open by another program is tried: about 13 seconds in all.
    private const int PutRetries = 7;

    /// Put a change of the peer's in our clipboard, and try again for some seconds while it does not go
    /// in: another program may hold the clipboard open, and the core tells of a change only once.
    /// `put` calls its argument when it failed (any thread). UI thread.
    private void Put(ulong seq, int tried, Action<Action<Exception>> put)
    {
        void Again(Exception failed) => ui.TryEnqueue(async () =>
        {
            Fail($"put the peer's change in the clipboard, try {tried + 1}", failed);
            if (tried == PutRetries)
            {
                return;
            }

            await Task.Delay(Math.Min(200 << tried, 3_000));
            if (active && Interlocked.Read(ref appliedSeq) == seq)
            {
                Put(seq, tried + 1, put);
            }
        });

        try
        {
            put(Again);
        }
        catch (Exception ex)
        {
            Again(ex);
        }
    }

    private void SetText(string text, ulong seq, Action<Exception> failed)
    {
        DataPackage package = new();
        package.SetText(text);
        PutAndConfirm(package, seq, failed);
    }

    private void PutAndConfirm(DataPackage package, ulong seq, Action<Exception> failed)
    {
        try
        {
            Clipboard.SetContent(package);
            try
            {
                Clipboard.Flush(); // the data itself, not a promise only Omni could keep
            }
            finally
            {
                lock (ownWriteLock)
                {
                    ownWriteSequence = GetClipboardSequenceNumber();
                }
            }
        }
        catch (Exception ex)
        {
            failed(ex);
            return;
        }

        Received++;
        ConfirmLater(seq);
    }

    private void ConfirmLater(ulong seq) => ThreadPool.QueueUserWorkItem(_ =>
    {
        try
        {
            bridge.ConfirmCallClipboard(seq);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure(TraceCategory, "confirm a clipboard change", ex);
        }
    });

    /// A long text or a picture: read whole over the stream, then into the clipboard.
    private void FetchWhole(string offer, string content, ulong size, ulong seq, Action<Exception> failed)
    {
        ulong limit = content == "png" ? PngMaxBytes : TextMaxBytes;
        if (size > limit)
        {
            return;
        }

        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                byte[] bytes = ReadWhole(offer, 0, (int)size);
                ui.TryEnqueue(async () =>
                {
                    if (!active || appliedSeq != seq)
                    {
                        return; // the session ended or a newer change came meanwhile
                    }

                    try
                    {
                        if (content == "text")
                        {
                            SetText(System.Text.Encoding.UTF8.GetString(bytes), seq, failed);
                            return;
                        }

                        InMemoryRandomAccessStream stream = new();
                        await stream.WriteAsync(bytes.AsBuffer());
                        stream.Seek(0);
                        DataPackage package = new();
                        package.SetBitmap(RandomAccessStreamReference.CreateFromStream(stream));
                        PutAndConfirm(package, seq, failed);
                    }
                    catch (Exception ex)
                    {
                        failed(ex);
                    }
                });
            }
            catch (Exception ex)
            {
                failed(ex);
            }
        });
    }

    private byte[] ReadWhole(string offer, uint index, int size)
    {
        CallClipboardOpenedItem item = bridge.OpenCallClipboardItem(offer, index);
        Opened(item.Reader);
        try
        {
            byte[] bytes = new byte[Math.Min(size, (int)item.Size)];
            int at = 0;
            while (at < bytes.Length)
            {
                long n = bridge.ReadCallClipboardItem(item.Reader, bytes.AsSpan(at, Math.Min(ReadPieceBytes, bytes.Length - at)));
                if (n <= 0)
                {
                    throw new IOException("the peer's offer ended early");
                }

                at += (int)n;
            }

            return bytes;
        }
        finally
        {
            bridge.CloseCallClipboardItem(item.Reader);
            Closed(item.Reader);
        }
    }

    /// The peer copied files: their listing goes on our clipboard as virtual files.
    private void OfferFiles(string offer, ulong seq, Action<Exception> failed)
    {
        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                IReadOnlyList<CallClipboardFile> files = bridge.GetCallClipboardListing(offer);
                if (!VirtualFileDataObject.Fits(files))
                {
                    throw new PathTooLongException("a copied path is longer than Explorer takes");
                }

                bool put = Owner.Invoke(() =>
                {
                    if (!active || Interlocked.Read(ref appliedSeq) != seq)
                    {
                        return false; // the session ended or a newer change came meanwhile
                    }

                    VirtualFileDataObject data = new(bridge, offer, files, Opened, Closed);
                    IntPtr pointer = ComInterop.InterfaceOf(data, typeof(IDataObjectNative).GUID);
                    if (pointer == IntPtr.Zero)
                    {
                        throw new InvalidOperationException("no IDataObject");
                    }

                    lock (ownWriteLock)
                    {
                        int result = Ole.OleSetClipboard(pointer);
                        if (result != Ole.S_OK)
                        {
                            Marshal.Release(pointer);
                            Marshal.ThrowExceptionForHR(result);
                        }

                        ownWriteSequence = GetClipboardSequenceNumber();
                    }

                    if (ourDataObject != IntPtr.Zero)
                    {
                        Marshal.Release(ourDataObject);
                    }

                    ourDataObject = pointer;
                    return true;
                });
                if (!put)
                {
                    return;
                }

                ui.TryEnqueue(() => Received++);
                bridge.ConfirmCallClipboard(seq);
            }
            catch (Exception ex)
            {
                failed(ex);
            }
        });
    }

    /// The peer dropped files on our screen at (`x`, `y`): into the folder under that point.
    private void TakeDrop(string offer, ushort x, ushort y, ulong seq)
    {
        if (sharedMonitor() is not { } monitor)
        {
            AppTrace.Write(TraceCategory, $"drop/take seq={seq} skipped=no-shared-screen");
            return; // we no longer share a screen: there is no point to drop at
        }

        int px = monitor.Left + (int)((long)x * Math.Max(monitor.Width - 1, 0) / 65535);
        int py = monitor.Top + (int)((long)y * Math.Max(monitor.Height - 1, 0) / 65535);
        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                string folder = Owner.Invoke(() => DropTargetFolder.At(px, py));
                AppTrace.Write(TraceCategory, $"drop/take seq={seq} at={px},{py} folder_kind={DropTargetFolder.Describe(folder)}");
                IReadOnlyList<string> written = bridge.ReceiveCallClipboardFiles(offer, folder);
                AppTrace.Write(TraceCategory, $"drop/take seq={seq} written={written.Count}");
                bridge.ConfirmCallClipboard(seq);
                if (DropTargetFolder.Describe(folder) == "desktop")
                {
                    PlaceOnDesktop(written, px, py, seq);
                }
                ui.TryEnqueue(() =>
                {
                    Received++;
                    Notice?.Invoke(written.Count == 1
                        ? Loc.F("Собеседник положил «{0}» в «{1}».", Path.GetFileName(written[0]), folder)
                        : Loc.F("Собеседник положил в «{0}» файлов: {1}.", folder, written.Count));
                });
            }
            catch (Exception ex)
            {
                ui.TryEnqueue(() =>
                {
                    Fail("take the peer's dropped files", ex);
                    Notice?.Invoke(Loc.T("Файлы собеседника не дошли."));
                });
            }
        });
    }

    /// A file written to the desktop folder lands in the first free cell; put it where it was dropped.
    /// The desktop's view lists a new file about a second after it is written, so ask until it does.
    private void PlaceOnDesktop(IReadOnlyList<string> written, int px, int py, ulong seq)
    {
        var waited = System.Diagnostics.Stopwatch.StartNew();
        DropTargetFolder.PlaceResult result;
        while (true)
        {
            result = Owner.Invoke(() => DropTargetFolder.PlaceOnDesktop(written, px, py));
            if (result != DropTargetFolder.PlaceResult.NotYet || waited.ElapsedMilliseconds >= DesktopPlaceWaitMs)
            {
                break;
            }

            Thread.Sleep(100);
        }

        AppTrace.Write(TraceCategory, $"drop/place seq={seq} result={result} ms={waited.ElapsedMilliseconds}");
    }

    /// How long a dropped file may take to show up in the desktop's view (seen: ~1.2 s).
    private const int DesktopPlaceWaitMs = 5000;

    private void Opened(ulong reader)
    {
        lock (openReaders)
        {
            openReaders.Add(reader);
        }
    }

    private void Closed(ulong reader)
    {
        lock (openReaders)
        {
            openReaders.Remove(reader);
        }
    }

    private void Fail(string what, Exception ex)
    {
        LastError = ex.Message;
        AppTrace.WriteFailure(TraceCategory, what, ex);
    }

    private void Send(Func<ulong> send)
    {
        Interlocked.Increment(ref sendsInFlight);
        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                send();
                ui.TryEnqueue(() => Sent++);
            }
            catch (Exception ex)
            {
                ui.TryEnqueue(() => Fail("send a clipboard change", ex));
            }
            finally
            {
                Interlocked.Decrement(ref sendsInFlight);
            }
        });
    }

    private async void OnClipboardChanged(object? sender, object e)
    {
        lock (ownWriteLock)
        {
            if (!active || GetClipboardSequenceNumber() == ownWriteSequence)
            {
                return; // our own write of the peer's change
            }
        }

        Func<ulong>? send;
        try
        {
            uint changed = GetClipboardSequenceNumber();
            for (int tried = 0; ; tried++)
            {
                try
                {
                    send = await ReadAsync(Clipboard.GetContent());
                    break;
                }
                catch (Exception ex) when (tried < PutRetries)
                {
                    Fail($"read the clipboard, try {tried + 1}", ex); // another program holds it open
                }

                await Task.Delay(Math.Min(200 << tried, 3_000));
                if (!active || GetClipboardSequenceNumber() != changed)
                {
                    return; // a newer change has its own event
                }
            }
        }
        catch (Exception ex)
        {
            Fail("read the clipboard", ex);
            return;
        }

        if (send is not null && active)
        {
            Send(send);
        }
    }

    /// Files first (Explorer's copy carries their names as text too), then text (a spreadsheet copy
    /// carries a picture too), then a picture as PNG; what is over the limits stays here.
    private async Task<Func<ulong>?> ReadAsync(DataPackageView view)
    {
        if (view.Contains(StandardDataFormats.StorageItems))
        {
            IReadOnlyList<IStorageItem> items = await view.GetStorageItemsAsync();
            string[] paths = [.. items.Select(item => item.Path).Where(path => !string.IsNullOrEmpty(path))];
            return paths.Length == 0 ? null : () => bridge.SendCallClipboardFiles(paths);
        }

        if (view.Contains(StandardDataFormats.Text))
        {
            string text = await view.GetTextAsync();
            return (ulong)System.Text.Encoding.UTF8.GetByteCount(text) <= TextMaxBytes ? () => bridge.SendCallClipboardText(text) : null;
        }

        if (!view.Contains(StandardDataFormats.Bitmap))
        {
            return null;
        }

        RandomAccessStreamReference reference = await view.GetBitmapAsync();
        using IRandomAccessStreamWithContentType source = await reference.OpenReadAsync();
        BitmapDecoder decoder = await BitmapDecoder.CreateAsync(source);
        using SoftwareBitmap bitmap = await decoder.GetSoftwareBitmapAsync(BitmapPixelFormat.Bgra8, BitmapAlphaMode.Premultiplied);
        using InMemoryRandomAccessStream png = new();
        BitmapEncoder encoder = await BitmapEncoder.CreateAsync(BitmapEncoder.PngEncoderId, png);
        encoder.SetSoftwareBitmap(bitmap);
        await encoder.FlushAsync();
        byte[] bytes = new byte[png.Size];
        using (DataReader reader = new(png.GetInputStreamAt(0)))
        {
            await reader.LoadAsync((uint)png.Size);
            reader.ReadBytes(bytes);
        }

        return (ulong)bytes.Length <= PngMaxBytes ? () => bridge.SendCallClipboardPng(bytes) : null;
    }

    // The core's limits (omni-types CALL_CLIPBOARD_TEXT_MAX_BYTES, CALL_CLIPBOARD_PNG_MAX_BYTES): a
    // bigger text or picture stays here. Files have no size limit.
    internal const ulong TextMaxBytes = 16 * 1024 * 1024;
    internal const ulong PngMaxBytes = 64 * 1024 * 1024;

    /// A Ctrl+V or Shift+Insert press, given the keys already held.
    internal static bool IsPaste(ushort vk, IReadOnlyCollection<ushort> held)
    {
        static bool Any(IReadOnlyCollection<ushort> keys, params ushort[] wanted) => wanted.Any(keys.Contains);
        return (vk == 0x56 && Any(held, 0x11, 0xA2, 0xA3)) || (vk == 0x2D && Any(held, 0x10, 0xA0, 0xA1));
    }

    [LibraryImport("user32.dll")]
    private static partial uint GetClipboardSequenceNumber();
}
