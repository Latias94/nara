use crate::{BrowserCandidate, BrowserConnectConfig, BrowserVisibility, visibility::Visible};
use nara_net::{drivers::FramedEndpoint, reelback_core::*};
use reelback_webtransport_web::{
    PageVisibility, WebSocketWebConfig, WebSocketWebDriver, WebTransportWebConfig,
    WebTransportWebDriver, wasm_driver::BrowserDriver,
};

// The upstream controller signals both the threshold and Worker coalescing.
// BrowserVisibilityHandle groups those signals across ticks and racing attempts.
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
type Factory = Box<dyn FnMut(usize) -> Result<Box<dyn ClientTransport>, DisconnectReason>>;
pub type BrowserEndpoint = FramedEndpoint<ClientAsDriver<FallbackTransportDriver<Factory>>>;

/// Dial lazily on first poll. Only Reelback chooses the next candidate and
/// maps its private session into the outer generation used by NBK1.
pub fn connect(
    config: BrowserConnectConfig,
) -> Result<(BrowserEndpoint, BrowserVisibility), FallbackConfigError> {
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
    let attempts = page.clone();
    let dial: Factory = Box::new(move |index| {
        let candidate = config
            .candidates
            .get(index)
            .filter(|c| c.dialable(config.auth_payload.len()))
            .ok_or(DisconnectReason::TransportFault(
                TransportFaultKind::ConnectFailed,
            ))?;
        let auth = config.auth_payload.clone();
        let hidden_resync_threshold_us = config.hidden_resync_threshold_us;
        match candidate {
            BrowserCandidate::WebTransport {
                url,
                server_certificate_hashes,
            } => WebTransportWebDriver::connect(
                url.clone(),
                auth,
                WebTransportWebConfig {
                    server_certificate_hashes: server_certificate_hashes.clone(),
                    hidden_resync_threshold_us,
                    ..Default::default()
                },
            )
            .map(|driver| attempts.bind(driver)),
            BrowserCandidate::WebSocket { url } => WebSocketWebDriver::connect(
                url.clone(),
                auth,
                WebSocketWebConfig {
                    hidden_resync_threshold_us,
                    ..Default::default()
                },
            )
            .map(|driver| attempts.bind(driver)),
        }
        .map_err(|_| DisconnectReason::TransportFault(TransportFaultKind::ConnectFailed))
    });
    let fallback = FallbackTransportDriver::new(candidates, config.reconnect, dial)?;
    Ok((
        FramedEndpoint::wrap(ClientAsDriver::new(fallback), config.limits),
        page,
    ))
}
