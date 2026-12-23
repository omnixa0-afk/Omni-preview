using System.Collections.Generic;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Text.Json.Serialization.Metadata;

namespace Omni.Windows.App.Core;

// Notifications (docs/decisions/notifications.md): the core decides what to show; the shell shows it.
internal sealed partial class RustBridge
{
    /// What was queued since the last take, ready to show (muted and turned-off ones are left out).
    public List<NotificationRecord> TakeNotifications()
        => NotificationCall(new NotificationCommandRequest("take"), OmniJsonSerializerContext.Default.ListNotificationRecord, "notifications_take");

    public NotificationSettingsRecord GetNotificationSettings()
        => NotificationCall(new NotificationCommandRequest("get_settings"), OmniJsonSerializerContext.Default.NotificationSettingsRecord, "notifications_get_settings");

    public NotificationSettingsRecord SetNotificationSettings(NotificationSettingsRecord settings)
        => NotificationCall(new NotificationCommandRequest("set_settings", Settings: settings), OmniJsonSerializerContext.Default.NotificationSettingsRecord, "notifications_set_settings");

    public ChatNotificationRecord GetChatNotifications(string dialogKey)
        => NotificationCall(new NotificationCommandRequest("get_chat", DialogKey: dialogKey), OmniJsonSerializerContext.Default.ChatNotificationRecord, "notifications_get_chat");

    /// Mute for <paramref name="minutes"/>; null — until turned back on; 0 — back on.
    public ChatNotificationRecord MuteChat(string dialogKey, uint? minutes)
        => NotificationCall(new NotificationCommandRequest("mute_chat", DialogKey: dialogKey, Minutes: minutes), OmniJsonSerializerContext.Default.ChatNotificationRecord, "notifications_mute_chat");

    /// The chat's own message sound; null — the general one.
    public ChatNotificationRecord SetChatSound(string dialogKey, string? sound)
        => NotificationCall(new NotificationCommandRequest("set_chat_sound", DialogKey: dialogKey, Sound: sound), OmniJsonSerializerContext.Default.ChatNotificationRecord, "notifications_set_chat_sound");

    private T NotificationCall<T>(NotificationCommandRequest request, JsonTypeInfo<T> typeInfo, string operation)
        => CallJson(
            () => NativeMethods.omni_notifications_command(
                handle,
                JsonSerializer.Serialize(request, OmniJsonSerializerContext.Default.NotificationCommandRequest)),
            typeInfo,
            operation);

    internal sealed record NotificationCommandRequest(
        [property: JsonPropertyName("action")] string Action,
        [property: JsonPropertyName("settings")] NotificationSettingsRecord? Settings = null,
        [property: JsonPropertyName("dialog_key")] string? DialogKey = null,
        [property: JsonPropertyName("minutes")] uint? Minutes = null,
        [property: JsonPropertyName("sound")] string? Sound = null);
}

/// One notification of a message. Sender — who wrote in a group; Text null — «Новое сообщение»;
/// Sound null — silent.
internal sealed record NotificationRecord(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("is_group")] bool IsGroup,
    [property: JsonPropertyName("title")] string Title,
    [property: JsonPropertyName("sender")] string? Sender,
    [property: JsonPropertyName("text")] string? Text,
    [property: JsonPropertyName("sound")] string? Sound,
    [property: JsonPropertyName("message_id")] string MessageId,
    [property: JsonPropertyName("mention")] bool Mention,
    [property: JsonPropertyName("low_disk_free_bytes")] ulong? LowDiskFreeBytes = null);

/// The general settings. Preview: "full", "name" or "nothing". Sounds: ids of NotificationSounds, or "none".
internal sealed record NotificationSettingsRecord(
    [property: JsonPropertyName("private_chats")] bool PrivateChats,
    [property: JsonPropertyName("groups")] bool Groups,
    [property: JsonPropertyName("calls")] bool Calls,
    [property: JsonPropertyName("preview")] string Preview,
    [property: JsonPropertyName("message_sound")] string MessageSound,
    [property: JsonPropertyName("incoming_call_sound")] string IncomingCallSound,
    [property: JsonPropertyName("outgoing_call_sound")] string OutgoingCallSound,
    [property: JsonPropertyName("group_message_sound")] string GroupMessageSound,
    [property: JsonPropertyName("group_incoming_call_sound")] string GroupIncomingCallSound,
    [property: JsonPropertyName("group_outgoing_call_sound")] string GroupOutgoingCallSound,
    [property: JsonPropertyName("sound_when_open")] bool SoundWhenOpen,
    [property: JsonPropertyName("popups")] bool Popups,
    [property: JsonPropertyName("sounds")] bool Sounds);

internal sealed record ChatNotificationRecord(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("muted")] bool Muted,
    [property: JsonPropertyName("muted_until_unix_ms")] long? MutedUntilUnixMs,
    [property: JsonPropertyName("sound")] string? Sound);
