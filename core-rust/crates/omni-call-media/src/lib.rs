//! The call's media, led by the core (docs/decisions/call-media-in-core.md).

pub mod codec_health;
pub mod conductor;
pub mod config;
pub mod device_selection;
pub mod engine;
pub mod lease;
pub mod link;
pub mod native;
pub mod passport;
pub mod probe;

#[cfg(test)]
mod codec_health_tests;
#[cfg(test)]
mod conductor_fakes;
#[cfg(test)]
mod conductor_group_tests;
#[cfg(test)]
mod conductor_tests;
#[cfg(test)]
mod device_selection_tests;
#[cfg(test)]
mod passport_tests;
#[cfg(test)]
mod tests;

pub use conductor::group::{tag_hex, GroupLevels, GroupSender, SenderTag};
pub use conductor::share_sound::ShareSound;
pub use conductor::{
    CallSetup, CallSound, Conductor, DegradeKey, MediaSnapshot, PreferenceError, SendTarget,
    StartError, StartOptions, Timings, VideoSourceKind, VideoSourceRequest, VideoWant,
};
pub use lease::{LeaseError, PushOutcome, ReceiverLease, SenderLease};
pub use link::{CallLink, Clock, SystemClock};
