// Standing remote access between us and a contact (docs/decisions/remote-access-for-contacts.md).
// What WE let the contact do to this computer is one row per contact (the decision every session is
// checked against). What the contact lets us do is said by each of its computers for itself, so it
// is one row per device (only shown — that computer's own core decides). Kept apart from
// `contacts`: an access grant is not identity or relationship state.

/// What we let one contact do here.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContactRemoteAccessRecord {
    pub contact_id: ContactId,
    /// We let the contact control this computer; `None` — we don't.
    pub granted_mode: Option<omni_types::RemoteAccessMode>,
    /// When our side last changed (grant or revocation) — what the contact must hear about.
    pub granted_changed_at_unix_ms: Option<i64>,
    pub last_session_at_unix_ms: Option<i64>,
    /// What the contact may do here (docs/decisions/remote-control-v2.md §1); limited until raised.
    #[serde(default)]
    pub granted_level: omni_types::RemoteAccessLevel,
}

/// One device of a contact lets us control it, as that device last told us.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteAccessOffer {
    pub remote_device_id: DeviceId,
    pub mode: omni_types::RemoteAccessMode,
    pub level: omni_types::RemoteAccessLevel,
}

impl ContactRemoteAccessRecord {
    fn empty(contact_id: ContactId) -> Self {
        Self {
            contact_id,
            granted_mode: None,
            granted_changed_at_unix_ms: None,
            last_session_at_unix_ms: None,
            granted_level: omni_types::RemoteAccessLevel::Limited,
        }
    }
}

impl Storage {
    pub fn get_contact_remote_access(&self, contact_id: &ContactId) -> OmniResult<ContactRemoteAccessRecord> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .query_row(
                "SELECT contact_id, granted_mode, granted_changed_at_unix_ms, last_session_at_unix_ms, granted_level
                 FROM contact_remote_access WHERE profile_id = ?1 AND contact_id = ?2",
                params![profile_id.0, contact_id.0],
                remote_access_from_row,
            )
            .optional()
            .map_err(map_sqlite_error)
            .map(|row| row.unwrap_or_else(|| ContactRemoteAccessRecord::empty(contact_id.clone())))
    }

    /// Every contact we ever let control this computer.
    pub fn list_contact_remote_access(&self) -> OmniResult<Vec<ContactRemoteAccessRecord>> {
        let profile_id = self.require_active_profile_id()?;
        let mut stmt = self
            .connection
            .prepare(
                "SELECT contact_id, granted_mode, granted_changed_at_unix_ms, last_session_at_unix_ms, granted_level
                 FROM contact_remote_access WHERE profile_id = ?1 ORDER BY contact_id",
            )
            .map_err(map_sqlite_error)?;
        let rows = stmt
            .query_map(params![profile_id.0], remote_access_from_row)
            .map_err(map_sqlite_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(map_sqlite_error)
    }

    /// Our side: let the contact control this computer (`Some(mode)`) or stop (`None`).
    pub fn set_contact_remote_access_granted(
        &self,
        contact_id: &ContactId,
        mode: Option<omni_types::RemoteAccessMode>,
        now_unix_ms: i64,
    ) -> OmniResult<ContactRemoteAccessRecord> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO contact_remote_access (profile_id, contact_id, granted_mode, granted_changed_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (profile_id, contact_id) DO UPDATE SET
                    granted_mode = excluded.granted_mode,
                    granted_changed_at_unix_ms = excluded.granted_changed_at_unix_ms,
                    -- A revocation forgets the level: a grant given again starts limited.
                    granted_level = CASE WHEN excluded.granted_mode IS NULL THEN NULL ELSE contact_remote_access.granted_level END",
                params![profile_id.0, contact_id.0, mode.map(|m| m.as_db_value()), now_unix_ms],
            )
            .map_err(map_sqlite_error)?;
        self.get_contact_remote_access(contact_id)
    }

    /// What a granted contact may do here. The caller checks that raising it was confirmed through
    /// the system's elevation prompt and that no limited session is running.
    pub fn set_contact_remote_access_level(
        &self,
        contact_id: &ContactId,
        level: omni_types::RemoteAccessLevel,
        now_unix_ms: i64,
    ) -> OmniResult<ContactRemoteAccessRecord> {
        let profile_id = self.require_active_profile_id()?;
        let changed = self
            .connection
            .execute(
                "UPDATE contact_remote_access SET granted_level = ?3, granted_changed_at_unix_ms = ?4
                 WHERE profile_id = ?1 AND contact_id = ?2 AND granted_mode IS NOT NULL",
                params![profile_id.0, contact_id.0, level.as_db_value(), now_unix_ms],
            )
            .map_err(map_sqlite_error)?;
        if changed == 0 {
            return Err(OmniError::InvalidInput("remote access is not granted to this contact".into()));
        }
        self.get_contact_remote_access(contact_id)
    }

    /// A device's word about our access to it; `None` — it takes it back. An older word than the one we
    /// hold is ignored, so a grant re-sent on reconnect cannot undo a newer revocation that overtook it.
    pub fn record_remote_access_offer(
        &self,
        contact_id: &ContactId,
        device_id: &DeviceId,
        mode: Option<omni_types::RemoteAccessMode>,
        level: omni_types::RemoteAccessLevel,
        said_at_unix_ms: i64,
    ) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO remote_access_offers (profile_id, contact_id, remote_device_id, mode, level, said_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (profile_id, contact_id, remote_device_id) DO UPDATE SET
                    mode = excluded.mode, level = excluded.level, said_at_unix_ms = excluded.said_at_unix_ms
                 WHERE excluded.said_at_unix_ms > remote_access_offers.said_at_unix_ms",
                params![profile_id.0, contact_id.0, device_id.0, mode.map(|m| m.as_db_value()), level.as_db_value(), said_at_unix_ms],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// The contact's devices that let us control them.
    pub fn list_remote_access_offers(&self, contact_id: &ContactId) -> OmniResult<Vec<RemoteAccessOffer>> {
        let profile_id = self.require_active_profile_id()?;
        let mut stmt = self
            .connection
            .prepare(
                "SELECT remote_device_id, mode, level FROM remote_access_offers
                 WHERE profile_id = ?1 AND contact_id = ?2 AND mode IS NOT NULL ORDER BY remote_device_id",
            )
            .map_err(map_sqlite_error)?;
        let rows = stmt
            .query_map(params![profile_id.0, contact_id.0], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
            .map_err(map_sqlite_error)?;
        let mut offers = Vec::new();
        for row in rows {
            let (device, mode, level) = row.map_err(map_sqlite_error)?;
            // A mode this build does not know is no permission.
            let Some(mode) = omni_types::RemoteAccessMode::from_db_value(&mode) else { continue };
            offers.push(RemoteAccessOffer {
                remote_device_id: DeviceId(device),
                mode,
                level: omni_types::RemoteAccessLevel::from_db_value(&level).unwrap_or_default(),
            });
        }
        Ok(offers)
    }

    pub fn note_contact_remote_access_session(&self, contact_id: &ContactId, now_unix_ms: i64) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "UPDATE contact_remote_access SET last_session_at_unix_ms = ?3
                 WHERE profile_id = ?1 AND contact_id = ?2",
                params![profile_id.0, contact_id.0, now_unix_ms],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }
}

fn remote_access_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ContactRemoteAccessRecord> {
    let mode = |value: Option<String>| value.as_deref().and_then(omni_types::RemoteAccessMode::from_db_value);
    let level = |value: Option<String>| {
        value.as_deref().and_then(omni_types::RemoteAccessLevel::from_db_value).unwrap_or_default()
    };
    Ok(ContactRemoteAccessRecord {
        contact_id: ContactId(row.get(0)?),
        granted_mode: mode(row.get(1)?),
        granted_changed_at_unix_ms: row.get(2)?,
        last_session_at_unix_ms: row.get(3)?,
        granted_level: level(row.get(4)?),
    })
}
