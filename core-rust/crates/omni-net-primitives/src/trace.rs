//! The `OMNI_TRACE_FILE` diagnostic sink, in one place.
//!
//! This sink had grown two independent implementations — `omni-app/trace_log.rs` and
//! `omni-network/tcp_transport.rs::tcp_trace` — writing the same tab-separated format to the same
//! file from the same environment variable. A third was about to appear in `omni-transport`, which
//! is what prompted collapsing them here instead. `omni-net-primitives` is the lowest crate both
//! networking layers already depend on.
//!
//! Off unless `OMNI_TRACE_FILE` is set at process start or the host turns it on
//! ([`set_trace_file`], the shell's «Журнал для разработчика» switch): while off every call is an
//! early return on one atomic load, no allocation and no I/O. Errors are swallowed by design — a
//! diagnostic affordance must never take down a hot path, and a misconfigured path simply produces
//! no output.
//!
//! The file is capped: past [`TRACE_FILE_MAX_BYTES`] it is renamed to `<name>.1` (replacing the
//! previous one) and a new file starts, so a user who forgets the switch on loses at most two caps
//! of disk, not the disk.
//!
//! Format, one event per line: `<unix_ms>\t<category>\t<message>` — tabs so grep/awk/spreadsheet
//! import are unambiguous.
//!
//! THE CALLER NEVER WAITS FOR THE DISK. A line is formatted on the caller's thread and handed to a
//! bounded queue; one writer thread owns the open file, writes what has queued up in one write,
//! and rotates. The way async loggers do it (spdlog's async logger: a bounded queue and a worker);
//! of their overflow policies we take «drop the new line and count it», never «block the caller».
//! Before, every line opened, appended and closed the file on the caller's thread — the media
//! encoder, the congestion controller, QUIC. Live 2026-12-10 a disk-wide search on the same drive
//! held those opens for seconds, and the whole process went silent with them: a call's picture
//! stopped for 4.3 s, three times in three minutes. Lost lines are reported in the file itself
//! (`trace/dropped`).
//!
//! What is still queued is lost if the process dies hard (a crash, a kill): at most what the writer
//! had not reached, normally well under a second of lines. A clean shutdown calls [`flush_trace`].

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

/// A trace file past this size is rotated (see the module note).
pub const TRACE_FILE_MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Lines waiting for the writer, in bytes, before new ones are dropped. About ten seconds of the
/// busiest trace seen (a call with per-frame lines); a writer that far behind is stuck on the disk.
const QUEUE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// What the writer is asked to do, in order.
enum Item {
    /// A formatted line, `\n` included.
    Line(String),
    /// Write to this file from now on, or to none.
    Target(Option<PathBuf>),
    /// Everything before this is written: tell the one waiting.
    Flush(Arc<(Mutex<bool>, Condvar)>),
}

#[derive(Default)]
struct Pending {
    items: VecDeque<Item>,
    line_bytes: usize,
    dropped: u64,
}

/// The queue between the tracing threads and the writer. Its lock is held only to push or take a
/// batch, never across I/O.
struct Queue {
    pending: Mutex<Pending>,
    ready: Condvar,
    max_bytes: usize,
}

impl Queue {
    fn new(max_bytes: usize) -> Self {
        Self { pending: Mutex::new(Pending::default()), ready: Condvar::new(), max_bytes }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Queue a line, or drop and count it when the queue is full. Never waits for the writer.
    fn push_line(&self, line: String) {
        let mut pending = self.lock();
        if pending.line_bytes + line.len() > self.max_bytes {
            pending.dropped += 1;
            // Wake the writer even so: a lone line larger than the bound must still get its
            // `trace/dropped` note written.
            drop(pending);
            self.ready.notify_one();
            return;
        }
        pending.line_bytes += line.len();
        pending.items.push_back(Item::Line(line));
        drop(pending);
        self.ready.notify_one();
    }

    /// Queue a control item; these are never dropped (one per switch or flush, not per line).
    fn push_control(&self, item: Item) {
        self.lock().items.push_back(item);
        self.ready.notify_one();
    }

    /// Wait for work, then take all of it and the drop count since the last take.
    fn take(&self) -> (VecDeque<Item>, u64) {
        let mut pending = self.lock();
        while pending.items.is_empty() && pending.dropped == 0 {
            pending = self.ready.wait(pending).unwrap_or_else(|poison| poison.into_inner());
        }
        pending.line_bytes = 0;
        (std::mem::take(&mut pending.items), std::mem::take(&mut pending.dropped))
    }
}

/// The writer's side: the open file, its size, and the rotation.
struct Writer {
    path: Option<PathBuf>,
    file: Option<std::fs::File>,
    size: u64,
    cap: u64,
}

impl Writer {
    fn new(cap: u64) -> Self {
        Self { path: None, file: None, size: 0, cap }
    }

    fn set_target(&mut self, path: Option<PathBuf>) {
        self.file = None;
        self.path = path;
    }

    /// Append `bytes` (whole lines) in one write, rotating first when the file reached the cap.
    fn write(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let Some(path) = self.path.clone() else {
            return;
        };
        // Opened once and kept — but a file deleted or renamed meanwhile (a cleanup, a test that
        // clears the trace between passes) would keep taking our writes into nothing: open anew.
        if self.file.is_none() || !path.exists() {
            self.open(&path);
        }
        if self.size >= self.cap {
            self.file = None;
            let mut rotated = path.as_os_str().to_owned();
            rotated.push(".1");
            let _ = std::fs::rename(&path, PathBuf::from(rotated));
            self.open(&path);
        }
        if let Some(file) = self.file.as_mut() {
            if file.write_all(bytes).is_ok() {
                self.size += bytes.len() as u64;
            } else {
                // A file that stopped taking writes (deleted folder, full disk): reopen next time.
                self.file = None;
            }
        }
    }

    fn open(&mut self, path: &Path) {
        self.file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
        self.size = self.file.as_ref().and_then(|file| file.metadata().ok()).map_or(0, |meta| meta.len());
    }

    /// One batch from the queue: lines in order, switches and flushes where they were asked.
    /// The `trace/dropped` note goes first: the lines it stands for were traced before this batch,
    /// and a flush in this batch then covers it.
    fn run_batch(&mut self, items: VecDeque<Item>, dropped: u64, unix_ms: i64) {
        let mut lines = String::new();
        if dropped > 0 {
            lines.push_str(&format_event(unix_ms, "trace/dropped", &format!("n={dropped} queue_full")));
        }
        for item in items {
            match item {
                Item::Line(line) => lines.push_str(&line),
                Item::Target(path) => {
                    self.write(lines.as_bytes());
                    lines.clear();
                    self.set_target(path);
                }
                Item::Flush(done) => {
                    self.write(lines.as_bytes());
                    lines.clear();
                    let (flag, signal) = &*done;
                    *flag.lock().unwrap_or_else(|poison| poison.into_inner()) = true;
                    signal.notify_all();
                }
            }
        }
        self.write(lines.as_bytes());
    }
}

/// Whether the writer thread runs. Without it the sink stays off whatever the switch says: a queue
/// nobody empties would only fill and drop.
static WRITER_RUNNING: AtomicBool = AtomicBool::new(false);

/// Whether the sink is on, mirrored in one atomic so the off path is one load.
fn sink_on() -> &'static AtomicBool {
    static ON: OnceLock<AtomicBool> = OnceLock::new();
    ON.get_or_init(|| AtomicBool::new(env_trace_file().is_some()))
}

fn env_trace_file() -> Option<PathBuf> {
    std::env::var("OMNI_TRACE_FILE").ok().filter(|raw| !raw.trim().is_empty()).map(PathBuf::from)
}

/// The file the trace goes to now, as last set (the writer follows it in queue order).
fn current_path() -> &'static Mutex<Option<PathBuf>> {
    static PATH: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    PATH.get_or_init(|| Mutex::new(env_trace_file()))
}

/// The process's queue, its writer thread started with it and seeded from `OMNI_TRACE_FILE`. The
/// thread lives as long as the process, like the sink: it only waits on the queue when idle.
fn queue() -> &'static Queue {
    static QUEUE: OnceLock<&'static Queue> = OnceLock::new();
    QUEUE.get_or_init(|| {
        let queue: &'static Queue = Box::leak(Box::new(Queue::new(QUEUE_MAX_BYTES)));
        queue.push_control(Item::Target(env_trace_file()));
        let spawned = std::thread::Builder::new().name("omni-trace-writer".into()).spawn(move || {
            let mut writer = Writer::new(TRACE_FILE_MAX_BYTES);
            loop {
                let (items, dropped) = queue.take();
                // A panic in one batch (an I/O path the std panics on) loses that batch, not the
                // writer: the thread goes on with the next one. Flush waiters in the lost batch
                // time out.
                let batch = std::panic::AssertUnwindSafe(|| writer.run_batch(items, dropped, now_unix_ms()));
                if std::panic::catch_unwind(batch).is_err() {
                    writer.set_target(writer.path.clone());
                }
            }
        });
        WRITER_RUNNING.store(spawned.is_ok(), Ordering::Relaxed);
        queue
    })
}

fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Whether the sink is active. Lets a caller skip building an expensive message, or skip spawning a
/// monitor task altogether, when nobody is listening. A monitor skipped this way stays skipped for
/// its connection when the sink is turned on later.
pub fn trace_enabled() -> bool {
    sink_on().load(Ordering::Relaxed) && writer_running()
}

/// Starts the writer with the first question, so a sink seeded from `OMNI_TRACE_FILE` has one.
fn writer_running() -> bool {
    let _ = queue();
    WRITER_RUNNING.load(Ordering::Relaxed)
}

/// Write the trace to `path` from now on, or stop (`None`). Lines traced before the call still go
/// to the file they were traced for; the next line goes to the new one. Does not wait for the disk.
pub fn set_trace_file(path: Option<PathBuf>) {
    let on = path.is_some();
    let mut current = current_path().lock().unwrap_or_else(|poison| poison.into_inner());
    *current = path.clone();
    // Under the same lock, so two switches reach the writer in the order they were made.
    queue().push_control(Item::Target(path));
    sink_on().store(on, Ordering::Relaxed);
}

/// The file the trace goes to now, if any.
pub fn trace_file() -> Option<PathBuf> {
    current_path().lock().unwrap_or_else(|poison| poison.into_inner()).clone()
}

/// Append one diagnostic line. No-op when the sink is off. Never waits for the disk: a full queue
/// drops the line (counted, see the module note).
pub fn trace_line(category: &str, message: &str) {
    if !trace_enabled() {
        return;
    }
    queue().push_line(format_event(now_unix_ms(), category, message));
}

/// Wait until every line traced before this call is in the file, or `timeout` passes. For a clean
/// shutdown and for tests that read the file back. Returns whether it got there in time.
pub fn flush_trace(timeout: Duration) -> bool {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    queue().push_control(Item::Flush(done.clone()));
    let (flag, signal) = &*done;
    let flag = flag.lock().unwrap_or_else(|poison| poison.into_inner());
    let (flag, _) = signal
        .wait_timeout_while(flag, timeout, |written| !*written)
        .unwrap_or_else(|poison| poison.into_inner());
    *flag
}

/// `<unix_ms>\t<category>\t<message>\n`, and nothing a reader would split on inside a field: a tab
/// or a line break there becomes a space. The shell's lines had this done for them at the FFI; the
/// core's did not, and `rendezvous/stats` carried a tab between couriers — every one of the 14
/// malformed lines in ~24,000 of the November live traces (2026-11-30). The whole line is formatted
/// first and written whole: `write!` piece by piece once let two threads interleave the pieces
/// (`17910146654371791014665437\t\tdial/racequic/conn-open…`, live 2026-10-03).
fn format_event(unix_ms: i64, category: &str, message: &str) -> String {
    format!("{unix_ms}\t{}\t{}\n", one_field(category), one_field(message))
}

fn one_field(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(['\t', '\r', '\n']) {
        text.replace(['\t', '\r', '\n'], " ").into()
    } else {
        text.into()
    }
}

/// Append an already formatted `line` to `path` in ONE write, so a concurrent writer can't land in
/// the middle of it. For the `OMNI_NET_TRACE` file sink in `omni-network` (a relay's own
/// diagnostics, off the call path); the `OMNI_TRACE_FILE` sink goes through the writer thread.
pub fn append_whole_line(path: &Path, line: &str) {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    let _ = file.write_all(line.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<unix_ms>\t<category>\t<message>` and nothing else — what every reader of the trace splits on.
    fn well_formed(line: &str) -> bool {
        let mut fields = line.splitn(3, '\t');
        let (Some(ms), Some(category), Some(message)) = (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        ms.len() == 13
            && ms.bytes().all(|b| b.is_ascii_digit())
            && !category.is_empty()
            && !message.contains('\t')
    }

    /// The process sink is one per process: tests that switch it take turns.
    fn process_sink_turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omni-trace-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The settings switch on the process sink: on writes, off stops at once — and a line traced
    /// before the switch still lands in its file, though the writer gets to it after the switch.
    #[test]
    fn the_sink_turns_on_and_off_at_runtime() {
        let _turn = process_sink_turn();
        let dir = test_dir("switch");
        let first = dir.join("first.log");
        let second = dir.join("second.log");

        set_trace_file(Some(first.clone()));
        assert!(trace_enabled());
        trace_line("test/switch", "into first");
        set_trace_file(Some(second.clone()));
        trace_line("test/switch", "into second");
        set_trace_file(None);
        assert!(!trace_enabled());
        trace_line("test/switch", "while off");
        assert!(flush_trace(Duration::from_secs(5)), "the writer flushed in time");

        let first = std::fs::read_to_string(&first).unwrap();
        let second = std::fs::read_to_string(&second).unwrap();
        assert!(first.contains("into first") && !first.contains("into second"), "{first}");
        assert!(second.contains("into second") && !second.contains("while off"), "{second}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Many threads tracing at once: every line arrives whole, none lost, none glued.
    #[test]
    fn lines_traced_from_many_threads_at_once_stay_whole() {
        // The checker first: the line the live trace actually produced must be rejected, or the
        // positive half below would prove nothing.
        assert!(!well_formed(
            "17910146654371791014665437\t\tdial/racequic/conn-open\t\tdir=out remote=x"
        ));
        assert!(well_formed("1791014661802\tdial/race\twon=1.2.3.4:5 started=1 of 8"));

        let dir = test_dir("threads");
        let path = dir.join("trace.log");
        let queue = Queue::new(QUEUE_MAX_BYTES);
        let mut writer = Writer::new(TRACE_FILE_MAX_BYTES);
        writer.set_target(Some(path.clone()));
        const THREADS: usize = 8;
        const LINES: usize = 400;
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let queue = &queue;
            let done = &done;
            let drain = scope.spawn(move || {
                loop {
                    let finished = done.load(Ordering::Acquire);
                    let items = std::mem::take(&mut queue.lock().items);
                    writer.run_batch(items, 0, 1_791_014_661_802);
                    if finished {
                        break;
                    }
                    std::thread::yield_now();
                }
            });
            let tracers: Vec<_> = (0..THREADS)
                .map(|thread| {
                    scope.spawn(move || {
                        let category = format!("cat/{thread}");
                        for n in 0..LINES {
                            let message = format!("t{thread} n{n} {}", "x".repeat(120));
                            queue.push_line(format_event(1_791_014_661_802, &category, &message));
                        }
                    })
                })
                .collect();
            for tracer in tracers {
                tracer.join().unwrap();
            }
            done.store(true, Ordering::Release);
            drain.join().unwrap();
        });
        let written = std::fs::read_to_string(&path).expect("the trace is written");
        let _ = std::fs::remove_dir_all(&dir);
        let lines: Vec<&str> = written.lines().collect();
        let broken: Vec<&&str> = lines.iter().filter(|line| !well_formed(line)).take(3).collect();
        assert!(broken.is_empty(), "interleaved lines: {broken:?}");
        assert_eq!(lines.len(), THREADS * LINES, "a line was lost or two were glued");
    }

    /// A tab or a line break inside a field (a courier list, an exception text) never splits the
    /// record or shifts its columns.
    #[test]
    fn a_tab_or_line_break_inside_a_field_stays_inside_one_record() {
        let line = format_event(1_791_014_661_802, "rendezvous/stats", "up=5\tntfy pub=0\r\n  nostr pub=1");
        assert!(well_formed(line.trim_end_matches('\n')), "{line:?}");
        assert_eq!(line, "1791014661802\trendezvous/stats\tup=5 ntfy pub=0    nostr pub=1\n");
        // The checker rejects the line as it was written before.
        assert!(!well_formed("1791014661802\trendezvous/stats\tup=5\tntfy pub=0"));
    }

    /// Past the cap the full file moves aside to `.1` and a fresh one starts; what lies aside is
    /// always a full file (the case a racing rotation once got wrong, 2026-11-30: a 129-byte `.1`).
    #[test]
    fn a_full_file_moves_aside_whole_and_a_fresh_one_starts() {
        let dir = test_dir("rotate");
        let path = dir.join("trace.log");
        let aside = dir.join("trace.log.1");
        const CAP: u64 = 64 * 1024;
        let mut writer = Writer::new(CAP);
        writer.set_target(Some(path.clone()));
        let mut rotated = false;
        for n in 0..3_000 {
            let line = format_event(1_791_014_661_802, "cat/rotate", &format!("n{n} {}", "x".repeat(100)));
            writer.run_batch(VecDeque::from([Item::Line(line)]), 0, 1_791_014_661_802);
            if let Ok(meta) = std::fs::metadata(&aside) {
                rotated = true;
                assert!(meta.len() >= CAP, "a {}-byte file moved aside (cap {CAP})", meta.len());
            }
        }
        let current = std::fs::metadata(&path).unwrap().len();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(rotated, "the file never rotated, so nothing was tested");
        assert!(current < CAP + 512, "the live file stays under the cap: {current}");
    }

    /// A writer stuck on the disk never holds up a tracing thread: lines past the queue's bound
    /// are dropped and counted, and the count reaches the file once the writer gets through.
    #[test]
    fn a_stuck_writer_never_blocks_a_caller_and_dropped_lines_are_reported() {
        let queue = Queue::new(4 * 1024);
        // Nobody drains: the writer is "stuck". Each push must still return at once.
        let started = std::time::Instant::now();
        for n in 0..10_000 {
            queue.push_line(format_event(1_791_014_661_802, "cat/stuck", &format!("n{n} {}", "x".repeat(60))));
        }
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(1), "10 000 traces took {elapsed:?} with the writer stuck");

        let (items, dropped) = {
            let mut pending = queue.lock();
            pending.line_bytes = 0;
            (std::mem::take(&mut pending.items), std::mem::take(&mut pending.dropped))
        };
        let kept = items.len() as u64;
        assert!(kept > 0 && dropped > 0 && kept + dropped == 10_000, "kept {kept}, dropped {dropped}");

        let dir = test_dir("stuck");
        let path = dir.join("trace.log");
        let mut writer = Writer::new(TRACE_FILE_MAX_BYTES);
        writer.set_target(Some(path.clone()));
        writer.run_batch(items, dropped, 1_791_014_661_803);
        let written = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let first = written.lines().next().unwrap();
        assert_eq!(first, format!("1791014661803\ttrace/dropped\tn={dropped} queue_full"));
        assert_eq!(written.lines().count() as u64, kept + 1);
    }

    /// A file deleted under the writer (a cleanup, a test clearing it between passes) is opened
    /// anew: the next lines land in a file that exists, not in the deleted one.
    #[test]
    fn a_trace_file_deleted_meanwhile_is_opened_anew() {
        let dir = test_dir("deleted");
        let path = dir.join("trace.log");
        let mut writer = Writer::new(TRACE_FILE_MAX_BYTES);
        writer.set_target(Some(path.clone()));
        writer.run_batch(VecDeque::from([Item::Line(format_event(1_791_014_661_802, "cat/del", "before"))]), 0, 0);
        std::fs::remove_file(&path).unwrap();
        writer.run_batch(VecDeque::from([Item::Line(format_event(1_791_014_661_802, "cat/del", "after"))]), 0, 0);
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains("after") && !written.contains("before"), "{written:?}");
    }

    /// Through the process sink: `trace_line` returns without the disk, and a flush brings the
    /// line into the file.
    #[test]
    fn a_traced_line_reaches_the_file_after_a_flush() {
        let _turn = process_sink_turn();
        let dir = test_dir("global");
        let path = dir.join("trace.log");
        set_trace_file(Some(path.clone()));
        trace_line("test/global", "through the writer thread");
        assert!(flush_trace(Duration::from_secs(5)));
        set_trace_file(None);
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains("through the writer thread"), "{written:?}");
    }

    /// A flush waits for the lines before it and no longer, and says so.
    #[test]
    fn a_flush_answers_once_the_lines_before_it_are_written() {
        let dir = test_dir("flush");
        let path = dir.join("trace.log");
        let mut writer = Writer::new(TRACE_FILE_MAX_BYTES);
        writer.set_target(Some(path.clone()));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let items = VecDeque::from([
            Item::Line(format_event(1_791_014_661_802, "cat/flush", "before")),
            Item::Flush(done.clone()),
        ]);
        writer.run_batch(items, 0, 1_791_014_661_802);
        assert!(*done.0.lock().unwrap(), "the flush was answered");
        let written = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(written.contains("before"), "{written}");
    }
}
