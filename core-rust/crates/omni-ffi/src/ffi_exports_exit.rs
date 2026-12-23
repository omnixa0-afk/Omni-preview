// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md, stage 2): the
// «Прокси» section reads one snapshot and sends commands; every command answers with the new snapshot.

/// The «Прокси» section's state: this device's exit settings, the devices one may go out through or
/// let out (with our grants), our session through a device (with the local proxy's address while
/// connected), the sessions we serve and the questions waiting for us.
#[no_mangle]
pub extern "C" fn omni_exit_get_snapshot(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| exit_get_snapshot_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// One command of the «Прокси» section, `{"action": …}`: `set_grant` (`account_id`, `device_id`,
/// `mode`: `ask` / `unattended` / null to revoke), `set_settings` (`settings`), `answer_ask`
/// (`session_id_hex`, `accept`), `end_session` (`session_id_hex`), `connect` (`account_id`,
/// `device_id`), `disconnect`, `set_system_proxy` (`on`), `set_couriers_via_exit` (`on`). Returns the snapshot after it.
#[no_mangle]
pub extern "C" fn omni_exit_command(handle: *mut OmniAppHandle, request_json: *const c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| exit_command_impl(handle, request_json))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}

/// Only the questions waiting for this device's owner (`[ExitAskView]`) — cheap enough for the shell
/// to poll outside the section, so a question shows over whatever is open.
#[no_mangle]
pub extern "C" fn omni_exit_get_asks(handle: *mut OmniAppHandle) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| exit_get_asks_impl(handle))) {
        Ok(payload) => payload,
        Err(_) => to_c_string_payload(&ErrorEnvelope {
            ok: false,
            error: OmniError::Internal("panic crossed FFI boundary".to_string()),
        }),
    }
}
