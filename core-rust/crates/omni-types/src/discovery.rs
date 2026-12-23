use serde::{Deserialize, Serialize};

use crate::TransportMode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalingRouteCandidateV1 {
    pub version: u16,
    pub dial_addr: String,
    #[serde(default)]
    pub transport_mode: TransportMode,
    pub source: String,
    pub priority: u8,
    pub expires_at_unix_ms: i64,
}
