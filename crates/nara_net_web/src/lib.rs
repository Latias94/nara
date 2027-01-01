//! Browser WebTransport and WebSocket transport adapters for Nara.
#![forbid(unsafe_code)]

pub use nara_net;

use nara_net::{
    drivers::BulkTransferLimits,
    reelback_core::{
        FallbackConfigError, ReconnectPolicy, transport_framing::MAX_AUTH_PAYLOAD_BYTES,
    },
};
use std::fmt;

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
    /// Shared fallback and Worker handshake deadline in positive WebIDL long milliseconds.
    pub connect_timeout_ms: u64,
    /// Same-origin copy of Reelback's `WORKER_SCRIPT_SOURCE` for CSP `worker-src` policies
    /// that disallow `blob:` URLs. `None` uses the embedded classic Worker.
    pub worker_script_url: Option<String>,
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
            worker_script_url: None,
            reconnect: ReconnectPolicy::default(),
            hidden_resync_threshold_us: 1_500_000,
            limits: BulkTransferLimits::default(),
        }
    }
}

impl fmt::Debug for BrowserConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserConnectConfig")
            .field("candidates", &self.candidates)
            .field("auth_payload_bytes", &self.auth_payload.len())
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("worker_script_url", &self.worker_script_url)
            .field("reconnect", &self.reconnect)
            .field(
                "hidden_resync_threshold_us",
                &self.hidden_resync_threshold_us,
            )
            .field("limits", &self.limits)
            .finish()
    }
}

/// Permanent configuration errors reported before any Worker is started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserConnectError {
    InvalidTimeout,
    AuthPayloadTooLarge,
    EmptyWorkerScriptUrl,
    InvalidCandidateUrl { candidate_index: usize },
    Fallback(FallbackConfigError),
}

impl fmt::Display for BrowserConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTimeout => write!(f, "connect_timeout_ms must be in 1..={}", i32::MAX),
            Self::AuthPayloadTooLarge => {
                write!(f, "auth_payload exceeds {MAX_AUTH_PAYLOAD_BYTES} bytes")
            }
            Self::EmptyWorkerScriptUrl => f.write_str("worker_script_url must not be blank"),
            Self::InvalidCandidateUrl { candidate_index } => {
                write!(f, "invalid URL for browser candidate {candidate_index}")
            }
            Self::Fallback(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for BrowserConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fallback(error) => Some(error),
            _ => None,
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
pub use connect::{BrowserEndpoint, BrowserTransportFactory, connect};
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use reelback_webtransport_web::WORKER_SCRIPT_SOURCE;

#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
impl BrowserCandidate {
    // Reject invalid authorities before cloning the payload or starting a Worker.
    // The browser remains responsible for full URL normalization and IDNA.
    fn dialable(&self) -> bool {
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

#[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
impl BrowserConnectConfig {
    fn validate_for_dial(&self) -> Result<u32, BrowserConnectError> {
        if !(1..=i32::MAX as u64).contains(&self.connect_timeout_ms) {
            return Err(BrowserConnectError::InvalidTimeout);
        }
        if self.auth_payload.len() > MAX_AUTH_PAYLOAD_BYTES {
            return Err(BrowserConnectError::AuthPayloadTooLarge);
        }
        if self
            .worker_script_url
            .as_ref()
            .is_some_and(|url| url.trim().is_empty())
        {
            return Err(BrowserConnectError::EmptyWorkerScriptUrl);
        }
        for (candidate_index, candidate) in self.candidates.iter().enumerate() {
            if !candidate.dialable() {
                return Err(BrowserConnectError::InvalidCandidateUrl { candidate_index });
            }
        }
        Ok(self.connect_timeout_ms as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> BrowserConnectConfig {
        BrowserConnectConfig::new(
            vec![
                BrowserCandidate::WebTransport {
                    url: "https://example.invalid/".into(),
                    server_certificate_hashes: vec![],
                },
                BrowserCandidate::WebSocket {
                    url: "ws://example.invalid/".into(),
                },
                BrowserCandidate::WebSocket {
                    url: "wss://example.invalid/".into(),
                },
            ],
            vec![42, 7, 19],
        )
    }

    #[test]
    fn validates_worker_timer_auth_and_script_before_dial() {
        let mut config = config();
        assert_eq!(config.worker_script_url, None);
        let debug = format!("{config:?}");
        assert!(debug.contains("auth_payload_bytes: 3"));
        assert!(!debug.contains("[42, 7, 19]"));
        for timeout in [0, i32::MAX as u64 + 1, u64::MAX] {
            config.connect_timeout_ms = timeout;
            assert_eq!(
                config.validate_for_dial(),
                Err(BrowserConnectError::InvalidTimeout)
            );
        }
        config.auth_payload.resize(MAX_AUTH_PAYLOAD_BYTES, 0);
        config.worker_script_url = Some("/worker.js".into());
        for timeout in [1, i32::MAX as u32] {
            config.connect_timeout_ms = u64::from(timeout);
            assert_eq!(config.validate_for_dial(), Ok(timeout));
        }
        for url in ["", " \t"] {
            config.worker_script_url = Some(url.into());
            assert_eq!(
                config.validate_for_dial(),
                Err(BrowserConnectError::EmptyWorkerScriptUrl)
            );
        }
        config.worker_script_url = None;
        config.auth_payload.push(0);
        assert_eq!(
            config.validate_for_dial(),
            Err(BrowserConnectError::AuthPayloadTooLarge)
        );
    }

    #[test]
    fn rejects_invalid_authorities_and_urls_before_worker_allocation() {
        for (index, url) in [
            (0, "ws://example.invalid"),
            (0, "https://"),
            (0, "https:///path"),
            (1, "https://example.invalid"),
            (1, "ws://"),
            (1, "ws:///"),
            (1, "ws://host:65536"),
            (1, "ws://[::1"),
            (1, "ws://a@b"),
            (2, "wss://:443"),
            (2, "ws://a b"),
            (2, "wss://example.invalid/#fragment"),
            (2, "wss://example.invalid/\x00"),
        ] {
            let mut config = config();
            match &mut config.candidates[index] {
                BrowserCandidate::WebTransport { url: target, .. }
                | BrowserCandidate::WebSocket { url: target } => *target = url.into(),
            }
            assert_eq!(
                config.validate_for_dial(),
                Err(BrowserConnectError::InvalidCandidateUrl {
                    candidate_index: index
                }),
                "{url}"
            );
        }
        let valid = BrowserConnectConfig::new(
            vec![
                BrowserCandidate::WebTransport {
                    url: "https://host:443/path".into(),
                    server_certificate_hashes: vec![],
                },
                BrowserCandidate::WebSocket {
                    url: "wss://[::1]:443/a?q=1".into(),
                },
                BrowserCandidate::WebSocket {
                    url: "ws://localhost/path".into(),
                },
            ],
            vec![0; MAX_AUTH_PAYLOAD_BYTES],
        );
        assert_eq!(valid.validate_for_dial(), Ok(5000));
    }
}
