using System;
using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// Remote screen control (docs/decisions/remote-screen-control.md): grants, the viewer's input out,
// the sharer's verified input in through an injector callback.
internal static partial class NativeMethods
{
    private static OmniScreenControlSetSinkDelegate? omniScreenControlSetSink;
    private static OmniScreenControlJsonDelegate? omniScreenControlSend;
    private static OmniScreenControlJsonDelegate? omniCallsSetScreenControl;
    private static OmniScreenControlHandleOnlyDelegate? omniCallsGetScreenControlState;
    private static OmniScreenControlJsonDelegate? omniGroupsSetCallScreenControl;
    private static OmniScreenControlJsonDelegate? omniCallsSendClipboard;
    private static OmniScreenControlHandleOnlyDelegate? omniCallsTakeClipboard;
    private static OmniScreenControlJsonDelegate? omniCallsConfirmClipboard;
    private static OmniScreenControlHandleOnlyDelegate? omniCallsGetClipboardState;
    private static OmniCallsSendClipboardPngDelegate? omniCallsSendClipboardPng;
    private static OmniScreenControlJsonDelegate? omniCallsClipboardListing;
    private static OmniScreenControlJsonDelegate? omniCallsClipboardOpen;
    private static OmniCallsClipboardReadDelegate? omniCallsClipboardRead;
    private static OmniCallsClipboardCloseDelegate? omniCallsClipboardClose;
    private static OmniScreenControlJsonDelegate? omniCallsClipboardReceiveFiles;
    private static OmniScreenControlSetSinkDelegate? omniScreenControlSetCursorSink;
    private static OmniScreenControlCursorShapeDelegate? omniScreenControlCursorShape;
    private static OmniScreenControlCursorPositionDelegate? omniScreenControlCursorPosition;

    private static void LoadScreenControlExports()
    {
        LoadExport(ref omniScreenControlSetSink, nameof(omni_screen_control_set_sink));
        LoadExport(ref omniScreenControlSend, nameof(omni_screen_control_send));
        LoadExport(ref omniCallsSetScreenControl, nameof(omni_calls_set_screen_control));
        LoadExport(ref omniCallsGetScreenControlState, nameof(omni_calls_get_screen_control_state));
        LoadExport(ref omniGroupsSetCallScreenControl, nameof(omni_groups_set_call_screen_control));
        LoadExport(ref omniCallsSendClipboard, nameof(omni_calls_send_clipboard));
        LoadExport(ref omniCallsTakeClipboard, nameof(omni_calls_take_clipboard));
        LoadExport(ref omniCallsConfirmClipboard, nameof(omni_calls_confirm_clipboard));
        LoadExport(ref omniCallsGetClipboardState, nameof(omni_calls_get_clipboard_state));
        LoadExport(ref omniCallsSendClipboardPng, nameof(omni_calls_send_clipboard_png));
        LoadExport(ref omniCallsClipboardListing, nameof(omni_calls_clipboard_listing));
        LoadExport(ref omniCallsClipboardOpen, nameof(omni_calls_clipboard_open));
        LoadExport(ref omniCallsClipboardRead, nameof(omni_calls_clipboard_read));
        LoadExport(ref omniCallsClipboardClose, nameof(omni_calls_clipboard_close));
        LoadExport(ref omniCallsClipboardReceiveFiles, nameof(omni_calls_clipboard_receive_files));
        LoadExport(ref omniScreenControlSetCursorSink, nameof(omni_screen_control_set_cursor_sink));
        LoadExport(ref omniScreenControlCursorShape, nameof(omni_screen_control_cursor_shape));
        LoadExport(ref omniScreenControlCursorPosition, nameof(omni_screen_control_cursor_position));
    }

    // The cursor apart from the picture while the peer controls our screen (docs/decisions/remote-cursor.md).

    /// Controller: `sink(context, json, len)` gets the sharer's cursor (position, and its shape when it
    /// changes); zero removes it. Returns zero or an error envelope.
    internal static IntPtr omni_screen_control_set_cursor_sink(IntPtr handle, IntPtr sink, IntPtr context)
    {
        EnsureLoaded();
        return omniScreenControlSetCursorSink!(handle, sink, context);
    }

    /// Sharer: the cursor's shape changed (BGRA with alpha, packed rows). Returns zero or an error envelope.
    internal static unsafe IntPtr omni_screen_control_cursor_shape(
        IntPtr handle, ReadOnlySpan<byte> bgra, int width, int height, int hotspotX, int hotspotY)
    {
        EnsureLoaded();
        fixed (byte* bytes = bgra)
        {
            return omniScreenControlCursorShape!(handle, (IntPtr)bytes, (nuint)bgra.Length, width, height, hotspotX, hotspotY);
        }
    }

    /// Sharer: where the cursor is, 0..65535 across the shared monitor. Never fails loudly: a position
    /// that cannot go is simply not sent (the next comes within 500 ms).
    internal static void omni_screen_control_cursor_position(IntPtr handle, ushort x, ushort y, bool inside)
    {
        EnsureLoaded();
        omniScreenControlCursorPosition!(handle, x, y, inside ? (byte)1 : (byte)0);
    }

    /// `sink(context, json, len)` gets every input batch the core verified; zero removes it.
    /// Returns zero or an error envelope.
    internal static IntPtr omni_screen_control_set_sink(IntPtr handle, IntPtr sink, IntPtr context)
    {
        EnsureLoaded();
        return omniScreenControlSetSink!(handle, sink, context);
    }

    internal static IntPtr omni_screen_control_send(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniScreenControlSend!(handle, requestJson);
    }

    internal static IntPtr omni_calls_set_screen_control(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsSetScreenControl!(handle, requestJson);
    }

    internal static IntPtr omni_calls_get_screen_control_state(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallsGetScreenControlState!(handle);
    }

    internal static IntPtr omni_groups_set_call_screen_control(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniGroupsSetCallScreenControl!(handle, requestJson);
    }

    // The shared clipboard of a session with screen control (docs/decisions/remote-control-v2.md §3).
    internal static IntPtr omni_calls_send_clipboard(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsSendClipboard!(handle, requestJson);
    }

    internal static IntPtr omni_calls_take_clipboard(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallsTakeClipboard!(handle);
    }

    internal static IntPtr omni_calls_confirm_clipboard(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsConfirmClipboard!(handle, requestJson);
    }

    internal static IntPtr omni_calls_get_clipboard_state(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallsGetClipboardState!(handle);
    }

    internal static unsafe IntPtr omni_calls_send_clipboard_png(IntPtr handle, ReadOnlySpan<byte> png)
    {
        EnsureLoaded();
        fixed (byte* bytes = png)
        {
            return omniCallsSendClipboardPng!(handle, (IntPtr)bytes, (nuint)png.Length);
        }
    }

    // The peer's offers, read over the session-file stream (docs/decisions/session-files.md).
    internal static IntPtr omni_calls_clipboard_listing(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsClipboardListing!(handle, requestJson);
    }

    internal static IntPtr omni_calls_clipboard_open(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsClipboardOpen!(handle, requestJson);
    }

    /// Bytes read into `buffer`, 0 at the end, -1 when the stream broke or the session ended.
    internal static unsafe long omni_calls_clipboard_read(IntPtr handle, ulong reader, Span<byte> buffer)
    {
        EnsureLoaded();
        fixed (byte* bytes = buffer)
        {
            return omniCallsClipboardRead!(handle, reader, (IntPtr)bytes, (nuint)buffer.Length);
        }
    }

    internal static void omni_calls_clipboard_close(IntPtr handle, ulong reader)
    {
        EnsureLoaded();
        omniCallsClipboardClose!(handle, reader);
    }

    internal static IntPtr omni_calls_clipboard_receive_files(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniCallsClipboardReceiveFiles!(handle, requestJson);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniCallsSendClipboardPngDelegate(IntPtr handle, IntPtr png, nuint len);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate long OmniCallsClipboardReadDelegate(IntPtr handle, ulong reader, IntPtr buffer, nuint len);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void OmniCallsClipboardCloseDelegate(IntPtr handle, ulong reader);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniScreenControlSetSinkDelegate(IntPtr handle, IntPtr sink, IntPtr context);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniScreenControlCursorShapeDelegate(
        IntPtr handle, IntPtr bgra, nuint len, int width, int height, int hotspotX, int hotspotY);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void OmniScreenControlCursorPositionDelegate(IntPtr handle, ushort x, ushort y, byte inside);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniScreenControlJsonDelegate(
        IntPtr handle,
        [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniScreenControlHandleOnlyDelegate(IntPtr handle);
}
