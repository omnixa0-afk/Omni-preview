using System.Runtime.InteropServices;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// While we control the peer's screen with our window in front, every key goes to the peer — the
/// ones the system keeps for itself too (Win, Alt+Tab, Alt+Esc, Ctrl+Esc), which never reach an app's
/// window: a low-level keyboard hook takes them before the system acts on them here, as remote
/// desktop clients do. Ctrl+Alt+Del and Win+L stay local: no hook sees them.
/// The hook lives only while we control, and lets through every key typed elsewhere.
/// </summary>
internal sealed unsafe partial class ControlKeyboardCapture : IDisposable
{
    private const string TraceCategory = "screen-control";
    private readonly IntPtr window;
    private readonly ScreenControlViewer viewer;
    private readonly IntPtr hook;
    /// The one capture there is: the hook's entry point is static (no marshalled delegate).
    private static ControlKeyboardCapture? current;
    /// Keys whose press went to the peer: their release goes there too, wherever focus is by then.
    private readonly Dictionary<(ushort Vk, ushort Scan), bool> taken = new();
    /// Keys on their way to the viewer, in order. The hook only queues: ScreenControlViewer.Key may
    /// ask the core about the clipboard (a Ctrl+V waits for it), and a hook that keeps the system
    /// waiting past LowLevelHooksTimeout is skipped, then dropped without a word.
    private readonly System.Collections.Concurrent.BlockingCollection<(ushort Vk, ushort Scan, bool Extended, bool Down)> keys = new();

    private ControlKeyboardCapture(IntPtr window, ScreenControlViewer viewer)
    {
        this.window = window;
        this.viewer = viewer;
        current?.Dispose();
        current = this;
        new Thread(Deliver) { IsBackground = true, Name = "omni-control-keys" }.Start();
        hook = SetWindowsHookEx(13 /* WH_KEYBOARD_LL */, &Hooked, GetModuleHandle(IntPtr.Zero), 0);
    }

    private void Deliver()
    {
        foreach ((ushort vk, ushort scan, bool extended, bool down) in keys.GetConsumingEnumerable())
        {
            try
            {
                viewer.Key(vk, scan, extended, down);
            }
            catch (Exception ex)
            {
                AppTrace.WriteFailure(TraceCategory, "forward a key", ex);
            }
        }
    }

    /// Take the keyboard for `viewer` while `window` is in front; null if the system refused the
    /// hook (then only keys that reach the window go, as before).
    internal static ControlKeyboardCapture? Start(IntPtr window, ScreenControlViewer viewer)
    {
        var capture = new ControlKeyboardCapture(window, viewer);
        if (capture.hook != IntPtr.Zero)
        {
            return capture;
        }

        AppTrace.Write(TraceCategory, $"keyboard-hook refused error={Marshal.GetLastPInvokeError()}");
        capture.Dispose();
        return null;
    }

    public void Dispose()
    {
        if (current == this)
        {
            current = null;
        }

        if (hook != IntPtr.Zero)
        {
            UnhookWindowsHookEx(hook);
        }

        ReleaseTaken();
        keys.CompleteAdding(); // the thread hands over what is queued, then ends
    }

    [UnmanagedCallersOnly(CallConvs = new[] { typeof(System.Runtime.CompilerServices.CallConvStdcall) })]
    private static IntPtr Hooked(int code, IntPtr message, IntPtr data)
    {
        try
        {
            if (current is { } capture)
            {
                return capture.OnKey(code, message, data);
            }
        }
        catch (Exception)
        {
            // An exception out of an UnmanagedCallersOnly method ends the process: the key goes on.
        }

        return CallNextHookEx(IntPtr.Zero, code, message, data);
    }

    // Runs on the thread that set the hook (the UI thread) and must answer fast: it only queues.
    private IntPtr OnKey(int code, IntPtr message, IntPtr data)
    {
        if (code < 0 || keys.IsAddingCompleted)
        {
            return CallNextHookEx(IntPtr.Zero, code, message, data);
        }

        var key = (KeyboardLowLevel*)data;
        if ((key->Flags & 0x10 /* LLKHF_INJECTED */) != 0)
        {
            return CallNextHookEx(IntPtr.Zero, code, message, data); // not a hand on this keyboard
        }

        bool up = (key->Flags & 0x80 /* LLKHF_UP */) != 0;
        bool extended = (key->Flags & 0x01 /* LLKHF_EXTENDED */) != 0;
        var id = ((ushort)key->Vk, (ushort)key->Scan);
        if (up)
        {
            if (!taken.Remove(id))
            {
                return CallNextHookEx(IntPtr.Zero, code, message, data);
            }

            keys.Add((id.Item1, id.Item2, extended, false));
            return 1;
        }

        if (GetForegroundWindow() != window)
        {
            ReleaseTaken(); // focus went elsewhere with keys down there (Ctrl+Alt+Del): let them go
            return CallNextHookEx(IntPtr.Zero, code, message, data);
        }

        taken[id] = extended;
        keys.Add((id.Item1, id.Item2, extended, true));
        return 1;
    }

    private void ReleaseTaken()
    {
        foreach (((ushort vk, ushort scan), bool extended) in taken)
        {
            keys.Add((vk, scan, extended, false));
        }

        taken.Clear();
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct KeyboardLowLevel
    {
        public uint Vk;
        public uint Scan;
        public uint Flags;
        public uint Time;
        public UIntPtr ExtraInfo;
    }

    [LibraryImport("user32.dll", EntryPoint = "SetWindowsHookExW", SetLastError = true)]
    private static partial IntPtr SetWindowsHookEx(int idHook, delegate* unmanaged[Stdcall]<int, IntPtr, IntPtr, IntPtr> proc, IntPtr module, uint threadId);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool UnhookWindowsHookEx(IntPtr hook);

    [LibraryImport("user32.dll")]
    private static partial IntPtr CallNextHookEx(IntPtr hook, int code, IntPtr message, IntPtr data);

    [LibraryImport("user32.dll")]
    private static partial IntPtr GetForegroundWindow();

    [LibraryImport("kernel32.dll", EntryPoint = "GetModuleHandleW")]
    private static partial IntPtr GetModuleHandle(IntPtr name);
}
