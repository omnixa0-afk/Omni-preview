using System.Collections.Generic;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

internal sealed record CallParticipantSummary(
    [property: JsonPropertyName("participant_id")] string ParticipantId,
    [property: JsonPropertyName("account_id")] string AccountId,
    [property: JsonPropertyName("device_id")] string DeviceId,
    [property: JsonPropertyName("display_name")] string? DisplayName,
    [property: JsonPropertyName("is_local")] bool IsLocal,
    [property: JsonPropertyName("is_muted")] bool IsMuted);

internal sealed record CallHistoryEvent(
    [property: JsonPropertyName("call_id")] string CallId,
    [property: JsonPropertyName("direction")] string Direction,
    [property: JsonPropertyName("outcome")] string Outcome,
    [property: JsonPropertyName("decline_reason")] string? DeclineReason,
    [property: JsonPropertyName("participants")] IReadOnlyList<CallParticipantSummary> Participants,
    [property: JsonPropertyName("started_at_unix_ms")] long StartedAtUnixMs,
    [property: JsonPropertyName("connected_at_unix_ms")] long? ConnectedAtUnixMs,
    [property: JsonPropertyName("ended_at_unix_ms")] long? EndedAtUnixMs,
    [property: JsonPropertyName("duration_seconds")] uint? DurationSeconds,
    [property: JsonPropertyName("remote_control")] bool RemoteControl = false);

/// The remote-control side of a call (docs/decisions/remote-access-for-contacts.md). Role:
/// "controller" (we control the peer) or "owner" (the peer controls us). Phase: "awaiting_owner",
/// "approved", "refused".
internal sealed record RemoteControlSession(
    [property: JsonPropertyName("role")] string Role,
    [property: JsonPropertyName("phase")] string Phase,
    [property: JsonPropertyName("answer_deadline_unix_ms")] long? AnswerDeadlineUnixMs,
    [property: JsonPropertyName("level")] string Level = "limited")
{
    /// The owner raised this contact to full access (docs/decisions/remote-control-v2.md §1).
    public bool IsFull => Level == "full";
    public bool IsOwner => Role == "owner";
    public bool IsController => Role == "controller";
    public bool IsApproved => Phase == "approved";
    public bool IsAwaitingOwner => Phase == "awaiting_owner";
}

internal sealed record CallSummary(
    [property: JsonPropertyName("call_id")] string CallId,
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("contact_id")] string? ContactId,
    [property: JsonPropertyName("direction")] string Direction,
    [property: JsonPropertyName("state")] string State,
    [property: JsonPropertyName("outcome")] string? Outcome,
    [property: JsonPropertyName("decline_reason")] string? DeclineReason,
    [property: JsonPropertyName("participants")] IReadOnlyList<CallParticipantSummary> Participants,
    [property: JsonPropertyName("local_mic_muted")] bool LocalMicMuted,
    [property: JsonPropertyName("network_quality")] string? NetworkQuality,
    [property: JsonPropertyName("started_at_unix_ms")] long StartedAtUnixMs,
    [property: JsonPropertyName("ringing_started_at_unix_ms")] long? RingingStartedAtUnixMs,
    [property: JsonPropertyName("connected_at_unix_ms")] long? ConnectedAtUnixMs,
    [property: JsonPropertyName("ended_at_unix_ms")] long? EndedAtUnixMs,
    [property: JsonPropertyName("reconnect_deadline_unix_ms")] long? ReconnectDeadlineUnixMs,
    [property: JsonPropertyName("updated_at_unix_ms")] long UpdatedAtUnixMs,
    [property: JsonPropertyName("remote_control")] RemoteControlSession? RemoteControl = null);

internal sealed record CallInboxSnapshot(
    [property: JsonPropertyName("current_call")] CallSummary? CurrentCall,
    [property: JsonPropertyName("incoming_calls")] IReadOnlyList<CallSummary> IncomingCalls,
    [property: JsonPropertyName("updated_at_unix_ms")] long UpdatedAtUnixMs);

/// <summary>One direction of a call: codec and format of its own (docs/decisions/per-direction-video-format.md).</summary>
internal sealed record RealtimeVideoStream(
    [property: JsonPropertyName("sender_capabilities_id")] string SenderCapabilitiesId,
    [property: JsonPropertyName("codec")] string Codec,
    [property: JsonPropertyName("payload_type")] byte PayloadType,
    [property: JsonPropertyName("width")] uint Width,
    [property: JsonPropertyName("height")] uint Height,
    [property: JsonPropertyName("fps")] uint Fps,
    [property: JsonPropertyName("target_bitrate_bps")] uint TargetBitrateBps,
    [property: JsonPropertyName("reason")] string? Reason);

internal sealed record RealtimeVideoSelection(
    [property: JsonPropertyName("streams")] IReadOnlyList<RealtimeVideoStream> Streams,
    [property: JsonPropertyName("capture_pixel_format")] string CapturePixelFormat,
    [property: JsonPropertyName("rtcp_feedback_enabled")] bool RtcpFeedbackEnabled);

/// <summary>
/// The agreed media session. A null <c>Video</c> is an ordinary working call — audio
/// both ways, no video — not a failure; the snapshot's Diagnostic says why video is
/// off. The selection existing at all is the signal to bring the audio pipeline up.
/// </summary>
internal sealed record RealtimeMediaSelection(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("session_id")] string SessionId,
    [property: JsonPropertyName("max_datagram_bytes")] uint MaxDatagramBytes,
    [property: JsonPropertyName("video")] RealtimeVideoSelection? Video,
    [property: JsonPropertyName("selected_at_unix_ms")] long SelectedAtUnixMs)
{
    /// <summary>What THIS side sends (filled from the snapshot, <see cref="RealtimeMediaNegotiationSnapshot.LocalSelection"/>).</summary>
    [JsonIgnore]
    internal RealtimeVideoStream? SendStream { get; init; }

    /// <summary>What THIS side receives.</summary>
    [JsonIgnore]
    internal RealtimeVideoStream? ReceiveStream { get; init; }
}

internal sealed record RealtimeMediaNegotiationSnapshot(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("status")] string Status,
    [property: JsonPropertyName("remote_capabilities")] System.Text.Json.JsonElement? RemoteCapabilities,
    [property: JsonPropertyName("selected")] RealtimeMediaSelection? Selected,
    [property: JsonPropertyName("diagnostic")] string? Diagnostic,
    [property: JsonPropertyName("updated_at_unix_ms")] long UpdatedAtUnixMs,
    [property: JsonPropertyName("send_video")] RealtimeVideoStream? SendVideo = null,
    [property: JsonPropertyName("receive_video")] RealtimeVideoStream? ReceiveVideo = null)
{
    /// <summary>The selection with this side's two directions attached — what the media service runs.</summary>
    internal RealtimeMediaSelection? LocalSelection =>
        Selected is null ? null : Selected with { SendStream = SendVideo, ReceiveStream = ReceiveVideo };
}

internal sealed partial class RustBridge
{
    internal sealed record CallIdRequest([property: JsonPropertyName("call_id")] string CallId);

    internal sealed record DeclineCallRequest(
        [property: JsonPropertyName("call_id")] string CallId,
        [property: JsonPropertyName("reason")] string Reason);

    internal sealed record SetLocalMicMutedRequest(
        [property: JsonPropertyName("call_id")] string CallId,
        [property: JsonPropertyName("is_muted")] bool IsMuted);

    internal sealed record RealtimeMediaDialogRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey);
}
