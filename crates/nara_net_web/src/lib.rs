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

#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
impl BrowserCandidate {
    // Reject invalid authorities before cloning the payload or starting a Worker.
    // The browser remains responsible for URL normalization and IDNA.
    fn dialable(&self, auth_bytes: usize) -> bool {
        if auth_bytes > nara_net::reelback_core::transport_framing::MAX_AUTH_PAYLOAD_BYTES {
            return false;
        }
        let target = match self {
            Self::WebTransport { url, .. } => url.strip_prefix("https://"),
            Self::WebSocket { url } => url
                .strip_prefix("wss://")
                .or_else(|| url.strip_prefix("ws://")),
        };
        let Some(target) = target else { return false };
        if target.contains(['#', '\\'])
            || target.contains(|c: char| c.is_control() || c.is_whitespace())
        {
            return false;
        }
        let authority = target.split(['/', '?']).next().unwrap_or_default();
        if authority.is_empty() || authority.contains('@') {
            return false;
        }
        let port = if let Some(ip) = authority.strip_prefix('[') {
            let Some((addr, suffix)) = ip.split_once(']') else {
                return false;
            };
            if addr.parse::<std::net::Ipv6Addr>().is_err() {
                return false;
            }
            suffix
        } else {
            let host = authority.split(':').next().unwrap_or_default();
            if host.is_empty() || host.contains(['[', ']', '<', '>', '^', '|']) {
                return false;
            }
            &authority[host.len()..]
        };
        port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok())
    }
}

#[test]
fn browser_dial_rejects_invalid_authorities_before_worker_allocation() {
    use nara_net::reelback_core::transport_framing::MAX_AUTH_PAYLOAD_BYTES;
    let ws = |url: &str| BrowserCandidate::WebSocket { url: url.into() };
    for url in [
        "ws://",
        "wss://:1",
        "ws://host:65536",
        "ws://[::1",
        "ws://a#b",
        "ws://a b",
        "ws://a@b",
        "https://host",
    ] {
        assert!(!ws(url).dialable(0), "{url}");
    }
    for url in ["wss://[::1]:443/a?q=1", "ws://localhost/path"] {
        assert!(ws(url).dialable(MAX_AUTH_PAYLOAD_BYTES));
        assert!(!ws(url).dialable(MAX_AUTH_PAYLOAD_BYTES + 1));
    }
    let wt = |url: &str| BrowserCandidate::WebTransport {
        url: url.into(),
        server_certificate_hashes: vec![],
    };
    assert!(!wt("https:///path").dialable(0));
    assert!(wt("https://host:443/path").dialable(0));
}
