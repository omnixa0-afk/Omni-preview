pub const PUBLIC_DESCRIPTOR_VERSION_V1: u16 = 1;
pub const CONTACT_VERIFICATION_PAYLOAD_VERSION_V1: u16 = 1;
pub const MY_VERIFICATION_PAYLOAD_VERSION_V1: u16 = 1;
pub const IMPORTABLE_CONTACT_PAYLOAD_VERSION_V1: u16 = 1;
pub const ACCOUNT_CRYPTO_DESCRIPTOR_VERSION_V1: u16 = 1;
pub const DEVICE_CRYPTO_DESCRIPTOR_VERSION_V1: u16 = 1;
pub const PREKEY_BUNDLE_VERSION_V1: u16 = 1;
pub const SESSION_BOOTSTRAP_MESSAGE_VERSION_V1: u16 = 1;
pub const PUBLIC_PROFILE_DESCRIPTOR_SYNC_VERSION_V1: u16 = 1;
pub const PUBLIC_PROFILE_AVATAR_SYNC_VERSION_V1: u16 = 1;
pub const PUBLIC_PROFILE_AVATAR_MIME_TYPE_JPEG: &str = "image/jpeg";
/// The most bytes one event can carry in base64: the event goes sealed, in hex, in one mesh frame of
/// 64 KB, so they take ×8/3 on the wire, and the envelope around them needs its room too.
pub const EVENT_BINARY_MAX_BYTES: usize = 22 * 1024;
pub const PUBLIC_PROFILE_AVATAR_MAX_BYTES: usize = EVENT_BINARY_MAX_BYTES;
pub const SESSION_HELLO_PREKEY_BUNDLE_JSON_MAX_BYTES: usize = 64 * 1024;
pub const VERIFICATION_PAYLOAD_JSON_MAX_BYTES: usize = 64 * 1024;
pub const CHAT_MESSAGE_ID_MAX_BYTES: usize = 128;
pub const CHAT_BODY_MAX_BYTES: usize = 16 * 1024;
pub const ENCRYPTED_PAYLOAD_CIPHERTEXT_MAX_BYTES: usize = 128 * 1024;
pub const CONTROL_PLANE_WIRE_ENVELOPE_MAX_BYTES: usize = 256 * 1024;
/// A sealed account passport (docs/decisions/account-recovery-from-friends.md): one event, one frame.
pub const ACCOUNT_PASSPORT_SEALED_MAX_BYTES: usize = EVENT_BINARY_MAX_BYTES;
/// A file name of 255 characters, what Windows takes: up to four bytes each. It was 255 bytes, and a group
/// refused a Cyrillic name longer than 127 letters.
pub const ATTACHMENT_FILE_NAME_MAX_BYTES: usize = 255 * 4;
pub const ATTACHMENT_FILE_SIZE_MAX_BYTES: i64 = 2 * 1024 * 1024 * 1024 * 1024;
pub const CALL_PARTICIPANT_COUNT_V1: usize = 2;
pub const CALL_ID_MAX_BYTES: usize = 128;
