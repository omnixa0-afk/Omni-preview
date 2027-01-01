//! Deleting and pinning messages. Deleting for oneself is local: a tombstone keeps history sync from
//! bringing the line back. Deleting for everyone is its author's right alone, in a 1:1 chat kept unsent
//! until a link takes it, and it cannot reach a copy someone has already saved. A pin is anyone's in the
//! conversation; the latest by its author's clock stands.

use omni_group_mls::MemberCard;
use omni_messaging::SecurityPayloadKind;
use omni_protocol::{GroupAppKindV1, GroupAppPayloadV1};
use omni_storage::Storage;
use omni_transport::TransportManager;
use omni_types::{ChatDirection, MessageDeleteV1, MessagePinV1, OmniError, OmniResult};

use crate::{current_unix_ms, OmniApp};

const GROUP_DIALOG_PREFIX: &str = "group:";

/// The storage screen names this many files, none smaller than this.
const LARGEST_FILES_SHOWN: usize = 10;
const LARGE_FILE_BYTES: i64 = 5 * 1024 * 1024;

impl OmniApp {
    /// Takes a message away here; `for_everyone` also takes it from the others, if it is ours.
    pub fn delete_message(&self, message_id: &str, for_everyone: bool) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("delete_message")?;
        let message = self.storage.get_message(message_id)?;
        let now = current_unix_ms();
        let group_id = message.dialog_key.strip_prefix(GROUP_DIALOG_PREFIX).map(str::to_string);
        let for_everyone = for_everyone
            && match &group_id {
                Some(group_id) => line_is_of_my_account(&self.storage, group_id, message_id, &message.direction)?,
                None => message.direction == ChatDirection::Outgoing,
            };
        // Under the chat's key as it is now: what the other side is told is looked up by it.
        let filed_under = self.stored_dialog_key(&message.dialog_key)?;
        let here = |storage: &Storage| storage.delete_message_for_good(message_id, &filed_under, now, for_everyone && group_id.is_none());
        // In a group the others' deletion is queued with the deletion here, as one: a group keeps
        // no unsent deletion to send later, and when queuing it failed after the line was gone
        // here, it reached nobody and could not be asked again (blind audit 2026-11-11, I6; one
        // transaction — pass 13). Failed, nothing is deleted; asked again, it goes again.
        if let (true, Some(group_id)) = (for_everyone, group_id.as_deref()) {
            let event = MessageDeleteV1 { message_id: message_id.to_string(), at_unix_ms: now };
            return self.do_and_say_to_group_as_json(group_id, GroupAppKindV1::MessageDelete, &event, now, here);
        }
        here(&self.storage)?;
        if !for_everyone || group_id.is_some() {
            return Ok(());
        }
        self.send_unsent_actions_now(&message.dialog_key)
    }

    /// Clears a chat on this device: every line up to `up_to_unix_ms` (`None`: up to now; «keep the last
    /// months» names an earlier time), with its files and calls; the contact or the group stays. No
    /// history brings the lines back. `for_both` in a 1:1 chat also asks the other side to clear its copy
    /// — sent until it says it did; only its app carries it out (storage-growth.md §6.2). A group is
    /// cleared here only. Returns how many lines went.
    pub fn clear_chat_history(&self, dialog_key: &str, up_to_unix_ms: Option<i64>, for_both: bool) -> OmniResult<usize> {
        let _ = self.ensure_runtime_profile_active("clear_chat_history")?;
        let now = current_unix_ms();
        let up_to = up_to_unix_ms.unwrap_or(now).min(now);
        if up_to <= 0 {
            return Err(OmniError::InvalidInput("the time to clear a chat up to must be positive".into()));
        }
        let chat_dialog_key = self.stored_dialog_key(dialog_key)?;
        let account = account_of_chat(&self.storage, &chat_dialog_key)?;
        let ask = for_both && account.is_some();
        let cleared = self.storage.with_immediate_transaction("clear_chat_history", |storage| {
            if ask {
                storage.ask_chat_clear(&chat_dialog_key, up_to)?;
                // For both sides, so on our other devices too (maintainers' decision 2026-12-29).
                if let Some(account) = &account {
                    storage.note_cleared_for_both(&account.0, up_to)?;
                }
            }
            clear_chat_and_raise_horizon(storage, &chat_dialog_key, account.as_ref(), up_to)
        })?;
        crate::omni_app_trace_log("chat/clear", &format!("dialog={chat_dialog_key} up_to={up_to} lines={cleared} for_both={ask}"));
        if ask {
            self.send_unsent_actions_now(&chat_dialog_key)?;
        }
        Ok(cleared)
    }

    /// What [`Self::delete_chat_files`] would take: told in the question before it.
    pub fn chat_files_summary(&self, dialog_key: &str, filter: omni_storage::ChatFilesFilter) -> OmniResult<omni_types::ChatFilesView> {
        let _ = self.ensure_runtime_profile_active("chat_files_summary")?;
        Ok(crate::app_retention::files_view(self.storage.chat_files_summary(&self.stored_dialog_key(dialog_key)?, filter)?))
    }

    /// What [`Self::delete_kept_file`] would take.
    pub fn kept_file_summary(&self, message_id: &str) -> OmniResult<omni_types::ChatFilesView> {
        let _ = self.ensure_runtime_profile_active("kept_file_summary")?;
        Ok(crate::app_retention::files_view(self.storage.kept_file_summary(message_id)?))
    }

    /// Deletes one file kept here; its message stays. Returns how many messages lost their file.
    pub fn delete_kept_file(&self, message_id: &str) -> OmniResult<usize> {
        let _ = self.ensure_runtime_profile_active("delete_kept_file")?;
        let deleted = self.storage.delete_kept_file(message_id, current_unix_ms())?;
        crate::omni_app_trace_log("chat/files-deleted", &format!("message={message_id} files={deleted}"));
        Ok(deleted)
    }

    /// Deletes a chat's files kept here; its messages stay. Returns how many messages lost their file.
    pub fn delete_chat_files(&self, dialog_key: &str, filter: omni_storage::ChatFilesFilter) -> OmniResult<usize> {
        let _ = self.ensure_runtime_profile_active("delete_chat_files")?;
        let dialog_key = self.stored_dialog_key(dialog_key)?;
        let deleted = self.storage.delete_chat_files_here(&dialog_key, filter, current_unix_ms())?;
        crate::omni_app_trace_log("chat/files-deleted", &format!("dialog={dialog_key} files={deleted} filter={filter:?}"));
        Ok(deleted)
    }

    /// The key a conversation's lines are stored under: a group's own, a contact's chat dialog.
    pub(crate) fn stored_dialog_key(&self, dialog_key: &str) -> OmniResult<String> {
        if dialog_key.starts_with(GROUP_DIALOG_PREFIX) {
            return Ok(dialog_key.to_string());
        }
        self.storage.chat_dialog_key_for(dialog_key)
    }

    /// What the storage screen shows: the database, the files, every chat by size, the disk's free space.
    pub fn storage_overview(&self) -> OmniResult<omni_types::StorageOverviewView> {
        let _ = self.ensure_runtime_profile_active("storage_overview")?;
        let retention = self.storage.retention_settings()?;
        let mut chats: Vec<omni_types::ChatStorageView> = self
            .storage
            .chat_storage_usage()?
            .into_iter()
            .map(|chat| omni_types::ChatStorageView {
                history_days: retention.chats.get(&chat.dialog_key).copied(),
                dialog_key: chat.dialog_key,
                lines: chat.lines,
                text_bytes: chat.text_bytes,
                attachments: chat.attachments,
                media_bytes: chat.media_bytes,
                voice_bytes: chat.voice_bytes,
                file_bytes: chat.file_bytes,
            })
            .collect();
        // An empty chat with a term of its own is listed too, or the term could not be seen or changed.
        for (dialog_key, days) in &retention.chats {
            if !chats.iter().any(|chat| &chat.dialog_key == dialog_key) {
                chats.push(omni_types::ChatStorageView { dialog_key: dialog_key.clone(), history_days: Some(*days), ..Default::default() });
            }
        }
        Ok(omni_types::StorageOverviewView {
            database_bytes: self.storage.database_bytes()?,
            disk_free_bytes: crate::app_disk_pressure::disk_space(&self.storage).map(|space| space.free_bytes),
            disk_low: crate::app_disk_pressure::low_disk_free_bytes(&self.storage).is_some(),
            chats,
            history_days: retention.history_days,
            files_days: retention.files_days,
            max_file_bytes: retention.max_file_bytes,
            files_on_low_disk: retention.files_on_low_disk,
            largest: self
                .storage
                .largest_kept_files(LARGE_FILE_BYTES, LARGEST_FILES_SHOWN)?
                .into_iter()
                .map(|file| omni_types::KeptFileView {
                    message_id: file.message_id,
                    dialog_key: file.dialog_key,
                    name: file.name,
                    size_bytes: file.size_bytes,
                    message_at_unix_ms: file.message_at_unix_ms,
                })
                .collect(),
        })
    }

    /// Pins or unpins a message for the whole conversation.
    pub fn pin_message(&self, message_id: &str, pinned: bool) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("pin_message")?;
        let message = self.storage.get_message(message_id)?;
        let now = current_unix_ms();
        let in_group = message.dialog_key.strip_prefix(GROUP_DIALOG_PREFIX).map(str::to_string);
        match in_group {
            // Pinned here and said to the group, as one (blind audit 2026-11-11, pass 13).
            Some(group_id) => {
                let at = self.storage.pin_time_for(message_id, now)?;
                let event = MessagePinV1 { message_id: message_id.to_string(), pinned, at_unix_ms: at };
                self.do_and_say_to_group_as_json(&group_id, GroupAppKindV1::MessagePin, &event, now, |storage| {
                    storage.set_message_pin(message_id, &message.dialog_key, pinned, at, false, now).map(|_| ())
                })
            }
            None => {
                self.storage.pin_message_here(message_id, &message.dialog_key, pinned, now, true)?;
                self.send_unsent_actions_now(&message.dialog_key)
            }
        }
    }

    /// A conversation's pins and recent deletions, for its open view.
    pub fn message_actions(&self, dialog_key: &str) -> OmniResult<omni_types::MessageActionsView> {
        let _ = self.ensure_runtime_profile_active("message_actions")?;
        let dialog_key = self.stored_dialog_key(dialog_key)?;
        Ok(omni_types::MessageActionsView {
            mark: self.storage.message_actions_mark()?.unwrap_or(0),
            pinned: self.storage.pinned_messages(&dialog_key)?,
            deleted: self.storage.recent_deletions_in_dialog(&dialog_key)?,
            cleared_up_to_unix_ms: self.storage.chat_cleared_up_to(&dialog_key)?,
        })
    }

    fn do_and_say_to_group_as_json<T: serde::Serialize>(
        &self,
        group_id: &str,
        kind: GroupAppKindV1,
        event: &T,
        now: i64,
        here: impl FnOnce(&Storage) -> OmniResult<()>,
    ) -> OmniResult<()> {
        let payload = GroupAppPayloadV1 {
            message_id: crate::app_groups::random_group_message_id(),
            kind,
            body: serde_json::to_string(event).map_err(|e| OmniError::Internal(e.to_string()))?,
            authored_at_unix_ms: now,
            signature_b64: None,
            reply_to: None,
            mentions: Vec::new(),
        };
        crate::app_groups::act_and_say(&self.storage, group_id, &payload, here)?;
        self.flush_group_feed();
        Ok(())
    }

    pub(crate) fn send_unsent_actions_now(&self, dialog_key: &str) -> OmniResult<()> {
        let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
        // Not sent now (no link): it stays unsent and goes with the next link.
        if let Err(error) = send_unsent_chat_actions(&self.storage, &self.transport, dialog_key) {
            crate::omni_app_trace_log("chat/action", &format!("dialog={dialog_key} waits: {error}"));
        }
        Ok(())
    }
}

/// How long an action waits for the other side's word before it goes again; each time twice as long.
const ACTION_RETRY_FIRST_MS: i64 = 5_000;
const ACTION_RETRY_MAX_MS: i64 = 10 * 60_000;

/// A dialog's actions the other side has not taken: when they go again.
pub(crate) struct ActionRetry {
    /// The link they last went by and the newest of them: a new one of either starts the waits over.
    of: (u64, i64),
    at_unix_ms: i64,
    pause_ms: i64,
}

#[derive(Default)]
pub(crate) struct ActionRetries {
    looked_at_unix_ms: i64,
    dialogs: std::collections::HashMap<String, ActionRetry>,
}

/// Sends again what the other side has not said it took, while there is a link: a frame that went out on
/// a session or a link that was just being replaced is lost without an error
/// (docs/bugs/deleted-for-everyone-stayed-at-the-peer.md). Without a link nothing is sent — its start does.
pub(crate) fn resend_unsent_chat_actions(storage: &Storage, transport: &TransportManager, retries: &mut ActionRetries, now: i64) -> OmniResult<()> {
    if now.saturating_sub(retries.looked_at_unix_ms) < ACTION_RETRY_FIRST_MS {
        return Ok(());
    }
    retries.looked_at_unix_ms = now;
    let waiting = storage.dialogs_with_unsent_chat_actions()?;
    retries.dialogs.retain(|dialog_key, _| waiting.iter().any(|(waits, _)| waits == dialog_key));
    for (dialog_key, newest) in waiting {
        let Some(link) = linked_dialogs_of_chat(storage, transport, &dialog_key)?.first().map(|(_, link)| *link) else {
            continue;
        };
        let retry = retries.dialogs.entry(dialog_key.clone()).or_insert(ActionRetry { of: (0, 0), at_unix_ms: 0, pause_ms: 0 });
        if retry.of != (link, newest) {
            *retry = ActionRetry { of: (link, newest), at_unix_ms: now + ACTION_RETRY_FIRST_MS, pause_ms: ACTION_RETRY_FIRST_MS };
            continue;
        }
        if now < retry.at_unix_ms {
            continue;
        }
        retry.pause_ms = (retry.pause_ms * 2).min(ACTION_RETRY_MAX_MS);
        retry.at_unix_ms = now + retry.pause_ms;
        let sent = send_unsent_chat_actions(storage, transport, &dialog_key);
        crate::omni_app_trace_log("chat/action", &format!("dialog={dialog_key} not taken yet, sent again: {sent:?}"));
    }
    Ok(())
}

/// The dialogs of a chat's contact that have a link now — one per device — with the link's number.
fn linked_dialogs_of_chat(storage: &Storage, transport: &TransportManager, dialog_key: &str) -> OmniResult<Vec<(String, u64)>> {
    let Some(contact) = storage.resolve_contact_for_dialog(dialog_key)? else {
        return Ok(Vec::new());
    };
    if contact.relationship_state != omni_identity::ContactRelationshipState::Approved {
        return Ok(Vec::new());
    }
    Ok(storage
        .list_contact_device_dialogs(&contact.contact_id)?
        .into_iter()
        .filter_map(|device| transport.connection_snapshot_for_dialog(&device.dialog_key).map(|connection| (device.dialog_key, connection.link)))
        .collect())
}

/// Everything of this chat the other side has not taken: to each device of the contact with a link, or
/// by the chat's own dialog when none has one (the node may hold it for later).
fn send_unsent_chat_actions(storage: &Storage, transport: &TransportManager, dialog_key: &str) -> OmniResult<()> {
    let Some(contact) = storage.resolve_contact_for_dialog(dialog_key)? else {
        return Ok(());
    };
    let Some(remote_account_id) = contact.remote_account_id.as_ref() else {
        return Ok(());
    };
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    // Filed under a key the chat has since left.
    storage.rebind_chat_actions(dialog_key, &chat_dialog_key)?;
    let mut to: Vec<String> = linked_dialogs_of_chat(storage, transport, dialog_key)?.into_iter().map(|(key, _)| key).collect();
    if to.is_empty() {
        to.push(chat_dialog_key);
    }
    let mut result = Ok(());
    for device_dialog_key in to {
        // The session is read anew for each part: the one before moved it.
        for part in [crate::app_message_reactions::send_unsent_reactions_for_session, send_unsent_message_actions_for_session] {
            let Some(session) = storage.get_session_for_dialog(remote_account_id, &device_dialog_key)? else {
                continue;
            };
            if let Err(error) = part(storage, transport, &session, &device_dialog_key) {
                result = Err(error);
            }
        }
    }
    result
}

/// Tells the other side we took its action, so that it stops sending it. Lost, it is said again when the
/// action comes again.
pub(crate) fn say_action_taken(
    storage: &Storage,
    transport: &TransportManager,
    session: &omni_crypto::SessionRecord,
    dialog_key: &str,
    taken: omni_types::ChatActionTakenV1,
) {
    let said = omni_messaging::build_encrypted_logical_event_envelope(
        session,
        &omni_types::LogicalEventEnvelopeV1::chat_action_taken(taken.clone()),
        SecurityPayloadKind::ChatActionTaken,
        current_unix_ms(),
    )
    .and_then(|mut outgoing| {
        storage.store_session_record(&mut outgoing.updated_session)?;
        transport.send_wire_envelope_for_dialog_key(dialog_key, &outgoing.envelope)
    });
    crate::omni_app_trace_log("chat/action", &format!("dialog={dialog_key} took {taken:?} said={said:?}"));
}

/// The other side took an action of ours: it is settled.
pub(crate) fn receive_action_taken(storage: &Storage, dialog_key: &str, taken: &omni_types::ChatActionTakenV1) -> OmniResult<()> {
    use omni_types::ChatActionTakenV1 as Taken;
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    // Its word on this chat's actions only: a contact who knew another chat's id could settle that one.
    match taken {
        Taken::Deletion { message_id } if storage.unsent_message_deletions(&chat_dialog_key)?.iter().any(|d| &d.message_id == message_id) => {
            storage.mark_message_deletion_taken(message_id)
        }
        Taken::Pin { message_id, at_unix_ms } if storage.unsent_message_pins(&chat_dialog_key)?.iter().any(|p| &p.message_id == message_id) => {
            storage.mark_message_pin_taken(message_id, *at_unix_ms)
        }
        Taken::Reaction { message_id, at_unix_ms } if storage.unsent_reactions(&chat_dialog_key)?.iter().any(|(_, r)| &r.message_id == message_id) => {
            storage.mark_reaction_taken(message_id, *at_unix_ms)
        }
        Taken::Clear { up_to_unix_ms } => storage.mark_chat_clear_taken(&chat_dialog_key, *up_to_unix_ms),
        _ => Ok(()),
    }
}

/// A group line of ours, from this device or another of our account's.
fn line_is_of_my_account(storage: &Storage, group_id: &str, message_id: &str, direction: &ChatDirection) -> OmniResult<bool> {
    if *direction == ChatDirection::Outgoing {
        return Ok(true);
    }
    let Some(me) = storage.get_local_account()?.map(|a| a.descriptor.account_id.0) else {
        return Ok(false);
    };
    author_account_is(storage, group_id, message_id, &me)
}

fn author_account_is(storage: &Storage, group_id: &str, message_id: &str, account: &str) -> OmniResult<bool> {
    let Some(sender_pub) = storage.group_line_sender_pub(message_id)? else {
        return Ok(false);
    };
    Ok(storage.list_group_members(group_id)?.iter().any(|m| m.member_pub == sender_pub && m.account_id == account))
}

/// What we deleted, cleared or pinned and the other side has not taken yet. `dialog_key` is where the link
/// runs; the actions are filed under the chat's dialog. Sent, they still wait for its word.
pub(crate) fn send_unsent_message_actions_for_session(
    storage: &Storage,
    transport: &TransportManager,
    session: &omni_crypto::SessionRecord,
    dialog_key: &str,
) -> OmniResult<()> {
    if session.bootstrap_state != omni_crypto::SessionBootstrapState::Established {
        return Ok(());
    }
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    let mut session = session.clone();
    for deletion in storage.unsent_message_deletions(&chat_dialog_key)? {
        let mut outgoing = omni_messaging::build_encrypted_logical_event_envelope(
            &session,
            &omni_types::LogicalEventEnvelopeV1::message_delete(deletion.clone()),
            SecurityPayloadKind::MessageDelete,
            current_unix_ms(),
        )?;
        storage.store_session_record(&mut outgoing.updated_session)?;
        session = outgoing.updated_session.clone();
        transport.send_wire_envelope_for_dialog_key(dialog_key, &outgoing.envelope)?;
    }
    if let Some(clear) = storage.unsent_chat_clear(&chat_dialog_key)? {
        let mut outgoing = omni_messaging::build_encrypted_logical_event_envelope(
            &session,
            &omni_types::LogicalEventEnvelopeV1::chat_clear(clear.clone()),
            SecurityPayloadKind::ChatClear,
            current_unix_ms(),
        )?;
        storage.store_session_record(&mut outgoing.updated_session)?;
        session = outgoing.updated_session.clone();
        transport.send_wire_envelope_for_dialog_key(dialog_key, &outgoing.envelope)?;
    }
    for pin in storage.unsent_message_pins(&chat_dialog_key)? {
        let mut outgoing = omni_messaging::build_encrypted_logical_event_envelope(
            &session,
            &omni_types::LogicalEventEnvelopeV1::message_pin(pin.clone()),
            SecurityPayloadKind::MessagePin,
            current_unix_ms(),
        )?;
        storage.store_session_record(&mut outgoing.updated_session)?;
        session = outgoing.updated_session.clone();
        transport.send_wire_envelope_for_dialog_key(dialog_key, &outgoing.envelope)?;
    }
    Ok(())
}

/// A contact takes back a line of its own: never one of ours, never one of another conversation. A line
/// not here yet is taken back when it comes — if it is the contact's ([`apply_pending_message_deletes`]).
pub(crate) fn receive_message_delete(storage: &Storage, dialog_key: &str, event: &MessageDeleteV1) -> OmniResult<()> {
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    if storage.message_is_deleted(&event.message_id)? {
        // Said again: our word that it is gone was lost. A line left beside its tombstone goes now.
        return if storage.message_exists(&event.message_id)? { storage.delete_message_here(&event.message_id) } else { Ok(()) };
    }
    if !storage.message_exists(&event.message_id)? {
        return storage.record_message_delete_request(&event.message_id, &chat_dialog_key, "", "", event.at_unix_ms, current_unix_ms());
    }
    let message = storage.get_message(&event.message_id)?;
    // By the chat, not the key the line was filed under: the chat's key may have moved since.
    if storage.chat_dialog_key_for(&message.dialog_key)? != chat_dialog_key || message.direction != ChatDirection::Incoming {
        crate::omni_app_trace_log("chat/action", &format!("message={} is not the contact's to delete here", event.message_id));
        return Ok(());
    }
    storage.delete_message_for_good(&event.message_id, &chat_dialog_key, event.at_unix_ms, false)
}

/// Whose 1:1 chat this is; `None` for a group.
pub(crate) fn account_of_chat(storage: &Storage, chat_dialog_key: &str) -> OmniResult<Option<omni_identity::AccountId>> {
    if chat_dialog_key.starts_with(GROUP_DIALOG_PREFIX) {
        return Ok(None);
    }
    Ok(storage.resolve_contact_for_dialog(chat_dialog_key)?.and_then(|contact| contact.remote_account_id))
}

/// The lines go and the horizon rises as one: between them the tombstones are gone already, and a
/// history sync would bring back what they kept out.
pub(crate) fn clear_chat_and_raise_horizon(
    storage: &Storage,
    chat_dialog_key: &str,
    account: Option<&omni_identity::AccountId>,
    up_to: i64,
) -> OmniResult<usize> {
    storage.with_immediate_transaction("clear_chat_and_raise_horizon", |storage| {
        if let Some(account) = account {
            storage.raise_chat_history_horizon(account, up_to)?;
        }
        let cleared = storage.clear_chat_history_here(chat_dialog_key, up_to)?;
        if let Some(account) = account {
            storage.settle_history_check_after_clear(account, chat_dialog_key)?;
        }
        Ok(cleared)
    })
}

/// The other side of a 1:1 chat cleared it and asks us to clear our copy: the lines up to its time (no
/// later than now: a clock ahead must not take what is still to come), and the horizon with them.
pub(crate) fn receive_chat_clear(
    storage: &Storage,
    dialog_key: &str,
    from_account: &omni_identity::AccountId,
    event: &omni_types::ChatClearV1,
) -> OmniResult<()> {
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    let up_to = event.up_to_unix_ms.min(current_unix_ms());
    let cleared = take_clear_for_both(storage, &chat_dialog_key, from_account, up_to)?;
    crate::omni_app_trace_log("chat/clear", &format!("dialog={chat_dialog_key} lines={cleared} asked_by_peer=true"));
    Ok(())
}

/// The chat was cleared for both: the contact told us, or our other device did, whoever of the two
/// cleared it. Noted for the devices of ours that have not heard: the contact stops asking once one of
/// them did it.
pub(crate) fn take_clear_for_both(storage: &Storage, chat_dialog_key: &str, account: &omni_identity::AccountId, up_to: i64) -> OmniResult<usize> {
    storage.with_immediate_transaction("take_clear_for_both", |storage| {
        if !storage.note_cleared_for_both(&account.0, up_to)? {
            return Ok(0);
        }
        clear_chat_and_raise_horizon(storage, chat_dialog_key, Some(account), up_to)
    })
}

/// An incoming line `message_id` for `dialog_key` names a message that is already here in another
/// chat, or one of ours: the incoming one must not touch it. The id is the sender's, and a contact or
/// a group member who knew another chat's id used to re-point its file, its sender, or attach a file
/// to it (security review 2026-11-09, F2). The same line of the same chat again is a resend — not
/// refused here; what is stored for it does not change.
pub(crate) fn message_id_taken_elsewhere(storage: &Storage, message_id: &str, dialog_key: &str) -> OmniResult<bool> {
    if !storage.message_exists(message_id)? {
        return Ok(false);
    }
    let message = storage.get_message(message_id)?;
    let taken = message.direction != ChatDirection::Incoming || message.dialog_key != storage.chat_dialog_key_for(dialog_key)?;
    if taken {
        crate::omni_app_trace_log("recv/message-id", &format!("message={message_id} is another chat's or ours: incoming copy dropped"));
    }
    Ok(taken)
}

/// May the one who asked delete `message_id` (here now)? The same rule as for a line that was here when
/// the deletion came: in a 1:1 chat the contact, its own lines only; in a group the line's author — by
/// its card or its account — or another device of ours, our own lines.
fn may_delete(storage: &Storage, message_id: &str, dialog_key: &str, requester_pub: &str, requester_account: &str) -> OmniResult<bool> {
    let message = storage.get_message(message_id)?;
    if message.dialog_key != dialog_key {
        return Ok(false);
    }
    let Some(group_id) = dialog_key.strip_prefix(GROUP_DIALOG_PREFIX) else {
        return Ok(requester_pub.is_empty() && message.direction == ChatDirection::Incoming);
    };
    let by_card = !requester_pub.is_empty() && storage.group_line_sender_pub(message_id)?.as_deref() == Some(requester_pub);
    let by_account = !requester_account.is_empty() && author_account_is(storage, group_id, message_id, requester_account)?;
    let from_my_other_device = message.direction == ChatDirection::Outgoing
        && !requester_account.is_empty()
        && storage.get_local_account()?.is_some_and(|a| a.descriptor.account_id.0 == requester_account);
    Ok(by_card || by_account || from_my_other_device)
}

/// A line just came: a deletion asked for it before it was here takes it back now, if the one who
/// asked may (`may_delete`). A deletion by anyone else is dropped — it used to stand as a tombstone,
/// so a member who knew a line's id could keep it from those it had not reached yet (audit
/// 2026-11-09, F07). Call after the line is stored with its author.
pub(crate) fn apply_pending_message_deletes(storage: &Storage, message_id: &str) -> OmniResult<bool> {
    let requests = storage.take_message_delete_requests(message_id)?;
    if requests.is_empty() || !storage.message_exists(message_id)? {
        return Ok(false);
    }
    for (dialog_key, requester_pub, requester_account, at_unix_ms) in requests {
        if may_delete(storage, message_id, &dialog_key, &requester_pub, &requester_account)? {
            storage.delete_message_for_good(message_id, &dialog_key, at_unix_ms, false)?;
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn receive_message_pin(storage: &Storage, dialog_key: &str, event: &MessagePinV1) -> OmniResult<()> {
    let chat_dialog_key = storage.chat_dialog_key_for(dialog_key)?;
    storage.set_message_pin(&event.message_id, &chat_dialog_key, event.pinned, event.at_unix_ms, false, current_unix_ms())?;
    Ok(())
}

/// What our own device deleted in a chat: the same lines go here, and sync stops handing them over.
pub(crate) fn receive_own_device_deletions(storage: &Storage, message_ids: &[String], now_unix_ms: i64) -> OmniResult<()> {
    for id in message_ids {
        if storage.message_exists(id)? {
            let message = storage.get_message(id)?;
            storage.delete_message_for_good(id, &message.dialog_key, now_unix_ms, false)?;
        } else if !storage.message_is_deleted(id)? {
            // Not here yet: the tombstone all the same (our own device says so), so a copy that
            // comes later — from a device behind on sync — does not bring the line back. Nothing was
            // kept, and the line came back (blind audit 2026-11-13, pass 22).
            storage.record_message_deletion(id, "", now_unix_ms, false)?;
        }
    }
    Ok(())
}

/// A member takes back a line of their own; the card says who is asking.
pub(crate) fn receive_group_delete(storage: &Storage, dialog_key: &str, sender: &MemberCard, payload: &GroupAppPayloadV1) -> OmniResult<()> {
    let event: MessageDeleteV1 = serde_json::from_str(&payload.body).map_err(|e| OmniError::InvalidInput(format!("group delete: {e}")))?;
    omni_protocol::validate_message_delete_v1(&event)?;
    if !storage.message_exists(&event.message_id)? {
        return storage.record_message_delete_request(
            &event.message_id,
            dialog_key,
            &sender.member_pub,
            &sender.account_id,
            event.at_unix_ms,
            current_unix_ms(),
        );
    }
    if !may_delete(storage, &event.message_id, dialog_key, &sender.member_pub, &sender.account_id)? {
        return Ok(());
    }
    storage.delete_message_for_good(&event.message_id, dialog_key, event.at_unix_ms, false)
}

pub(crate) fn receive_group_pin(storage: &Storage, dialog_key: &str, payload: &GroupAppPayloadV1) -> OmniResult<()> {
    let event: MessagePinV1 = serde_json::from_str(&payload.body).map_err(|e| OmniError::InvalidInput(format!("group pin: {e}")))?;
    omni_protocol::validate_message_pin_v1(&event)?;
    storage.set_message_pin(&event.message_id, dialog_key, event.pinned, event.at_unix_ms, false, current_unix_ms())?;
    Ok(())
}
