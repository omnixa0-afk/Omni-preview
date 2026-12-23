/// The shell's injector: `context` is the shell's, `json` a `ScreenControlDelivery`.
pub type OmniScreenControlSink = unsafe extern "C" fn(context: *mut std::ffi::c_void, json: *const u8, json_len: usize);

fn screen_control_set_sink_impl(
    handle: *mut OmniAppHandle,
    sink: Option<OmniScreenControlSink>,
    context: *mut std::ffi::c_void,
) -> OmniResult<()> {
    let sink = sink.map(|sink| {
        // Carried as an integer so the closure is Send; the shell keeps it alive until it unsets.
        let context = context as usize;
        std::sync::Arc::new(move |delivery: &omni_app::ScreenControlDelivery| {
            if let Ok(json) = serde_json::to_vec(delivery) {
                // SAFETY: the shell keeps `context` valid until it removes this sink.
                unsafe { sink(context as *mut std::ffi::c_void, json.as_ptr(), json.len()) }
            }
        }) as omni_app::ScreenControlSink
    });
    require_handle(handle)?.inner.set_screen_control_sink(sink);
    Ok(())
}

fn screen_control_set_cursor_sink_impl(
    handle: *mut OmniAppHandle,
    sink: Option<OmniScreenControlSink>,
    context: *mut std::ffi::c_void,
) -> OmniResult<()> {
    let sink = sink.map(|sink| {
        // Carried as an integer so the closure is Send; the shell keeps it alive until it unsets.
        let context = context as usize;
        std::sync::Arc::new(move |delivery: &omni_app::ScreenCursorDelivery| {
            if let Ok(json) = serde_json::to_vec(delivery) {
                // SAFETY: the shell keeps `context` valid until it removes this sink.
                unsafe { sink(context as *mut std::ffi::c_void, json.as_ptr(), json.len()) }
            }
        }) as omni_app::ScreenCursorSink
    });
    require_handle(handle)?.inner.set_screen_cursor_sink(sink);
    Ok(())
}

fn screen_control_cursor_shape_impl(
    handle: *mut OmniAppHandle,
    bgra: *const u8,
    len: usize,
    width: i32,
    height: i32,
    hotspot_x: i32,
    hotspot_y: i32,
) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        if bgra.is_null() || width <= 0 || height <= 0 {
            return Err(OmniError::InvalidInput("cursor_shape needs pixels and a size".into()));
        }
        // SAFETY: the shell passes `len` readable bytes at `bgra` for the duration of the call.
        let pixels = unsafe { std::slice::from_raw_parts(bgra, len) };
        let hotspot = (
            u16::try_from(hotspot_x.clamp(0, width - 1)).unwrap_or(0),
            u16::try_from(hotspot_y.clamp(0, height - 1)).unwrap_or(0),
        );
        require_handle(handle)?.inner.send_call_cursor_shape(pixels, width as u32, height as u32, hotspot)
    })();
    to_result_payload(result)
}

fn screen_control_send_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ScreenControlSendRequest = parse_json_request(request_json, "screen_control_send request")?;
        require_handle(handle)?.inner.send_screen_control(
            &request.dialog_key,
            request.sharer.as_deref(),
            request.pointer.map(|[x, y]| (x, y)),
            &request.events,
        )
    })();
    to_result_payload(result)
}

fn calls_set_screen_control_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: SetCallScreenControlRequest =
            parse_json_request(request_json, "set_call_screen_control request")?;
        let app = &require_handle(handle)?.inner;
        match request.sharer_state {
            Some(state) => app.report_call_screen_control_state(&request.call_id, state),
            None => app.set_call_screen_control(&request.call_id, request.granted),
        }
    })();
    to_result_payload(result)
}

fn calls_get_screen_control_state_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).map(|handle| handle.inner.call_screen_control_state()))
}

fn groups_set_call_screen_control_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: SetGroupCallScreenControlRequest =
            parse_json_request(request_json, "set_group_call_screen_control request")?;
        let grant = (request.everyone || !request.members.is_empty()).then_some(omni_protocol::ScreenControlGrantV1 {
            everyone: request.everyone,
            members: request.members,
        });
        require_handle(handle)?.inner.set_group_call_screen_control(&request.group_id, grant)
    })();
    to_result_payload(result)
}

fn calls_send_clipboard_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: SendCallClipboardRequest = parse_json_request(request_json, "send_call_clipboard request")?;
        match (request.text, request.paths) {
            (Some(text), None) => require_handle(handle)?.inner.send_call_clipboard_text(&text),
            (None, Some(paths)) => {
                // The folder walk without the serializer: a big folder froze the window for ~0.5 s.
                let files = omni_app::CopiedFiles::list(&paths)?;
                require_handle(handle)?.inner.offer_call_clipboard_files(files, request.drop_at)
            }
            _ => Err(OmniError::InvalidInput("send_call_clipboard takes text or paths".into())),
        }
    })();
    to_result_payload(result)
}

fn calls_send_clipboard_png_impl(handle: *mut OmniAppHandle, png: *const u8, len: usize) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        if png.is_null() || len == 0 {
            return Err(OmniError::InvalidInput("send_call_clipboard_png needs bytes".into()));
        }
        // SAFETY: the shell passes `len` readable bytes at `png` for the length of this call.
        let bytes = unsafe { std::slice::from_raw_parts(png, len) }.to_vec();
        require_handle(handle)?.inner.send_call_clipboard_png(bytes)
    })();
    to_result_payload(result)
}

fn calls_take_clipboard_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).and_then(|handle| handle.inner.take_call_clipboard()))
}

fn calls_confirm_clipboard_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: ConfirmCallClipboardRequest = parse_json_request(request_json, "confirm_call_clipboard request")?;
        require_handle(handle)?.inner.confirm_call_clipboard(request.seq)
    })();
    to_result_payload(result)
}

fn calls_get_clipboard_state_impl(handle: *mut OmniAppHandle) -> *mut c_char {
    to_result_payload(require_handle(handle).map(|handle| handle.inner.call_clipboard_state()))
}

fn calls_clipboard_listing_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: CallClipboardOfferRequest = parse_json_request(request_json, "call_clipboard_listing request")?;
        // The session under the serializer, the network without it.
        let files = require_handle(handle)?.inner.call_clipboard_files(&request.offer_id)?;
        files.listing()
    })();
    to_result_payload(result)
}

fn calls_clipboard_open_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: CallClipboardOfferRequest = parse_json_request(request_json, "call_clipboard_open request")?;
        let files = require_handle(handle)?.inner.call_clipboard_files(&request.offer_id)?;
        let (reader, size) = files.open(request.index, request.offset)?;
        Ok(CallClipboardOpenedItem { reader, size })
    })();
    to_result_payload(result)
}

fn calls_clipboard_receive_files_impl(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    let result = (|| -> OmniResult<_> {
        let request: CallClipboardOfferRequest = parse_json_request(request_json, "call_clipboard_receive_files request")?;
        let folder = request.folder.ok_or_else(|| OmniError::InvalidInput("a folder is needed".into()))?;
        let files = require_handle(handle)?.inner.call_clipboard_files(&request.offer_id)?;
        files.receive_into(&folder)
    })();
    to_result_payload(result)
}

fn calls_clipboard_read_impl(handle: *mut OmniAppHandle, reader: u64, out: *mut u8, len: usize) -> i64 {
    if out.is_null() {
        return -1;
    }
    // Only the profile's key under the serializer: the read may wait for the network.
    let Ok(db_path) = require_handle(handle).map(|handle| handle.inner.session_files_db()) else { return -1 };
    // SAFETY: the shell passes `len` writable bytes at `out` for the length of this call.
    let buffer = unsafe { std::slice::from_raw_parts_mut(out, len) };
    match omni_app::read_session_file(&db_path, reader, buffer) {
        Ok(n) => n as i64,
        Err(_) => -1,
    }
}
