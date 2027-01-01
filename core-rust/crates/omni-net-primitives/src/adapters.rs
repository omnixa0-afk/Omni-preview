//! The host's network adapters, for the «Сетевой адаптер» choice in «Связь».
//!
//! An adapter is named by its stable system id (on Windows the adapter GUID), never by an address:
//! an address changes with the network, the adapter stays. A tunnel adapter (TUN) is an adapter like
//! any other — the user may pick it, that is what it is for.
//!
//! Windows only for now (raw `GetAdaptersAddresses`, `GetIfEntry2`). Elsewhere the list is empty, so a
//! manual choice there resolves to «нет адаптера» and the mesh stays off the network (fail-closed).
//! An app shell that learns its networks from the platform (Android) can supply the list itself.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// One adapter as the system reports it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkAdapter {
    /// Stable system id (Windows: `{GUID}`). What a manual choice stores.
    pub id: String,
    /// The name the user sees in the system («Ethernet», «Wi-Fi», a tunnel's own name).
    pub name: String,
    pub description: String,
    /// Interface index for IPv4 (what `IP_UNICAST_IF` takes).
    pub index_v4: u32,
    /// Interface index for IPv6 (`IPV6_UNICAST_IF`); usually the same number.
    pub index_v6: u32,
    /// Operationally up.
    pub up: bool,
    /// Unicast addresses on it now.
    pub addresses: Vec<IpAddr>,
    /// A network card the system drives as hardware (Ethernet, Wi-Fi, USB tethering) — not a tunnel,
    /// a TAP, a virtual switch or a VPN adapter. Windows: `HardwareInterface` of `MIB_IF_ROW2`.
    pub hardware: bool,
    /// The default gateways of its own. An IPv6 one is usually link-local, so it carries the scope; the
    /// port is 0.
    pub gateways: Vec<SocketAddr>,
    /// The system's IPv4 interface metric (lower is preferred); 0 when unknown.
    pub ipv4_metric: u32,
}

impl NetworkAdapter {
    /// The IPv4 address to name this adapter by: a non-link-local one, private first.
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        let v4: Vec<Ipv4Addr> = self
            .addresses
            .iter()
            .filter_map(|address| match address {
                IpAddr::V4(v4) if !v4.is_link_local() && !v4.is_loopback() && !v4.is_unspecified() => Some(*v4),
                _ => None,
            })
            .collect();
        v4.iter().copied().find(Ipv4Addr::is_private).or_else(|| v4.first().copied())
    }

    /// It has an IPv4 default gateway of its own: it is an uplink to a network, not a point-to-point
    /// tunnel that only owns routes.
    pub fn has_ipv4_gateway(&self) -> bool {
        self.gateways.iter().any(SocketAddr::is_ipv4)
    }

    /// A native global IPv6 address on this adapter, if any.
    pub fn global_ipv6(&self) -> Option<Ipv6Addr> {
        self.addresses.iter().find_map(|address| match address {
            IpAddr::V6(v6) if crate::is_global_ipv6(*v6) => Some(*v6),
            _ => None,
        })
    }
}

// A shell with connectivity callbacks can supply a snapshot without a platform
// call on every refresh. Android runs one active profile per process.
#[cfg(not(windows))]
static PLATFORM_ADAPTERS: std::sync::Mutex<Vec<NetworkAdapter>> = std::sync::Mutex::new(Vec::new());

#[cfg(not(windows))]
pub fn replace_platform_adapters(adapters: Vec<NetworkAdapter>) {
    *PLATFORM_ADAPTERS.lock().unwrap_or_else(|e| e.into_inner()) = adapters;
}

/// Every adapter except loopback. A failed read differs from an empty list.
pub fn list_network_adapters() -> std::io::Result<Vec<NetworkAdapter>> {
    #[cfg(windows)]
    {
        windows::list()
    }
    #[cfg(not(windows))]
    {
        Ok(PLATFORM_ADAPTERS.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

#[cfg(windows)]
mod windows {
    use super::NetworkAdapter;
    use std::ffi::c_void;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};

    const AF_UNSPEC: u32 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const GAA_FLAG_SKIP_ANYCAST: u32 = 0x2;
    const GAA_FLAG_SKIP_MULTICAST: u32 = 0x4;
    const GAA_FLAG_SKIP_DNS_SERVER: u32 = 0x8;
    const GAA_FLAG_INCLUDE_GATEWAYS: u32 = 0x80;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const ERROR_NO_DATA: u32 = 232;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_OPER_STATUS_UP: u32 = 1;

    /// The leading, documented part of `IP_ADAPTER_ADDRESSES_LH`, up to `ipv4_metric`. Only read from
    /// the buffer the system fills; never allocated by us, so the fields after it need not be declared.
    #[repr(C)]
    struct AdapterAddresses {
        length: u32,
        if_index: u32,
        next: *const AdapterAddresses,
        adapter_name: *const u8,
        first_unicast: *const UnicastAddress,
        first_anycast: *const c_void,
        first_multicast: *const c_void,
        first_dns_server: *const c_void,
        dns_suffix: *const u16,
        description: *const u16,
        friendly_name: *const u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: u32,
        ipv6_if_index: u32,
        zone_indices: [u32; 16],
        first_prefix: *const c_void,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        first_wins_server: *const c_void,
        first_gateway: *const GatewayAddress,
        ipv4_metric: u32,
    }

    /// The leading part of `IP_ADAPTER_GATEWAY_ADDRESS_LH`.
    #[repr(C)]
    struct GatewayAddress {
        length: u32,
        reserved: u32,
        next: *const GatewayAddress,
        sockaddr: *const u8,
        sockaddr_length: i32,
    }

    /// `MIB_IF_ROW2` as raw bytes (1352 on x64), 8-byte aligned. Only `InterfaceIndex` is written
    /// and only the `InterfaceAndOperStatusFlags` byte is read.
    #[repr(C, align(8))]
    struct IfRow2([u8; IF_ROW2_SIZE]);
    const IF_ROW2_SIZE: usize = 1352;
    const IF_ROW2_INDEX_OFFSET: usize = 8;
    /// `InterfaceAndOperStatusFlags`: bit 0 is `HardwareInterface`.
    const IF_ROW2_FLAGS_OFFSET: usize = 1152;

    /// The leading part of `IP_ADAPTER_UNICAST_ADDRESS_LH`.
    #[repr(C)]
    struct UnicastAddress {
        length: u32,
        flags: u32,
        next: *const UnicastAddress,
        sockaddr: *const u8,
        sockaddr_length: i32,
    }

    #[link(name = "Iphlpapi")]
    extern "system" {
        #[link_name = "GetAdaptersAddresses"]
        fn get_adapters_addresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            addresses: *mut AdapterAddresses,
            size: *mut u32,
        ) -> u32;
        #[link_name = "GetIfEntry2"]
        fn get_if_entry2(row: *mut IfRow2) -> u32;
    }

    /// Whether the system drives this interface as hardware. `false` when it cannot say.
    fn is_hardware(if_index: u32) -> bool {
        if if_index == 0 {
            return false;
        }
        let mut row = IfRow2([0u8; IF_ROW2_SIZE]);
        row.0[IF_ROW2_INDEX_OFFSET..IF_ROW2_INDEX_OFFSET + 4].copy_from_slice(&if_index.to_le_bytes());
        // SAFETY: `row` is a zeroed, 8-byte aligned buffer of the full `MIB_IF_ROW2` size with the
        // index set (LUID zero → looked up by index); the call writes only inside it.
        let result = unsafe { get_if_entry2(&mut row) };
        result == ERROR_SUCCESS && row.0[IF_ROW2_FLAGS_OFFSET] & 1 == 1
    }

    pub(super) fn list() -> std::io::Result<Vec<NetworkAdapter>> {
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER | GAA_FLAG_INCLUDE_GATEWAYS;
        let mut size: u32 = 16 * 1024;
        // u64 words: the system wants the buffer 8-byte aligned.
        let mut buffer: Vec<u64> = Vec::new();
        for _ in 0..4 {
            buffer = vec![0u64; (size as usize).div_ceil(8)];
            // SAFETY: the buffer holds `size` bytes, 8-byte aligned; the call writes at most that.
            let result = unsafe {
                get_adapters_addresses(
                    AF_UNSPEC,
                    flags,
                    std::ptr::null_mut(),
                    buffer.as_mut_ptr().cast(),
                    &mut size,
                )
            };
            match result {
                ERROR_SUCCESS => return Ok(walk(buffer.as_ptr().cast())),
                ERROR_BUFFER_OVERFLOW => continue,
                // No adapter with an address at all: a real answer.
                ERROR_NO_DATA => return Ok(Vec::new()),
                error => return Err(std::io::Error::from_raw_os_error(error as i32)),
            }
        }
        drop(buffer);
        Err(std::io::Error::other("the adapter list kept growing"))
    }

    fn walk(first: *const AdapterAddresses) -> Vec<NetworkAdapter> {
        let mut adapters = Vec::new();
        let mut current = first;
        while !current.is_null() {
            // SAFETY: `current` points into the buffer the system filled, a linked list it built.
            let adapter = unsafe { &*current };
            // A structure older than the gateway fields cannot come from a supported Windows; skip it
            // rather than read past it.
            let full = adapter.length as usize >= std::mem::size_of::<AdapterAddresses>();
            if adapter.if_type != IF_TYPE_SOFTWARE_LOOPBACK && full {
                adapters.push(NetworkAdapter {
                    id: ansi(adapter.adapter_name),
                    name: wide(adapter.friendly_name),
                    description: wide(adapter.description),
                    index_v4: adapter.if_index,
                    index_v6: adapter.ipv6_if_index,
                    up: adapter.oper_status == IF_OPER_STATUS_UP,
                    addresses: unicast_addresses(adapter.first_unicast),
                    // Asked only where it can matter: an adapter that is up and has an IPv4.
                    hardware: adapter.oper_status == IF_OPER_STATUS_UP
                        && !adapter.first_unicast.is_null()
                        && is_hardware(adapter.if_index),
                    gateways: gateways(adapter.first_gateway),
                    ipv4_metric: adapter.ipv4_metric,
                });
            }
            current = adapter.next;
        }
        adapters
    }

    fn unicast_addresses(first: *const UnicastAddress) -> Vec<IpAddr> {
        let mut addresses = Vec::new();
        let mut current = first;
        while !current.is_null() {
            // SAFETY: as in `walk` — a list inside the system-filled buffer.
            let unicast = unsafe { &*current };
            if let Some(address) = sockaddr_ip(unicast.sockaddr, unicast.sockaddr_length) {
                addresses.push(address);
            }
            current = unicast.next;
        }
        addresses
    }

    fn gateways(first: *const GatewayAddress) -> Vec<SocketAddr> {
        let mut gateways = Vec::new();
        let mut current = first;
        while !current.is_null() {
            // SAFETY: as in `walk` — a list inside the system-filled buffer.
            let gateway = unsafe { &*current };
            match sockaddr_ip(gateway.sockaddr, gateway.sockaddr_length) {
                Some(ip) if ip.is_unspecified() => {}
                Some(IpAddr::V6(v6)) => {
                    let scope = sockaddr_scope(gateway.sockaddr, gateway.sockaddr_length);
                    gateways.push(SocketAddrV6::new(v6, 0, 0, scope).into());
                }
                Some(v4) => gateways.push(SocketAddr::new(v4, 0)),
                None => {}
            }
            current = gateway.next;
        }
        gateways
    }

    /// `sin6_scope_id` of an IPv6 sockaddr.
    fn sockaddr_scope(sockaddr: *const u8, length: i32) -> u32 {
        if sockaddr.is_null() || length < 28 {
            return 0;
        }
        // SAFETY: the system says `length` bytes are there.
        let bytes = unsafe { std::slice::from_raw_parts(sockaddr, 28) };
        u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]])
    }

    fn sockaddr_ip(sockaddr: *const u8, length: i32) -> Option<IpAddr> {
        if sockaddr.is_null() || length < 8 {
            return None;
        }
        // SAFETY: the system says `length` bytes are there.
        let bytes = unsafe { std::slice::from_raw_parts(sockaddr, length as usize) };
        match u16::from_le_bytes([bytes[0], bytes[1]]) {
            AF_INET if bytes.len() >= 8 => Some(IpAddr::V4(Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]))),
            AF_INET6 if bytes.len() >= 24 => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&bytes[8..24]);
                Some(IpAddr::V6(Ipv6Addr::from(octets)))
            }
            _ => None,
        }
    }

    fn ansi(text: *const u8) -> String {
        if text.is_null() {
            return String::new();
        }
        // SAFETY: a NUL-terminated string inside the system-filled buffer.
        unsafe { std::ffi::CStr::from_ptr(text.cast()) }.to_string_lossy().into_owned()
    }

    fn wide(text: *const u16) -> String {
        if text.is_null() {
            return String::new();
        }
        let mut length = 0usize;
        // SAFETY: a NUL-terminated UTF-16 string inside the system-filled buffer.
        unsafe {
            while *text.add(length) != 0 {
                length += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_adapters_reads_the_system_without_loopback() {
        let adapters = list_network_adapters().expect("the system lists its adapters");
        for adapter in &adapters {
            assert!(!adapter.id.is_empty(), "every adapter has an id: {adapter:?}");
            eprintln!(
                "{} hardware={} gateways={:?} metric={} {:?}",
                adapter.name, adapter.hardware, adapter.gateways, adapter.ipv4_metric, adapter.addresses
            );
        }
        #[cfg(windows)]
        {
            assert!(!adapters.is_empty(), "a Windows host lists at least one adapter");
            // The adapter the route leaves through is in the list; on a host whose route leaves through
            // a network card (every test host so far), the flags read from the system say so.
            if let Some(route) = route_source_v4() {
                let holder = adapters
                    .iter()
                    .find(|adapter| adapter.addresses.contains(&IpAddr::V4(route)))
                    .expect("the route's source address is on a listed adapter");
                assert!(holder.up, "the route leaves through an adapter that is up: {holder:?}");
                assert!(
                    holder.has_ipv4_gateway() || !holder.hardware,
                    "a network card that carries the route has a gateway: {holder:?}"
                );
            }
        }
    }

    /// The source address of the route to the internet (no packet is sent).
    #[cfg(windows)]
    fn route_source_v4() -> Option<Ipv4Addr> {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        socket.connect((Ipv4Addr::new(8, 8, 8, 8), 53)).ok()?;
        match socket.local_addr().ok()?.ip() {
            IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
            _ => None,
        }
    }

    #[test]
    fn primary_ipv4_prefers_private_and_skips_link_local() {
        let adapter = NetworkAdapter {
            id: "{x}".into(),
            name: "x".into(),
            description: String::new(),
            index_v4: 1,
            index_v6: 1,
            up: true,
            hardware: true,
            gateways: vec!["192.168.1.1:0".parse().unwrap()],
            ipv4_metric: 25,
            addresses: vec![
                "169.254.1.1".parse().unwrap(),
                "203.0.113.5".parse().unwrap(),
                "192.168.1.9".parse().unwrap(),
            ],
        };
        assert_eq!(adapter.primary_ipv4(), Some(Ipv4Addr::new(192, 168, 1, 9)));
        let public_only = NetworkAdapter { addresses: vec!["203.0.113.5".parse().unwrap()], ..adapter.clone() };
        assert_eq!(public_only.primary_ipv4(), Some(Ipv4Addr::new(203, 0, 113, 5)));
        let link_local = NetworkAdapter { addresses: vec!["169.254.1.1".parse().unwrap()], ..adapter };
        assert_eq!(link_local.primary_ipv4(), None);
    }
}
