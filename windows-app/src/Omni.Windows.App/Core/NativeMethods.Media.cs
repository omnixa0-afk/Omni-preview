using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

internal static partial class NativeMethods
{
    private static OmniMediaReadFileDelegate? omniMediaReadFile;
    private static OmniMediaOpenCopyDelegate? omniMediaOpenCopy;

    private static void LoadMediaFileExports()
    {
        LoadExport(ref omniMediaReadFile, nameof(omni_media_read_file));
        LoadExport(ref omniMediaOpenCopy, nameof(omni_media_open_copy));
        LoadExport(ref omniVoiceStage, nameof(omni_voice_stage));
        LoadExport(ref omniVoiceRead, nameof(omni_voice_read));
        LoadExport(ref omniVideoNoteStage, nameof(omni_video_note_stage));
        LoadExport(ref omniMediaStreamOpen, nameof(omni_media_stream_open));
        LoadExport(ref omniMediaStreamRead, nameof(omni_media_stream_read));
        LoadExport(ref omniMediaStreamClose, nameof(omni_media_stream_close));
    }

    /// The bytes asked for are not here yet: ask again.
    internal const long MediaStreamNotYet = -2;

    private static OmniMediaReadFileDelegate? omniMediaStreamOpen;
    private static OmniMediaStreamReadDelegate? omniMediaStreamRead;
    private static OmniMediaStreamCloseDelegate? omniMediaStreamClose;

    internal static IntPtr omni_media_stream_open(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniMediaStreamOpen!(handle, requestJson);
    }

    /// Bytes read into `buffer`, 0 at the file's end, `MediaStreamNotYet`, or -1 when they will not come.
    internal static unsafe long omni_media_stream_read(ulong stream, ulong offset, Span<byte> buffer)
    {
        EnsureLoaded();
        fixed (byte* bytes = buffer)
        {
            return omniMediaStreamRead!(stream, offset, (IntPtr)bytes, (nuint)buffer.Length);
        }
    }

    internal static void omni_media_stream_close(ulong stream)
    {
        EnsureLoaded();
        omniMediaStreamClose!(stream);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate long OmniMediaStreamReadDelegate(ulong stream, ulong offset, IntPtr buffer, nuint len);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void OmniMediaStreamCloseDelegate(ulong stream);

    private static OmniMediaReadFileDelegate? omniVideoNoteStage;

    internal static IntPtr omni_video_note_stage(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniVideoNoteStage!(handle, requestJson);
    }

    private static OmniMediaReadFileDelegate? omniVoiceStage;
    private static OmniMediaReadFileDelegate? omniVoiceRead;

    internal static IntPtr omni_voice_stage(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniVoiceStage!(handle, requestJson);
    }

    internal static IntPtr omni_voice_read(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniVoiceRead!(handle, requestJson);
    }

    internal static IntPtr omni_media_read_file(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniMediaReadFile!(handle, requestJson);
    }

    internal static IntPtr omni_media_open_copy(IntPtr handle, string requestJson)
    {
        EnsureLoaded();
        return omniMediaOpenCopy!(handle, requestJson);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniMediaReadFileDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr OmniMediaOpenCopyDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string requestJson);
}
