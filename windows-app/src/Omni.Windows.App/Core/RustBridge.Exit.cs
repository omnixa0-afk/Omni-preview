using System.Collections.Generic;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.Json.Serialization.Metadata;

namespace Omni.Windows.App.Core;

// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md, stage 2). The core
// decides everything (grants, questions, sessions); the shell shows the snapshot and sends commands.
internal sealed partial class RustBridge
{
    public ExitSnapshotRecord GetExitSnapshot()
        => CallJson(
            () => NativeMethods.omni_exit_get_snapshot(handle),
            OmniJsonSerializerContext.Default.ExitSnapshotRecord,
            "exit_get_snapshot");

    public List<ExitAskRecord> GetExitAsks()
        => CallJson(
            () => NativeMethods.omni_exit_get_asks(handle),
            OmniJsonSerializerContext.Default.ListExitAskRecord,
            "exit_get_asks");

    private ExitSnapshotRecord ExitCommand(ExitCommandRequest request)
        => CallJson(
            () => NativeMethods.omni_exit_command(
                handle,
                JsonSerializer.Serialize(request, OmniJsonSerializerContext.Default.ExitCommandRequest)),
            OmniJsonSerializerContext.Default.ExitSnapshotRecord,
            "exit_command");

    /// Let this device of an account out through ours (`mode` "ask" / "unattended"), or revoke (null).
    public ExitSnapshotRecord SetExitGrant(string accountId, string deviceId, string? mode)
        => ExitCommand(new ExitCommandRequest("set_grant", AccountId: accountId, DeviceId: deviceId, Mode: mode));

    public ExitSnapshotRecord SetExitSettings(ExitSettingsRecord settings)
        => ExitCommand(new ExitCommandRequest("set_settings", Settings: settings));

    public ExitSnapshotRecord AnswerExitAsk(string sessionIdHex, bool accept)
        => ExitCommand(new ExitCommandRequest("answer_ask", SessionIdHex: sessionIdHex, Accept: accept));

    public ExitSnapshotRecord EndExitSession(string sessionIdHex)
        => ExitCommand(new ExitCommandRequest("end_session", SessionIdHex: sessionIdHex));

    public ExitSnapshotRecord ConnectExit(string accountId, string deviceId)
        => ExitCommand(new ExitCommandRequest("connect", AccountId: accountId, DeviceId: deviceId));

    public ExitSnapshotRecord DisconnectExit()
        => ExitCommand(new ExitCommandRequest("disconnect"));

    /// Carry the Windows system proxy through the local proxy while connected (`on`), or restore it.
    public ExitSnapshotRecord SetSystemProxy(bool on)
        => ExitCommand(new ExitCommandRequest("set_system_proxy", On: on));

    /// Let Omni's web couriers (rendezvous over ntfy / Nostr) go out through the exit while connected
    /// (`on`); off by default. Everything else of Omni always goes direct.
    public ExitSnapshotRecord SetCouriersViaExit(bool on)
        => ExitCommand(new ExitCommandRequest("set_couriers_via_exit", On: on));

    /// This device's local proxy rules (the default list until saved).
    public ProxyRulesRecord GetProxyRules()
        => ExitCall(new ExitCommandRequest("get_rules"), OmniJsonSerializerContext.Default.ProxyRulesRecord, "exit_get_rules");

    /// Save the whole list. A bad list throws <see cref="RustValidationException"/> with every refused
    /// place; nothing is saved then.
    public ProxyRulesRecord SetProxyRules(ProxyRulesRecord rules)
        => ExitCall(new ExitCommandRequest("set_rules", Rules: rules), OmniJsonSerializerContext.Default.ProxyRulesRecord, "exit_set_rules");

    /// Which saved rule decides `target` (`host`, `host:port`, `ip`) for `network` ("tcp" / "udp") and,
    /// if given, a program; with no network and no DNS.
    public ProxyDestinationCheckRecord CheckProxyDestination(string target, string network, string? program)
        => ExitCall(
            new ExitCommandRequest("check_destination", Target: target, Network: network, Program: program),
            OmniJsonSerializerContext.Default.ProxyDestinationCheckRecord,
            "exit_check_destination");

    /// Turn the proxy on or off (Settings → «Для опытных»). Off ends every session both ways.
    public ExitSnapshotRecord SetProxyEnabled(bool on)
        => ExitCommand(new ExitCommandRequest("set_enabled", On: on));

    /// The geo lists the saved rules name, and whether each is here.
    public List<ProxyGeoListRecord> GetProxyLists()
        => ExitCall(new ExitCommandRequest("get_lists"), OmniJsonSerializerContext.Default.ListProxyGeoListRecord, "exit_get_lists");

    /// Fetch every list the saved rules name again now.
    public List<ProxyGeoListRecord> RefreshProxyLists()
        => ExitCall(new ExitCommandRequest("refresh_lists"), OmniJsonSerializerContext.Default.ListProxyGeoListRecord, "exit_refresh_lists");

    /// The destinations the local proxy decided lately, newest first.
    public List<ProxyRecentRecord> GetProxyRecent()
        => ExitCall(new ExitCommandRequest("get_recent"), OmniJsonSerializerContext.Default.ListProxyRecentRecord, "exit_get_recent");

    private T ExitCall<T>(ExitCommandRequest request, JsonTypeInfo<T> typeInfo, string operation)
        => CallJson(
            () => NativeMethods.omni_exit_command(
                handle,
                JsonSerializer.Serialize(request, OmniJsonSerializerContext.Default.ExitCommandRequest)),
            typeInfo,
            operation);

    internal sealed record ExitCommandRequest(
        [property: JsonPropertyName("action")] string Action,
        [property: JsonPropertyName("account_id")] string? AccountId = null,
        [property: JsonPropertyName("device_id")] string? DeviceId = null,
        [property: JsonPropertyName("mode")] string? Mode = null,
        [property: JsonPropertyName("settings")] ExitSettingsRecord? Settings = null,
        [property: JsonPropertyName("session_id_hex")] string? SessionIdHex = null,
        [property: JsonPropertyName("accept")] bool? Accept = null,
        [property: JsonPropertyName("on")] bool? On = null,
        [property: JsonPropertyName("rules")] ProxyRulesRecord? Rules = null,
        [property: JsonPropertyName("target")] string? Target = null,
        [property: JsonPropertyName("network")] string? Network = null,
        [property: JsonPropertyName("program")] string? Program = null);
}

/// One geo list a rule names. Kind "ip" (geoip) or "site" (geosite); State "ready", "loading" or
/// "failed"; Entries — networks or names in it.
internal sealed record ProxyGeoListRecord(
    [property: JsonPropertyName("kind")] string Kind,
    [property: JsonPropertyName("code")] string Code,
    [property: JsonPropertyName("state")] string State,
    [property: JsonPropertyName("entries")] long Entries,
    [property: JsonPropertyName("updated_unix_ms")] long? UpdatedUnixMs,
    [property: JsonPropertyName("error")] string? Error);

/// A destination the local proxy decided lately. Network "tcp" / "udp"; RuleIndex null — «Всё остальное».
internal sealed record ProxyRecentRecord(
    [property: JsonPropertyName("host")] string Host,
    [property: JsonPropertyName("port")] int Port,
    [property: JsonPropertyName("network")] string Network,
    [property: JsonPropertyName("program")] string? Program,
    [property: JsonPropertyName("action")] string Action,
    [property: JsonPropertyName("rule_index")] int? RuleIndex);

/// One rule of the local proxy. Action: "via_friend", "direct" or "block". Entries: one line each
/// (a name, `.suffix`, an address or a CIDR).
internal sealed record ProxyRuleRecord(
    [property: JsonPropertyName("enabled")] bool Enabled,
    [property: JsonPropertyName("name")] string? Name,
    [property: JsonPropertyName("entries")] List<string> Entries,
    [property: JsonPropertyName("action")] string Action);

/// The ordered list and «Всё остальное».
internal sealed record ProxyRulesRecord(
    [property: JsonPropertyName("rules")] List<ProxyRuleRecord> Rules,
    [property: JsonPropertyName("otherwise")] string Otherwise);

/// What «Проверить» answers: the rule (from 0) and its name, or null for «Всё остальное»; the action.
internal sealed record ProxyDestinationCheckRecord(
    [property: JsonPropertyName("rule_index")] int? RuleIndex,
    [property: JsonPropertyName("rule_name")] string? RuleName,
    [property: JsonPropertyName("action")] string Action);

/// How this device lets traffic out: Kind "direct" or "local_socks5" (with Port).
internal sealed record ExitWayRecord(
    [property: JsonPropertyName("kind")] string Kind,
    [property: JsonPropertyName("port")] int? Port = null);

/// LimitMbit null means no speed cap (Mbit/s otherwise).
internal sealed record ExitSettingsRecord(
    [property: JsonPropertyName("way")] ExitWayRecord Way,
    [property: JsonPropertyName("paused")] bool Paused,
    [property: JsonPropertyName("limit_mbit")] int? LimitMbit = null);

/// A device one may go out through or let out. ContactId and OwnerName are null for our own device.
internal sealed record ExitDeviceRecord(
    [property: JsonPropertyName("account_id")] string AccountId,
    [property: JsonPropertyName("device_id")] string DeviceId,
    [property: JsonPropertyName("contact_id")] string? ContactId,
    [property: JsonPropertyName("owner_name")] string? OwnerName,
    [property: JsonPropertyName("device_label")] string DeviceLabel,
    [property: JsonPropertyName("reachable")] bool Reachable,
    [property: JsonPropertyName("granted_mode")] string? GrantedMode,
    [property: JsonPropertyName("offered_mode")] string? OfferedMode = null);

/// Our session through a device. State: waiting, connecting, connected, declined, no_grant,
/// unavailable, no_answer, lost, failed.
internal sealed record ExitClientRecord(
    [property: JsonPropertyName("account_id")] string AccountId,
    [property: JsonPropertyName("device_id")] string DeviceId,
    [property: JsonPropertyName("state")] string State,
    [property: JsonPropertyName("proxy_host")] string? ProxyHost,
    [property: JsonPropertyName("proxy_port")] int? ProxyPort,
    [property: JsonPropertyName("system_proxy")] bool SystemProxy,
    [property: JsonPropertyName("couriers_via_exit")] bool CouriersViaExit,
    [property: JsonPropertyName("since_unix_ms")] long SinceUnixMs,
    [property: JsonPropertyName("detail")] string? Detail);

internal sealed record ExitServedRecord(
    [property: JsonPropertyName("session_id_hex")] string SessionIdHex,
    [property: JsonPropertyName("account_id")] string AccountId,
    [property: JsonPropertyName("device_id")] string DeviceId,
    [property: JsonPropertyName("started_at_unix_ms")] long StartedAtUnixMs,
    [property: JsonPropertyName("streams")] long Streams);

internal sealed record ExitAskRecord(
    [property: JsonPropertyName("session_id_hex")] string SessionIdHex,
    [property: JsonPropertyName("account_id")] string AccountId,
    [property: JsonPropertyName("device_id")] string DeviceId,
    [property: JsonPropertyName("owner_name")] string? OwnerName,
    [property: JsonPropertyName("device_label")] string DeviceLabel,
    [property: JsonPropertyName("asked_at_unix_ms")] long AskedAtUnixMs,
    [property: JsonPropertyName("expires_at_unix_ms")] long ExpiresAtUnixMs);

internal sealed record ExitSnapshotRecord(
    [property: JsonPropertyName("settings")] ExitSettingsRecord Settings,
    [property: JsonPropertyName("devices")] List<ExitDeviceRecord> Devices,
    [property: JsonPropertyName("client")] ExitClientRecord? Client,
    [property: JsonPropertyName("served")] List<ExitServedRecord> Served,
    [property: JsonPropertyName("asks")] List<ExitAskRecord> Asks,
    [property: JsonPropertyName("mesh_running")] bool MeshRunning,
    [property: JsonPropertyName("enabled")] bool Enabled);
