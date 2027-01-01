//! The call's video sessions as the shell sees them: leases.
//!
//! The module's sessions are not thread-safe. Every call into one goes through its cell's gate (the
//! Windows shell's `Session.Gate`), so the shell's frame pushes and draws, the conductor's ABR tick
//! and its keyframe requests never meet inside a session. A lease is a counted reference to the
//! cell: the session is destroyed when the conductor has let it go AND the last lease is dropped,
//! never under a shell thread that is still inside it. A cell the conductor let go is "retired":
//! the lease still holds it alive but refuses new calls.
//!
//! A cell that a thread is stuck inside (a draw in the graphics driver) is "abandoned": never destroyed,
//! because destroying a codec under the thread that is inside it would crash the process.

use crate::engine::{
    invalid_frame, Bgra, BgraMut, DecodedFrame, EngineError, MediaEngine, Nv12, Nv12Mut, SessionId,
    Sink, I420,
};
use crate::link::Clock;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

thread_local! {
    /// How many conductor state locks this thread holds. No module call may run under one: the
    /// loops and the frame path need that lock, and some module calls wait for the core's inbound
    /// thread (a router set waits for the delivery in flight).
    static STATE_LOCK_DEPTH: Cell<u32> = const { Cell::new(0) };
    /// This thread may destroy a session inline: the conductor's own threads and a running stop.
    /// Any other thread (a shell's draw or push thread dropping the last lease) hands the destroy
    /// to a reaper thread instead.
    static INLINE_DESTROY: Cell<bool> = const { Cell::new(false) };
    /// How many conductor ops locks this thread holds. Nothing slow (a create, a destroy that
    /// joins a thread) may run under one.
    static OPS_LOCK_DEPTH: Cell<u32> = const { Cell::new(0) };
}

pub(crate) fn enter_ops_lock() {
    OPS_LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
}

pub(crate) fn leave_ops_lock() {
    OPS_LOCK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
}

/// Does this thread hold the conductor's ops lock right now? (Read by the test module.)
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn ops_lock_held() -> bool {
    OPS_LOCK_DEPTH.with(Cell::get) > 0
}

pub(crate) fn enter_state_lock() {
    STATE_LOCK_DEPTH.with(|depth| depth.set(depth.get() + 1));
}

pub(crate) fn leave_state_lock() {
    STATE_LOCK_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
}

/// Does this thread hold the conductor's state lock right now?
pub(crate) fn state_lock_held() -> bool {
    STATE_LOCK_DEPTH.with(Cell::get) > 0
}

pub(crate) fn assert_outside_state_lock(what: &str) {
    debug_assert!(
        !state_lock_held(),
        "{what} under the conductor's state lock"
    );
}

/// Mark the current thread as one of the conductor's (for its whole life).
pub(crate) fn mark_conductor_thread() {
    INLINE_DESTROY.with(|inline| inline.set(true));
}

/// While alive, sessions dropped on this thread are destroyed inline (a stop's ordered teardown).
pub(crate) struct InlineDestroy(bool);

impl InlineDestroy {
    pub(crate) fn enter() -> Self {
        Self(INLINE_DESTROY.with(|inline| inline.replace(true)))
    }
}

impl Drop for InlineDestroy {
    fn drop(&mut self) {
        INLINE_DESTROY.with(|inline| inline.set(self.0));
    }
}

/// Why a lease call did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeaseError {
    /// The conductor has let this session go (replaced or the call ended): take a new lease.
    Retired,
    /// This thread is already inside a call into this session (a call made from within
    /// `with_raw`): waiting for itself would never end.
    Reentered,
    Engine(EngineError),
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retired => write!(f, "the session was let go"),
            Self::Reentered => write!(f, "this thread is already inside a call into the session"),
            Self::Engine(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for LeaseError {}

impl From<EngineError> for LeaseError {
    fn from(error: EngineError) -> Self {
        Self::Engine(error)
    }
}

/// Which half a cell is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellRole {
    Sender,
    Receiver,
}

/// A mutex that knows its holder, whose waits end early when the caller gives up (std's cannot do
/// either).
struct Gate {
    holder: Mutex<Option<ThreadId>>,
    freed: Condvar,
    /// Threads waiting to enter (tests read it).
    waiting: AtomicUsize,
}

struct GateGuard<'a>(&'a Gate);

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        *self.0.holder.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.0.freed.notify_all();
    }
}

/// Why the gate was not entered.
enum GateRefused {
    /// The caller already holds it.
    Reentered,
    /// The caller gave up (the session was let go, the call is ending) or the time ran out.
    GaveUp,
}

/// How often a waiter looks at its give-up condition when nothing wakes it.
const GATE_POLL: Duration = Duration::from_millis(10);

impl Gate {
    fn new() -> Self {
        Self {
            holder: Mutex::new(None),
            freed: Condvar::new(),
            waiting: AtomicUsize::new(0),
        }
    }

    /// Enter, waiting while it is busy — but never for this thread itself, never past
    /// `deadline`, and not once `give_up` says so.
    fn enter(
        &self,
        deadline: Option<Instant>,
        give_up: &dyn Fn() -> bool,
    ) -> Result<GateGuard<'_>, GateRefused> {
        let current = std::thread::current().id();
        let mut holder = self.holder.lock().unwrap_or_else(PoisonError::into_inner);
        if *holder == Some(current) {
            return Err(GateRefused::Reentered);
        }
        self.waiting.fetch_add(1, Ordering::AcqRel);
        let entered = loop {
            if holder.is_none() {
                break true;
            }
            if give_up() {
                break false;
            }
            let mut slice = GATE_POLL;
            if let Some(deadline) = deadline {
                match deadline.checked_duration_since(Instant::now()) {
                    Some(left) if !left.is_zero() => slice = slice.min(left),
                    _ => break false,
                }
            }
            holder = self
                .freed
                .wait_timeout(holder, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        self.waiting.fetch_sub(1, Ordering::AcqRel);
        if !entered {
            return Err(GateRefused::GaveUp);
        }
        *holder = Some(current);
        Ok(GateGuard(self))
    }

    /// Wake the waiters so they look at their give-up condition now.
    fn wake(&self) {
        let _holder = self.holder.lock().unwrap_or_else(PoisonError::into_inner);
        self.freed.notify_all();
    }

    fn held_by_current_thread(&self) -> bool {
        *self.holder.lock().unwrap_or_else(PoisonError::into_inner)
            == Some(std::thread::current().id())
    }
}

/// One video session, owned by the conductor and by any leases on it.
pub(crate) struct SessionCell {
    engine: Arc<dyn MediaEngine>,
    clock: Arc<dyn Clock>,
    id: SessionId,
    role: CellRole,
    gate: Gate,
    retired: AtomicBool,
    abandoned: AtomicBool,
    /// Its packet sink was attached (and so must be detached before the destroy).
    sink_attached: AtomicBool,
    /// When a gated call into a receiver went in (0 = none in): the conductor gives up one that is stuck.
    call_started_at_ms: AtomicI64,
}

impl SessionCell {
    pub(crate) fn new(
        engine: Arc<dyn MediaEngine>,
        clock: Arc<dyn Clock>,
        id: SessionId,
        role: CellRole,
    ) -> Arc<Self> {
        Arc::new(Self {
            engine,
            clock,
            id,
            role,
            gate: Gate::new(),
            retired: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            sink_attached: AtomicBool::new(false),
            call_started_at_ms: AtomicI64::new(0),
        })
    }

    pub(crate) fn id(&self) -> SessionId {
        self.id
    }

    pub(crate) fn engine(&self) -> &dyn MediaEngine {
        self.engine.as_ref()
    }

    pub(crate) fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    pub(crate) fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    /// A call into the session, serialized with every other gated call. A receiver call is stamped
    /// for the conductor's watch over a stuck one.
    pub(crate) fn call<R>(
        &self,
        call: impl FnOnce(&dyn MediaEngine, SessionId) -> R,
    ) -> Result<R, LeaseError> {
        if self.is_retired() {
            return Err(LeaseError::Retired);
        }
        // A waiter gives up the moment the session is let go: the conductor marks it before it
        // waits for its own threads, so none of them can be stuck here behind a shell thread that
        // is itself inside the session and stopping the call.
        let _gate = match self.gate.enter(None, &|| self.is_retired()) {
            Ok(gate) => gate,
            Err(GateRefused::Reentered) => return Err(LeaseError::Reentered),
            Err(GateRefused::GaveUp) => return Err(LeaseError::Retired),
        };
        if self.is_retired() {
            return Err(LeaseError::Retired);
        }
        let stamped = self.role == CellRole::Receiver;
        if stamped {
            self.call_started_at_ms
                .store(self.clock.now_ms(), Ordering::Release);
        }
        let result = call(self.engine.as_ref(), self.id);
        if stamped {
            self.call_started_at_ms.store(0, Ordering::Release);
        }
        Ok(result)
    }

    /// When the call now inside this receiver went in (0 = none).
    pub(crate) fn call_started_at_ms(&self) -> i64 {
        self.call_started_at_ms.load(Ordering::Acquire)
    }

    /// Diagnostics, without the gate: the shell read its counters this way too. A call stuck
    /// in the gate must not stall the negotiation monitor that is about to give it up.
    pub(crate) fn diagnostics_json(&self) -> Option<String> {
        self.engine.session_diagnostics_json(self.id).ok()
    }

    /// Give the session up without destroying it: a thread is stuck inside its codec.
    pub(crate) fn abandon(&self) -> bool {
        self.retired.store(true, Ordering::Release);
        !self.abandoned.swap(true, Ordering::AcqRel)
    }

    /// Where its packets go. Not yet shared, so no gate is needed; a failure is the build's.
    pub(crate) fn attach_sink(&self, sink: Sink) -> Result<(), EngineError> {
        self.engine.session_set_packet_sink(self.id, Some(sink))?;
        self.sink_attached.store(true, Ordering::Release);
        Ok(())
    }

    /// Stop its packets going to the core. Called with the session idle (inside the gate or with
    /// no other reference). A session that would not let go of the sink is abandoned: destroying
    /// it is not worth the risk of a sink called on a target that is gone.
    fn detach_sink(&self) {
        if self.sink_attached.swap(false, Ordering::AcqRel)
            && self.engine.session_set_packet_sink(self.id, None).is_err()
        {
            self.abandon();
        }
    }

    /// No new calls from here on; callers waiting at the gate give up at once.
    pub(crate) fn mark_retired(&self) {
        self.retired.store(true, Ordering::Release);
        self.gate.wake();
    }

    /// The conductor lets the session go: no new calls, then wait up to `timeout` (or until
    /// `give_up`) for the call in flight to come out, and detach the packet sink. True when it
    /// did. False leaves the session to its last reference: a thread still inside holds one (a
    /// lease or the conductor's own), so the destroy can only come after it is out; the final
    /// destroy detaches the sink. Called from inside the session's own gate (a stop from within a
    /// draw), it cannot wait for itself and returns at once.
    pub(crate) fn retire(&self, timeout: Duration, give_up: &dyn Fn() -> bool) -> bool {
        self.mark_retired();
        if self.gate.held_by_current_thread() {
            return false;
        }
        match self.gate.enter(Some(Instant::now() + timeout), give_up) {
            Ok(_free) => {
                self.detach_sink();
                true
            }
            Err(_) => false,
        }
    }

    /// Threads waiting at the gate.
    #[cfg(test)]
    pub(crate) fn gate_waiters(&self) -> usize {
        self.gate.waiting.load(Ordering::Acquire)
    }

    fn finish(engine: &dyn MediaEngine, id: SessionId, sink_attached: bool) {
        if sink_attached && engine.session_set_packet_sink(id, None).is_err() {
            return;
        }
        engine.session_destroy(id);
    }
}

impl Drop for SessionCell {
    fn drop(&mut self) {
        if self.abandoned.load(Ordering::Acquire) {
            return;
        }
        assert_outside_state_lock("session destroy");
        let sink_attached = self.sink_attached.load(Ordering::Acquire);
        if INLINE_DESTROY.with(Cell::get) {
            Self::finish(self.engine.as_ref(), self.id, sink_attached);
            return;
        }
        // The last lease went on a shell thread: the destroy (an encoder or decoder teardown) is
        // not that thread's to wait for.
        let (engine, id) = (self.engine.clone(), self.id);
        let spawned = std::thread::Builder::new()
            .name("omni-call-media-reap".to_string())
            .spawn(move || Self::finish(engine.as_ref(), id, sink_attached));
        if spawned.is_err() {
            Self::finish(self.engine.as_ref(), self.id, sink_attached);
        }
    }
}

/// What the conductor tells the sender's frame path: the ABR target and the source's pacing.
pub(crate) struct SendControl {
    target_width: AtomicU32,
    target_height: AtomicU32,
    target_fps: AtomicU32,
    /// The source's declared rate (a camera's profile); 0 = event-driven (a screen).
    declared_source_fps: AtomicU32,
    /// A source is wanted from the shell right now (frames otherwise are dropped).
    source_wanted: AtomicBool,
    pacer: Mutex<FramePacer>,
    frames_sent: AtomicU64,
    /// Frames the pacer left out: a loss no other counter sees.
    frames_paced_out: AtomicU64,
}

impl SendControl {
    pub(crate) fn new() -> Self {
        Self {
            target_width: AtomicU32::new(0),
            target_height: AtomicU32::new(0),
            target_fps: AtomicU32::new(0),
            declared_source_fps: AtomicU32::new(0),
            source_wanted: AtomicBool::new(false),
            pacer: Mutex::new(FramePacer::default()),
            frames_sent: AtomicU64::new(0),
            frames_paced_out: AtomicU64::new(0),
        }
    }

    pub(crate) fn set_target(&self, width: u32, height: u32, fps: u32) {
        self.target_width.store(width, Ordering::Release);
        self.target_height.store(height, Ordering::Release);
        self.target_fps.store(fps, Ordering::Release);
    }

    pub(crate) fn set_source(&self, wanted: bool, declared_fps: u32) {
        self.source_wanted.store(wanted, Ordering::Release);
        self.declared_source_fps
            .store(declared_fps, Ordering::Release);
        *self.pacer.lock().unwrap_or_else(PoisonError::into_inner) = FramePacer::default();
    }

    pub(crate) fn frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Relaxed)
    }

    pub(crate) fn frames_paced_out(&self) -> u64 {
        self.frames_paced_out.load(Ordering::Relaxed)
    }
}

/// Which arriving frames go to the encoder. The rule follows the source (it moved here from the
/// shell's former `CallVideoFrameSelector`, docs/bugs/screen-share-was-never-throttled.md):
///
/// A CAMERA declares its rate and keeps its step: it is thinned by COUNT, wanted out of every
/// source frames. A deadline quantizes such a source down to a divisor of its rate (camera 30,
/// target 24: every second frame came 33 ms after the last, too early, and 15 fps came out with
/// 33/66 ms jerks — docs/bugs/media-hitching.md).
///
/// A SCREEN declares no rate (a frame comes when something changed): it is thinned by its AVERAGE
/// rate, a bucket that fills at the target rate and holds [`SCREEN_BURST_FRAMES`]. A frame passes
/// while the bucket has one. A video played on a 60 Hz monitor changes the screen 17 or 50 ms
/// apart, not every 33: a minimum gap between frames (it was 33 ms less 5 of tolerance) threw away
/// each frame that came 17 ms after the last, about 8 of 28 a second, and the receiver saw 50–100
/// ms pauses (live 2026-12-21: captured 27–29 fps, sent 19–22, nothing counted as dropped). Before
/// any rule the screen sent every frame (profile 30 fps, `sentFps` 33-38 live); the bucket keeps
/// that bound on the average.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct FramePacer {
    credit: i64,
    /// The screen's bucket, in thousandths of a frame; when it was last filled.
    screen_bucket: i64,
    screen_filled_at_ms: Option<i64>,
}

/// How many frames of a screen may come close together once it was quiet: enough for the 17/50 ms
/// cadence of a video on a 60 Hz monitor, too few to lift the rate above the target for long.
pub(crate) const SCREEN_BURST_FRAMES: i64 = 2;

impl FramePacer {
    pub(crate) fn select(
        &mut self,
        wanted_fps: u32,
        declared_source_fps: u32,
        now_ms: i64,
    ) -> bool {
        let wanted = i64::from(wanted_fps.max(1));
        if declared_source_fps == 0 {
            const FRAME: i64 = 1000;
            let capacity = SCREEN_BURST_FRAMES * FRAME;
            self.screen_bucket = match self.screen_filled_at_ms {
                // The first frame finds the bucket full.
                None => capacity,
                Some(at) => (self.screen_bucket + (now_ms - at).max(0) * wanted).min(capacity),
            };
            self.screen_filled_at_ms = Some(now_ms);
            if self.screen_bucket < FRAME {
                return false;
            }
            self.screen_bucket -= FRAME;
            return true;
        }
        let source = i64::from(declared_source_fps);
        if wanted >= source {
            return true;
        }
        self.credit += wanted;
        if self.credit < source {
            return false;
        }
        self.credit -= source;
        true
    }
}

/// The size a frame is scaled to before it is encoded, or `None` to send it as it is. The source
/// keeps running in its own mode and the frame is scaled on its way to the encoder, as WebRTC's
/// VideoAdapter does: a new size costs one keyframe and no lost capture frame. Reopening the camera
/// at the ABR's size cost hundreds of milliseconds of black; not applying the size at all asked
/// 150 kbit/s of a 1280x720 picture. The target is a size, not a stance: a phone held upright sends
/// 720x1280 of a 1280x720 target, not a 404x720 strip fitted into it.
pub fn select_scaled_size(
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> Option<(u32, u32)> {
    if source_width == 0 || source_height == 0 || target_width == 0 || target_height == 0 {
        return None;
    }
    let upright = |width: u32, height: u32| height > width;
    let (target_width, target_height) =
        if upright(source_width, source_height) == upright(target_width, target_height) {
            (target_width, target_height)
        } else {
            (target_height, target_width)
        };
    let make_even = |value: u32| value - value % 2;
    let bounded_width = make_even(target_width.min(source_width));
    let bounded_height = make_even(target_height.min(source_height));
    if bounded_width < 2
        || bounded_height < 2
        || (bounded_width >= source_width && bounded_height >= source_height)
    {
        return None;
    }
    let source_aspect = f64::from(source_width) / f64::from(source_height);
    let target_aspect = f64::from(bounded_width) / f64::from(bounded_height);
    if (source_aspect - target_aspect).abs() / source_aspect <= 0.02 {
        return Some((bounded_width, bounded_height));
    }
    let scale = (f64::from(bounded_width) / f64::from(source_width))
        .min(f64::from(bounded_height) / f64::from(source_height));
    if scale >= 1.0 {
        return None;
    }
    // .NET's Math.Round: half to even.
    let width = make_even((f64::from(source_width) * scale).round_ties_even() as u32);
    let height = make_even((f64::from(source_height) * scale).round_ties_even() as u32);
    (width >= 2 && height >= 2).then_some((width, height))
}

/// `width * height * bytes_per_pixel`, or an invalid-frame error when it does not fit.
fn area(width: u32, height: u32, bytes_per_pixel: usize) -> Result<usize, LeaseError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(bytes_per_pixel))
        .ok_or_else(|| LeaseError::Engine(invalid_frame()))
}

/// What a push did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// Encoded at this size (scaled to the ABR target when it was smaller).
    Sent { width: u32, height: u32 },
    /// Left out by the pacer, or no source is wanted now.
    Skipped,
}

/// The shell's handle on the current sender: push frames as the source delivers them; the lease
/// paces them to the target rate and scales them to the ABR's size.
pub struct SenderLease {
    cell: Arc<SessionCell>,
    control: Arc<SendControl>,
    scratch: Mutex<Vec<u8>>,
}

impl SenderLease {
    pub(crate) fn new(cell: Arc<SessionCell>, control: Arc<SendControl>) -> Self {
        Self {
            cell,
            control,
            scratch: Mutex::new(Vec::new()),
        }
    }

    /// False once the conductor replaced this sender or the call ended: take a new lease.
    pub fn is_current(&self) -> bool {
        !self.cell.is_retired()
    }

    /// Threads waiting to call into this sender.
    #[cfg(test)]
    pub(crate) fn gate_waiters(&self) -> usize {
        self.cell.gate_waiters()
    }

    /// Retired: say so (the shell takes a new lease). Then the pacer's word.
    fn admit(&self) -> Result<bool, LeaseError> {
        if self.cell.is_retired() {
            return Err(LeaseError::Retired);
        }
        if !self.control.source_wanted.load(Ordering::Acquire) {
            return Ok(false);
        }
        let wanted = self.control.target_fps.load(Ordering::Acquire);
        let declared = self.control.declared_source_fps.load(Ordering::Acquire);
        let now = self.cell.clock.now_ms();
        let selected = self
            .control
            .pacer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .select(wanted, declared, now);
        if !selected {
            self.control
                .frames_paced_out
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(selected)
    }

    fn target_for(&self, width: u32, height: u32) -> Option<(u32, u32)> {
        select_scaled_size(
            width,
            height,
            self.control.target_width.load(Ordering::Acquire),
            self.control.target_height.load(Ordering::Acquire),
        )
    }

    fn sent(&self, width: u32, height: u32) -> PushOutcome {
        self.control.frames_sent.fetch_add(1, Ordering::Relaxed);
        PushOutcome::Sent { width, height }
    }

    pub fn push_nv12(&self, frame: Nv12<'_>) -> Result<PushOutcome, LeaseError> {
        if !frame.is_valid() {
            return Err(LeaseError::Engine(invalid_frame()));
        }
        if !self.admit()? {
            return Ok(PushOutcome::Skipped);
        }
        let Some((width, height)) = self.target_for(frame.width, frame.height) else {
            self.cell
                .call(|engine, id| engine.session_push_nv12(id, frame, false))??;
            return Ok(self.sent(frame.width, frame.height));
        };
        // Scaled outside the gate (libyuv is stateless), pushed inside it. The target is no
        // larger than the source, which was checked to fit its planes.
        let y_len = area(width, height, 1)?;
        let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
        scratch.resize(y_len + y_len / 2, 0);
        let (y, uv) = scratch.split_at_mut(y_len);
        let target = Nv12Mut {
            y,
            y_stride: width,
            uv,
            uv_stride: width,
            width,
            height,
        };
        self.cell.engine().scale_nv12(frame, target)?;
        let (y, uv) = scratch.split_at(y_len);
        let scaled = Nv12 {
            y,
            y_stride: width,
            uv,
            uv_stride: width,
            width,
            height,
        };
        self.cell
            .call(|engine, id| engine.session_push_nv12(id, scaled, false))??;
        Ok(self.sent(width, height))
    }

    pub fn push_bgra(&self, frame: Bgra<'_>) -> Result<PushOutcome, LeaseError> {
        if !frame.is_valid() {
            return Err(LeaseError::Engine(invalid_frame()));
        }
        if !self.admit()? {
            return Ok(PushOutcome::Skipped);
        }
        let Some((width, height)) = self.target_for(frame.width, frame.height) else {
            self.cell
                .call(|engine, id| engine.session_push_bgra(id, frame, false))??;
            return Ok(self.sent(frame.width, frame.height));
        };
        let len = area(width, height, 4)?;
        let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
        scratch.resize(len, 0);
        let target = BgraMut {
            data: &mut scratch,
            stride: width.saturating_mul(4),
            width,
            height,
        };
        self.cell.engine().scale_bgra(frame, target)?;
        let scaled = Bgra {
            data: &scratch,
            stride: width.saturating_mul(4),
            width,
            height,
        };
        self.cell
            .call(|engine, id| engine.session_push_bgra(id, scaled, false))??;
        Ok(self.sent(width, height))
    }

    /// I420 is paced but not scaled: the module has no I420 scale export (the Windows shell never
    /// pushed I420). The encoder takes the frame at the source's size.
    pub fn push_i420(&self, frame: I420<'_>) -> Result<PushOutcome, LeaseError> {
        if !frame.is_valid() {
            return Err(LeaseError::Engine(invalid_frame()));
        }
        if !self.admit()? {
            return Ok(PushOutcome::Skipped);
        }
        self.cell
            .call(|engine, id| engine.session_push_i420(id, frame, false))??;
        Ok(self.sent(frame.width, frame.height))
    }

    /// Any other call into the sender, serialized with the rest (the raw handle is valid only
    /// inside `call`).
    pub fn with_raw<R>(&self, call: impl FnOnce(usize) -> R) -> Result<R, LeaseError> {
        self.cell.call(|_, id| call(id.0))
    }
}

/// What the shell's drawing tells the conductor: whether remote video is live.
pub(crate) struct RenderShared {
    seen: AtomicBool,
    last_frame_at_ms: AtomicI64,
}

impl RenderShared {
    pub(crate) fn new() -> Self {
        Self {
            seen: AtomicBool::new(false),
            last_frame_at_ms: AtomicI64::new(0),
        }
    }

    pub(crate) fn note_frame(&self, now_ms: i64) {
        self.last_frame_at_ms.store(now_ms, Ordering::Release);
        self.seen.store(true, Ordering::Release);
    }

    pub(crate) fn seen(&self) -> bool {
        self.seen.load(Ordering::Acquire)
    }

    pub(crate) fn last_frame_at_ms(&self) -> i64 {
        self.last_frame_at_ms.load(Ordering::Acquire)
    }

    pub(crate) fn reset(&self) {
        self.seen.store(false, Ordering::Release);
        self.last_frame_at_ms.store(0, Ordering::Release);
    }
}

/// The shell's handle on the current receiver: draw through it. Every call is serialized with the
/// others and watched: one that does not come back within the limit gets the receiver
/// given up and a new one built.
pub struct ReceiverLease {
    cell: Arc<SessionCell>,
    render: Arc<RenderShared>,
}

impl ReceiverLease {
    pub(crate) fn new(cell: Arc<SessionCell>, render: Arc<RenderShared>) -> Self {
        Self { cell, render }
    }

    pub fn is_current(&self) -> bool {
        !self.cell.is_retired()
    }

    /// The next decoded frame, as BGRA, into `buffer` (the software path). A frame counts as shown.
    pub fn drain_bgra(&self, buffer: &mut Vec<u8>) -> Result<Option<DecodedFrame>, LeaseError> {
        let frame = self
            .cell
            .call(|engine, id| engine.session_drain_bgra(id, buffer))??;
        if frame.is_some() {
            self.frame_presented();
        }
        Ok(frame)
    }

    /// A platform render call (Windows: attach / render / resize the swapchain; Android: the
    /// native window) through the shell's own binding, serialized and watched. The raw handle is
    /// valid only inside `call`.
    pub fn with_raw<R>(&self, call: impl FnOnce(usize) -> R) -> Result<R, LeaseError> {
        self.cell.call(|_, id| call(id.0))
    }

    /// The size of the last frame drawn (`None` before the first). The renderer fits it whole into
    /// the panel with bars, so a remote-control viewer's pointer maps through the picture's own
    /// rectangle. Read from the session's diagnostics without the gate, as the counters are: a
    /// decoder stuck in the gate must not stall the shell's pointer.
    pub fn presented_size(&self) -> Option<(u32, u32)> {
        let json = self.cell.diagnostics_json()?;
        let value: serde_json::Value = serde_json::from_str(&json).ok()?;
        let side = |key: &str| {
            value
                .get(key)
                .and_then(serde_json::Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        };
        match (side("presented_width")?, side("presented_height")?) {
            (0, _) | (_, 0) => None,
            size => Some(size),
        }
    }

    /// A new remote frame reached the screen (the render call said it presented one).
    pub fn frame_presented(&self) {
        self.render.note_frame(self.cell.clock.now_ms());
    }
}
