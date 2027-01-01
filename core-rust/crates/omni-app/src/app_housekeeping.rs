//! The housekeeper (docs/decisions/storage-growth.md, §3.8): one lane per running profile, beside the
//! mesh worker's rendezvous lane and stopped with it. It measures what the profile's storage holds
//! (stage 0) and, pass by pass, removes the service traces the protocol no longer needs (stage 1) and
//! what is past the terms the person set (stage 4, `app_retention`).
//! Never on the queue tick or the mesh tick: a pass may count every table.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use omni_storage::{AutoVacuumSwitch, Storage};

use crate::omni_app_trace_log;

/// The first pass waits for the start to settle: sign-in, the first sync and dials come first.
const FIRST_PASS_AFTER: Duration = Duration::from_secs(120);
/// Then a pass an hour.
const PASS_EVERY: Duration = Duration::from_secs(60 * 60);
/// The storage summary goes to the trace once a day (and on the first pass).
const SUMMARY_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Tables named in the summary line, the busiest first.
const SUMMARY_TABLES: usize = 15;
/// Free pages handed back to the disk per pass (§3.7): 2048 pages of 4 KiB = 8 MiB, a few
/// milliseconds of the write lock.
const RELEASE_PAGES_PER_PASS: i64 = 2048;

/// Run the lane until `stop`'s sender is dropped (the mesh worker returned: profile stopped).
pub(crate) fn run_housekeeping_lane(db_path: String, stop: mpsc::Receiver<()>) {
    let Ok(storage) = Storage::open(&db_path) else {
        return;
    };
    let mut last_summary: Option<Instant> = None;
    let mut vacuum_checked = false;
    let mut wait = FIRST_PASS_AFTER;
    loop {
        match stop.recv_timeout(wait) {
            // Nobody wakes the lane; a stray wake is a pass like any other.
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if !vacuum_checked {
            vacuum_checked = true;
            switch_to_incremental_vacuum(&storage);
        }
        crate::app_retention::run_retention_pass(&storage, &|| matches!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
        check_linked_files(&storage);
        release_free_pages(&storage);
        crate::app_disk_pressure::run_disk_pressure_pass(&storage);
        if last_summary.is_none_or(|at| at.elapsed() >= SUMMARY_EVERY) {
            remove_orphaned_files(&storage);
            remove_stray_receipts(&storage);
            trace_storage_summary(&storage);
            last_summary = Some(Instant::now());
        }
        wait = PASS_EVERY;
    }
}

/// Sent files kept as links to the originals: one edited in place is not offered any more.
fn check_linked_files(storage: &Storage) {
    match storage.check_linked_files() {
        Ok(0) => {}
        Ok(messages) => omni_app_trace_log("storage/linked", &format!("changed after sending: messages={messages}")),
        Err(error) => omni_app_trace_log("storage/linked", &format!("FAILED: {error}")),
    }
}

/// Once a day: received photos and voice messages whose message is gone.
fn remove_orphaned_files(storage: &Storage) {
    match storage.remove_orphaned_shown_files() {
        Ok(0) => {}
        Ok(files) => omni_app_trace_log("storage/orphans", &format!("removed files={files}")),
        Err(error) => omni_app_trace_log("storage/orphans", &format!("FAILED: {error}")),
    }
}

/// A receipt waits this long for the copy of its message from another of our devices.
const STRAY_RECEIPT_KEPT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

fn remove_stray_receipts(storage: &Storage) {
    match storage
        .remove_receipts_of_unknown_messages(crate::current_unix_ms(), STRAY_RECEIPT_KEPT_MS)
    {
        Ok(0) => {}
        Ok(rows) => omni_app_trace_log(
            "storage/receipts",
            &format!("of unknown messages, removed={rows}"),
        ),
        Err(error) => omni_app_trace_log("storage/receipts", &format!("FAILED: {error}")),
    }
}

/// One `storage/summary` line: what the database and the profile's folders hold, and what it took.
pub(crate) fn trace_storage_summary(storage: &Storage) {
    let started = Instant::now();
    match storage.storage_summary() {
        Ok(summary) => omni_app_trace_log(
            "storage/summary",
            &format!("{} took_ms={}", summary.trace_line(SUMMARY_TABLES), started.elapsed().as_millis()),
        ),
        Err(error) => omni_app_trace_log("storage/summary", &format!("FAILED: {error}")),
    }
    trace_chat_usage(storage);
    trace_frame_sources(storage);
}

/// One `storage/frames` line: whose delivery frames are held for others and for us. A device that
/// makes far more of them than its messages account for shows here.
fn trace_frame_sources(storage: &Storage) {
    match storage.durable_frame_sources() {
        Ok(sources) if sources.is_empty() => {}
        Ok(sources) => {
            let named: Vec<String> = sources
                .iter()
                .take(SUMMARY_CHATS)
                .map(|(sender, frames, bytes)| format!("{sender}={frames}/{}KiB", bytes / 1024))
                .collect();
            omni_app_trace_log("storage/frames", &format!("senders={} {}", sources.len(), named.join(" ")));
        }
        Err(error) => omni_app_trace_log("storage/frames", &format!("FAILED: {error}")),
    }
}

/// How many chats the daily `storage/chats` line names (and senders `storage/frames`), the largest first.
const SUMMARY_CHATS: usize = 5;

/// One `storage/chats` line: the largest chats with their text and kept files (KiB), how many chats
/// there are, and what counting them took — the cost the screen «Хранилище» will pay on opening.
fn trace_chat_usage(storage: &Storage) {
    let started = Instant::now();
    match storage.chat_storage_usage() {
        Ok(chats) => {
            let largest = chats
                .iter()
                .take(SUMMARY_CHATS)
                .map(|chat| {
                    format!(
                        "{}=lines:{} text:{}KiB media:{}KiB voice:{}KiB files:{}KiB",
                        chat.dialog_key,
                        chat.lines,
                        chat.text_bytes / 1024,
                        chat.media_bytes / 1024,
                        chat.voice_bytes / 1024,
                        chat.file_bytes / 1024
                    )
                })
                .collect::<Vec<_>>()
                .join(" ");
            omni_app_trace_log(
                "storage/chats",
                &format!("chats={} {largest} took_ms={}", chats.len(), started.elapsed().as_millis()),
            );
        }
        Err(error) => omni_app_trace_log("storage/chats", &format!("FAILED: {error}")),
    }
}

/// Once per run of the lane: a database still on `auto_vacuum = NONE` is turned to INCREMENTAL.
fn switch_to_incremental_vacuum(storage: &Storage) {
    match storage.ensure_incremental_auto_vacuum() {
        Ok(AutoVacuumSwitch::AlreadyOn) => {}
        Ok(AutoVacuumSwitch::Switched { took_ms, before_bytes, after_bytes }) => omni_app_trace_log(
            "storage/auto-vacuum",
            &format!("switched to incremental took_ms={took_ms} before={}KiB after={}KiB", before_bytes / 1024, after_bytes / 1024),
        ),
        Ok(AutoVacuumSwitch::Skipped(why)) => omni_app_trace_log("storage/auto-vacuum", &format!("left off: {why}")),
        Err(error) => omni_app_trace_log("storage/auto-vacuum", &format!("FAILED: {error}")),
    }
}

/// A portion of free pages back to the disk, and the journal truncated.
fn release_free_pages(storage: &Storage) {
    let started = Instant::now();
    match storage.release_free_pages(RELEASE_PAGES_PER_PASS) {
        Ok(0) => {}
        Ok(pages) => omni_app_trace_log(
            "storage/release",
            &format!("pages={pages} took_ms={}", started.elapsed().as_millis()),
        ),
        Err(error) => omni_app_trace_log("storage/release", &format!("FAILED: {error}")),
    }
}
