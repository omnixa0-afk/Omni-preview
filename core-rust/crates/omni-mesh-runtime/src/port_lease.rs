//! One port the router forwards to us: until when it holds, and when to ask again. The QUIC port and the
//! TCP listener's have one each, so a failure of one does not put off the other.
//! docs/bugs/a-failed-port-renewal-waited-48-minutes.md.

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::time::Instant;

use crate::jittered;

/// What we ask the router for. It may grant less.
pub(crate) const LEASE: Duration = Duration::from_secs(60 * 60);
/// A shorter term is taken for this long: a router is not asked every few seconds.
const SHORTEST_LEASE: Duration = Duration::from_secs(2 * 60);
/// The first try after a failure, then twice as long each time, up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(10 * 60);
/// A request unanswered this long has failed: a router that vanished in the middle never answers, and
/// UPnP has no limit of its own. The protocols one after another fit.
const ASK_LIMIT: Duration = Duration::from_secs(20);

/// What the router said to one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Reachable from the internet at this address, for this long.
    Mapped(SocketAddr, Duration),
    /// It forwards, but its own address is not on the internet (CGNAT): nobody could dial us there.
    NotPublic,
    /// No answer or a refusal. Says nothing of what was granted before.
    Failed,
}

impl Answer {
    /// The router forwards `external` to us; whether anybody can dial it there.
    pub(crate) fn granted(external: SocketAddr, term: Duration) -> Self {
        if external.ip().is_unspecified() {
            // The router itself has no address yet: it is starting, or its provider is down.
            Self::Failed
        } else if omni_net_primitives::is_public_ip(external.ip()) {
            Self::Mapped(external, term)
        } else {
            Self::NotPublic
        }
    }
}

/// Keeps one port forwarded: `ask`s the router when it is time and `publish`es the address to advertise.
/// `lan` is read every `look_every`, not once a term, so a machine that moved to another network soon
/// stops advertising the address of the old one; no address there, nothing to ask.
pub(crate) async fn keep_port<A: Copy + PartialEq, F: Future<Output = Answer>>(
    lan: impl Fn() -> Option<A>,
    look_every: Duration,
    ask: impl Fn(A) -> F,
    publish: impl Fn(Option<SocketAddr>),
) {
    let mut last_lan = None;
    let mut lease = PortLease::new(Instant::now());
    loop {
        let lan = lan();
        if last_lan != Some(lan) {
            // What was granted forwards to an address that is no longer ours.
            last_lan = Some(lan);
            lease = PortLease::new(Instant::now());
        }
        publish(lease.address(Instant::now()));
        let mut pause = jittered(look_every);
        if let Some(ip) = lan {
            let asked_at = Instant::now();
            if lease.is_due(asked_at) {
                let answer = tokio::time::timeout(ASK_LIMIT, ask(ip)).await.unwrap_or(Answer::Failed);
                lease.answered(asked_at, Instant::now(), answer);
                publish(lease.address(Instant::now()));
            }
            pause = pause.min(lease.ask_at.saturating_duration_since(Instant::now()));
        }
        tokio::time::sleep(pause).await;
    }
}

/// Asked anew this long after it was granted for `term`.
fn renewal(term: Duration) -> Duration {
    term * 4 / 5
}

struct PortLease {
    granted: Option<(SocketAddr, Instant)>,
    ask_at: Instant,
    failures: u32,
}

impl PortLease {
    fn new(now: Instant) -> Self {
        Self { granted: None, ask_at: now, failures: 0 }
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.ask_at
    }

    /// The address to advertise: what was granted, until its term ends.
    fn address(&self, now: Instant) -> Option<SocketAddr> {
        self.granted.filter(|(_, until)| now < *until).map(|(address, _)| address)
    }

    /// `asked_at` is the moment before the request: the router counts the term from somewhere after it.
    fn answered(&mut self, asked_at: Instant, now: Instant, answer: Answer) {
        match answer {
            Answer::Mapped(address, term) => {
                let term = term.clamp(SHORTEST_LEASE, LEASE);
                self.granted = Some((address, asked_at + term));
                self.ask_at = asked_at + renewal(term);
                self.failures = 0;
            }
            Answer::NotPublic => {
                self.granted = None;
                self.ask_at = asked_at + renewal(LEASE);
                self.failures = 0;
            }
            Answer::Failed => {
                self.ask_at = now + RETRY_FIRST.saturating_mul(1 << self.failures.min(8)).min(RETRY_MAX);
                self.failures += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::{Cell, RefCell};
    use std::net::Ipv4Addr;

    const MINUTE: Duration = Duration::from_secs(60);
    const HOME: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 10);

    /// The case from the bug: the first request fails, the second comes in 30 s, not in 48 minutes, and
    /// the QUIC port does not wait for the TCP listener's, whose request hangs.
    #[tokio::test(start_paused = true)]
    async fn a_port_is_asked_for_again_in_30_seconds_whatever_the_other_port_does() {
        let start = Instant::now();
        let (udp_asked, udp_seen, tcp_seen) = (RefCell::new(Vec::new()), Cell::new(None), Cell::new(None));
        let udp = keep_port(
            || Some(HOME),
            Duration::from_secs(20),
            |_| {
                let mut asked = udp_asked.borrow_mut();
                asked.push(start.elapsed().as_secs());
                let answer = if asked.len() == 1 { Answer::Failed } else { Answer::Mapped(address(), LEASE) };
                std::future::ready(answer)
            },
            |external| udp_seen.set(external),
        );
        let tcp = keep_port(|| Some(HOME), Duration::from_secs(20), |_| std::future::pending(), |external| tcp_seen.set(external));
        let _ = tokio::time::timeout(40 * MINUTE, async { tokio::join!(udp, tcp) }).await;
        assert_eq!(*udp_asked.borrow(), [0, 30]);
        assert_eq!((udp_seen.get(), tcp_seen.get()), (Some(address()), None));
    }

    /// Another network: the old address is withdrawn before the router there answers.
    #[tokio::test(start_paused = true)]
    async fn a_move_to_another_network_withdraws_the_address_and_asks_at_once() {
        let start = Instant::now();
        let seen = RefCell::new(Vec::new());
        let moved = || start.elapsed() >= MINUTE;
        let keep = keep_port(
            || Some(if moved() { Ipv4Addr::new(198, 51, 100, 4) } else { HOME }),
            Duration::from_secs(20),
            |_| async {
                if moved() {
                    std::future::pending::<()>().await;
                }
                Answer::Mapped(address(), LEASE)
            },
            |external| seen.borrow_mut().push(external),
        );
        let _ = tokio::time::timeout(2 * MINUTE, keep).await;
        let seen = seen.borrow();
        assert_eq!((seen[1], *seen.last().unwrap()), (Some(address()), None), "{seen:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_never_returns_is_given_up_and_asked_again() {
        let (asked, seen) = (Cell::new(0), Cell::new(None));
        let keep = keep_port(
            || Some(HOME),
            Duration::from_secs(20),
            |_| {
                asked.set(asked.get() + 1);
                let first = asked.get() == 1;
                async move {
                    if first {
                        std::future::pending::<()>().await;
                    }
                    Answer::Mapped(address(), LEASE)
                }
            },
            |external| seen.set(external),
        );
        let _ = tokio::time::timeout(MINUTE, keep).await;
        assert_eq!((asked.get(), seen.get()), (2, Some(address())));
    }

    #[test]
    fn a_router_without_an_address_yet_is_asked_again_soon() {
        let granted = |ip: &str| Answer::granted(SocketAddr::new(ip.parse().unwrap(), 8443), LEASE);
        assert_eq!(granted("0.0.0.0"), Answer::Failed);
        assert_eq!(granted("100.64.0.9"), Answer::NotPublic);
        assert_eq!(granted("192.168.1.2"), Answer::NotPublic);
        assert_eq!(granted("8.8.8.8"), Answer::Mapped("8.8.8.8:8443".parse().unwrap(), LEASE));
    }

    fn address() -> SocketAddr {
        "203.0.113.7:8443".parse().unwrap()
    }

    /// Runs a lease from `start` with a router that gives `answer`, looking every 5 s; the moments of the
    /// requests, from `start`.
    fn asked_during(lease: &mut PortLease, start: Instant, length: Duration, answer: Answer) -> Vec<Duration> {
        let mut asked = Vec::new();
        let mut at = Duration::ZERO;
        while at < length {
            let now = start + at;
            if lease.is_due(now) {
                asked.push(at);
                lease.answered(now, now, answer);
            }
            at += Duration::from_secs(5);
        }
        asked
    }

    #[test]
    fn a_failed_renewal_is_tried_again_soon_and_then_less_often() {
        let start = Instant::now();
        let asked = asked_during(&mut PortLease::new(start), start, 60 * MINUTE, Answer::Failed);
        let gaps: Vec<u64> = asked.windows(2).map(|pair| (pair[1] - pair[0]).as_secs()).collect();
        assert_eq!(gaps[..5], [30, 60, 120, 240, 480]);
        assert!(gaps[5..].iter().all(|gap| *gap == 600), "{gaps:?}");
    }

    #[test]
    fn a_granted_address_outlives_failed_renewals_until_its_term_ends() {
        let start = Instant::now();
        let mut lease = PortLease::new(start);
        lease.answered(start, start, Answer::Mapped(address(), LEASE));
        assert!(!lease.is_due(start + 47 * MINUTE));
        let renewal = start + 48 * MINUTE;
        assert!(lease.is_due(renewal));
        let asked = asked_during(&mut lease, renewal, 11 * MINUTE, Answer::Failed);
        assert!(asked.len() >= 4, "several tries before the term ends: {asked:?}");
        assert_eq!(lease.address(start + 59 * MINUTE), Some(address()));
        assert_eq!(lease.address(start + 60 * MINUTE), None);
    }

    #[test]
    fn an_answer_after_failures_starts_a_full_term() {
        let start = Instant::now();
        let mut lease = PortLease::new(start);
        asked_during(&mut lease, start, 20 * MINUTE, Answer::Failed);
        let back = start + 20 * MINUTE;
        lease.answered(back, back, Answer::Mapped(address(), LEASE));
        assert_eq!(lease.address(back + 59 * MINUTE), Some(address()));
        assert!(!lease.is_due(back + 47 * MINUTE));
        lease.answered(back + 48 * MINUTE, back + 48 * MINUTE, Answer::Failed);
        assert!(lease.is_due(back + 48 * MINUTE + RETRY_FIRST), "the pause starts over");
    }

    #[test]
    fn a_shorter_term_is_kept_to() {
        let start = Instant::now();
        let mut lease = PortLease::new(start);
        lease.answered(start, start, Answer::Mapped(address(), 10 * MINUTE));
        assert!(!lease.is_due(start + 7 * MINUTE) && lease.is_due(start + 8 * MINUTE));
        assert_eq!(lease.address(start + 10 * MINUTE), None);
        lease.answered(start, start, Answer::Mapped(address(), Duration::from_secs(1)));
        assert!(!lease.is_due(start + MINUTE), "a router that grants a second is not asked every second");
    }

    #[test]
    fn an_address_that_is_not_public_is_withdrawn_at_once() {
        let start = Instant::now();
        let mut lease = PortLease::new(start);
        lease.answered(start, start, Answer::Mapped(address(), LEASE));
        lease.answered(start + MINUTE, start + MINUTE, Answer::NotPublic);
        assert_eq!(lease.address(start + MINUTE), None);
    }
}
