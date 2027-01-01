// A shared clipboard, and files, while one side controls the other's screen in a 1:1 call
// (docs/decisions/remote-control-v2.md §3–4, docs/decisions/session-files.md).
//
// The shell watches its own clipboard only for the length of the session, so what lay there before
// (a copied password) never travels. A short text goes in the session event itself. Anything bigger
// — a picture, a long text, files of any size — is only *offered* in the event: the sender's core
// keeps the offer (the bytes of a picture or text, the real paths of files), and the other side reads
// it over the session-file stream (`OSCF`) when it is pasted, with read-ahead so a reader that takes
// small pieces still gets the link's speed. Nothing big is copied ahead, nothing big rides the session.
//
// The receiver's shell puts a change in its clipboard and says so (`Received`); the controller's
// shell holds a Ctrl+V back until then (at most a second). Only the call's peer is heard and served,
// only while control is granted either way, and the end of the call forgets every offer.

use std::collections::{HashMap, VecDeque};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use omni_mesh_runtime::{BulkStream, MeshNodeAddress};
use omni_storage::Storage;
use omni_types::{
    CallClipboardBodyV1, CallClipboardContentKind, CallClipboardFileV1, CallClipboardV1, OmniError, OmniResult,
    CALL_CLIPBOARD_FILES_MAX_ENTRIES, CALL_CLIPBOARD_INLINE_TEXT_MAX_BYTES, CALL_CLIPBOARD_PNG_MAX_BYTES,
    CALL_CLIPBOARD_TEXT_MAX_BYTES,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{current_unix_ms, omni_app_trace_log, OmniApp};

/// The session-file stream's tag.
pub(crate) const SESSION_FILE_MAGIC: [u8; 4] = *b"OSCF";
/// The index that asks for a files offer's listing instead of one file.
const LISTING_INDEX: u32 = u32::MAX;
/// Offers kept per call: the newest few, so a paste of a slightly older copy still works.
const OFFERS_KEPT: usize = 4;
/// Bytes per stream piece, and how many pieces a reader keeps ahead (16 MiB): enough in flight for
/// a fast link with ~100 ms of delay, while the shell's reader takes small pieces at its own pace.
const PIECE_BYTES: usize = 256 * 1024;
const PIECES_AHEAD: usize = 64;
/// The serving side asks again whether the session still stands this often (bytes).
const RECHECK_EVERY_BYTES: u64 = 4 * 1024 * 1024;
/// A listing's JSON is at most this per entry (a long path and its fields).
const LISTING_BYTES_PER_ENTRY: u64 = 1024;
/// A stream that says nothing this long is dead: the read fails instead of hanging.
const STREAM_IDLE: std::time::Duration = std::time::Duration::from_secs(30);
/// Files up to this size are taken several at once: for them the time goes on each request's round
/// trip, not on the bytes (live 2026-12-10: a 2300-file folder went at ~18 files/s, one at a time).
/// A reader holds at most its file ahead, so the small ones together hold at most 8 MiB.
const SMALL_FILE_BYTES: u64 = 1024 * 1024;
const SMALL_FILES_AT_ONCE: usize = 8;

// --- what goes on in this call's clipboard -----------------------------------------------------

/// A change from the peer, for the shell: a short text whole, or an offer to read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CallClipboardIncoming {
    pub seq: u64,
    pub content: CallClipboardContentKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offer_id: Option<String>,
    pub size: u64,
    pub entries: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drop_at: Option<[u16; 2]>,
}

/// Where the shell stands on the shared clipboard of the current call: `ready_seq` is a change of the
/// peer's waiting to be taken (0: none); `sent_seq`/`acked_seq` say whether our newest change is
/// already in the peer's clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct CallClipboardState {
    pub ready_seq: u64,
    pub sent_seq: u64,
    pub acked_seq: u64,
    /// Our newest files offer while the peer has not confirmed it: how much of it the peer has read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sending: Option<CallClipboardSending>,
}

/// How far the peer has read our files offer `seq`: whole files and bytes, of the offer's totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CallClipboardSending {
    pub seq: u64,
    pub files_done: u32,
    pub files_total: u32,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

/// What the peer has read of a files offer. Bytes count what was sent, so a reread of an item counts
/// again; shown capped at the total.
#[derive(Default)]
struct ReadSoFar {
    files: std::sync::atomic::AtomicU32,
    bytes: std::sync::atomic::AtomicU64,
}

enum OfferData {
    Bytes(Arc<Vec<u8>>),
    Files(Arc<Vec<OfferedFile>>),
}

struct OfferedFile {
    entry: CallClipboardFileV1,
    /// Where it is on this computer; never sent.
    source: PathBuf,
}

struct Offer {
    id: [u8; 16],
    /// The change that announced it; 0 until the announcement went.
    seq: u64,
    data: OfferData,
    read: Arc<ReadSoFar>,
}

#[derive(Default)]
struct Clipboard {
    call_id: String,
    sent: u64,
    acked: u64,
    /// The peer's newest change until the shell takes it; anything not newer than `last_in` is late.
    ready: Option<CallClipboardIncoming>,
    last_in: u64,
    /// Ours, newest last.
    offers: VecDeque<Offer>,
}

static CLIPBOARDS: OnceLock<Mutex<HashMap<String, Clipboard>>> = OnceLock::new();

fn clipboards() -> &'static Mutex<HashMap<String, Clipboard>> {
    CLIPBOARDS.get_or_init(Default::default)
}

/// This call's clipboard state, fresh if the stored one belongs to another call.
fn with_clipboard<R>(db_path: &str, call_id: &str, f: impl FnOnce(&mut Clipboard) -> R) -> OmniResult<R> {
    let mut all = clipboards()
        .lock()
        .map_err(|_| OmniError::Internal("call clipboard registry poisoned".into()))?;
    let clipboard = all.entry(db_path.to_string()).or_default();
    if clipboard.call_id != call_id {
        *clipboard = Clipboard { call_id: call_id.to_string(), ..Clipboard::default() };
    }
    Ok(f(clipboard))
}

pub(crate) fn clear_call_clipboard_for_profile(db_path: &str) {
    if let Ok(mut all) = clipboards().lock() {
        all.remove(db_path);
    }
    if let Ok(mut all) = readers().lock() {
        all.remove(db_path); // a dropped reader closes its channel; its thread ends at the next piece
    }
}

/// Take in the peer's change; `true` if it is newer than what we had.
fn accept_incoming(clipboard: &mut Clipboard, incoming: CallClipboardIncoming) -> bool {
    if incoming.seq <= clipboard.last_in {
        return false;
    }
    clipboard.last_in = incoming.seq;
    clipboard.ready = Some(incoming);
    true
}

/// A change of the peer's, as the shell gets it; `None` for a receipt.
fn incoming_of(clipboard: &CallClipboardV1) -> Option<CallClipboardIncoming> {
    match &clipboard.body {
        CallClipboardBodyV1::Text { text } => Some(CallClipboardIncoming {
            seq: clipboard.seq,
            content: CallClipboardContentKind::Text,
            text: Some(text.clone()),
            offer_id: None,
            size: text.len() as u64,
            entries: 1,
            drop_at: None,
        }),
        CallClipboardBodyV1::Offer { offer_id, content, size, entries, drop_at } => Some(CallClipboardIncoming {
            seq: clipboard.seq,
            content: *content,
            text: None,
            offer_id: Some(offer_id.clone()),
            size: *size,
            entries: *entries,
            drop_at: *drop_at,
        }),
        CallClipboardBodyV1::Received => None,
    }
}

/// A clipboard change or receipt from the peer of the current call.
pub(crate) fn handle_incoming_call_clipboard(
    storage: &Storage,
    clipboard: &CallClipboardV1,
    from: &omni_crypto::SessionAddress,
) -> OmniResult<()> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    let Some(call_id) = crate::app_screen_control::live_call_with_control(&db_path) else {
        return Ok(()); // no session with control granted: no clipboard to share
    };
    if call_id != clipboard.call_id || !crate::current_call_event_is_from_its_peer(&db_path, &call_id, from) {
        return Ok(());
    }
    // Files dropped on our screen come only from the one we let control it (remote-control-v2.md §4).
    let dropped_here = matches!(&clipboard.body, CallClipboardBodyV1::Offer { drop_at: Some(_), .. });
    if dropped_here && !crate::app_screen_control::peer_may_control_us(&db_path, &call_id) {
        crate::omni_app_trace_log("session-clipboard", "files dropped by a peer that does not control us: refused");
        return Ok(());
    }
    with_clipboard(&db_path, &call_id, |state| match incoming_of(clipboard) {
        Some(incoming) => {
            accept_incoming(state, incoming);
        }
        None => {
            if clipboard.seq <= state.sent {
                state.acked = state.acked.max(clipboard.seq);
            }
        }
    })?;
    // A receipt matters too: the controller's held Ctrl+V waits on it.
    crate::wake_shell_for_call_change();
    Ok(())
}

/// Our newest files offer, while the peer has not confirmed it, and how much of it was read.
fn sending(clipboard: &Clipboard) -> Option<CallClipboardSending> {
    use std::sync::atomic::Ordering::Relaxed;
    let offer = clipboard.offers.back().filter(|offer| offer.seq > clipboard.acked)?;
    let OfferData::Files(files) = &offer.data else {
        return None;
    };
    let files_total = files.iter().filter(|file| !file.entry.is_dir).count() as u32;
    let bytes_total: u64 = files.iter().map(|file| file.entry.size).sum();
    Some(CallClipboardSending {
        seq: offer.seq,
        files_done: offer.read.files.load(Relaxed).min(files_total),
        files_total,
        bytes_done: offer.read.bytes.load(Relaxed).min(bytes_total),
        bytes_total,
    })
}

// --- files: what was copied, as a listing ------------------------------------------------------

/// The listing of what was copied: each path, and everything under each folder, relative to the
/// folder it was copied from. Reads directory entries only, never file contents.
/// Copied files and folders, walked: a big folder takes a while, so the FFI does it outside the
/// serializer and offers the result under it.
pub struct CopiedFiles(Vec<OfferedFile>);

impl CopiedFiles {
    pub fn list(paths: &[String]) -> OmniResult<Self> {
        list_copied(&paths.iter().map(PathBuf::from).collect::<Vec<_>>()).map(Self)
    }
}

fn list_copied(paths: &[PathBuf]) -> OmniResult<Vec<OfferedFile>> {
    fn walk(source: &Path, relative: &str, out: &mut Vec<OfferedFile>) -> OmniResult<()> {
        if out.len() >= CALL_CLIPBOARD_FILES_MAX_ENTRIES {
            return Err(OmniError::InvalidInput(format!(
                "more than {CALL_CLIPBOARD_FILES_MAX_ENTRIES} files and folders at once"
            )));
        }
        // Not following links: a link inside a copied folder must not reach outside it.
        let meta = std::fs::symlink_metadata(source).map_err(|e| OmniError::Storage(format!("{}: {e}", source.display())))?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        let is_dir = meta.is_dir();
        out.push(OfferedFile {
            entry: CallClipboardFileV1 { path: relative.to_string(), size: if is_dir { 0 } else { meta.len() }, is_dir },
            source: source.to_path_buf(),
        });
        if is_dir {
            let mut children: Vec<_> = std::fs::read_dir(source)
                .map_err(|e| OmniError::Storage(format!("{}: {e}", source.display())))?
                .filter_map(Result::ok)
                .collect();
            children.sort_by_key(|child| child.file_name());
            for child in children {
                let name = child.file_name().to_string_lossy().to_string();
                walk(&child.path(), &format!("{relative}/{name}"), out)?;
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for path in paths {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .ok_or_else(|| OmniError::InvalidInput(format!("{} names no file", path.display())))?;
        walk(path, &name, &mut out)?;
    }
    if out.is_empty() {
        return Err(OmniError::InvalidInput("nothing to offer".into()));
    }
    Ok(out)
}

/// A listing entry's path is safe to create under a folder: relative, no `..`, no drive, no empty or
/// reserved part. The receiver checks every entry; an offer from a peer is not trusted.
fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." || part == ".." || omni_types::clean_file_name(part) != part {
            return None;
        }
        out.push(part);
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

// --- the session-file stream: serving ----------------------------------------------------------

fn io_runtime() -> OmniResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| OmniError::Transport(format!("session-file IO runtime: {e}")))
}

/// One request: the offer, the item (`LISTING_INDEX` for a files listing) and where to start.
fn encode_request(offer: &[u8; 16], index: u32, offset: u64) -> Vec<u8> {
    let mut request = offer.to_vec();
    request.extend_from_slice(&index.to_le_bytes());
    request.extend_from_slice(&offset.to_le_bytes());
    request
}

enum Served {
    Bytes(Arc<Vec<u8>>),
    File(PathBuf, Arc<ReadSoFar>),
}

/// What an item of a live offer is, if `peer_dialog` is the session's peer and control stands.
fn item_to_serve(db_path: &str, peer_dialog: Option<&str>, offer: &[u8; 16], index: u32) -> OmniResult<Served> {
    let call_id = crate::app_screen_control::live_call_with_control(db_path)
        .ok_or_else(|| OmniError::InvalidInput("no session with control".into()))?;
    let dialog = crate::current_call_runtime(db_path)?
        .map(|runtime| runtime.summary.dialog_key)
        .ok_or_else(|| OmniError::InvalidInput("no call".into()))?;
    if peer_dialog != Some(dialog.as_str()) {
        return Err(OmniError::InvalidInput("not the session's peer".into()));
    }
    with_clipboard(db_path, &call_id, |state| {
        let found = state.offers.iter().find(|kept| &kept.id == offer)?;
        match (&found.data, index) {
            (OfferData::Bytes(bytes), 0) => Some(Served::Bytes(Arc::clone(bytes))),
            (OfferData::Files(files), LISTING_INDEX) => {
                let listing: Vec<&CallClipboardFileV1> = files.iter().map(|file| &file.entry).collect();
                serde_json::to_vec(&listing).ok().map(|json| Served::Bytes(Arc::new(json)))
            }
            (OfferData::Files(files), index) => files
                .get(index as usize)
                .filter(|file| !file.entry.is_dir)
                .map(|file| Served::File(file.source.clone(), Arc::clone(&found.read))),
            _ => None,
        }
    })?
    .ok_or_else(|| OmniError::InvalidInput("no such offer in this session".into()))
}

/// The rest of an inbound stream that began with [`SESSION_FILE_MAGIC`]: the session's peer reads an
/// item of one of our offers, from an offset. Answer: a status byte (0 here, 1 not), the item's whole
/// size, then its bytes to the end. Whether the session still stands is asked again as the bytes go.
pub(crate) fn serve_session_file_stream(db_path: &str, peer: MeshNodeAddress, peer_dialog: Option<String>, bulk: BulkStream) {
    let outcome = (|| -> OmniResult<String> {
        let BulkStream { mut send, mut recv } = bulk;
        let rt = io_runtime()?;
        let mut request = [0_u8; 28];
        rt.block_on(recv.read_exact(&mut request)).map_err(|e| OmniError::Transport(format!("session-file request: {e}")))?;
        let offer: [u8; 16] = request[..16].try_into().expect("16 bytes");
        let index = u32::from_le_bytes(request[16..20].try_into().expect("4 bytes"));
        let offset = u64::from_le_bytes(request[20..28].try_into().expect("8 bytes"));
        let item = match item_to_serve(db_path, peer_dialog.as_deref(), &offer, index) {
            Ok(item) => item,
            Err(error) => {
                let _ = rt.block_on(async {
                    send.write_all(&[1]).await?;
                    send.shutdown().await
                });
                return Err(error);
            }
        };
        let session = crate::app_screen_control::live_call_with_control(db_path);
        let sent = match item {
            Served::Bytes(bytes) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX).min(bytes.len());
                let mut head = vec![0_u8];
                head.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                rt.block_on(async {
                    send.write_all(&head).await?;
                    send.write_all(&bytes[start..]).await?;
                    send.shutdown().await
                })
                .map_err(|e| OmniError::Transport(format!("session-file stream: {e}")))?;
                (bytes.len() - start) as u64
            }
            Served::File(path, read) => {
                let mut file = std::fs::File::open(&path).map_err(|e| OmniError::Storage(format!("session file: {e}")))?;
                let size = file.metadata().map_err(|e| OmniError::Storage(format!("session file: {e}")))?.len();
                file.seek(std::io::SeekFrom::Start(offset.min(size))).map_err(|e| OmniError::Storage(format!("session file: {e}")))?;
                let mut head = vec![0_u8];
                head.extend_from_slice(&size.to_le_bytes());
                rt.block_on(send.write_all(&head)).map_err(|e| OmniError::Transport(format!("session-file stream: {e}")))?;
                let mut buf = vec![0_u8; PIECE_BYTES];
                let (mut sent, mut since_check) = (0_u64, 0_u64);
                loop {
                    let n = file.read(&mut buf).map_err(|e| OmniError::Storage(format!("session file: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    rt.block_on(send.write_all(&buf[..n])).map_err(|e| OmniError::Transport(format!("session-file stream: {e}")))?;
                    sent += n as u64;
                    read.bytes.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    since_check += n as u64;
                    if since_check >= RECHECK_EVERY_BYTES {
                        since_check = 0;
                        if crate::app_screen_control::live_call_with_control(db_path) != session {
                            // Cut off short of the size announced: the reader sees a broken item, never a whole one.
                            return Err(OmniError::InvalidInput("the session ended".into()));
                        }
                    }
                }
                let _ = rt.block_on(send.shutdown());
                if offset == 0 {
                    read.files.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                sent
            }
        };
        Ok(format!("offer={} index={index} offset={offset} sent={sent}", hex::encode(offer)))
    })();
    match outcome {
        Ok(served) => omni_app_trace_log("session-file/serve", &format!("peer={peer:?} {served}")),
        Err(error) => omni_app_trace_log("session-file/serve", &format!("peer={peer:?} refused reason={error}")),
    }
}

// --- the session-file stream: reading, ahead -------------------------------------------------

/// An open read of an item of the peer's offer: a thread pulls the stream into pieces ahead of the
/// reader; `read` takes from them. It knows how many bytes are due: a stream that ends early or runs
/// past them is an error, never a short or long item taken as whole.
struct Reader {
    pieces: Receiver<OmniResult<Vec<u8>>>,
    current: Vec<u8>,
    at: usize,
    /// Bytes still due after `current`.
    remaining: u64,
    failed: bool,
}

type ReadersByProfile = HashMap<String, HashMap<u64, Arc<Mutex<Reader>>>>;
static READERS: OnceLock<Mutex<ReadersByProfile>> = OnceLock::new();
static NEXT_READER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn readers() -> &'static Mutex<ReadersByProfile> {
    READERS.get_or_init(Default::default)
}

fn parse_offer_id(offer_id: &str) -> OmniResult<[u8; 16]> {
    hex::decode(offer_id)
        .ok()
        .and_then(|raw| <[u8; 16]>::try_from(raw.as_slice()).ok())
        .ok_or_else(|| OmniError::InvalidInput("offer_id must be 32 hex digits".into()))
}

async fn idle_bounded<T>(work: impl std::future::Future<Output = std::io::Result<T>>) -> std::io::Result<T> {
    tokio::time::timeout(STREAM_IDLE, work)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "the peer went silent"))?
}

/// Ask for an item over an opened stream and start reading it ahead: the item's whole size and a
/// reader of what comes from `offset` on.
/// How long an open waits for a free stream place at the peer before it fails.
const PEER_BUSY_WAIT: Duration = Duration::from_secs(60);

/// Item `index` of the offer from `offset`, over a stream of `streams`. A peer with no free stream
/// place answers "busy" — its places belong to our own reads in flight (several takes at once, each
/// reading small files several at a time): the open waits for one to end and tries again, as long
/// as `PEER_BUSY_WAIT` (stand 2026-12-10: the second of two drops failed on the first "busy").
fn open_reader(streams: &Streams, offer: &[u8; 16], index: u32, offset: u64) -> OmniResult<(u64, Reader)> {
    let gives_up = Instant::now() + PEER_BUSY_WAIT;
    let mut pause = Duration::from_millis(20);
    loop {
        match open_reader_once(streams()?, offer, index, offset) {
            Err(Opening::Busy) if Instant::now() + pause < gives_up => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(500));
            }
            Err(Opening::Busy) => {
                return Err(OmniError::Transport("session-file stream: the peer has had no free place for a minute".into()))
            }
            Err(Opening::Failed(error)) => return Err(error),
            Ok(opened) => return Ok(opened),
        }
    }
}

enum Opening {
    Busy,
    Failed(OmniError),
}

fn open_reader_once(
    opened: omni_mesh_runtime::OpenedBulkStream,
    offer: &[u8; 16],
    index: u32,
    offset: u64,
) -> Result<(u64, Reader), Opening> {
    // The peer's answer to the open, read apart: a "busy" peer may stop the stream before our
    // request is written, and the write then fails with "stopped", not with the answer.
    let answer = opened.accept_waiter();
    let BulkStream { mut send, mut recv } = opened.into_stream();
    let rt = io_runtime().map_err(Opening::Failed)?;
    let size = rt
        .block_on(idle_bounded(async {
            if let Err(error) = send.write_all(&encode_request(offer, index, offset)).await {
                answer.await?;
                return Err(error);
            }
            let mut status = [0_u8; 1];
            recv.read_exact(&mut status).await?;
            if status[0] != 0 {
                return Ok(None);
            }
            let mut size = [0_u8; 8];
            recv.read_exact(&mut size).await?;
            Ok(Some(u64::from_le_bytes(size)))
        }))
        .map_err(|e| {
            if omni_mesh_runtime::is_bulk_busy(&e) {
                Opening::Busy
            } else {
                Opening::Failed(OmniError::Transport(format!("session-file stream: {e}")))
            }
        })?
        .ok_or_else(|| Opening::Failed(OmniError::InvalidInput("the peer no longer offers this".into())))?;
    let (tx, rx) = sync_channel::<OmniResult<Vec<u8>>>(PIECES_AHEAD);
    std::thread::Builder::new()
        .name("omni-session-file-read".into())
        .spawn(move || {
            let _send = send; // held open while reading: closing it early would end the peer's side
            loop {
                let mut piece = vec![0_u8; PIECE_BYTES];
                let read = rt.block_on(async {
                    let mut filled = 0;
                    while filled < piece.len() {
                        let n = idle_bounded(recv.read(&mut piece[filled..])).await?;
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    Ok::<_, std::io::Error>(filled)
                });
                match read {
                    Ok(0) => break,
                    Ok(n) => {
                        piece.truncate(n);
                        if tx.send(Ok(piece)).is_err() {
                            break; // the reader was closed
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Err(OmniError::Transport(format!("session-file stream: {error}"))));
                        break;
                    }
                }
            }
        })
        .map_err(|e| Opening::Failed(OmniError::Internal(format!("session-file reader thread: {e}"))))?;
    let remaining = size.saturating_sub(offset);
    Ok((size, Reader { pieces: rx, current: Vec::new(), at: 0, remaining, failed: false }))
}

impl Reader {
    /// Up to `out.len()` bytes; 0 at the item's end. Blocks only until the next piece arrives.
    fn read(&mut self, out: &mut [u8]) -> OmniResult<usize> {
        if self.failed {
            return Err(OmniError::Transport("session-file stream broke".into()));
        }
        while self.at >= self.current.len() {
            if self.remaining == 0 {
                return Ok(0);
            }
            let piece = match self.pieces.recv() {
                Ok(Ok(piece)) => piece,
                Ok(Err(error)) => {
                    self.failed = true;
                    return Err(error);
                }
                Err(_) => {
                    self.failed = true;
                    return Err(OmniError::Transport("session-file stream ended short of the item".into()));
                }
            };
            if piece.len() as u64 > self.remaining {
                self.failed = true;
                return Err(OmniError::InvalidInput("session-file stream ran past the item".into()));
            }
            self.remaining -= piece.len() as u64;
            self.current = piece;
            self.at = 0;
        }
        let n = out.len().min(self.current.len() - self.at);
        out[..n].copy_from_slice(&self.current[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

// --- the shell's calls ----------------------------------------------------------------------

impl OmniApp {
    fn live_clipboard_call(&self) -> OmniResult<(String, String, omni_crypto::SessionAddress)> {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let call_id = crate::app_screen_control::live_call_with_control(&db_path).ok_or_else(|| {
            OmniError::InvalidInput("the clipboard is shared only while screen control is granted in a call".into())
        })?;
        let runtime = crate::current_call_runtime(&db_path)?
            .ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        Ok((
            call_id,
            runtime.summary.dialog_key,
            omni_crypto::SessionAddress {
                remote_account_id: runtime.remote_account_id,
                remote_device_id: runtime.remote_device_id,
            },
        ))
    }

    /// Send a change (a new number) or, with `receipt_of`, the receipt of the peer's change.
    fn send_clipboard_event(&self, body: CallClipboardBodyV1, receipt_of: Option<u64>) -> OmniResult<u64> {
        let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (call_id, dialog_key, to) = self.live_clipboard_call()?;
        let seq = match receipt_of {
            Some(seq) => seq,
            None => with_clipboard(&db_path, &call_id, |state| {
                state.sent += 1;
                state.sent
            })?,
        };
        crate::send_call_event_for_session_address(
            &self.storage,
            &self.transport,
            &dialog_key,
            &to,
            &omni_types::LogicalEventEnvelopeV1::call_clipboard(CallClipboardV1 {
                call_id,
                seq,
                sent_at_unix_ms: current_unix_ms(),
                body,
            }),
            omni_messaging::SecurityPayloadKind::CallClipboard,
        )?;
        Ok(seq)
    }

    /// Keep an offer for this call (the newest few) and tell the peer; the change's number.
    fn offer(&self, data: OfferData, content: CallClipboardContentKind, size: u64, entries: u32, drop_at: Option<[u16; 2]>) -> OmniResult<u64> {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (call_id, _, _) = self.live_clipboard_call()?;
        let mut id = [0_u8; 16];
        id.copy_from_slice(&omni_crypto::generate_group_key()[..16]);
        with_clipboard(&db_path, &call_id, |state| {
            state.offers.push_back(Offer { id, seq: 0, data, read: Arc::default() });
            while state.offers.len() > OFFERS_KEPT {
                state.offers.pop_front();
            }
        })?;
        let seq = self.send_clipboard_event(CallClipboardBodyV1::Offer { offer_id: hex::encode(id), content, size, entries, drop_at }, None)?;
        with_clipboard(&db_path, &call_id, |state| {
            if let Some(offer) = state.offers.iter_mut().find(|offer| offer.id == id) {
                offer.seq = seq;
            }
        })?;
        Ok(seq)
    }

    /// Our clipboard holds text: a short one goes whole, a longer one is offered.
    pub fn send_call_clipboard_text(&self, text: &str) -> OmniResult<u64> {
        let _ = self.ensure_runtime_profile_active("send_call_clipboard_text")?;
        if text.len() <= CALL_CLIPBOARD_INLINE_TEXT_MAX_BYTES {
            return self.send_clipboard_event(CallClipboardBodyV1::Text { text: text.to_string() }, None);
        }
        if text.len() > CALL_CLIPBOARD_TEXT_MAX_BYTES {
            return Err(OmniError::InvalidInput(format!("text over {CALL_CLIPBOARD_TEXT_MAX_BYTES} bytes is not shared")));
        }
        let size = text.len() as u64;
        self.offer(OfferData::Bytes(Arc::new(text.as_bytes().to_vec())), CallClipboardContentKind::Text, size, 1, None)
    }

    /// Our clipboard holds a picture (PNG): offered.
    pub fn send_call_clipboard_png(&self, png: Vec<u8>) -> OmniResult<u64> {
        let _ = self.ensure_runtime_profile_active("send_call_clipboard_png")?;
        if png.is_empty() || png.len() > CALL_CLIPBOARD_PNG_MAX_BYTES {
            return Err(OmniError::InvalidInput(format!("a picture over {CALL_CLIPBOARD_PNG_MAX_BYTES} bytes is not shared")));
        }
        let size = png.len() as u64;
        self.offer(OfferData::Bytes(Arc::new(png)), CallClipboardContentKind::Png, size, 1, None)
    }

    /// Files and folders were copied (or, with `drop_at`, dropped on the shared screen): offered by
    /// their listing; their bytes go when the peer reads them.
    pub fn send_call_clipboard_files(&self, paths: &[String], drop_at: Option<[u16; 2]>) -> OmniResult<u64> {
        self.offer_call_clipboard_files(CopiedFiles::list(paths)?, drop_at)
    }

    /// Offer files listed by [`CopiedFiles::list`] (that walk reads the disk and needs no app).
    pub fn offer_call_clipboard_files(&self, files: CopiedFiles, drop_at: Option<[u16; 2]>) -> OmniResult<u64> {
        let _ = self.ensure_runtime_profile_active("send_call_clipboard_files")?;
        let files = files.0;
        let size = files.iter().map(|file| file.entry.size).sum();
        let entries = files.len() as u32;
        self.offer(OfferData::Files(Arc::new(files)), CallClipboardContentKind::Files, size, entries, drop_at)
    }

    /// The peer's newest change, if one waits; it stays until `confirm_call_clipboard`.
    pub fn take_call_clipboard(&self) -> OmniResult<Option<CallClipboardIncoming>> {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let Some(call_id) = crate::app_screen_control::live_call_with_control(&db_path) else {
            return Ok(None);
        };
        with_clipboard(&db_path, &call_id, |state| state.ready.clone())
    }

    /// The shell has the peer's change `seq` (in its clipboard, or a drop taken in): tell the peer.
    pub fn confirm_call_clipboard(&self, seq: u64) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("confirm_call_clipboard")?;
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (call_id, _, _) = self.live_clipboard_call()?;
        let taken = with_clipboard(&db_path, &call_id, |state| {
            let matches = state.ready.as_ref().is_some_and(|ready| ready.seq == seq);
            if matches {
                state.ready = None;
            }
            matches
        })?;
        if taken {
            self.send_clipboard_event(CallClipboardBodyV1::Received, Some(seq))?;
        }
        Ok(())
    }

    pub fn call_clipboard_state(&self) -> CallClipboardState {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let Some(call_id) = crate::app_screen_control::live_call_with_control(&db_path) else {
            return CallClipboardState::default();
        };
        clipboards()
            .lock()
            .ok()
            .and_then(|all| {
                all.get(&db_path).filter(|clipboard| clipboard.call_id == call_id).map(|clipboard| CallClipboardState {
                    ready_seq: clipboard.ready.as_ref().map_or(0, |ready| ready.seq),
                    sent_seq: clipboard.sent,
                    acked_seq: clipboard.acked,
                    sending: sending(clipboard),
                })
            })
            .unwrap_or_default()
    }

    /// Opens session-file streams to the peer of the live session, from any thread: the route and
    /// the mesh are looked up once.
    fn session_file_streams(&self) -> OmniResult<Streams> {
        let (_, dialog_key, _) = self.live_clipboard_call()?;
        let node = self
            .mesh_dialogs
            .lock()
            .ok()
            .and_then(|map| map.node_for_dialog(&dialog_key))
            .ok_or_else(|| OmniError::Transport("no mesh route to the session's peer".into()))?;
        let mesh = self
            .mesh
            .lock()
            .ok()
            .and_then(|mesh| mesh.as_ref().map(Arc::clone))
            .ok_or_else(|| OmniError::Transport("mesh is not running".into()))?;
        Ok(Box::new(move || {
            mesh.open_bulk_stream(node, SESSION_FILE_MAGIC)
                .map_err(|e| OmniError::Transport(format!("session-file stream: {e}")))
        }))
    }

    /// The peer's files offer `offer_id` in the live session, to read without this app: what
    /// follows waits on the network and the disk, and must not hold the FFI serializer (or the
    /// shell's lock in front of it) meanwhile — a 46 s take froze the window (stand 2026-12-10).
    pub fn call_clipboard_files(&self, offer_id: &str) -> OmniResult<SessionFiles> {
        let _ = self.ensure_runtime_profile_active("call_clipboard_files")?;
        Ok(SessionFiles {
            db_path: self.session_files_db(),
            offer_id: offer_id.to_string(),
            offer: parse_offer_id(offer_id)?,
            streams: self.session_file_streams()?,
        })
    }

    /// The key session-file readers are kept under.
    pub fn session_files_db(&self) -> String {
        self.storage.db_path().to_string_lossy().to_string()
    }

    /// The listing of the peer's files offer; every path checked safe to create.
    pub fn call_clipboard_listing(&self, offer_id: &str) -> OmniResult<Vec<CallClipboardFileV1>> {
        self.call_clipboard_files(offer_id)?.listing()
    }

    /// Start reading item `index` of the peer's offer from `offset`: a reader id and the item's size.
    pub fn open_call_clipboard_item(&self, offer_id: &str, index: u32, offset: u64) -> OmniResult<(u64, u64)> {
        self.call_clipboard_files(offer_id)?.open(index, offset)
    }

    /// Up to `out.len()` bytes of an open item; 0 at its end.
    pub fn read_call_clipboard_item(&self, reader: u64, out: &mut [u8]) -> OmniResult<usize> {
        read_session_file(&self.session_files_db(), reader, out)
    }

    pub fn close_call_clipboard_item(&self, reader: u64) {
        close_session_file(&self.session_files_db(), reader);
    }

    /// Take the peer's dropped files into `folder` (see [`SessionFiles::receive_into`]).
    pub fn receive_call_clipboard_files(&self, offer_id: &str, folder: &str) -> OmniResult<Vec<String>> {
        self.call_clipboard_files(offer_id)?.receive_into(folder)
    }
}

type Streams = Box<dyn Fn() -> OmniResult<omni_mesh_runtime::OpenedBulkStream> + Send + Sync>;

/// A files offer of the session's peer, read over the session-file stream: needs no app.
pub struct SessionFiles {
    db_path: String,
    offer_id: String,
    offer: [u8; 16],
    streams: Streams,
}

impl SessionFiles {
    /// The offer's listing; every path checked safe to create.
    pub fn listing(&self) -> OmniResult<Vec<CallClipboardFileV1>> {
        let (size, mut reader) = open_reader(&self.streams, &self.offer, LISTING_INDEX, 0)?; // reads `size` bytes at most
        if size > CALL_CLIPBOARD_FILES_MAX_ENTRIES as u64 * LISTING_BYTES_PER_ENTRY {
            return Err(OmniError::InvalidInput("the listing is too long".into()));
        }
        let mut json = Vec::with_capacity(size as usize);
        let mut buf = vec![0_u8; PIECE_BYTES];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            json.extend_from_slice(&buf[..n]);
        }
        let listing: Vec<CallClipboardFileV1> =
            serde_json::from_slice(&json).map_err(|e| OmniError::InvalidInput(format!("listing: {e}")))?;
        if listing.is_empty()
            || listing.len() > CALL_CLIPBOARD_FILES_MAX_ENTRIES
            || listing.iter().any(|entry| safe_relative(&entry.path).is_none())
        {
            return Err(OmniError::InvalidInput("the listing names a path that may not be created".into()));
        }
        Ok(listing)
    }

    /// Start reading item `index` from `offset`: a reader id (see [`read_session_file`]) and the
    /// item's size.
    pub fn open(&self, index: u32, offset: u64) -> OmniResult<(u64, u64)> {
        let (size, reader) = open_reader(&self.streams, &self.offer, index, offset)?;
        let id = NEXT_READER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        readers()
            .lock()
            .map_err(|_| OmniError::Internal("session-file readers poisoned".into()))?
            .entry(self.db_path.clone())
            .or_default()
            .insert(id, Arc::new(Mutex::new(reader)));
        Ok((id, size))
    }

    /// Take the files into `folder`: each top-level name made free with " (2)" if taken, every file
    /// marked as downloaded (Mark-of-the-Web). The top-level paths written.
    ///
    /// Everything is put together in a hidden folder next to where it goes and moved into place only
    /// whole: no half-received folder sits there filling up, and a failed take leaves nothing. Small
    /// files are read several at once, big ones one at a time (`SMALL_FILE_BYTES`).
    pub fn receive_into(&self, folder: &str) -> OmniResult<Vec<String>> {
        let folder = PathBuf::from(folder);
        Storage::confine_receiving_folder(&folder)?;
        std::fs::create_dir_all(&folder).map_err(|e| OmniError::Storage(format!("{}: {e}", folder.display())))?;
        let listing = self.listing()?;
        let staging = Staging::new(&folder, &self.offer_id)?;
        let mut small = Vec::new();
        let mut big = Vec::new();
        for (index, entry) in listing.iter().enumerate() {
            let target = staging.path.join(safe_relative(&entry.path).expect("checked with the listing"));
            if entry.is_dir {
                std::fs::create_dir_all(&target).map_err(|e| OmniError::Storage(format!("{}: {e}", target.display())))?;
            } else if entry.size <= SMALL_FILE_BYTES {
                small.push((index as u32, entry, target));
            } else {
                big.push((index as u32, entry, target));
            }
        }

        let next = std::sync::atomic::AtomicUsize::new(0);
        let failed: Mutex<Option<OmniError>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..SMALL_FILES_AT_ONCE.min(small.len()) {
                scope.spawn(|| loop {
                    if failed.lock().map_or(true, |failed| failed.is_some()) {
                        return;
                    }
                    let Some((index, entry, target)) = small.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) else {
                        return;
                    };
                    if let Err(error) = receive_file(&self.streams, &self.offer, *index, entry, target) {
                        if let Ok(mut failed) = failed.lock() {
                            failed.get_or_insert(error);
                        }
                        return;
                    }
                });
            }
        });
        if let Some(error) = failed.into_inner().unwrap_or(None) {
            return Err(error);
        }
        for (index, entry, target) in &big {
            receive_file(&self.streams, &self.offer, *index, entry, target)?;
        }

        // Whole: into place, each top-level item under a free name.
        let mut written = Vec::new();
        for entry in listing.iter().filter(|entry| !entry.path.contains('/')) {
            let from = staging.path.join(&entry.path);
            // A free name can be taken before the move (another take of the same drop, the user):
            // then the next free one.
            let mut tries = 0;
            let target = loop {
                let target = folder.join(free_name(&folder, &entry.path));
                match std::fs::rename(&from, &target) {
                    Ok(()) => break target,
                    Err(_) if target.exists() && tries < 16 => tries += 1,
                    Err(e) => return Err(OmniError::Storage(format!("{}: {e}", target.display()))),
                }
            };
            written.push(target.to_string_lossy().to_string());
        }
        Ok(written)
    }
}

/// Up to `out.len()` bytes of the open item `reader` of the profile at `db_path`; 0 at its end.
/// Needs no app: a read may wait for the network.
pub fn read_session_file(db_path: &str, reader: u64, out: &mut [u8]) -> OmniResult<usize> {
    // Its own lock: waiting for the next piece holds neither the registry nor other readers; a
    // close meanwhile drops it from the registry, and it goes when this read lets it go.
    let open = readers()
        .lock()
        .map_err(|_| OmniError::Internal("session-file readers poisoned".into()))?
        .get(db_path)
        .and_then(|mine| mine.get(&reader))
        .cloned()
        .ok_or_else(|| OmniError::InvalidInput("no such open item".into()))?;
    let mut open = open.lock().map_err(|_| OmniError::Internal("session-file reader poisoned".into()))?;
    open.read(out)
}

pub fn close_session_file(db_path: &str, reader: u64) {
    if let Ok(mut all) = readers().lock() {
        if let Some(mine) = all.get_mut(db_path) {
            mine.remove(&reader);
        }
    }
}

/// Item `index` of the peer's offer into `target`, checked against its listing entry.
fn receive_file(
    streams: &Streams,
    offer: &[u8; 16],
    index: u32,
    entry: &CallClipboardFileV1,
    target: &Path,
) -> OmniResult<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| OmniError::Storage(format!("{}: {e}", parent.display())))?;
    }
    let (size, mut reader) = open_reader(streams, offer, index, 0)?;
    if size != entry.size {
        return Err(OmniError::InvalidInput("the file is not the size its listing said".into()));
    }
    let mut file = std::fs::File::create(target).map_err(|e| OmniError::Storage(format!("{}: {e}", target.display())))?;
    let mut buf = vec![0_u8; PIECE_BYTES.min(size.max(1) as usize)];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| OmniError::Storage(format!("{}: {e}", target.display())))?;
    }
    drop(file);
    omni_storage::mark_as_downloaded(target);
    Ok(())
}

/// The hidden folder a take is put together in, inside the folder it goes to (same volume: moving
/// out is a rename). Gone when dropped, with whatever is still in it. Each take has its own: two
/// takes of one offer (a double Ctrl+V) must not clear each other's.
struct Staging {
    path: PathBuf,
}

static NEXT_STAGING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl Staging {
    fn new(folder: &Path, offer_id: &str) -> OmniResult<Self> {
        let take = NEXT_STAGING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = folder.join(format!(
            ".omni-receiving-{}-{}-{take}",
            &offer_id[..offer_id.len().min(12)],
            std::process::id()
        ));
        std::fs::create_dir(&path).map_err(|e| OmniError::Storage(format!("{}: {e}", path.display())))?;
        hide(&path);
        Ok(Self { path })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path); // best effort: a leftover is cleared by the next take of the offer
    }
}

/// Hidden in Explorer and on the desktop (Windows); elsewhere the leading dot does it.
#[cfg(windows)]
fn hide(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "SetFileAttributesW"]
        fn set_file_attributes(path: *const u16, attributes: u32) -> i32;
    }
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a NUL-terminated path that outlives the call.
    unsafe {
        set_file_attributes(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN);
    }
}

#[cfg(not(windows))]
fn hide(_path: &Path) {}

/// `name` in `folder`, or "name (2).ext", "name (3).ext"… if taken.
fn free_name(folder: &Path, name: &str) -> String {
    if !folder.join(name).exists() {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem.to_string(), format!(".{ext}")),
        _ => (name.to_string(), String::new()),
    };
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| !folder.join(candidate).exists())
        .expect("some number is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slow part of a take runs with no app and no FFI serializer held: what it needs is its
    /// own, and goes to any thread (a take that held the serializer froze the window for 46 s).
    #[test]
    fn session_files_need_no_app() {
        fn owned_and_sendable<T: Send + Sync + 'static>() {}
        owned_and_sendable::<SessionFiles>();
    }

    fn scratch(label: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        std::env::temp_dir().join(format!(
            "omni-{label}-{}-{}-{}",
            std::process::id(),
            current_unix_ms(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))
    }

    fn change(seq: u64) -> CallClipboardIncoming {
        CallClipboardIncoming {
            seq,
            content: CallClipboardContentKind::Text,
            text: Some(format!("change {seq}")),
            offer_id: None,
            size: 8,
            entries: 1,
            drop_at: None,
        }
    }

    #[test]
    fn a_newer_change_replaces_the_waiting_one_and_a_late_one_is_ignored() {
        let mut state = Clipboard { call_id: "call-1".into(), ..Clipboard::default() };
        assert!(accept_incoming(&mut state, change(2)));
        assert!(!accept_incoming(&mut state, change(1)), "older than what we have");
        assert!(accept_incoming(&mut state, change(3)));
        assert_eq!(state.ready.as_ref().map(|ready| ready.seq), Some(3));
    }

    #[test]
    fn a_copied_folder_is_listed_relative_to_where_it_was_copied_from() {
        let root = scratch("copied");
        std::fs::create_dir_all(root.join("A").join("sub")).unwrap();
        std::fs::write(root.join("A").join("one.txt"), b"1").unwrap();
        std::fs::write(root.join("A").join("sub").join("two.bin"), b"22").unwrap();
        std::fs::write(root.join("loose.txt"), b"333").unwrap();
        let listed = list_copied(&[root.join("A"), root.join("loose.txt")]).unwrap();
        let entries: Vec<(&str, u64, bool)> = listed.iter().map(|f| (f.entry.path.as_str(), f.entry.size, f.entry.is_dir)).collect();
        assert_eq!(
            entries,
            vec![("A", 0, true), ("A/one.txt", 1, false), ("A/sub", 0, true), ("A/sub/two.bin", 2, false), ("loose.txt", 3, false)]
        );
        assert!(listed.iter().all(|f| f.source.starts_with(&root)), "real paths stay here");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_listing_path_that_climbs_out_or_names_a_drive_is_refused() {
        assert!(safe_relative("A/b.txt").is_some());
        for bad in ["../x", "A/../../x", "/abs", "C:/x", "A//b", "", "A/b:stream", "A\\..\\x"] {
            assert!(safe_relative(bad).is_none(), "{bad}");
        }
    }

    fn reader_of(pieces: &[&[u8]], due: u64) -> Reader {
        let (tx, rx) = sync_channel(pieces.len().max(1));
        for piece in pieces {
            tx.send(Ok(piece.to_vec())).unwrap();
        }
        Reader { pieces: rx, current: Vec::new(), at: 0, remaining: due, failed: false }
    }

    fn read_to_end(reader: &mut Reader) -> OmniResult<Vec<u8>> {
        let mut all = Vec::new();
        let mut buf = [0_u8; 3];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                return Ok(all);
            }
            all.extend_from_slice(&buf[..n]);
        }
    }

    /// A stream that stops short of the announced size, or runs past it, is a broken item — never a
    /// short or padded file taken as whole (the serving side cuts off when the session ends).
    #[test]
    fn an_item_is_whole_only_at_exactly_its_size() {
        assert_eq!(read_to_end(&mut reader_of(&[b"hello", b" world"], 11)).unwrap(), b"hello world");
        assert!(read_to_end(&mut reader_of(&[b"hello"], 11)).is_err(), "ended short");
        assert!(read_to_end(&mut reader_of(&[b"hello", b" world!"], 11)).is_err(), "ran past");
        assert_eq!(read_to_end(&mut reader_of(&[], 0)).unwrap(), b"", "an empty file is whole at once");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let root = scratch("free-name");
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(free_name(&root, "a.txt"), "a.txt");
        std::fs::write(root.join("a.txt"), b"").unwrap();
        assert_eq!(free_name(&root, "a.txt"), "a (2).txt");
        std::fs::create_dir_all(root.join("dir")).unwrap();
        assert_eq!(free_name(&root, "dir"), "dir (2)");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The largest event — a short text — fits one mesh data frame with its envelope: JSON may escape
    /// a byte to six, the ciphertext goes as hex (twice the bytes), 4 KiB for the rest. A bigger frame
    /// would vanish on the way while the sender reports it sent.
    #[test]
    fn the_largest_event_fits_one_mesh_frame() {
        let event = omni_types::LogicalEventEnvelopeV1::call_clipboard(CallClipboardV1 {
            call_id: "c".repeat(omni_protocol::CALL_ID_MAX_BYTES),
            seq: u64::MAX,
            sent_at_unix_ms: i64::MAX,
            body: CallClipboardBodyV1::Text { text: "\u{1}".repeat(CALL_CLIPBOARD_INLINE_TEXT_MAX_BYTES) },
        });
        let on_wire = serde_json::to_vec(&event).unwrap().len() * 2 + 4096;
        assert!(
            on_wire < omni_mesh_runtime::MESH_DATA_FRAME_MAX_BYTES,
            "{on_wire} bytes on the wire, the mesh frame holds {}",
            omni_mesh_runtime::MESH_DATA_FRAME_MAX_BYTES
        );
    }
}
