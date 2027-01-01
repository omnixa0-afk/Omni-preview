using System;
using System.Collections.Generic;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

// Remote screen control (docs/decisions/remote-screen-control.md). The core decides who may control
// and verifies every batch; the shell grants, captures the viewer's input and injects the sharer's.
internal sealed partial class RustBridge
{
    public void SetCallScreenControl(string callId, bool granted)
    {
        const string operation = "calls_set_screen_control";
        string payload = CallRaw(
            () => NativeMethods.omni_calls_set_screen_control(
                handle,
                JsonSerializer.Serialize(
                    new SetCallScreenControlRequest(callId, granted),
                    OmniJsonSerializerContext.Default.SetCallScreenControlRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// While we grant control: tell the controller what stands in the way ("locked", "owner_active")
    /// or that input lands again ("ready"). Does not change the grant.
    public void ReportCallScreenControlState(string callId, string sharerState)
    {
        const string operation = "calls_report_screen_control_state";
        string payload = CallRaw(
            () => NativeMethods.omni_calls_set_screen_control(
                handle,
                JsonSerializer.Serialize(
                    new SetCallScreenControlRequest(callId, true, sharerState),
                    OmniJsonSerializerContext.Default.SetCallScreenControlRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    public CallScreenControlState GetCallScreenControlState()
        => CallJson(
            () => NativeMethods.omni_calls_get_screen_control_state(handle),
            OmniJsonSerializerContext.Default.CallScreenControlState,
            "calls_get_screen_control_state");

    /// Nobody when `everyone` is false and `members` is empty.
    public void SetGroupCallScreenControl(string groupId, bool everyone, IReadOnlyList<string> members)
    {
        const string operation = "groups_set_call_screen_control";
        string payload = CallRaw(
            () => NativeMethods.omni_groups_set_call_screen_control(
                handle,
                JsonSerializer.Serialize(
                    new SetGroupCallScreenControlRequest(groupId, everyone, members),
                    OmniJsonSerializerContext.Default.SetGroupCallScreenControlRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// Our input to the screen we control; also the keep-alive (no events). `sharer` only in a group.
    public void SendScreenControl(string dialogKey, string? sharer, (ushort X, ushort Y)? pointer, IReadOnlyList<ScreenInputEventDto> events)
    {
        const string operation = "screen_control_send";
        string payload = CallRaw(
            () => NativeMethods.omni_screen_control_send(
                handle,
                JsonSerializer.Serialize(
                    new ScreenControlSendRequest(
                        dialogKey,
                        sharer,
                        pointer is { } p ? new[] { p.X, p.Y } : null,
                        events),
                    OmniJsonSerializerContext.Default.ScreenControlSendRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// Install the injector the core hands verified input to (`sink(context, json, len)`, called on
    /// the mesh pump thread). Zero removes it.
    public void SetScreenControlSink(IntPtr sink, IntPtr context)
    {
        lock (syncRoot)
        {
            EnsureInitialized();
            IntPtr error = NativeMethods.omni_screen_control_set_sink(handle, sink, context);
            if (error != IntPtr.Zero)
            {
                throw new InvalidOperationException(NativeErrorReader.ReadAndFree(error));
            }
        }
    }

    /// Controller: install the receiver of the sharer's cursor (`sink(context, json, len)`, called on
    /// the mesh pump thread; docs/decisions/remote-cursor.md). Zero removes it.
    public void SetScreenCursorSink(IntPtr sink, IntPtr context)
    {
        lock (syncRoot)
        {
            EnsureInitialized();
            IntPtr error = NativeMethods.omni_screen_control_set_cursor_sink(handle, sink, context);
            if (error != IntPtr.Zero)
            {
                throw new InvalidOperationException(NativeErrorReader.ReadAndFree(error));
            }
        }
    }

    /// Sharer, while the peer controls our screen: the cursor's shape changed.
    public void SendScreenCursorShape(byte[] bgra, int width, int height, int hotspotX, int hotspotY)
    {
        const string operation = "screen_control_cursor_shape";
        string payload = CallRaw(
            () => NativeMethods.omni_screen_control_cursor_shape(handle, bgra, width, height, hotspotX, hotspotY),
            operation);
        ThrowIfRustError(payload, operation);
    }

    /// Sharer, while the peer controls our screen: where the cursor is (0..65535 across the monitor).
    public void SendScreenCursorPosition(ushort x, ushort y, bool inside)
    {
        lock (syncRoot)
        {
            EnsureInitialized();
            NativeMethods.omni_screen_control_cursor_position(handle, x, y, inside);
        }
    }

    /// Our clipboard holds text during the session: a short one goes whole, a longer one is offered.
    /// Returns the change's number.
    public ulong SendCallClipboardText(string text)
        => SendCallClipboard(new SendCallClipboardRequest(text, null, null));

    /// Files and folders were copied (or, with `dropAt`, dropped on the shared screen): offered.
    public ulong SendCallClipboardFiles(IReadOnlyList<string> paths, ushort[]? dropAt = null)
        => SendCallClipboard(new SendCallClipboardRequest(null, paths, dropAt), walksFolders: true);

    /// Files go by CallJsonLong: the core walks the folders without its serializer, and our lock
    /// must not hold the window meanwhile either.
    private ulong SendCallClipboard(SendCallClipboardRequest request, bool walksFolders = false)
        => walksFolders
            ? CallJsonLong(
                () => NativeMethods.omni_calls_send_clipboard(
                    handle,
                    JsonSerializer.Serialize(request, OmniJsonSerializerContext.Default.SendCallClipboardRequest)),
                OmniJsonSerializerContext.Default.UInt64,
                "calls_send_clipboard")
            : CallJson(
            () => NativeMethods.omni_calls_send_clipboard(
                handle,
                JsonSerializer.Serialize(request, OmniJsonSerializerContext.Default.SendCallClipboardRequest)),
            OmniJsonSerializerContext.Default.UInt64,
            "calls_send_clipboard");

    /// Our clipboard holds a picture (PNG): offered. Returns the change's number.
    public ulong SendCallClipboardPng(byte[] png)
        => CallJson(
            () => NativeMethods.omni_calls_send_clipboard_png(handle, png),
            OmniJsonSerializerContext.Default.UInt64,
            "calls_send_clipboard_png");

    /// The peer's newest change, or null; it stays until confirmed.
    public CallClipboardIncoming? TakeCallClipboard()
        => CallOptionalJson(
            () => NativeMethods.omni_calls_take_clipboard(handle),
            OmniJsonSerializerContext.Default.CallClipboardIncoming,
            "calls_take_clipboard");

    public void ConfirmCallClipboard(ulong seq)
    {
        const string operation = "calls_confirm_clipboard";
        string payload = CallRaw(
            () => NativeMethods.omni_calls_confirm_clipboard(
                handle,
                JsonSerializer.Serialize(new ConfirmCallClipboardRequest(seq), OmniJsonSerializerContext.Default.ConfirmCallClipboardRequest)),
            operation);
        ThrowIfRustError(payload, operation);
    }

    public CallClipboardState GetCallClipboardState()
        => CallJson(
            () => NativeMethods.omni_calls_get_clipboard_state(handle),
            OmniJsonSerializerContext.Default.CallClipboardState,
            "calls_get_clipboard_state");

    /// The listing of the peer's files offer (paths relative, `/`-separated, checked safe by the core).
    public IReadOnlyList<CallClipboardFile> GetCallClipboardListing(string offerId)
        => CallJsonLong(
            () => NativeMethods.omni_calls_clipboard_listing(
                handle,
                JsonSerializer.Serialize(new CallClipboardOfferRequest(offerId), OmniJsonSerializerContext.Default.CallClipboardOfferRequest)),
            OmniJsonSerializerContext.Default.CallClipboardFileArray,
            "calls_clipboard_listing");

    /// Start reading item `index` of the peer's offer from `offset` (the core reads ahead).
    public CallClipboardOpenedItem OpenCallClipboardItem(string offerId, uint index, ulong offset = 0)
        => CallJsonLong(
            () => NativeMethods.omni_calls_clipboard_open(
                handle,
                JsonSerializer.Serialize(new CallClipboardOfferRequest(offerId, index, offset), OmniJsonSerializerContext.Default.CallClipboardOfferRequest)),
            OmniJsonSerializerContext.Default.CallClipboardOpenedItem,
            "calls_clipboard_open");

    /// Bytes of an open item into `buffer`: the count, 0 at its end, -1 on an error. Any thread;
    /// waits only for the next piece.
    public long ReadCallClipboardItem(ulong reader, Span<byte> buffer)
        => NativeMethods.omni_calls_clipboard_read(handle, reader, buffer);

    public void CloseCallClipboardItem(ulong reader)
        => NativeMethods.omni_calls_clipboard_close(handle, reader);

    /// Take the peer's dropped files into `folder`: the top-level paths written. This, the listing and
    /// the open wait on the network and the disk, so they go by CallJsonLong: neither our lock nor
    /// the core's serializer is held meanwhile (a 46 s take froze the window, stand 2026-12-10).
    public IReadOnlyList<string> ReceiveCallClipboardFiles(string offerId, string folder)
        => CallJsonLong(
            () => NativeMethods.omni_calls_clipboard_receive_files(
                handle,
                JsonSerializer.Serialize(new CallClipboardOfferRequest(offerId, Folder: folder), OmniJsonSerializerContext.Default.CallClipboardOfferRequest)),
            OmniJsonSerializerContext.Default.StringArray,
            "calls_clipboard_receive_files");

    internal sealed record SendCallClipboardRequest(
        [property: JsonPropertyName("text"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Text,
        [property: JsonPropertyName("paths"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] IReadOnlyList<string>? Paths,
        [property: JsonPropertyName("drop_at"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] ushort[]? DropAt);

    internal sealed record ConfirmCallClipboardRequest([property: JsonPropertyName("seq")] ulong Seq);

    internal sealed record CallClipboardOfferRequest(
        [property: JsonPropertyName("offer_id")] string OfferId,
        [property: JsonPropertyName("index")] uint Index = 0,
        [property: JsonPropertyName("offset")] ulong Offset = 0,
        [property: JsonPropertyName("folder"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Folder = null);

    // --- request DTOs (match omni-ffi requests_calls.rs) ---
    internal sealed record SetCallScreenControlRequest(
        [property: JsonPropertyName("call_id")] string CallId,
        [property: JsonPropertyName("granted")] bool Granted,
        [property: JsonPropertyName("sharer_state"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? SharerState = null);

    internal sealed record SetGroupCallScreenControlRequest(
        [property: JsonPropertyName("group_id")] string GroupId,
        [property: JsonPropertyName("everyone")] bool Everyone,
        [property: JsonPropertyName("members")] IReadOnlyList<string> Members);

    internal sealed record ScreenControlSendRequest(
        [property: JsonPropertyName("dialog_key")] string DialogKey,
        [property: JsonPropertyName("sharer"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Sharer,
        [property: JsonPropertyName("pointer"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] ushort[]? Pointer,
        [property: JsonPropertyName("events")] IReadOnlyList<ScreenInputEventDto> Events);
}

/// One input event, the core's `ScreenInputEvent`: `kind` is "button" (button, down), "wheel"
/// (dx, dy in WHEEL_DELTA units) or "key" (vk, scan, extended, down).
internal sealed record ScreenInputEventDto(
    [property: JsonPropertyName("kind")] string Kind,
    [property: JsonPropertyName("button"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Button = null,
    [property: JsonPropertyName("down"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] bool? Down = null,
    [property: JsonPropertyName("dx"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] short? Dx = null,
    [property: JsonPropertyName("dy"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] short? Dy = null,
    [property: JsonPropertyName("vk"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] ushort? Vk = null,
    [property: JsonPropertyName("scan"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] ushort? Scan = null,
    [property: JsonPropertyName("extended"), JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] bool? Extended = null)
{
    public static ScreenInputEventDto ButtonEvent(string button, bool down) => new("button", Button: button, Down: down);

    public static ScreenInputEventDto WheelEvent(short dx, short dy) => new("wheel", Dx: dx, Dy: dy);

    public static ScreenInputEventDto KeyEvent(ushort vk, ushort scan, bool extended, bool down)
        => new("key", Down: down, Vk: vk, Scan: scan, Extended: extended);
}

/// A batch the core verified (omni-app `ScreenControlDelivery`).
internal sealed record ScreenControlDelivery(
    [property: JsonPropertyName("dialog_key")] string DialogKey,
    [property: JsonPropertyName("viewer")] string Viewer,
    [property: JsonPropertyName("pointer")] ushort[]? Pointer,
    [property: JsonPropertyName("events")] IReadOnlyList<ScreenInputEventDto> Events,
    [property: JsonPropertyName("release")] bool Release);

/// Screen control in the current 1:1 call.
internal sealed record CallScreenControlState(
    [property: JsonPropertyName("i_grant")] bool IGrant,
    [property: JsonPropertyName("peer_grants_me")] bool PeerGrantsMe,
    // What the sharer said about its side: "ready", "locked", "owner_active" (null: nothing said).
    [property: JsonPropertyName("peer_state")] string? PeerState = null,
    // We took the peer's grant up (or asked for the session): the clipboard is shared.
    [property: JsonPropertyName("i_control")] bool IControl = false);

/// A change from the peer (omni-app `CallClipboardIncoming`): `content` "text", "png" or "files"; a
/// short text whole in `Text`, anything else an offer to read by `OfferId`. `DropAt`: files dropped
/// at this point of the shared screen (0..65535 each way) rather than copied.
internal sealed record CallClipboardIncoming(
    [property: JsonPropertyName("seq")] ulong Seq,
    [property: JsonPropertyName("content")] string Content,
    [property: JsonPropertyName("text")] string? Text,
    [property: JsonPropertyName("offer_id")] string? OfferId,
    [property: JsonPropertyName("size")] ulong Size,
    [property: JsonPropertyName("entries")] uint Entries,
    [property: JsonPropertyName("drop_at")] ushort[]? DropAt);

/// One entry of the peer's files offer (omni-types `CallClipboardFileV1`).
internal sealed record CallClipboardFile(
    [property: JsonPropertyName("path")] string Path,
    [property: JsonPropertyName("size")] ulong Size,
    [property: JsonPropertyName("is_dir")] bool IsDir);

internal sealed record CallClipboardOpenedItem(
    [property: JsonPropertyName("reader")] ulong Reader,
    [property: JsonPropertyName("size")] ulong Size);

/// The shared clipboard of the current call (omni-app `CallClipboardState`).
internal sealed record CallClipboardState(
    [property: JsonPropertyName("ready_seq")] ulong ReadySeq,
    [property: JsonPropertyName("sent_seq")] ulong SentSeq,
    [property: JsonPropertyName("acked_seq")] ulong AckedSeq,
    [property: JsonPropertyName("sending")] CallClipboardSending? Sending = null);

/// How far the peer has read our files offer `Seq` (omni-app `CallClipboardSending`).
internal sealed record CallClipboardSending(
    [property: JsonPropertyName("seq")] ulong Seq,
    [property: JsonPropertyName("files_done")] uint FilesDone,
    [property: JsonPropertyName("files_total")] uint FilesTotal,
    [property: JsonPropertyName("bytes_done")] ulong BytesDone,
    [property: JsonPropertyName("bytes_total")] ulong BytesTotal);

/// Who may control a shared group screen (omni-protocol `ScreenControlGrantV1`).
internal sealed record ScreenControlGrant(
    [property: JsonPropertyName("everyone")] bool Everyone,
    [property: JsonPropertyName("members")] IReadOnlyList<string>? Members);
