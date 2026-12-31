use crate::*;
use nara_ecs::{Message, Resource};
use std::collections::{BTreeMap, VecDeque};
#[derive(Clone, PartialEq, Eq)]
pub enum PlatformResponse {
    Done,
    Identity(String),
    Unlocked(bool),
    Cloud {
        etag: Option<String>,
        bytes: Option<Vec<u8>>,
    },
}
#[derive(Clone, Message)]
pub enum PlatformEvent {
    Completed(PlatformRequestId, Result<PlatformResponse, PlatformError>),
    JoinRequested(StagedJoin),
}
#[derive(Default, Clone, Resource)]
pub struct OverlayStateTable {
    pub sequence: u64,
    open: std::sync::Arc<BTreeMap<(String, String), u64>>,
}
impl OverlayStateTable {
    pub const CAPACITY: usize = 256;
    pub fn active(&self) -> bool {
        !self.open.is_empty()
    }
    pub fn owners(&self) -> impl Iterator<Item = (&str, &str, u64)> {
        self.open
            .iter()
            .map(|((p, u), g)| (p.as_str(), u.as_str(), *g))
    }
    pub(crate) fn reset(&mut self, provider: &str) {
        let n = self.open.len();
        if !self.open.keys().any(|(p, _)| p == provider) {
            return;
        }
        std::sync::Arc::make_mut(&mut self.open).retain(|(p, _), _| p != provider);
        if n != self.open.len() {
            self.sequence += 1
        }
    }
}
pub(crate) struct StagedEvent {
    pub event: PlatformEvent,
    pub account: Option<std::sync::Weak<crate::lobby::Account>>,
}
impl StagedEvent {
    fn validate(&mut self) -> bool {
        match &mut self.event {
            PlatformEvent::Completed(id, result) => {
                if let Some(credential) = &self.account
                    && !credential.upgrade().is_some_and(|a| {
                        a.provider == id.provider_id
                            && a.generation == id.account_generation
                            && a.clock.generation() == a.generation
                    })
                {
                    *result = Err(PlatformError::StaleAccount);
                }
                true
            }
            PlatformEvent::JoinRequested(invite) => invite.is_current(),
        }
    }
}
#[derive(Resource, Default)]
pub struct PlatformIngress {
    pub overlays: OverlayStateTable,
    pub(crate) events: VecDeque<StagedEvent>,
}
impl PlatformIngress {
    pub fn depth(&self) -> usize {
        self.events.len()
    }
    pub fn drain(&mut self) -> impl Iterator<Item = PlatformEvent> + '_ {
        self.events
            .drain(..)
            .filter_map(|mut staged| staged.validate().then_some(staged.event))
    }
    pub(crate) fn validate(&mut self) {
        self.events.retain_mut(StagedEvent::validate);
    }
}
/// The sink binds callbacks to one provider. Supply the generation captured at submission.
pub struct PlatformEventSink<'a> {
    pub(crate) provider: &'a str,
    pub(crate) generation: u64,
    pub(crate) remaining: usize,
    pub(crate) queues: &'a mut crate::host::Queues,
}
impl PlatformEventSink<'_> {
    pub fn remaining(&self) -> usize {
        self.remaining
    }
    /// Check before removing unsolicited invites from an adapter queue. Reserved
    /// replies and overlay transitions can still progress when ingress is full.
    pub fn can_accept_join(&self, generation: u64) -> bool {
        self.remaining > 0 && (generation != self.generation || !self.queues.full())
    }
    fn accept(&mut self, generation: u64) -> Result<bool, PlatformError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(PlatformError::QueueFull)?;
        if generation != self.generation {
            self.queues.stats.stale_callbacks += 1;
            return Ok(false);
        }
        Ok(true)
    }
    pub fn complete(
        &mut self,
        id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) -> Result<(), PlatformError> {
        if id.provider_id != self.provider {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.accept(id.account_generation)? {
            self.queues.finish(id, result)
        }
        Ok(())
    }
    /// Overlay changes bypass completion backpressure. The latest state survives long pauses.
    pub fn overlay(
        &mut self,
        generation: u64,
        user: String,
        open: bool,
    ) -> Result<(), PlatformError> {
        if !self.accept(generation)? {
            return Ok(());
        }
        let table = &mut self.queues.ingress.overlays;
        if user.len() > 256 {
            return Err(PlatformError::InvalidAdapter);
        }
        let key = (self.provider.to_owned(), user);
        if table.open.contains_key(&key) == open {
            return Ok(());
        }
        if open && table.open.len() >= OverlayStateTable::CAPACITY {
            return Err(PlatformError::QueueFull);
        }
        let entries = std::sync::Arc::make_mut(&mut table.open);
        let changed = if open {
            entries.insert(key, generation).is_none()
        } else {
            entries.remove(&key).is_some()
        };
        if changed {
            table.sequence += 1
        }
        Ok(())
    }
    pub fn join(&mut self, generation: u64, request: JoinRequest) -> Result<(), PlatformError> {
        if !self.accept(generation)? {
            return Ok(());
        }
        if request.provider != self.provider
            || request.lobby.is_empty()
            || request.lobby.len() > 256
            || request.join_descriptor.is_empty()
            || request.join_descriptor.len() > 4096
        {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.queues.full() {
            return Err(PlatformError::QueueFull);
        }
        self.queues.ingress.events.push_back(StagedEvent {
            account: None,
            event: PlatformEvent::JoinRequested(StagedJoin {
                account_generation: generation,
                account: std::sync::Arc::downgrade(&self.queues.accounts[self.provider]),
                request,
            }),
        });
        Ok(())
    }
}

#[test]
fn overlay_capacity_and_shared_projection() {
    let mut queues = crate::host::Queues::default();
    let mut sink = PlatformEventSink {
        provider: "sdk",
        generation: 1,
        remaining: 300,
        queues: &mut queues,
    };
    for i in 0..OverlayStateTable::CAPACITY {
        sink.overlay(1, i.to_string(), true).unwrap();
    }
    assert_eq!(
        sink.overlay(1, "extra".into(), true),
        Err(PlatformError::QueueFull)
    );
    let prior = sink.queues.ingress.overlays.clone();
    sink.overlay(1, "0".into(), true).unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &prior.open,
        &sink.queues.ingress.overlays.open
    ));
    sink.overlay(1, "0".into(), false).unwrap();
    assert_eq!(prior.open.len(), OverlayStateTable::CAPACITY);
}
