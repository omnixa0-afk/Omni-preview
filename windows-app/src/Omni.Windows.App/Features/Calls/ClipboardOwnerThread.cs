using System.Collections.Concurrent;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// A thread of its own (STA, with a message loop) that owns the virtual files we put on the clipboard
/// and finds the folder under a drop. COM calls from Explorer to our data object and its streams are
/// served here — a read waiting for the next piece of a file waits here, never in the window. Work is
/// posted to a message-only window, so it runs even inside a modal loop (an outgoing COM call), where
/// a bare thread message would be dropped.
/// </summary>
internal sealed unsafe partial class ClipboardOwnerThread
{
    private const uint WmApp = 0x8000;
    private static readonly IntPtr HwndMessage = new(-3);
    private static readonly ConcurrentDictionary<IntPtr, ClipboardOwnerThread> Windows = new();

    private readonly ConcurrentQueue<Action> work = new();
    private readonly ManualResetEventSlim ready = new();
    private IntPtr window;

    internal ClipboardOwnerThread()
    {
        Thread thread = new(Run) { IsBackground = true, Name = "omni-clipboard-owner" };
        thread.SetApartmentState(ApartmentState.STA);
        thread.Start();
        ready.Wait();
        if (window == IntPtr.Zero)
        {
            throw new InvalidOperationException("the clipboard owner window was not created");
        }
    }

    /// Run `action` on this thread.
    internal void Post(Action action)
    {
        work.Enqueue(action);
        PostMessage(window, WmApp, IntPtr.Zero, IntPtr.Zero);
    }

    /// Run `func` on this thread and wait for it.
    internal T Invoke<T>(Func<T> func)
    {
        TaskCompletionSource<T> done = new(TaskCreationOptions.RunContinuationsAsynchronously);
        Post(() =>
        {
            try
            {
                done.SetResult(func());
            }
            catch (Exception ex)
            {
                done.SetException(ex);
            }
        });
        return done.Task.GetAwaiter().GetResult();
    }

    private void Drain()
    {
        while (work.TryDequeue(out Action? action))
        {
            try
            {
                action();
            }
            catch (Exception ex)
            {
                AppTrace.WriteFailure("session-clipboard", "clipboard owner work", ex);
            }
        }
    }

    private void Run()
    {
        Ole.OleInitialize(IntPtr.Zero);
        fixed (char* className = "OmniClipboardOwner")
        {
            WndClass windowClass = new()
            {
                WndProc = (IntPtr)(delegate* unmanaged[Stdcall]<IntPtr, uint, IntPtr, IntPtr, IntPtr>)&WindowProc,
                Instance = GetModuleHandle(IntPtr.Zero),
                ClassName = className,
            };
            RegisterClass(in windowClass); // a second owner in this process finds the class already there
            window = CreateWindowEx(0, className, className, 0, 0, 0, 0, 0, HwndMessage, IntPtr.Zero, windowClass.Instance, IntPtr.Zero);
        }

        if (window != IntPtr.Zero)
        {
            Windows[window] = this;
        }

        ready.Set();
        while (window != IntPtr.Zero && GetMessage(out Msg message, IntPtr.Zero, 0, 0) > 0)
        {
            TranslateMessage(in message);
            DispatchMessage(in message);
        }
    }

    [UnmanagedCallersOnly(CallConvs = [typeof(CallConvStdcall)])]
    private static IntPtr WindowProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam)
    {
        if (message == WmApp && Windows.TryGetValue(hwnd, out ClipboardOwnerThread? owner))
        {
            owner.Drain();
            return IntPtr.Zero;
        }

        return DefWindowProc(hwnd, message, wParam, lParam);
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct WndClass
    {
        public uint Style;
        public IntPtr WndProc;
        public int ClassExtra;
        public int WindowExtra;
        public IntPtr Instance;
        public IntPtr Icon;
        public IntPtr Cursor;
        public IntPtr Background;
        public char* MenuName;
        public char* ClassName;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Msg
    {
        public IntPtr Hwnd;
        public uint Message;
        public IntPtr WParam;
        public IntPtr LParam;
        public uint Time;
        public int X;
        public int Y;
        public uint Private;
    }

    [LibraryImport("kernel32.dll", EntryPoint = "GetModuleHandleW")]
    private static partial IntPtr GetModuleHandle(IntPtr name);

    [LibraryImport("user32.dll", EntryPoint = "RegisterClassW")]
    private static partial ushort RegisterClass(in WndClass windowClass);

    [LibraryImport("user32.dll", EntryPoint = "CreateWindowExW")]
    private static partial IntPtr CreateWindowEx(
        uint exStyle, char* className, char* windowName, uint style, int x, int y, int width, int height,
        IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);

    [LibraryImport("user32.dll", EntryPoint = "DefWindowProcW")]
    private static partial IntPtr DefWindowProc(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);

    [LibraryImport("user32.dll", EntryPoint = "GetMessageW")]
    private static partial int GetMessage(out Msg message, IntPtr hwnd, uint min, uint max);

    [LibraryImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool TranslateMessage(in Msg message);

    [LibraryImport("user32.dll", EntryPoint = "DispatchMessageW")]
    private static partial IntPtr DispatchMessage(in Msg message);

    [LibraryImport("user32.dll", EntryPoint = "PostMessageW")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static partial bool PostMessage(IntPtr hwnd, uint message, IntPtr wParam, IntPtr lParam);
}
