using System.Collections.Generic;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

internal sealed record ChatMessageRecord(
    [property: JsonPropertyName("id")] string Id,
    [property: JsonPropertyName("peer_addr")] string PeerKey,
    [property: JsonPropertyName("direction")] string Direction,
    [property: JsonPropertyName("body")] string Body,
    [property: JsonPropertyName("status")] string Status,
    [property: JsonPropertyName("remote_delivered_at_unix_ms")] long? RemoteDeliveredAtUnixMs,
    [property: JsonPropertyName("created_at_unix_ms")] long CreatedAtUnixMs,
    [property: JsonPropertyName("updated_at_unix_ms")] long UpdatedAtUnixMs,
    [property: JsonPropertyName("attachment")] AttachmentRecord? Attachment,
    [property: JsonPropertyName("call_history_event")] CallHistoryEvent? CallHistoryEvent = null,
    // The line came back from the contact's copy of the chat after a restore («со слов собеседника»).
    [property: JsonPropertyName("told_by_contact")] bool ToldByContact = false,
    // The message this one answers, as its quote shows it.
    [property: JsonPropertyName("reply")] MessageReplyPreview? Reply = null,
    [property: JsonPropertyName("reactions")] List<MessageReactionView>? Reactions = null,
    [property: JsonPropertyName("pinned")] bool Pinned = false);

/// One emoji on a message: who put it are names in a group, nothing to show in a 1:1 chat.
internal sealed record MessageReactionView(
    [property: JsonPropertyName("emoji")] string Emoji,
    [property: JsonPropertyName("count")] int Count,
    [property: JsonPropertyName("mine")] bool Mine,
    [property: JsonPropertyName("who")] List<string>? Who = null);

/// One chat on the storage screen.
internal sealed record ChatStorageView(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("lines")] long Lines,
    [property: JsonPropertyName("text_bytes")] long TextBytes,
    [property: JsonPropertyName("attachments")] long Attachments,
    [property: JsonPropertyName("media_bytes")] long MediaBytes,
    [property: JsonPropertyName("voice_bytes")] long VoiceBytes,
    [property: JsonPropertyName("file_bytes")] long FileBytes,
    // How long the chat keeps its messages, in days (0: always); null: as every chat does.
    [property: JsonPropertyName("history_days")] int? HistoryDays = null)
{
    public long TotalBytes => TextBytes + MediaBytes + VoiceBytes + FileBytes;
}

/// What the storage screen shows (`omni_storage_overview`).
internal sealed record StorageOverviewView(
    [property: JsonPropertyName("database_bytes")] long DatabaseBytes,
    [property: JsonPropertyName("disk_free_bytes")] ulong? DiskFreeBytes,
    [property: JsonPropertyName("chats")] List<ChatStorageView> Chats,
    [property: JsonPropertyName("history_days")] int HistoryDays = 0,
    [property: JsonPropertyName("files_days")] int FilesDays = 0,
    [property: JsonPropertyName("disk_low")] bool DiskLow = false,
    // How much files, photos and voice messages may take (0: any).
    [property: JsonPropertyName("max_file_bytes")] long MaxFileBytes = 0,
    // The oldest received ones go when the disk runs low.
    [property: JsonPropertyName("files_on_low_disk")] bool FilesOnLowDisk = false,
    [property: JsonPropertyName("largest")] List<KeptFileView>? Largest = null);

/// One of the largest files kept here.
internal sealed record KeptFileView(
    [property: JsonPropertyName("message_id")] string MessageId,
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("name")] string Name,
    [property: JsonPropertyName("size_bytes")] long SizeBytes,
    [property: JsonPropertyName("message_at_unix_ms")] long MessageAtUnixMs);

/// A change of how long things are kept, in days (0: always): `history`, `files`, or one `chat`'s
/// messages (null days: as every chat does); or of the room files may take: `room`, `low_disk`.
internal sealed record RetentionChange(
    [property: JsonPropertyName("what")] string What,
    [property: JsonPropertyName("days")] int? Days,
    [property: JsonPropertyName("dialog_key")] string? DialogKey = null,
    [property: JsonPropertyName("max_bytes")] long MaxBytes = 0,
    [property: JsonPropertyName("on")] bool On = false);

/// What a change of the terms takes right away.
internal sealed record RetentionPreviewView(
    [property: JsonPropertyName("lines")] long Lines,
    [property: JsonPropertyName("files")] ChatFilesView Files);

/// A conversation's pins and recent deletions; `Mark` grows with every one of them.
internal sealed record MessageActionsView(
    [property: JsonPropertyName("mark")] long Mark,
    [property: JsonPropertyName("pinned")] List<MessageReplyPreview> Pinned,
    [property: JsonPropertyName("deleted")] List<string> Deleted,
    [property: JsonPropertyName("cleared_up_to_unix_ms")] long ClearedUpToUnixMs = 0);

/// What deleting a chat's files takes: how many come from others and can be asked for again, and how
/// many cannot be had again.
internal sealed record ChatFilesView(
    [property: JsonPropertyName("files")] long Files,
    [property: JsonPropertyName("bytes")] long Bytes,
    [property: JsonPropertyName("again_files")] long AgainFiles,
    [property: JsonPropertyName("lost_files")] long LostFiles,
    [property: JsonPropertyName("lost_bytes")] long LostBytes);

internal sealed record MessageReplyPreview(
    [property: JsonPropertyName("message_id")] string MessageId,
    [property: JsonPropertyName("from_me")] bool FromMe,
    [property: JsonPropertyName("text")] string Text,
    [property: JsonPropertyName("author")] string Author = "");

internal sealed record AttachmentRecord(
    [property: JsonPropertyName("message_id")] string MessageId,
    [property: JsonPropertyName("file_name")] string FileName,
    [property: JsonPropertyName("file_size_bytes")] long FileSizeBytes,
    [property: JsonPropertyName("mime_type")] string? MimeType,
    [property: JsonPropertyName("content_id_hex")] string ContentIdHex,
    [property: JsonPropertyName("content_encryption")] string? ContentEncryption,
    [property: JsonPropertyName("state")] string State,
    [property: JsonPropertyName("bytes_transferred")] long BytesTransferred,
    [property: JsonPropertyName("local_blob_available")] bool LocalBlobAvailable,
    [property: JsonPropertyName("local_serving_enabled")] bool LocalServingEnabled,
    [property: JsonPropertyName("remote_holder_available")] bool RemoteHolderAvailable,
    [property: JsonPropertyName("local_saved_path")] string? LocalSavedPath,
    [property: JsonPropertyName("last_error")] string? LastError,
    [property: JsonPropertyName("presentation")] AttachmentPresentation? Presentation = null,
    [property: JsonPropertyName("local_copy_path")] string? LocalCopyPath = null,
    // Members a group file is coming from right now (several at once, attachment-content-tree.md
    // stage 3); 0 — not counted (a 1:1 download has its one sender).
    [property: JsonPropertyName("source_count")] int SourceCount = 0,
    // Opening it starts a program or a script — the core judges by the name; we ask first (V-18).
    [property: JsonPropertyName("opens_as_program")] bool OpensAsProgram = false,
    // The album this file was sent in (docs/decisions/multi-file-messages.md): its files are one message.
    [property: JsonPropertyName("album")] AttachmentAlbum? Album = null);

/// Files sent together: the same id, the file's place, how many (2..12).
internal sealed record AttachmentAlbum(
    [property: JsonPropertyName("id")] string Id,
    [property: JsonPropertyName("index")] int Index,
    [property: JsonPropertyName("count")] int Count);

/// One file of a send of several.
internal sealed record OutgoingFile(
    [property: JsonPropertyName("source_file_path")] string SourceFilePath,
    [property: JsonPropertyName("display_file_name")] string? DisplayFileName,
    [property: JsonPropertyName("as_photo")] bool AsPhoto,
    // A video the chat shows by a frame and plays; null = a photo or a file.
    [property: JsonPropertyName("video")] AttachmentPresentation? Video = null);

/// How the chat shows a file — only what the core checked and accepted (media-messages.md §1).
internal sealed record AttachmentPresentation(
    [property: JsonPropertyName("kind")] string Kind,
    [property: JsonPropertyName("width")] int Width,
    [property: JsonPropertyName("height")] int Height,
    [property: JsonPropertyName("preview_jpeg_b64")] string? PreviewJpegBase64,
    [property: JsonPropertyName("duration_ms")] int? DurationMs = null,
    [property: JsonPropertyName("waveform_b64")] string? WaveformBase64 = null)
{
    public bool IsPhoto => string.Equals(Kind, "photo", StringComparison.Ordinal);

    public bool IsVoice => string.Equals(Kind, "voice", StringComparison.Ordinal);

    public bool IsVideo => string.Equals(Kind, "video", StringComparison.Ordinal);

    /// Drawn in the chat as a picture: a photo, or a video by its frame.
    public bool IsPicture => IsPhoto || IsVideo;

    public bool IsVideoNote => string.Equals(Kind, "video_note", StringComparison.Ordinal);
}

internal sealed record ListMessagesResponse(
    [property: JsonPropertyName("peer_addr")] string PeerKey,
    [property: JsonPropertyName("messages")] IReadOnlyList<ChatMessageRecord> Messages);

internal sealed record ListMessagesPageResponse(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("messages")] IReadOnlyList<ChatMessageRecord> Messages,
    [property: JsonPropertyName("has_older")] bool HasOlder,
    [property: JsonPropertyName("oldest_loaded_created_at_unix_ms")] long? OldestLoadedCreatedAtUnixMs,
    [property: JsonPropertyName("oldest_loaded_message_id")] string? OldestLoadedMessageId);

internal sealed record ChatHeaderContactSummary(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("title")] string Title,
    [property: JsonPropertyName("subtitle")] string Subtitle,
    [property: JsonPropertyName("contact_card")] ContactCardSnapshot? ContactCard);

internal sealed record ChatSessionSummary(
    [property: JsonPropertyName("is_open_lease")] bool IsOpenLease,
    [property: JsonPropertyName("auto_reconnect_paused")] bool AutoReconnectPaused,
    [property: JsonPropertyName("session_state")] string SessionStateValue,
    [property: JsonPropertyName("peer_endpoint")] string? PeerEndpoint,
    [property: JsonPropertyName("local_endpoint")] string? LocalEndpoint,
    [property: JsonPropertyName("last_interaction_at_unix_ms")] long? LastInteractionAtUnixMs,
    [property: JsonPropertyName("last_interaction_kind")] string? LastInteractionKindValue,
    [property: JsonPropertyName("last_confirmed_keepalive_at_unix_ms")] long? LastConfirmedKeepaliveAtUnixMs,
    [property: JsonPropertyName("last_round_trip_ms")] long? LastRoundTripMs,
    [property: JsonPropertyName("peer_device_id")] string? PeerDeviceId = null,
    [property: JsonPropertyName("peer_device_count")] int? PeerDeviceCount = null);

internal sealed record ChatHeaderScreenSnapshot(
    [property: JsonPropertyName("header_summary")] ChatHeaderContactSummary HeaderSummary,
    [property: JsonPropertyName("security_summary")] ChatSecuritySummary SecuritySummary,
    [property: JsonPropertyName("session_summary")] ChatSessionSummary SessionSummary,
    [property: JsonPropertyName("call_summary")] CallSummary? CallSummary);

internal sealed record ChatSecuritySummary(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("contact_id")] string? ContactId,
    [property: JsonPropertyName("remote_account_id")] string? RemoteAccountId,
    [property: JsonPropertyName("remote_device_id")] string? RemoteDeviceId,
    [property: JsonPropertyName("trust_state")] string? TrustState,
    [property: JsonPropertyName("warning")] string Warning,
    [property: JsonPropertyName("has_established_session")] bool HasEstablishedSession,
    [property: JsonPropertyName("has_remote_prekey_bundle")] bool HasRemotePrekeyBundle,
    [property: JsonPropertyName("uses_encrypted_transport")] bool UsesEncryptedTransport,
    [property: JsonPropertyName("session_state")] string? SessionState,
    [property: JsonPropertyName("last_session_update_unix_ms")] long? LastSessionUpdateUnixMs);

internal sealed record MessageSecurityDetails(
    [property: JsonPropertyName("message_id")] string MessageId,
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("contact_id")] string? ContactId,
    [property: JsonPropertyName("remote_account_id")] string? RemoteAccountId,
    [property: JsonPropertyName("remote_device_id")] string? RemoteDeviceId,
    [property: JsonPropertyName("remote_device_label")] string? RemoteDeviceLabel,
    [property: JsonPropertyName("session_address")] string? SessionAddress,
    [property: JsonPropertyName("trust_state")] string? TrustState,
    [property: JsonPropertyName("encryption_state")] string EncryptionState,
    [property: JsonPropertyName("bootstrap_state")] string? BootstrapState,
    [property: JsonPropertyName("payload_kind")] string? PayloadKind,
    [property: JsonPropertyName("has_encrypted_payload")] bool HasEncryptedPayload);

internal sealed record DialogMessageRefreshSummary(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("message_count")] int MessageCount,
    [property: JsonPropertyName("latest_message_id")] string? LatestMessageId,
    [property: JsonPropertyName("last_message_updated_at_unix_ms")] long? LastMessageUpdatedAtUnixMs,
    [property: JsonPropertyName("last_attachment_updated_at_unix_ms")] long? LastAttachmentUpdatedAtUnixMs,
    [property: JsonPropertyName("last_attachment_message_id")] string? LastAttachmentMessageId,
    [property: JsonPropertyName("last_security_projection_updated_at_unix_ms")] long? LastSecurityProjectionUpdatedAtUnixMs,
    [property: JsonPropertyName("last_security_projection_message_id")] string? LastSecurityProjectionMessageId);

internal sealed record DialogDeltaCursor(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("message_count")] int MessageCount,
    [property: JsonPropertyName("latest_message_id")] string? LatestMessageId,
    [property: JsonPropertyName("last_message_updated_at_unix_ms")] long? LastMessageUpdatedAtUnixMs,
    [property: JsonPropertyName("last_attachment_updated_at_unix_ms")] long? LastAttachmentUpdatedAtUnixMs,
    [property: JsonPropertyName("last_attachment_message_id")] string? LastAttachmentMessageId,
    [property: JsonPropertyName("last_security_projection_updated_at_unix_ms")] long? LastSecurityProjectionUpdatedAtUnixMs,
    [property: JsonPropertyName("last_security_projection_message_id")] string? LastSecurityProjectionMessageId)
{
    public static DialogDeltaCursor FromRefreshSummary(DialogMessageRefreshSummary summary)
        => new(
            summary.DialogKey,
            summary.MessageCount,
            summary.LatestMessageId,
            summary.LastMessageUpdatedAtUnixMs,
            summary.LastAttachmentUpdatedAtUnixMs,
            summary.LastAttachmentMessageId,
            summary.LastSecurityProjectionUpdatedAtUnixMs,
            summary.LastSecurityProjectionMessageId);
}

internal sealed record DialogDeltaSnapshot(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("changed_messages")] IReadOnlyList<ChatMessageRecord> ChangedMessages,
    [property: JsonPropertyName("changed_security_details")] IReadOnlyList<MessageSecurityDetails> ChangedSecurityDetails,
    [property: JsonPropertyName("cursor")] DialogDeltaCursor Cursor,
    [property: JsonPropertyName("requires_full_reload")] bool RequiresFullReload);

internal sealed record ChatThreadListRefreshSummary(
    [property: JsonPropertyName("thread_count")] int ThreadCount,
    [property: JsonPropertyName("last_contact_updated_at_unix_ms")] long? LastContactUpdatedAtUnixMs,
    [property: JsonPropertyName("last_dialog_link_updated_at_unix_ms")] long? LastDialogLinkUpdatedAtUnixMs,
    [property: JsonPropertyName("last_public_profile_updated_at_unix_ms")] long? LastPublicProfileUpdatedAtUnixMs,
    [property: JsonPropertyName("last_message_updated_at_unix_ms")] long? LastMessageUpdatedAtUnixMs,
    [property: JsonPropertyName("last_attachment_updated_at_unix_ms")] long? LastAttachmentUpdatedAtUnixMs,
    [property: JsonPropertyName("last_read_mark_updated_at_unix_ms")] long? LastReadMarkUpdatedAtUnixMs);

internal sealed record ContactsRefreshSummary(
    [property: JsonPropertyName("contact_count")] int ContactCount,
    [property: JsonPropertyName("last_contact_updated_at_unix_ms")] long? LastContactUpdatedAtUnixMs,
    [property: JsonPropertyName("last_public_profile_updated_at_unix_ms")] long? LastPublicProfileUpdatedAtUnixMs,
    [property: JsonPropertyName("last_presence_updated_at_unix_ms")] long? LastPresenceUpdatedAtUnixMs,
    [property: JsonPropertyName("last_verification_updated_at_unix_ms")] long? LastVerificationUpdatedAtUnixMs,
    [property: JsonPropertyName("last_identity_observation_updated_at_unix_ms")] long? LastIdentityObservationUpdatedAtUnixMs,
    [property: JsonPropertyName("last_contact_devices_updated_at_unix_ms")] long? LastContactDevicesUpdatedAtUnixMs);

internal sealed record ContactChatTarget(
    [property: JsonPropertyName("contact_id")] string ContactId,
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("title")] string Title);

internal sealed partial class RustBridge
{
    internal sealed record ChatClearRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("for_both")] bool ForBoth,
        [property: JsonPropertyName("up_to_unix_ms")] long? UpToUnixMs);

    internal sealed record ChatFilesRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("up_to_unix_ms")] long? UpToUnixMs,
        [property: JsonPropertyName("at_least_bytes")] long? AtLeastBytes,
        // Only this message's file.
        [property: JsonPropertyName("message_id")] string? MessageId = null);

    internal sealed record MessageDeleteRequest(
        [property: JsonPropertyName("message_id")] string MessageId,
        [property: JsonPropertyName("for_everyone")] bool ForEveryone);

    internal sealed record MessagePinRequest(
        [property: JsonPropertyName("message_id")] string MessageId,
        [property: JsonPropertyName("pinned")] bool Pinned);

    internal sealed record MessageActionsRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey);

    internal sealed record MessageReactRequest(
        [property: JsonPropertyName("message_id")] string MessageId,
        [property: JsonPropertyName("emoji")] string Emoji);

    internal sealed record SendTextRequest(
        [property: JsonPropertyName("peer_addr")] string PeerAddr,
        [property: JsonPropertyName("body")] string Body,
        [property: JsonPropertyName("reply_to")] string? ReplyTo = null);

    internal sealed record SendAttachmentRequest(
        [property: JsonPropertyName("peer_addr")] string PeerAddr,
        [property: JsonPropertyName("body")] string Body,
        [property: JsonPropertyName("source_file_path")] string SourceFilePath,
        [property: JsonPropertyName("display_file_name")] string? DisplayFileName,
        [property: JsonPropertyName("media_protection_mode")] string MediaProtectionMode,
        [property: JsonPropertyName("as_photo")] bool AsPhoto,
        [property: JsonPropertyName("reply_to")] string? ReplyTo = null,
        [property: JsonPropertyName("as_voice")] bool AsVoice = false,
        [property: JsonPropertyName("as_video_note")] bool AsVideoNote = false);

    /// What became of a send of several files: the places of those that went, and the one it stopped at.
    internal sealed record SendAttachmentsOutcome(
        [property: JsonPropertyName("sent")] List<int> Sent,
        [property: JsonPropertyName("stopped")] SendAttachmentsStop? Stopped = null)
    {
        internal List<string> PathsOf(IReadOnlyList<OutgoingFile> files) => Sent.Select(index => files[index].SourceFilePath).ToList();

        /// What the person reads when not all went; null — all did.
        internal string? Partly(IReadOnlyList<OutgoingFile> files, string operation)
        {
            if (Stopped is not { } stop)
            {
                return null;
            }

            OutgoingFile failed = files[stop.File];
            string name = failed.DisplayFileName ?? System.IO.Path.GetFileName(failed.SourceFilePath);
            return Loc.F("Отправлено {0} из {1}. «{2}» не отправился: {3}", Sent.Count, files.Count, name, MapRustErrorToRussian(stop.Reason, operation));
        }
    }

    internal sealed record SendAttachmentsStop(
        [property: JsonPropertyName("file")] int File,
        [property: JsonPropertyName("reason")] RustError Reason);

    internal sealed record SendAttachmentsRequest(
        [property: JsonPropertyName("peer_addr")] string PeerAddr,
        [property: JsonPropertyName("body")] string Body,
        [property: JsonPropertyName("files")] List<OutgoingFile> Files,
        [property: JsonPropertyName("media_protection_mode")] string MediaProtectionMode,
        [property: JsonPropertyName("reply_to")] string? ReplyTo = null);

    internal sealed record AttachmentDownloadRequest(
        [property: JsonPropertyName("message_id")] string MessageId,
        [property: JsonPropertyName("save_path")] string SavePath);

    internal sealed record ListMessagesRequest([property: JsonPropertyName("peer_addr")] string PeerAddr);

    internal sealed record ListMessagesPageRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("before_created_at_unix_ms")] long? BeforeCreatedAtUnixMs,
        [property: JsonPropertyName("before_message_id")] string? BeforeMessageId,
        [property: JsonPropertyName("limit")] int Limit);

    internal sealed record DialogKeyRequest([property: JsonPropertyName("dialog_key")] string DialogKey);

    internal sealed record DialogDeltaRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("cursor")] DialogDeltaCursor Cursor);

    internal sealed record MessageIdRequest([property: JsonPropertyName("message_id")] string MessageId);

    internal sealed record MessageIdBatchRequest(
        [property: JsonPropertyName("message_ids")] IReadOnlyList<string> MessageIds);

    internal sealed record QuickAddContactFromDialogRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("petname")] string Petname,
        [property: JsonPropertyName("public_display_name")] string? PublicDisplayName);

    internal sealed record AttachDialogToContactRequest(
        [property: JsonPropertyName("contact_id")] string ContactId,
        [property: JsonPropertyName("dialog_key")] string DialogKey);

    internal sealed record ChatThreadProjection(
        [property: JsonPropertyName("contact")] ContactSnapshot Contact,
        [property: JsonPropertyName("last_message")] ChatMessageRecord? LastMessage,
        [property: JsonPropertyName("unread_count")] int UnreadCount = 0,
        [property: JsonPropertyName("muted")] bool Muted = false);
}
