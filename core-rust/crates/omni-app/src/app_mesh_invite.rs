//! The mesh pairing invite as text: `om4:` + base64url (no padding) of a short binary record. A typical
//! invite — identity key, nonce, expiry and the inviter's own-network address — is 84 characters.
//! See docs/decisions/invite-bootstrap-rendezvous.md («Короткое приглашение»).
//!
//! Layout (big-endian):
//! - 1 byte: format version in the high 3 bits (1), flags in the low 5: `0x01` own-network address,
//!   `0x02` couriers, `0x04` DHT entry points. An unknown flag is an error, not ignored.
//! - 32 bytes: the inviter's Ed25519 identity signing public key — its mesh node, and (as X25519) the key
//!   importers seal their beacons to (`omni_crypto::invite_reply_public`).
//! - 16 bytes: the bootstrap nonce (`omni_crypto::InviteNonce`).
//! - 3 bytes: expiry, whole hours since the Unix epoch (rounded up).
//! - with `0x01`: IPv4 (4) + UDP port (2) + TCP port (2, 0 = no TCP listener).
//! - with `0x02` / `0x04`: a count byte (1–255), then each entry as a length byte (1–255) and UTF-8.

use std::net::{Ipv4Addr, SocketAddrV4};

use omni_types::{OmniError, OmniResult};

/// The text form's prefix.
pub(crate) const MESH_PAIRING_INVITE_PREFIX: &str = "om4:";

const FORMAT_VERSION: u8 = 1;
const FLAG_LOCAL: u8 = 0x01;
const FLAG_COURIERS: u8 = 0x02;
const FLAG_DHT_NODES: u8 = 0x04;
const KNOWN_FLAGS: u8 = FLAG_LOCAL | FLAG_COURIERS | FLAG_DHT_NODES;
const HOUR_MS: i64 = 60 * 60 * 1000;
const MAX_EXPIRY_HOURS: i64 = (1 << 24) - 1;

/// The inviter's own-network address: where a device on the same network dials it at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InviteLocalAddress {
    pub udp: SocketAddrV4,
    /// The TCP listener on the same address, when there is one.
    pub tcp_port: Option<u16>,
}

/// What a mesh pairing invite carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeshPairingInvite {
    pub signing_public_key: [u8; 32],
    pub nonce: omni_crypto::InviteNonce,
    /// Whole hours: [`encode`] rounds up, so the decoded value can be later than the one encoded.
    pub expires_at_unix_ms: i64,
    pub local: Option<InviteLocalAddress>,
    /// Couriers the inviter uses beyond the build's default set (URLs).
    pub rendezvous_providers: Vec<String>,
    /// The inviter's custom DHT entry points (`ip:port`).
    pub dht_bootstrap_nodes: Vec<String>,
}

/// The text form. A list entry longer than 255 bytes is left out, and a list is cut at 255 entries:
/// both are advisory, and a long one must not make the invite fail.
pub(crate) fn encode(invite: &MeshPairingInvite) -> String {
    use base64::Engine as _;
    let fits = |list: &[String]| -> Vec<Vec<u8>> {
        list.iter()
            .map(|entry| entry.trim().as_bytes().to_vec())
            .filter(|bytes| !bytes.is_empty() && bytes.len() <= usize::from(u8::MAX))
            .take(usize::from(u8::MAX))
            .collect()
    };
    let couriers = fits(&invite.rendezvous_providers);
    let dht_nodes = fits(&invite.dht_bootstrap_nodes);
    let mut flags = 0;
    if invite.local.is_some() {
        flags |= FLAG_LOCAL;
    }
    if !couriers.is_empty() {
        flags |= FLAG_COURIERS;
    }
    if !dht_nodes.is_empty() {
        flags |= FLAG_DHT_NODES;
    }
    let mut bytes = Vec::with_capacity(60);
    bytes.push((FORMAT_VERSION << 5) | flags);
    bytes.extend_from_slice(&invite.signing_public_key);
    bytes.extend_from_slice(&invite.nonce);
    let hours = (invite.expires_at_unix_ms.max(0) + HOUR_MS - 1) / HOUR_MS;
    bytes.extend_from_slice(&(hours.min(MAX_EXPIRY_HOURS) as u32).to_be_bytes()[1..]);
    if let Some(local) = invite.local {
        bytes.extend_from_slice(&local.udp.ip().octets());
        bytes.extend_from_slice(&local.udp.port().to_be_bytes());
        bytes.extend_from_slice(&local.tcp_port.unwrap_or(0).to_be_bytes());
    }
    for list in [couriers, dht_nodes] {
        if list.is_empty() {
            continue;
        }
        bytes.push(list.len() as u8);
        for entry in list {
            bytes.push(entry.len() as u8);
            bytes.extend_from_slice(&entry);
        }
    }
    format!("{MESH_PAIRING_INVITE_PREFIX}{}", base64::prelude::BASE64_URL_SAFE_NO_PAD.encode(bytes))
}

/// Read the text form back. Whitespace around it (and inside, from a wrapped paste) is ignored.
pub(crate) fn decode(token: &str) -> OmniResult<MeshPairingInvite> {
    use base64::Engine as _;
    let bad = |what: &str| OmniError::InvalidInput(format!("mesh pairing invite: {what}"));
    let compact: String = token.chars().filter(|c| !c.is_whitespace()).collect();
    let payload = compact
        .strip_prefix(MESH_PAIRING_INVITE_PREFIX)
        .ok_or_else(|| bad("not an invite (no om4: prefix)"))?;
    let bytes = base64::prelude::BASE64_URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| bad("damaged (not base64url)"))?;
    let mut reader = Reader { bytes: &bytes, at: 0 };
    let head = reader.take(1).ok_or_else(|| bad("empty"))?[0];
    if head >> 5 != FORMAT_VERSION {
        return Err(bad(&format!("format {} is not known here", head >> 5)));
    }
    let flags = head & 0x1f;
    if flags & !KNOWN_FLAGS != 0 {
        return Err(bad("carries parts not known here"));
    }
    let cut = || bad("cut short");
    let signing_public_key: [u8; 32] = reader.array().ok_or_else(cut)?;
    let nonce: omni_crypto::InviteNonce = reader.array().ok_or_else(cut)?;
    let hours: [u8; 3] = reader.array().ok_or_else(cut)?;
    let expires_at_unix_ms = i64::from(u32::from_be_bytes([0, hours[0], hours[1], hours[2]])) * HOUR_MS;
    let local = if flags & FLAG_LOCAL != 0 {
        let ip: [u8; 4] = reader.array().ok_or_else(cut)?;
        let udp: [u8; 2] = reader.array().ok_or_else(cut)?;
        let tcp: [u8; 2] = reader.array().ok_or_else(cut)?;
        let tcp_port = u16::from_be_bytes(tcp);
        Some(InviteLocalAddress {
            udp: SocketAddrV4::new(Ipv4Addr::from(ip), u16::from_be_bytes(udp)),
            tcp_port: (tcp_port != 0).then_some(tcp_port),
        })
    } else {
        None
    };
    let mut lists = [Vec::new(), Vec::new()];
    for (flag, list) in [FLAG_COURIERS, FLAG_DHT_NODES].into_iter().zip(lists.iter_mut()) {
        if flags & flag == 0 {
            continue;
        }
        let count = reader.take(1).ok_or_else(cut)?[0];
        if count == 0 {
            return Err(bad("an empty list"));
        }
        for _ in 0..count {
            let len = reader.take(1).ok_or_else(cut)?[0];
            let entry = reader.take(usize::from(len)).ok_or_else(cut)?;
            let entry = std::str::from_utf8(entry).map_err(|_| bad("a list entry is not text"))?;
            if entry.is_empty() {
                return Err(bad("an empty list entry"));
            }
            list.push(entry.to_string());
        }
    }
    if reader.at != bytes.len() {
        return Err(bad("extra bytes at the end"));
    }
    let [rendezvous_providers, dht_bootstrap_nodes] = lists;
    Ok(MeshPairingInvite { signing_public_key, nonce, expires_at_unix_ms, local, rendezvous_providers, dht_bootstrap_nodes })
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let slice = self.bytes.get(self.at..self.at.checked_add(len)?)?;
        self.at += len;
        Some(slice)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typical() -> MeshPairingInvite {
        MeshPairingInvite {
            signing_public_key: [0xab; 32],
            nonce: [0xcd; 16],
            expires_at_unix_ms: 1_800_000_000_123,
            local: Some(InviteLocalAddress {
                udp: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 50_123),
                tcp_port: Some(50_124),
            }),
            rendezvous_providers: Vec::new(),
            dht_bootstrap_nodes: Vec::new(),
        }
    }

    /// A typical invite (with the own-network address, no couriers of its own) is at most 85
    /// characters, and reads back as it was — the expiry rounded up to the hour.
    #[test]
    fn a_typical_invite_is_short_and_round_trips() {
        let invite = typical();
        let token = encode(&invite);
        assert!(token.starts_with("om4:"), "{token}");
        assert!(token.len() <= 85, "{} characters: {token}", token.len());
        let back = decode(&token).unwrap();
        assert_eq!(back.expires_at_unix_ms, 500_001 * HOUR_MS, "rounded up to the next hour");
        assert!(back.expires_at_unix_ms - invite.expires_at_unix_ms < HOUR_MS);
        assert_eq!(MeshPairingInvite { expires_at_unix_ms: invite.expires_at_unix_ms, ..back }, invite);

        let bare = MeshPairingInvite { local: None, ..typical() };
        assert_eq!(decode(&encode(&bare)).unwrap().local, None);
        let no_tcp = MeshPairingInvite {
            local: Some(InviteLocalAddress { tcp_port: None, ..typical().local.unwrap() }),
            ..typical()
        };
        assert_eq!(decode(&encode(&no_tcp)).unwrap().local, no_tcp.local);
    }

    /// Couriers and DHT entry points ride along when there are any; one over 255 bytes is left out.
    #[test]
    fn couriers_and_dht_entry_points_round_trip() {
        let invite = MeshPairingInvite {
            rendezvous_providers: vec!["wss://relay.example".into(), "https://push.example".into()],
            dht_bootstrap_nodes: vec!["10.20.30.40:6881".into()],
            ..typical()
        };
        let back = decode(&encode(&invite)).unwrap();
        assert_eq!(back.rendezvous_providers, invite.rendezvous_providers);
        assert_eq!(back.dht_bootstrap_nodes, invite.dht_bootstrap_nodes);

        let long = MeshPairingInvite {
            rendezvous_providers: vec!["x".repeat(256), "wss://ok.example".into()],
            ..typical()
        };
        assert_eq!(decode(&encode(&long)).unwrap().rendezvous_providers, vec!["wss://ok.example".to_string()]);
    }

    /// A paste wrapped over lines or with spaces around still reads.
    #[test]
    fn whitespace_in_a_pasted_invite_is_ignored() {
        let token = encode(&typical());
        let wrapped = format!("  {}\r\n{}  ", &token[..40], &token[40..]);
        assert_eq!(decode(&wrapped).unwrap(), decode(&token).unwrap());
    }

    /// Anything that is not a whole invite of this format is a clear error, never a panic.
    #[test]
    fn a_damaged_invite_is_refused() {
        use base64::Engine as _;
        let token = encode(&MeshPairingInvite {
            rendezvous_providers: vec!["wss://relay.example".into()],
            ..typical()
        });
        let raw = base64::prelude::BASE64_URL_SAFE_NO_PAD.decode(&token[4..]).unwrap();
        let wrap = |bytes: &[u8]| format!("om4:{}", base64::prelude::BASE64_URL_SAFE_NO_PAD.encode(bytes));
        assert!(decode(&token.replacen("om4:", "om3mesh:", 1)).is_err(), "another prefix");
        assert!(decode("om4:!!!").is_err(), "not base64url");
        assert!(decode("om4:").is_err(), "empty");
        for len in 0..raw.len() {
            assert!(decode(&wrap(&raw[..len])).is_err(), "cut at {len}");
        }
        let mut longer = raw.clone();
        longer.push(0);
        assert!(decode(&wrap(&longer)).is_err(), "extra bytes");
        let mut version = raw.clone();
        version[0] = (2 << 5) | (version[0] & 0x1f);
        assert!(decode(&wrap(&version)).is_err(), "another format");
        let mut flag = raw.clone();
        flag[0] |= 0x10;
        assert!(decode(&wrap(&flag)).is_err(), "an unknown part");
        let mut empty_list = raw[..60].to_vec();
        empty_list.push(0);
        assert!(decode(&wrap(&empty_list)).is_err(), "an empty list");
        let mut not_text = raw.clone();
        let last = not_text.len() - 1;
        not_text[last] = 0xff;
        assert!(decode(&wrap(&not_text)).is_err(), "an entry that is not UTF-8");
    }
}
