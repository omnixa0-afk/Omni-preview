// Standing remote access between us and a contact (docs/decisions/remote-access-for-contacts.md).
// This file is the state plane only: the owner's grant per contact, and what each device of a
// contact told us it lets us do. No session, no input — starting a session lives elsewhere, by design, so the "who is
// allowed" decision is small, auditable, and separate from the mechanism that acts on it.

use omni_identity::{ContactId, DeviceId, TrustState};
use omni_storage::ContactRemoteAccessRecord;
use omni_types::{OmniError, OmniResult, RemoteAccessMode};

use crate::{current_unix_ms, OmniApp};

/// A contact's computer that lets us control it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RemoteComputer {
    pub device_id: DeviceId,
    /// What the computer calls itself, as it last told us.
    pub device_label: Option<String>,
    pub mode: RemoteAccessMode,
    pub level: omni_types::RemoteAccessLevel,
    /// A link with this very device stands now.
    pub reachable: bool,
}

/// Remote access with one contact, both directions: ours to this computer, theirs by computer.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ContactRemoteAccess {
    #[serde(flatten)]
    pub granted: ContactRemoteAccessRecord,
    pub received: Vec<RemoteComputer>,
}

impl OmniApp {
    /// Remote access with one contact, both directions (for the contact card).
    pub fn get_contact_remote_access(&self, contact_id: &ContactId) -> OmniResult<ContactRemoteAccess> {
        let _ = self.ensure_runtime_profile_active("get_contact_remote_access")?;
        Ok(ContactRemoteAccess {
            granted: self.storage.get_contact_remote_access(contact_id)?,
            received: self.computers_we_may_control(contact_id)?.into_iter().map(|(computer, _)| computer).collect(),
        })
    }

    /// The contact's computers that let us control them, each with its dialog. A device revoked by
    /// its account is not among them, whatever it said before.
    fn computers_we_may_control(&self, contact_id: &ContactId) -> OmniResult<Vec<(RemoteComputer, String)>> {
        let offers = self.storage.list_remote_access_offers(contact_id)?;
        if offers.is_empty() {
            return Ok(Vec::new());
        }
        let Some(account) = self.storage.get_contact(contact_id)?.remote_account_id else {
            return Ok(Vec::new());
        };
        let mesh = self.mesh_runtime();
        let devices = crate::app_exit_sessions::contact_devices(&self.storage, contact_id, &account)?;
        Ok(offers
            .into_iter()
            .filter_map(|offer| {
                let (_, dialog_key) = devices.iter().find(|(device, _)| device == &offer.remote_device_id)?;
                let reachable = mesh.as_ref().is_some_and(|mesh| {
                    crate::app_exit_sessions::dialog_node(&self.storage, &account, dialog_key)
                        .is_some_and(|node| mesh.has_link(&node))
                });
                let computer = RemoteComputer {
                    device_label: crate::app_exit_sessions::device_name(&self.storage, &account, &offer.remote_device_id),
                    device_id: offer.remote_device_id,
                    mode: offer.mode,
                    level: offer.level,
                    reachable,
                };
                Some((computer, dialog_key.clone()))
            })
            .collect())
    }

    /// Every contact we ever let control this computer (the Settings list).
    pub fn list_contact_remote_access(&self) -> OmniResult<Vec<ContactRemoteAccessRecord>> {
        let _ = self.ensure_runtime_profile_active("list_contact_remote_access")?;
        self.storage.list_contact_remote_access()
    }

    /// Let this contact control our computer (`Some(mode)`) or stop (`None`). Only a verified contact
    /// may be granted — an unverified key could be an impostor's, and a key swap at first contact
    /// would otherwise become access to this computer. Revoking is always allowed.
    pub fn set_contact_remote_access_granted(
        &self,
        contact_id: &ContactId,
        mode: Option<RemoteAccessMode>,
    ) -> OmniResult<ContactRemoteAccessRecord> {
        let _ = self.ensure_runtime_profile_active("set_contact_remote_access_granted")?;
        if mode.is_some() {
            // Granting or loosening (ask → without a question) widens someone's access: not by the
            // hand of someone controlling this computer. Revoking always goes.
            self.refuse_while_controlled_with_limited_access("granting remote access")?;
            let card = self.storage.get_contact_card(contact_id)?;
            if card.trust_state != TrustState::Verified {
                return Err(OmniError::InvalidInput(
                    "remote access can be granted only to a verified contact; verify the contact first".into(),
                ));
            }
        }
        let record = self.storage.set_contact_remote_access_granted(contact_id, mode, current_unix_ms())?;
        if mode.is_none() {
            // Revoked mid-session: the session ends now, not when the controller lets go.
            self.end_remote_control_owned_by(contact_id);
        }
        // Best-effort: an offline contact hears it on its next link (the on-link re-send).
        let _ = self.send_remote_access_grant_to_contact(contact_id);
        Ok(record)
    }

    /// What a granted contact may do here (docs/decisions/remote-control-v2.md §1). Raising to full
    /// is for the owner at this computer: the shell asks the system's elevation prompt first, and
    /// the core refuses it while anyone controls this computer with limited access. Lowering always
    /// goes, and a running session of that contact is lowered with it at once.
    pub fn set_contact_remote_access_level(
        &self,
        contact_id: &ContactId,
        level: omni_types::RemoteAccessLevel,
    ) -> OmniResult<ContactRemoteAccessRecord> {
        let _ = self.ensure_runtime_profile_active("set_contact_remote_access_level")?;
        if level == omni_types::RemoteAccessLevel::Full {
            self.refuse_while_controlled_with_limited_access("raising remote access to full")?;
        }
        let record = self.storage.set_contact_remote_access_level(contact_id, level, current_unix_ms())?;
        if level == omni_types::RemoteAccessLevel::Limited {
            self.lower_running_session_of(contact_id)?;
        }
        let _ = self.send_remote_access_grant_to_contact(contact_id);
        Ok(record)
    }

    /// Someone controls this computer with limited access right now: an owner session at the
    /// limited level, or control we granted in an ordinary call (1:1 or group) — those are always
    /// limited. In an owner session the shell grants control through the call's screen control as
    /// well, so there the session's level decides, not that grant (stand 2026-12-11: a full session
    /// refused a mesh invite).
    pub fn controlled_with_limited_access(&self) -> bool {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let session_level = crate::current_call_runtime(&db_path).ok().flatten().and_then(|runtime| {
            runtime
                .summary
                .remote_control
                .filter(|session| {
                    session.role == omni_types::RemoteControlRole::Owner
                        && matches!(runtime.summary.state, omni_types::CallState::Active | omni_types::CallState::Reconnecting)
                })
                .map(|session| session.level)
        });
        let granted_in_this_call = match session_level {
            Some(level) => level == omni_types::RemoteAccessLevel::Limited,
            None => self.call_screen_control_state().i_grant,
        };
        granted_in_this_call || self.we_grant_group_screen_control()
    }

    /// What widens anyone's rights on this computer (remote access, the proxy, keys, backups, new
    /// contacts) is not done while it is controlled with limited access: the hand on the mouse may be
    /// the controller's, or a program the controller started (docs/decisions/remote-control-v2.md §1).
    pub(crate) fn refuse_while_controlled_with_limited_access(&self, what: &str) -> OmniResult<()> {
        if self.controlled_with_limited_access() {
            return Err(OmniError::InvalidInput(format!(
                "{what} is not allowed while this computer is controlled remotely with limited access"
            )));
        }
        Ok(())
    }

    fn lower_running_session_of(&self, contact_id: &ContactId) -> OmniResult<()> {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let Some(runtime) = crate::current_call_runtime(&db_path)? else {
            return Ok(());
        };
        let Some(session) = runtime.summary.remote_control.as_ref() else {
            return Ok(());
        };
        if session.role != omni_types::RemoteControlRole::Owner
            || runtime.summary.contact_id.as_deref() != Some(contact_id.0.as_str())
            || session.level == omni_types::RemoteAccessLevel::Limited
        {
            return Ok(());
        }
        crate::change_current_call(&self.storage, &runtime.summary.call_id, |runtime| {
            if let Some(session) = runtime.summary.remote_control.as_mut() {
                session.level = omni_types::RemoteAccessLevel::Limited;
            }
            Ok(())
        })
        .map(|_| ())
    }

    /// Start controlling this contact's computer: a call of its own kind (no microphone, no camera)
    /// whose invite asks for control. Refused here if the contact never told us it allows it; even
    /// when it did, the contact's core decides again (its grant may be gone) and may ask its owner.
    /// `device`: which of the contact's computers; not needed while only one lets us. The request goes
    /// to that computer alone — never to all, for whichever answers first.
    pub fn request_remote_control(
        &self,
        contact_id: &ContactId,
        device: Option<&DeviceId>,
    ) -> OmniResult<omni_types::CallSummary> {
        let _ = self.ensure_runtime_profile_active("request_remote_control")?;
        let mut computers = self.computers_we_may_control(contact_id)?;
        if let Some(device) = device {
            computers.retain(|(computer, _)| &computer.device_id == device);
        }
        let dialog_key = match computers.as_slice() {
            [] => {
                return Err(OmniError::InvalidInput(
                    "this contact has not allowed you to control their computer".into(),
                ))
            }
            [(_, dialog_key)] => dialog_key,
            _ => {
                return Err(OmniError::InvalidInput(
                    "several computers of this contact allow control: say which one".into(),
                ))
            }
        };
        self.place_call_of_kind(dialog_key, true)
    }

    fn end_remote_control_owned_by(&self, contact_id: &ContactId) {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let Ok(Some(runtime)) = crate::current_call_runtime(&db_path) else {
            return;
        };
        let owned_by_contact = runtime.summary.contact_id.as_deref() == Some(contact_id.0.as_str())
            && runtime
                .summary
                .remote_control
                .is_some_and(|session| session.role == omni_types::RemoteControlRole::Owner);
        if owned_by_contact {
            let call_id = runtime.summary.call_id.clone();
            let _ = match runtime.summary.state {
                omni_types::CallState::Ringing => {
                    self.decline_call(&call_id, omni_types::CallDeclineReason::SecurityBlocked)
                }
                _ => self.hang_up_call(&call_id),
            };
        }
    }

    fn send_remote_access_grant_to_contact(&self, contact_id: &ContactId) -> OmniResult<()> {
        let Some(account) = self.storage.get_contact(contact_id)?.remote_account_id else {
            return Ok(());
        };
        let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
        // Every device of the contact: one that hears nothing goes on showing what it no longer has.
        // One not linked now hears it on its next link; one without a session, when that is ready.
        for (device, dialog_key) in crate::app_exit_sessions::contact_devices(&self.storage, contact_id, &account)? {
            let session = crate::established_session_with_device(
                &self.storage,
                &self.transport,
                &account,
                &device,
                &dialog_key,
                "a standing grant waits",
            );
            if let Ok(Some(session)) = session {
                let _ = crate::send_remote_access_grant_for_session(&self.storage, &self.transport, &session, &dialog_key);
            }
        }
        Ok(())
    }
}

/// A contact told us whether it lets us control its computer (inbound `RemoteAccessGrantV1`). Stored
/// so we can show the "Управлять" affordance; the contact's own core still decides each session.
/// How far ahead of our clock a contact's remote-access word may be dated; later counts as this.
const GRANT_CLOCK_AHEAD_MS: i64 = 5 * 60 * 1000;

pub(crate) fn handle_incoming_remote_access_grant(
    storage: &omni_storage::Storage,
    dialog_key: &str,
    device: &DeviceId,
    grant: &omni_types::RemoteAccessGrantV1,
) -> OmniResult<()> {
    let Some(contact) = storage.resolve_contact_for_dialog(dialog_key)? else {
        return Ok(()); // a grant from someone who is not a contact we track changes nothing
    };
    // Not ahead of our clock: the newer word wins, and a grant dated i64::MAX stood over the
    // revocation that came after it (blind audit 2026-11-12, pass 16).
    let said_at = grant.sent_at_unix_ms.min(crate::current_unix_ms() + GRANT_CLOCK_AHEAD_MS);
    storage.record_remote_access_offer(&contact.contact_id, device, grant.mode, grant.level, said_at)?;
    if grant.mode.is_none() {
        // Withdrawn while we control their computer: our side of the session ends now (A04, audit
        // 2026-11-09 #6). Their core ended it and refuses our input already; this one no longer
        // shows a session that is not there, nor sends into it.
        let db_path = storage.db_path().to_string_lossy().to_string();
        let controlling = crate::current_call_runtime(&db_path)?.is_some_and(|runtime| {
            runtime.summary.contact_id.as_deref() == Some(contact.contact_id.0.as_str())
                && &runtime.remote_device_id == device
                && runtime
                    .summary
                    .remote_control
                    .is_some_and(|session| session.role == omni_types::RemoteControlRole::Controller)
        });
        if controlling {
            crate::end_runtime_call(storage, &db_path, omni_types::CallOutcome::Completed, None, crate::current_unix_ms())?;
        }
    }
    Ok(())
}
