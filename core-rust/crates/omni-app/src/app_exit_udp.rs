//! UDP through the local proxy and the friend's exit (docs/decisions/proxy-full.md «UDP»).
//!
//! On A, SOCKS5 `UDP ASSOCIATE` (RFC 1928 §7): the application gets a loopback UDP socket; each of its
//! datagrams is decided by the rules on its own (network `udp`, its port, the program of the control
//! connection) — dropped, sent from this device, or put into the association's one stream to the
//! friend. On C, that stream carries framed datagrams both ways; C sends them from its own UDP socket
//! (or a `UDP ASSOCIATE` of its VPN client's SOCKS5) under the same checks a TCP stream meets.
//!
//! A frame on the stream: `[len u16 BE][kind, len, host, port — as an ExitOpen without its version]
//! [payload]`, `len` counting everything after itself.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use omni_types::{OmniError, OmniResult};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::app_exit_proxy::{
    classify_host, is_public_ip, loops_to_local_proxy, refuses_name, resolve_here, ActiveRegistration, Admission, ExitAnswer,
    ExitOpen, ExitRecv, ExitRoute, ExitSend, ExitServing, ExitTarget, ExitWay,
};
use crate::app_proxy_rules::{normalize_ip, ProxyNetwork, ProxyRuleAction, RuleContext};

/// The first byte of a UDP association stream (a TCP stream starts with its open's version, 1).
pub(crate) const UDP_REQUEST: u8 = 2;
/// An association with no datagram either way for this long ends.
const UDP_IDLE: Duration = Duration::from_secs(120);
/// The largest UDP payload (IPv4's limit; a frame must also fit its 16-bit length).
const MAX_DATAGRAM: usize = 65_507;
/// Datagrams waiting for the friend's stream; over it they are dropped, as a full link drops them.
const FRIEND_QUEUE: usize = 256;
/// After the friend's stream failed to open, datagrams for it are dropped for this long.
const FRIEND_RETRY_AFTER: Duration = Duration::from_secs(5);

/// One frame: the address as an open has it (without the version), then the payload. `None` — too
/// large, or a target that cannot be encoded.
pub(crate) fn encode_frame(target: &ExitTarget, port: u16, payload: &[u8]) -> Option<Vec<u8>> {
    let mut address = ExitOpen { target: target.clone(), port }.encode().ok()?;
    address.remove(0);
    let len = u16::try_from(address.len() + payload.len()).ok()?;
    let mut frame = Vec::with_capacity(2 + usize::from(len));
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&address);
    frame.extend_from_slice(payload);
    Some(frame)
}

/// Read one frame. `Ok(None)` — the stream ended between frames; an error — it broke or a frame is
/// malformed.
pub(crate) async fn read_frame<R: AsyncRead + Unpin + ?Sized>(from: &mut R) -> std::io::Result<Option<(ExitTarget, u16, Vec<u8>)>> {
    let mut len = [0_u8; 2];
    match from.read_exact(&mut len).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let mut body = vec![0_u8; usize::from(u16::from_be_bytes(len))];
    from.read_exact(&mut body).await?;
    let mut cursor = body.as_slice();
    let open = ExitOpen::read_after_version(&mut cursor)
        .await
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "a malformed UDP frame"))?;
    Ok(Some((open.target, open.port, cursor.to_vec())))
}

/// A SOCKS5 UDP request header and its payload (RFC 1928 §7). Fragments (`FRAG ≠ 0`) are not taken.
fn parse_socks_udp(datagram: &[u8]) -> Option<(ExitTarget, u16, &[u8])> {
    let (head, rest) = datagram.split_at_checked(4)?;
    if head[0] != 0 || head[1] != 0 || head[2] != 0 {
        return None;
    }
    let (target, rest) = match head[3] {
        1 => {
            let (ip, rest) = rest.split_at_checked(4)?;
            (ExitTarget::Address(IpAddr::from(<[u8; 4]>::try_from(ip).ok()?)), rest)
        }
        4 => {
            let (ip, rest) = rest.split_at_checked(16)?;
            (ExitTarget::Address(IpAddr::from(<[u8; 16]>::try_from(ip).ok()?)), rest)
        }
        3 => {
            let (len, rest) = rest.split_first()?;
            let (name, rest) = rest.split_at_checked(usize::from(*len))?;
            (classify_host(std::str::from_utf8(name).ok()?)?, rest)
        }
        _ => return None,
    };
    let (port, payload) = rest.split_at_checked(2)?;
    Some((target, u16::from_be_bytes([port[0], port[1]]), payload))
}

/// The SOCKS5 UDP header for a reply from `target:port`.
fn socks_udp_header(target: &ExitTarget, port: u16) -> Vec<u8> {
    let mut header = vec![0, 0, 0];
    match target {
        ExitTarget::Name(name) => {
            header.push(3);
            header.push(u8::try_from(name.len()).unwrap_or(u8::MAX));
            header.extend_from_slice(&name.as_bytes()[..name.len().min(255)]);
        }
        ExitTarget::Address(IpAddr::V4(v4)) => {
            header.push(1);
            header.extend_from_slice(&v4.octets());
        }
        ExitTarget::Address(IpAddr::V6(v6)) => {
            header.push(4);
            header.extend_from_slice(&v6.octets());
        }
    }
    header.extend_from_slice(&port.to_be_bytes());
    header
}

/// A UDP socket for both families (IPv4 as mapped IPv6), on any port.
fn dual_stack_socket() -> std::io::Result<tokio::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(false)?;
    socket.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)).into())?;
    socket.set_nonblocking(true)?;
    tokio::net::UdpSocket::from_std(socket.into())
}

/// Where a dual-stack socket sends to reach `address`.
fn dual_stack_target(address: SocketAddr) -> SocketAddr {
    match address.ip() {
        IpAddr::V4(v4) => SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), address.port()),
        IpAddr::V6(_) => address,
    }
}

/// A sender as the rules and the reply map see it (a mapped IPv4 is that IPv4).
fn plain(address: SocketAddr) -> SocketAddr {
    SocketAddr::new(normalize_ip(address.ip()), address.port())
}

/// Until `signal` is set (a dropped sender counts: nothing can set it any more, so this never ends).
async fn fired(signal: &mut watch::Receiver<bool>) {
    if signal.wait_for(|set| *set).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Receive on `socket` if there is one; never otherwise.
async fn recv_maybe(socket: Option<&tokio::net::UdpSocket>, buffer: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_from(buffer).await,
        None => std::future::pending().await,
    }
}

// --- A: the association of the local proxy -----------------------------------------------------

/// The association's stream to the friend, carried by its own task.
struct FriendLink {
    out: mpsc::Sender<Vec<u8>>,
}

/// Serve one `UDP ASSOCIATE` on `control` (the version, command and address are read). Ends when the
/// control connection closes, the session ends, or nothing moves for [`UDP_IDLE`].
pub(crate) async fn serve_udp_associate(mut control: tokio::net::TcpStream, route: &ExitRoute) -> OmniResult<u64> {
    let io = |e: std::io::Error| OmniError::Transport(format!("socks5 udp: {e}"));
    let relay = match tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await {
        Ok(relay) => relay,
        Err(error) => {
            let _ = control.write_all(&[5, 0x01, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Err(io(error));
        }
    };
    let bound = relay.local_addr().map_err(io)?;
    let mut reply = vec![5, 0, 0, 1];
    reply.extend_from_slice(&Ipv4Addr::LOCALHOST.octets());
    reply.extend_from_slice(&bound.port().to_be_bytes());
    control.write_all(&reply).await.map_err(io)?;

    let control_peer = control.peer_addr().ok();
    let mut program: Option<Option<String>> = None;
    let mut client: Option<SocketAddr> = None;
    let mut direct: Option<tokio::net::UdpSocket> = None;
    // Where this association sent directly, and as what the application named it (the reply goes back
    // under that name); also the only senders whose datagrams are taken back.
    let mut sent_to: HashMap<SocketAddr, (ExitTarget, u16)> = HashMap::new();
    let mut resolved: HashMap<String, Vec<IpAddr>> = HashMap::new();
    let mut seen: HashSet<(String, u16)> = HashSet::new();
    let mut friend: Option<FriendLink> = None;
    let mut friend_retry_at: Option<tokio::time::Instant> = None;
    let (back_tx, mut back) = mpsc::channel::<(ExitTarget, u16, Vec<u8>)>(FRIEND_QUEUE);
    let mut cancel = route.cancellation();
    let mut moved = 0_u64;
    let mut from_app = vec![0_u8; MAX_DATAGRAM + 300];
    let mut from_direct = vec![0_u8; MAX_DATAGRAM];
    let mut control_byte = [0_u8; 1];
    let idle = tokio::time::sleep(UDP_IDLE);
    tokio::pin!(idle);
    crate::omni_app_trace_log("exit/udp", "association opened");
    loop {
        tokio::select! {
            biased;
            () = fired(&mut cancel) => break,
            read = control.read(&mut control_byte) => match read {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            },
            () = &mut idle => break,
            received = relay.recv_from(&mut from_app) => {
                let Ok((len, from)) = received else { continue };
                // Only this machine, and only the first sender: nobody else speaks for the application.
                if !from.ip().is_loopback() || client.is_some_and(|client| client != from) {
                    continue;
                }
                client = Some(from);
                let Some((target, port, payload)) = parse_socks_udp(&from_app[..len]) else { continue };
                idle.as_mut().reset(tokio::time::Instant::now() + UDP_IDLE);
                let rules = route.rules().current();
                if program.is_none() && rules.needs_process() {
                    program = Some(route.program_of(control_peer).await);
                }
                let program_name = program.as_ref().and_then(Option::as_deref);
                let context = RuleContext::new(port, ProxyNetwork::Udp, program_name);
                let decision = rules.decide(&target, &context);
                if seen.insert((crate::app_exit_proxy::host_text(&target), port)) {
                    route.rules().remember(&target, &context, program_name, decision);
                    let rule = decision.rule_index.map_or_else(|| "otherwise".to_string(), |index| (index + 1).to_string());
                    crate::omni_app_trace_log("exit/rule", &format!("udp rule={rule} action={:?}", decision.action));
                }
                match decision.action {
                    ProxyRuleAction::Block => {}
                    ProxyRuleAction::Direct => {
                        if direct.is_none() {
                            direct = dual_stack_socket().ok();
                        }
                        let Some(socket) = direct.as_ref() else { continue };
                        let addresses = match &target {
                            ExitTarget::Address(ip) => vec![*ip],
                            ExitTarget::Name(name) => match resolved.get(name) {
                                Some(addresses) => addresses.clone(),
                                None => {
                                    let found: Vec<IpAddr> = tokio::net::lookup_host((name.as_str(), port))
                                        .await
                                        .map(|addresses| addresses.map(|address| normalize_ip(address.ip())).collect())
                                        .unwrap_or_default();
                                    resolved.insert(name.clone(), found.clone());
                                    found
                                }
                            },
                        };
                        let own = [route.own_port(), bound.port()];
                        let chosen = addresses.into_iter().map(normalize_ip).find(|ip| {
                            let blocked = matches!(target, ExitTarget::Name(_)) && rules.blocks_resolved(decision.rule_index, *ip, &context);
                            let looped = (ip.is_loopback() || ip.is_unspecified()) && own.contains(&port);
                            !blocked && !looped
                        });
                        let Some(ip) = chosen else { continue };
                        let address = SocketAddr::new(ip, port);
                        if socket.send_to(payload, dual_stack_target(address)).await.is_ok() {
                            sent_to.insert(address, (target, port));
                            moved += payload.len() as u64;
                        }
                    }
                    ProxyRuleAction::ViaFriend => {
                        let Some(frame) = encode_frame(&target, port, payload) else { continue };
                        if friend.is_none() && friend_retry_at.is_none_or(|at| tokio::time::Instant::now() >= at) {
                            friend = Some(open_friend_link(route.clone(), back_tx.clone()));
                        }
                        if let Some(link) = &friend {
                            match link.out.try_send(frame) {
                                Ok(()) => moved += payload.len() as u64,
                                Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    friend = None;
                                    friend_retry_at = Some(tokio::time::Instant::now() + FRIEND_RETRY_AFTER);
                                }
                            }
                        }
                    }
                }
            },
            received = recv_maybe(direct.as_ref(), &mut from_direct) => {
                let Ok((len, from)) = received else { continue };
                let Some((target, port)) = sent_to.get(&plain(from)) else { continue };
                let Some(client) = client else { continue };
                let mut datagram = socks_udp_header(target, *port);
                datagram.extend_from_slice(&from_direct[..len]);
                if relay.send_to(&datagram, client).await.is_ok() {
                    moved += len as u64;
                    idle.as_mut().reset(tokio::time::Instant::now() + UDP_IDLE);
                }
            },
            Some((target, port, payload)) = back.recv() => {
                let Some(client) = client else { continue };
                let mut datagram = socks_udp_header(&target, port);
                datagram.extend_from_slice(&payload);
                if relay.send_to(&datagram, client).await.is_ok() {
                    moved += payload.len() as u64;
                    idle.as_mut().reset(tokio::time::Instant::now() + UDP_IDLE);
                }
            },
        }
    }
    crate::omni_app_trace_log("exit/udp", &format!("association closed moved={moved}"));
    Ok(moved)
}

/// Open the association's stream to the friend on its own task: frames queued on `out` go there, and
/// frames that come back go to `back`. The task ends (and `out` closes) when the stream cannot be
/// opened, breaks, or the association drops `out`.
fn open_friend_link(route: ExitRoute, back: mpsc::Sender<(ExitTarget, u16, Vec<u8>)>) -> FriendLink {
    let (out, mut queued) = mpsc::channel::<Vec<u8>>(FRIEND_QUEUE);
    tokio::spawn(async move {
        let (answer, stream) = route.open_udp().await;
        let Some((mut send, mut recv)) = stream.filter(|_| answer == ExitAnswer::Ready) else {
            return;
        };
        let mut cancel = route.cancellation();
        let writer = async {
            while let Some(frame) = queued.recv().await {
                if send.write_all(&frame).await.is_err() {
                    break;
                }
            }
            let _ = send.shutdown().await;
        };
        let reader = async {
            while let Ok(Some(frame)) = read_frame(&mut recv).await {
                if back.send(frame).await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            () = writer => {}
            () = reader => {}
            () = fired(&mut cancel) => {}
        }
    });
    FriendLink { out }
}

// --- C: the exit's side of an association ------------------------------------------------------

/// Serve one UDP association stream from A (its request byte is read).
pub(crate) async fn serve_exit_udp(mut send: ExitSend, mut recv: ExitRecv, serving: &ExitServing, cancel: watch::Receiver<bool>) -> u64 {
    let registration = ActiveRegistration::new(serving);
    let refuse = |mut send: ExitSend, answer: ExitAnswer| async move {
        let _ = send.write_all(&[answer as u8]).await;
        let _ = send.shutdown().await;
        0
    };
    if registration.rerouted(serving) || !serving.standing.load(std::sync::atomic::Ordering::SeqCst) {
        return refuse(send, ExitAnswer::NotAllowed).await;
    }
    let way = std::sync::Arc::clone(&registration.way);
    let outbound = match &*way {
        ExitWay::Direct => match dual_stack_socket() {
            Ok(socket) => Outbound::Direct(socket),
            Err(_) => return refuse(send, ExitAnswer::Unreachable).await,
        },
        ExitWay::LocalSocks5 { upstream } => {
            if loops_to_local_proxy(serving, *upstream) {
                return refuse(send, ExitAnswer::UpstreamDown).await;
            }
            match socks5_udp_associate(*upstream).await {
                Ok(upstream) => upstream,
                Err(answer) => return refuse(send, answer).await,
            }
        }
    };
    if send.write_all(&[ExitAnswer::Ready as u8]).await.is_err() {
        return 0;
    }
    crate::omni_app_trace_log("exit/udp", "served association opened");
    let moved = carry_exit_udp(&mut send, &mut recv, serving, cancel, registration, outbound).await;
    let _ = send.shutdown().await;
    crate::omni_app_trace_log("exit/udp", &format!("served association closed moved={moved}"));
    moved
}

/// Where C sends an association's datagrams.
enum Outbound {
    Direct(tokio::net::UdpSocket),
    /// A `UDP ASSOCIATE` of the VPN client's SOCKS5: its control connection (held open) and relay.
    Socks5 { _control: tokio::net::TcpStream, socket: tokio::net::UdpSocket, relay: SocketAddr },
}

async fn carry_exit_udp(
    send: &mut ExitSend,
    recv: &mut ExitRecv,
    serving: &ExitServing,
    mut cancel: watch::Receiver<bool>,
    mut registration: ActiveRegistration,
    outbound: Outbound,
) -> u64 {
    let allow_loopback = serving.allow_loopback;
    let permitted = |ip: IpAddr| is_public_ip(ip) || (allow_loopback && ip.is_loopback());
    // Where datagrams went, and as what A named the destination (and its window key).
    let mut sent_to: HashMap<SocketAddr, (ExitTarget, u16, Vec<u8>)> = HashMap::new();
    let mut resolved: HashMap<String, Vec<IpAddr>> = HashMap::new();
    let mut charged: HashSet<Vec<u8>> = HashSet::new();
    let mut moved = 0_u64;
    let mut buffer = vec![0_u8; MAX_DATAGRAM + 300];
    let idle = tokio::time::sleep(UDP_IDLE);
    tokio::pin!(idle);
    let socket = match &outbound {
        Outbound::Direct(socket) | Outbound::Socks5 { socket, .. } => socket,
    };
    // One reading goes on over the turns of the loop: begun anew each turn, it lost the part of a frame
    // it had whenever an answer came meanwhile, and the stream with it.
    async fn next(
        recv: &mut ExitRecv,
    ) -> (
        std::io::Result<Option<(ExitTarget, u16, Vec<u8>)>>,
        &mut ExitRecv,
    ) {
        (read_frame(recv).await, recv)
    }
    let reading = next(recv);
    tokio::pin!(reading);
    loop {
        tokio::select! {
            biased;
            () = fired(&mut cancel) => break,
            () = fired(&mut registration.stop) => break,
            () = &mut idle => break,
            (frame, recv) = &mut reading => {
                let Ok(Some((target, port, payload))) = frame else { break };
                reading.set(next(recv));
                idle.as_mut().reset(tokio::time::Instant::now() + UDP_IDLE);
                if refuses_name(&target, serving) || port == 0 {
                    continue;
                }
                let key = target.window_key(port);
                // A new destination takes a place in the window first, as a TCP open does; a datagram
                // over the owner's budget is dropped, not held (UDP does not wait).
                if !charged.contains(&key) {
                    if (serving.admit)(&key, 0) == Admission::Reject {
                        continue;
                    }
                    charged.insert(key.clone());
                }
                if (serving.admit)(&key, payload.len() as u64) != Admission::Allow {
                    continue;
                }
                match &outbound {
                    Outbound::Direct(socket) => {
                        let addresses = match &target {
                            ExitTarget::Address(ip) => vec![normalize_ip(*ip)],
                            ExitTarget::Name(name) => match resolved.get(name) {
                                Some(addresses) => addresses.clone(),
                                None => {
                                    let found: Vec<IpAddr> =
                                        resolve_here(serving, name, port).await.into_iter().map(|address| normalize_ip(address.ip())).collect();
                                    resolved.insert(name.clone(), found.clone());
                                    found
                                }
                            },
                        };
                        let Some(ip) = addresses.into_iter().find(|ip| permitted(*ip)) else { continue };
                        let address = SocketAddr::new(ip, port);
                        if socket.send_to(&payload, dual_stack_target(address)).await.is_ok() {
                            sent_to.insert(address, (target, port, key));
                            moved += payload.len() as u64;
                        }
                    }
                    Outbound::Socks5 { socket, relay, .. } => {
                        if let ExitTarget::Address(ip) = &target {
                            if !permitted(normalize_ip(*ip)) {
                                continue;
                            }
                        }
                        let mut datagram = socks_udp_header(&target, port);
                        datagram.extend_from_slice(&payload);
                        if socket.send_to(&datagram, *relay).await.is_ok() {
                            moved += payload.len() as u64;
                        }
                    }
                }
            },
            received = socket.recv_from(&mut buffer) => {
                let Ok((len, from)) = received else { continue };
                let (target, port, payload) = match &outbound {
                    Outbound::Direct(_) => {
                        let Some((target, port, key)) = sent_to.get(&plain(from)) else { continue };
                        if (serving.admit)(key, len as u64) != Admission::Allow {
                            continue;
                        }
                        (target.clone(), *port, &buffer[..len])
                    }
                    Outbound::Socks5 { relay, .. } => {
                        if from != *relay {
                            continue;
                        }
                        let Some((target, port, payload)) = parse_socks_udp(&buffer[..len]) else { continue };
                        if (serving.admit)(&target.window_key(port), payload.len() as u64) != Admission::Allow {
                            continue;
                        }
                        (target, port, payload)
                    }
                };
                let Some(frame) = encode_frame(&target, port, payload) else { continue };
                if send.write_all(&frame).await.is_err() {
                    break;
                }
                moved += payload.len() as u64;
                idle.as_mut().reset(tokio::time::Instant::now() + UDP_IDLE);
            },
        }
    }
    moved
}

/// `UDP ASSOCIATE` at a local SOCKS5 server without authentication (a VPN client's inbound).
async fn socks5_udp_associate(upstream: SocketAddr) -> Result<Outbound, ExitAnswer> {
    let down = |_| ExitAnswer::UpstreamDown;
    let mut control = tokio::net::TcpStream::connect(upstream).await.map_err(down)?;
    control.write_all(&[5, 1, 0]).await.map_err(down)?;
    let mut choice = [0_u8; 2];
    control.read_exact(&mut choice).await.map_err(down)?;
    if choice != [5, 0] {
        return Err(ExitAnswer::UpstreamDown);
    }
    let socket = tokio::net::UdpSocket::bind(SocketAddr::new(upstream.ip(), 0)).await.map_err(down)?;
    let local = socket.local_addr().map_err(down)?;
    let mut request = vec![5, 3, 0];
    match local.ip() {
        IpAddr::V4(v4) => {
            request.push(1);
            request.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            request.push(4);
            request.extend_from_slice(&v6.octets());
        }
    }
    request.extend_from_slice(&local.port().to_be_bytes());
    control.write_all(&request).await.map_err(down)?;
    let mut reply = [0_u8; 4];
    control.read_exact(&mut reply).await.map_err(down)?;
    if reply[1] != 0 {
        return Err(if reply[1] == 2 { ExitAnswer::NotAllowed } else { ExitAnswer::UpstreamDown });
    }
    let relay_ip = match reply[3] {
        1 => {
            let mut v4 = [0_u8; 4];
            control.read_exact(&mut v4).await.map_err(down)?;
            IpAddr::from(v4)
        }
        4 => {
            let mut v6 = [0_u8; 16];
            control.read_exact(&mut v6).await.map_err(down)?;
            IpAddr::from(v6)
        }
        _ => return Err(ExitAnswer::UpstreamDown),
    };
    let mut port = [0_u8; 2];
    control.read_exact(&mut port).await.map_err(down)?;
    // A server that answers «any address» means its own.
    let relay_ip = if relay_ip.is_unspecified() { upstream.ip() } else { relay_ip };
    Ok(Outbound::Socks5 { _control: control, socket, relay: SocketAddr::new(relay_ip, u16::from_be_bytes(port)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit 2026-12-29: an answer that came while a frame was read in part broke the stream.
    #[test]
    fn an_answer_in_the_middle_of_a_frame_does_not_lose_the_frame() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let echo = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let port = echo.local_addr().unwrap().port();
            tokio::spawn(async move {
                let mut buffer = [0_u8; 2_000];
                while let Ok((len, from)) = echo.recv_from(&mut buffer).await {
                    let _ = echo.send_to(&buffer[..len], from).await;
                }
            });
            let serving = ExitServing {
                policy: crate::app_exit_proxy::live_policy(ExitWay::Direct),
                admit: std::sync::Arc::new(|_, _| Admission::Allow),
                allow_loopback: true,
                resolve: crate::app_exit_proxy::system_resolve(),
                standing: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                loop_guard: std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0)),
                active: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            };
            let registration = ActiveRegistration::new(&serving);
            let (near, far) = tokio::io::duplex(1 << 16);
            let (far_recv, far_send) = tokio::io::split(far);
            let (mut recv, mut send): (ExitRecv, ExitSend) =
                (Box::new(far_recv), Box::new(far_send));
            let (_stop, cancel) = watch::channel(false);
            let carry = tokio::spawn(async move {
                carry_exit_udp(
                    &mut send,
                    &mut recv,
                    &serving,
                    cancel,
                    registration,
                    Outbound::Direct(dual_stack_socket().unwrap()),
                )
                .await
            });
            let (mut answers, mut asks) = tokio::io::split(near);
            let to = ExitTarget::Address("127.0.0.1".parse().unwrap());
            let frame = |n: u8| encode_frame(&to, port, &[n; 1_300]).unwrap();
            let second = frame(2);
            asks.write_all(&[frame(1), second[..700].to_vec()].concat())
                .await
                .unwrap();
            for n in 1..=3 {
                let answer =
                    tokio::time::timeout(Duration::from_secs(10), read_frame(&mut answers))
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                assert_eq!(answer.2, vec![n; 1_300]);
                match n {
                    1 => asks.write_all(&second[700..]).await.unwrap(),
                    2 => asks.write_all(&frame(3)).await.unwrap(),
                    _ => {}
                }
            }
            drop((answers, asks));
            carry.await.unwrap();
        });
    }

    /// A frame survives its encoding, names and both families; the end of the stream between frames
    /// is a clean end; a SOCKS5 UDP header with a fragment is refused.
    #[test]
    fn frames_and_socks_headers_round_trip() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let cases = [
            (ExitTarget::Name("dns.example".into()), 53_u16, b"query".to_vec()),
            (ExitTarget::Address("203.0.113.7".parse().unwrap()), 443, vec![0xC0; 1200]),
            (ExitTarget::Address("2001:db8::1".parse().unwrap()), 3478, Vec::new()),
        ];
        let mut stream = Vec::new();
        for (target, port, payload) in &cases {
            stream.extend(encode_frame(target, *port, payload).unwrap());
        }
        let mut reader = stream.as_slice();
        for expected in &cases {
            let got = runtime.block_on(read_frame(&mut reader)).unwrap().unwrap();
            assert_eq!(&got, expected);
        }
        assert!(runtime.block_on(read_frame(&mut reader)).unwrap().is_none(), "a clean end");
        assert!(encode_frame(&cases[1].0, 1, &vec![0; 70_000]).is_none(), "too large for a frame");

        for (target, port, payload) in &cases {
            let mut datagram = socks_udp_header(target, *port);
            datagram.extend_from_slice(payload);
            let (got_target, got_port, got_payload) = parse_socks_udp(&datagram).unwrap();
            assert_eq!((&got_target, got_port, got_payload), (target, *port, payload.as_slice()));
        }
        let mut fragment = socks_udp_header(&cases[0].0, 53);
        fragment[2] = 1;
        assert!(parse_socks_udp(&fragment).is_none(), "FRAG must be 0");
        assert!(parse_socks_udp(&[0, 0, 0, 1, 1, 2]).is_none(), "short");
    }
}
