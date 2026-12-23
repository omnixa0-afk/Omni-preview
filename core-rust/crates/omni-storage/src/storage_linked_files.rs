// A large file sent from here is kept as a hard link to the original, not as a second copy
// (docs/decisions/storage-growth.md §3.9): it takes no room while the original lives, and stays when
// the original is deleted or replaced. The link is the person's own open file under a second name, so
// our store never writes into it: it is only read, renamed over or unlinked. It stays open when the
// original is gone too: it lay open on this disk before (maintainers' decision, 2026-12-22).
//
// NB: `include!`d into lib.rs.

/// A sent file up to this size is always copied: documents and pictures get edited in place, and a
/// link would change with them.
#[cfg(not(test))]
const LINKED_FILE_MIN_BYTES: i64 = 16 * 1024 * 1024;
#[cfg(test)]
const LINKED_FILE_MIN_BYTES: i64 = 1024;
/// Where a link cannot be made (another disk, a cloud folder, FAT), a file up to this size is copied; a
/// larger one is served from where it lies.
#[cfg(not(test))]
const COPIED_FILE_MAX_BYTES: i64 = 512 * 1024 * 1024;
#[cfg(test)]
const COPIED_FILE_MAX_BYTES: i64 = 1024;

/// `last_error` of a sent file whose content is no longer what was sent.
pub const ATTACHMENT_SOURCE_CHANGED: &str = "source_changed";

/// Which file on which disk a path names, and under how many names it is there.
struct FileOnDisk {
    disk: u64,
    id: u64,
    names: u64,
}

fn file_on_disk(path: &Path) -> std::io::Result<FileOnDisk> {
    use cap_fs_ext::MetadataExt as _;
    let meta = cap_std::fs::File::from_std(fs::File::open(path)?).metadata()?;
    Ok(FileOnDisk { disk: meta.dev(), id: meta.ino(), names: meta.nlink() })
}

/// Whether the file of our store at `path` is a link whose original is still there under another name:
/// it takes no room of its own, and removing it frees none.
fn is_linked_to_original(path: &Path, size_bytes: i64) -> bool {
    size_bytes > LINKED_FILE_MIN_BYTES
        && file_on_disk(path).is_ok_and(|file| file.names > 1)
}

impl Storage {
    /// Name the original in our store. `false` — it cannot be linked, and is to be copied or served from
    /// where it lies.
    fn link_original_into_store(&self, source: &Path, blob: &Path) -> OmniResult<bool> {
        // A link to a link names the pointer, not the file; and what lies in our own data folder is a
        // staged recording, deleted right after: it is copied, sealed at once.
        let own_folder = self.db_path.parent().map(path_key_for_prefix);
        if fs::symlink_metadata(source).map_or(true, |meta| media_reparse_point(&meta))
            || own_folder.is_some_and(|own| path_key_for_prefix(source).starts_with(&own))
        {
            return Ok(false);
        }
        if let Ok(kept) = file_on_disk(blob) {
            // The store names a file by its content, and `source` was just read: a sealed copy, or a
            // link to this very file, is it. A link to another file may have changed since.
            let same = file_on_disk(source).is_ok_and(|file| file.disk == kept.disk && file.id == kept.id);
            if same || omni_crypto::is_file_at_rest(blob) {
                return Ok(true);
            }
        }
        if let Some(folder) = blob.parent() {
            fs::create_dir_all(folder)
                .map_err(|error| OmniError::Storage(format!("failed to create '{}': {error}", folder.display())))?;
        }
        let staged = media_sibling(blob, ".linking");
        let _ = fs::remove_file(&staged);
        if fs::hard_link(source, &staged).is_err() {
            return Ok(false);
        }
        if fs::rename(&staged, blob).is_err() {
            let _ = fs::remove_file(&staged);
            return Ok(false);
        }
        Ok(true)
    }

    /// Every sent file kept as a link is looked at: one whose size or time of change is not what it was
    /// is read again, and one whose content changed is not offered any more. Of every profile: the pass
    /// also runs before a sign-in. Returns how many messages lost their file.
    pub fn check_linked_files(&self) -> OmniResult<usize> {
        let rows: Vec<(String, String, String, String, i64, i64)> = {
            let mut statement = self
                .connection
                .prepare(
                    "SELECT message_id, profile_id, local_blob_path, content_id_hex,
                            COALESCE(local_source_size_bytes, -1), COALESCE(local_source_modified_unix_ms, -1)
                     FROM message_attachments
                     WHERE local_blob_managed = 1 AND local_source_path IS NOT NULL AND local_blob_path IS NOT NULL
                       AND state != 'preparing' AND file_size_bytes > ?1",
                )
                .map_err(map_sqlite_error)?;
            let rows = statement
                .query_map(params![LINKED_FILE_MIN_BYTES], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
                })
                .map_err(map_sqlite_error)?;
            rows.collect::<Result<_, _>>().map_err(map_sqlite_error)?
        };
        let mut read = std::collections::HashMap::new();
        let mut lost = 0;
        for (message_id, profile_id, blob, content_id_hex, size_bytes, modified_unix_ms) in rows {
            let path = PathBuf::from(&blob);
            if !path.is_file() || omni_crypto::is_file_at_rest(&path) {
                continue;
            }
            let now = Self::attachment_source_metadata(&path)?;
            if now == (AttachmentSourceMetadata { size_bytes, modified_unix_ms }) {
                continue;
            }
            // One file may be several messages'; it is read once.
            let content = match read.get(&blob) {
                Some(content) => content,
                None => {
                    let content = hex::encode(self.hash_file_content_tree(&path, &mut |_| true)?.id);
                    read.entry(blob.clone()).or_insert(content)
                }
            };
            if *content == content_id_hex {
                self.connection
                    .execute(
                        "UPDATE message_attachments SET local_source_modified_unix_ms = ?3, local_source_size_bytes = ?4
                         WHERE message_id = ?1 AND profile_id = ?2",
                        params![message_id, profile_id, now.modified_unix_ms, now.size_bytes],
                    )
                    .map_err(map_sqlite_error)?;
            } else {
                self.withdraw_changed_file(&message_id, &profile_id, Some(path))?;
                lost += 1;
            }
        }
        Ok(lost)
    }

    /// The file of our message changed after it was sent: it is not offered any more, and the bubble
    /// asks to send it again, unless it was delivered.
    pub fn note_sent_file_changed(&self, message_id: &str) -> OmniResult<()> {
        let Some(runtime) = self.get_attachment_runtime_info(message_id)? else {
            return Ok(());
        };
        if runtime.local_source_path.is_none() {
            return Ok(());
        }
        let own = runtime.local_blob_path.filter(|_| runtime.local_blob_managed);
        self.withdraw_changed_file(message_id, &self.resolve_transition_profile_id()?.0, own)
    }

    fn withdraw_changed_file(&self, message_id: &str, profile_id: &str, own: Option<PathBuf>) -> OmniResult<()> {
        self.with_immediate_transaction("withdraw_changed_file", |storage| {
            storage
                .connection
                .execute(
                    "UPDATE message_attachments SET state = 'unavailable',
                         local_blob_path = NULL, local_blob_managed = 0, local_serving_enabled = 0,
                         last_error = CASE WHEN remote_holder_available = 0 THEN ?3 END
                     WHERE message_id = ?1 AND profile_id = ?2",
                    params![message_id, profile_id, ATTACHMENT_SOURCE_CHANGED],
                )
                .map_err(map_sqlite_error)?;
            storage.delete_attachment_files(own)?;
            storage.bump_message_actions_mark()
        })
    }
}
