using System.Buffers;
using System.Runtime.InteropServices;
using System.Text;

namespace Omni.Windows.App.Features.Calls;

internal static partial class NativeWebRtcMediaEngine
{
    // The one place in the shell; the probe reads it too (it had its own copy, and the two drifted
    // apart on the ABI 13 bump). A test holds it to the module's header.
    internal const uint ExpectedAbiVersion = 40;

    private const int MaxErrorBytes = 64 * 1024;
    private const int MaxStringBytes = 1_048_576;
    private const string LibraryFileName = "omni_webrtc_media.dll";

    private static readonly Lazy<NativeLibraryLoadResult> Library = new(LoadLibrary);

    /// Opus packets, each with its length ahead, into 48 kHz mono PCM (a voice message).
    internal static bool TryDecodeOpusPackets(byte[] packets, int sampleRateHz, int capacitySamples, out short[] pcm, out int samples)
    {
        pcm = [];
        samples = 0;
        if (Library.Value.Library is not { } library)
        {
            return false;
        }

        pcm = new short[capacitySamples];
        NativeWebRtcStatus status = library.OpusDecodePackets(packets, (nuint)packets.Length, sampleRateHz, pcm, (nuint)pcm.Length, out nuint written);
        samples = (int)written;
        return status == NativeWebRtcStatus.Ok || (status == NativeWebRtcStatus.BufferTooSmall && samples > 0);
    }

    /// 48 kHz mono PCM into Opus packets, each with its length ahead.
    internal static bool TryEncodeOpusPcm(short[] pcm, int bitrateBps, out byte[] packets)
    {
        packets = [];
        if (Library.Value.Library is not { } library)
        {
            return false;
        }

        byte[] buffer = new byte[Math.Max(64 * 1024, pcm.Length)];
        NativeWebRtcStatus status = library.OpusEncodePcm(pcm, (nuint)pcm.Length, bitrateBps, buffer, (nuint)buffer.Length, out nuint written);
        if (status != NativeWebRtcStatus.Ok)
        {
            return false;
        }

        packets = buffer[..(int)written];
        return true;
    }

    /// A microphone capture for a voice message; on failure `diagnostics` says why (usually no
    /// microphone or no permission). A call's microphone belongs to the core.
    internal static bool TryCreateAudioCapture(
        int targetBitrateBps,
        out AudioCaptureSession? session,
        out string diagnostics,
        string? deviceId = null)
    {
        session = null;
        diagnostics = string.Empty;

        NativeLibraryLoadResult loadResult = Library.Value;
        if (loadResult.Library is null)
        {
            diagnostics = loadResult.Diagnostics;
            return false;
        }

        string configJson = $$"""{"target_bitrate_bps":{{targetBitrateBps}}{{DeviceIdJsonField(deviceId)}}}""";
        IntPtr configBuffer = IntPtr.Zero;
        IntPtr errorBuffer = IntPtr.Zero;
        try
        {
            byte[] configBytes = Encoding.UTF8.GetBytes(configJson + "\0");
            configBuffer = Marshal.AllocHGlobal(configBytes.Length);
            Marshal.Copy(configBytes, 0, configBuffer, configBytes.Length);
            errorBuffer = Marshal.AllocHGlobal(MaxErrorBytes);

            NativeWebRtcStatus status = loadResult.Library.AudioCaptureCreate(
                configBuffer, out IntPtr handle, errorBuffer, (UIntPtr)MaxErrorBytes, out UIntPtr requiredErrorLen);
            if (status != NativeWebRtcStatus.Ok)
            {
                diagnostics = ReadUtf8(errorBuffer)
                    ?? $"native audio_capture_create failed: status={status}, required_error_len={requiredErrorLen.ToUInt64()}";
                return false;
            }

            if (handle == IntPtr.Zero)
            {
                diagnostics = "native audio_capture_create returned a null handle";
                return false;
            }

            session = new AudioCaptureSession(loadResult.Library, handle);
            return true;
        }
        finally
        {
            if (configBuffer != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(configBuffer);
            }

            if (errorBuffer != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(errorBuffer);
            }
        }
    }

    /// <summary>
    /// `,"device_id":"…"` for a chosen audio device, empty for the default one. Escaped exactly as
    /// far as the native reader unescapes (a backslash takes the next character literally).
    /// </summary>
    private static string DeviceIdJsonField(string? deviceId)
    {
        if (string.IsNullOrEmpty(deviceId))
        {
            return string.Empty;
        }

        string escaped = deviceId.Replace("\\", "\\\\").Replace("\"", "\\\"");
        return $",\"device_id\":\"{escaped}\"";
    }

    internal sealed record AudioDeviceOption(string Id, string Name, bool IsDefault);

    internal sealed record AudioDeviceList(
        IReadOnlyList<AudioDeviceOption> Microphones,
        IReadOnlyList<AudioDeviceOption> Speakers);

    /// <summary>
    /// Active microphones and speakers for the Settings pickers (ABI 20). Ids are what
    /// TryCreateAudioCapture / TryCreateAudioPlayback take as deviceId. Empty lists when the
    /// native library is missing or Windows cannot enumerate — the default device still works.
    /// </summary>
    internal static AudioDeviceList ListAudioDevices()
    {
        var empty = new AudioDeviceList([], []);
        NativeLibraryLoadResult loadResult = Library.Value;
        if (loadResult.Library is null)
        {
            return empty;
        }

        byte[] buffer = new byte[16 * 1024];
        NativeWebRtcStatus status = loadResult.Library.AudioListDevices(buffer, (nuint)buffer.Length, out nuint written);
        if (status == NativeWebRtcStatus.BufferTooSmall && written > (nuint)buffer.Length)
        {
            buffer = new byte[(int)written];
            status = loadResult.Library.AudioListDevices(buffer, (nuint)buffer.Length, out written);
        }

        if (status != NativeWebRtcStatus.Ok || written == 0)
        {
            return empty;
        }

        using System.Text.Json.JsonDocument document =
            System.Text.Json.JsonDocument.Parse(buffer.AsMemory(0, (int)written - 1));
        return new AudioDeviceList(
            ReadAudioDevices(document.RootElement, "capture"),
            ReadAudioDevices(document.RootElement, "render"));
    }

    private static IReadOnlyList<AudioDeviceOption> ReadAudioDevices(System.Text.Json.JsonElement root, string property)
    {
        if (!root.TryGetProperty(property, out System.Text.Json.JsonElement array) ||
            array.ValueKind != System.Text.Json.JsonValueKind.Array)
        {
            return [];
        }

        var devices = new List<AudioDeviceOption>();
        foreach (System.Text.Json.JsonElement item in array.EnumerateArray())
        {
            string? id = item.TryGetProperty("id", out System.Text.Json.JsonElement idElement) ? idElement.GetString() : null;
            if (string.IsNullOrEmpty(id))
            {
                continue;
            }

            string? name = item.TryGetProperty("name", out System.Text.Json.JsonElement nameElement) ? nameElement.GetString() : null;
            bool isDefault = item.TryGetProperty("default", out System.Text.Json.JsonElement defaultElement) &&
                defaultElement.ValueKind == System.Text.Json.JsonValueKind.True;
            devices.Add(new AudioDeviceOption(id, string.IsNullOrWhiteSpace(name) ? id : name, isDefault));
        }

        return devices;
    }

    private sealed record NativeLibraryLoadResult(
        NativeWebRtcLibrary? Library,
        string Diagnostics);

    internal sealed class NativeWebRtcLibrary
    {
        internal NativeWebRtcLibrary(IntPtr handle)
        {
            Handle = handle;
            AbiVersion = LoadExport<AbiVersionDelegate>("omni_webrtc_media_abi_version");
            ProcessObjectsJson = LoadExport<NativeStringReader>("omni_webrtc_media_process_objects_json");
            ScaleNv12 = LoadExport<ScaleNv12Delegate>("omni_webrtc_media_scale_nv12");
            Nv12ToBgra = LoadExport<Nv12ToBgraDelegate>("omni_webrtc_media_nv12_to_bgra");
            // Audio Phase 2a-step4 (2026-05-23): audio capture+send pipeline.
            AudioCaptureCreate = LoadExport<AudioCaptureCreateDelegate>("omni_webrtc_media_audio_capture_create");
            AudioCaptureDestroy = LoadExport<AudioCaptureDestroyDelegate>("omni_webrtc_media_audio_capture_destroy");
            AudioCaptureSetPacketSink = LoadExport<AudioCaptureSetPacketSinkDelegate>("omni_webrtc_media_audio_capture_set_packet_sink");
            // Audio Phase 3 (2026-05-23): lipsync — push video's playout target into audio.
            // ABI 33: a monitor captured by libwebrtc's desktop capturer (MonitorCaptureSource).
            ScreenCaptureStart = LoadExport<ScreenCaptureStartDelegate>("omni_webrtc_media_screen_capture_start");
            ScreenCaptureStop = LoadExport<ScreenCaptureStopDelegate>("omni_webrtc_media_screen_capture_stop");
            ScreenCaptureStats = LoadExport<ScreenCaptureStatsDelegate>("omni_webrtc_media_screen_capture_stats");
            ScreenCaptureSetCursorSink = LoadExport<ScreenCaptureSetCursorSinkDelegate>("omni_webrtc_media_screen_capture_set_cursor_sink");
            // Group-call speaking indicator (2026-07-11): per-endpoint smoothed RMS for tiles.
            AudioCaptureLevel = LoadExport<AudioCaptureLevelDelegate>("omni_webrtc_media_audio_capture_level");
            AudioCaptureDigitalSilenceMs = LoadExport<AudioCaptureDigitalSilenceMsDelegate>("omni_webrtc_media_audio_capture_digital_silence_ms");
            OpusDecodePackets = LoadExport<OpusDecodePacketsDelegate>("omni_webrtc_media_opus_decode_packets");
            OpusEncodePcm = LoadExport<OpusEncodePcmDelegate>("omni_webrtc_media_opus_encode_pcm");
            // Microphone / speakers choice (ABI 20, 2026-10-12): Settings → «Звонки».
            AudioListDevices = LoadExport<AudioListDevicesDelegate>("omni_webrtc_media_audio_list_devices");
        }

        private IntPtr Handle { get; }

        internal AbiVersionDelegate AbiVersion { get; }

        internal NativeStringReader ProcessObjectsJson { get; }

        internal ScaleNv12Delegate ScaleNv12 { get; }

        internal Nv12ToBgraDelegate Nv12ToBgra { get; }

        internal AudioCaptureCreateDelegate AudioCaptureCreate { get; }

        internal AudioCaptureDestroyDelegate AudioCaptureDestroy { get; }

        internal AudioCaptureSetPacketSinkDelegate AudioCaptureSetPacketSink { get; }

        internal ScreenCaptureStartDelegate ScreenCaptureStart { get; }
        internal ScreenCaptureStopDelegate ScreenCaptureStop { get; }
        internal ScreenCaptureStatsDelegate ScreenCaptureStats { get; }
        internal ScreenCaptureSetCursorSinkDelegate ScreenCaptureSetCursorSink { get; }

        internal AudioCaptureLevelDelegate AudioCaptureLevel { get; }
        internal AudioCaptureDigitalSilenceMsDelegate AudioCaptureDigitalSilenceMs { get; }

        internal OpusDecodePacketsDelegate OpusDecodePackets { get; }

        internal OpusEncodePcmDelegate OpusEncodePcm { get; }

        internal AudioListDevicesDelegate AudioListDevices { get; }

        private TDelegate LoadExport<TDelegate>(string exportName)
            where TDelegate : Delegate
        {
            if (!NativeLibrary.TryGetExport(Handle, exportName, out IntPtr exportAddress))
            {
                throw new EntryPointNotFoundException(exportName);
            }

            return Marshal.GetDelegateForFunctionPointer<TDelegate>(exportAddress);
        }
    }

    private static NativeLibraryLoadResult LoadLibrary()
    {
        List<string> failures = [];

        // Ask the runtime by NAME first, and only then fall back to hand-built paths.
        //
        // Every path candidate below resolves to the directory holding the EXE, which is right for a
        // normal build and wrong for the standalone single-file one: there the native libraries are
        // self-extracted to %TEMP%\.net\<app>\<hash>\ and nothing sits next to the exe. The runtime's
        // own probing knows about that directory — it is how `omni_ffi.dll` has been loading all
        // along — so a by-name load works in both layouts and a path-only load works in one.
        //
        // Found live 2026-08-11 on the first standalone build: calls connected and stayed silent,
        // the camera button never became usable, and both peers emitted zero media datagrams,
        // because the engine never had a library at all.
        if (TryLoadByName(out NativeLibraryLoadResult? byName, out string byNameFailure))
        {
            return byName!;
        }
        failures.Add(byNameFailure);

        foreach (string candidate in EnumerateLibraryCandidates())
        {
            if (!File.Exists(candidate))
            {
                failures.Add($"{candidate}: missing");
                continue;
            }

            IntPtr handle = IntPtr.Zero;
            try
            {
                handle = NativeLibrary.Load(candidate);
                NativeWebRtcLibrary library = new(handle);
                uint abi = library.AbiVersion();
                if (abi != ExpectedAbiVersion)
                {
                    failures.Add($"{candidate}: unsupported ABI version {abi}, expected {ExpectedAbiVersion}");
                    NativeLibrary.Free(handle);
                    handle = IntPtr.Zero;
                    continue;
                }

                Core.AppTrace.Write("media/engine-load", $"ok: {candidate}");
                return new NativeLibraryLoadResult(library, $"loaded={candidate}");
            }
            catch (Exception ex)
            {
                if (handle != IntPtr.Zero)
                {
                    NativeLibrary.Free(handle);
                }

                failures.Add($"{candidate}: {ex.GetType().Name}: {ex.Message}");
            }
        }

        string diagnostics = failures.Count == 0
            ? $"{LibraryFileName}: no candidate paths"
            : string.Join("; ", failures.Take(4));
        Core.AppTrace.Write("media/engine-load", $"FAILED: {diagnostics}");
        return new NativeLibraryLoadResult(null, diagnostics);
    }

    private static bool TryLoadByName(out NativeLibraryLoadResult? result, out string failure)
    {
        result = null;
        if (!string.IsNullOrWhiteSpace(Environment.GetEnvironmentVariable("OMNI_WEBRTC_MEDIA_DLL")))
        {
            failure = $"{LibraryFileName}: skipped by-name load, OMNI_WEBRTC_MEDIA_DLL is set";
            return false;
        }

        IntPtr handle = IntPtr.Zero;
        try
        {
            handle = NativeLibrary.Load(
                LibraryFileName,
                typeof(NativeWebRtcMediaEngine).Assembly,
                searchPath: null);
            NativeWebRtcLibrary library = new(handle);
            uint abi = library.AbiVersion();
            if (abi != ExpectedAbiVersion)
            {
                NativeLibrary.Free(handle);
                failure = $"{LibraryFileName} (by name): unsupported ABI version {abi}, expected {ExpectedAbiVersion}";
                return false;
            }

            result = new NativeLibraryLoadResult(library, $"loaded={LibraryFileName} (runtime probing)");
            Core.AppTrace.Write("media/engine-load", "ok: runtime probing");
            failure = string.Empty;
            return true;
        }
        catch (Exception ex)
        {
            if (handle != IntPtr.Zero)
            {
                NativeLibrary.Free(handle);
            }

            failure = $"{LibraryFileName} (by name): {ex.GetType().Name}: {ex.Message}";
            return false;
        }
    }

    private static IEnumerable<string> EnumerateLibraryCandidates()
    {
        string? explicitPath = Environment.GetEnvironmentVariable("OMNI_WEBRTC_MEDIA_DLL");
        if (!string.IsNullOrWhiteSpace(explicitPath))
        {
            yield return explicitPath;
        }

        yield return Path.Combine(AppContext.BaseDirectory, LibraryFileName);

        string? processDirectory = Path.GetDirectoryName(Environment.ProcessPath);
        if (!string.IsNullOrWhiteSpace(processDirectory))
        {
            yield return Path.Combine(processDirectory, LibraryFileName);
        }

        yield return Path.Combine(Environment.CurrentDirectory, LibraryFileName);
    }

    /// The media module's live objects, for the whole process. A 1:1 call runs in the core, so the
    /// shell may not have bound the module yet: bind it here, or the count reads "null".
    internal static string ReadProcessObjectsJson()
        => LoadedLibrary(out _) is { } library
            ? ReadNativeString(library.ProcessObjectsJson)
            : "null";

    /// <summary>
    /// ЗАМЕР ДЛИНЫ И ЧТЕНИЕ — ДВА РАЗНЫХ ВЫЗОВА, А СИСТЕМА МЕЖДУ НИМИ ЖИВЁТ.
    ///
    /// Диагностика собирается заново на каждом вызове, и счётчики между замером и чтением успевают
    /// подрасти — достаточно одному из них прибавить разряд. Буфер, выделенный ровно по прошлой
    /// длине, тогда оказывается мал, и вызов падает с BufferTooSmall.
    ///
    /// Это не гипотеза: контрактный тест упал ровно так, как только в диагностику добавили
    /// несколько быстро растущих счётчиков (за один прогон стенда playout_wait_polls доходит до
    /// двух с лишним сотен). Дефект был здесь и раньше — просто строка росла медленнее.
    ///
    /// Поэтому читаем с запасом и с повтором: запас — та величина, на которую строка успевает
    /// подрасти за такт, повтор — страховка на случай, если и её не хватило.
    /// </summary>
    private static string ReadNativeString(NativeStringReader reader)
    {
        const int attempts = 4;
        for (int attempt = 0; attempt < attempts; attempt++)
        {
            NativeWebRtcStatus status = reader(IntPtr.Zero, UIntPtr.Zero, out UIntPtr requiredLen);
            if (status != NativeWebRtcStatus.BufferTooSmall && status != NativeWebRtcStatus.Ok)
            {
                ThrowIfFailed(status, "native string sizing");
            }

            ulong required = requiredLen.ToUInt64();
            if (required == 0 || required > MaxStringBytes)
            {
                throw new InvalidOperationException($"native string has invalid size: {required}");
            }

            ulong capacity = Math.Min((ulong)MaxStringBytes, required + (256UL * (ulong)(attempt + 1)));
            IntPtr buffer = Marshal.AllocHGlobal(checked((int)capacity));
            try
            {
                status = reader(buffer, (UIntPtr)capacity, out _);
                if (status == NativeWebRtcStatus.BufferTooSmall && attempt + 1 < attempts)
                {
                    continue;
                }

                ThrowIfFailed(status, "native string read");
                return ReadUtf8(buffer) ?? string.Empty;
            }
            finally
            {
                Marshal.FreeHGlobal(buffer);
            }
        }

        throw new InvalidOperationException(
            "native string kept outgrowing its measured length across four attempts");
    }

    /// The loaded engine, or null with the reason it is not there.
    internal static NativeWebRtcLibrary? LoadedLibrary(out string diagnostics)
    {
        NativeLibraryLoadResult loadResult = Library.Value;
        diagnostics = loadResult.Library is null ? loadResult.Diagnostics : string.Empty;
        return loadResult.Library;
    }

    private static string? ReadUtf8(IntPtr buffer)
        => buffer == IntPtr.Zero ? null : Marshal.PtrToStringUTF8(buffer);

    private static void ThrowIfFailed(NativeWebRtcStatus status, string operation)
    {
        if (status == NativeWebRtcStatus.Ok)
        {
            return;
        }

        throw status switch
        {
            NativeWebRtcStatus.InvalidArgument => new ArgumentException($"native {operation} failed: {status}"),
            NativeWebRtcStatus.NotImplemented => new NotSupportedException($"native {operation} is not implemented"),
            NativeWebRtcStatus.BufferTooSmall => new InvalidOperationException($"native {operation} buffer is too small"),
            _ => new InvalidOperationException($"native {operation} failed: {status}"),
        };
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus NativeStringReader(
        IntPtr buffer,
        UIntPtr bufferLen,
        out UIntPtr requiredLen);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate uint AbiVersionDelegate();

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void ScreenFrameCallback(IntPtr context, IntPtr bgra, int left, int top, int width, int height, int stride, int changed);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void ScreenErrorCallback(IntPtr context, IntPtr message);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus ScreenCaptureStartDelegate(
        int left,
        int top,
        int width,
        int height,
        int fps,
        ScreenFrameCallback onFrame,
        ScreenErrorCallback onError,
        IntPtr context,
        out IntPtr capture,
        IntPtr errorBuffer,
        UIntPtr errorBufferLen,
        out UIntPtr requiredErrorLen);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void ScreenCaptureStopDelegate(IntPtr capture);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void ScreenCursorShapeCallback(IntPtr context, IntPtr bgra, int width, int height, int stride, int hotspotX, int hotspotY);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void ScreenCursorPositionCallback(IntPtr context, int x, int y, int inside);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus ScreenCaptureSetCursorSinkDelegate(
        IntPtr capture,
        ScreenCursorShapeCallback? onShape,
        ScreenCursorPositionCallback? onPosition,
        IntPtr context);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus ScreenCaptureStatsDelegate(
        IntPtr capture,
        IntPtr jsonBuffer,
        UIntPtr jsonBufferLen,
        out UIntPtr requiredLen);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus ScaleNv12Delegate(
        IntPtr srcY,
        int srcYStride,
        IntPtr srcUv,
        int srcUvStride,
        int srcWidth,
        int srcHeight,
        IntPtr dstY,
        int dstYStride,
        IntPtr dstUv,
        int dstUvStride,
        int dstWidth,
        int dstHeight);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus Nv12ToBgraDelegate(
        IntPtr srcY,
        int srcYStride,
        IntPtr srcUv,
        int srcUvStride,
        IntPtr dstBgra,
        int dstStride,
        int width,
        int height);

    // Audio Phase 2a-step4 (2026-05-23): audio capture+send pipeline.
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus AudioCaptureCreateDelegate(
        IntPtr configJson,
        out IntPtr handle,
        IntPtr errorBuffer,
        UIntPtr errorBufferLen,
        out UIntPtr requiredErrorLen);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate void AudioCaptureDestroyDelegate(IntPtr handle);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus AudioCaptureSetPacketSinkDelegate(
        IntPtr handle,
        IntPtr sink,
        IntPtr context);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus OpusDecodePacketsDelegate(
        [In] byte[] packets,
        nuint packetsLength,
        int sampleRateHz,
        [Out] short[] pcm,
        nuint pcmCapacity,
        out nuint samples);

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus OpusEncodePcmDelegate(
        [In] short[] pcm,
        nuint sampleCount,
        int bitrateBps,
        [Out] byte[] packets,
        nuint packetsCapacity,
        out nuint packetsLength);

    // How long the mic's raw input has been pure digital zero (ABI 21): the call screen's "the
    // microphone hears nothing".
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus AudioCaptureDigitalSilenceMsDelegate(
        IntPtr handle,
        out long silenceMs);

    // Group-call speaking indicator (2026-07-11): smoothed RMS (0..1) of a capture (self) or
    // playback (per-sender) endpoint. Polled by the group-call tile UI.
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus AudioCaptureLevelDelegate(
        IntPtr handle,
        out float outLevel);

    // Active microphones and speakers as JSON (`{"capture":[…],"render":[…]}`).
    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    internal delegate NativeWebRtcStatus AudioListDevicesDelegate(
        byte[] buffer,
        nuint bufferLen,
        out nuint written);

    /// <summary>
    /// Wave 3 entry point: NV12 bilinear scale via libyuv::NV12Scale.
    /// </summary>
    internal static unsafe void ScaleNv12(
        ReadOnlySpan<byte> srcNv12,
        int srcWidth,
        int srcHeight,
        Span<byte> dstNv12,
        int dstWidth,
        int dstHeight)
    {
        if ((dstWidth & 1) != 0 || (dstHeight & 1) != 0)
        {
            throw new ArgumentException("NV12 target size must be even.");
        }

        NativeWebRtcLibrary library = RequireLibrary();
        int srcYStride = srcWidth;
        int srcUvStride = srcWidth + (srcWidth & 1);
        int dstYStride = dstWidth;
        int dstUvStride = dstWidth;
        int srcYPlaneSize = checked(srcYStride * srcHeight);
        int srcUvPlaneSize = checked(srcUvStride * (srcHeight / 2));
        int dstYPlaneSize = checked(dstYStride * dstHeight);
        int dstUvPlaneSize = checked(dstUvStride * (dstHeight / 2));
        if (srcNv12.Length < checked(srcYPlaneSize + srcUvPlaneSize) ||
            dstNv12.Length < checked(dstYPlaneSize + dstUvPlaneSize))
        {
            throw new ArgumentException("NV12 buffer is shorter than width×height×3/2.");
        }

        fixed (byte* srcPtr = srcNv12)
        fixed (byte* dstPtr = dstNv12)
        {
            NativeWebRtcStatus status = library.ScaleNv12(
                (IntPtr)srcPtr, srcYStride,
                (IntPtr)(srcPtr + srcYPlaneSize), srcUvStride,
                srcWidth, srcHeight,
                (IntPtr)dstPtr, dstYStride,
                (IntPtr)(dstPtr + dstYPlaneSize), dstUvStride,
                dstWidth, dstHeight);
            if (status != NativeWebRtcStatus.Ok)
            {
                throw new InvalidOperationException(
                    $"omni_webrtc_media_scale_nv12 failed: status={status}");
            }
        }
    }

    /// <summary>
    /// Wave 3 entry point: NV12 → BGRA color convert via libyuv::NV12ToARGB
    /// (libyuv "ARGB" on little-endian == byte order B,G,R,A == our BGRA).
    /// </summary>
    internal static unsafe void Nv12ToBgra(
        ReadOnlySpan<byte> srcNv12,
        int width,
        int height,
        Span<byte> dstBgra)
    {
        NativeWebRtcLibrary library = RequireLibrary();
        int yStride = width;
        int uvStride = width + (width & 1);
        int yPlaneSize = checked(yStride * height);
        int uvPlaneSize = checked(uvStride * (height / 2));
        int dstStride = checked(width * 4);
        if (srcNv12.Length < checked(yPlaneSize + uvPlaneSize) ||
            dstBgra.Length < checked(dstStride * height))
        {
            throw new ArgumentException("Buffer is shorter than the declared frame size.");
        }

        fixed (byte* srcPtr = srcNv12)
        fixed (byte* dstPtr = dstBgra)
        {
            NativeWebRtcStatus status = library.Nv12ToBgra(
                (IntPtr)srcPtr, yStride,
                (IntPtr)(srcPtr + yPlaneSize), uvStride,
                (IntPtr)dstPtr, dstStride,
                width, height);
            if (status != NativeWebRtcStatus.Ok)
            {
                throw new InvalidOperationException(
                    $"omni_webrtc_media_nv12_to_bgra failed: status={status}");
            }
        }
    }

    private static NativeWebRtcLibrary RequireLibrary()
    {
        NativeLibraryLoadResult loadResult = Library.Value;
        if (loadResult.Library is null)
        {
            throw new InvalidOperationException(
                $"VIDEO_TRANSPORT_V2_REQUIRED: native realtime media library is unavailable: {loadResult.Diagnostics}");
        }

        return loadResult.Library;
    }

    internal enum NativeWebRtcStatus
    {
        Ok = 0,
        InvalidArgument = 1,
        BufferTooSmall = 2,
        NotImplemented = 3,
        InternalError = 4,
        // render_attached_video only (ABI 28): the video moved to a new D3D11 device after the old
        // one was lost; attach again to get a swapchain on it.
        SwapChainLost = 5,
    }
}
