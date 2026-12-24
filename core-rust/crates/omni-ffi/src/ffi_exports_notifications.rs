/// The app is out of sight (hidden, minimized) or back: out of sight and with nothing under way, the
/// core's workers look around less often. Messages and calls arrive as before.
#[no_mangle]
pub extern "C" fn omni_app_background(background: i32) {
    omni_app::set_background(background != 0);
}

/// Block (up to `timeout_ms`) until something the shell shows changed after revision `since`; returns
/// the current revision. No handle: process-wide, as `omni_calls_wait_change`.
#[no_mangle]
pub extern "C" fn omni_data_wait_change(since: u64, timeout_ms: u32) -> u64 {
    catch_unwind(|| omni_app::wait_for_data_change(since, std::time::Duration::from_millis(u64::from(timeout_ms))))
        .unwrap_or(since)
}

// Notifications (docs/decisions/notifications.md): the core decides what to show; the shell shows it
// and plays the sound.

/// One notifications command, `{"action": …}`: `take` (the queued notifications, ready to show),
/// `get_settings`, `set_settings` (`settings`), `get_chat` (`dialog_key`), `mute_chat` (`dialog_key`,
/// `minutes`: none — until turned back on, 0 — back on), `set_chat_sound` (`dialog_key`, `sound`).
#[no_mangle]
pub extern "C" fn omni_notifications_command(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| notifications_command_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Block (up to `timeout_ms`) until a notification was queued after revision `since`; returns the
/// current revision. No handle: process-wide, as `omni_calls_wait_change`.
#[no_mangle]
pub extern "C" fn omni_notifications_wait_change(since: u64, timeout_ms: u32) -> u64 {
    catch_unwind(|| omni_app::wait_for_notification_change(since, std::time::Duration::from_millis(u64::from(timeout_ms))))
        .unwrap_or(since)
}
