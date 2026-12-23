//! Keeping the mesh's traffic on one network adapter (the manual «Сетевой адаптер» choice).
//!
//! The sockets stay bound to all addresses; what pins them is the system's own per-socket outgoing
//! interface (`IP_UNICAST_IF` / `IPV6_UNICAST_IF` on Windows), set by interface index. An index
//! does not change when the adapter's address does, so a DHCP renewal or a tunnel reconnect needs
//! nothing from us. Incoming traffic is kept to the adapter's own addresses by the reader
//! ([`EgressPin::admits_local`]).
//!
//! When the chosen adapter is gone, the state is [`PinState::Missing`]: nothing leaves and nothing
//! is taken in — the node is off the network until the adapter comes back or the user picks
//! another. That is the maintainers' choice (2026-12-17): a manual pick exists so traffic does not go
//! around the chosen adapter, so falling back to «Авто» would defeat it.

use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::RwLock;

/// Where the pinned sockets may send and receive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PinState {
    /// No pin: the system's routes decide («Авто»).
    #[default]
    Any,
    /// Only through this adapter.
    Adapter {
        index_v4: u32,
        index_v6: u32,
        /// The adapter's addresses now: traffic that arrived on another address is not ours.
        local: Vec<IpAddr>,
    },
    /// The chosen adapter is not there: no traffic at all.
    Missing,
}

/// What a socket carries — the caller knows it (asking the socket is unreliable: on Windows a TCP
/// socket answers `IPV6_V6ONLY` in one byte, not four).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketFamily {
    V4,
    /// IPv6 only (a TCP dial to an IPv6 address, an explicit IPv6 bind).
    V6Only,
    /// `[::]` with IPv4 as v4-mapped.
    DualStack,
}

/// One holder's view of the pin. The runtime sets the same state on each holder (the QUIC socket,
/// the TCP hop, the TCP punch); a socket created later reads it when it is made.
#[derive(Debug, Default)]
pub struct EgressPin {
    state: RwLock<PinState>,
    /// The state's kind, read without the lock on every datagram.
    mode: AtomicU8,
}

const MODE_ANY: u8 = 0;
const MODE_ADAPTER: u8 = 1;
const MODE_MISSING: u8 = 2;

impl EgressPin {
    pub fn state(&self) -> PinState {
        self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Store `state`; `true` if it differs from what was there.
    pub fn set(&self, state: PinState) -> bool {
        let mut current = self.state.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        if *current == state {
            return false;
        }
        let mode = match state {
            PinState::Any => MODE_ANY,
            PinState::Adapter { .. } => MODE_ADAPTER,
            PinState::Missing => MODE_MISSING,
        };
        *current = state;
        self.mode.store(mode, Ordering::Release);
        true
    }

    pub fn is_missing(&self) -> bool {
        self.mode.load(Ordering::Acquire) == MODE_MISSING
    }

    /// Whether a datagram or connection that arrived at local address `ip` may be taken.
    pub fn admits_local(&self, ip: IpAddr) -> bool {
        match self.mode.load(Ordering::Acquire) {
            MODE_ANY => return true,
            MODE_MISSING => return false,
            _ => {}
        }
        match &*self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner()) {
            PinState::Any => true,
            PinState::Missing => false,
            PinState::Adapter { local, .. } => local.contains(&canonical(ip)),
        }
    }

    /// Whether traffic to `remote` may leave: the chosen adapter has that address family. An adapter
    /// without IPv6 (a typical tunnel) has no IPv6 index, and the system refuses to pin a family the
    /// interface lacks, so that family is cut here instead — never sent around the adapter.
    pub fn admits_remote(&self, remote: IpAddr) -> bool {
        match self.mode.load(Ordering::Acquire) {
            MODE_ANY => return true,
            MODE_MISSING => return false,
            _ => {}
        }
        match &*self.state.read().unwrap_or_else(|poisoned| poisoned.into_inner()) {
            PinState::Any => true,
            PinState::Missing => false,
            PinState::Adapter { index_v4, index_v6, .. } => match canonical(remote) {
                IpAddr::V4(_) => *index_v4 != 0,
                IpAddr::V6(_) => *index_v6 != 0,
            },
        }
    }

    /// Put the current state on `socket` (not yet connected, or a datagram socket at any time).
    /// A dual-stack socket also gets the IPv4 option for its v4-mapped half; a v6-only one refuses
    /// it outright. `Missing`, or a single-family socket of a family the adapter lacks, is an
    /// error, so a dial fails instead of leaving through another adapter. On a dual-stack socket
    /// the lacking family is cleared and cut by [`Self::admits_remote`].
    pub fn apply(&self, socket: socket2::SockRef<'_>, family: SocketFamily) -> io::Result<()> {
        let ipv6 = family != SocketFamily::V4;
        let dual_stack = family == SocketFamily::DualStack;
        let (index_v4, index_v6) = match self.state() {
            PinState::Any => (0, 0),
            PinState::Adapter { index_v4, index_v6, .. } => {
                let lacking = match family {
                    SocketFamily::V4 => index_v4 == 0,
                    SocketFamily::V6Only => index_v6 == 0,
                    SocketFamily::DualStack => false,
                };
                if lacking || (index_v4 == 0 && index_v6 == 0) {
                    return Err(family_missing());
                }
                (index_v4, index_v6)
            }
            PinState::Missing => return Err(adapter_missing()),
        };
        set_outgoing_interface(&socket, ipv6, dual_stack, index_v4, index_v6)
    }
}

/// The error a dial gets for an address family the chosen adapter does not have.
pub fn family_missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the chosen network adapter has no address of this family")
}

/// The error a pinned dial gets while the chosen adapter is gone.
pub fn adapter_missing() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "the chosen network adapter is not available")
}

/// `::ffff:a.b.c.d` is `a.b.c.d` (a dual-stack socket reports the former).
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

#[cfg(windows)]
fn set_outgoing_interface(
    socket: &socket2::SockRef<'_>,
    ipv6: bool,
    dual_stack: bool,
    index_v4: u32,
    index_v6: u32,
) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;

    const IPPROTO_IP: i32 = 0;
    const IPPROTO_IPV6: i32 = 41;
    const IP_UNICAST_IF: i32 = 31;
    const IPV6_UNICAST_IF: i32 = 31;

    #[link(name = "ws2_32")]
    extern "system" {
        #[link_name = "setsockopt"]
        fn set_socket_option(socket: usize, level: i32, name: i32, value: *const u8, length: i32) -> i32;
        #[link_name = "WSAGetLastError"]
        fn last_socket_error() -> i32;
    }

    let raw = socket.as_raw_socket() as usize;
    let set = |level: i32, name: i32, value: u32| -> io::Result<()> {
        let bytes = value.to_ne_bytes();
        // SAFETY: a live socket handle and a 4-byte option value, as the option expects.
        let result = unsafe { set_socket_option(raw, level, name, bytes.as_ptr(), bytes.len() as i32) };
        if result == 0 {
            Ok(())
        } else {
            // SAFETY: plain thread-local error read.
            Err(io::Error::from_raw_os_error(unsafe { last_socket_error() }))
        }
    };
    // Index 0 clears a family's pin; the system refuses an index of a family the interface lacks,
    // and that family is then cut by `admits_remote` instead.
    if ipv6 {
        set(IPPROTO_IPV6, IPV6_UNICAST_IF, index_v6)?;
        if dual_stack {
            // The v4-mapped half of a dual-stack socket takes the IPv4 option.
            set(IPPROTO_IP, IP_UNICAST_IF, index_v4.to_be())?;
        }
        Ok(())
    } else {
        // IP_UNICAST_IF takes the index in network byte order.
        set(IPPROTO_IP, IP_UNICAST_IF, index_v4.to_be())
    }
}

#[cfg(not(windows))]
fn set_outgoing_interface(
    _socket: &socket2::SockRef<'_>,
    _ipv6: bool,
    _dual_stack: bool,
    index_v4: u32,
    index_v6: u32,
) -> io::Result<()> {
    if index_v4 == 0 && index_v6 == 0 {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::Unsupported, "pinning to a network adapter is Windows-only for now"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_adapter_admits_nothing_and_fails_a_dial() {
        let pin = EgressPin::default();
        assert!(pin.admits_local("10.0.0.5".parse().unwrap()));
        assert!(pin.set(PinState::Missing));
        assert!(!pin.set(PinState::Missing), "same state is not a change");
        assert!(!pin.admits_local("10.0.0.5".parse().unwrap()));
        let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        assert!(pin.apply(socket2::SockRef::from(&socket), SocketFamily::V4).is_err());
    }

    #[test]
    fn an_adapter_without_ipv6_cuts_ipv6_and_refuses_a_v6_only_dial() {
        let pin = EgressPin::default();
        pin.set(PinState::Adapter { index_v4: 7, index_v6: 0, local: vec!["172.19.0.1".parse().unwrap()] });
        assert!(pin.admits_remote("203.0.113.5".parse().unwrap()));
        assert!(pin.admits_remote("::ffff:203.0.113.5".parse().unwrap()), "v4-mapped is IPv4");
        assert!(!pin.admits_remote("2001:db8::5".parse().unwrap()), "no IPv6 on the adapter: cut");
        let v6_only = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        v6_only.set_only_v6(true).unwrap();
        assert!(pin.apply(socket2::SockRef::from(&v6_only), SocketFamily::V6Only).is_err());

        pin.set(PinState::Adapter { index_v4: 0, index_v6: 9, local: Vec::new() });
        assert!(!pin.admits_remote("203.0.113.5".parse().unwrap()));
        let v4 = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        assert!(pin.apply(socket2::SockRef::from(&v4), SocketFamily::V4).is_err());
    }

    #[test]
    fn an_adapter_admits_only_its_own_addresses_including_v4_mapped() {
        let pin = EgressPin::default();
        pin.set(PinState::Adapter { index_v4: 7, index_v6: 7, local: vec!["192.168.1.9".parse().unwrap()] });
        assert!(pin.admits_local("192.168.1.9".parse().unwrap()));
        assert!(pin.admits_local("::ffff:192.168.1.9".parse().unwrap()));
        assert!(!pin.admits_local("172.19.0.1".parse().unwrap()));
    }

    #[cfg(windows)]
    #[test]
    fn pinning_a_real_adapter_and_unpinning_both_succeed() {
        let Some(adapter) =
            crate::adapters::list_network_adapters().unwrap().into_iter().find(|a| a.up && a.primary_ipv4().is_some())
        else {
            return; // no usable adapter on this host
        };
        let pin = EgressPin::default();
        pin.set(PinState::Adapter { index_v4: adapter.index_v4, index_v6: adapter.index_v6, local: adapter.addresses.clone() });
        let v4 = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).unwrap();
        pin.apply(socket2::SockRef::from(&v4), SocketFamily::V4).expect("pin a v4 socket");
        let v6 = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, None).unwrap();
        v6.set_only_v6(false).unwrap();
        pin.apply(socket2::SockRef::from(&v6), SocketFamily::DualStack).expect("pin a dual-stack socket");
        // A TCP dial to an IPv6 address uses a v6-only socket: it takes the IPv6 option only.
        let v6_only = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        v6_only.set_only_v6(true).unwrap();
        pin.apply(socket2::SockRef::from(&v6_only), SocketFamily::V6Only).expect("pin a v6-only socket");
        pin.set(PinState::Any);
        pin.apply(socket2::SockRef::from(&v6_only), SocketFamily::V6Only).expect("unpin a v6-only socket");
        pin.set(PinState::Any);
        pin.apply(socket2::SockRef::from(&v4), SocketFamily::V4).expect("unpin");
    }
}
