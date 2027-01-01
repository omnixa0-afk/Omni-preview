//! What an unknown address may take of this node: how many connections it may open to us, and for how
//! long it may hold one without proving who it is. One set of rules for both transports that accept
//! connections from anyone, QUIC over UDP and the TCP hop.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Connections accepted by one interface and held at once. Each costs tasks, buffers and a socket or
/// QUIC state, so an uncapped accept loop on a public address is a remotely-killable
/// resource-exhaustion DoS.
pub(crate) const MAX_INBOUND_CONNS: usize = 1024;
/// The same, from one source (see [`source_of`]). Deliberately generous because carrier CGNAT puts
/// many users behind one egress IP; it only blunts a single-source flood — the absolute bound is
/// [`MAX_INBOUND_CONNS`].
pub(crate) const MAX_INBOUND_CONNS_PER_SOURCE: usize = 64;
/// How long a connection may live without passing the mesh identity challenge. An encrypted session
/// alone proves nothing about identity, and keep-alives would otherwise hold it for good — so one
/// source could keep all its slots, and ~16 sources all [`MAX_INBOUND_CONNS`]. The challenge itself is
/// over in 10 s at worst (`network.rs`, `CHALLENGE_TIMEOUT × CHALLENGE_SEND_ATTEMPTS`). Dialed
/// connections are held to the same deadline.
pub(crate) const AUTH_DEADLINE: Duration = Duration::from_secs(15);

/// Whom a connection is counted against: an IPv4 address (also when a dual-stack socket reports it as
/// `::ffff:a.b.c.d`), or an IPv6 /64 — one subscriber owns at least that much and may use every
/// address in it.
fn source_of(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

/// Connection caps shared by every accept loop of one interface.
pub(crate) struct ConnCaps {
    total: Arc<Semaphore>,
    per_source: Mutex<HashMap<IpAddr, usize>>,
    handshakes: AtomicUsize,
    max_total: usize,
    max_per_source: usize,
}

impl ConnCaps {
    pub(crate) fn new(max_total: usize, max_per_source: usize) -> Arc<Self> {
        Arc::new(Self {
            total: Arc::new(Semaphore::new(max_total)),
            per_source: Mutex::new(HashMap::new()),
            handshakes: AtomicUsize::new(0),
            max_total,
            max_per_source,
        })
    }

    /// A slot for a connection from `ip`, or why there is none.
    pub(crate) fn take(self: &Arc<Self>, ip: IpAddr) -> Result<Slot, String> {
        let source = source_of(ip);
        let permit = Arc::clone(&self.total)
            .try_acquire_owned()
            .map_err(|_| format!("at capacity {}; dropped {ip}", self.max_total))?;
        let mut per_source = self.per_source.lock().unwrap_or_else(|e| e.into_inner());
        let held = per_source.entry(source).or_insert(0);
        if *held >= self.max_per_source {
            return Err(format!("per-source cap {} for {ip}", self.max_per_source));
        }
        *held += 1;
        Ok(Slot { _permit: permit, caps: Arc::clone(self), source })
    }

    /// Handshakes under way now: what forged source addresses can pile up, as they never finish one.
    pub(crate) fn handshakes(&self) -> usize {
        self.handshakes.load(Ordering::Relaxed)
    }

    /// Count a handshake for as long as the returned guard lives.
    pub(crate) fn handshake(self: &Arc<Self>) -> Handshake {
        self.handshakes.fetch_add(1, Ordering::Relaxed);
        Handshake(Arc::clone(self))
    }
}

pub(crate) struct Handshake(Arc<ConnCaps>);

impl Drop for Handshake {
    fn drop(&mut self) {
        self.0.handshakes.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One accepted connection's place in both caps, held until the connection ends.
pub(crate) struct Slot {
    _permit: OwnedSemaphorePermit,
    caps: Arc<ConnCaps>,
    source: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut per_source = self.caps.per_source.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(held) = per_source.get_mut(&self.source) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                per_source.remove(&self.source);
            }
        }
    }
}

const AUTH_PENDING: u8 = 0;
const AUTH_VERIFIED: u8 = 1;
const AUTH_ABORTING: u8 = 2;

/// Whether the mesh identity challenge proved the other end (`Interface::mark_verified`), changed
/// atomically so that call and the deadline cannot both act on one connection. Whichever
/// `compare_exchange` wins decides: a connection verified at the deadline instant is never aborted
/// afterwards, and a deadline that won cannot be overtaken by a late verification.
pub(crate) struct AuthState(AtomicU8);

impl AuthState {
    pub(crate) fn pending() -> Self {
        Self(AtomicU8::new(AUTH_PENDING))
    }

    /// `Pending -> Verified`. Returns whether the connection is verified (either this call won or it
    /// already was). `false` means the deadline has claimed it for aborting.
    pub(crate) fn mark_verified(&self) -> bool {
        match self
            .0
            .compare_exchange(AUTH_PENDING, AUTH_VERIFIED, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            Err(state) => state == AUTH_VERIFIED,
        }
    }

    /// `Pending -> Aborting`. Returns whether the caller won the right to abort the connection.
    pub(crate) fn begin_abort(&self) -> bool {
        self.0
            .compare_exchange(AUTH_PENDING, AUTH_ABORTING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_state_pending_verified_wins_over_a_later_abort() {
        let auth = AuthState::pending();
        assert!(auth.mark_verified());
        assert!(!auth.begin_abort(), "a verified hop must not be claimed for aborting");
        assert!(auth.mark_verified(), "marking an already-verified hop still reports verified");
    }

    #[test]
    fn auth_state_pending_aborting_wins_over_a_late_verification() {
        let auth = AuthState::pending();
        assert!(auth.begin_abort());
        assert!(!auth.mark_verified(), "a verification after the abort was claimed is refused");
        assert!(!auth.begin_abort(), "only one watchdog may claim the abort");
    }

    #[test]
    fn one_source_is_an_ipv4_address_or_an_ipv6_64() {
        let caps = ConnCaps::new(100, 1);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let _v4 = caps.take(ip("203.0.113.7")).expect("first");
        assert!(caps.take(ip("::ffff:203.0.113.7")).is_err(), "the same IPv4 address, mapped");
        let _next = caps.take(ip("203.0.113.8")).expect("another IPv4 address");
        let _v6 = caps.take(ip("2001:db8:1:2::1")).expect("first of its /64");
        assert!(caps.take(ip("2001:db8:1:2:ffff::9")).is_err(), "another address of the same /64");
        assert!(caps.take(ip("2001:db8:1:3::1")).is_ok(), "the next /64");
    }

    #[test]
    fn a_dropped_slot_gives_back_both_caps() {
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        for (total, per_source) in [(1, 8), (8, 1)] {
            let caps = ConnCaps::new(total, per_source);
            let slot = caps.take(ip).expect("first");
            assert!(caps.take(ip).is_err());
            drop(slot);
            assert!(caps.take(ip).is_ok());
            assert!(caps.per_source.lock().unwrap().is_empty(), "no trace of the source is kept");
        }
    }
}
