//! The proxy through a contact's device — `docs/architecture/friend-exit-proxy.md`: what runs inside
//! an open tunnel session, and (when the two are direct neighbours) on the hop's own bulk service
//! stream.
//!
//! Through a relay every connection of an application is one inner stream of the inner QUIC
//! connection (`omni_network::link_tunnel`). Between DIRECT neighbours the same connection rides the
//! `OEXS` bulk service stream instead: the hop's TLS already protects and authenticates A↔C, so the
//! inner QUIC layer is dropped. Its first bytes are the service tag `OEXS` (written and consumed by
//! the mesh), the session id (8 bytes), then an [`ExitOpen`] (the target as the application gave it —
//! a name or an address — and the port). The exit C checks it against its way out ([`ExitWay`]) and
//! its windows (`admit`, D1), dials, answers one [`ExitAnswer`] byte, and from `Ready` on carries
//! bytes both ways, each chunk admitted, until either side closes (a half-close passes through: the
//! rest of the answer still comes). A bulk open that fails or gives no answer falls back over the
//! inner tunnel once, and that session then skips the bulk lane for a minute.
//!
//! On the asking device A, [`LocalProxy`] listens on `127.0.0.1` for the user's applications: SOCKS5
//! (RFC 1928, no authentication) and, on the same port, a full HTTP proxy — `CONNECT` for Omni's own
//! couriers (the rendezvous helper's `OMNI_RENDEZVOUS_PROXY`) and plain absolute-form `http://`
//! requests for the Windows system proxy. There is no password: the listener is loopback-only and
//! lives only while connected, so another program on this computer cannot reach the contact's line
//! without the user turning the proxy on.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use omni_mesh_runtime::{is_bulk_busy, tunnel_quinn as quinn, BulkStream, TunnelSessionId};
use omni_types::{OmniError, OmniResult};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::watch;

use crate::app_proxy_rules::{normalize_ip, CompiledRules, ProxyNetwork, ProxyRuleAction, RuleContext, RuleDecision};

/// The version byte every [`ExitOpen`] starts with.
const OPEN_VERSION: u8 = 1;
/// A proxy stream carried as a bulk stream of the hop itself (A and C direct neighbours): the
/// service tag `OEXS`, then the session id (8 bytes), then the [`ExitOpen`] as on the tunnel. C
/// answers with the same [`ExitAnswer`] byte and carries raw bytes both ways.
pub(crate) const EXIT_STREAM_MAGIC: [u8; 4] = *b"OEXS";
/// How long C tries to reach a destination (or its upstream) — resolving the name included: the
/// system resolver takes 11 s to say a name does not exist (measured on Windows, 2026-11-29).
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// One address of a «Напрямую» connection on A gets this long before the next one is tried.
const DIRECT_ADDRESS_TIMEOUT: Duration = Duration::from_secs(3);
/// How long A waits for C's answer to an open (C's dial plus the path).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// How much is moved per admission.
const CHUNK_BYTES: usize = 16 * 1024;
/// How long a local client has for the WHOLE SOCKS5 or HTTP handshake — one budget over every read
/// until the request is parsed, not a fresh timeout per byte (a slow drip must not outlive it).
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);
/// The longest plain-HTTP request head the local proxy reads (origins may send large cookie sets).
const PLAIN_HEADER_MAX: usize = 64 * 1024;
/// The longest HTTP CONNECT header the local proxy reads.
const CONNECT_HEADER_MAX: usize = 8 * 1024;
/// How many local connections may be in their handshake at once (until the request is parsed; a
/// carried connection no longer counts). Each handshake holds a task and up to 64 KiB of header for
/// at most [`HANDSHAKE_DEADLINE`], so 256 bounds that memory and task count — a browser opens a few
/// tens at a time, and the desktop system proxy is shared by every program — while a long download
/// or a websocket never uses a place. Over it, a connection is closed at once.
const MAX_LOCAL_CLIENTS: usize = 256;
/// Where accept backoff starts and where it tops out (a listener error must never spin).
const ACCEPT_BACKOFF_MIN: Duration = Duration::from_millis(100);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(1);

/// What an application asked to reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitTarget {
    /// A name, as the application gave it (resolved at the exit, or handed on to its upstream).
    Name(String),
    Address(IpAddr),
}

impl ExitTarget {
    /// The key the exit's destination window counts by: kind, host and port.
    pub(crate) fn window_key(&self, port: u16) -> Vec<u8> {
        match self {
            Self::Name(name) => format!("n:{name}:{port}").into_bytes(),
            Self::Address(ip) => format!("a:{ip}:{port}").into_bytes(),
        }
    }
}

/// The first bytes of an inner stream: `[version][kind 1 name / 4 IPv4 / 6 IPv6][len][host][port BE]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExitOpen {
    pub(crate) target: ExitTarget,
    pub(crate) port: u16,
}

impl ExitOpen {
    pub(crate) fn encode(&self) -> OmniResult<Vec<u8>> {
        let mut out = vec![OPEN_VERSION];
        match &self.target {
            ExitTarget::Name(name) => {
                let name = normalize_name(name).ok_or_else(|| OmniError::InvalidInput("exit target: not a host name".into()))?;
                out.push(1);
                out.push(name.len() as u8);
                out.extend_from_slice(name.as_bytes());
            }
            ExitTarget::Address(IpAddr::V4(v4)) => {
                out.extend_from_slice(&[4, 4]);
                out.extend_from_slice(&v4.octets());
            }
            ExitTarget::Address(IpAddr::V6(v6)) => {
                out.extend_from_slice(&[6, 16]);
                out.extend_from_slice(&v6.octets());
            }
        }
        out.extend_from_slice(&self.port.to_be_bytes());
        Ok(out)
    }

    /// Read one open off `from`; anything malformed is `None` (sizes are checked before anything is
    /// allocated: the length is one byte).
    #[cfg(test)]
    pub(crate) async fn read<R: AsyncRead + Unpin>(from: &mut R) -> Option<Self> {
        let mut version = [0_u8; 1];
        from.read_exact(&mut version).await.ok()?;
        if version[0] != OPEN_VERSION {
            return None;
        }
        Self::read_after_version(from).await
    }

    /// The target and port of an open whose version byte is read already (also the address of a
    /// UDP frame, `app_exit_udp`).
    pub(crate) async fn read_after_version<R: AsyncRead + Unpin>(from: &mut R) -> Option<Self> {
        let mut head = [0_u8; 3];
        from.read_exact(&mut head[1..]).await.ok()?;
        let mut host = vec![0_u8; usize::from(head[2])];
        from.read_exact(&mut host).await.ok()?;
        let mut port = [0_u8; 2];
        from.read_exact(&mut port).await.ok()?;
        let target = match (head[1], host.len()) {
            (1, _) => classify_host(std::str::from_utf8(&host).ok()?)?,
            (4, 4) => ExitTarget::Address(IpAddr::from(<[u8; 4]>::try_from(host.as_slice()).ok()?)),
            (6, 16) => ExitTarget::Address(IpAddr::from(<[u8; 16]>::try_from(host.as_slice()).ok()?)),
            _ => return None,
        };
        Some(Self { target, port: u16::from_be_bytes(port) })
    }
}

/// What one proxy stream asks of the exit: a TCP connection to a destination, or a UDP association
/// (docs/decisions/proxy-full.md «UDP»). The first byte says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitRequest {
    Tcp(ExitOpen),
    Udp,
}

impl ExitRequest {
    pub(crate) async fn read<R: AsyncRead + Unpin>(from: &mut R) -> Option<Self> {
        let mut version = [0_u8; 1];
        from.read_exact(&mut version).await.ok()?;
        match version[0] {
            OPEN_VERSION => ExitOpen::read_after_version(from).await.map(Self::Tcp),
            crate::app_exit_udp::UDP_REQUEST => Some(Self::Udp),
            _ => None,
        }
    }
}

/// How a host string enters the system: anything a resolver reads numerically is an [`ExitTarget::Address`]
/// (dotted, shortened, decimal, octal, hex, IPv4-mapped, bracketed or bare IPv6, a zone id); otherwise a
/// normalised name. `None` — not a host at all. This is the ONE place a target is classified, so no
/// numeric form can reach the exit as a name and slip past the CIDR and public-only checks.
pub(crate) fn classify_host(host: &str) -> Option<ExitTarget> {
    let host = host.trim();
    if let Some(ip) = crate::app_proxy_rules::numeric_host(host) {
        return Some(ExitTarget::Address(ip));
    }
    Some(ExitTarget::Name(normalize_name(host)?))
}

/// A DNS name, lowercased, without a trailing dot: letters, digits, `-` and `.`, labels of 1–63, at
/// most 253 in all. An international name arrives in its ASCII (punycode) form, as applications send it.
pub(crate) fn normalize_name(name: &str) -> Option<String> {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        });
    valid.then_some(name)
}

/// The exit's one-byte answer to an open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ExitAnswer {
    Ready = 0,
    /// The exit does not let this out (its way out says no).
    NotAllowed = 1,
    /// Not a public address — the exit's own machine, its network, link-local, CGNAT and the like.
    DestinationRefused = 2,
    /// Over the exit's per-device window of destinations or bytes.
    OverLimit = 3,
    /// The exit could not reach the destination.
    Unreachable = 4,
    /// The exit's local upstream (a VPN client's SOCKS5) is not answering. No fallback to straight out.
    UpstreamDown = 5,
    BadRequest = 6,
}

impl ExitAnswer {
    fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Ready,
            1 => Self::NotAllowed,
            2 => Self::DestinationRefused,
            3 => Self::OverLimit,
            4 => Self::Unreachable,
            5 => Self::UpstreamDown,
            _ => Self::BadRequest,
        }
    }

    /// The SOCKS5 reply code an application gets for it (RFC 1928 §6).
    fn socks_reply(self) -> u8 {
        match self {
            Self::Ready => 0x00,
            Self::NotAllowed | Self::DestinationRefused | Self::OverLimit => 0x02,
            Self::Unreachable => 0x04,
            Self::UpstreamDown | Self::BadRequest => 0x01,
        }
    }

    /// The HTTP status line our CONNECT gives for it.
    fn http_reply(self) -> &'static str {
        match self {
            Self::Ready => "HTTP/1.1 200 Connection Established\r\n\r\n",
            Self::NotAllowed => "HTTP/1.1 403 Forbidden\r\nX-Omni-Exit: not-allowed\r\nContent-Length: 0\r\n\r\n",
            Self::DestinationRefused => "HTTP/1.1 403 Forbidden\r\nX-Omni-Exit: destination-refused\r\nContent-Length: 0\r\n\r\n",
            Self::OverLimit => "HTTP/1.1 429 Too Many Requests\r\nX-Omni-Exit: over-limit\r\nContent-Length: 0\r\n\r\n",
            Self::Unreachable => "HTTP/1.1 502 Bad Gateway\r\nX-Omni-Exit: unreachable\r\nContent-Length: 0\r\n\r\n",
            Self::UpstreamDown => "HTTP/1.1 502 Bad Gateway\r\nX-Omni-Exit: upstream-down\r\nContent-Length: 0\r\n\r\n",
            Self::BadRequest => "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
        }
    }
}

/// Is `ip` on the public internet — the only kind a contact may reach through the exit directly.
/// Refused: unspecified, loopback, private, link-local, CGNAT (100.64/10), benchmarking, documentation,
/// multicast, broadcast, reserved 240/4, IPv6 unique-local and link-local, and an IPv4 address wrapped
/// in IPv6 that is any of those.
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    // An IPv4 embedded in IPv6 (mapped, NAT64, 6to4, IPv4-compatible) is checked as that IPv4.
    let ip = normalize_ip(ip);
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 198 && (18..=19).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first == 0x2001 && v6.segments()[1] == 0x0db8)
                // Teredo carries an IPv4 hidden from this check, and so does the local-use NAT64
                // prefix (RFC 8215) whose IPv4 bits sit around the u-octet: neither is let out.
                || (first == 0x2001 && v6.segments()[1] == 0)
                || (first == 0x0064 && v6.segments()[1] == 0xff9b && v6.segments()[2] == 1))
        }
    }
}

/// How the exit lets a contact's connections out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExitWay {
    /// From this device: names are resolved here and only public addresses are dialed.
    Direct,
    /// Everything into a local SOCKS5 (a VPN client's); names go to it as names. Its upstream down —
    /// a clear error, never straight out instead.
    LocalSocks5 { upstream: SocketAddr },
}

/// The way a profile serves right now, shared by every stream of the profile. `set_exit_settings`
/// replaces the inner value; new streams read it and open ones keep their connection unless the
/// change sends them another way.
pub(crate) type LivePolicy = Arc<std::sync::RwLock<Arc<ExitWay>>>;

/// One proxy stream that is carrying bytes now (or is still dialing), so a change of the way out can
/// close the ones it reroutes. Removed when the stream ends.
pub(crate) struct ActiveStream {
    /// The route this stream runs on now, to cut it when a change sends it another way.
    pub(crate) route: ActiveRoute,
    pub(crate) cancel: watch::Sender<bool>,
}

/// Where an active stream sends its bytes now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveRoute {
    Direct,
    /// Through this local SOCKS5 (another port is another route: a switch of VPN client cuts too).
    Upstream(SocketAddr),
}

pub(crate) type ActiveStreams = Arc<std::sync::Mutex<HashMap<u64, ActiveStream>>>;

/// The profile's current local proxy port, shared: the loop guard reads it at dial time, so a port
/// bound after a session opened still counts. 0 — the local proxy is not listening.
pub(crate) type LoopGuard = Arc<AtomicU16>;

/// The port the profile's local proxy listens on now, if any.
pub(crate) fn loop_guard_port(guard: &LoopGuard) -> Option<u16> {
    match guard.load(Ordering::Relaxed) {
        0 => None,
        port => Some(port),
    }
}

static NEXT_ACTIVE_STREAM: AtomicU64 = AtomicU64::new(1);

/// How one admission of a chunk ended: carry it, wait (the owner's speed bucket has not refilled
/// yet — the wait is asynchronous, so other streams and the mesh keep running), or refuse it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Allow,
    Wait(Duration),
    Reject,
}

/// What the exit's side of one session knows: the live way out, the windows, and (tests only) whether
/// a loopback stand-in for the internet may be reached.
#[derive(Clone)]
pub(crate) struct ExitServing {
    /// The way this profile serves right now, shared by every session: `set_exit_settings` replaces
    /// it, so new streams read the current policy while open ones keep their connection.
    pub(crate) policy: LivePolicy,
    pub(crate) admit: Arc<dyn Fn(&[u8], u64) -> Admission + Send + Sync>,
    pub(crate) allow_loopback: bool,
    /// Names to addresses on the «directly» way ([`system_resolve`] outside tests).
    pub(crate) resolve: Resolver,
    /// The session's grant still stands. Taken down by a revocation, which then closes the
    /// connection; checked once more after the dial and before `Ready`, so a dial that was under way
    /// at the revocation hands nothing over.
    pub(crate) standing: Arc<std::sync::atomic::AtomicBool>,
    /// The profile's local proxy port (the loop guard), shared and read at dial time: an upstream at
    /// the port the local proxy listens on now is refused.
    pub(crate) loop_guard: LoopGuard,
    /// Streams carrying bytes now, for closing the ones a new way out reroutes.
    pub(crate) active: ActiveStreams,
}

/// Read the way a profile serves now (a poisoned lock still yields the value).
pub(crate) fn read_policy(policy: &LivePolicy) -> Arc<ExitWay> {
    policy.read().map(|way| Arc::clone(&way)).unwrap_or_else(|poison| Arc::clone(&poison.into_inner()))
}

/// A live policy holding `way`.
pub(crate) fn live_policy(way: ExitWay) -> LivePolicy {
    Arc::new(std::sync::RwLock::new(Arc::new(way)))
}

/// Close every active stream the (new) way out no longer runs as it does: a change between «directly»
/// and «through the local SOCKS5» cuts what runs the old way, so nothing keeps going out of the real IP
/// after a switch to the VPN (nor the other way round).
pub(crate) fn cancel_streams_now_blocked(active: &ActiveStreams, way: &ExitWay) {
    let Ok(streams) = active.lock() else {
        return;
    };
    let route = route_of(way);
    for stream in streams.values() {
        if stream.route != route {
            let _ = stream.cancel.send_replace(true);
        }
    }
}

/// The route a way sends every stream on.
fn route_of(way: &ExitWay) -> ActiveRoute {
    match way {
        ExitWay::Direct => ActiveRoute::Direct,
        ExitWay::LocalSocks5 { upstream } => ActiveRoute::Upstream(*upstream),
    }
}

/// Names to addresses (blocking; run off the runtime's workers).
pub(crate) type Resolver = Arc<dyn Fn(&str, u16) -> Vec<SocketAddr> + Send + Sync>;

/// The system resolver.
pub(crate) fn system_resolve() -> Resolver {
    Arc::new(|name, port| (name, port).to_socket_addrs().map(Iterator::collect).unwrap_or_default())
}

/// One half of a proxy stream, whatever carried it (the inner QUIC tunnel or the hop's bulk lane).
pub(crate) type ExitSend = Box<dyn AsyncWrite + Send + Unpin>;
pub(crate) type ExitRecv = Box<dyn AsyncRead + Send + Unpin>;

/// Serve every inner stream of an open tunnel session until it ends (or `cancel` fires). Returns the
/// bytes carried, both ways.
pub(crate) async fn serve_exit_connection(connection: quinn::Connection, serving: ExitServing, cancel: watch::Sender<bool>) -> u64 {
    let carried = Arc::new(std::sync::atomic::AtomicU64::new(0));
    while let Ok((send, recv)) = connection.accept_bi().await {
        let serving = serving.clone();
        let carried = Arc::clone(&carried);
        let cancel = cancel.subscribe();
        tokio::spawn(async move {
            crate::omni_app_trace_log("exit/stream", "via=tunnel");
            let moved = serve_exit_stream(Box::new(send), Box::new(recv), &serving, cancel).await;
            carried.fetch_add(moved, std::sync::atomic::Ordering::Relaxed);
        });
    }
    carried.load(std::sync::atomic::Ordering::Relaxed)
}

/// Serve one proxy stream: its first bytes are an [`ExitOpen`], checked against the exit's way and
/// windows; on `Ready` bytes are carried both ways until either side ends or `cancel` fires.
pub(crate) async fn serve_exit_stream(mut send: ExitSend, mut recv: ExitRecv, serving: &ExitServing, cancel: watch::Receiver<bool>) -> u64 {
    let Some(request) = ExitRequest::read(&mut recv).await else {
        let _ = send.write_all(&[ExitAnswer::BadRequest as u8]).await;
        let _ = send.shutdown().await;
        return 0;
    };
    serve_exit_request(send, recv, request, serving, cancel).await
}

/// Serve one proxy stream whose request is read: a TCP connection or a UDP association.
pub(crate) async fn serve_exit_request(
    send: ExitSend,
    recv: ExitRecv,
    request: ExitRequest,
    serving: &ExitServing,
    cancel: watch::Receiver<bool>,
) -> u64 {
    match request {
        ExitRequest::Tcp(open) => serve_exit_stream_after_open(send, recv, open, serving, cancel).await,
        ExitRequest::Udp => crate::app_exit_udp::serve_exit_udp(send, recv, serving, cancel).await,
    }
}

/// A stream's place among the exit's active streams, owned (for tasks that outlive a borrow): a way
/// change that reroutes it fires `stop`. Leaves the registry when dropped.
pub(crate) struct ActiveRegistration {
    active: ActiveStreams,
    id: u64,
    pub(crate) stop: watch::Receiver<bool>,
    pub(crate) route: ActiveRoute,
    pub(crate) way: Arc<ExitWay>,
}

impl ActiveRegistration {
    /// Register before the final decision, as a TCP stream does.
    pub(crate) fn new(serving: &ExitServing) -> Self {
        let (cancel, stop) = watch::channel(false);
        let id = NEXT_ACTIVE_STREAM.fetch_add(1, Ordering::Relaxed);
        let way = read_policy(&serving.policy);
        let route = route_of(&way);
        if let Ok(mut streams) = serving.active.lock() {
            streams.insert(id, ActiveStream { route, cancel });
        }
        Self { active: Arc::clone(&serving.active), id, stop, route, way }
    }

    /// Whether the way out has changed since (read after registering: see `serve_exit_stream_after_open`).
    pub(crate) fn rerouted(&self, serving: &ExitServing) -> bool {
        *self.stop.borrow() || route_of(&read_policy(&serving.policy)) != self.route
    }
}

impl Drop for ActiveRegistration {
    fn drop(&mut self) {
        if let Ok(mut streams) = self.active.lock() {
            streams.remove(&self.id);
        }
    }
}

/// Serve one proxy stream whose [`ExitOpen`] is already read (the hop bulk lane reads it before the
/// session check so it can call `established()` exactly then).
pub(crate) async fn serve_exit_stream_after_open(
    mut send: ExitSend,
    mut recv: ExitRecv,
    open: ExitOpen,
    serving: &ExitServing,
    cancel: watch::Receiver<bool>,
) -> u64 {
    let key = open.target.window_key(open.port);
    // Register BEFORE the final decision: a stream that is still deciding or dialing when the policy
    // changes must be reachable by `cancel_streams_now_blocked` and never hand anything over. The
    // entry leaves the registry when this function ends in any way (a dropped task included).
    let (stream_cancel, stream_stop) = watch::channel(false);
    let id = NEXT_ACTIVE_STREAM.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let planned_way = read_policy(&serving.policy);
    let route = route_of(&planned_way);
    if let Ok(mut streams) = serving.active.lock() {
        streams.insert(id, ActiveStream { route, cancel: stream_cancel });
    }
    let _registered = Registered { active: &serving.active, id };
    // A save writes the way and then cuts the registry. Read once more after registering: either the
    // save's cut already sees this entry, or this read sees the save's way.
    let rerouted = || route_of(&read_policy(&serving.policy)) != route;
    let refuse = |mut send: ExitSend, answer: ExitAnswer| async move {
        let _ = send.write_all(&[answer as u8]).await;
        let _ = send.shutdown().await;
        0
    };
    if refuses_single_label(&open, serving) {
        return refuse(send, ExitAnswer::NotAllowed).await;
    }
    if *stream_stop.borrow() || rerouted() {
        return refuse(send, ExitAnswer::NotAllowed).await;
    }
    // A cut while dialing (a way change, the session's end) drops the dial at once: no connection
    // goes out of the old way. A resolver call already running finishes, its result is not used.
    let mut stop = stream_stop.clone();
    let mut session_gone = cancel.clone();
    let dialed = tokio::select! {
        dialed = dial_out(&open, serving, &key, &planned_way) => dialed,
        _ = stop.wait_for(|stopped| *stopped) => Err(ExitAnswer::NotAllowed),
        _ = session_gone.wait_for(|gone| *gone) => Err(ExitAnswer::NotAllowed),
    };
    let outbound = match dialed {
        Ok(stream) => stream,
        Err(answer) => return refuse(send, answer).await,
    };
    // Once more, as things are after the dial: a way change or a revocation that happened while this
    // stream was dialing means nothing is handed over.
    let standing = serving.standing.load(std::sync::atomic::Ordering::SeqCst);
    if *stream_stop.borrow() || rerouted() || !standing {
        return refuse(send, ExitAnswer::NotAllowed).await;
    }
    if send.write_all(&[ExitAnswer::Ready as u8]).await.is_err() {
        return 0;
    }
    let (mut from_target, mut to_target) = outbound.into_split();
    let admit = &*serving.admit;
    let mut out_cancel = StreamCancel { session: cancel.clone(), stream: stream_stop.clone() };
    let mut back_cancel = StreamCancel { session: cancel, stream: stream_stop };
    let out = pump(&mut recv, &mut to_target, &key, admit, &mut out_cancel);
    let back = pump(&mut from_target, &mut send, &key, admit, &mut back_cancel);
    let (out, back) = tokio::join!(out, back);
    out + back
}

/// An active stream's place in the registry, given back when the stream's function ends however it
/// ends (returned, dropped with its task, or panicked).
struct Registered<'a> {
    active: &'a ActiveStreams,
    id: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        if let Ok(mut streams) = self.active.lock() {
            streams.remove(&self.id);
        }
    }
}

/// Names a contact never reaches through an exit: `localhost`, `*.localhost` and single-label names
/// (a search domain could point them at a local network, and through the local SOCKS5 the exit never
/// sees the address). Tests that stand a loopback destination in for the internet set `allow_loopback`.
fn refuses_single_label(open: &ExitOpen, serving: &ExitServing) -> bool {
    refuses_name(&open.target, serving)
}

/// See [`refuses_single_label`]; for a bare target (a UDP datagram's).
pub(crate) fn refuses_name(target: &ExitTarget, serving: &ExitServing) -> bool {
    let ExitTarget::Name(name) = target else {
        return false;
    };
    !serving.allow_loopback && (name == "localhost" || name.ends_with(".localhost") || !name.contains('.'))
}

/// Reach the target the way the exit lets out, or say why not. A refused name costs no quota (nor
/// any DNS): the refusal comes before the D1 destination charge.
async fn dial_out(
    open: &ExitOpen,
    serving: &ExitServing,
    key: &[u8],
    way: &Arc<ExitWay>,
) -> Result<tokio::net::TcpStream, ExitAnswer> {
    if !serving.standing.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(ExitAnswer::NotAllowed);
    }
    if refuses_single_label(open, serving) {
        return Err(ExitAnswer::NotAllowed);
    }
    // Only a destination that is allowed to go out takes a place in the new-destination rate.
    match (serving.admit)(key, 0) {
        Admission::Reject => return Err(ExitAnswer::OverLimit),
        Admission::Allow | Admission::Wait(_) => {}
    }
    let timeout_answer = match &**way {
        ExitWay::Direct => ExitAnswer::Unreachable,
        ExitWay::LocalSocks5 { .. } => ExitAnswer::UpstreamDown,
    };
    tokio::time::timeout(DIAL_TIMEOUT, reach(open, serving, way)).await.unwrap_or(Err(timeout_answer))
}

async fn reach(open: &ExitOpen, serving: &ExitServing, way: &ExitWay) -> Result<tokio::net::TcpStream, ExitAnswer> {
    match way {
        ExitWay::Direct => reach_direct(open, serving).await,
        ExitWay::LocalSocks5 { upstream } => {
            if loops_to_local_proxy(serving, *upstream) {
                return Err(ExitAnswer::UpstreamDown);
            }
            reach_upstream(open, serving, *upstream).await
        }
    }
}

/// Is `upstream` this profile's own local proxy (a proxy loop)? Read at dial time, so a port bound
/// after the session opened is still caught.
pub(crate) fn loops_to_local_proxy(serving: &ExitServing, upstream: SocketAddr) -> bool {
    upstream.ip().is_loopback() && loop_guard_port(&serving.loop_guard) == Some(upstream.port())
}

/// The addresses a name resolves to here (blocking resolver run off the runtime's workers).
pub(crate) async fn resolve_here(serving: &ExitServing, name: &str, port: u16) -> Vec<SocketAddr> {
    let (name, resolve) = (name.to_string(), Arc::clone(&serving.resolve));
    tokio::task::spawn_blocking(move || resolve(&name, port)).await.unwrap_or_default()
}

/// Dial directly: names resolved here, every address checked public, only checked addresses dialed
/// (no second resolution in between).
async fn reach_direct(open: &ExitOpen, serving: &ExitServing) -> Result<tokio::net::TcpStream, ExitAnswer> {
    let allow_loopback = serving.allow_loopback;
    let permitted = |ip: IpAddr| is_public_ip(ip) || (allow_loopback && ip.is_loopback());
    let targets: Vec<SocketAddr> = match &open.target {
        ExitTarget::Address(ip) => vec![SocketAddr::new(*ip, open.port)],
        ExitTarget::Name(name) => resolve_here(serving, name, open.port).await,
    };
    if targets.is_empty() {
        // The name did not resolve: nothing to refuse, nothing to reach.
        return Err(ExitAnswer::Unreachable);
    }
    let targets: Vec<SocketAddr> = targets.into_iter().filter(|addr| permitted(addr.ip())).collect();
    if targets.is_empty() {
        return Err(ExitAnswer::DestinationRefused);
    }
    for target in &targets {
        if let Ok(stream) = tokio::net::TcpStream::connect(target).await {
            let _ = stream.set_nodelay(true);
            return Ok(stream);
        }
    }
    Err(ExitAnswer::Unreachable)
}

/// Dial through the upstream SOCKS5: a name goes on as a name (its resolver and rules are the
/// upstream's); an address the application gave is still checked public here.
async fn reach_upstream(open: &ExitOpen, serving: &ExitServing, upstream: SocketAddr) -> Result<tokio::net::TcpStream, ExitAnswer> {
    if let ExitTarget::Address(ip) = &open.target {
        if !is_public_ip(*ip) && !(serving.allow_loopback && ip.is_loopback()) {
            return Err(ExitAnswer::DestinationRefused);
        }
    }
    socks5_connect(upstream, &open.target, open.port).await
}

/// CONNECT through a local SOCKS5 server without authentication (a VPN client's inbound).
async fn socks5_connect(upstream: SocketAddr, target: &ExitTarget, port: u16) -> Result<tokio::net::TcpStream, ExitAnswer> {
    let mut stream = tokio::net::TcpStream::connect(upstream).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    stream.write_all(&[5, 1, 0]).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    let mut choice = [0_u8; 2];
    stream.read_exact(&mut choice).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    if choice != [5, 0] {
        return Err(ExitAnswer::UpstreamDown);
    }
    let mut request = vec![5, 1, 0];
    match target {
        ExitTarget::Name(name) => {
            request.push(3);
            request.push(name.len() as u8);
            request.extend_from_slice(name.as_bytes());
        }
        ExitTarget::Address(IpAddr::V4(v4)) => {
            request.push(1);
            request.extend_from_slice(&v4.octets());
        }
        ExitTarget::Address(IpAddr::V6(v6)) => {
            request.push(4);
            request.extend_from_slice(&v6.octets());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    let mut reply = [0_u8; 4];
    stream.read_exact(&mut reply).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    let bound_len = match reply[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0_u8; 1];
            stream.read_exact(&mut len).await.map_err(|_| ExitAnswer::UpstreamDown)?;
            usize::from(len[0])
        }
        _ => return Err(ExitAnswer::UpstreamDown),
    };
    let mut bound = vec![0_u8; bound_len + 2];
    stream.read_exact(&mut bound).await.map_err(|_| ExitAnswer::UpstreamDown)?;
    match reply[1] {
        0 => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        2 => Err(ExitAnswer::NotAllowed),
        _ => Err(ExitAnswer::Unreachable),
    }
}

/// The two reasons a proxy stream stops: its session ended, or a policy change blocked its
/// destination (the per-stream cancel).
struct StreamCancel {
    session: watch::Receiver<bool>,
    stream: watch::Receiver<bool>,
}

impl StreamCancel {
    fn is_cancelled(&self) -> bool {
        *self.session.borrow() || *self.stream.borrow()
    }
}

/// The longest a chunk waits for the owner's speed bucket before it is tried again. The bucket's
/// burst is about a second of the rate, so the real wait is well under this; the cap only keeps a
/// misconfigured limit from holding a stream indefinitely.
const ADMISSION_WAIT_MAX: Duration = Duration::from_secs(2);

/// Move bytes `from` → `to` a chunk at a time, each chunk admitted first; ends (and half-closes
/// `to`) at the end of `from`, an error either side, a refused chunk, or either cancel. A chunk over
/// the owner's speed budget WAITS here — an async sleep that yields the mesh runtime to other tasks
/// and other origins — instead of cutting the stream (a FIN looks like a complete response).
async fn pump<R, W>(
    from: &mut R,
    to: &mut W,
    key: &[u8],
    admit: &(dyn Fn(&[u8], u64) -> Admission + Send + Sync),
    cancel: &mut StreamCancel,
) -> u64
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    let mut moved = 0_u64;
    let mut cancelled = false;
    'stream: loop {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let read = tokio::select! {
            biased;
            _ = cancel.session.wait_for(|ended| *ended) => { cancelled = true; break; }
            _ = cancel.stream.wait_for(|ended| *ended) => { cancelled = true; break; }
            read = from.read(&mut buffer) => match read {
                Ok(read) if read > 0 => read,
                _ => break,
            },
        };
        // Admission may ask this chunk to wait for the speed bucket. The wait is a sleep on this
        // stream's task only: it holds no lock, so other streams and the mesh keep running.
        loop {
            match admit(key, read as u64) {
                Admission::Allow => break,
                Admission::Reject => break 'stream,
                Admission::Wait(wait) => {
                    let wait = wait.min(ADMISSION_WAIT_MAX);
                    tokio::select! {
                        biased;
                        _ = cancel.session.wait_for(|ended| *ended) => { cancelled = true; break 'stream; }
                        _ = cancel.stream.wait_for(|ended| *ended) => { cancelled = true; break 'stream; }
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
        // The write is cancelled with the session too: a peer that stops reading cannot hold the
        // stream after the session ends. On cancel the stream is dropped; a quinn send stream and a
        // TCP hop bulk writer both finish what is already queued and then send FIN (they are not
        // flushed to the peer's application, and no more is written here).
        tokio::select! {
            biased;
            _ = cancel.session.wait_for(|ended| *ended) => { cancelled = true; break; }
            _ = cancel.stream.wait_for(|ended| *ended) => { cancelled = true; break; }
            written = to.write_all(&buffer[..read]) => {
                if written.is_err() {
                    break;
                }
            }
        }
        moved += read as u64;
    }
    if !cancelled {
        let _ = to.shutdown().await;
    }
    moved
}

// --- the asking device: the local proxy --------------------------------------------------------

/// How long a session skips the bulk lane after a bulk open failed or gave no answer.
const BULK_SKIP_AFTER_FAILURE: Duration = Duration::from_secs(60);

/// Where the local proxy's connections go: the session's inner connection while it is up.
pub(crate) type TunnelConnection = Arc<dyn Fn() -> Option<quinn::Connection> + Send + Sync>;

/// Which lane a proxy stream took (`exit/stream via=…`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExitLane {
    Tunnel,
    Bulk,
}

impl ExitLane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tunnel => "tunnel",
            Self::Bulk => "bulk",
        }
    }
}

/// How A opens one proxy stream to its exit: over the hop's bulk lane when the exit is a direct
/// neighbour (one TLS layer, the hop's own), the inner QUIC tunnel otherwise (through a relay the
/// inner QUIC is what protects A↔C). `session_id` tags a bulk stream with its session; `cancel`
/// ends every stream of a session that goes away.
#[derive(Clone)]
pub(crate) struct ExitRoute {
    tunnel: TunnelConnection,
    direct: Option<Arc<dyn Fn() -> Option<BulkStream> + Send + Sync>>,
    session_id: TunnelSessionId,
    cancel: watch::Sender<bool>,
    /// Set when a bulk open failed or timed out: this session skips the bulk lane until then.
    bulk_skip_until: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// The profile's rules, live: which connections go through the friend, directly or nowhere.
    local: LocalRules,
    /// The couriers' one-time sign (`Proxy-Authorization` user `omni-courier`, this as the password):
    /// a connection that shows it goes through the friend past the rules. New for each local proxy.
    courier_token: Arc<str>,
    /// The port the local proxy listens on (a direct connection back to it is a loop). 0 until it
    /// starts.
    own_port: u16,
}

/// The courier sign's user name in `Proxy-Authorization`.
const COURIER_USER: &str = "omni-courier";

/// A's rules, live (docs/decisions/proxy-rules-on-the-client.md). A connection is decided and
/// registered under the read lock; a save swaps the rules and re-decides every registered connection
/// under the write lock. So each connection is either seen by the save (and closed if its action
/// changed) or decided by the new rules.
#[derive(Clone)]
pub(crate) struct LocalRules {
    rules: Arc<std::sync::RwLock<Arc<CompiledRules>>>,
    connections: Arc<std::sync::Mutex<HashMap<u64, LocalConnection>>>,
    /// The latest destinations, newest last (one entry per host, port and network).
    recent: Arc<std::sync::Mutex<std::collections::VecDeque<RecentDestination>>>,
}

struct LocalConnection {
    target: ExitTarget,
    context: RuleContext,
    action: ProxyRuleAction,
    /// Where a «Напрямую» connection went (a later block of that address closes it).
    peer: Option<IpAddr>,
    cancel: watch::Sender<bool>,
}

/// Whether `rules` still let `connection` run as it does.
fn still_allowed(rules: &CompiledRules, target: &ExitTarget, context: &RuleContext, action: ProxyRuleAction, peer: Option<IpAddr>) -> bool {
    let decision = rules.decide(target, context);
    decision.action == action
        && !(action == ProxyRuleAction::Direct && peer.is_some_and(|ip| rules.blocks_resolved(decision.rule_index, ip, context)))
}

/// How many recent destinations the local proxy remembers for the editor's suggestions.
const RECENT_DESTINATIONS: usize = 200;

/// One destination the local proxy decided lately (the rules editor suggests from these). In memory
/// only, with the proxy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecentDestination {
    pub host: String,
    pub port: u16,
    pub network: ProxyNetwork,
    pub program: Option<String>,
    pub action: ProxyRuleAction,
    /// The deciding rule (from 0); `None` — «Всё остальное».
    pub rule_index: Option<usize>,
}

pub(crate) fn host_text(target: &ExitTarget) -> String {
    match target {
        ExitTarget::Name(name) => name.clone(),
        ExitTarget::Address(ip) => ip.to_string(),
    }
}

static NEXT_LOCAL_CONNECTION: AtomicU64 = AtomicU64::new(1);

impl LocalRules {
    pub(crate) fn new(rules: CompiledRules) -> Self {
        Self { rules: Arc::new(std::sync::RwLock::new(Arc::new(rules))), connections: Arc::default(), recent: Arc::default() }
    }

    /// The rules in force now.
    pub(crate) fn current(&self) -> Arc<CompiledRules> {
        Arc::clone(&self.rules.read().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Remember a decided destination for the editor (a repeat moves to the end).
    pub(crate) fn remember(&self, target: &ExitTarget, context: &RuleContext, program: Option<&str>, decision: RuleDecision) {
        let entry = RecentDestination {
            host: host_text(target),
            port: context.port.unwrap_or(0),
            network: context.network,
            program: program.map(str::to_string),
            action: decision.action,
            rule_index: decision.rule_index,
        };
        let mut recent = self.recent.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        recent.retain(|seen| !(seen.host == entry.host && seen.port == entry.port && seen.network == entry.network));
        if recent.len() >= RECENT_DESTINATIONS {
            recent.pop_front();
        }
        recent.push_back(entry);
    }

    /// The remembered destinations, newest first.
    pub(crate) fn recent(&self) -> Vec<RecentDestination> {
        self.recent.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().rev().cloned().collect()
    }

    /// Put `rules` in force: new connections are decided by them at once, and an open connection
    /// whose action they change is closed.
    pub(crate) fn replace(&self, rules: CompiledRules) {
        let mut current = self.rules.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        *current = Arc::new(rules);
        let connections = self.connections.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut closed = 0_usize;
        for connection in connections.values() {
            if !still_allowed(&current, &connection.target, &connection.context, connection.action, connection.peer) {
                let _ = connection.cancel.send_replace(true);
                closed += 1;
            }
        }
        crate::omni_app_trace_log("exit/rule", &format!("rules replaced open={} closed={closed}", connections.len()));
    }

    /// Decide `target` and register the connection, both under the read lock (see the type).
    fn decide_and_register(&self, target: &ExitTarget, context: &RuleContext) -> (Arc<CompiledRules>, RuleDecision, LocalRegistered) {
        let rules = self.rules.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let decision = rules.decide(target, context);
        let (cancel, stop) = watch::channel(false);
        let id = NEXT_LOCAL_CONNECTION.fetch_add(1, Ordering::Relaxed);
        self.connections.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(
            id,
            LocalConnection { target: target.clone(), context: context.clone(), action: decision.action, peer: None, cancel },
        );
        (Arc::clone(&rules), decision, LocalRegistered { connections: Arc::clone(&self.connections), id, stop })
    }

    /// Note where a «Напрямую» connection went, and whether the rules in force now still let it run
    /// (a save during the dial is seen here or sees this address, under the same locks as above).
    fn note_peer(&self, registered: &LocalRegistered, target: &ExitTarget, context: &RuleContext, ip: IpAddr) -> bool {
        let rules = self.rules.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(connection) = self
            .connections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&registered.id)
        {
            connection.peer = Some(ip);
        }
        still_allowed(&rules, target, context, ProxyRuleAction::Direct, Some(ip))
    }
}

/// A local connection's place among the ones a rules change re-decides; it leaves when dropped.
struct LocalRegistered {
    connections: Arc<std::sync::Mutex<HashMap<u64, LocalConnection>>>,
    id: u64,
    stop: watch::Receiver<bool>,
}

impl Drop for LocalRegistered {
    fn drop(&mut self) {
        self.connections.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&self.id);
    }
}

/// One connection of the local proxy as the rules (or the courier sign) opened it: the answer for the
/// application, the stream, and what ends it early (a rules change that sends it elsewhere). Keep it
/// alive while carrying: dropping it closes the connection's place.
pub(crate) struct LocalConnected {
    pub(crate) answer: ExitAnswer,
    pub(crate) stream: Option<(ExitSend, ExitRecv)>,
    stop: watch::Receiver<bool>,
    _registered: Option<LocalRegistered>,
    _keep: Option<watch::Sender<bool>>,
}

impl LocalConnected {
    fn unregistered(answer: ExitAnswer, stream: Option<(ExitSend, ExitRecv)>) -> Self {
        let (keep, stop) = watch::channel(false);
        Self { answer, stream, stop, _registered: None, _keep: Some(keep) }
    }

    /// Fires when a rules change closes this connection.
    pub(crate) fn stop(&self) -> watch::Receiver<bool> {
        self.stop.clone()
    }
}

impl ExitRoute {
    pub(crate) fn new(
        tunnel: TunnelConnection,
        direct: Option<Arc<dyn Fn() -> Option<BulkStream> + Send + Sync>>,
        session_id: TunnelSessionId,
        cancel: watch::Sender<bool>,
    ) -> Self {
        let token = hex::encode(omni_crypto::random_bytes(16).unwrap_or_else(|_| {
            // No randomness: a sign nobody can show (couriers then go by the rules like anything else).
            Vec::new()
        }));
        Self {
            tunnel,
            direct,
            session_id,
            cancel,
            bulk_skip_until: Arc::new(std::sync::Mutex::new(None)),
            local: LocalRules::new(CompiledRules::everything(ProxyRuleAction::ViaFriend)),
            courier_token: Arc::from(token),
            own_port: 0,
        }
    }

    /// The profile's live rules instead of «everything through the friend».
    pub(crate) fn with_rules(mut self, local: LocalRules) -> Self {
        self.local = local;
        self
    }

    /// Whether a request's `Proxy-Authorization` shows this proxy's courier sign.
    fn is_courier(&self, authorization: Option<&str>) -> bool {
        if self.courier_token.is_empty() {
            return false;
        }
        let Some(credentials) = authorization.and_then(basic_credentials) else {
            return false;
        };
        let expected = format!("{COURIER_USER}:{}", self.courier_token);
        constant_time_eq(credentials.as_bytes(), expected.as_bytes())
    }

    /// Decide and open one connection of the local proxy. The courier sign goes through the friend
    /// past the rules; otherwise the first matching rule (or «Всё остальное») chooses: through the
    /// friend (the name stays a name), directly from this device, or refused. Never a fallback: a
    /// friend that cannot be reached is an error, not a direct connection.
    pub(crate) async fn connect(&self, open: &ExitOpen, courier: bool, client: Option<SocketAddr>) -> LocalConnected {
        if courier {
            crate::omni_app_trace_log("exit/rule", "courier via=friend");
            let (answer, stream) = self.open(open).await;
            return LocalConnected::unregistered(answer, stream);
        }
        let program = self.program_of(client).await;
        let context = RuleContext::new(open.port, ProxyNetwork::Tcp, program.as_deref());
        let (rules, decision, registered) = self.local.decide_and_register(&open.target, &context);
        self.local.remember(&open.target, &context, program.as_deref(), decision);
        let rule = decision.rule_index.map_or_else(|| "otherwise".to_string(), |index| (index + 1).to_string());
        crate::omni_app_trace_log("exit/rule", &format!("rule={rule} action={:?}", decision.action));
        let (answer, stream) = match decision.action {
            ProxyRuleAction::Block => (ExitAnswer::NotAllowed, None),
            ProxyRuleAction::ViaFriend => self.open(open).await,
            ProxyRuleAction::Direct => {
                let mut stop = registered.stop.clone();
                let dialed = tokio::select! {
                    dialed = dial_direct(open, &rules, decision, &context, self.own_port) => dialed,
                    _ = stop.wait_for(|stopped| *stopped) => Err(ExitAnswer::NotAllowed),
                };
                match dialed {
                    Ok(stream) => {
                        let allowed = stream
                            .peer_addr()
                            .is_ok_and(|peer| self.local.note_peer(&registered, &open.target, &context, normalize_ip(peer.ip())));
                        if allowed {
                            let (from, to) = stream.into_split();
                            (ExitAnswer::Ready, Some((Box::new(to) as ExitSend, Box::new(from) as ExitRecv)))
                        } else {
                            (ExitAnswer::NotAllowed, None)
                        }
                    }
                    Err(answer) => (answer, None),
                }
            }
        };
        // A rules change while this was opening closes it before anything is handed over.
        if *registered.stop.borrow() {
            return LocalConnected::unregistered(ExitAnswer::NotAllowed, None);
        }
        LocalConnected { answer, stream, stop: registered.stop.clone(), _registered: Some(registered), _keep: None }
    }

    /// The program at the other end of a local client's connection, looked up only while some rule
    /// looks at programs (a system table read, off the runtime's workers).
    pub(crate) async fn program_of(&self, client: Option<SocketAddr>) -> Option<String> {
        let client = client?;
        if !self.local.current().needs_process() {
            return None;
        }
        tokio::task::spawn_blocking(move || crate::app_proxy_process::program_of_client(client)).await.ok().flatten()
    }

    /// The live rules of this proxy.
    pub(crate) fn rules(&self) -> &LocalRules {
        &self.local
    }

    /// The port the local proxy listens on (0 until it starts).
    pub(crate) fn own_port(&self) -> u16 {
        self.own_port
    }

    /// Open a UDP association stream to the exit (the same lanes as a TCP stream).
    pub(crate) async fn open_udp(&self) -> (ExitAnswer, Option<(ExitSend, ExitRecv)>) {
        let (answer, stream, lane) = self.open_encoded(&[crate::app_exit_udp::UDP_REQUEST]).await;
        crate::omni_app_trace_log("exit/stream", &format!("udp via={} answer={answer:?}", lane.as_str()));
        (answer, stream)
    }

    /// A fresh signal for one stream (the session's `cancel` is fired when it ends).
    pub(crate) fn cancellation(&self) -> watch::Receiver<bool> {
        self.cancel.subscribe()
    }

    /// Whether this session is still skipping the bulk lane after a failure.
    fn bulk_skipped(&self) -> bool {
        self.bulk_skip_until
            .lock()
            .ok()
            .and_then(|until| *until)
            .is_some_and(|at| std::time::Instant::now() < at)
    }

    /// Stop trying the bulk lane for this session for [`BULK_SKIP_AFTER_FAILURE`].
    fn skip_bulk_for_a_while(&self) {
        if let Ok(mut until) = self.bulk_skip_until.lock() {
            *until = Some(std::time::Instant::now() + BULK_SKIP_AFTER_FAILURE);
        }
    }

    /// Open one proxy stream and wait for the exit's answer, logging the lane it took. A bulk lane is
    /// tried first when the exit is a direct neighbour; a bulk open that fails, times out, or gives
    /// no answer byte falls back over the tunnel ONCE, and bulk is then skipped for the session for
    /// [`BULK_SKIP_AFTER_FAILURE`]. `(answer, stream)`; `None` — no stream.
    async fn open(&self, open: &ExitOpen) -> (ExitAnswer, Option<(ExitSend, ExitRecv)>) {
        let (answer, stream, lane) = self.open_lane(open).await;
        crate::omni_app_trace_log("exit/stream", &format!("via={} answer={answer:?}", lane.as_str()));
        (answer, stream)
    }

    async fn open_lane(&self, open: &ExitOpen) -> (ExitAnswer, Option<(ExitSend, ExitRecv)>, ExitLane) {
        let Ok(request) = open.encode() else {
            return (ExitAnswer::BadRequest, None, ExitLane::Tunnel);
        };
        self.open_encoded(&request).await
    }

    /// Open a stream that starts with `request` (an encoded open or the UDP request byte).
    async fn open_encoded(&self, request: &[u8]) -> (ExitAnswer, Option<(ExitSend, ExitRecv)>, ExitLane) {
        if let Some(direct) = &self.direct {
            if !self.bulk_skipped() {
                let opener = Arc::clone(direct);
                let opened = tokio::task::spawn_blocking(move || opener()).await.ok().flatten();
                if let Some(BulkStream { mut send, mut recv }) = opened {
                    let mut head = Vec::with_capacity(self.session_id.len() + request.len());
                    head.extend_from_slice(&self.session_id);
                    head.extend_from_slice(request);
                    if send.write_all(&head).await.is_ok() {
                        match wait_answer(&mut recv).await {
                            Ok(answer) => return (answer, Some((send, recv)), ExitLane::Bulk),
                            Err(error) if is_bulk_busy(&error) => {
                                // C's proxy budget has no place: this one connection goes over the
                                // tunnel, and the session keeps the bulk lane for the next one.
                            }
                            Err(_) => {
                                // No answer in time: close the bulk stream first (C then closes its
                                // target), fall back once and skip the lane for a while.
                                let _ = send.shutdown().await;
                                self.skip_bulk_for_a_while();
                            }
                        }
                    } else {
                        // The bulk stream opened but the request could not be written.
                        self.skip_bulk_for_a_while();
                    }
                } else {
                    // The bulk open itself failed or timed out.
                    self.skip_bulk_for_a_while();
                }
            }
        }
        self.open_tunnel(request).await
    }

    async fn open_tunnel(&self, request: &[u8]) -> (ExitAnswer, Option<(ExitSend, ExitRecv)>, ExitLane) {
        let Some(connection) = (self.tunnel)() else {
            return (ExitAnswer::Unreachable, None, ExitLane::Tunnel);
        };
        let Ok((mut send, mut recv)) = connection.open_bi().await else {
            return (ExitAnswer::Unreachable, None, ExitLane::Tunnel);
        };
        if send.write_all(request).await.is_err() {
            return (ExitAnswer::Unreachable, None, ExitLane::Tunnel);
        }
        match wait_answer(&mut recv).await {
            Ok(answer) => (answer, Some((Box::new(send), Box::new(recv))), ExitLane::Tunnel),
            Err(_) => (ExitAnswer::Unreachable, None, ExitLane::Tunnel),
        }
    }
}

/// Read the exit's one-byte answer off a stream, or an error if it does not come in time (or the
/// in-band bulk lane answer was `busy`/unknown).
async fn wait_answer<R: AsyncRead + Unpin + ?Sized>(recv: &mut R) -> std::io::Result<ExitAnswer> {
    let mut answer = [0_u8; 1];
    match tokio::time::timeout(ANSWER_TIMEOUT, recv.read_exact(&mut answer)).await {
        Ok(Ok(_)) => Ok(ExitAnswer::from_byte(answer[0])),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "no exit answer in time")),
    }
}

/// The local proxy on `127.0.0.1`. Lives while the user is connected through a device. Dropping it
/// only tells the accept loop to stop (it never blocks, so it is safe under a lock and on a runtime
/// worker); [`close`](Self::close) also waits until the listener is gone, for the one who is about to
/// bind the kept port again.
pub(crate) struct LocalProxy {
    addr: SocketAddr,
    stop: tokio::sync::watch::Sender<bool>,
    /// Signalled (or disconnected) once the accept task has dropped the listener.
    closed: std::sync::mpsc::Receiver<()>,
    /// Connections refused over [`MAX_LOCAL_CLIENTS`] handshakes at once (diagnostics and the cap test).
    refused: Arc<std::sync::atomic::AtomicU64>,
    /// The couriers' sign for this proxy (in [`Self::http_proxy_url`]).
    #[cfg_attr(target_os = "android", allow(dead_code))] // the phone's courier takes no proxy
    courier_token: Arc<str>,
}

impl LocalProxy {
    /// Bind `127.0.0.1:port`, or any free port when that one is taken (or `port` is 0). Blocking: the
    /// caller learns the port before the session is up. The kept port is bound with
    /// `SO_EXCLUSIVEADDRUSE` on Windows, so no other socket can silently share it; a port the previous
    /// listener is still closing is waited for (up to [`REBIND_WAIT`]) instead of being given up at
    /// once. Never call it on a runtime worker.
    pub(crate) fn bind(port: u16) -> OmniResult<std::net::TcpListener> {
        match bind_loopback_waiting(port) {
            Ok(listener) => Ok(listener),
            Err(error) if port != 0 => {
                crate::omni_app_trace_log(
                    "exit/proxy",
                    &format!("kept port {port} cannot be bound ({error}); taking a free one"),
                );
                bind_loopback(0).map_err(|e| OmniError::Transport(format!("local proxy: {e}")))
            }
            Err(error) => Err(OmniError::Transport(format!("local proxy: {error}"))),
        }
    }

    /// Serve on `listener` (from [`bind`](Self::bind)) on the current tokio runtime. No password: the
    /// listener is loopback-only.
    pub(crate) fn start(listener: std::net::TcpListener, route: ExitRoute) -> OmniResult<Self> {
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| OmniError::Transport(format!("local proxy: {e}")))?;
        let addr = listener.local_addr().map_err(|e| OmniError::Transport(format!("local proxy: {e}")))?;
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        // The accept task signals this when it has dropped the listener; `Drop` waits for it so the
        // port is free before a reconnect tries to bind it. A runtime that is already gone drops the
        // sender, which ends the wait at once.
        let (closed_tx, closed) = std::sync::mpsc::channel();
        let mut route = route;
        route.own_port = addr.port();
        let courier_token = Arc::clone(&route.courier_token);
        let route = Arc::new(route);
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_LOCAL_CLIENTS));
        let refused = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let refused_in_task = Arc::clone(&refused);
        tokio::spawn(async move {
            let mut backoff = ACCEPT_BACKOFF_MIN;
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    accepted = listener.accept() => accepted,
                };
                let socket = match accepted {
                    Ok((socket, _)) => {
                        backoff = ACCEPT_BACKOFF_MIN;
                        socket
                    }
                    Err(_) => {
                        // A listener error (resource exhaustion, a reset) waits a little and retries,
                        // doubling up to a second: never a spin.
                        tokio::select! {
                            biased;
                            _ = stopped.changed() => break,
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(ACCEPT_BACKOFF_MAX);
                        continue;
                    }
                };
                match Arc::clone(&permits).try_acquire_owned() {
                    Ok(permit) => {
                        let route = Arc::clone(&route);
                        tokio::spawn(async move {
                            // The place is released once the handshake is over (inside the call).
                            let _ = serve_local_client(socket, &route, permit).await;
                        });
                    }
                    Err(_) => {
                        refused_in_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        drop(socket);
                    }
                }
            }
            drop(listener);
            let _ = closed_tx.send(());
        });
        Ok(Self { addr, stop, closed, refused, courier_token })
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Tell the accept loop to stop. Does not wait.
    fn stop_listening(&self) {
        let _ = self.stop.send_replace(true);
    }

    /// Stop and wait (bounded) until the listener is gone, so the port can be bound again. Blocking:
    /// call it from a plain thread, never from a runtime worker or under a lock.
    pub(crate) fn close(self) {
        self.stop_listening();
        // A runtime that is already gone dropped the sender, which ends the wait at once.
        let _ = self.closed.recv_timeout(Duration::from_secs(2));
    }

    /// The couriers' HTTP proxy URL (`OMNI_RENDEZVOUS_PROXY`): this proxy with the courier sign, so
    /// their connections go through the friend past the rules.
    #[cfg_attr(target_os = "android", allow(dead_code))] // the phone's courier takes no proxy
    pub(crate) fn http_proxy_url(&self) -> String {
        format!("http://{COURIER_USER}:{}@{}", self.courier_token, self.addr)
    }
}

impl Drop for LocalProxy {
    fn drop(&mut self) {
        self.stop_listening();
        let refused = self.refused.load(std::sync::atomic::Ordering::Relaxed);
        if refused > 0 {
            crate::omni_app_trace_log("exit/proxy", &format!("{refused} local connections were closed over the cap of {MAX_LOCAL_CLIENTS}"));
        }
    }
}

/// How long a rebind of the kept port waits for the previous listener to finish closing.
const REBIND_WAIT: Duration = Duration::from_secs(2);

/// [`bind_loopback`], retried while the port is still held — by the listener of the session just
/// ended, whose accept loop drops it a moment after it was told to stop. A kept port (`port != 0`)
/// only; a port that stays taken is the caller's to give up on.
fn bind_loopback_waiting(port: u16) -> std::io::Result<std::net::TcpListener> {
    let started = std::time::Instant::now();
    loop {
        match bind_loopback(port) {
            Err(error)
                if port != 0
                    && matches!(error.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied)
                    && started.elapsed() < REBIND_WAIT =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

/// Bind the local proxy's loopback listener, exclusive on Windows.
fn bind_loopback(port: u16) -> std::io::Result<std::net::TcpListener> {
    #[cfg(windows)]
    {
        use socket2::{Domain, Protocol, Socket, Type};
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        set_exclusive_address_use(&socket)?;
        let address = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        socket.bind(&address.into())?;
        socket.listen(1024)?;
        socket.set_nonblocking(true)?;
        Ok(socket.into())
    }
    #[cfg(not(windows))]
    {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
        listener.set_nonblocking(true)?;
        Ok(listener)
    }
}

/// `SO_EXCLUSIVEADDRUSE` is not exposed by `socket2`; set it on the raw socket before `bind`.
#[cfg(windows)]
fn set_exclusive_address_use(socket: &socket2::Socket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(socket: usize, level: i32, optname: i32, optval: *const i8, optlen: i32) -> i32;
    }
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_EXCLUSIVEADDRUSE: i32 = -5;
    let enabled: i32 = 1;
    // SAFETY: a valid socket and a pointer/size pair describing one live `i32`.
    let result = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            &enabled as *const i32 as *const i8,
            std::mem::size_of::<i32>() as i32,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// «Напрямую» from A: a name is resolved by this device's DNS, and every address it gives is checked
/// against the address lines of «Блокировать» rules standing before the rule that chose «Напрямую»;
/// the connection goes to a checked address. A connection back to the local proxy itself (loopback or
/// unspecified, at its port) is a loop and refused. The proxy listens on loopback only, so another
/// own address cannot reach it.
async fn dial_direct(
    open: &ExitOpen,
    rules: &CompiledRules,
    decision: RuleDecision,
    context: &RuleContext,
    own_port: u16,
) -> Result<tokio::net::TcpStream, ExitAnswer> {
    let attempt = async {
        let resolved: Vec<SocketAddr> = match &open.target {
            ExitTarget::Address(ip) => vec![SocketAddr::new(*ip, open.port)],
            ExitTarget::Name(name) => {
                tokio::net::lookup_host((name.as_str(), open.port)).await.map_err(|_| ExitAnswer::Unreachable)?.collect()
            }
        };
        if resolved.is_empty() {
            return Err(ExitAnswer::Unreachable);
        }
        let mut answer = ExitAnswer::Unreachable;
        let mut tried = 0_usize;
        for address in resolved {
            let ip = normalize_ip(address.ip());
            let blocked = matches!(open.target, ExitTarget::Name(_)) && rules.blocks_resolved(decision.rule_index, ip, context);
            let looped = own_port != 0 && address.port() == own_port && (ip.is_loopback() || ip.is_unspecified());
            if blocked || looped {
                if tried == 0 {
                    answer = ExitAnswer::NotAllowed;
                }
                continue;
            }
            tried += 1;
            answer = ExitAnswer::Unreachable;
            // Each address gets its own short try: a dead first address (an IPv6 path that drops
            // everything) must not use up the whole budget before a working one is tried.
            if let Ok(Ok(stream)) = tokio::time::timeout(DIRECT_ADDRESS_TIMEOUT, tokio::net::TcpStream::connect(address)).await {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
        }
        Err(answer)
    };
    tokio::time::timeout(DIAL_TIMEOUT, attempt).await.unwrap_or(Err(ExitAnswer::Unreachable))
}

/// `user:password` of a `Basic` proxy authorization value.
fn basic_credentials(value: &str) -> Option<String> {
    use base64::Engine as _;
    let (scheme, encoded) = value.trim().split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD.decode(encoded.trim()).ok()?;
    String::from_utf8(decoded).ok()
}

/// Equal without telling, by timing, how much of it was right.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && left.iter().zip(right).fold(0_u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// The value of a request head's `Proxy-Authorization` header, if it has one.
fn proxy_authorization(header: &str) -> Option<&str> {
    header.split('\n').skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("proxy-authorization").then(|| value.trim())
    })
}

async fn serve_local_client(mut socket: tokio::net::TcpStream, route: &ExitRoute, handshake_place: tokio::sync::OwnedSemaphorePermit) -> OmniResult<u64> {
    let _ = socket.set_nodelay(true);
    // One budget for the whole handshake: every read below is bounded by this same instant.
    let deadline = tokio::time::Instant::now() + HANDSHAKE_DEADLINE;
    let mut first = [0_u8; 1];
    tokio::time::timeout_at(deadline, socket.read_exact(&mut first))
        .await
        .map_err(|_| OmniError::Transport("local proxy: no greeting in time".into()))?
        .map_err(|e| OmniError::Transport(format!("local proxy: {e}")))?;
    // SOCKS5 starts with 0x05; every HTTP method starts with its first letter (`C` of CONNECT too),
    // so anything else is parsed as an HTTP request.
    if first[0] == 0x05 {
        serve_socks5(socket, route, deadline, handshake_place).await
    } else {
        serve_http(socket, first[0], route, deadline, handshake_place).await
    }
}

/// SOCKS5 (RFC 1928): CONNECT, and UDP ASSOCIATE (`app_exit_udp`); BIND is refused. No
/// authentication: method 0x00 is offered. An application still configured with the old
/// username/password offers only 0x02 — the RFC 1929 sub-negotiation is read
/// and answered with success whatever the values are, so old setups keep working. The version byte
/// is read already. Every read shares the caller's single handshake [`deadline`].
async fn serve_socks5(
    mut socket: tokio::net::TcpStream,
    route: &ExitRoute,
    deadline: tokio::time::Instant,
    handshake_place: tokio::sync::OwnedSemaphorePermit,
) -> OmniResult<u64> {
    let io = |e: std::io::Error| OmniError::Transport(format!("socks5: {e}"));
    let within = |what: &'static str| move |_| OmniError::Transport(format!("socks5: no {what} in time"));
    let mut count = [0_u8; 1];
    tokio::time::timeout_at(deadline, socket.read_exact(&mut count)).await.map_err(within("methods"))?.map_err(io)?;
    let mut methods = vec![0_u8; usize::from(count[0])];
    tokio::time::timeout_at(deadline, socket.read_exact(&mut methods)).await.map_err(within("methods"))?.map_err(io)?;
    let method = if methods.contains(&0) {
        0x00
    } else if methods.contains(&2) {
        0x02
    } else {
        let _ = socket.write_all(&[5, 0xFF]).await;
        return Err(OmniError::InvalidInput("socks5: no accepted method offered".into()));
    };
    socket.write_all(&[5, method]).await.map_err(io)?;
    if method == 0x02 {
        // RFC 1929: the version byte is 1, the values are read (bounded by their one-byte lengths)
        // and not checked. A wrong version is a failed sub-negotiation.
        let mut version_and_len = [0_u8; 2];
        tokio::time::timeout_at(deadline, socket.read_exact(&mut version_and_len)).await.map_err(within("credentials"))?.map_err(io)?;
        if version_and_len[0] != 1 {
            let _ = socket.write_all(&[1, 1]).await;
            return Err(OmniError::InvalidInput("socks5: bad credential version".into()));
        }
        let mut given_user = vec![0_u8; usize::from(version_and_len[1])];
        tokio::time::timeout_at(deadline, socket.read_exact(&mut given_user)).await.map_err(within("credentials"))?.map_err(io)?;
        let mut password_len = [0_u8; 1];
        tokio::time::timeout_at(deadline, socket.read_exact(&mut password_len)).await.map_err(within("credentials"))?.map_err(io)?;
        let mut given_password = vec![0_u8; usize::from(password_len[0])];
        tokio::time::timeout_at(deadline, socket.read_exact(&mut given_password)).await.map_err(within("credentials"))?.map_err(io)?;
        socket.write_all(&[1, 0]).await.map_err(io)?;
    }

    let mut request = [0_u8; 4];
    tokio::time::timeout_at(deadline, socket.read_exact(&mut request)).await.map_err(within("request"))?.map_err(io)?;
    let reply = |code: u8| [5, code, 0, 1, 0, 0, 0, 0, 0, 0];
    if request[0] != 5 || !(request[1] == 1 || request[1] == 3) {
        // BIND is not carried.
        let _ = socket.write_all(&reply(0x07)).await;
        return Err(OmniError::InvalidInput("socks5: only CONNECT and UDP ASSOCIATE".into()));
    }
    let target = match request[3] {
        1 => {
            let mut v4 = [0_u8; 4];
            tokio::time::timeout_at(deadline, socket.read_exact(&mut v4)).await.map_err(within("request"))?.map_err(io)?;
            ExitTarget::Address(IpAddr::from(v4))
        }
        4 => {
            let mut v6 = [0_u8; 16];
            tokio::time::timeout_at(deadline, socket.read_exact(&mut v6)).await.map_err(within("request"))?.map_err(io)?;
            ExitTarget::Address(IpAddr::from(v6))
        }
        3 => {
            let mut len = [0_u8; 1];
            tokio::time::timeout_at(deadline, socket.read_exact(&mut len)).await.map_err(within("request"))?.map_err(io)?;
            let mut name = vec![0_u8; usize::from(len[0])];
            tokio::time::timeout_at(deadline, socket.read_exact(&mut name)).await.map_err(within("request"))?.map_err(io)?;
            // A name that is really an address (any numeric form) becomes that address here, so it
            // meets the same public-only check as an ATYP=1/4 request.
            match std::str::from_utf8(&name).ok().and_then(classify_host) {
                Some(target) => target,
                None => {
                    let _ = socket.write_all(&reply(0x01)).await;
                    return Err(OmniError::InvalidInput("socks5: not a host name".into()));
                }
            }
        }
        _ => {
            let _ = socket.write_all(&reply(0x08)).await;
            return Err(OmniError::InvalidInput("socks5: address type".into()));
        }
    };
    let mut port = [0_u8; 2];
    tokio::time::timeout_at(deadline, socket.read_exact(&mut port)).await.map_err(within("request"))?.map_err(io)?;
    if request[1] == 3 {
        // UDP ASSOCIATE: the address in the request is only the client's hint (often zeros); the
        // association takes the first loopback sender.
        drop(handshake_place);
        return crate::app_exit_udp::serve_udp_associate(socket, route).await;
    }
    let open = ExitOpen { target, port: u16::from_be_bytes(port) };
    drop(handshake_place);
    let mut connected = route.connect(&open, false, socket.peer_addr().ok()).await;
    let answer = connected.answer;
    // No route to the device at all: "network unreachable".
    let code = if connected.stream.is_none() && answer == ExitAnswer::Unreachable { 0x03 } else { answer.socks_reply() };
    socket.write_all(&reply(code)).await.map_err(io)?;
    match connected.stream.take() {
        Some((send, recv)) if answer == ExitAnswer::Ready => {
            let (from_app, to_app) = socket.into_split();
            let stop = connected.stop();
            Ok(carry_local(from_app, to_app, send, recv, route.cancellation(), stop).await)
        }
        _ => Err(OmniError::Transport(format!("socks5: the exit answered {answer:?}"))),
    }
}

/// How a plain request's body is framed after its head (RFC 9112 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    /// No body (a `GET` with neither `Content-Length` nor `Transfer-Encoding`).
    None,
    /// Exactly this many bytes.
    Length(u64),
    /// Chunked framing, forwarded until its terminating zero chunk.
    Chunked,
}

/// One request the local HTTP proxy accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalHttpRequest {
    /// `CONNECT host:port HTTP/1.1` — a tunnel for Omni's own couriers and HTTPS.
    Connect(ExitOpen),
    /// A plain absolute-form request (`GET http://host[:port]/path HTTP/1.1`): `head` is what goes to
    /// the exit — the request line rewritten to origin form, `Host` from the absolute-form authority,
    /// hop-by-hop headers removed. `upgrade` keeps the connection open for a protocol upgrade
    /// (websocket): the upgrade headers stay and both directions are piped after the head.
    Plain { open: ExitOpen, head: Vec<u8>, body: BodyFraming, upgrade: bool },
}

/// The local full HTTP proxy on the SOCKS5 port: `CONNECT`, and plain `http://` requests in absolute
/// form. `Proxy-Authorization` only carries the couriers' sign (nothing else is asked for, 407 is
/// never sent). The first byte is read already.
async fn serve_http(
    socket: tokio::net::TcpStream,
    first: u8,
    route: &ExitRoute,
    deadline: tokio::time::Instant,
    handshake_place: tokio::sync::OwnedSemaphorePermit,
) -> OmniResult<u64> {
    let client = socket.peer_addr().ok();
    let mut reader = tokio::io::BufReader::new(socket);
    if first == b'\r' || first == b'\n' {
        answer_bad_request(&mut reader).await;
        return Err(OmniError::InvalidInput("http: empty request".into()));
    }
    // The head is read a line at a time from the buffer, under the one handshake deadline. A plain
    // request may carry large headers; a CONNECT (and anything after it) is kept to the smaller cap.
    let mut header = vec![first];
    let mut limit = PLAIN_HEADER_MAX;
    let mut first_line = true;
    loop {
        let start = header.len();
        let room = limit.saturating_sub(header.len());
        let read = tokio::time::timeout_at(deadline, read_header_line(&mut reader, &mut header, room))
            .await
            .map_err(|_| OmniError::Transport("http: no header in time".into()))?;
        let read = match read {
            Ok(read) => read,
            Err(_) => {
                answer_bad_request(&mut reader).await;
                return Err(OmniError::InvalidInput("http: header too long".into()));
            }
        };
        if read == 0 {
            answer_bad_request(&mut reader).await;
            return Err(OmniError::InvalidInput("http: no header".into()));
        }
        if first_line {
            first_line = false;
            if header.starts_with(b"CONNECT ") {
                limit = CONNECT_HEADER_MAX;
            }
        }
        // RFC 9112 §2.2: a bare LF ends a line as well as CRLF. A blank line ends the head.
        let line = &header[start..];
        if line == b"\n" || line == b"\r\n" {
            break;
        }
    }
    let text = std::str::from_utf8(&header).ok();
    let Some(request) = text.and_then(parse_http_request) else {
        answer_bad_request(&mut reader).await;
        return Err(OmniError::InvalidInput("http: not a supported request".into()));
    };
    let courier = route.is_courier(text.and_then(proxy_authorization));
    drop(handshake_place);
    match request {
        LocalHttpRequest::Connect(open) => {
            let (from_app, mut to_app) = tokio::io::split(reader);
            let mut connected = route.connect(&open, courier, client).await;
            let answer = connected.answer;
            to_app
                .write_all(answer.http_reply().as_bytes())
                .await
                .map_err(|e| OmniError::Transport(format!("connect: {e}")))?;
            match connected.stream.take() {
                Some((send, recv)) if answer == ExitAnswer::Ready => {
                    let stop = connected.stop();
                    Ok(carry_local(from_app, to_app, send, recv, route.cancellation(), stop).await)
                }
                _ => Err(OmniError::Transport(format!("connect: the exit answered {answer:?}"))),
            }
        }
        LocalHttpRequest::Plain { open, head, body, upgrade } => {
            let mut connected = route.connect(&open, courier, client).await;
            let answer = connected.answer;
            let Some((mut send, recv)) = connected.stream.take().filter(|_| answer == ExitAnswer::Ready) else {
                reply_and_linger(&mut reader, answer.http_reply()).await;
                return Err(OmniError::Transport(format!("http: the exit answered {answer:?}")));
            };
            if upgrade {
                // A protocol upgrade (websocket) keeps the connection: after the head both directions
                // are piped raw, so the upgraded protocol is not mistaken for another HTTP request.
                let (from_app, to_app) = tokio::io::split(reader);
                send.write_all(&head).await.map_err(|e| OmniError::Transport(format!("http: {e}")))?;
                return Ok(carry_local(from_app, to_app, send, recv, route.cancellation(), connected.stop()).await);
            }
            send.write_all(&head).await.map_err(|e| OmniError::Transport(format!("http: {e}")))?;
            Ok(carry_one_request(reader, send, recv, body, route.cancellation(), connected.stop()).await)
        }
    }
}

/// One plain request over its stream: the first request's body goes up (framed, exactly), the
/// response comes down, both at the same time — an `Expect: 100-continue` is answered before the body
/// is sent, and an answer the origin gives while the client still uploads (a 401 or 413 and a close)
/// reaches the client. The origin's side is never half-closed: some servers read an end of the request
/// stream as "the client is gone" and abort. Once the body is through, the client is only watched for
/// closing — its later bytes (a second request) are read and dropped, never forwarded. The stream
/// ends when the origin closes, or the client goes before its request is complete.
async fn carry_one_request(
    reader: tokio::io::BufReader<tokio::net::TcpStream>,
    mut send: ExitSend,
    mut recv: ExitRecv,
    body: BodyFraming,
    cancel: watch::Receiver<bool>,
    stop: watch::Receiver<bool>,
) -> u64 {
    let (read_half, mut to_app) = tokio::io::split(reader);
    // What the first buffer already holds is still in front of what the socket gives next.
    let mut from_app = tokio::io::BufReader::new(read_half);
    // When the response last moved (ms since `start`), to end a stream nobody reads any more.
    let start = tokio::time::Instant::now();
    let last_moved = std::sync::atomic::AtomicU64::new(0);
    let since_start = || u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let everything = |_: &[u8], _: u64| {
        last_moved.store(since_start(), std::sync::atomic::Ordering::Relaxed);
        Admission::Allow
    };
    let mut back_cancel = StreamCancel { session: cancel, stream: stop };
    let response = pump(&mut recv, &mut to_app, &[], &everything, &mut back_cancel);
    let request = async {
        match forward_body(&mut from_app, &mut send, body).await {
            Ok(()) => {
                // Body done: read and drop what else the client sends, to see it close. A client that
                // only half-closes still gets its answer, so the end of its side ends nothing at once.
                let mut sink = [0_u8; 4096];
                while matches!(from_app.read(&mut sink).await, Ok(read) if read > 0) {}
                // But a client that closed for good (a tab closed on a long poll) cannot be told from a
                // half-close, and a quiet origin would hold the stream — and a socket on C — forever:
                // once the response has not moved for `QUIET_AFTER_CLIENT_END`, the stream ends.
                last_moved.fetch_max(since_start(), std::sync::atomic::Ordering::Relaxed);
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let quiet = since_start().saturating_sub(last_moved.load(std::sync::atomic::Ordering::Relaxed));
                    if quiet >= QUIET_AFTER_CLIENT_END.as_millis() as u64 {
                        break;
                    }
                }
            }
            // The client closed in the middle of its request, or sent a body that does not parse
            // (bad chunk framing): nothing more to forward, the stream goes.
            Err(error) if matches!(error.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData) => {}
            // The origin stopped taking the body (it answered and closed): stop sending it, and let
            // the response — what the origin said — come through.
            Err(_) => std::future::pending::<()>().await,
        }
    };
    let moved = tokio::select! {
        moved = response => moved,
        () = request => 0,
    };
    // The response is complete (and the client's side closed after it); what the client is still
    // uploading is read and dropped for a moment, so closing does not reset the connection under it.
    drain_for_a_moment(&mut from_app).await;
    moved
}

/// After a plain request's client has stopped sending (closed or half-closed), how long the response
/// may stay silent before the stream ends (short in tests, so the test of it is quick).
const QUIET_AFTER_CLIENT_END: Duration = if cfg!(test) { Duration::from_secs(2) } else { Duration::from_secs(30) };

/// Read and drop what a client is still sending, bounded in time and bytes (see [`reply_and_linger`]).
async fn drain_for_a_moment<R: AsyncRead + Unpin>(reader: &mut R) {
    const LINGER: Duration = Duration::from_secs(1);
    const LINGER_BYTES: usize = 1024 * 1024;
    let _ = tokio::time::timeout(LINGER, async {
        let mut sink = [0_u8; 8192];
        let mut dropped = 0_usize;
        while dropped < LINGER_BYTES {
            match reader.read(&mut sink).await {
                Ok(read) if read > 0 => dropped += read,
                _ => break,
            }
        }
    })
    .await;
}

/// Read one line (through the LF) into `line`, keeping at most `room` more bytes overall; `0` at EOF.
/// Bounded by `room` before more memory is taken, so a header without a newline cannot grow without
/// limit.
async fn read_header_line<R>(reader: &mut R, line: &mut Vec<u8>, room: usize) -> std::io::Result<usize>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt as _;
    let mut total = 0_usize;
    loop {
        let (used, done, empty) = {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                (0, false, true)
            } else {
                let (used, done) = match available.iter().position(|&byte| byte == b'\n') {
                    Some(at) => (at + 1, true),
                    None => (available.len(), false),
                };
                if total + used > room {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "line too long"));
                }
                line.extend_from_slice(&available[..used]);
                (used, done, false)
            }
        };
        if empty {
            return Ok(total);
        }
        reader.consume(used);
        total += used;
        if done {
            return Ok(total);
        }
    }
}

async fn answer_bad_request(reader: &mut tokio::io::BufReader<tokio::net::TcpStream>) {
    reply_and_linger(reader, ExitAnswer::BadRequest.http_reply()).await;
}

/// Answer the client and close without losing the answer: closing a socket that still has unread
/// data from the client makes the OS reset the connection, which can discard the answer in flight.
/// So the answer is sent, the sending side is closed, and what the client still sends is read and
/// dropped for a moment (bounded in time and bytes) before the socket goes.
async fn reply_and_linger(reader: &mut tokio::io::BufReader<tokio::net::TcpStream>, reply: &str) {
    let _ = reader.get_mut().write_all(reply.as_bytes()).await;
    let _ = reader.get_mut().shutdown().await;
    drain_for_a_moment(reader).await;
}

/// Forward exactly the first request's body: its `Content-Length`, or its chunked framing through the
/// terminating zero chunk and trailers.
async fn forward_body<R>(from: &mut R, to: &mut ExitSend, body: BodyFraming) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    match body {
        BodyFraming::None => Ok(()),
        BodyFraming::Length(length) => forward_length(from, to, length).await,
        BodyFraming::Chunked => forward_chunked(from, to).await,
    }
}

async fn forward_length<R, W>(from: &mut R, to: &mut W, mut remaining: u64) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0_u8; CHUNK_BYTES];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let read = from.read(&mut buffer[..want]).await?;
        if read == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "client closed before its body ended"));
        }
        to.write_all(&buffer[..read]).await?;
        remaining -= read as u64;
    }
    Ok(())
}

async fn forward_chunked<R, W>(from: &mut R, to: &mut W) -> std::io::Result<()>
where
    R: tokio::io::AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    loop {
        line.clear();
        if read_header_line(from, &mut line, CONNECT_HEADER_MAX).await? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "client closed inside a chunked body"));
        }
        let size_line = std::str::from_utf8(&line)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "chunk size is not ASCII"))?;
        let size_text = size_line.trim_end_matches(['\r', '\n']);
        let size = u64::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size"))?;
        to.write_all(&line).await?;
        if size == 0 {
            // The trailer section, ended by a blank line, goes on unchanged.
            loop {
                line.clear();
                if read_header_line(from, &mut line, CONNECT_HEADER_MAX).await? == 0 {
                    return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no end of chunked trailers"));
                }
                let blank = line == b"\n" || line == b"\r\n";
                to.write_all(&line).await?;
                if blank {
                    return Ok(());
                }
            }
        }
        forward_length(from, to, size).await?;
        line.clear();
        if read_header_line(from, &mut line, 2).await? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no end of a chunk"));
        }
        to.write_all(&line).await?;
    }
}

/// Bytes both ways between the application and its proxy stream, a half-close passed on, until either
/// side ends or `cancel` fires (the session went away).
async fn carry_local<R, W>(
    mut from_app: R,
    mut to_app: W,
    mut send: ExitSend,
    mut recv: ExitRecv,
    cancel: watch::Receiver<bool>,
    stop: watch::Receiver<bool>,
) -> u64
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let everything = |_: &[u8], _: u64| Admission::Allow;
    // The session's end and a rules change that sends this connection elsewhere both close it.
    let mut out_cancel = StreamCancel { session: cancel.clone(), stream: stop.clone() };
    let mut back_cancel = StreamCancel { session: cancel, stream: stop };
    let out = pump(&mut from_app, &mut send, &[], &everything, &mut out_cancel);
    let back = pump(&mut recv, &mut to_app, &[], &everything, &mut back_cancel);
    let (out, back) = tokio::join!(out, back);
    out + back
}

/// Read one request head: `CONNECT host:port HTTP/1.1`, or an absolute-form `http://` request (any
/// method), whose head is rewritten for the origin server. Origin form without CONNECT, and every
/// scheme but `http`, is `None` (the caller answers 400). Line endings may be CRLF or bare LF.
pub(crate) fn parse_http_request(header: &str) -> Option<LocalHttpRequest> {
    let mut lines = header.split('\n').map(|line| line.strip_suffix('\r').unwrap_or(line));
    let mut first = lines.next()?.split(' ');
    let method = first.next()?;
    let target = first.next()?;
    let version = first.next()?;
    if method.is_empty() || !version.starts_with("HTTP/1.") || first.next().is_some() {
        return None;
    }
    if method == "CONNECT" {
        return Some(LocalHttpRequest::Connect(parse_authority(target, None)?));
    }
    // Plain HTTP goes in absolute form, `http://` only; https (and every other scheme) is a CONNECT.
    let scheme = target.get(..7)?;
    if !scheme.eq_ignore_ascii_case("http://") {
        return None;
    }
    let rest = &target[7..];
    let (authority, path) = match rest.find(['/', '?']) {
        Some(at) => {
            let (authority, path) = rest.split_at(at);
            if path.starts_with('?') {
                (authority, format!("/{path}"))
            } else {
                (authority, path.to_string())
            }
        }
        None => (rest, "/".to_string()),
    };
    let open = parse_authority(authority, Some(80))?;
    let host = authority.rsplit_once('@').map(|(_, host)| host).unwrap_or(authority);

    let mut host_count = 0_u8;
    let mut connection_tokens: Vec<String> = Vec::new();
    let mut upgrade_header = false;
    let mut content_length: Option<u64> = None;
    let mut transfer_encoding = false;
    let mut chunked = false;
    let mut kept: Vec<(&str, &str)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        // Obsolete line folding (a header line starting with a space or tab) is refused, not joined
        // (RFC 9112 §5.2): proxies and origins read it differently.
        if line.starts_with([' ', '\t']) {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            return None;
        }
        if name.eq_ignore_ascii_case("host") {
            // The client's Host is replaced by the absolute-form authority; a second one is refused
            // rather than guessed at (request smuggling).
            host_count += 1;
            if host_count > 1 {
                return None;
            }
            continue;
        }
        if name.eq_ignore_ascii_case("connection") {
            for token in value.split(',') {
                let token = token.trim();
                if !token.is_empty() {
                    connection_tokens.push(token.to_ascii_lowercase());
                }
            }
            continue;
        }
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade_header = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            // 1*DIGIT only (RFC 9110 §8.6): no sign, no inner space, not empty.
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let length = value.parse::<u64>().ok()?;
            match content_length {
                Some(existing) if existing != length => return None,
                Some(_) => continue,
                None => content_length = Some(length),
            }
        }
        if name.eq_ignore_ascii_case("transfer-encoding") {
            transfer_encoding = true;
            if value.split(',').next_back().is_some_and(|coding| coding.trim().eq_ignore_ascii_case("chunked")) {
                chunked = true;
            }
        }
        kept.push((name, value));
    }
    // An upgrade needs both: `Connection` naming it and an `Upgrade` header. Either alone is a plain
    // request, and a lone `Upgrade` header is dropped as hop-by-hop.
    let upgrade = upgrade_header && connection_tokens.iter().any(|token| token == "upgrade");
    // A transfer coding we cannot frame is refused; a chunked body is forwarded raw. Both a length and
    // a chunked framing is ambiguous (request smuggling): refused, not guessed at.
    if transfer_encoding && (!chunked || content_length.is_some()) {
        return None;
    }
    let hop_by_hop = |lower: &str| {
        matches!(
            lower,
            "keep-alive" | "te" | "trailer" | "proxy-connection" | "proxy-authorization" | "proxy-authenticate" | "connection"
        ) || (connection_tokens.iter().any(|token| token == lower)
            // A `Connection` token never strips the headers that frame the request.
            && !matches!(lower, "content-length" | "transfer-encoding" | "host"))
    };
    let mut head = format!("{method} {path} {version}\r\n").into_bytes();
    head.extend_from_slice(format!("Host: {host}\r\n").as_bytes());
    for (name, value) in kept {
        let lower = name.to_ascii_lowercase();
        if lower == "upgrade" {
            if upgrade {
                head.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
            }
            continue;
        }
        if hop_by_hop(&lower) {
            continue;
        }
        head.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    if upgrade {
        head.extend_from_slice(b"Connection: Upgrade\r\n");
    } else {
        head.extend_from_slice(b"Connection: close\r\n");
    }
    head.extend_from_slice(b"\r\n");
    let body = if chunked {
        BodyFraming::Chunked
    } else if let Some(length) = content_length {
        BodyFraming::Length(length)
    } else {
        BodyFraming::None
    };
    Some(LocalHttpRequest::Plain { open, head, body, upgrade })
}

/// `host:port` / `[v6]:port` / `host` (with `default_port`) as an [`ExitOpen`]. User info in a proxy
/// target is dropped — the exit needs only where to connect.
fn parse_authority(text: &str, default_port: Option<u16>) -> Option<ExitOpen> {
    let text = text.rsplit_once('@').map(|(_, host)| host).unwrap_or(text);
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => match rest.split_once("]:") {
            Some((host, port)) => (host, port.parse::<u16>().ok()?),
            // `[v6]` without a port in an absolute URL: the scheme's default applies.
            None => (rest.strip_suffix(']')?, default_port?),
        },
        None => match text.rsplit_once(':') {
            Some((host, port)) => (host, port.parse::<u16>().ok()?),
            None => (text, default_port?),
        },
    };
    // The same classification as SOCKS5 and the exit: a numeric name cannot become a name here.
    let target = classify_host(host)?;
    Some(ExitOpen { target, port })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omni_mesh_runtime::{MeshCallbacks, MeshConfig, MeshRuntime, TunnelIdentity, TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME};
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn callbacks() -> MeshCallbacks {
        MeshCallbacks {
            on_wire: Some(Arc::new(|_, _| {})),
            on_durable_wire: None,
            on_media: Arc::new(|_, _| {}),
            make_hello: None,
            on_peer_down: None,
            on_dht_proxy_request: None,
            on_dht_bootstrap_request: None,
        }
    }

    fn key() -> [u8; 32] {
        omni_crypto::generate_group_key()
    }

    /// Two meshes on loopback, linked by address, one tunnel session up: A (asking) with the local
    /// proxy on, C (the exit) serving `serving`. Returns the meshes (kept alive) and the local proxy.
    struct Stand {
        _a: MeshRuntime,
        _c: MeshRuntime,
        proxy: LocalProxy,
        waiter: tokio::runtime::Runtime,
        route: ExitRoute,
        session: TunnelSessionId,
    }

    fn stand(serving: ExitServing) -> Stand {
        stand_with_direct(serving, None)
    }

    fn stand_with_direct(serving: ExitServing, direct: Option<Arc<dyn Fn() -> Option<BulkStream> + Send + Sync>>) -> Stand {
        stand_full(serving, direct, None)
    }

    /// A stand whose local proxy decides by `rules`.
    fn stand_with_rules(serving: ExitServing, rules: LocalRules) -> Stand {
        stand_full(serving, None, Some(rules))
    }

    fn stand_full(
        serving: ExitServing,
        direct: Option<Arc<dyn Fn() -> Option<BulkStream> + Send + Sync>>,
        rules: Option<LocalRules>,
    ) -> Stand {
        let a = MeshRuntime::start(MeshConfig::same_host(key()), callbacks()).unwrap();
        let c = MeshRuntime::start(MeshConfig::same_host(key()), callbacks()).unwrap();
        let c_at = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), c.quic_addr().port());
        a.dial_at(c.node_address(), vec![c_at]).expect("A dials C");
        // C registers A's link on the first frame.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !c.has_link(&a.node_address()) {
            assert!(std::time::Instant::now() < deadline, "C sees A");
            let _ = a.send_wire(c.node_address(), b"up");
            std::thread::sleep(Duration::from_millis(50));
        }
        let session = [3_u8; 8];
        let (a_id, c_id) = (TunnelIdentity::generate().unwrap(), TunnelIdentity::generate().unwrap());
        let a_end = a.open_tunnel(c.node_address(), session, true).unwrap();
        let c_end = c.open_tunnel(a.node_address(), session, false).unwrap();
        let client = a.tunnel_endpoint(a_end, &a_id, c_id.fingerprint(), false, Duration::from_secs(10)).unwrap();
        let server = c.tunnel_endpoint(c_end, &c_id, a_id.fingerprint(), true, Duration::from_secs(10)).unwrap();
        c.spawn(async move {
            let connection = server.accept().await.unwrap().await.unwrap();
            let (cancel, _) = watch::channel(false);
            serve_exit_connection(connection, serving, cancel).await;
            drop(server);
        });
        let waiter = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let connection = waiter
            .block_on(a.spawn(async move {
                let connection = client.connect(TUNNEL_SERVER_ADDR, TUNNEL_SERVER_NAME).unwrap().await.unwrap();
                (client, connection)
            }))
            .unwrap();
        let (client, connection) = connection;
        std::mem::forget(client);
        let tunnel: TunnelConnection = Arc::new(move || Some(connection.clone()));
        let (cancel, _) = watch::channel(false);
        let mut route = ExitRoute::new(tunnel, direct, session, cancel);
        if let Some(rules) = rules {
            route = route.with_rules(rules);
        }
        let proxy_route = route.clone();
        let proxy = waiter.block_on(a.spawn(async move { LocalProxy::start(LocalProxy::bind(0)?, proxy_route) })).unwrap().unwrap();
        Stand { _a: a, _c: c, proxy, waiter, route, session }
    }

    fn standing() -> Arc<std::sync::atomic::AtomicBool> {
        Arc::new(std::sync::atomic::AtomicBool::new(true))
    }

    fn active_streams() -> ActiveStreams {
        Arc::new(std::sync::Mutex::new(HashMap::new()))
    }

    fn serving(way: ExitWay, allow_loopback: bool, resolve: Resolver) -> ExitServing {
        ExitServing {
            policy: live_policy(way),
            admit: Arc::new(|_, _| Admission::Allow),
            allow_loopback,
            resolve,
            standing: standing(),
            loop_guard: Arc::new(AtomicU16::new(0)),
            active: active_streams(),
        }
    }

    fn open_everything() -> ExitServing {
        serving(ExitWay::Direct, true, system_resolve())
    }

    /// The system resolver, but a `.invalid` name answers at once that it does not exist (the real
    /// one takes 11 s on Windows to say so).
    fn quick_resolve() -> Resolver {
        let system = system_resolve();
        Arc::new(move |name, port| if name.ends_with(".invalid") { Vec::new() } else { system(name, port) })
    }

    /// A stand-in destination: echoes back what it gets, upper-cased, until the client half-closes.
    fn echo() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                std::thread::spawn(move || {
                    let mut got = Vec::new();
                    let _ = socket.read_to_end(&mut got);
                    let _ = socket.write_all(&got.to_ascii_uppercase());
                });
            }
        });
        port
    }

    /// A stand-in HTTP origin: reads one request (its head and `Content-Length` body), reports both to
    /// the test, and answers `200 OK` with body `OK`, then closes.
    fn http_stand() -> (u16, std::sync::mpsc::Receiver<(String, Vec<u8>)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                let mut head = Vec::new();
                let mut byte = [0_u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read(&mut byte).unwrap_or(0) != 1 {
                        break;
                    }
                    head.push(byte[0]);
                }
                let text = String::from_utf8_lossy(&head).to_string();
                let header = |wanted: &str| {
                    text.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim().eq_ignore_ascii_case(wanted).then(|| value.trim().to_string())
                    })
                };
                let chunked = header("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
                let mut body = Vec::new();
                if chunked {
                    loop {
                        let size_line = http_stand_line(&mut socket);
                        let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
                        if size == 0 {
                            while !matches!(http_stand_line(&mut socket).as_str(), "\r\n" | "\n" | "") {}
                            break;
                        }
                        let mut chunk = vec![0_u8; size];
                        if socket.read_exact(&mut chunk).is_err() {
                            break;
                        }
                        body.extend_from_slice(&chunk);
                        let _ = http_stand_line(&mut socket);
                    }
                } else if let Some(length) = header("content-length").and_then(|value| value.parse::<usize>().ok()) {
                    body = vec![0_u8; length];
                    if length > 0 {
                        let _ = socket.read_exact(&mut body);
                    }
                }
                if seen.send((text, body)).is_err() {
                    return;
                }
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
            }
        });
        (port, requests)
    }

    /// An origin with its own behaviour: `serve` gets each accepted socket on its own thread.
    fn origin(serve: impl Fn(std::net::TcpStream) + Send + Sync + 'static) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let serve = std::sync::Arc::new(serve);
        std::thread::spawn(move || {
            for socket in listener.incoming().flatten() {
                let serve = std::sync::Arc::clone(&serve);
                std::thread::spawn(move || serve(socket));
            }
        });
        port
    }

    /// Read a request head (through the blank line).
    fn read_head(socket: &mut std::net::TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        String::from_utf8_lossy(&head).to_string()
    }

    /// The proxy never half-closes the origin's side: an origin that treats the end of the request
    /// stream as "the client is gone" (and drops the request) still answers.
    #[test]
    fn a_plain_http_request_does_not_end_the_origins_request_stream() {
        let port = origin(|mut socket| {
            let _ = read_head(&mut socket);
            socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
            let mut probe = [0_u8; 1];
            match socket.read(&mut probe) {
                // EOF while the request is in progress: an aborting origin answers nothing.
                Ok(0) => {}
                _ => {
                    let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK");
                }
            }
        });
        let stand = stand(open_everything());
        let answer = http_request(&stand.proxy, format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes());
        assert!(answer.ends_with(b"\r\n\r\nOK"), "{}", String::from_utf8_lossy(&answer));
    }

    /// `Expect: 100-continue`: the origin's interim answer reaches the client before the body is sent,
    /// then the body goes up and the final answer comes down.
    #[test]
    fn a_plain_http_expect_continue_round_trip_completes() {
        let port = origin(|mut socket| {
            let head = read_head(&mut socket);
            assert!(head.to_ascii_lowercase().contains("expect: 100-continue"), "{head}");
            socket.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
            let mut body = [0_u8; 5];
            socket.read_exact(&mut body).unwrap();
            let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n{}", String::from_utf8_lossy(&body).to_uppercase());
            let _ = socket.write_all(answer.as_bytes());
        });
        let stand = stand(open_everything());
        let mut client = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        client
            .write_all(format!("POST http://127.0.0.1:{port}/up HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\n").as_bytes())
            .unwrap();
        let interim = b"HTTP/1.1 100 Continue\r\n\r\n";
        let mut first = vec![0_u8; interim.len()];
        client.read_exact(&mut first).expect("the interim answer arrives before the body is sent");
        assert_eq!(first, interim);
        client.write_all(b"hello").unwrap();
        let mut rest = Vec::new();
        client.read_to_end(&mut rest).unwrap();
        assert!(rest.ends_with(b"\r\n\r\nHELLO"), "{}", String::from_utf8_lossy(&rest));
    }

    /// An origin that refuses a large upload early (answers 413 after the head, reads no more, closes
    /// later) is heard at once: the client gets the 413 while its upload is still stuck, not after it.
    #[test]
    fn an_early_answer_during_an_upload_reaches_the_client() {
        let port = origin(|mut socket| {
            let _ = read_head(&mut socket);
            let _ = socket.write_all(b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            // Reads nothing more and keeps the connection for a while: the upload backs up.
            std::thread::sleep(Duration::from_secs(6));
        });
        let stand = stand(open_everything());
        let mut client = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let size = 32 * 1024 * 1024;
        client
            .write_all(format!("PUT http://127.0.0.1:{port}/big HTTP/1.1\r\nHost: x\r\nContent-Length: {size}\r\n\r\n").as_bytes())
            .unwrap();
        let mut uploader = client.try_clone().unwrap();
        let upload = std::thread::spawn(move || {
            let block = vec![b'x'; 64 * 1024];
            let mut sent = 0;
            while sent < size && uploader.write_all(&block).is_ok() {
                sent += block.len();
            }
        });
        let start = std::time::Instant::now();
        let mut first = [0_u8; 12];
        client.read_exact(&mut first).expect("the early answer arrives");
        assert_eq!(&first, b"HTTP/1.1 413", "{}", String::from_utf8_lossy(&first));
        assert!(start.elapsed() < Duration::from_secs(3), "the answer did not wait for the upload: {:?}", start.elapsed());
        let _ = client.shutdown(std::net::Shutdown::Both);
        upload.join().unwrap();
    }

    fn http_stand_line(socket: &mut std::net::TcpStream) -> String {
        let mut line = Vec::new();
        let mut byte = [0_u8; 1];
        while socket.read(&mut byte).unwrap_or(0) == 1 {
            line.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        String::from_utf8_lossy(&line).to_string()
    }

    /// A plain request through the local HTTP proxy: send it and read the whole answer. The client
    /// does NOT half-close: the proxy must frame the request itself.
    fn http_request(proxy: &LocalProxy, request: &[u8]) -> Vec<u8> {
        http_request_inner(proxy, request, false)
    }

    /// The same, with the client half-closing after its request (one test keeps this shape).
    fn http_request_with_half_close(proxy: &LocalProxy, request: &[u8]) -> Vec<u8> {
        http_request_inner(proxy, request, true)
    }

    fn http_request_inner(proxy: &LocalProxy, request: &[u8], half_close: bool) -> Vec<u8> {
        let mut socket = std::net::TcpStream::connect(proxy.addr()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        // A proxy that refuses early may reset while a large request is still being written.
        let _ = socket.write_all(request);
        if half_close {
            socket.shutdown(std::net::Shutdown::Write).unwrap();
        }
        let mut answer = Vec::new();
        socket.read_to_end(&mut answer).unwrap();
        answer
    }

    /// A SOCKS5 CONNECT the way an application does it: greeting with `methods`, the credentials if
    /// the server chose username/password, the request. Returns the reply code (or the refusal) and
    /// the socket.
    fn socks5(proxy: &LocalProxy, methods: &[u8], user: &str, password: &str, target: &[u8], port: u16) -> (u8, std::net::TcpStream) {
        let mut socket = std::net::TcpStream::connect(proxy.addr()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let mut greeting = vec![5, methods.len() as u8];
        greeting.extend_from_slice(methods);
        socket.write_all(&greeting).unwrap();
        let mut choice = [0_u8; 2];
        socket.read_exact(&mut choice).unwrap();
        if choice[1] == 2 {
            let mut auth = vec![1, user.len() as u8];
            auth.extend_from_slice(user.as_bytes());
            auth.push(password.len() as u8);
            auth.extend_from_slice(password.as_bytes());
            socket.write_all(&auth).unwrap();
            let mut status = [0_u8; 2];
            socket.read_exact(&mut status).unwrap();
            if status[1] != 0 {
                return (0xF0 | status[1], socket);
            }
        } else if choice[1] != 0 {
            return (choice[1], socket);
        }
        let mut request = vec![5, 1, 0];
        request.extend_from_slice(target);
        request.extend_from_slice(&port.to_be_bytes());
        socket.write_all(&request).unwrap();
        let mut reply = [0_u8; 10];
        socket.read_exact(&mut reply).unwrap();
        (reply[1], socket)
    }

    fn name(host: &str) -> Vec<u8> {
        let mut target = vec![3, host.len() as u8];
        target.extend_from_slice(host.as_bytes());
        target
    }

    #[test]
    fn an_exit_open_survives_its_encoding_and_a_name_is_normalized() {
        for open in [
            ExitOpen { target: ExitTarget::Name("Example.ORG.".into()), port: 443 },
            ExitOpen { target: ExitTarget::Address("93.184.216.34".parse().unwrap()), port: 80 },
            ExitOpen { target: ExitTarget::Address("2606:4700::1111".parse().unwrap()), port: 8443 },
        ] {
            let bytes = open.encode().unwrap();
            let back = tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(ExitOpen::read(&mut bytes.as_slice())).unwrap();
            let expected = match &open.target {
                ExitTarget::Name(_) => ExitOpen { target: ExitTarget::Name("example.org".into()), port: open.port },
                _ => open.clone(),
            };
            assert_eq!(back, expected);
        }
        for bad in ["", "a b.org", "-x.org", "x..org", &"a".repeat(64), "x/y"] {
            assert_eq!(normalize_name(bad), None, "{bad:?}");
        }
    }

    /// An application through the local SOCKS5 and the tunnel to a destination the exit dials
    /// itself: the bytes go there and the answer comes back, a half-close passed on. No password is
    /// needed; an application still configured with the old username/password (only method 0x02) gets
    /// through too, whatever values it sends; no accepted method is refused at the greeting.
    #[test]
    fn socks5_through_the_tunnel_takes_applications_with_or_without_the_old_credentials() {
        let port = echo();
        let stand = stand(open_everything());

        let (code, _) = socks5(&stand.proxy, &[1], "x", "y", &name("localhost"), port);
        assert_eq!(code, 0xFF, "no accepted method — refused at the greeting");

        for (methods, user, password) in [(&[0][..], "", ""), (&[0, 2][..], "", ""), (&[2][..], "old-user", "old-pass")] {
            let (code, mut socket) = socks5(&stand.proxy, methods, user, password, &[1, 127, 0, 0, 1], port);
            assert_eq!(code, 0, "connected with {methods:?}");
            socket.write_all(b"through my pc").unwrap();
            socket.shutdown(std::net::Shutdown::Write).unwrap();
            let mut back = Vec::new();
            socket.read_to_end(&mut back).unwrap();
            assert_eq!(back, b"THROUGH MY PC");
        }
        drop(stand.waiter);
    }

    /// The exit's checks, each with the application's own answer: a non-public address is refused
    /// (not allowed by the ruleset), a name that does not resolve is unreachable, an exhausted window
    /// is refused before any dial.
    #[test]
    fn the_exit_refuses_private_addresses_and_exhausted_windows_and_says_unreachable_for_no_such_name() {
        let port = echo();
        let strict = stand(serving(ExitWay::Direct, false, quick_resolve()));
        let (code, _) = socks5(&strict.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0x02, "the exit's own machine is not the internet");
        let (code, _) = socks5(&strict.proxy, &[0], "", "", &[1, 192, 168, 1, 1], port);
        assert_eq!(code, 0x02, "nor its network");
        let (code, _) = socks5(&strict.proxy, &[0], "", "", &name("no-such-host.invalid"), port);
        assert_eq!(code, 0x04, "a name that does not resolve is unreachable");

        let dials = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&dials);
        let mut closed_serving = serving(ExitWay::Direct, true, quick_resolve());
        closed_serving.admit = Arc::new(move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Admission::Reject
        });
        let closed = stand(closed_serving);
        let (code, _) = socks5(&closed.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0x02, "over the window");
        assert_eq!(dials.load(Ordering::SeqCst), 1, "asked once, before any dial");

        let revoked = open_everything();
        revoked.standing.store(false, Ordering::SeqCst);
        let revoked = stand(revoked);
        let (code, _) = socks5(&revoked.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0x02, "a revoked grant opens nothing, though the address is let out");
    }

    /// The exit's way out into a local SOCKS5 (a VPN client's): the name goes on as a name; and when
    /// that upstream is down, the application gets an error — never the exit's own line instead.
    #[test]
    fn a_local_socks5_way_out_gets_the_name_and_its_absence_is_an_error_not_a_fallback() {
        let port = echo();
        // A stand-in upstream: no auth, records what it was asked, pipes to the echo.
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let upstream_at = upstream.local_addr().unwrap();
        let (asked_tx, asked) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let (mut socket, _) = upstream.accept().unwrap();
            let mut greeting = [0_u8; 3];
            socket.read_exact(&mut greeting).unwrap();
            socket.write_all(&[5, 0]).unwrap();
            let mut head = [0_u8; 5];
            socket.read_exact(&mut head).unwrap();
            let mut host = vec![0_u8; usize::from(head[4]) + 2];
            socket.read_exact(&mut host).unwrap();
            asked_tx.send(head.iter().chain(host.iter()).copied().collect()).unwrap();
            socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
            let mut onward = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let mut got = Vec::new();
            socket.read_to_end(&mut got).unwrap();
            onward.write_all(&got).unwrap();
            onward.shutdown(std::net::Shutdown::Write).unwrap();
            let mut back = Vec::new();
            onward.read_to_end(&mut back).unwrap();
            socket.write_all(&back).unwrap();
        });
        let via = stand(serving(ExitWay::LocalSocks5 { upstream: upstream_at }, false, quick_resolve()));
        let (code, mut socket) = socks5(&via.proxy, &[0], "", "", &name("Site.Example"), 443);
        assert_eq!(code, 0);
        let asked = asked.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(&asked[3..5], &[3, 12], "a domain, as the application gave it");
        assert_eq!(&asked[5..17], b"site.example");
        socket.write_all(b"via vpn").unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut back = Vec::new();
        socket.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"VIA VPN");

        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let gone = stand(serving(ExitWay::LocalSocks5 { upstream: dead }, true, quick_resolve()));
        let (code, _) = socks5(&gone.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0x01, "the upstream is down: an error, not the exit's own line");
    }

    /// The couriers' HTTP CONNECT on the same port, with ureq — the ntfy courier's client — sends its
    /// TLS ClientHello to the destination with no credentials.
    #[test]
    fn the_couriers_http_connect_shares_the_passwordless_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, first_bytes) = std::sync::mpsc::channel::<u8>();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                let mut byte = [0_u8; 1];
                if socket.read_exact(&mut byte).is_ok() {
                    let _ = seen.send(byte[0]);
                }
            }
        });
        let stand = stand(open_everything());
        let url = format!("https://localhost:{port}/topic/json");
        let agent = ureq::AgentBuilder::new()
            .proxy(ureq::Proxy::new(stand.proxy.http_proxy_url()).unwrap())
            .timeout(Duration::from_secs(10))
            .build();
        let _ = agent.get(&url).call();
        assert_eq!(first_bytes.recv_timeout(Duration::from_secs(10)).unwrap(), 0x16, "the ClientHello came through");
    }

    /// A plain absolute-form `GET` through the local proxy: the exit reaches the origin, the request
    /// line arrives in origin form, no `Proxy-*` header survives, `Connection: close` is set, and the
    /// origin's answer comes back to the client.
    #[test]
    fn a_plain_http_get_goes_out_through_the_exit_in_origin_form() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let request = format!(
            "GET http://127.0.0.1:{port}/hello?x=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic eA==\r\nUser-Agent: test\r\n\r\n"
        );
        // This one keeps the old client shape: the application half-closes after its request.
        let answer = http_request_with_half_close(&stand.proxy, request.as_bytes());
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, body) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("GET /hello?x=1 HTTP/1.1"), "{head}");
        let lower = head.to_ascii_lowercase();
        assert!(!lower.contains("proxy-connection"), "{head}");
        assert!(!lower.contains("proxy-authorization"), "{head}");
        assert!(lower.contains("connection: close"), "{head}");
        assert!(lower.contains("user-agent: test"), "the other headers stay: {head}");
        assert!(body.is_empty());
    }

    /// A `POST` body through the local proxy arrives at the origin whole.
    #[test]
    fn a_plain_http_post_body_reaches_the_origin_whole() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let body = b"hello world";
        let mut request = format!(
            "POST http://127.0.0.1:{port}/submit HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(body);
        let answer = http_request(&stand.proxy, &request);
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, got) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("POST /submit HTTP/1.1"), "{head}");
        assert_eq!(got, body, "the body arrives whole");
    }

    /// Only absolute-form `http://` requests are carried: `https://` (a CONNECT) and an origin-form
    /// line without CONNECT are both answered 400.
    #[test]
    fn only_absolute_http_requests_are_accepted() {
        let stand = stand(open_everything());
        for request in [
            "GET https://example.org/ HTTP/1.1\r\nHost: example.org\r\n\r\n",
            "GET /relative HTTP/1.1\r\nHost: example.org\r\n\r\n",
        ] {
            let answer = http_request(&stand.proxy, request.as_bytes());
            assert!(
                answer.starts_with(b"HTTP/1.1 400 Bad Request"),
                "{request:?} -> {:?}",
                String::from_utf8_lossy(&answer)
            );
        }
    }

    /// A body larger than the read chunk (16 KiB) reaches the origin whole, framed by Content-Length.
    #[test]
    fn a_body_larger_than_one_read_is_forwarded_intact_by_content_length() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let body: Vec<u8> = (0..100_000_u32).map(|i| (i % 251) as u8).collect();
        let mut request = format!(
            "POST http://127.0.0.1:{port}/big HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(&body);
        let answer = http_request(&stand.proxy, &request);
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, got) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("POST /big HTTP/1.1"), "{head}");
        assert_eq!(got, body, "a large body arrives whole");
    }

    /// A chunked request body is forwarded raw through its terminating zero chunk; the origin decodes
    /// it whole.
    #[test]
    fn a_chunked_request_body_is_forwarded_to_its_terminating_chunk() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let pieces = [&b"hello "[..], &b"chunked world"[..]];
        let mut request = format!(
            "POST http://127.0.0.1:{port}/chunked HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .into_bytes();
        for piece in pieces {
            request.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
            request.extend_from_slice(piece);
            request.extend_from_slice(b"\r\n");
        }
        request.extend_from_slice(b"0\r\n\r\n");
        let answer = http_request(&stand.proxy, &request);
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, got) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("POST /chunked HTTP/1.1"), "{head}");
        assert_eq!(got, b"hello chunked world");
    }

    /// One request per connection: a second request the client sends on the same socket is never
    /// forwarded.
    #[test]
    fn a_second_request_on_the_same_connection_is_not_forwarded() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let request = format!(
            "GET http://127.0.0.1:{port}/first HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\nGET http://127.0.0.1:{port}/second HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
        );
        let answer = http_request(&stand.proxy, request.as_bytes());
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, _) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("GET /first HTTP/1.1"), "{head}");
        assert!(
            requests.recv_timeout(Duration::from_millis(300)).is_err(),
            "the second request never reached the origin"
        );
    }

    /// A bare-LF request is accepted and served (RFC 9112 §2.2) instead of hanging until the deadline.
    #[test]
    fn a_bare_lf_request_is_served() {
        let (port, requests) = http_stand();
        let stand = stand(open_everything());
        let request = format!("GET http://127.0.0.1:{port}/lf HTTP/1.1\nHost: 127.0.0.1:{port}\n\n");
        let answer = http_request(&stand.proxy, request.as_bytes());
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK");
        let (head, _) = requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(head.lines().next(), Some("GET /lf HTTP/1.1"), "{head}");
    }

    /// A request head over 64 KiB is answered 400 at once.
    #[test]
    fn a_request_head_over_the_limit_is_answered_400() {
        let stand = stand(open_everything());
        let mut request = b"GET http://127.0.0.1:1/ HTTP/1.1\r\nHost: h\r\nX-Pad: ".to_vec();
        request.extend(std::iter::repeat_n(b'a', 70 * 1024));
        request.extend_from_slice(b"\r\n\r\n");
        let answer = http_request(&stand.proxy, &request);
        assert!(
            answer.starts_with(b"HTTP/1.1 400 Bad Request"),
            "over the limit: {:?}",
            String::from_utf8_lossy(&answer)
        );
    }

    /// CONNECT to a destination the exit refuses maps to the same 403 as SOCKS5.
    #[test]
    fn connect_to_a_forbidden_port_maps_to_403() {
        let port = echo();
        let strict = stand(serving(ExitWay::Direct, false, quick_resolve()));
        let request = format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        let answer = http_request(&strict.proxy, request.as_bytes());
        assert!(
            answer.starts_with(b"HTTP/1.1 403 Forbidden"),
            "{:?}",
            String::from_utf8_lossy(&answer)
        );
    }

    /// A protocol upgrade keeps its headers and its connection: after the head, bytes go both ways.
    #[test]
    fn an_upgrade_request_keeps_the_connection_and_pipes_both_ways() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, head_seen) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0_u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if socket.read(&mut byte).unwrap_or(0) != 1 {
                    break;
                }
                head.push(byte[0]);
            }
            let _ = seen.send(String::from_utf8_lossy(&head).to_string());
            let _ = socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n");
            let mut buffer = [0_u8; 1024];
            loop {
                let read = socket.read(&mut buffer).unwrap_or(0);
                if read == 0 {
                    break;
                }
                if socket.write_all(&buffer[..read]).is_err() {
                    break;
                }
            }
        });
        let stand = stand(open_everything());
        let mut socket = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let request = format!(
            "GET http://127.0.0.1:{port}/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
        );
        socket.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !answer.windows(3).any(|window| window == b"101") {
            let read = socket.read(&mut buffer).unwrap();
            assert!(read > 0, "the upgrade answer: {:?}", String::from_utf8_lossy(&answer));
            answer.extend_from_slice(&buffer[..read]);
        }
        let head = head_seen.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(head.contains("Upgrade: websocket\r\n"), "{head}");
        assert!(head.contains("Connection: Upgrade\r\n"), "{head}");
        socket.write_all(b"ping").unwrap();
        let mut back = Vec::new();
        while !back.ends_with(b"ping") {
            let read = socket.read(&mut buffer).unwrap();
            assert!(read > 0);
            back.extend_from_slice(&buffer[..read]);
        }
    }

    /// A stalled SOCKS5 greeting (version and method count, then silence) is closed by the one
    /// overall handshake deadline, not held open.
    #[test]
    fn a_stalled_socks5_greeting_is_closed_by_the_handshake_deadline() {
        let stand = stand(open_everything());
        let mut socket = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        socket.write_all(&[5, 5]).unwrap();
        let started = std::time::Instant::now();
        let mut rest = Vec::new();
        let result = socket.read_to_end(&mut rest);
        let elapsed = started.elapsed();
        assert!(result.is_ok(), "closed cleanly by the deadline: {result:?}");
        assert!(elapsed >= Duration::from_secs(5), "waited for the deadline, not a per-byte timeout: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(15));
    }

    /// A slow HTTP header is closed by the same deadline; it never hangs.
    #[test]
    fn a_stalled_http_header_is_closed_by_the_handshake_deadline() {
        let stand = stand(open_everything());
        let mut socket = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        socket.write_all(b"GET http://example.org/ HTTP/1.1\r\n").unwrap();
        let started = std::time::Instant::now();
        let mut rest = Vec::new();
        let result = socket.read_to_end(&mut rest);
        let elapsed = started.elapsed();
        assert!(result.is_ok(), "closed cleanly by the deadline: {result:?}");
        assert!(elapsed >= Duration::from_secs(5), "waited for the deadline: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(15));
    }

    /// Connections beyond the cap of handshakes in progress are closed at once and counted.
    #[test]
    fn connections_over_the_cap_are_closed_at_once_and_counted() {
        let stand = stand(open_everything());
        let addr = stand.proxy.addr();
        let mut clients = Vec::new();
        for _ in 0..MAX_LOCAL_CLIENTS + 16 {
            if let Ok(socket) = std::net::TcpStream::connect(addr) {
                clients.push(socket);
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while stand.proxy.refused.load(std::sync::atomic::Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            stand.proxy.refused.load(std::sync::atomic::Ordering::Relaxed) >= 1,
            "a connection over the cap is closed and counted"
        );
    }

    /// A client that closed after its request (a tab closed on a long poll) does not keep a silent
    /// origin's stream — and its socket on the exit — open: the stream ends once the response has been
    /// quiet for `QUIET_AFTER_CLIENT_END`, and the origin sees its connection close.
    #[test]
    fn an_abandoned_plain_request_to_a_silent_origin_is_ended() {
        let (closed, origin_closed) = std::sync::mpsc::channel();
        let port = origin(move |mut socket| {
            let _ = read_head(&mut socket);
            let mut probe = [0_u8; 1];
            socket.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let start = std::time::Instant::now();
            let _ = socket.read(&mut probe); // returns when the exit closes our connection
            let _ = closed.send(start.elapsed());
        });
        let stand = stand(open_everything());
        let mut client = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
        client.write_all(format!("GET http://127.0.0.1:{port}/poll HTTP/1.1
Host: x

").as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        drop(client);
        let waited = origin_closed.recv_timeout(Duration::from_secs(15)).expect("the origin's connection is closed");
        assert!(waited < Duration::from_secs(10), "ended after the quiet period, not held: {waited:?}");
    }

    /// The cap counts handshakes in progress only: a connection past its handshake (a CONNECT tunnel
    /// carrying data) holds no place, so a full cap's worth of new handshakes still fits beside it.
    #[test]
    fn an_established_connection_does_not_hold_a_place_in_the_handshake_cap() {
        let port = origin(|socket| {
            std::thread::sleep(Duration::from_secs(10));
            drop(socket);
        });
        let stand = stand(open_everything());
        let addr = stand.proxy.addr();
        let mut tunnel = std::net::TcpStream::connect(addr).unwrap();
        tunnel.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tunnel.write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).unwrap();
        let mut status = [0_u8; 12];
        tunnel.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 200", "the tunnel is up");

        let clients: Vec<_> = (0..MAX_LOCAL_CLIENTS).filter_map(|_| std::net::TcpStream::connect(addr).ok()).collect();
        assert_eq!(clients.len(), MAX_LOCAL_CLIENTS);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            stand.proxy.refused.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the established tunnel left room for a full cap of handshakes"
        );
    }

    /// A direct neighbour carries a proxy stream as a bulk stream of the hop itself: the opener picks
    /// it, the head is `OEXS` + session id + the open, and bytes go both ways with the half-close
    /// passed on.
    #[test]
    fn a_direct_exit_stream_uses_the_bulk_lane_and_carries_both_ways() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client);
        let bulk = Arc::new(std::sync::Mutex::new(Some(BulkStream { send: Box::new(client_write), recv: Box::new(client_read) })));
        let take_bulk = Arc::clone(&bulk);
        let direct: Arc<dyn Fn() -> Option<BulkStream> + Send + Sync> = Arc::new(move || take_bulk.lock().unwrap().take());
        let stand = stand_with_direct(open_everything(), Some(direct));
        let session = stand.session;
        let open = ExitOpen { target: ExitTarget::Name("example.org".into()), port: 443 };
        let for_side = open.clone();
        let answer = stand.waiter.block_on(async move {
            let exit_side = tokio::spawn(async move {
                let mut got_session = [0_u8; 8];
                server.read_exact(&mut got_session).await.unwrap();
                assert_eq!(got_session, session);
                assert_eq!(ExitOpen::read(&mut server).await.unwrap(), for_side);
                server.write_all(&[ExitAnswer::Ready as u8]).await.unwrap();
                let mut buffer = vec![0_u8; 4096];
                loop {
                    let read = server.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    server.write_all(&buffer[..read].to_ascii_uppercase()).await.unwrap();
                }
                server.shutdown().await.unwrap();
            });
            let (answer, stream) = stand.route.open(&open).await;
            assert_eq!(answer, ExitAnswer::Ready);
            let (mut send, mut recv) = stream.expect("a stream on Ready");
            send.write_all(b"through my pc").await.unwrap();
            send.shutdown().await.unwrap();
            let mut back = Vec::new();
            recv.read_to_end(&mut back).await.unwrap();
            assert_eq!(back, b"THROUGH MY PC", "the answer comes back after a half-close");
            exit_side.await.unwrap();
            answer
        });
        assert_eq!(answer, ExitAnswer::Ready);
        assert!(bulk.lock().unwrap().is_none(), "a direct neighbour goes over the hop's bulk lane");
    }

    /// Through a relay (no bulk plane of the hop), or when the bulk open fails, the stream goes over
    /// the inner QUIC tunnel and still carries both ways.
    #[test]
    fn without_a_bulk_lane_an_exit_stream_falls_back_to_the_tunnel() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let port = echo();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let direct = Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            None
        });
        let stand = stand_with_direct(open_everything(), Some(direct));
        let open = ExitOpen { target: ExitTarget::Address("127.0.0.1".parse().unwrap()), port };
        let (answer, stream) = stand.waiter.block_on(stand.route.open(&open));
        assert_eq!(answer, ExitAnswer::Ready);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "the bulk lane was tried once");
        let (mut send, mut recv) = stream.expect("a stream on Ready");
        stand.waiter.block_on(async move {
            send.write_all(b"via the tunnel").await.unwrap();
            send.shutdown().await.unwrap();
            let mut back = Vec::new();
            recv.read_to_end(&mut back).await.unwrap();
            assert_eq!(back, b"VIA THE TUNNEL");
        });
    }

    /// A bulk stream that opens but gives no answer byte falls back over the tunnel once, and the
    /// session skips the bulk lane for a while after.
    #[test]
    fn a_bulk_stream_without_an_answer_falls_back_once_and_is_skipped_after() {
        let port = echo();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let direct = Arc::new(move || {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // A bulk lane that accepts the head and then closes without an answer.
            let (client, server) = tokio::io::duplex(64 * 1024);
            drop(server);
            let (recv, send) = tokio::io::split(client);
            Some(BulkStream { send: Box::new(send), recv: Box::new(recv) })
        });
        let stand = stand_with_direct(open_everything(), Some(direct));
        let open = ExitOpen { target: ExitTarget::Address("127.0.0.1".parse().unwrap()), port };
        let (answer, stream) = stand.waiter.block_on(stand.route.open(&open));
        assert_eq!(answer, ExitAnswer::Ready, "the tunnel carried it after the silent bulk stream");
        assert!(stream.is_some());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "bulk was tried once");
        let (answer, stream) = stand.waiter.block_on(stand.route.open(&open));
        assert_eq!(answer, ExitAnswer::Ready);
        assert!(stream.is_some());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "after a bulk failure the session skips the bulk lane"
        );
    }

    /// The `OEXS` service has no idle limit (the proxy session answers for its own liveness), the
    /// proxy budget, a short opening deadline and a 10 s first-request deadline.
    #[test]
    fn the_exit_service_rules_have_no_idle_limit_and_a_short_open() {
        let rules = crate::app_exit_sessions::exit_bulk_rules();
        assert!(rules.idle.is_none(), "a proxy stream may be silent for hours");
        assert_eq!(rules.budget, omni_mesh_runtime::BulkBudgetClass::Proxy);
        assert_eq!(rules.open_timeout, crate::app_exit_sessions::EXIT_BULK_OPEN_TIMEOUT);
        assert!(rules.open_timeout <= Duration::from_secs(3));
        assert_eq!(rules.first_request, Duration::from_secs(10));
        assert_eq!(omni_mesh_runtime::BulkBudgetClass::Proxy.max_per_peer(), 128);
        assert_eq!(omni_mesh_runtime::BulkBudgetClass::Proxy.max_total(), 1024);
    }

    #[test]
    fn proxy_requests_parse_connect_and_absolute_form_and_refuse_the_rest() {
        let connect = "CONNECT ntfy.sh:443 HTTP/1.1\r\nHost: ntfy.sh:443\r\nProxy-Authorization: basic b21uaTp4\r\n\r\n";
        assert_eq!(
            parse_http_request(connect),
            Some(LocalHttpRequest::Connect(ExitOpen { target: ExitTarget::Name("ntfy.sh".into()), port: 443 }))
        );

        let plain = "GET http://Relay.Example:8080/a?b=1 HTTP/1.1\r\nHost: Wrong.Example\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic eA==\r\nAccept: */*\r\n\r\n";
        let Some(LocalHttpRequest::Plain { open, head, body, upgrade }) = parse_http_request(plain) else {
            panic!("a plain absolute-form request")
        };
        assert_eq!(open, ExitOpen { target: ExitTarget::Name("relay.example".into()), port: 8080 });
        assert_eq!(body, BodyFraming::None);
        assert!(!upgrade);
        // Host comes from the absolute-form authority, not from the client's own header.
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "GET /a?b=1 HTTP/1.1\r\nHost: Relay.Example:8080\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        let Some(LocalHttpRequest::Plain { head, .. }) = parse_http_request("GET http://host HTTP/1.1\r\n\r\n") else {
            panic!("a plain request without a path")
        };
        assert!(String::from_utf8(head).unwrap().starts_with("GET / HTTP/1.1\r\n"));
        let Some(LocalHttpRequest::Plain { open, .. }) = parse_http_request("GET http://user:pw@[2606:4700::1111]:8080/x HTTP/1.1\r\n\r\n") else {
            panic!("user info is dropped")
        };
        assert_eq!(open, ExitOpen { target: ExitTarget::Address("2606:4700::1111".parse().unwrap()), port: 8080 });
        let Some(LocalHttpRequest::Plain { open, .. }) = parse_http_request("GET http://[2606:4700::1111]/x HTTP/1.1\r\n\r\n") else {
            panic!("an IPv6 literal without a port takes the default")
        };
        assert_eq!(open, ExitOpen { target: ExitTarget::Address("2606:4700::1111".parse().unwrap()), port: 80 });

        // Bare LF ends a line too (RFC 9112 §2.2).
        let Some(LocalHttpRequest::Plain { head, .. }) = parse_http_request("GET http://host/x HTTP/1.1\nHost: host\n\n") else {
            panic!("a bare-LF request")
        };
        assert!(String::from_utf8(head).unwrap().starts_with("GET /x HTTP/1.1\r\nHost: host\r\n"));

        // Hop-by-hop headers named in Connection and the standard set go; Transfer-Encoding stays.
        let Some(LocalHttpRequest::Plain { head, body, .. }) = parse_http_request(
            "POST http://host/x HTTP/1.1\r\nConnection: X-Private, keep-alive\r\nKeep-Alive: 5\r\nTE: trailers\r\nTrailer: x\r\nX-Private: secret\r\nTransfer-Encoding: chunked\r\n\r\n",
        ) else {
            panic!("a chunked request")
        };
        let text = String::from_utf8(head).unwrap().to_ascii_lowercase();
        for gone in ["x-private", "keep-alive", "te:", "trailer:", "proxy-"] {
            assert!(!text.contains(gone), "{gone} survives: {text}");
        }
        assert!(text.contains("transfer-encoding: chunked"));
        assert_eq!(body, BodyFraming::Chunked);

        // A Connection token never strips the headers that frame the request.
        let Some(LocalHttpRequest::Plain { head, body, .. }) =
            parse_http_request("POST http://host/x HTTP/1.1\r\nConnection: content-length\r\nContent-Length: 3\r\n\r\n")
        else {
            panic!("a request with a length")
        };
        assert!(String::from_utf8(head).unwrap().to_ascii_lowercase().contains("content-length: 3"));
        assert_eq!(body, BodyFraming::Length(3));

        // An upgrade keeps its headers and its connection open.
        let Some(LocalHttpRequest::Plain { head, upgrade, .. }) = parse_http_request(
            "GET http://host/socket HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        ) else {
            panic!("an upgrade request")
        };
        assert!(upgrade);
        let text = String::from_utf8(head).unwrap();
        assert!(text.contains("Connection: Upgrade\r\n"));
        assert!(text.contains("Upgrade: websocket\r\n"));

        // Upgrade needs both the header and `Connection: upgrade`; either alone is a plain request and
        // the lone `Upgrade` header is dropped as hop-by-hop.
        for lone in [
            "GET http://host/x HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
            "GET http://host/x HTTP/1.1\r\nConnection: Upgrade\r\n\r\n",
        ] {
            let Some(LocalHttpRequest::Plain { head, upgrade, .. }) = parse_http_request(lone) else {
                panic!("a plain request: {lone:?}")
            };
            assert!(!upgrade, "{lone:?}");
            let text = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(!text.contains("upgrade"), "{text}");
            assert!(text.contains("connection: close"), "{text}");
        }

        for bad in [
            // Content-Length is digits only; folded header lines are refused.
            "POST http://host/x HTTP/1.1\r\nContent-Length: +5\r\n\r\n",
            "POST http://host/x HTTP/1.1\r\nContent-Length:\r\n\r\n",
            "POST http://host/x HTTP/1.1\r\nContent-Length: 1 2\r\n\r\n",
            "GET http://host/x HTTP/1.1\r\nX-A: b\r\n folded\r\n\r\n",
            "GET http://host/x HTTP/1.1\r\nX-A: b\r\n\tfolded\r\n\r\n",
            "GET https://ntfy.sh/ HTTP/1.1\r\n\r\n",
            "GET /relative HTTP/1.1\r\n\r\n",
            "CONNECT host:70000 HTTP/1.1\r\n\r\n",
            // A second Host header is refused rather than guessed at.
            "GET http://host/x HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n",
            // A transfer coding we cannot frame.
            "POST http://host/x HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n",
            // A length and a chunked framing together is ambiguous.
            "POST http://host/x HTTP/1.1\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            assert_eq!(parse_http_request(bad), None, "{bad:?}");
        }
    }

    /// A stand-in destination that echoes each chunk straight back, upper-cased, keeping the
    /// connection open (unlike [`echo`], which answers only at the end).
    fn live_echo() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                std::thread::spawn(move || {
                    let mut buffer = [0_u8; 4096];
                    loop {
                        match socket.read(&mut buffer) {
                            Ok(0) => break,
                            Ok(read) => {
                                if socket.write_all(&buffer[..read].to_ascii_uppercase()).is_err() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                });
            }
        });
        port
    }

    /// A SOCKS5 upstream that records the CONNECT request and answers success, then closes.
    fn socks_recording_upstream() -> (SocketAddr, std::sync::mpsc::Receiver<Vec<u8>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let Ok(mut socket) = socket else { continue };
                let mut greeting = [0_u8; 2];
                if socket.read_exact(&mut greeting).is_err() {
                    continue;
                }
                let mut methods = vec![0_u8; usize::from(greeting[1])];
                let _ = socket.read_exact(&mut methods);
                let _ = socket.write_all(&[5, 0]);
                let mut head = [0_u8; 4];
                if socket.read_exact(&mut head).is_err() {
                    continue;
                }
                let mut request = head.to_vec();
                match head[3] {
                    1 => {
                        let mut address = [0_u8; 4];
                        let _ = socket.read_exact(&mut address);
                        request.extend_from_slice(&address);
                    }
                    4 => {
                        let mut address = [0_u8; 16];
                        let _ = socket.read_exact(&mut address);
                        request.extend_from_slice(&address);
                    }
                    3 => {
                        let mut len = [0_u8; 1];
                        let _ = socket.read_exact(&mut len);
                        let mut name = vec![0_u8; usize::from(len[0])];
                        let _ = socket.read_exact(&mut name);
                        request.push(len[0]);
                        request.extend_from_slice(&name);
                    }
                    _ => {}
                }
                let mut port = [0_u8; 2];
                let _ = socket.read_exact(&mut port);
                request.extend_from_slice(&port);
                let _ = tx.send(request);
                let _ = socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        (at, rx)
    }

    /// Every numeric host form is an address at the door, on both sides: the exit's open reader and
    /// the local SOCKS5 that builds one. A private address in any numeric form meets the public-only
    /// check; `localhost` and single-label names are refused.
    #[test]
    fn numeric_host_forms_are_addresses_at_the_door_and_localhost_is_refused() {
        // C: an open whose "name" is numeric becomes the address.
        for (host, expected) in [
            ("1.1.1.1", "1.1.1.1"),
            ("16843009", "1.1.1.1"),
            ("0x1.0x1.0x1.0x1", "1.1.1.1"),
            ("01.01.01.01", "1.1.1.1"),
            ("1.1.257", "1.1.1.1"),
            ("[::ffff:1.1.1.1]", "1.1.1.1"),
        ] {
            let mut bytes = vec![OPEN_VERSION, 1, host.len() as u8];
            bytes.extend_from_slice(host.as_bytes());
            bytes.extend_from_slice(&443_u16.to_be_bytes());
            let open = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(ExitOpen::read(&mut bytes.as_slice()))
                .unwrap_or_else(|| panic!("{host} reads"));
            assert_eq!(open.target, ExitTarget::Address(expected.parse().unwrap()), "{host}");
        }

        let unreached: Resolver = Arc::new(|_name, _port| panic!("an address is never resolved"));
        let stand = stand(serving(ExitWay::Direct, false, unreached));
        // A private address written as a decimal still meets the public-only check.
        for host in ["3405803783", "0xcb.0x0.0x71.0x7", "203.0.113.7"] {
            let (code, _) = socks5(&stand.proxy, &[0], "", "", &name(host), 443);
            assert_eq!(code, 0x02, "{host} is a private address");
        }
        // Single-label and localhost names are refused on the exit.
        for host in ["localhost", "printer", "x.localhost"] {
            let (code, _) = socks5(&stand.proxy, &[0], "", "", &name(host), 443);
            assert_eq!(code, 0x02, "{host} is refused");
        }
    }

    /// On the local-SOCKS5 way (a VPN client) a name goes to the upstream as a name: C resolves
    /// nothing, so its own DNS never sees where the friend goes. A numeric name goes as the address.
    #[test]
    fn the_local_socks5_way_hands_a_name_to_the_upstream_as_a_name() {
        let (upstream, asked) = socks_recording_upstream();
        let unreached: Resolver = Arc::new(|_name, _port| panic!("C resolves nothing on the VPN way"));
        let stand = stand(serving(ExitWay::LocalSocks5 { upstream }, false, unreached));

        let (code, _) = socks5(&stand.proxy, &[0], "", "", &name("site.example"), 443);
        assert_eq!(code, 0, "the upstream accepted");
        let request = asked.recv_timeout(Duration::from_secs(5)).expect("the upstream was asked");
        let mut expected = vec![5, 1, 0, 3, b"site.example".len() as u8];
        expected.extend_from_slice(b"site.example");
        expected.extend_from_slice(&443_u16.to_be_bytes());
        assert_eq!(request, expected, "the name went as a name");

        let (code, _) = socks5(&stand.proxy, &[0], "", "", &name("16843009"), 443);
        assert_eq!(code, 0);
        let request = asked.recv_timeout(Duration::from_secs(5)).expect("the upstream was asked");
        assert_eq!(request, vec![5, 1, 0, 1, 1, 1, 1, 1, 1, 187], "a numeric name went as its address");
    }

    /// A change of the way out cuts the streams running the old way (nothing keeps going out of the
    /// real IP after a switch to the VPN); saving the same way again cuts nothing.
    #[test]
    fn a_change_of_the_way_out_closes_streams_on_the_old_way() {
        let resolve: Resolver = Arc::new(|_name, port| vec![SocketAddr::new("127.0.0.1".parse().unwrap(), port)]);
        let serving = serving(ExitWay::Direct, true, resolve);
        let policy = Arc::clone(&serving.policy);
        let active = Arc::clone(&serving.active);
        let stand = stand(serving);
        let port = live_echo();

        let (code, mut stream) = socks5(&stand.proxy, &[0], "", "", &name("a.test"), port);
        assert_eq!(code, 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while active.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the stream registered");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut back = [0_u8; 2];
        let set_way = |way: ExitWay| {
            let way = Arc::new(way);
            *policy.write().unwrap() = Arc::clone(&way);
            crate::app_exit_proxy::cancel_streams_now_blocked(&active, &way);
        };

        set_way(ExitWay::Direct);
        stream.write_all(b"aa").unwrap();
        stream.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"AA", "the same way again: the stream keeps working");

        set_way(ExitWay::LocalSocks5 { upstream: SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 9)) });
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buffer = [0_u8; 8];
        assert_eq!(stream.read(&mut buffer).unwrap_or(0), 0, "the direct stream is closed after the switch");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !active.lock().unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline, "the closed stream left the registry");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A stream is registered before it dials: a change of the way out that arrives while it is still
    /// dialing cuts it, and it never answers `Ready`.
    #[test]
    fn a_stream_mid_dial_is_cut_by_a_change_of_the_way_out() {
        use tokio::io::AsyncReadExt as _;
        let port = live_echo();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered = std::sync::Mutex::new(entered_tx);
        let release = std::sync::Mutex::new(release_rx);
        let resolve: Resolver = Arc::new(move |_name, port| {
            let _ = entered.lock().unwrap().send(());
            let _ = release.lock().unwrap().recv();
            vec![SocketAddr::new("127.0.0.1".parse().unwrap(), port)]
        });
        let serving = serving(ExitWay::Direct, true, resolve);
        let policy = Arc::clone(&serving.policy);
        let active = Arc::clone(&serving.active);
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let (client, server) = tokio::io::duplex(4096);
        let (mut client_read, _client_write) = tokio::io::split(client);
        let (server_read, server_write) = tokio::io::split(server);
        let open = ExitOpen { target: ExitTarget::Name("site.example".into()), port };
        let (_cancel_keep, cancel_rx) = watch::channel(false);
        let task = {
            let serving = serving.clone();
            runtime.spawn(async move {
                serve_exit_stream_after_open(Box::new(server_write), Box::new(server_read), open, &serving, cancel_rx).await
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("the dial began");

        let vpn = Arc::new(ExitWay::LocalSocks5 { upstream: SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 9)) });
        *policy.write().unwrap() = Arc::clone(&vpn);
        crate::app_exit_proxy::cancel_streams_now_blocked(&active, &vpn);
        release_tx.send(()).unwrap();

        let moved = runtime.block_on(task).unwrap();
        assert_eq!(moved, 0, "nothing was handed over");
        let mut answer = [0_u8; 1];
        runtime
            .block_on(async { tokio::time::timeout(Duration::from_secs(5), client_read.read_exact(&mut answer)).await })
            .expect("the answer came")
            .expect("an answer byte");
        assert_eq!(answer[0], ExitAnswer::NotAllowed as u8, "the mid-dial stream is refused, not opened");
    }

    /// An upstream at this profile's own local proxy port is a loop, refused before any dial.
    #[test]
    fn an_upstream_at_the_local_proxy_port_is_refused_as_a_loop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                if socket.is_ok() {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let upstream = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        let serving = serving(ExitWay::LocalSocks5 { upstream }, false, quick_resolve());
        serving.loop_guard.store(port, Ordering::Relaxed);
        let stand = stand(serving);
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], 443);
        assert_eq!(code, 0x01, "the loop is an upstream that cannot be used");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing was dialed");
    }

    /// The loop guard is live: a local proxy port that becomes known AFTER the session opened still
    /// stops an upstream at it.
    #[test]
    fn a_local_proxy_port_bound_after_the_session_opened_is_still_a_loop() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                if socket.is_ok() {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let upstream = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
        let serving = serving(ExitWay::LocalSocks5 { upstream }, false, quick_resolve());
        let guard = Arc::clone(&serving.loop_guard);
        // The session opens while nothing is bound (the guard reads 0)...
        let stand = stand(serving);
        // ...then the local proxy binds this port.
        guard.store(port, Ordering::Relaxed);
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &name("site.example"), 443);
        assert_eq!(code, 0x01, "the loop is an upstream that cannot be used");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(accepted.load(Ordering::SeqCst), 0, "nothing was dialed");
    }

    /// Live rules from `(lines, action)` pairs and «Всё остальное».
    fn local_rules(rules: &[(&[&str], ProxyRuleAction)], otherwise: ProxyRuleAction) -> LocalRules {
        LocalRules::new(crate::app_proxy_rules::compile(&rules_list(rules, otherwise)).expect("the rules compile"))
    }

    fn rules_list(rules: &[(&[&str], ProxyRuleAction)], otherwise: ProxyRuleAction) -> crate::ProxyRules {
        crate::ProxyRules {
            rules: rules
                .iter()
                .map(|(lines, action)| crate::ProxyRule {
                    enabled: true,
                    name: None,
                    entries: lines.iter().map(|line| (*line).to_string()).collect(),
                    action: *action,
                })
                .collect(),
            otherwise,
        }
    }

    /// An exit that counts the streams it is asked to open (the admission sees each stream once with
    /// 0 bytes).
    fn counting_serving() -> (ExitServing, Arc<AtomicU64>) {
        let opened = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&opened);
        let mut serving = serving(ExitWay::Direct, true, quick_resolve());
        serving.admit = Arc::new(move |_, bytes| {
            if bytes == 0 {
                counted.fetch_add(1, Ordering::SeqCst);
            }
            Admission::Allow
        });
        (serving, opened)
    }

    fn echoes(socket: &mut std::net::TcpStream) -> bool {
        let mut back = [0_u8; 2];
        socket.write_all(b"aa").is_ok() && socket.read_exact(&mut back).is_ok() && &back == b"AA"
    }

    /// The first matching rule chooses: «Блокировать» answers 0x02 and opens nothing, «Напрямую» is
    /// dialed by A itself (the friend sees no stream), and the rest goes through the friend.
    #[test]
    fn the_rules_send_a_connection_through_the_friend_directly_or_nowhere() {
        let port = live_echo();
        let (serving, opened) = counting_serving();
        let rules = local_rules(
            &[(&[".blocked.example"], ProxyRuleAction::Block), (&["127.0.0.1"], ProxyRuleAction::Direct)],
            ProxyRuleAction::ViaFriend,
        );
        let stand = stand_with_rules(serving, rules);

        let (code, _) = socks5(&stand.proxy, &[0], "", "", &name("www.blocked.example"), port);
        assert_eq!(code, 0x02, "blocked by the rule");
        let (code, mut direct) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0, "dialed directly");
        assert!(echoes(&mut direct));
        assert_eq!(opened.load(Ordering::SeqCst), 0, "neither went to the friend");

        let (code, mut via) = socks5(&stand.proxy, &[0], "", "", &name("localhost"), port);
        assert_eq!(code, 0, "through the friend");
        assert!(echoes(&mut via));
        assert_eq!(opened.load(Ordering::SeqCst), 1, "the friend opened it");
    }

    /// A rules change closes an open connection whose action it changes and keeps the others.
    #[test]
    fn a_rules_change_closes_the_connections_it_sends_elsewhere() {
        let port = live_echo();
        let (serving, _) = counting_serving();
        let rules = local_rules(&[(&["127.0.0.1"], ProxyRuleAction::Direct)], ProxyRuleAction::ViaFriend);
        let stand = stand_with_rules(serving, rules.clone());
        let (code, mut direct) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0);
        let (code, mut via) = socks5(&stand.proxy, &[0], "", "", &name("localhost"), port);
        assert_eq!(code, 0);
        assert!(echoes(&mut direct) && echoes(&mut via));

        rules.replace(crate::app_proxy_rules::compile(&rules_list(&[], ProxyRuleAction::ViaFriend)).unwrap());
        direct.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buffer = [0_u8; 8];
        assert_eq!(direct.read(&mut buffer).unwrap_or(0), 0, "the direct connection now goes through the friend: closed");
        assert!(echoes(&mut via), "the friend's connection kept its action and keeps working");
    }

    /// A «Напрямую» connection to a name is closed when a later save blocks the address the name went
    /// to, even though the name still chooses «Напрямую».
    #[test]
    fn a_save_that_blocks_the_address_a_direct_name_went_to_closes_it() {
        let port = live_echo();
        let (serving, _) = counting_serving();
        let rules = local_rules(&[(&["localhost"], ProxyRuleAction::Direct)], ProxyRuleAction::ViaFriend);
        let stand = stand_with_rules(serving, rules.clone());
        let (code, mut direct) = socks5(&stand.proxy, &[0], "", "", &name("localhost"), port);
        assert_eq!(code, 0);
        assert!(echoes(&mut direct));

        rules.replace(
            crate::app_proxy_rules::compile(&rules_list(
                &[(&["127.0.0.0/8", "::1"], ProxyRuleAction::Block), (&["localhost"], ProxyRuleAction::Direct)],
                ProxyRuleAction::ViaFriend,
            ))
            .unwrap(),
        );
        direct.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buffer = [0_u8; 8];
        assert_eq!(direct.read(&mut buffer).unwrap_or(0), 0, "its address is blocked now: closed");
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &name("localhost"), port);
        assert_eq!(code, 0x02, "a new one to that name is refused");
    }

    /// The couriers' sign (in the proxy URL handed to them) goes through the friend past the rules;
    /// no sign or a wrong one goes by the rules.
    #[test]
    fn the_couriers_sign_goes_through_the_friend_past_the_rules() {
        let port = live_echo();
        let (serving, opened) = counting_serving();
        let stand = stand_with_rules(serving, local_rules(&[], ProxyRuleAction::Block));
        let url = stand.proxy.http_proxy_url();
        let credentials = url.strip_prefix("http://").and_then(|rest| rest.rsplit_once('@')).map(|(user, _)| user).unwrap();
        assert!(credentials.starts_with("omni-courier:"), "{url}");
        let basic = |value: &str| {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(value)
        };
        let connect = |authorization: Option<String>| {
            let mut request = format!("CONNECT localhost:{port} HTTP/1.1\r\nHost: localhost:{port}\r\n");
            if let Some(authorization) = authorization {
                request.push_str(&format!("Proxy-Authorization: Basic {authorization}\r\n"));
            }
            request.push_str("\r\n");
            let mut socket = std::net::TcpStream::connect(stand.proxy.addr()).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
            socket.write_all(request.as_bytes()).unwrap();
            let mut answer = [0_u8; 12];
            socket.read_exact(&mut answer).unwrap();
            String::from_utf8_lossy(&answer).to_string()
        };
        assert_eq!(connect(Some(basic(credentials))), "HTTP/1.1 200", "the courier goes through the friend");
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        assert_eq!(connect(None), "HTTP/1.1 403", "no sign: the rules block it");
        assert_eq!(connect(Some(basic("omni-courier:00"))), "HTTP/1.1 403", "a wrong sign: the rules block it");
        assert_eq!(opened.load(Ordering::SeqCst), 1, "only the courier reached the friend");
    }

    /// «Напрямую» back to the local proxy's own port is a loop and refused.
    #[test]
    fn a_direct_connection_back_to_the_local_proxy_is_refused() {
        let (serving, _) = counting_serving();
        let stand = stand_with_rules(serving, local_rules(&[], ProxyRuleAction::Direct));
        let own = stand.proxy.addr().port();
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], own);
        assert_eq!(code, 0x02, "a loop");
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &[1, 0, 0, 0, 0], own);
        assert_eq!(code, 0x02, "the unspecified address is this machine too");
    }

    /// A chunk the speed bucket asks to wait for is sent after the wait; the stream is not cut (a cut
    /// with FIN would look like a complete response to the application).
    #[test]
    fn a_chunk_over_the_speed_budget_waits_without_cutting_the_stream() {
        let port = echo();
        let mut serving = open_everything();
        let waits = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&waits);
        serving.admit = Arc::new(move |_, bytes| {
            if bytes == 0 {
                return Admission::Allow;
            }
            if counted.fetch_add(1, Ordering::SeqCst) < 2 {
                Admission::Wait(Duration::from_millis(10))
            } else {
                Admission::Allow
            }
        });
        let stand = stand(serving);
        let (code, mut socket) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0);
        socket.write_all(b"paced").unwrap();
        socket.shutdown(std::net::Shutdown::Write).unwrap();
        let mut back = Vec::new();
        socket.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"PACED", "the waited chunk was carried, not cut");
        assert!(waits.load(Ordering::SeqCst) >= 1, "a chunk really waited");
    }

    #[test]
    fn only_public_addresses_count_as_the_internet() {
        for public in ["1.1.1.1", "8.8.8.8", "2606:4700::1111"] {
            assert!(is_public_ip(public.parse().unwrap()), "{public}");
        }
        for private in [
            "127.0.0.1", "10.1.2.3", "172.16.0.1", "192.168.1.1", "169.254.1.1", "100.64.0.1", "0.0.0.0", "224.0.0.1",
            "255.255.255.255", "240.0.0.1", "198.18.0.1", "192.0.2.1", "::1", "fd12::1", "fe80::1", "ff02::1", "2001:db8::1",
            "::ffff:192.168.1.1", "64:ff9b::192.168.1.1", "2002:c0a8:0101::",
        ] {
            assert!(!is_public_ip(private.parse().unwrap()), "{private}");
        }
    }

    /// A UDP stand-in destination on loopback: answers each datagram upper-cased, and counts them.
    fn udp_echo() -> (u16, Arc<AtomicU64>) {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        let seen = Arc::new(AtomicU64::new(0));
        let counted = Arc::clone(&seen);
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 2048];
            while let Ok((len, from)) = socket.recv_from(&mut buffer) {
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = socket.send_to(&buffer[..len].to_ascii_uppercase(), from);
            }
        });
        (port, seen)
    }

    /// `UDP ASSOCIATE` at the local proxy: the control connection (keep it open) and the relay.
    fn udp_associate(proxy: &LocalProxy) -> (std::net::TcpStream, SocketAddr) {
        let mut control = std::net::TcpStream::connect(proxy.addr()).unwrap();
        control.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        control.write_all(&[5, 1, 0]).unwrap();
        let mut choice = [0_u8; 2];
        control.read_exact(&mut choice).unwrap();
        assert_eq!(choice, [5, 0]);
        control.write_all(&[5, 3, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut reply = [0_u8; 10];
        control.read_exact(&mut reply).unwrap();
        assert_eq!(reply[..4], [5, 0, 0, 1], "UDP ASSOCIATE is granted with an IPv4 relay");
        let relay = SocketAddr::from(([reply[4], reply[5], reply[6], reply[7]], u16::from_be_bytes([reply[8], reply[9]])));
        assert!(relay.ip().is_loopback());
        (control, relay)
    }

    /// Send `payload` to `target:port` through the relay and wait up to `wait` for the answer: its
    /// sender as the SOCKS5 header says and its payload.
    /// The application's UDP socket (an association answers its first sender only).
    fn udp_client() -> std::net::UdpSocket {
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap()
    }

    fn udp_exchange(
        socket: &std::net::UdpSocket,
        relay: SocketAddr,
        target: &[u8],
        port: u16,
        payload: &[u8],
        wait: Duration,
    ) -> Option<(Vec<u8>, u16, Vec<u8>)> {
        socket.set_read_timeout(Some(wait)).unwrap();
        let mut datagram = vec![0, 0, 0];
        datagram.extend_from_slice(target);
        datagram.extend_from_slice(&port.to_be_bytes());
        datagram.extend_from_slice(payload);
        socket.send_to(&datagram, relay).unwrap();
        let mut buffer = [0_u8; 2048];
        let (len, from) = socket.recv_from(&mut buffer).ok()?;
        assert_eq!(from, relay, "answers come from the relay");
        let answer = &buffer[..len];
        assert_eq!(answer[..3], [0, 0, 0]);
        let address_len = match answer[3] {
            1 => 1 + 4,
            4 => 1 + 16,
            3 => 2 + usize::from(answer[4]),
            other => panic!("address type {other}"),
        };
        let address = answer[3..3 + address_len].to_vec();
        let at = 3 + address_len;
        Some((address, u16::from_be_bytes([answer[at], answer[at + 1]]), answer[at + 2..].to_vec()))
    }

    /// UDP through the friend: a datagram to an address and one to a name the exit resolves reach the
    /// destination, and each answer comes back under the address or name the application used.
    #[test]
    fn udp_through_the_friend_reaches_the_destination_and_its_answer_comes_back() {
        let (port, seen) = udp_echo();
        let resolve: Resolver = Arc::new(|name, port| {
            if name == "echo.test" {
                vec![SocketAddr::from(([127, 0, 0, 1], port))]
            } else {
                Vec::new()
            }
        });
        let stand = stand(serving(ExitWay::Direct, true, resolve));
        let (_control, relay) = udp_associate(&stand.proxy);
        let client = udp_client();
        let by_address = udp_exchange(&client, relay, &[1, 127, 0, 0, 1], port, b"ping", Duration::from_secs(10)).expect("an answer");
        assert_eq!(by_address, (vec![1, 127, 0, 0, 1], port, b"PING".to_vec()));
        let by_name = udp_exchange(&client, relay, &name("echo.test"), port, b"quic", Duration::from_secs(10)).expect("an answer by name");
        assert_eq!(by_name, (name("echo.test"), port, b"QUIC".to_vec()), "the answer carries the name");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let stranger = udp_client();
        assert_eq!(
            udp_exchange(&stranger, relay, &[1, 127, 0, 0, 1], port, b"x", Duration::from_millis(500)),
            None,
            "another sender is not the application"
        );
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    /// Each datagram is decided by the rules on its own: «Блокировать» drops it, «Напрямую» sends it
    /// from this device, «Через друга» to the exit (which here refuses loopback, so nothing arrives).
    #[test]
    fn udp_datagrams_are_dropped_sent_directly_or_through_the_friend_by_the_rules() {
        let (direct_port, direct_seen) = udp_echo();
        let (blocked_port, blocked_seen) = udp_echo();
        let (friend_port, friend_seen) = udp_echo();
        let direct_line = format!("port:{direct_port}");
        let blocked_line = format!("port:{blocked_port}");
        let rules = local_rules(
            &[(&["network:udp", direct_line.as_str()], ProxyRuleAction::Direct), (&[blocked_line.as_str()], ProxyRuleAction::Block)],
            ProxyRuleAction::ViaFriend,
        );
        let stand = stand_with_rules(serving(ExitWay::Direct, false, quick_resolve()), rules.clone());
        let (_control, relay) = udp_associate(&stand.proxy);
        let client = udp_client();
        let direct = udp_exchange(&client, relay, &[1, 127, 0, 0, 1], direct_port, b"direct", Duration::from_secs(10));
        assert_eq!(direct, Some((vec![1, 127, 0, 0, 1], direct_port, b"DIRECT".to_vec())));
        assert_eq!(udp_exchange(&client, relay, &[1, 127, 0, 0, 1], blocked_port, b"x", Duration::from_millis(700)), None);
        assert_eq!(udp_exchange(&client, relay, &[1, 127, 0, 0, 1], friend_port, b"x", Duration::from_millis(1500)), None);
        assert_eq!(
            (direct_seen.load(Ordering::SeqCst), blocked_seen.load(Ordering::SeqCst), friend_seen.load(Ordering::SeqCst)),
            (1, 0, 0),
            "only the direct datagram arrived: the exit refuses loopback"
        );
        let recent = rules.recent();
        let actions: Vec<_> = recent.iter().map(|seen| (seen.port, seen.network, seen.action)).collect();
        assert_eq!(
            actions,
            vec![
                (friend_port, ProxyNetwork::Udp, ProxyRuleAction::ViaFriend),
                (blocked_port, ProxyNetwork::Udp, ProxyRuleAction::Block),
                (direct_port, ProxyNetwork::Udp, ProxyRuleAction::Direct),
            ],
            "the editor sees the destinations, newest first"
        );
    }

    /// A `process:` rule decides by the program that opened the connection: this test's own program
    /// is blocked by name, another program's rule does not touch it.
    #[cfg(windows)]
    #[test]
    fn a_program_rule_decides_by_the_program_that_opened_the_connection() {
        let port = echo();
        let own = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_string();
        let own_line = format!("process:{}", own.to_uppercase());
        let rules = local_rules(
            &[(&["process:someone-else.exe"], ProxyRuleAction::Direct), (&[own_line.as_str(), "network:tcp"], ProxyRuleAction::Block)],
            ProxyRuleAction::ViaFriend,
        );
        let stand = stand_with_rules(open_everything(), rules.clone());
        let (code, _) = socks5(&stand.proxy, &[0], "", "", &[1, 127, 0, 0, 1], port);
        assert_eq!(code, 0x02, "this program's connection is blocked by its rule");
        let recent = rules.recent();
        assert_eq!(recent[0].program.as_deref(), Some(own.as_str()));
        assert_eq!(recent[0].rule_index, Some(1));
    }
}
