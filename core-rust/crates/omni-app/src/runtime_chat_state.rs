// What was done in chats goes to our own other devices (docs/decisions/own-devices-chat-state.md):
// deletions, pins, reactions, «clear for both», how far a chat is read, a group left. The order and the
// state live in storage (`storage_chat_state.rs`); this file moves them.

/// Changes per frame, and the frame's size.
const CHAT_STATE_CHANGES_PER_FRAME: usize = 128;

/// A frame not answered goes again after this, each time twice as long: a device of an older version
/// never answers, and each frame spends its session's counter.
const CHAT_STATE_RESEND_FIRST_MS: i64 = 30_000;
const CHAT_STATE_RESEND_MAX_MS: i64 = 10 * 60_000;

/// A line our other device hands over unread is still news for this long after it was written.
const HANDED_OVER_LINE_IS_NEWS_MS: i64 = 24 * 60 * 60 * 1000;

/// A frame a device has not answered.
#[derive(Clone, Copy)]
struct ChatStateSent {
    at_unix_ms: i64,
    pause_ms: i64,
}

/// Hand each reachable device of ours the changes it has not taken. Caller holds the session lock.
fn chat_state_round(storage: &Storage, transport: &TransportManager, now_unix_ms: i64) {
    for (device_id, dialog_key) in storage.list_own_device_dialogs().unwrap_or_default() {
        if transport.connection_snapshot_for_dialog(&dialog_key).is_none() {
            continue;
        }
        if let Err(error) = send_chat_state(storage, transport, &device_id, &dialog_key, now_unix_ms) {
            omni_app_trace_log("own_devices/chats", &format!("device={} not sent: {error}", device_id.0));
        }
    }
}

fn send_chat_state(
    storage: &Storage,
    transport: &TransportManager,
    device_id: &DeviceId,
    dialog_key: &str,
    now_unix_ms: i64,
) -> OmniResult<()> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    let sent = with_history_sync_state(&db_path, |state| state.chat_state_sent.get(&device_id.0).copied());
    if sent.is_some_and(|sent| now_unix_ms - sent.at_unix_ms < sent.pause_ms) {
        return Ok(());
    }
    let taken = storage.chat_state_taken_by(device_id)?;
    let mut limit = CHAT_STATE_CHANGES_PER_FRAME;
    let (through_seq, items) = loop {
        let (through, mut items) = storage.chat_state_after(taken, limit)?;
        // One change past the protocol's limits must not hold the rest.
        items.retain(|item| omni_protocol::validate_chat_state_item_v1(item).is_ok());
        let bytes = serde_json::to_vec(&items).map_or(0, |json| json.len());
        if bytes <= HISTORY_FRAME_BYTES || limit == 1 {
            break (through, items);
        }
        limit /= 2;
    };
    if through_seq == taken {
        return Ok(());
    }
    if items.is_empty() {
        return storage.note_chat_state_taken(device_id, through_seq);
    }
    let Some(account) = storage.get_local_account()? else {
        return Ok(());
    };
    let own_account_id = account.descriptor.account_id;
    if established_session_with_device(storage, transport, &own_account_id, device_id, dialog_key, "chat state waits")?.is_none() {
        return Ok(());
    }
    let count = items.len();
    send_history_message(storage, transport, &own_account_id, dialog_key, omni_types::HistorySyncMessageV1::State { items, through_seq })?;
    let pause_ms = sent.map_or(CHAT_STATE_RESEND_FIRST_MS, |sent| (sent.pause_ms * 2).min(CHAT_STATE_RESEND_MAX_MS));
    with_history_sync_state(&db_path, |state| {
        state.chat_state_sent.insert(device_id.0.clone(), ChatStateSent { at_unix_ms: now_unix_ms, pause_ms })
    });
    omni_app_trace_log("own_devices/chats", &format!("device={} sent {count} change(s) through {through_seq}", device_id.0));
    Ok(())
}

/// What our other device did in chats. Answered only when all of it got through storage: otherwise it
/// comes again.
fn handle_incoming_chat_state(
    storage: &Storage,
    transport: &TransportManager,
    items: &[omni_types::ChatStateItemV1],
    through_seq: i64,
    dialog_key: &str,
    from: &omni_crypto::SessionAddress,
    now_unix_ms: i64,
) -> OmniResult<()> {
    if !storage.is_own_other_device(&from.remote_account_id, &from.remote_device_id)? {
        return Ok(());
    }
    for item in items {
        apply_chat_state_item(storage, &from.remote_account_id, item, now_unix_ms)?;
    }
    omni_app_trace_log(
        "own_devices/chats_in",
        &format!("from={} changes={} through {through_seq}", from.remote_device_id.0, items.len()),
    );
    send_history_message(
        storage,
        transport,
        &from.remote_account_id,
        dialog_key,
        omni_types::HistorySyncMessageV1::StateTaken { through_seq },
    )
}

fn handle_chat_state_taken(
    storage: &Storage,
    transport: &TransportManager,
    through_seq: i64,
    dialog_key: &str,
    from: &omni_crypto::SessionAddress,
    now_unix_ms: i64,
) -> OmniResult<()> {
    if !storage.is_own_other_device(&from.remote_account_id, &from.remote_device_id)? {
        return Ok(());
    }
    storage.note_chat_state_taken(&from.remote_device_id, through_seq)?;
    let db_path = storage.db_path().to_string_lossy().to_string();
    with_history_sync_state(&db_path, |state| state.chat_state_sent.remove(&from.remote_device_id.0));
    // The next page at once: a device that was away long has many.
    send_chat_state(storage, transport, &from.remote_device_id, dialog_key, now_unix_ms)
}

/// The dialog the chat with `account_id` is kept under here.
fn chat_dialog_of_account(storage: &Storage, account_id: &str) -> OmniResult<String> {
    let dialog_key = storage
        .find_contact_by_remote_account_id(&AccountId(account_id.to_string()))?
        .and_then(|contact| contact.primary_dialog_key)
        .unwrap_or_else(|| omni_types::dialog_key_from_account_id(account_id));
    storage.chat_dialog_key_for(&dialog_key)
}

fn apply_chat_state_item(
    storage: &Storage,
    own_account_id: &AccountId,
    item: &omni_types::ChatStateItemV1,
    now_unix_ms: i64,
) -> OmniResult<()> {
    use omni_types::ChatStateItemV1 as Item;
    match item {
        Item::Deleted(event) => {
            crate::app_message_actions::receive_own_device_deletions(storage, std::slice::from_ref(&event.message_id), event.at_unix_ms)
        }
        Item::Pin { chat_account_id, pin } => {
            storage.take_pin_from_own_device(&chat_dialog_of_account(storage, chat_account_id)?, pin, now_unix_ms).map(|_| ())
        }
        Item::Reaction { reactor_account_id, reaction } => storage
            .take_reaction_from_own_device(reactor_account_id, reactor_account_id == &own_account_id.0, reaction, now_unix_ms)
            .map(|_| ()),
        Item::ClearedForBoth { chat_account_id, up_to_unix_ms } => {
            let account = AccountId(chat_account_id.clone());
            let chat_dialog_key = chat_dialog_of_account(storage, chat_account_id)?;
            crate::app_message_actions::take_clear_for_both(storage, &chat_dialog_key, &account, (*up_to_unix_ms).min(now_unix_ms)).map(|_| ())
        }
        // The chat itself goes on the next tick (`app_groups::drop_groups_left`).
        Item::Group { group_id, left, at_unix_ms } => storage.note_group_presence(group_id, *left, (*at_unix_ms).min(now_unix_ms)).map(|_| ()),
        Item::Read { chat, through_unix_ms } => {
            let dialog_key = if chat.starts_with("group:") { chat.clone() } else { chat_dialog_of_account(storage, chat)? };
            storage.mark_dialog_read_through(&dialog_key, omni_storage::shown_time(*through_unix_ms, now_unix_ms))
        }
    }
}
