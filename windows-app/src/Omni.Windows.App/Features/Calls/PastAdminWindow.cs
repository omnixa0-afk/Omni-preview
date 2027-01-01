using System.Runtime.InteropServices;

namespace Omni.Windows.App.Features.Calls;

/// The way out from under an administrator's window (docs/bugs/an-admin-window-froze-the-remote-hand.md).
/// While such a window is in front Windows (UIPI) drops ALL injected input, the pointer's moves over
/// other windows included, so the controller cannot even click past it. A program may still bring a
/// window of its OWN forward by restoring it from minimized; with that window in front input lands
/// again and the controller's click does the rest. The administrator's window itself stays out of reach.
internal static class PastAdminWindow
{
    private const int StepLimitMs = 400;
    /// The step window goes once the click has given the front to another window, or after this.
    private const int StepHoldMs = 1_500;

    /// A press at this point would be lost only because an administrator's window is in front: the
    /// window under the point is an ordinary one.
    internal static bool Blocks(int x, int y)
    {
        IntPtr front = GetForegroundWindow();
        if (!OwnerSessionPower.IsAboveUs(front))
        {
            return false;
        }

        IntPtr target = WindowFromPoint(new Point { X = x, Y = y });
        return target != IntPtr.Zero && !OwnerSessionPower.IsAboveUs(target);
    }

    /// Take the front with an invisible window of our own. True when input can land again.
    internal static bool StepOut()
    {
        bool stepped = false;
        using ManualResetEventSlim answered = new();
        Thread thread = new(() => Step(ok => { stepped = ok; answered.Set(); }))
        {
            IsBackground = true,
            Name = "omni-past-admin-window",
        };
        thread.Start();
        answered.Wait();
        return stepped;
    }

    // Its own thread: a window belongs to the thread that made it, and has to answer messages while it
    // is in front.
    private static void Step(Action<bool> answer)
    {
        IntPtr window = CreateWindowEx(
            WsExToolWindow | WsExLayered, "Static", null, WsPopup, 0, 0, 1, 1, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero);
        if (window == IntPtr.Zero)
        {
            answer(false);
            return;
        }

        SetLayeredWindowAttributes(window, 0, 0, LwaAlpha);
        ShowWindow(window, SwShowMinimized);
        ShowWindow(window, SwRestore);
        bool front = PumpUntil(() => GetForegroundWindow() == window, StepLimitMs);
        answer(front);
        if (front)
        {
            PumpUntil(() => GetForegroundWindow() != window, StepHoldMs);
        }

        DestroyWindow(window);
    }

    private static bool PumpUntil(Func<bool> reached, int limitMs)
    {
        long end = Environment.TickCount64 + limitMs;
        while (!reached())
        {
            if (Environment.TickCount64 >= end)
            {
                return false;
            }

            while (PeekMessage(out Message message, IntPtr.Zero, 0, 0, PmRemove))
            {
                DispatchMessage(in message);
            }

            Thread.Sleep(5);
        }

        return true;
    }

    private const uint WsPopup = 0x80000000;
    private const uint WsExToolWindow = 0x00000080;
    private const uint WsExLayered = 0x00080000;
    private const uint LwaAlpha = 0x2;
    private const int SwShowMinimized = 2;
    private const int SwRestore = 9;
    private const uint PmRemove = 1;

    [StructLayout(LayoutKind.Sequential)]
    private struct Point
    {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Message
    {
        public IntPtr Window;
        public uint Id;
        public IntPtr WParam;
        public IntPtr LParam;
        public uint Time;
        public Point At;
        public uint Private;
    }

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(Point point);

    [DllImport("user32.dll", EntryPoint = "CreateWindowExW", CharSet = CharSet.Unicode)]
    private static extern IntPtr CreateWindowEx(
        uint exStyle, string className, string? name, uint style, int x, int y, int width, int height,
        IntPtr parent, IntPtr menu, IntPtr instance, IntPtr param);

    [DllImport("user32.dll")]
    private static extern bool SetLayeredWindowAttributes(IntPtr window, uint key, byte alpha, uint flags);

    [DllImport("user32.dll")]
    private static extern bool ShowWindow(IntPtr window, int command);

    [DllImport("user32.dll")]
    private static extern bool DestroyWindow(IntPtr window);

    [DllImport("user32.dll", EntryPoint = "PeekMessageW")]
    private static extern bool PeekMessage(out Message message, IntPtr window, uint first, uint last, uint remove);

    [DllImport("user32.dll", EntryPoint = "DispatchMessageW")]
    private static extern IntPtr DispatchMessage(in Message message);
}
