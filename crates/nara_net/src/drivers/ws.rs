//! Native WebSocket on the caller's Tokio runtime.
use super::{BulkTransferLimits, FramedEndpoint, native::NativeServer};
use reelback_core::{AuthHook, SessionId};
pub use reelback_ws::{
    WebSocketClientDriver, WebSocketConfig, WebSocketError, WebSocketServerDriver,
};
use std::net::SocketAddr;
use tokio::runtime::Handle;

pub type NaraWsServer<A> = FramedEndpoint<NativeServer<WebSocketServerDriver, A>>;
pub type NaraWsClient = FramedEndpoint<WebSocketClientDriver>;
impl<A: AuthHook + Send + 'static> NaraWsServer<A> {
    pub fn bind(
        addr: SocketAddr,
        auth: A,
        config: WebSocketConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebSocketError> {
        let driver = WebSocketServerDriver::bind(addr, config, auth, rt)?;
        Ok(Self::wrap(NativeServer::new(driver), limits))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.driver.0.local_addr()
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
            WebSocketClientDriver::connect(url.into(), auth, config, rt)?,
            limits,
        ))
    }
    pub fn session_id(&self) -> SessionId {
        self.driver.session_id()
    }
}
