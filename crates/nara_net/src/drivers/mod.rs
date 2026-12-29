//! Portable bulk transport and authenticated native drivers.
pub mod chunked_bulk;
pub use chunked_bulk::*;
#[cfg(all(feature = "udp", not(target_family = "wasm")))]
pub mod udp;
#[cfg(all(feature = "udp", not(target_family = "wasm")))]
pub use udp::*;
pub mod framed;
pub use framed::{BulkSendStatus, FramedEndpoint};
#[cfg(all(
    any(feature = "ws", feature = "webtransport"),
    not(target_family = "wasm")
))]
mod native;
#[cfg(all(feature = "ws", not(target_family = "wasm")))]
pub mod ws;
#[cfg(all(feature = "ws", not(target_family = "wasm")))]
pub use ws::*;
#[cfg(all(feature = "webtransport", not(target_family = "wasm")))]
pub mod webtransport;
#[cfg(all(feature = "webtransport", not(target_family = "wasm")))]
pub use webtransport::*;
