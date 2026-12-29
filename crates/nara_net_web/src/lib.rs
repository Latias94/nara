//! Browser WebTransport and WebSocket transport adapters for Nara.
#![forbid(unsafe_code)]

pub use nara_net;

use nara_net::{drivers::BulkTransferLimits, reelback_core::ReconnectPolicy};

/// Candidates are attempted in order. Certificate hashes apply only to WT.
#[derive(Clone, Debug)]
pub enum BrowserCandidate {
    WebTransport {
        url: String,
        server_certificate_hashes: Vec<[u8; 32]>,
    },
    WebSocket {
        url: String,
    },
}
#[derive(Clone)]
pub struct BrowserConnectConfig {
    pub candidates: Vec<BrowserCandidate>,
    pub auth_payload: Vec<u8>,
    pub connect_timeout_ms: u64,
    pub reconnect: ReconnectPolicy,
    pub hidden_resync_threshold_us: u64,
    pub limits: BulkTransferLimits,
}
impl BrowserConnectConfig {
    pub fn new(candidates: Vec<BrowserCandidate>, auth_payload: Vec<u8>) -> Self {
        Self {
            candidates,
            auth_payload,
            connect_timeout_ms: 5000,
            reconnect: ReconnectPolicy::default(),
            hidden_resync_threshold_us: 1_500_000,
            limits: BulkTransferLimits::default(),
        }
    }
}
#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
mod visibility;
#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
pub use visibility::{BrowserVisibility, BrowserVisibilityHandle};
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod connect;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use connect::{BrowserEndpoint, connect};
