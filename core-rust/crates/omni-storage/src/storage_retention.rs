// How long this device keeps messages and received files (docs/decisions/storage-growth.md §3.4). The
// person turns it on; by default everything stays. What goes, goes the way a cleared chat does.

/// Profile meta: the terms for every chat ([`RetentionSettings`] without the chats' own).
const RETENTION_KEY: &str = "retention";
/// Profile meta, per chat: its own term in days (0: always).
const CHAT_RETENTION_PREFIX: &str = "chat_retention:";
/// Profile meta: the clock as the last pass read it, and since when it has read far ahead of that.
const RETENTION_CLOCK_KEY: &str = "retention_clock";

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// Ten years; a longer term is a mistake.
const RETENTION_DAYS_MAX: u32 = 3_650;
/// A clock this far ahead of the last pass was set wrong, or the computer was off that long.
const RETENTION_CLOCK_JUMP_MS: i64 = 7 * DAY_MS;
/// Such a clock is believed once it has kept to its time for a day.
const RETENTION_CLOCK_BELIEVED_AFTER_MS: i64 = DAY_MS;
/// A file that came this lately does not go to make room: the person asked for it just now.
const ROOM_FILE_MIN_AGE_MS: i64 = DAY_MS;

/// The terms, in days; 0 keeps for good.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetentionSettings {
    #[serde(default)]
    pub history_days: u32,
    /// Received files that can be asked for again.
    #[serde(default)]
    pub files_days: u32,
    /// Files, photos and voice messages kept here may take this much; past it the received ones go, the
    /// oldest first. 0: any.
    #[serde(default)]
    pub max_file_bytes: u64,
    /// The same when the disk runs low.
    #[serde(default)]
    pub files_on_low_disk: bool,
    /// Chats with a history term of their own, by dialog key.
    #[serde(skip)]
    pub chats: std::collections::BTreeMap<String, u32>,
}

impl RetentionSettings {
    /// No term is set (room is another matter: `max_file_bytes`, `files_on_low_disk`).
    pub fn keeps_everything(&self) -> bool {
        self.history_days == 0 && self.files_days == 0 && self.chats.values().all(|days| *days == 0)
    }

    /// Up to when the chat's history goes; `None`: it stays.
    pub fn history_cutoff(&self, dialog_key: &str, now_unix_ms: i64) -> Option<i64> {
        cutoff(self.chats.get(dialog_key).copied().unwrap_or(self.history_days), now_unix_ms)
    }

    pub fn files_cutoff(&self, now_unix_ms: i64) -> Option<i64> {
        cutoff(self.files_days, now_unix_ms)
    }
}

/// Whole days: a horizon that moved with every pass would rebuild the account passport every hour.
fn cutoff(days: u32, now_unix_ms: i64) -> Option<i64> {
    (days > 0).then(|| (now_unix_ms - i64::from(days) * DAY_MS).div_euclid(DAY_MS) * DAY_MS).filter(|at| *at > 0)
}

/// When the file came here: a link or a copy made at sending keeps the original's own date instead.
fn came_at(files: &AttachmentFiles) -> Option<i64> {
    let at = |path: &PathBuf| {
        let modified = fs::metadata(path).and_then(|meta| meta.modified()).ok()?;
        Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
    };
    files.own.iter().map(at).collect::<Option<Vec<_>>>()?.into_iter().max()
}

/// What the terms take now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionTakes {
    pub lines: i64,
    pub files: ChatFilesSummary,
}

impl Storage {
    pub fn retention_settings(&self) -> OmniResult<RetentionSettings> {
        let mut settings: RetentionSettings = match self.get_profile_meta(RETENTION_KEY)? {
            // Unreadable is not «always»: said, and nothing is deleted by it.
            Some(json) => serde_json::from_str(&json).map_err(|error| OmniError::Storage(format!("retention settings: {error}")))?,
            None => RetentionSettings::default(),
        };
        settings.chats = self
            .list_profile_meta(CHAT_RETENTION_PREFIX)?
            .into_iter()
            .filter_map(|(dialog_key, days)| Some((dialog_key, days.parse().ok()?)))
            .collect();
        Ok(settings)
    }

    /// Store the terms. Set by the person, who was told what goes by this clock: it is believed.
    pub fn save_retention_settings(&self, settings: &RetentionSettings, now_unix_ms: i64) -> OmniResult<()> {
        if [settings.history_days, settings.files_days].iter().chain(settings.chats.values()).any(|days| *days > RETENTION_DAYS_MAX) {
            return Err(OmniError::InvalidInput(format!("a term is at most {RETENTION_DAYS_MAX} days")));
        }
        let json = serde_json::to_string(settings).map_err(|error| OmniError::Internal(error.to_string()))?;
        self.with_immediate_transaction("save_retention_settings", |storage| {
            storage.upsert_profile_meta(RETENTION_KEY, &json)?;
            for (dialog_key, _) in storage.list_profile_meta(CHAT_RETENTION_PREFIX)? {
                if !settings.chats.contains_key(&dialog_key) {
                    storage.remove_profile_meta(&format!("{CHAT_RETENTION_PREFIX}{dialog_key}"))?;
                }
            }
            for (dialog_key, days) in &settings.chats {
                storage.upsert_profile_meta(&format!("{CHAT_RETENTION_PREFIX}{dialog_key}"), &days.to_string())?;
            }
            storage.upsert_profile_meta(RETENTION_CLOCK_KEY, &format!("{now_unix_ms}"))
        })
    }

    /// The chat's lines moved to another key: its own term goes with them; of two, the longer stands.
    fn rebind_chat_retention(&self, from: &str, to: &str) -> OmniResult<()> {
        let (old, new) = (format!("{CHAT_RETENTION_PREFIX}{from}"), format!("{CHAT_RETENTION_PREFIX}{to}"));
        let read = |key: &str| -> OmniResult<Option<u32>> { Ok(self.get_profile_meta(key)?.and_then(|days| days.parse().ok())) };
        let Some(days) = read(&old)? else {
            return Ok(());
        };
        let longer = |a: u32, b: u32| if a == 0 || b == 0 { 0 } else { a.max(b) };
        self.upsert_profile_meta(&new, &read(&new)?.map_or(days, |there| longer(days, there)).to_string())?;
        self.remove_profile_meta(&old)
    }

    /// Whether a pass may go by this clock. One set a year ahead would delete a year of messages at
    /// once: a clock far ahead of the last pass waits a day, in which it is usually put right.
    pub fn retention_clock_is_believed(&self, now_unix_ms: i64) -> OmniResult<bool> {
        let stored = self.get_profile_meta(RETENTION_CLOCK_KEY)?.unwrap_or_default();
        let mut parts = stored.split(',').map(|part| part.parse::<i64>().ok());
        let (last, ahead_since) = (parts.next().flatten(), parts.next().flatten());
        let (believed, next) = match (last, ahead_since) {
            (Some(last), since) if now_unix_ms - last > RETENTION_CLOCK_JUMP_MS => match since {
                Some(since) if (0..RETENTION_CLOCK_BELIEVED_AFTER_MS).contains(&(now_unix_ms - since)) => return Ok(false),
                Some(since) if (0..=RETENTION_CLOCK_JUMP_MS).contains(&(now_unix_ms - since)) => (true, format!("{now_unix_ms}")),
                _ => (false, format!("{last},{now_unix_ms}")),
            },
            _ => (true, format!("{now_unix_ms}")),
        };
        self.upsert_profile_meta(RETENTION_CLOCK_KEY, &next)?;
        Ok(believed)
    }

    /// Every chat with a line or a call dated at or before its own cutoff: (dialog key, cutoff).
    pub fn chats_past_retention(&self, settings: &RetentionSettings, now_unix_ms: i64) -> OmniResult<Vec<(String, i64)>> {
        let profile_id = self.require_active_profile_id()?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT dialog_key, MIN(at) FROM (
                     SELECT dialog_key, MIN(created_at_unix_ms) AS at FROM messages WHERE profile_id = ?1 GROUP BY dialog_key
                     UNION ALL
                     SELECT dialog_key, MIN(started_at_unix_ms) FROM call_sessions WHERE profile_id = ?1 GROUP BY dialog_key)
                 WHERE dialog_key IS NOT NULL AND at IS NOT NULL GROUP BY dialog_key",
            )
            .map_err(map_sqlite_error)?;
        let oldest = statement
            .query_map(params![profile_id.0], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
            .map_err(map_sqlite_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(map_sqlite_error)?;
        Ok(oldest
            .into_iter()
            .filter_map(|(dialog_key, oldest)| {
                let cutoff = settings.history_cutoff(&dialog_key, now_unix_ms)?;
                (oldest <= cutoff).then_some((dialog_key, cutoff))
            })
            .collect())
    }

    /// Up to when to clear the chat to take about `portion` of its oldest lines and calls: the cutoff
    /// itself for the last portion. `None`: nothing left before the cutoff.
    pub fn history_portion_end(&self, dialog_key: &str, cutoff_unix_ms: i64, portion: usize) -> OmniResult<Option<i64>> {
        let (count, last): (i64, Option<i64>) = self
            .connection
            .query_row(
                "SELECT COUNT(*), MAX(at) FROM (
                     SELECT created_at_unix_ms AS at FROM messages WHERE profile_id = ?1 AND dialog_key = ?2 AND created_at_unix_ms <= ?3
                     UNION ALL
                     SELECT started_at_unix_ms FROM call_sessions WHERE profile_id = ?1 AND dialog_key = ?2 AND started_at_unix_ms <= ?3
                     ORDER BY at LIMIT ?4)",
                params![self.require_active_profile_id()?.0, dialog_key, cutoff_unix_ms, portion as i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(map_sqlite_error)?;
        Ok(last.map(|last| if count < portion as i64 { cutoff_unix_ms } else { last }))
    }

    /// Received files kept here since before the cutoff that can be asked for again, and delivered large
    /// sent ones that lost their original (they take room only for the chat's sake); never a pinned
    /// message's. By when the file came: one downloaded again yesterday would go within the hour by the
    /// message's date.
    fn files_past_retention(&self, cutoff_unix_ms: i64) -> OmniResult<Vec<AttachmentFiles>> {
        let profile_id = self.require_active_profile_id()?;
        let mut files = self.attachment_files(
            &profile_id,
            // Of a file we sent, `remote_holder_available` says that the other side downloaded it.
            "a.remote_holder_available != 0
             AND ((a.state = 'downloaded' AND a.local_source_path IS NULL)
                  OR (a.state = 'available' AND a.local_source_path IS NOT NULL AND a.local_blob_managed = 1 AND a.file_size_bytes > ?3))
             AND EXISTS (SELECT 1 FROM messages m WHERE m.id = a.message_id AND m.profile_id = a.profile_id
                         AND m.created_at_unix_ms <= ?2)
             AND NOT EXISTS (SELECT 1 FROM message_pins p WHERE p.message_id = a.message_id AND p.profile_id = a.profile_id
                             AND p.pinned = 1)",
            &[&cutoff_unix_ms, &LINKED_FILE_MIN_BYTES],
        )?;
        files.retain(|files| {
            !files.own.is_empty()
                && if files.offered_to_us {
                    came_at(files).is_some_and(|at| at <= cutoff_unix_ms)
                } else {
                    // By the message: a link keeps the original's own date. One the person renamed or
                    // moved is still theirs under another name.
                    files.original.is_none() && !files.own.iter().any(|own| is_linked_to_original(own, files.size_bytes))
                }
        });
        Ok(files)
    }

    /// What files, photos and voice messages kept here take: each content once, and not the links to the
    /// person's own files.
    pub fn kept_files_bytes(&self) -> OmniResult<u64> {
        let mut counted = std::collections::HashSet::new();
        Ok(self
            .attachment_files(&self.require_active_profile_id()?, "1", &[])?
            .into_iter()
            .filter(|files| !files.linked)
            .filter_map(|files| Some((files.own.first()?.clone(), files.size_bytes)))
            .filter(|(copy, _)| counted.insert(copy.clone()))
            .map(|(_, bytes)| bytes.max(0) as u64)
            .sum())
    }

    /// The files that go to free `bytes`: received ones that can be asked for again, those kept longest
    /// first; never a pinned message's, a voice message or one that came within a day.
    fn files_for_room(&self, bytes: u64, now_unix_ms: i64) -> OmniResult<Vec<AttachmentFiles>> {
        if bytes == 0 {
            return Ok(Vec::new());
        }
        let mut files: Vec<(i64, AttachmentFiles)> = self
            .attachment_files(
                &self.require_active_profile_id()?,
                "a.remote_holder_available != 0 AND a.state = 'downloaded' AND a.local_source_path IS NULL
                 AND COALESCE(json_extract(a.presentation_json, '$.kind'), '') != 'voice'
                 AND EXISTS (SELECT 1 FROM messages m WHERE m.id = a.message_id AND m.profile_id = a.profile_id)
                 AND NOT EXISTS (SELECT 1 FROM message_pins p WHERE p.message_id = a.message_id AND p.profile_id = a.profile_id
                                 AND p.pinned = 1)",
                &[],
            )?
            .into_iter()
            .filter_map(|files| Some((came_at(&files)?, files)))
            .filter(|(at, _)| *at <= now_unix_ms - ROOM_FILE_MIN_AGE_MS)
            .collect();
        // The same content of several messages together: its copy goes with the last of them.
        files.sort_by(|(at, a), (other_at, b)| at.cmp(other_at).then_with(|| a.own.cmp(&b.own)));
        let mut freed = 0;
        let mut counted = std::collections::HashSet::new();
        Ok(files
            .into_iter()
            .map(|(_, files)| files)
            .take_while(|files| {
                if counted.contains(&files.own[0]) {
                    return true;
                }
                let more = freed < bytes;
                if more {
                    freed += files.size_bytes.max(0) as u64;
                    counted.insert(files.own[0].clone());
                }
                more
            })
            .collect())
    }

    /// What [`Self::free_room`] would take.
    pub fn room_takes(&self, bytes: u64, now_unix_ms: i64) -> OmniResult<ChatFilesSummary> {
        Ok(summarize_files(&self.files_for_room(bytes, now_unix_ms)?))
    }

    /// Delete old received files until `bytes` are free, or none is left that may go; the messages stay,
    /// and each file can be asked for again. Returns what went.
    pub fn free_room(&self, bytes: u64, now_unix_ms: i64) -> OmniResult<ChatFilesSummary> {
        self.with_immediate_transaction("free_room", |storage| {
            let files = storage.files_for_room(bytes, now_unix_ms)?;
            let summary = summarize_files(&files);
            storage.delete_kept_files(files, now_unix_ms)?;
            Ok(summary)
        })
    }

    /// Delete up to `portion` of [`Self::files_past_retention`]; the messages stay, and each file can be
    /// asked for again. Returns how many went.
    pub fn delete_files_past_retention(&self, cutoff_unix_ms: i64, portion: usize, now_unix_ms: i64) -> OmniResult<usize> {
        self.with_immediate_transaction("delete_files_past_retention", |storage| {
            let mut files = storage.files_past_retention(cutoff_unix_ms)?;
            files.truncate(portion);
            storage.delete_kept_files(files, now_unix_ms)
        })
    }

    /// What `settings` would take now, told before they are turned on.
    pub fn retention_takes(&self, settings: &RetentionSettings, now_unix_ms: i64) -> OmniResult<RetentionTakes> {
        let profile_id = self.require_active_profile_id()?;
        let mut lines = 0;
        let mut files = Vec::new();
        for (dialog_key, cutoff) in self.chats_past_retention(settings, now_unix_ms)? {
            lines += self
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM messages WHERE profile_id = ?1 AND dialog_key = ?2 AND created_at_unix_ms <= ?3",
                    params![profile_id.0, dialog_key, cutoff],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(map_sqlite_error)?;
            files.extend(self.chat_files(&dialog_key, ChatFilesFilter { up_to_unix_ms: Some(cutoff), at_least_bytes: None })?);
        }
        if let Some(cutoff) = settings.files_cutoff(now_unix_ms) {
            files.extend(self.files_past_retention(cutoff)?);
        }
        Ok(RetentionTakes { lines, files: summarize_files(&files) })
    }
}
