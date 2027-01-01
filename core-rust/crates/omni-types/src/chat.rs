use serde::{Deserialize, Serialize};

use crate::{AttachmentMediaProtectionMode, AttachmentOfferV1, AttachmentRecord, CallHistoryEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Queued,
    Sending,
    Sent,
    Delivered,
    Retrying,
    Failed,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub body: String,
    pub status: MessageStatus,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendTextRequest {
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub body: String,
    /// The message this one answers, in the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAttachmentRequest {
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub body: String,
    pub source_file_path: String,
    pub display_file_name: Option<String>,
    pub media_protection_mode: AttachmentMediaProtectionMode,
    /// «Фото» rather than «Файл»: re-encode and show it in the chat.
    #[serde(default)]
    pub as_photo: bool,
    /// A voice message: the file is an Ogg/Opus recording, shown as one.
    #[serde(default)]
    pub as_voice: bool,
    /// A round video message: the file is a short MP4 recording, shown as one.
    #[serde(default)]
    pub as_video_note: bool,
    /// A video, shown by its frame and played in the chat: the file goes as it is, this says what it
    /// is shown as (kind `video`; the frame any small picture, the core makes the preview of it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<crate::AttachmentPresentationV1>,
    /// The message this one answers, in the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// One file of a send of several (`SendAttachmentsRequest`, a group's `send_group_attachments`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingFile {
    pub source_file_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_file_name: Option<String>,
    /// «Фото» rather than «Файл»: re-encoded and shown in the chat; photos and files go as
    /// separate albums.
    #[serde(default)]
    pub as_photo: bool,
    /// A video shown in the chat, as in [`SendAttachmentRequest`]; it goes with the photos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<crate::AttachmentPresentationV1>,
}

impl OutgoingFile {
    /// Shown in the chat as a picture is, not as a file line.
    pub fn is_shown(&self) -> bool {
        self.as_photo || self.video.is_some()
    }
}

/// Several files at once (docs/decisions/multi-file-messages.md): albums of up to 12, photos apart
/// from files; the caption and the answer go with the first file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAttachmentsRequest {
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub body: String,
    pub files: Vec<OutgoingFile>,
    pub media_protection_mode: AttachmentMediaProtectionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// What became of a send of several files. A send where nothing went is an error, not this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAttachmentsOutcome {
    /// The places in the request of the files that went, in the order they went.
    pub sent: Vec<usize>,
    /// The file the send stopped at, and why; the ones after it were not tried. None when all went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<SendAttachmentsStop>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendAttachmentsStop {
    /// Its place in the request.
    pub file: usize,
    pub reason: crate::OmniError,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessageRecord {
    pub id: String,
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub direction: ChatDirection,
    pub body: String,
    pub status: MessageStatus,
    pub remote_delivered_at_unix_ms: Option<i64>,
    pub created_at_unix_ms: i64,
    pub updated_at_unix_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_history_event: Option<CallHistoryEvent>,
    /// The line came back from the contact's copy of the chat after a restore, not from its author's
    /// own send («со слов собеседника», account-recovery-from-friends.md Б2).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub told_by_contact: bool,
    /// The message this one answers, as its quote shows it; none when it is not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<MessageReplyPreview>,
    /// The emoji on it, most used first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<MessageReactionView>,
    /// It is pinned in its conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

/// One chat on the storage screen: its lines and the files kept here for it, by kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChatStorageView {
    pub dialog_key: String,
    pub lines: i64,
    pub text_bytes: i64,
    pub attachments: i64,
    pub media_bytes: i64,
    pub voice_bytes: i64,
    pub file_bytes: i64,
    /// How long this chat keeps its messages, in days (0: always); `None`: as every chat does.
    pub history_days: Option<u32>,
}

/// A change of how long things are kept, in days (0: always).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum RetentionChangeV1 {
    /// Messages of every chat without a term of its own.
    History { days: u32 },
    /// Received files.
    Files { days: u32 },
    /// One chat's messages; `None`: as every chat does.
    Chat { dialog_key: String, days: Option<u32> },
    /// How much files, photos and voice messages may take here (0: any); past it the oldest received
    /// ones go.
    Room { max_bytes: u64 },
    /// Whether the oldest received ones go when the disk runs low.
    LowDisk { on: bool },
}

/// What a [`RetentionChangeV1`] takes right away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionPreviewView {
    pub lines: i64,
    pub files: ChatFilesView,
}

/// What the storage screen shows (docs/decisions/storage-growth.md §3.2): the profile's database and
/// files, the chats largest first, and the disk's free space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct StorageOverviewView {
    /// The database file, its free pages included.
    pub database_bytes: i64,
    /// Free bytes on the disk the profile lives on; `None` where the platform does not say.
    pub disk_free_bytes: Option<u64>,
    /// They are few: photos and videos are not fetched by themselves.
    pub disk_low: bool,
    pub chats: Vec<ChatStorageView>,
    /// How long messages and received files are kept, in days (0: always).
    pub history_days: u32,
    pub files_days: u32,
    /// How much files, photos and voice messages may take (0: any).
    pub max_file_bytes: u64,
    /// The oldest received ones go when the disk runs low.
    pub files_on_low_disk: bool,
    /// The largest files kept here.
    pub largest: Vec<KeptFileView>,
}

/// One of the largest files kept here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptFileView {
    pub message_id: String,
    pub dialog_key: String,
    pub name: String,
    pub size_bytes: i64,
    pub message_at_unix_ms: i64,
}

/// What a conversation's view reads besides its lines: pins and deletions change no line's time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageActionsView {
    /// Grows with every deletion and pin of any conversation.
    pub mark: i64,
    /// Pinned messages, the latest pinned first.
    pub pinned: Vec<MessageReplyPreview>,
    /// The newest lines deleted here.
    pub deleted: Vec<String>,
    /// Up to when the chat was cleared here (0: never). When it moves, an open view reads the chat anew.
    pub cleared_up_to_unix_ms: i64,
}

/// What deleting a chat's files, or clearing it, takes from this disk: told before it is done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ChatFilesView {
    pub files: i64,
    pub bytes: i64,
    /// Of them, files that can be asked for again while the other side has them.
    pub again_files: i64,
    /// Of them, files with no other copy we know of.
    pub lost_files: i64,
    pub lost_bytes: i64,
}

/// A 1:1 chat cleared by one side, asking the other to clear its copy too: every line dated at or
/// before `up_to_unix_ms` (docs/decisions/storage-growth.md §3.2, maintainers' decision §6.2). Only the
/// other side's app carries it out; nothing can check that it did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatClearV1 {
    pub up_to_unix_ms: i64,
}

/// A message taken back by its author, from everyone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDeleteV1 {
    pub message_id: String,
    pub at_unix_ms: i64,
}

/// The other side has taken one of our chat actions (a deletion, a clear, a pin, a reaction): only this
/// settles it. A frame handed to a link may still be lost, and an action has no message to show that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ChatActionTakenV1 {
    Deletion { message_id: String },
    Clear { up_to_unix_ms: i64 },
    Pin { message_id: String, at_unix_ms: i64 },
    Reaction { message_id: String, at_unix_ms: i64 },
}

/// A message pinned or unpinned in its conversation; the latest by `at_unix_ms` stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagePinV1 {
    pub message_id: String,
    pub pinned: bool,
    pub at_unix_ms: i64,
}

/// One emoji on a message, as its chip shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReactionView {
    pub emoji: String,
    pub count: usize,
    pub mine: bool,
    /// Who put it, in a group: accounts as stored, names as a view shows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub who: Vec<String>,
}

/// A person's reaction to a message; an empty `emoji` takes it away. A person has one on a message,
/// and the latest by `at_unix_ms` stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionV1 {
    pub message_id: String,
    pub emoji: String,
    pub at_unix_ms: i64,
}

/// The answered message as a quote shows it. Read from this device's own copy of it, never from what
/// the answer's author says it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageReplyPreview {
    pub message_id: String,
    pub from_me: bool,
    /// A group member's name; empty in a 1:1 chat, where the other side is known.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    /// How it began, or its file's name.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMessagesRequest {
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMessagesResponse {
    #[serde(rename = "peer_addr", alias = "peer_key", alias = "dialog_key")]
    pub dialog_key: String,
    pub messages: Vec<ChatMessageRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMessagesPageRequest {
    pub dialog_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_created_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_message_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListMessagesPageResponse {
    pub dialog_key: String,
    pub messages: Vec<ChatMessageRecord>,
    pub has_older: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_loaded_created_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_loaded_message_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatThreadListRefreshSummary {
    pub thread_count: usize,
    pub last_contact_updated_at_unix_ms: Option<i64>,
    pub last_dialog_link_updated_at_unix_ms: Option<i64>,
    pub last_public_profile_updated_at_unix_ms: Option<i64>,
    pub last_message_updated_at_unix_ms: Option<i64>,
    pub last_attachment_updated_at_unix_ms: Option<i64>,
    /// When a chat was last read here: reading moves the list's unread counters, nothing else does.
    #[serde(default)]
    pub last_read_mark_updated_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactsRefreshSummary {
    pub contact_count: usize,
    pub last_contact_updated_at_unix_ms: Option<i64>,
    pub last_public_profile_updated_at_unix_ms: Option<i64>,
    pub last_presence_updated_at_unix_ms: Option<i64>,
    pub last_verification_updated_at_unix_ms: Option<i64>,
    pub last_identity_observation_updated_at_unix_ms: Option<i64>,
    /// When the devices we know of any contact last changed (a bundle came or went, a device was revoked).
    pub last_contact_devices_updated_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedDevicesRefreshSummary {
    pub device_count: usize,
    pub last_device_updated_at_unix_ms: Option<i64>,
    pub last_role_updated_at_unix_ms: Option<i64>,
    pub last_revocation_updated_at_unix_ms: Option<i64>,
    pub last_sync_diagnostics_updated_at_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntityRevisionSnapshot {
    pub entity_id: String,
    pub revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReceiptV1 {
    pub message_id: String,
    pub delivered_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTextV1 {
    pub message_id: String,
    pub body: String,
    pub created_at_unix_ms: i64,
    /// The message this one answers, in the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// What one of our own devices sent to a contact, so our other devices show it in that chat too
/// (docs/decisions/multi-device-equal-nodes.md). Travels only between devices of one account;
/// `contact_account_id` names the chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentTranscriptV1 {
    pub contact_account_id: String,
    pub message_id: String,
    pub body: String,
    pub created_at_unix_ms: i64,
    /// The file the message carries. The receiving device fetches it from the device that sent this
    /// copy, never from the contact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentOfferV1>,
    /// The message this one answers, in the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// The account took one of its devices back (docs/decisions/multi-device-equal-nodes.md). The
/// statement is signed by the account's working key and checked by whoever applies it, so it
/// travels as the serialized `omni_crypto::DeviceRevocationV1` (this crate does not know the key
/// types) and is valid whoever hands it over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRevocationSyncV1 {
    pub revocation_json: String,
}

/// The account moved to a new working key (docs/decisions/multi-device-equal-nodes.md, «Переезд при
/// краже рабочего ключа»). `move_json` is the serialized `omni_crypto::AccountKeyMoveV1` — the master
/// vouches for the new key, so it is valid whoever hands it over. `working_seed_hex` is the new
/// working key itself and goes ONLY to the owner's own kept devices, never to a contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountKeyMoveSyncV1 {
    pub move_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_seed_hex: Option<String>,
}

/// Our contacts as one of our devices knows them, for our other devices
/// (docs/decisions/multi-device-equal-nodes.md, «Синхронизация контактов»). Travels only between
/// devices of one account. Each entry is the whole state of one contact — state, not an event — so a
/// device that was away for any time catches up from whichever of our devices it meets.
/// `through_seq` is the sender's position in its own list of changes; the receiver acknowledges it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSyncV1 {
    pub entries: Vec<ContactSyncEntryV1>,
    pub through_seq: u64,
}

/// One contact. The relationship and the name are versioned apart: a rename never brings a removed
/// contact back. Versions are counters, not clocks; a tie goes to the writer device id, and for the
/// relationship a removal beats a block beats an approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSyncEntryV1 {
    pub account_id: String,
    /// `approved`, `blocked` or `removed`.
    pub state: String,
    pub state_version: u64,
    pub state_writer: String,
    pub petname: String,
    pub petname_version: u64,
    pub petname_writer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The contact's devices (serialized `omni_crypto::PrekeyBundle`, certificate chain included,
    /// one-time prekey left out): what a device that never met the contact needs to reach it. Each is
    /// checked against its own certificate by whoever stores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bundles_json: Vec<String>,
}

/// The account passport between its owner and a holder (docs/decisions/account-recovery-from-friends.md,
/// Б1). The passport itself is sealed under the account's secret: the holder keeps it by `locator_hex`
/// and never reads it. Only a device of the owner's account is answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AccountPassportMessageV1 {
    /// Owner → holder: keep this (the newest version replaces the one held). `mark_secret_hex` seals
    /// the holder's mark at the couriers, by which a restored device finds it.
    Store {
        locator_hex: String,
        version: i64,
        sealed_b64: String,
        mark_secret_hex: String,
    },
    /// Holder → owner: kept `version`.
    Stored { locator_hex: String, version: i64 },
    /// A device of the owner → holder: what do you keep under `locator_hex`?
    Fetch { locator_hex: String },
    /// Holder → that device: what it keeps (`version` 0 and empty `sealed_b64`: nothing).
    Blob {
        locator_hex: String,
        version: i64,
        sealed_b64: String,
    },
}

/// History sync of a 1:1 chat between two devices that both hold it — two devices of ours, or (for a
/// device restored from the phrase) ours and the contact's (docs/decisions/group-history-sync.md,
/// account-recovery-from-friends.md Б2). Lines are compared by fingerprint, first per chat, then per
/// bucket (the first byte of a line id's hash); only the lines of buckets that differ travel.
/// `chat_account_id` names the chat by its other party as the sender sees it: a contact's account
/// between our devices, the receiver's own account from a contact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HistorySyncMessageV1 {
    /// The chats the sender holds, each with its line count and fingerprint.
    Summary { chats: Vec<HistoryChatSummaryV1> },
    /// One chat's bucket fingerprints. The receiver sends the lines of the buckets that differ; with
    /// `answer` it also sends its own buckets, so the lines go both ways.
    Buckets {
        chat_account_id: String,
        buckets_hex: Vec<String>,
        answer: bool,
        /// The horizon the buckets were counted from: lines dated at or before it are left out
        /// (docs/decisions/storage-growth.md §3.3). Absent: none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        horizon_unix_ms: Option<i64>,
    },
    /// Lines of one chat (newest first).
    Lines {
        chat_account_id: String,
        lines: Vec<HistoryLineV1>,
        /// Between our devices: up to where the sender has read the chat, so a line nobody has read yet
        /// comes unread. Absent: from a contact, or from a version that does not say.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_through_unix_ms: Option<i64>,
    },
    /// Lines our other device deleted, as versions before `State` say it. Our own devices only.
    Deleted { message_ids: Vec<String> },
    /// What was done in chats on our other device, in the order it was done, up to `through_seq` of its
    /// changes (docs/decisions/own-devices-chat-state.md). Our own devices only.
    State { items: Vec<ChatStateItemV1>, through_seq: i64 },
    /// Taken up to `through_seq`.
    StateTaken { through_seq: i64 },
}

/// One thing done in a chat, as it stands now. A 1:1 chat is named by the contact's account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChatStateItemV1 {
    Deleted(MessageDeleteV1),
    Pin {
        chat_account_id: String,
        #[serde(flatten)]
        pin: MessagePinV1,
    },
    /// Of a 1:1 chat's line, ours or the contact's.
    Reaction {
        reactor_account_id: String,
        #[serde(flatten)]
        reaction: ReactionV1,
    },
    /// The chat was cleared for both: by the contact, or by us on one of our devices.
    ClearedForBoth { chat_account_id: String, up_to_unix_ms: i64 },
    /// The person left the group, with every device of theirs, or took an invitation back into it.
    Group { group_id: String, left: bool, at_unix_ms: i64 },
    /// `chat`: the contact's account, or `group:` and the group's id.
    Read { chat: String, through_unix_ms: i64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryChatSummaryV1 {
    pub chat_account_id: String,
    pub count: u64,
    pub root_hex: String,
    /// The horizon the fingerprint was counted from: the sender's own, raised to the receiver's if it
    /// knows it. Lines dated at or before it are left out (docs/decisions/storage-growth.md §3.3).
    /// Absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_unix_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryLineV1 {
    pub message_id: String,
    /// The account that wrote it: ours or the chat's other party.
    pub author_account_id: String,
    pub body: String,
    pub created_at_unix_ms: i64,
    /// A file or photo line: its offer, so the taker can fetch the file from the device that sent
    /// the line (which serves its copy to the chat's accounts only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentOfferV1>,
    /// The message this one answers, in the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// Where a device posts its beacons and where it looks for others' — the couriers it uses, by URL
/// (docs/decisions/courier-metadata-and-quota.md, step 6). A contact's device posts a pair's beacon
/// where we look and looks where we post. `read` holds every courier the device looks at — the ones
/// it posts to too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CourierSetV1 {
    pub publish: Vec<String>,
    pub read: Vec<String>,
}

/// The receiving device has applied everything up to `through_seq` of the sender's changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSyncAckV1 {
    pub through_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSessionState {
    Connected,
    Reconnecting,
    Paused,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSessionInteractionKind {
    Keepalive,
    Message,
    Receipt,
    Session,
    Approval,
    Verification,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub is_open_lease: bool,
    pub auto_reconnect_paused: bool,
    pub session_state: ChatSessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_interaction_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_interaction_kind: Option<ChatSessionInteractionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_confirmed_keepalive_at_unix_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_round_trip_ms: Option<i64>,
    /// Which of the contact's devices the live link goes to (its device id) — a contact with a laptop
    /// and a PC is one chat, and «4 мс» means little until it says which of them answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_device_id: Option<String>,
    /// How many devices the contact has (not revoked) that we know of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_device_count: Option<u32>,
}
