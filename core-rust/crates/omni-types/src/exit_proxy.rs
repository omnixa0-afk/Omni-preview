use serde::{Deserialize, Serialize};

// The proxy through a contact's device (docs/architecture/friend-exit-proxy.md, stage 2): the two
// messages that set a tunnel session up, over the two devices' secure 1:1 session. The tunnel itself
// then runs inside their mesh link; its inner TLS takes only the certificates these fingerprints name.

/// The asking device A to the exit device C: open tunnel session `session_id_hex` for me. Answered by
/// an [`ExitSessionAnswerV1`]; past `expires_at_unix_ms` it is not answered at all (a replay of an old
/// request opens nothing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitSessionRequestV1 {
    /// 8 random bytes, hex: the session's id on the link (`TUNNEL_MAGIC` + id).
    pub session_id_hex: String,
    /// BLAKE3 of A's ephemeral tunnel certificate, hex (32 bytes).
    pub client_fingerprint_hex: String,
    pub expires_at_unix_ms: i64,
    pub sent_at_unix_ms: i64,
}

/// C's answer to an [`ExitSessionRequestV1`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitSessionAnswerV1 {
    pub session_id_hex: String,
    pub outcome: ExitSessionOutcome,
    /// BLAKE3 of C's ephemeral tunnel certificate, hex — only when accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_fingerprint_hex: Option<String>,
    pub sent_at_unix_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitSessionOutcome {
    /// C opened its end; A may dial the inner connection.
    Accepted,
    /// C's owner was asked and said no (or did not answer in time).
    Declined,
    /// C gives this device no exit (never did, or took it back).
    NoGrant,
    /// C cannot serve now (its exit is paused, its upstream is not set up).
    Unavailable,
}

/// C tells the device it granted (or took the grant back from) where it stands: `mode` `None` — no
/// exit. Sent on every change and again on every link, so a revocation made while A was offline still
/// reaches it; `sent_at_unix_ms` is when C's grant last CHANGED, so a re-send never overtakes a later
/// change. Only for the UI on A: C decides every session itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitGrantNoticeV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ExitGrantMode>,
    pub sent_at_unix_ms: i64,
}

/// How a device lets a contact's device out (the grant's mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitGrantMode {
    /// Every session is confirmed on this device first (the default).
    Ask,
    /// Sessions open without a question.
    Unattended,
}
