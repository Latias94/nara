//! Native WebTransport on the caller's Tokio runtime.
use super::{BulkTransferLimits, FramedEndpoint};
use reelback_core::{AuthHook, ClientAsDriver, SessionId};
pub use reelback_webtransport_native::{
    ClientTlsConfig, IdentityError, SelfSignedIdentity, WebTransportClientDriver,
    WebTransportConfig, WebTransportError, WebTransportServerDriver,
};
use std::net::SocketAddr;
use tokio::runtime::Handle;

pub type NaraWebTransportServer = FramedEndpoint<WebTransportServerDriver>;
pub type NaraWebTransportClient = FramedEndpoint<ClientAsDriver<WebTransportClientDriver>>;
impl NaraWebTransportServer {
    pub fn bind<A: AuthHook + Send + 'static>(
        addr: SocketAddr,
        identity: &SelfSignedIdentity,
        auth: A,
        config: WebTransportConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebTransportError> {
        let driver = WebTransportServerDriver::bind(addr, identity, config, auth, rt)?;
        Ok(Self::wrap(driver, limits))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.driver.local_addr()
    }
    pub fn cert_sha256(&self) -> [u8; 32] {
        self.driver.cert_sha256()
    }
}
impl NaraWebTransportClient {
    pub fn connect(
        url: impl Into<String>,
        tls: ClientTlsConfig,
        auth: Vec<u8>,
        config: WebTransportConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebTransportError> {
        Ok(Self::wrap(
            ClientAsDriver::new(WebTransportClientDriver::connect(
                url.into(),
                tls,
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
