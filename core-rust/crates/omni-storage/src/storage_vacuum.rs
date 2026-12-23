// The database's own size over time (docs/decisions/storage-growth.md, §3.7). With `auto_vacuum` off a
// deleted row's pages are reused but the file never shrinks. The housekeeper turns the database to
// `INCREMENTAL` once (one full VACUUM, while it is still small) and then hands free pages back in
// portions; the journal is truncated after.

/// Above this the one-time VACUUM is not run: it rewrites the whole file and holds the write lock while
/// it does, seconds per hundred megabytes. A database that grew past it keeps `auto_vacuum` off.
pub const VACUUM_ONCE_MAX_BYTES: i64 = 256 * 1024 * 1024;

/// What `ensure_incremental_auto_vacuum` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoVacuumSwitch {
    /// Already `INCREMENTAL`.
    AlreadyOn,
    /// Switched now: the VACUUM took this long.
    Switched { took_ms: u128, before_bytes: i64, after_bytes: i64 },
    /// Left off, and why.
    Skipped(&'static str),
}

impl Storage {
    fn pragma_number(&self, name: &str) -> OmniResult<i64> {
        // SQLCipher answers some pragmas as text (`page_size` comes back as `cipher_page_size`).
        let value: rusqlite::types::Value = self
            .connection
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .map_err(map_sqlite_error)?;
        match value {
            rusqlite::types::Value::Integer(number) => Ok(number),
            rusqlite::types::Value::Text(text) => text
                .trim()
                .parse()
                .map_err(|_| OmniError::Storage(format!("PRAGMA {name} gave '{text}'"))),
            other => Err(OmniError::Storage(format!("PRAGMA {name} gave {other:?}"))),
        }
    }

    /// Turn the database to `auto_vacuum = INCREMENTAL` if it is not, with the one full VACUUM that
    /// takes — only while the file is under [`VACUUM_ONCE_MAX_BYTES`] and the disk has room for a
    /// second copy.
    pub fn ensure_incremental_auto_vacuum(&self) -> OmniResult<AutoVacuumSwitch> {
        if self.pragma_number("auto_vacuum")? == 2 {
            return Ok(AutoVacuumSwitch::AlreadyOn);
        }
        let before_bytes = self.pragma_number("page_count")? * self.pragma_number("page_size")?;
        if before_bytes > VACUUM_ONCE_MAX_BYTES {
            return Ok(AutoVacuumSwitch::Skipped("the database is too large to rewrite in one go"));
        }
        if available_space_bytes(&profile_folder_of(self.db_path())?)?.is_some_and(|free| (free as i64) < before_bytes.saturating_mul(2)) {
            return Ok(AutoVacuumSwitch::Skipped("not enough free disk space for a second copy"));
        }
        let started = std::time::Instant::now();
        self.connection
            .execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")
            .map_err(map_sqlite_error)?;
        let after_bytes = self.pragma_number("page_count")? * self.pragma_number("page_size")?;
        Ok(AutoVacuumSwitch::Switched { took_ms: started.elapsed().as_millis(), before_bytes, after_bytes })
    }

    /// Hand at most `pages` free pages back to the file system (`INCREMENTAL` only), then truncate the
    /// journal if no reader holds it. Returns the pages freed.
    pub fn release_free_pages(&self, pages: i64) -> OmniResult<i64> {
        if self.pragma_number("auto_vacuum")? != 2 {
            return Ok(0);
        }
        let before = self.pragma_number("freelist_count")?;
        if before > 0 {
            // A pragma that steps through rows: run it to the end.
            let mut statement = self
                .connection
                .prepare(&format!("PRAGMA incremental_vacuum({})", pages.max(1)))
                .map_err(map_sqlite_error)?;
            let mut rows = statement.query([]).map_err(map_sqlite_error)?;
            while rows.next().map_err(map_sqlite_error)?.is_some() {}
        }
        let after = self.pragma_number("freelist_count")?;
        // Busy (a reader in the journal) is not an error: the next pass truncates.
        let _ = self.connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(before - after)
    }
}
