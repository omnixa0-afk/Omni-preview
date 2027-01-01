//! The proxy through a contact's device — stage 2 of `docs/architecture/friend-exit-proxy.md`: who
//! may go out through this device, and the sessions that do.
//!
//! A session is set up over the two devices' secure 1:1 session: the asking device A sends an
//! [`ExitSessionRequestV1`] (a fresh session id and the fingerprint of its ephemeral tunnel
//! certificate) to ONE device C; C answers with an [`ExitSessionAnswerV1`]. C decides by its stored
//! grant for exactly that device of that account (`storage_exit_grants.rs`), asks its owner first in
//! the «ask» mode, and on yes opens its end of the tunnel inside the mesh link to A
//! (`omni_network::link_tunnel`) and names its own certificate. A then dials the inner QUIC connection
//! — mutual TLS that takes only the two named certificates — and starts the local proxy
//! (`app_exit_proxy::LocalProxy`) its applications use. The tunnel rides whatever path the mesh has
//! between A and C, relays included.
//!
//! C is the source of truth at every step: a revocation, a pause, a block or a change of the grant's
//! revision ends the session on the next tend (or at once from the UI); a dial in progress hands
//! nothing over after it (`ExitServing::standing`); an old request (past its expiry) or an answer from
//! another device opens nothing.
//!
//! One registry per profile ([`EXIT_SESSIONS`], by db path): the running mesh, A's one session, the
//! sessions C serves and the questions waiting for C's owner. Cleared in `stop_runtime_context`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::app_proxy_rules::GeoKind;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use omni_identity::{AccountId, ContactId, ContactRelationshipState, DeviceId};
use omni_mesh_runtime::{
    tunnel_quinn as quinn, AsyncBulkStream, BulkServiceRules, BulkStream, FriendExitAdmission, MeshLinkQuality, MeshNodeAddress, MeshRuntime,
    TunnelIdentity, TunnelSessionId,
};
use omni_storage::{ExitSettings, ExitWaySetting, Storage};
use omni_transport::TransportManager;
use omni_messaging::SecurityPayloadKind;
use omni_types::{ExitGrantMode, ExitSessionAnswerV1, ExitSessionOutcome, ExitSessionRequestV1, OmniError, OmniResult};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::watch;

use crate::app_exit_proxy::{live_policy, system_resolve, Admission, ExitRoute, ExitServing, ExitWay, LivePolicy, LocalProxy, LoopGuard};

/// How long a request stays answerable (a replay past it opens nothing).
const REQUEST_LIFETIME_MS: i64 = 60_000;
/// How long C's owner has to answer a question (design: 30 s).
const ASK_TIMEOUT_MS: i64 = 30_000;
/// How long A waits for an answer before it says there was none: the question's time and the path.
const ANSWER_WAIT_MS: i64 = ASK_TIMEOUT_MS + 15_000;
/// How long the inner connection lives without traffic; keep-alives go at a third of it, so an idle
/// session holds while the path does and ends this long after it breaks.
const TUNNEL_IDLE: Duration = Duration::from_secs(60);

/// How many proxy streams one session may hold at once: the inner tunnel's own QUIC bidi-stream
/// budget. A browser's concurrency fits; the next stream is answered `OverLimit`.
pub(crate) const EXIT_STREAM_LIMIT: usize = omni_mesh_runtime::TUNNEL_MAX_BIDI_STREAMS;
/// How long opening a hop-carried proxy stream (the `OEXS` service) may take: short, so a stalled
/// neighbour sends A over the inner tunnel quickly.
pub(crate) const EXIT_BULK_OPEN_TIMEOUT: Duration = Duration::from_secs(3);

/// The rules of the `OEXS` bulk service: no idle limit (the proxy session answers for its own
/// liveness), the proxy budget (128 per peer, 1024 in all), a short opening deadline and 10 s to see
/// the first request. The per-session cap of 64 is the service's own, answered in band as
/// `OverLimit`; the budget leaves room for that answer.
pub(crate) fn exit_bulk_rules() -> BulkServiceRules {
    BulkServiceRules::proxy(EXIT_BULK_OPEN_TIMEOUT)
}

// --- what the UI sees ------------------------------------------------------------------------------

/// A device one may go out through, or let out: another device of our own account or a device of an
/// approved, unblocked contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitDevice {
    pub account_id: AccountId,
    pub device_id: DeviceId,
    /// `None` for our own other device.
    pub contact_id: Option<ContactId>,
    /// The contact's name, or `None` for our own device.
    pub owner_name: Option<String>,
    pub device_label: String,
    /// We have a mesh link to it now.
    pub reachable: bool,
    /// Our grant to it (we let it out through us), if any.
    pub granted_mode: Option<ExitGrantMode>,
    /// What it told us of our exit through it: `None` — nothing granted (or not heard yet).
    pub offered_mode: Option<ExitGrantMode>,
}

/// Where A's session stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitClientState {
    /// The request is out; C has not answered (it may be asking its owner).
    Waiting,
    /// C accepted; the inner connection is being set up.
    Connecting,
    /// The local proxy carries applications' connections through C.
    Connected,
    /// C's owner said no, or did not answer in time.
    Declined,
    /// C gives this device no exit.
    NoGrant,
    /// C cannot serve now (paused, its way out not set up, its mesh down).
    Unavailable,
    /// No answer came.
    NoAnswer,
    /// The session was up and the path to C is gone (or C ended it).
    Lost,
    /// This side could not set the session up (no link, no secure session).
    Failed,
}

/// A's session, for the «Подключение» tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitClientView {
    pub account_id: AccountId,
    pub device_id: DeviceId,
    pub state: ExitClientState,
    /// While connected: where the local proxy (SOCKS5 and HTTP) listens.
    pub proxy_host: Option<String>,
    pub proxy_port: Option<u16>,
    /// Whether Omni carries the Windows system proxy through the local proxy when connected.
    pub system_proxy: bool,
    /// Whether Omni's web couriers (rendezvous over ntfy / Nostr) go out through the contact's line
    /// while connected. Off by default; the one exception to Omni's own traffic being direct.
    pub couriers_via_exit: bool,
    pub since_unix_ms: i64,
    /// Why it failed, in this side's words (`Failed` only).
    pub detail: Option<String>,
}

/// A session C serves, for «Мой выход».
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitServedView {
    pub session_id_hex: String,
    pub account_id: AccountId,
    pub device_id: DeviceId,
    pub started_at_unix_ms: i64,
    /// Inner streams (applications' connections) opened so far.
    pub streams: u64,
    /// How many of them came over the hop's bulk lane (A and C direct neighbours) instead of the
    /// inner tunnel.
    pub bulk_streams: u64,
}

/// A question waiting for C's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitAskView {
    pub session_id_hex: String,
    pub account_id: AccountId,
    pub device_id: DeviceId,
    /// Who asks, in the words of the devices list (`None` — our own device).
    pub owner_name: Option<String>,
    pub device_label: String,
    pub asked_at_unix_ms: i64,
    pub expires_at_unix_ms: i64,
}

/// Everything the «Прокси» section shows, from one read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitSnapshot {
    pub settings: ExitSettings,
    pub devices: Vec<ExitDevice>,
    pub client: Option<ExitClientView>,
    pub served: Vec<ExitServedView>,
    pub asks: Vec<ExitAskView>,
    /// The mesh runs (without it nothing connects or is served).
    pub mesh_running: bool,
    /// The proxy is on at all (Settings → «Для опытных»); off — nothing connects or is served.
    pub enabled: bool,
}

// --- the registry ----------------------------------------------------------------------------------

struct ClientSession {
    account: AccountId,
    device: DeviceId,
    dialog_key: String,
    peer: MeshNodeAddress,
    session_id: TunnelSessionId,
    identity: Arc<TunnelIdentity>,
    state: ExitClientState,
    since_unix_ms: i64,
    detail: Option<String>,
    /// Set once accepted: the inner endpoint and, when it is up, the connection and the proxy.
    endpoint: Option<quinn::Endpoint>,
    connection: Arc<Mutex<Option<quinn::Connection>>>,
    proxy: Option<LocalProxy>,
    /// Bound at the request (the kept port, or a free one when it is taken); served once accepted.
    listener: Option<std::net::TcpListener>,
    /// Fired when this session ends: its in-flight bulk streams stop with it.
    cancel: watch::Sender<bool>,
    /// Whether the web couriers go out through this session while it is connected (the user's
    /// opt-in, read when the session is set up and kept in step by `set_couriers_via_exit`).
    couriers_via_exit: bool,
}

struct ServedSession {
    account: AccountId,
    device: DeviceId,
    peer: MeshNodeAddress,
    revision: i64,
    /// What this session serves with, kept for bulk streams opened on the hop itself (the tunnel
    /// streams get it once, when the connection opens).
    serving: ExitServing,
    endpoint: quinn::Endpoint,
    started_at_unix_ms: i64,
    streams: Arc<AtomicU64>,
    /// How many of `streams` came over the hop's bulk lane rather than the inner tunnel.
    bulk_streams: Arc<AtomicU64>,
    /// How many hop-carried proxy streams are open now (the per-session cap).
    active_bulk_streams: Arc<AtomicU64>,
    /// Fired when this session ends: its in-flight bulk and tunnel streams stop with it.
    cancel: watch::Sender<bool>,
}

struct PendingAsk {
    account: AccountId,
    device: DeviceId,
    dialog_key: String,
    peer: MeshNodeAddress,
    request: ExitSessionRequestV1,
    asked_at_unix_ms: i64,
    owner_name: Option<String>,
    device_label: String,
}

#[derive(Default)]
struct ProfileExit {
    mesh: Weak<MeshRuntime>,
    client: Option<ClientSession>,
    served: HashMap<TunnelSessionId, ServedSession>,
    asks: HashMap<TunnelSessionId, PendingAsk>,
    /// The way this profile serves now, shared by every served session so `set_exit_settings` reaches
    /// their new streams.
    policy: Option<LivePolicy>,
    /// The port this profile's local proxy listens on now (0 — none), shared with every served
    /// session's loop guard so a port bound after a session opened is still caught.
    local_proxy_port: LoopGuard,
    /// Every stream the served sessions carry now, in one place: a way change cuts them here, also
    /// the streams of a session that is not in `served` yet.
    active: crate::app_exit_proxy::ActiveStreams,
    /// This device's local proxy rules, live (loaded on first use; `set_proxy_rules` replaces them and
    /// re-decides open connections).
    local_rules: Option<crate::app_exit_proxy::LocalRules>,
    /// geo lists being fetched now, and why the last fetch of a list failed.
    geo_loading: BTreeSet<(GeoKind, String)>,
    geo_failed: BTreeMap<(GeoKind, String), String>,
    /// Set by a finished fetch: the next tend recompiles the live rules with the new lists.
    geo_fetched: Arc<AtomicBool>,
    /// When the lists were last checked for age (a tend checks again after [`GEO_CHECK_EVERY_MS`]).
    geo_checked_at_unix_ms: i64,
}

/// How often a tend looks at the lists' age (a missing one is fetched at once on save).
const GEO_CHECK_EVERY_MS: i64 = 10 * 60 * 1000;

/// The stored rules (or the default list).
fn stored_rules(storage: &Storage) -> OmniResult<crate::ProxyRules> {
    Ok(storage.proxy_rules()?.unwrap_or_else(crate::app_proxy_rules::default_proxy_rules))
}

/// Compile `rules` with the geo lists that are here for the database at `db_path`.
fn compile_with_lists(rules: &crate::ProxyRules, db_path: &str) -> OmniResult<crate::app_proxy_rules::CompiledRules> {
    let named = crate::app_proxy_rules::geo_lists_named(rules);
    let lists = crate::app_proxy_lists::load_lists(&crate::app_proxy_lists::lists_dir(db_path)?, &named);
    crate::app_proxy_rules::compile_with(rules, &lists).map_err(rules_error)
}

/// Fetch the lists `rules` name that are missing or stale, on a thread of its own (one fetch per
/// profile at a time). A finished fetch sets `geo_fetched` so a tend puts the lists in force.
fn fetch_geo_lists(db_path: &str, rules: &crate::ProxyRules, profile: &mut ProfileExit, all: bool) {
    if !profile.geo_loading.is_empty() {
        return;
    }
    let Ok(dir) = crate::app_proxy_lists::lists_dir(db_path) else {
        return;
    };
    let named = crate::app_proxy_rules::geo_lists_named(rules);
    let wanted: Vec<(GeoKind, String)> = if all {
        named.into_iter().collect()
    } else {
        crate::app_proxy_lists::lists_to_fetch(&dir, &named, std::time::SystemTime::now(), crate::app_proxy_lists::LIST_MAX_AGE)
    };
    if wanted.is_empty() {
        return;
    }
    profile.geo_loading = wanted.iter().cloned().collect();
    let db_path = db_path.to_string();
    let fetched = Arc::clone(&profile.geo_fetched);
    let spawned = std::thread::Builder::new().name("omni-proxy-lists".into()).spawn(move || {
        for (kind, code) in wanted {
            let result = crate::app_proxy_lists::fetch_list(crate::app_proxy_lists::LISTS_BASE, &dir, kind, &code);
            crate::omni_app_trace_log(
                "exit/lists",
                &format!("{kind:?}:{code} {}", result.as_ref().map_or_else(|error| format!("failed: {error}"), |entries| format!("entries={entries}"))),
            );
            let mut registry = exit_sessions();
            if let Some(profile) = registry.get_mut(&db_path) {
                profile.geo_loading.remove(&(kind, code.clone()));
                match result {
                    Ok(_) => {
                        profile.geo_failed.remove(&(kind, code));
                    }
                    Err(error) => {
                        profile.geo_failed.insert((kind, code), error);
                    }
                }
            }
        }
        fetched.store(true, Ordering::SeqCst);
    });
    if spawned.is_err() {
        profile.geo_loading.clear();
    }
}

impl ProfileExit {
    fn mesh(&self) -> Option<Arc<MeshRuntime>> {
        self.mesh.upgrade()
    }
}

static EXIT_SESSIONS: OnceLock<Mutex<HashMap<String, ProfileExit>>> = OnceLock::new();

fn exit_sessions() -> MutexGuard<'static, HashMap<String, ProfileExit>> {
    EXIT_SESSIONS.get_or_init(Default::default).lock().unwrap_or_else(|poison| poison.into_inner())
}

fn db_key(storage: &Storage) -> String {
    storage.db_path().to_string_lossy().into_owned()
}

fn close_client(client: ClientSession, mesh: Option<&Arc<MeshRuntime>>) {
    let _ = client.cancel.send_replace(true);
    match (&client.endpoint, mesh) {
        (Some(endpoint), Some(mesh)) => mesh.end_tunnel(client.peer, client.session_id, endpoint.clone(), b"disconnected"),
        (Some(endpoint), None) => endpoint.close(0u32.into(), b"disconnected"),
        (None, Some(mesh)) => mesh.close_tunnel(client.peer, client.session_id),
        (None, None) => {}
    }
    // The proxy's listener is told to stop with it (Drop, which never blocks: this runs under the
    // sessions lock too). Whoever binds the kept port next closes it with `close_client_and_wait`.
}

/// [`close_client`], then wait (bounded) until the local proxy's listener is gone, so the kept port
/// can be bound again at once. Blocking: call it with no lock held, off the runtime's workers.
fn close_client_and_wait(mut client: ClientSession, mesh: Option<&Arc<MeshRuntime>>) {
    let proxy = client.proxy.take();
    close_client(client, mesh);
    if let Some(proxy) = proxy {
        proxy.close();
    }
}

fn end_served(session: ServedSession, session_id: TunnelSessionId, mesh: Option<&Arc<MeshRuntime>>, reason: &[u8]) {
    session.serving.standing.store(false, Ordering::SeqCst);
    let _ = session.cancel.send_replace(true);
    match mesh {
        Some(mesh) => mesh.end_tunnel(session.peer, session_id, session.endpoint, reason),
        None => session.endpoint.close(0u32.into(), reason),
    }
}

/// The profile stops: every session ends, the local proxy closes, the questions are dropped.
pub(crate) fn clear_exit_sessions_for_profile(db_path: &str) {
    let Some(profile) = exit_sessions().remove(db_path) else {
        return;
    };
    profile.local_proxy_port.store(0, Ordering::Relaxed);
    let mesh = profile.mesh();
    if let Some(client) = profile.client {
        close_client_and_wait(client, mesh.as_ref());
    }
    for (id, session) in profile.served {
        end_served(session, id, mesh.as_ref(), b"profile stopped");
    }
}

/// The local proxy's HTTP URL for the rendezvous helper's web couriers (`OMNI_RENDEZVOUS_PROXY`):
/// only when the user opted in (`couriers_via_exit`) AND A is connected through a device. Otherwise
/// `None` — the couriers go out directly, as everything else of Omni does.
#[cfg_attr(target_os = "android", allow(dead_code))] // the phone's courier takes no proxy
pub(crate) fn rendezvous_proxy_for(db_path: &str) -> Option<String> {
    let registry = exit_sessions();
    let client = registry.get(db_path)?.client.as_ref()?;
    (client.state == ExitClientState::Connected && client.couriers_via_exit)
        .then(|| client.proxy.as_ref().map(LocalProxy::http_proxy_url))?
}

/// Whether this profile's couriers currently follow its exit session (opted in, session present).
fn couriers_follow_exit(db_path: &str) -> bool {
    exit_sessions().get(db_path).and_then(|profile| profile.client.as_ref()).is_some_and(|client| client.couriers_via_exit)
}

// --- who stands --------------------------------------------------------------------------------------

/// The account on the other end of `dialog_key`, with `device` (the device of the secure session
/// that carried the request), if it is our own other device or a device of an approved, unblocked
/// contact. Anything else is given no exit and asked for none.
fn standing_device(storage: &Storage, dialog_key: &str, device: &DeviceId) -> OmniResult<Option<(AccountId, DeviceId)>> {
    let device = device.clone();
    if crate::app_groups::own_device_dialog(storage, dialog_key)? {
        let account = storage.get_local_account()?.map(|account| account.descriptor.account_id);
        return Ok(account.map(|account| (account, device)));
    }
    let Some(contact) = storage.resolve_contact_for_dialog(dialog_key)? else {
        return Ok(None);
    };
    if contact.is_blocked || contact.relationship_state != ContactRelationshipState::Approved {
        return Ok(None);
    }
    Ok(contact.remote_account_id.map(|account| (account, device)))
}

/// The devices one may go out through or let out: our own other devices, then the approved,
/// unblocked contacts' devices — each with its dialog.
fn candidate_devices(storage: &Storage) -> OmniResult<Vec<(ExitDevice, String)>> {
    let grants = storage.list_exit_grants()?;
    let granted = |account: &AccountId, device: &DeviceId| {
        grants
            .iter()
            .find(|grant| &grant.remote_account_id == account && &grant.remote_device_id == device)
            .map(|grant| grant.mode)
    };
    let offers = storage.list_exit_offers()?;
    let offered = |account: &AccountId, device: &DeviceId| {
        offers
            .iter()
            .find(|offer| &offer.remote_account_id == account && &offer.remote_device_id == device)
            .and_then(|offer| offer.mode)
    };
    let label = |account: &AccountId, device: &DeviceId| {
        device_name(storage, account, device).unwrap_or_else(|| "Устройство".to_string())
    };
    let mut devices = Vec::new();
    if let Some(own) = storage.get_local_account()?.map(|account| account.descriptor.account_id) {
        for (device, dialog_key) in storage.list_own_device_dialogs()? {
            devices.push((
                ExitDevice {
                    device_label: label(&own, &device),
                    granted_mode: granted(&own, &device),
                    offered_mode: offered(&own, &device),
                    account_id: own.clone(),
                    device_id: device,
                    contact_id: None,
                    owner_name: None,
                    reachable: false,
                },
                dialog_key,
            ));
        }
    }
    for contact in storage.list_contacts()? {
        if contact.is_blocked || contact.relationship_state != ContactRelationshipState::Approved {
            continue;
        }
        let Some(account) = contact.remote_account_id.clone() else {
            continue;
        };
        let name = contact.shown_name().unwrap_or(&contact.petname).to_string();
        for (device, dialog_key) in contact_devices(storage, &contact.contact_id, &account)? {
            devices.push((
                ExitDevice {
                    device_label: label(&account, &device),
                    granted_mode: granted(&account, &device),
                    offered_mode: offered(&account, &device),
                    account_id: account.clone(),
                    device_id: device,
                    contact_id: Some(contact.contact_id.clone()),
                    owner_name: Some(name.clone()),
                    reachable: false,
                },
                dialog_key,
            ));
        }
    }
    Ok(devices)
}

/// The contact's devices, each with its dialog.
pub(crate) fn contact_devices(
    storage: &Storage,
    contact_id: &ContactId,
    account: &AccountId,
) -> OmniResult<Vec<(DeviceId, String)>> {
    Ok(storage
        .list_contact_device_dialogs(contact_id)?
        .into_iter()
        .filter_map(|dialog| {
            // A dialog not tied to a device yet talks to the device of the session it uses.
            let device = dialog.remote_device_id.or_else(|| {
                storage
                    .get_session_for_dialog(account, &dialog.dialog_key)
                    .ok()
                    .flatten()
                    .map(|session| session.session_address.remote_device_id)
            })?;
            Some((device, dialog.dialog_key))
        })
        .collect())
}

/// What the device calls itself: ours by the account's list, a contact's by what it told of itself.
pub(crate) fn device_name(storage: &Storage, account: &AccountId, device: &DeviceId) -> Option<String> {
    storage
        .list_account_devices(account)
        .unwrap_or_default()
        .into_iter()
        .find(|record| &record.chain.device.device_id == device)
        .map(|record| record.device_label)
        .or_else(|| storage.get_remote_device_label(account, device).ok().flatten())
        .filter(|label| !label.trim().is_empty())
}

/// The mesh node of the device behind `dialog_key`: the signing key of our secure session with it.
pub(crate) fn dialog_node(storage: &Storage, account: &AccountId, dialog_key: &str) -> Option<MeshNodeAddress> {
    let session = storage.get_session_for_dialog(account, dialog_key).ok()??;
    omni_mesh_runtime::node_address_from_ed25519_pubkey(session.remote_identity_signing_key.0).ok()
}

// --- the tend ------------------------------------------------------------------------------------------

/// Bring the running mesh and the sessions in line with storage — at mesh start, on every tick and
/// right after a change from the UI. C's side: the advertised role and the consent set (the D1 windows
/// count only granted devices), and every session or question whose grant no longer stands ends.
/// A's side: a request nobody answered becomes «no answer».
pub(crate) fn tend_exit_sessions(storage: &Storage, mesh: &Arc<MeshRuntime>, db_path: &str) {
    let settings = storage.exit_settings().unwrap_or_default();
    let candidates = candidate_devices(storage).unwrap_or_default();
    let grants = storage.list_exit_grants().unwrap_or_default();
    // A granted device counts only while it stands (own, or an approved, unblocked contact's).
    let standing: Vec<(&omni_storage::ExitGrant, MeshNodeAddress)> = grants
        .iter()
        .filter_map(|grant| {
            let (_, dialog) = candidates
                .iter()
                .find(|(device, _)| device.account_id == grant.remote_account_id && device.device_id == grant.remote_device_id)?;
            Some((grant, dialog_node(storage, &grant.remote_account_id, dialog)?))
        })
        .collect();
    let enabled = storage.proxy_feature_enabled().unwrap_or(false);
    let serving = !settings.paused && enabled;
    mesh.set_exit_consents(if serving { standing.iter().map(|(_, node)| *node).collect() } else { HashSet::new() });
    mesh.set_friend_exit_advertised(serving && !standing.is_empty());
    mesh.set_friend_exit_rate_limit(settings.limit_mbit.map(limit_mbit_per_second));

    let now = crate::current_unix_ms();
    let mut registry = exit_sessions();
    let profile = registry.entry(db_path.to_string()).or_default();
    if !std::ptr::eq(profile.mesh.as_ptr(), Arc::as_ptr(mesh)) {
        // A new mesh: the old one's tunnels are gone with it.
        let old = std::mem::take(profile);
        let old_mesh = old.mesh();
        if let Some(client) = old.client {
            close_client(client, old_mesh.as_ref());
        }
        for (id, session) in old.served {
            end_served(session, id, old_mesh.as_ref(), b"mesh restarted");
        }
        profile.mesh = Arc::downgrade(mesh);
    }
    let still = |account: &AccountId, device: &DeviceId, revision: Option<i64>| {
        serving
            && standing.iter().any(|(grant, _)| {
                &grant.remote_account_id == account
                    && &grant.remote_device_id == device
                    && revision.is_none_or(|revision| grant.revision == revision)
            })
    };
    let ended: Vec<TunnelSessionId> = profile
        .served
        .iter()
        .filter(|(_, session)| !still(&session.account, &session.device, Some(session.revision)))
        .map(|(id, _)| *id)
        .collect();
    for id in ended {
        if let Some(session) = profile.served.remove(&id) {
            crate::omni_app_trace_log("exit/served", &format!("session={} ended reason=grant", hex::encode(id)));
            end_served(session, id, Some(mesh), b"revoked");
        }
    }
    profile
        .asks
        .retain(|_, ask| now - ask.asked_at_unix_ms < ASK_TIMEOUT_MS && still(&ask.account, &ask.device, None));
    if !enabled {
        // Turned off: this device's own session closes too (the toggle's own call does it at once;
        // this is for a change that came another way).
        if let Some(client) = profile.client.take() {
            profile.local_proxy_port.store(0, Ordering::Relaxed);
            close_client(client, Some(mesh));
        }
    } else {
        if profile.geo_fetched.swap(false, Ordering::SeqCst) {
            if let (Some(live), Ok(rules)) = (&profile.local_rules, stored_rules(storage)) {
                if let Ok(compiled) = compile_with_lists(&rules, db_path) {
                    live.replace(compiled);
                }
            }
        }
        if now - profile.geo_checked_at_unix_ms > GEO_CHECK_EVERY_MS {
            profile.geo_checked_at_unix_ms = now;
            if let Ok(rules) = stored_rules(storage) {
                fetch_geo_lists(db_path, &rules, profile, false);
            }
        }
    }
    if let Some(client) = profile.client.as_mut() {
        if client.state == ExitClientState::Waiting && now - client.since_unix_ms > ANSWER_WAIT_MS {
            client.state = ExitClientState::NoAnswer;
            client.since_unix_ms = now;
        }
    }
}

fn asks_of(profile: &ProfileExit) -> Vec<ExitAskView> {
    let now = crate::current_unix_ms();
    let mut asks: Vec<ExitAskView> = profile
        .asks
        .iter()
        .filter(|(_, ask)| now - ask.asked_at_unix_ms < ASK_TIMEOUT_MS)
        .map(|(id, ask)| ExitAskView {
            session_id_hex: hex::encode(id),
            account_id: ask.account.clone(),
            device_id: ask.device.clone(),
            owner_name: ask.owner_name.clone(),
            device_label: ask.device_label.clone(),
            asked_at_unix_ms: ask.asked_at_unix_ms,
            expires_at_unix_ms: ask.asked_at_unix_ms + ASK_TIMEOUT_MS,
        })
        .collect();
    asks.sort_by_key(|ask| ask.asked_at_unix_ms);
    asks
}

// --- the grant, told to the device ---------------------------------------------------------------------

/// How far ahead of our clock a device's word may be dated; later counts as this (as remote access).
const NOTICE_CLOCK_AHEAD_MS: i64 = 5 * 60 * 1000;

/// Tell the device behind `dialog_key` where its exit through us stands — on a change and on every
/// link. Dated by when our grant last changed, so a re-send is a no-op there. A device we never
/// granted hears nothing; one that no longer stands (blocked, not approved) hears «none».
pub(crate) fn send_exit_grant_notice_for_session(
    storage: &Storage,
    transport: &TransportManager,
    session: &omni_crypto::SessionRecord,
    dialog_key: &str,
) -> OmniResult<()> {
    let account = &session.session_address.remote_account_id;
    let device = &session.session_address.remote_device_id;
    let Some((mode, changed_at_unix_ms)) = storage.exit_grant_state(account, device)? else {
        return Ok(());
    };
    let mode = mode.filter(|_| standing_device(storage, dialog_key, device).ok().flatten().is_some());
    send_exit_event(
        storage,
        transport,
        session,
        dialog_key,
        &omni_types::LogicalEventEnvelopeV1::exit_grant_notice(omni_types::ExitGrantNoticeV1 {
            mode,
            sent_at_unix_ms: changed_at_unix_ms,
        }),
        SecurityPayloadKind::ExitGrantNotice,
    )
}

/// A: a device told us where our exit through it stands (inside the incoming handler).
pub(crate) fn handle_incoming_exit_grant_notice(
    storage: &Storage,
    session: &omni_crypto::SessionRecord,
    notice: &omni_types::ExitGrantNoticeV1,
) -> OmniResult<()> {
    let said_at = notice.sent_at_unix_ms.min(crate::current_unix_ms() + NOTICE_CLOCK_AHEAD_MS);
    storage.record_exit_offer(
        &session.session_address.remote_account_id,
        &session.session_address.remote_device_id,
        notice.mode,
        said_at,
    )?;
    Ok(())
}

// --- sending --------------------------------------------------------------------------------------------

/// Encrypt `event` with `session` (stored first, by revision) and send it on `dialog_key`.
fn send_exit_event(
    storage: &Storage,
    transport: &TransportManager,
    session: &omni_crypto::SessionRecord,
    dialog_key: &str,
    event: &omni_types::LogicalEventEnvelopeV1,
    kind: SecurityPayloadKind,
) -> OmniResult<()> {
    if session.bootstrap_state != omni_crypto::SessionBootstrapState::Established {
        return Err(OmniError::Transport("no secure session with that device yet".into()));
    }
    let mut outgoing =
        omni_messaging::build_encrypted_logical_event_envelope(session, event, kind, crate::current_unix_ms())?;
    storage.store_session_record(&mut outgoing.updated_session)?;
    transport.send_wire_envelope_for_dialog_key(dialog_key, &outgoing.envelope)
}

fn answer(session_id_hex: &str, outcome: ExitSessionOutcome, server_fingerprint: Option<[u8; 32]>) -> omni_types::LogicalEventEnvelopeV1 {
    omni_types::LogicalEventEnvelopeV1::exit_session_answer(ExitSessionAnswerV1 {
        session_id_hex: session_id_hex.to_string(),
        outcome,
        server_fingerprint_hex: server_fingerprint.map(hex::encode),
        sent_at_unix_ms: crate::current_unix_ms(),
    })
}

fn parse_session_id(hex_text: &str) -> Option<TunnelSessionId> {
    hex::decode(hex_text).ok()?.try_into().ok()
}

fn parse_fingerprint(hex_text: &str) -> Option<[u8; 32]> {
    hex::decode(hex_text).ok()?.try_into().ok()
}

// --- C: serving -------------------------------------------------------------------------------------------

/// What C decides about a request, before any question to its owner.
enum Decision {
    Refuse(ExitSessionOutcome),
    Ask,
    Accept { revision: i64 },
}

fn decide(
    storage: &Storage,
    dialog_key: &str,
    device: &DeviceId,
    mesh_running: bool,
) -> OmniResult<(Decision, Option<(AccountId, DeviceId)>)> {
    let Some((account, device)) = standing_device(storage, dialog_key, device)? else {
        return Ok((Decision::Refuse(ExitSessionOutcome::NoGrant), None));
    };
    let Some(grant) = storage.exit_grant(&account, &device)? else {
        return Ok((Decision::Refuse(ExitSessionOutcome::NoGrant), Some((account, device))));
    };
    if storage.exit_settings()?.paused || !storage.proxy_feature_enabled()? || !mesh_running {
        return Ok((Decision::Refuse(ExitSessionOutcome::Unavailable), Some((account, device))));
    }
    let decision = match grant.mode {
        ExitGrantMode::Ask => Decision::Ask,
        ExitGrantMode::Unattended => Decision::Accept { revision: grant.revision },
    };
    Ok((decision, Some((account, device))))
}

/// The way this profile serves now, as stored.
fn compiled_exit_way(storage: &Storage) -> OmniResult<ExitWay> {
    Ok(exit_way_of(&storage.exit_settings()?))
}

/// The way out a setting names.
fn exit_way_of(settings: &ExitSettings) -> ExitWay {
    match settings.way {
        ExitWaySetting::Direct => ExitWay::Direct,
        ExitWaySetting::LocalSocks5 { port } => {
            ExitWay::LocalSocks5 { upstream: SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port)) }
        }
    }
}

/// The profile's shared serving state: its live way out and its current local proxy port, created on
/// first use and NEVER replaced here — a save replaces the live policy atomically in
/// [`OmniApp::set_exit_settings`], so a session opening during a save cannot put a stale way back.
fn profile_serving(db_path: &str, way: &ExitWay) -> (LivePolicy, LoopGuard, crate::app_exit_proxy::ActiveStreams) {
    let mut registry = exit_sessions();
    let profile = registry.entry(db_path.to_string()).or_default();
    let policy = profile.policy.get_or_insert_with(|| live_policy(way.clone()));
    (Arc::clone(policy), Arc::clone(&profile.local_proxy_port), Arc::clone(&profile.active))
}

/// The stored rules (or the default list), compiled with the geo lists at hand.
fn compile_stored_rules(storage: &Storage) -> OmniResult<crate::app_proxy_rules::CompiledRules> {
    compile_with_lists(&stored_rules(storage)?, &db_key(storage))
}

/// A refused list as one error (the FFI returns the places structured).
fn rules_error(errors: Vec<crate::app_proxy_rules::ProxyRuleError>) -> OmniError {
    let places: Vec<String> = errors
        .iter()
        .map(|error| match (error.rule_index, error.line_index) {
            (Some(rule), Some(line)) => format!("rule {} line {}: {}", rule + 1, line + 1, error.message),
            (Some(rule), None) => format!("rule {}: {}", rule + 1, error.message),
            _ => error.message.clone(),
        })
        .collect();
    OmniError::InvalidInput(format!("the proxy rules are invalid: {}", places.join("; ")))
}

/// The upstream a way proxies through, if any (the loop guard compares its port).
fn upstream_of(way: &ExitWay) -> Option<SocketAddr> {
    match way {
        ExitWay::Direct => None,
        ExitWay::LocalSocks5 { upstream } => Some(*upstream),
    }
}

/// The owner's speed cap as bytes per second (the D1 token bucket's rate).
pub(crate) fn limit_mbit_per_second(limit_mbit: u32) -> u64 {
    u64::from(limit_mbit) * 1_000_000 / 8
}

/// Open C's end of session `session_id` for `peer` and serve it until it ends. Returns the
/// certificate fingerprint to name in the answer.
#[allow(clippy::too_many_arguments)]
fn open_served(
    storage: &Storage,
    mesh: &Arc<MeshRuntime>,
    db_path: &str,
    account: AccountId,
    device: DeviceId,
    peer: MeshNodeAddress,
    session_id: TunnelSessionId,
    client_fingerprint: [u8; 32],
    revision: i64,
) -> OmniResult<[u8; 32]> {
    let identity = TunnelIdentity::generate().map_err(|e| OmniError::Internal(format!("tunnel identity: {e}")))?;
    let socket = mesh.open_tunnel(peer, session_id, false).map_err(|e| OmniError::Transport(e.to_string()))?;
    let endpoint = match mesh.tunnel_endpoint(socket, &identity, client_fingerprint, true, TUNNEL_IDLE) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            mesh.close_tunnel(peer, session_id);
            return Err(OmniError::Transport(error.to_string()));
        }
    };
    let way = compiled_exit_way(storage)?;
    // The profile's shared live way out and local proxy port: created here, never replaced by a
    // session; `set_exit_settings` replaces the policy atomically.
    let (policy, loop_guard, active) = profile_serving(db_path, &way);
    let standing = Arc::new(AtomicBool::new(true));
    let streams = Arc::new(AtomicU64::new(0));
    let admit_mesh = Arc::downgrade(mesh);
    let (admit_standing, admit_streams) = (Arc::clone(&standing), Arc::clone(&streams));
    let serving = ExitServing {
        policy,
        admit: Arc::new(move |key: &[u8], bytes: u64| {
            if bytes == 0 {
                admit_streams.fetch_add(1, Ordering::Relaxed);
            }
            if !admit_standing.load(Ordering::SeqCst) {
                return Admission::Reject;
            }
            let Some(mesh) = admit_mesh.upgrade() else {
                return Admission::Reject;
            };
            match mesh.admit_friend_exit(&peer, key, bytes) {
                FriendExitAdmission::Allow => Admission::Allow,
                FriendExitAdmission::Wait(wait) => Admission::Wait(wait),
                FriendExitAdmission::Reject => Admission::Reject,
            }
        }),
        allow_loopback: false,
        resolve: system_resolve(),
        standing: Arc::clone(&standing),
        loop_guard,
        active,
    };
    let accept = endpoint.clone();
    let (cancel, _) = watch::channel(false);
    let serving_task = serving.clone();
    let task_cancel = cancel.clone();
    let (task_db, task_mesh) = (db_path.to_string(), Arc::downgrade(mesh));
    mesh.spawn(async move {
        // One connection per session: the one that presents the named certificate.
        if let Some(incoming) = accept.accept().await {
            if let Ok(connection) = incoming.await {
                crate::omni_app_trace_log("exit/served", &format!("session={} connected", hex::encode(session_id)));
                let carried = crate::app_exit_proxy::serve_exit_connection(connection, serving_task, task_cancel).await;
                crate::omni_app_trace_log("exit/served", &format!("session={} closed bytes={carried}", hex::encode(session_id)));
            }
        }
        let session = exit_sessions().get_mut(&task_db).and_then(|profile| profile.served.remove(&session_id));
        if let Some(session) = session {
            end_served(session, session_id, task_mesh.upgrade().as_ref(), b"closed");
        }
    });
    let fingerprint = identity.fingerprint();
    let bulk_streams = Arc::new(AtomicU64::new(0));
    exit_sessions().entry(db_path.to_string()).or_default().served.insert(
        session_id,
        ServedSession {
            account,
            device,
            peer,
            revision,
            serving,
            endpoint,
            started_at_unix_ms: crate::current_unix_ms(),
            streams,
            bulk_streams,
            active_bulk_streams: Arc::new(AtomicU64::new(0)),
            cancel,
        },
    );
    Ok(fingerprint)
}

/// One open hop-carried stream's place under its session's cap; given back when the stream ends.
struct ExitStreamSlot {
    active: Arc<AtomicU64>,
}

impl Drop for ExitStreamSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Take one of the session's `limit` stream places, or `None` when they are all held.
fn take_exit_stream_slot(active: &Arc<AtomicU64>, limit: usize) -> Option<ExitStreamSlot> {
    let mut current = active.load(Ordering::Relaxed);
    loop {
        if current >= limit as u64 {
            return None;
        }
        match active.compare_exchange_weak(current, current + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(ExitStreamSlot { active: Arc::clone(active) }),
            Err(seen) => current = seen,
        }
    }
}

/// The per-session cap in force. Tests may lower it to exercise `OverLimit` without exhausting the
/// mesh connection's own 64-stream budget.
fn exit_stream_limit() -> usize {
    #[cfg(test)]
    {
        let override_limit = EXIT_STREAM_LIMIT_OVERRIDE.load(Ordering::Relaxed);
        if override_limit != 0 {
            return override_limit;
        }
    }
    EXIT_STREAM_LIMIT
}

#[cfg(test)]
static EXIT_STREAM_LIMIT_OVERRIDE: AtomicUsize = AtomicUsize::new(0);

/// A test's lowered per-session cap; dropping it restores [`EXIT_STREAM_LIMIT`].
#[cfg(test)]
pub(crate) struct ExitStreamLimitGuard;

#[cfg(test)]
impl Drop for ExitStreamLimitGuard {
    fn drop(&mut self) {
        EXIT_STREAM_LIMIT_OVERRIDE.store(0, Ordering::Relaxed);
    }
}

/// Lower the per-session cap for a test; the returned guard restores [`EXIT_STREAM_LIMIT`] on drop.
#[cfg(test)]
pub(crate) fn set_exit_stream_limit_override(limit: usize) -> ExitStreamLimitGuard {
    EXIT_STREAM_LIMIT_OVERRIDE.store(limit, Ordering::Relaxed);
    ExitStreamLimitGuard
}

/// C: an inbound bulk stream behind `EXIT_STREAM_MAGIC` — a proxy stream carried on the hop itself
/// because A is a direct neighbour. The 8 bytes after the tag are the session id; only a stream
/// from the session's own verified peer is served, with that session's way out, windows and standing
/// check. An unknown session or another peer is refused before any dial; past the session's cap the
/// stream is answered `OverLimit`. Runs as an ordinary tokio task on the mesh runtime (no per-stream
/// OS thread or runtime), so a refusal writes one byte and returns.
pub(crate) async fn serve_exit_bulk_stream(db_path: &str, peer: MeshNodeAddress, mut bulk: AsyncBulkStream) {
    let mut session_id = [0_u8; 8];
    if bulk.recv.read_exact(&mut session_id).await.is_err() {
        return;
    }
    let Some(request) = crate::app_exit_proxy::ExitRequest::read(&mut bulk.recv).await else {
        let _ = bulk.send.write_all(&[crate::app_exit_proxy::ExitAnswer::BadRequest as u8]).await;
        let _ = bulk.send.shutdown().await;
        return;
    };
    let authorized = {
        let registry = exit_sessions();
        registry.get(db_path).and_then(|profile| profile.served.get(&session_id)).and_then(|session| {
            (session.peer == peer).then(|| {
                (
                    session.serving.clone(),
                    session.cancel.subscribe(),
                    Arc::clone(&session.bulk_streams),
                    Arc::clone(&session.active_bulk_streams),
                )
            })
        })
    };
    let Some((serving, cancel, bulk_streams, active)) = authorized else {
        crate::omni_app_trace_log(
            "exit/stream",
            &format!("session={} via=bulk refused reason=not-a-session", hex::encode(session_id)),
        );
        let _ = bulk.send.write_all(&[crate::app_exit_proxy::ExitAnswer::NotAllowed as u8]).await;
        let _ = bulk.send.shutdown().await;
        return;
    };
    let Some(_slot) = take_exit_stream_slot(&active, exit_stream_limit()) else {
        crate::omni_app_trace_log(
            "exit/stream",
            &format!("session={} via=bulk refused reason=over-limit", hex::encode(session_id)),
        );
        let _ = bulk.send.write_all(&[crate::app_exit_proxy::ExitAnswer::OverLimit as u8]).await;
        let _ = bulk.send.shutdown().await;
        return;
    };
    // The first request — the session id and the ExitOpen — is read and the session is checked;
    // from here the proxy session answers for the stream's liveness.
    bulk.established();
    bulk_streams.fetch_add(1, Ordering::Relaxed);
    crate::omni_app_trace_log("exit/stream", &format!("session={} via=bulk", hex::encode(session_id)));
    let BulkStream { send, recv } = bulk.into_stream();
    let _ = crate::app_exit_proxy::serve_exit_request(send, recv, request, &serving, cancel).await;
}

/// C: a request came on `dialog_key` (inside the incoming handler, under the session lock; `session`
/// is the receive session as just stored).
pub(crate) fn handle_incoming_exit_request(
    storage: &Storage,
    transport: &TransportManager,
    session: &omni_crypto::SessionRecord,
    dialog_key: &str,
    request: &ExitSessionRequestV1,
) -> OmniResult<()> {
    let now = crate::current_unix_ms();
    if request.expires_at_unix_ms < now || request.expires_at_unix_ms - now > REQUEST_LIFETIME_MS * 2 {
        return Ok(()); // an old request (or one dated far ahead) opens nothing and is not answered
    }
    let (Some(session_id), Some(client_fingerprint)) =
        (parse_session_id(&request.session_id_hex), parse_fingerprint(&request.client_fingerprint_hex))
    else {
        return Ok(());
    };
    let db_path = db_key(storage);
    let mesh = exit_sessions().get(&db_path).and_then(ProfileExit::mesh);
    let (decision, who) = decide(storage, dialog_key, &session.session_address.remote_device_id, mesh.is_some())?;
    let peer = dialog_node(storage, &session.session_address.remote_account_id, dialog_key);
    crate::omni_app_trace_log(
        "exit/request",
        &format!(
            "session={} decision={}",
            request.session_id_hex,
            match &decision {
                Decision::Refuse(outcome) => format!("{outcome:?}"),
                Decision::Ask => "ask".into(),
                Decision::Accept { .. } => "accept".into(),
            }
        ),
    );
    let reply = match (decision, who, mesh, peer) {
        (Decision::Refuse(outcome), _, _, _) => answer(&request.session_id_hex, outcome, None),
        (_, None, _, _) | (_, _, None, _) | (_, _, _, None) => {
            answer(&request.session_id_hex, ExitSessionOutcome::Unavailable, None)
        }
        (Decision::Ask, Some((account, device)), Some(_), Some(peer)) => {
            exit_sessions().entry(db_path).or_default().asks.insert(
                session_id,
                {
                    let named = candidate_devices(storage)?
                        .into_iter()
                        .find(|(candidate, _)| candidate.account_id == account && candidate.device_id == device)
                        .map(|(candidate, _)| (candidate.owner_name, candidate.device_label));
                    let (owner_name, device_label) = named.unwrap_or((None, "Устройство".to_string()));
                    PendingAsk {
                        account,
                        device,
                        dialog_key: dialog_key.to_string(),
                        peer,
                        request: request.clone(),
                        asked_at_unix_ms: now,
                        owner_name,
                        device_label,
                    }
                },
            );
            return Ok(());
        }
        (Decision::Accept { revision }, Some((account, device)), Some(mesh), Some(peer)) => {
            match open_served(storage, &mesh, &db_path, account, device, peer, session_id, client_fingerprint, revision) {
                Ok(fingerprint) => answer(&request.session_id_hex, ExitSessionOutcome::Accepted, Some(fingerprint)),
                Err(error) => {
                    crate::omni_app_trace_log("exit/request", &format!("session={} open failed reason={error}", request.session_id_hex));
                    answer(&request.session_id_hex, ExitSessionOutcome::Unavailable, None)
                }
            }
        }
    };
    send_exit_event(storage, transport, session, dialog_key, &reply, SecurityPayloadKind::ExitSessionAnswer)
}

// --- A: asking ------------------------------------------------------------------------------------------------

/// A: C answered on `dialog_key` (inside the incoming handler). Only the answer to OUR open request,
/// from the device it was sent to, counts.
pub(crate) fn handle_incoming_exit_answer(storage: &Storage, dialog_key: &str, reply: &ExitSessionAnswerV1) -> OmniResult<()> {
    let db_path = db_key(storage);
    let mut registry = exit_sessions();
    let Some(profile) = registry.get_mut(&db_path) else {
        return Ok(());
    };
    let mesh = profile.mesh();
    let Some(client) = profile.client.as_mut() else {
        return Ok(());
    };
    if parse_session_id(&reply.session_id_hex) != Some(client.session_id)
        || omni_types::normalize_dialog_key(dialog_key) != omni_types::normalize_dialog_key(&client.dialog_key)
        || client.state != ExitClientState::Waiting
    {
        return Ok(());
    }
    client.since_unix_ms = crate::current_unix_ms();
    client.state = match reply.outcome {
        ExitSessionOutcome::Declined => ExitClientState::Declined,
        ExitSessionOutcome::NoGrant => ExitClientState::NoGrant,
        ExitSessionOutcome::Unavailable => ExitClientState::Unavailable,
        ExitSessionOutcome::Accepted => ExitClientState::Connecting,
    };
    crate::omni_app_trace_log("exit/answer", &format!("session={} outcome={:?}", reply.session_id_hex, reply.outcome));
    if client.state != ExitClientState::Connecting {
        return Ok(());
    }
    // The rules the local proxy decides by: the profile's live ones, loaded from storage on first use
    // (the default list when none was saved). A stopped profile is not here, so nothing recreates it.
    let local_rules = match &profile.local_rules {
        Some(rules) => rules.clone(),
        None => match compile_stored_rules(storage) {
            Ok(compiled) => profile.local_rules.insert(crate::app_exit_proxy::LocalRules::new(compiled)).clone(),
            Err(error) => {
                client.state = ExitClientState::Failed;
                client.detail = Some(error.to_string());
                return Ok(());
            }
        },
    };
    let (Some(mesh), Some(fingerprint)) = (mesh, reply.server_fingerprint_hex.as_deref().and_then(parse_fingerprint)) else {
        client.state = ExitClientState::Failed;
        client.detail = Some("the mesh is not running".into());
        return Ok(());
    };
    let endpoint = mesh
        .open_tunnel(client.peer, client.session_id, true)
        .map_err(|e| OmniError::Transport(e.to_string()))
        .and_then(|socket| {
            mesh.tunnel_endpoint(socket, &client.identity, fingerprint, false, TUNNEL_IDLE)
                .map_err(|e| OmniError::Transport(e.to_string()))
        });
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(error) => {
            mesh.close_tunnel(client.peer, client.session_id);
            client.state = ExitClientState::Failed;
            client.detail = Some(error.to_string());
            return Ok(());
        }
    };
    client.endpoint = Some(endpoint.clone());
    let Some(listener) = client.listener.take() else {
        client.state = ExitClientState::Failed;
        client.detail = Some("the local proxy is not bound".into());
        return Ok(());
    };
    let slot = Arc::clone(&client.connection);
    let session_id = client.session_id;
    let peer = client.peer;
    let cancel = client.cancel.clone();
    // A direct neighbour carries a proxy stream as a bulk stream of the hop itself: the hop's TLS
    // already protects and authenticates A↔C, so no inner QUIC is needed. Through a relay the inner
    // QUIC stays (the hop does not protect A↔C), and a failed bulk open falls back to it.
    let bulk_mesh = Arc::clone(&mesh);
    let direct: Arc<dyn Fn() -> Option<BulkStream> + Send + Sync> = Arc::new(move || {
        if matches!(bulk_mesh.peer_link_quality(&peer), Some(MeshLinkQuality::Direct)) {
            bulk_mesh.open_bulk_stream(peer, crate::app_exit_proxy::EXIT_STREAM_MAGIC).ok().map(omni_mesh_runtime::OpenedBulkStream::into_stream)
        } else {
            None
        }
    });
    let task_db = db_path.clone();
    mesh.spawn(async move {
        let connected = match endpoint.connect(omni_mesh_runtime::TUNNEL_SERVER_ADDR, omni_mesh_runtime::TUNNEL_SERVER_NAME) {
            Ok(connecting) => connecting.await.map_err(|e| e.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let connection = match connected {
            Ok(connection) => connection,
            Err(error) => {
                set_client_state(&task_db, session_id, ExitClientState::Lost, Some(error));
                return;
            }
        };
        *slot.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(connection.clone());
        let tunnel_slot = Arc::clone(&slot);
        let tunnel: crate::app_exit_proxy::TunnelConnection =
            Arc::new(move || tunnel_slot.lock().unwrap_or_else(|poison| poison.into_inner()).clone());
        let route = ExitRoute::new(tunnel, Some(direct), session_id, cancel).with_rules(local_rules);
        match LocalProxy::start(listener, route) {
            Ok(proxy) => {
                let placed = {
                    let mut registry = exit_sessions();
                    match registry.get_mut(&task_db).and_then(|profile| profile.client.as_mut()) {
                        Some(client) if client.session_id == session_id => {
                            client.proxy = Some(proxy);
                            client.state = ExitClientState::Connected;
                            client.since_unix_ms = crate::current_unix_ms();
                            true
                        }
                        _ => false,
                    }
                };
                if !placed {
                    connection.close(0u32.into(), b"disconnected");
                    return;
                }
                crate::omni_app_trace_log("exit/client", &format!("session={} connected", hex::encode(session_id)));
                // With the opt-in on, the couriers go out through the contact from now on.
                if couriers_follow_exit(&task_db) {
                    restart_couriers_off_runtime(&task_db);
                }
            }
            Err(error) => {
                connection.close(0u32.into(), b"no local proxy");
                set_client_state(&task_db, session_id, ExitClientState::Failed, Some(error.to_string()));
                return;
            }
        }
        let reason = connection.closed().await;
        crate::omni_app_trace_log("exit/client", &format!("session={} lost reason={reason}", hex::encode(session_id)));
        // Lost: the couriers are direct again at once (they left the contact's line with the session).
        if set_client_state(&task_db, session_id, ExitClientState::Lost, Some(reason.to_string())) && couriers_follow_exit(&task_db) {
            restart_couriers_off_runtime(&task_db);
        }
    });
    Ok(())
}

/// The couriers take (or leave) the local proxy: the rendezvous runtime is dropped and comes back on
/// its next use. Dropped on a blocking thread — it holds a tokio runtime of its own, which may not be
/// dropped from inside the mesh's.
fn restart_couriers_off_runtime(db_path: &str) {
    let db_path = db_path.to_string();
    std::thread::spawn(move || restart_couriers(&db_path));
}

/// Drop the profile's rendezvous runtime now (from a thread that is not a tokio worker).
fn restart_couriers(db_path: &str) {
    #[cfg(test)]
    COURIER_RESTARTS.lock().unwrap_or_else(|poison| poison.into_inner()).entry(db_path.to_string()).and_modify(|count| *count += 1).or_insert(1);
    crate::clear_rendezvous_runtime_for_profile(db_path);
}

/// How many times each profile's couriers were asked to restart (tests only: the restart itself is
/// the dropping of a helper process, which a test cannot see without one).
#[cfg(test)]
static COURIER_RESTARTS: std::sync::LazyLock<Mutex<HashMap<String, u32>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
pub(crate) fn courier_restarts(db_path: &str) -> u32 {
    COURIER_RESTARTS.lock().unwrap_or_else(|poison| poison.into_inner()).get(db_path).copied().unwrap_or(0)
}

/// Set A's session `session_id` to `state` (and drop its proxy unless connected). `false` — that
/// session is no longer the current one.
fn set_client_state(db_path: &str, session_id: TunnelSessionId, state: ExitClientState, detail: Option<String>) -> bool {
    let mut registry = exit_sessions();
    let Some(profile) = registry.get_mut(db_path) else {
        return false;
    };
    let mesh = profile.mesh();
    let Some(client) = profile.client.as_mut().filter(|client| client.session_id == session_id) else {
        return false;
    };
    client.state = state;
    client.detail = detail;
    client.since_unix_ms = crate::current_unix_ms();
    if state != ExitClientState::Connected {
        // In-flight bulk proxy streams live on the hop, not on the tunnel: the signal ends them.
        let _ = client.cancel.send_replace(true);
        client.proxy = None;
        profile.local_proxy_port.store(0, Ordering::Relaxed);
        if let Some(mesh) = mesh {
            mesh.close_tunnel(client.peer, client.session_id);
        }
    }
    true
}

impl crate::OmniApp {
    fn exit_db_path(&self) -> String {
        db_key(&self.storage)
    }

    /// Make the running mesh and the sessions follow a change at once (not only on the next tick).
    fn apply_exit_change(&self) {
        if let Some(mesh) = self.mesh_runtime() {
            tend_exit_sessions(&self.storage, &mesh, &self.exit_db_path());
        }
    }

    /// Everything the «Прокси» section shows.
    pub fn exit_snapshot(&self) -> OmniResult<ExitSnapshot> {
        let mesh = self.mesh_runtime();
        let mut devices = Vec::new();
        for (mut device, dialog_key) in candidate_devices(&self.storage)? {
            device.reachable = mesh.as_ref().is_some_and(|mesh| {
                dialog_node(&self.storage, &device.account_id, &dialog_key).is_some_and(|node| mesh.has_link(&node))
            });
            devices.push(device);
        }
        let registry = exit_sessions();
        let profile = registry.get(&self.exit_db_path());
        let local = self.storage.exit_local_proxy()?;
        let (system_proxy, couriers_via_exit) = (local.system_proxy, local.couriers_via_exit);
        let client = profile.and_then(|profile| profile.client.as_ref()).map(|client| {
            let proxy = client.proxy.as_ref().filter(|_| client.state == ExitClientState::Connected);
            ExitClientView {
                account_id: client.account.clone(),
                device_id: client.device.clone(),
                state: client.state,
                proxy_host: proxy.map(|proxy| proxy.addr().ip().to_string()),
                proxy_port: proxy.map(|proxy| proxy.addr().port()),
                system_proxy,
                couriers_via_exit,
                since_unix_ms: client.since_unix_ms,
                detail: client.detail.clone(),
            }
        });
        let mut served: Vec<ExitServedView> = profile
            .map(|profile| {
                profile
                    .served
                    .iter()
                    .map(|(id, session)| ExitServedView {
                        session_id_hex: hex::encode(id),
                        account_id: session.account.clone(),
                        device_id: session.device.clone(),
                        started_at_unix_ms: session.started_at_unix_ms,
                        streams: session.streams.load(Ordering::Relaxed),
                        bulk_streams: session.bulk_streams.load(Ordering::Relaxed),
                    })
                    .collect()
            })
            .unwrap_or_default();
        served.sort_by_key(|session| session.started_at_unix_ms);
        let asks = profile.map(asks_of).unwrap_or_default();
        Ok(ExitSnapshot {
            settings: self.storage.exit_settings()?,
            devices,
            client,
            served,
            asks,
            mesh_running: mesh.is_some(),
            enabled: self.storage.proxy_feature_enabled()?,
        })
    }

    /// Only the questions waiting for this device's owner — what the shell polls outside the section
    /// (one registry read, no storage).
    pub fn exit_asks(&self) -> Vec<ExitAskView> {
        exit_sessions().get(&self.exit_db_path()).map(asks_of).unwrap_or_default()
    }

    /// Let `device` of `account` out through this device in `mode`, or revoke it (`None`): a
    /// revocation ends its sessions now.
    pub fn set_exit_grant(&self, account: &AccountId, device: &DeviceId, mode: Option<ExitGrantMode>) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("set_exit_grant")?;
        if mode.is_some() {
            // A way out through this computer is a right: not given by a remote hand.
            self.refuse_while_controlled_with_limited_access("giving an exit")?;
        }
        if mode.is_some()
            && !candidate_devices(&self.storage)?
                .iter()
                .any(|(candidate, _)| &candidate.account_id == account && &candidate.device_id == device)
        {
            return Err(OmniError::InvalidInput("an exit is given to an own device or an approved contact's".into()));
        }
        self.storage.set_exit_grant(account, device, mode, crate::current_unix_ms())?;
        self.apply_exit_change();
        // The device hears it now if it is linked; else on its next link.
        if let Some((_, dialog_key)) = candidate_devices(&self.storage)?
            .into_iter()
            .find(|(candidate, _)| &candidate.account_id == account && &candidate.device_id == device)
        {
            let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
            if let Some(session) = self.storage.get_session_for_dialog(account, &dialog_key)? {
                if session.bootstrap_state == omni_crypto::SessionBootstrapState::Established {
                    let _ = send_exit_grant_notice_for_session(&self.storage, &self.transport, &session, &dialog_key);
                }
            }
        }
        self.exit_snapshot()
    }

    /// How this device lets traffic out (directly or through a local SOCKS5 such as a VPN client),
    /// whether it is paused (a pause ends every session now and keeps the grants) and its speed cap.
    /// The new way reaches the open sessions' new streams at once and closes the streams running the
    /// old one.
    pub fn set_exit_settings(&self, settings: ExitSettings) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("set_exit_settings")?;
        // Storage refuses port 0 and a zero cap before anything below changes.
        let way = exit_way_of(&settings);
        // The loop guard: an upstream at this profile's own local proxy would dial back into us. The
        // live port (bound possibly after the last save) is preferred over the persisted one.
        if let Some(upstream) = upstream_of(&way) {
            let live_port = {
                let registry = exit_sessions();
                registry.get(&self.exit_db_path()).and_then(|profile| crate::app_exit_proxy::loop_guard_port(&profile.local_proxy_port))
            };
            if live_port.or(self.storage.exit_local_proxy_port()?) == Some(upstream.port()) {
                return Err(OmniError::InvalidInput(
                    "the upstream SOCKS5 port is this device's own local proxy (a loop)".to_string(),
                ));
            }
        }
        // Store, replace the live way and cut the streams on the old one as ONE critical
        // section: two concurrent saves cannot leave storage and the live policy disagreeing, and a
        // session opening during a save only ever reads the policy this section publishes.
        {
            let mut registry = exit_sessions();
            self.storage.set_exit_settings(settings, crate::current_unix_ms())?;
            let profile = registry.entry(self.exit_db_path()).or_default();
            let policy = profile.policy.get_or_insert_with(|| live_policy(way.clone()));
            if let Ok(mut current) = policy.write() {
                *current = Arc::new(way.clone());
            }
            crate::app_exit_proxy::cancel_streams_now_blocked(&profile.active, &way);
        }
        if let Some(mesh) = self.mesh_runtime() {
            mesh.set_friend_exit_rate_limit(settings.limit_mbit.map(limit_mbit_per_second));
        }
        self.apply_exit_change();
        self.exit_snapshot()
    }

    /// Whether Omni carries the Windows system proxy through the local proxy. The core only keeps the
    /// flag (it is cross-platform); the shell writes and restores the registry.
    pub fn set_system_proxy(&self, on: bool) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("set_system_proxy")?;
        let mut proxy = self.storage.exit_local_proxy()?;
        proxy.system_proxy = on;
        self.storage.set_exit_local_proxy(&proxy)?;
        self.exit_snapshot()
    }

    /// Whether Omni's web couriers (rendezvous over ntfy / Nostr) go out through the connected exit —
    /// off unless the user chose it. Only the web couriers: mesh links, media, files and the BT-DHT
    /// leg always go direct. Flipping it while connected restarts the couriers at once, so they take
    /// (or leave) the contact's line without waiting for their next restart.
    pub fn set_couriers_via_exit(&self, on: bool) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("set_couriers_via_exit")?;
        let mut proxy = self.storage.exit_local_proxy()?;
        proxy.couriers_via_exit = on;
        self.storage.set_exit_local_proxy(&proxy)?;
        let db_path = self.exit_db_path();
        let routed_differently = {
            let mut registry = exit_sessions();
            match registry.get_mut(&db_path).and_then(|profile| profile.client.as_mut()) {
                Some(client) if client.couriers_via_exit != on => {
                    client.couriers_via_exit = on;
                    client.state == ExitClientState::Connected
                }
                _ => false,
            }
        };
        if routed_differently {
            restart_couriers(&db_path);
        }
        self.exit_snapshot()
    }

    /// This device's local proxy rules as the editor shows them (the default list until saved).
    pub fn proxy_rules(&self) -> OmniResult<crate::ProxyRules> {
        stored_rules(&self.storage)
    }

    /// Turn the proxy on or off (Settings → «Для опытных»). Off ends this device's session through a
    /// device and every session it serves now, and refuses new ones; grants, rules and settings stay.
    pub fn set_proxy_enabled(&self, on: bool) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("set_proxy_enabled")?;
        self.storage.set_proxy_feature_enabled(on)?;
        crate::omni_app_trace_log("exit/feature", if on { "on" } else { "off" });
        if !on {
            self.disconnect_exit_inner();
            let (served, asks, mesh) = {
                let mut registry = exit_sessions();
                match registry.get_mut(&self.exit_db_path()) {
                    Some(profile) => (std::mem::take(&mut profile.served), std::mem::take(&mut profile.asks), profile.mesh()),
                    None => (HashMap::new(), HashMap::new(), None),
                }
            };
            drop(asks);
            for (id, session) in served {
                end_served(session, id, mesh.as_ref(), b"proxy off");
            }
        } else {
            let rules = stored_rules(&self.storage)?;
            let mut registry = exit_sessions();
            let db_path = self.exit_db_path();
            let profile = registry.entry(db_path.clone()).or_default();
            fetch_geo_lists(&db_path, &rules, profile, false);
        }
        self.exit_snapshot()
    }

    /// The geo lists the saved rules name, and whether each is here.
    pub fn proxy_lists(&self) -> OmniResult<Vec<crate::app_proxy_lists::GeoListView>> {
        let rules = stored_rules(&self.storage)?;
        let named = crate::app_proxy_rules::geo_lists_named(&rules);
        let db_path = self.exit_db_path();
        let (loading, failed) = exit_sessions()
            .get(&db_path)
            .map(|profile| (profile.geo_loading.clone(), profile.geo_failed.clone()))
            .unwrap_or_default();
        Ok(crate::app_proxy_lists::list_views(&crate::app_proxy_lists::lists_dir(&db_path)?, &named, &loading, &failed))
    }

    /// Fetch every list the saved rules name again now (the editor's «Обновить списки»).
    pub fn refresh_proxy_lists(&self) -> OmniResult<Vec<crate::app_proxy_lists::GeoListView>> {
        let rules = stored_rules(&self.storage)?;
        let db_path = self.exit_db_path();
        {
            let mut registry = exit_sessions();
            let profile = registry.entry(db_path.clone()).or_default();
            fetch_geo_lists(&db_path, &rules, profile, true);
        }
        self.proxy_lists()
    }

    /// The destinations the local proxy decided lately, newest first (the editor's suggestions).
    pub fn proxy_recent(&self) -> Vec<crate::app_exit_proxy::RecentDestination> {
        exit_sessions()
            .get(&self.exit_db_path())
            .and_then(|profile| profile.local_rules.as_ref().map(crate::app_exit_proxy::LocalRules::recent))
            .unwrap_or_default()
    }

    /// Check and save the whole list (all or nothing) and put it in force at once: new connections
    /// go by it, and an open connection whose action it changes is closed. A refused list saves
    /// nothing (`validate_proxy_rules` gives the places).
    pub fn set_proxy_rules(&self, rules: crate::ProxyRules) -> OmniResult<crate::ProxyRules> {
        let _ = self.ensure_runtime_profile_active("set_proxy_rules")?;
        let compiled = compile_with_lists(&rules, &self.exit_db_path())?;
        // Store and put in force as one section: two saves at once cannot leave the stored list and
        // the live one apart.
        {
            let mut registry = exit_sessions();
            self.storage.set_proxy_rules(&rules)?;
            let profile = registry.entry(self.exit_db_path()).or_default();
            match &profile.local_rules {
                Some(live) => live.replace(compiled),
                None => profile.local_rules = Some(crate::app_exit_proxy::LocalRules::new(compiled)),
            }
            // Lists the new rules name and do not have yet are fetched now.
            fetch_geo_lists(&self.exit_db_path(), &rules, profile, false);
        }
        Ok(rules)
    }

    /// «Проверить назначение»: which saved rule decides `destination` (`host`, `host:port`, `ip`) and
    /// what it does. No network, no DNS.
    pub fn check_proxy_destination(
        &self,
        destination: &str,
        network: crate::ProxyNetwork,
        program: Option<&str>,
    ) -> OmniResult<crate::ProxyDestinationCheck> {
        crate::app_proxy_rules::check_proxy_destination(&self.proxy_rules()?, destination, network, program).map_err(OmniError::InvalidInput)
    }

    /// End one session C serves now (its grant stays).
    pub fn end_exit_session(&self, session_id_hex: &str) -> OmniResult<ExitSnapshot> {
        let id = parse_session_id(session_id_hex).ok_or_else(|| OmniError::InvalidInput("bad exit session id".into()))?;
        {
            let mut registry = exit_sessions();
            if let Some(profile) = registry.get_mut(&self.exit_db_path()) {
                let mesh = profile.mesh();
                if let Some(session) = profile.served.remove(&id) {
                    end_served(session, id, mesh.as_ref(), b"ended by the owner");
                }
            }
        }
        self.exit_snapshot()
    }

    /// C's owner answers a question: yes opens the session (if the grant still stands), no declines it.
    pub fn answer_exit_ask(&self, session_id_hex: &str, accept: bool) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("answer_exit_ask")?;
        let id = parse_session_id(session_id_hex).ok_or_else(|| OmniError::InvalidInput("bad exit session id".into()))?;
        let db_path = self.exit_db_path();
        let (ask, mesh) = {
            let mut registry = exit_sessions();
            let profile = registry.get_mut(&db_path);
            let mesh = profile.as_ref().and_then(|profile| profile.mesh());
            (profile.and_then(|profile| profile.asks.remove(&id)), mesh)
        };
        let Some(ask) = ask else {
            return self.exit_snapshot(); // answered already, or timed out
        };
        let grant = self.storage.exit_grant(&ask.account, &ask.device)?;
        let reply = match (accept, grant, mesh) {
            (false, _, _) => answer(&ask.request.session_id_hex, ExitSessionOutcome::Declined, None),
            (true, None, _) => answer(&ask.request.session_id_hex, ExitSessionOutcome::NoGrant, None),
            (true, Some(_), None) => answer(&ask.request.session_id_hex, ExitSessionOutcome::Unavailable, None),
            (true, Some(grant), Some(mesh)) => {
                let fingerprint = parse_fingerprint(&ask.request.client_fingerprint_hex)
                    .ok_or_else(|| OmniError::InvalidInput("bad client fingerprint".into()))?;
                match open_served(&self.storage, &mesh, &db_path, ask.account.clone(), ask.device.clone(), ask.peer, id, fingerprint, grant.revision) {
                    Ok(fingerprint) => answer(&ask.request.session_id_hex, ExitSessionOutcome::Accepted, Some(fingerprint)),
                    Err(_) => answer(&ask.request.session_id_hex, ExitSessionOutcome::Unavailable, None),
                }
            }
        };
        {
            let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
            if let Some(session) = self.storage.get_session_for_dialog(&ask.account, &ask.dialog_key)? {
                send_exit_event(&self.storage, &self.transport, &session, &ask.dialog_key, &reply, SecurityPayloadKind::ExitSessionAnswer)?;
            }
        }
        self.exit_snapshot()
    }

    /// A: go out through `device` of `account` — ask it for a session. The answer comes as a message;
    /// the snapshot follows it (`Waiting` → `Connected`, or why not). Replaces a current session.
    pub fn connect_exit(&self, account: &AccountId, device: &DeviceId) -> OmniResult<ExitSnapshot> {
        let _ = self.ensure_runtime_profile_active("connect_exit")?;
        if !self.storage.proxy_feature_enabled()? {
            return Err(OmniError::InvalidInput("the proxy is off".into()));
        }
        let mesh = self.mesh_runtime().ok_or_else(|| OmniError::Transport("the mesh is not running".into()))?;
        let (_, dialog_key) = candidate_devices(&self.storage)?
            .into_iter()
            .find(|(candidate, _)| &candidate.account_id == account && &candidate.device_id == device)
            .ok_or_else(|| OmniError::InvalidInput("not an own device or an approved contact's".into()))?;
        let peer = dialog_node(&self.storage, account, &dialog_key)
            .ok_or_else(|| OmniError::Transport("no secure session with that device yet".into()))?;
        self.disconnect_exit_inner();
        let identity = Arc::new(TunnelIdentity::generate().map_err(|e| OmniError::Internal(format!("tunnel identity: {e}")))?);
        // The same port as last time, so an application set up once keeps working; a taken port
        // gives a free one, kept from now on.
        let mut kept = self.storage.exit_local_proxy()?;
        let listener = LocalProxy::bind(kept.port)?;
        let bound = listener.local_addr().map_err(|e| OmniError::Transport(format!("local proxy: {e}")))?.port();
        if bound != kept.port {
            kept.port = bound;
            self.storage.set_exit_local_proxy(&kept)?;
        }
        let mut session_id = [0u8; 8];
        session_id.copy_from_slice(&omni_crypto::generate_group_key()[..8]);
        let now = crate::current_unix_ms();
        let request = ExitSessionRequestV1 {
            session_id_hex: hex::encode(session_id),
            client_fingerprint_hex: hex::encode(identity.fingerprint()),
            expires_at_unix_ms: now + REQUEST_LIFETIME_MS,
            sent_at_unix_ms: now,
        };
        {
            let mut registry = exit_sessions();
            let profile = registry.entry(self.exit_db_path()).or_default();
            if profile.mesh.upgrade().is_none() {
                profile.mesh = Arc::downgrade(&mesh);
            }
            // The loop guard is live: served sessions read this port at dial time.
            profile.local_proxy_port.store(bound, Ordering::Relaxed);
            profile.client = Some(ClientSession {
                account: account.clone(),
                device: device.clone(),
                dialog_key: dialog_key.clone(),
                peer,
                session_id,
                identity,
                state: ExitClientState::Waiting,
                since_unix_ms: now,
                detail: None,
                endpoint: None,
                connection: Arc::new(Mutex::new(None)),
                proxy: None,
                listener: Some(listener),
                cancel: watch::channel(false).0,
                couriers_via_exit: kept.couriers_via_exit,
            });
        }
        let sent = {
            let _session_guard = crate::lock_app_session_guard(&self.session_lock)?;
            match self.storage.get_session_for_dialog(account, &dialog_key)? {
                Some(session) => send_exit_event(
                    &self.storage,
                    &self.transport,
                    &session,
                    &dialog_key,
                    &omni_types::LogicalEventEnvelopeV1::exit_session_request(request),
                    SecurityPayloadKind::ExitSessionRequest,
                ),
                None => Err(OmniError::Transport("no secure session with that device yet".into())),
            }
        };
        if let Err(error) = sent {
            set_client_state(&self.exit_db_path(), session_id, ExitClientState::Failed, Some(error.to_string()));
        }
        self.exit_snapshot()
    }

    fn disconnect_exit_inner(&self) -> bool {
        let (client, mesh) = {
            let mut registry = exit_sessions();
            let Some(profile) = registry.get_mut(&self.exit_db_path()) else {
                return false;
            };
            profile.local_proxy_port.store(0, Ordering::Relaxed);
            (profile.client.take(), profile.mesh())
        };
        let Some(client) = client else {
            return false;
        };
        let couriers_were_on_the_line = client.state == ExitClientState::Connected && client.couriers_via_exit;
        close_client_and_wait(client, mesh.as_ref());
        if couriers_were_on_the_line {
            // They go back to direct at once.
            restart_couriers(&self.exit_db_path());
        }
        true
    }

    /// A: stop going out through the device (the local proxy closes).
    pub fn disconnect_exit(&self) -> OmniResult<ExitSnapshot> {
        self.disconnect_exit_inner();
        self.exit_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_exit_proxy::read_policy;

    /// A session opening gets the profile's shared live policy and loop guard; it NEVER replaces the
    /// policy, so a session that read an old way during a save cannot put it back.
    #[test]
    fn opening_a_session_gets_the_shared_live_policy_and_never_replaces_it() {
        let db_path = format!("exit-policy-get-or-create-{}", std::process::id());
        let (policy, guard, _) = profile_serving(&db_path, &ExitWay::Direct);
        // A save replaces the live policy in place.
        let saved = Arc::new(ExitWay::LocalSocks5 {
            upstream: SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 2080)),
        });
        *policy.write().unwrap() = Arc::clone(&saved);
        // A session opened afterwards reads a stale `Direct` from storage; get-or-create must keep the save.
        let (again, guard_again, _) = profile_serving(&db_path, &ExitWay::Direct);
        assert!(
            matches!(&*read_policy(&again), ExitWay::LocalSocks5 { .. }),
            "the session open did not revert the saved policy"
        );
        assert!(Arc::ptr_eq(&guard, &guard_again), "the loop guard is shared with every session");
        clear_exit_sessions_for_profile(&db_path);
    }
}
