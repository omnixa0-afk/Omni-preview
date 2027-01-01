//! Little room left on the profile's disk (docs/decisions/storage-growth.md, §3.5). Below the mark Omni
//! clears its own leavings, stops fetching photos and videos by itself and tells the person, once a
//! day. What the person keeps is deleted for it only if they turned that on (`app_retention::make_room`).

use std::time::Duration;

use omni_storage::{DiskSpace, Storage};
use omni_types::AttachmentPresentationKindV1;

use crate::{current_unix_ms, omni_app_trace_log};

/// Low: under [`DISK_LOW_PERCENT`] of the disk, but never under less than the first nor over the second
/// (maintainers' decision, §6.4): 5 % of a terabyte is plenty of room.
const DISK_LOW_AT_LEAST_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DISK_LOW_AT_MOST_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const DISK_LOW_PERCENT: u64 = 5;
/// The person is told again after this long.
pub(crate) const TOLD_AGAIN_AFTER_MS: i64 = 24 * 60 * 60 * 1000;
const TOLD_AT_KEY: &str = "disk_low_told_at_unix_ms";
/// A copy made to open a file in another program is left alone this long: it may be open there.
const OPEN_COPY_KEPT_FOR: Duration = Duration::from_secs(60 * 60);

fn low_mark(space: DiskSpace) -> u64 {
    (space.total_bytes / 100 * DISK_LOW_PERCENT).clamp(DISK_LOW_AT_LEAST_BYTES, DISK_LOW_AT_MOST_BYTES)
}

fn is_low(space: DiskSpace) -> bool {
    space.free_bytes < low_mark(space)
}

/// How much is missing to the mark (0: nothing, or the platform does not tell).
pub(crate) fn missing_bytes(storage: &Storage) -> u64 {
    disk_space(storage).map_or(0, |space| low_mark(space).saturating_sub(space.free_bytes))
}

/// The room on the profile's disk; `None` where the platform does not tell.
pub(crate) fn disk_space(storage: &Storage) -> Option<DiskSpace> {
    let mut space = storage.profile_disk_space().ok().flatten()?;
    // A full disk is not something a test stand can make (`dev-tools` builds only).
    if cfg!(any(debug_assertions, feature = "dev-tools")) {
        if let Some(free) = std::env::var("OMNI_TEST_DISK_FREE_BYTES").ok().and_then(|value| value.trim().parse().ok()) {
            space.free_bytes = free;
        }
    }
    Some(space)
}

/// The free bytes, when they are few.
pub(crate) fn low_disk_free_bytes(storage: &Storage) -> Option<u64> {
    disk_space(storage).filter(|space| is_low(*space)).map(|space| space.free_bytes)
}

/// Whether a received photo or video is fetched by itself now. A voice message always is: it is small,
/// and it is the message.
pub(crate) fn may_fetch_by_itself(storage: &Storage, kind: AttachmentPresentationKindV1) -> bool {
    kind == AttachmentPresentationKindV1::Voice || low_disk_free_bytes(storage).is_none()
}

/// The housekeeper's pass.
pub(crate) fn run_disk_pressure_pass(storage: &Storage) {
    if let Some(free_bytes) = low_disk_free_bytes(storage) {
        clear_own_leavings(storage, free_bytes);
    }
    crate::app_retention::run_room_pass(storage);
    let Some(free_bytes) = low_disk_free_bytes(storage) else {
        return;
    };
    match tell_once_a_day(storage, current_unix_ms()) {
        Ok(true) => crate::app_notifications::note_low_disk(&storage.db_path().to_string_lossy(), free_bytes),
        Ok(false) => {}
        Err(error) => omni_app_trace_log("storage/low-disk", &format!("FAILED: {error}")),
    }
}

fn clear_own_leavings(storage: &Storage, free_bytes: u64) {
    let copies = crate::remove_old_open_copies(storage.db_path(), OPEN_COPY_KEPT_FOR);
    let orphans = storage.remove_orphaned_shown_files().unwrap_or(0);
    let pages = storage.release_free_pages(i64::from(i32::MAX)).unwrap_or(0);
    omni_app_trace_log("storage/low-disk", &format!("free={free_bytes} removed: open_copies={copies} orphans={orphans} pages={pages}"));
}

/// Kept in the database: a restart does not tell again.
pub(crate) fn tell_once_a_day(storage: &Storage, now_unix_ms: i64) -> omni_types::OmniResult<bool> {
    let told_at = storage.get_profile_meta(TOLD_AT_KEY)?.and_then(|at| at.parse::<i64>().ok());
    // A time ahead of the clock is a clock put back: tell.
    if told_at.is_some_and(|at| (0..TOLD_AGAIN_AFTER_MS).contains(&(now_unix_ms - at))) {
        return Ok(false);
    }
    storage.upsert_profile_meta(TOLD_AT_KEY, &now_unix_ms.to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn low_is_five_percent_between_two_and_ten_gigabytes() {
        let low = |free_bytes, total_bytes| is_low(DiskSpace { free_bytes, total_bytes });
        assert!(low(2 * GB - 1, 20 * GB) && !low(2 * GB, 20 * GB));
        assert!(low(4 * GB, 100 * GB) && !low(6 * GB, 100 * GB));
        assert!(low(10 * GB - 1, 1000 * GB) && !low(10 * GB, 1000 * GB));
    }
}
