//! Which program opened a connection to the local proxy, for `process:` rules
//! (docs/decisions/proxy-full.md). The local proxy listens on loopback only, so the application's
//! end of the connection is a loopback socket on this machine: the system's TCP table names its
//! owner. Looked up once per connection (a UDP association goes by its TCP control connection), and
//! only while some rule looks at programs.
//!
//! Windows only for now; elsewhere the program is not known (`None`), and a `process:` rule then
//! matches nothing — never everything.

use std::net::SocketAddr;

/// The file name (`chrome.exe`) of the program whose socket is `client` — the address the local proxy
/// sees as its peer. `None` — not found, not allowed to look, or not on Windows.
pub(crate) fn program_of_client(client: SocketAddr) -> Option<String> {
    #[cfg(windows)]
    {
        windows::owner_of_tcp(client).and_then(windows::image_file_name)
    }
    #[cfg(not(windows))]
    {
        let _ = client;
        None
    }
}

#[cfg(windows)]
mod windows {
    use std::net::{IpAddr, SocketAddr};

    const AF_INET: u32 = 2;
    const AF_INET6: u32 = 23;
    /// `TCP_TABLE_OWNER_PID_CONNECTIONS`: connected rows with their owner's process id.
    const TCP_TABLE_OWNER_PID_CONNECTIONS: u32 = 4;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const NO_ERROR: u32 = 0;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetExtendedTcpTable(table: *mut u8, size: *mut u32, order: i32, family: u32, class: u32, reserved: u32) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn QueryFullProcessImageNameW(process: isize, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    /// The table for one family, grown until it fits (connections come and go between the calls).
    fn tcp_table(family: u32) -> Option<Vec<u8>> {
        let mut size = 0_u32;
        for _ in 0..4 {
            let mut table = vec![0_u8; size as usize];
            let pointer = if table.is_empty() { std::ptr::null_mut() } else { table.as_mut_ptr() };
            // SAFETY: `pointer` is null with `size` 0, or `table` is `size` bytes long; the call writes
            // at most `size` bytes and sets `size` to what it needs.
            let result = unsafe { GetExtendedTcpTable(pointer, &mut size, 0, family, TCP_TABLE_OWNER_PID_CONNECTIONS, 0) };
            match result {
                NO_ERROR if !table.is_empty() => return Some(table),
                NO_ERROR | ERROR_INSUFFICIENT_BUFFER => size = size.saturating_add(4096),
                _ => return None,
            }
        }
        None
    }

    fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
        bytes.get(at..at + 4).map(|word| u32::from_ne_bytes([word[0], word[1], word[2], word[3]]))
    }

    /// A port as the table stores it: network order in the low 16 bits of a DWORD.
    fn port_of(dword: u32) -> u16 {
        u16::from_be_bytes([(dword & 0xFF) as u8, ((dword >> 8) & 0xFF) as u8])
    }

    /// The process id that owns the TCP socket whose LOCAL end is `client`.
    pub(super) fn owner_of_tcp(client: SocketAddr) -> Option<u32> {
        match client.ip() {
            IpAddr::V4(ip) => {
                // MIB_TCPTABLE_OWNER_PID: dwNumEntries, then rows of six DWORDs:
                // state, local addr, local port, remote addr, remote port, owning pid.
                let table = tcp_table(AF_INET)?;
                let rows = read_u32(&table, 0)? as usize;
                (0..rows).find_map(|row| {
                    let at = 4 + row * 24;
                    let local = u32::from_ne_bytes(ip.octets());
                    (read_u32(&table, at + 4)? == local && port_of(read_u32(&table, at + 8)?) == client.port())
                        .then(|| read_u32(&table, at + 20))
                        .flatten()
                })
            }
            IpAddr::V6(ip) => {
                // MIB_TCP6TABLE_OWNER_PID: dwNumEntries, then rows of local addr (16), local scope,
                // local port, remote addr (16), remote scope, remote port, state, owning pid.
                let table = tcp_table(AF_INET6)?;
                let rows = read_u32(&table, 0)? as usize;
                (0..rows).find_map(|row| {
                    let at = 4 + row * 56;
                    (table.get(at..at + 16)? == ip.octets().as_slice() && port_of(read_u32(&table, at + 20)?) == client.port())
                        .then(|| read_u32(&table, at + 52))
                        .flatten()
                })
            }
        }
    }

    /// The program file name of process `pid` (`chrome.exe`).
    pub(super) fn image_file_name(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        // SAFETY: plain calls; the handle is closed below whatever the query returns.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process == 0 {
            return None;
        }
        let mut name = vec![0_u16; 1024];
        let mut size = name.len() as u32;
        // SAFETY: `name` holds `size` UTF-16 units; the call writes at most that many and sets `size`.
        let ok = unsafe { QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut size) };
        // SAFETY: `process` is a handle this function opened.
        unsafe { CloseHandle(process) };
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&name[..size as usize]);
        path.rsplit(['\\', '/']).next().filter(|file| !file.is_empty()).map(str::to_string)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// A connection this test opens to a loopback listener is found as this test's own program.
    #[test]
    fn the_program_of_a_loopback_client_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_server, peer) = listener.accept().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        let own = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(program_of_client(peer), Some(own));
        assert_eq!(program_of_client("127.0.0.1:1".parse().unwrap()), None, "no such connection");
    }
}
