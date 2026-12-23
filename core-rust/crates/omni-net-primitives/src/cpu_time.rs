//! CPU time used so far by the calling thread or by the whole process (user + kernel).
//!
//! For stage accounting: wall time alone cannot tell "this code did more work" from "this code
//! waited for a CPU". Comparing a thread's CPU time with its wall time can. `None` where the
//! platform is not implemented yet.

use std::time::Duration;

/// CPU time the calling thread has used since it started.
pub fn thread_cpu_time() -> Option<Duration> {
    imp::thread_cpu_time()
}

/// CPU time the whole process has used since it started, all threads together.
pub fn process_cpu_time() -> Option<Duration> {
    imp::process_cpu_time()
}

/// `Some(ms)` as `"123ms"`, `None` as `"n/a"` — for trace lines.
pub fn format_cpu_ms(cpu: Option<Duration>) -> String {
    match cpu {
        Some(cpu) => format!("{}ms", cpu.as_millis()),
        None => "n/a".to_string(),
    }
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    type Handle = *mut core::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    impl FileTime {
        fn duration(self) -> Duration {
            // FILETIME counts 100 ns units.
            let units = (u64::from(self.high) << 32) | u64::from(self.low);
            Duration::from_nanos(units.saturating_mul(100))
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "GetCurrentThread"]
        fn get_current_thread() -> Handle;
        #[link_name = "GetCurrentProcess"]
        fn get_current_process() -> Handle;
        #[link_name = "GetThreadTimes"]
        fn get_thread_times(
            thread: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
        #[link_name = "GetProcessTimes"]
        fn get_process_times(
            process: Handle,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }

    type TimesFn = unsafe extern "system" fn(
        Handle,
        *mut FileTime,
        *mut FileTime,
        *mut FileTime,
        *mut FileTime,
    ) -> i32;

    fn times(handle: Handle, read: TimesFn) -> Option<Duration> {
        let (mut creation, mut exit, mut kernel, mut user) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        // SAFETY: the handle is a pseudo-handle of the current thread/process, valid for the
        // call; the four out-pointers point at live locals.
        let ok = unsafe { read(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
        (ok != 0).then(|| kernel.duration() + user.duration())
    }

    pub(super) fn thread_cpu_time() -> Option<Duration> {
        // SAFETY: returns a pseudo-handle; nothing to free.
        times(unsafe { get_current_thread() }, get_thread_times)
    }

    pub(super) fn process_cpu_time() -> Option<Duration> {
        // SAFETY: returns a pseudo-handle; nothing to free.
        times(unsafe { get_current_process() }, get_process_times)
    }
}

#[cfg(not(windows))]
mod imp {
    use std::time::Duration;

    pub(super) fn thread_cpu_time() -> Option<Duration> {
        None
    }

    pub(super) fn process_cpu_time() -> Option<Duration> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn busy_work_shows_up_in_thread_and_process_cpu_time() {
        let thread_before = thread_cpu_time().expect("thread time");
        let process_before = process_cpu_time().expect("process time");
        let started = std::time::Instant::now();
        let mut x = 0_u64;
        // Until the work is counted, not for a set time: on a loaded machine the thread waits for its core.
        let mut thread_used = Duration::ZERO;
        while thread_used < Duration::from_millis(100) && started.elapsed() < Duration::from_secs(20) {
            for _ in 0..1_000_000 {
                x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
            thread_used = thread_cpu_time().unwrap() - thread_before;
        }
        let process_used = process_cpu_time().unwrap() - process_before;
        assert!(thread_used >= Duration::from_millis(100), "thread {thread_used:?}");
        // And no more than the time that passed (the clock ticks in ~15.6 ms steps).
        assert!(thread_used <= started.elapsed() + Duration::from_millis(32), "thread {thread_used:?}");
        assert!(process_used >= thread_used, "process {process_used:?} thread {thread_used:?}");
    }
}
