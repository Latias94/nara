//! Room protocols and opt-in prediction hosts.
pub mod arena;
pub mod authoritative;
#[cfg(feature = "relay")]
pub mod relay;
#[cfg(feature = "rollback")]
pub mod settlement;
pub use arena::*;
pub use authoritative::*;
#[cfg(feature = "relay")]
pub use relay::*;
#[cfg(feature = "rollback")]
pub use settlement::*;
#[cfg(all(test, feature = "rollback"))]
mod host_tests;
