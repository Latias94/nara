use crate::{
    BrowserCandidate, BrowserConnectConfig, BrowserConnectError, BrowserVisibility,
    visibility::Visible,
};
use nara_net::{drivers::FramedEndpoint, reelback_core::*};
use reelback_webtransport_web::{
    PageVisibility, WebSocketWebConfig, WebSocketWebDriver, WebTransportWebConfig,
    WebTransportWebDriver, WebTransportWebError, wasm_driver::BrowserDriver,
};

// The upstream controller signals both the threshold and Worker coalescing.
// BrowserVisibility groups those signals across ticks and racing attempts.
impl<const WS: bool> Visible for BrowserDriver<WS> {
    fn visibility(&mut self, hidden: bool, now: Timestamp) {
        self.set_visibility(
            if hidden {
                PageVisibility::Hidden
            } else {
                PageVisibility::Visible
            },
            now,
        );
    }
    fn resync(&mut self) -> bool {
        self.take_foreground_resync_needed()
    }
}

/// Owns the validated inputs for lazy dials and reconnects.
pub struct BrowserTransportFactory {
    config: BrowserConnectConfig,
    handshake_timeout_ms: u32,
    page: BrowserVisibility,
}

impl TransportFactory for BrowserTransportFactory {
    type Transport = Box<dyn ClientTransport>;

    fn dial(&mut self, index: usize) -> Result<Self::Transport, DisconnectReason> {
        let candidate = self
            .config
            .candidates
            .get(index)
            .ok_or(DisconnectReason::LocalClose(0))?;
        let auth = self.config.auth_payload.clone();
        let hidden_resync_threshold_us = self.config.hidden_resync_threshold_us;
        let worker = self.config.worker_script_url.as_deref();
        match candidate {
            BrowserCandidate::WebTransport {
                url,
                server_certificate_hashes,
            } => {
                let config = WebTransportWebConfig {
                    handshake_timeout_ms: self.handshake_timeout_ms,
                    server_certificate_hashes: server_certificate_hashes.clone(),
                    hidden_resync_threshold_us,
                    ..Default::default()
                };
                match worker {
                    Some(script) => WebTransportWebDriver::connect_with_worker_url(
                        script,
                        url.clone(),
                        auth,
                        config,
                    ),
                    None => WebTransportWebDriver::connect(url.clone(), auth, config),
                }
                .map(|driver| self.page.bind(driver))
            }
            BrowserCandidate::WebSocket { url } => {
                let config = WebSocketWebConfig {
                    handshake_timeout_ms: self.handshake_timeout_ms,
                    hidden_resync_threshold_us,
                    ..Default::default()
                };
                match worker {
                    Some(script) => WebSocketWebDriver::connect_with_worker_url(
                        script,
                        url.clone(),
                        auth,
                        config,
                    ),
                    None => WebSocketWebDriver::connect(url.clone(), auth, config),
                }
                .map(|driver| self.page.bind(driver))
            }
        }
        .map_err(|error| match error {
            WebTransportWebError::BrowserError(_) => {
                DisconnectReason::TransportFault(TransportFaultKind::ConnectFailed)
            }
            // Stop locally if a future driver adds a constraint beyond validate_for_dial.
            WebTransportWebError::InvalidConfig(_) => DisconnectReason::LocalClose(0),
        })
    }
}

pub type BrowserEndpoint =
    FramedEndpoint<ClientAsDriver<FallbackTransportDriver<BrowserTransportFactory>>>;

/// Validate all candidates now and dial lazily on first poll. Only Reelback chooses the next
/// candidate and maps its private session into the outer generation used by NBK1.
pub fn connect(
    config: BrowserConnectConfig,
) -> Result<(BrowserEndpoint, BrowserVisibility), BrowserConnectError> {
    let handshake_timeout_ms = config.validate_for_dial()?;
    let candidates = config
        .candidates
        .iter()
        .map(|c| {
            CandidateSpec::new(
                match c {
                    BrowserCandidate::WebTransport { .. } => "webtransport",
                    BrowserCandidate::WebSocket { .. } => "websocket",
                },
                config.connect_timeout_ms,
            )
        })
        .collect();
    let page = BrowserVisibility::default();
    let limits = config.limits;
    let reconnect = config.reconnect;
    let dial = BrowserTransportFactory {
        config,
        handshake_timeout_ms,
        page: page.clone(),
    };
    let fallback = FallbackTransportDriver::new(candidates, reconnect, dial)
        .map_err(BrowserConnectError::Fallback)?;
    Ok((
        FramedEndpoint::wrap(ClientAsDriver::new(fallback), limits),
        page,
    ))
}
