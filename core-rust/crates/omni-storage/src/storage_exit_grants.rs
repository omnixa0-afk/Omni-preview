// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md, stage 2): which
// devices this device lets out to the internet, and how it lets them out.
//
// A grant is for one DEVICE of one account (a new phone of the same person needs its own), with a
// mode (ask every session, or unattended) and a revision. A revoked grant keeps its row with
// `revoked_at_unix_ms` set, so its revision goes on growing: a session opened under an older revision
// never passes the check again, even after a new grant for the same device. Whether the account is
// still an approved, unblocked contact is decided where grants are used (omni-app).

/// One device's grant, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitGrant {
    pub remote_account_id: AccountId,
    pub remote_device_id: DeviceId,
    pub mode: omni_types::ExitGrantMode,
    /// Grows on every change of this row (grant, mode change, revocation).
    pub revision: i64,
    pub changed_at_unix_ms: i64,
}

/// What a device said about our exit through it (`ExitGrantNoticeV1`), as stored on A.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitOffer {
    pub remote_account_id: AccountId,
    pub remote_device_id: DeviceId,
    /// `None` — it gives us no exit (took it back).
    pub mode: Option<omni_types::ExitGrantMode>,
    pub said_at_unix_ms: i64,
}

/// The local proxy on A, kept so an application set up once keeps working: the port it asks for
/// first, whether Omni should also carry the Windows system proxy through it, and whether Omni's web
/// couriers (rendezvous over ntfy / Nostr) go out through the exit while it is connected — the one
/// exception to Omni's own traffic being direct, off unless the user chose it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExitLocalProxy {
    pub port: u16,
    pub system_proxy: bool,
    pub couriers_via_exit: bool,
}

/// How this device lets traffic out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExitWaySetting {
    /// Straight from this device, public addresses only.
    #[default]
    Direct,
    /// Through a SOCKS5 proxy on this device's loopback (a VPN client's local entry): names go to it
    /// as names.
    LocalSocks5 { port: u16 },
}

/// This device's exit: its way out, whether it is paused (grants kept, no sessions), and an optional
/// speed cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitSettings {
    pub way: ExitWaySetting,
    pub paused: bool,
    #[serde(default)]
    pub limit_mbit: Option<u32>,
}

const EXIT_MODE_ASK: &str = "ask";
const EXIT_MODE_UNATTENDED: &str = "unattended";

fn exit_mode_text(mode: omni_types::ExitGrantMode) -> &'static str {
    match mode {
        omni_types::ExitGrantMode::Ask => EXIT_MODE_ASK,
        omni_types::ExitGrantMode::Unattended => EXIT_MODE_UNATTENDED,
    }
}

impl Storage {
    /// Grant `device` of `account` an exit in `mode`, or revoke it (`None`). Returns the row's new
    /// revision; revoking what was never granted changes nothing and returns 0.
    pub fn set_exit_grant(
        &self,
        account: &AccountId,
        device: &DeviceId,
        mode: Option<omni_types::ExitGrantMode>,
        now_unix_ms: i64,
    ) -> OmniResult<i64> {
        let profile_id = self.require_active_profile_id()?;
        validate_exit_grant_key(account, device)?;
        // BEGIN IMMEDIATE: the SELECT below reads what the write then changes, and a deferred
        // transaction that starts on the read takes SQLITE_BUSY_SNAPSHOT under WAL instead of
        // waiting out busy_timeout.
        self.with_immediate_transaction("set_exit_grant", |storage| {
            let current: Option<i64> = storage
                .connection
                .query_row(
                    "SELECT revision FROM exit_grants
                     WHERE profile_id = ?1 AND remote_account_id = ?2 AND remote_device_id = ?3",
                    params![profile_id.0, account.0, device.0],
                    |row| row.get(0),
                )
                .optional()
                .map_err(map_sqlite_error)?;
            if current.is_none() && mode.is_none() {
                return Ok(0);
            }
            let revision = current.unwrap_or(0) + 1;
            match mode {
                Some(mode) => storage.connection.execute(
                    "INSERT INTO exit_grants
                         (profile_id, remote_account_id, remote_device_id, mode, revision, changed_at_unix_ms, revoked_at_unix_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)
                     ON CONFLICT (profile_id, remote_account_id, remote_device_id) DO UPDATE SET
                         mode = excluded.mode, revision = excluded.revision,
                         changed_at_unix_ms = excluded.changed_at_unix_ms, revoked_at_unix_ms = NULL",
                    params![profile_id.0, account.0, device.0, exit_mode_text(mode), revision, now_unix_ms],
                ),
                None => storage.connection.execute(
                    "UPDATE exit_grants SET revision = ?4, changed_at_unix_ms = ?5, revoked_at_unix_ms = ?5
                     WHERE profile_id = ?1 AND remote_account_id = ?2 AND remote_device_id = ?3",
                    params![profile_id.0, account.0, device.0, revision, now_unix_ms],
                ),
            }
            .map_err(map_sqlite_error)?;
            Ok(revision)
        })
    }

    /// Our grant row for `device` of `account`, revoked ones included: its mode (`None` when revoked)
    /// and when it last changed. `None` — never granted.
    pub fn exit_grant_state(
        &self,
        account: &AccountId,
        device: &DeviceId,
    ) -> OmniResult<Option<(Option<omni_types::ExitGrantMode>, i64)>> {
        let profile_id = self.require_active_profile_id()?;
        let row: Option<(String, i64, Option<i64>)> = self
            .connection
            .query_row(
                "SELECT mode, changed_at_unix_ms, revoked_at_unix_ms FROM exit_grants
                 WHERE profile_id = ?1 AND remote_account_id = ?2 AND remote_device_id = ?3",
                params![profile_id.0, account.0, device.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(row.map(|(mode, changed_at, revoked_at)| {
            let mode = revoked_at.is_none().then(|| exit_mode_from_text(&mode));
            (mode, changed_at)
        }))
    }

    /// Keep what `device` of `account` said about our exit through it, if it is newer than what we
    /// hold. Returns whether it was kept.
    pub fn record_exit_offer(
        &self,
        account: &AccountId,
        device: &DeviceId,
        mode: Option<omni_types::ExitGrantMode>,
        said_at_unix_ms: i64,
    ) -> OmniResult<bool> {
        let profile_id = self.require_active_profile_id()?;
        validate_exit_grant_key(account, device)?;
        let changed = self
            .connection
            .execute(
                "INSERT INTO exit_offers (profile_id, remote_account_id, remote_device_id, mode, said_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (profile_id, remote_account_id, remote_device_id) DO UPDATE SET
                     mode = excluded.mode, said_at_unix_ms = excluded.said_at_unix_ms
                 WHERE excluded.said_at_unix_ms > exit_offers.said_at_unix_ms",
                params![profile_id.0, account.0, device.0, mode.map(exit_mode_text), said_at_unix_ms],
            )
            .map_err(map_sqlite_error)?;
        Ok(changed > 0)
    }

    /// What the devices said about our exit through them.
    pub fn list_exit_offers(&self) -> OmniResult<Vec<ExitOffer>> {
        let profile_id = self.require_active_profile_id()?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT remote_account_id, remote_device_id, mode, said_at_unix_ms FROM exit_offers
                 WHERE profile_id = ?1 ORDER BY remote_account_id ASC, remote_device_id ASC",
            )
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map(params![profile_id.0], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?))
            })
            .map_err(map_sqlite_error)?;
        let mut offers = Vec::new();
        for row in rows {
            let (account, device, mode, said_at_unix_ms) = row.map_err(map_sqlite_error)?;
            offers.push(ExitOffer {
                remote_account_id: AccountId(account),
                remote_device_id: DeviceId(device),
                mode: mode.as_deref().map(exit_mode_from_text),
                said_at_unix_ms,
            });
        }
        Ok(offers)
    }

    /// The local proxy's kept port, system-proxy flag and couriers flag (all default until set).
    pub fn exit_local_proxy(&self) -> OmniResult<ExitLocalProxy> {
        let profile_id = self.require_active_profile_id()?;
        let row: Option<(i64, i64, i64)> = self
            .connection
            .query_row(
                "SELECT port, system_proxy, couriers_via_exit FROM exit_local_proxy WHERE profile_id = ?1",
                params![profile_id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(row
            .map(|(port, system_proxy, couriers_via_exit)| ExitLocalProxy {
                port: u16::try_from(port).unwrap_or(0),
                system_proxy: system_proxy != 0,
                couriers_via_exit: couriers_via_exit != 0,
            })
            .unwrap_or_default())
    }

    /// Whether the proxy is on at all for the active profile (off until the user turns it on).
    pub fn proxy_feature_enabled(&self) -> OmniResult<bool> {
        let profile_id = self.require_active_profile_id()?;
        let on: Option<i64> = self
            .connection
            .query_row("SELECT feature_enabled FROM exit_local_proxy WHERE profile_id = ?1", params![profile_id.0], |row| row.get(0))
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(on.unwrap_or(0) != 0)
    }

    /// Turn the proxy on or off for the active profile (the port and flags of the row stay).
    pub fn set_proxy_feature_enabled(&self, on: bool) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO exit_local_proxy (profile_id, port, feature_enabled) VALUES (?1, 0, ?2)
                 ON CONFLICT (profile_id) DO UPDATE SET feature_enabled = excluded.feature_enabled",
                params![profile_id.0, i64::from(on)],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// Keep the port the local proxy got (it asks for it first next time) and the two flags.
    pub fn set_exit_local_proxy(&self, proxy: &ExitLocalProxy) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        self.connection
            .execute(
                "INSERT INTO exit_local_proxy (profile_id, port, system_proxy, couriers_via_exit) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (profile_id) DO UPDATE SET port = excluded.port, system_proxy = excluded.system_proxy,
                                                        couriers_via_exit = excluded.couriers_via_exit",
                params![
                    profile_id.0,
                    i64::from(proxy.port),
                    i64::from(proxy.system_proxy),
                    i64::from(proxy.couriers_via_exit)
                ],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// The standing (not revoked) grants of this profile, by account and device.
    pub fn list_exit_grants(&self) -> OmniResult<Vec<ExitGrant>> {
        let profile_id = self.require_active_profile_id()?;
        let mut statement = self
            .connection
            .prepare(
                "SELECT remote_account_id, remote_device_id, mode, revision, changed_at_unix_ms FROM exit_grants
                 WHERE profile_id = ?1 AND revoked_at_unix_ms IS NULL
                 ORDER BY remote_account_id ASC, remote_device_id ASC",
            )
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map(params![profile_id.0], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(map_sqlite_error)?;
        let mut grants = Vec::new();
        for row in rows {
            let (account, device, mode, revision, changed_at_unix_ms) = row.map_err(map_sqlite_error)?;
            grants.push(ExitGrant {
                remote_account_id: AccountId(account),
                remote_device_id: DeviceId(device),
                mode: exit_mode_from_text(&mode),
                revision,
                changed_at_unix_ms,
            });
        }
        Ok(grants)
    }

    /// The standing grant of `device` of `account`, if any.
    pub fn exit_grant(&self, account: &AccountId, device: &DeviceId) -> OmniResult<Option<ExitGrant>> {
        Ok(self
            .list_exit_grants()?
            .into_iter()
            .find(|grant| &grant.remote_account_id == account && &grant.remote_device_id == device))
    }

    /// This profile's exit settings (direct and not paused until set).
    pub fn exit_settings(&self) -> OmniResult<ExitSettings> {
        let profile_id = self.require_active_profile_id()?;
        let row: Option<(String, Option<i64>, i64, Option<i64>)> = self
            .connection
            .query_row(
                "SELECT way, socks_port, paused, limit_mbit FROM exit_settings WHERE profile_id = ?1",
                params![profile_id.0],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        let Some((way, port, paused, limit_mbit)) = row else {
            return Ok(ExitSettings::default());
        };
        let way = match (way.as_str(), port.and_then(|port| u16::try_from(port).ok())) {
            ("local_socks5", Some(port)) if port != 0 => ExitWaySetting::LocalSocks5 { port },
            _ => ExitWaySetting::Direct,
        };
        Ok(ExitSettings {
            way,
            paused: paused != 0,
            limit_mbit: limit_mbit.and_then(|value| u32::try_from(value).ok()).filter(|value| *value != 0),
        })
    }

    /// Save the exit settings. Port 0 and a speed cap of 0 are refused.
    pub fn set_exit_settings(&self, settings: ExitSettings, now_unix_ms: i64) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        let (way, port) = match settings.way {
            ExitWaySetting::Direct => ("direct", None),
            ExitWaySetting::LocalSocks5 { port } => {
                if port == 0 {
                    return Err(OmniError::InvalidInput("the local SOCKS5 port must not be 0".to_string()));
                }
                ("local_socks5", Some(i64::from(port)))
            }
        };
        if settings.limit_mbit == Some(0) {
            return Err(OmniError::InvalidInput("the speed limit must be at least 1 Mbit/s".to_string()));
        }
        self.connection
            .execute(
                "INSERT INTO exit_settings (profile_id, way, socks_port, paused, limit_mbit, changed_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (profile_id) DO UPDATE SET
                     way = excluded.way, socks_port = excluded.socks_port, paused = excluded.paused,
                     limit_mbit = excluded.limit_mbit, changed_at_unix_ms = excluded.changed_at_unix_ms",
                params![
                    profile_id.0,
                    way,
                    port,
                    i64::from(settings.paused),
                    settings.limit_mbit.map(i64::from),
                    now_unix_ms
                ],
            )
            .map_err(map_sqlite_error)?;
        Ok(())
    }

    /// The port this profile's local proxy keeps, if it ever bound one (the loop guard compares an
    /// upstream port against it).
    pub fn exit_local_proxy_port(&self) -> OmniResult<Option<u16>> {
        let profile_id = self.require_active_profile_id()?;
        let port: Option<i64> = self
            .connection
            .query_row(
                "SELECT port FROM exit_local_proxy WHERE profile_id = ?1",
                params![profile_id.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_error)?;
        Ok(port.and_then(|port| u16::try_from(port).ok()).filter(|port| *port != 0))
    }
}

fn exit_mode_from_text(mode: &str) -> omni_types::ExitGrantMode {
    if mode == EXIT_MODE_UNATTENDED {
        omni_types::ExitGrantMode::Unattended
    } else {
        omni_types::ExitGrantMode::Ask
    }
}

fn validate_exit_grant_key(account: &AccountId, device: &DeviceId) -> OmniResult<()> {
    for value in [&account.0, &device.0] {
        if value.trim().is_empty() || value.len() > 256 {
            return Err(OmniError::InvalidInput("exit grant account or device id is empty or too long".to_string()));
        }
    }
    Ok(())
}

// The rules of A's local proxy (docs/decisions/proxy-rules-on-the-client.md, stage 3d): an ordered
// list, the first enabled rule that matches decides, «Всё остальное» decides the rest. Stored as the
// editor gave them (lines as typed); omni-app checks and compiles them before they are saved.

/// What a rule does with a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyRuleAction {
    /// To the connected friend's device, the name as a name.
    ViaFriend,
    /// From this device itself.
    Direct,
    /// Refused here.
    Block,
}

impl ProxyRuleAction {
    fn as_text(self) -> &'static str {
        match self {
            Self::ViaFriend => "via_friend",
            Self::Direct => "direct",
            Self::Block => "block",
        }
    }

    fn from_text(text: &str) -> OmniResult<Self> {
        match text {
            "via_friend" => Ok(Self::ViaFriend),
            "direct" => Ok(Self::Direct),
            "block" => Ok(Self::Block),
            other => Err(OmniError::Storage(format!("unknown proxy rule action {other:?}"))),
        }
    }
}

/// One rule: its lines (names, suffixes, addresses, CIDR), what it does, whether it is on, and an
/// optional name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRule {
    pub enabled: bool,
    #[serde(default)]
    pub name: Option<String>,
    pub entries: Vec<String>,
    pub action: ProxyRuleAction,
}

/// The whole list, in order, and what happens to everything no rule matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyRules {
    pub rules: Vec<ProxyRule>,
    pub otherwise: ProxyRuleAction,
}

impl Storage {
    /// The saved rules, or `None` when this profile never saved any (omni-app gives the default list).
    pub fn proxy_rules(&self) -> OmniResult<Option<ProxyRules>> {
        // One transaction: «Всё остальное» and the rows are read from the same save.
        self.with_immediate_transaction("proxy_rules", Self::proxy_rules_now)
    }

    fn proxy_rules_now(&self) -> OmniResult<Option<ProxyRules>> {
        let profile_id = self.require_active_profile_id()?;
        let otherwise: Option<String> = self
            .connection
            .query_row(
                "SELECT proxy_rules_otherwise FROM exit_local_proxy WHERE profile_id = ?1",
                params![profile_id.0],
                |row| row.get(0),
            )
            .optional()
            .map_err(map_sqlite_error)?
            .flatten();
        let Some(otherwise) = otherwise else {
            return Ok(None);
        };
        let mut statement = self
            .connection
            .prepare(
                "SELECT enabled, name, entries, action FROM proxy_rules WHERE profile_id = ?1 ORDER BY position ASC",
            )
            .map_err(map_sqlite_error)?;
        let rows = statement
            .query_map(params![profile_id.0], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
            })
            .map_err(map_sqlite_error)?;
        let mut rules = Vec::new();
        for row in rows {
            let (enabled, name, entries, action) = row.map_err(map_sqlite_error)?;
            rules.push(ProxyRule {
                enabled: enabled != 0,
                name,
                entries: if entries.is_empty() { Vec::new() } else { entries.split('\n').map(str::to_string).collect() },
                action: ProxyRuleAction::from_text(&action)?,
            });
        }
        Ok(Some(ProxyRules { rules, otherwise: ProxyRuleAction::from_text(&otherwise)? }))
    }

    /// Replace the whole list as one transaction (all or nothing). A line may not hold a line break.
    pub fn set_proxy_rules(&self, rules: &ProxyRules) -> OmniResult<()> {
        let profile_id = self.require_active_profile_id()?;
        if rules.rules.iter().flat_map(|rule| &rule.entries).any(|entry| entry.contains(['\n', '\r'])) {
            return Err(OmniError::InvalidInput("a proxy rule line holds a line break".into()));
        }
        self.with_immediate_transaction("set_proxy_rules", |storage| {
            storage
                .connection
                .execute("DELETE FROM proxy_rules WHERE profile_id = ?1", params![profile_id.0])
                .map_err(map_sqlite_error)?;
            for (position, rule) in rules.rules.iter().enumerate() {
                storage
                    .connection
                    .execute(
                        "INSERT INTO proxy_rules (profile_id, position, enabled, name, entries, action)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            profile_id.0,
                            i64::try_from(position).unwrap_or(i64::MAX),
                            i64::from(rule.enabled),
                            rule.name,
                            rule.entries.join("\n"),
                            rule.action.as_text()
                        ],
                    )
                    .map_err(map_sqlite_error)?;
            }
            // The port column has no default: a fresh row keeps 0 (none yet) until the proxy binds.
            storage
                .connection
                .execute(
                    "INSERT INTO exit_local_proxy (profile_id, port, proxy_rules_otherwise) VALUES (?1, 0, ?2)
                     ON CONFLICT (profile_id) DO UPDATE SET proxy_rules_otherwise = excluded.proxy_rules_otherwise",
                    params![profile_id.0, rules.otherwise.as_text()],
                )
                .map_err(map_sqlite_error)?;
            Ok(())
        })
    }
}
