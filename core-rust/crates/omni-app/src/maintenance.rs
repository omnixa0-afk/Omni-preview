//! Process-wide scheduling hints for hosts that report visibility. No work or
//! network traffic originates here. A host without lifecycle events stays fast.
use parking_lot::Mutex;
use std::sync::{Arc, LazyLock, Weak, mpsc};
use std::time::{Duration, Instant};

const ACTIVE: Duration = Duration::from_secs(20);
const RETRY_PERIOD: Duration = Duration::from_secs(120);
const FLAP_FLOOR: Duration = Duration::from_secs(3);

pub(super) type Control = Arc<mpsc::SyncSender<()>>;

#[derive(Default)]
struct Policy {
    hidden: bool,
    transfers: usize,
    fast_until: Option<Instant>,
    retry_after: Option<Instant>,
    last_loss: Option<Instant>,
    workers: Vec<Weak<mpsc::SyncSender<()>>>,
    /// The rendezvous lanes among them ([`nudge_rendezvous`]).
    rendezvous: Vec<Weak<mpsc::SyncSender<()>>>,
}

fn wake_all(workers: &mut Vec<Weak<mpsc::SyncSender<()>>>) {
    workers.retain(|worker| {
        let Some(tx) = worker.upgrade() else {
            return false;
        };
        !matches!(tx.try_send(()), Err(mpsc::TrySendError::Disconnected(_)))
    });
}

impl Policy {
    fn idle(&self, now: Instant) -> bool {
        self.hidden && self.transfers == 0 && self.fast_until.is_none_or(|end| now >= end)
    }

    // One pending wake per worker. Only the owner keeps a strong sender, so
    // stopping a mesh or profile still disconnects its blocking receive.
    fn wake(&mut self) {
        wake_all(&mut self.workers);
    }

    fn boost(&mut self, now: Instant, force: bool) {
        if force || self.idle(now) {
            self.wake();
        }
        self.fast_until = Some(now + ACTIVE);
    }

    fn loss(&mut self, now: Instant) {
        if self
            .last_loss
            .is_none_or(|last| now.duration_since(last) >= FLAP_FLOOR)
        {
            self.last_loss = Some(now);
            self.boost(now, self.hidden);
        }
    }

    fn backlog(&mut self, now: Instant) {
        if self.retry_after.is_none_or(|next| now >= next) {
            self.retry_after = Some(now + RETRY_PERIOD);
            self.boost(now, false);
        }
    }

    fn subscribe(&mut self) -> (Control, mpsc::Receiver<()>) {
        let (tx, rx) = mpsc::sync_channel(1);
        let owner = Arc::new(tx);
        self.workers.retain(|worker| worker.strong_count() > 0);
        self.workers.push(Arc::downgrade(&owner));
        (owner, rx)
    }

    fn subscribe_rendezvous(&mut self) -> (Control, mpsc::Receiver<()>) {
        let (owner, rx) = self.subscribe();
        self.rendezvous.push(Arc::downgrade(&owner));
        (owner, rx)
    }
}

static POLICY: LazyLock<Mutex<Policy>> = LazyLock::new(Mutex::default);

fn update(change: impl FnOnce(&mut Policy, Instant)) -> bool {
    let mut state = POLICY.lock();
    let now = Instant::now();
    change(&mut state, now);
    let idle = state.idle(now);
    omni_mesh_runtime::set_idle_sampling(idle);
    idle
}

/// Report process visibility. Network reads and per-message backoff are unaffected.
pub fn set_background(hidden: bool) {
    update(|state, _| {
        if state.hidden && !hidden {
            state.wake();
        }
        state.hidden = hidden;
    });
}

pub(super) fn channel() -> (Control, mpsc::Receiver<()>) {
    POLICY.lock().subscribe()
}

pub(super) fn background() -> bool {
    POLICY.lock().hidden
}

pub(super) fn interval(normal: Duration, idle_seconds: u64) -> Duration {
    if update(|_, _| {}) {
        Duration::from_secs(idle_seconds)
    } else {
        normal
    }
}

pub(super) fn link_lost() {
    update(Policy::loss);
}

pub(super) fn pending() {
    update(Policy::backlog);
}

/// The channel of a rendezvous lane: woken as the others are, and by [`nudge_rendezvous`].
pub(super) fn rendezvous_channel() -> (Control, mpsc::Receiver<()>) {
    POLICY.lock().subscribe_rendezvous()
}

/// Something a rendezvous lane waits for has happened (a beacon, a move to another network): its wait
/// ends now. What it looks at is set before this. Only the lanes: the queue's tick asks for a read of
/// revocations itself and would wake itself round and round.
pub(super) fn nudge_rendezvous() {
    wake_all(&mut POLICY.lock().rendezvous);
}

pub(super) fn interactive() {
    update(|state, now| state.boost(now, false));
}

pub(super) struct Transfer;

pub(super) fn transfer() -> Transfer {
    update(|state, now| {
        if state.idle(now) {
            state.wake();
        }
        state.transfers += 1;
    });
    Transfer
}

impl Drop for Transfer {
    fn drop(&mut self) {
        update(|state, _| state.transfers -= 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_work_and_transfer_overlap() {
        let now = Instant::now();
        let mut state = Policy::default();
        assert!(!state.idle(now));
        state.hidden = true;
        assert!(state.idle(now));
        state.boost(now, false);
        assert!(!state.idle(now + ACTIVE / 2));
        state.transfers = 2;
        assert!(!state.idle(now + ACTIVE));
        state.transfers -= 1;
        assert!(!state.idle(now + ACTIVE));
        state.transfers -= 1;
        assert!(state.idle(now + ACTIVE));
    }

    #[test]
    fn offline_backlog_cannot_keep_workers_fast_forever() {
        let mut state = Policy {
            hidden: true,
            ..Default::default()
        };
        let now = Instant::now();
        state.backlog(now);
        assert!(!state.idle(now));
        state.backlog(now + ACTIVE);
        assert!(state.idle(now + ACTIVE));
        state.backlog(now + RETRY_PERIOD);
        assert!(!state.idle(now + RETRY_PERIOD));
    }

    #[test]
    fn a_nudge_ends_the_wait_of_the_rendezvous_lanes_only() {
        let mut state = Policy::default();
        let (_queue, queue_rx) = state.subscribe();
        let (lane, lane_rx) = state.subscribe_rendezvous();
        wake_all(&mut state.rendezvous);
        assert_eq!(lane_rx.try_recv(), Ok(()));
        assert_eq!(queue_rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        state.wake();
        assert_eq!(lane_rx.try_recv(), Ok(()), "the lane is woken with the others too");
        assert_eq!(queue_rx.try_recv(), Ok(()));
        drop(lane);
        assert_eq!(lane_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        wake_all(&mut state.rendezvous);
        assert!(state.rendezvous.is_empty(), "a lane that ended is forgotten");
    }

    #[test]
    fn loss_interrupts_waits_coalesces_and_does_not_prevent_shutdown() {
        let mut state = Policy {
            hidden: true,
            ..Default::default()
        };
        let (owner, rx) = state.subscribe();
        let now = Instant::now();
        state.loss(now);
        assert_eq!(rx.try_recv(), Ok(()));
        state.loss(now + FLAP_FLOOR / 2);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Empty));
        state.loss(now + FLAP_FLOOR);
        state.loss(now + FLAP_FLOOR * 2);
        assert_eq!(rx.try_recv(), Ok(()));
        drop(owner);
        assert_eq!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    }
}
