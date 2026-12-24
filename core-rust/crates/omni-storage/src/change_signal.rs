//! "Something in the database changed", for whoever shows it: the shells wait here instead of asking
//! the same questions several times a second. Told after the commit, so a reader woken by it sees the
//! rows. It says neither what changed nor in which profile: a spurious wake costs one look.
//!
//! A write through a statement prepared by hand is told with the next write of its connection, so a
//! waiter also looks by itself from time to time.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

static REVISION: Mutex<u64> = Mutex::new(0);
static MOVED: Condvar = Condvar::new();

fn revision() -> MutexGuard<'static, u64> {
    REVISION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Something the shells show changed: rows were committed, or a state kept outside the database.
pub fn changed() {
    *revision() += 1;
    MOVED.notify_all();
}

/// Block until something changed after revision `since`, or `timeout` passes; the revision now.
pub fn wait(since: u64, timeout: Duration) -> u64 {
    *MOVED
        .wait_timeout_while(revision(), timeout, |revision| *revision == since)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}
