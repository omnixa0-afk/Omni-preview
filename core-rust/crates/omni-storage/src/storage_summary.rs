// What a profile's storage holds, for the housekeeping trace (docs/decisions/storage-growth.md, stage 0):
// the database's own size, its free pages and journal, the rows of every table, and the folders beside
// it. Measured on demand, not kept: it is read once a day, and counting a table is cheap next to that.

/// A table and its row count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRows {
    pub table: String,
    pub rows: i64,
}

/// One measurement of a profile's storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageSummary {
    /// The database file as SQLite counts it (pages × page size).
    pub database_bytes: i64,
    /// Of it, pages free for reuse: the file does not shrink by itself (`auto_vacuum` is off).
    pub free_bytes: i64,
    /// The write-ahead journal beside the database.
    pub wal_bytes: i64,
    /// Every table but SQLite's own, most rows first.
    pub tables: Vec<TableRows>,
    /// Bytes in each folder of the profile (`ProfileFolder`) that exists.
    pub folders: Vec<(&'static str, u64)>,
}

impl StorageSummary {
    /// One trace line: sizes in KiB, the busiest tables first.
    pub fn trace_line(&self, top_tables: usize) -> String {
        let tables = self
            .tables
            .iter()
            .take(top_tables)
            .map(|table| format!("{}={}", table.table, table.rows))
            .collect::<Vec<_>>()
            .join(" ");
        let folders = self
            .folders
            .iter()
            .map(|(name, bytes)| format!("{name}={}KiB", bytes / 1024))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "db={}KiB free={}KiB wal={}KiB tables={} {folders} rows: {tables}",
            self.database_bytes / 1024,
            self.free_bytes / 1024,
            self.wal_bytes / 1024,
            self.tables.len(),
        )
    }
}

/// What one chat of the active profile holds: its lines, and the files kept here for it (our own
/// copies in `attachments`, by kind). Counted on demand, like the rest of the summary
/// (docs/decisions/storage-growth.md §3.1): exact, and nothing to keep in step on every write.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatStorageUsage {
    pub dialog_key: String,
    pub lines: i64,
    /// The lines' text, in bytes as stored.
    pub text_bytes: i64,
    pub attachments: i64,
    /// Photos and video.
    pub media_bytes: i64,
    /// Voice and other audio.
    pub voice_bytes: i64,
    /// Every other file.
    pub file_bytes: i64,
}

impl ChatStorageUsage {
    pub fn total_bytes(&self) -> i64 {
        self.text_bytes + self.media_bytes + self.voice_bytes + self.file_bytes
    }
}

impl Storage {
    /// Every chat of the active profile with what it holds, the largest first.
    pub fn chat_storage_usage(&self) -> OmniResult<Vec<ChatStorageUsage>> {
        let profile_id = self.require_active_profile_id()?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT dialog_key, COUNT(*), COALESCE(SUM(LENGTH(CAST(body AS BLOB))), 0)
                 FROM messages WHERE profile_id = ?1 AND dialog_key IS NOT NULL GROUP BY dialog_key",
            )
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map(params![profile_id.0], |row| {
                Ok(ChatStorageUsage { dialog_key: row.get(0)?, lines: row.get(1)?, text_bytes: row.get(2)?, ..Default::default() })
            })
            .map_err(map_sqlite_error)?;
        let mut chats: Vec<ChatStorageUsage> = rows.collect::<Result<_, _>>().map_err(map_sqlite_error)?;
        for chat in &mut chats {
            let mut counted = std::collections::HashSet::new();
            for files in self.attachment_files(&profile_id, "a.dialog_key = ?2", &[&chat.dialog_key])? {
                // The same content sent twice is one copy on the disk.
                let Some(copy) = files.own.first().filter(|copy| !counted.contains(*copy)) else {
                    continue;
                };
                counted.insert(copy.clone());
                chat.attachments += 1;
                let bytes = if files.mime.starts_with("image/") || files.mime.starts_with("video/") {
                    &mut chat.media_bytes
                } else if files.mime.starts_with("audio/") {
                    &mut chat.voice_bytes
                } else {
                    &mut chat.file_bytes
                };
                if !files.linked {
                    *bytes += files.size_bytes;
                }
            }
        }
        chats.sort_by(|a, b| b.total_bytes().cmp(&a.total_bytes()).then_with(|| a.dialog_key.cmp(&b.dialog_key)));
        Ok(chats)
    }

    /// The database file, its free pages included.
    pub fn database_bytes(&self) -> OmniResult<i64> {
        Ok(self.pragma_number("page_count")? * self.pragma_number("page_size")?)
    }

    /// Measure this profile's storage (see [`StorageSummary`]).
    pub fn storage_summary(&self) -> OmniResult<StorageSummary> {
        let pragma = |name: &str| self.pragma_number(name);
        let page_size = pragma("page_size")?;
        let database_bytes = self.database_bytes()?;
        let free_bytes = pragma("freelist_count")? * page_size;
        let mut wal = self.db_path().as_os_str().to_owned();
        wal.push("-wal");
        let wal_bytes = fs::metadata(PathBuf::from(wal)).map(|meta| meta.len() as i64).unwrap_or(0);

        let names: Vec<String> = {
            let mut statement = self
                .connection
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
                .map_err(map_sqlite_error)?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0)).map_err(map_sqlite_error)?;
            rows.collect::<Result<_, _>>().map_err(map_sqlite_error)?
        };
        let mut tables = Vec::with_capacity(names.len());
        for table in names {
            // The name comes from sqlite_master, quoted as an identifier all the same.
            let quoted = format!("\"{}\"", table.replace('"', "\"\""));
            let rows: i64 = self
                .connection
                .query_row(&format!("SELECT COUNT(*) FROM {quoted}"), [], |row| row.get(0))
                .map_err(map_sqlite_error)?;
            tables.push(TableRows { table, rows });
        }
        tables.sort_by(|a, b| b.rows.cmp(&a.rows).then_with(|| a.table.cmp(&b.table)));

        let mut folders = Vec::new();
        for folder in ProfileFolder::ALL {
            let path = folder.path(self.db_path())?;
            if path.is_dir() {
                folders.push((folder.name(), folder_bytes(&path)));
            }
        }
        Ok(StorageSummary { database_bytes, free_bytes, wal_bytes, tables, folders })
    }
}

/// Bytes of every file under `root`; what cannot be read counts as nothing, and so does a sent file kept
/// as a link to its original (`storage_linked_files`).
fn folder_bytes(root: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(kind) if kind.is_file() => {
                    let bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                    if !is_linked_to_original(&entry.path(), bytes as i64) {
                        total += bytes;
                    }
                }
                _ => {}
            }
        }
    }
    total
}
