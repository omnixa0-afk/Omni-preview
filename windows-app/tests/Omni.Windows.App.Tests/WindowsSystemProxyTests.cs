using System.Collections.Generic;
using System.IO;
using Omni.Windows.App.Core;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The Windows system proxy toggle: remember what was there, write ours, and restore it on the way
/// out. A fake registry stands in for HKCU, so these never touch the real one. The marker lives in the
/// temp directory, since the real one is per Windows user.
public sealed class WindowsSystemProxyTests
{
    private sealed class FakeRegistry : ISystemProxyRegistry
    {
        internal Dictionary<string, string> Values { get; } = new(StringComparer.Ordinal);

        internal byte[]? ConnectionSettings { get; set; }

        /// Throw once, on this value's write, to model a registry that fails midway.
        internal string? ThrowOnSetValueOnce { get; set; }

        public int RefreshCount { get; private set; }

        public string? GetValue(string name) => Values.TryGetValue(name, out string? value) ? value : null;

        public void SetValue(string name, string value)
        {
            if (name == ThrowOnSetValueOnce)
            {
                ThrowOnSetValueOnce = null;
                throw new IOException("registry write failed midway");
            }
            Values[name] = value;
        }

        public void DeleteValue(string name) => Values.Remove(name);

        public byte[]? GetConnectionSettings() => ConnectionSettings;

        public void Refresh() => RefreshCount++;
    }

    [Fact]
    public void apply_saves_the_previous_values_and_writes_the_local_proxy()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.Values["ProxyOverride"] = "<local>;*.corp.example";
            WindowsSystemProxy proxy = new(directory, registry, directory);

            proxy.Apply("127.0.0.1", 2080);

            Assert.Equal("1", registry.GetValue("ProxyEnable"));
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer"));
            Assert.Equal(WindowsSystemProxy.MergeBypassList("<local>;*.corp.example"), registry.GetValue("ProxyOverride"));
            Assert.True(File.Exists(Path.Combine(directory, "system-proxy.json")), "the previous values are kept in the marker");
            Assert.True(registry.RefreshCount >= 1, "WinINet is told to refresh");
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public void restore_puts_the_saved_values_back_and_drops_the_marker()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.Values["ProxyOverride"] = "<local>;*.corp.example";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);

            proxy.RestoreIfOurs();

            Assert.Equal("0", registry.GetValue("ProxyEnable"));
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
            Assert.Equal("<local>;*.corp.example", registry.GetValue("ProxyOverride"));
            Assert.False(File.Exists(Path.Combine(directory, "system-proxy.json")), "the marker is gone once restored");
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A second Apply (a reconnect on another port) keeps the originals the first one captured, not
    /// whatever the registry holds now — our own values must never become the thing we restore to.
    [Fact]
    public void a_second_apply_with_a_new_port_keeps_the_originals()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.Values["ProxyOverride"] = "corp.example";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);
            proxy.Apply("127.0.0.1", 2081);

            Assert.Equal("127.0.0.1:2081", registry.GetValue("ProxyServer"));
            proxy.RestoreIfOurs();

            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer")); // the original server, not the first applied one
            Assert.Equal("0", registry.GetValue("ProxyEnable"));
            Assert.Equal("corp.example", registry.GetValue("ProxyOverride"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public void restore_leaves_values_someone_else_changed_alone()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);
            registry.Values["ProxyServer"] = "someone-else:9999";

            proxy.RestoreIfOurs();

            Assert.Equal("1", registry.GetValue("ProxyEnable"));
            Assert.Equal("someone-else:9999", registry.GetValue("ProxyServer"));
            Assert.False(File.Exists(Path.Combine(directory, "system-proxy.json")), "the marker is dropped, the value is not inverted");
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// Any one of the three values changed by someone else means they took over: restore touches
    /// nothing at all (not even the other two).
    [Fact]
    public void a_user_change_to_the_bypass_list_alone_stops_the_restore()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);
            registry.Values["ProxyOverride"] = "user.changed.example";

            proxy.RestoreIfOurs();

            Assert.Equal("1", registry.GetValue("ProxyEnable"));
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer"));
            Assert.Equal("user.changed.example", registry.GetValue("ProxyOverride"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public void a_value_that_was_absent_before_is_deleted_on_restore()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyServer"] = "old.example:3128";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);

            proxy.RestoreIfOurs();

            Assert.Null(registry.GetValue("ProxyEnable"));
            Assert.Null(registry.GetValue("ProxyOverride"));
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A missing marker means nothing was captured: Apply captures this time; Restore does nothing.
    [Fact]
    public void a_missing_marker_is_absent_not_corrupt()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyServer"] = "old.example:3128";
            WindowsSystemProxy proxy = new(directory, registry, directory);

            proxy.RestoreIfOurs();
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
            Assert.Equal(0, registry.RefreshCount);

            proxy.Apply("127.0.0.1", 2080);
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer"));
            Assert.True(File.Exists(Path.Combine(directory, "system-proxy.json")));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A corrupt marker is kept and is never mistaken for "absent": Apply must not capture over it,
    /// and Restore must not touch the registry.
    [Fact]
    public void a_corrupt_marker_is_kept_and_nothing_is_captured_over_it()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            string markerPath = Path.Combine(directory, "system-proxy.json");
            File.WriteAllText(markerPath, "{ this is not json");
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            WindowsSystemProxy proxy = new(directory, registry, directory);

            proxy.Apply("127.0.0.1", 2080);

            Assert.Equal("0", registry.GetValue("ProxyEnable")); // no capture over a marker we cannot read
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
            Assert.Equal("{ this is not json", File.ReadAllText(markerPath)); // the file is kept for inspection

            proxy.RestoreIfOurs();
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
            Assert.True(File.Exists(markerPath));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// If the marker becomes unreadable while this process knows what it wrote, and the registry still
    /// holds exactly those values, the proxy is switched off rather than left pointing at a dead port.
    [Fact]
    public void a_corrupt_marker_switches_the_proxy_off_when_the_registry_still_holds_our_values()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            string markerPath = Path.Combine(directory, "system-proxy.json");
            FakeRegistry registry = new();
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);
            File.WriteAllText(markerPath, "garbage");

            proxy.RestoreIfOurs();

            Assert.Equal("0", registry.GetValue("ProxyEnable")); // the dead port is switched off
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer"));
            Assert.True(File.Exists(markerPath), "the unreadable file is kept");
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A registry write that fails midway leaves the marker (with the originals and what we meant to
    /// write), so a retry can finish cleanly and restore still knows the originals.
    [Fact]
    public void a_registry_write_that_throws_midway_leaves_a_recoverable_state()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.ThrowOnSetValueOnce = "ProxyServer";
            WindowsSystemProxy proxy = new(directory, registry, directory);

            Assert.Throws<IOException>(() => proxy.Apply("127.0.0.1", 2080));
            Assert.True(File.Exists(Path.Combine(directory, "system-proxy.json")), "the marker was written before the registry");
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer")); // the failing write did not land

            proxy.Apply("127.0.0.1", 2080);
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer"));

            proxy.RestoreIfOurs();
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer")); // the original survives the failed attempt
            Assert.Equal("0", registry.GetValue("ProxyEnable"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A marker owned by another data directory whose process is still running belongs to that Omni:
    /// neither Apply nor Restore touches the registry or the file, and Apply says so.
    [Fact]
    public void a_marker_owned_by_another_running_instance_is_left_alone()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            string markerPath = Path.Combine(directory, "system-proxy.json");
            File.WriteAllText(markerPath, """
                {"dataDirectory":"C:\\Other\\OmniData","ownerPid":4242,"ownerStart":99,"original":{"ProxyServer":"old.example:3128"},"applied":{"ProxyEnable":"1","ProxyServer":"127.0.0.1:2080","ProxyOverride":"<local>"}}
                """);
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "1";
            registry.Values["ProxyServer"] = "127.0.0.1:2080";
            WindowsSystemProxy proxy = new(directory, registry, directory, (1, 1), (pid, start) => pid == 4242 && start == 99);

            Assert.Equal(SystemProxyOutcome.OwnedByAnotherInstance, proxy.Apply("127.0.0.1", 2081).Outcome);
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer")); // another instance's marker is not overwritten

            proxy.RestoreIfOurs();
            Assert.Equal("127.0.0.1:2080", registry.GetValue("ProxyServer")); // and not restored by us either
            Assert.True(File.Exists(markerPath));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A marker left by an Omni that is gone (a crash; another data directory, or a test instance) is
    /// adopted: its originals are kept, not captured over, and a later restore puts them back.
    [Fact]
    public void a_marker_whose_owner_is_gone_is_adopted_with_its_originals()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            File.WriteAllText(Path.Combine(directory, "system-proxy.json"), """
                {"dataDirectory":"C:\\Other\\OmniData","ownerPid":4242,"ownerStart":99,"original":{"ProxyEnable":"0","ProxyServer":"old.example:3128"},"applied":{"ProxyEnable":"1","ProxyServer":"127.0.0.1:2080","ProxyOverride":"<local>"}}
                """);
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "1";
            registry.Values["ProxyServer"] = "127.0.0.1:2080";
            registry.Values["ProxyOverride"] = "<local>";
            WindowsSystemProxy proxy = new(directory, registry, directory, (1, 1), (_, _) => false);

            Assert.Equal(SystemProxyOutcome.Applied, proxy.Apply("127.0.0.1", 2081).Outcome);
            Assert.Equal("127.0.0.1:2081", registry.GetValue("ProxyServer"));

            proxy.RestoreIfOurs();
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer")); // the dead owner's originals, not our 2080
            Assert.Equal("0", registry.GetValue("ProxyEnable"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A dead owner's marker whose values the user has since replaced (a VPN client set its own proxy)
    /// is stale: Apply drops it and captures what is there now, so a later restore brings back the
    /// user's proxy, not the one from before the crash.
    [Fact]
    public void apply_drops_a_stale_marker_when_the_user_set_the_proxy_since()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            File.WriteAllText(Path.Combine(directory, "system-proxy.json"), """
                {"dataDirectory":"C:\\Other\\OmniData","ownerPid":4242,"ownerStart":99,"original":{"ProxyEnable":"0","ProxyServer":"old.example:3128"},"applied":{"ProxyEnable":"1","ProxyServer":"127.0.0.1:2080","ProxyOverride":"<local>"}}
                """);
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "1";
            registry.Values["ProxyServer"] = "vpn.example:8080";
            WindowsSystemProxy proxy = new(directory, registry, directory, (1, 1), (_, _) => false);

            Assert.Equal(SystemProxyOutcome.Applied, proxy.Apply("127.0.0.1", 2081).Outcome);
            proxy.RestoreIfOurs();

            Assert.Equal("vpn.example:8080", registry.GetValue("ProxyServer")); // the user's, not the stale original
            Assert.Equal("1", registry.GetValue("ProxyEnable"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// A dead owner's marker is restored by whoever starts next, even without an Apply of its own.
    [Fact]
    public void restore_at_start_undoes_a_dead_owners_proxy()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            File.WriteAllText(Path.Combine(directory, "system-proxy.json"), """
                {"dataDirectory":"C:\\Other\\OmniData","ownerPid":4242,"ownerStart":99,"original":{"ProxyEnable":"0"},"applied":{"ProxyEnable":"1","ProxyServer":"127.0.0.1:2080","ProxyOverride":"<local>"}}
                """);
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "1";
            registry.Values["ProxyServer"] = "127.0.0.1:2080";
            registry.Values["ProxyOverride"] = "<local>";
            WindowsSystemProxy proxy = new(directory, registry, directory, (1, 1), (_, _) => false);

            proxy.RestoreIfOurs();

            Assert.Equal("0", registry.GetValue("ProxyEnable"));
            Assert.Null(registry.GetValue("ProxyServer"));
            Assert.Null(registry.GetValue("ProxyOverride"));
            Assert.False(File.Exists(Path.Combine(directory, "system-proxy.json")));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// An Apply that stopped midway (ProxyEnable written, ProxyServer not) and is never retried —
    /// sign-out or exit came first — is undone by restore: no proxy is left switched on.
    [Fact]
    public void restore_after_an_apply_that_stopped_midway_puts_every_value_back()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyEnable"] = "0";
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.ThrowOnSetValueOnce = "ProxyServer";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            Assert.Throws<IOException>(() => proxy.Apply("127.0.0.1", 2080));
            Assert.Equal("1", registry.GetValue("ProxyEnable")); // the half that landed

            proxy.RestoreIfOurs();

            Assert.Equal("0", registry.GetValue("ProxyEnable"));
            Assert.Equal("old.example:3128", registry.GetValue("ProxyServer"));
            Assert.Null(registry.GetValue("ProxyOverride"));
            Assert.False(File.Exists(Path.Combine(directory, "system-proxy.json")));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// The bypass list keeps the user's entries first and adds the standard ranges without duplicates;
    /// Restore writes the exact original list back.
    [Fact]
    public void the_bypass_list_merges_and_is_restored_exactly()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["ProxyServer"] = "old.example:3128";
            registry.Values["ProxyOverride"] = "corp.example;<local>";
            WindowsSystemProxy proxy = new(directory, registry, directory);
            proxy.Apply("127.0.0.1", 2080);

            string merged = registry.GetValue("ProxyOverride")!;
            Assert.StartsWith("corp.example;<local>;", merged);
            foreach (string expected in new[] { "localhost", "127.*", "[::1]", "10.*", "172.16.*", "172.31.*", "192.168.*", "169.254.*" })
            {
                Assert.Contains(expected, merged.Split(';'));
            }
            Assert.Equal(merged.Split(';').Length, merged.Split(';').Distinct(StringComparer.OrdinalIgnoreCase).Count()); // no duplicates

            proxy.RestoreIfOurs();
            Assert.Equal("corp.example;<local>", registry.GetValue("ProxyOverride")); // exactly what was there
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    [Fact]
    public void a_pac_script_is_reported_and_never_changed()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            registry.Values["AutoConfigURL"] = "http://pac.example/proxy.pac";
            WindowsSystemProxy proxy = new(directory, registry, directory);

            Assert.True(proxy.Apply("127.0.0.1", 2080).OverriddenByAutoConfig);
            Assert.Equal("http://pac.example/proxy.pac", registry.GetValue("AutoConfigURL"));
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    /// WPAD auto-detect is the `DefaultConnectionSettings` flags byte (0x08), not only `AutoConfigURL`.
    [Fact]
    public void wpad_auto_detect_is_reported_from_the_connection_settings()
    {
        string directory = CreateTempAppDirectory();
        try
        {
            FakeRegistry registry = new();
            byte[] settings = new byte[16];
            settings[8] = 0x08;
            registry.ConnectionSettings = settings;
            WindowsSystemProxy proxy = new(directory, registry, directory);

            SystemProxyStatus status = proxy.Apply("127.0.0.1", 2080);

            Assert.True(status.OverriddenByAutoConfig);
        }
        finally
        {
            Directory.Delete(directory, recursive: true);
        }
    }

    private static string CreateTempAppDirectory()
    {
        string directory = Path.Combine(Path.GetTempPath(), $"omni-system-proxy-test-{Guid.NewGuid():N}");
        Directory.CreateDirectory(directory);
        return directory;
    }
}
