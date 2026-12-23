using System;
using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// Notifications (docs/decisions/notifications.md): one command entry and the change wait.
internal static partial class NativeMethods
{
    private static OmniNotificationsCommandDelegate? omniNotificationsCommand;
    private static OmniNotificationsWaitChangeDelegate? omniNotificationsWaitChange;

    private static void LoadNotificationExports()
    {
        LoadExport(ref omniNotificationsCommand, nameof(omni_notifications_command));
        LoadExport(ref omniNotificationsWaitChange, nameof(omni_notifications_wait_change));
    }

    internal static IntPtr omni_notifications_command(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniNotificationsCommand!(handle, requestJson);
    }

    /// Blocks up to <paramref name="timeoutMs"/> until a notification was queued after
    /// <paramref name="since"/>; returns the current revision. Call from its own thread.
    internal static ulong omni_notifications_wait_change(ulong since, uint timeoutMs)
    {
        EnsureLoaded();
        return omniNotificationsWaitChange!(since, timeoutMs);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniNotificationsCommandDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong OmniNotificationsWaitChangeDelegate(ulong since, uint timeoutMs);
}
