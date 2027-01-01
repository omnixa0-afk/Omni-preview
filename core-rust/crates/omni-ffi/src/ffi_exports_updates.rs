//! New releases (docs/decisions/updates-from-github.md): the shell asks what is out and has the file
//! brought; it needs no app handle, and nothing of a profile takes part. Both calls wait for the network:
//! never on a UI thread.

use std::ffi::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use omni_types::{OmniError, OmniResult};
use omni_updates::{Offer, Source};
use parking_lot::Mutex;
use serde::Deserialize;

use crate::ffi_support::{parse_json_request, to_result_payload};

/// What the last check found: a file is fetched by it, never by what the shell says.
static OFFERED: Mutex<Option<Offer>> = Mutex::new(None);
/// One download at a time: two would write one file.
static FETCHING: Mutex<()> = Mutex::new(());
static HAVE: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Deserialize)]
struct CheckRequest {
    /// `windows-x64` or `android-arm64`.
    platform: String,
    current: String,
    language: String,
}

#[derive(Deserialize)]
struct FetchRequest {
    to: PathBuf,
    /// Only check what is there: asked right before it is installed.
    #[serde(default)]
    here_only: bool,
}

fn source() -> Source {
    #[cfg(any(debug_assertions, feature = "dev-tools"))]
    if let (Ok(base), Ok(key)) = (std::env::var("OMNI_UPDATE_STAND"), std::env::var("OMNI_UPDATE_STAND_KEY")) {
        return Source::at_a_stand(&base, std::fs::read(key).unwrap_or_default());
    }
    Source::github()
}

fn check(request: *const c_char) -> OmniResult<Option<Offer>> {
    let request: CheckRequest = parse_json_request(request, "update check")?;
    let offer = source()
        .check(&request.platform, &request.current, &request.language)
        .map_err(OmniError::Transport)?;
    OFFERED.lock().clone_from(&offer);
    Ok(offer)
}

fn fetch(request: *const c_char) -> OmniResult<()> {
    let request: FetchRequest = parse_json_request(request, "update fetch")?;
    let offer = OFFERED.lock().clone().ok_or_else(|| OmniError::InvalidInput("no release was offered".to_string()))?;
    let _one = FETCHING.lock();
    if request.here_only {
        return if omni_updates::is_whole(&offer, &request.to) {
            Ok(())
        } else {
            Err(OmniError::InvalidInput("the file is not the signed one".to_string()))
        };
    }
    STOP.store(false, Ordering::Relaxed);
    source()
        .fetch(&offer, &request.to, &mut |have| {
            HAVE.store(have, Ordering::Relaxed);
            !STOP.load(Ordering::Relaxed)
        })
        .map_err(OmniError::Transport)
}

fn guarded<T: serde::Serialize>(run: impl FnOnce() -> OmniResult<T>) -> *mut c_char {
    to_result_payload(catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| Err(OmniError::Internal("panic crossed FFI boundary".to_string()))))
}

/// `{platform, current, language}` → the newer release `{version, notes, size}`, or `null`.
#[no_mangle]
pub extern "C" fn omni_update_check(request: *const c_char) -> *mut c_char {
    guarded(|| check(request))
}

/// `{to, here_only}`: brings the file of the release the last check found, whole and checked, or goes on
/// with it; `here_only` checks the one that is there. `null` on success.
#[no_mangle]
pub extern "C" fn omni_update_fetch(request: *const c_char) -> *mut c_char {
    guarded(|| fetch(request))
}

/// Bytes of the file that are here.
#[no_mangle]
pub extern "C" fn omni_update_progress() -> u64 {
    HAVE.load(Ordering::Relaxed)
}

/// The download under way stops; what came stays for the next one.
#[no_mangle]
pub extern "C" fn omni_update_stop() {
    STOP.store(true, Ordering::Relaxed);
}
