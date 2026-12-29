//! Native WebTransport on the caller's Tokio runtime.
use super::{BulkTransferLimits, FramedEndpoint, native::NativeServer};
use reelback_core::{AuthHook, SessionId};
pub use reelback_webtransport_native::{
    ClientTlsConfig, IdentityError, SelfSignedIdentity, WebTransportClientDriver,
    WebTransportConfig, WebTransportError, WebTransportServerDriver,
};
use std::net::SocketAddr;
use tokio::runtime::Handle;

pub type NaraWebTransportServer<A> = FramedEndpoint<NativeServer<WebTransportServerDriver, A>>;
pub type NaraWebTransportClient = FramedEndpoint<WebTransportClientDriver>;
impl<A: AuthHook + Send + 'static> NaraWebTransportServer<A> {
    pub fn bind(
        addr: SocketAddr,
        identity: &SelfSignedIdentity,
        auth: A,
        config: WebTransportConfig,
        rt: &Handle,
        limits: BulkTransferLimits,
    ) -> Result<Self, WebTransportError> {
        let driver = WebTransportServerDriver::bind(addr, identity, config, auth, rt)?;
        Ok(Self::wrap(NativeServer::new(driver), limits))
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.driver.0.local_addr()
    }
    pub fn cert_sha256(&self) -> [u8; 32] {
        self.driver.0.cert_sha256()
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
            WebTransportClientDriver::connect(url.into(), tls, auth, config, rt)?,
            limits,
        ))
    }
    pub fn session_id(&self) -> SessionId {
        self.driver.session_id()
    }
}
