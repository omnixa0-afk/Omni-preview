#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn omni_android_download(handle: *mut OmniAppHandle, json: *const c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        to_result_payload((|| -> OmniResult<_> {
            let request: MessageIdRequest = parse_json_request(json, "download")?;
            require_handle(handle)?.inner.download_document(request.message_id)
        })())
    })).unwrap_or(std::ptr::null_mut())
}

/// The current profile's recovery phrase on Android, where a profile has no password: the app
/// asks the screen lock first (`reveal_current_profile_recovery_phrase_on_device`). Not exported on
/// desktops, where the phrase opens with the profile's password.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn omni_android_recovery_phrase(handle: *mut OmniAppHandle) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        to_result_payload(
            require_handle(handle).and_then(|app| app.inner.reveal_current_profile_recovery_phrase_on_device()),
        )
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The descriptor of a synchronous JNI call as a file of our own: only the duplicate is closed here.
#[cfg(target_os = "android")]
fn duplicate_descriptor(fd: i32) -> OmniResult<std::fs::File> {
    if fd < 0 {
        return Err(OmniError::InvalidInput("invalid descriptor".into()));
    }
    // SAFETY: the caller keeps its descriptor open until this call returns.
    unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
        .try_clone_to_owned()
        .map(std::fs::File::from)
        .map_err(|_| OmniError::Storage("document descriptor".into()))
}

/// Take in what is to be sent (`{"kind":"file|voice|video_note","waveform_b64","preview_b64"}` →
/// `{"path"}`): the path goes to the ordinary `omni_chat_send_attachments` and its kin.
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn omni_android_stage(handle: *mut OmniAppHandle, json: *const c_char, fd: i32) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        to_result_payload((|| -> OmniResult<_> {
            stage_from(handle, json, duplicate_descriptor(fd)?)
        })())
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// The file is read at the speed of whoever provides it (a cloud's, for one): without the app.
#[cfg(any(target_os = "android", test))]
fn stage_from(
    handle: *mut OmniAppHandle,
    json: *const c_char,
    file: impl std::io::Read,
) -> OmniResult<omni_app::VoiceRecordingStaged> {
    #[derive(serde::Deserialize)]
    struct Staged {
        kind: String,
        #[serde(default)]
        waveform_b64: String,
        #[serde(default)]
        preview_b64: String,
    }
    let staged: Staged = parse_json_request(json, "stage")?;
    let files = require_handle(handle)?.inner.profile_files("stage")?;
    match staged.kind.as_str() {
        "file" => files.stage_outgoing_file(file),
        "voice" => files.stage_voice_file(file, &staged.waveform_b64),
        "video_note" => files.stage_video_note_file(file, &staged.preview_b64),
        _ => Err(OmniError::InvalidInput("unknown kind of file".into())),
    }
}

/// Write a message's file out to a descriptor (`{"message_id"}`).
#[cfg(target_os = "android")]
#[no_mangle]
pub extern "C" fn omni_android_export(handle: *mut OmniAppHandle, json: *const c_char, fd: i32) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(|| {
        to_result_payload((|| -> OmniResult<()> {
            let file = duplicate_descriptor(fd)?;
            let request: MessageIdRequest = parse_json_request(json, "export")?;
            let export = require_handle(handle)?.inner.document_export(&request.message_id)?;
            export.write_to(file)
        })())
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "C" fn omni_transport_snapshot(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| transport_snapshot_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_transport_discovery_refresh(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| transport_discovery_refresh_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_send_text(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_send_text_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Clear a chat here (`{"dialog_key","for_both","up_to_unix_ms"}`); returns how many lines went.
#[no_mangle]
pub extern "C" fn omni_chat_clear(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| chat_clear_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// What deleting a chat's files would take (`ChatFilesView`).
#[no_mangle]
pub extern "C" fn omni_chat_files_summary(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| chat_files_summary_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Delete a chat's files kept here; returns how many messages lost their file.
#[no_mangle]
pub extern "C" fn omni_chat_files_delete(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| chat_files_delete_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// What the storage screen shows (`StorageOverviewView`).
#[no_mangle]
pub extern "C" fn omni_storage_overview(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| storage_overview_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// What a change of the terms (`RetentionChangeV1`) would take right away (`RetentionPreviewView`).
#[no_mangle]
pub extern "C" fn omni_storage_retention_preview(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| storage_retention_preview_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Change how long messages or received files are kept (`RetentionChangeV1`), and keep to it at once.
#[no_mangle]
pub extern "C" fn omni_storage_retention_set(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| storage_retention_set_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_message_delete(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        message_delete_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_message_pin(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        message_pin_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_message_actions(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        message_actions_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_message_react(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        message_react_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Several files at once: albums of up to 12, photos apart from files; the sent messages back.
#[no_mangle]
pub extern "C" fn omni_chat_send_attachments(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_send_attachments_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_send_attachment(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_send_attachment_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_request_attachment_download(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_request_attachment_download_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_pause_attachment_download(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    chat_control_attachment_download_impl(handle, request_json, "pause_attachment_download", |app, id| {
        app.pause_attachment_download(id)
    })
}

/// A tap on a photo, voice or video message that is not here: fetched to its place in the chat.
#[no_mangle]
pub extern "C" fn omni_chat_fetch_shown_attachment(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    chat_control_attachment_download_impl(handle, request_json, "fetch_shown_attachment", |app, id| {
        app.fetch_shown_attachment(id)
    })
}

#[no_mangle]
pub extern "C" fn omni_chat_resume_attachment_download(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    chat_control_attachment_download_impl(handle, request_json, "resume_attachment_download", |app, id| {
        app.resume_attachment_download(id)
    })
}

#[no_mangle]
pub extern "C" fn omni_chat_cancel_attachment_download(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    chat_control_attachment_download_impl(handle, request_json, "cancel_attachment_download", |app, id| {
        app.cancel_attachment_download(id)
    })
}

#[no_mangle]
pub extern "C" fn omni_chat_revoke_attachment_access(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_revoke_attachment_access_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_list_messages(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_list_messages_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_chat_list_messages_page(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        chat_list_messages_page_impl(handle, request_json)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_queue_snapshot(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| queue_snapshot_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

#[no_mangle]
pub extern "C" fn omni_queue_diagnostics(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| queue_diagnostics_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// The plaintext of a media file the shell shows (`{"path"}` → `{"bytes_b64"}`): Omni's storage is
/// encrypted at rest, so the shell never opens such a path itself.
#[no_mangle]
pub extern "C" fn omni_media_read_file(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| media_read_file_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// A recording into a file `send … as_voice` takes (`{"packets_b64","waveform_b64"}` → `{"path"}`).
#[no_mangle]
pub extern "C" fn omni_voice_stage(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| voice_stage_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// A video message's recording into a file `send … as_video_note` takes
/// (`{"video_b64","preview_b64"}` → `{"path"}`).
#[no_mangle]
pub extern "C" fn omni_video_note_stage(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| video_note_stage_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// A voice message's sound for the shell's decoder (`{"path"}` → `{"packets_b64","duration_ms"}`).
#[no_mangle]
pub extern "C" fn omni_voice_read(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| voice_read_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// A path an outside program can open a media file at (`{"path","file_name"}` → `{"path"}`): a plain
/// copy under `<data>\tmp\open\` for a file in Omni's storage, cleared at the next start.
#[no_mangle]
pub extern "C" fn omni_media_open_copy(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| media_open_copy_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Open the file of a message to play it, also while it still downloads: `{stream, size_bytes}`.
/// Read with `omni_media_stream_read`, end with `omni_media_stream_close`.
#[no_mangle]
pub extern "C" fn omni_media_stream_open(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        to_result_payload((|| -> OmniResult<_> {
            let request: MessageIdRequest = parse_json_request(request_json, "media_stream_open request")?;
            require_handle(handle)?.inner.open_media_stream(request.message_id)
        })())
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Up to `len` bytes at `offset` of an open stream into `out`: the count; 0 at the file's end; -2 when
/// they are not here yet (it waited a moment for them: ask again); -1 when they will not come. Takes no
/// lock of the core while it waits.
#[no_mangle]
pub extern "C" fn omni_media_stream_read(stream: u64, offset: u64, out: *mut u8, len: usize) -> i64 {
    catch_unwind(AssertUnwindSafe(|| media_stream_read_impl(stream, offset, out, len))).unwrap_or(-1)
}

/// The player is closed; a download under way goes on.
#[no_mangle]
pub extern "C" fn omni_media_stream_close(stream: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| omni_app::close_media_stream(stream)));
}

fn media_stream_read_impl(stream: u64, offset: u64, out: *mut u8, len: usize) -> i64 {
    if out.is_null() {
        return -1;
    }
    // SAFETY: the shell passes `len` writable bytes at `out` for the length of this call.
    let buffer = unsafe { std::slice::from_raw_parts_mut(out, len) };
    match omni_app::read_media_stream(stream, offset, buffer) {
        omni_app::MediaRead::Bytes(read) => read as i64,
        omni_app::MediaRead::NotYet => -2,
        omni_app::MediaRead::Gone => -1,
    }
}
