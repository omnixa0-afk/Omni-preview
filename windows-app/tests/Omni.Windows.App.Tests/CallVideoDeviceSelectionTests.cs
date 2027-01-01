using System.Collections.Generic;
using System.Linq;
using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

public sealed class CallVideoDeviceSelectionTests
{
    // The real 2-GPU laptop matrix the native probe reports: the discrete NVIDIA can
    // both encode and decode; the integrated Intel can only decode (QSV encode fails).
    private static readonly NativeVideoDevice Nvidia = new(
        "NVIDIA GeForce RTX 4060 Laptop GPU", 0x10DE, Integrated: false, CanEncodeH264: true, CanDecodeH264: true);

    private static readonly NativeVideoDevice IntelIgpu = new(
        "Intel(R) Iris(R) Xe Graphics", 0x8086, Integrated: true, CanEncodeH264: false, CanDecodeH264: true);

    private static IReadOnlyList<NativeVideoDevice> TwoGpu => [Nvidia, IntelIgpu];

    // A laptop whose integrated Intel does encode H.264.
    private static readonly NativeVideoDevice IntelEncoding = IntelIgpu with { CanEncodeH264 = true };

    [Fact]
    public void BuildOptions_Encode_OmitsNonEncodingGpu_AndHasNoSoftware()
    {
        IReadOnlyList<CallVideoDeviceOption> options = CallVideoDeviceSelection.BuildOptions(
            CallVideoMediaDirection.Encode, TwoGpu);

        Assert.Equal(CallVideoDeviceSelection.AutoKey, options[0].Key);
        Assert.DoesNotContain(options, option => option.Key == CallVideoDeviceSelection.SoftwareKey);
        Assert.Contains(options, option => option.Key == Nvidia.Description);
        Assert.DoesNotContain(options, option => option.Key == IntelIgpu.Description);
    }

    [Fact]
    public void BuildOptions_Decode_HasSoftwareAndBothCapableGpus()
    {
        IReadOnlyList<CallVideoDeviceOption> options = CallVideoDeviceSelection.BuildOptions(
            CallVideoMediaDirection.Decode, TwoGpu);

        Assert.Equal(CallVideoDeviceSelection.AutoKey, options[0].Key);
        Assert.Equal(CallVideoDeviceSelection.SoftwareKey, options[1].Key);
        Assert.Contains(options, option => option.Key == Nvidia.Description);
        Assert.Contains(options, option => option.Key == IntelIgpu.Description);
    }

    [Fact]
    public void BuildOptions_Encode_NoDevices_IsAutoOnly()
    {
        IReadOnlyList<CallVideoDeviceOption> options = CallVideoDeviceSelection.BuildOptions(
            CallVideoMediaDirection.Encode, []);

        Assert.Single(options);
        Assert.Equal(CallVideoDeviceSelection.AutoKey, options[0].Key);
    }

    // Both cards encode H.264 and HEVC; AV1 was proven on the NVIDIA only.
    private static readonly NativeVideoDevice IntelUhd = new(
        "Intel(R) UHD Graphics", 0x8086, Integrated: true, CanEncodeH264: true, CanDecodeH264: true);

    private static readonly Dictionary<string, IReadOnlyList<uint>> Verified = new()
    {
        ["h264"] = [0x10DE, 0x8086],
        ["h265"] = [0x10DE, 0x8086],
        ["av1"] = [0x10DE],
    };

    [Fact]
    public void BuildOptions_Encode_NamesTheCodecsEachCardEncodes()
    {
        IReadOnlyList<CallVideoDeviceOption> options = CallVideoDeviceSelection.BuildOptions(
            CallVideoMediaDirection.Encode, [Nvidia, IntelUhd], Verified);

        Assert.Equal(
            "NVIDIA GeForce RTX 4060 Laptop GPU · дискретная · H.264, HEVC, AV1",
            options.Single(option => option.Key == Nvidia.Description).DisplayName);
        Assert.Equal(
            "Intel(R) UHD Graphics · встроенная · H.264, HEVC",
            options.Single(option => option.Key == IntelUhd.Description).DisplayName);
    }

    [Fact]
    public void BuildOptions_Decode_NoDevices_IsAutoAndSoftwareOnly()
    {
        IReadOnlyList<CallVideoDeviceOption> options = CallVideoDeviceSelection.BuildOptions(
            CallVideoMediaDirection.Decode, []);

        Assert.Equal(2, options.Count);
        Assert.Equal(CallVideoDeviceSelection.AutoKey, options[0].Key);
        Assert.Equal(CallVideoDeviceSelection.SoftwareKey, options[1].Key);
    }
}
