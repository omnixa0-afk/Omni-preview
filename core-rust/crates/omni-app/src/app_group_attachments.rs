// Files and photos in groups — docs/decisions/media-messages.md section 3.
//
// The offer rides the group as an MLS application message (`GroupAppKindV1::Attachment`, the same
// `AttachmentOfferV1` as a 1:1 chat's, its content key included). The bytes never ride the feed —
// the feed keeps every frame at every node, non-members holding store-and-forward included. A member
// who wants the file opens mesh bulk streams to holders and asks each for some of its blocks
// (`GroupAttachmentPullV1`); a holder answers on its stream with the ordinary attachment transfer
// frames, sealed under the file's own key. A holder is the author, or any member who downloaded it —
// whole (`Storage::serve_downloaded_attachment`) or so far (the blocks in its map,
// `Storage::attachment_partial_source`) — so a file outlives its author's absence and several
// members feed one download at once (docs/decisions/attachment-content-tree.md, stage 3; who is
// asked for what: `app_download_scheduler`). A holder serves only a node that is a member of the
// group in its own MLS view: co-members need not be contacts (`group-trust-model.md`), and a pull is
// not a TCP listener into a 1:1 chat.
//
// Receiving is the 1:1 receive path's storage half (start, chunk, complete), minus the 1:1 receipt:
// a group has no pairwise session to carry one.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

use omni_group_mls::MemberCard;
use omni_mesh_runtime::{BulkEstablishment, MeshNodeAddress, MeshRuntime};
use omni_protocol::{
    GroupAppPayloadV1, GroupAttachmentElsewhereV1, GroupAttachmentHolderNoteV1, GroupAttachmentPullV1,
    GROUP_ATTACHMENT_NOTE_ELSEWHERE_MAX, GROUP_ATTACHMENT_NOTE_MAGIC, GROUP_ATTACHMENT_NOTE_MAX_BYTES,
    GROUP_ATTACHMENT_PULL_MAGIC, GROUP_ATTACHMENT_PULL_MAX_BYTES,
};
use omni_storage::{GroupMessageMeta, GroupRecord, Storage};
use omni_transport::{AttachmentTransferFrameV2, AttachmentTransferStream};
use omni_types::{AttachmentOfferV1, OmniError, OmniResult};

use crate::app_download_scheduler::{Ask, AskOutcome, PullPlan, GIVE_UP_STALLED_MS};
use crate::{attachment_receive_control, AttachmentReceiveControl};
use crate::{current_unix_ms, omni_app_trace_log};

/// A failed pull is tried again after this, not on every 3-second tick.
const PULL_RETRY_AFTER_MS: i64 = 15_000;

// --- receive the offer -------------------------------------------------------------------------

pub(crate) fn receive_offer(
    storage: &Storage,
    group_id: &str,
    group: &GroupRecord,
    sender: &MemberCard,
    payload: &GroupAppPayloadV1,
) -> OmniResult<()> {
    let offer: AttachmentOfferV1 = serde_json::from_str(&payload.body)
        .map_err(|e| OmniError::InvalidInput(format!("group attachment offer: {e}")))?;
    omni_protocol::validate_attachment_offer_v1(&offer)?;
    if offer.message_id != payload.message_id {
        return Err(OmniError::InvalidInput("group attachment offer names another message".into()));
    }
    if storage.get_attachment_runtime_info(&offer.message_id)?.is_some()
        || storage.message_is_deleted(&offer.message_id)?
        || crate::app_message_actions::message_id_taken_elsewhere(storage, &offer.message_id, &group.dialog_key)?
        || storage.message_exists(&offer.message_id)?
    {
        return Ok(()); // a re-sent offer (rolled-back epoch), a file taken back, or the id is taken
    }
    // The message and the rows of its file, as one: written apart, a failure between them left a
    // message with no file to fetch, and the offer sent again was taken for one already here (blind
    // audit 2026-11-12, pass 16).
    // Shown at a time bounded by our clock, as a text line is: a file dated 2100 stood after every
    // later line (blind audit 2026-11-12, pass 17).
    let shown_at = crate::app_groups::shown_line_time(payload.authored_at_unix_ms, crate::current_unix_ms());
    let record = storage.with_immediate_transaction("group attachment offer", |storage| {
        let record = storage.insert_incoming_message(
            &offer.message_id,
            &group.dialog_key,
            &offer.body,
            shown_at,
        )?;
        storage.remember_received_message_reply(&offer.message_id, offer.reply_to.as_deref())?;
        storage.store_incoming_attachment_offer(
            &offer.message_id,
            &group.dialog_key,
            &offer.file_name,
            offer.file_size_bytes,
            offer.mime_type.as_deref(),
            &offer.content_id_hex,
            offer.content_encryption.as_deref(),
            offer.content_key_hex.as_deref(),
            offer.content_nonce_seed_hex.as_deref(),
            offer.content_chunk_size_bytes,
            offer.created_at_unix_ms,
        )?;
        storage.remember_received_attachment_album(&group.dialog_key, &offer)?;
        storage.insert_group_message_meta(
            group_id,
            &GroupMessageMeta {
                message_id: offer.message_id.clone(),
                sender_pub: Some(sender.member_pub.clone()),
                sender_name: sender.display_name.clone(),
                kind: "attachment".into(),
            },
        )?;
        Ok(record)
    })?;
    // Its author took it back before it came (a deletion that waited for it).
    if crate::app_message_actions::apply_pending_message_deletes(storage, &offer.message_id)? {
        return Ok(());
    }
    // A photo asks for itself, within the bound of a 1:1 dialog (the pull below fetches it on the
    // next tick).
    crate::accept_received_attachment_presentation(storage, &offer)?;
    let db_path = storage.db_path().to_string_lossy().to_string();
    crate::record_inbound_message_event(&db_path, &group.dialog_key, &record.id, &offer.body);
    Ok(())
}

// --- pull what we asked for ----------------------------------------------------------------------

/// A file's pull: whether it runs, when the last one ended (spaces out the retries of one that
/// failed), and how many holders it is fetching from right now (the bubble's «источников»).
struct PullState {
    transfer_id: String,
    running: bool,
    ended_at_ms: i64,
    sources: u32,
}

/// (db path, message id) → its pull. One pull per file.
fn pulls() -> &'static Mutex<HashMap<(String, String), PullState>> {
    static PULLS: OnceLock<Mutex<HashMap<(String, String), PullState>>> = OnceLock::new();
    PULLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How many holders the pull of `message_id` fetches from right now (0 — none runs).
pub(crate) fn group_pull_sources(db_path: &str, message_id: &str) -> u32 {
    pulls()
        .lock()
        .ok()
        .and_then(|pulls| pulls.get(&(db_path.to_string(), message_id.to_string()))
            .filter(|pull| pull.running)
            .map(|pull| pull.sources))
        .unwrap_or(0)
}

fn set_pull_sources(db_path: &str, message_id: &str, transfer_id: &str, sources: usize) {
    if let Ok(mut pulls) = pulls().lock() {
        if let Some(pull) = pulls.get_mut(&(db_path.to_string(), message_id.to_string()))
            .filter(|pull| pull.transfer_id == transfer_id)
        {
            pull.sources = sources as u32;
        }
    }
}

/// Forget this profile's pulls and what its copies gave out (`stop_runtime_context`).
pub(crate) fn clear_group_attachment_pulls_for_db(db_path: &str) {
    if let Ok(mut pulls) = pulls().lock() {
        pulls.retain(|(db, _), _| db != db_path);
    }
    if let Ok(mut given) = given_out().lock() {
        given.retain(|(db, _), _| db != db_path);
    }
}

/// A block a whole copy gave one member is not given again to another while that one is linked,
/// this long: the other is told to ask it (stage 4, seeding — the author's upload is about one
/// file, not one per member).
const SEED_NAMES_FOR_MS: i64 = 60_000;

/// (db path, message id) → block → the member it was last given to, and when.
type GivenOut = HashMap<(String, String), HashMap<u64, (MeshNodeAddress, i64)>>;

fn given_out() -> &'static Mutex<GivenOut> {
    static GIVEN_OUT: OnceLock<Mutex<GivenOut>> = OnceLock::new();
    GIVEN_OUT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A whole copy seeding: the blocks of `request` it gave another member moments ago — one we have
/// a link to — come back with that member (the asker is told to ask it), and the rest are given to
/// the asker now. One step under one lock: two members asking at the same moment must not both be
/// given the same blocks.
fn seed(
    db_path: &str,
    request: &GroupAttachmentPullV1,
    asker: MeshNodeAddress,
    linked: &dyn Fn(&MeshNodeAddress) -> bool,
    blocks: u64,
) -> Vec<(u64, MeshNodeAddress)> {
    let now = current_unix_ms();
    let Ok(mut given) = given_out().lock() else {
        return Vec::new();
    };
    // What is past its time goes for every file, not only this one: a file asked once kept its
    // entries for good.
    given.retain(|_, file| {
        file.retain(|_, (_, at)| now - *at < SEED_NAMES_FOR_MS);
        !file.is_empty()
    });
    let file = given.entry((db_path.to_string(), request.message_id.clone())).or_default();
    let mut elsewhere = Vec::new();
    for block in request.from_block..request.to_block.min(blocks) {
        match file.get(&block) {
            Some((member, _))
                if !request.insist
                    && *member != asker
                    && elsewhere.len() < GROUP_ATTACHMENT_NOTE_ELSEWHERE_MAX
                    && linked(member) =>
            {
                elsewhere.push((block, *member));
            }
            _ => {
                file.insert(block, (asker, now));
            }
        }
    }
    elsewhere
}

/// A block map as a note carries it: block `i` is bit `i % 8` of byte `i / 8`.
pub(crate) fn pack_blocks(have: &[bool]) -> Vec<u8> {
    let mut bits = vec![0_u8; have.len().div_ceil(8)];
    for (block, here) in have.iter().enumerate() {
        if *here {
            bits[block / 8] |= 1 << (block % 8);
        }
    }
    bits
}

fn unpack_blocks(bits: &[u8], blocks: usize) -> Vec<bool> {
    (0..blocks).map(|block| bits.get(block / 8).is_some_and(|byte| byte & (1 << (block % 8)) != 0)).collect()
}

/// Start the pull of `message_id` unless one runs or one failed too recently.
/// How many files of a profile are pulled at once; the rest wait for the next tick. Each pull is a
/// thread of its own, and a member who posts photos by the hundred had us start a thread for each
/// (blind audit 2026-11-11, pass 13).
const GROUP_PULLS_AT_ONCE: usize = 4;

fn begin_pull(db_path: &str, message_id: &str, transfer_id: &str, now: i64) -> bool {
    let Ok(mut pulls) = pulls().lock() else {
        return false;
    };
    // A pull that failed is remembered only to space out its retry: past that, forgotten — the
    // entries of files never fetched stayed until the profile stopped.
    pulls.retain(|_, pull| pull.running || now - pull.ended_at_ms < PULL_RETRY_AFTER_MS);
    let key = (db_path.to_string(), message_id.to_string());
    if pulls.get(&key).is_some_and(|pull| pull.running || pull.transfer_id == transfer_id) {
        return false; // runs, or this request failed moments ago
    }
    if pulls.iter().filter(|((db, _), pull)| db == db_path && pull.running).count() >= GROUP_PULLS_AT_ONCE {
        return false;
    }
    pulls.insert(key, PullState { transfer_id: transfer_id.to_string(), running: true, ended_at_ms: 0, sources: 0 });
    true
}

fn end_pull(db_path: &str, message_id: &str, transfer_id: &str, succeeded: bool) {
    if let Ok(mut pulls) = pulls().lock() {
        let key = (db_path.to_string(), message_id.to_string());
        let Some(pull) = pulls.get_mut(&key).filter(|pull| pull.transfer_id == transfer_id) else {
            return;
        };
        if succeeded {
            pulls.remove(&key);
        } else {
            pull.running = false;
            pull.ended_at_ms = current_unix_ms();
            pull.sources = 0;
        }
    }
}

/// The members we have a link to who may hold a group file: its author first, then the others (a
/// member who downloaded it, or part of it, hands it on).
fn linked_holders(storage: &Storage, mesh: &MeshRuntime, group: &GroupRecord, message_id: &str) -> Vec<MeshNodeAddress> {
    let Ok(members) = storage.list_group_members(&group.group_id) else {
        return Vec::new();
    };
    let author = storage
        .get_group_message_meta(&group.group_id, message_id)
        .ok()
        .flatten()
        .and_then(|meta| meta.sender_pub);
    let mut holders: Vec<(bool, MeshNodeAddress)> = members
        .iter()
        .filter(|m| m.status == "member" && m.member_pub != group.my_member_pub)
        .filter_map(|m| {
            let not_author = author.as_deref() != Some(m.member_pub.as_str());
            crate::app_groups::node_from_hex(&m.node_hint_hex).map(|node| (not_author, node))
        })
        .filter(|(_, node)| mesh.has_link(node))
        .collect();
    holders.sort_by_key(|(not_author, _)| *not_author);
    holders.into_iter().map(|(_, node)| node).collect()
}

/// The mesh tick: start a pull for every group file we asked for and are not fetching yet, when we
/// have a link to someone who may hold it.
pub(crate) fn pull_requested_group_attachments(storage: &Storage, mesh: &Arc<MeshRuntime>) {
    let Ok(groups) = storage.list_groups() else {
        return;
    };
    let db_path = storage.db_path().to_string_lossy().to_string();
    for group in groups.into_iter().filter(|g| g.my_status == "member") {
        let Ok(pending) = group_downloads_to_pull(storage, &group) else {
            continue;
        };
        for item in pending {
            let message_id = item.attachment.message_id.clone();
            let Some(transfer_id) = item.active_transfer_id else { continue };
            if linked_holders(storage, mesh, &group, &message_id).is_empty() {
                continue;
            }
            if !begin_pull(&db_path, &message_id, &transfer_id, current_unix_ms()) {
                continue;
            }
            let mesh = Arc::clone(mesh);
            let db = db_path.clone();
            let group = group.clone();
            let worker_transfer_id = transfer_id.clone();
            let spawned = std::thread::Builder::new()
                .name("omni-group-attachment-pull".to_string())
                .spawn(move || {
                    let open_mesh = Arc::clone(&mesh);
                    let outcome = pull_from_holders_for_transfer(
                        &db,
                        &group.group_id,
                        &message_id,
                        Some(&worker_transfer_id),
                        |storage| linked_holders(storage, &mesh, &group, &message_id),
                        move |node, tag| {
                            open_mesh
                                .open_bulk_stream(node, tag)
                                .map_err(|e| OmniError::Transport(format!("group attachment pull stream: {e}")))
                                .map(omni_mesh_runtime::OpenedBulkStream::into_stream)
                        },
                    );
                    if let Err(error) = &outcome {
                        match Storage::open(&db) {
                            // Paused, cancelled or no longer wanted: the pull just ends, no back-off.
                            Ok(storage) if !requeue(&storage, &worker_transfer_id) => {
                                end_pull(&db, &message_id, &worker_transfer_id, true);
                                return;
                            }
                            Ok(_) => {}
                            // A real failure: the back-off holds the next pull, and the log says why.
                            Err(open_error) => omni_app_trace_log(
                                "group/attachment-pull",
                                &format!("group={} message={message_id} requeue skipped: {open_error}", group.group_id),
                            ),
                        }
                        omni_app_trace_log(
                            "group/attachment-pull",
                            &format!("group={} message={message_id} failed: {error}", group.group_id),
                        );
                    }
                    end_pull(&db, &message_id, &worker_transfer_id, outcome.is_ok());
                });
            if spawned.is_err() {
                end_pull(&db_path, &item.attachment.message_id, &transfer_id, false);
            }
        }
    }
}

/// The group's downloads a pull may be started for: asked for, and under way. A download left
/// `downloading` with no pull at it is picked up too (`begin_pull` keeps a running one single): a
/// block of a late ask landing after its pull gave up turned the requeued row back to `downloading`,
/// and nothing pulled it again (live 2026-10-16: stuck at 6 of 19 blocks while a whole copy sat one
/// link away); after a restart the same.
pub(crate) fn group_downloads_to_pull(storage: &Storage, group: &GroupRecord) -> OmniResult<Vec<omni_storage::AttachmentRuntimeInfo>> {
    let mut downloads = storage.list_pending_attachment_downloads_for_dialog(&group.dialog_key)?;
    downloads.extend(storage.list_downloading_attachments_for_dialog(&group.dialog_key)?);
    Ok(downloads)
}

/// Back to `requested`, so the next tick after the pause tries again (from what is on disk).
fn requeue(storage: &Storage, transfer_id: &str) -> bool {
    let control = attachment_receive_control(&storage.db_path().to_string_lossy(), transfer_id);
    let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
    let Ok(Some(runtime)) = storage.get_attachment_runtime_info_by_active_transfer_id(transfer_id) else {
        return false;
    };
    if *control.stop.borrow() || !runtime.attachment.state.is_active_download() {
        return false;
    }
    crate::settle_live_attachment_receive_writer(storage, &runtime);
    if let Some(save_path) = &runtime.requested_save_path {
        let _ = storage.mark_attachment_download_requested(&runtime.attachment.message_id, save_path, transfer_id, current_unix_ms());
    }
    true
}

/// How long the end of a pull waits for its asks still running to stop before moving the file.
const PULL_ASKS_STOP_WAIT: Duration = Duration::from_secs(10);

/// One ask's end: which ask, who was asked, for which blocks, its note, how it went.
type AskDone = (u64, MeshNodeAddress, Range<u64>, Option<GroupAttachmentHolderNoteV1>, OmniResult<()>);

/// Fetch a group file from several holders at once (docs/decisions/attachment-content-tree.md,
/// stage 3): `holders` names the ones to ask (looked up again every round — links come and go),
/// `open` opens a stream to one, the plan (`app_download_scheduler`) says who is asked for which
/// blocks. Every stream writes through the transfer's one writer; the file is moved into place once
/// its map holds every block. `Ok` also when the download stopped being wanted meanwhile
/// (cancelled, saved elsewhere).
#[cfg(test)]
pub(crate) fn pull_from_holders<O>(
    db_path: &str,
    group_id: &str,
    message_id: &str,
    holders: impl Fn(&Storage) -> Vec<MeshNodeAddress>,
    open: O,
) -> OmniResult<()>
where
    O: Fn(MeshNodeAddress, [u8; 4]) -> OmniResult<omni_mesh_runtime::BulkStream> + Clone + Send + 'static,
{
    pull_from_holders_for_transfer(db_path, group_id, message_id, None, holders, open)
}

fn pull_from_holders_for_transfer<O>(
    db_path: &str,
    group_id: &str,
    message_id: &str,
    expected_transfer_id: Option<&str>,
    holders: impl Fn(&Storage) -> Vec<MeshNodeAddress>,
    open: O,
) -> OmniResult<()>
where
    O: Fn(MeshNodeAddress, [u8; 4]) -> OmniResult<omni_mesh_runtime::BulkStream> + Clone + Send + 'static,
{
    let storage = Storage::open(db_path)?;
    let Some(transfer_id) = storage.get_attachment_runtime_info(message_id)?
        .and_then(|runtime| runtime.active_transfer_id)
    else {
        return Ok(());
    };
    if expected_transfer_id.is_some_and(|expected| expected != transfer_id) {
        return Ok(());
    }
    let control = attachment_receive_control(db_path, &transfer_id);
    let bytes = {
        let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
        let Some(runtime) = storage.get_attachment_runtime_info_by_active_transfer_id(&transfer_id)? else {
            return Ok(());
        };
        if *control.stop.borrow() || !runtime.attachment.state.is_active_download() || !storage.is_profile_signed_in()? {
            return Ok(());
        }
        crate::settle_live_attachment_receive_writer(&storage, &runtime);
        let (runtime, _) = storage.attachment_download_resume(message_id, current_unix_ms())?;
        let bytes = runtime.attachment.bytes_transferred;
        storage.mark_attachment_downloading(message_id, bytes, current_unix_ms())?;
        bytes
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = mpsc::channel::<AskDone>();
    let mut plan = PullPlan::new();
    // Asks started; those of them let go when a player jumped (they end by themselves); the last word
    // heard from a player (docs/decisions/media-messages.md §7).
    let mut asks_started = 0_u64;
    let mut let_go: HashSet<u64> = HashSet::new();
    let mut running: HashSet<u64> = HashSet::new();
    let mut heard_word = 0_u64;
    let mut play_from: Option<u64> = None;
    // When bytes last came: a pull that gets none for long gives up.
    let mut progress = (bytes, current_unix_ms());
    let wanted = |storage: &Storage| -> OmniResult<bool> {
        // Still ours to fetch: we are in the group (removed, left or dissolved — the pull ends, A08,
        // audit 2026-11-09 #6) and the profile is signed in.
        if *control.stop.borrow() || !storage.is_profile_signed_in()? || !storage.get_group(group_id)?.is_some_and(|g| g.my_status == "member") {
            return Ok(false);
        }
        let row = storage.get_attachment_runtime_info(message_id)?;
        Ok(row.is_some_and(|row| {
            row.attachment.state.is_active_download()
                && row.active_transfer_id.as_deref() == Some(transfer_id.as_str())
        }))
    };
    let outcome: OmniResult<bool> = 'pull: loop {
        if !wanted(&storage)? {
            break Ok(false);
        }
        let have = storage.attachment_received_blocks(message_id)?.have;
        if have.iter().all(|here| *here) {
            break Ok(true);
        }
        let now = current_unix_ms();
        let bytes = storage.get_attachment_runtime_info(message_id)?.map_or(0, |row| row.attachment.bytes_transferred);
        if bytes != progress.0 {
            progress = (bytes, now);
        } else if now - progress.1 > GIVE_UP_STALLED_MS {
            break Err(OmniError::Transport("no holder sent anything for a while".into()));
        }
        let holders_now = holders(&storage);
        let mut jumped = false;
        if let Some((word, byte)) = crate::app_media_stream::wanted_by_player(db_path, message_id).filter(|(word, _)| *word != heard_word) {
            heard_word = word;
            play_from = Some(byte);
            jumped = true;
            plan.let_go();
            let_go.extend(running.iter().copied());
        }
        let play_block = play_from.map(|byte| byte / omni_crypto::CONTENT_TREE_BLOCK_BYTES);
        for Ask { holder: node, blocks: range, insist } in plan.assign(&have, &holders_now, play_block, current_unix_ms()) {
            omni_app_trace_log(
                "group/attachment-pull",
                &format!(
                    "group={group_id} message={message_id} asks {node} for blocks {}..{}{}",
                    range.start,
                    range.end,
                    if insist { " (insisting)" } else { "" }
                ),
            );
            let (db, group, message, transfer) =
                (db_path.to_string(), group_id.to_string(), message_id.to_string(), transfer_id.clone());
            let (open, stop, done) = (open.clone(), Arc::clone(&stop), done_tx.clone());
            let control = Arc::clone(&control);
            let asked = range.clone();
            // The place goes with the ask of its blocks; one that follows a jump also ends what the
            // holder still sends of the asks let go.
            let play = play_from.filter(|byte| jumped || range.contains(&(byte / omni_crypto::CONTENT_TREE_BLOCK_BYTES)));
            asks_started += 1;
            let ask_id = asks_started;
            running.insert(ask_id);
            let spawned = std::thread::Builder::new().name("omni-group-attachment-ask".to_string()).spawn(move || {
                let mut note = None;
                let result = open(node, GROUP_ATTACHMENT_PULL_MAGIC).and_then(|bulk| {
                    let ask = AskOf { group_id: &group, message_id: &message, transfer_id: &transfer, blocks: asked.clone(), insist, play_from: play };
                    pull_range(&db, bulk, &ask, &stop, &control, &mut note)
                });
                let _ = done.send((ask_id, node, asked, note, result));
            });
            if let Err(error) = spawned {
                running.remove(&ask_id);
                plan.finished(node, range, &have, AskOutcome::Failed, current_unix_ms());
                break 'pull Err(OmniError::Internal(format!("group attachment ask: {error}")));
            }
        }
        set_pull_sources(db_path, message_id, &transfer_id, plan.sources());
        if plan.asked() == 0 {
            // No one to ask right now. With no holder at all, give up (the next tick starts again);
            // else a named member is still getting its blocks, or a holder rests — wait a moment
            // (bounded by the stall above).
            if holders_now.is_empty() || plan.nobody_has_the_rest(&have, &holders_now, current_unix_ms()) {
                break Err(OmniError::Transport("no linked holder has the blocks still missing".into()));
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        // A player waits for its word to be heard.
        let wait = Duration::from_millis(if play_from.is_some() { 100 } else { 500 });
        match done_rx.recv_timeout(wait) {
            Ok((ask_id, _, _, _, _)) if let_go.remove(&ask_id) => {
                running.remove(&ask_id);
                let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
                crate::checkpoint_attachment_receive_writer_by_transfer(&storage, db_path, &transfer_id);
            }
            Ok((ask_id, node, range, note, result)) => {
                running.remove(&ask_id);
                // What the holder said it has, and whom it named, before how the ask went.
                if let Some(note) = note {
                    let have = match &note.have_hex {
                        None => Some(None),
                        Some(bits) => hex::decode(bits).ok().map(|bits| Some(unpack_blocks(&bits, have.len()))),
                    };
                    let named: Vec<(u64, MeshNodeAddress)> = note
                        .elsewhere
                        .iter()
                        .filter_map(|named| crate::app_groups::node_from_hex(&named.node_hex).map(|node| (named.block, node)))
                        .collect();
                    if let Some(have) = have {
                        plan.noted(node, have, named, current_unix_ms());
                    }
                }
                // What the ask brought is counted before the plan hears how it went.
                {
                    let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
                    if !wanted(&storage)? {
                        plan.finished(node, range, &have, AskOutcome::Answered, current_unix_ms());
                        break Ok(false);
                    }
                    crate::checkpoint_attachment_receive_writer_by_transfer(&storage, db_path, &transfer_id);
                }
                let have = storage.attachment_received_blocks(message_id)?.have;
                let outcome = ask_outcome(&result);
                if let Err(error) = &result {
                    omni_app_trace_log(
                        "group/attachment-pull",
                        &format!("group={group_id} message={message_id} ask of {node} ended ({outcome:?}): {error}"),
                    );
                }
                plan.finished(node, range, &have, outcome, current_unix_ms());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(OmniError::Internal("group attachment asks vanished".into()));
            }
        }
    };

    // The asks still running stop at their next frame; the file moves only once none writes it.
    stop.store(true, Ordering::SeqCst);
    set_pull_sources(db_path, message_id, &transfer_id, 0);
    let deadline = std::time::Instant::now() + PULL_ASKS_STOP_WAIT;
    while !running.is_empty() {
        match done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            Ok((ask_id, node, range, _, result)) if running.remove(&ask_id) => plan.finished(node, range, &[], ask_outcome(&result), current_unix_ms()),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
    if !wanted(&storage)? {
        return Ok(());
    }
    crate::checkpoint_attachment_receive_writer_by_transfer(&storage, db_path, &transfer_id);
    if !outcome? {
        return Ok(());
    }
    crate::drop_attachment_receive_writer(db_path, &transfer_id);
    let runtime = storage
        .get_attachment_runtime_info(message_id)?
        .ok_or_else(|| OmniError::Storage(format!("attachment '{message_id}' was not found")))?;
    if !crate::complete_received_attachment(&storage, &runtime, &transfer_id)? {
        return Err(OmniError::Storage("group attachment ended with blocks of the file missing".into()));
    }
    // Now we hold it too: hand it on to members who ask.
    if let Err(error) = storage.serve_downloaded_attachment(message_id) {
        omni_app_trace_log("group/attachment-pull", &format!("message={message_id} not served on: {error}"));
    }
    omni_app_trace_log("group/attachment-pull", &format!("group={group_id} message={message_id} done"));
    Ok(())
}

/// What an ask's end says about its holder: a block that failed its check is the holder's fault —
/// so is a frame that fails its seal (the link is authenticated end to end; only someone with the
/// file's key seals for it) — a broken stream or a refusal is not.
fn ask_outcome(result: &OmniResult<()>) -> AskOutcome {
    match result {
        Ok(()) => AskOutcome::Answered,
        Err(error) => {
            let message = error.to_string();
            if message.contains("does not match")
                || message.contains("is not a leaf")
                || message.contains("without the block's proof")
                || message.contains("authentication failed")
            {
                AskOutcome::Corrupt
            } else {
                AskOutcome::Failed
            }
        }
    }
}

/// Fetch the whole file over one stream already open to one holder (a file of a block or two).
#[cfg(test)]
pub(crate) fn pull_over(
    db_path: &str,
    bulk: omni_mesh_runtime::BulkStream,
    group_id: &str,
    message_id: &str,
) -> OmniResult<()> {
    let only = MeshNodeAddress::from_bytes([0; 20]);
    let bulk = Arc::new(Mutex::new(Some(bulk)));
    pull_from_holders(db_path, group_id, message_id, |_| vec![only], move |_, _| {
        bulk.lock()
            .ok()
            .and_then(|mut bulk| bulk.take())
            .ok_or_else(|| OmniError::Transport("the one stream is used".into()))
    })
}

/// What one ask asks for.
struct AskOf<'a> {
    group_id: &'a str,
    message_id: &'a str,
    transfer_id: &'a str,
    blocks: Range<u64>,
    insist: bool,
    play_from: Option<u64>,
}

/// One ask: the blocks of the file from the holder at the other end of `bulk`, written through the
/// transfer's writer as they come. The holder's note comes first (`note`); then it sends the asked
/// blocks it has and ends — what did not come, the plan asks of someone else.
fn pull_range(
    db_path: &str,
    bulk: omni_mesh_runtime::BulkStream,
    ask: &AskOf<'_>,
    stop: &AtomicBool,
    control: &AttachmentReceiveControl,
    note: &mut Option<GroupAttachmentHolderNoteV1>,
) -> OmniResult<()> {
    let AskOf { group_id, message_id, transfer_id, .. } = *ask;
    let storage = Storage::open(db_path)?;
    let dialog_key = storage
        .get_attachment_runtime_info(message_id)?
        .ok_or_else(|| OmniError::Storage(format!("attachment '{message_id}' was not found")))?
        .dialog_key;
    let request = GroupAttachmentPullV1 {
        group_id: group_id.to_string(),
        message_id: message_id.to_string(),
        transfer_id: transfer_id.to_string(),
        from_block: ask.blocks.start,
        to_block: ask.blocks.end,
        insist: ask.insist,
        play_from_bytes: ask.play_from,
    };
    let mut send = bulk.send;
    let mut receive_stop = control.stop.subscribe();
    if *receive_stop.borrow() {
        return Ok(());
    }
    let mut recv = bulk.recv;
    *note = block_on(async {
        tokio::select! {
            biased;
            _ = receive_stop.wait_for(|stopped| *stopped) => Ok(None),
            note = async {
                write_pull_preamble(&mut send, &request).await?;
                read_holder_note_within(&mut recv, HOLDER_ANSWERS_WITHIN).await.map(Some)
            } => note,
        }
    })??;
    if note.is_none() {
        return Ok(());
    }
    let mut stream = AttachmentTransferStream::from_halves(send, recv)?;
    let mut answering = false;
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Some(frame) = stream.read_frame_until_stopped(&mut receive_stop, Some(HOLDER_ANSWERS_WITHIN))? else {
            // Its note was all of it: nothing of the file there yet.
            if !answering || *receive_stop.borrow() {
                return Ok(());
            }
            return Err(OmniError::Transport("the holder closed the stream before the end".into()));
        };
        answering = true;
        // Our stream, our transfer: a frame naming any other would write into someone else's file.
        if crate::attachment_transfer_frame_transfer_id(&frame) != Some(transfer_id) {
            return Err(OmniError::Transport("a frame of another transfer on a group pull".into()));
        }
        let _gate = control.gate.lock().unwrap_or_else(|poison| poison.into_inner());
        if *receive_stop.borrow() || stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match frame {
            AttachmentTransferFrameV2::Start(start) => crate::persist_attachment_transfer_start_frame(&storage, start)?,
            AttachmentTransferFrameV2::Chunk(chunk) => {
                crate::persist_attachment_transfer_chunk_frame(&storage, chunk, &dialog_key)?;
            }
            // The holder sent what it has of the range.
            AttachmentTransferFrameV2::Complete(_) => return Ok(()),
        }
    }
}

fn block_on<F: std::future::Future>(future: F) -> OmniResult<F::Output> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| OmniError::Transport(format!("group attachment IO runtime: {e}")))?;
    Ok(runtime.block_on(future))
}

/// How long an ask waits for the holder's next bytes — its note, then each frame. A holder that
/// took the stream and sent nothing held the ask's thread for good: the pull gave up and went on,
/// its thread stayed, and every retry left one more (blind audit 2026-11-11, pass 14).
const HOLDER_ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(45);

/// A holder's note, read off the head of its answer (the four bytes, a u32 length, JSON).
async fn read_holder_note_within(recv: &mut Box<dyn tokio::io::AsyncRead + Send + Unpin>, wait: std::time::Duration) -> OmniResult<GroupAttachmentHolderNoteV1> {
    use tokio::io::AsyncReadExt as _;
    let mut head = [0_u8; 8];
    tokio::time::timeout(wait, recv.read_exact(&mut head)).await
        .map_err(|_| OmniError::Transport("the holder sent no note in time".into()))?
        .map_err(|e| OmniError::Transport(format!("the holder closed the stream before its note: {e}")))?;
    if head[..4] != GROUP_ATTACHMENT_NOTE_MAGIC {
        return Err(OmniError::Transport("the holder's answer has no note".into()));
    }
    let len = u32::from_le_bytes(head[4..].try_into().expect("four bytes")) as usize;
    if len == 0 || len > GROUP_ATTACHMENT_NOTE_MAX_BYTES {
        return Err(OmniError::InvalidInput("group attachment note size is invalid".into()));
    }
    let mut json = vec![0_u8; len];
    tokio::time::timeout(wait, recv.read_exact(&mut json)).await
        .map_err(|_| OmniError::Transport("the holder's note did not come in time".into()))?
        .map_err(|e| OmniError::Transport(format!("group attachment note: {e}")))?;
    let note: GroupAttachmentHolderNoteV1 =
        serde_json::from_slice(&json).map_err(|e| OmniError::InvalidInput(format!("group attachment note: {e}")))?;
    omni_protocol::validate_group_attachment_holder_note_v1(&note)?;
    Ok(note)
}

fn write_holder_note(send: &mut Box<dyn tokio::io::AsyncWrite + Send + Unpin>, note: &GroupAttachmentHolderNoteV1) -> OmniResult<()> {
    use tokio::io::AsyncWriteExt as _;
    let json = serde_json::to_vec(note).map_err(|e| OmniError::Internal(e.to_string()))?;
    let mut head = Vec::with_capacity(8 + json.len());
    head.extend_from_slice(&GROUP_ATTACHMENT_NOTE_MAGIC);
    head.extend_from_slice(&(json.len() as u32).to_le_bytes());
    head.extend_from_slice(&json);
    block_on(async { send.write_all(&head).await })?
        .map_err(|e| omni_transport::attachment_stream_write_error("group attachment note", e))
}

async fn write_pull_preamble(
    send: &mut Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
    request: &GroupAttachmentPullV1,
) -> OmniResult<()> {
    use tokio::io::AsyncWriteExt as _;
    let json = serde_json::to_vec(request).map_err(|e| OmniError::Internal(e.to_string()))?;
    let mut preamble = Vec::with_capacity(4 + json.len());
    preamble.extend_from_slice(&(json.len() as u32).to_le_bytes());
    preamble.extend_from_slice(&json);
    send.write_all(&preamble).await
        .map_err(|e| OmniError::Transport(format!("group attachment pull request: {e}")))
}

// --- serve what a member asks for ------------------------------------------------------------------

/// Read a group pull request off an inbound stream whose service tag (`GPL1`) the mesh has already
/// consumed: the request's length and JSON.
pub(crate) fn read_group_pull_request(bulk: &mut omni_mesh_runtime::BulkStream) -> OmniResult<GroupAttachmentPullV1> {
    use tokio::io::AsyncReadExt as _;
    let mut len = [0_u8; 4];
    block_on(async { bulk.recv.read_exact(&mut len).await })?
        .map_err(|e| OmniError::Transport(format!("group attachment pull length: {e}")))?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > GROUP_ATTACHMENT_PULL_MAX_BYTES {
        return Err(OmniError::InvalidInput("group attachment pull request size is invalid".into()));
    }
    let mut json = vec![0_u8; len];
    block_on(async { bulk.recv.read_exact(&mut json).await })?
        .map_err(|e| OmniError::Transport(format!("group attachment pull request: {e}")))?;
    let request: GroupAttachmentPullV1 = serde_json::from_slice(&json)
        .map_err(|e| OmniError::InvalidInput(format!("group attachment pull request: {e}")))?;
    omni_protocol::validate_group_attachment_pull_v1(&request)?;
    Ok(request)
}

/// An inbound group pull (`GPL1`, the tag already consumed): read the request and answer it.
pub(crate) fn serve_group_pull_stream(
    db_path: &str,
    peer: MeshNodeAddress,
    mut bulk: omni_mesh_runtime::BulkStream,
    linked: &dyn Fn(&MeshNodeAddress) -> bool,
    establishment: Option<&BulkEstablishment>,
) {
    match read_group_pull_request(&mut bulk) {
        Ok(request) => {
            if let Some(establishment) = establishment {
                establishment.established();
            }
            serve_group_pull(db_path, peer, request, bulk, linked)
        }
        Err(error) => omni_app_trace_log(
            "group/attachment-serve",
            &format!("peer={peer:?} refused reason={error}"),
        ),
    }
}

/// May `peer` have this file? A member of the group in our view (its node is a member's, the link
/// proved the node key), the file one of this group's messages, and still being served here.
fn serve_allowed(storage: &Storage, peer: &MeshNodeAddress, request: &GroupAttachmentPullV1) -> OmniResult<()> {
    let group = storage
        .get_group(&request.group_id)?
        .filter(|g| g.my_status == "member")
        .ok_or_else(|| OmniError::InvalidInput("not a group of ours".into()))?;
    let is_member = storage
        .list_group_members(&request.group_id)?
        .iter()
        .filter(|m| m.status == "member" && m.member_pub != group.my_member_pub)
        .any(|m| crate::app_groups::node_from_hex(&m.node_hint_hex).as_ref() == Some(peer));
    if !is_member {
        return Err(OmniError::InvalidInput("the node is not a member of the group".into()));
    }
    let runtime = storage
        .get_attachment_runtime_info(&request.message_id)?
        .ok_or_else(|| OmniError::InvalidInput("no such attachment".into()))?;
    if runtime.dialog_key != group.dialog_key {
        return Err(OmniError::InvalidInput("the attachment is not this group's".into()));
    }
    Ok(())
}

/// Answer a pull on its own stream: the note (what we have; from a whole copy, whom to ask for the
/// blocks it just gave a member `linked` says we reach — stage 4, seeding), then the blocks. Refused
/// quietly (the stream just closes): the asker retries later and a non-member learns nothing beyond
/// "no".
pub(crate) fn serve_group_pull(
    db_path: &str,
    peer: MeshNodeAddress,
    request: GroupAttachmentPullV1,
    bulk: omni_mesh_runtime::BulkStream,
    linked: &dyn Fn(&MeshNodeAddress) -> bool,
) {
    let outcome = (|| -> OmniResult<()> {
        let storage = Storage::open(db_path)?;
        serve_allowed(&storage, &peer, &request)?;
        // A range past the file ends at the file, before anything is noted for it: seeding noted a
        // member for every block named — up to the protocol's whole limit, for a file of one block
        // (blind audit 2026-11-10).
        let blocks = storage
            .get_attachment_runtime_info(&request.message_id)?
            .map(|info| omni_crypto::content_block_count(info.attachment.file_size_bytes.max(0) as u64))
            .unwrap_or(0);
        let request = GroupAttachmentPullV1 { to_block: request.to_block.min(blocks), ..request.clone() };
        // The whole file, or the blocks of a download in progress.
        let whole = storage.attachment_serving_blob_path(&request.message_id).ok().flatten().is_some();
        let have = if whole {
            None
        } else {
            match storage.attachment_partial_source(&request.message_id)? {
                Some((_, have)) => Some(have),
                None => {
                    // Nothing of it here (yet): said so — a member just starting is no failure to
                    // rest from, its copy will grow. Finish the send half so both transports deliver
                    // the note as a clean end-of-stream, not as a discarded buffer.
                    use tokio::io::AsyncWriteExt as _;
                    let mut send = bulk.send;
                    write_holder_note(&mut send, &GroupAttachmentHolderNoteV1 { have_hex: Some(String::new()), elsewhere: Vec::new() })?;
                    block_on(send.shutdown())
                        .map_err(|e| OmniError::Transport(format!("group attachment note finish: {e}")))?
                        .map_err(|e| OmniError::Transport(format!("group attachment note finish: {e}")))?;
                    return Ok(());
                }
            }
        };
        let Some(worker) = crate::reserve_attachment_send_worker_over(
            db_path,
            &request.transfer_id,
            &format!("node:{peer}"),
            request.play_from_bytes.is_some(),
        ) else {
            return Err(OmniError::Transport("this transfer is already being served".into()));
        };
        let elsewhere = if whole { seed(db_path, &request, peer, linked, blocks) } else { Vec::new() };
        let note = GroupAttachmentHolderNoteV1 {
            have_hex: have.as_deref().map(|have| hex::encode(pack_blocks(have))),
            elsewhere: elsewhere
                .iter()
                .map(|(block, member)| GroupAttachmentElsewhereV1 { block: *block, node_hex: member.to_string() })
                .collect(),
        };
        let skip: Vec<u64> = elsewhere.iter().map(|(block, _)| *block).collect();
        omni_app_trace_log(
            "group/attachment-serve",
            &format!(
                "group={} message={} to={peer} blocks {}..{} from a {} copy at {}, {} named elsewhere{}",
                request.group_id,
                request.message_id,
                request.from_block,
                request.to_block,
                if whole { "whole" } else { "partial" },
                omni_storage::profile_folder_label(std::path::Path::new(db_path)),
                skip.len(),
                if request.insist { " (insisted)" } else { "" }
            ),
        );
        let mut send = bulk.send;
        let sent = write_holder_note(&mut send, &note).and_then(|()| {
            let stream = AttachmentTransferStream::from_halves(send, bulk.recv)?;
            crate::send_attachment_over_sink(
                &storage,
                &request.message_id,
                &request.transfer_id,
                crate::AttachmentServeRange {
                    from_offset_bytes: (request.from_block * omni_crypto::CONTENT_TREE_BLOCK_BYTES) as i64,
                    to_block: Some(request.to_block),
                    partial_allowed: true,
                    skip,
                    play_from_bytes: request.play_from_bytes,
                },
                None,
                Some(&worker),
                &mut || serve_allowed(&storage, &peer, &request),
                || Ok(crate::AttachmentChunkSink::Single { stream, expect_accept: false }),
            )
        });
        crate::release_attachment_send_worker(db_path, &request.transfer_id, &worker);
        sent
    })();
    if outcome.as_ref().is_err_and(omni_transport::attachment_receiver_stopped) {
        return;
    }
    omni_app_trace_log(
        "group/attachment-serve",
        &match &outcome {
            Ok(()) => format!("group={} message={} to={peer} sent", request.group_id, request.message_id),
            Err(error) => format!(
                "group={} message={} to={peer} refused: {error}",
                request.group_id, request.message_id
            ),
        },
    );
}

#[cfg(test)]
mod seeding_tests {
    use super::*;

    /// Blind audit 2026-11-11, pass 14: a holder that took the stream and sent nothing held the
    /// ask's thread for good.
    #[test]
    fn an_ask_does_not_wait_for_a_silent_holder_for_good() {
        let (near, _far_kept_open) = tokio::io::duplex(64);
        let mut recv: Box<dyn tokio::io::AsyncRead + Send + Unpin> = Box::new(near);
        assert!(block_on(read_holder_note_within(&mut recv, Duration::from_millis(300))).unwrap().is_err(), "no note: given up");
        let mut stream = AttachmentTransferStream::from_halves(Box::new(tokio::io::sink()), recv).unwrap();
        assert!(stream.read_frame_within(std::time::Duration::from_millis(200)).is_err(), "nor a frame");
    }

    /// Blind audit 2026-11-11, pass 13: every file asked for got a thread of its own at once, and a
    /// pull that failed was remembered until the profile stopped.
    #[test]
    fn a_few_files_are_pulled_at_once_and_a_failed_pull_is_forgotten_in_time() {
        let db = "test-db-pulls-at-once";
        for i in 0..GROUP_PULLS_AT_ONCE {
            assert!(begin_pull(db, &format!("m{i}"), "request", 1_000));
        }
        assert!(!begin_pull(db, "one-more", "request", 1_000), "waits for the next tick");
        assert!(begin_pull("test-db-pulls-other", "m0", "request", 1_000), "another profile has its own count");
        end_pull("test-db-pulls-other", "m0", "request", true);
        end_pull(db, "m0", "request", true);
        assert!(begin_pull(db, "one-more", "request", 1_000), "a place came free");
        end_pull(db, "one-more", "request", false);
        let failed_at = current_unix_ms();
        assert!(!begin_pull(db, "one-more", "request", failed_at + 1), "not again at once");
        assert!(begin_pull(db, "one-more", "resumed", failed_at + 1), "a new request starts at once");
        end_pull(db, "one-more", "resumed", false);
        let known = |id: &str| pulls().lock().unwrap().contains_key(&(db.to_string(), id.to_string()));
        assert!(known("one-more"));
        assert!(begin_pull(db, "m0", "request", current_unix_ms() + PULL_RETRY_AFTER_MS + 1));
        assert!(!known("one-more"), "its time is past: forgotten");
        clear_group_attachment_pulls_for_db(db);
    }

    /// Blind audit 2026-11-10: a pull naming the protocol's whole block range for a file of one block
    /// made seeding note a member for each of 131 072 blocks, and a file asked once kept its notes
    /// for good. Only the file's blocks are noted, and what is past its time goes for every file.
    #[test]
    fn seeding_notes_only_the_files_blocks_and_forgets_old_ones_of_every_file() {
        let db = "seeding-test-db";
        let asker = MeshNodeAddress::from_bytes([7; 20]);
        let request = |message: &str| GroupAttachmentPullV1 {
            group_id: "g".into(),
            message_id: message.into(),
            transfer_id: "t".into(),
            from_block: 0,
            to_block: omni_protocol::GROUP_ATTACHMENT_PULL_BLOCKS_MAX,
            insist: true,
            play_from_bytes: None,
        };
        given_out().lock().unwrap().insert(
            (db.to_string(), "old".to_string()),
            HashMap::from([(0, (asker, current_unix_ms() - 2 * SEED_NAMES_FOR_MS))]),
        );
        seed(db, &request("one-block"), asker, &|_| true, 1);
        let given = given_out().lock().unwrap();
        assert_eq!(given.get(&(db.to_string(), "one-block".to_string())).map(HashMap::len), Some(1));
        assert!(!given.contains_key(&(db.to_string(), "old".to_string())), "a file asked once does not keep its notes");
    }
}
