//! ntfy subscriptions held between [`watch`](omni_rendezvous::RendezvousChannel::watch) calls.
//!
//! The core renews its watch every minute. A connection per call was a TLS handshake a minute for as long
//! as the app ran, on a phone's radio too, and a beacon published between two calls was not heard. One
//! connection now serves the calls for the same topics, as a Nostr relay's does (`nostr_link.rs`).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Read};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use omni_rendezvous::ChannelError;

use crate::{ntfy_message_blob, NTFY_MAX_BODY};

#[derive(Clone, Copy)]
pub(crate) struct Timings {
    /// Silence this long → the connection is dead: ntfy writes a `keepalive` line every ~45 s.
    pub(crate) silence: Duration,
    /// A subscription nobody has waited on for this long is closed (seen at its next line): its topics are
    /// no longer watched. Longer than the core's pause after a failed watch (30 s).
    pub(crate) unwanted_after: Duration,
}

pub(crate) const TIMINGS: Timings =
    Timings { silence: Duration::from_secs(75), unwanted_after: Duration::from_secs(40) };

/// Opened again after a drop, a subscription asks for what came from this long before it.
const SINCE_OVERLAP_SECS: u64 = 60;
/// Arrivals kept for the next call at most; the oldest go first.
const MAX_KEPT: usize = 64;

pub(crate) type Connect = dyn Fn(&str, Duration) -> Result<Box<dyn Read + Send + Sync>, ChannelError> + Send + Sync;

pub(crate) struct NtfyWatches {
    held: Mutex<HashMap<String, Arc<Subscription>>>,
    timings: Timings,
}

struct Subscription {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    arrived: VecDeque<Vec<u8>>,
    /// The connection is gone; `Some` inside when it could not be opened at all.
    ended: Option<Option<ChannelError>>,
    /// When a line last came, over this connection or the ones before it, unix seconds. `None`: never.
    heard_at: Option<u64>,
    waiting: usize,
    wanted_at: Instant,
    /// Counts `release` calls: a wait that began before one ends with nothing taken.
    releases: u64,
}

impl Subscription {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl NtfyWatches {
    pub(crate) fn new(timings: Timings) -> Self {
        Self { held: Mutex::new(HashMap::new()), timings }
    }

    /// What arrives on `topics` (comma-joined, in a fixed order) within `wait`, or arrived since the last
    /// call. `connect` opens `<topics>/json<query>` with the given read timeout.
    pub(crate) fn watch(&self, topics: &str, wait: Duration, connect: &Arc<Connect>) -> Result<Vec<Vec<u8>>, ChannelError> {
        let deadline = Instant::now() + wait;
        let mut opened_again = false;
        loop {
            let subscription = self.held_or_opened(topics, connect)?;
            let mut state = subscription.lock();
            state.waiting += 1;
            let releases = state.releases;
            while state.arrived.is_empty() && state.ended.is_none() && state.releases == releases {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                state = subscription.changed.wait_timeout(state, left).unwrap_or_else(|poison| poison.into_inner()).0;
            }
            state.waiting -= 1;
            state.wanted_at = Instant::now();
            if state.releases != releases {
                return Ok(Vec::new());
            }
            if !state.arrived.is_empty() {
                return Ok(state.arrived.drain(..).collect());
            }
            match &state.ended {
                Some(Some(error)) => return Err(error.clone()),
                // Dropped: one more connection within this wait. A broker that drops that one too is left
                // to the caller's pause.
                Some(None) if !opened_again && Instant::now() < deadline => opened_again = true,
                _ => return Ok(Vec::new()),
            }
        }
    }

    /// End the calls waiting on `topics` with nothing taken.
    pub(crate) fn release(&self, topics: &str) {
        if let Some(subscription) = self.lock().get(topics) {
            subscription.lock().releases += 1;
            subscription.changed.notify_all();
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<Subscription>>> {
        self.held.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn held_or_opened(&self, topics: &str, connect: &Arc<Connect>) -> Result<Arc<Subscription>, ChannelError> {
        let mut held = self.lock();
        let mut heard_at = None;
        if let Some(subscription) = held.get(topics) {
            let state = subscription.lock();
            // What arrived before the drop is handed over first.
            if state.ended.is_none() || !state.arrived.is_empty() {
                drop(state);
                return Ok(Arc::clone(subscription));
            }
            heard_at = state.heard_at;
        }
        // One that ended is kept while its caller may come back: it knows since when to ask.
        held.retain(|_, subscription| {
            let state = subscription.lock();
            state.ended.is_none() || state.wanted_at.elapsed() < self.timings.unwanted_after
        });
        let subscription = Arc::new(Subscription {
            state: Mutex::new(State {
                arrived: VecDeque::new(),
                ended: None,
                heard_at,
                waiting: 0,
                wanted_at: Instant::now(),
                releases: 0,
            }),
            changed: Condvar::new(),
        });
        // No `since` on a first opening: new messages only, the periodic look reads what is older.
        let path = match heard_at {
            Some(heard_at) => format!("{topics}/json?since={}", heard_at.saturating_sub(SINCE_OVERLAP_SECS)),
            None => format!("{topics}/json"),
        };
        let (reader, connect, timings) = (Arc::clone(&subscription), Arc::clone(connect), self.timings);
        std::thread::Builder::new()
            .name("omni-ntfy-watch".to_string())
            .spawn(move || {
                let ended = read_until_ended(&reader, connect.as_ref(), &path, timings).err();
                reader.lock().ended = Some(ended);
                reader.changed.notify_all();
            })
            .map_err(|error| ChannelError(format!("ntfy watch: {error}")))?;
        held.insert(topics.to_string(), Arc::clone(&subscription));
        Ok(subscription)
    }
}

impl Drop for NtfyWatches {
    fn drop(&mut self) {
        // The readers see it at their next line.
        for subscription in self.lock().values() {
            subscription.lock().wanted_at = Instant::now() - self.timings.unwanted_after;
        }
    }
}

/// `Err` only when the subscription could not be opened.
fn read_until_ended(subscription: &Subscription, connect: &Connect, path: &str, timings: Timings) -> Result<(), ChannelError> {
    // Bounded as a whole (V-12): a day of keepalives fits, then the connection is opened anew.
    let body = connect(path, timings.silence)?.take(NTFY_MAX_BODY as u64);
    for line in std::io::BufReader::new(body).lines() {
        let Ok(line) = line else { break };
        let mut state = subscription.lock();
        state.heard_at = Some(unix_now());
        if let Some(blob) = ntfy_message_blob(&line) {
            if state.arrived.len() >= MAX_KEPT {
                state.arrived.pop_front();
            }
            state.arrived.push_back(blob);
            subscription.changed.notify_all();
        }
        if state.waiting == 0 && state.wanted_at.elapsed() >= timings.unwanted_after {
            break;
        }
    }
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NtfyChannel;
    use omni_rendezvous::{RendezvousChannel, Topic};
    use std::io::{BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    fn topic(n: u8) -> Topic {
        Topic::from_hex(&format!("{n:02x}").repeat(32)).unwrap()
    }

    fn broker() -> (TcpListener, NtfyChannel) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let channel = NtfyChannel::with_base(format!("http://{}", listener.local_addr().unwrap()));
        (listener, channel)
    }

    /// Takes one subscription: its request line and the open stream.
    fn accept(listener: &TcpListener) -> (String, TcpStream) {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        reader.read_line(&mut request).unwrap();
        let mut header = String::new();
        while reader.read_line(&mut header).unwrap() > 2 {
            header.clear();
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"event\":\"open\"}\n").unwrap();
        (request, stream)
    }

    fn publish(stream: &mut TcpStream, hex: &str) {
        stream.write_all(format!("{{\"event\":\"message\",\"message\":\"{hex}\"}}\n").as_bytes()).unwrap();
    }

    /// The minute's renewal opens no connection, and what is published between two calls waits for the
    /// second. Other topics are another subscription.
    #[test]
    fn calls_for_the_same_topics_share_one_connection_and_miss_nothing_between_them() {
        let (listener, channel) = broker();
        std::thread::scope(|scope| {
            let first = scope.spawn(|| channel.watch(&[topic(1), topic(2)], Duration::from_secs(10)));
            let (request, mut stream) = accept(&listener);
            assert!(!request.contains("since"), "new messages only: {request}");
            publish(&mut stream, "aa");
            assert_eq!(first.join().unwrap().unwrap(), vec![vec![0xAA]]);

            publish(&mut stream, "bb");
            std::thread::sleep(Duration::from_millis(200));
            // The same topics in another order.
            assert_eq!(channel.watch(&[topic(2), topic(1)], Duration::from_secs(10)).unwrap(), vec![vec![0xBB]]);
            assert!(channel.watch(&[topic(1), topic(2)], Duration::from_millis(100)).unwrap().is_empty());
            listener.set_nonblocking(true).unwrap();
            assert!(listener.accept().is_err(), "no second connection");
            listener.set_nonblocking(false).unwrap();

            let other = scope.spawn(|| channel.watch(&[topic(3)], Duration::from_secs(10)));
            let (_, mut stream) = accept(&listener);
            publish(&mut stream, "cc");
            assert_eq!(other.join().unwrap().unwrap(), vec![vec![0xCC]]);
        });
    }

    /// A dropped connection is opened again within the same wait, asking from before the drop. One the
    /// broker drops at once again ends the wait.
    #[test]
    fn a_dropped_subscription_is_opened_again_from_before_the_drop() {
        let (listener, channel) = broker();
        std::thread::scope(|scope| {
            let watch = scope.spawn(|| channel.watch(&[topic(1)], Duration::from_secs(10)));
            drop(accept(&listener));
            let (request, mut stream) = accept(&listener);
            assert!(request.contains("/json?since="), "{request}");
            publish(&mut stream, "aa");
            assert_eq!(watch.join().unwrap().unwrap(), vec![vec![0xAA]]);
            drop(stream);

            let started = Instant::now();
            let watch = scope.spawn(|| channel.watch(&[topic(9)], Duration::from_secs(10)));
            drop(accept(&listener));
            drop(accept(&listener));
            assert!(watch.join().unwrap().unwrap().is_empty());
            assert!(started.elapsed() < Duration::from_secs(5), "not round and round");
        });
    }

    /// The network is still away at the first try after a drop: the one that succeeds asks from before the
    /// drop all the same, even when other topics were opened meanwhile.
    #[test]
    fn a_failed_reopening_does_not_forget_since_when_to_ask() {
        let watches = NtfyWatches::new(TIMINGS);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let asked = Arc::clone(&paths);
        let connect: Arc<Connect> = Arc::new(move |path: &str, _| {
            let mut asked = asked.lock().unwrap();
            asked.push(path.to_string());
            match asked.len() {
                2 => Err(ChannelError("no network".to_string())),
                _ => Ok(Box::new(&b"{\"event\":\"open\"}\n"[..]) as _),
            }
        });
        let wait = Duration::from_secs(5);
        assert!(watches.watch("a", wait, &connect).is_err());
        assert!(watches.watch("b", wait, &connect).unwrap().is_empty());
        assert!(watches.watch("a", wait, &connect).unwrap().is_empty());
        let paths = paths.lock().unwrap();
        let of_a: Vec<_> = paths.iter().filter(|path| path.starts_with('a')).collect();
        assert_eq!(of_a[0], "a/json");
        assert!(of_a[1..].iter().all(|path| path.starts_with("a/json?since=")), "{paths:?}");
    }

    /// Another courier answered first: the wait ends with nothing taken, the next arrival is kept.
    #[test]
    fn a_released_wait_leaves_the_next_arrival_for_the_next_call() {
        let (listener, channel) = broker();
        std::thread::scope(|scope| {
            let watch = scope.spawn(|| channel.watch(&[topic(1)], Duration::from_secs(10)));
            let (_, mut stream) = accept(&listener);
            std::thread::sleep(Duration::from_millis(200));
            channel.release_watch(&[topic(1)]);
            assert!(watch.join().unwrap().unwrap().is_empty());
            publish(&mut stream, "aa");
            assert_eq!(channel.watch(&[topic(1)], Duration::from_secs(10)).unwrap(), vec![vec![0xAA]]);
        });
    }

    /// A refusal reaches the caller with its status: the helper tells a quota from a breakdown by it.
    #[test]
    fn a_refused_subscription_is_an_error() {
        let (listener, channel) = broker();
        std::thread::scope(|scope| {
            let watch = scope.spawn(|| channel.watch(&[topic(1)], Duration::from_secs(10)));
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            assert!(watch.join().unwrap().unwrap_err().is_quota_exhausted());
        });
    }

    /// Topics nobody watches any more do not hold their connection.
    #[test]
    fn a_subscription_nobody_waits_on_is_closed() {
        let watches = NtfyWatches::new(Timings { unwanted_after: Duration::from_millis(100), ..TIMINGS });
        let (listener, _) = broker();
        let address = listener.local_addr().unwrap();
        let connect: Arc<Connect> = Arc::new(move |_: &str, _| Ok(Box::new(TcpStream::connect(address).unwrap()) as _));
        assert!(watches.watch("a", Duration::from_millis(50), &connect).unwrap().is_empty());
        let (mut stream, _) = listener.accept().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        stream.write_all(b"{\"event\":\"keepalive\"}\n").unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(stream.read(&mut [0u8; 1]), Ok(0) | Err(_)), "closed");
        // The reader notes its end just after it lets the connection go.
        let subscription = Arc::clone(&watches.lock()["a"]);
        let state = subscription
            .changed
            .wait_timeout_while(subscription.lock(), Duration::from_secs(5), |state| state.ended.is_none())
            .unwrap()
            .0;
        assert!(state.ended.is_some());
    }
}
