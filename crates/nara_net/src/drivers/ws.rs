//! Native WebSocket on the caller's Tokio runtime.
use super::{BulkTransferLimits, FramedEndpoint};
use reelback_core::{AuthHook, ClientAsDriver, SessionId};
pub use reelback_ws::{
    WebSocketClientDriver, WebSocketConfig, WebSocketError, WebSocketServerDriver,
};
use std::net::SocketAddr;
use tokio::runtime::Handle;

pub type NaraWsServer = FramedEndpoint<WebSocketServerDriver>;
pub type NaraWsClient = FramedEndpoint<ClientAsDriver<WebSocketClientDriver>>;
impl NaraWsServer {
    pub fn bind<A: AuthHook + Send + 'static>(
        addr: SocketAddr,
        auth: A,
        config: WebSocketConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebSocketError> {
        let driver = WebSocketServerDriver::bind(addr, config, auth, rt)?;
        Ok(Self::wrap(driver, limits))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.driver.local_addr()
    }
}
impl NaraWsClient {
    pub fn connect(
        url: impl Into<String>,
        auth: Vec<u8>,
        config: WebSocketConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebSocketError> {
        Ok(Self::wrap(
            ClientAsDriver::new(WebSocketClientDriver::connect(
                url.into(),
                auth,
                config,
                rt,
            )?),
            limits,
        ))
    }
    pub fn session_id(&self) -> SessionId {
        self.driver.session_id()
    }
}
