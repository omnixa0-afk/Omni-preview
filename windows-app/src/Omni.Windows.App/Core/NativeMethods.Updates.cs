using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// New releases (docs/decisions/updates-from-github.md). Check and fetch wait for the network: from a
// background thread only.
internal static partial class NativeMethods
{
    private static OmniUpdateRequestDelegate? omniUpdateCheck;
    private static OmniUpdateRequestDelegate? omniUpdateFetch;
    private static OmniUpdateProgressDelegate? omniUpdateProgress;
    private static OmniUpdateStopDelegate? omniUpdateStop;

    private static void LoadUpdateExports()
    {
        LoadExport(ref omniUpdateCheck, nameof(omni_update_check));
        LoadExport(ref omniUpdateFetch, nameof(omni_update_fetch));
        LoadExport(ref omniUpdateProgress, nameof(omni_update_progress));
        LoadExport(ref omniUpdateStop, nameof(omni_update_stop));
    }

    internal static IntPtr omni_update_check(string requestJson)
    {
        EnsureLoaded();
        return omniUpdateCheck!(requestJson);
    }

    internal static IntPtr omni_update_fetch(string requestJson)
    {
        EnsureLoaded();
        return omniUpdateFetch!(requestJson);
    }

    internal static ulong omni_update_progress()
    {
        EnsureLoaded();
        return omniUpdateProgress!();
    }

    internal static void omni_update_stop()
    {
        EnsureLoaded();
        omniUpdateStop!();
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniUpdateRequestDelegate([MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong OmniUpdateProgressDelegate();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void OmniUpdateStopDelegate();
}
