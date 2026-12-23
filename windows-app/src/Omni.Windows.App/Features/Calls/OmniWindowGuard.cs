using System.Runtime.InteropServices;
using System.Text;

namespace Omni.Windows.App.Features.Calls;

/// Limited remote access (docs/decisions/remote-control-v2.md §1): the controller may not use Omni on
/// this computer — no one widens their own access through it. Which window a remote click or key would
/// reach: the window under the point (for the mouse) or in front (for keys), traced to its process;
/// any process running this very Omni exe counts — this one, its tray menu and file dialogs, and a
/// second copy started from it.
internal static class OmniWindowGuard
{
    private const uint GaRoot = 2;
    private const uint ProcessQueryLimitedInformation = 0x1000;

    private static readonly string? OwnExe = Environment.ProcessPath;

    internal static bool IsOmniAt(int x, int y) => IsOmniWindow(WindowFromPoint(new Point { X = x, Y = y }));

    internal static bool IsOmniInFront() => IsOmniWindow(GetForegroundWindow());

    private static bool IsOmniWindow(IntPtr window)
    {
        if (window == IntPtr.Zero)
        {
            return false;
        }

        IntPtr root = GetAncestor(window, GaRoot);
        _ = GetWindowThreadProcessId(root == IntPtr.Zero ? window : root, out uint pid);
        if (pid == 0)
        {
            return false;
        }

        if (pid == (uint)Environment.ProcessId)
        {
            return true;
        }

        return OwnExe is not null && string.Equals(ImagePathOf(pid), OwnExe, StringComparison.OrdinalIgnoreCase);
    }

    private static string? ImagePathOf(uint pid)
    {
        IntPtr process = OpenProcess(ProcessQueryLimitedInformation, false, pid);
        if (process == IntPtr.Zero)
        {
            return null; // a process we may not even query (elevated): not this Omni
        }

        try
        {
            StringBuilder path = new(1024);
            int length = path.Capacity;
            return QueryFullProcessImageName(process, 0, path, ref length) ? path.ToString(0, length) : null;
        }
        finally
        {
            CloseHandle(process);
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Point
    {
        public int X;
        public int Y;
    }

    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(Point point);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern IntPtr GetAncestor(IntPtr window, uint flags);

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(uint access, bool inherit, uint processId);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder path, ref int size);

    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);
}
