use omni_types::CallDeclineReason;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CallIdRequest {
    pub(crate) call_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DeclineCallRequest {
    pub(crate) call_id: String,
    pub(crate) reason: CallDeclineReason,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SetLocalMicMutedRequest {
    pub(crate) call_id: String,
    pub(crate) is_muted: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct RealtimeMediaDialogRequest {
    pub(crate) dialog_key: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SetCallScreenControlRequest {
    pub(crate) call_id: String,
    pub(crate) granted: bool,
    /// Present: not a grant change but a sharer-side state report (locked / owner's hand / ready).
    #[serde(default)]
    pub(crate) sharer_state: Option<omni_types::ScreenControlSharerState>,
}

/// Our clipboard changed during a session with screen control (remote-control-v2.md §3): text, or
/// copied files (`drop_at`: dropped on the shared screen instead). A picture goes as raw bytes.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SendCallClipboardRequest {
    #[serde(default)]
    pub(crate) text: Option<String>,
    #[serde(default)]
    pub(crate) paths: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) drop_at: Option<[u16; 2]>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CallClipboardOfferRequest {
    pub(crate) offer_id: String,
    #[serde(default)]
    pub(crate) index: u32,
    #[serde(default)]
    pub(crate) offset: u64,
    #[serde(default)]
    pub(crate) folder: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct CallClipboardOpenedItem {
    pub(crate) reader: u64,
    pub(crate) size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ConfirmCallClipboardRequest {
    pub(crate) seq: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SetGroupCallScreenControlRequest {
    pub(crate) group_id: String,
    #[serde(default)]
    pub(crate) everyone: bool,
    #[serde(default)]
    pub(crate) members: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ScreenControlSendRequest {
    pub(crate) dialog_key: String,
    #[serde(default)]
    pub(crate) sharer: Option<String>,
    #[serde(default)]
    pub(crate) pointer: Option<[u16; 2]>,
    #[serde(default)]
    pub(crate) events: Vec<omni_protocol::ScreenInputEvent>,
}
