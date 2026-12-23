//! The HTTP CONNECT proxy the couriers go out through when the profile chose to reach the internet
//! through a friend (friend-exit, `docs/decisions/friend-proxy-by-consent.md`, Phase D2). The proxy is
//! the core's loopback entry; it carries a TLS stream to the friend, who dials the broker. The
//! courier's TLS runs end to end through it, so neither the entry nor the friend reads a beacon.

use base64::Engine as _;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The longest answer header the proxy may send before its body.
const ANSWER_HEADER_MAX: usize = 8 * 1024;

/// `http://user:password@127.0.0.1:port` — where the proxy listens and how to authenticate to it.
#[derive(Clone, PartialEq, Eq)]
pub struct EgressProxy {
    url: String,
    address: String,
    authorization: Option<String>,
}

impl std::fmt::Debug for EgressProxy {
    /// Without the credentials: the token is what keeps other local programs off the friend's line.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EgressProxy").field("address", &self.address).finish_non_exhaustive()
    }
}

impl EgressProxy {
    /// Parse an `http://[user:password@]host:port[/]` proxy URL; `None` for anything else.
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.trim().strip_prefix("http://")?.trim_end_matches('/');
        let (credentials, address) = match rest.rsplit_once('@') {
            Some((credentials, address)) => (Some(credentials), address),
            None => (None, rest),
        };
        let (host, port) = address.rsplit_once(':')?;
        if host.is_empty() || port.parse::<u16>().is_err() || address.contains('/') {
            return None;
        }
        let authorization = match credentials {
            Some(credentials) if credentials.contains(':') => {
                Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(credentials)))
            }
            Some(_) => return None,
            None => None,
        };
        Some(Self { url: url.trim().to_string(), address: address.to_string(), authorization })
    }

    /// The URL as given (what `ureq::Proxy` takes).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// A TCP stream to `host:port` through the proxy: `CONNECT`, then the proxy's `200`. Anything
    /// else (407 — a stale token, 403 — the friend refused, 502 — the friend is not linked) is the
    /// error, with the proxy's status line.
    pub async fn connect(&self, host: &str, port: u16) -> std::io::Result<tokio::net::TcpStream> {
        let mut stream = tokio::net::TcpStream::connect(&self.address).await?;
        let target = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(authorization) = &self.authorization {
            request.push_str(&format!("Proxy-Authorization: {authorization}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await?;
        // Byte by byte up to the blank line: whatever follows belongs to the tunnel (TLS).
        let mut header = Vec::with_capacity(128);
        let mut byte = [0_u8; 1];
        while !header.ends_with(b"\r\n\r\n") {
            if header.len() >= ANSWER_HEADER_MAX || stream.read(&mut byte).await? == 0 {
                return Err(std::io::Error::other("the proxy closed before answering"));
            }
            header.push(byte[0]);
        }
        let status_line = String::from_utf8_lossy(&header).lines().next().unwrap_or_default().to_string();
        let mut parts = status_line.split(' ');
        let (version, code) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        if !version.starts_with("HTTP/1.") || code != "200" {
            return Err(std::io::Error::other(format!("the proxy answered {status_line}")));
        }
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_egress_proxy_is_an_http_url_with_an_optional_user_and_password() {
        let proxy = EgressProxy::parse("http://omni:x@127.0.0.1:8080").unwrap();
        assert_eq!(proxy.address, "127.0.0.1:8080");
        assert_eq!(proxy.authorization.as_deref(), Some("Basic b21uaTp4"));
        assert!(!format!("{proxy:?}").contains("b21uaTp4"), "the token stays out of logs");
        assert_eq!(EgressProxy::parse("http://127.0.0.1:8080/").unwrap().authorization, None);
        for bad in ["", "https://127.0.0.1:8080", "socks5://127.0.0.1:1080", "http://127.0.0.1", "http://omni@127.0.0.1:1", "http://h:1/path"] {
            assert_eq!(EgressProxy::parse(bad), None, "{bad:?}");
        }
    }

    /// The local exit proxy has no password: a URL that names only the loopback address is valid.
    #[test]
    fn an_egress_proxy_accepts_a_url_without_credentials() {
        let proxy = EgressProxy::parse("http://127.0.0.1:2080").unwrap();
        assert_eq!(proxy.address, "127.0.0.1:2080");
        assert_eq!(proxy.authorization, None);
        assert_eq!(proxy.url(), "http://127.0.0.1:2080");
    }

    /// The stream after the proxy's `200` is the tunnel; a refusal is an error naming the status.
    #[test]
    fn a_connect_through_the_proxy_yields_the_tunnel_or_the_refusal() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            for (answer, ok) in [("HTTP/1.1 200 Connection Established\r\n\r\n", true), ("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n", false)] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = vec![0_u8; 512];
                    let read = socket.read(&mut request).await.unwrap();
                    let request = String::from_utf8_lossy(&request[..read]).to_string();
                    socket.write_all(answer.as_bytes()).await.unwrap();
                    socket.write_all(b"tunnel").await.unwrap();
                    request
                });
                let proxy = EgressProxy::parse(&format!("http://omni:x@{address}")).unwrap();
                let result = proxy.connect("relay.example.org", 443).await;
                let request = server.await.unwrap();
                assert!(request.starts_with("CONNECT relay.example.org:443 HTTP/1.1\r\n"), "{request}");
                assert!(request.contains("Proxy-Authorization: Basic b21uaTp4\r\n"), "{request}");
                match result {
                    Ok(mut tunnel) if ok => {
                        let mut first = [0_u8; 6];
                        tunnel.read_exact(&mut first).await.unwrap();
                        assert_eq!(&first, b"tunnel");
                    }
                    Err(error) if !ok => assert!(error.to_string().contains("403"), "{error}"),
                    other => panic!("{answer:?}: {other:?}"),
                }
            }
        });
    }
}
