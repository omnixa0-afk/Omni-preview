//! Which network adapter the mesh uses — «Сетевой адаптер» in «Связь».
//!
//! The QUIC socket listens on all addresses, so no address is pinned at start: in `Auto` traffic
//! follows the system's route, re-read every [`REFRESH_EVERY`]. A tunnel adapter that takes the
//! default route is the route — that is what a tunnel is for (owner, 2026-12-17). The address we
//! name to peers as ours on the local network (announce, beacon, LAN multicast) is the route's own,
//! except when the route leaves through a tunnel: the tunnel's address is nobody's on the local
//! network, so it is the address of the card that carries the tunnel (see [`own_network_v4`]). Port mapping still asks about the route's address
//! ([`AddressSource::mapping_lan_v4`]). In `Adapter` mode the
//! user named one adapter: traffic leaves only through it, only what arrives on its addresses is
//! taken, and while it is gone the node is off the network with a mark in «Связь» (maintainers' choice:
//! a manual pick exists so traffic does not go around it). See docs/bugs/quic-stays-bound-to-the-old-interface.md.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use omni_net_primitives::adapters::{list_network_adapters, NetworkAdapter};
use omni_net_primitives::egress_pin::PinState;
use parking_lot::Mutex;

/// How often the adapter state is re-read. A tunnel going up or down is noticed within this.
pub const REFRESH_EVERY: Duration = Duration::from_secs(2);

/// What the user chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AdapterChoice {
    /// Addresses fixed at start: same-host tests and an explicit `OMNI_MESH_QUIC_BIND`. Nothing
    /// is re-read, nothing pinned (the behaviour before the choice existed).
    #[default]
    Fixed,
    /// Follow the system's route.
    Auto,
    /// Only this adapter (its system id; `name` is what to show while it is gone).
    Adapter { id: String, name: String },
}

/// Where the choice stands now — what «Связь» shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdapterStatus {
    Fixed,
    /// Following the route; `ipv4` — the address it gives now (none: no route).
    Auto { ipv4: Option<Ipv4Addr> },
    /// The chosen adapter is there.
    Active { name: String, ipv4: Option<Ipv4Addr> },
    /// The chosen adapter is not there (or down): the node is off the network.
    Missing { name: String },
}

/// The addresses and pin that follow from the choice at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    pub(crate) lan_v4: Option<Ipv4Addr>,
    pub(crate) global_v6: Option<Ipv6Addr>,
    pub(crate) pin: PinState,
    pub(crate) status: AdapterStatus,
}

/// The choice and its latest resolution, shared by the runtime's loops.
pub(crate) struct AddressSource {
    state: Mutex<SourceState>,
    /// `Fixed` only: the start-time hints (`MeshConfig::advertise_ipv4/6`).
    fixed_v4: Option<Ipv4Addr>,
    fixed_v6: Option<Ipv6Addr>,
}

struct SourceState {
    choice: AdapterChoice,
    current: Resolved,
    /// Reads in a row that found the chosen adapter gone while it was there before. One is not
    /// enough to drop every link: a Wi-Fi roam shows the adapter down for a moment.
    gone_reads: u8,
}

/// Reads in a row that must find the chosen adapter gone before the node goes off the network.
const GONE_READS: u8 = 2;

impl AddressSource {
    pub(crate) fn new(choice: AdapterChoice, fixed_v4: Option<Ipv4Addr>, fixed_v6: Option<Ipv6Addr>) -> Self {
        let current = match &choice {
            // Until the first read says otherwise, a chosen adapter is not there: nothing unpinned.
            AdapterChoice::Adapter { name, .. } => gone(name),
            _ => Resolved { lan_v4: None, global_v6: None, pin: PinState::Any, status: AdapterStatus::Fixed },
        };
        let source = Self {
            state: Mutex::new(SourceState { choice, current, gone_reads: 0 }),
            fixed_v4,
            fixed_v6,
        };
        source.refresh(true);
        source
    }

    pub(crate) fn choice(&self) -> AdapterChoice {
        self.state.lock().choice.clone()
    }

    /// A new choice, resolved at once (no waiting for a second read).
    pub(crate) fn set_choice(&self, choice: AdapterChoice) {
        self.state.lock().choice = choice;
        self.refresh(true);
    }

    /// Re-read the system and return the resolution now. When the system did not answer, what was
    /// known stays. `at_once` — a start or a new choice: a gone adapter counts at the first read.
    pub(crate) fn refresh(&self, at_once: bool) -> Resolved {
        let choice = self.choice();
        let read = resolve(&choice, self.fixed_v4, self.fixed_v6, &list_network_adapters);
        let mut state = self.state.lock();
        if state.choice != choice {
            // The choice changed while we read: that change resolves itself.
            return state.current.clone();
        }
        match read {
            // The system did not answer about a choice just made: not a state of another choice.
            None if at_once => {
                if let AdapterChoice::Adapter { name, .. } = &choice {
                    state.current = gone(name);
                }
            }
            None => {}
            Some(resolved) if resolved.pin == PinState::Missing && !at_once && state.current.pin != PinState::Missing => {
                state.gone_reads = state.gone_reads.saturating_add(1);
                if state.gone_reads >= GONE_READS {
                    state.current = resolved;
                }
            }
            Some(resolved) => {
                state.gone_reads = 0;
                state.current = resolved;
            }
        }
        state.current.clone()
    }

    pub(crate) fn current(&self) -> Resolved {
        self.state.lock().current.clone()
    }

    /// The IPv4 to name as ours on the LAN now (`None`: none — never an old one).
    pub(crate) fn lan_v4(&self) -> Option<Ipv4Addr> {
        self.state.lock().current.lan_v4
    }

    pub(crate) fn global_v6(&self) -> Option<Ipv6Addr> {
        self.state.lock().current.global_v6
    }

    /// The IPv4 to ask the router to map to. A chosen adapter that is not the one the system routes
    /// through gets none: the mapping's discovery and gateway go by the system's route, not pinned,
    /// so they would leave through another adapter (and map nothing useful).
    pub(crate) fn mapping_lan_v4(&self) -> Option<Ipv4Addr> {
        let current = self.current();
        match current.status {
            AdapterStatus::Active { .. } => current.lan_v4.filter(|lan| crate::detect_primary_lan_ipv4() == Some(*lan)),
            AdapterStatus::Missing { .. } => None,
            AdapterStatus::Fixed => current.lan_v4,
            // The route's own address, not the card under a tunnel: a mapping on the card would
            // take inbound there, while our replies to the internet leave through the tunnel from
            // another address — a mapping that cannot carry a connection.
            AdapterStatus::Auto { .. } => crate::detect_primary_lan_ipv4(),
        }
    }
}

/// Our address on the local network in `Auto`, from the route's source address `route` and the
/// adapters now. It is the route's address, except when the route leaves through a tunnel — an
/// adapter that is not hardware and has no IPv4 gateway of its own, only the routes it took (a TUN
/// client, WireGuard). The tunnel's address cannot be reached from the local network (a phone on a
/// hotspot of a neighbour on the same router dials it and gets nowhere, 2026-12-18), so then it is
/// the private IPv4 of the card that carries the tunnel: up, hardware, with an IPv4 gateway of its
/// own, the lowest metric first; with no such card, the route's address. A virtual adapter WITH a
/// gateway keeps the route's address: a Hyper-V external switch puts the host's own LAN address on
/// one, and a VPN adapter with a gateway cannot be told from it. One address, never a list: a peer
/// races what we publish, and a guess per adapter would only add dead candidates.
pub(crate) fn own_network_v4(route: Option<Ipv4Addr>, adapters: &[NetworkAdapter]) -> Option<Ipv4Addr> {
    let route_v4 = route?;
    let through_tunnel = adapters.iter().any(|adapter| {
        adapter.addresses.contains(&std::net::IpAddr::V4(route_v4)) && !adapter.hardware && !adapter.has_ipv4_gateway()
    });
    if !through_tunnel {
        return Some(route_v4);
    }
    adapters
        .iter()
        .filter(|adapter| adapter.up && adapter.hardware && adapter.has_ipv4_gateway())
        .filter_map(|adapter| Some((adapter.ipv4_metric, adapter.primary_ipv4().filter(Ipv4Addr::is_private)?)))
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, v4)| v4)
        .or(Some(route_v4))
}

/// The resolution itself, with the adapter list injected (tests).
/// The state of a chosen adapter that is not there.
fn gone(name: &str) -> Resolved {
    Resolved {
        lan_v4: None,
        global_v6: None,
        pin: PinState::Missing,
        status: AdapterStatus::Missing { name: name.to_string() },
    }
}

/// `None` when the adapter list was needed and the system did not give it.
pub(crate) fn resolve(
    choice: &AdapterChoice,
    fixed_v4: Option<Ipv4Addr>,
    fixed_v6: Option<Ipv6Addr>,
    adapters: &dyn Fn() -> std::io::Result<Vec<NetworkAdapter>>,
) -> Option<Resolved> {
    Some(match choice {
        // The addresses the route gives, the start ones when there is none (as before the choice).
        AdapterChoice::Fixed => Resolved {
            lan_v4: crate::detect_primary_lan_ipv4().or(fixed_v4),
            global_v6: crate::detect_global_ipv6().or(fixed_v6),
            pin: PinState::Any,
            status: AdapterStatus::Fixed,
        },
        AdapterChoice::Auto => {
            let route = crate::detect_primary_lan_ipv4();
            // An unanswered list keeps the route's address: Auto never goes off the network.
            let lan_v4 = match adapters() {
                Ok(list) => own_network_v4(route, &list),
                Err(_) => route,
            };
            Resolved {
                lan_v4,
                global_v6: crate::detect_global_ipv6(),
                pin: PinState::Any,
                status: AdapterStatus::Auto { ipv4: lan_v4 },
            }
        }
        AdapterChoice::Adapter { id, name } => match adapters().ok()?.into_iter().find(|adapter| {
            &adapter.id == id && adapter.up && (adapter.index_v4 != 0 || adapter.index_v6 != 0)
        }) {
            Some(adapter) => {
                let lan_v4 = adapter.primary_ipv4();
                Resolved {
                    lan_v4,
                    global_v6: adapter.global_ipv6(),
                    pin: PinState::Adapter {
                        index_v4: adapter.index_v4,
                        index_v6: adapter.index_v6,
                        local: adapter.addresses.clone(),
                    },
                    status: AdapterStatus::Active { name: adapter.name, ipv4: lan_v4 },
                }
            }
            None => gone(name),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(id: &str, up: bool, addresses: &[&str]) -> NetworkAdapter {
        NetworkAdapter {
            id: id.into(),
            name: format!("name-{id}"),
            description: String::new(),
            index_v4: 7,
            index_v6: 7,
            up,
            addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
            hardware: false,
            gateways: Vec::new(),
            ipv4_metric: 0,
        }
    }

    fn gateway() -> Vec<std::net::SocketAddr> {
        vec!["192.168.1.1:0".parse().unwrap()]
    }

    /// A network card: hardware, with a gateway of its own, at `metric`.
    fn card(id: &str, address: &str, metric: u32) -> NetworkAdapter {
        NetworkAdapter { hardware: true, gateways: gateway(), ipv4_metric: metric, ..adapter(id, true, &[address]) }
    }

    /// A tunnel that owns the route's split routes and no gateway (wintun, as a TUN client sets it).
    fn tunnel(address: &str) -> NetworkAdapter {
        adapter("{tun}", true, &[address])
    }

    const TUN: Ipv4Addr = Ipv4Addr::new(172, 19, 0, 1);

    #[test]
    fn under_a_tunnel_our_local_address_is_the_card_that_carries_it() {
        let list = vec![tunnel("172.19.0.1"), card("{eth}", "192.168.1.34", 25), adapter("{radmin}", true, &["26.1.2.3"])];
        assert_eq!(own_network_v4(Some(TUN), &list), Some(Ipv4Addr::new(192, 168, 1, 34)));
    }

    #[test]
    fn a_virtual_adapter_with_a_gateway_keeps_the_route_address() {
        // A Hyper-V external switch: the host's LAN address sits on a virtual adapter with a gateway,
        // the physical card under it has no IPv4; a Wi-Fi with its own network is up beside it.
        let vswitch = NetworkAdapter { gateways: gateway(), ipv4_metric: 15, ..adapter("{vEthernet}", true, &["192.168.1.40"]) };
        let unbound_card = NetworkAdapter { addresses: Vec::new(), ..card("{eth}", "192.168.1.40", 25) };
        let list = vec![vswitch, unbound_card, card("{wifi}", "192.168.0.20", 35)];
        let route = Ipv4Addr::new(192, 168, 1, 40);
        assert_eq!(own_network_v4(Some(route), &list), Some(route), "no tunnel — the route's address, as before");
    }

    #[test]
    fn a_route_address_the_list_does_not_show_stays() {
        let list = vec![card("{eth}", "192.168.1.34", 25)];
        assert_eq!(own_network_v4(Some(TUN), &list), Some(TUN), "only a tunnel we can see is replaced");
    }

    #[test]
    fn of_two_cards_under_a_tunnel_the_lower_metric_one_is_ours() {
        let list = vec![tunnel("172.19.0.1"), card("{wifi}", "192.168.0.20", 35), card("{eth}", "192.168.1.34", 25)];
        assert_eq!(own_network_v4(Some(TUN), &list), Some(Ipv4Addr::new(192, 168, 1, 34)));
    }

    #[test]
    fn without_a_tunnel_the_route_address_stays_ours() {
        let eth = Ipv4Addr::new(192, 168, 1, 34);
        let list = vec![card("{wifi}", "192.168.0.20", 10), card("{eth}", "192.168.1.34", 25)];
        assert_eq!(own_network_v4(Some(eth), &list), Some(eth), "the route's card wins over a lower metric one");
    }

    #[test]
    fn with_no_card_to_name_the_route_address_stays() {
        let down = NetworkAdapter { up: false, ..card("{eth}", "192.168.1.34", 25) };
        let no_gateway = NetworkAdapter { gateways: Vec::new(), ..card("{eth2}", "192.168.5.2", 25) };
        let public = card("{eth3}", "203.0.113.7", 25);
        for list in [Vec::new(), vec![tunnel("172.19.0.1"), down, no_gateway, public]] {
            assert_eq!(own_network_v4(Some(TUN), &list), Some(TUN));
        }
        assert_eq!(own_network_v4(None, &[card("{eth}", "192.168.1.34", 25)]), None, "no route, no address");
    }

    #[test]
    fn a_chosen_adapter_pins_its_index_and_names_its_own_address() {
        let list = || vec![adapter("{eth}", true, &["192.168.1.9", "fe80::1"]), adapter("{tun}", true, &["172.19.0.1"])];
        let choice = AdapterChoice::Adapter { id: "{tun}".into(), name: "tunnel".into() };
        let resolved = resolve(&choice, None, None, &|| Ok(list())).unwrap();
        assert_eq!(resolved.lan_v4, Some(Ipv4Addr::new(172, 19, 0, 1)), "a tunnel adapter is an adapter like any other");
        assert!(matches!(resolved.pin, PinState::Adapter { index_v4: 7, .. }));
        assert_eq!(resolved.status, AdapterStatus::Active { name: "name-{tun}".into(), ipv4: Some(Ipv4Addr::new(172, 19, 0, 1)) });
    }

    #[test]
    fn a_chosen_adapter_that_is_gone_or_down_takes_the_node_off_the_network() {
        let choice = AdapterChoice::Adapter { id: "{tun}".into(), name: "tunnel".into() };
        for list in [Vec::new(), vec![adapter("{tun}", false, &["172.19.0.1"])]] {
            let resolved = resolve(&choice, None, None, &|| Ok(list.clone())).unwrap();
            assert_eq!(resolved.pin, PinState::Missing);
            assert_eq!(resolved.lan_v4, None, "no address is named while the adapter is gone — never an old one");
            assert_eq!(resolved.status, AdapterStatus::Missing { name: "tunnel".into() });
        }
    }

    #[test]
    fn auto_follows_the_route_and_never_falls_back_to_a_start_address() {
        // An empty list (as off Windows) leaves the route's address as it is.
        let resolved = resolve(&AdapterChoice::Auto, Some(Ipv4Addr::new(10, 9, 9, 9)), None, &|| Ok(Vec::new())).unwrap();
        assert_eq!(resolved.pin, PinState::Any);
        assert_eq!(resolved.lan_v4, crate::detect_primary_lan_ipv4(), "the route now, not the start hint");
        assert_ne!(resolved.lan_v4, Some(Ipv4Addr::new(10, 9, 9, 9)));
    }

    #[test]
    fn auto_names_an_address_this_host_has() {
        let list = list_network_adapters().expect("the system lists its adapters");
        let route = crate::detect_primary_lan_ipv4();
        let ours = own_network_v4(route, &list);
        eprintln!("route={route:?} ours={ours:?}");
        if let Some(v4) = ours {
            let held = list.iter().any(|adapter| adapter.addresses.contains(&std::net::IpAddr::V4(v4)));
            assert!(held || Some(v4) == route, "{v4} is neither the route's address nor on an adapter");
        }
    }

    #[test]
    fn an_unanswered_adapter_list_is_not_a_gone_adapter() {
        let choice = AdapterChoice::Adapter { id: "{tun}".into(), name: "tunnel".into() };
        assert_eq!(resolve(&choice, None, None, &|| Err(std::io::Error::other("busy"))), None);
    }
}
