//! Reelback rooms, typed replication and deterministic fixed-step rollback.
#![forbid(unsafe_code)]

#[cfg(feature = "rooms")]
pub mod drivers;
mod error;
#[cfg(feature = "rollback")]
pub mod input;
#[cfg(feature = "rollback")]
pub use nara_input;
#[cfg(feature = "rollback")]
pub mod participant;
#[cfg(feature = "rollback")]
pub mod portable;
#[cfg(feature = "ecs")]
pub mod presentation;
#[cfg(feature = "rollback")]
pub mod rollback;
#[cfg(feature = "rooms")]
pub mod rooms;
#[cfg(feature = "rooms")]
pub mod schema;
#[cfg(feature = "rollback")]
pub mod sync_test;
pub mod telemetry;
pub mod timeline;

pub use error::NetError;
#[cfg(feature = "rooms")]
pub use {reelback, reelback_core};

pub mod prelude {
    pub use crate::NetError;
    #[cfg(feature = "rooms")]
    pub use crate::drivers::{BulkSendStatus, FramedEndpoint};
    #[cfg(all(feature = "udp", not(target_family = "wasm")))]
    pub use crate::drivers::{NaraUdpClient, NaraUdpServer};
    #[cfg(all(feature = "webtransport", not(target_family = "wasm")))]
    pub use crate::drivers::{NaraWebTransportClient, NaraWebTransportServer};
    #[cfg(all(feature = "ws", not(target_family = "wasm")))]
    pub use crate::drivers::{NaraWsClient, NaraWsServer};
    #[cfg(feature = "rooms")]
    pub use crate::schema::{HostManifest, NetMode, NetProjectionRegistry};
    #[cfg(feature = "rollback")]
    pub use crate::{
        input::{NaraInputPredictor, NetworkInput, QuantizedInputFrame},
        rollback::{
            NaraEffect, NaraSimulation, NaraSnapshot, RollbackAdmissionPolicy, RollbackFrameBudget,
            RollbackLocal, RollbackPlan, RollbackPlanAudit, RollbackTracked, RollbackWorldRunner,
            StagedEffects,
        },
        rooms::ArenaHost,
    };
}
