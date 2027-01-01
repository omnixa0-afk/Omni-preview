//! How long messages and received files are kept (docs/decisions/storage-growth.md §3.4): the terms the
//! person set, and the pass that keeps to them. Off by default.

use std::time::Instant;

use omni_storage::{RetentionSettings, Storage};
use omni_types::{ChatFilesView, OmniResult, RetentionChangeV1, RetentionPreviewView};

use crate::{current_unix_ms, omni_app_trace_log, OmniApp};

/// Lines, or files, taken in one transaction.
const PORTION: usize = 200;

impl OmniApp {
    /// What the change would take right away.
    pub fn preview_retention(&self, change: &RetentionChangeV1) -> OmniResult<RetentionPreviewView> {
        let _ = self.ensure_runtime_profile_active("preview_retention")?;
        let settings = self.changed_retention(change)?;
        let now = current_unix_ms();
        if matches!(change, RetentionChangeV1::Room { .. } | RetentionChangeV1::LowDisk { .. }) {
            let files = self.storage.room_takes(room_to_free(&self.storage, &settings)?, now)?;
            return Ok(RetentionPreviewView { lines: 0, files: files_view(files) });
        }
        let takes = self.storage.retention_takes(&settings, now)?;
        Ok(RetentionPreviewView { lines: takes.lines, files: files_view(takes.files) })
    }

    /// Take the change and keep to it at once; from then on the housekeeper does, once an hour.
    pub fn set_retention(&self, change: &RetentionChangeV1) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("set_retention")?;
        let settings = self.changed_retention(change)?;
        let now = current_unix_ms();
        self.storage.save_retention_settings(&settings, now)?;
        omni_app_trace_log("storage/retention", &format!("set {change:?}"));
        apply_retention(&self.storage, &settings, now, &|| false)?;
        make_room(&self.storage, &settings, now)
    }

    fn changed_retention(&self, change: &RetentionChangeV1) -> OmniResult<RetentionSettings> {
        let mut settings = self.storage.retention_settings()?;
        match change {
            RetentionChangeV1::History { days } => settings.history_days = *days,
            RetentionChangeV1::Files { days } => settings.files_days = *days,
            RetentionChangeV1::Room { max_bytes } => settings.max_file_bytes = *max_bytes,
            RetentionChangeV1::LowDisk { on } => settings.files_on_low_disk = *on,
            RetentionChangeV1::Chat { dialog_key, days } => {
                let dialog_key = self.stored_dialog_key(dialog_key)?;
                match days {
                    Some(days) => settings.chats.insert(dialog_key, *days),
                    None => settings.chats.remove(&dialog_key),
                };
            }
        }
        Ok(settings)
    }
}

pub(crate) fn files_view(summary: omni_storage::ChatFilesSummary) -> ChatFilesView {
    ChatFilesView {
        files: summary.files,
        bytes: summary.bytes,
        again_files: summary.again_files,
        lost_files: summary.lost_files,
        lost_bytes: summary.lost_bytes,
    }
}

/// How much is to be freed for the room the person set: past their limit, or for the disk's sake.
fn room_to_free(storage: &Storage, settings: &RetentionSettings) -> OmniResult<u64> {
    let past_limit = match settings.max_file_bytes {
        0 => 0,
        max => storage.kept_files_bytes()?.saturating_sub(max),
    };
    let for_the_disk = if settings.files_on_low_disk { crate::app_disk_pressure::missing_bytes(storage) } else { 0 };
    Ok(past_limit.max(for_the_disk))
}

/// Delete the oldest received files until the room the person set is there again.
fn make_room(storage: &Storage, settings: &RetentionSettings, now: i64) -> OmniResult<()> {
    let bytes = room_to_free(storage, settings)?;
    if bytes == 0 {
        return Ok(());
    }
    let gone = storage.free_room(bytes, now)?;
    omni_app_trace_log("storage/room", &format!("to free={}KiB freed={}KiB files={}", bytes / 1024, gone.bytes / 1024, gone.files));
    Ok(())
}

/// The housekeeper's pass over the room, after its caches are cleared.
pub(crate) fn run_room_pass(storage: &Storage) {
    if let Err(error) = storage.retention_settings().and_then(|settings| make_room(storage, &settings, current_unix_ms())) {
        omni_app_trace_log("storage/room", &format!("FAILED: {error}"));
    }
}

/// The housekeeper's pass.
pub(crate) fn run_retention_pass(storage: &Storage, stopped: &dyn Fn() -> bool) {
    let pass = || -> OmniResult<()> {
        let settings = storage.retention_settings()?;
        let now = current_unix_ms();
        if settings.keeps_everything() {
            return Ok(());
        }
        if !storage.retention_clock_is_believed(now)? {
            omni_app_trace_log("storage/retention", "the clock jumped ahead: waiting a day");
            return Ok(());
        }
        apply_retention(storage, &settings, now, stopped)
    };
    if let Err(error) = pass() {
        omni_app_trace_log("storage/retention", &format!("FAILED: {error}"));
    }
}

/// Small portions, each its own transaction: whoever else writes does not wait for the whole.
pub(crate) fn apply_retention(storage: &Storage, settings: &RetentionSettings, now: i64, stopped: &dyn Fn() -> bool) -> OmniResult<()> {
    let started = Instant::now();
    let (mut lines, mut files) = (0, 0);
    for (dialog_key, cutoff) in storage.chats_past_retention(settings, now)? {
        let account = crate::app_message_actions::account_of_chat(storage, &dialog_key)?;
        while let Some(up_to) = storage.history_portion_end(&dialog_key, cutoff, PORTION)? {
            if stopped() {
                return Ok(());
            }
            lines += crate::app_message_actions::clear_chat_and_raise_horizon(storage, &dialog_key, account.as_ref(), up_to)?;
        }
    }
    if let Some(cutoff) = settings.files_cutoff(now) {
        while !stopped() {
            let deleted = storage.delete_files_past_retention(cutoff, PORTION, now)?;
            files += deleted;
            if deleted < PORTION {
                break;
            }
        }
    }
    if lines > 0 || files > 0 {
        omni_app_trace_log("storage/retention", &format!("lines={lines} files={files} took_ms={}", started.elapsed().as_millis()));
    }
    Ok(())
}
