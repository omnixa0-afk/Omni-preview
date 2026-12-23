using System.Runtime.InteropServices;
using Omni.Windows.App.Features.Calls;
using Windows.Graphics.DirectX.Direct3D11;
using WinRT;
using Xunit;

namespace Omni.Windows.App.Tests;

// A screen share makes its own D3D11 device. Live, every remote-control session left one behind on the
// sharing PC: ~27 more NVIDIA driver threads and ~100 MB per session, all native media objects
// accounted for. The immediate context D3D11CreateDevice hands back was never released, and it holds
// the device. Here the device is read through the share's own wrapper and must have no owner left
// once the wrapper is closed.
public sealed class ScreenShareDeviceReleaseTests
{
    private static readonly Guid DxgiInterfaceAccessIid = new("A9B3D012-3DF2-4EE3-B8D1-8695F457D3C1");
    private static readonly Guid D3D11DeviceIid = new("db6f6ddb-ac77-4e88-8253-819df9bbf140");

    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    private delegate int GetInterfaceFn(IntPtr self, ref Guid iid, out IntPtr result);

    [Fact]
    public void Share_device_has_no_owner_left_once_the_share_closes_it()
    {
        IDirect3DDevice device = Direct3D11Interop.CreateDevice();

        IntPtr d3dDevice;
        IntPtr wrapper = ((IWinRTObject)device).NativeObject.ThisPtr;
        Marshal.ThrowExceptionForHR(Marshal.QueryInterface(wrapper, in DxgiInterfaceAccessIid, out IntPtr access));
        try
        {
            // IDirect3DDxgiInterfaceAccess::GetInterface — slot 3, after IUnknown.
            IntPtr slot = Marshal.ReadIntPtr(Marshal.ReadIntPtr(access), 3 * IntPtr.Size);
            var getInterface = Marshal.GetDelegateForFunctionPointer<GetInterfaceFn>(slot);
            Guid iid = D3D11DeviceIid;
            Marshal.ThrowExceptionForHR(getInterface(access, ref iid, out IntPtr found));
            d3dDevice = found;
        }
        finally
        {
            Marshal.Release(access);
        }

        // What ScreenShareCaptureSource.StopLocked does with it.
        (device as IDisposable)?.Dispose();

        // Ours was the last reference: Release answers what is left.
        Assert.Equal(0, Marshal.Release(d3dDevice));
    }
}
