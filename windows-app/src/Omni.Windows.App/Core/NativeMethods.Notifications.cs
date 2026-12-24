using System;
using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// Notifications (docs/decisions/notifications.md): one command entry and the change wait.
internal static partial class NativeMethods
{
    private static OmniNotificationsCommandDelegate? omniNotificationsCommand;
    private static OmniNotificationsWaitChangeDelegate? omniNotificationsWaitChange;
    private static OmniNotificationsWaitChangeDelegate? omniDataWaitChange;
    private static OmniAppBackgroundDelegate? omniAppBackground;

    private static void LoadNotificationExports()
    {
        LoadExport(ref omniNotificationsCommand, nameof(omni_notifications_command));
        LoadExport(ref omniNotificationsWaitChange, nameof(omni_notifications_wait_change));
        LoadExport(ref omniDataWaitChange, nameof(omni_data_wait_change));
        LoadExport(ref omniAppBackground, nameof(omni_app_background));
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

    /// Blocks up to <paramref name="timeoutMs"/> until something the shell shows changed after
    /// <paramref name="since"/>; returns the current revision. Call from its own thread.
    internal static ulong omni_data_wait_change(ulong since, uint timeoutMs)
    {
        EnsureLoaded();
        return omniDataWaitChange!(since, timeoutMs);
    }

    /// The window is out of sight (1) or back (0): the core's workers slow down meanwhile.
    internal static void omni_app_background(int background)
    {
        EnsureLoaded();
        omniAppBackground!(background);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void OmniAppBackgroundDelegate(int background);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniNotificationsCommandDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong OmniNotificationsWaitChangeDelegate(ulong since, uint timeoutMs);
}
