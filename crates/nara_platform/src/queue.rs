use crate::*;
use nara_ecs::Resource;
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicU64, Ordering},
};
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlatformRequestId {
    pub provider_id: PlatformProviderId,
    pub account_generation: u64,
    pub request_sequence: u64,
}
#[derive(Clone)]
pub enum PlatformCommand {
    Refresh,
    Unlock(AchievementKey),
    Query(AchievementKey),
    Presence(UpdatePresence),
    Invite { lobby: String, user: String },
    Cloud(CloudRequest),
}
impl PlatformCommand {
    pub(crate) fn dispatch(
        self,
        id: PlatformRequestId,
        adapter: &mut dyn PlatformAdapter,
    ) -> Result<(), PlatformError> {
        let c = adapter.capabilities();
        let status = match &self {
            Self::Refresh => c.identity,
            Self::Unlock(_) | Self::Query(_) => c.achievements,
            Self::Presence(_) => c.presence,
            Self::Invite { .. } => c.lobby,
            Self::Cloud(_) => c.cloud,
        };
        if status != CapabilityStatus::Available {
            return Err(PlatformError::Capability(status));
        }
        let invalid = PlatformError::InvalidAdapter;
        match self {
            Self::Refresh => adapter.identity().ok_or(invalid)?.refresh(id),
            Self::Unlock(key) => adapter.achievements().ok_or(invalid)?.unlock(id, key),
            Self::Query(key) => adapter.achievements().ok_or(invalid)?.query(id, key),
            Self::Presence(p) => adapter.presence().ok_or(invalid)?.update(id, p),
            Self::Invite { lobby, user } => adapter.lobby().ok_or(invalid)?.invite(id, lobby, user),
            Self::Cloud(request) => adapter.cloud().ok_or(invalid)?.submit(id, request),
        }
    }
}
#[derive(Resource)]
pub struct PlatformCommands {
    capacity: usize,
    pub(crate) pending: VecDeque<(PlatformRequestId, PlatformCommand)>,
}
impl Default for PlatformCommands {
    fn default() -> Self {
        Self::new(256)
    }
}
impl PlatformCommands {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            pending: VecDeque::new(),
        }
    }
    pub fn depth(&self) -> usize {
        self.pending.len()
    }
    /// Coalesced presence updates share the original request ID until dispatch.
    pub fn try_push(
        &mut self,
        provider: &str,
        generation: u64,
        command: PlatformCommand,
    ) -> Result<PlatformRequestId, PlatformError> {
        if let PlatformCommand::Cloud(request) = &command {
            request.validate()?;
        }
        if let PlatformCommand::Presence(new) = &command {
            for (id, old) in &mut self.pending {
                if id.provider_id == provider
                    && id.account_generation == generation
                    && matches!(old, PlatformCommand::Presence(p) if p.user == new.user)
                {
                    *old = command;
                    return Ok(id.clone());
                }
            }
        }
        if self.depth() >= self.capacity {
            return Err(PlatformError::QueueFull);
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let request_sequence = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| PlatformError::SequenceExhausted)?;
        let id = PlatformRequestId {
            provider_id: provider.into(),
            account_generation: generation,
            request_sequence,
        };
        self.pending.push_back((id.clone(), command));
        Ok(id)
    }
}
