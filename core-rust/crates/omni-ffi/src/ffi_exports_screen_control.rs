// Remote screen control (docs/decisions/remote-screen-control.md): the shell grants, sends its input
// as a viewer, and injects what the core verified as a sharer.

/// Install the shell's injector: `sink(context, json, len)` is called once per accepted input batch,
/// on the mesh pump thread, with a `ScreenControlDelivery` as JSON (`dialog_key`, `viewer`, `pointer`
/// `[x, y]` or null, `events`, `release`). A null `sink` removes it. Returns null or an error
/// envelope.
#[no_mangle]
pub extern "C" fn omni_screen_control_set_sink(
    handle: *mut OmniAppHandle,
    sink: Option<OmniScreenControlSink>,
    context: *mut std::ffi::c_void,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| screen_control_set_sink_impl(handle, sink, context))) {
        Ok(Ok(())) => std::ptr::null_mut(),
        Ok(Err(error)) => to_error_envelope_c_string(error),
        Err(_) => to_error_envelope_c_string(OmniError::Internal("panic crossed FFI boundary".to_string())),
    }
}

/// Controller: install the receiver of the sharer's cursor (docs/decisions/remote-cursor.md):
/// `sink(context, json, len)` on the mesh pump thread with a `ScreenCursorDelivery` as JSON
/// (`dialog_key`, `shape_id`, `x`, `y`, `inside`, `owner_moved`, `shape?: {png, hotspot_x, hotspot_y}`).
/// A null `sink` removes it. Returns null or an error envelope.
#[no_mangle]
pub extern "C" fn omni_screen_control_set_cursor_sink(
    handle: *mut OmniAppHandle,
    sink: Option<OmniScreenControlSink>,
    context: *mut std::ffi::c_void,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| screen_control_set_cursor_sink_impl(handle, sink, context))) {
        Ok(Ok(())) => std::ptr::null_mut(),
        Ok(Err(error)) => to_error_envelope_c_string(error),
        Err(_) => to_error_envelope_c_string(OmniError::Internal("panic crossed FFI boundary".to_string())),
    }
}

/// Sharer, while the peer controls our screen 1:1: the cursor's shape changed. `bgra` holds
/// `width * height * 4` bytes, rows packed, with alpha. Returns a result payload.
#[no_mangle]
pub extern "C" fn omni_screen_control_cursor_shape(
    handle: *mut OmniAppHandle,
    bgra: *const u8,
    len: usize,
    width: i32,
    height: i32,
    hotspot_x: i32,
    hotspot_y: i32,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        screen_control_cursor_shape_impl(handle, bgra, len, width, height, hotspot_x, hotspot_y)
    })) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Sharer, while the peer controls our screen 1:1: where the cursor is, 0..=65535 across the shared
/// monitor; `inside` 0 while it is on another monitor. Called 30 times a second at most: nothing is
/// returned, a position that cannot go is not sent (the next comes within 500 ms).
#[no_mangle]
pub extern "C" fn omni_screen_control_cursor_position(handle: *mut OmniAppHandle, x: u16, y: u16, inside: u8) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(handle) = require_handle(handle) {
            // Unreliable by design: an error here is a position the next one makes up for.
            let _ = handle.inner.send_call_cursor_position(x, y, inside != 0);
        }
    }));
}

/// Send our input to the screen we control. Request: `{dialog_key, sharer?, pointer?: [x, y],
/// events: [...]}`; `sharer` (a member_pub) only in a group call. Also the keep-alive: the shell calls
/// it at least every 100 ms while controlling, with no events.
#[no_mangle]
pub extern "C" fn omni_screen_control_send(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| screen_control_send_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Let the peer of the current 1:1 call control the screen we share (`{call_id, granted}`).
#[no_mangle]
pub extern "C" fn omni_calls_set_screen_control(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_set_screen_control_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Screen control in the current 1:1 call: `{i_grant, peer_grants_me}`.
#[no_mangle]
pub extern "C" fn omni_calls_get_screen_control_state(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_get_screen_control_state_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Who may control the screen we share in a group call: `{group_id, everyone, members}`; nobody when
/// `everyone` is false and `members` is empty.
#[no_mangle]
pub extern "C" fn omni_groups_set_call_screen_control(
    handle: *mut OmniAppHandle,
    request_json: *const c_char,
) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| groups_set_call_screen_control_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Our clipboard changed during a call with screen control granted either way (remote-control-v2.md
/// §3, session-files.md): `{text}` or `{paths, drop_at?}`. Returns the change's number; the peer's
/// receipt raises `acked_seq` to it.
#[no_mangle]
pub extern "C" fn omni_calls_send_clipboard(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_send_clipboard_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Our clipboard holds a picture: `len` bytes of PNG at `png`, offered. Returns the change's number.
#[no_mangle]
pub extern "C" fn omni_calls_send_clipboard_png(handle: *mut OmniAppHandle, png: *const u8, len: usize) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_send_clipboard_png_impl(handle, png, len))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// The peer's newest change, `{seq, content, text?, offer_id?, size, entries, drop_at?}`, or null. It
/// stays until `omni_calls_confirm_clipboard`.
#[no_mangle]
pub extern "C" fn omni_calls_take_clipboard(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_take_clipboard_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// The peer's change `{seq}` is in our clipboard (or its drop taken in): tell the peer.
#[no_mangle]
pub extern "C" fn omni_calls_confirm_clipboard(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_confirm_clipboard_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// The shared clipboard of the current call: `{ready_seq, sent_seq, acked_seq}` (zeros outside a session).
#[no_mangle]
pub extern "C" fn omni_calls_get_clipboard_state(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_get_clipboard_state_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// The listing of the peer's files offer `{offer_id}`: `[{path, size, is_dir}]`, paths checked safe.
#[no_mangle]
pub extern "C" fn omni_calls_clipboard_listing(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_clipboard_listing_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Start reading item `{offer_id, index, offset}` of the peer's offer (read ahead over the session-file
/// stream): `{reader, size}`. Read with `omni_calls_clipboard_read`, end with `omni_calls_clipboard_close`.
#[no_mangle]
pub extern "C" fn omni_calls_clipboard_open(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_clipboard_open_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Take the peer's dropped files `{offer_id, folder}` into the folder (free names, Mark-of-the-Web):
/// the top-level paths written.
#[no_mangle]
pub extern "C" fn omni_calls_clipboard_receive_files(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| calls_clipboard_receive_files_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Up to `len` bytes of an open item into `out`: the count, 0 at its end, -1 on an error (the stream
/// broke or the session ended). Blocks only until the next piece arrives.
#[no_mangle]
pub extern "C" fn omni_calls_clipboard_read(handle: *mut OmniAppHandle, reader: u64, out: *mut u8, len: usize) -> i64 {
    catch_unwind(AssertUnwindSafe(|| calls_clipboard_read_impl(handle, reader, out, len))).unwrap_or(-1)
}

/// Stop reading an open item (its stream closes).
#[no_mangle]
pub extern "C" fn omni_calls_clipboard_close(handle: *mut OmniAppHandle, reader: u64) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if let Ok(handle) = require_handle(handle) {
            handle.inner.close_call_clipboard_item(reader);
        }
    }));
}
