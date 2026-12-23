//! What the mesh's own frames cost, by kind: a minute of an idle link names what keeps it busy.
//!
//! `quic/stats` says how much went over a connection, not what it was. A phone warmed by the same held
//! frames sent every 20 seconds was found only by reading the traces of both ends
//! (docs/bugs/refused-held-frames-came-every-20-seconds.md); this names the kind at once.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const REPORT_EVERY: Duration = Duration::from_secs(60);

/// Frames and bytes by kind byte, one direction.
struct Tally([[AtomicU64; 2]; 256]);

impl Tally {
    const fn new() -> Self {
        Self([const { [const { AtomicU64::new(0) }; 2] }; 256])
    }

    fn note(&self, frame: &[u8]) {
        if let Some(kind) = frame.first() {
            let [count, bytes] = &self.0[usize::from(*kind)];
            count.fetch_add(1, Ordering::Relaxed);
            bytes.fetch_add(frame.len() as u64, Ordering::Relaxed);
        }
    }

    /// `kind=frames/bytes`, the heaviest first; starts over.
    fn take(&self) -> String {
        let mut rows: Vec<(u64, u64, usize)> = self
            .0
            .iter()
            .enumerate()
            .map(|(kind, [count, bytes])| (bytes.swap(0, Ordering::Relaxed), count.swap(0, Ordering::Relaxed), kind))
            .filter(|(_, count, _)| *count > 0)
            .collect();
        rows.sort_unstable_by(|a, b| b.cmp(a));
        rows.iter()
            .map(|(bytes, count, kind)| {
                let name = crate::protocol::FrameKind::from_tag(*kind as u8).map_or_else(|| format!("{kind:#04x}"), |kind| format!("{kind:?}"));
                format!("{name}={count}/{bytes}B")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

static OUT: Tally = Tally::new();
static IN: Tally = Tally::new();
static LAST_REPORT: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn note_sent(frame: &[u8]) {
    OUT.note(frame);
}

pub(crate) fn note_received(frame: &[u8]) {
    IN.note(frame);
}

/// One `net/frames` line a minute; called on every reconcile round.
pub(crate) fn report_if_due() {
    if !crate::tcp_trace::trace_enabled() {
        return;
    }
    let Ok(mut last) = LAST_REPORT.lock() else {
        return;
    };
    let now = Instant::now();
    match *last {
        Some(at) if now.duration_since(at) < REPORT_EVERY => return,
        Some(at) => crate::tcp_trace::tcp_trace(
            "net/frames",
            &format!("over {}s out: {} | in: {}", now.duration_since(at).as_secs(), OUT.take(), IN.take()),
        ),
        None => {}
    }
    *last = Some(now);
}
