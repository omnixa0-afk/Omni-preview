//! Notifications of messages (docs/decisions/notifications.md). Where a message from someone else is
//! written for the first time, a raw event is queued for the profile; the shell waits for a change
//! ([`wait_for_notification_change`]) and takes the queue ([`OmniApp::take_notifications`]). What is
//! shown is decided on taking, from the database: a chat muted, private chats or groups off, what the
//! notification shows, which sound. A muted group still notifies a line that names us, as Telegram does.
//! Calls are not here: the shell shows a ringing call from the call state itself (its own window).

use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, OnceLock};

use omni_storage::{ChatNotificationSettings, NotificationPreview, NotificationSettings, Storage, NO_SOUND};
use omni_types::OmniResult;
use serde::{Deserialize, Serialize};

use crate::OmniApp;

/// Events kept per profile until the shell takes them; older ones fall out.
const QUEUE_LIMIT: usize = 200;
/// How long a chat is muted for, by the menu's choices.
pub const MUTE_FOREVER: i64 = i64::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RawNote {
    Message { dialog_key: String, message_id: String },
    /// Little room on the disk: these bytes are free.
    LowDisk { free_bytes: u64 },
}

/// The queues by profile database, and a process-wide change counter the shell waits on.
static NOTIFICATIONS: OnceLock<Mutex<HashMap<String, VecDeque<RawNote>>>> = OnceLock::new();
static NOTIFICATION_CHANGES: (Mutex<u64>, Condvar) = (Mutex::new(0), Condvar::new());

fn queues() -> std::sync::MutexGuard<'static, HashMap<String, VecDeque<RawNote>>> {
    NOTIFICATIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn push(db_path: &str, note: RawNote) {
    {
        let mut map = queues();
        let queue = map.entry(db_path.to_string()).or_default();
        if queue.len() >= QUEUE_LIMIT {
            queue.pop_front();
        }
        queue.push_back(note);
    }
    if let Ok(mut revision) = NOTIFICATION_CHANGES.0.lock() {
        *revision = revision.wrapping_add(1);
        NOTIFICATION_CHANGES.1.notify_all();
    }
}

/// A message from someone else was written in a chat for the first time.
pub(crate) fn note_message(db_path: &str, dialog_key: &str, message_id: &str) {
    push(db_path, RawNote::Message { dialog_key: dialog_key.to_string(), message_id: message_id.to_string() });
}

/// Little room left on the profile's disk (`app_disk_pressure`).
pub(crate) fn note_low_disk(db_path: &str, free_bytes: u64) {
    push(db_path, RawNote::LowDisk { free_bytes });
}

/// Block until a notification was queued after revision `since`, or `timeout` passes; returns the
/// current revision. Process-wide: a spurious wake only makes the shell take an empty queue.
pub fn wait_for_notification_change(since: u64, timeout: std::time::Duration) -> u64 {
    let Ok(guard) = NOTIFICATION_CHANGES.0.lock() else {
        return since;
    };
    match NOTIFICATION_CHANGES.1.wait_timeout_while(guard, timeout, |revision| *revision == since) {
        Ok((revision, _)) => *revision,
        Err(_) => since,
    }
}

pub(crate) fn clear_notifications_for_profile(db_path: &str) {
    queues().remove(db_path);
}

/// One notification, ready to show.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationView {
    pub dialog_key: String,
    pub is_group: bool,
    /// The chat: the contact's name or the group's (an [`omni_types::ui_text`] when it has none).
    pub title: String,
    /// Who wrote, in a group (shown as «Имя: текст»); `None` in a 1:1 chat or when hidden.
    pub sender: Option<String>,
    /// What to show under the title (`None` — show «Новое сообщение»); the shell reads it with
    /// `Loc.Core`: a member's words as they are, or an [`omni_types::ui_text`] («Фото»).
    pub text: Option<String>,
    /// The sound to play (`None` — silent).
    pub sound: Option<String>,
    pub message_id: String,
    /// A muted group's line that names us.
    pub mention: bool,
    /// Not a message but a warning: little room on the disk, these bytes are free. The rest is empty.
    pub low_disk_free_bytes: Option<u64>,
}

/// Settings of one chat as the shell shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNotificationView {
    pub dialog_key: String,
    pub muted: bool,
    pub muted_until_unix_ms: Option<i64>,
    pub sound: Option<String>,
}

impl OmniApp {
    /// Take what was queued since the last take, as the shell shows it (muted and turned-off ones are
    /// dropped here).
    pub fn take_notifications(&self) -> OmniResult<Vec<NotificationView>> {
        let _ = self.ensure_runtime_profile_active("take_notifications")?;
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let raw: Vec<RawNote> = queues().get_mut(&db_path).map(|queue| queue.drain(..).collect()).unwrap_or_default();
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let settings = self.storage.notification_settings()?;
        let now = crate::current_unix_ms();
        let mut shown = Vec::new();
        for note in raw {
            let (dialog_key, message_id) = match &note {
                RawNote::Message { dialog_key, message_id } => (dialog_key, message_id),
                RawNote::LowDisk { free_bytes } => {
                    shown.push(NotificationView { low_disk_free_bytes: Some(*free_bytes), ..Default::default() });
                    continue;
                }
            };
            match message_view(&self.storage, &settings, now, dialog_key, message_id) {
                Ok(Some(view)) => shown.push(view),
                Ok(None) => {}
                Err(error) => crate::omni_app_trace_log("notify/skip", &format!("error={error}")),
            }
        }
        Ok(shown)
    }

    pub fn notification_settings(&self) -> OmniResult<NotificationSettings> {
        let _ = self.ensure_runtime_profile_active("notification_settings")?;
        self.storage.notification_settings()
    }

    pub fn set_notification_settings(&self, settings: &NotificationSettings) -> OmniResult<NotificationSettings> {
        let _ = self.ensure_runtime_profile_active("set_notification_settings")?;
        self.storage.set_notification_settings(settings)?;
        self.storage.notification_settings()
    }

    pub fn chat_notifications(&self, dialog_key: &str) -> OmniResult<ChatNotificationView> {
        let _ = self.ensure_runtime_profile_active("chat_notifications")?;
        let dialog_key = self.storage.chat_dialog_key_for(dialog_key.trim())?;
        let settings = self.storage.chat_notification_settings(&dialog_key)?;
        Ok(chat_view(dialog_key, &settings))
    }

    /// Mute a chat for `minutes` (`None` — until turned back on), or turn it back on (`Some(0)`).
    pub fn mute_chat(&self, dialog_key: &str, minutes: Option<u32>) -> OmniResult<ChatNotificationView> {
        let _ = self.ensure_runtime_profile_active("mute_chat")?;
        let dialog_key = self.storage.chat_dialog_key_for(dialog_key.trim())?;
        let mut settings = self.storage.chat_notification_settings(&dialog_key)?;
        settings.muted_until_unix_ms = match minutes {
            None => Some(MUTE_FOREVER),
            Some(0) => None,
            Some(minutes) => Some(crate::current_unix_ms().saturating_add(i64::from(minutes) * 60_000)),
        };
        self.storage.set_chat_notification_settings(&dialog_key, &settings)?;
        Ok(chat_view(dialog_key, &settings))
    }

    /// A chat's own message sound (`None` — the general one).
    pub fn set_chat_sound(&self, dialog_key: &str, sound: Option<String>) -> OmniResult<ChatNotificationView> {
        let _ = self.ensure_runtime_profile_active("set_chat_sound")?;
        let dialog_key = self.storage.chat_dialog_key_for(dialog_key.trim())?;
        let mut settings = self.storage.chat_notification_settings(&dialog_key)?;
        settings.sound = sound.filter(|sound| !sound.is_empty());
        self.storage.set_chat_notification_settings(&dialog_key, &settings)?;
        Ok(chat_view(dialog_key, &settings))
    }

    /// The chats muted now (the chat list marks them).
    pub fn muted_chats(&self) -> OmniResult<Vec<String>> {
        let _ = self.ensure_runtime_profile_active("muted_chats")?;
        let mut muted: Vec<String> = self.storage.muted_dialogs(crate::current_unix_ms())?.into_iter().collect();
        muted.sort();
        Ok(muted)
    }
}

fn chat_view(dialog_key: String, settings: &ChatNotificationSettings) -> ChatNotificationView {
    ChatNotificationView {
        muted: settings.muted_at(crate::current_unix_ms()),
        dialog_key,
        muted_until_unix_ms: settings.muted_until_unix_ms,
        sound: settings.sound.clone(),
    }
}

fn group_id_of(dialog_key: &str) -> Option<&str> {
    dialog_key.strip_prefix("group:")
}

/// The contact's name as the chat list shows it.
fn contact_title(storage: &Storage, dialog_key: &str) -> OmniResult<Option<String>> {
    Ok(storage.resolve_contact_for_dialog(dialog_key)?.map(|contact| {
        contact.shown_name().map(str::to_string).unwrap_or_else(|| omni_types::ui_text("Контакт", &[]))
    }))
}

/// What a line is, when it has no text of its own: an [`omni_types::ui_text`].
fn describe_attachment(attachment: &omni_types::AttachmentRecord) -> String {
    let mime = attachment.mime_type.as_deref().unwrap_or_default();
    if mime.starts_with("image/") {
        omni_types::ui_text("Фото", &[])
    } else if mime.starts_with("audio/") {
        omni_types::ui_text("Голосовое сообщение", &[])
    } else if mime.starts_with("video/") {
        omni_types::ui_text("Видео", &[])
    } else {
        omni_types::ui_text("Файл: {0}", &[&attachment.file_name])
    }
}

fn message_view(
    storage: &Storage,
    settings: &NotificationSettings,
    now: i64,
    dialog_key: &str,
    message_id: &str,
) -> OmniResult<Option<NotificationView>> {
    let Ok(message) = storage.get_message(message_id) else {
        return Ok(None); // taken back before it was shown
    };
    if storage.message_is_deleted(message_id)? {
        return Ok(None);
    }
    let chat = storage.chat_notification_settings(dialog_key)?;
    let group = group_id_of(dialog_key).map(str::to_string);
    let (title, sender, mention) = match &group {
        Some(group_id) => {
            let Some(record) = storage.get_group(group_id)? else {
                return Ok(None);
            };
            let meta = storage.get_group_message_meta(group_id, message_id)?;
            if meta.as_ref().is_some_and(|meta| meta.kind == "system") {
                return Ok(None);
            }
            let own = storage.get_local_account()?.map(|account| account.descriptor.account_id.0).unwrap_or_default();
            let mention = !own.is_empty() && storage.message_mentions(message_id)?.contains(&own);
            (record.name, meta.map(|meta| meta.sender_name).filter(|name| !name.is_empty()), mention)
        }
        None => match contact_title(storage, dialog_key)? {
            Some(title) => (title, None, false),
            None => return Ok(None),
        },
    };
    let on_for_kind = if group.is_some() { settings.groups } else { settings.private_chats };
    if !on_for_kind && !mention {
        return Ok(None);
    }
    if chat.muted_at(now) && !mention {
        return Ok(None);
    }
    let text = match settings.preview {
        NotificationPreview::Full => Some(if message.body.trim().is_empty() {
            message.attachment.as_ref().map(describe_attachment).unwrap_or_else(|| omni_types::ui_text("Сообщение", &[]))
        } else {
            message.body.clone()
        }),
        NotificationPreview::Name | NotificationPreview::Nothing => None,
    };
    let (title, sender) = match settings.preview {
        NotificationPreview::Nothing => ("Omni".to_string(), None),
        _ => (title, sender),
    };
    let general = if group.is_some() { &settings.group_message_sound } else { &settings.message_sound };
    let sound = chat.sound.clone().unwrap_or_else(|| general.clone());
    Ok(Some(NotificationView {
        dialog_key: dialog_key.to_string(),
        is_group: group.is_some(),
        title,
        sender,
        text,
        sound: (settings.sounds && sound != NO_SOUND).then_some(sound),
        message_id: message_id.to_string(),
        mention,
        low_disk_free_bytes: None,
    }))
}
