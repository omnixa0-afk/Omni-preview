// The 1:1 call's conductor (docs/decisions/call-media-in-core.md). JSON exports answer like the
// rest of the surface: a payload string (`null` for no value, `{"ok":false,"error":…}` on failure)
// freed with `omni_string_free`. None of them takes the core's lock except `omni_call_media_start`
// (briefly, to resolve the call's send path); see exports_impl_call_media.rs for the lock rule.

fn call_media_panic_payload() -> *mut c_char {
    to_c_string_payload(&ErrorEnvelope {
        ok: false,
        error: OmniError::Internal("panic crossed FFI boundary".to_string()),
    })
}

/// Start the call's media for a dialog: `setup_json` is
/// `{"dialog_key","preferences"?,"facts"?,"start_muted"?,"sound"?,"camera_not_needed"?,
/// "microphone_id"?,"speaker_id"?}`. Answers `{"already_running","replaced"}`. Loads the media
/// module on the first call of the process; a module that is not there is this call's error.
#[no_mangle]
pub extern "C" fn omni_call_media_start(
    handle: *mut OmniAppHandle,
    setup_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| call_media_start_impl(handle, setup_json))) {
        Ok(result) => to_result_payload(result),
        Err(_) => call_media_panic_payload(),
    }
}

/// Stop the app's call on this thread (up to the conductor's retire limit, ~3 s; not on a UI
/// thread). Never takes the core's lock. Answers `{"stopped": bool}` — false when none ran.
#[no_mangle]
pub extern "C" fn omni_call_media_stop(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| call_media_stop_impl(handle))) {
        Ok(result) => to_result_payload(result),
        Err(_) => call_media_panic_payload(),
    }
}

/// What the call screen shows (see `CallMediaSnapshotDto`), or `null` when no call runs.
#[no_mangle]
pub extern "C" fn omni_call_media_snapshot(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| call_media_snapshot_impl(handle))) {
        Ok(result) => to_result_payload(result),
        Err(_) => call_media_panic_payload(),
    }
}

/// Block until the snapshot's `change` is past `seen` or `timeout_ms` (at most 60 s) passes, and
/// return the current change. 0 at once when no call runs. No core lock.
#[no_mangle]
pub extern "C" fn omni_call_media_wait_change(
    handle: *mut OmniAppHandle,
    seen: u64,
    timeout_ms: u64,
) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_wait_change_impl(handle, seen, timeout_ms)
    }))
    .unwrap_or(0)
}

/// One command to the running call: `{"command":"set_muted",…}` and the others of
/// `CallMediaCommandDto`. Answers `null`, or an error (no call; `camera_cannot_serve`).
#[no_mangle]
pub extern "C" fn omni_call_media_command(
    handle: *mut OmniAppHandle,
    command_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| call_media_command_impl(handle, command_json))) {
        Ok(result) => to_result_payload(result),
        Err(_) => call_media_panic_payload(),
    }
}

/// A lease on the current sender, for the shell's frames; 0 = none now. Valid until released, even
/// after the call stops (pushes then answer `OMNI_CALL_MEDIA_RETIRED`).
#[no_mangle]
pub extern "C" fn omni_call_media_sender_lease_acquire(handle: *mut OmniAppHandle) -> u64 {
    catch_unwind(AssertUnwindSafe(|| call_media_acquire_lease_impl(handle, &CallMediaLeaseOf::Sender))).unwrap_or(0)
}

/// A lease on the current receiver, for drawing; 0 = none now.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_lease_acquire(handle: *mut OmniAppHandle) -> u64 {
    catch_unwind(AssertUnwindSafe(|| call_media_acquire_lease_impl(handle, &CallMediaLeaseOf::Receiver))).unwrap_or(0)
}

/// A lease on one group sender's receiver (`sender_tag`: its 16 hex digits from the snapshot); 0 =
/// none now.
#[no_mangle]
pub extern "C" fn omni_call_media_group_receiver_lease_acquire(
    handle: *mut OmniAppHandle,
    sender_tag: *const c_char,
) -> u64 {
    catch_unwind(AssertUnwindSafe(|| {
        let tag = parse_utf8_arg(sender_tag, "sender_tag")
            .ok()
            .and_then(|text| call_media_parse_tag(&text));
        tag.map_or(0, |tag| call_media_acquire_lease_impl(handle, &CallMediaLeaseOf::GroupReceiver(tag)))
    }))
    .unwrap_or(0)
}

/// Who is speaking in the group call: `{"own":0.1,"senders":{"<tag>":0.2}}`; `null` when no group
/// call runs or the reading must be skipped this time. Does not take the core's lock.
#[no_mangle]
pub extern "C" fn omni_call_media_group_levels(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| call_media_group_levels_impl(handle))) {
        Ok(result) => to_result_payload(result),
        Err(_) => call_media_panic_payload(),
    }
}

/// Let a lease go; the session goes with its last holder. An unknown id is ignored.
#[no_mangle]
pub extern "C" fn omni_call_media_lease_release(lease_id: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| call_media_release_lease_impl(lease_id)));
}

/// 1: the lease's session is the call's current one; 0: it was let go (take a new lease);
/// -1: no such lease.
#[no_mangle]
pub extern "C" fn omni_call_media_lease_is_current(lease_id: u64) -> i32 {
    catch_unwind(AssertUnwindSafe(|| match call_media_lease(lease_id) {
        None => -1,
        Some(entry) => {
            let current = match &entry.lease {
                CallMediaLease::Sender(lease) => lease.is_current(),
                CallMediaLease::Receiver { lease, .. } => lease.is_current(),
            };
            i32::from(current)
        }
    }))
    .unwrap_or(-1)
}

/// Push an NV12 frame (Y plane, then interleaved UV; strides in bytes). The lease paces it to the
/// target rate and scales it to the ABR's size: `OMNI_CALL_MEDIA_OK` with the encoded size in
/// `out_width`/`out_height` (may be null), `OMNI_CALL_MEDIA_SKIPPED`, or another code.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn omni_call_media_sender_push_nv12(
    lease_id: u64,
    y: *const u8,
    y_stride: i32,
    uv: *const u8,
    uv_stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_push_nv12_impl(
            lease_id, y, y_stride, uv, uv_stride, width, height, out_width, out_height,
        )
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// Push a BGRA frame (rows top-down, `stride` bytes apart). As nv12.
#[no_mangle]
pub extern "C" fn omni_call_media_sender_push_bgra(
    lease_id: u64,
    data: *const u8,
    stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_push_bgra_impl(lease_id, data, stride, width, height, out_width, out_height)
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// Push an I420 frame (three planes, chroma at half size). Paced, not scaled (the module has no
/// I420 scale).
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn omni_call_media_sender_push_i420(
    lease_id: u64,
    y: *const u8,
    y_stride: i32,
    u: *const u8,
    u_stride: i32,
    v: *const u8,
    v_stride: i32,
    width: i32,
    height: i32,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_push_i420_impl(
            lease_id, y, y_stride, u, u_stride, v, v_stride, width, height, out_width, out_height,
        )
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// The next decoded frame as BGRA (width*4 bytes a row) into `buffer`: `OMNI_CALL_MEDIA_OK`,
/// `OMNI_CALL_MEDIA_SKIPPED` (none due), or `OMNI_CALL_MEDIA_BUFFER_TOO_SMALL` with `*out_len` the
/// size needed — the frame is kept for the next call. Counts as a frame shown.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn omni_call_media_receiver_drain_bgra(
    lease_id: u64,
    buffer: *mut u8,
    buffer_len: usize,
    out_len: *mut usize,
    out_width: *mut i32,
    out_height: *mut i32,
    out_rtp_timestamp: *mut u32,
    out_timestamp_us: *mut i64,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_drain_bgra_impl(
            lease_id,
            buffer,
            buffer_len,
            out_len,
            out_width,
            out_height,
            out_rtp_timestamp,
            out_timestamp_us,
        )
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// A remote frame reached the screen by the shell's own path: remote video counts as live.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_frame_presented(lease_id: u64) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_receiver(lease_id, |_, lease, _| {
            lease.frame_presented();
            OMNI_CALL_MEDIA_OK
        })
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// The size of the last remote frame drawn, into `out_width`/`out_height`: `OMNI_CALL_MEDIA_OK`, or
/// `OMNI_CALL_MEDIA_SKIPPED` before the first frame. The renderer fits the picture whole into the panel
/// with bars; a remote-control viewer maps its pointer through it.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_presented_size(
    lease_id: u64,
    out_width: *mut i32,
    out_height: *mut i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_presented_size_impl(lease_id, out_width, out_height)
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// Windows: the module's `session_attach_video_renderer` on the receiver, inside the lease.
/// `*out_swapchain` gets the AddRef'd `IDXGISwapChain1*` (the shell binds and releases it).
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_attach_video_renderer(
    lease_id: u64,
    width: i32,
    height: i32,
    out_swapchain: *mut *mut std::ffi::c_void,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_attach_renderer_impl(lease_id, width, height, out_swapchain)
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// Android: the window the received pictures are drawn into, an `ANativeWindow*`, or null to let it go
/// (`session_attach_window`). The module holds its own reference; back from here with null, nothing is
/// drawn into the old one.
///
/// # Safety
/// `window` is null or a live `ANativeWindow` for the length of the call.
#[no_mangle]
pub unsafe extern "C" fn omni_call_media_receiver_attach_window(
    lease_id: u64,
    window: *mut std::ffi::c_void,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the session is live inside the lease's call; the window is the caller's.
        call_media_render_call(lease_id, |native, session| unsafe {
            (native.session_attach_window)(session, window)
        })
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// One render tick (`session_render_attached_video`): `*out_presented` (may be null) is 1 when a
/// new frame reached the swapchain, which also counts as a frame shown. Swapchain lost:
/// `OMNI_CALL_MEDIA_MODULE_BASE + 5`.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_render_attached_video(
    lease_id: u64,
    out_presented: *mut u8,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        call_media_render_attached_impl(lease_id, out_presented)
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// `session_resize_attached_video` inside the lease.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_resize_attached_video(
    lease_id: u64,
    width: i32,
    height: i32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the session is live inside the lease's call.
        call_media_render_call(lease_id, |native, session| unsafe {
            (native.session_resize_attached_video)(session, width, height)
        })
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// `session_set_video_matrix` inside the lease (the inverse composition scale).
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_set_video_matrix(
    lease_id: u64,
    scale_x: f32,
    scale_y: f32,
) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as above.
        call_media_render_call(lease_id, |native, session| unsafe {
            (native.session_set_video_matrix)(session, scale_x, scale_y)
        })
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}

/// `session_detach_video_renderer` inside the lease.
#[no_mangle]
pub extern "C" fn omni_call_media_receiver_detach_video_renderer(lease_id: u64) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as above.
        call_media_render_call(lease_id, |native, session| unsafe {
            (native.session_detach_video_renderer)(session)
        })
    }))
    .unwrap_or(OMNI_CALL_MEDIA_INTERNAL)
}
