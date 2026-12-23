using System.Runtime.InteropServices;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// Where files dropped on our shared screen go (docs/decisions/session-files.md): the folder open in
/// the Explorer window under the drop point, the desktop if the drop fell on it, otherwise
/// Downloads\Omni. Run on an STA thread (<see cref="ClipboardOwnerThread"/>): it asks the shell's
/// window list over COM, through raw vtable calls that survive trimming.
/// </summary>
internal static unsafe partial class DropTargetFolder
{
    private static readonly Guid ClsidShellWindows = new("9BA05972-F6A8-11CF-A442-00A0C90A8F39");
    private static readonly Guid IidShellWindows = new("85CB6900-4D95-11CF-960C-0080C7F4EE85");
    private static readonly Guid IidServiceProvider = new("6D5140C1-7436-11CE-8034-00AA006009FA");
    private static readonly Guid SidTopLevelBrowser = new("4C96BE40-915C-11CF-99D3-00AA004AE837");
    private static readonly Guid IidShellBrowser = new("000214E2-0000-0000-C000-000000000046");
    private static readonly Guid IidFolderView = new("CDE725B0-CCC9-4519-917E-325D72FAB4CE");
    private static readonly Guid IidShellFolder = new("000214E6-0000-0000-C000-000000000046");
    private static readonly Guid IidPersistFolder2 = new("1AC3D9F0-175C-11D1-95BE-00609797EA4F");
    private static readonly Guid FolderIdDownloads = new("374DE290-123F-4565-9164-39C4925E467B");

    /// The folder for a drop at screen pixel (`x`, `y`).
    internal static string At(int x, int y)
    {
        IntPtr root = GetAncestor(WindowFromPoint(new Point { X = x, Y = y }), 2 /* GA_ROOT */);
        string windowClass = ClassOf(root);
        if (windowClass is "Progman" or "WorkerW")
        {
            return Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory);
        }

        if (windowClass == "CabinetWClass" && ExplorerFolder(root) is { } folder)
        {
            return folder;
        }

        return Path.Combine(Downloads(), "Omni");
    }

    /// Which kind of place `folder` is, for the trace (no user paths in it).
    internal static string Describe(string folder) =>
        string.Equals(folder, Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory), StringComparison.OrdinalIgnoreCase)
            ? "desktop"
            : string.Equals(folder, Path.Combine(Downloads(), "Omni"), StringComparison.OrdinalIgnoreCase) ? "downloads-fallback" : "explorer";

    /// The fallback when nothing under the point names a folder.
    internal static string Downloads()
    {
        if (SHGetKnownFolderPath(in FolderIdDownloads, 0, IntPtr.Zero, out IntPtr path) == 0)
        {
            try
            {
                return Marshal.PtrToStringUni(path) ?? DefaultDownloads();
            }
            finally
            {
                Marshal.FreeCoTaskMem(path);
            }
        }

        return DefaultDownloads();
    }

    private static string DefaultDownloads() =>
        Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), "Downloads");

    private static string ClassOf(IntPtr window)
    {
        char* name = stackalloc char[64];
        int length = GetClassName(window, name, 64);
        return length > 0 ? new string(name, 0, length) : string.Empty;
    }

    /// The file-system folder shown in the Explorer window `top` — the visible tab's, if it has tabs.
    private static string? ExplorerFolder(IntPtr top)
    {
        Guid clsid = ClsidShellWindows, iid = IidShellWindows;
        if (CoCreateInstance(in clsid, IntPtr.Zero, 4 /* CLSCTX_LOCAL_SERVER */, in iid, out IntPtr windows) != 0)
        {
            return null;
        }

        try
        {
            int count = 0;
            if (Call<int>(windows, 7, &count) != 0) // IShellWindows::get_Count
            {
                return null;
            }

            for (int i = 0; i < count; i++)
            {
                Variant index = new() { Type = 3 /* VT_I4 */, Value = i };
                IntPtr item = IntPtr.Zero;
                var itemAt = (delegate* unmanaged[Stdcall]<IntPtr, Variant, IntPtr*, int>)VTable(windows, 8); // Item
                if (itemAt(windows, index, &item) != 0 || item == IntPtr.Zero)
                {
                    continue;
                }

                try
                {
                    if (FolderOfWindow(item, top) is { } folder)
                    {
                        return folder;
                    }
                }
                finally
                {
                    Marshal.Release(item);
                }
            }
        }
        finally
        {
            Marshal.Release(windows);
        }

        return null;
    }

    private static string? FolderOfWindow(IntPtr dispatch, IntPtr top)
    {
        Guid serviceIid = IidServiceProvider;
        if (Marshal.QueryInterface(dispatch, in serviceIid, out IntPtr services) != 0)
        {
            return null;
        }

        IntPtr browser = IntPtr.Zero, view = IntPtr.Zero, folderView = IntPtr.Zero, persist = IntPtr.Zero;
        try
        {
            Guid sid = SidTopLevelBrowser, browserIid = IidShellBrowser;
            var queryService = (delegate* unmanaged[Stdcall]<IntPtr, Guid*, Guid*, IntPtr*, int>)VTable(services, 3);
            if (queryService(services, &sid, &browserIid, &browser) != 0 || browser == IntPtr.Zero)
            {
                return null;
            }

            // IOleWindow::GetWindow: on Windows 10 the browser's window is the tab inside the frame
            // (ShellTabWindowClass), not the frame itself, so compare the frames.
            IntPtr window = IntPtr.Zero;
            if (Call<IntPtr>(browser, 3, &window) != 0 || GetAncestor(window, 2 /* GA_ROOT */) != top)
            {
                return null;
            }

            if (Call<IntPtr>(browser, 15, &view) != 0 || view == IntPtr.Zero) // QueryActiveShellView
            {
                return null;
            }

            IntPtr viewWindow = IntPtr.Zero;
            if (Call<IntPtr>(view, 3, &viewWindow) == 0 && viewWindow != IntPtr.Zero && !IsWindowVisible(viewWindow))
            {
                return null; // another tab of the same window
            }

            Guid folderViewIid = IidFolderView, persistIid = IidPersistFolder2;
            if (Marshal.QueryInterface(view, in folderViewIid, out folderView) != 0)
            {
                return null;
            }

            var getFolder = (delegate* unmanaged[Stdcall]<IntPtr, Guid*, IntPtr*, int>)VTable(folderView, 5); // IFolderView::GetFolder
            if (getFolder(folderView, &persistIid, &persist) != 0 || persist == IntPtr.Zero)
            {
                return null;
            }

            IntPtr pidl = IntPtr.Zero;
            if (Call<IntPtr>(persist, 5, &pidl) != 0 || pidl == IntPtr.Zero) // IPersistFolder2::GetCurFolder
            {
                return null;
            }

            try
            {
                char* path = stackalloc char[32768];
                return SHGetPathFromIDListEx(pidl, path, 32768, 0) ? new string(path) : null; // not a file-system folder: none
            }
            finally
            {
                Marshal.FreeCoTaskMem(pidl);
            }
        }
        finally
        {
            foreach (IntPtr held in new[] { persist, folderView, view, browser, services })
            {
                if (held != IntPtr.Zero)
                {
                    Marshal.Release(held);
                }
            }
        }
    }

    /// Puts the icons of `files` (already in the desktop folder) where they were dropped, the first
    /// under screen pixel (`x`, `y`) and the rest below it, and selects them, as a local drop does.
    /// A new file shows up in the desktop's view a moment after it is written, so this answers
    /// "not yet" until every file is in the view; the caller asks again. With auto-arrange on, the
    /// desktop puts the icons where it wants, and that is the user's choice.
    internal static PlaceResult PlaceOnDesktop(IReadOnlyList<string> files, int x, int y)
    {
        if (files.Count == 0)
        {
            return PlaceResult.Placed;
        }

        IntPtr view = DesktopShellView();
        if (view == IntPtr.Zero)
        {
            return PlaceResult.NoView;
        }

        IntPtr folderView = IntPtr.Zero, shellFolder = IntPtr.Zero;
        var children = new IntPtr[files.Count];
        try
        {
            Guid folderViewIid = IidFolderView, shellFolderIid = IidShellFolder;
            if (Marshal.QueryInterface(view, in folderViewIid, out folderView) != 0)
            {
                return PlaceResult.NoView;
            }

            var getFolder = (delegate* unmanaged[Stdcall]<IntPtr, Guid*, IntPtr*, int>)VTable(folderView, 5); // IFolderView::GetFolder
            if (getFolder(folderView, &shellFolderIid, &shellFolder) != 0 || shellFolder == IntPtr.Zero)
            {
                return PlaceResult.NoView;
            }

            var parse = (delegate* unmanaged[Stdcall]<IntPtr, IntPtr, IntPtr, char*, uint*, IntPtr*, uint*, int>)VTable(shellFolder, 3); // IShellFolder::ParseDisplayName
            var positionOf = (delegate* unmanaged[Stdcall]<IntPtr, IntPtr, Point*, int>)VTable(folderView, 11); // IFolderView::GetItemPosition
            for (int i = 0; i < files.Count; i++)
            {
                fixed (char* name = Path.GetFileName(files[i]))
                {
                    IntPtr child = IntPtr.Zero;
                    if (parse(shellFolder, IntPtr.Zero, IntPtr.Zero, name, null, &child, null) != 0 || child == IntPtr.Zero)
                    {
                        return PlaceResult.NotYet;
                    }

                    children[i] = child;
                }

                Point at;
                if (positionOf(folderView, children[i], &at) != 0)
                {
                    return PlaceResult.NotYet; // not in the view yet
                }
            }

            // Item positions are the top-left of the item's cell in the list view's client area.
            IntPtr viewWindow = IntPtr.Zero;
            if (Call<IntPtr>(view, 3, &viewWindow) != 0 || viewWindow == IntPtr.Zero) // IOleWindow::GetWindow
            {
                return PlaceResult.NoView;
            }

            IntPtr list = FindWindowEx(viewWindow, IntPtr.Zero, "SysListView32", null);
            var origin = new Point { X = x, Y = y };
            if (!ScreenToClient(list != IntPtr.Zero ? list : viewWindow, ref origin))
            {
                return PlaceResult.NoView;
            }

            Point spacing;
            if (Call<Point>(folderView, 12, &spacing) != 0 || spacing.X <= 0 || spacing.Y <= 0) // IFolderView::GetSpacing
            {
                spacing = new Point { X = 75, Y = 75 };
            }

            Point* points = stackalloc Point[files.Count];
            for (int i = 0; i < files.Count; i++)
            {
                points[i] = new Point { X = origin.X - spacing.X / 2, Y = origin.Y - spacing.Y / 4 + i * spacing.Y };
            }

            fixed (IntPtr* items = children)
            {
                var selectAndPosition = (delegate* unmanaged[Stdcall]<IntPtr, uint, IntPtr*, Point*, uint, int>)VTable(folderView, 16); // IFolderView::SelectAndPositionItems
                const uint flags = 0x80 /* SVSI_POSITIONITEM */ | 0x1 /* SVSI_SELECT */ | 0x4 /* SVSI_DESELECTOTHERS */;
                return selectAndPosition(folderView, (uint)files.Count, items, points, flags) == 0 ? PlaceResult.Placed : PlaceResult.Refused;
            }
        }
        finally
        {
            foreach (IntPtr child in children)
            {
                if (child != IntPtr.Zero)
                {
                    Marshal.FreeCoTaskMem(child);
                }
            }

            foreach (IntPtr held in new[] { shellFolder, folderView, view })
            {
                if (held != IntPtr.Zero)
                {
                    Marshal.Release(held);
                }
            }
        }
    }

    internal enum PlaceResult
    {
        Placed,
        NotYet,
        NoView,
        Refused,
    }

    /// The shell view of the desktop (IShellView), or zero.
    private static IntPtr DesktopShellView()
    {
        Guid clsid = ClsidShellWindows, iid = IidShellWindows;
        if (CoCreateInstance(in clsid, IntPtr.Zero, 4 /* CLSCTX_LOCAL_SERVER */, in iid, out IntPtr windows) != 0)
        {
            return IntPtr.Zero;
        }

        IntPtr dispatch = IntPtr.Zero, services = IntPtr.Zero, browser = IntPtr.Zero, view = IntPtr.Zero;
        try
        {
            Variant location = new() { Type = 3 /* VT_I4 */, Value = 0 /* CSIDL_DESKTOP */ };
            Variant root = new() { Type = 0 /* VT_EMPTY */ };
            int window = 0;
            var find = (delegate* unmanaged[Stdcall]<IntPtr, Variant*, Variant*, int, int*, int, IntPtr*, int>)VTable(windows, 15); // IShellWindows::FindWindowSW
            if (find(windows, &location, &root, 8 /* SWC_DESKTOP */, &window, 1 /* SWFO_NEEDDISPATCH */, &dispatch) != 0 || dispatch == IntPtr.Zero)
            {
                return IntPtr.Zero;
            }

            Guid serviceIid = IidServiceProvider;
            if (Marshal.QueryInterface(dispatch, in serviceIid, out services) != 0)
            {
                return IntPtr.Zero;
            }

            Guid sid = SidTopLevelBrowser, browserIid = IidShellBrowser;
            var queryService = (delegate* unmanaged[Stdcall]<IntPtr, Guid*, Guid*, IntPtr*, int>)VTable(services, 3);
            if (queryService(services, &sid, &browserIid, &browser) != 0 || browser == IntPtr.Zero)
            {
                return IntPtr.Zero;
            }

            if (Call<IntPtr>(browser, 15, &view) != 0) // IShellBrowser::QueryActiveShellView
            {
                return IntPtr.Zero;
            }

            IntPtr found = view;
            view = IntPtr.Zero; // handed to the caller
            return found;
        }
        finally
        {
            foreach (IntPtr held in new[] { view, browser, services, dispatch, windows })
            {
                if (held != IntPtr.Zero)
                {
                    Marshal.Release(held);
                }
            }
        }
    }

    private static void* VTable(IntPtr instance, int slot) => (*(void***)instance)[slot];

    /// A method taking one out-pointer.
    private static int Call<T>(IntPtr instance, int slot, T* result) where T : unmanaged =>
        ((delegate* unmanaged[Stdcall]<IntPtr, T*, int>)VTable(instance, slot))(instance, result);

    [StructLayout(LayoutKind.Explicit, Size = 24)]
    private struct Variant
    {
        [FieldOffset(0)] public ushort Type;
        [FieldOffset(8)] public long Value;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Point
    {
        public int X;
        public int Y;
    }

    [LibraryImport("user32.dll")]
    private static partial IntPtr WindowFromPoint(Point point);

    [LibraryImport("user32.dll")]
    private static partial IntPtr GetAncestor(IntPtr window, uint flags);

    [LibraryImport("user32.dll", EntryPoint = "FindWindowExW", StringMarshalling = StringMarshalling.Utf16)]
    private static partial IntPtr FindWindowEx(IntPtr parent, IntPtr after, string? className, string? title);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool ScreenToClient(IntPtr window, ref Point point);

    [LibraryImport("user32.dll", EntryPoint = "GetClassNameW")]
    private static partial int GetClassName(IntPtr window, char* name, int capacity);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool IsWindowVisible(IntPtr window);

    [LibraryImport("ole32.dll")]
    private static partial int CoCreateInstance(in Guid clsid, IntPtr outer, uint context, in Guid iid, out IntPtr instance);

    [LibraryImport("shell32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool SHGetPathFromIDListEx(IntPtr pidl, char* path, uint capacity, uint flags);

    [LibraryImport("shell32.dll")]
    private static partial int SHGetKnownFolderPath(in Guid folder, uint flags, IntPtr token, out IntPtr path);
}
