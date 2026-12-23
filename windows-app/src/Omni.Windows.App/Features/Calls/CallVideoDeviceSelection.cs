namespace Omni.Windows.App.Features.Calls;

/// <summary>Which half of the H.264 pipeline a device choice applies to.</summary>
internal enum CallVideoMediaDirection
{
    Encode,
    Decode,
}

/// <summary>
/// One selectable entry in a Settings encode/decode device dropdown: a stable
/// <see cref="Key"/> (persisted) plus a human <see cref="DisplayName"/>.
/// </summary>
internal sealed record CallVideoDeviceOption(string Key, string DisplayName);

/// <summary>
/// What Settings → «Звонки» offers for the encode and decode device: only hardware that really works
/// in that direction (decode — the D3D11 profile check, encode — the probe's test encode). Which card a
/// call takes, for a pick or for Auto, the core decides (omni-call-media, device_selection.rs).
/// </summary>
internal static class CallVideoDeviceSelection
{
    internal const string AutoKey = "auto";
    internal const string SoftwareKey = "software";

    internal static bool IsCapable(NativeVideoDevice device, CallVideoMediaDirection direction)
        => direction == CallVideoMediaDirection.Encode ? device.CanEncodeH264 : device.CanDecodeH264;

    // Whether a "Software" choice is offered for a direction. Decode has a real software path
    // (libwebrtc OpenH264 — already the HW-decode fallback), so it offers Software. For ENCODE we
    // DELIBERATELY do not offer Software (decision 2026-06-07): HW H.264 encode is effectively
    // ubiquitous on target devices, and a CPU encoder is a battery/quality regression we don't
    // want as a user-pickable option. The session stays HW-encode-only by design — this is a
    // conscious choice, not a TODO. (If a HW-encoder-less device ever matters, revisit here.)
    internal static bool SoftwareSelectable(CallVideoMediaDirection direction)
        => direction == CallVideoMediaDirection.Decode;

    /// <summary>
    /// The codecs this card encodes in hardware, best compression last. H.264 comes from the card's
    /// own test-encode; HEVC and AV1 are tested once per machine, on whichever encoder sets up
    /// first, so a card is credited with them only when that verified encoder is its vendor's.
    ///
    /// Why it matters (live 2026-10-30): Intel UHD chosen explicitly, the passport still offered AV1
    /// (proven on the RTX), the peer picked AV1 and the RTX encoded it — the choice was ignored
    /// without a word. An explicit choice narrows the passport to this list instead.
    /// </summary>
    internal static IReadOnlyList<CallVideoCodecKind> HardwareEncodeCodecs(
        uint vendorId,
        bool canEncodeH264,
        IReadOnlyDictionary<string, uint>? verifiedEncoderVendors)
    {
        List<CallVideoCodecKind> codecs = [];
        if (canEncodeH264)
        {
            codecs.Add(CallVideoCodecKind.H264);
        }

        foreach (CallVideoCodecKind codec in new[] { CallVideoCodecKind.H265, CallVideoCodecKind.Av1 })
        {
            if (vendorId != 0 &&
                verifiedEncoderVendors is not null &&
                verifiedEncoderVendors.TryGetValue(CallVideoCodecNames.FormatCodec(codec), out uint vendor) &&
                vendor == vendorId)
            {
                codecs.Add(codec);
            }
        }

        return codecs;
    }

    private static string CodecName(CallVideoCodecKind codec)
        => codec switch
        {
            CallVideoCodecKind.H265 => "HEVC",
            CallVideoCodecKind.Av1 => "AV1",
            _ => "H.264",
        };

    /// <summary>
    /// Build the dropdown options for one direction: Auto, Software, then every GPU
    /// that can actually do that direction. No capable hardware -> just Auto + Software.
    /// An encode entry names the codecs that card will encode when picked, because picking it
    /// limits the call to them.
    /// </summary>
    internal static IReadOnlyList<CallVideoDeviceOption> BuildOptions(
        CallVideoMediaDirection direction,
        IReadOnlyList<NativeVideoDevice> devices,
        IReadOnlyDictionary<string, uint>? verifiedEncoderVendors = null)
    {
        List<CallVideoDeviceOption> options = [new(AutoKey, Loc.T("Авто"))];
        if (SoftwareSelectable(direction))
        {
            options.Add(new CallVideoDeviceOption(SoftwareKey, Loc.T("Программно (CPU)")));
        }

        foreach (NativeVideoDevice device in devices)
        {
            if (!IsCapable(device, direction))
            {
                continue;
            }

            string suffix = device.Integrated ? Loc.T(" · встроенная") : Loc.T(" · дискретная");
            if (direction == CallVideoMediaDirection.Encode)
            {
                suffix += " · " + string.Join(", ", HardwareEncodeCodecs(
                    device.VendorId, device.CanEncodeH264, verifiedEncoderVendors).Select(CodecName));
            }

            options.Add(new CallVideoDeviceOption(device.Description, device.Description + suffix));
        }

        return options;
    }
}
