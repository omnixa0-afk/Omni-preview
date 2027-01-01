// Which files on this disk are Omni's own copies for a message, in one place: deleting a message,
// forgetting a contact, clearing a chat, deleting a chat's files and counting what a chat takes all ask
// here. Each used to look at `local_blob_path` alone, and a received photo, voice or video message is
// not there but under `local_saved_path`, in our store: its file outlived the message
// (docs/bugs/received-photos-outlived-their-messages.md).

/// The folders of the store where received photos, voice and video messages download by themselves
/// ([`Storage::shown_file_download_path`]), with the file's extension.
const SHOWN_FILE_FOLDERS: [(&str, &str); 4] =
    [("photos", "jpg"), ("voices", "ogg"), ("video-notes", "mp4"), ("videos", "video")];
/// Files taken in to be sent ([`Storage::stage_outgoing_file`]).
const OUTGOING_FOLDER: &str = "outgoing";
/// A file no message names stays this long: its row may be about to be written.
const ORPHAN_FILE_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// One attachment row, as far as its files go.
struct AttachmentFiles {
    message_id: String,
    state: String,
    mime: String,
    size_bytes: i64,
    /// The other side offered it: it can be asked for again. A file sent from here cannot, though who
    /// downloaded it has it: a receiver does not serve it back.
    offered_to_us: bool,
    /// Our copies: a file of the person's own folders is never here.
    own: Vec<PathBuf>,
    /// Ours is a link to the original, still there: it takes no room and is not counted.
    linked: bool,
    temp: Option<PathBuf>,
    /// The file it was sent from, in the person's own folders, still there and of the same size.
    original: Option<PathBuf>,
}

/// Which of a chat's files are meant: all, or only those of messages dated at or before a time, or no
/// smaller than a size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatFilesFilter {
    pub up_to_unix_ms: Option<i64>,
    pub at_least_bytes: Option<i64>,
}

/// What deleting a chat's files takes (docs/decisions/storage-growth.md §3.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatFilesSummary {
    pub files: i64,
    pub bytes: i64,
    /// Of them, files the other side offered: they can be asked for again while it has them.
    pub again_files: i64,
    /// Of them, files that cannot be had again here.
    pub lost_files: i64,
    pub lost_bytes: i64,
}

/// One file kept here, as the list of the largest names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptFile {
    /// The latest message that has it.
    pub message_id: String,
    pub dialog_key: String,
    pub name: String,
    pub size_bytes: i64,
    pub message_at_unix_ms: i64,
}

/// No file of these is being prepared or downloaded.
const SETTLED: &str = "a.state NOT IN ('preparing', 'requested', 'downloading', 'waiting_for_reconnect', 'paused', 'verifying')";

/// The same content kept for several messages is one copy, counted once.
fn summarize_files(rows: &[AttachmentFiles]) -> ChatFilesSummary {
    let mut summary = ChatFilesSummary::default();
    let mut counted = std::collections::HashSet::new();
    for files in rows {
        if !counted.insert(files.own[0].clone()) {
            continue;
        }
        summary.files += 1;
        summary.bytes += files.size_bytes;
        if files.original.is_some() {
            continue;
        }
        if files.offered_to_us {
            summary.again_files += 1;
        } else {
            summary.lost_files += 1;
            summary.lost_bytes += files.size_bytes;
        }
    }
    summary
}

impl Storage {
    /// The attachment rows of `profile_id` that `condition` picks (over `message_attachments a`; its
    /// value, if any, is `?2` and on).
    fn attachment_files(&self, profile_id: &LocalProfileId, condition: &str, values: &[&dyn rusqlite::ToSql]) -> OmniResult<Vec<AttachmentFiles>> {
        self.attachment_files_in_store(&self.db_path, profile_id, condition, values)
    }

    /// [`Self::attachment_files`] with the files looked for in the store of `store_db_path`: a copy of
    /// the database names the files of the one it was made from.
    fn attachment_files_in_store(
        &self,
        store_db_path: &Path,
        profile_id: &LocalProfileId,
        condition: &str,
        values: &[&dyn rusqlite::ToSql],
    ) -> OmniResult<Vec<AttachmentFiles>> {
        let shown_root = Self::attachments_root_for_db_path(store_db_path)?;
        let store_key = path_key_for_prefix(&shown_root);
        let in_store = |path: &Path| path_key_for_prefix(path).starts_with(&store_key);
        let profile_folder = attachment_folder_of_profile(profile_id);
        let mut all_values: Vec<&dyn rusqlite::ToSql> = vec![&profile_id.0];
        all_values.extend_from_slice(values);
        let mut statement = self
            .connection
            .prepare(&format!(
                "SELECT a.message_id, a.state, LOWER(COALESCE(a.mime_type, '')), a.file_size_bytes, a.remote_holder_available,
                        a.local_blob_path, a.local_blob_managed, a.local_saved_path, a.temp_download_path, a.local_source_path
                 FROM message_attachments a WHERE a.profile_id = ?1 AND ({condition})"
            ))
            .map_err(map_sqlite_error)?;
        let path = |value: Option<String>| value.map(PathBuf::from);
        let rows = statement
            .query_map(all_values.as_slice(), |row| {
                Ok((
                    AttachmentFiles {
                        message_id: row.get(0)?,
                        state: row.get(1)?,
                        mime: row.get(2)?,
                        size_bytes: row.get(3)?,
                        offered_to_us: row.get::<_, i64>(4)? != 0 && row.get::<_, Option<String>>(9)?.is_none(),
                        own: Vec::new(),
                        linked: false,
                        temp: path(row.get(8)?),
                        original: path(row.get(9)?),
                    },
                    path(row.get(5)?).filter(|_| matches!(row.get::<_, i64>(6), Ok(managed) if managed != 0)),
                    path(row.get(7)?),
                ))
            })
            .map_err(map_sqlite_error)?;
        let mut all = Vec::new();
        for row in rows {
            let (mut files, blob, saved) = row.map_err(map_sqlite_error)?;
            files.linked = blob.as_ref().is_some_and(|blob| is_linked_to_original(blob, files.size_bytes));
            files.own.extend(blob);
            files.own.extend(saved.filter(|saved| in_store(saved)));
            // «Save as» names the person's copy in the row; ours stays where it was downloaded.
            let stem = message_file_stem(&files.message_id);
            for (folder, extension) in SHOWN_FILE_FOLDERS {
                let shown = shown_root.join(folder).join(&profile_folder).join(format!("{stem}.{extension}"));
                if !files.own.contains(&shown) && shown.is_file() {
                    files.own.push(shown);
                }
            }
            files.original = files.original.filter(|original| {
                !in_store(original)
                    && fs::metadata(original).is_ok_and(|meta| meta.is_file() && meta.len() as i64 == files.size_bytes)
            });
            all.push(files);
        }
        Ok(all)
    }

    /// The files to remove with the rows `condition` picks: our copies and unfinished downloads.
    fn files_to_remove_with_rows(&self, profile_id: &LocalProfileId, condition: &str, values: &[&dyn rusqlite::ToSql]) -> OmniResult<Vec<PathBuf>> {
        Ok(self
            .attachment_files(profile_id, condition, values)?
            .into_iter()
            .flat_map(|files| files.own.into_iter().chain(files.temp))
            .collect())
    }

    /// The chat's files kept here that `filter` picks; one being prepared or downloaded is left alone,
    /// and so is a link to the person's own file: removing it frees nothing.
    fn chat_files(&self, dialog_key: &str, filter: ChatFilesFilter) -> OmniResult<Vec<AttachmentFiles>> {
        let profile_id = self.resolve_transition_profile_id()?;
        let mut files = self.attachment_files(
            &profile_id,
            &format!(
                "a.dialog_key = ?2 AND a.file_size_bytes >= ?3 AND {SETTLED}
                 AND EXISTS (SELECT 1 FROM messages m WHERE m.id = a.message_id AND m.profile_id = a.profile_id
                             AND m.created_at_unix_ms <= ?4)"
            ),
            &[&dialog_key, &filter.at_least_bytes.unwrap_or(0), &filter.up_to_unix_ms.unwrap_or(i64::MAX)],
        )?;
        files.retain(|files| !files.own.is_empty() && !files.linked);
        Ok(files)
    }

    /// What [`Self::delete_chat_files_here`] would take, told before it is asked for. The same content
    /// sent twice is one copy, counted once.
    pub fn chat_files_summary(&self, dialog_key: &str, filter: ChatFilesFilter) -> OmniResult<ChatFilesSummary> {
        Ok(summarize_files(&self.chat_files(dialog_key, filter)?))
    }

    /// The largest files kept here, no smaller than `at_least_bytes`: at most `limit`, each once.
    pub fn largest_kept_files(&self, at_least_bytes: i64, limit: usize) -> OmniResult<Vec<KeptFile>> {
        let profile_id = self.require_active_profile_id()?;
        let mut files = self.attachment_files(&profile_id, &format!("a.file_size_bytes >= ?2 AND {SETTLED}"), &[&at_least_bytes])?;
        files.retain(|files| !files.own.is_empty() && !files.linked);
        files.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then_with(|| a.own.cmp(&b.own)));
        files.dedup_by(|a, b| a.own[0] == b.own[0]);
        files
            .into_iter()
            .take(limit)
            .map(|files| {
                self.connection
                    .query_row(
                        "SELECT a.dialog_key, a.file_name, COALESCE(m.created_at_unix_ms, 0) FROM message_attachments a
                         LEFT JOIN messages m ON m.id = a.message_id AND m.profile_id = a.profile_id
                         WHERE a.message_id = ?1 AND a.profile_id = ?2",
                        params![files.message_id, profile_id.0],
                        |row| {
                            Ok(KeptFile {
                                message_id: files.message_id.clone(),
                                dialog_key: row.get(0)?,
                                name: row.get(1)?,
                                size_bytes: files.size_bytes,
                                message_at_unix_ms: row.get(2)?,
                            })
                        },
                    )
                    .map_err(map_sqlite_error)
            })
            .collect()
    }

    /// The message's file and every message that has the same copy: deleted for one, it would stay.
    fn files_of_one_copy(&self, message_id: &str) -> OmniResult<Vec<AttachmentFiles>> {
        let profile_id = self.resolve_transition_profile_id()?;
        let mut files = self.attachment_files(
            &profile_id,
            &format!(
                "{SETTLED} AND (a.message_id = ?2 OR (a.local_blob_path IS NOT NULL AND a.local_blob_path =
                     (SELECT b.local_blob_path FROM message_attachments b WHERE b.message_id = ?2 AND b.profile_id = a.profile_id)))"
            ),
            &[&message_id],
        )?;
        files.retain(|files| !files.own.is_empty() && !files.linked);
        Ok(files)
    }

    /// What [`Self::delete_kept_file`] would take.
    pub fn kept_file_summary(&self, message_id: &str) -> OmniResult<ChatFilesSummary> {
        Ok(summarize_files(&self.files_of_one_copy(message_id)?))
    }

    /// Delete one file kept here, as [`Self::delete_chat_files_here`] does.
    pub fn delete_kept_file(&self, message_id: &str, now_unix_ms: i64) -> OmniResult<usize> {
        self.with_immediate_transaction("delete_kept_file", |storage| {
            storage.delete_kept_files(storage.files_of_one_copy(message_id)?, now_unix_ms)
        })
    }

    /// Delete the chat's files kept here; the messages stay. A file the other side offered goes back to
    /// «can be downloaded» (and does not come by itself again); one we sent is served on from the file
    /// it was sent from while that is there; any other is not available any more. Returns how many
    /// messages lost their file.
    pub fn delete_chat_files_here(&self, dialog_key: &str, filter: ChatFilesFilter, now_unix_ms: i64) -> OmniResult<usize> {
        self.with_immediate_transaction("delete_chat_files_here", |storage| {
            storage.delete_kept_files(storage.chat_files(dialog_key, filter)?, now_unix_ms)
        })
    }

    /// Delete these messages' files kept here, as [`Self::delete_chat_files_here`] tells; in the
    /// transaction they were picked in, or one asked for meanwhile would go.
    fn delete_kept_files(&self, rows: Vec<AttachmentFiles>, now_unix_ms: i64) -> OmniResult<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let profile_id = self.resolve_transition_profile_id()?;
        self.with_immediate_transaction("delete_kept_files", |storage| {
            for files in &rows {
                let original = files
                    .original
                    .as_ref()
                    .and_then(|path| Some((path, Self::attachment_source_metadata(path).ok()?)));
                let updated = match original {
                    Some((path, metadata)) => storage.connection.execute(
                        "UPDATE message_attachments SET local_blob_path = ?3, local_blob_managed = 0, local_saved_path = NULL,
                             local_source_size_bytes = ?4, local_source_modified_unix_ms = ?5, updated_at_unix_ms = ?6
                         WHERE message_id = ?1 AND profile_id = ?2",
                        params![files.message_id, profile_id.0, path.to_string_lossy(), metadata.size_bytes, metadata.modified_unix_ms, now_unix_ms],
                    ),
                    None => {
                        let state = if files.state == "revoked" {
                            AttachmentTransferState::Revoked
                        } else if files.offered_to_us {
                            AttachmentTransferState::Offered
                        } else {
                            AttachmentTransferState::Unavailable
                        };
                        storage.connection.execute(
                            "UPDATE message_attachments SET state = ?3, local_blob_path = NULL, local_blob_managed = 0,
                                 local_serving_enabled = 0, local_saved_path = NULL, bytes_transferred = 0,
                                 content_blocks_have = NULL, last_error = NULL, auto_download_suppressed = 1, updated_at_unix_ms = ?4
                             WHERE message_id = ?1 AND profile_id = ?2",
                            params![files.message_id, profile_id.0, attachment_state_to_db(state), now_unix_ms],
                        )
                    }
                };
                updated.map_err(map_sqlite_error)?;
            }
            let count = rows.len();
            storage.delete_attachment_files(rows.into_iter().flat_map(|files| files.own))?;
            storage.bump_message_actions_mark()?;
            Ok(count)
        })
    }

    /// Received photos, voice and video messages of this profile whose message is gone: left behind by
    /// deletions that did not know of them; and files taken in to be sent that no message has. By the
    /// message's id, not the row's path — a row may name another copy. Returns how many files went.
    pub fn remove_orphaned_shown_files(&self) -> OmniResult<usize> {
        let profile_id = self.require_active_profile_id()?;
        let root = Self::attachments_root_for_db_path(&self.db_path)?;
        let profile_folder = self.attachment_profile_folder()?;
        // The files first, the rows after: a message that comes in between is among the rows.
        let old = |entry: &fs::DirEntry| {
            entry
                .metadata()
                .ok()
                .filter(|meta| meta.is_file())
                .and_then(|meta| meta.modified().ok()?.elapsed().ok())
                .is_some_and(|age| age >= ORPHAN_FILE_MIN_AGE)
        };
        let mut removed = 0;
        // Taken in and never sent, or its message went before it was read whole.
        for entry in fs::read_dir(self.outgoing_folder()?).into_iter().flatten().flatten().filter(old) {
            self.remove_unnamed_attachment_file(&entry.path())?;
            removed += usize::from(!entry.path().exists());
        }
        let mut files = Vec::new();
        for (folder, extension) in SHOWN_FILE_FOLDERS {
            let Ok(entries) = fs::read_dir(root.join(folder).join(&profile_folder)) else {
                continue;
            };
            for entry in entries.flatten() {
                // An unfinished download lies here too (`.part`): its row looks after it.
                if old(&entry) && entry.path().extension().is_some_and(|found| found == extension) {
                    files.push(entry.path());
                }
            }
        }
        if files.is_empty() {
            return Ok(removed);
        }
        let known: std::collections::HashSet<String> = {
            let mut statement = self
                .connection
                .prepare("SELECT message_id FROM message_attachments WHERE profile_id = ?1")
                .map_err(map_sqlite_error)?;
            let rows = statement.query_map(params![profile_id.0], |row| row.get::<_, String>(0)).map_err(map_sqlite_error)?;
            rows.map(|id| id.map(|id| message_file_stem(&id))).collect::<Result<_, _>>().map_err(map_sqlite_error)?
        };
        for file in files {
            if file.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| !known.contains(stem)) {
                self.remove_unnamed_attachment_file(&file)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
