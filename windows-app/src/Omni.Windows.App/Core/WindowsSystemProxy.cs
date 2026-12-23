using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.Win32;

namespace Omni.Windows.App.Core;

/// The Windows Internet Settings source the system proxy is read from and written to, and the call
/// that makes WinINet notice the change. Behind an interface so tests never touch the real registry
/// or WinINet.
internal interface ISystemProxyRegistry
{
    string? GetValue(string name);
    void SetValue(string name, string value);
    void DeleteValue(string name);
    /// `Connections\DefaultConnectionSettings` (a REG_BINARY) for the WPAD auto-detect flag.
    byte[]? GetConnectionSettings();
    void Refresh();
}

/// The real registry: `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`, and
/// `InternetSetOption` for `SETTINGS_CHANGED` (39) and `REFRESH` (37).
internal sealed class WinInetSystemProxyRegistry : ISystemProxyRegistry
{
    private const string KeyPath = @"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    public string? GetValue(string name)
    {
        using RegistryKey? key = Registry.CurrentUser.OpenSubKey(KeyPath, writable: false);
        object? value = key?.GetValue(name);
        return value switch
        {
            null => null,
            int dword => dword.ToString(CultureInfo.InvariantCulture),
            _ => value.ToString(),
        };
    }

    public void SetValue(string name, string value)
    {
        // ProxyEnable is a REG_DWORD; the others are strings. Keeping the kind is what makes Windows
        // read the value back the same way it wrote it.
        using RegistryKey key = Registry.CurrentUser.CreateSubKey(KeyPath, writable: true)
            ?? throw new InvalidOperationException("the Internet Settings key could not be opened");
        if (name == "ProxyEnable")
        {
            key.SetValue(name, int.TryParse(value, out int dword) ? dword : 1, RegistryValueKind.DWord);
        }
        else
        {
            key.SetValue(name, value, RegistryValueKind.String);
        }
    }

    public void DeleteValue(string name)
    {
        using RegistryKey? key = Registry.CurrentUser.OpenSubKey(KeyPath, writable: true);
        key?.DeleteValue(name, throwOnMissingValue: false);
    }

    public byte[]? GetConnectionSettings()
    {
        using RegistryKey? key = Registry.CurrentUser.OpenSubKey(KeyPath + @"\Connections", writable: false);
        return key?.GetValue("DefaultConnectionSettings") as byte[];
    }

    public void Refresh()
    {
        InternetSetOption(IntPtr.Zero, 39 /* INTERNET_OPTION_SETTINGS_CHANGED */, IntPtr.Zero, 0);
        InternetSetOption(IntPtr.Zero, 37 /* INTERNET_OPTION_REFRESH */, IntPtr.Zero, 0);
    }

    [DllImport("wininet.dll", SetLastError = true)]
    private static extern bool InternetSetOption(IntPtr hInternet, int dwOption, IntPtr lpBuffer, int dwBufferLength);
}

/// What <see cref="WindowsSystemProxy.Apply"/> did.
internal enum SystemProxyOutcome
{
    Applied,
    /// Another running Omni (another data directory) owns the system proxy: nothing was touched.
    OwnedByAnotherInstance,
    /// The marker file exists but cannot be read: kept for inspection, nothing was touched.
    MarkerUnreadable,
}

/// The result of an Apply, as data for the shell. `OverriddenByAutoConfig`: a PAC script or WPAD
/// auto-detect is set, so the written `ProxyServer` has no effect.
internal readonly record struct SystemProxyStatus(SystemProxyOutcome Outcome, bool OverriddenByAutoConfig);

/// The Windows system proxy, carried through Omni's local proxy while connected. `Apply` remembers
/// what was there before it (a small JSON marker under the user's local app data, naming the data
/// directory and the process that own it) and `RestoreIfOurs` puts it back, value by value: a value
/// still holding what Omni wrote gets its original back, a value the user changed is left alone. A PAC
/// script (`AutoConfigURL`) or WPAD auto-detect wins over `ProxyServer`; that is reported in the status
/// and never changed.
internal sealed class WindowsSystemProxy : ISystemProxyTarget
{
    private const string MarkerFileName = "system-proxy.json";
    private const string ProxyEnable = "ProxyEnable";
    private const string ProxyServer = "ProxyServer";
    private const string ProxyOverride = "ProxyOverride";
    private const string AutoConfigUrl = "AutoConfigURL";
    private const string DataDirectory = "dataDirectory";
    private const string OwnerPid = "ownerPid";
    private const string OwnerStart = "ownerStart";
    private const string Original = "original";
    private const string Applied = "applied";

    /// The user's own entries are kept first; these ranges are then added when they are not there.
    private static readonly string[] StandardBypass =
    [
        "<local>", "localhost", "127.*", "[::1]",
        "10.*",
        "172.16.*", "172.17.*", "172.18.*", "172.19.*", "172.20.*", "172.21.*", "172.22.*",
        "172.23.*", "172.24.*", "172.25.*", "172.26.*", "172.27.*", "172.28.*", "172.29.*",
        "172.30.*", "172.31.*",
        "192.168.*", "169.254.*",
    ];

    private enum MarkerState
    {
        Absent,
        Valid,
        /// The file exists but cannot be read or understood: never treated as "no marker".
        Unreadable,
    }

    private readonly string dataDirectory;
    private readonly string markerPath;
    private readonly ISystemProxyRegistry registry;
    private readonly int ownPid;
    private readonly long ownStart;
    /// Whether the process `(pid, start ticks)` is still running.
    private readonly Func<int, long, bool> processAlive;
    /// What this process most recently wrote, so a marker that becomes unreadable can still be
    /// recognised in the registry (a fresh process has none and leaves the file alone).
    private Dictionary<string, string?>? appliedValues;

    internal WindowsSystemProxy(
        string appDataDirectory,
        ISystemProxyRegistry? registry = null,
        string? markerDirectory = null,
        (int Pid, long Start)? ownProcess = null,
        Func<int, long, bool>? processAlive = null)
    {
        (ownPid, ownStart) = ownProcess ?? CurrentProcess();
        this.processAlive = processAlive ?? ProcessAlive;
        dataDirectory = Path.GetFullPath(appDataDirectory);
        markerPath = Path.Combine(
            markerDirectory ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Omni"),
            MarkerFileName);
        this.registry = registry ?? new WinInetSystemProxyRegistry();
    }

    /// Apply `host:port` as the system proxy. The previous values are captured once, on the first
    /// Apply; a second Apply (a reconnect on another port) only changes our server. A marker left by a
    /// process that is gone (a crash) is adopted with its originals, never captured over. The marker
    /// is written before the registry, so a registry write that fails midway still leaves a record of
    /// what to restore.
    public SystemProxyStatus Apply(string host, int port)
    {
        bool overridden = DetectAutoConfiguration();
        string server = $"{host}:{port}";

        MarkerState state = ReadMarker(out JsonObject? marker);
        if (state == MarkerState.Unreadable)
        {
            // Keep it and do not capture over it: its originals may still be the only copy.
            return new SystemProxyStatus(SystemProxyOutcome.MarkerUnreadable, overridden);
        }

        if (state == MarkerState.Valid && UserTookOver(marker!))
        {
            // Since the marker was written the user (or a VPN client) set the proxy: its originals are
            // stale. Drop it and capture what is there now.
            DeleteMarker();
            state = MarkerState.Absent;
            marker = null;
        }

        JsonObject original;
        if (state == MarkerState.Valid)
        {
            if (!OwnedByThisInstance(marker!))
            {
                if (OwnerRunning(marker!))
                {
                    // Another running Omni owns it: neither capture nor touch anything.
                    return new SystemProxyStatus(SystemProxyOutcome.OwnedByAnotherInstance, overridden);
                }
                // Its owner is gone: adopt it, keeping its originals.
            }
            original = marker![Original] as JsonObject ?? new JsonObject();
            marker[DataDirectory] = dataDirectory;
        }
        else
        {
            original = CaptureOriginals();
            marker = new JsonObject
            {
                [DataDirectory] = dataDirectory,
                [Original] = original,
            };
        }
        marker[OwnerPid] = ownPid;
        marker[OwnerStart] = ownStart;

        JsonObject applied = new()
        {
            [ProxyEnable] = "1",
            [ProxyServer] = server,
            [ProxyOverride] = MergeBypassList(ValueOf(original, ProxyOverride)),
        };
        marker![Applied] = applied;

        // Marker first, atomically: it carries both what to restore and what is being written.
        WriteMarkerAtomic(marker);
        appliedValues = AppliedValues(applied);

        registry.SetValue(ProxyEnable, "1");
        registry.SetValue(ProxyServer, server);
        registry.SetValue(ProxyOverride, ValueOf(applied, ProxyOverride)!);
        registry.Refresh();
        return new SystemProxyStatus(SystemProxyOutcome.Applied, overridden);
    }

    /// Restore the values saved by <see cref="Apply"/>: every value that still holds what Omni wrote
    /// gets its original back, so an Apply that stopped midway (`ProxyEnable` written, `ProxyServer`
    /// not) is undone too. If any value is neither Omni's nor the original, the user took over and
    /// nothing is touched.
    /// A marker whose owner is gone (a crash) is restored by whoever finds it; one owned by another
    /// running Omni is left to it.
    public void RestoreIfOurs()
    {
        MarkerState state = ReadMarker(out JsonObject? marker);
        if (state == MarkerState.Absent)
        {
            appliedValues = null;
            return;
        }

        if (state == MarkerState.Unreadable)
        {
            // Keep the file for inspection. If this process wrote the values and they are still
            // exactly ours, do not leave Windows pointing at a port that is going away.
            if (appliedValues is not null && RegistryEquals(appliedValues))
            {
                registry.SetValue(ProxyEnable, "0");
                registry.Refresh();
            }
            return;
        }

        if (!OwnedByThisInstance(marker!) && OwnerRunning(marker!))
        {
            appliedValues = null;
            return;
        }

        JsonObject original = marker![Original] as JsonObject ?? new JsonObject();
        Dictionary<string, string?> applied = AppliedValues((JsonObject)marker![Applied]!);
        // Touch nothing if the user took over — not even the values still equal to ours (putting back
        // ProxyEnable=0 under their new ProxyServer would switch their proxy off).
        if (!UserTookOver(marker!))
        {
            bool changed = false;
            foreach (string name in ValueNames)
            {
                if (registry.GetValue(name) == applied[name] && applied[name] != ValueOf(original, name))
                {
                    RestoreValue(original, name);
                    changed = true;
                }
            }
            if (changed)
            {
                registry.Refresh();
            }
        }
        DeleteMarker();
        appliedValues = null;
    }

    /// The user's existing entries first (if any), then the standard bypass ranges, no duplicates.
    internal static string MergeBypassList(string? existing)
    {
        List<string> merged = new();
        HashSet<string> seen = new(StringComparer.OrdinalIgnoreCase);
        if (!string.IsNullOrWhiteSpace(existing))
        {
            foreach (string entry in existing.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
            {
                if (seen.Add(entry))
                {
                    merged.Add(entry);
                }
            }
        }
        foreach (string entry in StandardBypass)
        {
            if (seen.Add(entry))
            {
                merged.Add(entry);
            }
        }
        return string.Join(';', merged);
    }

    private bool DetectAutoConfiguration()
    {
        if (!string.IsNullOrWhiteSpace(registry.GetValue(AutoConfigUrl)))
        {
            return true;
        }
        // DefaultConnectionSettings, byte 8: the INTERNET_PER_CONN_FLAGS bitmask; 0x08 is WPAD
        // auto-detect (PROXY_TYPE_AUTO_DETECT).
        byte[]? settings = registry.GetConnectionSettings();
        return settings is { Length: > 8 } && (settings[8] & 0x08) != 0;
    }

    private JsonObject CaptureOriginals()
    {
        JsonObject original = new();
        foreach (string name in new[] { ProxyEnable, ProxyServer, ProxyOverride })
        {
            if (registry.GetValue(name) is string value)
            {
                original[name] = value;
            }
        }
        return original;
    }

    private void RestoreValue(JsonObject original, string name)
    {
        if (ValueOf(original, name) is string saved)
        {
            registry.SetValue(name, saved);
        }
        else
        {
            // It was absent before Omni wrote it, so it is absent again.
            registry.DeleteValue(name);
        }
    }

    private bool OwnedByThisInstance(JsonObject marker)
    {
        string? owner = ValueOf(marker, DataDirectory);
        return owner is not null
            && string.Equals(Path.GetFullPath(owner), dataDirectory, StringComparison.OrdinalIgnoreCase);
    }

    private static readonly string[] ValueNames = [ProxyEnable, ProxyServer, ProxyOverride];

    /// A registry value that is neither what the marker says Omni wrote nor the original: the user
    /// (or another program) set the proxy since the marker was written.
    private bool UserTookOver(JsonObject marker)
    {
        JsonObject original = marker[Original] as JsonObject ?? new JsonObject();
        Dictionary<string, string?> applied = AppliedValues((JsonObject)marker[Applied]!);
        return ValueNames.Any(name =>
        {
            string? current = registry.GetValue(name);
            return current != applied[name] && current != ValueOf(original, name);
        });
    }

    /// The marker names another process: is it still running (same pid AND same start time, so a
    /// reused pid is not mistaken for the owner)? A marker without an owner process is treated as gone.
    private bool OwnerRunning(JsonObject marker)
    {
        if (marker[OwnerPid] is not JsonValue pidValue || !pidValue.TryGetValue(out int pid)
            || marker[OwnerStart] is not JsonValue startValue || !startValue.TryGetValue(out long start))
        {
            return false;
        }
        return (pid != ownPid || start != ownStart) && processAlive(pid, start);
    }

    private static (int Pid, long Start) CurrentProcess()
    {
        using System.Diagnostics.Process process = System.Diagnostics.Process.GetCurrentProcess();
        return (process.Id, process.StartTime.ToUniversalTime().Ticks);
    }

    private static bool ProcessAlive(int pid, long start)
    {
        try
        {
            using System.Diagnostics.Process process = System.Diagnostics.Process.GetProcessById(pid);
            return !process.HasExited && process.StartTime.ToUniversalTime().Ticks == start;
        }
        catch (ArgumentException)
        {
            return false; // no such process
        }
        catch (InvalidOperationException)
        {
            return false; // exited meanwhile
        }
        catch (System.ComponentModel.Win32Exception)
        {
            // Running, but its start time cannot be read (another user's process with the same pid):
            // not ours to judge, so treat it as alive and leave its marker alone.
            return true;
        }
    }

    private bool RegistryEquals(IReadOnlyDictionary<string, string?> applied)
    {
        foreach (string name in new[] { ProxyEnable, ProxyServer, ProxyOverride })
        {
            if (!applied.TryGetValue(name, out string? wanted) || registry.GetValue(name) != wanted)
            {
                return false;
            }
        }
        return true;
    }

    private static Dictionary<string, string?> AppliedValues(JsonObject applied) => new(StringComparer.Ordinal)
    {
        [ProxyEnable] = ValueOf(applied, ProxyEnable),
        [ProxyServer] = ValueOf(applied, ProxyServer),
        [ProxyOverride] = ValueOf(applied, ProxyOverride),
    };

    private static string? ValueOf(JsonObject node, string name)
        => node[name] is JsonValue value && value.TryGetValue(out string? text) ? text : null;

    private MarkerState ReadMarker(out JsonObject? marker)
    {
        marker = null;
        if (!File.Exists(markerPath))
        {
            return MarkerState.Absent;
        }
        try
        {
            if (JsonNode.Parse(File.ReadAllText(markerPath)) is JsonObject document
                && ValueOf(document, DataDirectory) is not null
                && document[Original] is JsonObject
                && document[Applied] is JsonObject applied
                && ValueOf(applied, ProxyEnable) is not null
                && ValueOf(applied, ProxyServer) is not null
                && ValueOf(applied, ProxyOverride) is not null)
            {
                marker = document;
                return MarkerState.Valid;
            }
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
        catch (JsonException)
        {
        }
        return MarkerState.Unreadable;
    }

    private void WriteMarkerAtomic(JsonObject marker)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(markerPath)!);
        string temporary = markerPath + ".tmp";
        File.WriteAllText(temporary, marker.ToJsonString());
        File.Move(temporary, markerPath, overwrite: true);
    }

    private void DeleteMarker()
    {
        try
        {
            File.Delete(markerPath);
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }
    }
}
