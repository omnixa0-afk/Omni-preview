using System.Linq;
using System.Net;
using System.Net.NetworkInformation;
using System.Net.Sockets;
using System.Text.Json;
using System.Collections.Generic;
using System.Diagnostics;

namespace Omni.Windows.App.Core;

internal sealed partial class RustBridge
{
    private IReadOnlyList<NetworkInterfaceSnapshot>? cachedNetworkInventory;
    private bool isNetworkInventoryDirty = true;
    private bool networkInventoryEventsSubscribed;

    public TransportSnapshot GetTransportSnapshot()
        => CallJson(
            () => NativeMethods.omni_transport_snapshot(handle),
            OmniJsonSerializerContext.Default.TransportSnapshot,
            "transport_snapshot");

    public TransportDiscoveryRefreshPayload GetTransportDiscoveryRefreshPayload()
        => CallJson(
            () => NativeMethods.omni_transport_discovery_refresh(handle),
            OmniJsonSerializerContext.Default.TransportDiscoveryRefreshPayload,
            "transport_discovery_refresh");

    public IReadOnlyList<NetworkInterfaceSnapshot> GetLocalNetworkInventory()
        => GetCachedNetworkInventory();

    public ChatMessageRecord SendText(string peerSelector, string body, string? replyTo = null)
        => CallJson(
            () => NativeMethods.omni_chat_send_text(
                handle,
                JsonSerializer.Serialize(
                    new SendTextRequest(peerSelector, body, replyTo),
                    OmniJsonSerializerContext.Default.SendTextRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "send_text");

    /// Takes a message away here; `forEveryone` also from the others, if it is ours.
    public void DeleteMessage(string messageId, bool forEveryone)
    {
        const string operation = "message_delete";
        string payload = CallRaw(
            () => NativeMethods.omni_message_delete(
                handle,
                JsonSerializer.Serialize(
                    new MessageDeleteRequest(messageId, forEveryone),
                    OmniJsonSerializerContext.Default.MessageDeleteRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// Clears a chat on this device up to a time (null: up to now); `forBoth` (a 1:1 chat) also asks the
    /// other side to.
    public void ClearChat(string dialogKey, long? upToUnixMs, bool forBoth)
    {
        const string operation = "chat_clear";
        string payload = CallRaw(
            () => NativeMethods.omni_chat_clear(
                handle,
                JsonSerializer.Serialize(
                    new ChatClearRequest(dialogKey, forBoth, upToUnixMs),
                    OmniJsonSerializerContext.Default.ChatClearRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// What [`DeleteChatFiles`] would take.
    internal ChatFilesView GetChatFilesSummary(string dialogKey, long? upToUnixMs, long? atLeastBytes, string? messageId = null)
        => CallJson(
            () => NativeMethods.omni_chat_files_summary(
                handle,
                JsonSerializer.Serialize(
                    new ChatFilesRequest(dialogKey, upToUnixMs, atLeastBytes, messageId),
                    OmniJsonSerializerContext.Default.ChatFilesRequest)),
            OmniJsonSerializerContext.Default.ChatFilesView,
            "chat_files_summary");

    /// Deletes a chat's files kept here, or one message's; the messages stay.
    public void DeleteChatFiles(string dialogKey, long? upToUnixMs, long? atLeastBytes, string? messageId = null)
    {
        const string operation = "chat_files_delete";
        string payload = CallRaw(
            () => NativeMethods.omni_chat_files_delete(
                handle,
                JsonSerializer.Serialize(
                    new ChatFilesRequest(dialogKey, upToUnixMs, atLeastBytes, messageId),
                    OmniJsonSerializerContext.Default.ChatFilesRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// What the storage screen shows.
    internal StorageOverviewView GetStorageOverview()
        => CallJson(
            () => NativeMethods.omni_storage_overview(handle),
            OmniJsonSerializerContext.Default.StorageOverviewView,
            "storage_overview");

    /// What [`SetRetention`] would delete right away.
    internal RetentionPreviewView PreviewRetention(RetentionChange change)
        => CallJson(
            () => NativeMethods.omni_storage_retention_preview(
                handle, JsonSerializer.Serialize(change, OmniJsonSerializerContext.Default.RetentionChange)),
            OmniJsonSerializerContext.Default.RetentionPreviewView,
            "storage_retention_preview");

    /// Changes how long messages or received files are kept; what is past the new term goes at once.
    internal void SetRetention(RetentionChange change)
    {
        const string operation = "storage_retention_set";
        string payload = CallRaw(
            () => NativeMethods.omni_storage_retention_set(
                handle, JsonSerializer.Serialize(change, OmniJsonSerializerContext.Default.RetentionChange)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// Pins or unpins a message for its whole conversation.
    public void PinMessage(string messageId, bool pinned)
    {
        const string operation = "message_pin";
        string payload = CallRaw(
            () => NativeMethods.omni_message_pin(
                handle,
                JsonSerializer.Serialize(
                    new MessagePinRequest(messageId, pinned),
                    OmniJsonSerializerContext.Default.MessagePinRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    internal MessageActionsView GetMessageActions(string dialogKey)
        => CallJson(
            () => NativeMethods.omni_message_actions(
                handle,
                JsonSerializer.Serialize(
                    new MessageActionsRequest(dialogKey),
                    OmniJsonSerializerContext.Default.MessageActionsRequest)),
            OmniJsonSerializerContext.Default.MessageActionsView,
            "message_actions");

    /// Our emoji on a message of any conversation; empty takes it away.
    public void ReactToMessage(string messageId, string emoji)
    {
        const string operation = "message_react";
        string payload = CallRaw(
            () => NativeMethods.omni_message_react(
                handle,
                JsonSerializer.Serialize(
                    new MessageReactRequest(messageId, emoji),
                    OmniJsonSerializerContext.Default.MessageReactRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    public ChatMessageRecord SendAttachment(
        string peerSelector,
        string body,
        string sourceFilePath,
        string? displayFileName,
        bool asPhoto,
        string? replyTo = null,
        bool asVoice = false,
        bool asVideoNote = false)
        => CallJson(
            () => NativeMethods.omni_chat_send_attachment(
                handle,
                JsonSerializer.Serialize(
                    new SendAttachmentRequest(
                        peerSelector,
                        body,
                        sourceFilePath,
                        displayFileName,
                        // Always end-to-end: a file key per file. The «Только транспорт» choice is
                        // gone from the app (owner's «free protection only»; it made the user pick
                        // a cipher per file), and from the core since 2026-10-12.
                        "e2ee_media",
                        asPhoto,
                        replyTo,
                        asVoice,
                        asVideoNote),
                    OmniJsonSerializerContext.Default.SendAttachmentRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "send_attachment");

    /// Several files at once: albums of up to 12, photos apart from files, the caption with the first.
    /// A file that fails stops the rest: the outcome names what went.
    public SendAttachmentsOutcome SendAttachments(string peerSelector, string body, IReadOnlyList<OutgoingFile> files, string? replyTo = null)
        => CallJson(
            () => NativeMethods.omni_chat_send_attachments(
                handle,
                JsonSerializer.Serialize(
                    new SendAttachmentsRequest(peerSelector, body, new List<OutgoingFile>(files), "e2ee_media", replyTo),
                    OmniJsonSerializerContext.Default.SendAttachmentsRequest)),
            OmniJsonSerializerContext.Default.SendAttachmentsOutcome,
            "send_attachments");

    /// <summary>A file that is already here is copied, gigabytes at times: not under our lock.</summary>
    public ChatMessageRecord RequestAttachmentDownload(string messageId, string savePath)
        => CallJsonLong(
            () => NativeMethods.omni_chat_request_attachment_download(
                handle,
                JsonSerializer.Serialize(
                    new AttachmentDownloadRequest(messageId, savePath),
                    OmniJsonSerializerContext.Default.AttachmentDownloadRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "request_attachment_download");

    public ChatMessageRecord PauseAttachmentDownload(string messageId)
        => CallJson(
            () => NativeMethods.omni_chat_pause_attachment_download(
                handle,
                JsonSerializer.Serialize(new MessageIdRequest(messageId), OmniJsonSerializerContext.Default.MessageIdRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "pause_attachment_download");

    /// A photo, voice or video message that is not here, to its place in the chat.
    public ChatMessageRecord FetchShownAttachment(string messageId)
        => CallJson(
            () => NativeMethods.omni_chat_fetch_shown_attachment(
                handle,
                JsonSerializer.Serialize(new MessageIdRequest(messageId), OmniJsonSerializerContext.Default.MessageIdRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "fetch_shown_attachment");

    public ChatMessageRecord ResumeAttachmentDownload(string messageId)
        => CallJson(
            () => NativeMethods.omni_chat_resume_attachment_download(
                handle,
                JsonSerializer.Serialize(new MessageIdRequest(messageId), OmniJsonSerializerContext.Default.MessageIdRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "resume_attachment_download");

    public ChatMessageRecord CancelAttachmentDownload(string messageId)
        => CallJson(
            () => NativeMethods.omni_chat_cancel_attachment_download(
                handle,
                JsonSerializer.Serialize(new MessageIdRequest(messageId), OmniJsonSerializerContext.Default.MessageIdRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "cancel_attachment_download");

    public ChatMessageRecord RevokeAttachmentAccess(string messageId)
        => CallJson(
            () => NativeMethods.omni_chat_revoke_attachment_access(
                handle,
                JsonSerializer.Serialize(
                    new MessageIdRequest(messageId),
                    OmniJsonSerializerContext.Default.MessageIdRequest)),
            OmniJsonSerializerContext.Default.ChatMessageRecord,
            "revoke_attachment_access");

    public ListMessagesResponse ListMessages(string peerKey)
        => CallJson(
            () => NativeMethods.omni_chat_list_messages(
                handle,
                JsonSerializer.Serialize(
                    new ListMessagesRequest(peerKey),
                    OmniJsonSerializerContext.Default.ListMessagesRequest)),
            OmniJsonSerializerContext.Default.ListMessagesResponse,
            "list_messages");

    public ListMessagesPageResponse ListMessagesPage(
        string dialogKey,
        long? beforeCreatedAtUnixMs,
        string? beforeMessageId,
        int limit)
        => CallJson(
            () => NativeMethods.omni_chat_list_messages_page(
                handle,
                JsonSerializer.Serialize(
                    new ListMessagesPageRequest(
                        dialogKey,
                        beforeCreatedAtUnixMs,
                        beforeMessageId,
                        limit),
                    OmniJsonSerializerContext.Default.ListMessagesPageRequest)),
            OmniJsonSerializerContext.Default.ListMessagesPageResponse,
            "list_messages_page");

    public OutboundQueueSnapshot GetQueueSnapshot()
        => CallJson(
            () => NativeMethods.omni_queue_snapshot(handle),
            OmniJsonSerializerContext.Default.OutboundQueueSnapshot,
            "queue_snapshot");

    public QueueDiagnosticsSnapshot GetQueueDiagnostics()
        => CallJson(
            () => NativeMethods.omni_queue_diagnostics(handle),
            OmniJsonSerializerContext.Default.QueueDiagnosticsSnapshot,
            "queue_diagnostics");

    private IReadOnlyList<NetworkInterfaceSnapshot> GetCachedNetworkInventory(bool forceRefresh = false)
    {
        lock (syncRoot)
        {
            if (forceRefresh || isNetworkInventoryDirty || cachedNetworkInventory is null)
            {
                cachedNetworkInventory = ReadCurrentNetworkInventory();
                isNetworkInventoryDirty = false;
            }

            return cachedNetworkInventory;
        }
    }

    private void SubscribeNetworkInventoryEvents()
    {
        lock (syncRoot)
        {
            if (networkInventoryEventsSubscribed)
            {
                return;
            }

            NetworkChange.NetworkAddressChanged += OnNetworkInventoryChanged;
            NetworkChange.NetworkAvailabilityChanged += OnNetworkAvailabilityChanged;
            networkInventoryEventsSubscribed = true;
        }
        NetworkMoves.Seed();
    }

    private void UnsubscribeNetworkInventoryEvents()
    {
        lock (syncRoot)
        {
            if (!networkInventoryEventsSubscribed)
            {
                return;
            }

            NetworkChange.NetworkAddressChanged -= OnNetworkInventoryChanged;
            NetworkChange.NetworkAvailabilityChanged -= OnNetworkAvailabilityChanged;
            networkInventoryEventsSubscribed = false;
        }
    }

    private void OnNetworkInventoryChanged(object? sender, EventArgs eventArgs)
        => InvalidateLocalNetworkInventory();

    private void OnNetworkAvailabilityChanged(object? sender, NetworkAvailabilityEventArgs eventArgs)
        => InvalidateLocalNetworkInventory();

    private void InvalidateLocalNetworkInventory()
    {
        lock (syncRoot)
        {
            isNetworkInventoryDirty = true;
        }
        NetworkMoves.Changed();
    }

    private static IReadOnlyList<NetworkInterfaceSnapshot> ReadCurrentNetworkInventory()
    {
        NetworkInterface[] networkInterfaces;
        try
        {
            networkInterfaces = NetworkInterface.GetAllNetworkInterfaces();
        }
        catch
        {
            return [];
        }

        return CollectSnapshotsSkippingFailures(
                networkInterfaces,
                BuildNetworkInterfaceSnapshot,
                DescribeNetworkInterface)
            .OrderByDescending(snapshot => snapshot.IsUp)
            .ThenBy(snapshot => snapshot.IsLoopback)
            .ThenBy(snapshot => snapshot.IsVirtual)
            .ThenBy(snapshot => snapshot.DisplayName, StringComparer.OrdinalIgnoreCase)
            .ToList();
    }

    internal static List<TSnapshot> CollectSnapshotsSkippingFailures<TInput, TSnapshot>(
        IEnumerable<TInput> inputs,
        Func<TInput, TSnapshot> projector,
        Func<TInput, string> describeInput)
    {
        List<TSnapshot> snapshots = [];

        foreach (TInput input in inputs)
        {
            try
            {
                snapshots.Add(projector(input));
            }
            catch (Exception ex)
            {
                string description;
                try
                {
                    description = describeInput(input);
                }
                catch
                {
                    description = typeof(TInput).Name;
                }

                if (string.IsNullOrWhiteSpace(description))
                {
                    description = typeof(TInput).Name;
                }

                Debug.WriteLine($"Skipping network inventory item '{description}': {ex}");
            }
        }

        return snapshots;
    }

    private static NetworkInterfaceSnapshot BuildNetworkInterfaceSnapshot(NetworkInterface networkInterface)
    {
        string id = !string.IsNullOrWhiteSpace(networkInterface.Id)
            ? networkInterface.Id
            : networkInterface.Name;
        string displayName = BuildNetworkInterfaceDisplayName(networkInterface);
        bool isLoopback = networkInterface.NetworkInterfaceType == NetworkInterfaceType.Loopback;
        bool isVirtual = IsVirtualNetworkInterface(networkInterface);
        bool isUp = networkInterface.OperationalStatus == OperationalStatus.Up;

        List<string> ipv4Addresses = [];
        List<(string Address, bool IsTemporary, bool IsPreferred)> ipv6Candidates = [];
        List<byte> prefixLengths = [];

        foreach (UnicastIPAddressInformation unicast in networkInterface.GetIPProperties().UnicastAddresses)
        {
            if (unicast.Address.AddressFamily == AddressFamily.InterNetworkV6)
            {
                string ipv6Text = unicast.Address.ToString().Trim();
                if (IPAddress.TryParse(ipv6Text, out IPAddress? ipv6Address) &&
                    ipv6Address.AddressFamily == AddressFamily.InterNetworkV6)
                {
                    ipv6Candidates.Add((
                        ipv6Text,
                        unicast.SuffixOrigin == SuffixOrigin.Random,
                        unicast.DuplicateAddressDetectionState == DuplicateAddressDetectionState.Preferred &&
                            unicast.AddressPreferredLifetime != 0));
                }

                continue;
            }

            if (unicast.Address.AddressFamily != AddressFamily.InterNetwork)
            {
                continue;
            }

            string addressText = unicast.Address.ToString().Trim();
            if (!IPAddress.TryParse(addressText, out IPAddress? ipAddress) ||
                ipAddress.AddressFamily != AddressFamily.InterNetwork)
            {
                continue;
            }

            ipv4Addresses.Add(addressText);
            prefixLengths.Add(GetPrefixLength(unicast.IPv4Mask));
        }

        bool supportsBroadcast = isUp && !isLoopback && !isVirtual && ipv4Addresses.Count > 0;
        List<string> ipv6Addresses = ipv6Candidates
            .OrderByDescending(candidate => candidate.IsTemporary)
            .ThenByDescending(candidate => candidate.IsPreferred)
            .Select(candidate => candidate.Address)
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToList();

        return new NetworkInterfaceSnapshot(
            string.IsNullOrWhiteSpace(id) ? displayName : id,
            displayName,
            isUp,
            isVirtual,
            isLoopback,
            supportsBroadcast,
            networkInterface.SupportsMulticast,
            ipv4Addresses,
            prefixLengths,
            ipv6Addresses);
    }

    private static string DescribeNetworkInterface(NetworkInterface networkInterface)
    {
        string displayName = BuildNetworkInterfaceDisplayName(networkInterface);
        return string.IsNullOrWhiteSpace(displayName)
            ? networkInterface.Id
            : displayName;
    }

    private static string BuildNetworkInterfaceDisplayName(NetworkInterface networkInterface)
    {
        string name = networkInterface.Name?.Trim() ?? string.Empty;
        string description = networkInterface.Description?.Trim() ?? string.Empty;

        if (string.IsNullOrWhiteSpace(name))
        {
            return string.IsNullOrWhiteSpace(description) ? networkInterface.Id : description;
        }

        if (string.IsNullOrWhiteSpace(description) ||
            string.Equals(name, description, StringComparison.OrdinalIgnoreCase))
        {
            return name;
        }

        return $"{name} ({description})";
    }

    private static bool IsVirtualNetworkInterface(NetworkInterface networkInterface)
    {
        if (networkInterface.NetworkInterfaceType is NetworkInterfaceType.Loopback or NetworkInterfaceType.Tunnel)
        {
            return true;
        }

        string fingerprint = $"{networkInterface.Name} {networkInterface.Description}"
            .ToLowerInvariant();

        return fingerprint.Contains("virtual", StringComparison.Ordinal) ||
               fingerprint.Contains("vmware", StringComparison.Ordinal) ||
               fingerprint.Contains("hyper-v", StringComparison.Ordinal) ||
               fingerprint.Contains("virtualbox", StringComparison.Ordinal) ||
               fingerprint.Contains("vethernet", StringComparison.Ordinal) ||
               fingerprint.Contains("tunnel", StringComparison.Ordinal) ||
               fingerprint.Contains(" tun", StringComparison.Ordinal) ||
               fingerprint.Contains("-tun", StringComparison.Ordinal) ||
               fingerprint.Contains("tun ", StringComparison.Ordinal) ||
               fingerprint.Contains("tap-", StringComparison.Ordinal) ||
               fingerprint.Contains(" tap", StringComparison.Ordinal) ||
               fingerprint.Contains("vpn", StringComparison.Ordinal) ||
               fingerprint.Contains("wireguard", StringComparison.Ordinal) ||
               fingerprint.Contains("tailscale", StringComparison.Ordinal) ||
               fingerprint.Contains("zerotier", StringComparison.Ordinal) ||
               fingerprint.Contains("openvpn", StringComparison.Ordinal) ||
               fingerprint.Contains("sing-tun", StringComparison.Ordinal) ||
               fingerprint.Contains("docker", StringComparison.Ordinal) ||
               fingerprint.Contains("wsl", StringComparison.Ordinal) ||
               fingerprint.Contains("loopback", StringComparison.Ordinal) ||
               fingerprint.Contains("isatap", StringComparison.Ordinal) ||
               fingerprint.Contains("teredo", StringComparison.Ordinal);
    }

    private static byte GetPrefixLength(IPAddress? mask)
    {
        if (mask is null)
        {
            return 0;
        }

        byte[] bytes = mask.GetAddressBytes();
        int prefixLength = 0;
        bool seenZero = false;

        foreach (byte value in bytes)
        {
            for (int bit = 7; bit >= 0; bit--)
            {
                bool isSet = (value & (1 << bit)) != 0;
                if (isSet)
                {
                    if (seenZero)
                    {
                        return (byte)prefixLength;
                    }

                    prefixLength++;
                    continue;
                }

                seenZero = true;
            }
        }

        return (byte)Math.Clamp(prefixLength, 0, 32);
    }
}
