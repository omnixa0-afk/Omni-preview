namespace Omni.Windows.App.Features.Calls;

internal enum CallVideoCodecKind
{
    H264,
    H265,
    Av1,
}

internal enum CallVideoPixelFormat
{
    Bgra,
    NV12,
}

/// The codecs' names on the wire.
internal static class CallVideoCodecNames
{
    internal static string FormatCodec(CallVideoCodecKind codecKind)
        => codecKind switch
        {
            CallVideoCodecKind.H265 => "h265",
            CallVideoCodecKind.Av1 => "av1",
            _ => "h264",
        };

    internal static CallVideoCodecKind? ParseCodec(string? codec)
        => (codec ?? string.Empty).Trim().ToLowerInvariant() switch
        {
            "h264" => CallVideoCodecKind.H264,
            "h265" => CallVideoCodecKind.H265,
            "av1" => CallVideoCodecKind.Av1,
            _ => null,
        };
}
