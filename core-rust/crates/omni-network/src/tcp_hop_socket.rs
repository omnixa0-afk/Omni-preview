//! Socket tuning for the TCP hop.
//!
//! The hop's scheduler keeps its queue in OUR memory, so the kernel send buffer must stay small:
//! on Windows that is `SO_SNDBUF` set from the connection's ideal send backlog
//! (`SIO_IDEAL_SEND_BACKLOG_QUERY`, re-queried every second because it follows the path); on
//! Linux/Android it is `TCP_NOTSENT_LOWAT` (16 KiB). Everything here is best-effort: a failed
//! tuning call is traced and the connection goes on. No Windows crate is used — the raw Win32
//! declarations are kept local to this module.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Notify;

fn trace(message: &str) {
    crate::tcp_trace::tcp_trace("tcp-hop/socket", message);
}

/// The hop's TCP stream. Its `Drop` clears the `alive` flag **while locking the same mutex the
/// ISB refresher uses**, and only then drops the `TcpStream` field. A refresher that already holds
/// the lock finishes its ioctl on a still-open socket; one that runs later sees `false` and stops.
/// A closed or reused handle is therefore never touched.
pub(crate) struct GuardedTcp {
    inner: TcpStream,
    alive: Arc<Mutex<bool>>,
}

impl Drop for GuardedTcp {
    fn drop(&mut self) {
        *self.alive.lock() = false;
    }
}

impl AsyncRead for GuardedTcp {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GuardedTcp {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Stops the periodic tuning when the session's slot is released; the stream wrapper also stops it
/// when the socket itself is dropped.
pub(crate) struct SocketTuner {
    alive: Arc<Mutex<bool>>,
    stop: Arc<Notify>,
}

impl Drop for SocketTuner {
    fn drop(&mut self) {
        *self.alive.lock() = false;
        self.stop.notify_one();
    }
}

/// Wrap and tune the socket before it is handed to TLS. Non-fatal on every failure.
/// `send_buffer` is a test-only SO_SNDBUF override (the baseline stand; production passes `None`).
pub(crate) fn tune_with_send_buffer(
    stream: TcpStream,
    send_buffer: Option<usize>,
) -> (GuardedTcp, SocketTuner) {
    if stream.set_nodelay(true).is_err() {
        trace("TCP_NODELAY failed");
    }
    let loopback = stream
        .peer_addr()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false)
        || stream
            .local_addr()
            .map(|a| a.ip().is_loopback())
            .unwrap_or(false);
    let alive = Arc::new(Mutex::new(true));
    let stop = Arc::new(Notify::new());

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        let raw = stream.as_raw_socket();
        // Loopback has no path to tune: the ideal-send-backlog can be tiny there and cap a
        // memory-to-memory transfer. Give it the old TCP listener's 1 MiB buffers instead.
        let floor = if loopback { 1024 * 1024 } else { 0 };
        if loopback {
            windows::set_recv_buffer(raw);
        }
        windows::apply(raw, floor, send_buffer);
        windows::spawn_refresh(
            raw,
            Arc::clone(&alive),
            Arc::clone(&stop),
            floor,
            send_buffer,
        );
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        if let Some(bytes) = send_buffer {
            if let Err(e) = socket2::SockRef::from(&stream).set_send_buffer_size(bytes) {
                trace(&format!("SO_SNDBUF={bytes} failed: {e}"));
            }
        } else if !loopback {
            unix::apply(&stream);
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        if let Some(bytes) = send_buffer {
            if let Err(e) = socket2::SockRef::from(&stream).set_send_buffer_size(bytes) {
                trace(&format!("SO_SNDBUF={bytes} failed: {e}"));
            }
        }
    }

    (
        GuardedTcp {
            inner: stream,
            alive: Arc::clone(&alive),
        },
        SocketTuner { alive, stop },
    )
}

#[cfg(windows)]
mod windows {
    use super::trace;
    use core::ffi::c_void;

    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use tokio::sync::Notify;

    /// `SIO_IDEAL_SEND_BACKLOG_QUERY` — `_IOR('t', 123, ULONG)` from `ws2ipdef.h` (the Winsock
    /// `_IOR`, not the driver one): `0x4004747B`.
    const SIO_IDEAL_SEND_BACKLOG_QUERY: u32 = 0x4004_747B;
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_SNDBUF: i32 = 0x1001;
    const SO_RCVBUF: i32 = 0x1002;

    #[link(name = "ws2_32")]
    extern "system" {
        #[link_name = "WSAIoctl"]
        fn wsa_ioctl(
            socket: usize,
            code: u32,
            in_buf: *const c_void,
            in_len: u32,
            out_buf: *mut c_void,
            out_len: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
            completion: *mut c_void,
        ) -> i32;
        fn setsockopt(
            socket: usize,
            level: i32,
            name: i32,
            value: *const c_void,
            len: i32,
        ) -> i32;
    }

    fn ideal_send_backlog(socket: u64) -> Option<u32> {
        let mut value = 0u32;
        let mut returned = 0u32;
        // SAFETY: pointers name plain `u32` buffers of the sizes given; no overlapped I/O.
        let rc = unsafe {
            wsa_ioctl(
                socket as usize,
                SIO_IDEAL_SEND_BACKLOG_QUERY,
                std::ptr::null(),
                0,
                (&mut value as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut returned,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (rc == 0).then_some(value)
    }

    /// Setting `SO_SNDBUF` turns off Windows send-buffer autotuning on purpose: the hop's queue is
    /// the writer's priority queue, and the kernel buffer must stay small so control and media can
    /// overtake bulk. Piece D measures the effect.
    pub(super) fn set_recv_buffer(socket: u64) {
        let value: i32 = 1024 * 1024;
        // SAFETY: valid socket, pointer to an `i32`, correct length.
        let rc = unsafe {
            setsockopt(
                socket as usize,
                SOL_SOCKET,
                SO_RCVBUF,
                (&value as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            )
        };
        if rc != 0 {
            trace("SO_RCVBUF=1MiB failed");
        }
    }

    pub(super) fn apply(socket: u64, floor: usize, override_bytes: Option<usize>) {
        let ideal = ideal_send_backlog(socket).unwrap_or(0) as usize;
        // Catch-basin = the ideal send backlog (what Windows' send-buffer autotuning asks for).
        // Do NOT clamp it: a small SO_SNDBUF caps a long path at SNDBUF/RTT (128 KiB at 100 ms is
        // ~1.3 MB/s). The loopback floor stays because ISB can be tiny on a memory-to-memory path.
        let value = override_bytes.unwrap_or_else(|| ideal.max(floor));
        let value = value as i32;
        // SAFETY: valid socket, pointer to an `i32`, correct length.
        let rc = unsafe {
            setsockopt(
                socket as usize,
                SOL_SOCKET,
                SO_SNDBUF,
                (&value as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            )
        };
        if rc != 0 {
            trace(&format!("SO_SNDBUF={value} failed"));
        }
    }

    pub(super) fn spawn_refresh(
        raw: u64,
        alive: Arc<Mutex<bool>>,
        stop: Arc<Notify>,
        floor: usize,
        override_bytes: Option<usize>,
    ) {
        tokio::spawn(async move {
            loop {
                {
                    // Hold the lock across the ioctl: the wrapper's `Drop` cannot clear `alive`
                    // and close the socket until this finishes.
                    let alive = alive.lock();
                    if !*alive {
                        break;
                    }
                    apply(raw, floor, override_bytes);
                }
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod unix {
    use super::trace;
    use core::ffi::{c_int, c_void};
    use std::os::unix::io::AsRawFd;
    use tokio::net::TcpStream;

    const IPPROTO_TCP: c_int = 6;
    const TCP_NOTSENT_LOWAT: c_int = 25;
    const NOTSENT_LOWAT_BYTES: u32 = 16 * 1024;

    extern "C" {
        fn setsockopt(
            fd: c_int,
            level: c_int,
            name: c_int,
            value: *const c_void,
            len: u32,
        ) -> c_int;
    }

    pub(super) fn apply(stream: &TcpStream) {
        let value = NOTSENT_LOWAT_BYTES;
        // SAFETY: valid fd, pointer to a `u32`, and its length.
        let rc = unsafe {
            setsockopt(
                stream.as_raw_fd(),
                IPPROTO_TCP,
                TCP_NOTSENT_LOWAT,
                (&value as *const u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if rc != 0 {
            trace("setsockopt(TCP_NOTSENT_LOWAT) failed");
        }
    }
}
