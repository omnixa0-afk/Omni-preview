// Remote screen control — the core half (docs/decisions/remote-screen-control.md).
//
// The sharer grants; the viewer's input batches are signed with the viewer's identity key and
// verified here, against the identity of someone the sharer actually granted, before the shell
// injects a single event. The path is not trusted (a relay can claim any `from`), nor is a group
// media key (every member can derive every member's) — the signature is.
//
// This file holds what 1:1 and groups share (identity cache, sign/open, the shell's injector) and the
// 1:1 state. The group half lives with the call runtime in `app_group_calls.rs`, next to `MediaState`.
//
// While the peer controls our screen 1:1, the cursor goes apart from the picture: its shape as a call
// event, its position as a sealed datagram (docs/decisions/remote-cursor.md). The controller's core
// decides whose hand moves the cursor, so every platform's shell only draws.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use base64::Engine as _;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};

use omni_protocol::{
    screen_control_signed_bytes, split_screen_control_signature, wrap_screen_control, ScreenControlBatch,
    ScreenControlOutbox, ScreenControlReceiver, ScreenCursorPosition, ScreenInputEvent,
};
use omni_storage::Storage;
use omni_types::{CallCursorShapeV1, CallScreenControlV1, CallState, OmniError, OmniResult};

use crate::{current_unix_ms, omni_app_trace_log, OmniApp};

const B64: base64::engine::general_purpose::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// What the shell injects for one accepted batch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScreenControlDelivery {
    /// The call's dialog: the 1:1 dialog key or `group:<id>`.
    pub dialog_key: String,
    /// Who is controlling (base64 identity key).
    pub viewer: String,
    /// Pointer position normalised to the shared monitor (0..=65535).
    pub pointer: Option<(u16, u16)>,
    pub events: Vec<ScreenInputEvent>,
    /// Release every key and button held for this viewer before applying `events`: events were lost,
    /// or control ended (then `events` is empty).
    pub release: bool,
}

/// The shell's injector.
pub type ScreenControlSink = Arc<dyn Fn(&ScreenControlDelivery) + Send + Sync>;

#[derive(Default)]
pub(crate) struct ScreenControlSinkSlot(RwLock<Option<ScreenControlSink>>);

impl ScreenControlSinkSlot {
    fn set(&self, sink: Option<ScreenControlSink>) {
        if let Ok(mut slot) = self.0.write() {
            *slot = sink;
        }
    }

    pub(crate) fn deliver(&self, delivery: &ScreenControlDelivery) {
        if let Some(sink) = self.0.read().ok().and_then(|slot| slot.clone()) {
            sink(delivery);
        }
    }

    /// Control by `viewer` ended: let go of whatever it holds down.
    pub(crate) fn release(&self, dialog_key: &str, viewer: &str) {
        self.deliver(&ScreenControlDelivery {
            dialog_key: dialog_key.to_string(),
            viewer: viewer.to_string(),
            pointer: None,
            events: Vec::new(),
            release: true,
        });
    }
}

/// The sharer's cursor as the controller's shell gets it (docs/decisions/remote-cursor.md).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScreenCursorDelivery {
    pub dialog_key: String,
    /// The shape the cursor is drawn with; 0 = none known yet (draw the shell's own arrow).
    pub shape_id: u32,
    /// 0..=65535 across the shared monitor.
    pub x: u16,
    pub y: u16,
    /// False while the sharer's cursor is on another monitor.
    pub inside: bool,
    /// The sharer moves the cursor themselves: draw theirs where it is. False: our own pointer, in
    /// the sharer's shape, is the cursor.
    pub owner_moved: bool,
    /// The shape, when it is not the one handed last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shape: Option<ScreenCursorShape>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScreenCursorShape {
    /// PNG, base64 — checked by our own decoder before it reaches a shell.
    pub png: String,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
}

/// The controller's shell's receiver of the sharer's cursor.
pub type ScreenCursorSink = Arc<dyn Fn(&ScreenCursorDelivery) + Send + Sync>;

#[derive(Default)]
pub(crate) struct ScreenCursorSinkSlot(RwLock<Option<ScreenCursorSink>>);

impl ScreenCursorSinkSlot {
    fn set(&self, sink: Option<ScreenCursorSink>) {
        if let Ok(mut slot) = self.0.write() {
            *slot = sink;
        }
    }

    pub(crate) fn deliver(&self, delivery: &ScreenCursorDelivery) {
        if let Some(sink) = self.0.read().ok().and_then(|slot| slot.clone()) {
            sink(delivery);
        }
    }
}

/// Cursor shapes kept per call on either side; past this the sharer starts its list afresh (new
/// numbers) and the controller forgets its oldest.
const CURSOR_SHAPES_MAX: usize = 64;
/// The sharer moves the cursor if a position lands farther than this (0..65535 units, ~1 %) from our
/// last pointer, and our pointer has rested at least `OWN_REST_MS`.
const OWNER_MOVE_DISTANCE: u16 = 655;
const OWN_REST_MS: i64 = 300;

/// Our side of the cursor in a 1:1 call with screen control.
#[derive(Default)]
struct CursorState {
    // Sharer.
    /// Shapes sent in this call: pixel hash → number.
    sent_shapes: HashMap<u64, u32>,
    last_shape_id: u32,
    shape_now: u32,
    tx_counter: u64,
    // Controller.
    got_shapes: HashMap<u32, ScreenCursorShape>,
    rx_counter: u64,
    rx_last: Option<(u16, u16, bool)>,
    shape_handed: u32,
    owner_moving: bool,
    /// Where our pointer last went (as sent to the sharer) and when it changed.
    own_pointer: Option<(u16, u16)>,
    own_pointer_ms: i64,
}

impl CursorState {
    /// Controller: a position arrived; whose hand moved it.
    fn note_position(&mut self, position: &ScreenCursorPosition, now_ms: i64) {
        let here = (position.x, position.y, position.inside);
        let moved = self.rx_last != Some(here);
        self.rx_last = Some(here);
        let far = self.own_pointer.is_none_or(|(x, y)| {
            x.abs_diff(position.x) > OWNER_MOVE_DISTANCE || y.abs_diff(position.y) > OWNER_MOVE_DISTANCE
        });
        let rested = now_ms - self.own_pointer_ms >= OWN_REST_MS;
        if moved && far && rested {
            self.owner_moving = true;
        }
    }

    /// Controller: our pointer went to `pointer` — the cursor is ours again.
    fn note_own_pointer(&mut self, pointer: (u16, u16), now_ms: i64) {
        if self.own_pointer != Some(pointer) {
            self.own_pointer = Some(pointer);
            self.own_pointer_ms = now_ms;
            self.owner_moving = false;
        }
    }
}

// --- identity, sign / open ----------------------------------------------------

/// Our account Ed25519 key per profile (seed, public). Cached: a viewer signs a batch every
/// 16–100 ms and a sharer verifies at the same rate, and neither may touch storage for it.
static IDENTITY: OnceLock<Mutex<HashMap<String, ([u8; 32], [u8; 32])>>> = OnceLock::new();

fn identity_cache() -> &'static Mutex<HashMap<String, ([u8; 32], [u8; 32])>> {
    IDENTITY.get_or_init(Default::default)
}

pub(crate) fn local_signing_identity(storage: &Storage) -> OmniResult<([u8; 32], [u8; 32])> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    if let Some(cached) = identity_cache().lock().ok().and_then(|cache| cache.get(&db_path).copied()) {
        return Ok(cached);
    }
    let account = storage
        .get_local_account()?
        .ok_or_else(|| OmniError::Internal("no local account".into()))?;
    let identity = storage
        .get_local_identity_key(&account.descriptor.account_id)?
        .ok_or_else(|| OmniError::Internal("no identity key".into()))?;
    let seed = omni_crypto::mesh_identity_signing_key_bytes(&identity)?;
    let public = identity.signing_public_key.0;
    if let Ok(mut cache) = identity_cache().lock() {
        cache.insert(db_path, (seed, public));
    }
    Ok((seed, public))
}

/// Our signing identity (seed, public), if a grant, a send or a published passport already loaded
/// it — for paths without storage, like the group passport that rides our media.
pub(crate) fn cached_signing_identity(db_path: &str) -> Option<([u8; 32], [u8; 32])> {
    identity_cache().lock().ok().and_then(|cache| cache.get(db_path).copied())
}

/// Our public identity key, if a grant or a send already loaded it. The receive path uses this: it
/// has no storage, and a sharer always loaded it when granting.
pub(crate) fn cached_public_identity(db_path: &str) -> Option<[u8; 32]> {
    identity_cache().lock().ok().and_then(|cache| cache.get(db_path).map(|(_, public)| *public))
}

/// `body ‖ signature` of a batch for `sharer_pub` in `call_id`.
pub(crate) fn sign_batch(
    seed: &[u8; 32],
    call_id: &str,
    sharer_pub: &[u8; 32],
    batch: &ScreenControlBatch,
) -> OmniResult<Vec<u8>> {
    let body = batch
        .encode_body()
        .ok_or_else(|| OmniError::InvalidInput("too many screen-control events in one batch".into()))?;
    let signature = SigningKey::from_bytes(seed).sign(&screen_control_signed_bytes(call_id, sharer_pub, &body));
    Ok([body, signature.to_bytes().to_vec()].concat())
}

/// The batch inside `signed`, if `viewer_pub` signed it for us (`sharer_pub`) in `call_id`.
pub(crate) fn open_batch(
    viewer_pub: &[u8; 32],
    call_id: &str,
    sharer_pub: &[u8; 32],
    signed: &[u8],
) -> Option<ScreenControlBatch> {
    let (body, signature) = split_screen_control_signature(signed)?;
    VerifyingKey::from_bytes(viewer_pub)
        .ok()?
        .verify_strict(&screen_control_signed_bytes(call_id, sharer_pub, body), &Signature::from_bytes(&signature))
        .ok()?;
    ScreenControlBatch::decode_body(body)
}

pub(crate) fn decode_identity(member_pub: &str) -> Option<[u8; 32]> {
    B64.decode(member_pub).ok()?.try_into().ok()
}

pub(crate) fn encode_identity(public: &[u8; 32]) -> String {
    B64.encode(public)
}

// --- 1:1 ----------------------------------------------------------------------

/// Screen control in the current 1:1 call, either direction.
struct OneToOne {
    call_id: String,
    dialog_key: String,
    peer_pub: [u8; 32],
    /// We share and let the peer control.
    i_grant: bool,
    rx: ScreenControlReceiver,
    /// The peer shares and lets us control.
    peer_grants_me: bool,
    /// We took that up: our input went to its screen. Its grant alone is its own word, and shared our
    /// clipboard with it unasked.
    i_control: bool,
    /// What the peer last said about its side (locked, its owner's hand on the mouse).
    peer_state: Option<omni_types::ScreenControlSharerState>,
    outbox: ScreenControlOutbox,
    /// What our input to the peer did since the last `screen-control/out` line.
    sent: InputTrace,
    /// What the peer's input to us did since the last `screen-control/in` line.
    got: InputTrace,
    cursor: CursorState,
}

/// How often the input counters reach the trace while input flows.
const INPUT_TRACE_EVERY_MS: i64 = 2_000;
/// A pause longer than this is the viewer not controlling (keep-alives come every 100 ms while it
/// does), not a hole: the next batch starts a fresh measurement instead of reporting it as a gap.
const INPUT_IDLE_MS: i64 = 10_000;

/// Input counters between two trace lines. A controller that sees the pointer freeze needs to know
/// on which side the batches stopped: never sent, failed to send, lost on the way (missing
/// counters on arrival) or arrived and were thrown away. The batches themselves carry 250 ms of
/// redundancy, so a freeze means a hole of at least that long — `max_gap_ms` shows how long.
#[derive(Debug, Default)]
struct InputTrace {
    since_ms: i64,
    last_ms: i64,
    batches: u64,
    failed: u64,
    max_gap_ms: i64,
    /// Arrivals: batches the counter says were sent and never came.
    missing: u64,
    /// Arrivals: older than the last accepted one (reordered or replayed).
    stale: u64,
    /// Arrivals: events lost beyond the redundancy window (the shell released keys and buttons).
    released: u64,
    /// Arrivals: refused before the shell (not granted, bad signature).
    refused: u64,
    last_counter: Option<u64>,
    last_error: Option<String>,
}

impl InputTrace {
    /// Count one batch at `now_ms`; the gap is measured from the previous one.
    fn note(&mut self, now_ms: i64) {
        if self.last_ms > 0 && now_ms - self.last_ms <= INPUT_IDLE_MS {
            self.max_gap_ms = self.max_gap_ms.max(now_ms - self.last_ms);
        }
        if self.since_ms == 0 {
            self.since_ms = now_ms;
        }
        self.last_ms = now_ms;
        self.batches += 1;
    }

    /// Arrival counter: how many batches were skipped since the last one seen.
    fn note_counter(&mut self, counter: u64) {
        if let Some(last) = self.last_counter {
            if counter > last + 1 {
                self.missing += counter - last - 1;
            }
        }
        if self.last_counter.is_none_or(|last| counter > last) {
            self.last_counter = Some(counter);
        }
    }

    /// The line to trace if it is due, and the counters started afresh (the gap keeps its anchor).
    fn take_due(&mut self, now_ms: i64) -> Option<String> {
        if self.since_ms == 0 || now_ms - self.since_ms < INPUT_TRACE_EVERY_MS {
            return None;
        }
        let line = format!(
            "batches={} failed={} missing={} stale={} released={} refused={} max_gap_ms={} window_ms={}{}",
            self.batches,
            self.failed,
            self.missing,
            self.stale,
            self.released,
            self.refused,
            self.max_gap_ms,
            now_ms - self.since_ms,
            self.last_error.as_deref().map(|error| format!(" error=\"{error}\"")).unwrap_or_default(),
        );
        *self = InputTrace { last_ms: self.last_ms, last_counter: self.last_counter, ..InputTrace::default() };
        Some(line)
    }
}

static ONE_TO_ONE: OnceLock<Mutex<HashMap<String, OneToOne>>> = OnceLock::new();

fn one_to_one() -> &'static Mutex<HashMap<String, OneToOne>> {
    ONE_TO_ONE.get_or_init(Default::default)
}

/// Run `f` on this call's state, starting fresh if the stored state belongs to another call.
fn with_call_state<R>(
    db_path: &str,
    call_id: &str,
    dialog_key: &str,
    peer_pub: [u8; 32],
    f: impl FnOnce(&mut OneToOne) -> R,
) -> OmniResult<R> {
    let mut states = one_to_one()
        .lock()
        .map_err(|_| OmniError::Internal("screen control registry poisoned".into()))?;
    let state = states.entry(db_path.to_string()).or_insert_with(|| fresh(call_id, dialog_key, peer_pub));
    if state.call_id != call_id {
        *state = fresh(call_id, dialog_key, peer_pub);
    }
    Ok(f(state))
}

fn fresh(call_id: &str, dialog_key: &str, peer_pub: [u8; 32]) -> OneToOne {
    OneToOne {
        call_id: call_id.to_string(),
        dialog_key: dialog_key.to_string(),
        peer_pub,
        i_grant: false,
        rx: ScreenControlReceiver::default(),
        peer_grants_me: false,
        i_control: false,
        peer_state: None,
        outbox: ScreenControlOutbox::default(),
        sent: InputTrace::default(),
        got: InputTrace::default(),
        cursor: CursorState::default(),
    }
}

/// Count one batch of our input handed to the mesh (or refused by it) and trace the counters when due.
fn note_input_sent(db_path: &str, dialog_key: &str, call_id: &str, error: Option<&OmniError>) {
    let now_ms = current_unix_ms();
    let line = {
        let Ok(mut states) = one_to_one().lock() else { return };
        let Some(state) = states.get_mut(db_path).filter(|state| state.call_id == call_id) else { return };
        state.sent.note(now_ms);
        if let Some(error) = error {
            state.sent.failed += 1;
            state.sent.last_error = Some(error.to_string());
        }
        state.sent.take_due(now_ms)
    };
    if let Some(line) = line {
        omni_app_trace_log("screen-control/out", &format!("dialog={dialog_key} {line}"));
    }
}

pub(crate) fn clear_screen_control_for_profile(db_path: &str) {
    if let Ok(mut states) = one_to_one().lock() {
        states.remove(db_path);
    }
    if let Ok(mut cache) = identity_cache().lock() {
        cache.remove(db_path);
    }
}

/// The current 1:1 call's id + dialog, if it is live (control means nothing outside one).
fn live_call(db_path: &str) -> Option<(String, String)> {
    crate::current_call_runtime(db_path)
        .ok()
        .flatten()
        .filter(|runtime| runtime.summary.state == CallState::Active)
        .map(|runtime| (runtime.summary.call_id, runtime.summary.dialog_key))
}

/// The current 1:1 call's id while our person lets the peer control or controls it — the span in which
/// the clipboard is shared (docs/decisions/remote-control-v2.md §3).
pub(crate) fn live_call_with_control(db_path: &str) -> Option<String> {
    let (call_id, _) = live_call(db_path)?;
    let asked = we_asked_to_control(db_path);
    let granted = one_to_one()
        .lock()
        .ok()?
        .get(db_path)
        .is_some_and(|state| state.call_id == call_id && (state.i_grant || state.peer_grants_me && (state.i_control || asked)));
    granted.then_some(call_id)
}

/// The current call is a remote-control session we asked for: asking was the act of controlling.
fn we_asked_to_control(db_path: &str) -> bool {
    crate::current_call_runtime(db_path)
        .ok()
        .flatten()
        .and_then(|runtime| runtime.summary.remote_control)
        .is_some_and(|session| session.role == omni_types::RemoteControlRole::Controller)
}

/// Whether we let the peer of the current call control our screen.
pub(crate) fn peer_may_control_us(db_path: &str, call_id: &str) -> bool {
    one_to_one().lock().is_ok_and(|states| states.get(db_path).is_some_and(|state| state.call_id == call_id && state.i_grant))
}

/// The peer's identity key for the current call, from its secure session.
fn current_peer_identity(storage: &Storage) -> OmniResult<(String, String, [u8; 32])> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    let runtime = crate::current_call_runtime(&db_path)?
        .filter(|runtime| runtime.summary.state == CallState::Active)
        .ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
    let session = storage
        .get_session_record(&omni_crypto::SessionAddress {
            remote_account_id: runtime.remote_account_id.clone(),
            remote_device_id: runtime.remote_device_id.clone(),
        })?
        .ok_or_else(|| OmniError::InvalidInput("no secure session for the active call".into()))?;
    Ok((runtime.summary.call_id, runtime.summary.dialog_key, session.remote_identity_signing_key.0))
}

/// The peer granted or withdrew control of THEIR screen (inbound `CallScreenControlV1`).
pub(crate) fn handle_incoming_call_screen_control(
    storage: &Storage,
    control: &CallScreenControlV1,
    from: &omni_crypto::SessionAddress,
) -> OmniResult<()> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    let Ok((call_id, dialog_key, peer_pub)) = current_peer_identity(storage) else {
        return Ok(()); // no live call: nothing to control
    };
    // Only the call's peer grants or withdraws control on it, not any contact naming its id.
    if call_id != control.call_id || !crate::current_call_event_is_from_its_peer(&db_path, &call_id, from) {
        return Ok(());
    }
    // Warm the identity cache now: sending must not touch storage.
    local_signing_identity(storage)?;
    with_call_state(&db_path, &call_id, &dialog_key, peer_pub, |state| {
        state.peer_grants_me = control.granted;
        state.peer_state = if control.granted { control.sharer_state } else { None };
        if !control.granted {
            state.i_control = false;
            state.outbox = ScreenControlOutbox::default();
        }
    })
}

/// A 1:1 screen-control datagram from the peer of `dialog_key`. `false` if it was not one.
pub(crate) fn handle_incoming_screen_control_datagram(
    db_path: &str,
    dialog_key: &str,
    payload: &[u8],
    sink: &ScreenControlSinkSlot,
) -> bool {
    let Some(signed) = omni_protocol::parse_screen_control(payload) else {
        return false;
    };
    let Some((call_id, live_dialog)) = live_call(db_path) else {
        return true;
    };
    let Some(me) = cached_public_identity(db_path) else {
        return true;
    };
    let now_ms = current_unix_ms();
    let mut trace_line = None;
    let delivery = {
        let Ok(mut states) = one_to_one().lock() else { return true };
        let Some(state) = states.get_mut(db_path) else { return true };
        state.got.note(now_ms);
        let refused = !state.i_grant
            || state.call_id != call_id
            || state.dialog_key != dialog_key
            || live_dialog != dialog_key;
        let batch = if refused { None } else { open_batch(&state.peer_pub, &call_id, &me, signed) };
        let step = batch.as_ref().and_then(|batch| {
            state.got.note_counter(batch.counter);
            state.rx.accept(batch)
        });
        match (&batch, &step) {
            (None, _) => state.got.refused += 1,
            (Some(_), None) => state.got.stale += 1,
            (Some(_), Some(step)) if step.gap => state.got.released += 1,
            _ => {}
        }
        if let Some(line) = state.got.take_due(now_ms) {
            trace_line = Some(format!("dialog={dialog_key} {line}"));
        }
        // Not granted (any more), forged, or older than what the shell already has: dropped here.
        let Some(step) = step else {
            drop(states);
            if let Some(line) = trace_line {
                omni_app_trace_log("screen-control/in", &line);
            }
            return true;
        };
        ScreenControlDelivery {
            dialog_key: dialog_key.to_string(),
            viewer: encode_identity(&state.peer_pub),
            pointer: step.pointer,
            events: step.events,
            release: step.gap,
        }
    };
    if let Some(line) = trace_line {
        omni_app_trace_log("screen-control/in", &line);
    }
    sink.deliver(&delivery);
    true
}

/// The peer's cursor shape (inbound `CallCursorShapeV1`): kept for the positions that name it. Kept
/// even if the peer's grant has not reached us yet — the first shape follows the grant at once, and
/// a lost one would leave the controller with the arrow until the shape changes; positions, not
/// shapes, are what a grant lets through. The PNG is decoded here once, by our own decoder, before
/// any shell's decoder sees it.
pub(crate) fn handle_incoming_call_cursor_shape(
    storage: &Storage,
    shape: &CallCursorShapeV1,
    from: &omni_crypto::SessionAddress,
) -> OmniResult<()> {
    let db_path = storage.db_path().to_string_lossy().to_string();
    let Ok((call_id, dialog_key, peer_pub)) = current_peer_identity(storage) else {
        return Ok(()); // no live call
    };
    if call_id != shape.call_id || !crate::current_call_event_is_from_its_peer(&db_path, &call_id, from) {
        return Ok(());
    }
    if !cursor_png_is_sound(&shape.png) {
        omni_app_trace_log("screen-control/cursor", &format!("shape {} refused: not a cursor picture", shape.shape_id));
        return Ok(());
    }
    with_call_state(&db_path, &call_id, &dialog_key, peer_pub, |state| {
        let shapes = &mut state.cursor.got_shapes;
        if shapes.len() >= CURSOR_SHAPES_MAX && !shapes.contains_key(&shape.shape_id) {
            if let Some(oldest) = shapes.keys().min().copied() {
                shapes.remove(&oldest);
            }
        }
        shapes.insert(
            shape.shape_id,
            ScreenCursorShape { png: shape.png.clone(), hotspot_x: shape.hotspot_x, hotspot_y: shape.hotspot_y },
        );
    })
}

/// A PNG of cursor size (base64) that our own decoder opens whole.
fn cursor_png_is_sound(png_b64: &str) -> bool {
    B64.decode(png_b64).is_ok_and(|png| {
        png.len() <= omni_types::CALL_CURSOR_PNG_MAX_BYTES && omni_storage::cursor_picture::cursor_png_is_sound(&png)
    })
}

/// A 1:1 cursor datagram from the peer of `dialog_key`. `false` if it was not one.
pub(crate) fn handle_incoming_cursor_datagram(
    db_path: &str,
    dialog_key: &str,
    payload: &[u8],
    sink: &ScreenCursorSinkSlot,
) -> bool {
    if !ScreenCursorPosition::is_cursor_datagram(payload) {
        return false;
    }
    let Some(position) = ScreenCursorPosition::parse(payload) else {
        return true;
    };
    let Some((call_id, live_dialog)) = live_call(db_path) else {
        return true;
    };
    let delivery = {
        let Ok(mut states) = one_to_one().lock() else { return true };
        let Some(state) = states.get_mut(db_path) else { return true };
        if !state.peer_grants_me || state.call_id != call_id || state.dialog_key != dialog_key || live_dialog != dialog_key {
            return true;
        }
        let cursor = &mut state.cursor;
        if position.counter <= cursor.rx_counter {
            return true; // older than what the shell already has
        }
        cursor.rx_counter = position.counter;
        cursor.note_position(&position, current_unix_ms());
        let shape = (position.shape_id != cursor.shape_handed)
            .then(|| cursor.got_shapes.get(&position.shape_id).cloned())
            .flatten();
        if shape.is_some() {
            cursor.shape_handed = position.shape_id;
        }
        ScreenCursorDelivery {
            dialog_key: dialog_key.to_string(),
            shape_id: cursor.shape_handed,
            x: position.x,
            y: position.y,
            inside: position.inside,
            owner_moved: cursor.owner_moving,
            shape,
        }
    };
    sink.deliver(&delivery);
    true
}

/// Screen control in the current 1:1 call: (we let the peer control, the peer lets us).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct CallScreenControlState {
    pub i_grant: bool,
    pub peer_grants_me: bool,
    /// We control the peer's screen, or did since it let us: the clipboard is shared.
    pub i_control: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_state: Option<omni_types::ScreenControlSharerState>,
}

impl OmniApp {
    /// Install (or with `None` remove) the shell's injector.
    pub fn set_screen_control_sink(&self, sink: Option<ScreenControlSink>) {
        self.screen_control_sink.set(sink);
    }

    /// Install (or with `None` remove) the controller's receiver of the sharer's cursor.
    pub fn set_screen_cursor_sink(&self, sink: Option<ScreenCursorSink>) {
        self.screen_cursor_sink.set(sink);
    }

    /// Sharer, while we let the peer control our screen in the current 1:1 call: the cursor's shape
    /// changed (`bgra` packed rows with alpha). A shape already sent in this call is only named again.
    pub fn send_call_cursor_shape(&self, bgra: &[u8], width: u32, height: u32, hotspot: (u16, u16)) -> OmniResult<()> {
        // Size and pixels checked before anything is counted as sent.
        let png = omni_storage::cursor_picture::encode_cursor_png(bgra, width, height)?;
        if png.len() > omni_types::CALL_CURSOR_PNG_MAX_BYTES {
            return Err(OmniError::InvalidInput("the cursor picture is too large to send".into()));
        }
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (call_id, dialog_key) =
            live_call(&db_path).ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        let hash = {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            (width, height, hotspot, bgra).hash(&mut hasher);
            hasher.finish()
        };
        let shape_id = {
            let mut states = one_to_one()
                .lock()
                .map_err(|_| OmniError::Internal("screen control registry poisoned".into()))?;
            let state = states
                .get_mut(&db_path)
                .filter(|state| state.call_id == call_id && state.i_grant)
                .ok_or_else(|| OmniError::InvalidInput("we do not let the peer control our screen".into()))?;
            if let Some(&known) = state.cursor.sent_shapes.get(&hash) {
                state.cursor.shape_now = known;
                return Ok(());
            }
            if state.cursor.sent_shapes.len() >= CURSOR_SHAPES_MAX {
                state.cursor.sent_shapes.clear(); // the peer forgets its oldest the same way
            }
            state.cursor.last_shape_id += 1;
            state.cursor.last_shape_id
        };
        {
            let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
            let runtime = crate::current_call_runtime(&db_path)?
                .ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
            crate::send_call_event_for_session_address(
                &self.storage,
                &self.transport,
                &dialog_key,
                &omni_crypto::SessionAddress {
                    remote_account_id: runtime.remote_account_id,
                    remote_device_id: runtime.remote_device_id,
                },
                &omni_types::LogicalEventEnvelopeV1::call_cursor_shape(CallCursorShapeV1 {
                    call_id: call_id.clone(),
                    shape_id,
                    sent_at_unix_ms: current_unix_ms(),
                    png: B64.encode(&png),
                    hotspot_x: hotspot.0,
                    hotspot_y: hotspot.1,
                }),
                omni_messaging::SecurityPayloadKind::CallCursorShape,
            )?;
        }
        if let Ok(mut states) = one_to_one().lock() {
            if let Some(state) = states.get_mut(&db_path).filter(|state| state.call_id == call_id) {
                state.cursor.sent_shapes.insert(hash, shape_id);
                state.cursor.shape_now = shape_id;
            }
        }
        Ok(())
    }

    /// Sharer, while we let the peer control our screen in the current 1:1 call: where the cursor is,
    /// 0..=65535 across the shared monitor. Unreliable: the next one comes within 500 ms.
    pub fn send_call_cursor_position(&self, x: u16, y: u16, inside: bool) -> OmniResult<()> {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (call_id, dialog_key) =
            live_call(&db_path).ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        let wire = {
            let mut states = one_to_one()
                .lock()
                .map_err(|_| OmniError::Internal("screen control registry poisoned".into()))?;
            let state = states
                .get_mut(&db_path)
                .filter(|state| state.call_id == call_id && state.i_grant)
                .ok_or_else(|| OmniError::InvalidInput("we do not let the peer control our screen".into()))?;
            state.cursor.tx_counter += 1;
            ScreenCursorPosition { counter: state.cursor.tx_counter, shape_id: state.cursor.shape_now, x, y, inside }.encode()
        };
        let (Some(node), Some(mesh)) = (self.mesh_node_for_dialog(&dialog_key)?, self.mesh_runtime()) else {
            return Err(OmniError::Transport(format!("no mesh link for the cursor in '{dialog_key}'")));
        };
        let sealed = crate::seal_direct_call_datagram(&db_path, &dialog_key, &wire)?;
        mesh.send_media(node, &sealed)
            .map_err(|error| OmniError::Transport(format!("cursor send failed: {error}")))
    }

    /// Let the peer of the current 1:1 call control the screen we share, or stop letting them. The
    /// shell offers this only while a whole monitor is shared, and withdraws it when sharing stops.
    pub fn set_call_screen_control(&self, call_id: &str, granted: bool) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("set_call_screen_control")?;
        let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (live_call_id, dialog_key, peer_pub) = current_peer_identity(&self.storage)?;
        if live_call_id != call_id {
            return Err(OmniError::InvalidInput("requested call does not match the current call".into()));
        }
        local_signing_identity(&self.storage)?;
        let withdrawn = with_call_state(&db_path, call_id, &dialog_key, peer_pub, |state| {
            let withdrawn = state.i_grant && !granted;
            state.i_grant = granted;
            state.rx = ScreenControlReceiver::default();
            withdrawn
        })?;
        if withdrawn {
            self.screen_control_sink.release(&dialog_key, &encode_identity(&peer_pub));
        }
        let runtime = crate::current_call_runtime(&db_path)?
            .ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        crate::send_call_event_for_session_address(
            &self.storage,
            &self.transport,
            &dialog_key,
            &omni_crypto::SessionAddress {
                remote_account_id: runtime.remote_account_id,
                remote_device_id: runtime.remote_device_id,
            },
            &omni_types::LogicalEventEnvelopeV1::call_screen_control(call_id, granted, current_unix_ms()),
            omni_messaging::SecurityPayloadKind::CallScreenControl,
        )?;
        Ok(())
    }

    /// While we grant control, tell the controller what stands in the way of its input (locked,
    /// our own hand on the mouse) or that it is clear again. Leaves the grant and the replay window
    /// untouched — a state report must never reopen old batches.
    pub fn report_call_screen_control_state(
        &self,
        call_id: &str,
        sharer_state: omni_types::ScreenControlSharerState,
    ) -> OmniResult<()> {
        let _ = self.ensure_runtime_profile_active("report_call_screen_control_state")?;
        let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (live_call_id, dialog_key, _) = current_peer_identity(&self.storage)?;
        if live_call_id != call_id {
            return Err(OmniError::InvalidInput("requested call does not match the current call".into()));
        }
        let granting = one_to_one()
            .lock()
            .ok()
            .and_then(|states| states.get(&db_path).map(|state| state.call_id == call_id && state.i_grant))
            .unwrap_or(false);
        if !granting {
            return Ok(()); // nothing granted: the controller has no input to wait on
        }
        let runtime = crate::current_call_runtime(&db_path)?
            .ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        let mut event = omni_types::LogicalEventEnvelopeV1::call_screen_control(call_id, true, current_unix_ms());
        if let omni_types::LogicalEventPayloadV1::CallScreenControl(control) = &mut event.payload {
            control.sharer_state = Some(sharer_state);
        }
        crate::send_call_event_for_session_address(
            &self.storage,
            &self.transport,
            &dialog_key,
            &omni_crypto::SessionAddress {
                remote_account_id: runtime.remote_account_id,
                remote_device_id: runtime.remote_device_id,
            },
            &event,
            omni_messaging::SecurityPayloadKind::CallScreenControl,
        )?;
        Ok(())
    }

    pub fn call_screen_control_state(&self) -> CallScreenControlState {
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let Some((call_id, _)) = live_call(&db_path) else {
            return CallScreenControlState::default();
        };
        let asked = we_asked_to_control(&db_path);
        one_to_one()
            .lock()
            .ok()
            .and_then(|states| {
                states.get(&db_path).filter(|state| state.call_id == call_id).map(|state| CallScreenControlState {
                    i_grant: state.i_grant,
                    peer_grants_me: state.peer_grants_me,
                    i_control: state.peer_grants_me && (state.i_control || asked),
                    peer_state: state.peer_state,
                })
            })
            .unwrap_or_default()
    }

    /// Send our input to the sharer we control: the peer of a 1:1 dialog, or `sharer` (a member_pub)
    /// in a `group:<id>` call. Called by the shell for every input and as a keep-alive.
    pub fn send_screen_control(
        &self,
        dialog_key: &str,
        sharer: Option<&str>,
        pointer: Option<(u16, u16)>,
        events: &[ScreenInputEvent],
    ) -> OmniResult<()> {
        if let Some(group_id) = crate::group_id_from_dialog_key(dialog_key) {
            let sharer = sharer.ok_or_else(|| OmniError::InvalidInput("group screen control needs the sharer".into()))?;
            return self.send_group_screen_control(group_id, sharer, pointer, events);
        }
        let db_path = self.storage.db_path().to_string_lossy().to_string();
        let (seed, _) = local_signing_identity(&self.storage)?;
        let (call_id, live_dialog) =
            live_call(&db_path).ok_or_else(|| OmniError::InvalidInput("there is no active call".into()))?;
        if live_dialog != dialog_key {
            return Err(OmniError::InvalidInput("the dialog is not the current call".into()));
        }
        let took_control;
        let wire = {
            let mut states = one_to_one()
                .lock()
                .map_err(|_| OmniError::Internal("screen control registry poisoned".into()))?;
            let state = states
                .get_mut(&db_path)
                .filter(|state| state.call_id == call_id && state.peer_grants_me)
                .ok_or_else(|| OmniError::InvalidInput("the peer has not granted screen control".into()))?;
            took_control = !std::mem::replace(&mut state.i_control, true);
            let now_ms = current_unix_ms();
            if let Some(pointer) = pointer {
                state.cursor.note_own_pointer(pointer, now_ms);
            }
            let batch = state.outbox.batch(now_ms, pointer, events);
            wrap_screen_control(&sign_batch(&seed, &call_id, &state.peer_pub, &batch)?)
        };
        if took_control {
            crate::wake_shell_for_call_change(); // the clipboard is shared from now
        }
        let (Some(node), Some(mesh)) = (self.mesh_node_for_dialog(dialog_key)?, self.mesh_runtime()) else {
            return Err(OmniError::Transport(format!("no mesh link for screen control in '{dialog_key}'")));
        };
        // Sealed like the call's media: the signature proves who sent the input, the seal keeps the
        // keystrokes from anyone on the path.
        let sealed = crate::seal_direct_call_datagram(&db_path, dialog_key, &wire)?;
        let sent = mesh
            .send_input(node, &sealed)
            .map_err(|error| OmniError::Transport(format!("screen control send failed: {error}")));
        note_input_sent(&db_path, dialog_key, &call_id, sent.as_ref().err());
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_protocol::ScreenMouseButton;

    fn key(seed: u8) -> ([u8; 32], [u8; 32]) {
        let seed = [seed; 32];
        (seed, SigningKey::from_bytes(&seed).verifying_key().to_bytes())
    }

    fn batch(counter: u64) -> ScreenControlBatch {
        ScreenControlBatch {
            counter,
            pointer: Some((100, 200)),
            first_seq: 0,
            events: vec![ScreenInputEvent::Button { button: ScreenMouseButton::Left, down: true }],
        }
    }

    #[test]
    fn a_batch_opens_only_for_its_signer_call_and_sharer() {
        let (viewer_seed, viewer_pub) = key(1);
        let (_, sharer_pub) = key(2);
        let (_, other_pub) = key(3);
        let signed = sign_batch(&viewer_seed, "call-1", &sharer_pub, &batch(1)).unwrap();
        assert_eq!(open_batch(&viewer_pub, "call-1", &sharer_pub, &signed), Some(batch(1)));

        // Negative: another claimed signer, another call, another sharer, a flipped bit.
        assert_eq!(open_batch(&other_pub, "call-1", &sharer_pub, &signed), None, "forged as someone else");
        assert_eq!(open_batch(&viewer_pub, "call-2", &sharer_pub, &signed), None, "replayed into another call");
        assert_eq!(open_batch(&viewer_pub, "call-1", &other_pub, &signed), None, "replayed at another sharer");
        let mut tampered = signed.clone();
        tampered[9] ^= 1;
        assert_eq!(open_batch(&viewer_pub, "call-1", &sharer_pub, &tampered), None, "tampered body");
        assert_eq!(open_batch(&viewer_pub, "call-1", &sharer_pub, &signed[..10]), None, "truncated");
    }

    fn live_call(db_path: &str, call_id: &str, dialog_key: &str, state: CallState) {
        let now = current_unix_ms();
        crate::set_current_call_runtime(
            db_path,
            Some(crate::ActiveCallRuntime {
                summary: omni_types::CallSummary {
                    call_id: call_id.to_string(),
                    dialog_key: dialog_key.to_string(),
                    contact_id: None,
                    direction: omni_types::CallDirection::Outgoing,
                    state,
                    outcome: None,
                    decline_reason: None,
                    participants: Vec::new(),
                    local_mic_muted: false,
                    network_quality: None,
                    started_at_unix_ms: now,
                    ringing_started_at_unix_ms: None,
                    connected_at_unix_ms: Some(now),
                    ended_at_unix_ms: None,
                    reconnect_deadline_unix_ms: None,
                    updated_at_unix_ms: now,
                    remote_control: None,
                },
                remote_account_id: crate::AccountId("acct-peer".into()),
                remote_device_id: crate::DeviceId("dev-peer".into()),
                invite_expires_at_unix_ms: now,
                invited_devices: Vec::new(),
                media: Default::default(),
            }),
        )
        .unwrap();
    }

    /// We share and granted the peer of the live call: the peer's signed batch reaches the injector.
    /// Negative halves: a replay, the same batch on another dialog, a batch forged with another key,
    /// a withdrawn grant and a call that is not live — none of it reaches the injector.
    #[test]
    fn a_1to1_batch_reaches_the_injector_only_from_the_granted_peer_of_the_live_call() {
        let db_path = "test-db-screen-1to1";
        let (call_id, dialog) = ("call-sc", "dialog:instance:sc-peer");
        let (my_seed, my_pub) = key(1);
        let (peer_seed, peer_pub) = key(2);
        let (stranger_seed, _) = key(3);
        identity_cache().lock().unwrap().insert(db_path.to_string(), (my_seed, my_pub));
        live_call(db_path, call_id, dialog, CallState::Active);
        with_call_state(db_path, call_id, dialog, peer_pub, |state| state.i_grant = true).unwrap();
        let delivered = Arc::new(Mutex::new(Vec::<ScreenControlDelivery>::new()));
        let sink = ScreenControlSinkSlot::default();
        let got = Arc::clone(&delivered);
        sink.set(Some(Arc::new(move |d| got.lock().unwrap().push(d.clone()))));
        let datagram = |seed: &[u8; 32], counter: u64| wrap_screen_control(&sign_batch(seed, call_id, &my_pub, &batch(counter)).unwrap());

        assert!(handle_incoming_screen_control_datagram(db_path, dialog, &datagram(&peer_seed, 1), &sink));
        let first = delivered.lock().unwrap().clone();
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].viewer.clone(), first[0].pointer), (encode_identity(&peer_pub), Some((100, 200))));

        // Negative halves.
        assert!(handle_incoming_screen_control_datagram(db_path, dialog, &datagram(&peer_seed, 1), &sink), "replay");
        assert!(handle_incoming_screen_control_datagram(db_path, "dialog:instance:other", &datagram(&peer_seed, 2), &sink));
        assert!(handle_incoming_screen_control_datagram(db_path, dialog, &datagram(&stranger_seed, 3), &sink), "forged");
        assert_eq!(delivered.lock().unwrap().len(), 1, "replay, foreign dialog and forgery are refused");
        live_call(db_path, call_id, dialog, CallState::Reconnecting);
        assert!(handle_incoming_screen_control_datagram(db_path, dialog, &datagram(&peer_seed, 4), &sink));
        live_call(db_path, call_id, dialog, CallState::Active);
        with_call_state(db_path, call_id, dialog, peer_pub, |state| state.i_grant = false).unwrap();
        assert!(handle_incoming_screen_control_datagram(db_path, dialog, &datagram(&peer_seed, 5), &sink));
        assert_eq!(delivered.lock().unwrap().len(), 1, "no live call or no grant: nothing gets through");

        crate::set_current_call_runtime(db_path, None).unwrap();
        clear_screen_control_for_profile(db_path);
    }

    fn tiny_cursor_png() -> String {
        // 2×2: opaque black, transparent, white, half-transparent red (BGRA).
        let bgra = [0, 0, 0, 255, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 255, 128];
        B64.encode(omni_storage::cursor_picture::encode_cursor_png(&bgra, 2, 2).unwrap())
    }

    /// The peer lets us control its screen: its positions reach the cursor sink, its shape goes with
    /// the first position that names it and not again, an older position is dropped, and nothing
    /// arrives once the peer withdraws the grant.
    #[test]
    fn the_sharers_cursor_reaches_the_controller_only_while_it_may_control() {
        let db_path = "test-db-cursor-1to1";
        let (call_id, dialog) = ("call-cur", "dialog:instance:cur-peer");
        live_call(db_path, call_id, dialog, CallState::Active);
        with_call_state(db_path, call_id, dialog, key(2).1, |state| {
            state.peer_grants_me = true;
            state.cursor.got_shapes.insert(
                1,
                ScreenCursorShape { png: tiny_cursor_png(), hotspot_x: 0, hotspot_y: 0 },
            );
        })
        .unwrap();
        let got = Arc::new(Mutex::new(Vec::<ScreenCursorDelivery>::new()));
        let sink = ScreenCursorSinkSlot::default();
        let into = Arc::clone(&got);
        sink.set(Some(Arc::new(move |d| into.lock().unwrap().push(d.clone()))));
        let at = |counter: u64, x: u16| {
            ScreenCursorPosition { counter, shape_id: 1, x, y: 100, inside: true }.encode()
        };

        assert!(handle_incoming_cursor_datagram(db_path, dialog, &at(1, 10_000), &sink));
        assert!(handle_incoming_cursor_datagram(db_path, dialog, &at(2, 20_000), &sink));
        assert!(handle_incoming_cursor_datagram(db_path, dialog, &at(2, 30_000), &sink), "repeat");
        assert!(handle_incoming_cursor_datagram(db_path, dialog, &at(1, 40_000), &sink), "older");
        {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 2, "a repeated or older counter is dropped");
            assert!(got[0].shape.is_some(), "the shape goes with the first position that names it");
            assert_eq!((got[0].shape_id, got[0].x), (1, 10_000));
            assert!(got[1].shape.is_none(), "and not again");
            assert!(got[1].owner_moved, "we never moved our pointer: the sharer moves the cursor");
        }

        // Negative: RTP is not a cursor datagram; a grant withdrawn lets nothing through.
        assert!(!handle_incoming_cursor_datagram(db_path, dialog, &[0x80, 0x60, 0, 1], &sink));
        with_call_state(db_path, call_id, dialog, key(2).1, |state| state.peer_grants_me = false).unwrap();
        assert!(handle_incoming_cursor_datagram(db_path, dialog, &at(3, 50_000), &sink));
        assert_eq!(got.lock().unwrap().len(), 2, "no grant: no cursor");

        crate::set_current_call_runtime(db_path, None).unwrap();
        clear_screen_control_for_profile(db_path);
    }

    /// The peer letting us control its screen is its word, not ours: our clipboard is shared once our
    /// input went there, and no longer when the grant is gone. Files it drops on our screen need our
    /// grant.
    #[test]
    fn the_peers_grant_alone_does_not_share_our_clipboard() {
        let db_path = "test-db-clipboard-1to1";
        let (call_id, dialog) = ("call-clip", "dialog:instance:clip-peer");
        live_call(db_path, call_id, dialog, CallState::Active);
        with_call_state(db_path, call_id, dialog, key(2).1, |state| state.peer_grants_me = true).unwrap();
        assert_eq!(live_call_with_control(db_path), None, "nothing done by us");
        with_call_state(db_path, call_id, dialog, key(2).1, |state| state.i_control = true).unwrap();
        assert_eq!(live_call_with_control(db_path).as_deref(), Some(call_id), "we control its screen");
        assert!(!peer_may_control_us(db_path, call_id), "it may not drop files on ours");
        with_call_state(db_path, call_id, dialog, key(2).1, |state| state.peer_grants_me = false).unwrap();
        assert_eq!(live_call_with_control(db_path), None, "the grant is gone");
        with_call_state(db_path, call_id, dialog, key(2).1, |state| state.i_grant = true).unwrap();
        assert_eq!(live_call_with_control(db_path).as_deref(), Some(call_id), "we let it control ours");
        assert!(peer_may_control_us(db_path, call_id));

        crate::set_current_call_runtime(db_path, None).unwrap();
        clear_screen_control_for_profile(db_path);
    }

    /// Whose hand moves the cursor: positions that echo our own pointer, or come while our pointer
    /// is still moving, leave the cursor ours; a position far from ours after our pointer rested is
    /// the sharer's hand, until our pointer moves again.
    #[test]
    fn the_cursor_is_the_sharers_only_when_it_moves_away_from_our_resting_pointer() {
        let mut cursor = CursorState::default();
        let position = |x: u16| ScreenCursorPosition { counter: 0, shape_id: 1, x, y: 1000, inside: true };
        cursor.note_own_pointer((10_000, 1000), 1_000);
        cursor.note_position(&position(10_100), 1_050);
        assert!(!cursor.owner_moving, "the echo of our own pointer");
        cursor.note_position(&position(30_000), 1_100);
        assert!(!cursor.owner_moving, "our pointer moved 100 ms ago: still our hand");
        cursor.note_position(&position(31_000), 1_400);
        assert!(cursor.owner_moving, "far from our pointer, which rested 400 ms: the sharer's hand");
        cursor.note_position(&position(31_000), 1_500);
        assert!(cursor.owner_moving, "it stays theirs while it rests");
        cursor.note_own_pointer((12_000, 1000), 1_600);
        assert!(!cursor.owner_moving, "our pointer moved: ours again");
    }

    #[test]
    fn a_cursor_png_is_sound_only_at_cursor_size() {
        assert!(cursor_png_is_sound(&tiny_cursor_png()));
        // Negative: not base64, not a PNG, a picture larger than any cursor.
        assert!(!cursor_png_is_sound("not base64!"));
        assert!(!cursor_png_is_sound(&B64.encode(b"\x89PNG but not")));
        assert!(!cursor_png_is_sound(&B64.encode(vec![0_u8; omni_types::CALL_CURSOR_PNG_MAX_BYTES + 1])), "too long");
    }

    #[test]
    fn an_ungranted_or_foreign_1to1_datagram_never_reaches_the_shell() {
        // No live call at all (the registry is empty for this profile): consumed, not delivered.
        let delivered = Arc::new(Mutex::new(0));
        let sink = ScreenControlSinkSlot::default();
        let counter = Arc::clone(&delivered);
        sink.set(Some(Arc::new(move |_| *counter.lock().unwrap() += 1)));
        let (viewer_seed, _) = key(1);
        let signed = sign_batch(&viewer_seed, "call-1", &key(2).1, &batch(1)).unwrap();
        let datagram = wrap_screen_control(&signed);
        assert!(handle_incoming_screen_control_datagram("no-such-profile", "dlg", &datagram, &sink));
        assert_eq!(*delivered.lock().unwrap(), 0);
        // Negative half: RTP is not screen control and is left for the media engine.
        assert!(!handle_incoming_screen_control_datagram("no-such-profile", "dlg", &[0x80, 0x60, 0, 1], &sink));
    }
}
