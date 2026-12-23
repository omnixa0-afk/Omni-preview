//! End-to-end TLS on a service stream carried through relays
//! (docs/decisions/bulk-services-through-relay.md).
//!
//! A relay splices two streams of its own hops, so the hop TLS protects each hop but not the two
//! ends from the relay. The ends run the same TLS 1.3 as a TCP hop over the spliced stream — the
//! receiver's certificate derived from its node key, the opener verifying handshake signatures
//! (`OmniServerCertVerifier`) — and then the same identity challenge both ways, bound to this TLS by
//! its exporter. The receiver learns the opener's address from that proof, never from a relay's
//! word. Plain TLS over a byte stream has no retransmission or congestion control of its own, so
//! each hop's transport stays the only one.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::address::NodeAddress;
use crate::cert::{fresh_challenge_nonce, respond_to_challenge, verify_challenge_response, ChallengeResponse, CHALLENGE_NONCE_BYTES};
use crate::interface::BulkStream;
use crate::quic_interface::ServerNamePolicy;
use crate::tcp_hop_interface::{client_config, export_binding_client, export_binding_server, server_config};

/// The whole handshake, TLS and both proofs, through however many relays.
pub const RELAYED_TLS_DEADLINE: Duration = Duration::from_secs(15);

fn refused(why: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("relayed stream TLS: {why}"))
}

fn split_tls<S>(tls: S) -> BulkStream
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let (recv, send) = tokio::io::split(tls);
    BulkStream { send: Box::new(send), recv: Box::new(recv) }
}

/// The opener's end: TLS client to `receiver`, which must prove that address; we prove ours.
pub async fn secure_as_opener(stream: BulkStream, key: &SigningKey, receiver: &NodeAddress) -> io::Result<BulkStream> {
    timeout(RELAYED_TLS_DEADLINE, async {
        let joined = tokio::io::join(stream.recv, stream.send);
        let connector = TlsConnector::from(Arc::new(client_config()?));
        let name = ServerName::try_from(ServerNamePolicy::Standard.resolve()).map_err(refused)?;
        let mut tls = connector.connect(name, joined).await?;
        let binding = export_binding_client(tls.get_ref().1)?;
        let nonce = fresh_challenge_nonce();
        tls.write_all(&nonce).await?;
        tls.flush().await?;
        let mut answer = [0_u8; CHALLENGE_NONCE_BYTES + ChallengeResponse::WIRE_SIZE];
        tls.read_exact(&mut answer).await?;
        let (their_nonce, their_proof) = answer.split_at(CHALLENGE_NONCE_BYTES);
        let their_proof = ChallengeResponse::decode_from_wire(their_proof).map_err(refused)?;
        verify_challenge_response(&their_proof, &nonce, &binding, receiver).map_err(refused)?;
        let their_nonce: [u8; CHALLENGE_NONCE_BYTES] = their_nonce.try_into().expect("split at the nonce size");
        tls.write_all(&respond_to_challenge(key, &their_nonce, &binding).encode_to_wire()).await?;
        tls.flush().await?;
        Ok(split_tls(tls))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "relayed stream TLS handshake timed out"))?
}

/// The receiver's end: TLS server with our node certificate; we prove our address and learn the
/// opener's from its proof.
pub async fn secure_as_receiver(stream: BulkStream, key: &SigningKey) -> io::Result<(NodeAddress, BulkStream)> {
    timeout(RELAYED_TLS_DEADLINE, async {
        let joined = tokio::io::join(stream.recv, stream.send);
        let acceptor = TlsAcceptor::from(Arc::new(server_config(key)?));
        let mut tls = acceptor.accept(joined).await?;
        let binding = export_binding_server(tls.get_ref().1)?;
        let mut their_nonce = [0_u8; CHALLENGE_NONCE_BYTES];
        tls.read_exact(&mut their_nonce).await?;
        let nonce = fresh_challenge_nonce();
        let mut answer = nonce.to_vec();
        answer.extend_from_slice(&respond_to_challenge(key, &their_nonce, &binding).encode_to_wire());
        tls.write_all(&answer).await?;
        tls.flush().await?;
        let mut their_proof = [0_u8; ChallengeResponse::WIRE_SIZE];
        tls.read_exact(&mut their_proof).await?;
        let their_proof = ChallengeResponse::decode_from_wire(&their_proof).map_err(refused)?;
        let opener = NodeAddress::from_pubkey(&their_proof.pubkey);
        verify_challenge_response(&their_proof, &nonce, &binding, &opener).map_err(refused)?;
        Ok((opener, split_tls(tls)))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "relayed stream TLS handshake timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (BulkStream, BulkStream) {
        let (a, b) = tokio::io::duplex(1 << 16);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        (BulkStream { send: Box::new(aw), recv: Box::new(ar) }, BulkStream { send: Box::new(bw), recv: Box::new(br) })
    }

    /// The receiver learns the opener's real address; bytes go both ways and each half closes on its own.
    #[tokio::test]
    async fn both_ends_prove_their_nodes_and_carry_bytes_both_ways() {
        let opener_key = SigningKey::from_bytes(&[1; 32]);
        let receiver_key = SigningKey::from_bytes(&[2; 32]);
        let receiver_addr = NodeAddress::from_pubkey(&receiver_key.verifying_key());
        let (near, far) = pair();
        let serving = tokio::spawn(async move {
            let (opener, mut stream) = secure_as_receiver(far, &receiver_key).await.unwrap();
            let mut ping = Vec::new();
            stream.recv.read_to_end(&mut ping).await.unwrap();
            stream.send.write_all(b"pong").await.unwrap();
            stream.send.shutdown().await.unwrap();
            (opener, ping)
        });
        let mut stream = secure_as_opener(near, &opener_key, &receiver_addr).await.unwrap();
        stream.send.write_all(b"ping").await.unwrap();
        stream.send.shutdown().await.unwrap();
        let mut pong = Vec::new();
        stream.recv.read_to_end(&mut pong).await.unwrap();
        let (opener, ping) = serving.await.unwrap();
        assert_eq!(opener, NodeAddress::from_pubkey(&opener_key.verifying_key()));
        assert_eq!((ping.as_slice(), pong.as_slice()), (b"ping".as_slice(), b"pong".as_slice()));
    }

    /// A node that is not the one the opener asked for cannot stand in for it.
    #[tokio::test]
    async fn the_opener_refuses_a_receiver_that_is_not_the_node_it_asked_for() {
        let opener_key = SigningKey::from_bytes(&[1; 32]);
        let impostor_key = SigningKey::from_bytes(&[3; 32]);
        let wanted = NodeAddress::from_pubkey(&SigningKey::from_bytes(&[2; 32]).verifying_key());
        let (near, far) = pair();
        tokio::spawn(async move {
            let _ = secure_as_receiver(far, &impostor_key).await;
        });
        let error = secure_as_opener(near, &opener_key, &wanted).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
    }
}
