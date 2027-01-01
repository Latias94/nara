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
            self.sequence = self.sequence.wrapping_add(1)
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
                            && a.clock.is_current(a.generation)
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
        self.remaining > 0
            && (generation < self.observed_generation()
                || (generation == self.generation && !self.queues.full()))
    }
    fn observed_generation(&self) -> u64 {
        self.queues
            .accounts
            .get(self.provider)
            .map_or(self.generation, |account| {
                account.clock.generation().max(self.generation)
            })
    }
    // A newer callback belongs to the next synchronized poll. Preserve it just
    // like a callback that could not fit in this poll's budget.
    fn stale(&mut self, generation: u64) -> Result<bool, PlatformError> {
        if generation < self.observed_generation() {
            self.queues.stats.stale_callbacks += 1;
            Ok(true)
        } else if generation > self.generation {
            Err(PlatformError::QueueFull)
        } else {
            Ok(false)
        }
    }
    fn charge(&mut self) -> Result<(), PlatformError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(PlatformError::QueueFull)?;
        Ok(())
    }
    pub fn complete(
        &mut self,
        id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) -> Result<(), PlatformError> {
        if id.provider_id != self.provider {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.stale(id.account_generation)? {
            return Ok(());
        }
        if !self.queues.has_flight(&id) {
            self.queues.stats.duplicate_callbacks += 1;
            return Ok(());
        }
        self.charge()?;
        self.queues.finish(id, result);
        Ok(())
    }
    /// Overlay changes bypass completion backpressure. The latest state survives long pauses.
    pub fn overlay(
        &mut self,
        generation: u64,
        user: String,
        open: bool,
    ) -> Result<(), PlatformError> {
        if !valid_identifier(&user) {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.stale(generation)? {
            return Ok(());
        }
        let table = &self.queues.ingress.overlays;
        let key = (self.provider.to_owned(), user);
        if table.open.contains_key(&key) == open {
            return Ok(());
        }
        if open && table.open.len() >= OverlayStateTable::CAPACITY {
            return Err(PlatformError::QueueFull);
        }
        self.charge()?;
        let table = &mut self.queues.ingress.overlays;
        let entries = std::sync::Arc::make_mut(&mut table.open);
        if open {
            entries.insert(key, generation);
        } else {
            entries.remove(&key);
        }
        table.sequence = table.sequence.wrapping_add(1);
        Ok(())
    }
    pub fn join(&mut self, generation: u64, request: JoinRequest) -> Result<(), PlatformError> {
        if request.provider != self.provider
            || !valid_identifier(&request.lobby)
            || request.join_descriptor.is_empty()
            || request.join_descriptor.len() > 4096
        {
            return Err(PlatformError::InvalidAdapter);
        }
        if self.stale(generation)? {
            return Ok(());
        }
        let account = std::sync::Arc::downgrade(
            self.queues
                .accounts
                .get(self.provider)
                .ok_or(PlatformError::InvalidAdapter)?,
        );
        if self.queues.full() {
            return Err(PlatformError::QueueFull);
        }
        self.charge()?;
        self.queues.ingress.events.push_back(StagedEvent {
            account: None,
            event: PlatformEvent::JoinRequested(StagedJoin {
                account_generation: generation,
                account,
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
