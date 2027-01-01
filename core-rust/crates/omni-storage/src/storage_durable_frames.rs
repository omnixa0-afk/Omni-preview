// Durable-delivery store-and-forward frame persistence (mesh P4).
//
// omni-storage holds these as **opaque wire bytes** keyed by `(feed_id, seq)` —
// it has no dependency on the omni-network frame format (clean layering; the
// network crate stays storage-agnostic). The mesh runtime snapshots the frames a
// node holds for others via `Network::export_durable`, persists them here, and
// restores them through `Network::import_durable` on startup so store-and-forward
// survives a restart. Node-global (not profile-scoped): these are relay payload
// for arbitrary destinations, not the user's content.
//
// See docs/decisions/mesh-durable-delivery.md.

impl Storage {
    /// Replace all persisted durable frames with `frames` — a list of
    /// `(feed_id, seq, wire, handled)`. Matches the network layer's snapshot seam
    /// (`export_durable` → replace): deleted, expired and delivered frames don't linger across restart.
    /// Only what differs is written: this runs up to twice a minute, and one new frame used to write
    /// the thousands held again, megabytes each time. Returns the count stored.
    pub fn replace_durable_frames(&self, frames: &[(Vec<u8>, i64, Vec<u8>, bool)]) -> OmniResult<usize> {
        // One transaction: this now runs periodically (not only on mesh stop), and thousands of
        // autocommitted inserts would each pay an fsync.
        self.with_immediate_transaction("replace_durable_frames", |storage| {
            let mut gone: std::collections::HashSet<(Vec<u8>, i64)> = {
                let mut held = storage.connection.prepare("SELECT feed_id, seq FROM durable_frames").map_err(map_sqlite_error)?;
                let rows = held.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(map_sqlite_error)?;
                rows.collect::<Result<_, _>>().map_err(map_sqlite_error)?
            };
            let mut store = storage
                .connection
                .prepare(
                    "INSERT INTO durable_frames (feed_id, seq, wire, handled) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (feed_id, seq) DO UPDATE SET wire = excluded.wire, handled = excluded.handled
                     WHERE durable_frames.wire IS NOT excluded.wire OR durable_frames.handled IS NOT excluded.handled",
                )
                .map_err(map_sqlite_error)?;
            for (feed_id, seq, wire, handled) in frames {
                store.execute(params![feed_id, seq, wire, handled]).map_err(map_sqlite_error)?;
                gone.remove(&(feed_id.clone(), *seq));
            }
            let mut remove = storage
                .connection
                .prepare("DELETE FROM durable_frames WHERE feed_id = ?1 AND seq = ?2")
                .map_err(map_sqlite_error)?;
            for (feed_id, seq) in gone {
                remove.execute(params![feed_id, seq]).map_err(map_sqlite_error)?;
            }
            Ok(frames.len())
        })
    }

    /// Whose frames are held, the most first: (the sender node's address prefix in hex, frames, bytes).
    pub fn durable_frame_sources(&self) -> OmniResult<Vec<(String, i64, i64)>> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT LOWER(HEX(SUBSTR(feed_id, 1, 8))), COUNT(*), SUM(LENGTH(wire)) FROM durable_frames
                 GROUP BY 1 ORDER BY 2 DESC, 1",
            )
            .map_err(map_sqlite_error)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).map_err(map_sqlite_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_error)
    }

    /// Replace the remembered handled frames that are no longer held, `(feed_id, seq, expires_at)`
    /// (`Network::export_durable_done`).
    pub fn replace_durable_done(&self, rows: &[(Vec<u8>, i64, i64)]) -> OmniResult<()> {
        self.with_immediate_transaction("replace_durable_done", |storage| {
            storage.connection.execute("DELETE FROM durable_done", []).map_err(map_sqlite_error)?;
            let mut insert = storage
                .connection
                .prepare("INSERT INTO durable_done (feed_id, seq, expires_at_unix_secs) VALUES (?1, ?2, ?3)")
                .map_err(map_sqlite_error)?;
            for (feed_id, seq, expires_at) in rows {
                insert.execute(params![feed_id, seq, expires_at]).map_err(map_sqlite_error)?;
            }
            Ok(())
        })
    }

    /// What [`Self::replace_durable_done`] kept.
    pub fn load_durable_done(&self) -> OmniResult<Vec<(Vec<u8>, i64, i64)>> {
        let mut statement = self
            .connection
            .prepare("SELECT feed_id, seq, expires_at_unix_secs FROM durable_done")
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .map_err(map_sqlite_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_error)
    }

    /// Atomically increment and return the next durable feed sequence for `peer`
    /// (per-recipient monotone). Persisted on EVERY call so it survives restart —
    /// a reused seq would let the recipient false-dedup a post-restart message
    /// (the held frame lingers until TTL). Contiguous, so the anti-entropy
    /// high-water stays tight. See docs/decisions/mesh-durable-delivery.md.
    pub fn next_durable_seq(&self, peer: &[u8]) -> OmniResult<i64> {
        self.connection
            .execute(
                "
                INSERT INTO durable_feed_seq (peer, seq) VALUES (?1, 1)
                ON CONFLICT(peer) DO UPDATE SET seq = seq + 1
                ",
                params![peer],
            )
            .map_err(map_sqlite_error)?;
        self.connection
            .query_row(
                "SELECT seq FROM durable_feed_seq WHERE peer = ?1",
                params![peer],
                |row| row.get::<_, i64>(0),
            )
            .map_err(map_sqlite_error)
    }

    /// A profile put back from a copy has old counters: the numbers since are used, and a frame under one
    /// of them would pass for had. Go on far past them.
    pub fn skip_used_durable_seqs(&self) -> OmniResult<()> {
        self.connection.execute("UPDATE durable_feed_seq SET seq = seq + 1000000", []).map_err(map_sqlite_error)?;
        Ok(())
    }

    /// Load all persisted durable-frame wire-blobs with their handled marks (to
    /// repopulate the in-memory store at startup via `Network::import_durable`).
    pub fn load_durable_frames(&self) -> OmniResult<Vec<(Vec<u8>, bool)>> {
        let mut statement = self
            .connection
            .prepare("SELECT wire, handled FROM durable_frames ORDER BY feed_id, seq")
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, bool>(1)?)))
            .map_err(map_sqlite_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_error)
    }
}
