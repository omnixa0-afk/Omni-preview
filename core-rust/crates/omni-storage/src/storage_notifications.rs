// Notifications (docs/decisions/notifications.md): the profile's general settings and each chat's own
// (muted until when, its own sound). A chat is its `dialog_key`, 1:1 and group alike.

/// What a notification shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPreview {
    /// The chat, the sender and the text.
    #[default]
    Full,
    /// The chat and the sender, no text.
    Name,
    /// «Новое сообщение» only.
    Nothing,
}

impl NotificationPreview {
    fn as_db(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Name => "name",
            Self::Nothing => "nothing",
        }
    }

    fn from_db(value: &str) -> Self {
        match value {
            "name" => Self::Name,
            "nothing" => Self::Nothing,
            _ => Self::Full,
        }
    }
}

/// A sound's id as the shell names its sounds (`message-barkhat`, `incoming-puls`), or [`NO_SOUND`].
pub const NO_SOUND: &str = "none";

/// The profile's general notification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationSettings {
    pub private_chats: bool,
    pub groups: bool,
    /// The incoming call's own window over other windows when Omni is not in front (1:1 and groups);
    /// off — the call rings only inside Omni's window.
    pub calls: bool,
    pub preview: NotificationPreview,
    pub message_sound: String,
    pub incoming_call_sound: String,
    pub outgoing_call_sound: String,
    /// Groups have their own set (the maintainers' choice): a group's line, a group call starting, our
    /// group call waiting for others.
    pub group_message_sound: String,
    pub group_incoming_call_sound: String,
    pub group_outgoing_call_sound: String,
    /// A sound for a message while Omni's window is active (not for the chat open in it).
    pub sound_when_open: bool,
    /// Windows notifications in the corner of the screen; off — only the sound and the taskbar.
    pub popups: bool,
    /// Every sound: messages, ringtones, the waiting tone; off — silent, the notifications stay.
    pub sounds: bool,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        // The maintainers' choice (2026-12-13).
        Self {
            private_chats: true,
            groups: true,
            calls: true,
            preview: NotificationPreview::Full,
            message_sound: "message-barkhat".into(),
            incoming_call_sound: "incoming-puls".into(),
            outgoing_call_sound: "outgoing-fetr".into(),
            group_message_sound: "message-bambuk".into(),
            group_incoming_call_sound: "incoming-orbita".into(),
            group_outgoing_call_sound: "outgoing-oreol".into(),
            sound_when_open: true,
            popups: true,
            sounds: true,
        }
    }
}

/// One chat's own settings. Nothing set — the chat follows the general settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChatNotificationSettings {
    /// Muted until this moment; `i64::MAX` — until turned back on.
    pub muted_until_unix_ms: Option<i64>,
    /// Its own message sound instead of the general one.
    pub sound: Option<String>,
}

impl ChatNotificationSettings {
    pub fn muted_at(&self, now_unix_ms: i64) -> bool {
        self.muted_until_unix_ms.is_some_and(|until| until > now_unix_ms)
    }
}

/// A sound id: lowercase letters, digits and `-`, up to 32.
pub fn valid_sound_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 32 && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

impl Storage {
    pub fn notification_settings(&self) -> OmniResult<NotificationSettings> {
        let profile_id = self.require_active_profile_id()?;
        let row = self
            .connection
            .query_row(
                "SELECT private_chats, groups, calls, preview, message_sound, incoming_call_sound, outgoing_call_sound, sound_when_open,
                        group_message_sound, group_incoming_call_sound, group_outgoing_call_sound, popups, sounds
                 FROM notification_settings WHERE profile_id = ?1",
                params![profile_id.0],
                |row| {
                    Ok(NotificationSettings {
                        private_chats: row.get::<_, i64>(0)? != 0,
                        groups: row.get::<_, i64>(1)? != 0,
                        calls: row.get::<_, i64>(2)? != 0,
                        preview: NotificationPreview::from_db(&row.get::<_, String>(3)?),
                        message_sound: row.get(4)?,
                        incoming_call_sound: row.get(5)?,
                        outgoing_call_sound: row.get(6)?,
                        sound_when_open: row.get::<_, i64>(7)? != 0,
                        group_message_sound: row.get(8)?,
                        group_incoming_call_sound: row.get(9)?,
                        group_outgoing_call_sound: row.get(10)?,
                        popups: row.get::<_, i64>(11)? != 0,
                        sounds: row.get::<_, i64>(12)? != 0,
                    })
                },
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(row.unwrap_or_default())
    }

    pub fn set_notification_settings(&self, settings: &NotificationSettings) -> OmniResult<()> {
        for sound in [
            &settings.message_sound,
            &settings.incoming_call_sound,
            &settings.outgoing_call_sound,
            &settings.group_message_sound,
            &settings.group_incoming_call_sound,
            &settings.group_outgoing_call_sound,
        ] {
            if !valid_sound_id(sound) {
                return Err(OmniError::InvalidInput(format!("not a sound: {sound}")));
            }
        }
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO notification_settings
                    (profile_id, private_chats, groups, calls, preview, message_sound, incoming_call_sound, outgoing_call_sound, sound_when_open,
                     group_message_sound, group_incoming_call_sound, group_outgoing_call_sound, popups, sounds)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT (profile_id) DO UPDATE SET
                    private_chats = excluded.private_chats, groups = excluded.groups, calls = excluded.calls,
                    preview = excluded.preview, message_sound = excluded.message_sound,
                    incoming_call_sound = excluded.incoming_call_sound,
                    outgoing_call_sound = excluded.outgoing_call_sound, sound_when_open = excluded.sound_when_open,
                    group_message_sound = excluded.group_message_sound,
                    group_incoming_call_sound = excluded.group_incoming_call_sound,
                    group_outgoing_call_sound = excluded.group_outgoing_call_sound,
                    popups = excluded.popups, sounds = excluded.sounds",
                params![
                    profile_id.0,
                    i64::from(settings.private_chats),
                    i64::from(settings.groups),
                    i64::from(settings.calls),
                    settings.preview.as_db(),
                    settings.message_sound,
                    settings.incoming_call_sound,
                    settings.outgoing_call_sound,
                    i64::from(settings.sound_when_open),
                    settings.group_message_sound,
                    settings.group_incoming_call_sound,
                    settings.group_outgoing_call_sound,
                    i64::from(settings.popups),
                    i64::from(settings.sounds),
                ],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    pub fn chat_notification_settings(&self, dialog_key: &str) -> OmniResult<ChatNotificationSettings> {
        let profile_id = self.require_active_profile_id()?;
        let row = self
            .connection
            .query_row(
                "SELECT muted_until_unix_ms, sound FROM notification_chat_settings WHERE profile_id = ?1 AND dialog_key = ?2",
                params![profile_id.0, dialog_key],
                |row| Ok(ChatNotificationSettings { muted_until_unix_ms: row.get(0)?, sound: row.get(1)? }),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(row.unwrap_or_default())
    }

    /// Keep a chat's own settings; nothing set removes its row.
    pub fn set_chat_notification_settings(&self, dialog_key: &str, settings: &ChatNotificationSettings) -> OmniResult<()> {
        if settings.sound.as_deref().is_some_and(|sound| !valid_sound_id(sound)) {
            return Err(OmniError::InvalidInput("not a sound".into()));
        }
        if dialog_key.trim().is_empty() {
            return Err(OmniError::InvalidInput("no chat".into()));
        }
        let profile_id = self.require_active_profile_id()?;
        if *settings == ChatNotificationSettings::default() {
            self.connection
                .execute(
                    "DELETE FROM notification_chat_settings WHERE profile_id = ?1 AND dialog_key = ?2",
                    params![profile_id.0, dialog_key],
                )
                .map_err(map_sqlite_error)?;
            return Ok(());
        }
        self.connection
            .execute(
                "INSERT INTO notification_chat_settings (profile_id, dialog_key, muted_until_unix_ms, sound) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (profile_id, dialog_key) DO UPDATE SET
                    muted_until_unix_ms = excluded.muted_until_unix_ms, sound = excluded.sound",
                params![profile_id.0, dialog_key, settings.muted_until_unix_ms, settings.sound],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// The chats muted at `now_unix_ms` (the chat list marks them).
    pub fn muted_dialogs(&self, now_unix_ms: i64) -> OmniResult<std::collections::HashSet<String>> {
        let profile_id = self.require_active_profile_id()?;
        let mut statement = self
            .connection
            .prepare("SELECT dialog_key FROM notification_chat_settings WHERE profile_id = ?1 AND muted_until_unix_ms > ?2")
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map(params![profile_id.0, now_unix_ms], |row| row.get::<_, String>(0))
            .map_err(map_sqlite_error)?;
        rows.collect::<Result<std::collections::HashSet<_>, _>>().map_err(map_sqlite_error)
    }
}
