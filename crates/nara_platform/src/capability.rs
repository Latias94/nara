use nara_ecs::Resource;
use std::collections::BTreeMap;

pub type PlatformProviderId = String;

pub(crate) fn valid_identifier(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CapabilityStatus {
    Available,
    #[default]
    Unavailable,
    Offline,
    PermissionDenied,
    TemporarilyUnavailable,
    Unsupported,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub identity: CapabilityStatus,
    pub achievements: CapabilityStatus,
    pub presence: CapabilityStatus,
    pub lobby: CapabilityStatus,
    pub cloud: CapabilityStatus,
    pub overlay: CapabilityStatus,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub account_generation: u64,
    pub capabilities: PlatformCapabilities,
}
#[derive(Clone, Debug, Default, Resource)]
pub struct PlatformCapabilitiesSnapshot(
    pub(crate) BTreeMap<PlatformProviderId, ProviderCapabilities>,
);
impl PlatformCapabilitiesSnapshot {
    /// A presentation fallback for absent providers. Only entries in the map
    /// represent validated adapters, even when the requested generation is zero.
    pub fn get(&self, provider: &str) -> ProviderCapabilities {
        self.0.get(provider).copied().unwrap_or_default()
    }
    pub fn providers(&self) -> impl Iterator<Item = (&str, ProviderCapabilities)> {
        self.0.iter().map(|(id, c)| (id.as_str(), *c))
    }
}
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlatformError {
    #[error("platform queue full")]
    QueueFull,
    #[error("cloud slot and any expected ETag must be non-empty")]
    InvalidCloudSlot,
    #[error("duplicate platform provider")]
    DuplicateProvider,
    #[error("inconsistent provider capabilities")]
    InvalidAdapter,
    #[error("platform capability: {0:?}")]
    Capability(CapabilityStatus),
    #[error("stale platform account")]
    StaleAccount,
    #[error("cloud version changed")]
    Conflict,
    #[error("request outcome unknown")]
    UnknownOutcome,
    #[error("request sequence exhausted")]
    SequenceExhausted,
}
