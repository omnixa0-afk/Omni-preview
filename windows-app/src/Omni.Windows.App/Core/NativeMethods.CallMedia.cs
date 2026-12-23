using System;
using System.Runtime.InteropServices;

namespace Omni.Windows.App.Core;

// A call's media, 1:1 or group, led by the core (docs/decisions/call-media-in-core.md, «Экспорты ведущего»).
// Calls that take the core's handle go through RustBridge.CallMedia.cs; lease calls take only a lease
// id and go through CallMediaLease, from the shell's capture and render threads.
internal static partial class NativeMethods
{
    private static CallMediaJsonDelegate? omniCallMediaStart;
    private static CallMediaHandleDelegate? omniCallMediaStop;
    private static CallMediaHandleDelegate? omniCallMediaSnapshot;
    private static CallMediaWaitChangeDelegate? omniCallMediaWaitChange;
    private static CallMediaJsonDelegate? omniCallMediaCommand;
    private static CallMediaLeaseAcquireDelegate? omniCallMediaSenderLeaseAcquire;
    private static CallMediaLeaseAcquireDelegate? omniCallMediaReceiverLeaseAcquire;
    private static CallMediaGroupLeaseAcquireDelegate? omniCallMediaGroupReceiverLeaseAcquire;
    private static CallMediaHandleDelegate? omniCallMediaGroupLevels;
    private static CallMediaLeaseReleaseDelegate? omniCallMediaLeaseRelease;
    private static CallMediaLeaseCodeDelegate? omniCallMediaLeaseIsCurrent;
    private static CallMediaPushNv12Delegate? omniCallMediaSenderPushNv12;
    private static CallMediaPushBgraDelegate? omniCallMediaSenderPushBgra;
    private static CallMediaDrainBgraDelegate? omniCallMediaReceiverDrainBgra;
    private static CallMediaPresentedSizeDelegate? omniCallMediaReceiverPresentedSize;
    private static CallMediaAttachRendererDelegate? omniCallMediaReceiverAttachVideoRenderer;
    private static CallMediaRenderAttachedDelegate? omniCallMediaReceiverRenderAttachedVideo;
    private static CallMediaResizeDelegate? omniCallMediaReceiverResizeAttachedVideo;
    private static CallMediaMatrixDelegate? omniCallMediaReceiverSetVideoMatrix;
    private static CallMediaLeaseCodeDelegate? omniCallMediaReceiverDetachVideoRenderer;

    private static void LoadCallMediaExports()
    {
        LoadExport(ref omniCallMediaStart, nameof(omni_call_media_start));
        LoadExport(ref omniCallMediaStop, nameof(omni_call_media_stop));
        LoadExport(ref omniCallMediaSnapshot, nameof(omni_call_media_snapshot));
        LoadExport(ref omniCallMediaWaitChange, nameof(omni_call_media_wait_change));
        LoadExport(ref omniCallMediaCommand, nameof(omni_call_media_command));
        LoadExport(ref omniCallMediaSenderLeaseAcquire, nameof(omni_call_media_sender_lease_acquire));
        LoadExport(ref omniCallMediaReceiverLeaseAcquire, nameof(omni_call_media_receiver_lease_acquire));
        LoadExport(ref omniCallMediaGroupReceiverLeaseAcquire, nameof(omni_call_media_group_receiver_lease_acquire));
        LoadExport(ref omniCallMediaGroupLevels, nameof(omni_call_media_group_levels));
        LoadExport(ref omniCallMediaLeaseRelease, nameof(omni_call_media_lease_release));
        LoadExport(ref omniCallMediaLeaseIsCurrent, nameof(omni_call_media_lease_is_current));
        LoadExport(ref omniCallMediaSenderPushNv12, nameof(omni_call_media_sender_push_nv12));
        LoadExport(ref omniCallMediaSenderPushBgra, nameof(omni_call_media_sender_push_bgra));
        LoadExport(ref omniCallMediaReceiverDrainBgra, nameof(omni_call_media_receiver_drain_bgra));
        LoadExport(ref omniCallMediaReceiverPresentedSize, nameof(omni_call_media_receiver_presented_size));
        LoadExport(ref omniCallMediaReceiverAttachVideoRenderer, nameof(omni_call_media_receiver_attach_video_renderer));
        LoadExport(ref omniCallMediaReceiverRenderAttachedVideo, nameof(omni_call_media_receiver_render_attached_video));
        LoadExport(ref omniCallMediaReceiverResizeAttachedVideo, nameof(omni_call_media_receiver_resize_attached_video));
        LoadExport(ref omniCallMediaReceiverSetVideoMatrix, nameof(omni_call_media_receiver_set_video_matrix));
        LoadExport(ref omniCallMediaReceiverDetachVideoRenderer, nameof(omni_call_media_receiver_detach_video_renderer));
    }

    internal static IntPtr omni_call_media_start(IntPtr handle, string setupJson)
    {
        EnsureLoaded();
        return omniCallMediaStart!(handle, setupJson);
    }

    /// Stops on the calling thread, up to ~3 s: never on the UI thread.
    internal static IntPtr omni_call_media_stop(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallMediaStop!(handle);
    }

    internal static ulong omni_call_media_group_receiver_lease_acquire(IntPtr handle, string senderTag)
    {
        EnsureLoaded();
        return omniCallMediaGroupReceiverLeaseAcquire!(handle, senderTag);
    }

    internal static IntPtr omni_call_media_group_levels(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallMediaGroupLevels!(handle);
    }

    internal static IntPtr omni_call_media_snapshot(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallMediaSnapshot!(handle);
    }

    internal static ulong omni_call_media_wait_change(IntPtr handle, ulong seen, ulong timeoutMs)
    {
        EnsureLoaded();
        return omniCallMediaWaitChange!(handle, seen, timeoutMs);
    }

    internal static IntPtr omni_call_media_command(IntPtr handle, string commandJson)
    {
        EnsureLoaded();
        return omniCallMediaCommand!(handle, commandJson);
    }

    internal static ulong omni_call_media_sender_lease_acquire(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallMediaSenderLeaseAcquire!(handle);
    }

    internal static ulong omni_call_media_receiver_lease_acquire(IntPtr handle)
    {
        EnsureLoaded();
        return omniCallMediaReceiverLeaseAcquire!(handle);
    }

    internal static void omni_call_media_lease_release(ulong leaseId)
    {
        EnsureLoaded();
        omniCallMediaLeaseRelease!(leaseId);
    }

    internal static int omni_call_media_lease_is_current(ulong leaseId)
    {
        EnsureLoaded();
        return omniCallMediaLeaseIsCurrent!(leaseId);
    }

    internal static int omni_call_media_sender_push_nv12(
        ulong leaseId, IntPtr y, int yStride, IntPtr uv, int uvStride, int width, int height,
        out int outWidth, out int outHeight)
    {
        EnsureLoaded();
        return omniCallMediaSenderPushNv12!(leaseId, y, yStride, uv, uvStride, width, height, out outWidth, out outHeight);
    }

    internal static int omni_call_media_sender_push_bgra(
        ulong leaseId, IntPtr data, int stride, int width, int height, out int outWidth, out int outHeight)
    {
        EnsureLoaded();
        return omniCallMediaSenderPushBgra!(leaseId, data, stride, width, height, out outWidth, out outHeight);
    }

    internal static int omni_call_media_receiver_drain_bgra(
        ulong leaseId, IntPtr buffer, nuint bufferLength, out nuint outLength, out int outWidth, out int outHeight,
        out uint outRtpTimestamp, out long outTimestampUs)
    {
        EnsureLoaded();
        return omniCallMediaReceiverDrainBgra!(
            leaseId, buffer, bufferLength, out outLength, out outWidth, out outHeight, out outRtpTimestamp, out outTimestampUs);
    }

    internal static int omni_call_media_receiver_presented_size(ulong leaseId, out int width, out int height)
    {
        EnsureLoaded();
        return omniCallMediaReceiverPresentedSize!(leaseId, out width, out height);
    }

    /// <paramref name="swapChain"/> gets an AddRef'd <c>IDXGISwapChain1*</c>: the caller binds and releases it.
    internal static int omni_call_media_receiver_attach_video_renderer(ulong leaseId, int width, int height, out IntPtr swapChain)
    {
        EnsureLoaded();
        return omniCallMediaReceiverAttachVideoRenderer!(leaseId, width, height, out swapChain);
    }

    internal static int omni_call_media_receiver_render_attached_video(ulong leaseId, out byte presented)
    {
        EnsureLoaded();
        return omniCallMediaReceiverRenderAttachedVideo!(leaseId, out presented);
    }

    internal static int omni_call_media_receiver_resize_attached_video(ulong leaseId, int width, int height)
    {
        EnsureLoaded();
        return omniCallMediaReceiverResizeAttachedVideo!(leaseId, width, height);
    }

    internal static int omni_call_media_receiver_set_video_matrix(ulong leaseId, float scaleX, float scaleY)
    {
        EnsureLoaded();
        return omniCallMediaReceiverSetVideoMatrix!(leaseId, scaleX, scaleY);
    }

    internal static int omni_call_media_receiver_detach_video_renderer(ulong leaseId)
    {
        EnsureLoaded();
        return omniCallMediaReceiverDetachVideoRenderer!(leaseId);
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr CallMediaJsonDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string json);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate IntPtr CallMediaHandleDelegate(IntPtr handle);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong CallMediaWaitChangeDelegate(IntPtr handle, ulong seen, ulong timeoutMs);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong CallMediaLeaseAcquireDelegate(IntPtr handle);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate ulong CallMediaGroupLeaseAcquireDelegate(IntPtr handle, [MarshalAs(UnmanagedType.LPUTF8Str)] string senderTag);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void CallMediaLeaseReleaseDelegate(ulong leaseId);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaLeaseCodeDelegate(ulong leaseId);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaPushNv12Delegate(
        ulong leaseId, IntPtr y, int yStride, IntPtr uv, int uvStride, int width, int height,
        out int outWidth, out int outHeight);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaPushBgraDelegate(
        ulong leaseId, IntPtr data, int stride, int width, int height, out int outWidth, out int outHeight);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaDrainBgraDelegate(
        ulong leaseId, IntPtr buffer, nuint bufferLength, out nuint outLength, out int outWidth, out int outHeight,
        out uint outRtpTimestamp, out long outTimestampUs);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaPresentedSizeDelegate(ulong leaseId, out int width, out int height);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaAttachRendererDelegate(ulong leaseId, int width, int height, out IntPtr swapChain);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaRenderAttachedDelegate(ulong leaseId, out byte presented);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaResizeDelegate(ulong leaseId, int width, int height);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate int CallMediaMatrixDelegate(ulong leaseId, float scaleX, float scaleY);
}
