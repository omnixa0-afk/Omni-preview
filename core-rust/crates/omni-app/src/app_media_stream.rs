//! Playing a file of a chat from the core, also while it still downloads
//! (docs/decisions/media-messages.md §7). The player asks for bytes at any place; what is here is
//! read (decrypted, if our storage holds it sealed), what is not is asked of the sender first — the
//! bytes under the player before the rest of the file. A leaf is handed out only once it is written,
//! and it is written only checked against the file's hash tree.

use crate::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const LEAF: u64 = omni_crypto::CONTENT_TREE_LEAF_BYTES;
/// Leaves kept per stream: a player reads by parts of a megabyte, and sound and picture may lie apart.
const LEAVES_KEPT: usize = 4;
/// How long one read waits for bytes before it says «not yet» and the player asks again.
const READ_WAIT: Duration = Duration::from_millis(400);
const READ_STEP: Duration = Duration::from_millis(20);
/// A place this many leaves past the last one that came is on its way already.
const ON_ITS_WAY_LEAVES: u64 = 2;
/// The same place is asked for again after this (the word was lost, the sender went away).
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(5);

struct MediaStream {
    db_path: String,
    message_id: String,
    size: u64,
    closed: AtomicBool,
    reading: Mutex<Reading>,
    /// What a group's pull is told: the place, and which word it is (0 — none yet).
    wanted_leaf: AtomicU64,
    wanted_word: AtomicU64,
}

struct Reading {
    storage: Storage,
    transport: TransportManager,
    session_lock: Arc<Mutex<()>>,
    leaves: VecDeque<(u64, Arc<Vec<u8>>)>,
    asked: Option<(u64, Instant)>,
}

/// What a read of an open stream gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRead {
    /// Bytes put into the buffer; 0 — the end of the file.
    Bytes(usize),
    /// Not here yet: ask again.
    NotYet,
    /// It will not come: the stream is closed, or the file is neither here nor being downloaded.
    Gone,
}

/// An open stream, as the shell gets it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaStreamInfo {
    pub stream: u64,
    pub size_bytes: i64,
}

fn streams() -> &'static Mutex<HashMap<u64, Arc<MediaStream>>> {
    static STREAMS: OnceLock<Mutex<HashMap<u64, Arc<MediaStream>>>> = OnceLock::new();
    STREAMS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The profile stops: its players get no more.
pub(crate) fn close_media_streams_for_profile(db_path: &str) {
    lock(streams()).retain(|_, stream| {
        if stream.db_path != db_path {
            return true;
        }
        stream.closed.store(true, Ordering::Relaxed);
        false
    });
}

/// The byte `message_id`'s player waits for, and which word that is: a group's pull asks for it first.
pub(crate) fn wanted_by_player(db_path: &str, message_id: &str) -> Option<(u64, u64)> {
    lock(streams())
        .values()
        .filter(|stream| stream.db_path == db_path && stream.message_id == message_id)
        .map(|stream| (stream.wanted_word.load(Ordering::Acquire), stream.wanted_leaf.load(Ordering::Relaxed) * LEAF))
        .filter(|(word, _)| *word != 0)
        .max()
}

/// Bytes at `offset` of an open stream into `out`, waiting a moment for ones still on their way.
pub fn read_media_stream(stream: u64, offset: u64, out: &mut [u8]) -> MediaRead {
    let Some(stream) = lock(streams()).get(&stream).cloned() else {
        return MediaRead::Gone;
    };
    if offset >= stream.size || out.is_empty() {
        return MediaRead::Bytes(0);
    }
    let started = Instant::now();
    let mut reading = lock(&stream.reading);
    loop {
        if stream.closed.load(Ordering::Relaxed) {
            return MediaRead::Gone;
        }
        match reading.leaf(&stream, offset / LEAF) {
            Ok(Some(leaf)) => {
                let within = (offset % LEAF) as usize;
                let take = out.len().min(leaf.len().saturating_sub(within));
                out[..take].copy_from_slice(&leaf[within..within + take]);
                return if take == 0 { MediaRead::Gone } else { MediaRead::Bytes(take) };
            }
            Ok(None) if started.elapsed() >= READ_WAIT => return MediaRead::NotYet,
            Ok(None) => std::thread::sleep(READ_STEP),
            Err(error) => {
                omni_app_trace_log("media/stream", &format!("message={} at {offset}: {error}", stream.message_id));
                return MediaRead::Gone;
            }
        }
    }
}

pub fn close_media_stream(stream: u64) {
    if let Some(stream) = lock(streams()).remove(&stream) {
        stream.closed.store(true, Ordering::Relaxed);
    }
}

impl Reading {
    /// The leaf, or `None` while it is on its way.
    fn leaf(&mut self, stream: &MediaStream, leaf: u64) -> OmniResult<Option<Arc<Vec<u8>>>> {
        if let Some((_, kept)) = self.leaves.iter().find(|(index, _)| *index == leaf) {
            return Ok(Some(Arc::clone(kept)));
        }
        let runtime = self
            .storage
            .get_attachment_runtime_info(&stream.message_id)?
            .ok_or_else(|| OmniError::Storage("the message is gone".into()))?;
        let path = match &runtime.attachment.local_copy_path {
            Some(whole) => PathBuf::from(whole),
            None => {
                let (here, last) = self.arrived(stream, &runtime, leaf)?;
                if !here {
                    if !runtime.attachment.state.is_active_download() {
                        return Err(OmniError::Storage(format!("neither here nor downloading ({:?})", runtime.attachment.state)));
                    }
                    self.ask(stream, &runtime, leaf, last);
                    return Ok(None);
                }
                runtime.temp_download_path.clone().ok_or_else(|| OmniError::Storage("a download without its file".into()))?
            }
        };
        let read = (|| -> OmniResult<Vec<u8>> {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = self.storage.open_media_file(&path)?;
            let mut data = vec![0_u8; LEAF.min(stream.size - leaf * LEAF) as usize];
            file.seek(SeekFrom::Start(leaf * LEAF))
                .and_then(|_| file.read_exact(&mut data))
                .map_err(|error| OmniError::Storage(format!("failed to read '{}': {error}", path.display())))?;
            Ok(data)
        })();
        let data = match read {
            Ok(data) => Arc::new(data),
            // The download just ended and its file moved to its place: the next look finds it there.
            Err(_) if runtime.attachment.local_copy_path.is_none() && !path.exists() => return Ok(None),
            Err(error) => return Err(error),
        };
        self.leaves.push_back((leaf, Arc::clone(&data)));
        if self.leaves.len() > LEAVES_KEPT {
            self.leaves.pop_front();
        }
        Ok(Some(data))
    }

    /// Whether the leaf of a download is on the disk, and the last one that came.
    fn arrived(&self, stream: &MediaStream, runtime: &AttachmentRuntimeInfo, leaf: u64) -> OmniResult<(bool, Option<u64>)> {
        let block = (leaf / omni_crypto::CONTENT_TREE_BLOCK_LEAVES) as usize;
        let writer = runtime
            .active_transfer_id
            .as_deref()
            .and_then(|transfer| crate::attachment_receive_writer(&stream.db_path, transfer));
        if let Some(writer) = writer {
            let writer = lock(&writer);
            let written = writer
                .written_leaves
                .get(&(block as u64))
                .is_some_and(|leaves| leaves & (1 << (leaf % omni_crypto::CONTENT_TREE_BLOCK_LEAVES)) != 0);
            return Ok((written || writer.have.get(block).copied().unwrap_or(false), writer.last_leaf));
        }
        let have = self.storage.attachment_received_blocks(&stream.message_id)?.have;
        Ok((have.get(block).copied().unwrap_or(false), None))
    }

    /// Tell the sender where the player is, unless the bytes come anyway.
    fn ask(&mut self, stream: &MediaStream, runtime: &AttachmentRuntimeInfo, leaf: u64, last: Option<u64>) {
        let coming = match last {
            Some(last) => leaf > last && leaf - last <= ON_ITS_WAY_LEAVES,
            None => leaf == 0,
        };
        let said = self.asked.is_some_and(|(asked, at)| asked == leaf && at.elapsed() < ASK_AGAIN_AFTER);
        if coming || said {
            return;
        }
        self.asked = Some((leaf, Instant::now()));
        omni_app_trace_log("media/stream", &format!("message={} plays from leaf {leaf}, last came {last:?}", stream.message_id));
        if runtime.dialog_key.starts_with("group:") {
            stream.wanted_leaf.store(leaf, Ordering::Relaxed);
            stream.wanted_word.fetch_add(1, Ordering::Release);
            return;
        }
        let Ok(_session_guard) = crate::lock_app_session_guard(&self.session_lock) else {
            return;
        };
        let asked = crate::attempt_send_attachment_download_request_from(
            &self.storage,
            &self.transport,
            &stream.message_id,
            Some((leaf * LEAF) as i64),
        );
        if let Err(error) = asked {
            omni_app_trace_log("media/stream", &format!("message={} not asked: {error}", stream.message_id));
        }
    }
}

impl OmniApp {
    /// Open the file of a message to play: one that is here, or one being downloaded.
    pub fn open_media_stream(&self, message_id: impl Into<String>) -> OmniResult<MediaStreamInfo> {
        let _ = self.ensure_runtime_profile_active("open_media_stream")?;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let message_id = message_id.into();
        let attachment = self
            .storage
            .get_attachment_runtime_info(&message_id)?
            .ok_or_else(|| OmniError::InvalidInput("attachment message was not found".into()))?
            .attachment;
        let db_path = self.storage.db_path().to_string_lossy().into_owned();
        let stream = NEXT.fetch_add(1, Ordering::Relaxed);
        let open = MediaStream {
            size: attachment.file_size_bytes.max(0) as u64,
            closed: AtomicBool::new(false),
            reading: Mutex::new(Reading {
                storage: Storage::open(self.storage.db_path())?,
                transport: self.transport.clone(),
                session_lock: Arc::clone(&self.session_lock),
                leaves: VecDeque::new(),
                asked: None,
            }),
            wanted_leaf: AtomicU64::new(0),
            wanted_word: AtomicU64::new(0),
            db_path,
            message_id,
        };
        lock(streams()).insert(stream, Arc::new(open));
        Ok(MediaStreamInfo { stream, size_bytes: attachment.file_size_bytes })
    }
}
