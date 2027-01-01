// What was done in chats, for our own other devices (docs/decisions/own-devices-chat-state.md): a line
// deleted, pinned or reacted to, a chat cleared for both, how far a chat is read, a group left. The table
// holds no state, only that something changed and in what order; what goes across is the state as it is
// when it is sent. Each device takes the changes in that order and says up to where, so one that was
// away for any time misses nothing. What it takes becomes a change of its own, and so reaches the
// devices that never meet the one it came from; told what it already holds, a device changes nothing,
// and the round ends there.

const CHAT_STATE_TAKEN_PREFIX: &str = "chat_state_taken:";
/// Profile meta: up to when the chat with this account was cleared for both, by either side.
const CLEARED_FOR_BOTH_PREFIX: &str = "chat_cleared_for_both:";
/// Profile meta, per group: `left:<unix ms>` or `in:<unix ms>`, the person's own last word.
const GROUP_PRESENCE_PREFIX: &str = "group_presence:";

const CHANGED_DELETION: &str = "deletion";
const CHANGED_PIN: &str = "pin";
const CHANGED_REACTION: &str = "reaction";
const CHANGED_CLEAR: &str = "clear";
const CHANGED_READ: &str = "read";
const CHANGED_GROUP: &str = "group";

fn read_group_presence(value: &str) -> Option<(bool, i64)> {
    let (word, at) = value.split_once(':')?;
    Some((word == "left", at.parse().ok()?))
}

impl Storage {
    /// `item`: the message, the chat's dialog (read), the contact's account (clear) or the group.
    fn note_chat_state_change(&self, kind: &str, item: &str, reactor: &str) -> OmniResult<()> {
        let profile_id = self.resolve_transition_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO chat_state_changes (profile_id, kind, item, reactor, seq)
                 VALUES (?1, ?2, ?3, ?4, COALESCE((SELECT MAX(seq) FROM chat_state_changes WHERE profile_id = ?1), 0) + 1)
                 ON CONFLICT (profile_id, kind, item, reactor) DO UPDATE SET seq = excluded.seq",
                params![profile_id.0, kind, item, reactor],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// The changes after `after_seq`, at most `limit` of them, each as it stands now, and the last one
    /// looked at. A change with nothing left behind it (its line is gone) is passed over.
    pub fn chat_state_after(&self, after_seq: i64, limit: usize) -> OmniResult<(i64, Vec<omni_types::ChatStateItemV1>)> {
        let profile_id = self.resolve_transition_profile_id()?;
        let changes: Vec<(String, String, String, i64)> = {
            let mut statement = self
                .connection
                .prepare_cached("SELECT kind, item, reactor, seq FROM chat_state_changes WHERE profile_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3")
                .map_err(map_sqlite_error)?;
            let rows = statement
                .query_map(params![profile_id.0, after_seq, limit as i64], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map_err(map_sqlite_error)?;
            rows.collect::<Result<_, _>>().map_err(map_sqlite_error)?
        };
        let mut through = after_seq;
        let mut items = Vec::new();
        for (kind, item, reactor, seq) in changes {
            items.extend(self.chat_state_now(&profile_id, &kind, &item, &reactor)?);
            through = seq;
        }
        Ok((through, items))
    }

    fn chat_state_now(&self, profile_id: &LocalProfileId, kind: &str, item: &str, reactor: &str) -> OmniResult<Option<omni_types::ChatStateItemV1>> {
        use omni_types::ChatStateItemV1 as Item;
        Ok(match kind {
            CHANGED_DELETION => self
                .connection
                .query_row(
                    "SELECT at_unix_ms FROM message_deletions WHERE profile_id = ?1 AND message_id = ?2",
                    params![profile_id.0, item],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sqlite_error)?
                .map(|at_unix_ms| Item::Deleted(omni_types::MessageDeleteV1 { message_id: item.to_string(), at_unix_ms })),
            CHANGED_PIN => {
                let pin: Option<(String, i64, i64)> = self
                    .connection
                    .query_row(
                        "SELECT dialog_key, pinned, at_unix_ms FROM message_pins WHERE profile_id = ?1 AND message_id = ?2",
                        params![profile_id.0, item],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(map_sqlite_error)?;
                match pin {
                    Some((dialog_key, pinned, at_unix_ms)) => self.contact_account_of_dialog(&dialog_key)?.map(|chat_account_id| Item::Pin {
                        chat_account_id,
                        pin: omni_types::MessagePinV1 { message_id: item.to_string(), pinned: pinned != 0, at_unix_ms },
                    }),
                    None => None,
                }
            }
            CHANGED_REACTION => self
                .connection
                .query_row(
                    "SELECT emoji, at_unix_ms FROM message_reactions WHERE profile_id = ?1 AND message_id = ?2 AND reactor = ?3",
                    params![profile_id.0, item, reactor],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(map_sqlite_error)?
                .map(|(emoji, at_unix_ms)| Item::Reaction {
                    reactor_account_id: reactor.to_string(),
                    reaction: omni_types::ReactionV1 { message_id: item.to_string(), emoji, at_unix_ms },
                }),
            CHANGED_CLEAR => match self.cleared_for_both_up_to(item)? {
                0 => None,
                up_to_unix_ms => Some(Item::ClearedForBoth { chat_account_id: item.to_string(), up_to_unix_ms }),
            },
            CHANGED_READ => {
                let through_unix_ms = self.read_through(item)?;
                let chat = if item.starts_with("group:") { Some(item.to_string()) } else { self.contact_account_of_dialog(item)? };
                chat.filter(|_| through_unix_ms > 0).map(|chat| Item::Read { chat, through_unix_ms })
            }
            CHANGED_GROUP => self
                .group_presence(item)?
                .map(|(left, at_unix_ms)| Item::Group { group_id: item.to_string(), left, at_unix_ms }),
            _ => None,
        })
    }

    fn contact_account_of_dialog(&self, dialog_key: &str) -> OmniResult<Option<String>> {
        Ok(self.resolve_contact_for_dialog(dialog_key)?.and_then(|contact| contact.remote_account_id).map(|account| account.0))
    }

    /// Up to where `device_id` said it took our changes.
    pub fn chat_state_taken_by(&self, device_id: &DeviceId) -> OmniResult<i64> {
        Ok(self.get_profile_meta(&format!("{CHAT_STATE_TAKEN_PREFIX}{}", device_id.0))?.and_then(|value| value.parse().ok()).unwrap_or(0))
    }

    pub fn note_chat_state_taken(&self, device_id: &DeviceId, through_seq: i64) -> OmniResult<()> {
        if through_seq <= self.chat_state_taken_by(device_id)? {
            return Ok(());
        }
        self.upsert_profile_meta(&format!("{CHAT_STATE_TAKEN_PREFIX}{}", device_id.0), &through_seq.to_string())
    }

    /// Whether the person left the group or came into it, and when: what they did last, on any device
    /// of theirs. `None`: neither is known.
    pub fn group_presence(&self, group_id: &str) -> OmniResult<Option<(bool, i64)>> {
        Ok(self.get_profile_meta(&format!("{GROUP_PRESENCE_PREFIX}{group_id}"))?.as_deref().and_then(read_group_presence))
    }

    /// `false`: something later is known already.
    pub fn note_group_presence(&self, group_id: &str, left: bool, at_unix_ms: i64) -> OmniResult<bool> {
        if self.group_presence(group_id)?.is_some_and(|(_, known)| known >= at_unix_ms) {
            return Ok(false);
        }
        let word = if left { "left" } else { "in" };
        self.upsert_profile_meta(&format!("{GROUP_PRESENCE_PREFIX}{group_id}"), &format!("{word}:{at_unix_ms}"))?;
        self.note_chat_state_change(CHANGED_GROUP, group_id, "")?;
        Ok(true)
    }

    /// The groups the person left, on whichever device.
    pub fn list_groups_left(&self) -> OmniResult<Vec<String>> {
        Ok(self
            .list_profile_meta(GROUP_PRESENCE_PREFIX)?
            .into_iter()
            .filter(|(_, value)| read_group_presence(value).is_some_and(|(left, _)| left))
            .map(|(group_id, _)| group_id)
            .collect())
    }

    /// Up to when our chat was cleared for both (0: never).
    pub fn cleared_for_both_up_to(&self, account_id: &str) -> OmniResult<i64> {
        Ok(self.get_profile_meta(&format!("{CLEARED_FOR_BOTH_PREFIX}{account_id}"))?.and_then(|value| value.parse().ok()).unwrap_or(0))
    }

    /// `false`: as much was cleared for both already.
    pub fn note_cleared_for_both(&self, account_id: &str, up_to_unix_ms: i64) -> OmniResult<bool> {
        if up_to_unix_ms <= self.cleared_for_both_up_to(account_id)? {
            return Ok(false);
        }
        self.upsert_profile_meta(&format!("{CLEARED_FOR_BOTH_PREFIX}{account_id}"), &up_to_unix_ms.to_string())?;
        self.note_chat_state_change(CHANGED_CLEAR, account_id, "")?;
        Ok(true)
    }

    /// A pin or a reaction our other device holds may be of a line that has not come here yet: it is kept
    /// for it. `false`: the line is of another chat here, or deleted here.
    fn own_device_may_speak_of(&self, message_id: &str, dialog_key: Option<&str>) -> OmniResult<bool> {
        if self.message_is_deleted(message_id)? {
            return Ok(false);
        }
        let here: Option<String> = self
            .connection
            .query_row(
                "SELECT dialog_key FROM messages WHERE id = ?1 AND profile_id = ?2",
                params![message_id, self.resolve_transition_profile_id()?.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(match (here, dialog_key) {
            (Some(here), Some(dialog_key)) => here == dialog_key,
            _ => true,
        })
    }

    pub fn take_pin_from_own_device(&self, dialog_key: &str, pin: &omni_types::MessagePinV1, now_unix_ms: i64) -> OmniResult<bool> {
        if !self.own_device_may_speak_of(&pin.message_id, Some(dialog_key))? {
            return Ok(false);
        }
        self.store_message_pin(&pin.message_id, dialog_key, pin.pinned, pin.at_unix_ms, false, now_unix_ms)
    }

    pub fn take_reaction_from_own_device(&self, reactor: &str, mine: bool, reaction: &omni_types::ReactionV1, now_unix_ms: i64) -> OmniResult<bool> {
        if !self.own_device_may_speak_of(&reaction.message_id, None)? {
            return Ok(false);
        }
        let changed = self.store_message_reaction(&reaction.message_id, reactor, mine, &reaction.emoji, reaction.at_unix_ms, false, now_unix_ms)?;
        if changed {
            self.note_chat_state_change(CHANGED_REACTION, &reaction.message_id, reactor)?;
        }
        Ok(changed)
    }
}
