using System;
using System.Linq;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Threading;

namespace Omni.Windows.App.Core;

/// <summary>
/// Tells the core when this computer moved to another network (the routes out changed: another
/// Wi-Fi, a cable, a phone's hotspot), so it looks for unlinked contacts at once instead of on its
/// schedule. Windows reports every address change, a renewed lease and a tunnel coming up too, so
/// the reports are settled for a moment and passed on only when the gateways and their addresses
/// differ; the core floors the looks as well. Same signal as the Android app's
/// (<c>omni_mesh_network_moved</c>).
/// </summary>
internal static class NetworkMoves
{
    private static readonly TimeSpan Settle = TimeSpan.FromSeconds(1.5);
    private static readonly object Gate = new();
    private static Timer? timer;
    private static string? lastRoutes;

    /// <summary>The routes at start: the first change is measured against them.</summary>
    internal static void Seed()
    {
        string? routes = ReadRoutes();
        lock (Gate)
        {
            // An unreadable start (null) leaves no baseline: the first real read sets it, not a move.
            lastRoutes ??= routes;
        }
    }

    internal static void Changed()
    {
        lock (Gate)
        {
            timer ??= new Timer(_ => Check(), null, Timeout.Infinite, Timeout.Infinite);
            timer.Change(Settle, Timeout.InfiniteTimeSpan);
        }
    }

    private static void Check()
    {
        string? routes = ReadRoutes();
        if (routes is null)
        {
            return;
        }
        lock (Gate)
        {
            bool moved = lastRoutes is not null && routes != lastRoutes;
            lastRoutes = routes;
            if (!moved)
            {
                return;
            }
        }
        try
        {
            NativeMethods.omni_mesh_network_moved();
        }
        catch (Exception ex)
        {
            AppTrace.Write("net/moved", $"not passed to the core: {ex.GetType().Name} {ex.Message}");
        }
    }

    /// <summary>The adapters with a way out: their gateways and IPv4 addresses, sorted; null when
    /// Windows would not tell (an empty string is a computer with no way out).</summary>
    private static string? ReadRoutes()
    {
        try
        {
            return string.Join(";", NetworkInterface.GetAllNetworkInterfaces()
                .Where(nic => nic.OperationalStatus == OperationalStatus.Up
                    && nic.NetworkInterfaceType != NetworkInterfaceType.Loopback)
                .Select(nic => nic.GetIPProperties())
                .Where(ip => ip.GatewayAddresses.Any(gateway => !gateway.Address.Equals(System.Net.IPAddress.Any)))
                .Select(ip => string.Join(",", ip.GatewayAddresses.Select(gateway => gateway.Address.ToString()).OrderBy(text => text, StringComparer.Ordinal))
                    + "|" + string.Join(",", ip.UnicastAddresses
                        .Where(address => address.Address.AddressFamily == AddressFamily.InterNetwork)
                        .Select(address => address.Address.ToString())
                        .OrderBy(text => text, StringComparer.Ordinal)))
                .OrderBy(text => text, StringComparer.Ordinal));
        }
        catch (Exception ex)
        {
            // On the timer thread an escaping exception would end the process.
            AppTrace.Write("net/moved", $"routes unreadable: {ex.GetType().Name} {ex.Message}");
            return null;
        }
    }
}
