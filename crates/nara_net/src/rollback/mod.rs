//! Fixed-tick prediction, in-memory checkpoints, and confirmed-state comparison.
//!
//! All peers use the same fixed step, seat assignment, and deterministic fixed systems.
//! Register a game's mutable simulation state before starting a session. Drive the host's
//! input collection and presentation separately from fixed simulation.

mod config;
mod digest;
mod input_queue;
#[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
mod navigation;
#[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
mod physics;
mod scope;
mod session;
#[cfg(any(
    feature = "physics-2d",
    feature = "physics-3d",
    feature = "nav-2d",
    feature = "nav-3d"
))]
mod spatial;
mod world;

pub use config::RollbackConfig;
pub use digest::{CanonicalDigest, DesyncReport, SyncDigestRecord};
pub use input_queue::{RollbackInput, RollbackInputQueue};
pub use scope::{RollbackLocal, RollbackTracked};
pub use session::RollbackSession;
pub use world::{RollbackCheckpoint, RollbackRng, RollbackWorldRunner};
