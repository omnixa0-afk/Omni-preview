using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// THE PROOF IS KEPT BETWEEN RUNS, KEYED BY WHAT IT DEPENDS ON (2026-11-29).
///
/// The native probe opens every hardware encoder and decoder and runs frames through them: 1.7–2.4 s
/// of driver activations even run in parallel (`probe_stage_ms`; 5–6 s one after another, and the
/// shell used to run it twice), at every start of the app. Its answer changes only when the
/// hardware, the codecs or this library do, so the last proof is stored with a key made of exactly
/// that — the native fingerprint (adapters with their driver versions, the registered hardware
/// video encoder and all video decoder MFTs, the ABI), the SHA-256 of the library file and the
/// Windows build — and the probe runs again only when the key differs.
///
/// "Proven, not assumed" (docs/decisions/h264-runtime-proof.md) still holds where it matters:
/// - a call whose hardware failed forgets the stored proof and re-proves at once
///   (<see cref="RefreshAfterCallIfHardwareFaulted"/>);
/// - a proof that found no working video codec at all is never stored — a GPU that was busy at
///   that moment must not keep the machine on "no video" until the key changes;
/// - a stored proof older than <see cref="StoredProofMaxAge"/> is taken again, which bounds a
///   partial transient failure (one codec missing because its encoder was busy) the same way.
///
/// The verified encoder MFT of each codec is process state the call depends on (it tries that MFT
/// first); a proof taken from storage hands it back to the native side (AdoptVerifiedEncoders).
/// The file lives in the portable data folder: copied to another machine, the key differs and the
/// probe runs there.
/// </summary>
internal static partial class NativeWebRtcMediaProbe
{
    internal const string StoredProofFileName = "media-probe.json";
    internal static readonly TimeSpan StoredProofMaxAge = TimeSpan.FromDays(3);

    private static string StoredProofPath => Path.Combine(RustBridge.GetDefaultAppDirectory(), StoredProofFileName);

    /// <summary>Drop the stored proof, so that the next probe really runs.</summary>
    internal static void ForgetStoredProof()
    {
        try
        {
            File.Delete(StoredProofPath);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // A proof we cannot delete is overwritten by the probe that follows anyway.
        }
    }

    private static string? TryBuildStoredProofKey(nint libraryHandle, string loadedPath)
    {
        if (!NativeLibrary.TryGetExport(libraryHandle, "omni_webrtc_media_probe_fingerprint_json", out IntPtr export))
        {
            return null;
        }

        try
        {
            string fingerprint = ReadProbeJson(Marshal.GetDelegateForFunctionPointer<ProbeJsonDelegate>(export));
            using FileStream library = File.OpenRead(loadedPath);
            string libraryHash = Convert.ToHexString(SHA256.HashData(library));
            return BuildStoredProofKey(fingerprint, libraryHash, Environment.OSVersion.VersionString);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or InvalidOperationException)
        {
            // No key, no stored proof: the probe simply runs, as it always did.
            return null;
        }
    }

    internal static string BuildStoredProofKey(string fingerprintJson, string libraryHash, string osVersion)
        => $"{fingerprintJson}|dll-sha256={libraryHash}|os={osVersion}";

    private static bool TryLoadStoredProof(string key, out string probeJson, out TimeSpan age)
    {
        probeJson = string.Empty;
        age = TimeSpan.Zero;
        string text;
        try
        {
            if (!File.Exists(StoredProofPath))
            {
                return false;
            }

            text = File.ReadAllText(StoredProofPath);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            return false;
        }

        return TryMatchStoredProof(text, key, DateTimeOffset.UtcNow, out probeJson, out age);
    }

    /// <summary>
    /// The stored proof, when it was taken under the same key and is not too old. Anything else —
    /// another key, an old proof, a damaged file — is "no stored proof", never an error.
    /// </summary>
    internal static bool TryMatchStoredProof(
        string storedText,
        string key,
        DateTimeOffset now,
        out string probeJson,
        out TimeSpan age)
    {
        probeJson = string.Empty;
        age = TimeSpan.Zero;
        try
        {
            using JsonDocument document = JsonDocument.Parse(storedText);
            JsonElement root = document.RootElement;
            if (root.ValueKind != JsonValueKind.Object ||
                !root.TryGetProperty("key", out JsonElement storedKey) ||
                storedKey.ValueKind != JsonValueKind.String ||
                !string.Equals(storedKey.GetString(), key, StringComparison.Ordinal) ||
                !root.TryGetProperty("stored_at_unix_ms", out JsonElement storedAt) ||
                !storedAt.TryGetInt64(out long storedAtMs) ||
                !root.TryGetProperty("probe", out JsonElement probe) ||
                probe.ValueKind != JsonValueKind.String)
            {
                return false;
            }

            age = now - DateTimeOffset.FromUnixTimeMilliseconds(storedAtMs);
            if (age < TimeSpan.Zero || age > StoredProofMaxAge)
            {
                return false;
            }

            probeJson = probe.GetString() ?? string.Empty;
            return probeJson.Length > 0;
        }
        catch (JsonException)
        {
            return false;
        }
    }

    private static void StoreProof(string key, string probeJson)
    {
        if (!IsWorthStoring(probeJson))
        {
            ForgetStoredProof();
            return;
        }

        string path = StoredProofPath;
        string temporary = path + ".tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            File.WriteAllText(temporary, SerializeStoredProof(key, probeJson, DateTimeOffset.UtcNow));
            File.Move(temporary, path, overwrite: true);
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        {
            // Not stored: the next start probes again, nothing worse.
        }
    }

    /// <summary>Only a proof that found at least one working video codec is kept (see the class summary).</summary>
    internal static bool IsWorthStoring(string probeJson)
    {
        try
        {
            using JsonDocument document = JsonDocument.Parse(probeJson);
            return document.RootElement.TryGetProperty("native_session_scaffold", out JsonElement scaffold) &&
                   scaffold.ValueKind == JsonValueKind.True;
        }
        catch (JsonException)
        {
            return false;
        }
    }

    internal static string SerializeStoredProof(string key, string probeJson, DateTimeOffset now)
    {
        using MemoryStream stream = new();
        using (Utf8JsonWriter writer = new(stream))
        {
            writer.WriteStartObject();
            writer.WriteString("key", key);
            writer.WriteNumber("stored_at_unix_ms", now.ToUnixTimeMilliseconds());
            writer.WriteString("probe", probeJson);
            writer.WriteEndObject();
        }

        return Encoding.UTF8.GetString(stream.ToArray());
    }

    /// <summary>
    /// Hand the stored proof's verified encoder MFTs back to this process (the probe that found
    /// them ran in another one). Without it a call takes whichever MFT configures first.
    /// </summary>
    private static void AdoptVerifiedEncoders(nint libraryHandle, string probeJson)
    {
        if (!NativeLibrary.TryGetExport(libraryHandle, "omni_webrtc_media_remember_verified_encoder", out IntPtr export))
        {
            return;
        }

        RememberVerifiedEncoderDelegate remember =
            Marshal.GetDelegateForFunctionPointer<RememberVerifiedEncoderDelegate>(export);
        foreach ((string codec, string encoder) in ReadVerifiedEncoders(probeJson))
        {
            _ = remember(codec, encoder);
        }
    }

    internal static IReadOnlyList<(string Codec, string Encoder)> ReadVerifiedEncoders(string probeJson)
    {
        List<(string, string)> verified = [];
        try
        {
            using JsonDocument document = JsonDocument.Parse(probeJson);
            if (document.RootElement.TryGetProperty("verified_encoders", out JsonElement encoders) &&
                encoders.ValueKind == JsonValueKind.Object)
            {
                foreach (JsonProperty entry in encoders.EnumerateObject())
                {
                    if (entry.Value.ValueKind != JsonValueKind.Array)
                    {
                        continue;
                    }

                    foreach (JsonElement item in entry.Value.EnumerateArray())
                    {
                        string? name = item.ValueKind == JsonValueKind.String ? item.GetString() : null;
                        if (!string.IsNullOrWhiteSpace(name))
                        {
                            verified.Add((entry.Name, name));
                        }
                    }
                }
            }
        }
        catch (JsonException)
        {
            // A damaged stored proof is not used at all (TryMatchStoredProof parsed it already).
        }

        return verified;
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate OmniWebRtcMediaStatus RememberVerifiedEncoderDelegate(
        [MarshalAs(UnmanagedType.LPUTF8Str)] string codec,
        [MarshalAs(UnmanagedType.LPUTF8Str)] string encoderName);
}
