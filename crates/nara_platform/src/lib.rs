//! Host-pumped, asynchronous platform capabilities. Only data crosses into ECS.
#![forbid(unsafe_code)]
mod achievement;
mod adapter;
mod capability;
pub mod cloud;
mod event;
mod host;
mod identity;
mod lobby;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
mod outbox;
mod presence;
mod queue;
pub use achievement::*;
pub use adapter::*;
pub use capability::*;
pub use cloud::*;
pub use event::*;
pub use host::*;
pub use identity::*;
pub use lobby::*;
pub use outbox::*;
pub use presence::*;
pub use queue::*;
#[cfg(test)]
mod tests;
