fn transport_snapshot_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).map(|handle| handle.inner.transport_snapshot()))
}

fn transport_discovery_refresh_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(
        require_handle(handle)
            .and_then(|handle| handle.inner.transport_discovery_refresh_snapshot()),
    )
}

fn chat_send_text_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: SendTextRequest = parse_json_request(request_json, "send_text request")?;
        require_handle(handle)?
            .inner
            .send_text_answering(request.dialog_key, request.body, request.reply_to.as_deref())
    })();

    to_result_payload(result)
}

fn message_delete_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MessageDeleteRequest = parse_json_request(request_json, "message_delete request")?;
        require_handle(handle)?.inner.delete_message(&request.message_id, request.for_everyone)
    })();

    to_result_payload(result)
}

fn chat_clear_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ChatClearRequest = parse_json_request(request_json, "chat_clear request")?;
        require_handle(handle)?.inner.clear_chat_history(&request.dialog_key, request.up_to_unix_ms, request.for_both)
    })();

    to_result_payload(result)
}

fn chat_files_summary_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ChatFilesRequest = parse_json_request(request_json, "chat_files_summary request")?;
        let app = &require_handle(handle)?.inner;
        match &request.message_id {
            Some(message_id) => app.kept_file_summary(message_id),
            None => app.chat_files_summary(&request.dialog_key, request.filter()),
        }
    })();

    to_result_payload(result)
}

fn chat_files_delete_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ChatFilesRequest = parse_json_request(request_json, "chat_files_delete request")?;
        let app = &require_handle(handle)?.inner;
        match &request.message_id {
            Some(message_id) => app.delete_kept_file(message_id),
            None => app.delete_chat_files(&request.dialog_key, request.filter()),
        }
    })();

    to_result_payload(result)
}

fn storage_overview_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    let result = (|| -> OmniResult<_> { require_handle(handle)?.inner.storage_overview() })();

    to_result_payload(result)
}

fn storage_retention_preview_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let change: omni_types::RetentionChangeV1 = parse_json_request(request_json, "storage_retention_preview request")?;
        require_handle(handle)?.inner.preview_retention(&change)
    })();

    to_result_payload(result)
}

fn storage_retention_set_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let change: omni_types::RetentionChangeV1 = parse_json_request(request_json, "storage_retention_set request")?;
        require_handle(handle)?.inner.set_retention(&change)
    })();

    to_result_payload(result)
}

fn message_pin_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MessagePinRequest = parse_json_request(request_json, "message_pin request")?;
        require_handle(handle)?.inner.pin_message(&request.message_id, request.pinned)
    })();

    to_result_payload(result)
}

fn message_actions_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MessageActionsRequest = parse_json_request(request_json, "message_actions request")?;
        require_handle(handle)?.inner.message_actions(&request.dialog_key)
    })();

    to_result_payload(result)
}

fn message_react_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MessageReactRequest = parse_json_request(request_json, "message_react request")?;
        require_handle(handle)?.inner.react_to_message(&request.message_id, &request.emoji)
    })();

    to_result_payload(result)
}

fn chat_send_attachments_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: omni_types::SendAttachmentsRequest =
            parse_json_request(request_json, "send_attachments request")?;
        require_handle(handle)?.inner.send_attachments(request)
    })();

    to_result_payload(result)
}

fn chat_send_attachment_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: SendAttachmentRequest =
            parse_json_request(request_json, "send_attachment request")?;
        require_handle(handle)?.inner.send_attachment_request(request)
    })();

    to_result_payload(result)
}

fn chat_request_attachment_download_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: AttachmentDownloadRequest =
            parse_json_request(request_json, "request_attachment_download request")?;
        // A copy of a file already here may be gigabytes: it is made without the app.
        let download = require_handle(handle)?
            .inner
            .begin_attachment_download(request.message_id, request.save_path)?;
        download.finish()
    })();

    to_result_payload(result)
}

fn chat_control_attachment_download_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
    operation: &str,
    apply: impl FnOnce(&OmniApp, String) -> OmniResult<omni_types::ChatMessageRecord>,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        let result = (|| {
            let request: MessageIdRequest = parse_json_request(request_json, operation)?;
            apply(&require_handle(handle)?.inner, request.message_id)
        })();
        to_result_payload(result)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

fn chat_revoke_attachment_access_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MessageIdRequest =
            parse_json_request(request_json, "revoke_attachment_access request")?;
        require_handle(handle)?
            .inner
            .revoke_attachment_access(request.message_id)
    })();

    to_result_payload(result)
}

fn chat_list_messages_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ListMessagesRequest =
            parse_json_request(request_json, "list_messages request")?;
        require_handle(handle)?
            .inner
            .list_messages(request.dialog_key)
    })();

    to_result_payload(result)
}

fn chat_list_messages_page_impl(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ListMessagesPageRequest =
            parse_json_request(request_json, "list_messages_page request")?;
        require_handle(handle)?.inner.list_messages_page(request)
    })();

    to_result_payload(result)
}

fn queue_snapshot_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(
        require_handle(handle).and_then(|handle| handle.inner.outbound_queue_snapshot()),
    )
}

fn queue_diagnostics_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).and_then(|handle| handle.inner.queue_diagnostics()))
}

fn media_read_file_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MediaFileRequest = parse_json_request(request_json, "media_read_file request")?;
        require_handle(handle)?.inner.read_media_file(request.path)
    })();

    to_result_payload(result)
}

fn voice_stage_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: VoiceStageRequest = parse_json_request(request_json, "voice_stage request")?;
        require_handle(handle)?.inner.stage_voice_recording(&request.packets_b64, &request.waveform_b64)
    })();

    to_result_payload(result)
}

fn video_note_stage_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: VideoNoteStageRequest = parse_json_request(request_json, "video_note_stage request")?;
        require_handle(handle)?.inner.stage_video_note_recording(&request.video_b64, &request.preview_b64)
    })();

    to_result_payload(result)
}

fn voice_read_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MediaFileRequest = parse_json_request(request_json, "voice_read request")?;
        require_handle(handle)?.inner.read_voice_file(request.path)
    })();

    to_result_payload(result)
}

fn media_open_copy_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: MediaFileRequest = parse_json_request(request_json, "media_open_copy request")?;
        let files = require_handle(handle)?.inner.profile_files("open_media_file_copy")?;
        files.open_media_file_copy(request.path, request.file_name)
    })();

    to_result_payload(result)
}
