using System;
using System.Runtime.InteropServices;
using System.Text;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The owner's machine during a remote-control session (docs/decisions/remote-access-for-contacts.md).
/// Unattended access is used exactly when nobody sits at the computer — and then the display is
/// usually asleep, and a display that is really off gives screen capture nothing to compose. (The
/// live `loop=0fps` of 2026-10-05 first blamed on this was a different bug — the frame pool raised
/// no events off the UI thread, see ScreenShareCaptureSource.Start.) So the session wakes the display and keeps it on until it ends; and it can tell when the workstation is locked,
/// which no injected input can get past (Windows keeps the secure desktop to itself).
/// </summary>
internal static class OwnerSessionPower
{
    private const uint EsContinuous = 0x80000000;
    private const uint EsSystemRequired = 0x00000001;
    private const uint EsDisplayRequired = 0x00000002;

    /// Keep the display (and the machine) on while the session runs; off releases it. Per thread —
    /// call it from the UI thread both times.
    internal static void KeepDisplayOn(bool on) =>
        SetThreadExecutionState(on ? EsContinuous | EsDisplayRequired | EsSystemRequired : EsContinuous);

    /// Wake a sleeping display now: a one-pixel injected move and back. Injected, so the
    /// "owner's own hand" guard does not mistake it for the owner.
    internal static void WakeDisplay()
    {
        Input there = new() { Type = 0, Mouse = new MouseInput { Dx = 1, Flags = 0x0001 } };
        Input back = new() { Type = 0, Mouse = new MouseInput { Dx = -1, Flags = 0x0001 } };
        SendInput(2, new[] { there, back }, Marshal.SizeOf<Input>());
    }

    /// What holds the input desktop when it is not the user's ("Default").
    internal enum InputDesktopHolder
    {
        /// The user's desktop: nothing stands in the way.
        User,
        /// The session is locked: the lock screen or the sign-in screen.
        LockScreen,
        /// The session is not locked, yet the secure desktop is up: a UAC prompt.
        SecurePrompt,
    }

    /// Who holds the input desktop. Unknown (a call failed) counts as the user's — never invent an
    /// obstacle; a secure desktop whose session state cannot be read counts as the lock screen, as it
    /// did before the two were told apart.
    internal static InputDesktopHolder InputDesktop()
    {
        IntPtr desktop = OpenInputDesktop(0, false, DesktopReadObjects);
        if (desktop != IntPtr.Zero)
        {
            try
            {
                var name = new StringBuilder(256);
                if (!GetUserObjectInformation(desktop, UoiName, name, name.Capacity * 2, out _) ||
                    string.Equals(name.ToString(), "Default", StringComparison.OrdinalIgnoreCase))
                {
                    return InputDesktopHolder.User;
                }
            }
            finally
            {
                CloseDesktop(desktop);
            }
        }

        // The secure desktop (it refuses to be opened, or is named "Winlogon"): the lock screen and a
        // UAC prompt both look like this; only the session's own lock flag tells them apart.
        return SessionIsUnlocked() ? InputDesktopHolder.SecurePrompt : InputDesktopHolder.LockScreen;
    }

    /// The session says it is not locked (WTSSessionInfoEx, WTS_SESSIONSTATE_UNLOCK). False when it
    /// is locked or the flag cannot be read.
    private static bool SessionIsUnlocked()
    {
        if (!WTSQuerySessionInformation(IntPtr.Zero, WtsCurrentSession, WtsSessionInfoEx, out IntPtr buffer, out int bytes))
        {
            return false;
        }

        try
        {
            // WTSINFOEXW: Level (DWORD), then WTSINFOEX_LEVEL1_W: SessionId, SessionState, SessionFlags.
            return bytes >= 16 && Marshal.ReadInt32(buffer, 0) == 1 && Marshal.ReadInt32(buffer, 12) == WtsSessionStateUnlock;
        }
        finally
        {
            WTSFreeMemory(buffer);
        }
    }

    private const int WtsCurrentSession = -1;
    private const int WtsSessionInfoEx = 25;
    private const int WtsSessionStateUnlock = 1;

    private const uint DesktopReadObjects = 0x0001;
    private const int UoiName = 2;

    /// The window in front belongs to a process above ours — run as administrator: Task Manager, an
    /// elevated app. Windows (UIPI) drops every injected event aimed at it, without a word, so the
    /// controller's mouse and keys are dead until it leaves the front: a click on another window takes it
    /// from there (PastAdminWindow). Unknown counts as not — never invent an obstacle.
    internal static bool ForegroundIsAboveUs() => IsAboveUs(GetForegroundWindow());

    internal static bool IsAboveUs(IntPtr window)
    {
        if (window == IntPtr.Zero || OurIntegrity.Value is not { } ours)
        {
            return false;
        }

        _ = GetWindowThreadProcessId(window, out uint processId);
        if (processId == 0 || processId == (uint)Environment.ProcessId)
        {
            return false;
        }

        IntPtr process = OpenProcess(ProcessQueryLimitedInformation, false, processId);
        if (process == IntPtr.Zero)
        {
            return false;
        }

        try
        {
            if (!OpenProcessToken(process, TokenQuery, out IntPtr token))
            {
                // An elevated process keeps its token from a reader below it: closed to us is above us
                // — unless nothing is above us.
                return Marshal.GetLastWin32Error() == ErrorAccessDenied && ours < SecurityMandatoryHighRid;
            }

            try
            {
                return IntegrityOf(token) is { } theirs && theirs > ours;
            }
            finally
            {
                CloseHandle(token);
            }
        }
        finally
        {
            CloseHandle(process);
        }
    }

    private static readonly Lazy<int?> OurIntegrity = new(() =>
    {
        if (!OpenProcessToken(GetCurrentProcess(), TokenQuery, out IntPtr token))
        {
            return null;
        }

        try
        {
            return IntegrityOf(token);
        }
        finally
        {
            CloseHandle(token);
        }
    });

    /// The token's mandatory level (its label's last sub-authority: 0x2000 medium, 0x3000 high, ...).
    private static int? IntegrityOf(IntPtr token)
    {
        _ = GetTokenInformation(token, TokenIntegrityLevel, IntPtr.Zero, 0, out int needed);
        if (needed <= 0)
        {
            return null;
        }

        IntPtr buffer = Marshal.AllocHGlobal(needed);
        try
        {
            if (!GetTokenInformation(token, TokenIntegrityLevel, buffer, needed, out _))
            {
                return null;
            }

            IntPtr sid = Marshal.ReadIntPtr(buffer); // TOKEN_MANDATORY_LABEL.Label.Sid
            byte count = Marshal.ReadByte(GetSidSubAuthorityCount(sid));
            return count == 0 ? null : Marshal.ReadInt32(GetSidSubAuthority(sid, (uint)(count - 1)));
        }
        finally
        {
            Marshal.FreeHGlobal(buffer);
        }
    }

    private const uint ProcessQueryLimitedInformation = 0x1000;
    private const uint TokenQuery = 0x0008;
    private const int TokenIntegrityLevel = 25;
    private const int ErrorAccessDenied = 5;
    private const int SecurityMandatoryHighRid = 0x3000;

    [StructLayout(LayoutKind.Sequential)]
    private struct Input
    {
        public uint Type;
        public MouseInput Mouse;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput
    {
        public int Dx;
        public int Dy;
        public uint MouseData;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }

    [DllImport("kernel32.dll")]
    private static extern uint SetThreadExecutionState(uint flags);

    [DllImport("user32.dll")]
    private static extern uint SendInput(uint count, Input[] inputs, int size);

    [DllImport("user32.dll", SetLastError = true)]
    private static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);

    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool GetUserObjectInformation(IntPtr obj, int index, StringBuilder info, int length, out int needed);

    [DllImport("user32.dll")]
    private static extern bool CloseDesktop(IntPtr desktop);

    [DllImport("wtsapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool WTSQuerySessionInformation(IntPtr server, int sessionId, int infoClass, out IntPtr buffer, out int bytesReturned);

    [DllImport("wtsapi32.dll")]
    private static extern void WTSFreeMemory(IntPtr memory);

    [DllImport("user32.dll")]
    private static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern IntPtr OpenProcess(uint access, bool inherit, uint processId);

    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();

    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(IntPtr handle);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int infoClass, IntPtr info, int length, out int needed);

    [DllImport("advapi32.dll")]
    private static extern IntPtr GetSidSubAuthorityCount(IntPtr sid);

    [DllImport("advapi32.dll")]
    private static extern IntPtr GetSidSubAuthority(IntPtr sid, uint index);
}
