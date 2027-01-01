//! Asking the router to let peers in: UPnP-IGD, PCP (RFC 6887) and NAT-PMP (RFC 6886) for IPv4, PCP for
//! the IPv6 firewall. When to ask again is `port_lease`.
//! docs/decisions/serverless-bootstrap-rendezvous.md.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::{Signer, SigningKey};
use igd_next::PortMappingProtocol;

use crate::port_lease::{Answer, LEASE};
use crate::port_map_trace;

const LEASE_SECS: u32 = LEASE.as_secs() as u32;

/// Best-effort: ask the local router (UPnP-IGD) to forward a UDP port to our mesh QUIC
/// `internal_port` on `lan_ip`, answering with the **public** external endpoint to advertise,
/// or that no IGD gateway answered or the request failed, or that the external IP isn't
/// internet-public (CGNAT — inbound still blocked upstream). This makes a node behind a
/// UPnP-capable router directly dialable even on an otherwise-symmetric NAT, so the peer
/// connects OUT to it without a relay. See docs/decisions/serverless-bootstrap-rendezvous.md.
async fn map_upnp(
    lan_ip: Ipv4Addr,
    internal_port: u16,
    protocol: PortMappingProtocol,
) -> Answer {
    let options = igd_next::SearchOptions {
        bind_addr: SocketAddr::new(IpAddr::V4(lan_ip), 0),
        timeout: Some(Duration::from_secs(4)),
        ..Default::default()
    };
    // Instrumented (silent `.ok()?` swallowed the reason live): the automatic UPnP TCP listener is the
    // relay-less target path, so each failure point must be visible in the harness (daemon stderr).
    let gateway = match igd_next::aio::tokio::search_gateway(options).await {
        Ok(gateway) => gateway,
        Err(error) => {
            port_map_trace(&format!("{protocol:?}: no IGD gateway on {lan_ip} ({error})"));
            return Answer::Failed;
        }
    };
    let local = SocketAddr::new(IpAddr::V4(lan_ip), internal_port);
    // Request a STABLE external port EQUAL to the internal one (AddPortMapping) rather than letting
    // the router pick (AddAnyPortMapping): some routers hand out a NEW external port on every
    // refresh, so the TCP listener we advertised goes stale within one announce cycle and the peer's dial
    // times out (live harness finding: router rotated 57169→54046→46919→… every cycle). A fixed
    // external port keeps the advertised TCP listener valid across refreshes. Fall back to any-port only if
    // the specific port is rejected (already mapped / router policy).
    let external = match gateway
        .add_port(protocol, internal_port, local, LEASE_SECS, "Omni mesh")
        .await
    {
        Ok(()) => match gateway.get_external_ip().await {
            Ok(ip) => SocketAddr::new(ip, internal_port),
            Err(error) => {
                port_map_trace(&format!("{protocol:?}: mapped {internal_port} but get_external_ip failed ({error})"));
                return Answer::Failed;
            }
        },
        Err(add_error) => match gateway
            .get_any_address(protocol, local, LEASE_SECS, "Omni mesh")
            .await
        {
            Ok(external) => {
                port_map_trace(&format!("{protocol:?}: fixed-port add_port({internal_port}) rejected ({add_error}); router chose {external} (may rotate)"));
                external
            }
            Err(error) => {
                port_map_trace(&format!("{protocol:?}: AddPortMapping+AddAnyPortMapping both failed ({error})"));
                return Answer::Failed;
            }
        },
    };
    let answer = Answer::granted(external, LEASE);
    port_map_trace(&format!("{protocol:?}: mapped {lan_ip}:{internal_port} -> {external}: {answer:?}"));
    answer
}

/// Ask the router to forward one IPv4 port: UPnP-IGD, then PCP, then NAT-PMP, so a router with any of
/// them is reached.
pub(crate) async fn map_port(lan_ip: Ipv4Addr, port: u16, protocol: PortMappingProtocol, key: Arc<SigningKey>) -> Answer {
    // Asked for each time: it changes on roaming.
    let gateway = match gateway_of(IpAddr::V4(lan_ip)) {
        Gateway::None => {
            // A tunnel or mobile data: nobody there forwards ports, and asking keeps the radio awake.
            port_map_trace(&format!("{protocol:?}: {lan_ip} has no router of its own — not asked"));
            return Answer::Failed;
        }
        Gateway::Unknown => None,
        Gateway::At(gateway) => Some(gateway),
    };
    let upnp = map_upnp(lan_ip, port, protocol).await;
    if let (Answer::Failed | Answer::NotPublic, Some(gateway)) = (upnp, gateway) {
        return ask_pcp_family(lan_ip, gateway, port, protocol, &key).await.unwrap_or(upnp);
    }
    upnp
}

/// PCP and its predecessor share the port 5351. `None`: neither gave a port.
async fn ask_pcp_family(
    lan_ip: Ipv4Addr,
    gateway: SocketAddr,
    port: u16,
    protocol: PortMappingProtocol,
    key: &SigningKey,
) -> Option<Answer> {
    let server = SocketAddr::new(gateway.ip(), nat_pmp::PORT);
    let (name, asked) = match ask_pcp(IpAddr::V4(lan_ip), server, port, protocol, key).await {
        Ok(granted) => ("PCP", Ok(granted)),
        Err(reason) => {
            port_map_trace(&format!("{protocol:?}: PCP via {gateway}: {reason}"));
            ("NAT-PMP", ask_nat_pmp(lan_ip, server, port, protocol).await)
        }
    };
    match asked {
        Ok((external, term)) => {
            let answer = Answer::granted(external, term);
            port_map_trace(&format!("{protocol:?}: {name} mapped {lan_ip}:{port} -> {external}: {answer:?}"));
            Some(answer)
        }
        Err(reason) => {
            port_map_trace(&format!("{protocol:?}: {name} via {gateway}: {reason}"));
            None
        }
    }
}

/// Ask the router's IPv6 firewall to let in what comes to our own `address` and `port` (PCP, RFC 6887).
/// There is no translation: the address stays the one we already name to peers.
pub(crate) async fn open_ipv6_port(address: Ipv6Addr, port: u16, protocol: PortMappingProtocol, key: Arc<SigningKey>) -> Answer {
    let Gateway::At(gateway) = gateway_of(IpAddr::V6(address)) else {
        return Answer::Failed;
    };
    let mut server = gateway;
    server.set_port(nat_pmp::PORT);
    match ask_pcp(IpAddr::V6(address), server, port, protocol, &key).await {
        Ok((external, term)) => {
            port_map_trace(&format!("{protocol:?}: IPv6 port {port} is open at the router for {} s", term.as_secs()));
            Answer::granted(external, term)
        }
        Err(reason) => {
            port_map_trace(&format!("{protocol:?}: IPv6 port {port} via {gateway}: {reason}"));
            Answer::Failed
        }
    }
}

enum Gateway {
    At(SocketAddr),
    /// The address is on no adapter that has a router.
    None,
    /// This system does not list its adapters.
    Unknown,
}

/// The router of the adapter that holds `source`.
fn gateway_of(source: IpAddr) -> Gateway {
    match crate::list_network_adapters() {
        Ok(adapters) if cfg!(any(windows, target_os = "android")) => router_among(source, &adapters).map_or(Gateway::None, Gateway::At),
        _ => Gateway::Unknown,
    }
}

fn router_among(source: IpAddr, adapters: &[crate::NetworkAdapter]) -> Option<SocketAddr> {
    let adapter = adapters.iter().find(|adapter| adapter.up && adapter.addresses.contains(&source))?;
    adapter.gateways.iter().copied().find(|gateway| gateway.is_ipv4() == source.is_ipv4())
}

/// How long one PCP request waits for its answer; it is sent this many times.
const PCP_WAITS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];

/// One PCP request for `source`:`port`: what the router forwards from, and for how long.
async fn ask_pcp(
    source: IpAddr,
    server: SocketAddr,
    port: u16,
    protocol: PortMappingProtocol,
    key: &SigningKey,
) -> Result<(SocketAddr, Duration), String> {
    let protocol = pcp::number(protocol);
    let nonce = pcp_nonce(key, source, server, protocol, port);
    let request = pcp::map_request(source, protocol, port, nonce, LEASE.as_secs() as u32);
    let socket = tokio::net::UdpSocket::bind(SocketAddr::new(source, 0)).await.map_err(|e| format!("bind failed ({e})"))?;
    // Connected: only the router's own answers are received.
    socket.connect(server).await.map_err(|e| format!("connect failed ({e})"))?;
    let mut buffer = [0u8; pcp::MAX_SIZE];
    for wait in PCP_WAITS {
        socket.send(&request).await.map_err(|e| format!("send failed ({e})"))?;
        let until = tokio::time::Instant::now() + wait;
        while let Ok(received) = tokio::time::timeout_at(until, socket.recv(&mut buffer)).await {
            let size = received.map_err(|e| format!("recv failed ({e})"))?;
            // Somebody else's answer, or a late one: keep waiting for ours.
            if let Some(answer) = pcp::parse_map_response(&buffer[..size], protocol, port, nonce) {
                return answer;
            }
        }
    }
    Err("no answer (no PCP on this router)".to_string())
}

/// The router renews a mapping only for whoever knows its nonce, so ours has to outlive a restart
/// (RFC 6887 §11.2). It is derived, not stored, and differs from network to network.
fn pcp_nonce(key: &SigningKey, source: IpAddr, server: SocketAddr, protocol: u8, port: u16) -> [u8; 12] {
    let signature = key.sign(format!("omni/pcp-nonce/v1 {source} {} {protocol} {port}", server.ip()).as_bytes()).to_bytes();
    std::array::from_fn(|n| signature[n])
}

/// PCP (RFC 6887) wire helpers, the MAP opcode only.
mod pcp {
    use std::net::{IpAddr, Ipv6Addr, SocketAddr};
    use std::time::Duration;

    pub const MAX_SIZE: usize = 1100;
    const VERSION: u8 = 2;
    const OP_MAP: u8 = 1;
    const RESPONSE_FLAG: u8 = 128;
    const HEADER: usize = 24;
    const MAP_SIZE: usize = HEADER + 36;

    /// The IANA protocol number.
    pub fn number(protocol: igd_next::PortMappingProtocol) -> u8 {
        match protocol {
            igd_next::PortMappingProtocol::TCP => 6,
            igd_next::PortMappingProtocol::UDP => 17,
        }
    }

    fn wide(ip: IpAddr) -> Ipv6Addr {
        match ip {
            IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            IpAddr::V6(v6) => v6,
        }
    }

    /// Asks for the same external port; the external address is the router's to choose.
    pub fn map_request(client: IpAddr, protocol: u8, port: u16, nonce: [u8; 12], term_secs: u32) -> [u8; MAP_SIZE] {
        let mut request = [0u8; MAP_SIZE];
        request[0] = VERSION;
        request[1] = OP_MAP;
        request[4..8].copy_from_slice(&term_secs.to_be_bytes());
        request[8..24].copy_from_slice(&wide(client).octets());
        request[24..36].copy_from_slice(&nonce);
        request[36] = protocol;
        request[40..42].copy_from_slice(&port.to_be_bytes());
        request[42..44].copy_from_slice(&port.to_be_bytes());
        // "Any address" of the client's family.
        let any = if client.is_ipv4() { std::net::Ipv4Addr::UNSPECIFIED.to_ipv6_mapped() } else { Ipv6Addr::UNSPECIFIED };
        request[44..60].copy_from_slice(&any.octets());
        request
    }

    /// The granted external address and term, or why not. `None`: not the answer to this request.
    pub fn parse_map_response(
        answer: &[u8],
        protocol: u8,
        port: u16,
        nonce: [u8; 12],
    ) -> Option<Result<(SocketAddr, Duration), String>> {
        if answer.len() < 4 || answer[1] & RESPONSE_FLAG == 0 {
            return None;
        }
        // An older router answers in the version it knows (RFC 6887 §9); version 0 is NAT-PMP.
        if answer[0] != VERSION {
            return Some(Err(format!("the router speaks version {}", answer[0])));
        }
        if answer[1] != OP_MAP + RESPONSE_FLAG || answer.len() < HEADER {
            return None;
        }
        if answer[3] != 0 {
            return Some(Err(format!("refused, code {}", answer[3])));
        }
        if answer.len() < MAP_SIZE
            || answer[24..36] != nonce
            || answer[36] != protocol
            || answer[40..42] != port.to_be_bytes()
        {
            return None;
        }
        let term = u32::from_be_bytes([answer[4], answer[5], answer[6], answer[7]]);
        let external: [u8; 16] = std::array::from_fn(|n| answer[44 + n]);
        let external = SocketAddr::new(Ipv6Addr::from(external).to_canonical(), u16::from_be_bytes([answer[42], answer[43]]));
        Some(Ok((external, Duration::from_secs(u64::from(term)))))
    }
}

/// NAT-PMP (RFC 6886) wire helpers — pure encode/decode, no I/O. NAT-PMP is the simple
/// predecessor to PCP; some routers offer it instead of UPnP-IGD (notably Apple, and
/// security setups with UPnP off), so trying it as a fallback reaches more home routers —
/// the same "any reachable path" approach a torrent client takes. The UDP exchange is in
/// `ask_nat_pmp`. Encoding is fixed-width + big-endian.
mod nat_pmp {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    /// NAT-PMP listens on the default gateway, UDP.
    pub const PORT: u16 = 5351;
    const VERSION: u8 = 0;
    const OP_EXTERNAL_ADDR: u8 = 0;
    /// Map-request opcodes (RFC 6886): 1 = UDP, 2 = TCP. `pub` so the protocol-generic
    /// `map_nat_pmp` can pass the matching op to `parse_map_response`.
    pub const OP_MAP_UDP: u8 = 1;
    pub const OP_MAP_TCP: u8 = 2;
    /// A response op is the request op + 128.
    const RESPONSE_FLAG: u8 = 128;

    /// "Public address request" packet: `[version=0, op=0]`.
    pub fn external_address_request() -> [u8; 2] {
        [VERSION, OP_EXTERNAL_ADDR]
    }

    /// Parse the public-address response (≥12 bytes: `ver, op, result(2), epoch(4), ip(4)`).
    /// Returns the external IPv4 on result-code 0, else None.
    pub fn parse_external_address_response(buf: &[u8]) -> Option<Ipv4Addr> {
        if buf.len() < 12 || buf[0] != VERSION || buf[1] != OP_EXTERNAL_ADDR + RESPONSE_FLAG {
            return None;
        }
        if u16::from_be_bytes([buf[2], buf[3]]) != 0 {
            return None; // non-zero result code
        }
        Some(Ipv4Addr::new(buf[8], buf[9], buf[10], buf[11]))
    }

    /// "Map port" request: `ver, op, reserved(2)=0, internal(2), suggested_external(2),
    /// lifetime(4)`. `op` selects the protocol (`OP_MAP_UDP` / `OP_MAP_TCP`).
    fn map_request(op: u8, internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        let internal = internal_port.to_be_bytes();
        let external = suggested_external.to_be_bytes();
        let lifetime = lifetime_secs.to_be_bytes();
        [
            VERSION, op, 0, 0, internal[0], internal[1], external[0], external[1],
            lifetime[0], lifetime[1], lifetime[2], lifetime[3],
        ]
    }

    /// Map a UDP port (op 1) — the QUIC endpoint.
    pub fn map_udp_request(internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        map_request(OP_MAP_UDP, internal_port, suggested_external, lifetime_secs)
    }

    /// Map a TCP port (op 2) — the direct-TCP listener (task 3 NAT-PMP fallback).
    pub fn map_tcp_request(internal_port: u16, suggested_external: u16, lifetime_secs: u32) -> [u8; 12] {
        map_request(OP_MAP_TCP, internal_port, suggested_external, lifetime_secs)
    }

    /// Parse the map response (≥16 bytes: `ver, op, result(2), epoch(4), internal(2),
    /// external(2), lifetime(4)`). `op` is the request op (`OP_MAP_UDP` / `OP_MAP_TCP`); the
    /// response op must be `op + 128` (so a UDP response can't satisfy a TCP map and vice
    /// versa). Returns the mapped external port
    /// and its term on result-code 0 with a matching internal port.
    pub fn parse_map_response(buf: &[u8], op: u8, expected_internal: u16) -> Option<(u16, Duration)> {
        if buf.len() < 16 || buf[0] != VERSION || buf[1] != op + RESPONSE_FLAG {
            return None;
        }
        if u16::from_be_bytes([buf[2], buf[3]]) != 0 {
            return None; // non-zero result code
        }
        if u16::from_be_bytes([buf[8], buf[9]]) != expected_internal {
            return None; // response is for a different internal port
        }
        let term = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
        Some((u16::from_be_bytes([buf[10], buf[11]]), Duration::from_secs(u64::from(term))))
    }
}

/// One NAT-PMP exchange, for a router that does not know PCP; the step that failed is named.
async fn ask_nat_pmp(
    lan_ip: Ipv4Addr,
    server: SocketAddr,
    internal_port: u16,
    protocol: PortMappingProtocol,
) -> Result<(SocketAddr, Duration), String> {
    let socket = tokio::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(lan_ip), 0))
        .await
        .map_err(|e| format!("bind on {lan_ip} failed ({e})"))?;
    socket
        .connect(server)
        .await
        .map_err(|e| format!("connect failed ({e})"))?;
    let mut buf = [0u8; 32];

    // 1. Learn our public IP (a non-NAT-PMP gateway never answers → timeout).
    socket
        .send(&nat_pmp::external_address_request())
        .await
        .map_err(|e| format!("send failed ({e})"))?;
    let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
        .await
        .map_err(|_| "no answer in 2 s (no NAT-PMP on this gateway)".to_string())?
        .map_err(|e| format!("recv failed ({e})"))?;
    let external_ip = nat_pmp::parse_external_address_response(&buf[..n])
        .ok_or_else(|| "unreadable external-address answer".to_string())?;
    if external_ip.is_unspecified() || !omni_net_primitives::is_public_ip(IpAddr::V4(external_ip)) {
        // CGNAT, or no address yet: a mapping would not be reachable, so none is asked for.
        return Ok((SocketAddr::new(IpAddr::V4(external_ip), internal_port), LEASE));
    }

    // 2. Map the port for the requested protocol (suggest the same external port; lifetime = the
    // refresh lease). The response op must match, so a UDP gateway reply can't satisfy a TCP map.
    let (request, op) = match protocol {
        PortMappingProtocol::TCP => (
            nat_pmp::map_tcp_request(internal_port, internal_port, LEASE_SECS),
            nat_pmp::OP_MAP_TCP,
        ),
        _ => (
            nat_pmp::map_udp_request(internal_port, internal_port, LEASE_SECS),
            nat_pmp::OP_MAP_UDP,
        ),
    };
    socket
        .send(&request)
        .await
        .map_err(|e| format!("map send failed ({e})"))?;
    let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut buf))
        .await
        .map_err(|_| "no answer to the map request in 2 s".to_string())?
        .map_err(|e| format!("map recv failed ({e})"))?;
    let (external_port, term) = nat_pmp::parse_map_response(&buf[..n], op, internal_port)
        .ok_or_else(|| "mapping refused or unreadable answer".to_string())?;
    Ok((SocketAddr::new(IpAddr::V4(external_ip), external_port), term))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nat_pmp_requests_and_responses_round_trip() {
        // The public-address request is the fixed 2-byte probe.
        assert_eq!(nat_pmp::external_address_request(), [0, 0]);
        // Public-address response: IP on result 0; non-zero result / wrong op / truncated → None.
        let addr_ok = [0u8, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 7];
        assert_eq!(
            nat_pmp::parse_external_address_response(&addr_ok),
            Some(Ipv4Addr::new(203, 0, 113, 7))
        );
        let addr_err = [0u8, 128, 0, 1, 0, 0, 0, 1, 203, 0, 113, 7]; // result code 1
        assert_eq!(nat_pmp::parse_external_address_response(&addr_err), None);
        let addr_wrong_op = [0u8, 129, 0, 0, 0, 0, 0, 1, 203, 0, 113, 7];
        assert_eq!(nat_pmp::parse_external_address_response(&addr_wrong_op), None);
        assert_eq!(nat_pmp::parse_external_address_response(&[0, 128]), None);

        // Map request encodes op + internal/external ports + lifetime big-endian (3600 = 0x0E10).
        assert_eq!(
            nat_pmp::map_udp_request(0x1234, 0x5678, 3600),
            [0, 1, 0, 0, 0x12, 0x34, 0x56, 0x78, 0, 0, 0x0E, 0x10]
        );
        // The TCP map request is identical but op = 2 (the direct-TCP listener's NAT-PMP fallback).
        assert_eq!(
            nat_pmp::map_tcp_request(0x1234, 0x5678, 3600),
            [0, 2, 0, 0, 0x12, 0x34, 0x56, 0x78, 0, 0, 0x0E, 0x10]
        );
        // Map response: external port on result 0 + matching internal + matching op; else None.
        let map_ok = [0u8, 129, 0, 0, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_UDP, 0x1234), Some((0x9ABC, LEASE)));
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_UDP, 0x0001), None); // wrong internal
        // A UDP response (op 129) must NOT satisfy a TCP map (expects op 130), and vice versa.
        assert_eq!(nat_pmp::parse_map_response(&map_ok, nat_pmp::OP_MAP_TCP, 0x1234), None);
        let map_tcp_ok = [0u8, 130, 0, 0, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_tcp_ok, nat_pmp::OP_MAP_TCP, 0x1234), Some((0x9ABC, LEASE)));
        assert_eq!(nat_pmp::parse_map_response(&map_tcp_ok, nat_pmp::OP_MAP_UDP, 0x1234), None);
        let map_err = [0u8, 129, 0, 2, 0, 0, 0, 1, 0x12, 0x34, 0x9A, 0xBC, 0, 0, 0x0E, 0x10];
        assert_eq!(nat_pmp::parse_map_response(&map_err, nat_pmp::OP_MAP_UDP, 0x1234), None); // result code 2
        assert_eq!(nat_pmp::parse_map_response(&[0, 129], nat_pmp::OP_MAP_UDP, 1), None);
    }

    const NONCE: [u8; 12] = [7; 12];

    /// A router's answer to `request`: granted from `external` for 600 s.
    fn granted(request: &[u8], external: SocketAddr) -> Vec<u8> {
        let mut answer = request.to_vec();
        answer[1] |= 128;
        answer[4..8].copy_from_slice(&600u32.to_be_bytes());
        answer[8..24].fill(0);
        answer[42..44].copy_from_slice(&external.port().to_be_bytes());
        let ip = match external.ip() {
            IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            IpAddr::V6(v6) => v6,
        };
        answer[44..60].copy_from_slice(&ip.octets());
        answer
    }

    #[test]
    fn a_pcp_request_is_laid_out_as_the_rfc_says() {
        let request = pcp::map_request("192.0.2.10".parse().unwrap(), 17, 0x1234, NONCE, 3600);
        let mut expected = vec![2, 1, 0, 0, 0, 0, 0x0E, 0x10];
        expected.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 192, 0, 2, 10]);
        expected.extend(NONCE);
        expected.extend([17, 0, 0, 0, 0x12, 0x34, 0x12, 0x34]);
        expected.extend([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF, 0, 0, 0, 0]);
        assert_eq!(request.as_slice(), expected);
    }

    #[test]
    fn a_pcp_answer_is_taken_only_for_its_own_request() {
        let request = pcp::map_request("192.0.2.10".parse().unwrap(), 6, 8443, NONCE, 3600);
        let external: SocketAddr = "203.0.113.7:9000".parse().unwrap();
        let answer = granted(&request, external);
        let read = |answer: &[u8], protocol, port, nonce| pcp::parse_map_response(answer, protocol, port, nonce);
        assert_eq!(read(&answer, 6, 8443, NONCE), Some(Ok((external, Duration::from_secs(600)))));
        assert_eq!(read(&answer, 17, 8443, NONCE), None);
        assert_eq!(read(&answer, 6, 8444, NONCE), None);
        assert_eq!(read(&answer, 6, 8443, [8; 12]), None);
        assert_eq!(read(&answer[..59], 6, 8443, NONCE), None);
        assert_eq!(read(&request, 6, 8443, NONCE), None, "a request is not an answer");
        assert_eq!(read(&[], 6, 8443, NONCE), None);
        let mut refused = answer.clone();
        refused[3] = 2;
        assert!(matches!(read(&refused, 6, 8443, NONCE), Some(Err(_))));
        // A NAT-PMP router: version 0, "unsupported version".
        assert!(matches!(read(&[0, 129, 0, 1, 0, 0, 0, 9], 6, 8443, NONCE), Some(Err(_))));
    }

    /// The first request is lost, a stranger's answer comes before ours, and a restart asks with the
    /// same nonce: the router would refuse to renew for another one.
    #[tokio::test]
    async fn a_port_is_asked_for_over_pcp() {
        let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = router.local_addr().unwrap();
        let external: SocketAddr = "203.0.113.7:9000".parse().unwrap();
        let served = tokio::spawn(async move {
            let mut nonces = Vec::new();
            let mut buffer = [0u8; 1100];
            for turn in 0..3 {
                let (size, from) = router.recv_from(&mut buffer).await.unwrap();
                nonces.push(buffer[24..36].to_vec());
                if turn == 0 {
                    continue;
                }
                let mut foreign = granted(&buffer[..size], "203.0.113.99:1".parse().unwrap());
                foreign[24] ^= 1;
                router.send_to(&foreign, from).await.unwrap();
                router.send_to(&granted(&buffer[..size], external), from).await.unwrap();
            }
            nonces
        });
        let key = SigningKey::from_bytes(&[3; 32]);
        for _ in 0..2 {
            let answer = ask_pcp(IpAddr::V4(Ipv4Addr::LOCALHOST), server, 8443, PortMappingProtocol::TCP, &key).await;
            assert_eq!(answer, Ok((external, Duration::from_secs(600))));
        }
        let nonces = served.await.unwrap();
        assert!(nonces.iter().all(|nonce| *nonce == nonces[0]));
        let other = SigningKey::from_bytes(&[4; 32]);
        let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert_ne!(pcp_nonce(&key, source, server, 6, 8443), pcp_nonce(&other, source, server, 6, 8443));
    }

    #[test]
    fn the_router_is_the_one_of_the_adapter_that_holds_the_address() {
        let adapter = |addresses: &[&str], gateways: &[&str]| crate::NetworkAdapter {
            id: "x".into(),
            name: "x".into(),
            description: String::new(),
            index_v4: 1,
            index_v6: 1,
            up: true,
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            gateways: gateways.iter().map(|g| g.parse().unwrap()).collect(),
            hardware: true,
            ipv4_metric: 1,
        };
        let adapters = [
            adapter(&["172.19.0.1"], &[]),
            adapter(&["192.168.1.5", "2606:4700::5"], &["192.168.1.1:0", "[fe80::1%9]:0"]),
        ];
        let router = |source: &str| router_among(source.parse().unwrap(), &adapters);
        assert_eq!(router("192.168.1.5"), Some("192.168.1.1:0".parse().unwrap()));
        assert_eq!(router("2606:4700::5"), Some("[fe80::1%9]:0".parse().unwrap()));
        assert_eq!(router("172.19.0.1"), None, "a tunnel");
        assert_eq!(router("10.0.0.2"), None);
    }
}
