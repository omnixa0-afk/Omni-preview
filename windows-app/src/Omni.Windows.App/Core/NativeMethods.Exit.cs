using System;
using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md): one snapshot, one
// command entry, and the questions alone for the poll outside the section.
internal static partial class NativeMethods
{
    private static OmniExitHandleOnlyDelegate? omniExitGetSnapshot;
    private static OmniExitHandleOnlyDelegate? omniExitGetAsks;
    private static OmniExitCommandDelegate? omniExitCommand;

    private static void LoadExitExports()
    {
        LoadExport(ref omniExitGetSnapshot, nameof(omni_exit_get_snapshot));
        LoadExport(ref omniExitGetAsks, nameof(omni_exit_get_asks));
        LoadExport(ref omniExitCommand, nameof(omni_exit_command));
    }

    internal static IntPtr omni_exit_get_snapshot(IntPtr handle)
    {
        EnsureLoaded();
        return omniExitGetSnapshot!(handle);
    }

    internal static IntPtr omni_exit_get_asks(IntPtr handle)
    {
        EnsureLoaded();
        return omniExitGetAsks!(handle);
    }

    internal static IntPtr omni_exit_command(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniExitCommand!(handle, requestJson);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniExitHandleOnlyDelegate(IntPtr handle);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniExitCommandDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);
}
